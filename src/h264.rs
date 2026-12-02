// Taken from luch-linux's luch-proto (h264.rs, commit 7651f66), which this crate's luch-proto dependency does not have
// yet: drop this copy for luch_proto::h264 once the dependency moves past it.
//! H.264 sequence parameter sets, rewritten so that a decoder shows each picture as soon as it is decoded.
//!
//! A Luch stream has no B-frames and one reference frame (PROTOCOL.md 5): output order is decoding order. An SPS says
//! so in its VUI (`bitstream_restriction`: `max_num_reorder_frames` 0), but not every encoder writes it (VideoToolbox
//! writes no VUI at all), and a decoder that is not told waits for its picture buffer to fill before it shows anything.
//! Even when told, GStreamer's H.264 decoders before 1.30 (vah264dec, v4l2slh264dec, nvh264dec...) keep a picture
//! back while their buffer is full, and with `max_dec_frame_buffering` equal to the reference frames it is full after
//! every picture: one frame late, always.
//!
//! `low_delay_sps` writes `max_num_reorder_frames` 0 and one picture more than the reference frames in
//! `max_dec_frame_buffering`, leaving everything else of the SPS as it was.

/// The SPS fields this module reads back, for the tests and for logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sps {
    pub profile_idc: u8,
    pub level_idc: u8,
    pub pic_order_cnt_type: u32,
    pub max_num_ref_frames: u32,
    pub width_mbs: u32,
    pub height_map_units: u32,
    pub vui: bool,
    /// `max_num_reorder_frames` and `max_dec_frame_buffering`, when the VUI has a bitstream restriction.
    pub restriction: Option<(u32, u32)>,
}

/// An SPS NAL unit (its header byte first, emulation prevention bytes in) rewritten for output without delay; None
/// when it needs nothing or is not one this module reads (another NAL type, a damaged SPS, or one that says its
/// pictures are reordered, which a Luch sender never does: it is left as it is).
pub fn low_delay_sps(nal: &[u8]) -> Option<Vec<u8>> {
    if nal.first()? & 0x1f != 7 {
        return None;
    }
    let rbsp = unescape(&nal[1..]);
    let (sps, at) = parse(&rbsp)?;
    let want = (sps.max_num_ref_frames + 1).min(16);
    match sps.restriction {
        Some((reorder, _)) if reorder > 0 => return None,
        Some((0, buffering)) if buffering >= want => return None,
        _ => {}
    }
    let mut w = BitWriter::default();
    w.copy(&rbsp, at.vui_flag);
    w.put(1, 1); // vui_parameters_present_flag
    match at.restriction_flag {
        // The VUI as it was up to its bitstream restriction.
        Some(r) => w.copy_range(&rbsp, at.vui_flag + 1, r),
        // A VUI of its own: nothing but the restriction.
        None => {
            // aspect ratio, overscan, video signal, chroma location, timing, NAL HRD, VCL HRD, pic_struct: absent.
            w.put(0, 8);
        }
    }
    let (mv_over_boundaries, bytes_denom, bits_denom, mv_h, mv_v) =
        at.restriction_kept.unwrap_or((1, 2, 1, 15, 15));
    w.put(1, 1); // bitstream_restriction_flag
    w.put(mv_over_boundaries, 1);
    w.ue(bytes_denom);
    w.ue(bits_denom);
    w.ue(mv_h);
    w.ue(mv_v);
    w.ue(0); // max_num_reorder_frames
    w.ue(want.max(sps.restriction.map_or(0, |r| r.1)));
    w.trailing();
    let mut out = vec![nal[0]];
    out.extend(escape(&w.bytes));
    Some(out)
}

/// `au` (Annex-B: start codes, then NAL units) with each SPS in it made `low_delay_sps`; None when nothing in it
/// changes, which is every access unit but the IDRs.
pub fn low_delay_access_unit(au: &[u8]) -> Option<Vec<u8>> {
    let nals = split(au);
    if !nals.iter().any(|&(s, e)| s < e && au[s] & 0x1f == 7) {
        return None;
    }
    let mut out = Vec::with_capacity(au.len() + 8);
    let mut changed = false;
    let mut last = 0;
    for (s, e) in nals {
        if let Some(new) = low_delay_sps(&au[s..e]) {
            out.extend_from_slice(&au[last..s]);
            out.extend_from_slice(&new);
            last = e;
            changed = true;
        }
    }
    out.extend_from_slice(&au[last..]);
    changed.then_some(out)
}

/// Reads an SPS NAL unit (header byte first).
pub fn read_sps(nal: &[u8]) -> Option<Sps> {
    if nal.first()? & 0x1f != 7 {
        return None;
    }
    parse(&unescape(&nal[1..])).map(|(s, _)| s)
}

