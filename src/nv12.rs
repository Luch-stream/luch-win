//! BGRA (or RGBA) to NV12 on the processor, scaled on the way: what win/convert.rs falls back to when the D3D11 video
//! processor cannot be made (a PC with no graphics driver, "Microsoft Basic Display Adapter", a virtual machine, a
//! remote session: their device has no ID3D11VideoDevice). The same picture the video processor draws: BT.709,
//! limited range (Y 16-235, Cb and Cr 16-240), the whole source over the whole frame, scaled bilinearly, each chroma
//! sample the mean of its four pixels. Here, out of the Windows code, so that its tests run anywhere.
//!
//! And back, for the receiver's window on such a PC (win/view.rs): a decoded NV12 picture to BGRA, not scaled, put
//! in the middle of a frame of the window's aspect (`cover`) that the swap chain stretches over the window.

/// `LUCH_CONVERT=cpu`: the processor's converter even where the video processor works (testing a PC as one without
/// a graphics driver would be).
pub const ENV: &str = "LUCH_CONVERT";

/// Whether `LUCH_CONVERT`'s value asks for the processor's converter.
pub fn forced_cpu(value: Option<&str>) -> bool {
    value.is_some_and(|v| v.trim().eq_ignore_ascii_case("cpu"))
}

/// The order of a source pixel's four bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// DXGI_FORMAT_B8G8R8A8_UNORM and B8G8R8X8_UNORM: the desktop's.
    Bgra,
    /// DXGI_FORMAT_R8G8B8A8_UNORM.
    Rgba,
}

impl Order {
    /// Where red, green and blue are in a pixel.
    fn rgb(self) -> [usize; 3] {
        match self {
            Order::Bgra => [2, 1, 0],
            Order::Rgba => [0, 1, 2],
        }
    }
}

/// The bytes of an NV12 picture of `w`x`h` (both even): the Y plane, `w` bytes a row, then the interleaved CbCr
/// plane of `h / 2` rows of `w` bytes.
pub fn len(w: u32, h: u32) -> usize {
    w as usize * h as usize * 3 / 2
}

/// A black NV12 frame of `w`x`h`.
pub fn black(w: u32, h: u32) -> Vec<u8> {
    let y = w as usize * h as usize;
    let mut out = vec![128u8; len(w, h)];
    out[..y].fill(16);
    out
}

/// The coefficients' fractional bits; the interpolated colours carry 8 more (`Rgb`).
const COEF_BITS: u32 = 14;
const SHIFT: u32 = COEF_BITS + 8;
const HALF: i32 = 1 << (SHIFT - 1);

/// `c` in fixed point, rounded.
const fn q(c: f64) -> i32 {
    let s = c * (1u32 << COEF_BITS) as f64;
    if s >= 0.0 {
        (s + 0.5) as i32
    } else {
        (s - 0.5) as i32
    }
}

// BT.709 (Kr 0.2126, Kb 0.0722) into limited range: Y over 219 steps, Cb and Cr over 224, of full-range RGB's 255.
const KR: f64 = 0.2126;
const KB: f64 = 0.0722;
const KG: f64 = 1.0 - KR - KB;
const YS: f64 = 219.0 / 255.0;
const CS: f64 = 224.0 / 255.0;
const Y: [i32; 3] = [q(KR * YS), q(KG * YS), q(KB * YS)];
const CB: [i32; 3] = [
    q(-KR / (2.0 * (1.0 - KB)) * CS),
    q(-KG / (2.0 * (1.0 - KB)) * CS),
    q(0.5 * CS),
];
const CR: [i32; 3] = [
    q(0.5 * CS),
    q(-KG / (2.0 * (1.0 - KR)) * CS),
    q(-KB / (2.0 * (1.0 - KR)) * CS),
];

/// Red, green and blue of one output pixel, each 0-255 times 256.
type Rgb = [i32; 3];

