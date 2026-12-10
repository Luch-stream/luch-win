//! A photo on an AirPlay device that shows none by link (no `/photo`, or it refuses one, or a device of the old way,
//! keyed by FairPlay): the photo mirrored as a still picture (luch-linux docs/airplay.md, "Photos"; luchd's still.rs).
//!
//! The original is read here, decoded by the caller's `Render` (on Windows WIC: win/still.rs), turned upright by its
//! EXIF orientation and fitted into the device's screen with bars (`fit`, as I420, at most 1920x1080), and becomes an
//! H.264 IDR picture (`Coder`): encoded by the system's encoder where one is set (`set_encoder`; on Windows Media
//! Foundation's), at a constant quantizer for sharp text. Only where none encodes is it made here with every
//! macroblock `I_PCM`, the samples as they are (ITU-T H.264 7.3.5, 7.4.5): exact and taken by every H.264 decoder in
//! principle, but 384 bytes a macroblock, about 3 MB at 1080p, more than an Android receiver's decoder takes (XGIMI's
//! `BufferOverflowException`, 2026-12-04). A picture is encoded once, as two IDRs with different `idr_pic_id`s that
//! take turns: it goes three times in a row (XGIMI's decoder shows a picture once two more have come), again when the
//! device asks for a keyframe and every 10 s, and two IDRs in a row must not share an id. The mirroring session (screen.rs) carries it with heartbeats between. Turning to another photo
//! (`media_cmd` `{"do":"photo_index","index":n}`, `next`, `prev`) encodes and sends that one.

use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

use super::{
    screen::{self, Frame, Options, Screen},
    session::{self, Ask as AirAsk, Fail, Link, Target},
};
use crate::tvs as tv;

/// A picture in planes: Y (`w`×`h`), then U and V (each `w/2`×`h/2`); `w` and `h` even.
#[derive(Clone, Debug, PartialEq)]
pub struct I420 {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

impl I420 {
    /// One colour all over (a test picture).
    pub fn filled(w: u32, h: u32, (y, u, v): (u8, u8, u8)) -> I420 {
        let (ys, cs) = ((w * h) as usize, (w * h / 4) as usize);
        let mut data = vec![y; ys];
        data.extend(std::iter::repeat_n(u, cs));
        data.extend(std::iter::repeat_n(v, cs));
        I420 { w, h, data }
    }

    fn at(&self, plane: usize, x: u32, y: u32) -> u8 {
        let (w, h) = (self.w, self.h);
        let (pw, ph, off) = match plane {
            0 => (w, h, 0),
            1 => (w / 2, h / 2, (w * h) as usize),
            _ => (w / 2, h / 2, (w * h + w * h / 4) as usize),
        };
        // Beyond the picture (the macroblocks' padding, cropped away): its last row or column again.
        let (x, y) = (x.min(pw - 1), y.min(ph - 1));
        self.data[off + (y * pw + x) as usize]
    }
}

// ---------- an I_PCM IDR picture ----------

struct Bits {
    out: Vec<u8>,
    acc: u8,
    n: u8,
}

impl Bits {
    fn new() -> Bits {
        Bits {
            out: Vec::new(),
            acc: 0,
            n: 0,
        }
    }

    fn bit(&mut self, b: bool) {
        self.acc = self.acc << 1 | b as u8;
        self.n += 1;
        if self.n == 8 {
            self.out.push(self.acc);
            (self.acc, self.n) = (0, 0);
        }
    }

    fn u(&mut self, v: u32, bits: u32) {
        for i in (0..bits).rev() {
            self.bit(v >> i & 1 == 1);
        }
    }

    fn ue(&mut self, v: u32) {
        let x = v as u64 + 1;
        let len = 64 - x.leading_zeros();
        self.u(0, len - 1);
        for i in (0..len).rev() {
            self.bit(x >> i & 1 == 1);
        }
    }

    fn se(&mut self, v: i32) {
        self.ue(if v > 0 {
            2 * v as u32 - 1
        } else {
            (-2 * v) as u32
        });
    }

    fn aligned(&self) -> bool {
        self.n == 0
    }

    fn align_zero(&mut self) {
        while !self.aligned() {
            self.bit(false);
        }
    }

