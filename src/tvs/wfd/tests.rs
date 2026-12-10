//! The Miracast source against real sinks' answers (golden M3s), its transport stream taken apart, and whole sessions
//! with the strict fake sink on localhost (fake_sink.rs).

use std::{
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
        Arc,
    },
    time::Duration,
};

use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use super::fake_sink::{self, Do, FakeSink, Profile, Seen};
use super::proto::{self, Codec, Ours, Params, CBP, CHP};
use super::send::{Knobs, Sender};
use super::ts::{self, Mux, Rtp, VideoInfo};
use super::{mice::Mice, open, quirks, serve};
use crate::tvs::{Cmd, MediaSink};

// ---------- real sinks' M3 answers ----------

/// A Samsung HG50BU800 (Tizen 6.5), as sway-miracast's sink profile records it (sinks/samsung-tizen65-hg50bu800.md).
pub(crate) const SAMSUNG: &[(&str, &str)] = &[
    (
        "wfd_video_formats",
        "40 00 01 10 000001e3 0f3fffff 00000fff 00 0000 00c8 01 none none",
    ),
    ("wfd_audio_codecs", "LPCM 00000003 00, AAC 00000001 00"),
    ("wfd_content_protection", "HDCP2.1 port=9999"),
    (
        "wfd_uibc_capability",
        "input_category_list=GENERIC, HIDC; generic_cap_list=SingleTouch, MultiTouch; \
         hidc_cap_list=Keyboard/USB, Keyboard/BT, MultiTouch/USB;port=none",
    ),
    ("wfd_display_edid", "none"),
    ("wfd2_video_formats", "none"),
    ("wfd2_audio_codecs", "none"),
    ("microsoft_latency_management_capability", "supported"),
];
pub(crate) const SAMSUNG_AGENT: &str = "SVDTZ6_5/SEC-UIBC3";

/// An LG OLED55C21LA (C2), from fluxcast's tests: its R1 formats have no 1080p60, its R2 ones do. (Its sound list was
/// not recorded: LPCM, which every sink must take.)
pub(crate) const LG_C2: &[(&str, &str)] = &[
    (
        "wfd_video_formats",
        "40 00 01 10 000194FF 155575DF 00000555 00 0000 0000 1F none none",
    ),
    (
        "wfd2_video_formats",
        "20 01 01 0040 0000000F97FF 0001555575DF 000000000555 00 0000 0000 1F, \
         01 02 0040 0000000F97FF 0001555575DF 000000000555 00 0000 0000 1F, \
         01 20 0040 0000000F97FF 0001555575DF 000000000555 00 0000 0000 1F 00",
    ),
    ("wfd_audio_codecs", "LPCM 00000002 00"),
    ("wfd_content_protection", "none"),
];

/// A Roku TV, from rokast's tests: CBP and CHP in one tuple, against the spec's one bit.
pub(crate) const ROKU: &[(&str, &str)] = &[
    (
        "wfd_video_formats",
        "00 00 03 10 0001ffff 1fffffff 00000fff 00 0000 0000 11 none none",
    ),
    ("wfd_audio_codecs", "LPCM 00000003 00, AAC 0000000f 00"),
    ("wfd_content_protection", "none"),
];

/// MS-WFDPE section 3's M3 answer for latency management: what Microsoft's sinks say.
pub(crate) const MICROSOFT: &[(&str, &str)] = &[
    (
        "wfd_video_formats",
        "00 00 01 01 00000001 00000000 00000000 00 0000 0000 00 none none",
    ),
    ("wfd_audio_codecs", "LPCM 00000003 00"),
    ("microsoft_latency_management_capability", "supported"),
];

