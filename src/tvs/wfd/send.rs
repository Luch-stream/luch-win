//! The stream to a Miracast sink: encoded pictures and PCM from the session's capture, muxed into MPEG-TS and sent as
//! RTP over UDP the moment they come, on the thread that made them (no queue, as for a Luch receiver).
//!
//! One clock times everything: the PCR is this process' monotonic clock, and each frame's capture time is put on it
//! once, at the first frame, so the PTS of picture and sound and the PCR all move together. A sink that honours PTS
//! shows a frame `lead` after its PCR; most sinks show pictures as they come and buffer a few frames, which is why the
//! session keeps 60 frames a second coming (mirror.rs repeats the last one on a still screen).
//!
//! The sender lives as long as the RTSP session: a capture started again behind it keeps the SSRC, the sequence
//! numbers and the continuity counters, so the sink sees one stream (Samsung ends a session whose stream starts over).

use std::{
    io,
    net::{SocketAddr, UdpSocket},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
    time::{Duration, Instant},
};

use serde_json::{json, Value};

use super::ts::{Mux, Rtp, VideoInfo, LPCM_BYTES, LPCM_SAMPLES, TS};

/// At most this long between two PCRs (H.222.0 allows 100 ms, WFD sinks lose their clock beyond 40).
pub const PCR_EVERY_US: u64 = 30_000;
/// At most this long between two PAT/PMT (D.4.2: 100 ms).
pub const PSI_EVERY_US: u64 = 80_000;
/// A frame whose capture time is this far off the stream's clock means the capture started again: the clock is put
/// on it anew instead of sending PTS that are seconds away.
const JUMP_US: u64 = 2_000_000;
/// Sound whose time drifts this far from its sample count is put back on its capture time.
const AUDIO_SLIP_US: u64 = 40_000;
/// RTP packets sent back to back before a short pause, so that an IDR does not overflow the Wi-Fi queue.
const BURST: usize = 16;
const BURST_GAP: Duration = Duration::from_micros(250);

/// The numbers of a session's stream, for `Stats`.
#[derive(Default)]
pub struct Counters {
    pub frames: AtomicU64,
    pub idr: AtomicU64,
    pub bytes: AtomicU64,
    pub nulls: AtomicU64,
    pub audio_pes: AtomicU64,
    pub resyncs: AtomicU64,
}

/// What the stream needs to know of the session.
#[derive(Clone, Copy, Debug)]
pub struct Knobs {
    pub video: VideoInfo,
    pub audio: bool,
    /// The sound goes as AAC through `aac` (a sink without LPCM), not as LPCM through `audio`.
    pub aac: bool,
    /// How far each PTS is ahead of the PCR (µs): the sink's buffer, for a sink that honours PTS.
    pub lead_us: u64,
    /// The least rate of the transport stream (kbit/s): a still screen is padded with null packets up to it.
    pub floor_kbps: u32,
}

struct State {
    mux: Mux,
    rtp: Rtp,
    /// Capture time + `offset` = our clock (µs since the sender opened, `Clock`).
    offset: Option<i64>,
    last_psi: Option<u64>,
    last_pcr: Option<u64>,
    /// The bytes sent since the last picture, and when that was: for the null padding.
    since_video: (u64, u64),
    /// PCM waiting to make a whole 10 ms PES, big-endian already.
    pcm: Vec<u8>,
    /// The sound's start on our clock (µs) and the samples sent since.
    audio: Option<(u64, u64)>,
    out: Vec<u8>,
}

/// The sender's clock, µs since it opened: the wall clock, or in a test one the test moves (`with_test_clock`), so
/// that the stream's timing rules are checked on the stream's own time, not on how a loaded machine runs the test.
enum Clock {
    Wall(Instant),
    #[cfg(test)]
    Test(std::sync::Arc<AtomicU64>),
}

pub struct Sender {
    sock: UdpSocket,
    knobs: Knobs,
    clock: Clock,
    st: Mutex<State>,
    pub counters: Counters,
    /// The sink's PAUSE: nothing goes out until its PLAY.
    paused: AtomicBool,
    /// After a PLAY: pictures wait for the keyframe asked for, as the sink has nothing to predict them from.
    need_idr: AtomicBool,
}

impl Sender {
    /// The socket the stream goes out of, bound before the session is agreed on: its port is in the answer to SETUP.
    pub fn socket(local: std::net::IpAddr) -> io::Result<UdpSocket> {
        use socket2::{Domain, Protocol, Socket, Type};
        let at = SocketAddr::new(local, 0);
        let s = Socket::new(Domain::for_address(at), Type::DGRAM, Some(Protocol::UDP))?;
        if at.is_ipv4() {
            s.set_tos_v4(40 << 2)?; // CS5: Wi-Fi's video queue (WMM), as for a Luch receiver
        }
        s.set_send_buffer_size(1 << 20)?;
        s.bind(&at.into())?;
        Ok(s.into())
    }

