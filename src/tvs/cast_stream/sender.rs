//! One Cast Streaming stream on its way out (Open Screen's `SenderImpl`, cut to what a mirroring sender needs): each
//! frame gets the next frame id, is encrypted and sent at once, and stays in a bounded ring until the receiver ACKs it.
//! What the receiver NACKs is sent again (not before a round trip since its last send, counted from when it went on the
//! wire: the NACK may predate it); when
//! it seems not to know of the newest frame, its last packet is sent again (a "kickstart"). A frame that would put too
//! much in flight (more than 120 frame ids, or more media than the playout delay can wait for) is dropped, and the
//! picture then waits for a key frame, which is asked for at once. Sender Reports go out every 500 ms, and the
//! Receiver Reports' answers to them give the round trip.
//!
//! The receiver plays a frame at its capture time plus the playout delay: the RTP timestamp comes from the frame's pts
//! and the Sender Report ties that to this computer's clock as of capture, so the delay counts from the capture.

use std::{
    collections::VecDeque,
    net::UdpSocket,
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant, SystemTime},
};

use serde_json::{json, Value};

use super::{crypto::FrameCipher, rtcp, rtp};

/// The most frame ids between the receiver's checkpoint and the newest frame (`kMaxUnackedFrames`): its feedback
/// names frames by their low 8 bits.
pub const MAX_UNACKED: i64 = 120;
/// The least media in flight before frames are dropped (Open Screen's `kMinSenderInFlight`, 4.9 frames at 60 fps).
const MIN_IN_FLIGHT: Duration = Duration::from_micros(81_667);
/// A frame counts at most this long in flight: a still screen sends no frames for seconds.
const MAX_FRAME_DURATION: Duration = Duration::from_millis(100);
pub const REPORT_EVERY: Duration = Duration::from_millis(500);
/// PLIs keep coming until a key frame arrives; one in flight answers them unless it is this old.
const KEY_IN_FLIGHT: Duration = Duration::from_millis(500);
/// Packets per burst before a short pause, so a big key frame does not overflow the Wi-Fi queue (as mirror.rs).
const BURST: usize = 16;
const BURST_GAP: Duration = Duration::from_micros(250);

/// How one stream is set up, from the OFFER.
pub struct Config {
    pub ssrc: u32,
    pub payload_type: u8,
    pub clock: u32,
    /// Video frames depend on the one before; sound frames are each a key frame.
    pub video: bool,
    pub key: [u8; 16],
    pub mask: [u8; 16],
    pub delay_ms: u16,
}

struct Slot {
    frame: rtp::Frame,
    id: i64,
    /// Capture time on this computer's clock.
    at: Instant,
    /// When each packet was last sent.
    sent: Vec<Option<Instant>>,
    first_sent: Instant,
    /// How long it plays until the next frame (clamped): its share of the media in flight.
    duration: Duration,
}

/// Running numbers for `luchctl stats`.
#[derive(Default)]
struct Counts {
    frames: u64,
    retransmits: u64,
    kickstarts: u64,
    dropped: u64,
    plis: u64,
    /// From a frame's first send to its ACK, smoothed (ms).
    ack_lag_ms: f64,
}

/// The packet counters every packet moves on: sequence number, and the counts Sender Reports carry.
struct Wire {
    seq: u16,
    packets: u32,
    octets: u32,
}

impl Wire {
    fn packet(&mut self, cfg: &Config, frame: &rtp::Frame, packet_id: u16) -> Vec<u8> {
        let p = frame.packet(packet_id, cfg.payload_type, cfg.ssrc, self.seq);
        self.seq = self.seq.wrapping_add(1);
        self.packets = self.packets.wrapping_add(1);
        // RFC 3550 counts payload octets only; the header is 19 bytes but for the rare delay extension.
        self.octets = self.octets.wrapping_add(p.len().saturating_sub(19) as u32);
        p
    }
}

