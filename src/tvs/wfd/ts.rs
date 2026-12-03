//! MPEG-2 transport stream as a Wi-Fi Display sink wants it (WFD Technical Specification v2.1, Appendix D; H.222.0),
//! and its RTP packets (RFC 2250, payload type 33). No allocation per TS packet: everything is written into the
//! caller's buffer.
//!
//! The layout is AOSP's (frameworks/av/media/libstagefright/wifi-display, TSPacketizer, Apache-2.0), which every sink
//! is tested against: PMT on 0x0100, the PCR on a PID of its own (0x1000), video on 0x1011, audio on 0x1100, and the
//! PSI at version 1 (sinks built on AOSP's player keep a black screen on a version 0 they think they have already
//! seen). One PES per access unit, each with an access unit delimiter in front (H.222.0 2.14).

use super::proto::{Codec, CBP};

pub const TS: usize = 188;
const SYNC: u8 = 0x47;
pub const PAT_PID: u16 = 0x0000;
pub const PMT_PID: u16 = 0x0100;
pub const PCR_PID: u16 = 0x1000;
pub const VIDEO_PID: u16 = 0x1011;
pub const AUDIO_PID: u16 = 0x1100;
pub const NULL_PID: u16 = 0x1fff;
/// The PSI's version_number: 1, as AOSP sends it.
pub const PSI_VERSION: u8 = 1;
/// MPEG-TS stream types: H.264, H.265, and LPCM as WFD has it (0x83, not Blu-ray's 0x80).
pub const ST_H264: u8 = 0x1b;
pub const ST_H265: u8 = 0x24;
pub const ST_LPCM: u8 = 0x83;
/// AAC in ADTS frames (ISO/IEC 13818-7), for a sink without LPCM.
pub const ST_AAC_ADTS: u8 = 0x0f;

/// 10 ms of LPCM, the unit of one audio PES: 480 stereo frames of 16 bits.
pub const LPCM_SAMPLES: usize = 480;
pub const LPCM_BYTES: usize = LPCM_SAMPLES * 4;

const PUSI: u8 = 0x40;
const AFC_PAYLOAD: u8 = 0x10;
const AFC_ADAPT: u8 = 0x20;
const AFC_BOTH: u8 = 0x30;

/// The video stream's description for the PMT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoInfo {
    pub codec: Codec,
    /// The WFD profile bit (CBP or CHP) and the level number (42 is 4.2), for the AVC video descriptor.
    pub profile: u8,
    pub level: u8,
}

/// Continuity counters and the stream description; one per session, so the counters never start over.
pub struct Mux {
    video: VideoInfo,
    audio: bool,
    /// Sound as AAC (ADTS) instead of LPCM: `aac` carries it.
    aac: bool,
    cc_pat: u8,
    cc_pmt: u8,
    cc_video: u8,
    cc_audio: u8,
}

/// MPEG-2's CRC-32 (polynomial 0x04C11DB7, not reflected, no final XOR) of a PSI section.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= (b as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04c1_1db7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// A PTS in the 5 bytes of a PES header ('0010' prefix, marker bits).
pub fn pts_bytes(pts: u64) -> [u8; 5] {
    let p = pts & ((1 << 33) - 1);
    [
        0x21 | ((p >> 29) & 0x0e) as u8,
        (p >> 22) as u8,
        0x01 | ((p >> 14) & 0xfe) as u8,
        (p >> 7) as u8,
        0x01 | ((p << 1) & 0xfe) as u8,
    ]
}

/// A PCR (27 MHz) in the 6 bytes of an adaptation field: 33-bit base at 90 kHz, 6 reserved bits, 9-bit extension.
pub fn pcr_bytes(pcr27: u64) -> [u8; 6] {
    let base = (pcr27 / 300) & ((1 << 33) - 1);
    let ext = (pcr27 % 300) as u16;
    [
        (base >> 25) as u8,
        (base >> 17) as u8,
        (base >> 9) as u8,
        (base >> 1) as u8,
        ((base & 1) << 7) as u8 | 0x7e | (ext >> 8) as u8,
        ext as u8,
    ]
}

fn packet(out: &mut Vec<u8>) -> &mut [u8] {
    let at = out.len();
    out.resize(at + TS, 0xff);
    &mut out[at..]
}

