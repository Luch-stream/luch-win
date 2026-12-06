//! What a Media Foundation encoder's ProcessOutput answer asks the caller to do (win/mf.rs calls it). Here, out of the
//! Windows code, so that its tests run on Linux and macOS too.
//!
//! An encoder may change its output format in the middle of a session (a driver does when it reconfigures itself):
//! ProcessOutput then returns MF_E_TRANSFORM_STREAM_CHANGE, or sets MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE in the
//! buffer's status, and gives no picture. That is not a failure: the caller reads the output types the encoder now
//! offers, sets one again, and asks again (a synchronous MFT at once, an asynchronous one at its next
//! METransformHaveOutput). Taken as an error, it ended the show ("ProcessOutput: Произошло изменение потока").

/// MF_E_TRANSFORM_STREAM_CHANGE.
pub const STREAM_CHANGE: i32 = 0xC00D6D61_u32 as i32;
/// MF_E_TRANSFORM_NEED_MORE_INPUT.
pub const NEED_MORE_INPUT: i32 = 0xC00D6D72_u32 as i32;
/// MFT_OUTPUT_DATA_BUFFER_FORMAT_CHANGE, in MFT_OUTPUT_DATA_BUFFER's dwStatus.
pub const FORMAT_CHANGE: u32 = 0x100;
/// MFT_OUTPUT_STREAM_PROVIDES_SAMPLES and MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, in MFT_OUTPUT_STREAM_INFO's dwFlags.
pub const PROVIDES_SAMPLES: u32 = 0x100 | 0x200;

/// What to do after one ProcessOutput.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// A picture came out.
    Sample,
    /// The output format changed: set an output type again, then ask again.
    Renegotiate,
    /// Nothing yet: the encoder wants more input first.
    NoneYet,
    /// A real failure.
    Failed,
}

/// ProcessOutput's HRESULT (0 or another success for S_OK) and the buffer's dwStatus.
pub fn output_step(hr: i32, buffer_status: u32) -> Output {
    if hr == STREAM_CHANGE || buffer_status & FORMAT_CHANGE != 0 {
        Output::Renegotiate
    } else if hr == NEED_MORE_INPUT {
        Output::NoneYet
    } else if hr < 0 {
        Output::Failed
    } else {
        Output::Sample
    }
}

/// Which of the output types the encoder offers after a format change to set: the first of the codec it was set up
/// with (an H.264 encoder does not start sending HEVC). None: none of them, the type it had is set again.
pub fn pick_type<T: PartialEq>(offered_subtypes: &[T], current: &T) -> Option<usize> {
    offered_subtypes.iter().position(|s| s == current)
}

/// The bytes of the output sample the caller makes for an encoder that does not make its own (Microsoft's software
/// H.264 encoder, unlike the hardware ones): its own figure, or a whole NV12 picture if it says 0. None: it makes its
/// own.
pub fn sample_bytes(flags: u32, cb_size: u32, size: (u32, u32)) -> Option<u32> {
    if flags & PROVIDES_SAMPLES != 0 {
        None
    } else if cb_size > 0 {
        Some(cb_size)
    } else {
        Some(size.0 * size.1 * 3 / 2)
    }
}

/// The encoders tried, in order, and whether each is software: the hardware ones, then for H.264 Microsoft's software
/// encoder (`software`, asked for only then), so that a PC with no hardware encoder still shows (LUCH-2D).
pub fn ladder<T>(
    hardware: Vec<T>,
    codec: crate::codec::Codec,
    software: impl FnOnce() -> Option<T>,
) -> Vec<(T, bool)> {
    let mut out: Vec<(T, bool)> = hardware.into_iter().map(|h| (h, false)).collect();
    if codec == crate::codec::Codec::Avc {
        out.extend(software().map(|s| (s, true)));
    }
    out
}

/// Format changes in a row, with no picture between, after which the encoder is taken as broken.
pub const MAX_CHANGES: u32 = 4;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_change_is_renegotiated_not_a_failure() {
        // LUCH-3F: 0xC00D6D61 ended the show.
        assert_eq!(output_step(STREAM_CHANGE, 0), Output::Renegotiate);
        assert_eq!(
            output_step(STREAM_CHANGE, FORMAT_CHANGE),
            Output::Renegotiate
        );
        // Said by the buffer's status alone.
        assert_eq!(output_step(0, FORMAT_CHANGE), Output::Renegotiate);
    }

    #[test]
    fn other_answers() {
        assert_eq!(output_step(0, 0), Output::Sample);
        assert_eq!(output_step(1, 0), Output::Sample); // S_FALSE is a success
        assert_eq!(output_step(NEED_MORE_INPUT, 0), Output::NoneYet);
        assert_eq!(output_step(0x80004005_u32 as i32, 0), Output::Failed); // E_FAIL
        assert_eq!(output_step(0x8007000E_u32 as i32, 0), Output::Failed); // E_OUTOFMEMORY
    }

    #[test]
    fn the_same_codec_is_set_again() {
        assert_eq!(pick_type(&["hevc", "h264", "h264"], &"h264"), Some(1));
        assert_eq!(pick_type(&["h264"], &"h264"), Some(0));
        assert_eq!(pick_type(&["hevc"], &"h264"), None);
        assert_eq!(pick_type::<&str>(&[], &"h264"), None);
    }

    #[test]
    fn with_no_hardware_encoder_h264_is_encoded_in_software() {
        use crate::codec::Codec;
        // LUCH-2D: "no hardware encoder (0xC00D5212)" on a PC with none.
        assert_eq!(
            ladder(vec![], Codec::Avc, || Some("ms")),
            vec![("ms", true)]
        );
        // Hardware first, the software one last.
        assert_eq!(
            ladder(vec!["nvidia", "intel"], Codec::Avc, || Some("ms")),
            vec![("nvidia", false), ("intel", false), ("ms", true)]
        );
        // Not registered (Windows N without its media pack): the hardware ones alone.
        assert_eq!(
            ladder(vec!["amd"], Codec::Avc, || None),
            vec![("amd", false)]
        );
        // HEVC and AV1 only in hardware: the software one is not even looked for.
        for c in [Codec::Hevc, Codec::Av1] {
            assert_eq!(
                ladder(vec![], c, || -> Option<&str> { panic!("looked for") }),
                vec![]
            );
        }
    }

    #[test]
    fn a_sample_is_made_only_for_an_encoder_that_makes_none() {
        assert_eq!(sample_bytes(0x100, 0, (1920, 1080)), None);
        assert_eq!(sample_bytes(0x200, 4096, (1920, 1080)), None);
        assert_eq!(sample_bytes(0, 4096, (1920, 1080)), Some(4096));
        assert_eq!(sample_bytes(0, 0, (1920, 1080)), Some(1920 * 1080 * 3 / 2));
    }
}