    /// `rbsp_trailing_bits`: a one, then zeros to the byte.
    fn trailing(mut self) -> Vec<u8> {
        self.bit(true);
        self.align_zero();
        self.out
    }
}

/// A NAL unit with its start code, its payload escaped (00 00 0x becomes 00 00 03 0x).
fn nal(header: u8, rbsp: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1, header];
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

/// One access unit (Annex B): SPS, PPS and an IDR slice of `img` all in `I_PCM` macroblocks. Constrained Baseline,
/// level 4.2 (a 1080p I_PCM picture is 25 Mbit: within its buffer); `idr_id` must differ from the previous IDR's.
pub fn pcm_idr(img: &I420, idr_id: u32) -> Vec<u8> {
    let (mbw, mbh) = (img.w.div_ceil(16), img.h.div_ceil(16));
    let mut sps = Bits::new();
    sps.u(66, 8); // profile_idc: Baseline
    sps.u(0b1100_0000, 8); // constraint_set0 and 1: Constrained Baseline
    sps.u(42, 8); // level_idc 4.2
    sps.ue(0); // seq_parameter_set_id
    sps.ue(0); // log2_max_frame_num_minus4
    sps.ue(2); // pic_order_cnt_type: output order is decoding order
    sps.ue(1); // max_num_ref_frames
    sps.bit(false); // gaps_in_frame_num_value_allowed_flag
    sps.ue(mbw - 1);
    sps.ue(mbh - 1);
    sps.bit(true); // frame_mbs_only_flag
    sps.bit(true); // direct_8x8_inference_flag
    let (cr, cb) = ((mbw * 16 - img.w) / 2, (mbh * 16 - img.h) / 2);
    sps.bit(cr > 0 || cb > 0); // frame_cropping_flag (in 2-sample units for 4:2:0)
    if cr > 0 || cb > 0 {
        sps.ue(0);
        sps.ue(cr);
        sps.ue(0);
        sps.ue(cb);
    }
    sps.bit(false); // vui_parameters_present_flag
    let mut pps = Bits::new();
    pps.ue(0); // pic_parameter_set_id
    pps.ue(0); // seq_parameter_set_id
    pps.bit(false); // entropy_coding_mode_flag: CAVLC
    pps.bit(false); // bottom_field_pic_order_in_frame_present_flag
    pps.ue(0); // num_slice_groups_minus1
    pps.ue(0); // num_ref_idx_l0_default_active_minus1
    pps.ue(0); // num_ref_idx_l1_default_active_minus1
    pps.bit(false); // weighted_pred_flag
    pps.u(0, 2); // weighted_bipred_idc
    pps.se(0); // pic_init_qp_minus26
    pps.se(0); // pic_init_qs_minus26
    pps.se(0); // chroma_qp_index_offset
    pps.bit(true); // deblocking_filter_control_present_flag
    pps.bit(false); // constrained_intra_pred_flag
    pps.bit(false); // redundant_pic_cnt_present_flag
    let mut sl = Bits::new();
    sl.ue(0); // first_mb_in_slice
    sl.ue(7); // slice_type: I, all slices of the picture
    sl.ue(0); // pic_parameter_set_id
    sl.u(0, 4); // frame_num
    sl.ue(idr_id); // idr_pic_id
    sl.bit(false); // no_output_of_prior_pics_flag
    sl.bit(false); // long_term_reference_flag
    sl.se(0); // slice_qp_delta
    sl.ue(1); // disable_deblocking_filter_idc: off
              // Sample value 0 was not allowed in I_PCM before H.264's 2005 edition: 1 is as black.
    let s = |v: u8| v.max(1);
    for my in 0..mbh {
        for mx in 0..mbw {
            sl.ue(25); // mb_type I_PCM
            sl.align_zero(); // pcm_alignment_zero_bit
            for y in 0..16 {
                for x in 0..16 {
                    sl.out.push(s(img.at(0, mx * 16 + x, my * 16 + y)));
                }
            }
            for plane in [1, 2] {
                for y in 0..8 {
                    for x in 0..8 {
                        sl.out.push(s(img.at(plane, mx * 8 + x, my * 8 + y)));
                    }
                }
            }
        }
    }
    let mut au = nal(0x67, &sps.trailing());
    au.extend(nal(0x68, &pps.trailing()));
    au.extend(nal(0x65, &sl.trailing()));
    au
}

// ---------- another idr_pic_id for an encoder's IDR ----------

/// A NAL unit's payload with emulation prevention taken out (00 00 03 becomes 00 00).
fn unescape(b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(b.len());
    let mut zeros = 0;
    for &x in b {
        if zeros >= 2 && x == 3 {
            zeros = 0;
            continue;
        }
        out.push(x);
        zeros = if x == 0 { zeros + 1 } else { 0 };
    }
    out
}

struct Read<'a> {
    b: &'a [u8],
    pos: usize,
}

impl Read<'_> {
    fn bit(&mut self) -> Option<u32> {
        let v = self.b.get(self.pos / 8)? >> (7 - self.pos % 8) & 1;
        self.pos += 1;
        Some(v as u32)
    }

    fn u(&mut self, n: u32) -> Option<u32> {
        (0..n).try_fold(0, |v, _| Some(v << 1 | self.bit()?))
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some((1u64 << zeros) as u32 - 1 + self.u(zeros)?)
    }
}

/// The bits of `ue(v)` for `v`.
fn ue_len(v: u32) -> usize {
    2 * (31 - (v + 1).leading_zeros()) as usize + 1
}

/// What of an SPS a slice header needs: log2_max_frame_num, separate_colour_plane_flag, frame_mbs_only_flag. None
/// for one with scaling lists (not parsed here).
fn sps_fields(sps_rbsp: &[u8]) -> Option<(u32, bool, bool)> {
    let mut r = Read {
        b: sps_rbsp,
        pos: 8,
    };
    let profile = r.u(8)?;
    r.u(16)?;
    r.ue()?;
    let mut separate = false;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&profile) {
        if r.ue()? == 3 {
            separate = r.bit()? == 1;
        }
        r.ue()?;
        r.ue()?;
        r.bit()?;
        if r.bit()? == 1 {
            return None;
        }
    }
    let log2_frame_num = r.ue()? + 4;
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.ue()?;
            r.ue()?;
            for _ in 0..r.ue()? {
                r.ue()?;
            }
        }
        _ => {}
    }
    r.ue()?;
    r.bit()?;
    r.ue()?;
    r.ue()?;
    Some((log2_frame_num, separate, r.bit()? == 1))
}

