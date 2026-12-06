//! A whole session against the fake receiver: pairing each way a device asks for it, the sound that arrives, the
//! syncs, the clock, a lost packet sent again, the volume, the end.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};

use super::{
    fake::{self, Fake},
    session::{self, Ask, Auth, Chunk, Fail, Options, Proto, Session, Target},
};

fn target(addr: std::net::SocketAddr, proto: Proto) -> Target {
    Target {
        name: "Fake speaker".into(),
        addr,
        local: None,
        proto,
        flags: 0,
        password: false,
        auth_setup: false,
        features: 0,
        home_only: false,
        our_id: "02:00:00:00:00:01".into(),
        our_name: "Luch test".into(),
    }
}

/// A 440 Hz tone at -30 dBFS, 16-bit big-endian stereo, `frames` long.
pub fn tone(frames: usize) -> Vec<u8> {
    let amp = 32767.0 * 10f64.powf(-30.0 / 20.0);
    let mut out = Vec::with_capacity(frames * 4);
    for i in 0..frames {
        let v = (amp * (2.0 * std::f64::consts::PI * 440.0 * i as f64 / 44100.0).sin()) as i16;
        out.extend_from_slice(&v.to_be_bytes());
        out.extend_from_slice(&v.to_be_bytes());
    }
    out
}

struct Playing {
    pcm: mpsc::Sender<Chunk>,
    asks: mpsc::Sender<(Ask, oneshot::Sender<Result<serde_json::Value, String>>)>,
    run: tokio::task::JoinHandle<String>,
    stats: session::Stats,
}

fn play(s: Session) -> Playing {
    let (pcm, rx) = mpsc::channel(256);
    let (asks, arx) = mpsc::channel(4);
    let stats = session::Stats::default();
    let run = tokio::spawn(s.run(rx, arx, stats.clone()));
    Playing {
        pcm,
        asks,
        run,
        stats,
    }
}

