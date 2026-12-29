//! This PC's screen as an endless MPEG-TS "video" over HTTP: the last way to show the screen on a TV that has only
//! DLNA (no Luch, Cast, AirPlay or Miracast). DLNA has no mirroring; its renderer is given this stream's link as if it
//! were a live channel (dlna.rs `play_live`), and it plays it the way it plays any network video: after filling its
//! buffer, which takes seconds whatever is sent. The stream is made for the least of that delay:
//!
//! - H.264 without B-frames at CBR (the encoder's low-latency mode, as for every other way), a keyframe every
//!   `GOP` and one at once when a renderer connects, so it starts on a picture and has to wait for nothing;
//! - every connection starts at a keyframe, right behind fresh PAT and PMT, so the first bytes it gets decode;
//! - each access unit and each AAC frame goes out muxed the moment it is made, as whole 188-byte TS packets, and the
//!   socket sends at once (no Nagle, no chunking, no length: the answer ends when the connection does);
//! - no seeking and no byte ranges are offered (`DLNA_LIVE`), so a renderer does not try to jump about in it.
//!
//! The muxer is the Miracast sink's (wfd/ts.rs, the AOSP layout every TV's demuxer is tested against). The PCR runs on
//! the capture's clock, `LEAD` behind the PTS.
//!
//! This is written to be carried to luchd and the Mac as it is: plain std threads and sockets, the picture and sound
//! fed in from whatever encodes them (`video`, `aac`), the keyframe asked through a callback. docs/other-tvs.md, "The
//! screen over DLNA", lists what each must do the same way.

use std::{
    io::{self, BufRead, BufReader, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
        Arc, Mutex,
    },
    time::Duration,
};

use super::wfd::{
    proto::{Codec, CHP},
    ts::{Mux, VideoInfo},
};

/// The stream's MIME type, in the DIDL-Lite's protocolInfo and the answer's Content-Type.
pub const MIME: &str = "video/mp2t";
/// `contentFeatures.dlna.org` of a live stream (DLNA 7.4.1.3.17): no seeking by time or bytes (OP=00), not
/// converted (CI=0), streaming transfer, background transfer and connection stall allowed, DLNA 1.5. No profile name
/// (DLNA.ORG_PN): a TV that checks it against its list refuses what it does not know, and ours has none that fits.
pub const DLNA_LIVE: &str =
    "DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";
/// Pictures a second: a TV's network player takes 30 everywhere; 60 doubles the bytes for a delay of seconds.
pub const FPS: u32 = 30;
/// The bitrate when none is chosen (kbit/s): what a TV's player takes over Wi-Fi with room to spare.
pub const KBPS: u32 = 8_000;
/// A keyframe at least this often: a renderer that connects again (many probe first, then play) waits no longer.
pub const GOP: Duration = Duration::from_secs(1);
/// How far each PTS is ahead of the PCR (µs). The sound's frames come out of the AAC encoder about 45 ms after the
/// picture of their moment, so their PTS stays ahead of the PCR the pictures move. It is all the time a TV that keeps
/// to the PCR has for the network and its decoders: at 200 ms the sound had about 150 ms left, less than a Wi-Fi's
/// stall, and ran dry (an LG crackled, silence included). 0.7 s is what FFmpeg's muxer gives (`max_delay`).
const LEAD_US: u64 = 700_000;
/// Where the stream's clock starts (µs): above zero, so the AAC encoder's priming before the first sample does not
/// wrap round.
const START_US: u64 = 1_000_000;
/// PAT and PMT at least this often, besides before every keyframe (H.222.0 recommends 100 ms).
const PSI_EVERY_US: u64 = 100_000;
/// Muxed pieces (an access unit, an AAC frame) a connection may have waiting: about 2 s of picture and sound. A
/// renderer further behind starts again at the next keyframe.
const QUEUE: usize = 128;

