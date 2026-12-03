//! The session's setup on `urn:x-cast:com.google.cast.webrtc` (Open Screen's `offer_messages.h`,
//! `answer_messages.h`): the sender OFFERs every stream it could send, each with its own SSRC, AES key and IV mask,
//! codec, timebase and target playout delay; the receiver ANSWERs with the UDP port to send to, the streams it takes
//! (`sendIndexes`), their SSRCs on its side, and limits it wants kept (`constraints`).

use serde_json::{json, Value};

pub const NS_WEBRTC: &str = "urn:x-cast:com.google.cast.webrtc";
/// What Chrome sends whatever the codec, and what some Android TV receivers insist on (Open Screen's
/// `kVideoHackForAndroidTV`/`kAudioHackForAndroidTV`, crbug.com/631828).
pub const VIDEO_PAYLOAD_TYPE: u8 = 96;
pub const AUDIO_PAYLOAD_TYPE: u8 = 127;
pub const VIDEO_CLOCK: u32 = 90_000;
pub const AUDIO_CLOCK: u32 = 48_000;
/// Open Screen reads a targetDelay outside this as its default of 400 ms.
pub const MAX_DELAY_MS: u16 = 5000;

/// One stream we offer.
#[derive(Clone, Debug)]
pub struct Stream {
    pub index: u32,
    /// The codec as Luch names it ("video/avc", ...) or "audio/opus".
    pub mime: &'static str,
    pub ssrc: u32,
    pub key: [u8; 16],
    pub mask: [u8; 16],
}

impl Stream {
    pub fn video(&self) -> bool {
        self.mime.starts_with("video/")
    }

    pub fn payload_type(&self) -> u8 {
        if self.video() {
            VIDEO_PAYLOAD_TYPE
        } else {
            AUDIO_PAYLOAD_TYPE
        }
    }

    pub fn clock(&self) -> u32 {
        if self.video() {
            VIDEO_CLOCK
        } else {
            AUDIO_CLOCK
        }
    }
}

/// Cast's name of a codec.
pub fn codec_name(mime: &str) -> Option<&'static str> {
    Some(match mime {
        crate::tvs::mime::AVC => "h264",
        crate::tvs::mime::HEVC => "hevc",
        crate::tvs::mime::AV1 => "av1",
        "video/vp9" => "vp9",
        "audio/opus" => "opus",
        super::aac::MIME => "aac",
        _ => return None,
    })
}

/// What the picture is offered as.
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
}

/// The OFFER: `streams` (video ones described by `picture`), each to be played `delay_ms` after it is captured.
pub fn offer(seq: u64, streams: &[Stream], picture: &Picture, delay_ms: u16) -> Value {
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let supported: Vec<Value> = streams
        .iter()
        .map(|s| {
            let mut v = json!({
                "index": s.index, "rtpProfile": "cast", "rtpPayloadType": s.payload_type(), "ssrc": s.ssrc,
                "targetDelay": delay_ms.min(MAX_DELAY_MS), "aesKey": hex(&s.key), "aesIvMask": hex(&s.mask),
                "timeBase": format!("1/{}", s.clock()), "codecName": codec_name(s.mime).unwrap_or(""),
                "receiverRtcpEventLog": false, "rtpExtensions": ["adaptive_playout_delay"],
            });
            if s.video() {
                v["type"] = json!("video_source");
                v["maxFrameRate"] = json!(format!("{}000/1000", picture.fps));
                v["maxBitRate"] = json!(picture.kbps as u64 * 1000);
                v["resolutions"] = json!([{"width": picture.width, "height": picture.height}]);
            } else {
                v["type"] = json!("audio_source");
                v["bitRate"] = json!(if s.mime == super::aac::MIME {
                    super::aac::BPS
                } else {
                    luch_proto::session::AUDIO_BPS
                });
                v["sampleRate"] = json!(AUDIO_CLOCK);
                v["channels"] = json!(2);
            }
            v
        })
        .collect();
    json!({"type": "OFFER", "seqNum": seq,
           "offer": {"castMode": "mirroring", "receiverGetStatus": false, "supportedStreams": supported}})
}

/// What the receiver took.
#[derive(Debug, PartialEq)]
pub struct Answer {
    pub udp_port: u16,
    /// Our stream indexes it takes, with its own SSRC for each (0 when it gives none).
    pub taken: Vec<(u32, u32)>,
    /// The most it wants of the picture: bits per second, width and height; and of the delay.
    pub max_bps: Option<u64>,
    pub max_size: Option<(u32, u32)>,
    pub max_delay_ms: Option<u16>,
}