struct State {
    cipher: FrameCipher,
    wire: Wire,
    next_id: i64,
    /// Every frame up to this one is complete at the receiver.
    checkpoint: i64,
    /// The newest frame the receiver has shown it knows of.
    known: i64,
    in_flight: VecDeque<Slot>,
    last_key: Option<(i64, Instant)>,
    /// Frames were dropped: deltas wait for the next key frame.
    want_key: bool,
    rtp_base: u32,
    /// The first frame's capture time and pts: the RTP clock's tie to this computer's.
    origin: Option<(Instant, u64)>,
    last_rtp: Option<(u32, Instant)>,
    /// The pts of the last frame sent, for sound's step from it.
    last_pts: Option<u64>,
    delay_ms: u16,
    /// A new playout delay to announce with the next frame.
    announce: u16,
    receiver_delay_ms: u16,
    /// Our recent Sender Reports: their ids (middle NTP bits) and when they went.
    reports: VecDeque<(u32, Instant)>,
    rtt: Option<Duration>,
    counts: Counts,
}

pub struct Stream {
    cfg: Config,
    sock: Arc<UdpSocket>,
    st: Mutex<State>,
    /// Asks the encoder for a key frame.
    keyframe: Box<dyn Fn() + Send + Sync>,
    /// For an AAC stream: the encoder the capture's PCM goes through first.
    aac: Option<Mutex<super::aac::Encoder>>,
}

/// What a step decided to put on the wire (sent once the lock is let go).
#[derive(Default)]
struct Out {
    packets: Vec<Vec<u8>>,
    ask_key: bool,
    /// A new frame among them: its packets count as sent once they are on the wire.
    fresh: Option<i64>,
}

/// A frame's packets not yet on the wire are "sent" this far ahead: a NACK for them waits.
const NOT_YET: Duration = Duration::from_secs(3600);

impl Stream {
    pub fn new(
        cfg: Config,
        sock: Arc<UdpSocket>,
        rtp_base: u32,
        keyframe: Box<dyn Fn() + Send + Sync>,
    ) -> Self {
        let st = State {
            cipher: FrameCipher::new(cfg.key, cfg.mask),
            wire: Wire {
                seq: rtp_base as u16,
                packets: 0,
                octets: 0,
            },
            next_id: 0,
            checkpoint: -1,
            known: -1,
            in_flight: VecDeque::new(),
            last_key: None,
            want_key: cfg.video,
            rtp_base,
            origin: None,
            last_rtp: None,
            last_pts: None,
            delay_ms: cfg.delay_ms,
            announce: 0,
            receiver_delay_ms: 0,
            reports: VecDeque::new(),
            rtt: None,
            counts: Counts::default(),
        };
        Stream {
            cfg,
            sock,
            st: Mutex::new(st),
            keyframe,
            aac: None,
        }
    }

    /// A stream of AAC, encoded here from the PCM `send_frame` is given.
    pub fn with_aac(self, e: super::aac::Encoder) -> Self {
        Stream {
            aac: Some(Mutex::new(e)),
            ..self
        }
    }

    /// The UDP socket the stream goes out of (shared by the session's streams).
    #[cfg(test)]
    pub fn socket(&self) -> &UdpSocket {
        &self.sock
    }

    /// Sends one encoded frame captured at `captured` with pts `pts_us`; `key` for an IDR (sound frames always are).
    /// An AAC stream takes PCM instead (48 kHz stereo, 16-bit), and sends the frames it makes of it.
    pub fn send_frame(&self, data: &[u8], key: bool, pts_us: u64, captured: Instant) {
        if let Some(e) = &self.aac {
            let frames = e.lock().unwrap().push(data, pts_us, captured);
            for (f, pts, at) in frames {
                let out = self
                    .st
                    .lock()
                    .unwrap()
                    .enqueue(&self.cfg, &f, true, pts, at);
                self.put(out);
            }
            return;
        }
        let out = self.st.lock().unwrap().enqueue(
            &self.cfg,
            data,
            key || !self.cfg.video,
            pts_us,
            captured,
        );
        self.put(out);
    }