/// The numbers of the stream, for the log.
#[derive(Default, Debug)]
pub struct Counters {
    pub frames: AtomicU64,
    pub idr: AtomicU64,
    pub audio: AtomicU64,
    pub bytes: AtomicU64,
    /// Connections from the TV (a probe counts).
    pub joined: AtomicU64,
    /// Times a connection fell behind and started again at a keyframe.
    pub behind: AtomicU64,
}

struct Client {
    tx: SyncSender<Arc<Vec<u8>>>,
    /// It has had its keyframe: everything goes to it from now on.
    joined: bool,
}

struct State {
    mux: Mux,
    /// The capture time of the first thing muxed: the stream's clock starts there (`START_US`).
    base: Option<u64>,
    /// The latest PCR sent (µs on the stream's clock): it never goes back.
    pcr: u64,
    psi: Option<u64>,
    clients: Vec<Client>,
    out: Vec<u8>,
}

/// The stream: what is muxed goes to every connection that has had its keyframe.
pub struct Live {
    audio: bool,
    keyframe: Box<dyn Fn() + Send + Sync>,
    st: Mutex<State>,
    pub counters: Counters,
}

impl Live {
    /// A stream of H.264 (and AAC when `audio`); `keyframe` asks the picture for one.
    pub fn new(audio: bool, keyframe: Box<dyn Fn() + Send + Sync>) -> Live {
        let video = VideoInfo {
            codec: Codec::H264,
            profile: CHP,
            level: 42,
        };
        let mux = if audio {
            Mux::new(video, false).with_aac()
        } else {
            Mux::new(video, false)
        };
        Live {
            audio,
            keyframe,
            st: Mutex::new(State {
                mux,
                base: None,
                pcr: 0,
                psi: None,
                clients: Vec::new(),
                out: Vec::with_capacity(256 * 1024),
            }),
            counters: Counters::default(),
        }
    }

    /// A new connection: it gets everything from the next keyframe on, which is asked for now.
    pub fn join(&self) -> Receiver<Arc<Vec<u8>>> {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        self.st
            .lock()
            .unwrap()
            .clients
            .push(Client { tx, joined: false });
        self.counters.joined.fetch_add(1, Ordering::Relaxed);
        (self.keyframe)();
        rx
    }

    /// Connections open now.
    pub fn clients(&self) -> usize {
        self.st.lock().unwrap().clients.len()
    }

    /// `pts_us` (the capture's clock) on the stream's clock.
    fn time(st: &mut State, pts_us: u64) -> u64 {
        let base = *st.base.get_or_insert(pts_us);
        (pts_us as i64 - base as i64 + START_US as i64).max(0) as u64
    }

    /// PAT and PMT when due (`psi`: now in any case), then a PCR at `t` (or the last one, if `t` is behind it).
    fn timing(st: &mut State, t: u64, psi: bool) {
        if psi || st.psi.is_none_or(|p| t.saturating_sub(p) >= PSI_EVERY_US) {
            st.mux.tables(&mut st.out);
            st.psi = Some(t);
        }
        st.pcr = st.pcr.max(t);
        st.mux.pcr(st.pcr * 27, &mut st.out);
    }

    /// One encoded picture (Annex B), a keyframe with its parameter sets when `idr`, captured at `pts_us`.
    pub fn video(&self, au: &[u8], idr: bool, pts_us: u64) {
        let mut st = self.st.lock().unwrap();
        let st = &mut *st;
        let t = Self::time(st, pts_us);
        // A keyframe starts with the tables, so a connection that begins there has everything at once.
        Self::timing(st, t, idr);
        st.mux.video(au, (t + LEAD_US) * 9 / 100, &mut st.out);
        self.counters.frames.fetch_add(1, Ordering::Relaxed);
        if idr {
            self.counters.idr.fetch_add(1, Ordering::Relaxed);
        }
        self.send(st, idr);
    }

    /// One AAC-LC frame with its ADTS header, its first sample captured at `pts_us`.
    pub fn aac(&self, adts: &[u8], pts_us: u64) {
        if !self.audio {
            return;
        }
        let mut st = self.st.lock().unwrap();
        let st = &mut *st;
        let t = Self::time(st, pts_us);
        Self::timing(st, t, false);
        st.mux.aac(adts, (t + LEAD_US) * 9 / 100, &mut st.out);
        self.counters.audio.fetch_add(1, Ordering::Relaxed);
        self.send(st, false);
    }