/// The ANSWER to OFFER `seq`: None for any other message, Err with the receiver's reason when it refused.
pub fn answer(v: &Value, seq: u64) -> Option<Result<Answer, String>> {
    if v["type"] != "ANSWER" || v["seqNum"].as_u64() != Some(seq) {
        return None;
    }
    if v["result"] != "ok" {
        let why = v["error"]["description"]
            .as_str()
            .or(v["error"].as_str())
            .unwrap_or("no reason given");
        return Some(Err(format!("the TV refused the stream: {why}")));
    }
    let a = &v["answer"];
    let Some(udp_port) = a["udpPort"].as_u64().filter(|p| (1..65536).contains(p)) else {
        return Some(Err(format!("an ANSWER without a UDP port: {a}")));
    };
    let ssrcs: Vec<u32> = a["ssrcs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_u64())
        .map(|s| s as u32)
        .collect();
    let taken = a["sendIndexes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .enumerate()
        .map(|(i, x)| (x as u32, ssrcs.get(i).copied().unwrap_or(0)))
        .collect();
    let video = &a["constraints"]["video"];
    let dims = &video["maxDimensions"];
    Some(Ok(Answer {
        udp_port: udp_port as u16,
        taken,
        max_bps: video["maxBitRate"].as_u64().filter(|b| *b > 0),
        max_size: dims["width"]
            .as_u64()
            .zip(dims["height"].as_u64())
            .map(|(w, h)| (w as u32, h as u32)),
        max_delay_ms: video["maxDelay"]
            .as_u64()
            .or(a["constraints"]["audio"]["maxDelay"].as_u64())
            .map(|d| d.min(MAX_DELAY_MS as u64) as u16),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streams() -> Vec<Stream> {
        vec![
            Stream {
                index: 0,
                mime: crate::tvs::mime::HEVC,
                ssrc: 11,
                key: [0xab; 16],
                mask: [1; 16],
            },
            Stream {
                index: 1,
                mime: crate::tvs::mime::AVC,
                ssrc: 12,
                key: [0xcd; 16],
                mask: [2; 16],
            },
            Stream {
                index: 2,
                mime: "audio/opus",
                ssrc: 13,
                key: [0; 16],
                mask: [3; 16],
            },
        ]
    }

    #[test]
    fn the_offer_names_every_stream_as_open_screen_parses_it() {
        let p = Picture {
            width: 1920,
            height: 1080,
            fps: 60,
            kbps: 8000,
        };
        let o = offer(4, &streams(), &p, 100);
        assert_eq!(o["type"], "OFFER");
        assert_eq!(o["offer"]["castMode"], "mirroring");
        let s = o["offer"]["supportedStreams"].as_array().unwrap();
        assert_eq!(s.len(), 3);
        assert_eq!(s[0]["codecName"], "hevc");
        assert_eq!(s[1]["codecName"], "h264");
        assert_eq!(s[1]["type"], "video_source");
        assert_eq!(s[1]["rtpPayloadType"], 96);
        assert_eq!(s[1]["timeBase"], "1/90000");
        assert_eq!(s[1]["targetDelay"], 100);
        assert_eq!(s[1]["maxBitRate"], 8_000_000);
        assert_eq!(s[1]["maxFrameRate"], "60000/1000");
        assert_eq!(s[1]["aesKey"], "cd".repeat(16));
        assert_eq!(s[1]["aesIvMask"], "02".repeat(16));
        assert_eq!(s[2]["type"], "audio_source");
        assert_eq!(s[2]["codecName"], "opus");
        assert_eq!(s[2]["rtpPayloadType"], 127);
        assert_eq!(s[2]["timeBase"], "1/48000");
        assert_eq!(s[2]["channels"], 2);
        assert_eq!(
            offer(1, &streams(), &p, 9000)["offer"]["supportedStreams"][0]["targetDelay"],
            5000
        );
    }

    #[test]
    fn an_answer_says_what_was_taken_and_the_limits() {
        let v = json!({"type": "ANSWER", "seqNum": 4, "result": "ok", "answer": {
            "udpPort": 47439, "sendIndexes": [1, 2], "ssrcs": [22, 23], "castMode": "mirroring",
            "constraints": {"video": {"maxBitRate": 5_000_000, "maxDimensions": {"width": 1280, "height": 720},
                                      "maxDelay": 3000},
                            "audio": {"maxBitRate": 128_000}}}});
        let a = answer(&v, 4).unwrap().unwrap();
        assert_eq!(a.udp_port, 47439);
        assert_eq!(a.taken, vec![(1, 22), (2, 23)]);
        assert_eq!(a.max_bps, Some(5_000_000));
        assert_eq!(a.max_size, Some((1280, 720)));
        assert_eq!(a.max_delay_ms, Some(3000));
        assert!(answer(&v, 5).is_none(), "the answer to another offer");
        let no = json!({"type": "ANSWER", "seqNum": 1, "result": "error",
                        "error": {"code": 2, "description": "no supported streams"}});
        assert_eq!(
            answer(&no, 1).unwrap().unwrap_err(),
            "the TV refused the stream: no supported streams"
        );
    }
}