    /// Plays from the next frame on `ms` after capture (the adaptive-latency extension).
    pub fn set_delay(&self, ms: u16) {
        let mut s = self.st.lock().unwrap();
        s.delay_ms = ms;
        s.announce = ms.max(1);
    }

    pub fn delay_ms(&self) -> u16 {
        self.st.lock().unwrap().delay_ms
    }

    /// The receiver's RTCP, arrived at `now`.
    pub fn on_rtcp(&self, items: &[rtcp::Item], now: Instant) {
        let out = self.st.lock().unwrap().feedback(&self.cfg, items, now);
        self.put(out);
    }

    /// Due Sender Reports and kickstarts; called every few ms.
    pub fn tick(&self, now: Instant) {
        let out = self.st.lock().unwrap().tick(&self.cfg, now);
        self.put(out);
    }

    fn put(&self, out: Out) {
        if out.ask_key {
            (self.keyframe)();
        }
        for (i, p) in out.packets.iter().enumerate() {
            if i > 0 && i % BURST == 0 {
                std::thread::sleep(BURST_GAP);
            }
            // A lost datagram comes back through the receiver's NACK.
            let _ = self.sock.send(p);
        }
        if let Some(id) = out.fresh {
            let now = Instant::now();
            let mut st = self.st.lock().unwrap();
            if let Some(s) = st.in_flight.iter_mut().find(|s| s.id == id) {
                for t in s.sent.iter_mut().filter(|t| t.is_some_and(|t| t > now)) {
                    *t = Some(now);
                }
            }
        }
    }

    pub fn stats(&self) -> Value {
        let s = self.st.lock().unwrap();
        let c = &s.counts;
        let ms = |d: Duration| (d.as_secs_f64() * 10_000.0).round() / 10.0;
        json!({"frames": c.frames, "in_flight": s.in_flight.len(), "delay_ms": s.delay_ms,
               "receiver_delay_ms": s.receiver_delay_ms, "rtt_ms": s.rtt.map(ms),
               "retransmits": c.retransmits, "kickstarts": c.kickstarts, "dropped": c.dropped, "plis": c.plis,
               "ack_lag_ms": (c.ack_lag_ms * 10.0).round() / 10.0})
    }
}