/// The `idr_pic_id` of `au`'s first IDR slice.
pub fn idr_pic_id(au: &[u8]) -> Option<u32> {
    let units = screen::nal_units(au);
    let sps = units.iter().find(|u| u[0] & 0x1f == 7)?;
    let fields = sps_fields(&unescape(sps))?;
    let slice = units.iter().find(|u| u[0] & 0x1f == 5)?;
    let rbsp = unescape(&slice[1..]);
    id_bits(&rbsp, fields).map(|(_, _, id)| id)
}

/// Where a slice header's `idr_pic_id` is (its first bit, the bit after it) and what it is.
fn id_bits(
    rbsp: &[u8],
    (log2_frame_num, separate, frame_mbs_only): (u32, bool, bool),
) -> Option<(usize, usize, u32)> {
    let mut r = Read { b: rbsp, pos: 0 };
    r.ue()?;
    r.ue()?;
    r.ue()?;
    if separate {
        r.u(2)?;
    }
    r.u(log2_frame_num)?;
    if !frame_mbs_only && r.bit()? == 1 {
        r.bit()?;
    }
    let at = r.pos;
    let id = r.ue()?;
    Some((at, r.pos, id))
}

/// `au` (Annex B: SPS, PPS, IDR slices) with every IDR slice's `idr_pic_id` made `id`; and the id it had. Only an id
/// whose code is as long as the old one's or a whole number of bytes longer (0 becomes 15: 1 bit, then 9) is put in,
/// so the rest of the slice keeps its place within the byte (CABAC's data is byte-aligned) and nothing else moves.
/// None when the stream is not one read here.
pub fn with_idr_pic_id(au: &[u8], id: u32) -> Option<(Vec<u8>, u32)> {
    let units = screen::nal_units(au);
    let sps = units.iter().find(|u| u[0] & 0x1f == 7)?;
    let fields = sps_fields(&unescape(sps))?;
    let mut out = Vec::with_capacity(au.len() + 8);
    let mut old = None;
    for u in units {
        if u[0] & 0x1f != 5 {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(u);
            continue;
        }
        let rbsp = unescape(&u[1..]);
        let (at, end, was) = id_bits(&rbsp, fields)?;
        if old.is_some_and(|o| o != was)
            || (ue_len(id) as isize - (end - at) as isize).rem_euclid(8) != 0
        {
            return None;
        }
        old = Some(was);
        let mut w = Bits::new();
        let mut rd = Read { b: &rbsp, pos: 0 };
        for _ in 0..at {
            w.bit(rd.bit()? == 1);
        }
        w.ue(id);
        rd.pos = end;
        while let Some(b) = rd.bit() {
            w.bit(b == 1);
        }
        // The old rbsp ended on a byte; the new one is whole bytes longer.
        if !w.aligned() {
            return None;
        }
        out.extend(nal(u[0], &w.out));
    }
    Some((out, old?))
}

/// An `idr_pic_id` other than `old` that `with_idr_pic_id` can put in its place.
fn other_idr_pic_id(old: u32) -> u32 {
    (0..)
        .find(|&v| v != old && (ue_len(v) as isize - ue_len(old) as isize).rem_euclid(8) == 0)
        .expect("there is one")
}

// ---------- an encoded IDR picture ----------

/// An encoder of one I420 picture into an H.264 IDR access unit (Annex B, SPS and PPS in it).
pub type Encode = Arc<dyn Fn(&I420) -> Result<Vec<u8>, String> + Send + Sync>;