fn next(cc: &mut u8) -> u8 {
    let c = *cc;
    *cc = (c + 1) & 0x0f;
    c
}

/// An access unit delimiter, when the encoder put none in front: H.264 type 9 (any slice type) or H.265 type 35.
fn aud(codec: Codec, au: &[u8]) -> &'static [u8] {
    let first = au
        .iter()
        .position(|b| *b != 0)
        .filter(|i| *i >= 2 && au[*i] == 1)
        .and_then(|i| au.get(i + 1));
    match (codec, first) {
        (Codec::H264, Some(h)) if h & 0x1f == 9 => &[],
        (Codec::H265, Some(h)) if (h >> 1) & 0x3f == 35 => &[],
        (Codec::H264, _) => &[0, 0, 0, 1, 0x09, 0xf0],
        (Codec::H265, _) => &[0, 0, 0, 1, 0x46, 0x01, 0x50],
    }
}

impl Mux {
    pub fn new(video: VideoInfo, audio: bool) -> Mux {
        Mux {
            video,
            audio,
            aac: false,
            cc_pat: 0,
            cc_pmt: 0,
            cc_video: 0,
            cc_audio: 0,
        }
    }

    /// The sound as AAC-LC in ADTS frames rather than LPCM, on the same PID.
    pub fn with_aac(mut self) -> Mux {
        self.audio = false;
        self.aac = true;
        self
    }

    /// One PSI section in its own packet.
    fn section(cc: &mut u8, pid: u16, section: &[u8], out: &mut Vec<u8>) {
        let p = packet(out);
        p[0] = SYNC;
        p[1] = PUSI | (pid >> 8) as u8;
        p[2] = pid as u8;
        p[3] = AFC_PAYLOAD | next(cc);
        p[4] = 0; // pointer_field
        p[5..5 + section.len()].copy_from_slice(section);
    }

    /// `table_id`, the syntax bits and length, `id`, the version, then `body`, then the CRC.
    fn psi(table_id: u8, id: u16, body: &[u8]) -> Vec<u8> {
        let len = 5 + body.len() + 4;
        let mut s = vec![
            table_id,
            0xb0 | (len >> 8) as u8,
            len as u8,
            (id >> 8) as u8,
            id as u8,
            0xc1 | (PSI_VERSION << 1), // reserved, version_number, current_next_indicator
            0,                         // section_number
            0,                         // last_section_number
        ];
        s.extend_from_slice(body);
        let crc = crc32(&s);
        s.extend_from_slice(&crc.to_be_bytes());
        s
    }

    /// PAT and PMT, the first thing a sink looks for and then at least every 100 ms (D.4.2).
    pub fn tables(&mut self, out: &mut Vec<u8>) {
        let pat = Self::psi(
            0x00,
            1, // transport_stream_id
            &[0x00, 0x01, 0xe0 | (PMT_PID >> 8) as u8, PMT_PID as u8],
        );
        Self::section(&mut self.cc_pat, PAT_PID, &pat, out);

        let mut body = vec![0xe0 | (PCR_PID >> 8) as u8, PCR_PID as u8, 0xf0, 0x00];
        let mut es = |stream_type: u8, pid: u16, desc: &[u8]| {
            body.extend_from_slice(&[
                stream_type,
                0xe0 | (pid >> 8) as u8,
                pid as u8,
                0xf0 | (desc.len() >> 8) as u8,
                desc.len() as u8,
            ]);
            body.extend_from_slice(desc);
        };
        match self.video.codec {
            Codec::H264 => {
                // AVC video descriptor (profile, constraint flags, level) and the AVC timing and HRD descriptor that
                // D.4.3 makes mandatory: no HRD management, no picture timing, no fixed frame rate.
                let (profile_idc, constraints) = if self.video.profile == CBP {
                    (66, 0xc0) // Constrained Baseline: constraint_set0 and 1
                } else {
                    (100, 0x0c) // Constrained High: constraint_set4 and 5
                };
                es(
                    ST_H264,
                    VIDEO_PID,
                    &[
                        0x28,
                        4,
                        profile_idc,
                        constraints,
                        self.video.level,
                        0x3f,
                        0x2a,
                        2,
                        0x7e,
                        0x1f,
                    ],
                );
            }
            Codec::H265 => es(ST_H265, VIDEO_PID, &[]),
        }
        if self.audio {
            // The LPCM audio descriptor: 48 kHz, 16 bits, no emphasis; stereo.
            es(
                ST_LPCM,
                AUDIO_PID,
                &[0x83, 2, (2 << 5) | (3 << 1), (1 << 5) | 0x0f],
            );
        }
        if self.aac {
            es(ST_AAC_ADTS, AUDIO_PID, &[]);
        }
        let pmt = Self::psi(0x02, 1, &body); // program_number 1
        Self::section(&mut self.cc_pmt, PMT_PID, &pmt, out);
    }