fn dot(k: &[i32; 3], c: &Rgb, offset: i32) -> u8 {
    let v = (k[0] * c[0] + k[1] * c[1] + k[2] * c[2] + HALF) >> SHIFT;
    (v + offset).clamp(0, 255) as u8
}

/// Where an output column (or row) samples the source: between pixels `a` and `b`, `f`/256 of the way to `b`.
#[derive(Debug, Clone, Copy)]
struct Tap {
    a: usize,
    b: usize,
    f: i32,
}

/// Bilinear taps at pixel centres, the whole source over the whole output (as the video processor's full source and
/// destination rectangles).
fn taps(src: u32, dst: u32) -> Vec<Tap> {
    let last = src.max(1) as usize - 1;
    (0..dst)
        .map(|i| {
            let s =
                ((i as f64 + 0.5) * src as f64 / dst.max(1) as f64 - 0.5).clamp(0.0, last as f64);
            let a = s.floor() as usize;
            let f = ((s - a as f64) * 256.0).round() as i32;
            if f >= 256 {
                Tap {
                    a: (a + 1).min(last),
                    b: (a + 1).min(last),
                    f: 0,
                }
            } else {
                Tap {
                    a,
                    b: (a + 1).min(last),
                    f,
                }
            }
        })
        .collect()
}

/// A converter from one source size to one NV12 size, its scaling tables made once.
pub struct ToNv12 {
    src: (u32, u32),
    dst: (u32, u32),
    xs: Vec<Tap>,
    ys: Vec<Tap>,
}

/// Below this many output pixels the frame is drawn on one thread.
const ONE_THREAD: usize = 320 * 240;

impl ToNv12 {
    pub fn new(src: (u32, u32), dst: (u32, u32)) -> Self {
        debug_assert!(
            dst.0.is_multiple_of(2) && dst.1.is_multiple_of(2),
            "NV12 of {dst:?}"
        );
        ToNv12 {
            src,
            dst,
            xs: taps(src.0, dst.0),
            ys: taps(src.1, dst.1),
        }
    }

    /// The source size it was made for.
    pub fn source(&self) -> (u32, u32) {
        self.src
    }

    /// The NV12 frame `out` (`len` bytes) drawn from `src`, a picture of the source size whose rows are `stride`
    /// bytes apart. Large frames are drawn in bands, one thread each.
    pub fn convert(&self, src: &[u8], stride: usize, order: Order, out: &mut [u8]) {
        let (w, h) = (self.dst.0 as usize, self.dst.1 as usize);
        assert!(
            out.len() >= len(self.dst.0, self.dst.1),
            "an NV12 buffer too small"
        );
        let need = (self.src.1 as usize).saturating_sub(1) * stride + self.src.0 as usize * 4;
        assert!(src.len() >= need, "a source picture too small");
        let (ys, uv) = out[..len(self.dst.0, self.dst.1)].split_at_mut(w * h);
        let pairs = h / 2;
        let threads = if w * h < ONE_THREAD {
            1
        } else {
            std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
        };
        let per = pairs.div_ceil(threads).max(1);
        if threads == 1 {
            self.band(src, stride, order, ys, uv, 0);
            return;
        }
        std::thread::scope(|s| {
            for (k, (yb, cb)) in ys
                .chunks_mut(per * 2 * w)
                .zip(uv.chunks_mut(per * w))
                .enumerate()
            {
                s.spawn(move || self.band(src, stride, order, yb, cb, k * per));
            }
        });
    }

