//! A whole session from the tray's code path (`show`) against each fake TV, with the made-up screen and sound: the
//! fake Chromecast, the fake Apple TV (paired with the code it shows) and an AirPlay speaker, and the fake Miracast
//! sink that asks for a PIN. Each must see pictures and sound, and the end asked here.

use std::{
    sync::{atomic::Ordering, Arc, Mutex},
    time::Duration,
};

use super::*;
use crate::tvs::{
    airplay::fake::{self, Fake},
    fake_cast::FakeCast,
    fake_dlna::FakeRenderer,
    live_ts::tests::{nal_types, packets, pes},
    ssdp, txt_map,
    wfd::ts::{PAT_PID, PMT_PID, TS, VIDEO_PID},
    wfd::{fake_sink::FakeSink, tests::MICROSOFT},
};

/// The tray, as far as a session sees it: the steps told, the codes asked and the answer it types (those of
/// `script` first, one per question, then `answer`).
#[derive(Default)]
struct TestUi {
    answer: Option<String>,
    script: Mutex<std::collections::VecDeque<Option<String>>>,
    steps: Mutex<Vec<Step>>,
    asked: Mutex<Vec<Code>>,
}

impl Ui for TestUi {
    fn step(&self, s: Step) {
        self.steps.lock().unwrap().push(s);
    }

    fn code(&self, c: Code) -> Option<String> {
        self.asked.lock().unwrap().push(c);
        let next = self.script.lock().unwrap().pop_front();
        next.unwrap_or_else(|| self.answer.clone())
    }
}