    /// A PCR alone on its PID: an adaptation field that fills the packet. Without payload its continuity counter
    /// stays as it is (H.222.0 2.4.3.3).
    pub fn pcr(&mut self, pcr27: u64, out: &mut Vec<u8>) {
        let p = packet(out);
        p[0] = SYNC;
        p[1] = (PCR_PID >> 8) as u8;
        p[2] = PCR_PID as u8;
        p[3] = AFC_ADAPT;
        p[4] = (TS - 5) as u8;
        p[5] = 0x10; // PCR_flag
        p[6..12].copy_from_slice(&pcr_bytes(pcr27));
    }

    /// One access unit as one PES (D.4.1), PTS only (no B-frames, so no DTS).
    pub fn video(&mut self, au: &[u8], pts90: u64, out: &mut Vec<u8>) {
        let mut pes = Vec::with_capacity(14 + 7 + au.len());
        let stream_id = 0xe0;
        // PES_packet_length 0: unbounded, as video in a transport stream may be.
        pes.extend_from_slice(&[0, 0, 1, stream_id, 0, 0, 0x84, 0x80, 5]);
        pes.extend_from_slice(&pts_bytes(pts90));
        pes.extend_from_slice(aud(self.video.codec, au));
        pes.extend_from_slice(au);
        Self::packetize(&mut self.cc_video, VIDEO_PID, &pes, out);
    }

    /// 10 ms of 48 kHz stereo LPCM (`LPCM_BYTES`, 16-bit big-endian) as one PES on private_stream_1, with WFD's
    /// 4-byte LPCM header (Table 106: sub_stream_id 0xA0, 6 frame headers, 16 bit / 48 kHz / stereo).
    pub fn lpcm(&mut self, pcm_be: &[u8], pts90: u64, out: &mut Vec<u8>) {
        let len = 3 + 5 + 2 + 4 + pcm_be.len();
        let mut pes = Vec::with_capacity(6 + len);
        pes.extend_from_slice(&[0, 0, 1, 0xbd, (len >> 8) as u8, len as u8, 0x81, 0x80, 7]);
        pes.extend_from_slice(&pts_bytes(pts90));
        pes.extend_from_slice(&[0xff, 0xff]); // stuffing, as AOSP sends it
        pes.extend_from_slice(&[0xa0, 0x06, 0x00, (2 << 3) | 1]);
        pes.extend_from_slice(pcm_be);
        Self::packetize(&mut self.cc_audio, AUDIO_PID, &pes, out);
    }

    /// One ADTS frame (its 7-byte header and one AAC-LC frame) as one PES on audio stream 0xC0, aligned so a sink
    /// finds the ADTS sync word at the start.
    #[allow(dead_code)] // fed by Sender::aac, the AAC encoder's hook
    pub fn aac(&mut self, adts: &[u8], pts90: u64, out: &mut Vec<u8>) {
        let len = 3 + 5 + adts.len();
        let mut pes = Vec::with_capacity(6 + len);
        pes.extend_from_slice(&[0, 0, 1, 0xc0, (len >> 8) as u8, len as u8, 0x84, 0x80, 5]);
        pes.extend_from_slice(&pts_bytes(pts90));
        pes.extend_from_slice(adts);
        Self::packetize(&mut self.cc_audio, AUDIO_PID, &pes, out);
    }

    /// `n` null packets, to keep the stream's rate up on a still screen.
    pub fn nulls(n: usize, out: &mut Vec<u8>) {
        for _ in 0..n {
            let p = packet(out);
            p[0] = SYNC;
            p[1] = (NULL_PID >> 8) as u8;
            p[2] = NULL_PID as u8;
            p[3] = AFC_PAYLOAD;
        }
    }

