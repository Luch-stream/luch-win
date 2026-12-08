//! The sound's format on the wire (PROTOCOL.md 4, 5), as luchd and the Mac app pick it: Opus, or raw PCM for a
//! receiver without Opus (the iOS app) or for a person who wants no codec in the way (the TV's own decoder, a
//! wired LAN). PCM is 16-bit little-endian, interleaved, 48 kHz stereo, in 5 ms frames of 960 bytes, one a datagram,
//! with no codec-config packet; the header, pts and sealing are Opus's.

use serde_json::{json, Value};

pub const OPUS: &str = "audio/opus";
pub const PCM: &str = "audio/pcm";

/// The person's choice: the receiver's own order, or one format whenever the receiver plays it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Choice {
    #[default]
    Auto,
    Opus,
    Pcm,
}

impl Choice {
    pub const ALL: [Choice; 3] = [Choice::Auto, Choice::Opus, Choice::Pcm];

    pub fn parse(s: &str) -> Option<Choice> {
        match s {
            "auto" | "" => Some(Choice::Auto),
            "opus" => Some(Choice::Opus),
            "pcm" => Some(Choice::Pcm),
            _ => None,
        }
    }

    /// The word kept in settings and given on the command line.
    pub fn short(self) -> &'static str {
        match self {
            Choice::Auto => "auto",
            Choice::Opus => "opus",
            Choice::Pcm => "pcm",
        }
    }

    fn mime(self) -> Option<&'static str> {
        match self {
            Choice::Auto => None,
            Choice::Opus => Some(OPUS),
            Choice::Pcm => Some(PCM),
        }
    }
}

/// The formats a receiver plays, best first, of those sent from here: its welcome's `hw.audio`. A receiver older
/// than that list plays Opus, as every receiver then did.
pub fn plays(welcome: &Value) -> Vec<&'static str> {
    match welcome["hw"]["audio"].as_array() {
        Some(list) => list
            .iter()
            .filter_map(|c| match c.as_str()? {
                OPUS => Some(OPUS),
                PCM => Some(PCM),
                _ => None,
            })
            .collect(),
        None => vec![OPUS],
    }
}

/// The one format a session's sound goes in, for receivers that play `lists` (the first one's order decides): the
/// chosen one when every one of them plays it, else the first that every one plays, else the first one's best (the
/// others then go without sound). None when nobody plays anything sent from here.
pub fn agree(choice: Choice, lists: &[Vec<&'static str>]) -> Option<&'static str> {
    let all = |c: &&str| lists.iter().all(|l| l.contains(c));
    if let Some(c) = choice.mime().filter(|c| !lists.is_empty() && all(c)) {
        return Some(c);
    }
    let first = lists.first()?;
    first.iter().find(|c| all(c)).or(first.first()).copied()
}

/// The format for one receiver: `agree` over its welcome alone.
pub fn pick(choice: Choice, welcome: &Value) -> Option<&'static str> {
    agree(choice, &[plays(welcome)])
}

/// Whether the sound goes with copies of earlier frames (PROTOCOL.md 4, redundancy; red.rs): Opus to receivers that
/// all read them, agreed by a group as its format is. Raw PCM leaves no room for a copy.
pub fn redundant<'a>(codec: &str, welcomes: impl IntoIterator<Item = &'a Value>) -> bool {
    let mut any = false;
    codec == OPUS
        && welcomes.into_iter().all(|w| {
            any = true;
            crate::red::reads(w)
        })
        && any
}

/// The `audio` block of `start` in `codec` (PROTOCOL.md 4).
pub fn start_block(codec: &str) -> Value {
    json!({"codec": codec, "rate": 48_000, "channels": 2, "frame_ms": luch_proto::session::AUDIO_FRAME_MS,
           "sync": false})
}