impl State {
    fn enqueue(
        &mut self,
        cfg: &Config,
        data: &[u8],
        key: bool,
        pts_us: u64,
        captured: Instant,
    ) -> Out {
        let mut out = Out::default();
        if self.want_key && !key {
            self.counts.dropped += 1;
            return out;
        }
        let (t0, p0) = *self.origin.get_or_insert((captured, pts_us));
        let at = t0 + Duration::from_micros(pts_us.saturating_sub(p0));
        // Rounded: a sound frame's pts in whole µs still lands on its exact sample.
        let ticks = ((pts_us as u128 * cfg.clock as u128 + 500_000) / 1_000_000) as u32;
        let mut rtp_ts = self.rtp_base.wrapping_add(ticks);
        // Sound steps from the frame before it: rounded from the start, a pts in whole µs lands a sample early or
        // late whenever the start sits half a sample off the grid (AAC's 1024 became 1023 or 1025). Pictures keep
        // the time from the start, as a frame-to-frame sum would drift from the sound.
        if !cfg.video {
            if let (Some((last, _)), Some(lp)) = (self.last_rtp, self.last_pts) {
                if pts_us > lp && pts_us - lp < 1_000_000 {
                    let step = ((pts_us - lp) as u128 * cfg.clock as u128 + 500_000) / 1_000_000;
                    rtp_ts = last.wrapping_add(step as u32);
                }
            }
        }
        if let Some((last, _)) = self.last_rtp {
            if (rtp_ts.wrapping_sub(last) as i32) <= 0 {
                rtp_ts = last.wrapping_add(1);
            }
        }
        // Too much in flight: the receiver could not play it in time anyway.
        let gap = self
            .in_flight
            .back()
            .map(|b| at.saturating_duration_since(b.at))
            .unwrap_or_default();
        let queued: Duration = self.in_flight.iter().map(|s| s.duration).sum::<Duration>()
            + gap.min(MAX_FRAME_DURATION);
        if self.next_id - self.checkpoint > MAX_UNACKED || queued > self.max_in_flight(cfg) {
            self.counts.dropped += 1;
            if cfg.video {
                self.want_key = true;
                out.ask_key = true;
            }
            return out;
        }
        if let Some(b) = self.in_flight.back_mut() {
            b.duration = gap.min(MAX_FRAME_DURATION);
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut payload = data.to_vec();
        self.cipher.apply(id as u32, &mut payload);
        let frame = rtp::Frame {
            id: id as u32,
            referenced: if key { id as u32 } else { (id - 1) as u32 },
            key,
            rtp_timestamp: rtp_ts,
            new_delay_ms: std::mem::take(&mut self.announce),
            data: payload,
        };
        if frame.packets() > rtp::MAX_PACKETS {
            self.counts.dropped += 1;
            return out;
        }
        let now = Instant::now();
        if key {
            self.want_key = false;
            self.last_key = Some((id, now));
        }
        self.last_rtp = Some((rtp_ts, at));
        self.last_pts = Some(pts_us);
        self.counts.frames += 1;
        // Before the first answer the receiver needs a report to place frames in time: send one right away.
        if self.rtt.is_none()
            && self
                .reports
                .back()
                .is_none_or(|(_, t)| now - *t > Duration::from_millis(100))
        {
            out.packets.push(self.report(cfg, now));
        }
        let n = frame.packets();
        for p in 0..n {
            out.packets.push(self.wire.packet(cfg, &frame, p as u16));
        }
        out.fresh = Some(id);
        self.in_flight.push_back(Slot {
            frame,
            id,
            at,
            sent: vec![Some(now + NOT_YET); n],
            first_sent: now,
            duration: Duration::ZERO,
        });
        out
    }

    /// Open Screen's window: twice the round trip, at least MIN_IN_FLIGHT, at most two thirds of the playout delay (a
    /// retransmission then still has a third). Sound decodes frame by frame and may keep the whole delay in flight.
    fn max_in_flight(&self, cfg: &Config) -> Duration {
        let delay = Duration::from_millis(self.delay_ms as u64);
        if !cfg.video {
            return delay.max(MIN_IN_FLIGHT);
        }
        let cap = (delay * 2 / 3).max(MIN_IN_FLIGHT);
        (self.rtt.unwrap_or_default() * 2).clamp(MIN_IN_FLIGHT, cap)
    }

    /// A Sender Report for now: the newest frame's timestamp moved on to now along the capture clock.
    fn report(&mut self, cfg: &Config, now: Instant) -> Vec<u8> {
        let rtp_now = match self.last_rtp {
            Some((ts, at)) => {
                let ahead = now.saturating_duration_since(at).as_micros() as u64 * cfg.clock as u64
                    / 1_000_000;
                ts.wrapping_add(ahead as u32)
            }
            None => self.rtp_base,
        };
        let ntp = rtcp::ntp(SystemTime::now());
        self.reports.push_back((rtcp::report_id(ntp), now));
        if self.reports.len() > 8 {
            self.reports.pop_front();
        }
        rtcp::sender_report(cfg.ssrc, ntp, rtp_now, self.wire.packets, self.wire.octets).to_vec()
    }

    fn acked(&mut self, id: i64, now: Instant) {
        if let Some(i) = self.in_flight.iter().position(|s| s.id == id) {
            let s = self.in_flight.remove(i).unwrap();
            let lag = now.saturating_duration_since(s.first_sent).as_secs_f64() * 1000.0;
            let c = &mut self.counts;
            c.ack_lag_ms = if c.ack_lag_ms == 0.0 {
                lag
            } else {
                c.ack_lag_ms * 0.9 + lag * 0.1
            };
        }
    }

    fn feedback(&mut self, cfg: &Config, items: &[rtcp::Item], now: Instant) -> Out {
        let mut out = Out::default();
        let newest = self.next_id - 1;
        for item in items.iter().filter(|i| i.for_stream(cfg.ssrc)) {
            match item {
                rtcp::Item::Report {
                    last_report, since, ..
                } => {
                    let Some((_, sent)) = self.reports.iter().find(|(id, _)| id == last_report)
                    else {
                        continue;
                    };
                    let m = rtcp::round_trip(*sent, now, *since)
                        .min(Duration::from_millis(self.delay_ms.max(1) as u64));
                    // Fast up, slow down, as Open Screen smooths it.
                    self.rtt = Some(match self.rtt {
                        None => m,
                        Some(e) if m > e => (e + m) / 2,
                        Some(e) => (e * 7 + m) / 8,
                    });
                }
                rtcp::Item::PictureLoss { .. } => {
                    self.counts.plis += 1;
                    let key_coming = self
                        .last_key
                        .is_some_and(|(id, t)| id > self.checkpoint && now - t < KEY_IN_FLIGHT);
                    if cfg.video && !key_coming {
                        out.ask_key = true;
                    }
                }
                rtcp::Item::Feedback {
                    checkpoint,
                    delay_ms,
                    nacks,
                    acks,
                    ..
                } => {
                    if newest < 0 {
                        continue;
                    }
                    self.receiver_delay_ms = *delay_ms;
                    let cp = rtcp::expand(*checkpoint, newest);
                    while self.checkpoint < cp {
                        self.checkpoint += 1;
                        let id = self.checkpoint;
                        self.acked(id, now);
                    }
                    self.known = self.known.max(cp);
                    for a in acks {
                        let id = cp + *a as i64;
                        if id <= newest {
                            self.acked(id, now);
                            self.known = self.known.max(id);
                        }
                    }
                    // A NACK may have crossed the packet on its way: not again within a round trip of its last send.
                    let recent = now.checked_sub(self.rtt.unwrap_or_default()).unwrap_or(now);
                    for n in nacks {
                        let Some(id) = rtcp::after(n.frame, cp).filter(|id| *id <= newest) else {
                            continue;
                        };
                        self.known = self.known.max(id);
                        let Some(i) = self.in_flight.iter().position(|s| s.id == id) else {
                            continue;
                        };
                        let last = (self.in_flight[i].sent.len() - 1) as u16;
                        let s = &mut self.in_flight[i];
                        for p in n.packets(last) {
                            if s.sent[p as usize].is_some_and(|t| t > recent) {
                                continue;
                            }
                            s.sent[p as usize] = Some(now);
                            out.packets.push(self.wire.packet(cfg, &s.frame, p));
                            self.counts.retransmits += 1;
                        }
                    }
                }
            }
        }
        out
    }

    fn tick(&mut self, cfg: &Config, now: Instant) -> Out {
        let mut out = Out::default();
        if self.last_rtp.is_some()
            && self
                .reports
                .back()
                .is_none_or(|(_, t)| now - *t >= REPORT_EVERY)
        {
            out.packets.push(self.report(cfg, now));
        }
        // The receiver may not know of the newest frame if all of it was lost: its last packet tells it.
        let newest = self.next_id - 1;
        if self.known < newest {
            let wait = (Duration::from_millis(self.delay_ms as u64) / 20)
                .max(self.rtt.unwrap_or_default() * 2);
            if let Some(s) = self.in_flight.iter_mut().find(|s| s.id == newest) {
                let last = s.sent.len() - 1;
                if s.sent[last].is_some_and(|t| now.saturating_duration_since(t) >= wait) {
                    s.sent[last] = Some(now);
                    out.packets
                        .push(self.wire.packet(cfg, &s.frame, last as u16));
                    self.counts.kickstarts += 1;
                }
            }
        }
        out
    }
}

/// Reads the receiver's RTCP on the session's socket and keeps the streams' clocks going, until every stream is gone.
pub fn spawn_reader(sock: Arc<UdpSocket>, streams: Vec<Weak<Stream>>) {
    let _ = sock.set_read_timeout(Some(Duration::from_millis(10)));
    std::thread::Builder::new()
        .name("luch-cast-rtcp".into())
        .spawn(move || {
            let mut buf = [0u8; 2048];
            loop {
                let live: Vec<Arc<Stream>> = streams.iter().filter_map(Weak::upgrade).collect();
                if live.is_empty() {
                    return;
                }
                // Timeouts, and the ICMP "unreachable" of a receiver gone: go on.
                if let Ok(n) = sock.recv(&mut buf) {
                    let items = rtcp::parse(&buf[..n]);
                    let now = Instant::now();
                    live.iter().for_each(|s| s.on_rtcp(&items, now));
                }
                let now = Instant::now();
                live.iter().for_each(|s| s.tick(now));
            }
        })
        .ok();
}

#[cfg(test)]
mod sound_time_tests {
    use super::*;

