//! H.264, HEVC and AV1 decoding for the receiver, with nothing for the person to install: FFmpeg's decoders, built
//! into luch-win.exe (ffmpeg/build.sh, ffdec.c), drive the graphics card's own video decoder through D3D11VA on the
//! presenter's device, so the picture comes out as a slice of a D3D11 texture array that view.rs draws without a copy.
//! What the card cannot decode goes to the processor (FFmpeg's H.264 and HEVC, dav1d for AV1) and is copied into a
//! texture of the same kind. A device with no video interfaces (no graphics driver, WARP) has neither the card's
//! decoder nor FFmpeg's D3D11VA device: there the processor decodes and the picture stays in memory (`in_memory`),
//! for view.rs to draw on the processor.
//!
//! What the card decodes is read from it (its D3D11 video decoder profiles), so the welcome's `hw.video` says exactly
//! that. One access unit in, its picture out: no reordering delay (Luch streams have no B-frames), one decoder thread
//! for the card.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};

use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_FORMAT_P010};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;

use crate::codec::{Codec, HwDecoder};

#[repr(C)]
struct LuchDec {
    _opaque: [u8; 0],
}

extern "C" {
    fn luch_dec_open(
        codec: c_int,
        hw: c_int,
        dev: *mut c_void,
        err: *mut c_char,
        len: c_int,
    ) -> *mut LuchDec;
    fn luch_dec_name(d: *mut LuchDec) -> *const c_char;
    fn luch_dec_hw(d: *mut LuchDec) -> c_int;
    fn luch_dec_held(d: *mut LuchDec) -> i64;
    fn luch_dec_send(
        d: *mut LuchDec,
        data: *const u8,
        len: c_int,
        idr: c_int,
        err: *mut c_char,
        errlen: c_int,
    ) -> c_int;
    fn luch_dec_receive(
        d: *mut LuchDec,
        keep: *mut *mut c_void,
        tex: *mut *mut c_void,
        slice: *mut c_uint,
        w: *mut c_int,
        h: *mut c_int,
        err: *mut c_char,
        errlen: c_int,
    ) -> c_int;
    fn luch_frame_planes(
        keep: *mut c_void,
        y: *mut *const u8,
        ypitch: *mut c_int,
        uv: *mut *const u8,
        uvpitch: *mut c_int,
    ) -> c_int;
    fn luch_frame_free(keep: *mut c_void);
    fn luch_dec_close(d: *mut LuchDec);
}

/// FFmpeg's AVERROR(EAGAIN) on Windows (EAGAIN is 11).
const EAGAIN: c_int = -11;

fn number(c: Codec) -> c_int {
    match c {
        Codec::Avc => 0,
        Codec::Hevc => 1,
        Codec::Av1 => 2,
    }
}

/// The FFmpeg frame that keeps a picture's texture from being reused while it is drawn.
struct Keep(*mut c_void);

impl Drop for Keep {
    fn drop(&mut self) {
        // SAFETY: a frame luch_dec_receive gave, freed once.
        unsafe { luch_frame_free(self.0) }
    }
}

// SAFETY: an AVFrame reference, used and freed on the video thread that made it; moved, never shared.
unsafe impl Send for Keep {}

/// A decoded picture: the texture (a slice of the decoder's array) and the frame that keeps it from being reused.
pub struct Picture {
    /// None for a picture in memory (`planes`): a device without a video processor.
    pub texture: Option<ID3D11Texture2D>,
    pub slice: u32,
    /// The part of the texture that is picture (decoders round 1080 up to 1088).
    pub width: u32,
    pub height: u32,
    _keep: Keep,
}

/// The card's D3D11 video decoder profile for each codec, as FFmpeg's D3D11VA hwaccels ask for them (8-bit 4:2:0).
fn profile(c: Codec) -> windows::core::GUID {
    match c {
        Codec::Avc => D3D11_DECODER_PROFILE_H264_VLD_NOFGT,
        Codec::Hevc => D3D11_DECODER_PROFILE_HEVC_VLD_MAIN,
        Codec::Av1 => D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0,
    }
}