fn params(caps: &[(&str, &str)]) -> Params {
    Params(
        caps.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

pub(crate) fn h264_only() -> Ours {
    Ours {
        codecs: vec![Codec::H264],
        max: (1920, 1080),
        fps: 60,
        baseline_only: false,
    }
}

fn choose(caps: &[(&str, &str)], ours: &Ours) -> Option<proto::Choice> {
    let p = params(caps);
    let r1 = p.get("wfd_video_formats").and_then(proto::video_formats);
    let r2 = p
        .get("wfd2_video_formats")
        .and_then(proto::wfd2_video_formats);
    proto::choose(r1.as_ref(), r2.as_ref(), ours)
}

#[test]
fn a_samsung_gets_full_hd_at_60_in_constrained_baseline() {
    let p = params(SAMSUNG);
    let vf = proto::video_formats(p.get("wfd_video_formats").unwrap()).unwrap();
    assert_eq!((vf.native, vf.formats.len()), (0x40, 1));
    assert_eq!((vf.formats[0].profiles, vf.formats[0].level), (CBP, 0x10));
    let c = choose(SAMSUNG, &h264_only()).unwrap();
    assert_eq!(
        (c.mode.to_string(), c.profile, c.level, c.r2),
        ("1920x1080p60".into(), CBP, 42, false)
    );
    assert_eq!(
        c.m4(),
        "00 00 01 10 00000100 00000000 00000000 00 0000 0000 00 none none"
    );
    assert!(proto::plays_lpcm(&proto::audio_codecs(
        p.get("wfd_audio_codecs").unwrap()
    )));
    assert!(proto::has_hdcp(p.get("wfd_content_protection").unwrap()));
    assert_eq!(
        proto::uibc_categories(p.get("wfd_uibc_capability").unwrap()),
        ["GENERIC", "HIDC"]
    );
    assert!(proto::wfd2_video_formats("none").is_none());
    let (q, rules) = quirks::of(&quirks::Sink {
        agent: SAMSUNG_AGENT.into(),
        name: "[TV] Samsung BU8000".into(),
        caps: p,
    });
    assert!(q.sec_low_latency && q.sec_full_view && q.baseline_only && q.keepalive);
    assert_eq!(rules, ["samsung-sec", "samsung-cbp", "microsoft-latency"]);
}

#[test]
fn an_lg_c2_gets_1080p60_through_its_r2_formats() {
    let c = choose(LG_C2, &h264_only()).unwrap();
    assert_eq!(
        (c.mode.to_string(), c.codec, c.profile, c.level, c.r2),
        ("1920x1080p60".into(), Codec::H264, CHP, 42, true)
    );
    assert_eq!(
        c.m4(),
        "00 01 02 0010 000000000100 000000000000 000000000000 00 0000 0000 00 00"
    );
    // Its R1 formats alone: the biggest 60 Hz mode is VESA's 1366x768.
    let r1_only: Vec<_> = LG_C2
        .iter()
        .filter(|(k, _)| !k.starts_with("wfd2"))
        .copied()
        .collect();
    let c = choose(&r1_only, &h264_only()).unwrap();
    assert_eq!(
        (c.mode.to_string(), c.mode.table, c.profile),
        ("1366x768p60".into(), proto::Table::Vesa, CBP)
    );
    assert_eq!(
        c.m4(),
        "00 00 01 10 00000000 00002000 00000000 00 0000 0000 00 none none"
    );
    // Its 4K modes are at 30 at most: nothing above 1080p60 even with H.265 and 4K allowed.
    let big = Ours {
        codecs: vec![Codec::H264, Codec::H265],
        max: (3840, 2160),
        ..h264_only()
    };
    assert_eq!(
        choose(LG_C2, &big).unwrap().mode.to_string(),
        "1920x1080p60"
    );
}

#[test]
fn a_roku_naming_two_profiles_in_one_tuple_gets_baseline() {
    let c = choose(ROKU, &h264_only()).unwrap();
    assert_eq!(
        (c.mode.to_string(), c.profile, c.level),
        ("1920x1080p60".into(), CBP, 42)
    );
    // 720p only when that is the most we send.
    let small = Ours {
        max: (1280, 720),
        ..h264_only()
    };
    assert_eq!(
        choose(ROKU, &small).unwrap().mode.to_string(),
        "1280x720p60"
    );
}

#[test]
fn microsofts_example_gets_the_one_mode_it_has_and_low_latency() {
    let c = choose(MICROSOFT, &h264_only()).unwrap();
    assert_eq!((c.mode.to_string(), c.level), ("640x480p60".into(), 31));
    assert_eq!(
        c.m4(),
        "00 00 01 01 00000001 00000000 00000000 00 0000 0000 00 none none"
    );
    let (q, rules) = quirks::of(&quirks::Sink {
        caps: params(MICROSOFT),
        ..Default::default()
    });
    assert!(q.ms_low_latency && q.keepalive);
    assert_eq!(rules, ["microsoft-latency"]);
    // The Wireless Display Adapter, by its name: no M16 (it ends the session on one).
    let (q, _) = quirks::of(&quirks::Sink {
        name: "Microsoft Wireless Display Adapter".into(),
        ..Default::default()
    });
    assert!(!q.keepalive);
}

#[test]
fn a_4k_sink_with_h265_in_r2_gets_4k60_in_h265_only_when_we_encode_it() {
    // An R2 sink offering H.265 Main at level 5.1 with 3840x2160p60, and H.264 CBP 4.2 at 1080p60.
    let caps = [(
        "wfd2_video_formats",
        "00 02 01 0010 000000200100 000000000000 000000000000 00 0000 0000 00, \
         01 01 0010 000000000100 000000000000 000000000000 00 0000 0000 00 00",
    )];
    let big = Ours {
        codecs: vec![Codec::H264, Codec::H265],
        max: (3840, 2160),
        ..h264_only()
    };
    let c = choose(&caps, &big).unwrap();
    assert_eq!(
        (c.codec, c.mode.to_string(), c.level),
        (Codec::H265, "3840x2160p60".into(), 51)
    );
    assert_eq!(
        c.m4(),
        "00 02 01 0010 000000200000 000000000000 000000000000 00 0000 0000 00 00"
    );
    let c = choose(&caps, &h264_only()).unwrap();
    assert_eq!(
        (c.codec, c.mode.to_string()),
        (Codec::H264, "1920x1080p60".into())
    );
}

#[test]
fn the_specs_example_and_odd_answers_parse() {
    // WFD 2.1 Appendix E.1's M3 answer, as a whole message.
    let mut d = proto::Decoder::default();
    let body = "wfd_video_formats: 00 00 01 01 00000001 00000000 00000000 00 0000 0000 00 none none\r\n\
                wfd_audio_codecs: LPCM 00000003 00\r\nwfd_3d_video_formats: none\r\nwfd_content_protection: none\r\n\
                wfd_display_edid: none\r\nwfd_coupled_sink: none\r\n\
                wfd_client_rtp_ports: RTP/AVP/UDP;unicast 1028 0 mode=play\r\n";
    d.feed(format!("RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Length: {}\r\nContent-Type: text/parameters\r\n\r\n{body}", body.len()).as_bytes());
    let m = d.next().unwrap().unwrap();
    let p = Params::parse(&m.body);
    assert_eq!(
        proto::rtp_port(p.get("wfd_client_rtp_ports").unwrap()),
        Some(1028)
    );
    assert!(!proto::has_hdcp(p.get("wfd_content_protection").unwrap()));
    // TCP transport, a port of 0, a secondary sink's "none", a truncated list: nothing usable, no panic.
    assert_eq!(
        proto::rtp_port("RTP/AVP/TCP;unicast 19000 0 mode=play"),
        None
    );
    assert_eq!(proto::rtp_port("RTP/AVP/UDP;unicast 0 0 mode=play"), None);
    assert!(proto::video_formats("none").is_none());
    assert!(proto::video_formats("00 00").is_none());
    assert!(proto::audio_codecs("AAC 00000001").is_empty());
    assert!(!proto::plays_lpcm(&proto::audio_codecs("AAC 00000001 00")));
}

// ---------- the transport stream ----------

/// A made-up H.264 access unit: SPS, PPS and an IDR slice, or a P slice; `n` bytes of slice data without start codes.
pub(crate) fn au(idr: bool, n: usize) -> Vec<u8> {
    let mut b = Vec::new();
    if idr {
        b.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x2a, 0x95, 0xa8]);
        b.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80]);
        b.extend_from_slice(&[0, 0, 0, 1, 0x65]);
    } else {
        b.extend_from_slice(&[0, 0, 0, 1, 0x41]);
    }
    b.extend((0..n).map(|i| 0x10 + (i % 200) as u8));
    b
}

