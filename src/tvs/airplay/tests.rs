//! A whole session against the fake receiver: pairing each way a device asks for it, the sound that arrives, the
//! syncs, the clock, a lost packet sent again, the volume, the end.

use std::{
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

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
    assert!(wrong.to_string().contains("wrong"), "{wrong}");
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

/// An LG webOS TV as the fake plays it (`fake::Config::lg`): "pair once" in its status flags, no PIN bit.
fn lg_target(f: &Fake) -> Target {
    let mut t = target(f.addr, Proto::AirPlay2);
    t.name = "Living room TV".into();
    t.flags = session::SF_ONE_TIME_PAIRING;
    t.features = 1 << super::F_THIRD_PARTY;
    t
}

fn code_of(r: Result<session::Link, Fail>) -> session::PendingCode {
    match r {
        Err(Fail::Code(p)) => *p,
        Err(e) => panic!("no code asked for: {e}"),
        Ok(_) => panic!("no code asked for: linked"),
    }
}

/// A fake LG that gets `fault` wrong, named after it (the log lines of each test told apart).
async fn faulty_lg(fault: super::hap::device::Fault) -> (Fake, Target) {
    let f = Fake::start(fake::Config {
        fault: Some(fault),
        ..fake::Config::lg("6476", None)
    })
    .await;
    let mut t = lg_target(&f);
    t.name = format!("TV with {fault:?}");
    (f, t)
}

/// Whether luchd logged a pairing line for `name` holding `words`.
fn logged(name: &str, words: &str) -> bool {
    crate::out::last()
        .iter()
        .any(|l| l.contains(&format!("[luch-win] {name}: AirPlay pairing")) && l.contains(words))
}

/// Each step of pair-setup a TV gets wrong is named in the failure (what front-ends show) and in luchd's log line:
/// the request to show a code, M2 (busy, unavailable, the lockout), M4 (a wrong code, the TV's proof), M6 (its
/// identity sealed wrong or without its identifier).
#[tokio::test]
async fn each_pair_setup_steps_failure_names_its_step() {
    use super::hap::device::Fault;
    for (fault, words) in [
        (Fault::PinStart, "the TV did not show a code: it answered the request to show a code with 500 (pin-start)"),
        (Fault::M2Busy, "it is busy pairing with another device (M2)"),
        (Fault::M2Unavailable, "it does not pair now (M2)"),
        (Fault::M4BadProof, "the TV could not prove it knows the code (M4)"),
        (
            Fault::M6NoIdentifier,
            "the TV did not confirm itself at the last step: it sent no identifier (M6)",
        ),
        (
            Fault::M6Undecryptable,
            "the TV did not confirm itself at the last step: its answer did not open (M6)",
        ),
    ] {
        let (f, t) = faulty_lg(fault).await;
        let e = match session::link(&t, &Auth::None).await {
            Err(Fail::Code(p)) => p.finish("6476").await.expect_err("no pairing"),
            Err(e) => e,
            Ok(_) => panic!("{fault:?}: linked"),
        };
        assert_eq!(e.to_string(), words, "{fault:?}");
        assert!(logged(&t.name, words), "{fault:?}: {:?}", crate::out::last());
        assert!(f.log.lock().unwrap().paired.len() <= 1);
    }

    // The special cases as they were, with their step: a wrong code, and the lockout with its countdown.
    let f = Fake::start(fake::Config::lg("6476", None)).await;
    let mut t = lg_target(&f);
    t.name = "TV with a wrong code".into();
    let e = code_of(session::link(&t, &Auth::None).await)
        .finish("0000")
        .await
        .err()
        .unwrap();
    assert_eq!(e.to_string(), "the code or password is wrong (M4)");
    assert!(logged(&t.name, "M4"), "{:?}", crate::out::last());
    let f = Fake::start(fake::Config::lg("6476", Some(200))).await;
    let mut t = lg_target(&f);
    t.name = "TV locked out".into();
    let e = code_of(session::link(&t, &Auth::None).await)
        .finish("6476")
        .await
        .err()
        .unwrap();
    assert!(matches!(e, Fail::Locked(_, Some(session::Step::M2))));
    let w = e.to_string();
    assert!(
        w.starts_with("it refuses new tries for a while after wrong codes (M2): try again in "),
        "{w}"
    );
    assert!(logged(&t.name, "(M2)"), "{:?}", crate::out::last());
}

/// A refusal keeps its own words with its step: a 403 to the request to show a code says what to allow on the TV,
/// at pin-start; a password pairing refused at M1, at M2. The step is the words' last marker: a TV's own name holds
/// none that counts.
#[tokio::test]
async fn refusals_at_pin_start_and_m1_keep_their_words_with_their_step() {
    let f = Fake::start(fake::Config {
        pairing: fake::Pairing::Refuse,
        flags: Some(0x244),
        other_maker: true,
        ..Default::default()
    })
    .await;
    let mut t = lg_target(&f);
    t.name = "TV that refuses".into();
    let e = session::link(&t, &Auth::None).await.err().unwrap();
    assert!(matches!(e, Fail::Refused(_)), "{e}");
    assert_eq!(
        e.to_string(),
        format!(
            "it refused this computer: {} (pin-start)",
            session::REFUSED_WORDS
        )
    );
    let e = session::pair_with_password(&t, "hunter2")
        .await
        .err()
        .unwrap();
    assert!(e.to_string().ends_with("(M2)"), "{e}");
    assert!(logged(&t.name, "(M2)"), "{:?}", crate::out::last());
    assert_eq!(
        session::step_in("Den (M4): it does not pair now (M2)"),
        Some(session::Step::M2)
    );
}

/// A TV whose M6 signature does not match the key it sends (a local LG test receiver on LG's AirPlay SDK
/// "AirPlay;2.3.1-f.1"; pyatv does not check it): paired all the same, with a warning in the log naming M6; the key
/// it sent is the one pair-verify then checks, strictly, and the next session goes in with it.
#[tokio::test]
async fn a_tv_whose_m6_signature_is_wrong_pairs_with_a_warning() {
    let (f, t) = faulty_lg(super::hap::device::Fault::M6BadSignature).await;
    let pairing = code_of(session::link(&t, &Auth::None).await)
        .finish("6476")
        .await
        .unwrap();
    assert_eq!(pairing.their_id, f.id);
    assert!(
        logged(
            &t.name,
            "M6: warning: the TV's signature does not match its key"
        ),
        "{:?}",
        crate::out::last()
    );
    let l = session::link(&t, &Auth::Paired(pairing)).await;
    assert_eq!(l.ok().map(|l| l.how), Some("paired"));
}

/// Pair-verify stays strict (pyatv's `verify1` checks the TV's signature too): a TV signing V2 with another key, or
/// refusing our proof at V4, is no longer paired, and the failure names its step.
#[tokio::test]
async fn pair_verifys_failures_name_their_step() {
    use super::hap::device::Fault;
    for (fault, words) in [
        (
            Fault::V2BadSignature,
            "it no longer knows this computer: the TV is not the one paired with (V2); pair again",
        ),
        (
            Fault::V4Refused,
            "it no longer knows this computer: the TV refused this computer's key (V4); pair again",
        ),
    ] {
        let (_f, t) = faulty_lg(fault).await;
        let pairing = code_of(session::link(&t, &Auth::None).await)
            .finish("6476")
            .await
            .unwrap();
        let e = session::link(&t, &Auth::Paired(pairing))
            .await
            .err()
            .unwrap();
        assert!(matches!(e, Fail::Unpaired(_)), "{fault:?}: {e}");
        assert_eq!(e.to_string(), words, "{fault:?}");
        assert!(logged(&t.name, "pair-verify"), "{:?}", crate::out::last());
    }
}

/// The LG field report (luchd 0.7.3, a 50UK6550PLD): a TV whose flags say "pair once" (0x200, as OwnTone and pyatv
/// read them: pairing needed) gets no transient try first, and only `/pair-pin-start` until its code is typed: such
/// a TV counts each code shown as a try and answers an M1 sent at once after it with HomeKit's backoff (1 s, then
/// 2, 4, 8...), which threw the code away while it stayed on the screen. The code typed then goes with M1 to M6 at
/// once, as pyatv's `finish_pairing` does: one code, no wrong code, paired.
#[tokio::test]
async fn a_tv_that_pairs_once_shows_its_code_and_pair_setup_waits_for_it() {
    let f = Fake::start(fake::Config::lg("6476", None)).await;
    let t = lg_target(&f);
    let pending = code_of(session::link(&t, &Auth::None).await);
    {
        let l = f.log.lock().unwrap();
        assert_eq!(
            (l.transient_m1s, l.wrong_codes, l.pin_starts, l.setup_m1s),
            (0, 0, 1, 0),
            "only the code shown: {:?}",
            l.requests
        );
    }
    assert_eq!(pending.wait_left(), None);
    // The person reads the code and types it: longer than the TV's first backoff (1 s).
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let pairing = pending.finish("6476").await.unwrap();
    assert_eq!(pairing.their_id, f.id);
    let l = f.log.lock().unwrap();
    assert_eq!((l.pin_starts, l.setup_m1s, l.wrong_codes), (1, 1, 0));
    assert_eq!(l.tries, 0, "a pairing starts its throttle over");
}

/// The code typed within the TV's backoff (a fast typist, or a TV a few tries in): M2 says the retry delay, and M1
/// goes again after it on the same connection, with no new `/pair-pin-start` (it makes a new code; M1 makes none).
#[tokio::test]
async fn a_code_typed_within_the_backoff_goes_again_after_it_with_the_same_code() {
    let f = Fake::start(fake::Config::lg("6476", None)).await;
    let t = lg_target(&f);
    let pending = code_of(session::link(&t, &Auth::None).await);
    let at = Instant::now();
    let pairing = pending.finish("6476").await.unwrap();
    assert!(
        at.elapsed() >= Duration::from_millis(900),
        "M1 again only after the delay"
    );
    assert_eq!(pairing.their_id, f.id);
    let l = f.log.lock().unwrap();
    assert_eq!(
        (l.pin_starts, l.setup_m1s, l.wrong_codes, l.transient_m1s),
        (1, 2, 0, 0),
        "{:?}",
        l.requests
    );
}

/// A backoff longer than finish waits but short enough for a person (`FINISH_WAITS` to `KEEP_CODE_FOR`): the code
/// on the screen is given back with the wait, the connection kept, nothing more sent. Longer: the lockout.
#[tokio::test]
async fn a_longer_backoff_gives_the_code_back_with_the_wait_and_a_long_one_is_a_lockout() {
    let f = Fake::start(fake::Config::lg("6476", Some(30))).await;
    let t = lg_target(&f);
    let pending = code_of(session::link(&t, &Auth::None).await);
    let again = match pending.finish("6476").await {
        Err(Fail::Code(p)) => p,
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("paired in a backoff"),
    };
    let left = again.wait_left().expect("its wait");
    assert!(
        left > session::FINISH_WAITS && left <= Duration::from_secs(31),
        "{left:?}"
    );
    assert!(!again.closed());
    {
        let l = f.log.lock().unwrap();
        assert_eq!((l.pin_starts, l.setup_m1s, l.wrong_codes), (1, 1, 0));
    }

    let f = Fake::start(fake::Config::lg("6476", Some(200))).await;
    let t = lg_target(&f);
    let pending = code_of(session::link(&t, &Auth::None).await);
    match pending.finish("6476").await {
        Err(Fail::Locked(d, _)) => assert!(d > session::KEEP_CODE_FOR, "{d:?}"),
        Err(e) => panic!("{e}"),
        Ok(_) => panic!("paired in a backoff"),
    }
}

/// An Apple device saying "pair once" (a Mac allowing anyone says 0x204) is not another maker's TV: it takes
/// transient pairing, so it gets that first, one transient M1 and no code asked for.
#[tokio::test]
async fn an_apple_device_that_pairs_once_still_gets_transient_first() {
    let f = Fake::start(fake::Config {
        tv: true,
        flags: Some(0x204),
        ..Default::default()
    })
    .await;
    let mut t = target(f.addr, Proto::AirPlay2);
    t.flags = 0x204;
    let link = session::link(&t, &Auth::None).await.unwrap();
    assert_eq!(link.how, "transient");
    let l = f.log.lock().unwrap();
    assert_eq!((l.transient_m1s, l.setup_m1s, l.pin_starts), (1, 1, 0));
}

/// The fake LG as the field log shows it: each code shown is a try, and M1 waits 2^(n-1) s after the nth (luchd
/// 0.7.3 sent M1 at once after each and met 1, 2, 4, 8 s).
#[tokio::test]
async fn the_fake_lg_counts_each_code_shown_and_doubles_its_backoff() {
    let f = Fake::start(fake::Config::lg("6476", None)).await;
    let t = lg_target(&f);
    for _ in 0..4 {
        drop(code_of(session::link(&t, &Auth::None).await));
    }
    let l = f.log.lock().unwrap();
    assert_eq!((l.pin_starts, l.tries), (4, 4));
    let left = l.locked_until.unwrap() - Instant::now();
    assert!(
        left > Duration::from_secs(7) && left <= Duration::from_secs(8),
        "{left:?}"
    );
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
        .to_string()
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

/// XGIMI's AirPlay server answers an AirPlay 1 SETUP with 200 and no Transport (it wants the old way's plist SETUP,
/// keyed by FairPlay): told in words, not "no server port" (luchd c23f3cb1).
#[tokio::test]
async fn a_receiver_that_answers_setup_without_a_transport_is_told_it_wants_fairplay() {
    let f = Fake::start(fake::Config {
        raop: true,
        no_transport: true,
        ..Default::default()
    })
    .await;
    let e = must_fail(
        Session::start(
            &target(f.addr, Proto::Raop),
            &Auth::None,
            &Options::default(),
        )
        .await,
    );
    assert!(matches!(e, Fail::Refused(_)), "{e}");
    assert!(e.to_string().contains("FairPlay"), "{e}");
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

// ---------- the old way, keyed by FairPlay, on a fake projector (UxPlay's receiver, XGIMI's facts) ----------

fn projector(raw_pairing: bool) -> (fake::Config, u64) {
    let cfg = fake::Config {
        tv: true,
        old_way: true,
        raw_pairing,
        lose: Some(3),
        ..Default::default()
    };
    // XGIMI's _raop._tcp `ft`: no HomeKit, FairPlay SAP (14), the raw pairing (27) when it has it.
    let mut f: u64 = 0x1E_527F_FFF7;
    if raw_pairing {
        f |= 1 << 27;
    }
    (cfg, f)
}

/// The requests of the old way's setup, in order, before the first SETUP.
fn old_way_setup(l: &fake::Log) -> Vec<&str> {
    l.requests
        .iter()
        .map(String::as_str)
        .take_while(|r| !r.starts_with("SETUP"))
        .collect()
}

#[tokio::test]
async fn the_screen_and_its_sound_reach_a_projector_the_old_way() {
    use super::screen::{Frame, Options, Screen};
    let (cfg, features) = projector(true);
    let f = Fake::start(cfg).await;
    let mut t = target(f.addr, Proto::FairPlay);
    t.features = features;
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(link.how, "fairplay+pairing");
    assert!(link.fair.is_some());
    let o = Options {
        latency: "normal".into(),
        hevc: false,
        size: None,
        audio: true,
    };
    let s = Screen::start(&t, link, &o)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let (frames, frx) = mpsc::channel(4);
    let (pcm, prx) = mpsc::channel(64);
    let (asks, arx) = mpsc::channel(4);
    let stats = session::Stats::default();
    let run = tokio::spawn(s.run(frx, Some(prx), arx, || {}, stats.clone()));
    for i in 0..20u8 {
        frames
            .send(Frame {
                data: access_unit(i % 10 == 0, i + 1),
                at: Instant::now(),
            })
            .await
            .unwrap();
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
    // /info, the raw pairing, FairPlay's two steps; the RTSP never sealed (the fake checks).
    assert_eq!(
        old_way_setup(&l),
        [
            "GET /info",
            "POST /pair-setup",
            "POST /pair-verify",
            "POST /pair-verify",
            "POST /fp-setup",
            "POST /fp-setup"
        ]
    );
    assert!(l.raw_paired);
    assert_eq!(l.fp_setups, 2);
    // The session's SETUP carries our key wrapped by FairPlay; the fake took it out (its HMAC right) and hashed it
    // with the pairing's secret.
    let session = l.setup_session.as_ref().unwrap();
    assert_eq!(
        session
            .get("ekey")
            .and_then(|v| v.as_data())
            .map(<[u8]>::len),
        Some(72)
    );
    assert_eq!(
        session
            .get("eiv")
            .and_then(|v| v.as_data())
            .map(<[u8]>::len),
        Some(16)
    );
    assert_eq!(session.get("et").and_then(|v| v.as_u64()), Some(32));
    assert_eq!(
        session
            .get("isScreenMirroringSession")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    assert!(l.fair.is_some());
    let stream = l.setup_stream.as_ref().unwrap();
    let st = &stream.get("streams").and_then(|s| s.as_array()).unwrap()[0];
    assert!(st.get("shk").is_none(), "no key on the plain connection");
    // Every frame opened with the stream's AES-CTR: its units as the encoder gave them, IDRs marked.
    assert!(l.bad_frames.is_empty(), "{:?}", l.bad_frames);
    assert_eq!(l.codec_packets.len(), 1);
    assert_eq!(l.frames.len(), 20);
    for (i, (h, au)) in l.frames.iter().enumerate() {
        let idr = i % 10 == 0;
        assert_eq!(h[5] == 0x10, idr, "frame {i}");
        assert_eq!(
            u32::from_le_bytes(h[..4].try_into().unwrap()) as usize,
            au.len()
        );
        let nal = if idr { 0x65 } else { 0x41 };
        assert_eq!(au[..5], [0, 0, 0, 4, nal], "frame {i}");
        assert_eq!(au[au.len() - 1], i as u8 + 1, "frame {i}");
    }
    // The sound opened with AES-CBC and eiv: ALAC frames, the whole of each.
    assert!(l.audio.len() >= 15, "{} sound packets", l.audio.len());
    assert!(l
        .audio
        .values()
        .all(|(_, p)| p.len() == 1416 && p[..3] == [0x20, 0x00, 0x12]));
    let expected = super::screen::alac_verbatim(&tone(352));
    assert!(l.audio.values().any(|(_, p)| *p == expected));
    assert_eq!(l.bad_packets, 0);
    assert!(!l.syncs.is_empty());
    assert_eq!(l.resent.len(), 1);
    assert!(l.timing_answered >= 3);
    // The events came plain.
    assert!(l.event_answered);
}

#[tokio::test]
async fn sound_alone_goes_the_old_way_to_a_projector_without_the_raw_pairing() {
    let (cfg, features) = projector(false);
    let f = Fake::start(cfg).await;
    let mut t = target(f.addr, Proto::FairPlay);
    t.features = features;
    let o = Options {
        delay: Duration::from_millis(300),
        volume: None,
    };
    let s = Session::start(&t, &Auth::None, &o)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(s.how, "fairplay");
    let p = play(s);
    let tn = tone(352 * 40);
    p.feed(&tn).await;
    until(&f, "40 packets", |l| l.audio.len() >= 40).await;
    assert_eq!(p.ask(Ask::Stop).await.unwrap(), serde_json::json!({}));
    assert_eq!(p.run.await.unwrap(), "stopped");
    let l = f.log.lock().unwrap();
    // No pair-setup or pair-verify without feature 27: the key from ekey is used as it is.
    assert_eq!(
        old_way_setup(&l),
        ["GET /info", "POST /fp-setup", "POST /fp-setup"]
    );
    assert!(!l.raw_paired);
    let session = l.setup_session.as_ref().unwrap();
    assert!(session.get("ekey").is_some() && session.get("eiv").is_some());
    let stream = l.setup_stream.as_ref().unwrap();
    let st = &stream.get("streams").and_then(|s| s.as_array()).unwrap()[0];
    assert_eq!(
        st.get("audioFormat").and_then(|v| v.as_u64()),
        Some(0x40000)
    );
    assert!(st.get("shk").is_none());
    // Each packet opened to the verbatim ALAC of its 352 frames, in order, the lost one sent again.
    let seqs: Vec<u16> = l.audio.keys().copied().collect();
    let start = seqs[0];
    for (i, seq) in seqs.iter().take(40).enumerate() {
        assert_eq!(*seq, start.wrapping_add(i as u16));
        let want = super::screen::alac_verbatim(&tn[i * 1408..(i + 1) * 1408]);
        assert_eq!(l.audio[seq].1, want, "packet {i}");
    }
    assert_eq!(l.bad_packets, 0);
    assert_eq!(l.resent.len(), 1);
    assert!(l.teardown);
}

#[tokio::test]
async fn an_old_way_port_that_answers_as_a_web_server_is_told_apart() {
    // XGIMI's port 7000: a bare 200 to anything, no CSeq.
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut s, _) = l.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        while let Ok(n) = s.read(&mut buf).await {
            if n == 0 {
                break;
            }
            let _ = s
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });
    let t = target(addr, Proto::FairPlay);
    let e = match session::link(&t, &Auth::None).await {
        Ok(_) => panic!("linked to a web server"),
        Err(e) => e.to_string(),
    };
    assert!(e.contains("AirPlay 1's web server"), "{e}");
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
    // With FairPlay SAP (14), the old way Luch mirrors.
    let fair = Info {
        ap2: Some(a(1 << 7 | 1 << 9 | 1 << 14)),
        raop: None,
    };
    assert_eq!(fair.no_screen(), None);
    assert!(fair.can().contains(&"mirror"));
    assert_eq!(
        fair.way().map(|w| (w.0, w.1)),
        Some((Proto::FairPlay, 7000))
    );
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
        None,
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
        None,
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
async fn a_photo_on_a_tv_without_photo_is_mirrored_as_a_still_and_turns() {
    use super::still::{self, I420};
    let f = Fake::start(fake::Config { lose: None, ..tv() }).await;
    let t = target(f.addr, Proto::AirPlay2);
    // The fake has no /photo: a JPEG by link is refused, and play says so.
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let photo = crate::tvs::Media {
        url: "http://127.0.0.1:9/x.jpg".into(),
        photo: true,
        ..Default::default()
    };
    let r = super::play::play(
        &t,
        "airplay:aabbcc001122",
        link,
        photo,
        &(Arc::new(crate::relay::PlainHttp) as super::play::Http),
        Some(vec![0xff, 0xd8, 0xff, 0xd9]),
    )
    .await;
    assert!(matches!(r, Err(Fail::Other(ref w)) if w == super::play::NO_PHOTO));
    // Three photos; each a picture of its own grey, rendered at the size the session asks.
    let sizes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = sizes.clone();
    let render: still::Render = std::sync::Arc::new(move |bytes: Vec<u8>, size: (u32, u32)| {
        seen.lock().unwrap().push(size);
        Ok(I420::filled(size.0, size.1, (bytes[0], 128, 128)))
    });
    let load: still::Load =
        std::sync::Arc::new(|n| Box::pin(async move { Ok(vec![60 + 40 * n as u8]) }));
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let (s, mut states) = still::show(&t, link, 3, 0, load, render, still::Coder::Pcm, None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    // The grey of a still as the device got it: the first sample of the first I_PCM macroblock, after the slice
    // header, 384 bytes a macroblock.
    let grey = |au: &[u8]| -> u8 {
        let n = u32::from_be_bytes(au[..4].try_into().unwrap()) as usize;
        au[4..4 + n]
            .windows(4)
            .find(|w| w[0] == w[1] && w[1] == w[2] && w[2] == w[3])
            .unwrap()[0]
    };
    // Each turn is waited for until the device has the picture's whole burst (not for a time): the newest picture
    // wins, so one turned to while the last was still on its way is skipped, or cuts that burst short.
    let shown = |want: u8| {
        let log = f.log.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(60), async {
                loop {
                    {
                        let l = log.lock().unwrap();
                        let n = l.frames.len();
                        if n >= 3 && l.frames[n - 3..].iter().all(|(_, au)| grey(au) == want) {
                            return;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("the device never got the picture of grey {want}"));
        }
    };
    let mut seen_states = Vec::new();
    let first = wait_for(&mut states, "playing", &mut seen_states).await;
    assert_eq!(
        (first["photo_index"].clone(), first["photos"].clone()),
        (serde_json::json!(0), serde_json::json!(3))
    );
    shown(60).await;
    s.ask(crate::tvs::Ask::Cmd(serde_json::json!({"do": "next"})))
        .await
        .unwrap();
    shown(100).await;
    s.ask(crate::tvs::Ask::Cmd(
        serde_json::json!({"do": "photo_index", "index": 2}),
    ))
    .await
    .unwrap();
    shown(140).await;
    s.ask(crate::tvs::Ask::Cmd(serde_json::json!({"do": "prev"})))
        .await
        .unwrap();
    shown(100).await;
    assert!(s
        .ask(crate::tvs::Ask::Cmd(
            serde_json::json!({"do": "photo_index", "index": 7})
        ))
        .await
        .is_err());
    let last = s.state();
    assert_eq!(last["photo_index"], 1, "{last}");
    s.ask(crate::tvs::Ask::Stop).await.unwrap();
    let end = wait_for(&mut states, "stopped", &mut seen_states).await;
    assert_eq!(end["reason"], "sender");
    // The session is torn down (a stop waits for it a while, then lets go: on a busy machine it comes after).
    tokio::time::timeout(Duration::from_secs(30), async {
        while !f
            .log
            .lock()
            .unwrap()
            .requests
            .iter()
            .any(|r| r.starts_with("TEARDOWN"))
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("no TEARDOWN");
    // The device's 720p screen, each photo once, in the order turned to: 0, 1, 2, 1.
    assert!(sizes.lock().unwrap().iter().all(|s| *s == (1280, 720)));
    let l = f.log.lock().unwrap();
    assert!(l.bad_frames.is_empty(), "{:?}", l.bad_frames);
    assert_eq!(l.codec_packets.len(), 1, "one size, one codec packet");
    let greys: Vec<u8> = l
        .frames
        .iter()
        .map(|(h, au)| {
            assert_eq!(h[5], 0x10, "every still is an IDR");
            let n = u32::from_be_bytes(au[..4].try_into().unwrap()) as usize;
            assert_eq!(au[4], 0x65);
            assert!(n > 3600 * 384, "a whole 1280x720 picture");
            grey(au)
        })
        .collect();
    // Each turn goes three times over (XGIMI's decoder shows a picture once two more have come after it), and again
    // when the TV asks for a keyframe (the fake does so at once): the same picture.
    let mut runs: Vec<(u8, usize)> = Vec::new();
    for g in &greys {
        match runs.last_mut() {
            Some((last, n)) if last == g => *n += 1,
            _ => runs.push((*g, 1)),
        }
    }
    assert!(runs.iter().all(|(_, n)| *n >= 3), "{runs:?}");
    let mut greys = greys;
    greys.dedup();
    assert_eq!(greys, [60, 100, 140, 100]);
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

// ---------- a TV that ends the picture at once (an Android TV behind its screensaver, XGIMI 2026-12-04) ----------

/// Links again to `t` as `run_waking` asks, counting the wakes.
fn again_counted(t: &Target, woken: &Arc<AtomicU32>) -> super::screen::Again {
    let (t, woken) = (t.clone(), woken.clone());
    Arc::new(move || {
        let (t, woken) = (t.clone(), woken.clone());
        Box::pin(async move {
            woken.fetch_add(1, Ordering::Relaxed);
            session::link(&t, &Auth::None)
                .await
                .map_err(|e| e.to_string())
        })
    })
}

/// When `mirror_to_sleepy` stops a session that still runs.
enum Until {
    /// After this long: for a TV that ends the session itself, only a bound (a minute) a busy machine never reaches.
    After(Duration),
    /// Once the fake TV got more than this many frames (a minute at most): however long a busy machine takes.
    Frames(usize),
}

/// Mirrors a picture every 50 ms to a fake TV set up as `cfg` (`run_waking`, woken by `again` when given) and stops
/// it at `stop` if it still runs. Returns the end, the keyframes asked for and the fake.
async fn mirror_to_sleepy(
    cfg: fake::Config,
    again: impl FnOnce(&Target) -> Option<super::screen::Again>,
    stop: Until,
) -> (super::screen::End, u32, Fake) {
    use super::screen::{run_waking, Frame, Options, Screen};
    let f = Fake::start(cfg).await;
    let t = target(f.addr, Proto::AirPlay2);
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let o = Options {
        latency: "normal".into(),
        ..Default::default()
    };
    let s = Screen::start(&t, link, &o)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let (frames, frx) = mpsc::channel(4);
    let (asks, arx) = mpsc::channel(4);
    let keyframes = Arc::new(AtomicU32::new(0));
    let k = keyframes.clone();
    let again = again(&t);
    let mut run = tokio::spawn(async move {
        run_waking(
            s,
            &t,
            &o,
            again,
            frx,
            None,
            arx,
            move || {
                k.fetch_add(1, Ordering::Relaxed);
            },
            session::Stats::default(),
        )
        .await
    });
    tokio::spawn(async move {
        for i in 0u8.. {
            let f = Frame {
                data: access_unit(i % 10 == 0, i),
                at: Instant::now(),
            };
            if frames.send(f).await.is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    });
    let log = f.log.clone();
    let stop = async move {
        match stop {
            Until::After(d) => tokio::time::sleep(d).await,
            Until::Frames(n) => {
                let until = Instant::now() + Duration::from_secs(60);
                while log.lock().unwrap().frames.len() <= n && Instant::now() < until {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    };
    let end = tokio::select! {
        end = &mut run => Some(end.unwrap()),
        _ = stop => None,
    };
    let end = match end {
        Some(end) => end,
        None => {
            let (tx, rx) = oneshot::channel();
            asks.send((Ask::Stop, tx)).await.unwrap();
            rx.await.unwrap().unwrap();
            run.await.unwrap()
        }
    };
    (end, keyframes.load(Ordering::Relaxed), f)
}

fn records(f: &Fake) -> usize {
    let l = f.log.lock().unwrap();
    l.requests
        .iter()
        .filter(|r| r.starts_with("RECORD"))
        .count()
}

#[test]
fn only_an_end_by_the_device_soon_after_the_start_is_at_once() {
    use super::screen::End;
    let gone = End::new("gone", "the device went away");
    assert!(gone.at_once(Duration::from_secs(1)));
    assert!(End::new("receiver", "x").at_once(Duration::from_millis(3900)));
    assert!(!gone.at_once(Duration::from_secs(5)));
    assert!(!End::new("sender", "stopped").at_once(Duration::from_secs(1)));
    assert!(!End::new("error", "x").at_once(Duration::from_secs(1)));
    assert!(gone.asleep().detail.contains("screensaver"));
}

#[tokio::test]
async fn a_tv_that_ends_the_picture_at_once_is_woken_and_shown_it_again_once() {
    let woken = Arc::new(AtomicU32::new(0));
    let cfg = fake::Config {
        lose: None,
        ends: 1,
        ..tv()
    };
    let (end, keyframes, f) =
        mirror_to_sleepy(cfg, |t| Some(again_counted(t, &woken)), Until::Frames(10)).await;
    assert_eq!(end.reason, "sender", "{end:?}");
    assert_eq!(woken.load(Ordering::Relaxed), 1);
    assert_eq!(records(&f), 2, "a second session");
    assert!(keyframes >= 1, "a keyframe asked for the new session");
    let l = f.log.lock().unwrap();
    assert_eq!(l.ended, 1);
    assert!(l.bad_frames.is_empty(), "{:?}", l.bad_frames);
    assert!(!l.codec_packets.is_empty());
    assert!(l.frames.len() > 10, "{}", l.frames.len());
}

#[tokio::test]
async fn a_tv_that_ends_it_at_once_again_is_said_to_be_asleep() {
    let woken = Arc::new(AtomicU32::new(0));
    let cfg = fake::Config {
        lose: None,
        ends: 5,
        ..tv()
    };
    let (end, _, f) = mirror_to_sleepy(
        cfg,
        |t| Some(again_counted(t, &woken)),
        Until::After(Duration::from_secs(60)),
    )
    .await;
    assert_eq!(end.reason, "gone", "{end:?}");
    assert!(end.detail.contains("screensaver"), "{}", end.detail);
    assert_eq!(woken.load(Ordering::Relaxed), 1, "woken once");
    assert_eq!(f.log.lock().unwrap().ended, 2);
}

#[tokio::test]
async fn without_a_way_to_wake_it_the_end_says_it_may_be_asleep() {
    let cfg = fake::Config {
        lose: None,
        ends: 1,
        ..tv()
    };
    let (end, _, f) = mirror_to_sleepy(cfg, |_| None, Until::After(Duration::from_secs(60))).await;
    assert_eq!(end.reason, "gone", "{end:?}");
    assert!(
        end.detail.contains("closed the connection at POST"),
        "{}",
        end.detail
    );
    assert!(end.detail.contains("screensaver"), "{}", end.detail);
    assert_eq!(records(&f), 1);
}

#[tokio::test]
async fn a_tv_that_ends_the_picture_later_is_not_woken() {
    let woken = Arc::new(AtomicU32::new(0));
    // Its 4th /feedback, 6 s in: past `AT_ONCE`.
    let cfg = fake::Config {
        lose: None,
        ends: 1,
        ends_at: 4,
        ..tv()
    };
    let (end, _, f) = mirror_to_sleepy(
        cfg,
        |t| Some(again_counted(t, &woken)),
        Until::After(Duration::from_secs(60)),
    )
    .await;
    assert_eq!(end.reason, "gone", "{end:?}");
    assert!(!end.detail.contains("screensaver"), "{}", end.detail);
    assert_eq!(woken.load(Ordering::Relaxed), 0);
    assert_eq!(records(&f), 1);
}

#[tokio::test]
async fn a_photo_the_tv_ends_at_once_is_shown_again_after_a_cast_launch_wakes_it() {
    use super::still::{self, I420};
    let f = Fake::start(fake::Config {
        lose: None,
        ends: 1,
        ..tv()
    })
    .await;
    let t = target(f.addr, Proto::AirPlay2);
    // The same TV's Google Cast way.
    let cast = crate::tvs::fake_cast::FakeCast::start(10.0).await;
    let txt = crate::tvs::txt_map(&[
        b"id=1c4f3a2b9d8e7f60a1b2c3d4e5f60718".to_vec(),
        b"md=XGIMI MoGo 4".to_vec(),
        b"fn=Projector".to_vec(),
        b"ca=4101".to_vec(),
    ]);
    let d = crate::tvs::mdns::device("127.0.0.1", cast.port, &txt).unwrap();
    let again: super::screen::Again = {
        let t = t.clone();
        Arc::new(move || {
            let (t, d) = (t.clone(), d.clone());
            Box::pin(async move {
                crate::tvs::castv2::wake(&d).await?;
                session::link(&t, &Auth::None)
                    .await
                    .map_err(|e| e.to_string())
            })
        })
    };
    let render: still::Render =
        Arc::new(|_, size: (u32, u32)| Ok(I420::filled(size.0, size.1, (90, 128, 128))));
    let load: still::Load = Arc::new(|_| Box::pin(async { Ok(vec![0]) }));
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let (s, mut states) = still::show(&t, link, 1, 0, load, render, still::Coder::Pcm, Some(again))
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let mut seen = Vec::new();
    wait_for(&mut states, "playing", &mut seen).await;
    // The photo in a second session, after the wake (a loaded test run may take a while).
    let records = |l: &fake::Log| {
        l.requests
            .iter()
            .filter(|r| r.starts_with("RECORD"))
            .count()
    };
    for _ in 0..1000 {
        if records(&f.log.lock().unwrap()) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    until(&f, "the photo's frames in the second session", |l| {
        records(l) >= 2 && !l.frames.is_empty()
    })
    .await;
    assert_ne!(s.state()["state"], "stopped", "{seen:?}");
    {
        // Launched and stopped again: nothing of Cast stays on the TV.
        let tv = cast.tv.lock().unwrap();
        let receiver: Vec<&str> = tv
            .log
            .iter()
            .filter(|l| l.starts_with("receiver"))
            .map(String::as_str)
            .collect();
        assert_eq!(receiver, ["receiver LAUNCH", "receiver STOP"]);
        assert!(tv.app.is_none());
    }
    {
        let l = f.log.lock().unwrap();
        assert_eq!(l.ended, 1);
        assert_eq!(records(&l), 2, "the photo in a second session");
    }
    s.ask(crate::tvs::Ask::Stop).await.unwrap();
    let end = wait_for(&mut states, "stopped", &mut seen).await;
    assert_eq!(end["reason"], "sender");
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
        audio: true,
        ..Default::default()
    };
    Screen::start(&t, link, &o)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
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

/// LUCH-72: a TV that answers the screen's sound SETUP with 200 and no property list has said nothing (as the
/// session's SETUP in LUCH-48): the screen goes on, its picture set up, without sound.
#[tokio::test]
async fn a_sound_setup_answered_without_a_property_list_goes_on_without_sound() {
    use super::screen::{Options as ScreenOptions, Screen};
    let f = Fake::start(fake::Config {
        empty_audio_setup: true,
        lose: None,
        ..tv()
    })
    .await;
    let t = target(f.addr, Proto::AirPlay2);
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let o = ScreenOptions {
        latency: "normal".into(),
        audio: true,
        ..Default::default()
    };
    let _s = Screen::start(&t, link, &o)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let l = f.log.lock().unwrap();
    assert!(l.setup_stream.is_some(), "the sound's SETUP was asked");
    assert!(l.setup_video.is_some(), "the picture's SETUP came after it");
}

/// Our file server, for the fake TV on this computer.
fn files() -> crate::cast::FileServer {
    let lo = std::net::Ipv4Addr::LOCALHOST;
    crate::cast::FileServer::start(lo, lo).unwrap()
}

/// LUCH-48: a receiver that answers the session's SETUP with 200 and no property list ("SETUP: not a binary property
/// list") has said nothing that is needed (its events and timing ports are optional): the sound, the screen and a
/// link go on without them.
#[tokio::test]
async fn a_session_setup_answered_without_a_property_list_goes_on() {
    let f = Fake::start(fake::Config {
        empty_setup: true,
        ..fake::Config::default()
    })
    .await;
    let o = Options {
        delay: Duration::from_millis(300),
        volume: None,
    };
    let s = match Session::start(&target(f.addr, Proto::AirPlay2), &Auth::None, &o).await {
        Ok(s) => s,
        Err(e) => panic!("{e}"),
    };
    let p = play(s);
    p.feed(&tone(4410)).await;
    until(&f, "audio after an empty SETUP answer", |l| {
        l.audio.len() >= 12
    })
    .await;
    p.ask(Ask::Stop).await.unwrap();

    use super::screen::{Options as ScreenOptions, Screen};
    let f = Fake::start(fake::Config {
        empty_setup: true,
        lose: None,
        ..tv()
    })
    .await;
    let t = target(f.addr, Proto::AirPlay2);
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let o = ScreenOptions {
        latency: "normal".into(),
        audio: true,
        ..Default::default()
    };
    Screen::start(&t, link, &o)
        .await
        .unwrap_or_else(|e| panic!("{e}"));

    let f = Fake::start(fake::Config {
        empty_setup: true,
        lose: None,
        ..tv()
    })
    .await;
    let t = target(f.addr, Proto::AirPlay2);
    let srv = files();
    let dir = std::env::temp_dir().join(format!("luch-ap-{}", crate::cast::token()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("film.mp4");
    std::fs::write(&file, b"\x00\x00\x00\x18ftypmp42 and the rest").unwrap();
    let m = crate::tvs::Media {
        url: srv.share(&file, "video/mp4"),
        mime: "video/mp4".into(),
        ours: true,
        ..Default::default()
    };
    let link = session::link(&t, &Auth::None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    let http: super::play::Http = Arc::new(crate::relay::PlainHttp);
    let (s, _states) = super::play::play(&t, "airplay:aabbcc001122", link, m, &http, None)
        .await
        .unwrap_or_else(|e| panic!("{e}"));
    s.ask(crate::tvs::Ask::Stop).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