/// The adapter's name.
fn adapter_name(dev: &ID3D11Device) -> String {
    // SAFETY: COM calls on a valid device; the description is an owned value.
    unsafe {
        dev.cast::<IDXGIDevice>()
            .and_then(|d| d.GetAdapter())
            .and_then(|a| a.GetDesc())
            .map(|d| {
                let n = &d.Description;
                String::from_utf16_lossy(&n[..n.iter().position(|&c| c == 0).unwrap_or(n.len())])
            })
            .unwrap_or_default()
    }
}

/// What the card of `dev` decodes, and up to what size.
pub fn hardware(dev: &ID3D11Device) -> Vec<HwDecoder> {
    let Ok(vdev) = dev.cast::<ID3D11VideoDevice>() else {
        return Vec::new();
    };
    let name = format!("D3D11VA {}", adapter_name(dev));
    // SAFETY: COM calls on a valid video device with local descriptors.
    unsafe {
        let profiles: Vec<_> = (0..vdev.GetVideoDecoderProfileCount())
            .filter_map(|i| vdev.GetVideoDecoderProfile(i).ok())
            .collect();
        [Codec::Avc, Codec::Hevc, Codec::Av1]
            .into_iter()
            .filter_map(|c| {
                let p = profile(c);
                if !profiles.contains(&p)
                    || !vdev
                        .CheckVideoDecoderFormat(&p, DXGI_FORMAT_NV12)
                        .is_ok_and(|b| b.as_bool())
                {
                    return None;
                }
                let max = [(7680, 4320), (4096, 2304), (3840, 2160), (1920, 1080)]
                    .into_iter()
                    .find(|&(w, h)| {
                        let desc = D3D11_VIDEO_DECODER_DESC {
                            Guid: p,
                            SampleWidth: w,
                            SampleHeight: h,
                            OutputFormat: DXGI_FORMAT_NV12,
                        };
                        vdev.GetVideoDecoderConfigCount(&desc).is_ok_and(|n| n > 0)
                    })?;
                let ten_bit = match c {
                    Codec::Avc => false,
                    Codec::Hevc => profiles.contains(&D3D11_DECODER_PROFILE_HEVC_VLD_MAIN10),
                    Codec::Av1 => vdev
                        .CheckVideoDecoderFormat(&p, DXGI_FORMAT_P010)
                        .is_ok_and(|b| b.as_bool()),
                };
                Some(HwDecoder {
                    codec: c,
                    decoder: name.clone(),
                    max,
                    ten_bit,
                })
            })
            .collect()
    }
}

/// The device the receiver decodes and draws on: the default adapter's (the one driving the main monitor), with video
/// support, protected for the decoder's use.
pub fn device() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut dev = None;
    let mut ctx = None;
    // SAFETY: out-pointers to locals.
    unsafe {
        let make = |flags, dev: &mut _, ctx: &mut _| {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(dev),
                None,
                Some(ctx),
            )
        };
        // A driver older than WDDM 1.2 refuses a device with video support: one without, drawn on the processor.
        make(
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            &mut dev,
            &mut ctx,
        )
        .or_else(|_| make(D3D11_CREATE_DEVICE_BGRA_SUPPORT, &mut dev, &mut ctx))?;
        let dev: ID3D11Device = dev.unwrap();
        let _ = dev
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true);
        Ok((dev, ctx.unwrap()))
    }
}

/// Whether pictures decoded for `dev` stay in memory and are drawn on the processor: a device without the video
/// interfaces (no graphics driver, WARP), on which neither FFmpeg's D3D11VA device nor the video processor can be made;
/// or `LUCH_CONVERT=cpu`, to test that path on any PC.
pub fn in_memory(dev: &ID3D11Device) -> bool {
    crate::nv12::forced_cpu(std::env::var(crate::nv12::ENV).ok().as_deref())
        || dev.cast::<ID3D11VideoDevice>().is_err()
        // SAFETY: a valid device; its immediate context is an owned reference.
        || unsafe { dev.GetImmediateContext() }.is_ok_and(|c| c.cast::<ID3D11VideoContext>().is_err())
}