/// Float samples (-1..1) as the wire's 16-bit little-endian PCM, clipped.
pub fn to_s16le(pcm: &[f32], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(pcm.len() * 2);
    for s in pcm {
        let v = (s.clamp(-1.0, 1.0) * 32767.0).round() as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
}

/// The receiver's `hw.audio`: what it plays, best first. Opus first (fewer bits on Wi-Fi), unless its person
/// prefers PCM (no decoding at all).
pub fn receiver_list(prefer_pcm: bool) -> Vec<String> {
    let list = if prefer_pcm { [PCM, OPUS] } else { [OPUS, PCM] };
    list.map(String::from).to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(list: &[&str]) -> Value {
        json!({"hw": {"audio": list}})
    }

    #[test]
    fn a_receiver_plays_what_its_welcome_lists() {
        assert_eq!(plays(&w(&[PCM])), [PCM]);
        assert_eq!(plays(&w(&[PCM, "audio/aac", OPUS])), [PCM, OPUS]);
        assert_eq!(
            plays(&json!({"hw": {}})),
            [OPUS],
            "older than the list: Opus"
        );
        assert!(plays(&w(&["audio/aac"])).is_empty());
    }

    #[test]
    fn auto_follows_the_receivers_order() {
        assert_eq!(pick(Choice::Auto, &w(&[OPUS, PCM])), Some(OPUS));
        assert_eq!(pick(Choice::Auto, &w(&[PCM, OPUS])), Some(PCM));
        assert_eq!(pick(Choice::Auto, &w(&[PCM])), Some(PCM), "the iOS app");
        assert_eq!(pick(Choice::Auto, &json!({})), Some(OPUS));
        assert_eq!(pick(Choice::Auto, &w(&["audio/aac"])), None);
    }

    #[test]
    fn a_chosen_format_wins_where_the_receiver_plays_it() {
        assert_eq!(pick(Choice::Pcm, &w(&[OPUS, PCM])), Some(PCM));
        assert_eq!(pick(Choice::Opus, &w(&[PCM, OPUS])), Some(OPUS));
        // Not played there: what it plays, rather than no sound.
        assert_eq!(
            pick(Choice::Pcm, &json!({})),
            Some(OPUS),
            "an older receiver"
        );
        assert_eq!(pick(Choice::Opus, &w(&[PCM])), Some(PCM));
    }

    #[test]
    fn a_group_agrees_on_one_format() {
        let (both, opus, pcm) = (vec![OPUS, PCM], vec![OPUS], vec![PCM]);
        let pcm_first = vec![PCM, OPUS];
        assert_eq!(
            agree(Choice::Auto, &[both.clone(), opus.clone()]),
            Some(OPUS)
        );
        assert_eq!(agree(Choice::Auto, &[both.clone(), pcm.clone()]), Some(PCM));
        assert_eq!(
            agree(Choice::Auto, &[pcm_first.clone(), both.clone()]),
            Some(PCM)
        );
        // Nothing in common: the first one's best; the other goes without sound.
        assert_eq!(
            agree(Choice::Auto, &[opus.clone(), pcm.clone()]),
            Some(OPUS)
        );
        assert_eq!(agree(Choice::Pcm, &[both.clone(), pcm_first]), Some(PCM));
        assert_eq!(
            agree(Choice::Pcm, &[both.clone(), opus.clone()]),
            Some(OPUS)
        );
        assert_eq!(agree(Choice::Opus, &[pcm, both]), Some(PCM));
        assert_eq!(agree(Choice::Pcm, &[]), None);
    }

    #[test]
    fn copies_go_with_opus_to_receivers_that_all_read_them() {
        let red = json!({"hw": {"audio": [OPUS, PCM], "audio_red": true}});
        let older = w(&[OPUS, PCM]);
        assert!(redundant(OPUS, [&red]));
        assert!(redundant(OPUS, [&red, &red]));
        assert!(!redundant(OPUS, [&red, &older]), "the group agrees");
        assert!(!redundant(PCM, [&red]), "no room in a PCM packet");
        assert!(!redundant(OPUS, []));
    }

    #[test]
    fn choices_read_and_write_as_words() {
        for c in Choice::ALL {
            assert_eq!(Choice::parse(c.short()), Some(c));
        }
        assert_eq!(Choice::parse("flac"), None);
    }

    #[test]
    fn pcm_frames_are_960_bytes_of_s16le() {
        assert_eq!(start_block(PCM)["codec"], PCM);
        assert_eq!(start_block(OPUS)["frame_ms"], 5);
        let frame: Vec<f32> = (0..480).map(|i| [0.5, -1.5][i % 2]).collect();
        let mut out = Vec::new();
        to_s16le(&frame, &mut out);
        assert_eq!(out.len(), 960, "5 ms, stereo, 16 bits");
        assert_eq!(
            &out[..4],
            &[0x00, 0x40, 0x01, 0x80],
            "16384 then -32767, clipped"
        );
    }

    #[test]
    fn the_receiver_lists_opus_first_unless_pcm_is_preferred() {
        assert_eq!(receiver_list(false), [OPUS, PCM]);
        assert_eq!(receiver_list(true), [PCM, OPUS]);
    }
}