    /// What was muxed, to every connection that has had a keyframe (`key`: this is one). One that is too far behind
    /// waits for the next keyframe; one that is gone is dropped.
    fn send(&self, st: &mut State, key: bool) {
        let bytes = Arc::new(std::mem::take(&mut st.out));
        st.out = Vec::with_capacity(bytes.len().max(4096));
        let mut behind = false;
        st.clients.retain_mut(|c| {
            // One still waiting for its keyframe (one that is gone is dropped at that keyframe).
            if !c.joined && !key {
                return true;
            }
            match c.tx.try_send(bytes.clone()) {
                Ok(()) => {
                    c.joined = true;
                    self.counters
                        .bytes
                        .fetch_add(bytes.len() as u64, Ordering::Relaxed);
                    true
                }
                Err(TrySendError::Full(_)) => {
                    c.joined = false;
                    behind = true;
                    true
                }
                Err(TrySendError::Disconnected(_)) => false,
            }
        });
        if behind {
            self.counters.behind.fetch_add(1, Ordering::Relaxed);
            (self.keyframe)();
        }
    }
}

/// The HTTP side: one link, `http://<this PC on the TV's network>:<port>/<token>/screen.ts`, answered only to the
/// TV's address. Every GET is a connection to the stream from its next keyframe; HEAD gets the headers alone.
pub struct Server {
    url: String,
    stop: Arc<AtomicBool>,
    /// GETs answered with the stream so far.
    pub fetches: Arc<AtomicU64>,
}

impl Server {
    /// Listens on `local` (this PC's address on the TV's network), any free port, for `tv` only.
    pub fn start(local: IpAddr, tv: IpAddr, live: Arc<Live>) -> io::Result<Server> {
        let l = TcpListener::bind(SocketAddr::new(local, 0))?;
        l.set_nonblocking(true)?;
        let token = crate::cast::token();
        let url = format!("http://{}/{token}/screen.ts", l.local_addr()?);
        let stop = Arc::new(AtomicBool::new(false));
        let fetches = Arc::new(AtomicU64::new(0));
        let (stop2, fetches2) = (stop.clone(), fetches.clone());
        std::thread::Builder::new()
            .name("luch-dlna-live".into())
            .spawn(move || {
                while !stop2.load(Ordering::Relaxed) {
                    match l.accept() {
                        Ok((s, from)) if from.ip() == tv => {
                            let (live, stop, fetches, token) =
                                (live.clone(), stop2.clone(), fetches2.clone(), token.clone());
                            let _ = std::thread::Builder::new()
                                .name("luch-dlna-conn".into())
                                .spawn(move || {
                                    let _ = serve(s, &token, &live, &stop, &fetches);
                                });
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(20))
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(20)),
                    }
                }
            })?;
        Ok(Server { url, stop, fetches })
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The answer's head: no length (the stream ends with the connection), no ranges, nothing cached; DLNA's transfer
/// mode always and its content features when asked.
pub fn head(features: bool) -> String {
    let mut h = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {MIME}\r\nCache-Control: no-cache, no-store\r\nPragma: no-cache\r\n\
         Accept-Ranges: none\r\ntransferMode.dlna.org: Streaming\r\n"
    );
    if features {
        h.push_str(&format!("contentFeatures.dlna.org: {DLNA_LIVE}\r\n"));
    }
    h.push_str("Connection: close\r\n\r\n");
    h
}