fn video_info() -> VideoInfo {
    VideoInfo {
        codec: Codec::H264,
        profile: CBP,
        level: 42,
    }
}

fn analyse(ts_bytes: &[u8]) -> fake_sink::Ts {
    let mut t = fake_sink::Ts::default();
    let mut rtp = Rtp {
        ssrc: 7,
        seq: 65530,
    };
    for p in rtp.packets(ts_bytes, 0) {
        t.rtp(&p);
    }
    t.finish();
    t
}

#[test]
fn the_stream_is_laid_out_as_aosp_and_annex_d_say() {
    let mut mux = Mux::new(video_info(), true);
    let mut out = Vec::new();
    mux.tables(&mut out);
    mux.pcr(27_000_000, &mut out);
    // Sizes around the packet boundaries: a PES that ends exactly, one byte short (an empty adaptation field), one
    // over.
    let sizes = [
        20_000,
        184 - 14 - 6 - 5,
        184 - 14 - 6 - 6,
        184 - 14 - 6 - 4,
        1,
    ];
    for (i, n) in sizes.iter().enumerate() {
        mux.video(&au(i == 0, *n), 90_000 + i as u64 * 1500, &mut out);
    }
    let pcm = vec![0x12u8; ts::LPCM_BYTES];
    mux.lpcm(&pcm, 90_000, &mut out);
    mux.lpcm(&pcm, 90_900, &mut out);
    Mux::nulls(3, &mut out);
    mux.video(&au(false, 10), 99_000, &mut out); // closes the last PES for the analyser
    let t = analyse(&out);
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    let pmt = t.pmt.as_ref().unwrap();
    assert_eq!(t.pcr_pid, Some(ts::PCR_PID));
    assert_eq!(pmt.len(), 2);
    let (st, pid, desc) = &pmt[0];
    assert_eq!((*st, *pid), (ts::ST_H264, ts::VIDEO_PID));
    // The AVC video descriptor (CBP, level 4.2) and the mandatory AVC timing and HRD descriptor.
    assert_eq!(desc, &[0x28, 4, 66, 0xc0, 42, 0x3f, 0x2a, 2, 0x7e, 0x1f]);
    assert_eq!((pmt[1].0, pmt[1].1), (ts::ST_LPCM, ts::AUDIO_PID));
    assert_eq!(pmt[1].2[..2], [0x83, 2]);
    assert_eq!(t.psi_versions, [1, 1]);
    assert_eq!(t.nulls, 3);
    // One PES per access unit, each with its delimiter first and its PTS.
    assert_eq!(t.video.len(), sizes.len() + 1);
    for (i, v) in t.video.iter().take(sizes.len()).enumerate() {
        assert_eq!(v.stream_id, 0xe0);
        assert_eq!(v.pts, 90_000 + i as u64 * 1500);
        assert_eq!(v.nals()[0], 9, "the access unit delimiter");
        assert_eq!(v.payload.len(), 6 + au(i == 0, sizes[i]).len());
    }
    assert_eq!(t.video[0].nals(), [9, 7, 8, 5]);
    // LPCM: private_stream_1, a length that matches, WFD's header, 10 ms of sound, PTS 900 apart.
    assert_eq!(t.audio.len(), 2);
    for (i, a) in t.audio.iter().enumerate() {
        assert_eq!(
            (a.stream_id, a.declared_len, a.pts),
            (0xbd, 1934, 90_000 + 900 * i as u64)
        );
        assert_eq!(a.payload[..4], [0xa0, 0x06, 0x00, 0x11]);
        assert_eq!(a.payload.len(), 4 + ts::LPCM_BYTES);
    }
}

/// An ADTS frame of AAC-LC, 48 kHz stereo (the 7-byte header, no CRC), around `payload`.
fn adts(payload: &[u8]) -> Vec<u8> {
    let len = 7 + payload.len();
    let mut b = vec![
        0xff,
        0xf1,                         // sync, MPEG-4, no CRC
        (1 << 6) | (3 << 2),          // AAC LC, 48 kHz
        (2 << 6) | (len >> 11) as u8, // stereo
        (len >> 3) as u8,
        ((len & 7) << 5) as u8 | 0x1f, // buffer fullness 0x7ff: VBR
        0xfc,
    ];
    b.extend_from_slice(payload);
    b
}

