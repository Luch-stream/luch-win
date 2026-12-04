//! libopus for the sound, both ways: the sender's encoder (win/sound.rs) and the receiver's decoder (win/play.rs),
//! 48 kHz float. Built for Windows, and for the tests anywhere: the playout's tests run real Opus through it.

use audiopus_sys as ffi;

pub const RATE: u32 = 48_000;

const APPLICATION_RESTRICTED_LOWDELAY: i32 = 2051;
const SET_BITRATE: i32 = 4002;
const SET_VBR: i32 = 4006;
const GET_LOOKAHEAD: i32 = 4027;

pub struct Encoder {
    e: *mut ffi::OpusEncoder,
    channels: usize,
    /// Samples per channel the decoder's output trails the input by: OpusHead's pre-skip (RFC 7845 4.2).
    pub lookahead: u16,
}

// SAFETY: used by one thread at a time (the sound thread owns it).
unsafe impl Send for Encoder {}

impl Encoder {
    /// Restricted low delay (CELT only, 2.5 ms of lookahead), constant bitrate.
    pub fn new(channels: u16, bps: u32) -> Result<Self, String> {
        let mut err = 0;
        // SAFETY: plain FFI; the encoder is destroyed in Drop.
        unsafe {
            let e = ffi::opus_encoder_create(
                RATE as i32,
                channels as i32,
                APPLICATION_RESTRICTED_LOWDELAY,
                &mut err,
            );
            if e.is_null() || err != 0 {
                return Err(format!("opus_encoder_create: {err}"));
            }
            ffi::opus_encoder_ctl(e, SET_BITRATE, bps as i32);
            ffi::opus_encoder_ctl(e, SET_VBR, 0i32);
            // Asked of the encoder as set up, not assumed: what it really delays by is what the receiver drops.
            let mut lookahead = 0i32;
            ffi::opus_encoder_ctl(e, GET_LOOKAHEAD, &mut lookahead as *mut i32);
            Ok(Encoder {
                e,
                channels: channels as usize,
                lookahead: lookahead.max(0) as u16,
            })
        }
    }

    /// One frame of interleaved samples into `out`; the packet's length.
    pub fn encode(&mut self, pcm: &[f32], out: &mut [u8]) -> Option<usize> {
        // SAFETY: `pcm` holds whole frames of `channels` samples, `out` its length in bytes.
        let n = unsafe {
            ffi::opus_encode_float(
                self.e,
                pcm.as_ptr(),
                (pcm.len() / self.channels) as i32,
                out.as_mut_ptr(),
                out.len() as i32,
            )
        };
        (n > 0).then_some(n as usize)
    }

    /// The OpusHead (RFC 7845) with this encoder's own pre-skip: the codec-config packet the receiver starts from.
    pub fn head(&self) -> [u8; 19] {
        let mut h = luch_proto::wire::opus_head();
        h[9] = self.channels as u8;
        h[10..12].copy_from_slice(&self.lookahead.to_le_bytes());
        h
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: made by opus_encoder_create, used no more.
        unsafe { ffi::opus_encoder_destroy(self.e) }
    }
}

/// The receiver's decoder, as the playout's codec: a packet that never came is concealed by the playout.
pub struct Decoder {
    d: *mut ffi::OpusDecoder,
    channels: usize,
    /// Samples per channel still to drop: the pre-skip, at the start of the stream only.
    skip: usize,
    /// The pre-skip, and whether a packet was decoded yet: OpusHead comes again with every video IDR (PROTOCOL.md
    /// 4), and its pre-skip means the stream's start, not a cut every few seconds.
    pre_skip: usize,
    started: bool,
    /// How many samples the last packet's output starts before its pts.
    lead: usize,
    pcm: Vec<f32>,
    /// The last packet decoded, given again for one that never came (`decode(None)`).
    last: Vec<u8>,
}

// SAFETY: used by one thread at a time (the playout's lock).
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(channels: u16) -> Result<Self, String> {
        let channels = channels.clamp(1, 2) as usize;
        let mut err = 0;
        // SAFETY: plain FFI; the decoder is destroyed in Drop.
        let d = unsafe { ffi::opus_decoder_create(RATE as i32, channels as i32, &mut err) };
        if d.is_null() || err != 0 {
            return Err(format!("opus_decoder_create: {err}"));
        }
        Ok(Decoder {
            d,
            channels,
            skip: 0,
            pre_skip: 0,
            started: false,
            lead: 0,
            pcm: vec![0.0; 5760 * 2],
            last: Vec::new(),
        })
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: made by opus_decoder_create, used no more.
        unsafe { ffi::opus_decoder_destroy(self.d) }
    }
}

impl crate::receiver::playout::Codec for Decoder {
    fn config(&mut self, head: &[u8]) {
        if head.len() >= 12 && &head[..8] == b"OpusHead" && !self.started {
            self.pre_skip = u16::from_le_bytes([head[10], head[11]]) as usize;
            self.skip = self.pre_skip;
        }
    }