    /// AAC frames of 1024 samples whose pts, in whole µs, start half a sample off the 48 kHz grid: each is still
    /// exactly 1024 on from the one before (rounded from the start, some came 1023 or 1025 apart).
    #[test]
    fn sound_frames_are_their_samples_apart_wherever_the_start_falls() {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let cfg = || Config {
            ssrc: 1,
            payload_type: 127,
            clock: 48_000,
            video: false,
            key: [0; 16],
            mask: [0; 16],
            delay_ms: 10_000,
        };
        for start in [1_000_000_011u64, 1_000_000_073, 1_000_000_010] {
            let s = Stream::new(cfg(), sock.clone(), 0, Box::new(|| {}));
            let mut times = Vec::new();
            for k in 0..100u64 {
                let pts = start + k * 1024 * 1_000_000 / 48_000;
                let mut st = s.st.lock().unwrap();
                st.enqueue(&s.cfg, &[0; 8], true, pts, Instant::now());
                times.push(st.last_rtp.unwrap().0);
            }
            for w in times.windows(2) {
                assert_eq!(w[1].wrapping_sub(w[0]), 1024, "from {start}");
            }
        }
    }
}

/// A NACK that comes while a frame is still on its way out (the sending thread held up between taking the frame and
/// putting its packets on the wire, as on a busy machine) does not send it again: its round trip counts from the
/// send, not from when the frame was taken.
#[cfg(test)]
mod nack_tests {
    use super::*;