fn serve(
    s: TcpStream,
    token: &str,
    live: &Live,
    stop: &AtomicBool,
    fetches: &AtomicU64,
) -> io::Result<()> {
    s.set_nonblocking(false)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.set_nodelay(true)?;
    let mut rd = BufReader::new(s.try_clone()?);
    let mut wr = s;
    let mut request = String::new();
    rd.read_line(&mut request)?;
    let mut features = false;
    loop {
        let mut line = String::new();
        if rd.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("getcontentFeatures.dlna.org") && v.trim() == "1" {
                features = true;
            }
        }
    }
    let mut parts = request.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let ours = path.trim_start_matches('/').split('/').next() == Some(token);
    if !ours || !matches!(method, "GET" | "HEAD") {
        return wr.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    }
    wr.write_all(head(features).as_bytes())?;
    if method == "HEAD" {
        return Ok(());
    }
    fetches.fetch_add(1, Ordering::Relaxed);
    let rx = live.join();
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(b) => wr.write_all(&b)?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::tvs::{
        show::Synthetic,
        wfd::ts::{AUDIO_PID, PAT_PID, PCR_PID, PMT_PID, TS, VIDEO_PID},
    };

    /// One TS packet read back: its PID, whether a PES or section starts in it, its payload, and its PCR (27 MHz).
    pub struct Packet<'a> {
        pub pid: u16,
        pub start: bool,
        pub payload: &'a [u8],
        pub pcr: Option<u64>,
    }

    pub fn packets(b: &[u8]) -> Vec<Packet<'_>> {
        assert_eq!(b.len() % TS, 0, "whole packets only");
        b.as_chunks::<TS>()
            .0
            .iter()
            .map(|p| {
                assert_eq!(p[0], 0x47, "sync byte");
                let afc = (p[3] >> 4) & 3;
                let mut at = 4;
                let mut pcr = None;
                if afc & 2 != 0 {
                    let len = p[4] as usize;
                    if len > 0 && p[5] & 0x10 != 0 {
                        let b = &p[6..12];
                        let base = (b[0] as u64) << 25
                            | (b[1] as u64) << 17
                            | (b[2] as u64) << 9
                            | (b[3] as u64) << 1
                            | (b[4] as u64) >> 7;
                        let ext = ((b[4] as u64 & 1) << 8) | b[5] as u64;
                        pcr = Some(base * 300 + ext);
                    }
                    at = 5 + len;
                }
                Packet {
                    pid: ((p[1] as u16 & 0x1f) << 8) | p[2] as u16,
                    start: p[1] & 0x40 != 0,
                    payload: if afc & 1 != 0 { &p[at..] } else { &[] },
                    pcr,
                }
            })
            .collect()
    }

    /// The PES (header and all) that start on `pid`, put back together.
    pub fn pes(b: &[u8], pid: u16) -> Vec<Vec<u8>> {
        let mut out: Vec<Vec<u8>> = Vec::new();
        for p in packets(b).into_iter().filter(|p| p.pid == pid) {
            if p.start {
                out.push(p.payload.to_vec());
            } else if let Some(last) = out.last_mut() {
                last.extend_from_slice(p.payload);
            }
        }
        out
    }

    /// The NAL unit types of an Annex B access unit (the PES's payload after its header).
    pub fn nal_types(pes: &[u8]) -> Vec<u8> {
        let es = &pes[9 + pes[8] as usize..];
        let mut types = Vec::new();
        let mut i = 0;
        while i + 3 < es.len() {
            if es[i] == 0 && es[i + 1] == 0 && es[i + 2] == 1 {
                types.push(es[i + 3] & 0x1f);
                i += 3;
            }
            i += 1;
        }
        types
    }

    /// The PTS of a PES (90 kHz).
    pub fn pts(pes: &[u8]) -> u64 {
        let b = &pes[9..14];
        ((b[0] as u64 >> 1) & 7) << 30
            | (b[1] as u64) << 22
            | (b[2] as u64 >> 1) << 15
            | (b[3] as u64) << 7
            | b[4] as u64 >> 1
    }

    fn drain(rx: &Receiver<Arc<Vec<u8>>>) -> Vec<u8> {
        let mut all = Vec::new();
        while let Ok(b) = rx.try_recv() {
            all.extend_from_slice(&b);
        }
        all
    }

    /// A connection that comes mid-stream asks for a keyframe and gets nothing before it: its first packets are
    /// PAT, PMT, the PCR, then the keyframe with its SPS and PPS; sound before that keyframe is not sent to it.
    #[test]
    fn a_connection_starts_at_tables_and_a_keyframe() {
        let asked = Arc::new(AtomicU64::new(0));
        let a = asked.clone();
        let live = Live::new(
            true,
            Box::new(move || {
                a.fetch_add(1, Ordering::Relaxed);
            }),
        );
        live.video(&Synthetic::au(0, true), true, 5_000_000);
        live.video(&Synthetic::au(1, false), false, 5_033_333);
        let rx = live.join();
        assert_eq!(asked.load(Ordering::Relaxed), 1, "a keyframe is asked for");
        live.video(&Synthetic::au(2, false), false, 5_066_666);
        live.aac(&[0xff, 0xf1, 0x50, 0x80, 0x02, 0x1f, 0xfc], 5_050_000);
        assert!(drain(&rx).is_empty(), "nothing before the keyframe");
        live.video(&Synthetic::au(3, true), true, 5_100_000);
        live.aac(&[0xff, 0xf1, 0x50, 0x80, 0x02, 0x1f, 0xfc], 5_090_000);
        live.video(&Synthetic::au(4, false), false, 5_133_333);
        let got = drain(&rx);
        let p = packets(&got);
        assert_eq!(
            p.iter().take(3).map(|p| p.pid).collect::<Vec<_>>(),
            [PAT_PID, PMT_PID, PCR_PID]
        );
        assert!(p[2].pcr.is_some());
        let video = pes(&got, VIDEO_PID);
        assert_eq!(video.len(), 2);
        let first = nal_types(&video[0]);
        assert!(
            first.contains(&7) && first.contains(&8) && first.contains(&5),
            "{first:?}"
        );
        assert_eq!(pes(&got, AUDIO_PID).len(), 1);
        // The PMT names H.264 and AAC in ADTS.
        let pmt = p[1].payload;
        assert!(
            pmt.windows(3).any(|w| w == [0x1b, 0xf0, 0x11]),
            "{pmt:02x?}"
        );
        assert!(
            pmt.windows(3).any(|w| w == [0x0f, 0xf1, 0x00]),
            "{pmt:02x?}"
        );
    }

    /// The clock: PTS step with the capture times and stay `LEAD` ahead of the PCR, which never goes back even when
    /// the sound comes later than the picture of its moment.
    #[test]
    fn pts_follow_the_capture_and_the_pcr_never_goes_back() {
        let live = Live::new(true, Box::new(|| {}));
        let rx = live.join();
        let mut pcrs = Vec::new();
        let mut all = Vec::new();
        for n in 0..30u64 {
            let at = 7_000_000 + n * 33_333;
            live.video(&Synthetic::au(n, n == 0), n == 0, at);
            // AAC comes out ~45 ms after the picture of its moment.
            if n >= 2 {
                live.aac(&[0xff, 0xf1, 0x50, 0x80, 0x02, 0x1f, 0xfc], at - 45_000);
            }
            let b = drain(&rx);
            pcrs.extend(packets(&b).iter().filter_map(|p| p.pcr));
            all.extend(b);
        }
        assert!(pcrs.windows(2).all(|w| w[1] >= w[0]), "{pcrs:?}");
        let video = pes(&all, VIDEO_PID);
        assert_eq!(video.len(), 30);
        let first = pts(&video[0]);
        assert_eq!(first, (START_US + LEAD_US) * 9 / 100);
        assert!(
            (8_999..=9_000).contains(&(pts(&video[3]) - first)),
            "100 ms later"
        );
        // Every PES's PTS is ahead of the PCR sent before it, the sound's too.
        let mut pcr = 0;
        for p in packets(&all) {
            if let Some(c) = p.pcr {
                pcr = c;
            }
            if p.start && (p.pid == VIDEO_PID || p.pid == AUDIO_PID) {
                assert!(pts(p.payload) * 300 > pcr, "{} {pcr}", pts(p.payload));
            }
        }
        assert_eq!(pes(&all, AUDIO_PID).len(), 28);
    }

    /// A connection that stops reading falls behind: it is dropped back to wait for a keyframe (asked for) and
    /// starts there again, with fresh tables.
    #[test]
    fn a_connection_that_falls_behind_starts_again_at_a_keyframe() {
        let asked = Arc::new(AtomicU64::new(0));
        let a = asked.clone();
        let live = Live::new(
            false,
            Box::new(move || {
                a.fetch_add(1, Ordering::Relaxed);
            }),
        );
        let rx = live.join();
        for n in 0..(QUEUE as u64 + 10) {
            live.video(&Synthetic::au(n, n == 0), n == 0, n * 33_333);
        }
        assert!(asked.load(Ordering::Relaxed) >= 2);
        assert!(live.counters.behind.load(Ordering::Relaxed) >= 1);
        let _ = drain(&rx);
        live.video(&Synthetic::au(500, false), false, 20_000_000);
        assert!(drain(&rx).is_empty(), "nothing until the keyframe");
        live.video(&Synthetic::au(501, true), true, 20_033_333);
        let got = drain(&rx);
        assert_eq!(packets(&got)[0].pid, PAT_PID);
        assert!(nal_types(&pes(&got, VIDEO_PID)[0]).contains(&5));
        // A connection that is gone is dropped at the next send.
        drop(rx);
        live.video(&Synthetic::au(502, false), false, 20_066_666);
        assert_eq!(live.clients(), 0);
    }

    fn get(url: &str, extra: &str, want: usize) -> (String, Vec<u8>) {
        use std::io::Read;
        let (_, host, port, path) = crate::relay::split_url(url).unwrap();
        let mut s = TcpStream::connect((host.as_str(), port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        write!(
            s,
            "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\n{extra}\r\n"
        )
        .unwrap();
        let mut all = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let end = all.windows(4).position(|w| w == b"\r\n\r\n");
            if end.is_some_and(|e| all.len() - e - 4 >= want) {
                break;
            }
            match s.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => all.extend_from_slice(&buf[..n]),
            }
        }
        let e = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (
            String::from_utf8_lossy(&all[..e + 4]).into_owned(),
            all[e + 4..].to_vec(),
        )
    }

    /// The link answers as a live DLNA stream: 200, video/mp2t, no length and no ranges, the content features asked
    /// for (no seeking), and then the stream from a keyframe; another path is 404, HEAD has the head alone.
    #[test]
    fn the_link_answers_as_a_live_stream() {
        let lo = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        let live = Arc::new(Live::new(false, Box::new(|| {})));
        let srv = Server::start(lo, lo, live.clone()).unwrap();
        let feed = {
            let live = live.clone();
            std::thread::spawn(move || {
                for n in 0..120u64 {
                    live.video(&Synthetic::au(n, n % 10 == 0), n % 10 == 0, n * 33_333);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        let (head, body) = get(
            srv.url(),
            "getcontentFeatures.dlna.org: 1\r\ntransferMode.dlna.org: Streaming\r\nRange: bytes=0-\r\n",
            4 * TS,
        );
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.contains("Content-Type: video/mp2t\r\n"), "{head}");
        assert!(
            !head.to_ascii_lowercase().contains("content-length"),
            "{head}"
        );
        assert!(head.contains(&format!("contentFeatures.dlna.org: {DLNA_LIVE}\r\n")));
        assert!(head.contains("DLNA.ORG_OP=00"));
        assert!(head.contains("transferMode.dlna.org: Streaming\r\n"));
        let whole = &body[..body.len() / TS * TS];
        assert_eq!(packets(whole)[0].pid, PAT_PID);
        assert!(srv.fetches.load(Ordering::Relaxed) >= 1);
        let (_, host, port, _) = crate::relay::split_url(srv.url()).unwrap();
        let (head, _) = get(&format!("http://{host}:{port}/nope/screen.ts"), "", 0);
        assert!(head.starts_with("HTTP/1.1 404"), "{head}");
        feed.join().unwrap();
    }
}
