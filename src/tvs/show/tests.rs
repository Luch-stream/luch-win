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

/// The tray, as far as a session sees it: the steps told, the codes asked and the answer it types.
#[derive(Default)]
struct TestUi {
    answer: Option<String>,
    steps: Mutex<Vec<Step>>,
    asked: Mutex<Vec<Code>>,
}

impl Ui for TestUi {
    fn step(&self, s: Step) {
        self.steps.lock().unwrap().push(s);
    }

    fn code(&self, c: Code) -> Option<String> {
        self.asked.lock().unwrap().push(c);
        self.answer.clone()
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
            baseline: false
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
    let d = airplay_tv(&f, "AppleTV14,1", 1 << 7 | 1 << 9 | 1 << 48);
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
    assert_eq!(ui.asked.lock().unwrap().clone(), [Code::Digits(4)]);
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
        .contains("airplay:aabbcc001122"));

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

/// A speaker shows nothing: "Show screen" on it plays this PC's sound alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_airplay_speaker_plays_the_sound_alone() {
    let f = Fake::start(fake::Config {
        lose: None,
        ..Default::default()
    })
    .await;
    let d = airplay_tv(&f, "Speaker1", 1 << 9 | 1 << 48);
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
    // The sound alone is not a DLNA thing either.
    let (_fake, d) = dlna_tv().await;
    let mut o = options(&temp_dir("dlna-sound"));
    o.sound_only = true;
    let (_s, _src, run) = start(d, o, Arc::default());
    let e = run.await.unwrap().unwrap_err();
    assert!(crate::pair::persons_answer(&e), "{e}");
}
