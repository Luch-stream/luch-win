//! AirPlay devices as speakers of an in-step group (PROTOCOL.md 4k; luchd's airplay/group.rs).
//!
//! A group plays each sound frame at `pts + D` on its clock, every member at the same moment. An AirPlay device plays
//! each frame at the NTP time the syncs name, on our clock (`rtp::Clock`, the monotonic one): it is told that moment.
//! The group's sound (48 kHz float stereo, each frame with its pts as an `Instant`) is resampled here once to what
//! AirPlay takes (44.1 kHz 16-bit big-endian stereo) and goes to every AirPlay member with its delay: D plus the
//! member's offset. A change of either is the session's clean jump (`FLUSH`, then a marked sync).
//!
//! The device needs D to be at least `NEED_MS`: its shortest realtime buffer (`latencyMin`, 11025 frames: 250 ms)
//! and a margin for the capture and Wi-Fi. It says so to the group's policy as a receiver's `need_ms` does, so a
//! group with one rises to that.

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use super::session::{Ask, Auth, Chunk, Options, Session, Stats, Target};
use crate::tvs::show::Resampler;

/// What D must at least be for an AirPlay device: `latencyMin` (250 ms) and 50 ms for the capture and Wi-Fi.
pub const NEED_MS: f64 = 300.0;

type AskTx = mpsc::Sender<(Ask, oneshot::Sender<Result<Value, String>>)>;

/// An AirPlay device whose session runs for the group.
struct Speaker {
    id: String,
    name: String,
    pcm: mpsc::Sender<Chunk>,
    asks: AskTx,
    stats: Stats,
    done: oneshot::Receiver<String>,
    offset_ms: f64,
}

/// The group's AirPlay members, their sessions on a runtime of their own.
pub struct Speakers {
    rt: tokio::runtime::Runtime,
    members: Mutex<Vec<Speaker>>,
    /// The group's D for sound, in tenths of a ms (as `sync::header_units`).
    d: Arc<AtomicU16>,
    resampler: Mutex<Resampler>,
}

