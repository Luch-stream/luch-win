//! What this PC's welcome says it can do (PROTOCOL.md 5; protocol/schema/welcome.json), from what Windows said: the
//! decoders found (win/decode.rs), the monitor's mode, the person's sound format. Plain values in, the welcome's type
//! out, so that it is checked against the schema here and on any machine the tests run on.

use luch_proto::msg::{Display, Hardware, Limits, Welcome};

use crate::codec::{Codec, HwDecoder};

/// How this PC's monitor runs: width, height, refresh (Hz).
pub type Mode = (u32, u32, u32);

/// The welcome's account of a PC whose graphics card decodes `hw`, whose processor decodes `sw`, whose monitor
/// runs at `mode`, raw PCM first in `hw.audio` when `prefer_pcm`.
pub fn of(hw: &[HwDecoder], sw: &[Codec], (w, h, hz): Mode, prefer_pcm: bool) -> Welcome {
    let (decoders, video) = crate::codec::receiver_caps(hw, sw);
    let current = format!("{w}x{h}@{hz}");
    let mut caps = Welcome {
        decoders: Some(decoders.into_iter().map(String::from).collect()),
        max: Some(format!("{}x{}", w.min(3840), h.min(2160))),
        hw: Some(Hardware {
            video: Some(video),
            audio: Some(crate::sound_format::receiver_list(prefer_pcm)),
            // Copies of earlier sound frames in each packet are read (PROTOCOL.md 4, redundancy; red.rs).
            audio_red: Some(true),
            display: Some(Display {
                kind: Some("desktop".into()),
                modes: Some(vec![current.clone()]),
                current: Some(current),
                rotation: Some(0),
                refresh: Some(hz),
                // The picture is drawn in SDR: no HDR format is shown, whatever the monitor could.
                hdr: Some(Vec::new()),
                game_mode: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }),
        limits: Some(Limits {
            audio_latency_ms: Some(30),
            limits: Some(Vec::new()),
        }),
        ..Default::default()
    };
    // The picture's window drives a sender that takes input (PROTOCOL.md 4i, view.rs).
    super::input::offer(&mut caps);
    caps
}