fn options(dir: &std::path::Path) -> Options {
    Options {
        sound: true,
        sound_only: false,
        kbps: 0,
        sender_id: "0b6f6a3e-test".into(),
        host: "Office PC".into(),
        dir: dir.to_path_buf(),
        cast_way: None,
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("luch-show-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Starts `show` on its own task; the signals stop it.
fn start(
    d: Device,
    o: Options,
    ui: Arc<TestUi>,
) -> (
    Arc<Signals>,
    Arc<Synthetic>,
    tokio::task::JoinHandle<Result<String, String>>,
) {
    start_with(d, o, ui, Synthetic::default())
}

/// `start` with a made-up source of the test's own.
fn start_with(
    d: Device,
    o: Options,
    ui: Arc<TestUi>,
    src: Synthetic,
) -> (
    Arc<Signals>,
    Arc<Synthetic>,
    tokio::task::JoinHandle<Result<String, String>>,
) {
    let signals = Arc::new(Signals::default());
    let src = Arc::new(src);
    let (s, p) = (signals.clone(), src.clone());
    let run = tokio::spawn(async move { show(&d, &o, p, ui, s).await });
    (signals, src, run)
}

/// `start` with a tray of the test's own.
fn start_any(
    d: Device,
    o: Options,
    ui: Arc<dyn Ui>,
) -> (
    Arc<Signals>,
    Arc<Synthetic>,
    tokio::task::JoinHandle<Result<String, String>>,
) {
    let signals = Arc::new(Signals::default());
    let src = Arc::new(Synthetic::default());
    let (s, p) = (signals.clone(), src.clone());
    let run = tokio::spawn(async move { show(&d, &o, p, ui, s).await });
    (signals, src, run)
}

async fn until(what: &str, ok: impl Fn() -> bool) {
    for _ in 0..500 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("never: {what}");
}

async fn stop(
    signals: &Signals,
    run: tokio::task::JoinHandle<Result<String, String>>,
) -> Result<String, String> {
    signals.stop.store(true, Ordering::Relaxed);
    tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the session did not end")
        .unwrap()
}

#[test]
fn a_screen_fits_in_the_largest_picture_with_its_shape() {
    assert_eq!(fit((2560, 1440), MAX), (1920, 1080));
    assert_eq!(fit((1920, 1200), MAX), (1728, 1080));
    assert_eq!(fit((1280, 720), MAX), (1280, 720), "never larger");
    assert_eq!(fit((3440, 1440), (1920, 1080)), (1920, 804));
}

/// A Chromecast fills its screen with the picture: it gets 16:9, with the screen whole inside it.
/// An AirPlay device is told its picture's size in every codec packet: the screen fitted into the device's, and on a
/// PC that encodes H.264 only on the processor (no hardware encoder, LUCH_ENCODER=software) within 1080p, as every
/// other show's software encoder is (quality::software_cap), so what is told is what is encoded.
#[test]
fn an_airplay_picture_is_within_1080p_when_only_the_processor_encodes() {
    assert_eq!(
        airplay_size((3840, 2160), (3840, 2160), false),
        (3840, 2160)
    );
    assert_eq!(airplay_size((3840, 2160), (3840, 2160), true), (1920, 1080));
    assert_eq!(airplay_size((1920, 1200), (3840, 2160), true), (1728, 1080));
    assert_eq!(
        airplay_size((2560, 1440), (1920, 1080), false),
        (1920, 1080)
    );
    assert_eq!(airplay_size((1280, 720), (3840, 2160), true), (1280, 720));
}

#[test]
fn a_cast_tv_gets_a_16_by_9_picture_the_screen_fits_in() {
    assert_eq!(widened((1920, 1200)), (2134, 1200));
    assert_eq!(fit(widened((1920, 1200)), MAX), (1920, 1080));
    assert_eq!(fit(widened((2560, 1600)), MAX), (1920, 1080));
    assert_eq!(widened((3440, 1440)), (3440, 1935));
    assert_eq!(fit(widened((3440, 1440)), MAX), (1920, 1080));
    assert_eq!(widened((1920, 1080)), (1920, 1080));
    assert_eq!(fit(widened((1280, 720)), MAX), (1280, 720), "never larger");
}

/// 48 kHz in, 44.1 kHz out: 147 frames for every 160, whatever the blocks' sizes, and a tone comes out the same tone.
#[test]
fn the_sound_for_airplay_is_resampled_to_44_1_khz() {
    let mut r = Resampler::default();
    let tone = |i: usize, rate: f64| {
        (0.5 * (2.0 * std::f64::consts::PI * 1000.0 * i as f64 / rate).sin()) as f32
    };
    let input: Vec<f32> = (0..48_000).flat_map(|i| [tone(i, 48_000.0); 2]).collect();
    let mut out = Vec::new();
    for block in input.chunks(2 * 333) {
        out.extend(r.push(block));
    }
    let frames = out.len() / 2;
    assert!((44_095..=44_100).contains(&frames), "{frames} frames");
    // Each output frame is the tone at its moment at 44.1 kHz, within a little of the interpolation's error.
    for i in 10..frames - 10 {
        let want = tone(i, 44_100.0) * 32767.0;
        assert!(
            (out[2 * i] as f32 - want).abs() < 40.0,
            "frame {i}: {} vs {want}",
            out[2 * i]
        );
        assert_eq!(out[2 * i], out[2 * i + 1]);
    }
}

/// Cast Streaming from the tray's path: the mirroring app launched, H.264 at the size the screen makes, Opus first,
/// every frame put together on the TV as it was encoded here, and the app closed at the end.
#[tokio::test(flavor = "multi_thread")]
async fn a_chromecast_shows_the_screen_and_plays_the_sound() {
    let fake = FakeCast::start(600.0).await;
    let txt = txt_map(&[
        b"id=1c4f".to_vec(),
        b"fn=Living room TV".to_vec(),
        b"ca=4101".to_vec(),
    ]);
    let d = crate::tvs::mdns::device("127.0.0.1", fake.port, &txt).unwrap();
    let ui = Arc::new(TestUi::default());
    let dir = temp_dir("cast");
    let (signals, src, run) = start(d, options(&dir), ui.clone());
    until("the mirroring app", || fake.mirrored().is_some()).await;
    let m = fake.mirrored().unwrap();
    until("pictures and sound on the TV", || {
        let m = m.lock().unwrap();
        m.of(m.video).len() >= 20 && m.of(m.audio).len() >= 40
    })
    .await;
    {
        let m = m.lock().unwrap();
        let video = m.of(m.video);
        assert!(video[0].key);
        assert_eq!(video[0].data, Synthetic::au(0, true));
        assert_eq!(video[1].data, Synthetic::au(1, false));
    }
    assert_eq!(
        src.asked.lock().unwrap()[0],
        Encode {
            width: 1920,
            height: 1080,
            fps: 60,
            kbps: crate::quality::kbps(0, (1920, 1080)),
            baseline: false,
            buffered: false
        }
    );
    {
        let t = fake.tv.lock().unwrap();
        assert_eq!(t.app_id, cast_stream::MIRRORING_APP);
        let taken: Vec<&str> = t.offer["offer"]["supportedStreams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["codecName"].as_str().unwrap())
            .collect();
        assert_eq!(&taken[..1], ["h264"]);
        assert!(
            taken.contains(&"opus") && taken.contains(&"aac"),
            "{taken:?}"
        );
    }
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
    assert!(fake.tv.lock().unwrap().app.is_none(), "the app is closed");
    let steps = ui.steps.lock().unwrap().clone();
    assert_eq!(
        steps,
        [
            Step::Connecting,
            Step::AllowOnTv,
            Step::Showing {
                way: Kind::Cast,
                sound_only: false
            }
        ]
    );
}

/// A Chromecast without Opus gets AAC made of the same sound; the session ends when the TV closes the app.
#[tokio::test(flavor = "multi_thread")]
async fn a_chromecast_without_opus_gets_aac_and_ends_from_the_tv() {
    let fake = FakeCast::start(600.0).await;
    fake.tv.lock().unwrap().takes = vec!["h264", "aac"];
    let txt = txt_map(&[b"id=2a".to_vec(), b"fn=Bedroom TV".to_vec()]);
    let d = crate::tvs::mdns::device("127.0.0.1", fake.port, &txt).unwrap();
    let (signals, _src, run) = start(d, options(&temp_dir("aac")), Arc::default());
    until("the mirroring app", || fake.mirrored().is_some()).await;
    let m = fake.mirrored().unwrap();
    until("AAC frames", || {
        let m = m.lock().unwrap();
        m.of(m.audio).len() >= 10
    })
    .await;
    {
        let m = m.lock().unwrap();
        // ADTS frames from the encoder (the fake codec in the tests).
        assert!(m.of(m.audio).iter().all(|g| g.data[..2] == [0xff, 0xf1]));
    }
    fake.take_over();
    let end = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(end.contains("stopped on the TV"), "{end}");
    assert!(
        signals.stop.load(Ordering::Relaxed),
        "the capture stops too"
    );
}

/// The picture breaking off mid-session (a lost GPU, a failed encoder) ends the session with the reason, not as a
/// stop: the tray tells it as a failure. The TV's app is closed all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_picture_that_breaks_off_ends_the_session_with_the_reason() {
    let fake = FakeCast::start(600.0).await;
    let txt = txt_map(&[b"id=3b".to_vec(), b"fn=Living room TV".to_vec()]);
    let d = crate::tvs::mdns::device("127.0.0.1", fake.port, &txt).unwrap();
    let signals = Arc::new(Signals::default());
    let src = Arc::new(Synthetic {
        fail_after: Some(12),
        ..Default::default()
    });
    let (s, o) = (signals.clone(), options(&temp_dir("fail")));
    let run = tokio::spawn(async move { show(&d, &o, src, Arc::new(TestUi::default()), s).await });
    until("the mirroring app", || fake.mirrored().is_some()).await;
    let m = fake.mirrored().unwrap();
    let end = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the session did not end")
        .unwrap();
    assert_eq!(
        end,
        Err("Screen capture stopped: the graphics card was reset".to_string())
    );
    let pictures = {
        let m = m.lock().unwrap();
        m.of(m.video).len()
    };
    assert!(pictures <= 12, "{pictures} pictures");
    until("the app closed", || fake.tv.lock().unwrap().app.is_none()).await;
}

fn airplay_tv(f: &Fake, model: &str, features: u64) -> Device {
    let txt = txt_map(&[
        b"deviceid=AA:BB:CC:00:11:22".to_vec(),
        format!("model={model}").into_bytes(),
        format!("features={:#x},{:#x}", features as u32, features >> 32).into_bytes(),
    ]);
    crate::tvs::airplay::from_airplay("Living room TV", "127.0.0.1", f.addr.port(), &txt).unwrap()
}

/// An Apple TV that shows a code: the tray asks for it, the pairing is kept, and the screen and its sound follow.
/// The second time the kept pairing lets us in without a code.
#[tokio::test(flavor = "multi_thread")]
async fn an_apple_tv_pairs_with_its_code_and_mirrors() {
    let f = Fake::start(fake::Config {
        tv: true,
        lose: None,
        pairing: fake::Pairing::Code("4821".into()),
        ..Default::default()
    })
    .await;
    // Screen mirroring (7), sound (9), transient pairing (48): an AirPlay 2 TV.
    let mut d = airplay_tv(&f, "AppleTV14,1", 1 << 7 | 1 << 9 | 1 << 48);
    // Its own id: a TV that showed a code is remembered for the run (airplay::showed_code), and the transient TVs of
    // the other tests share the fake's.
    d.id = "airplay:test-apple-tv-code".into();
    let dir = temp_dir("airplay");
    let ui = Arc::new(TestUi {
        answer: Some("4821".into()),
        ..Default::default()
    });
    let (signals, src, run) = start(d.clone(), options(&dir), ui.clone());
    until("pictures on the TV", || {
        f.log.lock().unwrap().frames.len() >= 10
    })
    .await;
    until("sound on the TV", || {
        f.log.lock().unwrap().audio.len() >= 10
    })
    .await;
    assert_eq!(
        ui.asked.lock().unwrap().clone(),
        [Code::AirPlay {
            hint: Some(4),
            wait_s: 0
        }]
    );
    {
        let l = f.log.lock().unwrap();
        assert!(l.pin_shown);
        assert!(l.bad_frames.is_empty(), "{:?}", l.bad_frames);
        // The first picture as encoded here (AirPlay carries it length-prefixed).
        assert!(l.frames[0].1.windows(3).any(|w| w == [0x65, 0x88, 0x84]));
    }
    let e = src.asked.lock().unwrap()[0];
    assert_eq!(e.width * 9, e.height * 16, "the screen's shape: {e:?}");
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
    assert!(std::fs::read_to_string(dir.join("airplay.json"))
        .unwrap()
        .contains("airplay:test-apple-tv-code"));

    let ui = Arc::new(TestUi::default());
    let frames = f.log.lock().unwrap().frames.len();
    let (signals, _src, run) = start(d, options(&dir), ui.clone());
    until("pictures again", || {
        f.log.lock().unwrap().frames.len() >= frames + 10
    })
    .await;
    assert!(
        ui.asked.lock().unwrap().is_empty(),
        "no code the second time"
    );
    stop(&signals, run).await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

/// The tray's code window, as far as the gate sees it: while it is open, a click again on the TV starts nothing.
struct HeldUi {
    id: String,
    held: Mutex<Option<String>>,
}

impl Ui for HeldUi {
    fn step(&self, _s: Step) {}

    fn code(&self, _c: Code) -> Option<String> {
        *self.held.lock().unwrap() = airplay_held(&self.id, "Living room TV");
        None
    }
}

/// LUCH-6K: while the code window is open for a TV, a click on it again starts nothing (it would end that window
/// and put a new code on the TV) and says why; given up, it may start again.
#[tokio::test(flavor = "multi_thread")]
async fn an_airplay_tv_whose_code_waits_gets_no_new_try() {
    let f = Fake::start(fake::Config {
        tv: true,
        lose: None,
        pairing: fake::Pairing::Code("4821".into()),
        ..Default::default()
    })
    .await;
    let mut d = airplay_tv(&f, "50UK6550PLD", 1 << 7 | 1 << 9 | 1 << 38 | 1 << 26);
    d.id = "airplay:test-code-waits".into();
    let dir = temp_dir("airplay-waits");
    let ui = Arc::new(HeldUi {
        id: d.id.clone(),
        held: Mutex::new(None),
    });
    let (_signals, _src, run) = start_any(d.clone(), options(&dir), ui.clone());
    let e = run.await.unwrap().unwrap_err();
    assert!(e.starts_with(NO_CODE_ENTERED), "{e}");
    let held = ui
        .held
        .lock()
        .unwrap()
        .clone()
        .expect("held while the window was open");
    assert!(held.contains("pairing with it now"), "{held}");
    assert_eq!(
        airplay_held(&d.id, "Living room TV"),
        None,
        "given up: free again"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// LUCH-6K and the LG field report (luchd 0.7.3): a TV that says "pair once" (status flag 9, as OwnTone and pyatv
/// read it: pairing needed) is asked for its code straight away, the first time too: no transient pairing first,
/// which such a TV checks against its code and counts as a wrong one (as luchd's link, the Mac's AirPlayGate).
#[tokio::test(flavor = "multi_thread")]
async fn an_airplay_tv_that_showed_a_code_goes_straight_to_it() {
    // As an LG says it: "pair once" in its flags, a transient pairing refused, the code shown after /pair-pin-start.
    let f = Fake::start(fake::Config {
        tv: true,
        lose: None,
        pairing: fake::Pairing::Code("4821".into()),
        pin_in_info: false,
        ..Default::default()
    })
    .await;
    let mut d = airplay_tv(&f, "50UK6550PLD", 1 << 7 | 1 << 9 | 1 << 38 | 1 << 26);
    d.id = "airplay:test-pin-first".into();
    let dir = temp_dir("airplay-pin-first");
    let ui = Arc::new(TestUi::default());
    let (_signals, _src, run) = start(d.clone(), options(&dir), ui.clone());
    let e = run.await.unwrap().unwrap_err();
    assert!(e.starts_with(NO_CODE_ENTERED), "{e}");
    let (transient, pins) = {
        let l = f.log.lock().unwrap();
        (l.transient_m1s, l.pin_starts)
    };
    assert_eq!(
        (transient, pins),
        (0, 1),
        "its code at once, no transient try"
    );
    let (_signals, _src, run) = start(d.clone(), options(&dir), ui.clone());
    let e = run.await.unwrap().unwrap_err();
    assert!(e.starts_with(NO_CODE_ENTERED), "{e}");
    let l = f.log.lock().unwrap();
    assert_eq!(l.transient_m1s, 0, "straight to its code");
    assert_eq!(l.pin_starts, 2);
    assert_eq!(ui.asked.lock().unwrap().len(), 2);
    let _ = std::fs::remove_dir_all(&dir);
}

/// LUCH-5J: a TV that locks pair-setup out after a wrong code (here longer than a code is kept through: 2 min) says
/// so on the next try, with how long to wait; until then nothing goes to it. The next show puts a new code on the TV
/// (`/pair-pin-start` only: nothing to refuse there), and the lockout is heard at M1, which goes only with a code
/// typed.
#[tokio::test(flavor = "multi_thread")]
async fn a_locked_out_airplay_tv_is_left_alone_and_says_how_long() {
    let f = Fake::start(fake::Config {
        tv: true,
        lose: None,
        pairing: fake::Pairing::Code("4821".into()),
        lock_after_wrong: Some(200),
        ..Default::default()
    })
    .await;
    let mut d = airplay_tv(&f, "50UK6550PLD", 1 << 7 | 1 << 9 | 1 << 38 | 1 << 26);
    d.id = "airplay:test-locked".into();
    let dir = temp_dir("airplay-locked");
    let ui = Arc::new(TestUi {
        answer: Some("0000".into()),
        ..Default::default()
    });
    let (_signals, _src, run) = start(d.clone(), options(&dir), ui.clone());
    let e = run.await.unwrap().unwrap_err();
    assert!(e.contains("wrong"), "{e}");
    assert_eq!(ui.asked.lock().unwrap().len(), 1);

    let (_signals, _src, run) = start(d.clone(), options(&dir), ui.clone());
    let e = run.await.unwrap().unwrap_err();
    assert!(
        e.contains("refuses new tries") && e.contains("try again in 4 min"),
        "{e}"
    );
    assert_eq!(ui.asked.lock().unwrap().len(), 2, "a new code, typed");
    let sent = f.log.lock().unwrap().requests.len();
    for _ in 0..5 {
        let (_signals, _src, run) = start(d.clone(), options(&dir), ui.clone());
        let e = run.await.unwrap().unwrap_err();
        assert!(e.contains("try again in"), "{e}");
    }
    assert_eq!(
        f.log.lock().unwrap().requests.len(),
        sent,
        "nothing sent meanwhile"
    );
    let held = airplay_held(&d.id, "Living room TV").unwrap();
    assert!(held.contains("try again in"), "{held}");
    let l = f.log.lock().unwrap();
    assert_eq!((l.pin_starts, l.setup_m1s, l.wrong_codes), (2, 2, 1));
    let _ = std::fs::remove_dir_all(&dir);
}

/// The LG field report (luchd 0.7.3, a 50UK6550PLD showed its code and refused it at once): the first show puts one
/// code on the TV and pair-setup waits for it; typed at once, within the TV's own backoff after the code it shows
/// (1 s), it goes again after it on the same connection and pairs: one code, no wrong code, and the screen follows.
#[tokio::test(flavor = "multi_thread")]
async fn an_lg_shows_one_code_and_pairs_with_it_typed_at_once() {
    let f = Fake::start(fake::Config::lg("6476", None)).await;
    let mut d = airplay_tv(&f, "50UK6550PLD", 1 << 7 | 1 << 9 | 1 << 38 | 1 << 26);
    d.id = "airplay:test-lg-one-code".into();
    let dir = temp_dir("airplay-lg-one-code");
    let ui = Arc::new(TestUi {
        answer: Some("6476".into()),
        ..Default::default()
    });
    let (signals, _src, run) = start(d.clone(), options(&dir), ui.clone());
    until("pictures on the TV", || {
        f.log.lock().unwrap().frames.len() >= 5
    })
    .await;
    assert_eq!(
        ui.asked.lock().unwrap().clone(),
        [Code::AirPlay {
            hint: Some(4),
            wait_s: 0
        }]
    );
    {
        let l = f.log.lock().unwrap();
        assert_eq!(
            (l.transient_m1s, l.pin_starts, l.setup_m1s, l.wrong_codes),
            (0, 1, 2, 0),
            "{:?}",
            l.requests
        );
    }
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An LG still in a longer backoff from tries before (30 s: more than a code typed waits, less than 2 min): the code
/// on its screen is asked for again with the wait (`wait_s`, the window counts it down), the connection kept and no
/// new code shown; one typed before the wait is over is refused here and sent nowhere; given up, the TV is left
/// alone for the rest of its wait.
#[tokio::test(flavor = "multi_thread")]
async fn an_lg_in_a_backoff_keeps_its_code_with_the_wait() {
    let f = Fake::start(fake::Config::lg("6476", Some(30))).await;
    let mut d = airplay_tv(&f, "50UK6550PLD", 1 << 7 | 1 << 9 | 1 << 38 | 1 << 26);
    d.id = "airplay:test-lg-backoff".into();
    let dir = temp_dir("airplay-lg-backoff");
    let ui = Arc::new(TestUi {
        script: Mutex::new([Some("6476".into()), Some("6476".into()), None].into()),
        ..Default::default()
    });
    let (_signals, _src, run) = start(d.clone(), options(&dir), ui.clone());
    let e = run.await.unwrap().unwrap_err();
    assert!(e.starts_with(NO_CODE_ENTERED), "{e}");
    let asked = ui.asked.lock().unwrap().clone();
    let waits: Vec<u64> = asked
        .iter()
        .map(|c| match c {
            Code::AirPlay { wait_s, .. } => *wait_s,
            c => panic!("{c:?}"),
        })
        .collect();
    assert_eq!(waits.len(), 3, "{asked:?}");
    assert_eq!(waits[0], 0);
    assert!(
        waits[1..].iter().all(|w| (28..=31).contains(w)),
        "{waits:?}"
    );
    {
        let l = f.log.lock().unwrap();
        assert_eq!(
            (l.pin_starts, l.setup_m1s, l.wrong_codes),
            (1, 1, 0),
            "the code typed early sent nowhere: {:?}",
            l.requests
        );
    }
    let held = airplay_held(&d.id, "Living room TV").expect("left alone for its wait");
    assert!(held.contains("try again in"), "{held}");
    let sent = f.log.lock().unwrap().requests.len();
    let (_signals, _src, run) = start(d.clone(), options(&dir), ui.clone());
    let e = run.await.unwrap().unwrap_err();
    assert!(e.contains("try again in"), "{e}");
    assert_eq!(f.log.lock().unwrap().requests.len(), sent);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A speaker shows nothing: "Show screen" on it plays this PC's sound alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_airplay_speaker_plays_the_sound_alone() {
    let f = Fake::start(fake::Config {
        lose: None,
        ..Default::default()
    })
    .await;
    let mut d = airplay_tv(&f, "Speaker1", 1 << 9 | 1 << 48);
    // Its own id: one try at a time goes to an AirPlay TV by its id (airplay_try), and the other tests' fakes share
    // the default one (under `cargo test airplay` one of them ran at the same time and it was "not tried").
    d.id = "airplay:test-speaker".into();
    let dir = temp_dir("speaker");
    let ui = Arc::new(TestUi::default());
    let (signals, src, run) = start(d, options(&dir), ui.clone());
    until("sound on the speaker", || {
        f.log.lock().unwrap().audio.len() >= 30
    })
    .await;
    assert!(src.asked.lock().unwrap().is_empty(), "no picture");
    assert!(ui.steps.lock().unwrap().contains(&Step::Showing {
        way: Kind::AirPlay,
        sound_only: true
    }));
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A Miracast sink on the LAN set to ask for a PIN: the plain invitation is refused, the secure way asks the tray
/// for the PIN it shows, and the picture and the sound come in its MPEG-TS.
#[tokio::test(flavor = "multi_thread")]
async fn a_miracast_sink_asks_for_its_pin_and_shows_the_screen() {
    let mut p = crate::tvs::wfd::tests::profile("Microsoft-Miracast/1.0", MICROSOFT);
    p.pin = Some("31415926");
    let sink = FakeSink::start(p).await;
    let ts = crate::tvs::wfd::fake_sink::capture_in_background(sink.rtp.try_clone().unwrap());
    let d = Device {
        id: "miracast:5f1c2e3d".into(),
        kind: Kind::Miracast,
        name: "Meeting room".into(),
        model: String::new(),
        address: sink.mice.ip(),
        port: sink.mice.port(),
        local: None,
        control: Control::Mice,
    };
    let ui = Arc::new(TestUi {
        answer: Some("31415926".into()),
        ..Default::default()
    });
    let (signals, src, run) = start(d, options(&temp_dir("mice")), ui.clone());
    until("pictures and sound in the stream", || {
        let t = ts.lock().unwrap();
        t.video.len() >= 20 && t.audio.len() >= 10
    })
    .await;
    assert_eq!(
        ui.asked.lock().unwrap().clone(),
        [Code::Digits(crate::tvs::wfd::mice::PIN_DIGITS)]
    );
    // The sink's only mode is 640x480 at 60 (MS-WFDPE's example), in baseline.
    let e = src.asked.lock().unwrap()[0];
    assert_eq!((e.width, e.height, e.fps), (640, 480, 60));
    assert!(ts.lock().unwrap().errors.is_empty());
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
}

// ---------- DLNA: the screen as a live MPEG-TS ----------

async fn dlna_tv() -> (FakeRenderer, Device) {
    let fake = FakeRenderer::start(36_000.0).await;
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    (fake, d)
}

/// A TV with DLNA alone: it is given the link of a live MPEG-TS of the screen (SetAVTransportURI, then Play), and
/// what it fetches from it starts with PAT, PMT and a keyframe. The picture is asked at 30 a second at the DLNA rate;
/// the end asked here stops the TV.
#[tokio::test(flavor = "multi_thread")]
async fn a_dlna_tv_plays_the_screen_as_a_live_stream() {
    let (fake, d) = dlna_tv().await;
    let ui = Arc::new(TestUi::default());
    let (signals, src, run) = start(d, options(&temp_dir("dlna")), ui.clone());
    until("the TV plays", || {
        let a = fake.actions();
        a.contains(&"Play".to_string())
            && a.iter().filter(|x| *x == "GetTransportInfo").count() >= 2
    })
    .await;
    {
        let av = fake.av.lock().unwrap();
        assert!(av.uri.ends_with("/screen.ts"), "{}", av.uri);
        assert!(
            av.meta.contains(&format!(
                "http-get:*:video/mp2t:{}",
                crate::tvs::live_ts::DLNA_LIVE
            )),
            "{}",
            av.meta
        );
        let f = &av.fetches[0];
        assert_eq!(f.status, 200);
        assert_eq!(f.headers["content-type"], "video/mp2t");
        assert!(!f.headers.contains_key("content-length"));
        assert!(f.headers["contentfeatures.dlna.org"].contains("DLNA.ORG_OP=00"));
        // Its first bytes: the tables, then a keyframe with its parameter sets.
        let whole = &f.start[..f.start.len() / TS * TS];
        assert!(whole.len() >= 20 * TS, "{} bytes", f.start.len());
        let p = packets(whole);
        assert_eq!(p[0].pid, PAT_PID);
        assert_eq!(p[1].pid, PMT_PID);
        let first = nal_types(&pes(whole, VIDEO_PID)[0]);
        assert!(first.contains(&7) && first.contains(&5), "{first:?}");
        // The sound goes as AAC with it.
        assert!(p[1].payload.windows(3).any(|w| w == [0x0f, 0xf1, 0x00]));
    }
    let e = src.asked.lock().unwrap()[0];
    assert_eq!(
        (e.fps, e.kbps),
        (crate::tvs::live_ts::FPS, crate::tvs::live_ts::KBPS)
    );
    assert!(ui.steps.lock().unwrap().contains(&Step::Showing {
        way: Kind::Dlna,
        sound_only: false
    }));
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
    assert_eq!(fake.actions().last().map(String::as_str), Some("Stop"));
}

/// Stopped with the TV's remote: the session ends and says so.
#[tokio::test(flavor = "multi_thread")]
async fn a_dlna_screen_stopped_on_the_tv_ends() {
    let (fake, d) = dlna_tv().await;
    let (_signals, _src, run) = start(d, options(&temp_dir("dlna-stop")), Arc::default());
    until("the TV plays", || {
        fake.av.lock().unwrap().state == "PLAYING"
    })
    .await;
    fake.press_stop();
    let r = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the session did not end")
        .unwrap();
    assert_eq!(r.unwrap(), "stopped on the TV");
}

/// A TV whose player takes no endless MPEG-TS refuses the link: the person is told so in words (not an error
/// report), and nothing is left running.
#[tokio::test(flavor = "multi_thread")]
async fn a_dlna_tv_that_will_not_play_the_stream_says_so_in_words() {
    let (fake, d) = dlna_tv().await;
    fake.av.lock().unwrap().refuse.push("video/mp2t".into());
    let name = d.name.clone();
    let (_signals, _src, run) = start(d, options(&temp_dir("dlna-no")), Arc::default());
    let r = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("the session did not end")
        .unwrap();
    let e = r.unwrap_err();
    assert!(e.starts_with(&name), "{e}");
    assert!(e.contains(crate::tvs::dlna::LIVE_REFUSED), "{e}");
    assert!(crate::pair::persons_answer(&e), "{e}");
}

// ---------- speakers: this PC's sound as a live HTTP stream ----------

fn sound_only(dir: &std::path::Path) -> Options {
    Options {
        sound_only: true,
        ..options(dir)
    }
}

fn cast_speaker(fake: &FakeCast, id: &str, model: &str) -> Device {
    let txt = txt_map(&[
        format!("id={id}").into_bytes(),
        b"fn=Kitchen".to_vec(),
        format!("md={model}").into_bytes(),
        b"ca=199172".to_vec(),
    ]);
    crate::tvs::mdns::device("127.0.0.1", fake.port, &txt).unwrap()
}

/// Reads a live link as a speaker does, from another thread: what came, and whether it ended (EOF) by `within`.
fn listen(url: &str, within: Duration) -> std::thread::JoinHandle<(usize, bool)> {
    use std::io::{Read, Write};
    let (_, host, port, path) = crate::relay::split_url(url).unwrap();
    let mut s = std::net::TcpStream::connect((host.as_str(), port)).unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .unwrap();
    s.set_read_timeout(Some(within)).unwrap();
    std::thread::spawn(move || {
        let (mut n, mut buf) = (0, [0u8; 4096]);
        loop {
            match s.read(&mut buf) {
                Ok(0) => return (n, true),
                Ok(k) => n += k,
                Err(_) => return (n, false),
            }
        }
    })
}

/// A Cast speaker group plays only what it fetches: the Default Media Receiver gets a LIVE load of this PC's sound
/// (AAC in ADTS here), whose start is the encoder's frames; stopped here, the receiver is stopped and every fetch
/// of the stream ends.
#[tokio::test(flavor = "multi_thread")]
async fn a_cast_speaker_group_plays_the_sound_as_a_live_stream() {
    let fake = FakeCast::start(600.0).await;
    let d = cast_speaker(&fake, "9a8b", crate::tvs::live_sound::CAST_GROUP_MODEL);
    assert_eq!(d.control, Control::CastSpeaker { group: true });
    let id = d.id.clone();
    let ui = Arc::new(TestUi::default());
    let (signals, _src, run) = start(d, sound_only(&temp_dir("group")), ui.clone());
    until("the group plays", || {
        fake.tv.lock().unwrap().state == "PLAYING"
    })
    .await;
    assert!(fake.mirrored().is_none(), "no Cast Streaming for a group");
    let url = {
        let t = fake.tv.lock().unwrap();
        assert_eq!(t.app_id, crate::tvs::castv2::DEFAULT_MEDIA_RECEIVER);
        let m = &t.loaded[0]["media"];
        assert_eq!(m["streamType"], "LIVE");
        assert_eq!(m["contentType"], "audio/aac");
        assert_eq!(m["metadata"]["metadataType"], 3);
        let f = &t.live_fetches[0];
        assert_eq!(f.headers["content-type"], "audio/aac");
        assert!(!f.headers.contains_key("content-length"));
        assert_eq!(f.start[..2], [0xff, 0xf1], "ADTS frames");
        t.loads[0].clone()
    };
    until("its volume reachable", || {
        crate::tvs::live_sound::is_playing(&id)
    })
    .await;
    let v = {
        let id = id.clone();
        tokio::task::spawn_blocking(move || {
            crate::tvs::live_sound::volume(&id, serde_json::json!({"t": "volume", "level": 30}))
        })
        .await
        .unwrap()
    };
    assert!(v.is_some_and(|r| r.is_ok()), "the group's volume");
    assert!((fake.tv.lock().unwrap().volume - 0.3).abs() < 0.01);
    let fetch = listen(&url, Duration::from_secs(5));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
    let (got, ended) = tokio::task::spawn_blocking(move || fetch.join().unwrap())
        .await
        .unwrap();
    assert!(got > 0 && ended, "{got} bytes, ended: {ended}");
    assert!(!crate::tvs::live_sound::is_playing(&id));
    until("the group's player closed", || {
        fake.tv.lock().unwrap().app.is_none()
    })
    .await;
    assert!(ui.steps.lock().unwrap().contains(&Step::Showing {
        way: Kind::Cast,
        sound_only: true
    }));
}

/// A Cast speaker with the audio mirroring app plays through Cast Streaming, a fraction of a second behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_cast_speaker_plays_through_cast_streaming() {
    let fake = FakeCast::start(600.0).await;
    let d = cast_speaker(&fake, "5e1", "Google Nest Mini");
    let (signals, _src, run) = start(d, sound_only(&temp_dir("nest")), Arc::default());
    until("the audio app", || fake.mirrored().is_some()).await;
    assert_eq!(fake.tv.lock().unwrap().app_id, cast_stream::AUDIO_APP);
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
    assert!(fake.tv.lock().unwrap().loaded.is_empty());
}

/// A Cast speaker without either mirroring app takes the live stream instead, and from then on is said to play
/// seconds behind.
#[tokio::test(flavor = "multi_thread")]
async fn a_cast_speaker_without_cast_streaming_takes_the_live_stream() {
    let fake = FakeCast::start(600.0).await;
    fake.tv.lock().unwrap().lacks = vec![cast_stream::AUDIO_APP, cast_stream::MIRRORING_APP];
    let d = cast_speaker(&fake, "6f2", "Google Home");
    let e = crate::tvs::Entry::from(&d);
    assert_eq!(
        crate::tvs::sound_ms(&e),
        Some(crate::tvs::live_sound::CAST_STREAM_MS)
    );
    let (signals, _src, run) = start(d, sound_only(&temp_dir("home")), Arc::default());
    until("the live stream plays", || {
        fake.tv.lock().unwrap().state == "PLAYING"
    })
    .await;
    assert_eq!(
        fake.tv.lock().unwrap().loaded[0]["media"]["streamType"],
        "LIVE"
    );
    assert_eq!(
        crate::tvs::sound_ms(&e),
        Some(crate::tvs::live_sound::CAST_HTTP_MS)
    );
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
}

/// A DLNA speaker (sound alone in its Sink) gets the format it lists, here WAV: a music item whose protocolInfo
/// names it, and a stream that starts with the WAV header. Stopped here, the renderer is stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_dlna_speaker_plays_the_sound_in_the_format_it_takes() {
    let fake = FakeRenderer::start(36_000.0).await;
    fake.av.lock().unwrap().sink = ssdp_sink(crate::tvs::fake_dlna::SPEAKER_SINK);
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    let e = crate::tvs::Entry::from(&d);
    assert!(!e.screen && e.can.contains(&"audio"), "{e:?}");
    assert_eq!(
        crate::tvs::sound_ms(&e),
        Some(crate::tvs::live_sound::DLNA_MS)
    );
    let ui = Arc::new(TestUi::default());
    let (signals, _src, run) = start(d, sound_only(&temp_dir("dlna-spk")), ui.clone());
    until("the speaker plays", || {
        fake.av.lock().unwrap().state == "PLAYING"
    })
    .await;
    {
        let av = fake.av.lock().unwrap();
        assert!(av.uri.ends_with("/sound.wav"), "{}", av.uri);
        assert!(av.meta.contains("http-get:*:audio/x-wav:"), "{}", av.meta);
        assert!(av.meta.contains("object.item.audioItem.musicTrack"));
        let f = &av.fetches[0];
        assert_eq!(f.headers["content-type"], "audio/x-wav");
        assert_eq!(&f.start[..4], b"RIFF");
    }
    assert!(ui.steps.lock().unwrap().contains(&Step::Showing {
        way: Kind::Dlna,
        sound_only: true
    }));
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
    assert_eq!(fake.actions().last().map(String::as_str), Some("Stop"));
}

/// "Sound only" to a DLNA TV: LPCM (big-endian 16-bit), DLNA's own audio format, rather than the screen's MPEG-TS.
#[tokio::test(flavor = "multi_thread")]
async fn a_dlna_tv_plays_the_sound_alone_as_lpcm() {
    let (fake, d) = dlna_tv().await;
    assert!(crate::tvs::Entry::from(&d).screen);
    let (signals, _src, run) = start(d, sound_only(&temp_dir("dlna-lpcm")), Arc::default());
    until("the TV plays", || {
        fake.av.lock().unwrap().state == "PLAYING"
    })
    .await;
    {
        let av = fake.av.lock().unwrap();
        assert!(
            av.meta
                .contains("audio/L16;rate=48000;channels=2:DLNA.ORG_PN=LPCM"),
            "{}",
            av.meta
        );
        assert!(av.fetches[0].headers["content-type"].starts_with("audio/L16"));
    }
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
}

/// A renderer that does not answer GetProtocolInfo later keeps what it said before: a speaker stays a speaker.
#[tokio::test(flavor = "multi_thread")]
async fn a_speaker_that_stops_saying_what_it_plays_stays_a_speaker() {
    let fake = FakeRenderer::start(36_000.0).await;
    fake.av.lock().unwrap().sink = ssdp_sink(crate::tvs::fake_dlna::SPEAKER_SINK);
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    assert!(!crate::tvs::Entry::from(&d).screen);
    fake.av.lock().unwrap().cm_down = true;
    let again = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    assert!(!crate::tvs::Entry::from(&again).screen);
}

async fn slow_dlna_speaker() -> (FakeRenderer, Device) {
    let fake = FakeRenderer::start(36_000.0).await;
    {
        let mut av = fake.av.lock().unwrap();
        av.sink = ssdp_sink(crate::tvs::fake_dlna::SPEAKER_SINK);
        av.play_takes = Duration::from_millis(1500);
    }
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    (fake, d)
}

/// Stopped here while a slow renderer is still answering Play: it is given a moment, and once it answers it is
/// stopped, not left playing a stream that is gone.
#[tokio::test(flavor = "multi_thread")]
async fn a_speaker_stopped_while_it_starts_is_stopped_when_it_answers() {
    let (fake, d) = slow_dlna_speaker().await;
    let (signals, _src, run) = start(d, sound_only(&temp_dir("dlna-slow")), Arc::default());
    until("the link given", || !fake.av.lock().unwrap().uri.is_empty()).await;
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
    let a = fake.actions();
    let play = a.iter().position(|x| x == "Play").expect("Play answered");
    assert_eq!(a[play + 1..], ["Stop".to_string()], "{a:?}");
    assert_ne!(fake.av.lock().unwrap().state, "PLAYING");
}

/// The sound breaking off while the speaker is still being told: the speaker is stopped as above, and the session
/// ends with the reason.
#[tokio::test(flavor = "multi_thread")]
async fn a_sound_that_breaks_off_while_the_speaker_starts_stops_it() {
    let (fake, d) = slow_dlna_speaker().await;
    let signals = Arc::new(Signals::default());
    let src = Arc::new(Synthetic {
        sound_fails_after: Some(40),
        ..Default::default()
    });
    let (s, o) = (signals.clone(), sound_only(&temp_dir("dlna-fail")));
    let run = tokio::spawn(async move { show(&d, &o, src, Arc::new(TestUi::default()), s).await });
    let end = tokio::time::timeout(Duration::from_secs(15), run)
        .await
        .expect("the session did not end")
        .unwrap();
    assert_eq!(
        end,
        Err("Sound capture stopped: the audio device was removed".to_string())
    );
    let a = fake.actions();
    let play = a.iter().position(|x| x == "Play").expect("Play answered");
    assert_eq!(a[play + 1..], ["Stop".to_string()], "{a:?}");
}

/// A Cast group whose receiver does not answer the LOAD (a stream with no more bytes may never load) when the
/// session is stopped: it is let go of after a moment and its player closed on a connection of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_cast_group_that_does_not_answer_the_load_is_closed_when_stopped() {
    let fake = FakeCast::start(600.0).await;
    fake.tv.lock().unwrap().load_takes = Duration::from_secs(8);
    let d = cast_speaker(&fake, "77", crate::tvs::live_sound::CAST_GROUP_MODEL);
    let (signals, _src, run) = start(d, sound_only(&temp_dir("group-slow")), Arc::default());
    until("the LOAD", || !fake.tv.lock().unwrap().loaded.is_empty()).await;
    let asked = std::time::Instant::now();
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
    assert!(
        asked.elapsed() < Duration::from_secs(6),
        "{:?}",
        asked.elapsed()
    );
    until("the player closed", || {
        fake.tv.lock().unwrap().app.is_none()
    })
    .await;
}

/// A renderer that fails while it plays (ERROR) ends the session as an error with its words, and is stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_speaker_that_fails_while_it_plays_ends_as_an_error() {
    let fake = FakeRenderer::start(36_000.0).await;
    fake.av.lock().unwrap().sink = ssdp_sink(crate::tvs::fake_dlna::SPEAKER_SINK);
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    let name = d.name.clone();
    let (_signals, _src, run) = start(d, sound_only(&temp_dir("dlna-err")), Arc::default());
    until("the speaker plays", || {
        fake.av.lock().unwrap().state == "PLAYING"
    })
    .await;
    fake.av.lock().unwrap().state = "ERROR";
    let end = tokio::time::timeout(Duration::from_secs(15), run)
        .await
        .expect("the session did not end")
        .unwrap();
    let e = end.unwrap_err();
    assert!(e.starts_with(&name) && e.contains("could not play"), "{e}");
    assert_eq!(fake.actions().last().map(String::as_str), Some("Stop"));
}

/// A DLNA speaker asked for the screen gets the sound: it is never sent a video.
#[tokio::test(flavor = "multi_thread")]
async fn a_dlna_speaker_asked_for_the_screen_gets_the_sound() {
    let fake = FakeRenderer::start(36_000.0).await;
    fake.av.lock().unwrap().sink = ssdp_sink(crate::tvs::fake_dlna::SPEAKER_SINK);
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    let (signals, _src, run) = start(d, options(&temp_dir("dlna-spk-screen")), Arc::default());
    until("the speaker plays", || {
        fake.av.lock().unwrap().state == "PLAYING"
    })
    .await;
    assert!(fake.av.lock().unwrap().uri.ends_with("/sound.wav"));
    assert_eq!(stop(&signals, run).await.unwrap(), "stopped");
}

fn ssdp_sink(s: &[&str]) -> Vec<String> {
    s.iter().map(|x| x.to_string()).collect()
}

/// A live LOAD the receiver answers as already over: its player is closed (nothing left launched on the speaker),
/// unless another sender's LOAD took it ("replaced"), whose media it plays now.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_load_over_at_once_closes_the_player_unless_another_sender_took_it() {
    use crate::tvs::live_sound::{self as ls, Kind as Form};
    for (reason, closed) in [("ERROR", true), ("INTERRUPTED", false)] {
        let fake = FakeCast::start(600.0).await;
        fake.tv.lock().unwrap().load_ends = Some(reason);
        let d = cast_speaker(&fake, "88", ls::CAST_GROUP_MODEL);
        let lo: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        let live = Arc::new(ls::Live::new(ls::Format::of(Form::Wav)));
        let feeding = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let feeder = {
            let (live, feeding) = (live.clone(), feeding.clone());
            std::thread::spawn(move || {
                while feeding.load(Ordering::Relaxed) {
                    live.push(vec![0u8; 1920]);
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        let srv = ls::Server::start(lo, lo, live.clone()).unwrap();
        let m = crate::tvs::Media {
            url: srv.url().into(),
            mime: "audio/wav".into(),
            ours: true,
            ..Default::default()
        };
        let (s, _) = crate::tvs::castv2::play_live(&d, m).await.unwrap();
        until("the session over", || s.ended()).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(fake.tv.lock().unwrap().app.is_none(), closed, "{reason}");
        feeding.store(false, Ordering::Relaxed);
        live.end();
        feeder.join().unwrap();
    }
}

// ---------- a screen moved to another TV (PROTOCOL.md 4p) ----------

/// The old show for a move: the screen on a fake Chromecast, its pictures counted.
async fn cast_showing(
    name: &str,
) -> (
    FakeCast,
    Arc<Signals>,
    tokio::task::JoinHandle<Result<String, String>>,
) {
    let fake = FakeCast::start(600.0).await;
    let txt = txt_map(&[
        b"id=1c4f".to_vec(),
        format!("fn={name}").into_bytes(),
        b"ca=4101".to_vec(),
    ]);
    let d = crate::tvs::mdns::device("127.0.0.1", fake.port, &txt).unwrap();
    let (signals, _src, run) = start(d, options(&temp_dir(name)), Arc::default());
    until("pictures on the old TV", || pictures(&fake) >= 10).await;
    (fake, signals, run)
}

fn pictures(fake: &FakeCast) -> usize {
    fake.mirrored().map_or(0, |m| {
        let m = m.lock().unwrap();
        m.of(m.video).len()
    })
}

/// The new show of a move started alongside the old one, its end kept for the watcher; and the watcher.
fn moved_to(
    d: Device,
    dir: &str,
    old: &Arc<Signals>,
) -> (
    Arc<Signals>,
    tokio::task::JoinHandle<Result<String, String>>,
    tokio::task::JoinHandle<crate::handover::Moved>,
) {
    moved_to_from(d, dir, old, Synthetic::default())
}

/// `moved_to`, the new show's picture from `src`.
fn moved_to_from(
    d: Device,
    dir: &str,
    old: &Arc<Signals>,
    src: Synthetic,
) -> (
    Arc<Signals>,
    tokio::task::JoinHandle<Result<String, String>>,
    tokio::task::JoinHandle<crate::handover::Moved>,
) {
    let (signals, _src, run) = start_with(d, options(&temp_dir(dir)), Arc::default(), src);
    let end = Arc::new(crate::handover::End::default());
    let kept = {
        let end = end.clone();
        tokio::spawn(async move {
            let r = run.await.unwrap();
            *end.lock().unwrap() = Some(r.clone().err());
            r
        })
    };
    let watch = {
        let (new, old) = (signals.clone(), old.clone());
        tokio::task::spawn_blocking(move || {
            crate::handover::mirror(
                "Living room TV",
                "Den",
                &new,
                &end,
                &old,
                Duration::from_secs(10),
            )
        })
    };
    (signals, kept, watch)
}

/// The screen moved from a Chromecast to a slow DLNA TV: the Chromecast keeps getting pictures while the new TV is
/// still answering Play, and is stopped (its app closed) only once the new TV shows it.
#[tokio::test(flavor = "multi_thread")]
async fn a_moved_screen_stays_on_the_old_tv_until_the_new_one_shows_it() {
    let (old_tv, old, old_run) = cast_showing("Living room TV").await;
    let (new_tv, d) = dlna_tv().await;
    new_tv.av.lock().unwrap().play_takes = Duration::from_millis(1500);
    let (new, new_run, watch) = moved_to(d, "move-new", &old);
    until("the new TV asked to play", || {
        !new_tv.av.lock().unwrap().uri.is_empty()
    })
    .await;
    let before = pictures(&old_tv);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !new.started.load(Ordering::Relaxed),
        "the new TV has not answered yet"
    );
    assert!(
        pictures(&old_tv) > before,
        "the old TV still gets pictures while the new one starts"
    );
    let m = watch.await.unwrap();
    assert_eq!((m.ok, m.words.as_str()), (true, "Moved to Den"));
    assert!(old.moved.load(Ordering::Relaxed));
    let r = tokio::time::timeout(Duration::from_secs(10), old_run)
        .await
        .expect("the old session did not end")
        .unwrap();
    assert_eq!(r.unwrap(), "stopped");
    assert!(
        old_tv.tv.lock().unwrap().app.is_none(),
        "the old TV's app is closed"
    );
    until("the new TV plays", || {
        new_tv.av.lock().unwrap().state == "PLAYING"
    })
    .await;
    assert_eq!(stop(&new, new_run).await.unwrap(), "stopped");
}

/// The new TV refuses the screen: the old one is never stopped and keeps getting pictures; the person is told where
/// the screen still is.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_move_leaves_the_screen_on_the_old_tv() {
    let (old_tv, old, old_run) = cast_showing("Living room TV").await;
    let (new_tv, d) = dlna_tv().await;
    new_tv.av.lock().unwrap().refuse.push("video/mp2t".into());
    let (_new, new_run, watch) = moved_to(d, "move-refused", &old);
    let m = watch.await.unwrap();
    assert!(!m.ok);
    assert!(
        m.words.starts_with("Could not move to Den: "),
        "{}",
        m.words
    );
    assert!(
        m.words.ends_with(". Still on Living room TV."),
        "{}",
        m.words
    );
    assert!(new_run.await.unwrap().is_err());
    let before = pictures(&old_tv);
    until("more pictures on the old TV", || {
        pictures(&old_tv) > before + 5
    })
    .await;
    assert!(!old.stop.load(Ordering::Relaxed) && !old.moved.load(Ordering::Relaxed));
    assert_eq!(stop(&old, old_run).await.unwrap(), "stopped");
}

/// The whole monitor moved to a DLNA TV that probes its stream before it plays it, and takes it only with a picture
/// in it: the old session still captures the monitor until the DLNA TV plays, so the new one sends still pictures
/// meanwhile, and the move lands.
#[tokio::test(flavor = "multi_thread")]
async fn a_dlna_tv_that_probes_before_play_gets_still_pictures_while_the_monitor_is_held() {
    let (old_tv, old, old_run) = cast_showing("Living room TV").await;
    let (new_tv, d) = dlna_tv().await;
    new_tv.av.lock().unwrap().wants_picture = true;
    let src = Synthetic {
        held: Some(Duration::from_millis(300)),
        ..Default::default()
    };
    let (new, new_run, watch) = moved_to_from(d, "move-held", &old, src);
    let m = watch.await.unwrap();
    assert_eq!(
        (m.ok, m.words.as_str()),
        (true, "Moved to Den"),
        "{:?}",
        new_tv.actions()
    );
    let r = tokio::time::timeout(Duration::from_secs(10), old_run)
        .await
        .expect("the old session did not end")
        .unwrap();
    assert_eq!(r.unwrap(), "stopped");
    assert!(old_tv.tv.lock().unwrap().app.is_none());
    assert_eq!(stop(&new, new_run).await.unwrap(), "stopped");
}

/// `luch-win other`'s console: a code that cannot be the TV's is asked for again with why (at most CONSOLE_TRIES
/// times), not taken as no code at all; an empty line or the end of the input is giving up; a password goes as typed.
#[test]
fn a_mistyped_code_in_the_console_is_asked_for_again_with_why() {
    let ask = |c: Code, typed: &str| {
        let mut said = Vec::new();
        let got = console_code(c, &mut std::io::Cursor::new(typed), &mut |s| said.push(s));
        (got, said)
    };
    let airplay = Code::AirPlay {
        hint: Some(4),
        wait_s: 0,
    };
    let (got, said) = ask(airplay, "12a4\n123\n12 34\n");
    assert_eq!(got.as_deref(), Some("1234"));
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(
        said.iter()
            .all(|s| s.contains("4 to 8 digits") && s.contains("again")),
        "{said:?}"
    );
    assert_eq!(
        ask(airplay, "123456789\n87654321\n").0.as_deref(),
        Some("87654321")
    );
    let (got, said) = ask(airplay, "1\n2\n3\n1234\n");
    assert_eq!(got, None, "the tries run out before the fourth");
    assert_eq!(said.len(), CONSOLE_TRIES);
    assert!(
        !said.last().unwrap().contains("again"),
        "the last says no more tries: {said:?}"
    );
    assert_eq!(ask(airplay, "\n1234\n").0, None, "an empty line gives up");
    assert_eq!(ask(airplay, "").0, None, "so does the end of the input");
    assert_eq!(
        ask(Code::Digits(8), "1234\n1234 5678\n").0.as_deref(),
        Some("12345678")
    );
    assert!(ask(Code::Digits(8), "1234\n").1[0].contains("8 digits"));
    assert_eq!(
        ask(Code::Password, " open sesame \n").0.as_deref(),
        Some("open sesame")
    );
    // Windows' console ends lines with CR LF; a line of spaces is giving up too.
    assert_eq!(ask(airplay, "12a4\r\n12 34\r\n").0.as_deref(), Some("1234"));
    assert_eq!(ask(airplay, "   \n1234\n").0, None);
    assert_eq!(ask(Code::Digits(8), "1234 567a\n123456789\n1234\n").0, None);
    assert_eq!(
        ask(Code::Password, "12a\n").0.as_deref(),
        Some("12a"),
        "no code rule for a password"
    );
}
