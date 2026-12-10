//! A session's media as the receiver rules of PROTOCOL.md 4 say: video shards joined into access units the moment the
//! last one is in (luch_proto's Assembler), a sealed frame opened before anything in it counts, everything dropped
//! after a loss until an IDR, which is asked for at once and again if none comes; one sound packet a datagram,
//! handed on as it came with its sequence number and pts (the playout, playout.rs, orders, times and conceals).
//! Datagrams from anywhere but the control connection's address are ignored. The decoding and the playing are the
//! platform's (`VideoOut`, `AudioOut`).

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use luch_proto::wire::{Assembler, Header, F_CONFIG, HEADER, KIND_AUDIO, KIND_VIDEO};
use serde_json::json;

use crate::control::Stream;
use crate::red;
use crate::tx::Seal;

/// The picture of a session: decodes access units and shows them. Made and used on the session's video thread.
pub trait VideoOut {
    /// One access unit (Annex-B). Ok(true) when a picture came out and is on the screen; an error asks for an IDR.
    fn frame(&mut self, au: &[u8], idr: bool) -> Result<bool, String>;
    /// Called between datagrams, at least every 10 ms: redraws after a resize; `Some(reason)` once the person closed
    /// the picture (`back`).
    fn idle(&mut self) -> Option<&'static str>;
    /// The decoder's name, for stats.
    fn decoder(&self) -> String;
    /// Media keys pressed on the picture since the last call: `media_key` to the sender (PROTOCOL.md 4d).
    fn keys(&mut self) -> Vec<&'static str> {
        Vec::new()
    }
    /// What the person did in the picture's window since the last call, for the sender (PROTOCOL.md 4i).
    fn input(&mut self) -> Vec<super::input::Change> {
        Vec::new()
    }
    /// The sender takes this PC's input now (`true`), or no longer: the window says so.
    fn controlling(&mut self, _on: bool) {}
}

/// The sound of a session, on its audio thread.
pub trait AudioOut {
    /// The codec-config packet (OpusHead), with the sequence number it took.
    fn config(&mut self, seq: u32, head: &[u8]);
    /// One sound packet as it came: its sequence number, its pts (µs, low 32 bits) and what it holds.
    fn packet(&mut self, seq: u32, pts: u32, p: &[u8]);
    /// A copy of an earlier packet carried by a later one (PROTOCOL.md 4, redundancy): played in place of one lost.
    /// Copies come only to a receiver whose welcome says it reads them (`hw.audio_red`).
    fn repair(&mut self, _seq: u32, _pts: u32, _p: &[u8]) {}
    /// What the playout counted, and how far behind its arrival the sound was heard, since the last call.
    fn stats(&mut self) -> super::playout::Stats;
}

/// What a session counts, for the `stats` line once a second.
#[derive(Default)]
pub struct Counts {
    pub shown: AtomicU64,
    pub decode_us: AtomicU64,
    pub decoded: AtomicU64,
    /// Sum of the sender's host latency of shown frames, in 0.1 ms.
    pub host: AtomicU64,
    pub lost: AtomicU32,
    pub dropped: AtomicU32,
    pub shown_seq: AtomicU32,
    /// The sound's playout, as of the last second.
    pub audio: Mutex<Option<super::playout::Stats>>,
    pub decoder: Mutex<String>,
    /// Datagrams from the sender on the video socket (any kind) and sound packets, for the judge of a missing
    /// picture (no_picture.rs) and the end's line.
    pub datagrams: AtomicU64,
    pub sound: AtomicU64,
    /// When the first video datagram came, and from where.
    pub first_video: Mutex<Option<(Instant, SocketAddr)>>,
}

/// What the media threads of one session share.
pub struct Media {
    pub stop: Arc<AtomicBool>,
    /// The control connection's address: media from anywhere else is not ours.
    pub peer: IpAddr,
    pub seal: Option<Seal>,
    pub ctl: Stream,
    pub counts: Arc<Counts>,
    /// This PC's input to the sender (PROTOCOL.md 4i), when the sender takes input at all.
    pub input: Option<Arc<Mutex<super::input::Outgoing>>>,
}