/// What this PC decodes: on the card (the presenter's device), and the codecs the processor decodes when the card
/// cannot (every one of them, with FFmpeg and dav1d built in).
pub fn available() -> (Vec<HwDecoder>, Vec<Codec>) {
    let hw = device().map(|(d, _)| hardware(&d)).unwrap_or_default();
    (hw, vec![Codec::Avc, Codec::Hevc, Codec::Av1])
}

fn text(buf: &[c_char]) -> String {
    // SAFETY: the C side always ends the message with a NUL inside the buffer.
    unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

pub struct Decoder {
    raw: *mut LuchDec,
    name: String,
    /// Its pictures stay in memory: the device has no video processor to draw a texture with (`in_memory`).
    memory: bool,
    /// Pictures held back already said.
    held_said: bool,
}

// SAFETY: the decoder is made and used on the session's video thread only; it is moved there, never shared.
unsafe impl Send for Decoder {}

impl Decoder {
    /// A decoder for `mime` on `dev`: the card's when it has one for the codec, else the processor's.
    pub fn new(dev: &ID3D11Device, mime: &str, _width: u32, _height: u32) -> Result<Self, String> {
        let codec = Codec::from_mime(mime).ok_or_else(|| format!("no decoder for {mime}"))?;
        // LUCH_DECODE=processor: never the card (a driver whose decoder misbehaves, or to try the processor's path).
        let forced = std::env::var("LUCH_DECODE").as_deref() == Ok("processor");
        let memory = in_memory(dev);
        let on_card = !forced && !memory && hardware(dev).iter().any(|d| d.codec == codec);
        let mut why = Vec::new();
        if memory {
            why.push(
                "no video processor on this device (or LUCH_CONVERT=cpu): pictures kept in memory"
                    .to_string(),
            );
        }
        for hw in [true, false] {
            if hw && !on_card {
                why.push(if forced {
                    "LUCH_DECODE=processor".to_string()
                } else {
                    format!("the card has no {} decoder", codec.label())
                });
                continue;
            }
            let mut err = [0 as c_char; 256];
            // SAFETY: a valid device pointer (FFmpeg takes its own reference), a local error buffer.
            let raw = unsafe {
                luch_dec_open(
                    number(codec),
                    hw as c_int,
                    if memory {
                        std::ptr::null_mut()
                    } else {
                        dev.as_raw()
                    },
                    err.as_mut_ptr(),
                    err.len() as c_int,
                )
            };
            if raw.is_null() {
                why.push(text(&err));
                continue;
            }
            // SAFETY: a valid decoder; the name is a NUL-terminated string inside it.
            let name = unsafe { CStr::from_ptr(luch_dec_name(raw)) }
                .to_string_lossy()
                .into_owned();
            if !why.is_empty() {
                eprintln!("[luch-win] {}: {}", name, why.join("; "));
            }
            return Ok(Decoder {
                raw,
                name,
                memory,
                held_said: false,
            });
        }
        Err(why.join("; "))
    }

    /// The decoder's name, and where it decodes now (a stream the card cannot take goes to the processor).
    pub fn name(&self) -> String {
        // SAFETY: a valid decoder.
        let hw = unsafe { luch_dec_hw(self.raw) } != 0;
        if self.name.contains("D3D11VA") && !hw {
            self.name.replace("D3D11VA", "processor")
        } else {
            self.name.clone()
        }
    }

    /// One access unit in; the newest picture it gave, if any.
    pub fn decode(&mut self, au: &[u8], idr: bool) -> Result<Option<Picture>, String> {
        let mut err = [0 as c_char; 256];
        let send = |raw, err: &mut [c_char]| {
            // SAFETY: a valid decoder; `au` lives through the call (the C side copies it).
            unsafe {
                luch_dec_send(
                    raw,
                    au.as_ptr(),
                    au.len() as c_int,
                    idr as c_int,
                    err.as_mut_ptr(),
                    err.len() as c_int,
                )
            }
        };
        let mut newest = None;
        match send(self.raw, &mut err) {
            0 => {}
            EAGAIN => {
                // Pictures still inside: take them, then the access unit goes in.
                newest = self.drain()?;
                if send(self.raw, &mut err) != 0 {
                    return Err(text(&err));
                }
            }
            _ => return Err(text(&err)),
        }
        let p = self.drain()?.or(newest);
        // SAFETY: a valid decoder.
        let held = unsafe { luch_dec_held(self.raw) };
        if held > 0 && !self.held_said && p.is_none() {
            // A stream whose parameter sets allow reordering: FFmpeg's HEVC decoder then holds pictures back.
            self.held_said = true;
            eprintln!("[luch-win] the decoder holds {held} picture(s) back");
        }
        Ok(p)
    }

    /// Every picture the decoder has ready; the newest is kept ("of the frames decoded at once only the newest is
    /// drawn", PROTOCOL.md 4).
    fn drain(&mut self) -> Result<Option<Picture>, String> {
        let mut newest = None;
        loop {
            let mut err = [0 as c_char; 256];
            let (mut keep, mut tex) = (std::ptr::null_mut(), std::ptr::null_mut());
            let (mut slice, mut w, mut h) = (0, 0, 0);
            // SAFETY: a valid decoder and local out-pointers.
            let r = unsafe {
                luch_dec_receive(
                    self.raw,
                    &mut keep,
                    &mut tex,
                    &mut slice,
                    &mut w,
                    &mut h,
                    err.as_mut_ptr(),
                    err.len() as c_int,
                )
            };
            match r {
                0 => return Ok(newest),
                1 => {
                    let keep = Keep(keep);
                    // SAFETY: the frame's texture, valid while `keep` lives; cloned, so the Picture holds its own
                    // reference. None: a picture in memory (`planes`).
                    let texture = unsafe { ID3D11Texture2D::from_raw_borrowed(&tex) }.cloned();
                    if texture.is_none() && !self.memory {
                        return Err("a picture without a texture".into());
                    }
                    newest = Some(Picture {
                        texture,
                        slice,
                        width: w.max(1) as u32,
                        height: h.max(1) as u32,
                        _keep: keep,
                    });
                }
                _ => return Err(text(&err)),
            }
        }
    }
}

/// A plane of a picture in memory, and its pitch.
pub type Plane<'a> = (&'a [u8], usize);

