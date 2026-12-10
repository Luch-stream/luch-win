//! The list of TVs (one row per TV, its ways ranked) and Cast Streaming against the fake Chromecast: luchd's
//! tv/tests.rs, without what Windows does not do (DLNA, links, D-Bus).

use std::net::IpAddr;

use serde_json::{json, Value};
use tokio::time::{timeout, Duration};

use super::{fake_cast::FakeCast, fake_dlna::FakeRenderer, *};

const LOOPBACK: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

/// This PC's file server, to loopback (luchd's `cast::Server` in its tests).
fn files() -> crate::cast::FileServer {
    crate::cast::FileServer::start(std::net::Ipv4Addr::LOCALHOST, std::net::Ipv4Addr::LOCALHOST)
        .unwrap()
}

fn temp(name: &str, data: &[u8]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("luch-tv-{}", crate::cast::token()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    std::fs::write(&p, data).unwrap();
    p
}

/// The message a Luch receiver would get for these files, served by `srv`.
fn build(srv: &crate::cast::FileServer, files: &[std::path::PathBuf]) -> Value {
    crate::cast::message(files, |p, m| srv.share(p, m)).unwrap()
}

/// A video and its SubRip subtitles beside it, as a TV is given them.
fn video_and_subs(srv: &crate::cast::FileServer) -> Media {
    let v = temp("Holiday 2026.mp4", &vec![7u8; 50_000]);
    let s = v.with_file_name("Holiday 2026.en.srt");
    std::fs::write(&s, "1\r\n00:00:01,000 --> 00:00:02,500\r\nHello\r\n").unwrap();
    let mut m = Media::from_message(&build(srv, &[v])).unwrap();
    m.subs.push(Sub {
        url: srv.share(&s, "application/x-subrip"),
        mime: "application/x-subrip".into(),
        lang: "en".into(),
    });
    m
}

/// Waits for a state matching `want`, failing on any end that does not.
async fn until(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
    want: impl Fn(&Value) -> bool,
) -> Value {
    let mut seen = Vec::new();
    let got = timeout(Duration::from_secs(15), async {
        loop {
            let v = rx.recv().await.expect("the session ended without it");
            if want(&v) {
                return v;
            }
            assert_ne!(v["state"], "stopped", "stopped early: {v}");
            seen.push(v);
        }
    })
    .await;
    got.unwrap_or_else(|_| panic!("no such state in time; told instead: {seen:?}"))
}

fn is(state: &'static str) -> impl Fn(&Value) -> bool {
    move |v| v["state"] == state
}

fn cast_txt(port: u16) -> Device {
    let txt = txt_map(&[
        b"id=1c4f3a2b9d8e7f60a1b2c3d4e5f60718".to_vec(),
        b"md=Chromecast".to_vec(),
        b"fn=Living room TV".to_vec(),
        b"ca=4101".to_vec(),
    ]);
    mdns::device("127.0.0.1", port, &txt).unwrap()
}

fn entry(kind: Kind, id: &str, address: &str) -> Entry {
    Entry {
        kind,
        id: id.into(),
        name: format!("TV {id}"),
        model: String::new(),
        address: address.into(),
        port: 1,
        can: kind.can().to_vec(),
        screen: true,
        old_way: false,
    }
}

/// Links, files and photos: an AirPlay TV of the old way (XGIMI's; unpaired `/play`, it tells nothing of what plays
/// or when it ends) comes after DLNA, which does; a paired AirPlay keeps its place before DLNA. The same order on
/// every platform (luchd, the Mac).
#[test]
fn media_takes_dlna_before_an_old_way_airplay() {
    let old = Entry {
        old_way: true,
        ..entry(Kind::AirPlay, "airplay:x", "192.168.1.70")
    };
    let tv = group([old.clone(), entry(Kind::Dlna, "dlna:x", "192.168.1.70")]);
    assert_eq!(tv.len(), 1);
    assert_eq!(best_for(&tv[0], "media").unwrap().id, "dlna:x");
    // Alone, it still plays them.
    let alone = group([old]);
    assert_eq!(best_for(&alone[0], "media").unwrap().id, "airplay:x");
    // A paired AirPlay before DLNA, as before.
    let paired = group([
        entry(Kind::AirPlay, "airplay:y", "192.168.1.71"),
        entry(Kind::Dlna, "dlna:y", "192.168.1.71"),
    ]);
    assert_eq!(best_for(&paired[0], "media").unwrap().id, "airplay:y");
}

/// What a TV without Luch is given comes from the message a Luch receiver would get: this PC's files
/// (`cast::message`), a page's link (`browser::media_message`).
#[test]
fn what_a_tv_is_given_comes_from_the_luch_message() {
    let dir = std::env::temp_dir().join(format!("luch-tv-{}", crate::cast::token()));
    std::fs::create_dir_all(&dir).unwrap();
    let v = dir.join("Holiday 2026.mp4");
    std::fs::write(&v, b"mp4").unwrap();
    let msg = crate::cast::message(std::slice::from_ref(&v), |p, _| {
        format!("http://127.0.0.1/t/{}", p.display())
    })
    .unwrap();
    let m = Media::from_message(&msg).unwrap();
    assert_eq!(m.mime, "video/mp4");
    assert_eq!(m.title, "Holiday 2026");
    assert!(m.ours && !m.photo);
    let link = crate::browser::media_message(
        "https://cdn.example/a.mp4",
        &json!({"title": "Clip", "start": 12.0, "subs": ["https://cdn.example/a.en.vtt"]}),
    )
    .unwrap();
    let m = Media::from_message(&link).unwrap();
    assert_eq!(
        (m.url.as_str(), m.title.as_str(), m.start),
        ("https://cdn.example/a.mp4", "Clip", 12.0)
    );
    assert!(!m.ours && !m.photo);
    assert_eq!(m.subs.len(), 1);
    let p = dir.join("a.jpg");
    std::fs::write(&p, b"jpeg").unwrap();
    let photo = crate::cast::message(&[p], |_, _| "http://127.0.0.1/t/a.jpg".into()).unwrap();
    assert!(Media::from_message(&photo).unwrap().photo);
    let yt = json!({"t": "open_app", "app": "youtube", "id": "x"});
    assert!(Media::from_message(&yt).is_err());
    assert!(Media::from_message(&json!({"t": "doc"})).is_err());
}

#[test]
fn states_are_told_on_change_not_on_every_poll() {
    let (_s, mut ends, mut rx) = session();
    ends.tell.tell("loading", 0.0, None, 1.0);
    ends.tell.tell("playing", 0.0, Some(60.0), 1.0);
    ends.tell.tell("playing", 0.3, Some(60.0), 1.0); // just time going on
    ends.tell.tell("playing", 30.0, Some(60.0), 1.0); // a seek on the TV
    ends.tell.asked();
    ends.tell.tell("paused", 30.0, Some(60.0), 1.0);
    ends.tell.asked();
    ends.tell.tell("paused", 30.0, Some(60.0), 1.0);
    ends.tell.stopped("receiver");
    let got: Vec<Value> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let short: Vec<(String, f64, String)> = got
        .iter()
        .map(|v| {
            (
                v["state"].as_str().unwrap().into(),
                v["pos"].as_f64().unwrap_or(-1.0),
                v["by"].as_str().unwrap_or("").into(),
            )
        })
        .collect();
    assert_eq!(
        short,
        [
            ("loading".into(), 0.0, "receiver".into()),
            ("playing".into(), 0.0, "receiver".into()),
            ("playing".into(), 30.0, "receiver".into()),
            ("paused".into(), 30.0, "sender".into()),
            ("paused".into(), 30.0, "sender".into()),
            ("stopped".into(), -1.0, "".into()),
        ]
    );
    assert_eq!(got[1]["dur"], 60.0);
    assert_eq!(got[0]["live"], false);
    assert_eq!(got[5]["reason"], "receiver");
}

#[test]
fn one_row_per_tv_with_the_best_way_first() {
    let groups = group([
        entry(Kind::Cast, "cast:a", "192.168.1.40"),
        entry(Kind::Luch, "luch-a", "192.168.1.40"),
        // A speaker group at the TV's address is another Chromecast: its own row.
        entry(Kind::Cast, "cast:group", "192.168.1.40"),
        entry(Kind::Miracast, "miracast:b", "192.168.1.41"),
    ]);
    assert_eq!(groups.len(), 3, "{groups:?}");
    // Rows go Luch, then by the way mirroring takes: Cast before Miracast.
    let firsts: Vec<&str> = groups.iter().map(|g| g.ways[0].id.as_str()).collect();
    assert_eq!(firsts, ["luch-a", "cast:group", "miracast:b"]);
    let kinds: Vec<Kind> = groups[0].ways.iter().map(|w| w.kind).collect();
    assert_eq!(kinds, [Kind::Luch, Kind::Cast]);
    assert_eq!(best_for(&groups[0], "mirror").unwrap().id, "luch-a");
    // "Other ways…": a way named by its id takes it.
    assert_eq!(
        mirror_way(&groups[0], "cast:a", "mirror").unwrap().id,
        "cast:a"
    );
    assert!(can(&groups[2]).contains(&"mirror"));
    assert!(!can(&groups[2]).contains(&"audio"));
}

#[test]
fn mirroring_takes_cast_then_miracast_then_airplay() {
    // A Cast TV that is a MICE sink too: Cast Streaming mirrors; the MICE way stays to pick by hand.
    let cast = group([
        entry(Kind::Cast, "cast:c", "192.168.1.44"),
        entry(Kind::Miracast, "miracast:c", "192.168.1.44"),
    ]);
    assert_eq!(cast.len(), 1);
    assert_eq!(cast[0].ways[0].id, "cast:c");
    assert_eq!(
        mirror_way(&cast[0], "cast:c", "mirror").unwrap().id,
        "cast:c"
    );
    assert_eq!(
        mirror_way(&cast[0], "miracast:c", "mirror").unwrap().id,
        "miracast:c"
    );
    // Miracast sends no sound alone: named for it, the best way that does takes it.
    assert_eq!(
        mirror_way(&cast[0], "miracast:c", "audio").unwrap().id,
        "cast:c"
    );
    // An AirPlay 2 TV that is a Miracast sink too: Miracast shows the screen (AirPlay's lead is longer), AirPlay
    // takes the sound alone.
    let tv = group([
        entry(Kind::AirPlay, "airplay:a", "192.168.1.50"),
        entry(Kind::Miracast, "miracast:a", "192.168.1.50"),
    ]);
    assert_eq!(tv.len(), 1);
    assert_eq!(
        mirror_way(&tv[0], "airplay:a", "mirror").unwrap().id,
        "miracast:a"
    );
    assert_eq!(
        mirror_way(&tv[0], "airplay:a", "audio").unwrap().id,
        "airplay:a"
    );
    // Every kind that mirrors is ranked; the order is the task's: Luch, Cast, Miracast, AirPlay, and DLNA's live
    // stream last of all (seconds late).
    let mirror = RANKING.iter().find(|(n, _)| *n == "mirror").unwrap().1;
    assert_eq!(
        mirror,
        [
            Kind::Luch,
            Kind::Cast,
            Kind::Miracast,
            Kind::AirPlay,
            Kind::Dlna
        ]
    );
    for k in [
        Kind::Luch,
        Kind::Cast,
        Kind::AirPlay,
        Kind::Miracast,
        Kind::Dlna,
    ] {
        if k.can().contains(&"mirror") {
            assert!(mirror.contains(&k), "{k:?}");
        }
    }
    // A Luch receiver at the address takes everything.
    let luch = group([
        entry(Kind::AirPlay, "airplay:d", "192.168.1.52"),
        entry(Kind::Cast, "cast:d", "192.168.1.52"),
        entry(Kind::Luch, "luch-d", "192.168.1.52"),
    ]);
    for need in ["mirror", "audio"] {
        assert_eq!(mirror_way(&luch[0], "luch-d", need).unwrap().id, "luch-d");
    }
    // The rows' order across TVs: Luch, Cast, Miracast, AirPlay, then speakers.
    let speaker = Entry {
        can: vec!["audio", "volume"],
        screen: false,
        ..entry(Kind::AirPlay, "airplay:s", "192.168.1.60")
    };
    let rows = group([
        speaker,
        entry(Kind::AirPlay, "airplay:e", "192.168.1.61"),
        entry(Kind::Miracast, "miracast:f", "192.168.1.62"),
        entry(Kind::Cast, "cast:g", "192.168.1.63"),
        entry(Kind::Luch, "luch-h", "192.168.1.64"),
    ]);
    let ids: Vec<&str> = rows.iter().map(|g| g.ways[0].id.as_str()).collect();
    assert_eq!(
        ids,
        ["luch-h", "cast:g", "miracast:f", "airplay:e", "airplay:s"]
    );
    assert_eq!(screen(&rows[4]), Some(false));
    assert!(mirror_way(&rows[4], "airplay:s", "mirror").is_none());
    assert_eq!(
        mirror_way(&rows[4], "airplay:s", "audio").unwrap().id,
        "airplay:s"
    );
}

/// DLNA's screen (a live MPEG-TS, seconds late) is the last resort: a TV mirrors over it only when it has no other
/// way that mirrors; picked by hand it is used; it sends no sound alone. Rows mirrored only over it come after every
/// other row that shows the screen, before the speakers.
#[test]
fn dlna_mirrors_last_and_only_when_nothing_else_does() {
    let alone = group([entry(Kind::Dlna, "dlna:a", "192.168.1.80")]);
    assert_eq!(best_for(&alone[0], "mirror").unwrap().id, "dlna:a");
    // Its sound alone goes as a live stream of sound (live_sound.rs), seconds late.
    assert_eq!(best_for(&alone[0], "audio").unwrap().id, "dlna:a");
    assert!(can(&alone[0]).contains(&"mirror"));
    for other in [Kind::Cast, Kind::Miracast, Kind::AirPlay] {
        let tv = group([
            entry(Kind::Dlna, "dlna:b", "192.168.1.81"),
            entry(other, "other:b", "192.168.1.81"),
        ]);
        assert_eq!(tv.len(), 1);
        assert_eq!(best_for(&tv[0], "mirror").unwrap().kind, other, "{other:?}");
        // Named by hand in "Other ways…", it mirrors (the row's own id means "the best": a DLNA way names a
        // Miracast TV's row, as the kinds go).
        if tv[0].ways[0].kind != Kind::Dlna {
            assert_eq!(
                mirror_way(&tv[0], "dlna:b", "mirror").unwrap().id,
                "dlna:b",
                "{other:?}"
            );
        }
        // The sound goes the TV's faster way; a Miracast TV's (Miracast takes no sound alone) by DLNA.
        let sound = if other == Kind::Miracast {
            Kind::Dlna
        } else {
            other
        };
        assert_eq!(
            best_for(&tv[0], "audio").map(|w| w.kind),
            Some(sound),
            "{other:?}"
        );
    }
    let speaker = Entry {
        can: vec!["audio", "volume"],
        screen: false,
        ..entry(Kind::AirPlay, "airplay:s", "192.168.1.60")
    };
    let rows = group([
        speaker,
        entry(Kind::Dlna, "dlna:c", "192.168.1.82"),
        entry(Kind::AirPlay, "airplay:e", "192.168.1.61"),
    ]);
    let ids: Vec<&str> = rows.iter().map(|g| g.ways[0].id.as_str()).collect();
    assert_eq!(ids, ["airplay:e", "dlna:c", "airplay:s"]);
}

/// `luch-win tvs` marks a screen that only DLNA shows as slow.
#[test]
fn the_list_marks_a_dlna_screen_as_slow() {
    let dlna = Device {
        id: "dlna:uuid:1".into(),
        kind: Kind::Dlna,
        name: "Den TV".into(),
        model: String::new(),
        address: "192.168.1.83".parse().unwrap(),
        port: 1400,
        local: None,
        control: Control::Dlna {
            av_transport: "http://192.168.1.83:1400/av".into(),
            av_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
            rendering: None,
            sink: Vec::new(),
        },
    };
    let lines = media::listing(&[dlna], &[]);
    assert_eq!(lines.len(), 1);
    let can = lines[0].rsplit('\t').next().unwrap();
    assert!(can.split(' ').any(|c| c == "mirror(slow)"), "{can}");
}

#[test]
fn airplay_rows_say_what_they_do_and_speakers_have_no_screen() {
    let txt = |model: &str, features: &str| {
        txt_map(&[
            b"deviceid=A2:8C:C9:00:40:60".to_vec(),
            format!("model={model}").into_bytes(),
            format!("features={features}").into_bytes(),
        ])
    };
    let air = |name: &str, address: &str, model: &str, features: &str| {
        airplay::from_airplay(name, address, 7000, &txt(model, features)).unwrap()
    };
    // An Apple TV: screen mirroring (7), the play queue (49), photos (1), transient pairing (48), sound (9).
    let tv_bits = format!(
        "{:#x},{:#x}",
        1u32 << 0 | 1 << 1 | 1 << 7 | 1 << 9,
        1u32 << (48 - 32) | 1 << (49 - 32)
    );
    let apple_tv = air("Living room TV", "192.168.1.50", "AppleTV14,1", &tv_bits);
    let row = &group([Entry::from(&apple_tv)])[0];
    assert_eq!(screen(row), None);
    // Its screen, links and photos (the play queue), sound and volume.
    assert_eq!(can(row), ["mirror", "media", "photo", "audio", "volume"]);
    // A HomePod says it has video bits like any Apple device, but its model is a speaker's.
    let homepod = air("Kitchen", "192.168.1.51", "AudioAccessory5,1", &tv_bits);
    // A speaker of another maker: sound only by its features.
    let speaker_bits = format!("{:#x},{:#x}", 1u32 << 9, 1u32 << (48 - 32));
    let speaker = air("Bedroom speaker", "192.168.1.52", "Speaker1", &speaker_bits);
    for d in [&homepod, &speaker] {
        let row = &group([Entry::from(d)])[0];
        assert_eq!(screen(row), Some(false), "{row:?}");
        assert!(can(row).contains(&"audio"));
        assert!(!can(row).contains(&"mirror"));
    }
}

/// The tray's rows: a Luch receiver's row gets the other ways at its address; the rest are rows of their own, in the
/// menu's order, each with its ways best first.
#[test]
fn the_trays_rows_put_each_way_with_its_tv() {
    let dev = |kind: Kind, id: &str, at: &str| Device {
        id: id.into(),
        kind,
        name: format!("TV {id}"),
        model: String::new(),
        address: at.parse().unwrap(),
        port: 1,
        local: None,
        control: match kind {
            Kind::Miracast => Control::Mice,
            _ => Control::Cast,
        },
    };
    let devices = [
        dev(Kind::Miracast, "miracast:a", "192.168.1.40"),
        dev(Kind::Cast, "cast:a", "192.168.1.40"),
        dev(Kind::Miracast, "miracast:b", "192.168.1.41"),
        dev(Kind::Cast, "cast:b", "192.168.1.41"),
        dev(Kind::Miracast, "miracast:c", "192.168.1.42"),
    ];
    let (luch, others) = rows(&["192.168.1.40".parse().unwrap()], &devices);
    let ids = |r: &Vec<Device>| r.iter().map(|d| d.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&luch[0]), ["cast:a", "miracast:a"]);
    assert_eq!(others.len(), 2);
    assert_eq!(ids(&others[0]), ["cast:b", "miracast:b"]);
    assert_eq!(ids(&others[1]), ["miracast:c"]);
}