    /// A PES over TS packets: the first with payload_unit_start, the last filled up with adaptation-field stuffing.
    fn packetize(cc: &mut u8, pid: u16, pes: &[u8], out: &mut Vec<u8>) {
        let mut rest = pes;
        let mut first = true;
        while !rest.is_empty() {
            let p = packet(out);
            p[0] = SYNC;
            p[1] = if first { PUSI } else { 0 } | (pid >> 8) as u8;
            p[2] = pid as u8;
            first = false;
            let room = TS - 4;
            let take = rest.len().min(room);
            let at = if take < room {
                // Stuffing: an adaptation field of the missing bytes (its length byte included).
                let af = room - take - 1;
                p[3] = AFC_BOTH | next(cc);
                p[4] = af as u8;
                if af > 0 {
                    p[5] = 0; // no flags; the rest is already 0xff
                }
                5 + af
            } else {
                p[3] = AFC_PAYLOAD | next(cc);
                4
            };
            p[at..at + take].copy_from_slice(&rest[..take]);
            rest = &rest[take..];
        }
    }
}

/// TS packets per RTP packet: 7 x 188 = 1316 bytes, under any Wi-Fi MTU.
pub const TS_PER_RTP: usize = 7;
/// RTP payload type of MPEG-2 TS (RFC 3551).
pub const PT_MP2T: u8 = 33;

/// The RTP header of one session: its SSRC and sequence live as long as the session, so that a restarted capture is no
/// new stream to the sink.
pub struct Rtp {
    pub ssrc: u32,
    pub seq: u16,
}

impl Rtp {
    /// The RTP packets of `ts` (whole TS packets), each up to 7 of them, stamped with `ts90`.
    pub fn packets<'a>(
        &'a mut self,
        ts: &'a [u8],
        ts90: u32,
    ) -> impl Iterator<Item = Vec<u8>> + 'a {
        ts.chunks(TS * TS_PER_RTP).map(move |chunk| {
            let mut p = Vec::with_capacity(12 + chunk.len());
            p.extend_from_slice(&[0x80, PT_MP2T]);
            p.extend_from_slice(&self.seq.to_be_bytes());
            p.extend_from_slice(&ts90.to_be_bytes());
            p.extend_from_slice(&self.ssrc.to_be_bytes());
            p.extend_from_slice(chunk);
            self.seq = self.seq.wrapping_add(1);
            p
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_crc_is_mpeg2s() {
        // CRC-32/MPEG-2's check value.
        assert_eq!(crc32(b"123456789"), 0x0376_e6e7);
        let pat = [
            0x00, 0xb0, 0x0d, 0x00, 0x01, 0xc1, 0x00, 0x00, 0x00, 0x01, 0xf0, 0x00,
        ];
        // A section followed by its own CRC checks to zero.
        let mut s = pat.to_vec();
        s.extend_from_slice(&crc32(&pat).to_be_bytes());
        assert_eq!(crc32(&s), 0);
    }

    #[test]
    fn pts_and_pcr_carry_their_bits() {
        assert_eq!(pts_bytes(0), [0x21, 0x00, 0x01, 0x00, 0x01]);
        let p = pts_bytes((1 << 33) - 1);
        assert_eq!(p, [0x2f, 0xff, 0xff, 0xff, 0xff]);
        let pcr = pcr_bytes(27_000_000 + 299);
        let base = (pcr[0] as u64) << 25
            | (pcr[1] as u64) << 17
            | (pcr[2] as u64) << 9
            | (pcr[3] as u64) << 1
            | (pcr[4] >> 7) as u64;
        let ext = ((pcr[4] & 1) as u64) << 8 | pcr[5] as u64;
        assert_eq!((base, ext), (90_000, 299));
    }

    #[test]
    fn an_access_unit_gets_a_delimiter_only_when_it_has_none() {
        assert_eq!(aud(Codec::H264, &[0, 0, 0, 1, 0x67]).len(), 6);
        assert!(aud(Codec::H264, &[0, 0, 0, 1, 0x09, 0xf0]).is_empty());
        assert!(aud(Codec::H265, &[0, 0, 1, 0x46, 0x01, 0x50]).is_empty());
        assert_eq!(aud(Codec::H265, &[0, 0, 1, 0x40, 0x01]).len(), 7);
    }
}