#[test]
fn aac_frames_go_as_adts_on_the_audio_pid() {
    let mut mux = Mux::new(video_info(), false).with_aac();
    let mut out = Vec::new();
    mux.tables(&mut out);
    mux.pcr(27_000_000, &mut out);
    mux.video(&au(true, 100), 90_000, &mut out);
    // A silent stereo frame, then one that spans packets.
    let silent = adts(&[0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c]);
    let big = adts(&vec![0x55; 400]);
    mux.aac(&silent, 90_000, &mut out);
    mux.aac(&big, 91_920, &mut out); // 1024 samples later
    mux.video(&au(false, 10), 91_500, &mut out);
    mux.aac(&silent, 93_840, &mut out); // closes the last one for the analyser
    let t = analyse(&out);
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    let pmt = t.pmt.as_ref().unwrap();
    assert_eq!((pmt[1].0, pmt[1].1), (ts::ST_AAC_ADTS, ts::AUDIO_PID));
    assert_eq!(pmt.len(), 2, "AAC instead of LPCM, not besides");
    assert_eq!(t.audio.len(), 3);
    for (a, frame) in t.audio.iter().zip([&silent, &big]) {
        assert_eq!(a.stream_id, 0xc0);
        assert_eq!(a.declared_len, 8 + frame.len());
        assert_eq!(
            &a.payload, frame,
            "one ADTS frame per PES, its sync word first"
        );
    }
    assert_eq!(t.audio[1].pts - t.audio[0].pts, 1920);
}