    /// A sender to the sink's RTP port; the socket is connected, so a sink that is gone shows as a send error.
    pub fn open(sock: UdpSocket, to: SocketAddr, knobs: Knobs) -> io::Result<Sender> {
        sock.connect(to)?;
        Ok(Sender {
            sock,
            knobs,
            clock: Clock::Wall(Instant::now()),
            st: Mutex::new(State {
                mux: if knobs.aac {
                    Mux::new(knobs.video, false).with_aac()
                } else {
                    Mux::new(knobs.video, knobs.audio)
                },
                rtp: Rtp {
                    ssrc: uuid::Uuid::new_v4().as_u128() as u32,
                    seq: uuid::Uuid::new_v4().as_u128() as u16,
                },
                offset: None,
                last_psi: None,
                last_pcr: None,
                since_video: (0, 0),
                pcm: Vec::with_capacity(LPCM_BYTES * 2),
                audio: None,
                out: Vec::with_capacity(256 * 1024),
            }),
            counters: Counters::default(),
            paused: AtomicBool::new(false),
            need_idr: AtomicBool::new(false),
        })
    }

    /// The sink paused the stream (RTSP PAUSE): the session stays, the media stops.
    pub fn pause(&self) {
        self.paused.store(true, Ordering::Relaxed);
    }

