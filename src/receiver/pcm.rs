//! Raw PCM sound in (PROTOCOL.md 4: `audio/pcm`, 16-bit little-endian, interleaved), as float samples for the
//! speakers. A frame that never came is concealed by the playout from the sound before it, as for Opus.

pub struct PcmIn {
    channels: usize,
    buf: Vec<f32>,
}

impl PcmIn {
    pub fn new(channels: u16) -> Self {
        PcmIn {
            channels: channels.clamp(1, 2) as usize,
            buf: Vec::new(),
        }
    }

    /// One frame as interleaved float samples, in `out`; a stray byte at the end is left out.
    pub fn frame(&mut self, p: &[u8], out: &mut Vec<f32>) {
        out.clear();
        out.extend(
            p.chunks_exact(2 * self.channels)
                .flat_map(|s| s.as_chunks::<2>().0)
                .map(|&b| i16::from_le_bytes(b) as f32 / 32768.0),
        );
    }
}

impl super::playout::Codec for PcmIn {
    fn decode(&mut self, p: Option<&[u8]>, out: &mut Vec<f32>) {
        let Some(p) = p else {
            // Nothing to keep in step: the playout conceals it.
            out.clear();
            return;
        };
        let mut buf = std::mem::take(&mut self.buf);
        self.frame(p, &mut buf);
        super::playout::stereo(&buf, self.channels, out);
        self.buf = buf;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::playout::Codec;

    fn frame_of(v: i16, samples: usize) -> Vec<u8> {
        (0..samples).flat_map(|_| v.to_le_bytes()).collect()
    }

    #[test]
    fn frames_are_read_as_s16le() {
        let mut p = PcmIn::new(2);
        let mut out = Vec::new();
        p.frame(&frame_of(0, 480), &mut out);
        assert_eq!(out.len(), 480, "960 bytes: 240 stereo samples");
        p.frame(&frame_of(16384, 480), &mut out);
        assert_eq!((out[0], out[479]), (0.5, 0.5), "as they are: no fades");
        p.frame(&[0x00, 0x80, 0xff, 0x7f, 0x01], &mut out);
        assert_eq!(out, [-1.0, 32767.0 / 32768.0], "a stray byte is left out");
    }

    #[test]
    fn mono_is_played_on_both_channels_and_a_lost_frame_left_to_the_playout() {
        let mut p = PcmIn::new(1);
        let mut out = vec![1.0];
        p.decode(None, &mut out);
        assert!(out.is_empty());
        p.decode(Some(&frame_of(16384, 240)), &mut out);
        assert_eq!((out.len(), out[0], out[479]), (480, 0.5, 0.5));
    }
}