#[test]
fn the_aac_hook_sends_frames_only_when_the_session_chose_aac() {
    let (s, rx) = sender(Knobs {
        audio: false,
        aac: true,
        ..knobs()
    });
    s.video(&au(true, 100), true, 1_000_000);
    for i in 0..5u64 {
        s.aac(
            &adts(&[0x21, 0x10, 0x04, 0x60, 0x8c, 0x1c]),
            1_000_000 + i * 21_333,
        );
    }
    s.video(&au(false, 10), false, 1_016_667);
    let t = fake_sink::capture(&rx, |_| false);
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    assert_eq!(t.audio.len(), 5);
    assert!(t.audio.iter().all(|a| a.payload[..2] == [0xff, 0xf1]));
    // A session that chose LPCM takes no AAC.
    let (lpcm_only, rx2) = sender(knobs());
    lpcm_only.aac(&adts(&[0]), 1_000_000);
    assert_eq!(
        lpcm_only
            .counters
            .audio_pes
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    drop(rx2);
}

#[test]
fn a_paused_stream_sends_nothing_and_comes_back_from_a_keyframe() {
    let (s, rx) = sender(knobs());
    s.video(&au(true, 100), true, 1_000_000);
    s.pause();
    for i in 1..10u64 {
        s.video(&au(false, 100), false, 1_000_000 + i * 16_667);
        s.audio(&[0u8; 960], 1_000_000 + i * 16_667);
    }
    s.resume();
    // Pictures before the keyframe asked for are held back: the sink has nothing to predict them from.
    s.video(&au(false, 100), false, 1_200_000);
    s.video(&au(true, 100), true, 1_216_667);
    s.video(&au(false, 100), false, 1_233_333);
    s.video(&au(false, 10), false, 1_250_000);
    let t = fake_sink::capture(&rx, |_| false);
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    let nals: Vec<Vec<u8>> = t.video.iter().map(|v| v.nals()).collect();
    assert_eq!(nals[..3], [vec![9, 7, 8, 5], vec![9, 7, 8, 5], vec![9, 1]]);
    assert!(t.audio.is_empty());
}

#[test]
fn an_h265_stream_has_its_stream_type_and_delimiter() {
    let mut mux = Mux::new(
        VideoInfo {
            codec: Codec::H265,
            profile: CBP,
            level: 51,
        },
        false,
    );
    let mut out = Vec::new();
    mux.tables(&mut out);
    mux.video(&[0, 0, 0, 1, 0x40, 0x01, 0x0c], 0, &mut out);
    mux.video(&[0, 0, 0, 1, 0x02, 0x01, 0xd0], 1500, &mut out);
    let t = analyse(&out);
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    assert_eq!(t.pmt.unwrap(), [(ts::ST_H265, ts::VIDEO_PID, vec![])]);
    assert_eq!(t.video[0].payload[..7], [0, 0, 0, 1, 0x46, 0x01, 0x50]);
}

/// A loopback "sink" for the sender and the sender, fed like mirror.rs feeds it.
fn sender(knobs: Knobs) -> (Arc<Sender>, std::net::UdpSocket) {
    let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    rx.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let sock = Sender::socket("127.0.0.1".parse().unwrap()).unwrap();
    let s = Sender::open(sock, rx.local_addr().unwrap(), knobs).unwrap();
    (Arc::new(s), rx)
}

/// A sender on a clock the test moves (`play` moves it), and the sink's socket.
fn sender_on_test_clock(
    knobs: Knobs,
) -> (
    Arc<Sender>,
    Arc<std::sync::atomic::AtomicU64>,
    std::net::UdpSocket,
) {
    let (s, rx) = sender(knobs);
    let (s, clock) = Arc::into_inner(s).unwrap().with_test_clock();
    (Arc::new(s), clock, rx)
}

fn knobs() -> Knobs {
    Knobs {
        video: video_info(),
        audio: true,
        aac: false,
        lead_us: 100_000,
        floor_kbps: 4_000,
    }
}

/// Plays `secs` of a session into `s`: 60 pictures a second (the first an IDR) and PCM in 5 ms frames, as the
/// capture hands them out, with the capture's clock starting at `t0_us`. The sender's clock (`clock`) moves on with
/// them a millisecond a step from where it is, each step's media reaching it up to 8 ms late (a fixed pattern, as a
/// capture thread's come), whatever the test machine does meanwhile; each step waits a millisecond of real time too,
/// so that the sink reads the stream as it comes.
///
/// Never more than 64 KB ahead of what `taken` says the sink took in: a sink thread the machine holds up would
/// otherwise lose packets from its socket's buffer.
pub(crate) fn play(
    s: &Sender,
    clock: &std::sync::atomic::AtomicU64,
    secs: f64,
    t0_us: u64,
    taken: &dyn Fn() -> u64,
) {
    use std::sync::atomic::Ordering::Relaxed;
    let base = clock.load(Relaxed);
    let (mut frame, mut pcm_at) = (0u64, 0u64);
    let five_ms = vec![0x34u8; 48 * 5 * 4];
    let end = (secs * 1e6) as u64;
    let (mut now, mut step) = (0u64, 0u64);
    while now < end {
        let until = std::time::Instant::now() + Duration::from_secs(60);
        while s.counters.bytes.load(Relaxed) > taken() + 16 * 1024 {
            assert!(
                std::time::Instant::now() < until,
                "the sink took nothing in for a minute"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let late = (step * 7_919 % 9) * 1_000;
        clock.fetch_max(base + now + late, Relaxed);
        while pcm_at <= now {
            s.audio(&five_ms, t0_us + pcm_at);
            pcm_at += 5_000;
        }
        if frame * 16_667 <= now {
            s.video(
                &au(frame == 0, if frame % 20 == 0 { 30_000 } else { 400 }),
                frame == 0,
                t0_us + frame * 16_667,
            );
            frame += 1;
        }
        std::thread::sleep(Duration::from_millis(1));
        now += 1_000;
        step += 1;
    }
}

/// The sink's side of `play`: the stream taken apart until `done` and its socket quiet, what it took in counted in
/// `got` as it comes (however long a loaded machine holds this thread up, it never stops early).
fn capture_paced(
    sock: &std::net::UdpSocket,
    got: &std::sync::atomic::AtomicU64,
    done: &std::sync::atomic::AtomicBool,
) -> fake_sink::Ts {
    use std::sync::atomic::Ordering::SeqCst;
    let mut t = fake_sink::Ts::default();
    let mut b = [0u8; 2048];
    loop {
        match sock.recv(&mut b) {
            Ok(n) => {
                t.rtp(&b[..n]);
                got.store(t.bytes, SeqCst);
            }
            Err(_) if done.load(SeqCst) => break,
            Err(_) => {}
        }
    }
    t.finish();
    t
}

/// The rules are the stream's, on the sender's own clock, which the test moves (`play`): a test thread a loaded
/// machine holds up neither breaks them nor hides a break.
#[test]
fn a_second_of_a_session_keeps_every_timing_rule() {
    let (s, clock, rx) = sender_on_test_clock(knobs());
    let (got, done) = (AtomicU64::new(0), AtomicBool::new(false));
    let t = std::thread::scope(|sc| {
        let cap = sc.spawn(|| capture_paced(&rx, &got, &done));
        play(&s, &clock, 1.0, 5_000_000, &|| got.load(SeqCst));
        done.store(true, SeqCst);
        cap.join().unwrap()
    });
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    assert_eq!(t.ssrcs.len(), 1, "one SSRC for the whole stream");
    assert!(
        t.rtp_seqs.windows(2).all(|w| w[1] == w[0].wrapping_add(1)),
        "RTP sequence without gaps"
    );
    assert!(
        t.max_pcr_gap_ms() <= 40.0,
        "PCR every {} ms",
        t.max_pcr_gap_ms()
    );
    assert!(
        t.max_pat_gap_ms() <= 100.0,
        "PAT/PMT every {} ms",
        t.max_pat_gap_ms()
    );
    assert!(t.psi_versions.iter().all(|v| *v == 1));
    let frames = s.counters.frames.load(std::sync::atomic::Ordering::Relaxed) as usize;
    assert!(frames >= 55, "{frames} pictures in a second");
    // The last PES is still open in the capture: one PES per picture sent but that one.
    assert!(
        t.video.len() + 1 >= frames,
        "{} PES for {frames} pictures",
        t.video.len()
    );
    assert_eq!(t.video[0].nals(), [9, 7, 8, 5]);
    // Each picture's PTS is its capture time plus the lead, on the PCR's clock: never behind its PCR.
    for v in &t.video {
        let pcr90 = v.pcr.unwrap() / 300;
        assert!(
            v.pts > pcr90 && v.pts - pcr90 <= 9_000 + 900,
            "PTS {} for PCR {}",
            v.pts,
            pcr90
        );
    }
    // Sound: 10 ms PES, PTS exactly 900 apart.
    assert!(t.audio.len() >= 95, "{} sound PES", t.audio.len());
    assert!(t.audio.windows(2).all(|w| w[1].pts - w[0].pts == 900));
    assert!(t
        .audio
        .iter()
        .all(|a| a.payload.len() == 4 + ts::LPCM_BYTES && a.payload[4..6] == [0x34, 0x34]));
    // Small pictures are padded up to the floor rate.
    assert!(t.nulls > 0);
}

#[test]
fn a_capture_started_again_does_not_start_the_stream_over() {
    let (s, clock, rx) = sender_on_test_clock(knobs());
    let (got, done) = (AtomicU64::new(0), AtomicBool::new(false));
    let t = std::thread::scope(|sc| {
        let cap = sc.spawn(|| capture_paced(&rx, &got, &done));
        let taken = || got.load(SeqCst);
        play(&s, &clock, 0.3, 50_000_000, &taken);
        // The capture's running time starts at zero again (mirror.rs restarted the pipeline).
        play(&s, &clock, 0.3, 0, &taken);
        done.store(true, SeqCst);
        cap.join().unwrap()
    });
    assert!(t.errors.is_empty(), "{:?}", t.errors);
    assert_eq!(t.ssrcs.len(), 1);
    assert!(
        s.counters
            .resyncs
            .load(std::sync::atomic::Ordering::Relaxed)
            >= 1
    );
    // PTS keep going forward with the PCR: no jump back by 50 s.
    assert!(
        t.video.windows(2).all(|w| w[1].pts + 9_000 > w[0].pts),
        "a PTS went back"
    );
    assert!(t.max_pcr_gap_ms() <= 40.0);
}

// ---------- whole sessions with the fake sink ----------

pub(crate) fn profile(agent: &'static str, caps: &[(&'static str, &'static str)]) -> Profile {
    Profile {
        agent,
        caps: caps.to_vec(),
        refuses_unknown: false,
        samsung: false,
        refuses_keepalive: false,
        pin: None,
        ask_cert: false,
        denies: false,
    }
}

async fn opened(sink: &mut FakeSink, name: &str) -> super::Opened {
    let reach = Mice::new(sink.mice, "Linux Laptop").unwrap();
    let o = tokio::time::timeout(
        Duration::from_secs(15),
        open(Box::new(reach), &h264_only(), name),
    )
    .await
    .expect("the session did not open")
    .unwrap();
    // SOURCE_READY named us and the port the sink then connected to.
    assert_eq!(
        sink.next().await,
        Seen::SourceReady {
            name: "Linux Laptop".into(),
            port: o.conn.local_port()
        }
    );
    o
}

/// The session's events until one that `want` takes.
pub(crate) async fn event(
    rx: &mut broadcast::Receiver<Value>,
    want: impl Fn(&Value) -> bool,
) -> Value {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let v = rx.recv().await.expect("the session's events ended");
            if want(&v) {
                return v;
            }
        }
    })
    .await
    .expect("no such event")
}

