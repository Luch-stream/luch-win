//! Encoder settings for the lowest latency, one place for every vendor. The values are what Sunshine and ALVR ship
//! (docs/windows.md, "Encoders"), held to the Luch rules: no B-frames, one reference, an IDR only when asked for,
//! parameter sets in every IDR, a VBV of one frame so no frame waits behind a large one.

use luch_proto::session::kbps_for;

use crate::codec::Codec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Vendor {
    Nvidia,
    Amd,
    Intel,
    /// Anything else with a Media Foundation hardware encoder (Qualcomm on ARM laptops).
    Other,
}

impl Vendor {
    /// From DXGI_ADAPTER_DESC1::VendorId.
    pub fn from_pci(id: u32) -> Self {
        match id {
            0x10de => Vendor::Nvidia,
            0x1002 | 0x1022 => Vendor::Amd,
            0x8086 => Vendor::Intel,
            _ => Vendor::Other,
        }
    }

    /// How a Media Foundation hardware MFT names its GPU's vendor (MFT_ENUM_HARDWARE_VENDOR_ID_Attribute).
    pub fn mft_id(self) -> Option<&'static str> {
        match self {
            Vendor::Nvidia => Some("VEN_10DE"),
            Vendor::Amd => Some("VEN_1002"),
            Vendor::Intel => Some("VEN_8086"),
            Vendor::Other => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LowLatency {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    pub codec: Codec,
    /// H.264 Constrained Baseline: a Miracast sink that takes nothing else (tvs/show.rs). The encoder's own profile
    /// (High) otherwise.
    pub baseline: bool,
    /// The TV buffers seconds before it plays (DLNA, tvs/live_ts.rs): a keyframe may take the room of many frames.
    pub buffered: bool,
}

impl LowLatency {
    pub fn new(width: u32, height: u32, fps: u32, codec: Codec) -> Self {
        LowLatency {
            width,
            height,
            fps,
            kbps: kbps_for(width, height),
            codec,
            baseline: false,
            buffered: false,
        }
    }

    /// The rate-control buffer: one frame's worth of bits at the target rate (Sunshine nvenc_base.cpp:276-280, ALVR
    /// VideoEncoderNVENC.cpp:390-393 adds 10%). Larger lets a frame grow and the next ones queue behind it on the wire.
    /// Half a second for a TV that buffers seconds: its stream has a keyframe every second, and one held to a frame's
    /// share (33 KB at 8 Mbit/s and 30 fps) breaks the whole screen into blocks each time, a still one too.
    pub fn vbv_bits(&self) -> u32 {
        if self.buffered {
            return self.kbps * 500;
        }
        (self.kbps as u64 * 1000 / self.fps.max(1) as u64) as u32
    }

    /// The FFmpeg encoder and its options for a vendor, the way luch-kms drives h264_vaapi: a D3D11 frames context
    /// in, packets out. Codec-independent fields (no B-frames, infinite GOP, CBR, VBV) are set on AVCodecContext by
    /// the caller: max_b_frames 0, gop_size and keyint_min INT_MAX, AV_CODEC_FLAG_LOW_DELAY|CLOSED_GOP,
    /// rc_max_rate = bit_rate, rc_buffer_size = vbv_bits().
    pub fn ffmpeg(&self, vendor: Vendor) -> (&'static str, Vec<(&'static str, &'static str)>) {
        let codec = |h264, hevc, av1| match self.codec {
            Codec::Avc => h264,
            Codec::Hevc => hevc,
            Codec::Av1 => av1,
        };
        match vendor {
            // Sunshine drives NVENC through the SDK (src/nvenc); through FFmpeg these are the same knobs.
            Vendor::Nvidia => (
                codec("h264_nvenc", "hevc_nvenc", "av1_nvenc"),
                vec![
                    ("preset", "p1"),
                    ("tune", "ull"),
                    ("rc", "cbr"),
                    ("zerolatency", "1"),
                    ("delay", "0"),
                    ("forced-idr", "1"),
                    ("rc-lookahead", "0"),
                    ("multipass", "disabled"),
                ],
            ),
            // Sunshine src/video.cpp:1112-1223 and config.cpp:742-751.
            Vendor::Amd => (
                codec("h264_amf", "hevc_amf", "av1_amf"),
                vec![
                    ("usage", "ultralowlatency"),
                    ("rc", "cbr"),
                    ("quality", "speed"),
                    ("latency", "1"),
                    ("async_depth", "1"),
                    ("filler_data", "0"),
                    ("forced_idr", "1"),
                    ("frame_skipping", "0"),
                    ("preencode", "0"),
                    ("header_insertion_mode", "idr"),
                ],
            ),
            // Sunshine src/video.cpp:977-1107.
            Vendor::Intel => (
                codec("h264_qsv", "hevc_qsv", "av1_qsv"),
                vec![
                    ("preset", "veryfast"),
                    ("async_depth", "1"),
                    ("low_delay_brc", "1"),
                    ("low_power", "1"),
                    ("forced_idr", "1"),
                    ("look_ahead", "0"),
                ],
            ),
            // Sunshine src/video.cpp:1228-1288: Media Foundation has no IDR on request through FFmpeg, see
            // `win::mf` for the direct MFT with CODECAPI_AVEncVideoForceKeyFrame.
            Vendor::Other => (
                codec("h264_mf", "hevc_mf", "av1_mf"),
                vec![
                    ("hw_encoding", "1"),
                    ("rate_control", "cbr"),
                    ("scenario", "display_remoting"),
                ],
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_buffer_holds_one_frame() {
        let s = LowLatency::new(1920, 1080, 60, Codec::Avc);
        assert_eq!(s.kbps, 20_000);
        assert_eq!(s.vbv_bits(), 333_333);
        assert_eq!(
            LowLatency::new(3840, 2160, 60, Codec::Hevc).vbv_bits(),
            666_666
        );
        let slow = LowLatency {
            kbps: 8_000,
            buffered: true,
            ..s
        };
        assert_eq!(slow.vbv_bits(), 4_000_000);
    }

    #[test]
    fn vendors_from_pci_ids() {
        assert_eq!(Vendor::from_pci(0x10de), Vendor::Nvidia);
        assert_eq!(Vendor::from_pci(0x1002), Vendor::Amd);
        assert_eq!(Vendor::from_pci(0x8086), Vendor::Intel);
        assert_eq!(Vendor::from_pci(0x5143), Vendor::Other);
    }

    #[test]
    fn every_vendor_has_its_encoder_with_one_frame_in_flight() {
        for codec in [Codec::Avc, Codec::Hevc, Codec::Av1] {
            let s = LowLatency::new(1920, 1080, 60, codec);
            for v in [Vendor::Nvidia, Vendor::Amd, Vendor::Intel, Vendor::Other] {
                let (name, opts) = s.ffmpeg(v);
                let prefix = match codec {
                    Codec::Avc => "h264_",
                    Codec::Hevc => "hevc_",
                    Codec::Av1 => "av1_",
                };
                assert!(name.starts_with(prefix), "{name}");
                let get = |k| opts.iter().find(|(o, _)| *o == k).map(|(_, v)| *v);
                match v {
                    Vendor::Nvidia => {
                        assert_eq!(get("tune"), Some("ull"));
                        assert_eq!(get("delay"), Some("0"));
                    }
                    Vendor::Amd => assert_eq!(get("usage"), Some("ultralowlatency")),
                    Vendor::Intel => assert_eq!(get("low_delay_brc"), Some("1")),
                    Vendor::Other => assert_eq!(get("scenario"), Some("display_remoting")),
                }
                if v == Vendor::Amd || v == Vendor::Intel {
                    assert_eq!(get("async_depth"), Some("1"), "{name}");
                }
            }
        }
    }
}