impl Playing {
    async fn feed(&self, pcm: &[u8]) {
        for c in pcm.chunks(441 * 4) {
            self.pcm
                .send(Chunk {
                    pcm: c.to_vec(),
                    at: Instant::now(),
                    delay: None,
                })
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    async fn ask(&self, a: Ask) -> Result<serde_json::Value, String> {
        let (tx, rx) = oneshot::channel();
        self.asks.send((a, tx)).await.unwrap();
        rx.await.unwrap()
    }
}

async fn until(f: &Fake, what: &str, ok: impl Fn(&fake::Log) -> bool) {
    for _ in 0..300 {
        if ok(&f.log.lock().unwrap()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "the fake never got {what}: {:?}",
        f.log.lock().unwrap().requests
    );
}

/// The PCM of the packets the fake opened, in order from the first.
fn heard(f: &Fake) -> Vec<u8> {
    f.log.lock().unwrap().pcm().1
}

fn must_fail(r: Result<Session, Fail>) -> Fail {
    match r {
        Ok(_) => panic!("the session started"),
        Err(e) => e,
    }
}

#[tokio::test]
async fn an_airplay_2_speaker_plays_the_tone_after_a_transient_pairing() {
    let f = Fake::start(fake::Config::default()).await;
    let o = Options {
        delay: Duration::from_millis(300),
        volume: Some(20.0),
    };
    let s = Session::start(&target(f.addr, Proto::AirPlay2), &Auth::None, &o)
        .await
        .ok()
        .unwrap();
    assert_eq!(s.how, "transient");
    let p = play(s);
    let t = tone(22050);
    p.feed(&t).await;
    // 22050 frames are 62 whole packets; the lost one (index 5) comes again.
    until(&f, "62 packets", |l| l.audio.len() >= 62).await;
    assert_eq!(heard(&f)[..62 * 1408], t[..62 * 1408]);
    assert_eq!(
        p.ask(Ask::Volume(serde_json::json!({"level": 40})))
            .await
            .unwrap()["level"],
        40
    );
    assert_eq!(p.ask(Ask::Stop).await.unwrap(), serde_json::json!({}));
    assert_eq!(p.run.await.unwrap(), "stopped");
    let l = f.log.lock().unwrap();
    assert_eq!(l.bad_packets, 0);
    assert_eq!(l.first_marker, Some(true));
    assert_eq!(l.resent.len(), 1, "the lost packet sent again");
    assert!(
        l.timing_answered >= 1,
        "the sender answers the device's clock requests"
    );
    assert!(
        l.event_answered,
        "the sender answers on the events connection"
    );
    assert_eq!(l.volumes, ["volume: -24.000000", "volume: -18.000000"]);
    assert!(l.teardown);
    // The first sync names the first frame sent and comes marked; the frame it names plays `delay` after it was heard.
    let s0 = l.syncs[0];
    assert_eq!(s0[0], 0x90);
    let first_rtp = l.pcm().0;
    assert_eq!(u32::from_be_bytes(s0[4..8].try_into().unwrap()), first_rtp);
    assert_eq!(
        u32::from_be_bytes(s0[16..20].try_into().unwrap()).wrapping_sub(first_rtp),
        (0.3f64 * 44100.0) as u32
    );
    let order: Vec<&str> = l
        .requests
        .iter()
        .map(|r| r.split(' ').next().unwrap())
        .collect();
    assert_eq!(
        order[..6],
        ["GET", "POST", "POST", "SETUP", "RECORD", "SETUP"],
        "{:?}",
        l.requests
    );
    let stream = l
        .setup_stream
        .as_ref()
        .unwrap()
        .get("streams")
        .unwrap()
        .as_array()
        .unwrap()[0]
        .clone();
    assert_eq!(
        stream.get("ct").and_then(super::plist::Plist::as_u64),
        Some(1)
    );
    assert_eq!(
        stream
            .get("audioFormat")
            .and_then(super::plist::Plist::as_u64),
        Some(0x800)
    );
    drop(l);
    let st = p.stats.lock().unwrap().clone();
    assert_eq!(st["airplay"]["proto"], "airplay2");
    assert_eq!(st["airplay"]["resent"], 1);
}

#[tokio::test]
async fn a_device_showing_a_code_pairs_once_and_lets_us_in_after() {
    let f = Fake::start(fake::Config {
        pairing: fake::Pairing::Code("4821".into()),
        ..Default::default()
    })
    .await;
    let t = target(f.addr, Proto::AirPlay2);
    let Fail::Code(pending) = must_fail(Session::start(&t, &Auth::None, &Options::default()).await)
    else {
        panic!("no code asked for");
    };
    assert!(f.log.lock().unwrap().pin_shown);
    let wrong = pending.finish("0000").await.unwrap_err();
    assert!(wrong.contains("wrong"), "{wrong}");
    let Fail::Code(pending) = must_fail(Session::start(&t, &Auth::None, &Options::default()).await)
    else {
        panic!("no code asked for");
    };
    let pairing = pending.finish("4821").await.unwrap();
    assert_eq!(pairing.their_id, f.id);
    let s = Session::start(&t, &Auth::Paired(pairing), &Options::default())
        .await
        .ok()
        .unwrap();
    assert_eq!(s.how, "paired");
    let p = play(s);
    p.feed(&tone(4410)).await;
    until(&f, "audio over a verified pairing", |l| l.audio.len() >= 12).await;
    assert_eq!(f.log.lock().unwrap().bad_packets, 0);
    p.ask(Ask::Stop).await.unwrap();
}

#[tokio::test]
async fn a_password_is_asked_for_and_pairs() {
    let f = Fake::start(fake::Config {
        pairing: fake::Pairing::Password("hunter2".into()),
        ..Default::default()
    })
    .await;
    let t = target(f.addr, Proto::AirPlay2);
    assert!(matches!(
        must_fail(Session::start(&t, &Auth::None, &Options::default()).await),
        Fail::Password
    ));
    assert!(session::pair_with_password(&t, "nope")
        .await
        .unwrap_err()
        .contains("wrong"));
    let pairing = session::pair_with_password(&t, "hunter2").await.unwrap();
    let s = Session::start(&t, &Auth::Paired(pairing), &Options::default()).await;
    assert!(s.is_ok());
}

#[tokio::test]
async fn refusals_and_a_busy_device_are_told_in_words() {
    let f = Fake::start(fake::Config {
        pairing: fake::Pairing::Refuse,
        ..Default::default()
    })
    .await;
    let e = must_fail(
        Session::start(
            &target(f.addr, Proto::AirPlay2),
            &Auth::None,
            &Options::default(),
        )
        .await,
    );
    assert!(matches!(e, Fail::Refused(_)));
    assert!(e.to_string().contains("Anyone on the Same Network"), "{e}");
    let f = Fake::start(fake::Config {
        busy: true,
        ..Default::default()
    })
    .await;
    let e = must_fail(
        Session::start(
            &target(f.addr, Proto::AirPlay2),
            &Auth::None,
            &Options::default(),
        )
        .await,
    );
    assert_eq!(e.to_string(), "it is busy playing for another device");
}

#[tokio::test]
async fn an_airplay_1_speaker_with_a_password_plays_plain_pcm() {
    let f = Fake::start(fake::Config {
        raop: true,
        raop_password: Some("pw".into()),
        ..Default::default()
    })
    .await;
    let mut t = target(f.addr, Proto::Raop);
    t.password = true;
    assert!(matches!(
        must_fail(Session::start(&t, &Auth::None, &Options::default()).await),
        Fail::Password
    ));
    let e =
        must_fail(Session::start(&t, &Auth::Password("wrong".into()), &Options::default()).await);
    assert!(e.to_string().contains("password is wrong"), "{e}");
    let s = Session::start(&t, &Auth::Password("pw".into()), &Options::default())
        .await
        .ok()
        .unwrap();
    let p = play(s);
    let tn = tone(8820);
    p.feed(&tn).await;
    until(&f, "25 packets", |l| l.audio.len() >= 25).await;
    assert_eq!(heard(&f)[..25 * 1408], tn[..25 * 1408]);
    p.ask(Ask::Stop).await.unwrap();
    let l = f.log.lock().unwrap();
    assert!(l
        .announce
        .as_ref()
        .unwrap()
        .contains("a=rtpmap:96 L16/44100/2"));
    assert!(l.teardown);
    assert_eq!(l.resent.len(), 1);
    // RAOP's sync is read with the receiver's 11025 extra frames (flags 7): its time is 250 ms before the play time.
    assert_eq!(l.syncs[0][2..4], [0, 7]);
}

/// Milliseconds from `a` to `b`, either way.
fn ms(a: Instant, b: Instant) -> f64 {
    if b >= a {
        b.duration_since(a).as_secs_f64() * 1000.0
    } else {
        -(a.duration_since(b).as_secs_f64() * 1000.0)
    }
}

/// In a group each chunk says the moment of its first frame and the delay: every sync names, for its frame, that
/// moment plus the delay (as the fake hears our clock); a new delay is a FLUSH naming the next packet, then a marked
/// sync and a marked packet from there, at the new time.
#[tokio::test]
async fn in_a_group_each_frame_plays_at_its_moment_and_a_new_delay_is_a_clean_jump() {
    let f = Fake::start(fake::Config {
        lose: None,
        ..Default::default()
    })
    .await;
    let s = Session::start(
        &target(f.addr, Proto::AirPlay2),
        &Auth::None,
        &Options::default(),
    )
    .await
    .ok()
    .unwrap();
    let p = play(s);
    let t0 = Instant::now();
    let delay = |n: usize| Duration::from_millis(if n < 22050 { 300 } else { 450 });
    for (i, c) in tone(44100).chunks(441 * 4).enumerate() {
        let n = i * 441;
        p.pcm
            .send(Chunk {
                pcm: c.to_vec(),
                at: t0 + Duration::from_secs_f64(n as f64 / 44100.0),
                delay: Some(delay(n)),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    until(&f, "125 packets, a flush and the clock", |l| {
        l.audio.len() >= 125 && l.flushes.len() == 1 && l.timing_answered >= 3
    })
    .await;
    let st = p.stats.clone();
    p.ask(Ask::Stop).await.unwrap();
    let l = f.log.lock().unwrap();
    assert_eq!(l.bad_packets, 0);
    let (rtp_first, _) = l.pcm();
    // The packet after the flush is marked, and the flush names it.
    assert_eq!(l.marked.len(), 2, "{:?}", l.marked);
    let after = l.marked[1];
    let flush_rtp = l.audio[&after].0;
    assert_eq!(l.flushes[0], format!("seq={after};rtptime={flush_rtp}"));
    // 62 packets went at 300 ms; the frames not yet sent take the new delay.
    assert_eq!(flush_rtp.wrapping_sub(rtp_first), 62 * 352);
    assert!(
        l.syncs
            .iter()
            .any(|s| s[0] == 0x90 && u32::from_be_bytes(s[4..8].try_into().unwrap()) == flush_rtp),
        "a marked sync at the jump"
    );
    assert!(l.syncs.len() >= 2);
    for s in &l.syncs {
        let frame =
            u32::from_be_bytes(s[4..8].try_into().unwrap()).wrapping_sub(rtp_first) as usize;
        let d = if frame >= 62 * 352 { 450 } else { 300 };
        let want = t0 + Duration::from_secs_f64(frame as f64 / 44100.0) + Duration::from_millis(d);
        let got = l.instant_of(u64::from_be_bytes(s[8..16].try_into().unwrap()));
        let off = ms(want, got);
        assert!(off.abs() < 1.0, "frame {frame}: {off:.3} ms off");
    }
    drop(l);
    let st = st.lock().unwrap().clone();
    assert_eq!(st["airplay"]["timed"], "pts");
    assert_eq!(st["airplay"]["flushes"], 1);
    assert_eq!(st["airplay"]["delay_ms"], 450);
}

// ---------- the screen and links (screen.rs, play.rs) on a fake Apple TV ----------

fn tv() -> fake::Config {
    fake::Config {
        tv: true,
        lose: Some(3),
        ..Default::default()
    }
}

/// An H.264 access unit as the encoder gives it: Annex B, with SPS and PPS before an IDR.
fn access_unit(idr: bool, n: u8) -> Vec<u8> {
    let mut au = vec![0, 0, 0, 1, 0x09, 0xf0];
    if idr {
        au.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xb2]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xeb, 0xc3, 0xcb]);
        au.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, n]);
    } else {
        au.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a, 0x3b, n]);
    }
    au
}