    /// A packet that never came is concealed by the playout (from the sound before it); libopus's own concealment
    /// fell to near silence on two losses close together, and the packets after came back 10 dB down. Instead the
    /// decoder is given the last packet again, its output unused: its state (band energies predicted from frame to
    /// frame, the overlap, the pitch filter) stays in step with the encoder's, and the packets after decode cleanly.
    fn decode(&mut self, p: Option<&[u8]>, out: &mut Vec<f32>) {
        out.clear();
        let p = match p {
            Some(p) => {
                self.last.clear();
                self.last.extend_from_slice(p);
                p
            }
            None if self.last.is_empty() => return,
            None => {
                let max = (self.pcm.len() / self.channels) as i32;
                // SAFETY: `pcm` holds `max` samples per channel; the packet is read for its length only.
                unsafe {
                    ffi::opus_decode_float(
                        self.d,
                        self.last.as_ptr(),
                        self.last.len() as i32,
                        self.pcm.as_mut_ptr(),
                        max,
                        0,
                    )
                };
                return;
            }
        };
        let max = (self.pcm.len() / self.channels) as i32;
        // SAFETY: `pcm` holds `max` samples per channel; the packet is read for its length only.
        let n = unsafe {
            ffi::opus_decode_float(
                self.d,
                p.as_ptr(),
                p.len() as i32,
                self.pcm.as_mut_ptr(),
                max,
                0,
            )
        };
        let n = n.max(0) as usize;
        if n > 0 {
            self.started = true;
        }
        let skip = self.skip.min(n);
        self.skip -= skip;
        // The output trails the input by the pre-skip: what was dropped of it at the start is no longer ahead.
        self.lead = self.pre_skip - skip;
        crate::receiver::playout::stereo(
            &self.pcm[skip * self.channels..n * self.channels],
            self.channels,
            out,
        );
    }
    fn lead(&self) -> usize {
        self.lead
    }
    fn delay(&self) -> usize {
        self.pre_skip
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::playout::Codec;

    fn tone(from: usize, n: usize) -> Vec<f32> {
        (from..from + n)
            .flat_map(|i| {
                let v = 0.5
                    * (2.0 * std::f64::consts::PI * 997.0 * i as f64 / RATE as f64).sin() as f32;
                [v, v]
            })
            .collect()
    }

    /// The tone under a slow swell (13 Hz): a pure tone repeats every 48 samples, so its cross-correlation has a peak
    /// every period and a lag of a few periods (the 192 samples between two pre-skips) would not show.
    fn swelling(from: usize, n: usize) -> Vec<f32> {
        tone(from, n)
            .chunks(2)
            .enumerate()
            .flat_map(|(i, v)| {
                let t = (from + i) as f64 / RATE as f64;
                let g = (0.6 + 0.4 * (2.0 * std::f64::consts::PI * 13.0 * t).sin()) as f32;
                [v[0] * g, v[1] * g]
            })
            .collect()
    }

    /// The lag of `b` behind `a` (samples), by cross-correlation within ±400.
    fn lag(a: &[f32], b: &[f32]) -> i64 {
        (-400i64..=400)
            .max_by(|&x, &y| {
                let c = |d: i64| -> f64 {
                    (1000..a.len() - 1000)
                        .map(|i| a[i] as f64 * b[(i as i64 + d) as usize] as f64)
                        .sum()
                };
                c(x).total_cmp(&c(y))
            })
            .unwrap()
    }

    /// OpusHead's pre-skip is what the encoder really delays by, so the decoded sound lines up with what went in
    /// (its pts are right); and an OpusHead sent again mid-stream (with every video IDR) cuts nothing out.
    #[test]
    fn the_pre_skip_is_the_real_lookahead_and_taken_once() {
        let mut e = Encoder::new(2, 128_000).unwrap();
        let head = e.head();
        assert_eq!(u16::from_le_bytes([head[10], head[11]]), e.lookahead);
        assert_eq!(e.lookahead, 120, "restricted low delay: 2.5 ms");
        let mut d = Decoder::new(2).unwrap();
        d.config(&head);
        let (mut input, mut output, mut buf, mut pcm) =
            (Vec::new(), Vec::new(), [0u8; 1500], Vec::new());
        for k in 0..40 {
            if k == 20 {
                d.config(&head);
            }
            let x = swelling(k * 240, 240);
            let n = e.encode(&x, &mut buf).unwrap();
            d.decode(Some(&buf[..n]), &mut pcm);
            input.extend(x.iter().step_by(2));
            output.extend(pcm.iter().step_by(2));
        }
        assert_eq!(output.len(), 40 * 240 - 120, "the pre-skip dropped once");
        assert_eq!(lag(&input, &output), 0);
        assert_eq!(d.lead(), 120);
    }
}