/// How a still becomes H.264.
#[derive(Clone)]
pub enum Coder {
    /// The system's encoder (`set_encoder`).
    System { name: &'static str, encode: Encode },
    /// Every macroblock I_PCM, made here (`pcm_idr`): no encoder needed, but too large for some receivers.
    Pcm,
}

impl std::fmt::Debug for Coder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl PartialEq for Coder {
    fn eq(&self, other: &Coder) -> bool {
        self.name() == other.name()
    }
}

static ENCODER: std::sync::OnceLock<(&'static str, Encode)> = std::sync::OnceLock::new();

/// The system's still encoder, set once at start (win/still.rs).
pub fn set_encoder(name: &'static str, encode: Encode) {
    let _ = ENCODER.set((name, encode));
}

impl Coder {
    /// The system's encoder when one is set and encodes a small picture here (tried once), else I_PCM.
    /// `LUCH_STILLS=pcm` asks for I_PCM. Said once in the log.
    pub fn best() -> Coder {
        static BEST: std::sync::OnceLock<Coder> = std::sync::OnceLock::new();
        BEST.get_or_init(|| {
            let pcm = std::env::var("LUCH_STILLS").is_ok_and(|s| s == "pcm");
            let test = I420::filled(64, 64, (128, 128, 128));
            let c = ENCODER
                .get()
                .filter(|_| !pcm)
                .map(|(name, encode)| Coder::System {
                    name,
                    encode: encode.clone(),
                })
                .filter(|c| match c.pictures(&test) {
                    Ok(_) => true,
                    Err(e) => {
                        eprintln!("[luch-win] stills: no {} ({e})", c.name());
                        false
                    }
                })
                .unwrap_or(Coder::Pcm);
            eprintln!("[luch-win] stills: {}", c.name());
            c
        })
        .clone()
    }

    pub fn name(&self) -> &'static str {
        match self {
            Coder::System { name, .. } => name,
            Coder::Pcm => "I_PCM",
        }
    }

    /// `img` as two IDR access units (Annex B, SPS and PPS in each) with different `idr_pic_id`s: the encoder's, and
    /// the same with another id (encoders give every IDR the same id).
    pub fn pictures(&self, img: &I420) -> Result<[Vec<u8>; 2], String> {
        match self {
            Coder::Pcm => Ok([pcm_idr(img, 0), pcm_idr(img, 1)]),
            Coder::System { encode, .. } => {
                let a = encode(img)?;
                let old = idr_pic_id(&a).ok_or("not an IDR read here")?;
                let b = with_idr_pic_id(&a, other_idr_pic_id(old))
                    .ok_or("not an IDR read here")?
                    .0;
                Ok([a, b])
            }
        }
    }

    /// `pictures`, falling back to I_PCM (said in the log) when the encoder fails on this one.
    fn pictures_or_pcm(&self, img: &I420) -> [Vec<u8>; 2] {
        self.pictures(img).unwrap_or_else(|e| {
            eprintln!(
                "[luch-win] stills: {} failed ({e}), I_PCM for this one",
                self.name()
            );
            Coder::Pcm.pictures(img).expect("I_PCM always makes one")
        })
    }
}

// ---------- the photo upright and fitted ----------

/// The EXIF orientation of a JPEG (1 upright .. 8), 1 when it says none.
pub fn exif_orientation(jpeg: &[u8]) -> u8 {
    let mut i = 2;
    if !jpeg.starts_with(&[0xff, 0xd8]) {
        return 1;
    }
    while i + 4 <= jpeg.len() && jpeg[i] == 0xff {
        let marker = jpeg[i + 1];
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        if marker == 0xda || len < 2 {
            break;
        }
        let seg = &jpeg[(i + 4).min(jpeg.len())..(i + 2 + len).min(jpeg.len())];
        if marker == 0xe1 && seg.starts_with(b"Exif\0\0") {
            return tiff_orientation(&seg[6..]).unwrap_or(1);
        }
        i += 2 + len;
    }
    1
}

fn tiff_orientation(t: &[u8]) -> Option<u8> {
    let le = match t.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let u16_at = |o: usize| -> Option<u16> {
        let b = t.get(o..o + 2)?;
        Some(if le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        })
    };
    let u32_at = |o: usize| -> Option<u32> {
        let b = t.get(o..o + 4)?;
        let a = [b[0], b[1], b[2], b[3]];
        Some(if le {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        })
    };
    let ifd = u32_at(4)? as usize;
    for k in 0..u16_at(ifd)? as usize {
        let e = ifd + 2 + 12 * k;
        if u16_at(e)? == 0x0112 {
            return u16_at(e + 8)
                .map(|v| v as u8)
                .filter(|v| (1..=8).contains(v));
        }
    }
    None
}