/// The NAL units of an Annex-B access unit up to its first slice: where each starts (its header byte) and ends
/// (before the next start code, trailing zero bytes left out). The first slice runs to the end: the parameter sets
/// come before it, and the picture's data is not searched through.
fn split(b: &[u8]) -> Vec<(usize, usize)> {
    let mut out: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            if let Some(prev) = out.last_mut() {
                prev.1 = i;
            }
            let s = i + 3;
            out.push((s, b.len()));
            if b.get(s).is_some_and(|h| (1..=5).contains(&(h & 0x1f))) {
                break;
            }
            i = s;
        } else {
            i += 1;
        }
    }
    for r in &mut out {
        while r.1 > r.0 && b[r.1 - 1] == 0 {
            r.1 -= 1;
        }
    }
    out
}

/// The RBSP of a NAL unit's payload: each 00 00 03 is 00 00.
fn unescape(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut zeros = 0;
    for &x in b {
        if zeros >= 2 && x == 3 {
            zeros = 0;
            continue;
        }
        zeros = if x == 0 { zeros + 1 } else { 0 };
        out.push(x);
    }
    out
}

/// The payload of an RBSP: 00 00 before any byte up to 03 gets an 03 in between.
fn escape(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len() + 4);
    let mut zeros = 0;
    for &x in b {
        if zeros >= 2 && x <= 3 {
            out.push(3);
            zeros = 0;
        }
        zeros = if x == 0 { zeros + 1 } else { 0 };
        out.push(x);
    }
    out
}

/// Where the parts this module rewrites start, in bits into the RBSP.
struct At {
    vui_flag: usize,
    restriction_flag: Option<usize>,
    /// The restriction's other fields as the SPS had them: motion vectors over picture boundaries, max bytes per
    /// picture and bits per macroblock denominators, max motion vector lengths.
    restriction_kept: Option<(u32, u32, u32, u32, u32)>,
}

fn parse(rbsp: &[u8]) -> Option<(Sps, At)> {
    let mut r = BitReader::new(rbsp);
    let profile_idc = r.bits(8)? as u8;
    r.bits(8)?; // constraint flags
    let level_idc = r.bits(8)? as u8;
    r.ue()?; // seq_parameter_set_id
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        let chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.bits(1)?; // separate_colour_plane_flag
        }
        r.ue()?; // bit_depth_luma_minus8
        r.ue()?; // bit_depth_chroma_minus8
        r.bits(1)?; // qpprime_y_zero_transform_bypass_flag
        if r.bits(1)? == 1 {
            for i in 0..if chroma_format_idc == 3 { 12 } else { 8 } {
                if r.bits(1)? == 1 {
                    scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
    let pic_order_cnt_type = r.ue()?;
    match pic_order_cnt_type {
        0 => {
            r.ue()?; // log2_max_pic_order_cnt_lsb_minus4
        }
        1 => {
            r.bits(1)?; // delta_pic_order_always_zero_flag
            r.se()?; // offset_for_non_ref_pic
            r.se()?; // offset_for_top_to_bottom_field
            for _ in 0..r.ue()?.min(255) {
                r.se()?; // offset_for_ref_frame
            }
        }
        2 => {}
        _ => return None,
    }
    let max_num_ref_frames = r.ue()?;
    r.bits(1)?; // gaps_in_frame_num_value_allowed_flag
    let width_mbs = r.ue()? + 1;
    let height_map_units = r.ue()? + 1;
    if r.bits(1)? == 0 {
        r.bits(1)?; // mb_adaptive_frame_field_flag
    }
    r.bits(1)?; // direct_8x8_inference_flag
    if r.bits(1)? == 1 {
        for _ in 0..4 {
            r.ue()?; // frame_crop_*_offset
        }
    }
    let vui_flag = r.pos;
    let vui = r.bits(1)? == 1;
    let mut at = At {
        vui_flag,
        restriction_flag: None,
        restriction_kept: None,
    };
    let mut restriction = None;
    if vui {
        if r.bits(1)? == 1 && r.bits(8)? == 255 {
            r.bits(32)?; // sar_width, sar_height
        }
        if r.bits(1)? == 1 {
            r.bits(1)?; // overscan_appropriate_flag
        }
        if r.bits(1)? == 1 {
            r.bits(4)?; // video_format, video_full_range_flag
            if r.bits(1)? == 1 {
                r.bits(24)?; // colour primaries, transfer, matrix
            }
        }
        if r.bits(1)? == 1 {
            r.ue()?; // chroma_sample_loc_type_top_field
            r.ue()?; // chroma_sample_loc_type_bottom_field
        }
        if r.bits(1)? == 1 {
            r.bits(32)?; // num_units_in_tick
            r.bits(32)?; // time_scale
            r.bits(1)?; // fixed_frame_rate_flag
        }
        let nal_hrd = r.bits(1)? == 1;
        if nal_hrd {
            hrd(&mut r)?;
        }
        let vcl_hrd = r.bits(1)? == 1;
        if vcl_hrd {
            hrd(&mut r)?;
        }
        if nal_hrd || vcl_hrd {
            r.bits(1)?; // low_delay_hrd_flag
        }
        r.bits(1)?; // pic_struct_present_flag
        at.restriction_flag = Some(r.pos);
        if r.bits(1)? == 1 {
            let kept = (r.bits(1)?, r.ue()?, r.ue()?, r.ue()?, r.ue()?);
            restriction = Some((r.ue()?, r.ue()?));
            at.restriction_kept = Some(kept);
        }
    }
    // What follows is rbsp_trailing_bits: a 1, then zeros to the byte's end.
    if r.bits(1)? != 1 {
        return None;
    }
    Some((
        Sps {
            profile_idc,
            level_idc,
            pic_order_cnt_type,
            max_num_ref_frames,
            width_mbs,
            height_map_units,
            vui,
            restriction,
        },
        at,
    ))
}

fn scaling_list(r: &mut BitReader, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se()? + 256) % 256;
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

fn hrd(r: &mut BitReader) -> Option<()> {
    let cpb_cnt = r.ue()?.min(31) + 1;
    r.bits(8)?; // bit_rate_scale, cpb_size_scale
    for _ in 0..cpb_cnt {
        r.ue()?; // bit_rate_value_minus1
        r.ue()?; // cpb_size_value_minus1
        r.bits(1)?; // cbr_flag
    }
    r.bits(20)?; // four delay and offset lengths, 5 bits each
    Some(())
}

struct BitReader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(b: &'a [u8]) -> Self {
        BitReader { b, pos: 0 }
    }

    fn bit(&mut self) -> Option<u32> {
        let byte = *self.b.get(self.pos / 8)?;
        let v = (byte >> (7 - self.pos % 8)) & 1;
        self.pos += 1;
        Some(v as u32)
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0u32, |v, _| Some((v << 1) | self.bit()?))
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + self.bits(zeros)? as u64) as u32)
    }

    fn se(&mut self) -> Option<i32> {
        let k = self.ue()? as i64;
        Some(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) } as i32)
    }
}