#[tokio::test]
async fn a_samsung_over_mice_plays_asks_for_a_keyframe_and_is_torn_down() {
    let mut p = profile(SAMSUNG_AGENT, SAMSUNG);
    p.samsung = true;
    let mut sink = FakeSink::start(p).await;
    let o = opened(&mut sink, "Living room TV").await;
    let rtp = sink.rtp.try_clone().unwrap();
    // It was asked the long list once, and given exactly the golden choice.
    let asked = sink.until(|s| matches!(s, Seen::M3Asked(_))).await;
    assert!(matches!(&asked, Seen::M3Asked(a) if a.iter().any(|n| n == "wfd2_video_formats")));
    let Seen::M4(m4) = sink.until(|s| matches!(s, Seen::M4(_))).await else {
        unreachable!()
    };
    assert_eq!(
        m4.get("wfd_video_formats"),
        Some("00 00 01 10 00000100 00000000 00000000 00 0000 0000 00 none none")
    );
    assert_eq!(m4.get("wfd_audio_codecs"), Some(proto::LPCM_48K));
    assert_eq!(
        m4.get("microsoft_latency_management_capability"),
        Some("low")
    );
    sink.until(|s| *s == Seen::Playing).await;
    assert_eq!((o.neg.video.profile, o.neg.audio), (CBP, true));
    assert_eq!(o.profile(), Some("constrained_baseline"));

    let media = o.sender.clone();
    let (cmd_tx, cmd_rx) = mpsc::channel(8);
    let (ev_tx, mut ev) = broadcast::channel(64);
    let session = tokio::spawn(serve(o, cmd_rx, ev_tx));
    // mirror.rs' start is answered at once: the sink is ready.
    cmd_tx.send(Cmd::Send(json!({"t": "start"}))).await.unwrap();
    event(&mut ev, |v| v["t"] == "ready").await;
    // The TV spoke Samsung's extensions: low latency on, and the full screen instead of Multi View.
    let mut asked = Vec::new();
    while asked.len() < 2 {
        if let Seen::Set(p) = sink.until(|s| matches!(s, Seen::Set(_))).await {
            asked.extend(p.0);
        }
    }
    assert!(
        asked.contains(&("wfd_sec_low_latency_mode".into(), "on".into())),
        "{asked:?}"
    );
    assert!(
        asked.contains(&("wfd_sec_view_mode".into(), "full".into())),
        "{asked:?}"
    );

    // The picture flows; the TV asks for a keyframe (M13), which comes as mirror.rs' `keyframe`.
    let ts = fake_sink::capture_in_background(rtp);
    let feeding = tokio::task::spawn_blocking({
        let (media, ts) = (media.clone(), ts.clone());
        // The session's sender is on the wall clock: the clock moved here is no one's.
        move || {
            play(&media, &Default::default(), 0.4, 1_000_000, &|| {
                ts.lock().unwrap().bytes
            })
        }
    });
    sink.todo.send(Do::IdrRequest).unwrap();
    event(&mut ev, |v| v["t"] == "keyframe").await;
    feeding.await.unwrap();
    // The encoder's answer to it: an IDR with its parameter sets.
    media.video(&au(true, 5_000), true, 1_500_000);
    media.video(&au(false, 50), false, 1_516_667);
    let stats = event(&mut ev, |v| v["t"] == "stats").await;
    assert_eq!(
        (stats["way"].as_str(), stats["idr_requests"].as_u64()),
        (Some("miracast"), Some(1))
    );
    assert_eq!(stats["latency_mode"], "wfd_sec_low_latency_mode on");
    assert_eq!(stats["mode"], "1920x1080p60");
    assert_eq!(
        (
            stats["hdcp_offered"].as_bool(),
            stats["uibc_offered"][1].as_str()
        ),
        (Some(true), Some("HIDC"))
    );
    tokio::time::sleep(Duration::from_millis(200)).await;
    {
        let t = ts.lock().unwrap();
        assert!(t.errors.is_empty(), "{:?}", t.errors);
        let idrs = t.video.iter().filter(|v| v.nals() == [9, 7, 8, 5]).count();
        assert_eq!(idrs, 2, "the first picture and the one asked for");
        assert!(t.audio.len() > 20);
    }

    // StopMirror: the TEARDOWN trigger, the sink's TEARDOWN, then STOP_PROJECTION on 7250.
    cmd_tx.send(Cmd::Send(json!({"t": "stop"}))).await.unwrap();
    sink.until(|s| *s == Seen::TeardownTrigger).await;
    sink.until(|s| *s == Seen::StopProjection).await;
    assert_eq!(session.await.unwrap(), "stopped");
}