#[tokio::test]
async fn the_screen_and_its_sound_reach_a_tv_as_tvpipe_describes() {
    use super::screen::{Frame, Options, Screen};
    let f = Fake::start(tv()).await;
    let t = target(f.addr, Proto::AirPlay2);
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(link.how, "transient");
    let o = Options {
        latency: "normal".into(),
        hevc: false,
        size: None,
        audio: true,
    };
    let s = Screen::start(&t, link, &o)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    // A 4K decoder showing a 720p screen: the picture goes at 720p.
    assert_eq!(s.size, (1280, 720));
    assert_eq!((s.latency.video_ms, s.latency.audio_ms), (75, 85));
    let (frames, frx) = mpsc::channel(4);
    let (pcm, prx) = mpsc::channel(64);
    let (asks, arx) = mpsc::channel(4);
    let keyframes = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let k = keyframes.clone();
    let stats = session::Stats::default();
    let run = tokio::spawn(s.run(
        frx,
        Some(prx),
        arx,
        move || {
            k.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        },
        stats.clone(),
    ));
    let mut captured = Vec::new();
    for i in 0..30u8 {
        let at = Instant::now();
        captured.push(at);
        frames
            .send(Frame {
                data: access_unit(i % 10 == 0, i + 1),
                at,
            })
            .await
            .unwrap();
        // 352 frames of sound per picture: about 8 ms of it each 50 ms, enough packets to lose one and resend it.
        for _ in 0..2 {
            pcm.send(Chunk {
                pcm: tone(352 * 3),
                at: Instant::now(),
                delay: None,
            })
            .await
            .unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let (tx, rx) = oneshot::channel();
    asks.send((Ask::Stop, tx)).await.unwrap();
    rx.await.unwrap().unwrap();
    assert_eq!(
        run.await.unwrap(),
        super::screen::End::new("sender", "stopped")
    );
    tokio::time::sleep(Duration::from_millis(100)).await;

    let l = f.log.lock().unwrap();
    assert!(l.bad_frames.is_empty(), "{:?}", l.bad_frames);
    let session = l.setup_session.as_ref().unwrap();
    assert_eq!(
        session
            .get("isScreenMirroringSession")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    let video = l.setup_video.as_ref().unwrap();
    let st = &video.get("streams").and_then(|s| s.as_array()).unwrap()[0];
    assert_eq!(st.get("latencyMs").and_then(|v| v.as_u64()), Some(75));
    // The order of a control-first session: SETUP, RECORD, the sound's and the picture's SETUP, then /feedback.
    let r: Vec<&str> = l
        .requests
        .iter()
        .map(String::as_str)
        .filter(|r| !r.starts_with("POST /pair"))
        .collect();
    let setups: Vec<usize> = r
        .iter()
        .enumerate()
        .filter(|(_, x)| x.starts_with("SETUP"))
        .map(|(i, _)| i)
        .collect();
    let record = r.iter().position(|x| x.starts_with("RECORD")).unwrap();
    assert_eq!(setups.len(), 3, "{r:?}");
    assert!(setups[0] < record && record < setups[1], "{r:?}");
    assert!(r.contains(&"POST /feedback"), "{r:?}");
    assert!(r.last().unwrap().starts_with("TEARDOWN"), "{r:?}");
    // One codec packet (avcC of the parameter sets) for the same SPS/PPS, before the first frame.
    assert_eq!(l.codec_packets.len(), 1);
    let (h, avcc) = &l.codec_packets[0];
    assert_eq!(h[6], 0x16);
    assert_eq!(f32::from_le_bytes(h[16..20].try_into().unwrap()), 1280.0);
    assert_eq!(f32::from_le_bytes(h[60..64].try_into().unwrap()), 720.0);
    assert_eq!(avcc[..6], [1, 0x64, 0x00, 0x28, 0xff, 0xe1]);
    assert!(avcc.ends_with(&[2, 0, 0, 0]));
    // Every frame opened, its units with 4-byte lengths and no parameter sets or delimiters, IDRs marked.
    assert_eq!(l.frames.len(), 30);
    for (i, (h, au)) in l.frames.iter().enumerate() {
        let idr = i % 10 == 0;
        assert_eq!(h[5] == 0x10, idr, "frame {i}");
        let nal = if idr { 0x65 } else { 0x41 };
        assert_eq!(au[..5], [0, 0, 0, 4, nal], "frame {i}");
    }
    // Each picture is stamped with its capture moment on our clock, as the TV follows it, plus the 75 ms lead.
    let first = u64::from_le_bytes(l.frames[0].0[8..16].try_into().unwrap());
    let shown = l.instant_of(first.wrapping_add(2_208_988_800u64 << 32));
    let lead = shown.saturating_duration_since(captured[0]).as_secs_f64() * 1000.0;
    assert!(
        (60.0..=95.0).contains(&lead),
        "the first picture {lead:.1} ms after its capture"
    );
    let times: Vec<u64> = l
        .frames
        .iter()
        .map(|(h, _)| u64::from_le_bytes(h[8..16].try_into().unwrap()))
        .collect();
    assert!(times.windows(2).all(|w| w[0] < w[1]));
    assert!(l.heartbeats >= 1, "no heartbeat");
    // The sound: ALAC frames sealed with our key, a sync, the lost one sent again, the clock asked.
    assert!(l.audio.len() >= 20, "{} sound packets", l.audio.len());
    assert!(l
        .audio
        .values()
        .all(|(_, p)| p.len() == 1416 && p[..3] == [0x20, 0x00, 0x12]));
    assert_eq!(l.bad_packets, 0);
    assert!(!l.syncs.is_empty());
    assert_eq!(l.syncs[0][..4], [0x90, 0xd4, 0x00, 0x04]);
    assert_eq!(l.resent.len(), 1);
    assert!(l.timing_answered >= 3);
    // The TV asked for a keyframe on its events connection; an Apple TV that says its volume keeps it.
    assert!(keyframes.load(std::sync::atomic::Ordering::Relaxed) >= 1);
    assert!(l.event_answered);
    assert!(
        l.volumes.is_empty(),
        "an Apple TV keeps its own volume: {:?}",
        l.volumes
    );
    drop(l);
    let st = stats.lock().unwrap().clone();
    assert_eq!(st["way"], "airplay-mirror");
    assert_eq!(st["frames"], 30);
    assert_eq!(st["latency"], "normal");
}

#[tokio::test]
async fn a_tv_that_pairs_only_the_old_way_is_told_it_needs_fairplay() {
    use super::Info;
    let a = |features: u64| super::Announce {
        port: 7000,
        features,
        flags: 0,
        password: false,
        et: Vec::new(),
        home_only: false,
    };
    // A Roku or an Apple TV 3: screen and sound, no HomeKit pairing.
    let old = Info {
        ap2: Some(a(1 << 7 | 1 << 9)),
        raop: None,
    };
    assert_eq!(old.no_screen().as_deref(), Some(super::FAIRPLAY_WORDS));
    assert!(!old.can().contains(&"mirror"));
    let new = Info {
        ap2: Some(a(1 << 7 | 1 << 9 | 1 << 48)),
        raop: None,
    };
    assert_eq!(new.no_screen(), None);
    assert!(new.can().contains(&"mirror"));
}

#[tokio::test]
async fn a_tv_that_wants_the_sound_setup_first_gets_the_other_order() {
    use super::screen::{Frame, Options, Screen};
    let f = Fake::start(fake::Config {
        media_first: true,
        lose: None,
        ..tv()
    })
    .await;
    let t = target(f.addr, Proto::AirPlay2);
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let o = Options {
        latency: "normal".into(),
        audio: true,
        ..Default::default()
    };
    let s = Screen::start(&t, link, &o)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(
        s.size,
        (1280, 720),
        "the screen read from /info after the sound's SETUP"
    );
    let (frames, frx) = mpsc::channel(4);
    let (asks, arx) = mpsc::channel(4);
    let run = tokio::spawn(s.run(frx, None, arx, || {}, session::Stats::default()));
    for i in 0..3u8 {
        frames
            .send(Frame {
                data: access_unit(i == 0, i + 1),
                at: Instant::now(),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (tx, rx) = oneshot::channel();
    asks.send((Ask::Stop, tx)).await.unwrap();
    rx.await.unwrap().unwrap();
    assert_eq!(run.await.unwrap().reason, "sender");
    let l = f.log.lock().unwrap();
    let r: Vec<&str> = l
        .requests
        .iter()
        .map(String::as_str)
        .filter(|r| !r.starts_with("POST /pair") && *r != "POST /feedback")
        .collect();
    let at = |p: &str| {
        r.iter()
            .position(|x| x.starts_with(p))
            .unwrap_or(usize::MAX)
    };
    // The refused session SETUP, the sound's with the session's keys, /info, the picture's, then RECORD.
    let setups: Vec<usize> = r
        .iter()
        .enumerate()
        .filter(|(_, x)| x.starts_with("SETUP"))
        .map(|(i, _)| i)
        .collect();
    assert_eq!(setups.len(), 3, "{r:?}");
    assert!(at("RECORD") > setups[2], "{r:?}");
    assert!(r[setups[1]..setups[2]].contains(&"GET /info"), "{r:?}");
    assert!(
        l.setup_session.as_ref().unwrap().get("streams").is_some(),
        "the session's keys came with the sound"
    );
    assert!(l.bad_frames.is_empty(), "{:?}", l.bad_frames);
    assert_eq!(l.frames.len(), 3);
    assert!(l.event_answered);
}

#[tokio::test]
async fn the_session_starts_at_the_first_picture_however_late_it_comes() {
    use super::screen::{serve, Frame, Options};
    let f = Fake::start(fake::Config { lose: None, ..tv() }).await;
    let t = target(f.addr, Proto::AirPlay2);
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let asked = Instant::now();
    let (frames, frx) = mpsc::channel(4);
    let (asks, arx) = mpsc::channel(4);
    let o = Options {
        latency: "normal".into(),
        size: Some((1280, 720)),
        ..Default::default()
    };
    let t2 = t.clone();
    let run = tokio::spawn(serve(
        t.clone(),
        Some((link, Instant::now())),
        move || async move {
            session::link(&t2, &Auth::None)
                .await
                .map_err(|e| e.to_string())
        },
        o,
        frx,
        None,
        arx,
        || {},
        session::Stats::default(),
    ));
    // The person takes a while in the screen-sharing dialog: nothing is set up meanwhile.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(
        f.log.lock().unwrap().first_setup.is_none(),
        "a session before any picture"
    );
    for i in 0..3u8 {
        frames
            .send(Frame {
                data: access_unit(i == 0, i + 1),
                at: Instant::now(),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (tx, rx) = oneshot::channel();
    asks.send((Ask::Stop, tx)).await.unwrap();
    rx.await.unwrap().unwrap();
    assert_eq!(run.await.unwrap().reason, "sender");
    {
        let l = f.log.lock().unwrap();
        assert!(l.first_setup.unwrap().duration_since(asked) >= Duration::from_millis(1500));
        assert_eq!(l.frames.len(), 3);
        assert_eq!(l.codec_packets.len(), 1);
    }
    // Stopped before any picture: no session at all.
    let g = Fake::start(fake::Config { lose: None, ..tv() }).await;
    let t = target(g.addr, Proto::AirPlay2);
    let (_frames, frx) = mpsc::channel::<Frame>(1);
    let (asks, arx) = mpsc::channel(1);
    let run = tokio::spawn(serve(
        t.clone(),
        None,
        move || async move {
            session::link(&t, &Auth::None)
                .await
                .map_err(|e| e.to_string())
        },
        Options::default(),
        frx,
        None,
        arx,
        || {},
        session::Stats::default(),
    ));
    let (tx, rx) = oneshot::channel();
    asks.send((Ask::Stop, tx)).await.unwrap();
    rx.await.unwrap().unwrap();
    assert_eq!(
        run.await.unwrap(),
        super::screen::End::new("sender", "stopped")
    );
    assert!(g.log.lock().unwrap().requests.is_empty());
}

#[tokio::test]
async fn a_tv_that_asks_the_time_during_the_setup_gets_it() {
    use super::screen::{Options, Screen};
    let f = Fake::start(fake::Config {
        clock_first: true,
        lose: None,
        ..tv()
    })
    .await;
    let t = target(f.addr, Proto::AirPlay2);
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let o = Options {
        latency: "normal".into(),
        hevc: false,
        size: None,
        audio: true,
    };
    if let Err(e) = Screen::start(&t, link, &o).await {
        panic!("{e}");
    }
}

#[tokio::test]
async fn a_speaker_that_asks_the_time_during_the_setup_gets_it() {
    let f = Fake::start(fake::Config {
        clock_first: true,
        ..fake::Config::default()
    })
    .await;
    let o = Options {
        delay: Duration::from_millis(300),
        volume: None,
    };
    if let Err(e) = Session::start(&target(f.addr, Proto::AirPlay2), &Auth::None, &o).await {
        panic!("{e}");
    }
}

// ---------- videos and photos by link (play.rs) ----------

/// Our file server, for the fake TV on this computer.
fn files() -> crate::cast::FileServer {
    let lo = std::net::Ipv4Addr::LOCALHOST;
    crate::cast::FileServer::start(lo, lo).unwrap()
}

#[tokio::test]
async fn a_link_plays_through_the_play_queue_and_its_state_comes_back() {
    use crate::tvs as tv;
    let f = Fake::start(tv()).await;
    let t = target(f.addr, Proto::AirPlay2);
    let srv = files();
    let dir = std::env::temp_dir().join(format!("luch-ap-{}", crate::cast::token()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("film.mp4");
    std::fs::write(&file, b"\x00\x00\x00\x18ftypmp42 and the rest").unwrap();
    let url = srv.share(&file, "video/mp4");
    let m = tv::Media {
        url: url.clone(),
        mime: "video/mp4".into(),
        start: 0.0,
        ours: true,
        ..Default::default()
    };
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let http: super::play::Http = Arc::new(crate::relay::PlainHttp);
    let (s, mut states) = super::play::play(&t, "airplay:aabbcc001122", link, m, &http, None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let mut seen = Vec::new();
    let playing = wait_for(&mut states, "playing", &mut seen).await;
    assert_eq!(playing["dur"], 10.0, "{seen:?}");
    // Pause, seek and play as media commands; the TV's answers to playbackInfo give the position.
    s.ask(tv::Ask::Cmd(serde_json::json!({"do": "pause"})))
        .await
        .unwrap();
    wait_for(&mut states, "paused", &mut seen).await;
    s.ask(tv::Ask::Cmd(serde_json::json!({"do": "seek", "pos": 4.0})))
        .await
        .unwrap();
    s.ask(tv::Ask::Cmd(serde_json::json!({"do": "play"})))
        .await
        .unwrap();
    let again = wait_for(&mut states, "playing", &mut seen).await;
    assert!(again["pos"].as_f64().unwrap() >= 1.0, "{again}");
    s.ask(tv::Ask::Stop).await.unwrap();
    let end = wait_for(&mut states, "stopped", &mut seen).await;
    assert_eq!(end["reason"], "sender");
    tokio::time::sleep(Duration::from_millis(100)).await;
    let l = f.log.lock().unwrap();
    let kinds: Vec<&str> = l
        .commands
        .iter()
        .filter_map(|c| c.get("type").and_then(|t| t.as_str()))
        .collect();
    assert_eq!(
        kinds[..3],
        ["insertPlayQueueItem", "setProperty", "setRate"],
        "{kinds:?}"
    );
    for k in ["seek", "stop", "playbackInfo"] {
        assert!(kinds.contains(&k), "no {k}: {kinds:?}");
    }
    let item = l.commands[0].get("item").unwrap();
    assert_eq!(item.get("mediaType").and_then(|v| v.as_str()), Some("file"));
    // The TV fetched our file itself, with a range, as a real one probes it.
    assert_eq!(l.fetched, vec![(206, b"\x00\x00".to_vec())]);
    assert!(l
        .requests
        .iter()
        .any(|r| r == "TEARDOWN *" || r.starts_with("TEARDOWN")));
}

async fn wait_for(
    states: &mut mpsc::UnboundedReceiver<serde_json::Value>,
    want: &str,
    seen: &mut Vec<serde_json::Value>,
) -> serde_json::Value {
    loop {
        let v = tokio::time::timeout(Duration::from_secs(5), states.recv())
            .await
            .unwrap_or_else(|_| panic!("no {want} in {seen:?}"))
            .unwrap();
        seen.push(v.clone());
        if v["state"] == want {
            return v;
        }
    }
}

#[tokio::test]
async fn an_hls_streams_tracks_are_told_and_chosen_a_files_are_not() {
    use crate::tvs as tv;
    let master = "#EXTM3U\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,URI=\"a_en.m3u8\"\n\
        #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Русский\",LANGUAGE=\"ru\",URI=\"a_ru.m3u8\"\n\
        #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English CC\",LANGUAGE=\"en\",URI=\"s_en.m3u8\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=800000,AUDIO=\"a\",SUBTITLES=\"s\"\nv.m3u8\n";
    let r = super::play::renditions(master);
    assert_eq!(r.len(), 3);
    assert_eq!(
        (r[1].id(), r[1].name.as_str(), r[1].lang.as_str()),
        ("a1".to_string(), "Русский", "ru")
    );
    assert_eq!(r[2].id(), "s0");
    let f = Fake::start(tv()).await;
    let t = target(f.addr, Proto::AirPlay2);
    let srv = files();
    let dir = std::env::temp_dir().join(format!("luch-ap-{}", crate::cast::token()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("index.m3u8"), master).unwrap();
    let url = srv.share(&dir.join("index.m3u8"), "application/vnd.apple.mpegurl");
    let m = tv::Media {
        url: url.clone(),
        mime: "application/vnd.apple.mpegurl".into(),
        ..Default::default()
    };
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let http: super::play::Http = Arc::new(crate::relay::PlainHttp);
    let (s, mut states) = super::play::play(&t, "airplay:aabbcc001122", link, m, &http, None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let mut seen = Vec::new();
    let playing = wait_for(&mut states, "playing", &mut seen).await;
    assert_eq!(playing["tracks"]["audio"][1]["id"], "a1", "{playing}");
    assert_eq!(playing["tracks"]["sub"][0]["label"], "English CC");
    s.ask(tv::Ask::Cmd(serde_json::json!({"do": "sub", "id": "s0"})))
        .await
        .unwrap();
    s.ask(tv::Ask::Cmd(serde_json::json!({"do": "audio", "id": "a1"})))
        .await
        .unwrap();
    assert!(s
        .ask(tv::Ask::Cmd(serde_json::json!({"do": "sub", "id": "s9"})))
        .await
        .is_err());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        s.state()["sel"],
        serde_json::json!({"sub": "s0", "audio": "a1"})
    );
    s.ask(tv::Ask::Stop).await.unwrap();
    {
        let l = f.log.lock().unwrap();
        let chosen: Vec<&super::plist::Plist> = l
            .commands
            .iter()
            .filter(|c| c.get("property").and_then(|p| p.as_str()) == Some("selectedMediaArray"))
            .collect();
        assert_eq!(chosen.len(), 2);
        let last = chosen[1].get("value").and_then(|v| v.as_array()).unwrap();
        let kinds: Vec<&str> = last
            .iter()
            .map(|o| {
                o.get("MediaSelectionOptionsMediaType")
                    .and_then(|v| v.as_str())
                    .unwrap()
            })
            .collect();
        assert_eq!(kinds, ["soun", "sbtl"], "both choices stay named");
        assert_eq!(
            last[0]
                .get("MediaSelectionOptionsName")
                .and_then(|v| v.as_str()),
            Some("Русский")
        );
    }

    // An MP4 file: no tracks told, and choosing one says why not.
    let f = Fake::start(tv()).await;
    let t = target(f.addr, Proto::AirPlay2);
    std::fs::write(dir.join("film.mp4"), b"\x00\x00\x00\x18ftypmp42").unwrap();
    let url = srv.share(&dir.join("film.mp4"), "video/mp4");
    let m = tv::Media {
        url: url.clone(),
        mime: "video/mp4".into(),
        ..Default::default()
    };
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let (s, mut states) = super::play::play(&t, "airplay:aabbcc001122", link, m, &http, None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let playing = wait_for(&mut states, "playing", &mut Vec::new()).await;
    assert!(playing.get("tracks").is_none(), "{playing}");
    let e = s
        .ask(tv::Ask::Cmd(serde_json::json!({"do": "sub", "id": "s0"})))
        .await
        .unwrap_err();
    assert_eq!(e, super::play::NO_TRACKS);
    s.ask(tv::Ask::Stop).await.unwrap();
}

#[tokio::test]
async fn a_tv_that_stops_the_video_says_why() {
    use crate::tvs as tv;
    let f = Fake::start(tv()).await;
    let t = target(f.addr, Proto::AirPlay2);
    let srv = files();
    let dir = std::env::temp_dir().join(format!("luch-ap-{}", crate::cast::token()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("film.mp4"), b"\x00\x00\x00\x18ftypmp42").unwrap();
    let url = srv.share(&dir.join("film.mp4"), "video/mp4");
    let m = tv::Media {
        url: url.clone(),
        mime: "video/mp4".into(),
        ..Default::default()
    };
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let (_s, mut states) = super::play::play(
        &t,
        "airplay:aabbcc001122",
        link,
        m,
        &(Arc::new(crate::relay::PlainHttp) as super::play::Http),
        None,
    )
    .await
    .unwrap_or_else(|e| panic!("{e}"));
    wait_for(&mut states, "playing", &mut Vec::new()).await;
    // Someone takes the TV over from another phone: it stops ours, saying so.
    f.event(super::plist::Plist::dict([
        ("type", "playbackState".into()),
        ("name", "stopped".into()),
        ("reason", "a new session took the device".into()),
    ]));
    let end = wait_for(&mut states, "stopped", &mut Vec::new()).await;
    assert_eq!(end["reason"], "receiver");
    assert_eq!(
        end["detail"],
        "the TV stopped it (a new session took the device)"
    );
}