    /// Output row pairs from `first` on: their Y rows into `ys`, their CbCr rows into `uv`.
    fn band(
        &self,
        src: &[u8],
        stride: usize,
        order: Order,
        ys: &mut [u8],
        uv: &mut [u8],
        first: usize,
    ) {
        let w = self.dst.0 as usize;
        let [ri, gi, bi] = order.rgb();
        let mut rows: [Vec<Rgb>; 2] = [vec![[0; 3]; w], vec![[0; 3]; w]];
        for (p, (yy, cc)) in ys.chunks_mut(2 * w).zip(uv.chunks_mut(w)).enumerate() {
            let pair = first + p;
            for (half, row) in rows.iter_mut().enumerate() {
                let ty = self.ys[pair * 2 + half];
                let (r0, r1) = (&src[ty.a * stride..], &src[ty.b * stride..]);
                for (px, tx) in row.iter_mut().zip(&self.xs) {
                    let (a, b) = (tx.a * 4, tx.b * 4);
                    for (c, i) in px.iter_mut().zip([ri, gi, bi]) {
                        let top = r0[a + i] as i32 * (256 - tx.f) + r0[b + i] as i32 * tx.f;
                        let bot = r1[a + i] as i32 * (256 - tx.f) + r1[b + i] as i32 * tx.f;
                        *c = (top * (256 - ty.f) + bot * ty.f + 128) >> 8;
                    }
                }
            }
            let (y0, y1) = yy.split_at_mut(w);
            for (out, row) in [y0, y1].into_iter().zip(&rows) {
                for (o, c) in out.iter_mut().zip(row) {
                    *o = dot(&Y, c, 16);
                }
            }
            for (x, o) in cc.chunks_exact_mut(2).enumerate() {
                let mut m = [0i32; 3];
                for row in &rows {
                    for c in &row[2 * x..2 * x + 2] {
                        for k in 0..3 {
                            m[k] += c[k];
                        }
                    }
                }
                let m = m.map(|v| (v + 2) >> 2);
                o[0] = dot(&CB, &m, 128);
                o[1] = dot(&CR, &m, 128);
            }
        }
    }
}

/// The frame a picture of `pic` is drawn into for a window of `window`: the window's aspect, as small as holds the
/// picture whole (even sizes). The swap chain stretches it over the window, so the picture keeps its aspect with
/// black around it.
pub fn cover(pic: (u32, u32), window: (u32, u32)) -> (u32, u32) {
    let even = |v: u64| ((v.max(2) + 1) & !1) as u32;
    let (pw, ph) = (pic.0 as u64, pic.1 as u64);
    let (ww, wh) = (window.0 as u64, window.1 as u64);
    if ww == 0 || wh == 0 {
        return (even(pw), even(ph));
    }
    if pw * wh >= ph * ww {
        (even(pw), even((pw * wh).div_ceil(ww).max(ph)))
    } else {
        (even((ph * ww).div_ceil(wh).max(pw)), even(ph))
    }
}

// Limited-range BT.709 back to full-range RGB: Y over 255/219, Cr into red and Cb into blue by 2(1-K)*255/224, green
// the rest.
const YR: i32 = q(255.0 / 219.0);
const CR_R: i32 = q(2.0 * (1.0 - KR) / CS);
const CB_B: i32 = q(2.0 * (1.0 - KB) / CS);
const CB_G: i32 = q(KB / KG * 2.0 * (1.0 - KB) / CS);
const CR_G: i32 = q(KR / KG * 2.0 * (1.0 - KR) / CS);
const BACK: i32 = 1 << (COEF_BITS - 1);

fn clamp8(v: i32) -> u8 {
    ((v + BACK) >> COEF_BITS).clamp(0, 255) as u8
}