#[derive(Default)]
struct BitWriter {
    bytes: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    fn put(&mut self, v: u32, n: u32) {
        for i in (0..n).rev() {
            if self.bits.is_multiple_of(8) {
                self.bytes.push(0);
            }
            if (v >> i) & 1 == 1 {
                *self.bytes.last_mut().unwrap() |= 0x80 >> (self.bits % 8);
            }
            self.bits += 1;
        }
    }

    fn ue(&mut self, v: u32) {
        let v = v as u64 + 1;
        let len = 64 - v.leading_zeros();
        self.put(0, len - 1);
        for i in (0..len).rev() {
            self.put(((v >> i) & 1) as u32, 1);
        }
    }

    /// The first `n` bits of `b`.
    fn copy(&mut self, b: &[u8], n: usize) {
        self.copy_range(b, 0, n);
    }

    fn copy_range(&mut self, b: &[u8], from: usize, to: usize) {
        for p in from..to {
            self.put(((b[p / 8] >> (7 - p % 8)) & 1) as u32, 1);
        }
    }

    fn trailing(&mut self) {
        self.put(1, 1);
        while !self.bits.is_multiple_of(8) {
            self.put(0, 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// FFmpeg's h264_vaapi as luchd and luch-kms run it (High, 1080p, one reference frame): it says no reordering,
    /// but a buffer of one picture, which GStreamer's VA decoder keeps a picture back for.
    const VAAPI: &str = "67640c2aac2b403c0113f2e02d10000003001000000788f08042a0";
    /// VideoToolbox (the Mac), High 1080p: no VUI at all.
    const VIDEOTOOLBOX: &str = "27640028ac5680780227e540";
    /// x264 baseline 320x240 (luch-recv's loopback test), with a bitstream restriction of one picture.
    const X264: &str = "6742c015da0507ec05a830303528000003000800000301e478b175";

    #[test]
    fn real_encoders_sps_are_read() {
        let va = read_sps(&unhex(VAAPI)).unwrap();
        assert_eq!(
            (va.profile_idc, va.level_idc, va.pic_order_cnt_type),
            (100, 42, 2)
        );
        assert_eq!((va.width_mbs, va.height_map_units), (120, 68));
        assert_eq!(va.max_num_ref_frames, 1);
        assert_eq!(va.restriction, Some((0, 1)));
        let vt = read_sps(&unhex(VIDEOTOOLBOX)).unwrap();
        assert_eq!((vt.profile_idc, vt.pic_order_cnt_type), (100, 0));
        assert_eq!((vt.width_mbs, vt.height_map_units), (120, 68));
        assert!(!vt.vui);
        assert_eq!(vt.restriction, None);
        let x = read_sps(&unhex(X264)).unwrap();
        assert_eq!(
            (x.profile_idc, x.width_mbs, x.height_map_units),
            (66, 20, 15)
        );
        assert_eq!(x.restriction, Some((0, 1)));
    }

    #[test]
    fn the_buffer_gets_one_picture_more_than_the_references_and_nothing_else_changes() {
        for sps in [VAAPI, VIDEOTOOLBOX, X264] {
            let before = read_sps(&unhex(sps)).unwrap();
            let new = low_delay_sps(&unhex(sps)).unwrap();
            let after = read_sps(&new).unwrap();
            assert_eq!(after.restriction, Some((0, 2)), "{sps}");
            assert!(after.vui);
            assert_eq!(
                Sps {
                    vui: before.vui,
                    restriction: before.restriction,
                    ..after.clone()
                },
                before,
                "{sps}"
            );
            assert_eq!(new[0], unhex(sps)[0], "the NAL header");
            assert_eq!(low_delay_sps(&new), None, "done once");
        }
    }

    #[test]
    fn a_vui_keeps_its_colours_and_timing() {
        let new = low_delay_sps(&unhex(VAAPI)).unwrap();
        let (old_rbsp, new_rbsp) = (unescape(&unhex(VAAPI)[1..]), unescape(&new[1..]));
        let (_, old_at) = parse(&old_rbsp).unwrap();
        let (_, new_at) = parse(&new_rbsp).unwrap();
        let r = old_at.restriction_flag.unwrap();
        assert_eq!(new_at.restriction_flag, Some(r));
        let bits = |b: &[u8], n: usize| {
            let mut r = BitReader::new(b);
            (0..n).map(|_| r.bit().unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(bits(&old_rbsp, r), bits(&new_rbsp, r));
        assert_eq!(old_at.restriction_kept, new_at.restriction_kept);
    }

    #[test]
    fn an_sps_that_reorders_or_is_damaged_is_left_alone() {
        // Two reordered frames declared (B-frames): not a Luch stream, not touched.
        let mut w = BitWriter::default();
        let rbsp = unescape(&unhex(VAAPI)[1..]);
        let (_, at) = parse(&rbsp).unwrap();
        w.copy(&rbsp, at.restriction_flag.unwrap());
        w.put(1, 1);
        w.put(1, 1);
        for v in [2, 1, 15, 15, 2, 3] {
            w.ue(v);
        }
        w.trailing();
        let mut nal = vec![0x67];
        nal.extend(escape(&w.bytes));
        assert_eq!(read_sps(&nal).unwrap().restriction, Some((2, 3)));
        assert_eq!(low_delay_sps(&nal), None);
        // Cut short, or not an SPS.
        let va = unhex(VAAPI);
        assert_eq!(low_delay_sps(&va[..8]), None);
        assert_eq!(low_delay_sps(&[0x68, 0xce, 0x3c, 0x80]), None);
    }

    #[test]
    fn an_access_unit_changes_in_its_sps_only() {
        let sps = unhex(VAAPI);
        let pps = [0x68, 0xee, 0x3c, 0xb0];
        let idr = [0x65, 0x88, 0x84, 0x00, 0x00, 0x03, 0x00, 0x21];
        let mut au = vec![0, 0, 0, 1];
        au.extend(&sps);
        au.extend([0, 0, 0, 1]);
        au.extend(pps);
        au.extend([0, 0, 1]);
        au.extend(idr);
        let new = low_delay_access_unit(&au).unwrap();
        let mut want = vec![0, 0, 0, 1];
        want.extend(low_delay_sps(&sps).unwrap());
        want.extend([0, 0, 0, 1]);
        want.extend(pps);
        want.extend([0, 0, 1]);
        want.extend(idr);
        assert_eq!(new, want);
        assert_eq!(low_delay_access_unit(&new), None);
        let mut p = vec![0, 0, 0, 1, 0x41, 0x9a];
        p.extend([0u8; 3]);
        assert_eq!(low_delay_access_unit(&p), None, "a P frame");
    }

    #[test]
    fn escaping_round_trips() {
        let raw = [0u8, 0, 0, 0, 0, 1, 0, 0, 2, 0, 0, 3, 0, 0, 4, 7];
        let e = escape(&raw);
        assert!(!e.windows(3).any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 2));
        assert_eq!(unescape(&e), raw);
    }
}