impl Picture {
    /// A picture in memory: its Y plane and its interleaved CbCr plane.
    pub fn planes(&self) -> Option<(Plane<'_>, Plane<'_>)> {
        if self.texture.is_some() {
            return None;
        }
        let (mut y, mut uv) = (std::ptr::null(), std::ptr::null());
        let (mut yp, mut uvp) = (0, 0);
        // SAFETY: the frame `_keep` holds, alive as long as `self`; its planes are `height` and `height / 2` rows
        // (rounded up) of their pitch, read no further than their last row's pixels.
        unsafe {
            if luch_frame_planes(self._keep.0, &mut y, &mut yp, &mut uv, &mut uvp) != 0
                || yp <= 0
                || uvp <= 0
            {
                return None;
            }
            let (yp, uvp) = (yp as usize, uvp as usize);
            let (w, h) = (self.width as usize, self.height as usize);
            let ch = h.div_ceil(2);
            Some((
                (std::slice::from_raw_parts(y, yp * (h - 1) + w), yp),
                (
                    std::slice::from_raw_parts(uv, uvp * (ch - 1) + w.div_ceil(2) * 2),
                    uvp,
                ),
            ))
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: a valid decoder, closed once, after its pictures (they hold their own references).
        unsafe { luch_dec_close(self.raw) }
    }
}