/// A decoded picture, 8-bit BGRA rows of `w` pixels (as WIC gives it).
pub struct Bgra {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

/// `src` turned upright by the EXIF `orientation` (1-8) and fitted into `w`×`h` (even) with black bars, as I420
/// (BT.601 limited range, as a decoder shows it), sampled bilinearly.
pub fn fit(src: &Bgra, orientation: u8, (w, h): (u32, u32)) -> I420 {
    // The upright picture's size: orientations 5-8 swap the sides.
    let swap = (5..=8).contains(&orientation);
    let (uw, uh) = if swap { (src.h, src.w) } else { (src.w, src.h) };
    // The upright pixel (x, y) is the source's pixel at:
    let at = |x: f64, y: f64| -> (f64, f64) {
        let (mw, mh) = (uw as f64 - 1.0, uh as f64 - 1.0);
        match orientation {
            2 => (mw - x, y),
            3 => (mw - x, mh - y),
            4 => (x, mh - y),
            5 => (y, x),
            6 => (y, mw - x),
            7 => (mh - y, mw - x),
            8 => (mh - y, x),
            _ => (x, y),
        }
    };
    let px = |sx: f64, sy: f64| -> [f64; 3] {
        let (x0, y0) = (sx.floor().max(0.0), sy.floor().max(0.0));
        let (fx, fy) = (sx - x0, sy - y0);
        let (x0, y0) = (x0 as u32, y0 as u32);
        let (x1, y1) = ((x0 + 1).min(src.w - 1), (y0 + 1).min(src.h - 1));
        let get = |x: u32, y: u32, c: usize| src.data[((y * src.w + x) * 4) as usize + c] as f64;
        let mut out = [0.0; 3];
        for (c, o) in out.iter_mut().enumerate() {
            // BGRA: 2 is red, 1 green, 0 blue.
            let ch = 2 - c;
            let top = get(x0, y0, ch) * (1.0 - fx) + get(x1, y0, ch) * fx;
            let bot = get(x0, y1, ch) * (1.0 - fx) + get(x1, y1, ch) * fx;
            *o = top * (1.0 - fy) + bot * fy;
        }
        out
    };
    // The scale that fits it, and where it sits.
    let k = (w as f64 / uw as f64).min(h as f64 / uh as f64);
    let (fw, fh) = ((uw as f64 * k).round(), (uh as f64 * k).round());
    let (ox, oy) = (
        ((w as f64 - fw) / 2.0).floor(),
        ((h as f64 - fh) / 2.0).floor(),
    );
    let rgb = |x: u32, y: u32| -> Option<[f64; 3]> {
        let (fx, fy) = (x as f64 - ox, y as f64 - oy);
        if fx < 0.0 || fy < 0.0 || fx >= fw || fy >= fh {
            return None;
        }
        let ux = ((fx + 0.5) / k - 0.5).clamp(0.0, uw as f64 - 1.0);
        let uy = ((fy + 0.5) / k - 0.5).clamp(0.0, uh as f64 - 1.0);
        let (sx, sy) = at(ux, uy);
        Some(px(sx, sy))
    };
    let luma = |c: [f64; 3]| 16.0 + 0.257 * c[0] + 0.504 * c[1] + 0.098 * c[2];
    let (ws, hs) = (w as usize, h as usize);
    let mut data = vec![16u8; ws * hs];
    data.extend(std::iter::repeat_n(128u8, ws * hs / 2));
    for y in 0..h {
        for x in 0..w {
            if let Some(c) = rgb(x, y) {
                data[y as usize * ws + x as usize] = luma(c).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    for y in 0..h / 2 {
        for x in 0..w / 2 {
            let mut sum = [0.0f64; 3];
            let mut n = 0.0;
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                if let Some(c) = rgb(2 * x + dx, 2 * y + dy) {
                    for i in 0..3 {
                        sum[i] += c[i];
                    }
                    n += 1.0;
                }
            }
            if n == 0.0 {
                continue;
            }
            let c = [sum[0] / n, sum[1] / n, sum[2] / n];
            let u = 128.0 - 0.148 * c[0] - 0.291 * c[1] + 0.439 * c[2];
            let v = 128.0 + 0.439 * c[0] - 0.368 * c[1] - 0.071 * c[2];
            let i = (y * w / 2 + x) as usize;
            data[ws * hs + i] = u.round().clamp(0.0, 255.0) as u8;
            data[ws * hs + ws * hs / 4 + i] = v.round().clamp(0.0, 255.0) as u8;
        }
    }
    I420 { w, h, data }
}

// ---------- the session ----------

/// Reads photo `n`'s bytes.
pub type Load = Arc<
    dyn Fn(usize) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send>> + Send + Sync,
>;
/// Makes a photo's bytes a picture of a size (`decode`; a test gives its own).
pub type Render = Arc<dyn Fn(Vec<u8>, (u32, u32)) -> Result<I420, String> + Send + Sync>;

static RENDER: std::sync::OnceLock<Render> = std::sync::OnceLock::new();

/// The system's picture decoder (WIC on Windows: win/still.rs), set once at start.
pub fn set_render(r: Render) {
    let _ = RENDER.set(r);
}

/// The system's picture decoder, if one is set.
pub fn render() -> Option<Render> {
    RENDER.get().cloned()
}

/// How many times in a row a picture goes each time it is sent.
const BURST: usize = 3;

/// Every how long the picture goes again (a device that lost it, a decoder that wants one now and then).
const AGAIN: Duration = Duration::from_secs(10);

/// Photo `n` fitted into `size` and encoded (`Coder::pictures`).
async fn picture(
    load: &Load,
    render: &Render,
    coder: &Coder,
    n: usize,
    size: (u32, u32),
) -> Result<[Vec<u8>; 2], String> {
    let bytes = load(n).await?;
    let (render, coder) = (render.clone(), coder.clone());
    tokio::task::spawn_blocking(move || render(bytes, size).map(|img| coder.pictures_or_pcm(&img)))
        .await
        .map_err(|e| e.to_string())?
}

/// Shows photo `index` of `count` on the device `link` is paired with, by mirroring it encoded by `coder`
/// (`Coder::best`); turns as asked. A device that ends it at once is woken by `again` and shown it once more
/// (`screen::run_waking`).
#[allow(clippy::too_many_arguments)]
pub async fn show(
    t: &Target,
    link: Link,
    count: usize,
    index: usize,
    load: Load,
    render: Render,
    coder: Coder,
    again: Option<screen::Again>,
) -> Result<(tv::Session, mpsc::UnboundedReceiver<Value>), Fail> {
    if count == 0 {
        return Err(Fail::Other("no photo".into()));
    }
    let o = Options {
        // At most 1080p: an I_PCM picture is 384 bytes a macroblock (and over some decoders' input buffer even so).
        size: Some((1920, 1080)),
        ..Default::default()
    };
    let screen = Screen::start(t, link, &o).await?;
    let size = screen.size;
    let mut index = index.min(count - 1);
    let img = picture(&load, &render, &coder, index, size)
        .await
        .map_err(Fail::Other)?;
    let (s, mut ends, states) = tv::session();
    ends.tell.with("photos", json!(count));
    ends.tell.with("photo_index", json!(index));
    ends.tell.asked();
    ends.tell.tell("playing", 0.0, None, 0.0);
    let (name, t) = (t.name.clone(), t.clone());
    tokio::spawn(async move {
        let (frames, frx) = mpsc::channel(2);
        let (asks, arx): (AirAsks, _) = mpsc::channel(4);
        let (ktx, mut keyframes) = mpsc::unbounded_channel::<()>();
        let mut run = tokio::spawn(async move {
            screen::run_waking(
                screen,
                &t,
                &o,
                again,
                frx,
                None,
                arx,
                move || {
                    let _ = ktx.send(());
                },
                session::Stats::default(),
            )
            .await
        });
        // The picture shown now, sent by a task of its own (`bursts`): a turn or a stop is answered at once however
        // slowly the device takes the pictures, and asks to send it again (the device's keyframe requests, each
        // frame the full queue dropped) that come while it is being sent are one more send, not one each.
        let (shown, bursts) = watch::channel(Arc::new(img));
        let bursts = tokio::spawn(burst(bursts, frames));
        let (reason, detail) = loop {
            tokio::select! {
                a = ends.asks.recv() => {
                    let Some((a, reply)) = a else {
                        stop(&asks).await;
                        break ("replaced", String::new());
                    };
                    let replaced = matches!(a, tv::Ask::Leave);
                    match a {
                        tv::Ask::Stop | tv::Ask::Leave => {
                            stop(&asks).await;
                            let _ = reply.send(Ok(json!({})));
                            break (if replaced { "replaced" } else { "sender" }, String::new());
                        }
                        tv::Ask::Cmd(c) => {
                            ends.tell.asked();
                            let to = match c["do"].as_str() {
                                Some("photo_index") => c["index"].as_u64().map(|n| n as usize),
                                Some("next") => Some((index + 1).min(count - 1)),
                                Some("prev") => Some(index.saturating_sub(1)),
                                Some("state") => Some(index),
                                _ => None,
                            };
                            let r = match to {
                                Some(n) if n < count => {
                                    if n != index {
                                        match picture(&load, &render, &coder, n, size).await {
                                            Ok(p) => {
                                                index = n;
                                                shown.send_replace(Arc::new(p));
                                                ends.tell.with("photo_index", json!(index));
                                                Ok(json!({}))
                                            }
                                            Err(e) => Err(e),
                                        }
                                    } else {
                                        ends.tell.with("photo_index", json!(index));
                                        Ok(json!({}))
                                    }
                                }
                                Some(n) => Err(format!("photo {n} of {count}: there is no such")),
                                None => Err("a photo takes photo_index, next and prev".into()),
                            };
                            ends.tell.tell("playing", 0.0, None, 0.0);
                            let _ = reply.send(r);
                        }
                        tv::Ask::Volume(_) => {
                            let _ = reply.send(Err("a photo has no sound".into()));
                        }
                    }
                }
                Some(()) = keyframes.recv() => {
                    while keyframes.try_recv().is_ok() {}
                    shown.send_modify(|_| {});
                }
                end = &mut run => {
                    let end = end.unwrap_or_else(|e| screen::End::new("error", &e.to_string()));
                    eprintln!("[luch-win] {name}: the photo's mirroring ended ({end})");
                    let reason = match end.reason {
                        "gone" => "gone",
                        "sender" => "sender",
                        _ => "receiver",
                    };
                    break (reason, end.detail);
                }
            }
        };
        bursts.abort();
        ends.tell.stopped_because(reason, &detail);
    });
    Ok((s, states))
}

/// Sends the picture `shown` holds: at once, again each time it changes or is asked for again (a send already asked
/// for while one goes is the one next), and every `AGAIN` besides. A burst is cut short by a newer picture.
async fn burst(mut shown: watch::Receiver<Arc<[Vec<u8>; 2]>>, frames: mpsc::Sender<Frame>) {
    // Which of the picture's two IDRs goes next: they take turns, also across pictures (every pair has the same
    // two ids, the coder's, so the one after the other always differs from the one sent before).
    let mut idr = 0usize;
    shown.mark_changed();
    loop {
        tokio::select! {
            r = shown.changed() => if r.is_err() { return },
            _ = tokio::time::sleep(AGAIN) => {}
        }
        let img = shown.borrow_and_update().clone();
        // Each time a few in a row: XGIMI's decoder (OMX.MS.AVC) shows a picture only once two more have come
        // after it, and a still otherwise waits there for the next turn or the 10 s again.
        for k in 0..BURST {
            if k > 0 {
                tokio::time::sleep(Duration::from_millis(40)).await;
                if shown.has_changed().unwrap_or(true) {
                    break;
                }
            }
            idr = 1 - idr;
            let f = Frame {
                data: img[idr].clone(),
                at: Instant::now(),
            };
            if frames.send(f).await.is_err() {
                return;
            }
        }
    }
}

type AirAsks = mpsc::Sender<(AirAsk, tokio::sync::oneshot::Sender<Result<Value, String>>)>;

/// Ends the mirroring session, waiting a little for its TEARDOWN.
async fn stop(asks: &AirAsks) {
    let (tx, rx) = tokio::sync::oneshot::channel();
    if asks.send((AirAsk::Stop, tx)).await.is_ok() {
        let _ = tokio::time::timeout(Duration::from_secs(3), rx).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_i_pcm_picture_carries_every_sample() {
        // 40x24: three macroblocks across, two down, cropped to the picture.
        let mut img = I420::filled(40, 24, (16, 128, 128));
        for (i, b) in img.data.iter_mut().enumerate().take(40 * 24) {
            *b = (i % 200) as u8 + 20;
        }
        let au = pcm_idr(&img, 1);
        let units = screen::nal_units(&au);
        assert_eq!(
            units.iter().map(|u| u[0]).collect::<Vec<_>>(),
            [0x67, 0x68, 0x65]
        );
        let sps = units[0];
        assert_eq!(&sps[1..4], &[66, 0xc0, 42]);
        // The slice: no 00 00 0x left unescaped, and its size the samples' (384 a macroblock) plus a little.
        let slice = units[2];
        assert!(slice
            .windows(3)
            .all(|w| !(w[0] == 0 && w[1] == 0 && w[2] <= 2)));
        assert!(
            slice.len() >= 6 * 384 && slice.len() < 6 * 384 + 200,
            "{}",
            slice.len()
        );
        // The first macroblock's luma follows its header: row 0 of the picture, then row 1.
        let row0: Vec<u8> = (0..16).map(|x| img.data[x]).collect();
        let at = slice
            .windows(16)
            .position(|w| w == &row0[..])
            .expect("the first row");
        assert_eq!(&slice[at + 16..at + 32], &img.data[40..56]);
        // Its id put in again, as for an encoder's IDR: 1 becomes 2 (3 bits each), the same picture.
        assert_eq!(with_idr_pic_id(&au, 1), Some((au.clone(), 1)));
        let (two, _) = with_idr_pic_id(&au, other_idr_pic_id(1)).unwrap();
        assert_eq!(idr_pic_id(&two), Some(2));
        assert_eq!(two.len(), au.len());
        // 0 becomes 15, a byte longer.
        let zero = pcm_idr(&img, 0);
        assert_eq!(other_idr_pic_id(0), 15);
        let (fifteen, was) = with_idr_pic_id(&zero, 15).unwrap();
        assert_eq!((was, fifteen.len()), (0, zero.len() + 1));
        assert_eq!(idr_pic_id(&fifteen), Some(15));
        // Turning to another IDR changes its id, nothing else of the picture.
        assert_ne!(pcm_idr(&img, 0), au);
        assert_eq!(pcm_idr(&img, 0).len(), au.len());
        // The packer takes it as any encoder's picture: one codec packet, one IDR.
        let p = screen::Packer::new(screen::Codec::H264, (40, 24))
            .pack(&au)
            .unwrap();
        assert!(p.idr && p.config.is_some());
        if let Ok(path) = std::env::var("LUCH_DUMP_STILL") {
            // For a check by a real decoder elsewhere: ffmpeg -i <path> -f rawvideo -pix_fmt yuv420p out.yuv
            std::fs::write(&path, &au).unwrap();
            std::fs::write(format!("{path}.yuv"), &img.data).unwrap();
        }
    }

    /// A 1080p slide: white, a title and lines of large dark "text" (strokes of glyph-like widths), a gradient box.
    fn slide() -> I420 {
        let (w, h) = (1920u32, 1080u32);
        let mut img = I420::filled(w, h, (235, 128, 128));
        let mut seed = 7u32;
        let mut rnd = |n: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % n
        };
        for (top, size) in [
            (80, 96),
            (260, 56),
            (360, 56),
            (460, 56),
            (560, 56),
            (660, 56),
        ] {
            let mut x = 120;
            while x < 1300 {
                let glyph = size * 6 / 10;
                for _ in 0..3 {
                    // A stroke: vertical or horizontal, the glyph's height or width.
                    let (sx, sy, sw, sh) = if rnd(2) == 0 {
                        (x + rnd(glyph - 8), top, 8 + size / 14, size)
                    } else {
                        (x, top + rnd(size - 8), glyph, 8 + size / 14)
                    };
                    for y in sy..(sy + sh).min(h) {
                        for xx in sx..(sx + sw).min(w) {
                            img.data[(y * w + xx) as usize] = 30;
                        }
                    }
                }
                x += glyph + 10 + if rnd(6) == 0 { size / 2 } else { 0 };
            }
        }
        for y in 300..900 {
            for x in 1400..1800 {
                img.data[(y * w + x) as usize] = (16 + (x - 1400) / 2 + (y - 300) / 10) as u8;
            }
        }
        img
    }

    #[test]
    fn a_still_is_two_idrs_of_their_own_and_a_failing_encoder_falls_back_to_i_pcm() {
        let img = slide();
        // A system encoder that gives I_PCM with id 0 (as an encoder gives every IDR the same id).
        let enc: Encode = Arc::new(|i: &I420| Ok(pcm_idr(i, 0)));
        let coders = [
            Coder::System {
                name: "fake",
                encode: enc,
            },
            Coder::Pcm,
        ];
        for c in coders {
            let pics = c.pictures(&img).unwrap();
            for au in &pics {
                let types: Vec<u8> = screen::nal_units(au).iter().map(|u| u[0] & 0x1f).collect();
                for t in [7, 8, 5] {
                    assert!(types.contains(&t), "{}: NAL types {types:?}", c.name());
                }
                assert!(!types.contains(&1), "{}: a non-IDR slice", c.name());
                let p = screen::Packer::new(screen::Codec::H264, (img.w, img.h))
                    .pack(au)
                    .unwrap();
                assert!(p.idr && p.config.is_some(), "{}", c.name());
            }
            let ids: Vec<u32> = pics.iter().map(|p| idr_pic_id(p).unwrap()).collect();
            assert_ne!(ids[0], ids[1], "{}: two IDRs of their own", c.name());
        }
        let broken = Coder::System {
            name: "broken",
            encode: Arc::new(|_: &I420| Err("no".into())),
        };
        assert!(broken.pictures(&img).is_err());
        assert_eq!(
            broken.pictures_or_pcm(&img),
            Coder::Pcm.pictures(&img).unwrap()
        );
    }

    /// A picture upright by its EXIF orientation and fitted with bars: a 4x2 picture, left half red and right half
    /// blue, into 8x8.
    #[test]
    fn a_picture_is_turned_upright_and_fitted_with_bars() {
        let mut data = Vec::new();
        for _y in 0..2 {
            for x in 0..4 {
                data.extend_from_slice(if x < 2 {
                    &[0, 0, 255, 255]
                } else {
                    &[255, 0, 0, 255]
                });
            }
        }
        let src = Bgra { w: 4, h: 2, data };
        let y_at = |img: &I420, x: u32, y: u32| img.data[(y * img.w + x) as usize];
        let v_at = |img: &I420, x: u32, y: u32| {
            img.data[(img.w * img.h + img.w * img.h / 4 + (y / 2) * (img.w / 2) + x / 2) as usize]
        };
        // Upright: 8x4 in the middle, bars above and below; red left (V high), blue right.
        let up = fit(&src, 1, (8, 8));
        assert_eq!((up.w, up.h, up.data.len()), (8, 8, 96));
        assert_eq!(y_at(&up, 0, 0), 16, "a black bar");
        assert!(
            v_at(&up, 0, 3) > 200 && v_at(&up, 7, 3) < 128,
            "red left, blue right"
        );
        // Orientation 6 (turned clockwise to stand upright): 2x4, red on top; bars left and right.
        let six = fit(&src, 6, (8, 8));
        assert_eq!(y_at(&six, 0, 4), 16, "a black bar at the left");
        assert!(v_at(&six, 4, 0) > 200, "red on top");
        assert!(v_at(&six, 4, 7) < 128, "blue below");
        // Orientation 8 the other way: blue on top.
        let eight = fit(&src, 8, (8, 8));
        assert!(v_at(&eight, 4, 0) < 128 && v_at(&eight, 4, 7) > 200);
    }

    #[test]
    fn photos_are_turned_upright_by_their_exif_orientation() {
        // A JPEG's start with an APP1 Exif segment, big- and little-endian, Orientation (0x0112) = 6 and 8.
        let jpeg = |le: bool, o: u16| {
            let mut tiff = Vec::new();
            type Bytes = (fn(u16) -> [u8; 2], fn(u32) -> [u8; 4]);
            let (w16, w32): Bytes = if le {
                (u16::to_le_bytes, u32::to_le_bytes)
            } else {
                (u16::to_be_bytes, u32::to_be_bytes)
            };
            tiff.extend_from_slice(if le { b"II" } else { b"MM" });
            tiff.extend_from_slice(&w16(42));
            tiff.extend_from_slice(&w32(8));
            tiff.extend_from_slice(&w16(2));
            for (tag, v) in [(0x010f_u16, 0u16), (0x0112, o)] {
                tiff.extend_from_slice(&w16(tag));
                tiff.extend_from_slice(&w16(3));
                tiff.extend_from_slice(&w32(1));
                tiff.extend_from_slice(&w16(v));
                tiff.extend_from_slice(&[0, 0]);
            }
            tiff.extend_from_slice(&w32(0));
            let mut seg = b"Exif\0\0".to_vec();
            seg.extend(tiff);
            let mut j = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 0, 0, 0xff, 0xe1];
            j.extend_from_slice(&((seg.len() + 2) as u16).to_be_bytes());
            j.extend(seg);
            j.extend_from_slice(&[0xff, 0xda, 0, 2]);
            j
        };
        assert_eq!(exif_orientation(&jpeg(false, 6)), 6);
        assert_eq!(exif_orientation(&jpeg(true, 8)), 8);
        assert_eq!(exif_orientation(&[0xff, 0xd8, 0xff, 0xda, 0, 2]), 1);
        assert_eq!(exif_orientation(b"\x89PNG"), 1);
    }
}