/// assets/transports/ways.json is what every app shows of a way: each way's `can` there holds what a row of that way
/// does here (Windows does less than luchd: no links over Cast or AirPlay).
#[test]
fn the_shared_words_cover_what_each_way_does_here() {
    let ways: Value = serde_json::from_str(include_str!("../../assets/ways/ways.json")).unwrap();
    for k in [
        Kind::Luch,
        Kind::Cast,
        Kind::AirPlay,
        Kind::Miracast,
        Kind::Dlna,
    ] {
        let shared = ways["ways"][k.way()]["can"].as_array().unwrap();
        for c in k.can() {
            assert!(shared.contains(&json!(c)), "{k:?} {c}");
        }
    }
}

mod cast_mirroring {
    use std::{sync::Arc, time::Instant};

    use crate::tvs::mime::{AV1, AVC, HEVC};
    use tokio::sync::broadcast;

    use super::*;
    use crate::tvs::{
        cast_stream::{self, aac, Want, AUDIO_APP, MIRRORING_APP},
        fake_cast::{Got, Mirrored},
        Cmd,
    };

    fn want(codecs: Vec<&'static str>, audio: bool) -> Want {
        Want {
            codecs,
            width: 1920,
            height: 1080,
            fps: 60,
            kbps: 20_000,
            audio,
            delay_ms: 100,
        }
    }