    /// The sink's PLAY after a PAUSE: the stream goes on from the next keyframe (the caller asks for one).
    pub fn resume(&self) {
        self.need_idr.store(true, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
    }

    /// Where AAC-LC frames go, ADTS header included, stamped with their capture time: the hook for an AAC
    /// encoder (none is built here yet; M4 then names AAC and the sink gets the picture only).
    #[allow(dead_code)]
    pub fn aac(&self, adts: &[u8], pts_us: u64) {
        if !self.knobs.aac || self.paused() {
            return;
        }
        let mut st = self.st.lock().unwrap();
        // Read under the lock: another thread's later time is never written before this one's (timing subtracts).
        let now = self.now();
        let st = &mut *st;
        let t = self.on_clock(st, pts_us, now);
        self.timing(st, now, false);
        st.mux
            .aac(adts, (t + self.knobs.lead_us) * 9 / 100, &mut st.out);
        self.counters.audio_pes.fetch_add(1, Ordering::Relaxed);
        self.flush(st, now);
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    fn now(&self) -> u64 {
        match &self.clock {
            Clock::Wall(epoch) => epoch.elapsed().as_micros() as u64,
            #[cfg(test)]
            Clock::Test(t) => t.load(Ordering::Relaxed),
        }
    }

    /// The same sender on a clock the test moves (µs, from 0), given back with it.
    #[cfg(test)]
    pub fn with_test_clock(mut self) -> (Sender, std::sync::Arc<AtomicU64>) {
        let t = std::sync::Arc::new(AtomicU64::new(0));
        self.clock = Clock::Test(t.clone());
        (self, t)
    }

    /// The capture time `pts` on our clock; the clock is set at the first frame and again after a jump.
    fn on_clock(&self, st: &mut State, pts: u64, now: u64) -> u64 {
        let at = |o: i64| pts as i64 + o;
        match st.offset {
            Some(o) if at(o).abs_diff(now as i64) < JUMP_US => at(o).max(0) as u64,
            Some(_) => {
                self.counters.resyncs.fetch_add(1, Ordering::Relaxed);
                st.audio = None;
                st.offset = Some(now as i64 - pts as i64);
                now
            }
            None => {
                st.offset = Some(now as i64 - pts as i64);
                now
            }
        }
    }

    /// A PCR and PAT/PMT when they are due (`pcr`: a PCR now in any case). PAT/PMT always come with a PCR, so a
    /// sink that joins on them has the clock at once.
    fn timing(&self, st: &mut State, now: u64, pcr: bool) {
        let psi = st.last_psi.is_none_or(|t| now - t >= PSI_EVERY_US);
        if pcr || psi || st.last_pcr.is_none_or(|t| now - t >= PCR_EVERY_US) {
            st.mux.pcr(now * 27, &mut st.out);
            st.last_pcr = Some(now);
        }
        if psi {
            st.mux.tables(&mut st.out);
            st.last_psi = Some(now);
        }
    }

    /// Sends what was muxed, as RTP stamped with the PCR's time.
    fn flush(&self, st: &mut State, now: u64) {
        let State { rtp, out, .. } = st;
        let ts90 = (now * 9 / 100) as u32;
        for (i, p) in rtp.packets(out, ts90).enumerate() {
            if i > 0 && i % BURST == 0 {
                std::thread::sleep(BURST_GAP);
            }
            // A lost datagram costs the sink a picture until the next IDR it asks for; the RTSP session notices a
            // sink that is gone.
            let _ = self.sock.send(&p);
        }
        self.counters
            .bytes
            .fetch_add(out.len() as u64, Ordering::Relaxed);
        st.since_video.1 += out.len() as u64;
        out.clear();
    }

    pub fn stats(&self) -> Value {
        let c = &self.counters;
        let n = |a: &AtomicU64| a.load(Ordering::Relaxed);
        json!({"frames": n(&c.frames), "idr": n(&c.idr), "bytes": n(&c.bytes), "nulls": n(&c.nulls),
               "audio_pes": n(&c.audio_pes), "resyncs": n(&c.resyncs)})
    }
}

impl crate::tvs::MediaSink for Sender {
    fn video(&self, au: &[u8], idr: bool, pts_us: u64) {
        if self.paused() || (!idr && self.need_idr.load(Ordering::Relaxed)) {
            return;
        }
        self.need_idr.store(false, Ordering::Relaxed);
        let mut st = self.st.lock().unwrap();
        // Read under the lock: another thread's later time is never written before this one's (timing subtracts).
        let now = self.now();
        let st = &mut *st;
        let t = self.on_clock(st, pts_us, now);
        // A keyframe starts with fresh tables, so a sink that just joined has everything in one burst.
        if idr {
            st.last_psi = None;
            self.counters.idr.fetch_add(1, Ordering::Relaxed);
        }
        self.timing(st, now, true);
        st.mux
            .video(au, (t + self.knobs.lead_us) * 9 / 100, &mut st.out);
        // Null packets up to the floor rate for the time since the last picture (at most two frames' worth).
        let (since, sent) = st.since_video;
        let dt = now.saturating_sub(since).min(33_333);
        let want = self.knobs.floor_kbps as u64 * dt / 8_000;
        let have = sent + st.out.len() as u64;
        if since > 0 && want > have {
            let n = ((want - have) / TS as u64) as usize;
            Mux::nulls(n, &mut st.out);
            self.counters.nulls.fetch_add(n as u64, Ordering::Relaxed);
        }
        self.flush(st, now);
        st.since_video = (now, 0);
        self.counters.frames.fetch_add(1, Ordering::Relaxed);
    }

    /// PCM as the capture gives it (48 kHz, stereo, 16-bit little-endian, any length): cut into 10 ms PES, each
    /// stamped from the samples sent so far, so the sound's PTS step exactly 900 ticks.
    fn audio(&self, pcm_le: &[u8], pts_us: u64) {
        if !self.knobs.audio || self.paused() {
            return;
        }
        let mut st = self.st.lock().unwrap();
        // Read under the lock: another thread's later time is never written before this one's (timing subtracts).
        let now = self.now();
        let st = &mut *st;
        // The time of the first sample still waiting in `pcm`.
        let waiting = (st.pcm.len() / 4) as u64 * 1_000_000 / 48_000;
        let t = self.on_clock(st, pts_us, now).saturating_sub(waiting);
        match st.audio {
            Some((start, samples))
                if (start + samples * 1_000 / 48).abs_diff(t) < AUDIO_SLIP_US => {}
            Some(_) => {
                self.counters.resyncs.fetch_add(1, Ordering::Relaxed);
                st.audio = Some((t, 0));
            }
            None => st.audio = Some((t, 0)),
        }
        st.pcm
            .extend(pcm_le.as_chunks::<2>().0.iter().flat_map(|s| [s[1], s[0]]));
        while st.pcm.len() >= LPCM_BYTES {
            let (start, samples) = st.audio.unwrap();
            let pts90 = (start + self.knobs.lead_us) * 9 / 100 + samples * 15 / 8;
            self.timing(st, now, false);
            let State { mux, pcm, out, .. } = st;
            mux.lpcm(&pcm[..LPCM_BYTES], pts90, out);
            pcm.drain(..LPCM_BYTES);
            st.audio = Some((start, samples + LPCM_SAMPLES as u64));
            self.counters.audio_pes.fetch_add(1, Ordering::Relaxed);
        }
        if !st.out.is_empty() {
            self.flush(st, now);
        }
    }
}