    #[test]
    fn a_frame_not_yet_on_the_wire_is_not_sent_again_on_a_nack() {
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
        let s = Stream::new(
            Config {
                ssrc: 1,
                payload_type: 96,
                clock: 90_000,
                video: true,
                key: [0; 16],
                mask: [0; 16],
                delay_ms: 400,
            },
            sock,
            0,
            Box::new(|| {}),
        );
        let t0 = Instant::now();
        let nack = |at: Instant| {
            let items = [rtcp::Item::Feedback {
                sender: 1,
                checkpoint: 0xff,
                delay_ms: 400,
                nacks: vec![rtcp::Nack {
                    frame: 0,
                    packet: rtcp::ALL_PACKETS,
                    more: 0,
                }],
                acks: vec![],
            }];
            s.st.lock()
                .unwrap()
                .feedback(&s.cfg, &items, at)
                .packets
                .len()
        };
        let out =
            s.st.lock()
                .unwrap()
                .enqueue(&s.cfg, &[7; 3000], true, 1_000_000, t0);
        // Held up: the NACK comes 50 ms on, before the packets went.
        assert_eq!(
            nack(t0 + Duration::from_millis(50)),
            0,
            "sent again before it went"
        );
        s.put(out);
        let sent = Instant::now();
        assert_eq!(
            nack(sent + Duration::from_millis(50)),
            3,
            "lost after it went: sent again"
        );
    }
}