impl Speakers {
    pub fn new(d: Arc<AtomicU16>) -> Result<Arc<Speakers>, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("luch-airplay-group")
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Arc::new(Speakers {
            rt,
            members: Mutex::new(Vec::new()),
            d,
            resampler: Mutex::new(Resampler::default()),
        }))
    }

    /// Opens a session to `t` (its pairing `auth`) and adds it as the member `id`.
    pub fn open(
        &self,
        id: &str,
        t: &Target,
        auth: &Auth,
        offset_ms: f64,
    ) -> Result<(), super::session::Fail> {
        let s = self
            .rt
            .block_on(Session::start(t, auth, &Options::default()))?;
        self.add(id, &t.name, s, offset_ms);
        Ok(())
    }

    /// Runs `session` for the group: it plays what `feed` gives it until stopped, the device ends it, or the group
    /// stops.
    pub fn add(&self, id: &str, name: &str, session: Session, offset_ms: f64) {
        let (pcm, rx) = mpsc::channel(400);
        let (asks, arx) = mpsc::channel(8);
        let stats = Stats::default();
        let (done_tx, done) = oneshot::channel();
        let st = stats.clone();
        self.rt.spawn(async move {
            let why = session.run(rx, arx, st).await;
            let _ = done_tx.send(why);
        });
        self.members.lock().unwrap().push(Speaker {
            id: id.into(),
            name: name.into(),
            pcm,
            asks,
            stats,
            done,
            offset_ms,
        });
    }

    /// The members playing, by id.
    pub fn members(&self) -> Vec<String> {
        self.members
            .lock()
            .unwrap()
            .iter()
            .map(|m| m.id.clone())
            .collect()
    }

    /// What D must at least be while one plays.
    pub fn need_ms(&self) -> Option<f64> {
        (!self.members.lock().unwrap().is_empty()).then_some(NEED_MS)
    }

    /// The group's sound: 48 kHz float stereo whose first frame's pts is the moment `at`. Never waits: a member
    /// that cannot keep up loses the block.
    pub fn feed(&self, pcm: &[f32], at: Instant) {
        let members = self.members.lock().unwrap();
        if members.is_empty() {
            return;
        }
        let out = self.resampler.lock().unwrap().push(pcm);
        if out.is_empty() {
            return;
        }
        let mut be = Vec::with_capacity(out.len() * 2);
        for s in out {
            be.extend_from_slice(&s.to_be_bytes());
        }
        let d_ms = self.d.load(Ordering::Relaxed) as f64 / 10.0;
        for m in members.iter() {
            let delay = Duration::from_secs_f64((d_ms + m.offset_ms).max(0.0) / 1000.0);
            let _ = m.pcm.try_send(Chunk {
                pcm: be.clone(),
                at,
                delay: Some(delay),
            });
        }
    }

    /// A member's own correction (ms, added to D): a clean jump on it.
    pub fn set_offset(&self, id: &str, ms: f64) {
        if let Some(m) = self.members.lock().unwrap().iter_mut().find(|m| m.id == id) {
            m.offset_ms = ms;
        }
    }

    /// A Luch `volume` message to the member `id`; the volume after it.
    pub fn volume(&self, id: &str, v: Value) -> Option<Result<Value, String>> {
        let asks = self
            .members
            .lock()
            .unwrap()
            .iter()
            .find(|m| m.id == id)?
            .asks
            .clone();
        let (tx, rx) = oneshot::channel();
        Some(self.rt.block_on(async move {
            asks.send((Ask::Volume(v), tx))
                .await
                .map_err(|_| "it is gone".to_string())?;
            tokio::time::timeout(Duration::from_secs(5), rx)
                .await
                .map_err(|_| "no answer".to_string())?
                .map_err(|_| "it is gone".to_string())?
        }))
    }

    /// Stops the member `id`; `gone` tells it once its session ended.
    pub fn stop(&self, id: &str) {
        if let Some(m) = self.members.lock().unwrap().iter().find(|m| m.id == id) {
            let (tx, _) = oneshot::channel();
            let _ = m.asks.try_send((Ask::Stop, tx));
        }
    }

    /// The members whose session ended since last asked (stopped, closed on the device, or gone), each with why.
    pub fn gone(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        self.members
            .lock()
            .unwrap()
            .retain_mut(|m| match m.done.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => true,
                r => {
                    let why = r.unwrap_or_else(|_| "its session ended".into());
                    eprintln!("[luch-win] group: {} (AirPlay) left: {why}", m.name);
                    out.push((m.id.clone(), why));
                    false
                }
            });
        out
    }

    /// Each member's own numbers, for the group's stats.
    pub fn stats(&self) -> Vec<Value> {
        self.members
            .lock()
            .unwrap()
            .iter()
            .map(|m| {
                let mut v = json!({"id": m.id, "name": m.name, "offset_ms": m.offset_ms});
                if let Value::Object(s) = m.stats.lock().unwrap().clone() {
                    v.as_object_mut().unwrap().extend(s);
                }
                v
            })
            .collect()
    }

    /// Stops every member and waits (a moment) for their sessions to end: a `TEARDOWN` each.
    pub fn stop_all(&self) {
        let all: Vec<Speaker> = std::mem::take(&mut *self.members.lock().unwrap());
        self.rt.block_on(async move {
            for m in all {
                let (tx, rx) = oneshot::channel();
                if m.asks.send((Ask::Stop, tx)).await.is_ok() {
                    let _ = tokio::time::timeout(Duration::from_secs(3), rx).await;
                }
                let _ = tokio::time::timeout(Duration::from_secs(3), m.done).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        fake::{self, Fake},
        session::Proto,
    };
    use super::*;

    fn target(addr: std::net::SocketAddr) -> Target {
        Target {
            name: "Kitchen".into(),
            addr,
            local: None,
            proto: Proto::AirPlay2,
            flags: 0,
            password: false,
            auth_setup: false,
            features: 0,
            home_only: false,
            our_id: "02:00:00:00:00:01".into(),
            our_name: "Luch test".into(),
        }
    }

    /// 48 kHz float stereo, a 440 Hz tone.
    fn tone48(frames: usize, from: usize) -> Vec<f32> {
        (from..from + frames)
            .flat_map(|i| {
                let v = 0.03 * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48000.0).sin();
                [v, v]
            })
            .collect()
    }

    /// Two AirPlay speakers in a group: each plays every frame at its pts + D + its own offset; they ask for D of at
    /// least NEED_MS; a change of D is a clean jump; one that goes is told and the other plays on.
    #[test]
    fn airplay_speakers_play_each_frame_at_pts_plus_d_and_their_offset() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let cfg = || fake::Config {
            lose: None,
            ..Default::default()
        };
        let (a, b) = rt.block_on(async { (Fake::start(cfg()).await, Fake::start(cfg()).await) });
        let d = Arc::new(AtomicU16::new(3500)); // 350.0 ms, in tenths
        let sp = Speakers::new(d.clone()).unwrap();
        assert_eq!(sp.need_ms(), None, "no speaker, no need");
        for (id, f, offset) in [("airplay:a", &a, 0.0), ("airplay:b", &b, 40.0)] {
            if let Err(e) = sp.open(id, &target(f.addr), &Auth::None, offset) {
                panic!("{e}");
            }
        }
        assert_eq!(sp.members(), ["airplay:a", "airplay:b"]);
        assert_eq!(sp.need_ms(), Some(NEED_MS));
        let t0 = Instant::now();
        // 10 ms blocks, 1 s in all; D rises to 500 ms half way.
        for i in 0..100usize {
            if i == 50 {
                d.store(5000, Ordering::Relaxed);
            }
            sp.feed(
                &tone48(480, i * 480),
                t0 + Duration::from_millis(i as u64 * 10),
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        for f in [&a, &b] {
            for _ in 0..300 {
                let l = f.log.lock().unwrap();
                if l.audio.len() >= 120 && l.flushes.len() == 1 && l.syncs.len() >= 2 {
                    break;
                }
                drop(l);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        for (f, offset) in [(&a, 0u64), (&b, 40)] {
            let l = f.log.lock().unwrap();
            assert_eq!(l.bad_packets, 0);
            assert!(
                l.audio.len() >= 120 && l.syncs.len() >= 2,
                "{} packets, {} syncs",
                l.audio.len(),
                l.syncs.len()
            );
            assert_eq!(l.flushes.len(), 1, "the jump to the new D");
            let (rtp_first, _) = l.pcm();
            let jump = l.flushes[0]
                .split("rtptime=")
                .nth(1)
                .unwrap()
                .parse::<u32>()
                .unwrap()
                .wrapping_sub(rtp_first);
            for s in &l.syncs {
                let frame =
                    u32::from_be_bytes(s[4..8].try_into().unwrap()).wrapping_sub(rtp_first) as u64;
                let d = if frame >= jump as u64 { 500 } else { 350 };
                let want = t0
                    + Duration::from_secs_f64(frame as f64 / 44100.0)
                    + Duration::from_millis(d + offset);
                let got = l.instant_of(u64::from_be_bytes(s[8..16].try_into().unwrap()));
                let off = if got > want {
                    (got - want).as_secs_f64()
                } else {
                    -(want - got).as_secs_f64()
                } * 1000.0;
                assert!(
                    off.abs() < 2.0,
                    "frame {frame} (+{offset} ms): {off:.3} ms off"
                );
            }
        }
        // A new offset for one of them is its own jump.
        sp.set_offset("airplay:b", 60.0);
        // The first goes away (closed on the device): told once, the other plays on.
        sp.stop("airplay:a");
        let mut gone = Vec::new();
        for _ in 0..200 {
            gone.extend(sp.gone());
            if !gone.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(gone.len(), 1, "{gone:?}");
        assert_eq!(gone[0].0, "airplay:a");
        assert_eq!(sp.members(), ["airplay:b"]);
        assert!(sp.gone().is_empty());
        let st = sp.stats();
        assert_eq!(st[0]["id"], "airplay:b", "{st:?}");
        sp.stop_all();
        assert!(sp.members().is_empty());
    }
}