#[tokio::test]
async fn a_sink_that_tears_down_ends_the_show() {
    let mut sink = FakeSink::start(profile("MSMiracastSink/10.0", MICROSOFT)).await;
    let o = opened(&mut sink, "Office PC").await;
    sink.until(|s| *s == Seen::Playing).await;
    assert_eq!(o.neg.video.mode.to_string(), "640x480p60");
    let (_cmd_tx, cmd_rx) = mpsc::channel(8);
    let (ev_tx, mut ev) = broadcast::channel(64);
    let session = tokio::spawn(serve(o, cmd_rx, ev_tx));
    sink.todo.send(Do::Teardown).unwrap();
    let stop = event(&mut ev, |v| v["t"] == "stop").await;
    assert_eq!(stop["by"], "receiver");
    assert_eq!(session.await.unwrap(), "the sink ended the session");
    sink.until(|s| *s == Seen::StopProjection).await;
}

#[tokio::test]
async fn a_stop_projection_from_the_sink_ends_the_show() {
    let mut sink = FakeSink::start(profile("", MICROSOFT)).await;
    let o = opened(&mut sink, "Office PC").await;
    sink.until(|s| *s == Seen::Playing).await;
    let (_cmd_tx, cmd_rx) = mpsc::channel(8);
    let (ev_tx, mut ev) = broadcast::channel(64);
    let session = tokio::spawn(serve(o, cmd_rx, ev_tx));
    sink.todo.send(Do::StopProjection).unwrap();
    event(&mut ev, |v| v["t"] == "stop").await;
    assert_eq!(session.await.unwrap(), "the sink stopped the projection");
}

#[tokio::test]
async fn an_r1_sink_that_refuses_r2_names_is_asked_again() {
    let mut p = profile("", ROKU);
    p.refuses_unknown = true;
    let mut sink = FakeSink::start(p).await;
    let o = opened(&mut sink, "Hotel TV").await;
    let Seen::M3Asked(first) = sink.next().await else {
        panic!()
    };
    let Seen::M3Asked(second) = sink.next().await else {
        panic!()
    };
    assert!(first.len() > second.len());
    assert_eq!(second, super::rtsp::M3_R1);
    sink.until(|s| *s == Seen::Playing).await;
    assert_eq!(
        (o.neg.video.mode.to_string(), o.neg.video.profile),
        ("1920x1080p60".into(), CBP)
    );
}

#[tokio::test]
async fn keepalives_carry_the_session_and_its_timeout_and_stop_when_refused() {
    let mut sink = FakeSink::start(profile(SAMSUNG_AGENT, SAMSUNG)).await;
    let mut o = opened(&mut sink, "Living room TV").await;
    sink.until(|s| *s == Seen::Playing).await;
    o.keepalive = Duration::from_millis(200);
    let session_id = o.conn.session.clone();
    let (cmd_tx, cmd_rx) = mpsc::channel(8);
    let (ev_tx, _ev) = broadcast::channel(64);
    let session = tokio::spawn(serve(o, cmd_rx, ev_tx));
    for _ in 0..2 {
        let Seen::KeepAlive { session } = sink.until(|s| matches!(s, Seen::KeepAlive { .. })).await
        else {
            unreachable!()
        };
        assert_eq!(session, format!("{session_id};timeout=30"));
    }
    drop(cmd_tx); // the mirroring session ended
    sink.until(|s| *s == Seen::TeardownTrigger).await;
    assert_eq!(session.await.unwrap(), "stopped");

    // An LG refuses M16: the session goes on without it.
    let mut lg = profile("LGE/webOS", LG_C2);
    lg.refuses_keepalive = true;
    let mut sink = FakeSink::start(lg).await;
    let mut o = opened(&mut sink, "Bedroom TV").await;
    sink.until(|s| *s == Seen::Playing).await;
    assert!(o.neg.video.r2);
    o.keepalive = Duration::from_millis(150);
    let (cmd_tx, cmd_rx) = mpsc::channel(8);
    let (ev_tx, _ev) = broadcast::channel(64);
    let session = tokio::spawn(serve(o, cmd_rx, ev_tx));
    sink.until(|s| matches!(s, Seen::KeepAlive { .. })).await;
    let more = tokio::time::timeout(
        Duration::from_millis(700),
        sink.until(|s| matches!(s, Seen::KeepAlive { .. })),
    )
    .await;
    assert!(more.is_err(), "a keep-alive after the sink refused one");
    cmd_tx.send(Cmd::Bye).await.unwrap();
    assert_eq!(session.await.unwrap(), "stopped");
}