    /// A frame's bytes: its number over and over, so a frame put together wrong or decrypted with the wrong id shows.
    fn frame(n: u64, len: usize) -> Vec<u8> {
        (0..len).map(|i| (n as usize * 7 + i % 251) as u8).collect()
    }

    async fn event(rx: &mut broadcast::Receiver<Value>, want: impl Fn(&Value) -> bool) -> Value {
        timeout(Duration::from_secs(10), async {
            loop {
                match rx.recv().await {
                    Ok(v) if want(&v) => return v,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(e) => panic!("the session ended: {e}"),
                }
            }
        })
        .await
        .expect("no such event in time")
    }

    /// Waits until the receiver has `n` frames of `ssrc`; returns them.
    async fn frames(m: &Arc<std::sync::Mutex<Mirrored>>, video: bool, n: usize) -> Vec<Got> {
        // Up to a minute: a loaded parallel test run can hold the sender up that long.
        for _ in 0..6000 {
            let got = {
                let m = m.lock().unwrap();
                m.of(if video { m.video } else { m.audio })
            };
            if got.len() >= n {
                return got;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{n} frames never came: {:?}", m.lock().unwrap().lose);
    }

    /// Sends video frames `range` (frame `key` an IDR, 6000 bytes; the others 3000) as a capture at 60 fps would:
    /// 16.7 ms apart, in pts and in time, with three 5 ms frames of sound between two pictures when `sound`.
    /// Waits until the TV has ACKed all but `n` of the frames `s` sent (a minute at most): a test that sends no
    /// faster than the fake TV takes them is never dropped for too much in flight, however busy the machine is.
    fn settled(s: &cast_stream::sender::Stream, n: u64) {
        let until = Instant::now() + Duration::from_secs(60);
        while s.stats()["in_flight"].as_u64().unwrap_or(0) > n {
            assert!(Instant::now() < until, "the TV ACKed nothing for a minute");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn send_video(media: &cast_stream::Media, range: std::ops::Range<u64>, key: u64, sound: bool) {
        let v = media.video.clone().unwrap();
        for i in range {
            settled(&v, 1);
            if let Some(a) = media.audio.as_ref().filter(|_| sound) {
                settled(a, 3);
            }
            let len = if i == key { 6000 } else { 3000 };
            v.send_frame(
                &frame(i, len),
                i == key,
                1_000_000 + i * 16_667,
                Instant::now(),
            );
            for j in (3 * i..3 * i + 3).filter(|_| sound) {
                let a = media.audio.as_ref().unwrap();
                a.send_frame(
                    &frame(100 + j, 160),
                    false,
                    1_000_000 + j * 5_000,
                    Instant::now(),
                );
            }
            std::thread::sleep(Duration::from_micros(16_667));
        }
    }

    /// The whole session as a Chromecast sees it: the mirroring app launched as Chrome launches it, every codec we
    /// encode offered and the one it takes used, its limits kept, the frames decrypted and whole, in order, with
    /// their references and timestamps, Sender Reports answered (a round trip), and the app closed at the end.
    #[tokio::test]
    async fn a_chromecast_mirrors_in_the_codec_it_takes() {
        let fake = FakeCast::start(600.0).await;
        fake.tv.lock().unwrap().constraints = json!({"video": {
            "maxBitRate": 8_000_000, "maxDimensions": {"width": 1280, "height": 720}}});
        let d = cast_txt(fake.port);
        let mut s = cast_stream::start(&d, want(vec![AVC, HEVC, AV1], true))
            .await
            .unwrap();
        assert_eq!(s.codec, Some(AVC));
        assert_eq!((s.width, s.height, s.kbps), (1280, 720, 8000));
        {
            let t = fake.tv.lock().unwrap();
            assert_eq!(t.app_id, MIRRORING_APP);
            assert_eq!(t.launched["supportedAppTypes"], json!(["WEB"]));
            let offered: Vec<&str> = t.offer["offer"]["supportedStreams"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["codecName"].as_str().unwrap())
                .collect();
            assert_eq!(
                offered,
                ["h264", "hevc", "av1", "opus", "aac"],
                "Opus before AAC"
            );
            assert_eq!(t.offer["offer"]["supportedStreams"][0]["targetDelay"], 100);
        }
        // The control channel as mirror::run drives it.
        s.cmd
            .send(Cmd::Send(
                json!({"t": "start", "mode": "mirror", "audio": {"codec": "audio/opus"}}),
            ))
            .await
            .unwrap();
        event(&mut s.events, |v| v["t"] == "ready").await;
        let m = fake.mirrored().unwrap();
        let media = s.media.clone();
        tokio::task::spawn_blocking(move || send_video(&media, 0..30, 0, true))
            .await
            .unwrap();
        // In the order of their ids: a datagram the machine lost (it happens on loopback under a parallel test run)
        // comes again on a NACK, and its frame completes after the next one.
        let mut video = frames(&m, true, 30).await;
        video.sort_by_key(|f| f.id);
        let ids: Vec<i64> = video.iter().map(|f| f.id).collect();
        assert_eq!(ids, (0..30).collect::<Vec<_>>());
        for (i, f) in video.iter().enumerate() {
            assert_eq!(f.key, i == 0, "frame {i}");
            assert_eq!(f.referenced, if i == 0 { 0 } else { i as u8 - 1 });
            assert_eq!(
                f.data,
                frame(i as u64, if i == 0 { 6000 } else { 3000 }),
                "frame {i}"
            );
            if i > 0 {
                // 16.667 ms on the 90 kHz clock (the pts are whole µs: a tick either way).
                let d = f.rtp_timestamp.wrapping_sub(video[i - 1].rtp_timestamp);
                assert!((1499..=1501).contains(&d), "{d}");
            }
        }
        let mut sound = frames(&m, false, 90).await;
        sound.sort_by_key(|f| f.id);
        assert!(
            sound.iter().all(|f| f.key),
            "every sound frame stands alone"
        );
        assert_eq!(sound[89].data, frame(189, 160));
        assert_eq!(
            sound[1].rtp_timestamp.wrapping_sub(sound[0].rtp_timestamp),
            240
        );
        {
            let m = m.lock().unwrap();
            assert!(
                m.reports.iter().any(|(ssrc, _)| *ssrc == m.video),
                "Sender Reports"
            );
        }
        // The TV's feedback comes on its own time (at once for a frame completed, else every 30 ms): a stats line
        // taken as the 30th frame goes out may still count the last ones in flight. Everything is ACKed within the
        // next few lines; up to 5 s is waited for one that says so.
        let mut stats = event(&mut s.events, |v| {
            v["t"] == "stats" && v["video"]["frames"] == 30
        })
        .await;
        let until = tokio::time::Instant::now() + Duration::from_secs(5);
        while stats["video"]["in_flight"] != 0 && tokio::time::Instant::now() < until {
            if let Ok(Ok(v)) = timeout(Duration::from_millis(500), s.events.recv()).await {
                if v["t"] == "stats" {
                    stats = v;
                }
            }
        }
        assert_eq!(stats["way"], "cast-stream");
        assert_eq!(stats["delay_ms"], 100);
        assert_eq!(stats["receiver_delay_ms"], 100);
        assert!(
            stats["rtt_ms"].as_f64().is_some(),
            "a round trip from the reports: {stats}"
        );
        assert_eq!(stats["video"]["in_flight"], 0, "everything ACKed: {stats}");
        // Nothing sent again that the TV had, but for the kickstarts (the newest frame's last packet, when its ACK is
        // late; one that filled a loss came once): a retransmit is only of what the TV lost, which on loopback happens
        // only under a loaded test run.
        let kicks = stats["video"]["kickstarts"].as_u64().unwrap()
            + stats["audio"]["kickstarts"].as_u64().unwrap();
        let twice = m.lock().unwrap().duplicates as u64;
        assert!(twice <= kicks, "{twice} packets came twice: {stats}");

        s.cmd.send(Cmd::Send(json!({"t": "stop"}))).await.unwrap();
        for _ in 0..100 {
            if fake.tv.lock().unwrap().app.is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let t = fake.tv.lock().unwrap();
        assert!(
            t.app.is_none() && t.log.iter().any(|l| l == "receiver STOP"),
            "{:?}",
            t.log
        );
    }

    /// Packets the TV lost come again when it NACKs them, a frame lost whole too, and the newest frame lost whole
    /// (the TV cannot know of it) comes again by itself, as a kickstart.
    #[tokio::test]
    async fn lost_packets_come_again() {
        let fake = FakeCast::start(600.0).await;
        let s = cast_stream::start(&cast_txt(fake.port), want(vec![AVC], false))
            .await
            .unwrap();
        let m = fake.mirrored().unwrap();
        // Frame 0 (6000 bytes) is 5 packets, the others 3.
        let lose = vec![
            (0, 1),
            (0, 4),
            (2, 0),
            (4, 0),
            (4, 1),
            (4, 2),
            (9, 0),
            (9, 1),
            (9, 2),
        ];
        m.lock().unwrap().lose = lose.clone();
        let media = s.media.clone();
        tokio::task::spawn_blocking(move || send_video(&media, 0..10, 0, false))
            .await
            .unwrap();
        let video = frames(&m, true, 10).await;
        let mut ids: Vec<i64> = video.iter().map(|f| f.id).collect();
        ids.sort();
        assert_eq!(ids, (0..10).collect::<Vec<_>>());
        for f in &video {
            assert_eq!(
                f.data,
                frame(f.id as u64, if f.id == 0 { 6000 } else { 3000 }),
                "frame {}",
                f.id
            );
        }
        let mut again = m.lock().unwrap().came_again.clone();
        again.sort();
        again.dedup();
        assert_eq!(again, lose);
        let st = s.media.video.as_ref().unwrap().stats();
        assert!(st["retransmits"].as_u64().unwrap() >= 6, "{st}");
        assert!(st["kickstarts"].as_u64().unwrap() >= 1, "{st}");
    }

    /// A PLI asks the encoder for a key frame; a new playout delay goes with the next frame, and the TV's feedback
    /// says it plays at it.
    #[tokio::test]
    async fn a_lost_picture_asks_for_a_key_frame_and_the_delay_changes_live() {
        let fake = FakeCast::start(600.0).await;
        let mut s = cast_stream::start(&cast_txt(fake.port), want(vec![AVC], false))
            .await
            .unwrap();
        let m = fake.mirrored().unwrap();
        let v = s.media.video.clone().unwrap();
        tokio::task::spawn_blocking(move || {
            for i in 0..3u64 {
                v.send_frame(&frame(i, 3000), i == 0, i * 16_667, Instant::now());
            }
        })
        .await
        .unwrap();
        frames(&m, true, 3).await;
        m.lock().unwrap().picture_lost = true;
        event(&mut s.events, |v| v["t"] == "keyframe").await;
        s.media.set_delay(60);
        let v = s.media.video.clone().unwrap();
        tokio::task::spawn_blocking(move || {
            v.send_frame(&frame(3, 3000), true, 3 * 16_667, Instant::now());
            v.send_frame(&frame(4, 3000), false, 4 * 16_667, Instant::now());
        })
        .await
        .unwrap();
        let got = frames(&m, true, 5).await;
        assert_eq!(got[3].new_delay_ms, 60);
        assert_eq!(got[4].new_delay_ms, 0, "said once");
        let stats = event(&mut s.events, |v| {
            v["t"] == "stats" && v["receiver_delay_ms"] == 60
        })
        .await;
        assert_eq!(stats["delay_ms"], 60);
    }

    /// With nothing heard back, frames pile up in flight until the playout delay could not be kept: then they are
    /// dropped and a key frame is asked for, deltas wait for it, and the frame ids the TV sees have no gap.
    #[tokio::test]
    async fn too_much_in_flight_waits_for_a_key_frame() {
        let fake = FakeCast::start(600.0).await;
        let mut s = cast_stream::start(&cast_txt(fake.port), want(vec![AVC], false))
            .await
            .unwrap();
        let m = fake.mirrored().unwrap();
        m.lock().unwrap().mute = true;
        let v = s.media.video.clone().unwrap();
        let v2 = v.clone();
        tokio::task::spawn_blocking(move || {
            for i in 0..20u64 {
                v2.send_frame(&frame(i, 3000), i == 0, i * 16_667, Instant::now());
            }
        })
        .await
        .unwrap();
        event(&mut s.events, |v| v["t"] == "keyframe").await;
        assert!(
            v.stats()["dropped"].as_u64().unwrap() >= 10,
            "{}",
            v.stats()
        );
        m.lock().unwrap().mute = false;
        // The TV's feedback frees the window; the key frame the encoder makes is the next frame id.
        frames(&m, true, 5).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        tokio::task::spawn_blocking(move || {
            v.send_frame(&frame(20, 3000), false, 20 * 16_667, Instant::now());
            v.send_frame(&frame(21, 6000), true, 21 * 16_667, Instant::now());
            v.send_frame(&frame(22, 3000), false, 22 * 16_667, Instant::now());
        })
        .await
        .unwrap();
        let got = frames(&m, true, 7).await;
        let ids: Vec<i64> = got.iter().map(|f| f.id).collect();
        assert_eq!(ids, (0..7).collect::<Vec<_>>());
        assert!(
            got[5].key && got[5].data == frame(21, 6000),
            "{:?}",
            got[5].key
        );
        assert_eq!(got[6].data, frame(22, 3000));
    }

    /// A TV that takes no sound offered mirrors without it: the start's sound is refused as a Luch receiver refuses
    /// it.
    #[tokio::test]
    async fn a_tv_without_opus_mirrors_silent() {
        let fake = FakeCast::start(600.0).await;
        fake.tv.lock().unwrap().takes = vec!["h264"];
        let mut s = cast_stream::start(&cast_txt(fake.port), want(vec![AVC], true))
            .await
            .unwrap();
        assert!(s.media.audio.is_none());
        s.cmd
            .send(Cmd::Send(
                json!({"t": "start", "audio": {"codec": "audio/opus"}}),
            ))
            .await
            .unwrap();
        let e = event(&mut s.events, |v| v["t"] == "error").await;
        assert_eq!(
            (e["code"].as_str(), e["detail"].as_str()),
            (Some("codec"), Some("audio/opus"))
        );
        s.cmd.send(Cmd::Send(json!({"t": "start"}))).await.unwrap();
        event(&mut s.events, |v| v["t"] == "ready").await;
    }

    /// A TV that takes AAC and no Opus gets AAC-LC: the capture's 5 ms PCM frames come out as ADTS frames of 1024
    /// samples, each whole, decrypted, 1024 apart on the 48 kHz clock; and the start's sound is taken.
    #[tokio::test]
    async fn a_tv_without_opus_gets_aac() {
        let fake = FakeCast::start(600.0).await;
        fake.tv.lock().unwrap().takes = vec!["h264", "aac"];
        let mut s = cast_stream::start(&cast_txt(fake.port), want(vec![AVC], true))
            .await
            .unwrap();
        assert_eq!(s.media.sound, Some(aac::MIME));
        {
            let t = fake.tv.lock().unwrap();
            let aac = &t.offer["offer"]["supportedStreams"][2];
            assert_eq!(
                (aac["codecName"].as_str(), aac["rtpPayloadType"].as_u64()),
                (Some("aac"), Some(127))
            );
            assert_eq!(
                (aac["sampleRate"].as_u64(), aac["channels"].as_u64()),
                (Some(48_000), Some(2))
            );
        }
        s.cmd
            .send(Cmd::Send(
                json!({"t": "start", "audio": {"codec": "audio/pcm"}}),
            ))
            .await
            .unwrap();
        event(&mut s.events, |v| v["t"] == "ready").await;
        let a = s.media.audio.clone().unwrap();
        tokio::task::spawn_blocking(move || {
            for i in 0..200u64 {
                // The sound as fast as the TV takes it: never more in flight than the playout delay, which a
                // sender drops, however slowly a busy machine runs the fake.
                settled(&a, 1);
                let pcm: Vec<u8> = (0..240u64)
                    .flat_map(|n| {
                        let x =
                            ((i * 240 + n) as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin();
                        let v = ((x * 8000.0) as i16).to_le_bytes();
                        [v, v].concat()
                    })
                    .collect();
                a.send_frame(&pcm, false, 1_000_000 + i * 5000, Instant::now());
            }
        })
        .await
        .unwrap();
        let m = fake.mirrored().unwrap();
        let got = frames(&m, false, 44).await;
        for f in &got {
            assert!(f.key);
            assert_eq!(&f.data[..2], &[0xff, 0xf1], "ADTS, MPEG-4, no CRC");
            assert_eq!(f.data[2], 0x4c, "AAC-LC, 48 kHz, stereo");
            let len = ((f.data[3] as usize & 3) << 11)
                | (f.data[4] as usize) << 3
                | (f.data[5] as usize >> 5);
            assert_eq!(len, f.data.len(), "frame {}", f.id);
        }
        for w in got.windows(2) {
            assert_eq!(w[1].rtp_timestamp.wrapping_sub(w[0].rtp_timestamp), 1024);
        }
    }

    /// Every socket to the TV leaves from our address on its network, as every other socket of this program to a
    /// receiver does (a full-tunnel VPN must not carry it): the CASTV2 connection and the media's UDP, here loopback.
    #[tokio::test]
    async fn the_sockets_are_bound_to_the_tvs_network() {
        let fake = FakeCast::start(600.0).await;
        let d = cast_txt(fake.port);
        assert_eq!(local_of(&d), Some(LOOPBACK));
        let found = Device {
            local: Some("192.168.1.20".parse().unwrap()),
            ..d.clone()
        };
        assert_eq!(
            local_of(&found),
            Some("192.168.1.20".parse().unwrap()),
            "where it was found"
        );

        let tls = crate::tvs::castv2::connect_tls(&d).await.unwrap();
        assert_eq!(tls.get_ref().0.local_addr().unwrap().ip(), LOOPBACK);

        let s = cast_stream::start(&d, want(vec![AVC], true)).await.unwrap();
        let v = s.media.video.clone().unwrap();
        assert_eq!(v.socket().local_addr().unwrap().ip(), LOOPBACK);
        let media = s.media.clone();
        tokio::task::spawn_blocking(move || send_video(&media, 0..3, 0, false))
            .await
            .unwrap();
        let m = fake.mirrored().unwrap();
        frames(&m, true, 3).await;
        assert_eq!(m.lock().unwrap().from.unwrap().ip(), LOOPBACK);
    }

    /// A TV found at an IPv6 address mirrors over IPv6: the connection, the offer and the media in its family.
    #[tokio::test]
    async fn a_tv_at_an_ipv6_address_mirrors() {
        let six: IpAddr = std::net::Ipv6Addr::LOCALHOST.into();
        let fake = FakeCast::start_on(six, 600.0).await;
        let txt = crate::tvs::txt_map(&[
            b"id=6f".to_vec(),
            b"fn=Living room TV".to_vec(),
            b"ca=4101".to_vec(),
        ]);
        let d = mdns::device("::1", fake.port, &txt).unwrap();
        let s = cast_stream::start(&d, want(vec![AVC], true)).await.unwrap();
        assert_eq!(fake.tv.lock().unwrap().peers[0].ip(), six);
        let v = s.media.video.clone().unwrap();
        assert_eq!(v.socket().local_addr().unwrap().ip(), six);
        let media = s.media.clone();
        tokio::task::spawn_blocking(move || send_video(&media, 0..5, 0, false))
            .await
            .unwrap();
        let m = fake.mirrored().unwrap();
        let got = frames(&m, true, 5).await;
        assert_eq!(got[4].data, frame(4, 3000));
        assert_eq!(m.lock().unwrap().from.unwrap().ip(), six);
    }

    /// Some Google TVs (an XGIMI's mediashell) lack the audio mirroring app: sound only goes through the video
    /// mirroring one.
    #[tokio::test]
    async fn sound_only_without_the_audio_app_goes_through_the_mirroring_one() {
        let fake = FakeCast::start(600.0).await;
        fake.tv.lock().unwrap().lacks = vec![AUDIO_APP];
        let s = cast_stream::start(&cast_txt(fake.port), want(vec![], true))
            .await
            .unwrap();
        assert_eq!(s.codec, None);
        assert!(s.media.video.is_none() && s.media.audio.is_some());
        assert_eq!(fake.tv.lock().unwrap().app_id, MIRRORING_APP);
    }

    /// Sound only launches the audio mirroring app and offers Opus alone; a TV that takes nothing offered says no,
    /// and its app is closed again.
    #[tokio::test]
    async fn sound_only_and_a_refusal() {
        let fake = FakeCast::start(600.0).await;
        let s = cast_stream::start(&cast_txt(fake.port), want(vec![], true))
            .await
            .unwrap();
        assert_eq!(s.codec, None);
        assert!(s.media.video.is_none() && s.media.audio.is_some());
        {
            let t = fake.tv.lock().unwrap();
            assert_eq!(t.app_id, AUDIO_APP);
            let offered: Vec<&str> = t.offer["offer"]["supportedStreams"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["codecName"].as_str().unwrap())
                .collect();
            assert_eq!(offered, ["opus", "aac"], "the sound alone");
        }
        drop(s);
        fake.tv.lock().unwrap().takes = vec!["vp8"];
        let e = cast_stream::start(&cast_txt(fake.port), want(vec![AVC], true))
            .await
            .err()
            .unwrap();
        assert!(e.contains("no supported streams"), "{e}");
        assert!(fake.tv.lock().unwrap().app.is_none(), "closed again");
    }

    /// The TV's volume goes through the session; the mirroring app closed on the TV (or taken by another phone)
    /// stops the mirror and ends the session.
    #[tokio::test]
    async fn volume_and_the_end_on_the_tv() {
        let fake = FakeCast::start(600.0).await;
        let mut s = cast_stream::start(&cast_txt(fake.port), want(vec![AVC], false))
            .await
            .unwrap();
        let v = s
            .session
            .ask(Ask::Volume(json!({"t": "volume", "level": 40})))
            .await
            .unwrap();
        assert_eq!(v["level"], 40);
        assert!(s
            .session
            .ask(Ask::Cmd(json!({"do": "pause"})))
            .await
            .is_err());
        fake.take_over();
        let stop = event(&mut s.events, |v| v["t"] == "stop").await;
        assert_eq!(stop["reason"], "screen_closed");
        for _ in 0..100 {
            if s.session.ended() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the session did not end");
    }
}

/// Found over real SSDP multicast (TTL 0: only this machine hears it), then played, paused, sought, its volume
/// set, played to the end.
#[tokio::test]
async fn a_dlna_tv_is_found_and_plays_to_the_end() {
    let fake = FakeRenderer::start(4.0).await;
    let answers = ssdp::search(
        ssdp::Target {
            to: ssdp::GROUP.into(),
            ttl: 0,
        },
        &[std::net::Ipv4Addr::LOCALHOST],
        Duration::from_millis(1500),
    )
    .await
    .unwrap();
    let a = answers
        .iter()
        .find(|a| a.usn.starts_with(&fake.udn))
        .unwrap_or_else(|| {
            panic!("the fake renderer did not answer the multicast search: {answers:?}")
        });
    let d = ssdp::describe(&a.location, a.local).await.unwrap().unwrap();
    assert_eq!((d.kind, d.name.as_str()), (Kind::Dlna, "Living room TV"));

    let srv = files();
    let m = video_and_subs(&srv);
    dlna::prepare(&srv, &m);
    let (s, mut rx) = play(&d, m.clone()).await.unwrap();
    until(&mut rx, is("playing")).await;
    {
        let av = fake.av.lock().unwrap();
        let f = &av.fetches[0];
        assert_eq!(f.status, 206, "a TV asks for a range: {f:?}");
        assert_eq!(
            f.headers["contentfeatures.dlna.org"],
            crate::cast::DLNA_STREAM
        );
        assert_eq!(f.headers["transfermode.dlna.org"], "Streaming");
        assert_eq!(f.headers["captioninfo.sec"], m.subs[0].url);
        assert_eq!(f.headers["content-range"], "bytes 0-49999/50000");
        assert!(av.meta.contains("sec:CaptionInfoEx"));
        assert_eq!(av.uri, m.url);
    }
    let acts = fake.actions();
    assert_eq!(
        &acts[..3],
        ["Stop", "SetAVTransportURI", "Play"],
        "{acts:?}"
    );

    let cmd = |c: Value| s.ask(Ask::Cmd(c));
    cmd(json!({"do": "pause"})).await.unwrap();
    let p = until(&mut rx, is("paused")).await;
    assert_eq!(p["by"], "sender");
    cmd(json!({"do": "seek", "pos": 2})).await.unwrap();
    until(&mut rx, |v| v["state"] == "paused" && v["pos"] == 2.0).await;
    assert_eq!(
        cmd(json!({"do": "rate", "rate": 1.5})).await.unwrap_err(),
        "this TV plays at one speed only"
    );
    let vol = |v: Value| s.ask(Ask::Volume(v));
    assert_eq!(
        vol(json!({"t": "volume", "level": 40})).await.unwrap(),
        json!({"level": 40, "muted": false})
    );
    assert_eq!(
        vol(json!({"t": "volume", "step": 1})).await.unwrap(),
        json!({"level": 45, "muted": false})
    );
    assert_eq!(
        vol(json!({"t": "volume", "muted": true})).await.unwrap(),
        json!({"level": 45, "muted": true})
    );
    cmd(json!({"do": "play"})).await.unwrap();
    until(&mut rx, is("ended")).await;
    let end = until(&mut rx, is("stopped")).await;
    assert_eq!(end["reason"], "ended");
}

#[tokio::test]
async fn a_dlna_tv_stopped_on_its_remote_or_by_us() {
    let fake = FakeRenderer::start(600.0).await;
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    let srv = files();
    let mut m = Media::from_message(&build(&srv, &[temp("a.mp4", &[1u8; 1000])])).unwrap();
    m.start = 30.0;
    let (_s, mut rx) = play(&d, m.clone()).await.unwrap();
    // The start position is sought once it plays.
    until(&mut rx, |v| {
        v["state"] == "playing" && v["pos"].as_f64().unwrap() >= 30.0
    })
    .await;
    fake.press_stop();
    assert_eq!(until(&mut rx, is("stopped")).await["reason"], "receiver");

    let (s, mut rx) = play(&d, m).await.unwrap();
    until(&mut rx, is("playing")).await;
    s.ask(Ask::Stop).await.unwrap();
    assert_eq!(until(&mut rx, is("stopped")).await["reason"], "sender");
    assert_eq!(fake.av.lock().unwrap().state, "STOPPED");
}

// ---------- several pictures ----------

/// `n` files that pass for JPEG pictures (the fakes fetch them, they do not decode them).
fn pictures(n: usize) -> Vec<std::path::PathBuf> {
    let dir = std::env::temp_dir().join(format!("luch-album-{}", crate::cast::token()));
    std::fs::create_dir_all(&dir).unwrap();
    (0..n)
        .map(|i| {
            let p = dir.join(format!("photo {i}.jpg"));
            let mut b = vec![0xff, 0xd8, 0xff, 0xe0];
            b.extend(std::iter::repeat_n(i as u8, 2000));
            std::fs::write(&p, b).unwrap();
            p
        })
        .collect()
}

/// An album of `n` pictures served to loopback, a black one for blanking, and a log of what was readied.
fn album_of(
    srv: &crate::cast::FileServer,
    n: usize,
) -> (album::Album, std::sync::Arc<std::sync::Mutex<Vec<usize>>>) {
    let mut files = pictures(n + 1);
    let black = files.pop().unwrap();
    let mut a = album::from_message(&build(srv, &files)).unwrap();
    a.blank = Some(
        album::from_message(&build(srv, &[black]))
            .unwrap()
            .items
            .remove(0),
    );
    let readied = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let r = readied.clone();
    a.prepare = Some(std::sync::Arc::new(move |n| {
        r.lock().unwrap().push(n);
        Box::pin(async { Ok(()) })
    }));
    (a, readied)
}

#[tokio::test]
async fn a_dlna_tv_turns_through_an_album() {
    // A renderer that "plays" a picture for half a second and stops, as many do: the album stays.
    let fake = FakeRenderer::start(0.5).await;
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    let srv = files();
    let (a, _) = album_of(&srv, 3);
    let urls: Vec<String> = a.items.iter().map(|m| m.url.clone()).collect();
    let (s, mut rx) = show_photos(&d, a).await.unwrap();
    let v = until(&mut rx, is("playing")).await;
    assert_eq!(v["photos"], 3);
    assert_eq!(fake.av.lock().unwrap().uri, urls[0]);
    let f = fake.av.lock().unwrap().fetches[0].clone();
    assert_eq!(
        f.headers["contentfeatures.dlna.org"],
        crate::cast::DLNA_PHOTO
    );
    assert!(fake
        .av
        .lock()
        .unwrap()
        .meta
        .contains("object.item.imageItem.photo"));
    s.ask(Ask::Cmd(json!({"do": "next"}))).await.unwrap();
    until(&mut rx, |v| v["photo_index"] == 1).await;
    assert_eq!(fake.av.lock().unwrap().uri, urls[1]);
    let acts = fake.actions();
    let tail: Vec<&str> = acts
        .iter()
        .map(String::as_str)
        .filter(|a| !a.starts_with("Get"))
        .collect();
    assert_eq!(
        tail,
        [
            "Stop",
            "SetAVTransportURI",
            "Play",
            "SetAVTransportURI",
            "Play"
        ]
    );
    // STOPPED after a while ends nothing; the TV showing something else does.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!s.ended());
    s.ask(Ask::Cmd(json!({"do": "blank", "on": true})))
        .await
        .unwrap();
    until(&mut rx, |v| v["blank"] == true).await;
    fake.av.lock().unwrap().uri = "http://192.0.2.9/other.mp4".into();
    assert_eq!(until(&mut rx, is("stopped")).await["reason"], "replaced");
}

#[tokio::test]
async fn a_chromecast_plays_with_subtitles_and_obeys() {
    let fake = FakeCast::start(30.0).await;
    let d = cast_txt(fake.port);
    let srv = files();
    let mut m = video_and_subs(&srv);
    castv2::prepare(&srv, &mut m);
    assert_eq!(
        m.subs[0].mime, "text/vtt",
        "SubRip is served as WebVTT to a Chromecast"
    );
    let (s, mut rx) = play(&d, m).await.unwrap();
    until(&mut rx, is("playing")).await;
    {
        let tv = fake.tv.lock().unwrap();
        let log = tv.log.join(", ");
        assert!(
            log.starts_with("connection CONNECT, receiver LAUNCH, connection CONNECT, media LOAD"),
            "{log}"
        );
        assert_eq!(
            tv.tracks,
            [("text/vtt; charset=utf-8".to_string(), true)],
            "WebVTT with CORS"
        );
        assert_eq!(tv.active_tracks, [1]);
    }
    let cmd = |c: Value| s.ask(Ask::Cmd(c));
    cmd(json!({"do": "pause"})).await.unwrap();
    assert_eq!(until(&mut rx, is("paused")).await["by"], "sender");
    cmd(json!({"do": "seek", "pos": 1})).await.unwrap();
    until(&mut rx, |v| v["state"] == "paused" && v["pos"] == 1.0).await;
    cmd(json!({"do": "sub", "id": null})).await.unwrap();
    assert!(fake.tv.lock().unwrap().active_tracks.is_empty());
    cmd(json!({"do": "rate", "rate": 2.0})).await.unwrap();
    until(&mut rx, |v| v["rate"] == 2.0).await;
    assert!(cmd(json!({"do": "audio", "id": "a1"})).await.is_err());
    let vol = |v: Value| s.ask(Ask::Volume(v));
    assert_eq!(
        vol(json!({"t": "volume", "level": 40})).await.unwrap(),
        json!({"level": 40, "muted": false})
    );
    assert_eq!(
        vol(json!({"t": "volume", "step": 1})).await.unwrap(),
        json!({"level": 45, "muted": false})
    );
    assert!((fake.tv.lock().unwrap().volume - 0.45).abs() < 1e-9);
    cmd(json!({"do": "play"})).await.unwrap();
    until(&mut rx, is("playing")).await;
    // Paused with the TV's remote: told as the receiver's doing.
    tokio::time::sleep(Duration::from_secs(3)).await;
    fake.press_pause();
    assert_eq!(until(&mut rx, is("paused")).await["by"], "receiver");
    cmd(json!({"do": "seek", "pos": 28})).await.unwrap();
    cmd(json!({"do": "play"})).await.unwrap();
    until(&mut rx, is("ended")).await;
    assert_eq!(until(&mut rx, is("stopped")).await["reason"], "ended");
}

#[tokio::test]
async fn a_chromecast_session_ends_when_stopped_or_taken_over() {
    let fake = FakeCast::start(600.0).await;
    let d = cast_txt(fake.port);
    let srv = files();
    let m = Media::from_message(&build(&srv, &[temp("a.mp4", &[1u8; 1000])])).unwrap();
    let (s, mut rx) = play(&d, m.clone()).await.unwrap();
    until(&mut rx, is("playing")).await;
    s.ask(Ask::Stop).await.unwrap();
    assert_eq!(until(&mut rx, is("stopped")).await["reason"], "sender");
    assert!(
        fake.tv.lock().unwrap().app.is_none(),
        "our app is closed on the TV"
    );

    let (_s, mut rx) = play(&d, m).await.unwrap();
    until(&mut rx, is("playing")).await;
    fake.take_over();
    assert_eq!(until(&mut rx, is("stopped")).await["reason"], "replaced");
}

#[tokio::test]
async fn a_chromecast_refuses_what_it_cannot_fetch() {
    let fake = FakeCast::start(60.0).await;
    let d = cast_txt(fake.port);
    let m = Media {
        url: "http://127.0.0.1:9/nothing.mp4".into(),
        mime: "video/mp4".into(),
        ..Default::default()
    };
    let e = play(&d, m).await.err().unwrap();
    assert!(e.contains("LOAD_FAILED"), "{e}");
}

/// A Cast receiver drops a sender that stays silent; a session that lasts longer than its timeout must keep
/// sending PINGs and answering the TV's.
#[tokio::test]
async fn a_chromecast_session_keeps_its_heartbeat() {
    let fake = FakeCast::start(600.0).await;
    let d = cast_txt(fake.port);
    let srv = files();
    let m = Media::from_message(&build(&srv, &[temp("a.mp4", &[1u8; 1000])])).unwrap();
    let (s, mut rx) = play(&d, m).await.unwrap();
    until(&mut rx, is("playing")).await;
    tokio::time::sleep(Duration::from_secs(11)).await;
    assert!(fake.tv.lock().unwrap().pings_from_sender >= 2);
    assert_eq!(s.state()["state"], "playing");
    s.ask(Ask::Cmd(json!({"do": "state"}))).await.unwrap();
    assert!(rx.try_recv().is_ok() || until(&mut rx, is("playing")).await["state"] == "playing");
}

#[tokio::test]
async fn a_chromecast_turns_through_an_album() {
    let fake = FakeCast::start(30.0).await;
    let d = cast_txt(fake.port);
    let srv = files();
    let (a, readied) = album_of(&srv, 3);
    let urls: Vec<String> = a.items.iter().map(|m| m.url.clone()).collect();
    let black = a.blank.clone().unwrap().url;
    let (s, mut rx) = show_photos(&d, a).await.unwrap();
    let v = until(&mut rx, is("playing")).await;
    assert_eq!(
        (v["photo_index"].as_u64(), v["photos"].as_u64()),
        (Some(0), Some(3))
    );
    let cmd = |c: Value| s.ask(Ask::Cmd(c));
    // Each turn is one LOAD of a picture (streamType NONE); the picture interrupted before it ends nothing.
    for (c, want) in [
        (json!({"do": "next"}), 1),
        (json!({"do": "photo_index", "index": 2}), 2),
        (json!({"do": "prev"}), 1),
    ] {
        cmd(c).await.unwrap();
        until(&mut rx, |v| v["photo_index"] == want).await;
    }
    // Next on the last picture, or the one shown, loads nothing.
    cmd(json!({"do": "photo_index", "index": 1})).await.unwrap();
    assert_eq!(
        fake.tv.lock().unwrap().loads,
        [&urls[0], &urls[1], &urls[2], &urls[1]].map(String::clone)
    );
    // Black, and back to the same picture.
    cmd(json!({"do": "blank", "on": true})).await.unwrap();
    until(&mut rx, |v| v["blank"] == true).await;
    cmd(json!({"do": "blank", "on": false})).await.unwrap();
    until(&mut rx, |v| v["blank"].is_null() && v["photo_index"] == 1).await;
    {
        let tv = fake.tv.lock().unwrap();
        assert_eq!(tv.loads[4..], [black, urls[1].clone()]);
        assert!(tv.loads.iter().all(|u| !u.is_empty()));
        assert!(
            tv.log.iter().filter(|l| *l == "receiver LAUNCH").count() == 1,
            "one launch"
        );
    }
    assert_eq!(*readied.lock().unwrap(), [0, 1, 2, 1, 1]);
    assert!(cmd(json!({"do": "photo_index", "index": 3})).await.is_err());
    assert!(cmd(json!({"do": "seek", "pos": 3})).await.is_err());
    // Stays while shown (no time passes on a picture), ends on Stop.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!s.ended());
    s.ask(Ask::Stop).await.unwrap();
    assert_eq!(until(&mut rx, is("stopped")).await["reason"], "sender");
}

/// The renderers on the LANs, described: what the tray, the command line and the browser's host list.
#[tokio::test]
async fn renderers_are_found_and_described() {
    let fake = FakeRenderer::start(60.0).await;
    let found = ssdp::renderers(
        ssdp::Target {
            to: ssdp::GROUP.into(),
            ttl: 0,
        },
        &[std::net::Ipv4Addr::LOCALHOST],
        Duration::from_millis(1200),
    )
    .await;
    let d = found
        .iter()
        .find(|d| d.id == format!("dlna:{}", fake.udn.trim_start_matches("uuid:")))
        .unwrap_or_else(|| panic!("not found: {found:?}"));
    assert_eq!(d.name, "Living room TV");
    assert!(d.local.is_some(), "{d:?}");
}

/// The levels next to a Cast TV's name: its receiver status's volume, from a GET_STATUS that launches nothing.
#[tokio::test]
async fn a_cast_tv_tells_its_volume_without_launching_anything() {
    let fake = FakeCast::start(600.0).await;
    {
        let mut t = fake.tv.lock().unwrap();
        t.volume = 0.35;
        t.muted = true;
    }
    let d = cast_txt(fake.port);
    let l = levels(&d, Duration::from_millis(1500)).await.unwrap();
    assert_eq!(l.text(), "🔇 35%");
    assert!(fake.tv.lock().unwrap().app.is_none(), "nothing launched");
}

/// The levels next to a DLNA TV's name: RenderingControl's GetVolume and GetMute.
#[tokio::test]
async fn a_dlna_tv_tells_its_volume_through_rendering_control() {
    let fake = FakeRenderer::start(60.0).await;
    fake.av.lock().unwrap().volume = 35;
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    let l = levels(&d, Duration::from_millis(1500)).await.unwrap();
    assert_eq!(l.text(), "🔊 35%");
    let acts = fake.actions();
    assert!(acts.iter().any(|a| a.contains("GetVolume")), "{acts:?}");
    assert!(
        !acts
            .iter()
            .any(|a| a.contains("Play") || a.contains("SetAVTransportURI")),
        "{acts:?}"
    );
}

/// Cast speakers and speaker groups: a group is a row of its own even at its leader's address (a TV's or a
/// speaker's), every speaker row has no screen and comes after the TVs, and each says how far behind it plays.
#[test]
fn cast_speakers_and_groups_are_rows_of_their_own_and_say_their_delay() {
    let cast = |id: &str, model: &str, ca: &str, port: u16| {
        let txt = txt_map(&[
            format!("id={id}").into_bytes(),
            format!("fn=Room {id}").into_bytes(),
            format!("md={model}").into_bytes(),
            format!("ca={ca}").into_bytes(),
        ]);
        mdns::device("192.168.1.60", port, &txt).unwrap()
    };
    let tv = cast("tv", "Chromecast", "4101", 8009);
    let group = cast("grp", live_sound::CAST_GROUP_MODEL, "199172", 32100);
    let mini = cast("mini", "Google Nest Mini", "199172", 8009);
    // A Luch receiver at the group's leader's address takes the TV's ways, never the group.
    let (luch, rest) = rows(&[group.address], &[group.clone(), tv.clone()]);
    assert_eq!(luch[0].iter().map(|d| &d.id).collect::<Vec<_>>(), [&tv.id]);
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0][0].id, group.id);
    let (_, rows) = rows(&[], &[group.clone(), tv.clone()]);
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0][0].id, tv.id, "the TV first");
    assert_eq!(rows[1].len(), 1);
    assert_eq!(rows[1][0].id, group.id);
    let g = Entry::from(&group);
    assert!(!g.screen && g.can == ["audio", "volume"]);
    assert_eq!(sound_ms(&g), Some(live_sound::CAST_HTTP_MS));
    let m = Entry::from(&mini);
    assert!(!m.screen);
    assert_eq!(sound_ms(&m), Some(live_sound::CAST_STREAM_MS));
    assert_eq!(
        sound_ms(&Entry::from(&tv)),
        None,
        "a TV's sound is no speaker's"
    );
    let row = &group_of(&[mini]);
    assert_eq!(screen(row), Some(false));
    assert_eq!(best_for(row, "audio").map(|e| e.kind), Some(Kind::Cast));
    assert!(
        best_for(row, "media").is_none(),
        "no files to a Cast speaker"
    );
}

fn group_of(ds: &[Device]) -> Group {
    group(ds.iter().map(Entry::from)).remove(0)
}

/// LUCH-3P: a play the TV stopped on its remote, played to its end or stopped here is no failure; one the TV could
/// not play, or a TV that went away, is.
#[test]
fn a_play_ends_in_failure_only_when_it_failed() {
    let stopped = |reason: &str, detail: &str| json!({"t": "media_state", "state": "stopped", "reason": reason, "detail": detail});
    let on_remote = stopped(
        "receiver",
        "the TV ended the session (on its remote, or another device took it over)",
    );
    assert_eq!(play_ended(&on_remote, None), Ok(()));
    assert_eq!(play_ended(&stopped("ended", ""), None), Ok(()));
    assert_eq!(play_ended(&stopped("sender", ""), None), Ok(()));
    assert_eq!(play_ended(&stopped("replaced", ""), None), Ok(()));
    assert_eq!(
        play_ended(&on_remote, Some("the TV could not play it")),
        Err("the TV could not play it".into())
    );
    assert_eq!(
        play_ended(
            &stopped("gone", "the TV went away: the device did not answer GET"),
            None
        ),
        Err("the TV went away: the device did not answer GET".into())
    );
    assert_eq!(
        play_ended(&json!({"state": "stopped", "reason": "gone"}), None),
        Err("the TV went away".into())
    );
}

/// LUCH-41: a DLNA TV that takes the link and then answers Play with 704 (Format not supported for playback), or
/// SetAVTransportURI with 714 (Illegal MIME-type), cannot play the file's format: said in words with what to do
/// instead, and not reported as Luch's failure.
#[tokio::test]
async fn a_dlna_tv_that_cannot_play_the_format_says_so() {
    let fake = FakeRenderer::start(60.0).await;
    fake.av.lock().unwrap().cannot_decode = true;
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    let srv = files();
    let m = Media::from_message(&build(&srv, &[temp("film.mkv", &[1u8; 1000])])).unwrap();
    let e = play(&d, m)
        .await
        .err()
        .expect("a TV that cannot decode it refuses");
    assert!(e.contains(dlna::FORMAT_REFUSED), "{e}");
    assert!(e.contains("UPnP error 704"), "{e}");
    assert!(crate::pair::persons_answer(&format!("tv: {e}")), "{e}");

    let fake = FakeRenderer::start(60.0).await;
    let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
    let m = Media::from_message(&build(&srv, &[temp("film.mp4", &[1u8; 1000])])).unwrap();
    fake.av.lock().unwrap().refuse.push(m.mime.clone());
    let e = play(&d, m)
        .await
        .err()
        .expect("a TV refusing the type refuses");
    assert!(
        e.contains(dlna::FORMAT_REFUSED) && e.contains("UPnP error 714"),
        "{e}"
    );
    // Any other failure is said as it was.
    assert_eq!(
        dlna::format_refused("TV", "video/mp4", "Play: UPnP error 701".into()),
        "Play: UPnP error 701"
    );
}