/// The NV12 picture of `pic` (a Y plane and an interleaved CbCr plane, each with its pitch) as BGRA (full-range RGB,
/// alpha 255) into `out`, a frame of `frame` (at least the picture's size) whose rows are `pitch` bytes apart: the
/// picture in its middle, the rest black. Large frames are drawn in bands, one thread each.
pub fn to_bgra(
    y: (&[u8], usize),
    uv: (&[u8], usize),
    pic: (u32, u32),
    out: &mut [u8],
    pitch: usize,
    frame: (u32, u32),
) {
    assert!(
        frame.0 >= pic.0 && frame.1 >= pic.1,
        "a frame smaller than its picture"
    );
    assert!(
        out.len() >= pitch * (frame.1 as usize - 1) + frame.0 as usize * 4,
        "a frame buffer too small"
    );
    let fh = frame.1 as usize;
    let threads = if frame.0 as usize * fh < ONE_THREAD {
        1
    } else {
        std::thread::available_parallelism().map_or(1, |n| n.get().min(8))
    };
    let per = fh.div_ceil(threads).max(1);
    let out = &mut out[..pitch * (fh - 1) + frame.0 as usize * 4];
    if threads == 1 {
        bgra_rows(y, uv, pic, out, pitch, frame, 0);
        return;
    }
    std::thread::scope(|s| {
        for (k, band) in out.chunks_mut(per * pitch).enumerate() {
            s.spawn(move || bgra_rows(y, uv, pic, band, pitch, frame, k * per));
        }
    });
}