#[tokio::test]
async fn a_sink_that_never_connects_is_told_in_words() {
    // A MICE port that takes SOURCE_READY and nothing else.
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at: SocketAddr = l.local_addr().unwrap();
    let (took, taken) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (_s, _) = l.accept().await.unwrap();
        let _ = took.send(());
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    let reach = Mice::new(at, "Linux Laptop").unwrap();
    let r =
        tokio::spawn(async move { open(Box::new(reach), &h264_only(), "Living room TV").await });
    // The clock stops once the sink has the connection: a stopped clock would also run out the connect's own 5 s
    // while the socket works (Windows and macOS connect more slowly than Linux on loopback).
    taken.await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    tokio::time::pause();
    tokio::time::advance(super::CONNECT_WAIT + Duration::from_secs(1)).await;
    let e = r.await.unwrap().err().unwrap();
    assert!(e.contains("did not connect"), "{e}");
}

#[tokio::test]
async fn the_sink_pauses_and_plays_again_from_a_keyframe() {
    let mut sink = FakeSink::start(profile("", MICROSOFT)).await;
    let o = opened(&mut sink, "Office PC").await;
    sink.until(|s| *s == Seen::Playing).await;
    let media = o.sender.clone();
    let (_cmd_tx, cmd_rx) = mpsc::channel(8);
    let (ev_tx, mut ev) = broadcast::channel(64);
    let _session = tokio::spawn(serve(o, cmd_rx, ev_tx));
    sink.todo.send(Do::Pause).unwrap();
    let paused = event(&mut ev, |v| v["t"] == "stats" && v["paused"] == true).await;
    assert_eq!(paused["paused"], true);
    sink.todo.send(Do::Play).unwrap();
    // PLAY asks the encoder for a keyframe, as M13 would.
    event(&mut ev, |v| v["t"] == "keyframe").await;
    assert!(!media.paused());
}

// ---------- MS-MICE's secure way: DTLS and the PIN ----------

pub(crate) fn with_pin(ask_cert: bool) -> Profile {
    let mut p = profile("", MICROSOFT);
    p.pin = Some("12345678");
    p.ask_cert = ask_cert;
    p
}

#[tokio::test]
async fn a_sink_that_asks_for_a_pin_refuses_the_plain_way() {
    let mut sink = FakeSink::start(with_pin(false)).await;
    let reach = Mice::new(sink.mice, "Linux Laptop").unwrap();
    let e = tokio::time::timeout(
        Duration::from_secs(10),
        open(Box::new(reach), &h264_only(), "Office PC"),
    )
    .await
    .expect("open did not end")
    .err()
    .unwrap();
    assert!(e.contains(super::mice::REFUSED), "{e}");
    assert_eq!(sink.next().await, Seen::RefusedPlain);
}

#[tokio::test]
async fn the_pin_opens_a_sealed_session() {
    for ask_cert in [false, true] {
        let mut sink = FakeSink::start(with_pin(ask_cert)).await;
        let mut m = Mice::new(sink.mice, "Linux Laptop").unwrap();
        m.secure().await.unwrap();
        assert!(m.secured());
        assert_eq!(sink.next().await, Seen::SecureHandshake);
        m.pin("12345678").await.unwrap();
        assert_eq!(sink.next().await, Seen::PinChecked { ok: true });
        // SOURCE_READY and the rest sealed (the fake opens them with its own DTLS keys), then RTSP as ever.
        let o = tokio::time::timeout(
            Duration::from_secs(15),
            open(Box::new(m), &h264_only(), "Office PC"),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(sink.next().await, Seen::SourceReady { .. }));
        sink.until(|s| *s == Seen::Playing).await;
        let (cmd_tx, cmd_rx) = mpsc::channel(8);
        let (ev_tx, _ev) = broadcast::channel(64);
        let session = tokio::spawn(serve(o, cmd_rx, ev_tx));
        cmd_tx.send(Cmd::Bye).await.unwrap();
        sink.until(|s| *s == Seen::StopProjection).await;
        assert_eq!(session.await.unwrap(), "stopped");
    }
}

#[tokio::test]
async fn a_wrong_pin_is_refused_and_says_so() {
    let mut sink = FakeSink::start(with_pin(false)).await;
    let mut m = Mice::new(sink.mice, "Linux Laptop").unwrap();
    m.secure().await.unwrap();
    let e = m.pin("87654321").await.unwrap_err();
    assert!(e.contains("wrong PIN"), "{e}");
    assert!(!m.secured(), "the connection is given up");
    sink.until(|s| *s == Seen::PinChecked { ok: false }).await;
}

#[tokio::test]
async fn a_sink_whose_dtls_handshake_never_ends_is_given_up() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = l.local_addr().unwrap();
    let sink = tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut drain = [0u8; 4096];
        let _ = s.read(&mut drain).await;
        // Empty tokens: each a step of the handshake that neither fails nor ends it.
        let m = super::mice::security_handshake(&[], [0; 16]).to_bytes();
        for _ in 0..1000 {
            if s.write_all(&m).await.is_err() {
                break;
            }
        }
    });
    let mut m = Mice::new(at, "Linux Laptop").unwrap();
    let e = tokio::time::timeout(Duration::from_secs(10), m.secure())
        .await
        .expect("secure did not end")
        .unwrap_err();
    assert!(e.contains("did not end"), "{e}");
    sink.abort();
}