/// How long to wait for an IDR asked for before asking again: about a round trip and 100 ms (PROTOCOL.md 4).
const KEYFRAME_AGAIN: Duration = Duration::from_millis(200);

/// A datagram from `sock`, from the peer only; None on a timeout or someone else's.
fn recv<'a>(sock: &UdpSocket, peer: IpAddr, buf: &'a mut [u8]) -> io::Result<Option<&'a [u8]>> {
    recv_from(sock, peer, buf).map(|r| r.map(|(d, _)| d))
}

/// `recv`, with where it came from.
fn recv_from<'a>(
    sock: &UdpSocket,
    peer: IpAddr,
    buf: &'a mut [u8],
) -> io::Result<Option<(&'a [u8], SocketAddr)>> {
    match sock.recv_from(buf) {
        // The control connection's address, IPv4-mapped read as IPv4 (PROTOCOL.md 4: the same family and scope).
        Ok((n, from)) if crate::addr::same_host(from.ip(), peer) => Ok(Some((&buf[..n], from))),
        Ok(_) => Ok(None),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::ConnectionReset
            ) =>
        {
            // ConnectionReset: Windows reports an ICMP "port unreachable" for an earlier send on the next receive.
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// The video thread: until `stop` or the person closes the picture. Returns the reason the receiver ended it, if it
/// did.
pub fn video(sock: &UdpSocket, m: &Media, out: &mut dyn VideoOut) -> Option<&'static str> {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(8)));
    *m.counts.decoder.lock().unwrap() = out.decoder();
    let keyframe = || {
        let _ = m.ctl.write_line(&json!({"t": "keyframe"}));
    };
    // The first IDR is asked for here; the Assembler waits for it without asking.
    keyframe();
    let mut asked = Some(Instant::now());
    let mut asm = Assembler::new();
    // A frame that did not open or decode: everything waits for an IDR, as after a loss.
    let mut need_idr = false;
    let mut buf = vec![0u8; 2048];
    // Where the video comes from: this PC's input goes back there (PROTOCOL.md 4i), through the sender's firewall
    // as the answer of its own flow.
    let mut sender: Option<SocketAddr> = None;
    let mut controlling = false;
    while !m.stop.load(Ordering::Relaxed) {
        let got = match recv_from(sock, m.peer, &mut buf) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("[luch-win] video socket: {e}");
                break;
            }
        };
        if let Some((d, from)) = got {
            sender.get_or_insert(from);
            if m.counts.datagrams.fetch_add(1, Ordering::Relaxed) == 0 {
                *m.counts.first_video.lock().unwrap() = Some((Instant::now(), from));
            }
            if let Some((h, data)) = Header::parse(d) {
                if h.kind == KIND_VIDEO {
                    let raw: [u8; HEADER] = d[..HEADER].try_into().unwrap();
                    let p = asm.push(&h, data);
                    m.counts.lost.store(asm.lost, Ordering::Relaxed);
                    if p.want_keyframe {
                        keyframe();
                        asked = Some(Instant::now());
                    }
                    if let Some(f) = p.frame {
                        let data = match &m.seal {
                            Some(s) => s.open(&raw, f.data),
                            None => Some(f.data),
                        };
                        match data {
                            None => {
                                // Not ours, or damaged: a lost frame, and an IDR is needed.
                                m.counts.lost.fetch_add(1, Ordering::Relaxed);
                                need_idr = true;
                                keyframe();
                                asked = Some(Instant::now());
                            }
                            Some(_) if need_idr && !f.idr => {
                                m.counts.dropped.fetch_add(1, Ordering::Relaxed);
                            }
                            Some(au) => {
                                need_idr = false;
                                let t0 = Instant::now();
                                let r = out.frame(&au, f.idr);
                                m.counts
                                    .decode_us
                                    .fetch_add(t0.elapsed().as_micros() as u64, Ordering::Relaxed);
                                m.counts.decoded.fetch_add(1, Ordering::Relaxed);
                                match r {
                                    Ok(true) => {
                                        m.counts.shown.fetch_add(1, Ordering::Relaxed);
                                        m.counts.shown_seq.store(f.seq, Ordering::Relaxed);
                                        m.counts.host.fetch_add(f.host as u64, Ordering::Relaxed);
                                    }
                                    Ok(false) => {}
                                    Err(e) => {
                                        eprintln!("[luch-win] decode: {e}");
                                        need_idr = true;
                                        keyframe();
                                        asked = Some(Instant::now());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(reason) = out.idle() {
            return Some(reason);
        }
        for k in out.keys() {
            let _ = m.ctl.write_line(&json!({"t": "media_key", "key": k}));
        }
        if let Some(input) = &m.input {
            let now = Instant::now();
            let mut og = input.lock().unwrap();
            for c in out.input() {
                if let Some(ask) = og.apply(c, now) {
                    let _ = m.ctl.write_line(&ask);
                }
            }
            if og.granted() != controlling {
                controlling = og.granted();
                out.controlling(controlling);
            }
            if let (Some(d), Some(to)) = (og.due(now), sender) {
                let _ = sock.send_to(&d, to);
            }
        }
        let again = asm.retry_keyframe(KEYFRAME_AGAIN.as_millis())
            || (need_idr && asked.is_some_and(|t| t.elapsed() > KEYFRAME_AGAIN));
        if again {
            keyframe();
            asked = Some(Instant::now());
        }
    }
    None
}

/// What waited in the socket while the speakers were set up (the sender starts on `ready`, which does not wait for
/// them): of it the playout is given only the codec's config and the newest packet. The rest is older than the sound
/// should start from; read all at once, its lags looked like lateness of up to the setup's time, and the delay was
/// kept that high for a minute. What comes while it is read is part of it: it ends once the socket has been quiet for
/// 2 ms. Call once, on the audio thread, before `audio`.
pub fn audio_backlog(sock: &UdpSocket, m: &Media, out: &mut dyn AudioOut) {
    let mut buf = vec![0u8; 2048];
    let mut waited = Vec::new();
    let _ = sock.set_read_timeout(Some(Duration::from_millis(2)));
    loop {
        match sock.recv_from(&mut buf) {
            Ok((n, from)) if crate::addr::same_host(from.ip(), m.peer) => {
                waited.push(buf[..n].to_vec())
            }
            Ok(_) => {}
            // Windows reports an ICMP "port unreachable" for an earlier send on the next receive.
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {}
            Err(_) => break, // quiet
        }
    }
    let config = |d: &[u8]| {
        Header::parse(d)
            .filter(|(h, _)| h.kind == KIND_AUDIO)
            .map(|(h, _)| h.flags & F_CONFIG != 0)
    };
    let sound = waited.iter().filter(|d| config(d).is_some()).count() as u64;
    m.counts.sound.fetch_add(sound, Ordering::Relaxed);
    let head = waited.iter().rposition(|d| config(d) == Some(true));
    let newest = waited.iter().rposition(|d| config(d) == Some(false));
    for i in [head, newest].into_iter().flatten() {
        // The newest packet's copies are of frames older than the start: left out.
        take(&waited[i], m, out, false);
    }
}

/// The audio thread: until `stop`. The playout's counters go to `counts` once a second.
pub fn audio(sock: &UdpSocket, m: &Media, out: &mut dyn AudioOut) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(20)));
    let mut buf = vec![0u8; 2048];
    let mut counted = Instant::now();
    while !m.stop.load(Ordering::Relaxed) {
        if counted.elapsed() >= Duration::from_secs(1) {
            counted = Instant::now();
            *m.counts.audio.lock().unwrap() = Some(out.stats());
        }
        match recv(sock, m.peer, &mut buf) {
            Ok(Some(d)) => take(d, m, out, true),
            Ok(None) => {}
            Err(e) => {
                eprintln!("[luch-win] audio socket: {e}");
                break;
            }
        }
    }
    *m.counts.audio.lock().unwrap() = Some(out.stats());
}

/// One sound datagram to the playout: the codec's config, or a packet and (with `copies`) the copies it carries.
fn take(d: &[u8], m: &Media, out: &mut dyn AudioOut, copies: bool) {
    let Some((h, rest)) = Header::parse(d) else {
        return;
    };
    // One packet a datagram (PROTOCOL.md 4, "Audio").
    if h.kind != KIND_AUDIO || h.data_shards != 1 || h.index != 0 {
        return;
    }
    let raw: [u8; HEADER] = d[..HEADER].try_into().unwrap();
    let data = rest[..rest.len().min(h.len as usize)].to_vec();
    let open = |header: &[u8; HEADER], data: Vec<u8>| match &m.seal {
        Some(s) => s.open(header, data),
        None => Some(data),
    };
    if copies {
        // Counted as it came, before it is opened, as Android counts; the backlog's were counted as they were read.
        m.counts.sound.fetch_add(1, Ordering::Relaxed);
    }
    let Some(data) = open(&raw, data) else {
        return;
    };
    if h.flags & F_CONFIG != 0 {
        out.config(h.seq, &data);
        return;
    }
    out.packet(h.seq, h.pts_us, &data);
    if copies && h.flags & red::FLAG != 0 {
        // Copies of earlier frames, each opened under its own header: one not had yet takes its place.
        for c in red::copies(d, HEADER + h.len as usize) {
            let Some((ch, _)) = Header::parse(c.header) else {
                continue;
            };
            let back = h.seq.wrapping_sub(ch.seq);
            if ch.flags & F_CONFIG != 0 || back == 0 || back > red::MAX_BACK {
                continue;
            }
            if let Some(p) = open(c.header, c.payload.to_vec()) {
                out.repair(ch.seq, ch.pts_us, &p);
            }
        }
    }
}

/// The `stats` line of the last second (PROTOCOL.md 4), from the counts now and a second ago.
pub fn stats(c: &Counts, before: &mut (u64, u64, u64, u64)) -> serde_json::Value {
    let now = (
        c.shown.load(Ordering::Relaxed),
        c.decode_us.load(Ordering::Relaxed),
        c.decoded.load(Ordering::Relaxed),
        c.host.load(Ordering::Relaxed),
    );
    let shown = now.0 - before.0;
    let decoded = (now.2 - before.2).max(1);
    let decode_ms = (now.1 - before.1) as f64 / decoded as f64 / 1000.0;
    let host_ms = (now.3 - before.3) as f64 / shown.max(1) as f64 / 10.0;
    *before = now;
    let round = |x: f64| (x * 10.0).round() / 10.0;
    let audio = *c.audio.lock().unwrap();
    let mut v = json!({
        "t": "stats",
        "decode_ms": round(decode_ms),
        "host_ms": round(host_ms),
        "fps": shown,
        "lost": c.lost.load(Ordering::Relaxed),
        "dropped": c.dropped.load(Ordering::Relaxed),
        "shown_seq": c.shown_seq.load(Ordering::Relaxed),
        "decoder": c.decoder.lock().unwrap().clone(),
        // Arrival to ear, as on every receiver; how far the sound trails the picture is a key of its own, and the
        // picture is shown as soon as it is decoded (PROTOCOL.md 3).
        "audio_latency_ms": audio.map_or(0, |a| a.audio_ms_p50.round() as u32),
        "audio_after_video_ms": audio.map_or(0, |a| (f64::from(a.audio_ms_p50) - decode_ms).max(0.0).round() as u32),
        "video_hold_ms": 0,
    });
    // The playout's own counters (playout.rs), for a sender's log.
    if let Some(a) = audio {
        v["audio"] = a.json();
    }
    v
}

/// One line for the log when a session ends.
pub fn summary(c: &Counts, took: Duration) -> String {
    let shown = c.shown.load(Ordering::Relaxed);
    let decoded = c.decoded.load(Ordering::Relaxed);
    let sound = match *c.audio.lock().unwrap() {
        Some(a) => format!(
            "sound {:.0} ms behind its arrival (p99 {:.0}), {} stalls, {} concealed, {} repaired from copies, {} late, \
             {} skipped",
            a.audio_ms_p50, a.audio_ms_p99, a.underruns, a.plc, a.repaired, a.late, a.overflow_dropped
        ),
        None => "no sound".to_string(),
    };
    if decoded == 0 {
        return format!("session: {:.0} s, {sound}", took.as_secs_f64());
    }
    format!(
        "session: {shown} pictures in {:.0} s ({:.1} fps), decode {:.2} ms on average with {}, the sender's own \
         {:.1} ms, {} lost, {} dropped, {sound}",
        took.as_secs_f64(),
        shown as f64 / took.as_secs_f64().max(0.001),
        c.decode_us.load(Ordering::Relaxed) as f64 / decoded as f64 / 1000.0,
        c.decoder.lock().unwrap(),
        c.host.load(Ordering::Relaxed) as f64 / shown.max(1) as f64 / 10.0,
        c.lost.load(Ordering::Relaxed),
        c.dropped.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tx::{open_udp, Tx};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};

    /// A control connection whose far end collects what the receiver says.
    fn ctl() -> (Stream, TcpStream) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (b, _) = l.accept().unwrap();
        (Stream::Plain(Arc::new(a)), b)
    }

    /// Media over IPv6 come only from the control connection's address: another address is dropped, even of the same
    /// /64 (PROTOCOL.md 4), and an IPv4-mapped control address is the IPv4 one.
    #[test]
    fn ipv6_media_from_another_address_is_refused() {
        let rx = UdpSocket::bind("[::1]:0").unwrap();
        rx.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let tx = UdpSocket::bind("[::1]:0").unwrap();
        let mut buf = [0u8; 64];
        for (control, taken) in [("::1", true), ("::2", false), ("2001:db8::1", false)] {
            tx.send_to(b"frame", rx.local_addr().unwrap()).unwrap();
            let got = recv(&rx, control.parse().unwrap(), &mut buf).unwrap();
            assert_eq!(got.is_some(), taken, "control at {control}");
        }
        let rx4 = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx4.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .send_to(b"frame", rx4.local_addr().unwrap())
            .unwrap();
        let mapped: IpAddr = "::ffff:127.0.0.1".parse().unwrap();
        assert!(recv(&rx4, mapped, &mut buf).unwrap().is_some());
    }

    fn port(s: &UdpSocket) -> SocketAddr {
        s.local_addr().unwrap()
    }

    /// The access units shown, and whether each was an IDR.
    type Shown = Arc<Mutex<Vec<(Vec<u8>, bool)>>>;

    struct Screen {
        got: Shown,
        stop: Arc<AtomicBool>,
        want: usize,
    }

    impl VideoOut for Screen {
        fn frame(&mut self, au: &[u8], idr: bool) -> Result<bool, String> {
            let mut g = self.got.lock().unwrap();
            g.push((au.to_vec(), idr));
            if g.len() == self.want {
                self.stop.store(true, Ordering::Relaxed);
            }
            Ok(true)
        }
        fn idle(&mut self) -> Option<&'static str> {
            None
        }
        fn decoder(&self) -> String {
            "test".into()
        }
    }

    /// Sealed frames from the sender's own Tx come out whole; a P-frame before the first IDR is not shown, and the
    /// receiver asked for a keyframe at once.
    #[test]
    fn sealed_video_from_the_sender_is_shown_from_the_first_idr() {
        let key = [3u8; 16];
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (ctl, mut far) = ctl();
        let stop = Arc::new(AtomicBool::new(false));
        let m = Media {
            stop: stop.clone(),
            peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
            seal: Seal::new(&key),
            ctl,
            counts: Arc::default(),
            input: None,
        };
        let got = Arc::new(Mutex::new(Vec::new()));
        let mut screen = Screen {
            got: got.clone(),
            stop: stop.clone(),
            want: 2,
        };
        let to = port(&rx);
        let sender = std::thread::spawn(move || {
            let mut tx = Tx::new(open_udp(Some(Ipv4Addr::LOCALHOST), to).unwrap(), KIND_VIDEO)
                .sealed(Some(&key));
            let big: Vec<u8> = (0..5000).map(|i| i as u8).collect();
            for _ in 0..50 {
                tx.send_frame(&[9; 100], 0, 1, 2); // before any IDR: dropped
                tx.send_frame(&big, luch_proto::wire::F_IDR, 2, 3);
                tx.send_frame(&[7; 300], 0, 3, 4);
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        assert_eq!(video(&rx, &m, &mut screen), None);
        sender.join().unwrap();
        let g = got.lock().unwrap();
        assert_eq!(g[0].0.len(), 5000);
        assert!(g[0].1, "the first shown is the IDR");
        assert_eq!(g[1], (vec![7; 300], false));
        let mut said = [0u8; 64];
        far.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let n = std::io::Read::read(&mut far, &mut said).unwrap();
        assert!(std::str::from_utf8(&said[..n])
            .unwrap()
            .contains("keyframe"));
        let s = stats(&m.counts, &mut (0, 0, 0, 0));
        assert_eq!(
            (s["fps"].as_u64(), s["decoder"].as_str()),
            (Some(2), Some("test"))
        );
    }

    /// What the audio thread hands on: (seq, pts, data); the config packet's seq and head.
    struct Speaker {
        got: Vec<(u32, u32, Vec<u8>)>,
        repaired: Vec<(u32, u32, Vec<u8>)>,
        head: Option<(u32, Vec<u8>)>,
        stop: Arc<AtomicBool>,
        want: usize,
    }

    impl AudioOut for Speaker {
        fn config(&mut self, seq: u32, head: &[u8]) {
            self.head = Some((seq, head.to_vec()));
        }
        fn packet(&mut self, seq: u32, pts: u32, p: &[u8]) {
            self.got.push((seq, pts, p.to_vec()));
            if self.got.len() >= self.want {
                self.stop.store(true, Ordering::Relaxed);
            }
        }
        fn repair(&mut self, seq: u32, pts: u32, p: &[u8]) {
            self.repaired.push((seq, pts, p.to_vec()));
        }
        fn stats(&mut self) -> crate::receiver::playout::Stats {
            crate::receiver::playout::Stats {
                plc: 1,
                audio_ms_p50: 20.4,
                ..Default::default()
            }
        }
    }

    /// The config packet with its sequence number, then packets as they came, a reordered one too: the playout
    /// puts them in order and conceals what never comes. Its counters reach the stats line.
    #[test]
    fn audio_packets_are_handed_on_as_they_came() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (ctl, _far) = ctl();
        let stop = Arc::new(AtomicBool::new(false));
        let m = Media {
            stop: stop.clone(),
            peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
            seal: None,
            ctl,
            counts: Arc::default(),
            input: None,
        };
        let to = port(&rx);
        let tx = open_udp(Some(Ipv4Addr::LOCALHOST), to).unwrap();
        let send = |seq: u32, flags: u8, data: &[u8]| {
            for (h, d) in luch_proto::wire::shards(KIND_AUDIO, flags, seq, seq * 5000, 0, data) {
                let mut p = h.to_vec();
                p.extend_from_slice(d);
                tx.send(&p).unwrap();
            }
        };
        send(0, F_CONFIG, &luch_proto::wire::opus_head());
        send(1, 0, &[1]);
        send(4, 0, &[4]); // 2 is lost, 3 comes after 4
        send(3, 0, &[3]);
        let mut sp = Speaker {
            got: Vec::new(),
            repaired: Vec::new(),
            head: None,
            stop,
            want: 3,
        };
        audio(&rx, &m, &mut sp);
        assert_eq!(
            sp.head.as_ref().map(|h| (h.0, &h.1[..8])),
            Some((0, &b"OpusHead"[..]))
        );
        assert_eq!(
            sp.got,
            vec![(1, 5000, vec![1]), (4, 20000, vec![4]), (3, 15000, vec![3])]
        );
        let s = stats(&m.counts, &mut (0, 0, 0, 0));
        assert_eq!(s["audio_latency_ms"], 20);
        assert_eq!(
            s["audio_after_video_ms"], 20,
            "no picture decoded: the sound trails it by all of its path"
        );
        assert_eq!(s["audio"]["plc"], 1);
    }

    /// What waited in the socket while the speakers were set up: only the config and the newest packet are handed on,
    /// without the copies it carries; what comes after, as it comes.
    #[test]
    fn of_what_waited_at_the_start_only_the_config_and_the_newest_packet_are_played() {
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (ctl, _far) = ctl();
        let stop = Arc::new(AtomicBool::new(false));
        let m = Media {
            stop: stop.clone(),
            peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
            seal: None,
            ctl,
            counts: Arc::default(),
            input: None,
        };
        let sock = open_udp(Some(Ipv4Addr::LOCALHOST), port(&rx)).unwrap();
        let mut tx = Tx::new(sock, KIND_AUDIO).redundant(true, 5);
        tx.send_frame(&luch_proto::wire::opus_head(), F_CONFIG, 0, 0);
        for k in 1..=20u32 {
            tx.send_frame(&[k as u8; 60], 0, k as u64 * 5000, 50);
        }
        let mut sp = Speaker {
            got: Vec::new(),
            repaired: Vec::new(),
            head: None,
            stop,
            want: 3,
        };
        // The speakers take a while to set up.
        std::thread::sleep(Duration::from_millis(50));
        audio_backlog(&rx, &m, &mut sp);
        assert_eq!(sp.head.as_ref().map(|h| h.0), Some(0));
        assert_eq!(sp.got, [(20, 100_000, vec![20; 60])]);
        assert!(sp.repaired.is_empty(), "{:?}", sp.repaired);
        for k in 21..=22u32 {
            tx.send_frame(&[k as u8; 60], 0, k as u64 * 5000, 50);
        }
        audio(&rx, &m, &mut sp);
        let seqs: Vec<u32> = sp.got.iter().map(|g| g.0).collect();
        assert_eq!(seqs, [20, 21, 22]);
        assert_eq!(sp.repaired.len(), 4, "n−2 and n−4 of 21 and 22");
    }

    /// A socket that loses the datagrams it is told to, by their order.
    struct Lossy(UdpSocket, Vec<usize>, std::cell::Cell<usize>);
    impl crate::tx::Datagram for Lossy {
        fn send(&self, b: &[u8]) -> io::Result<usize> {
            let n = self.2.get();
            self.2.set(n + 1);
            if self.1.contains(&n) {
                return Ok(b.len());
            }
            self.0.send(b)
        }
    }

    /// Sealed sound with copies from the sender's own Tx, two packets in a row lost: both come out of the packets
    /// after them, opened under their own headers.
    #[test]
    fn lost_sound_frames_come_from_the_copies_in_later_packets() {
        let key = [6u8; 16];
        let rx = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (ctl, _far) = ctl();
        let stop = Arc::new(AtomicBool::new(false));
        let m = Media {
            stop: stop.clone(),
            peer: IpAddr::V4(Ipv4Addr::LOCALHOST),
            seal: Seal::new(&key),
            ctl,
            counts: Arc::default(),
            input: None,
        };
        let sock = open_udp(Some(Ipv4Addr::LOCALHOST), port(&rx)).unwrap();
        // The OpusHead is datagram 0; frames 3 and 4 are lost.
        let mut tx = Tx::new(Lossy(sock, vec![3, 4], Default::default()), KIND_AUDIO)
            .sealed(Some(&key))
            .redundant(true, 5);
        tx.send_frame(&luch_proto::wire::opus_head(), F_CONFIG, 0, 0);
        for k in 1..=12u32 {
            tx.send_frame(&[k as u8; 60], 0, k as u64 * 5000, 50);
        }
        let mut sp = Speaker {
            got: Vec::new(),
            repaired: Vec::new(),
            head: None,
            stop,
            want: 10,
        };
        audio(&rx, &m, &mut sp);
        let seqs: Vec<u32> = sp.got.iter().map(|g| g.0).collect();
        assert_eq!(seqs, [1, 2, 5, 6, 7, 8, 9, 10, 11, 12]);
        let lost: Vec<(u32, u32, Vec<u8>)> = sp
            .repaired
            .iter()
            .filter(|r| r.0 == 3 || r.0 == 4)
            .cloned()
            .collect();
        let (three, four) = ((3, 15000, vec![3; 60]), (4, 20000, vec![4; 60]));
        assert_eq!(
            lost,
            [three.clone(), four.clone(), three, four],
            "n−2 in 5 and 6, n−4 in 7 and 8, opened (the playout takes the first)"
        );
        assert!(sp.repaired.iter().all(|r| r.2 == vec![r.0 as u8; 60]));
    }
}