/// Frame rows from `first` on, into `out`.
fn bgra_rows(
    (ys, yp): (&[u8], usize),
    (uvs, uvp): (&[u8], usize),
    (pw, ph): (u32, u32),
    out: &mut [u8],
    pitch: usize,
    (fw, fh): (u32, u32),
    first: usize,
) {
    let (pw, ph, fw, fh) = (pw as usize, ph as usize, fw as usize, fh as usize);
    let (ox, oy) = ((fw - pw) / 2, (fh - ph) / 2);
    const BLACK: [u8; 4] = [0, 0, 0, 255];
    for (k, row) in out.chunks_mut(pitch).enumerate() {
        let r = first + k;
        let row = &mut row[..fw * 4];
        if r < oy || r >= oy + ph {
            row.chunks_exact_mut(4)
                .for_each(|p| p.copy_from_slice(&BLACK));
            continue;
        }
        let py = r - oy;
        let (yrow, crow) = (&ys[py * yp..], &uvs[(py / 2) * uvp..]);
        let (left, rest) = row.split_at_mut(ox * 4);
        let (mid, right) = rest.split_at_mut(pw * 4);
        left.chunks_exact_mut(4)
            .for_each(|p| p.copy_from_slice(&BLACK));
        right
            .chunks_exact_mut(4)
            .for_each(|p| p.copy_from_slice(&BLACK));
        for (x, p) in mid.chunks_exact_mut(4).enumerate() {
            let l = (yrow[x] as i32 - 16) * YR;
            let cb = crow[x & !1] as i32 - 128;
            let cr = crow[(x & !1) + 1] as i32 - 128;
            p[0] = clamp8(l + CB_B * cb);
            p[1] = clamp8(l - CB_G * cb - CR_G * cr);
            p[2] = clamp8(l + CR_R * cr);
            p[3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture of `w`x`h` in `order`, each pixel `rgb(x, y)`, its rows `pad` bytes longer than the pixels.
    fn picture(
        (w, h): (u32, u32),
        order: Order,
        pad: usize,
        rgb: impl Fn(u32, u32) -> [u8; 3],
    ) -> (Vec<u8>, usize) {
        let stride = w as usize * 4 + pad;
        let mut p = vec![0xEEu8; stride * h as usize];
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = rgb(x, y);
                let px = match order {
                    Order::Bgra => [b, g, r, 255],
                    Order::Rgba => [r, g, b, 255],
                };
                let i = y as usize * stride + x as usize * 4;
                p[i..i + 4].copy_from_slice(&px);
            }
        }
        (p, stride)
    }

    fn nv12(src: (u32, u32), dst: (u32, u32), pic: &(Vec<u8>, usize), order: Order) -> Vec<u8> {
        let mut out = vec![0u8; len(dst.0, dst.1)];
        ToNv12::new(src, dst).convert(&pic.0, pic.1, order, &mut out);
        out
    }

    /// One colour over a 2x2 picture: its Y, Cb and Cr as BT.709 limited range has them.
    fn ycbcr(rgb: [u8; 3], order: Order) -> [u8; 3] {
        let out = nv12(
            (2, 2),
            (2, 2),
            &picture((2, 2), order, 0, |_, _| rgb),
            order,
        );
        assert_eq!(out.len(), 6);
        assert!(out[..4].iter().all(|&y| y == out[0]), "{out:?}");
        [out[0], out[4], out[5]]
    }

    #[test]
    fn colours_come_out_as_bt709_limited_range() {
        // The video processor's (and every BT.709 table's) values.
        let cases = [
            ([0, 0, 0], [16, 128, 128]),
            ([255, 255, 255], [235, 128, 128]),
            ([255, 0, 0], [63, 102, 240]),
            ([0, 255, 0], [173, 42, 26]),
            ([0, 0, 255], [32, 240, 118]),
            ([128, 128, 128], [126, 128, 128]),
        ];
        for (rgb, want) in cases {
            assert_eq!(ycbcr(rgb, Order::Bgra), want, "BGRA {rgb:?}");
            assert_eq!(ycbcr(rgb, Order::Rgba), want, "RGBA {rgb:?}");
        }
    }

    #[test]
    fn a_chroma_sample_is_the_mean_of_its_four_pixels() {
        // Top row red, bottom row blue: each pixel's Y its own, the one Cb/Cr the mean of red's and blue's.
        let pic = picture((2, 2), Order::Bgra, 0, |_, y| {
            if y == 0 {
                [255, 0, 0]
            } else {
                [0, 0, 255]
            }
        });
        let out = nv12((2, 2), (2, 2), &pic, Order::Bgra);
        assert_eq!(&out[..4], &[63, 63, 32, 32]);
        assert_eq!(&out[4..], &[171, 179]); // (102+240)/2, (240+118)/2
    }

    #[test]
    fn rows_are_read_at_their_stride() {
        let pic = picture((4, 2), Order::Bgra, 12, |x, _| {
            if x < 2 {
                [255, 255, 255]
            } else {
                [0, 0, 0]
            }
        });
        let out = nv12((4, 2), (4, 2), &pic, Order::Bgra);
        assert_eq!(&out[..8], &[235, 235, 16, 16, 235, 235, 16, 16]);
        assert_eq!(&out[8..], &[128, 128, 128, 128]);
    }

    #[test]
    fn a_larger_picture_is_scaled_down_over_the_whole_frame() {
        // 8x4, white left half and black right half, into 4x2: still half and half, the edge not smeared.
        let pic = picture((8, 4), Order::Bgra, 0, |x, _| {
            if x < 4 {
                [255, 255, 255]
            } else {
                [0, 0, 0]
            }
        });
        let out = nv12((8, 4), (4, 2), &pic, Order::Bgra);
        assert_eq!(&out[..8], &[235, 235, 16, 16, 235, 235, 16, 16]);
        // A 4x4 checker of 2x2 squares into 2x2: one pixel a square.
        let small = nv12(
            (4, 4),
            (2, 2),
            &picture((4, 4), Order::Bgra, 0, |x, y| {
                let q = (x / 2 + y / 2) % 2 == 0;
                if q {
                    [255, 255, 255]
                } else {
                    [0, 0, 0]
                }
            }),
            Order::Bgra,
        );
        assert_eq!(&small[..4], &[235, 16, 16, 235]);
    }

    #[test]
    fn a_smaller_picture_is_scaled_up_and_keeps_its_colour() {
        let pic = picture((2, 2), Order::Rgba, 4, |_, _| [255, 0, 0]);
        let out = nv12((2, 2), (6, 4), &pic, Order::Rgba);
        assert_eq!(out.len(), 6 * 4 * 3 / 2);
        assert!(out[..24].iter().all(|&y| y == 63), "{out:?}");
        assert!(out[24..].chunks(2).all(|c| c == [102, 240]), "{out:?}");
    }

    #[test]
    fn a_gradient_is_interpolated_between_pixel_centres() {
        // 2 pixels, black and white, to 4: the outer two keep their colour, the inner two lie between.
        let pic = picture((2, 2), Order::Bgra, 0, |x, _| {
            if x == 0 {
                [0, 0, 0]
            } else {
                [255, 255, 255]
            }
        });
        let out = nv12((2, 2), (4, 2), &pic, Order::Bgra);
        let row = &out[..4];
        assert_eq!(row[0], 16);
        assert_eq!(row[3], 235);
        assert!(row[1] > 16 && row[1] < row[2] && row[2] < 235, "{row:?}");
    }

    #[test]
    fn a_large_frame_drawn_in_bands_is_the_frame_drawn_whole() {
        let pic = picture((1920, 1080), Order::Bgra, 64, |x, y| {
            [(x % 251) as u8, (y % 241) as u8, ((x + y) % 256) as u8]
        });
        let c = ToNv12::new((1920, 1080), (1280, 720));
        let mut banded = vec![0u8; len(1280, 720)];
        c.convert(&pic.0, pic.1, Order::Bgra, &mut banded);
        let mut whole = vec![0u8; len(1280, 720)];
        let (ys, uv) = whole.split_at_mut(1280 * 720);
        c.band(&pic.0, pic.1, Order::Bgra, ys, uv, 0);
        assert!(banded == whole, "the bands differ from the whole");
    }

    #[test]
    fn black_is_black_and_the_length_is_one_and_a_half_planes() {
        assert_eq!(len(1280, 720), 1280 * 720 * 3 / 2);
        let b = black(4, 2);
        assert_eq!(b, vec![16, 16, 16, 16, 16, 16, 16, 16, 128, 128, 128, 128]);
    }

    #[test]
    fn luch_convert_cpu_asks_for_the_processor() {
        assert!(forced_cpu(Some("cpu")));
        assert!(forced_cpu(Some(" CPU ")));
        assert!(!forced_cpu(Some("gpu")));
        assert!(!forced_cpu(Some("")));
        assert!(!forced_cpu(None));
    }

    /// One colour through NV12 and back.
    fn round_trip(rgb: [u8; 3]) -> [u8; 3] {
        let pic = picture((2, 2), Order::Bgra, 0, |_, _| rgb);
        let n = nv12((2, 2), (2, 2), &pic, Order::Bgra);
        let mut out = vec![0u8; 2 * 2 * 4];
        to_bgra((&n[..4], 2), (&n[4..], 2), (2, 2), &mut out, 8, (2, 2));
        assert!(out.chunks(4).all(|p| p == &out[..4]), "{out:?}");
        assert_eq!(out[3], 255);
        [out[2], out[1], out[0]]
    }

    #[test]
    fn nv12_comes_back_as_the_colours_it_was_made_of() {
        assert_eq!(round_trip([0, 0, 0]), [0, 0, 0]);
        assert_eq!(round_trip([255, 255, 255]), [255, 255, 255]);
        for rgb in [
            [255, 0, 0],
            [0, 255, 0],
            [0, 0, 255],
            [128, 128, 128],
            [200, 100, 50],
            [10, 220, 180],
        ] {
            let back = round_trip(rgb);
            for k in 0..3 {
                assert!(
                    (back[k] as i32 - rgb[k] as i32).abs() <= 2,
                    "{rgb:?} came back as {back:?}"
                );
            }
        }
    }

    #[test]
    fn values_past_the_limited_range_are_clamped() {
        // Cb and Cr 0 under Y 0 and Y 255: red and blue go below 0 under the dark pixel, green above 255 under the
        // light one; none wraps around.
        let y = [0u8, 255, 0, 255];
        let uv = [0u8, 0];
        let mut out = vec![7u8; 16];
        to_bgra((&y, 2), (&uv, 2), (2, 2), &mut out, 8, (2, 2));
        let (dark, light) = (&out[..4], &out[4..8]);
        assert_eq!((dark[0], dark[2], dark[3]), (0, 0, 255), "{dark:?}");
        assert!((76..=78).contains(&dark[1]), "{dark:?}");
        assert_eq!(light[1], 255, "{light:?}");
        assert!(
            (7..=9).contains(&light[0]) && (48..=50).contains(&light[2]),
            "{light:?}"
        );
    }

    #[test]
    fn the_picture_sits_in_the_middle_of_its_frame_black_around() {
        // A 2x2 white picture in a 6x4 frame whose rows have 8 bytes of padding.
        let y = [235u8; 4];
        let uv = [128u8, 128];
        let pitch = 6 * 4 + 8;
        let mut out = vec![9u8; pitch * 4];
        to_bgra((&y, 2), (&uv, 2), (2, 2), &mut out, pitch, (6, 4));
        for row in 0..4 {
            for x in 0..6 {
                let px = &out[row * pitch + x * 4..row * pitch + x * 4 + 4];
                let inside = (2..4).contains(&x) && (1..3).contains(&row);
                let want = if inside {
                    [255, 255, 255, 255]
                } else {
                    [0, 0, 0, 255]
                };
                assert_eq!(px, want, "({x}, {row})");
            }
            assert!(out[row * pitch + 24..row * pitch + pitch]
                .iter()
                .all(|&b| b == 9));
        }
    }

    #[test]
    fn a_large_picture_drawn_in_bands_is_drawn_whole() {
        let (w, h) = (1920u32, 1080u32);
        let pic = picture((w, h), Order::Bgra, 0, |x, y| {
            [
                (x / 8 % 256) as u8,
                (y / 5 % 256) as u8,
                ((x + y) / 12 % 256) as u8,
            ]
        });
        let n = nv12((w, h), (w, h), &pic, Order::Bgra);
        let (ys, uv) = n.split_at(1920 * 1080);
        let frame = cover((w, h), (2560, 1600));
        let pitch = frame.0 as usize * 4;
        let mut out = vec![0u8; pitch * frame.1 as usize];
        to_bgra((ys, 1920), (uv, 1920), (w, h), &mut out, pitch, frame);
        // Every pixel of the picture within a few steps of what it was made of (its chroma shared by four).
        let top = (frame.1 - h) as usize / 2;
        for (yy, xx) in [(0usize, 0usize), (1, 1), (539, 960), (1079, 1919), (700, 3)] {
            let o = (top + yy) * pitch + xx * 4;
            let i = yy * pic.1 + xx * 4;
            let (got, was) = (&out[o..o + 3], &pic.0[i..i + 3]);
            let close = got
                .iter()
                .zip(was)
                .all(|(a, b)| (*a as i32 - *b as i32).abs() <= 3);
            assert!(close, "({xx}, {yy}): {got:?} against {was:?}");
        }
        assert_eq!(&out[..4], &[0, 0, 0, 255], "black above the picture");
        let mut whole = vec![0u8; out.len()];
        bgra_rows((ys, 1920), (uv, 1920), (w, h), &mut whole, pitch, frame, 0);
        assert!(out == whole, "the bands differ from the whole");
    }

    #[test]
    fn the_frame_has_the_windows_aspect_and_holds_the_picture() {
        assert_eq!(cover((1920, 1080), (3840, 2160)), (1920, 1080));
        assert_eq!(cover((1920, 1080), (1280, 720)), (1920, 1080));
        // A taller window: bars above and below.
        assert_eq!(cover((1920, 1080), (1920, 1200)), (1920, 1200));
        // A wider one: bars at the sides.
        assert_eq!(cover((1920, 1080), (2560, 1080)), (2560, 1080));
        // A portrait picture in a landscape window.
        assert_eq!(cover((1080, 1920), (1920, 1080)), (3414, 1920));
        // Odd sizes made even, a window of nothing kept at the picture's.
        let (w, h) = cover((1279, 719), (1000, 333));
        assert!(w % 2 == 0 && h % 2 == 0 && w >= 1279 && h >= 719, "{w}x{h}");
        assert_eq!(cover((640, 360), (0, 0)), (640, 360));
    }
}
