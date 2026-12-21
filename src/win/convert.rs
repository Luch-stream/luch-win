//! BGRA to NV12 (BT.709, limited range) and scaling on the GPU with the D3D11 video processor, the fixed-function
//! block next to the encoder. Sunshine draws the same with two pixel shaders (display_vram.cpp:513-556); the video
//! processor needs no shader code and every vendor has it. Same job as luch-kms's two GLES passes.
//!
//! A device without the video processor (no graphics driver: "Microsoft Basic Display Adapter", a virtual machine,
//! Windows' WARP renderer; its ID3D11VideoDevice is refused) gets the encoder's picture drawn on the processor
//! instead (`Nv12Input::Cpu`, nv12.rs): the capture copied to a texture the processor reads, converted and scaled
//! there, and handed to the encoder from memory. `LUCH_CONVERT=cpu` takes that path on any PC, for a test.

use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU8, Ordering};

use windows::core::Interface;
use windows::Win32::Foundation::{E_INVALIDARG, RECT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM, DXGI_FORMAT_NV12,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};

use crate::nv12::{self, Order, ToNv12};
use crate::quality::fit_rect;

pub struct Converter {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    venum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    /// The encoder's input picture, NV12 at the session size.
    pub nv12: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
    /// One input view per pool texture, made once.
    in_views: HashMap<usize, ID3D11VideoProcessorInputView>,
    /// The sizes it was made for (its source rectangle is the whole input), said in a failure's report.
    sizes: ((u32, u32), (u32, u32)),
}

impl Converter {
    pub fn new(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        input: (u32, u32),
        output: (u32, u32),
        fps: u32,
    ) -> windows::core::Result<Self> {
        Self::make(dev, ctx, input, output, fps, DXGI_FORMAT_NV12, false)
    }

    /// A BGRA picture of any size scaled into a BGRA one of `output`, its aspect kept, black around it: a window
    /// whose size changed during the session, drawn into the session's fixed frame (wgc.rs).
    pub fn fit_bgra(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        input: (u32, u32),
        output: (u32, u32),
    ) -> windows::core::Result<Self> {
        Self::make(
            dev,
            ctx,
            input,
            output,
            60,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            true,
        )
    }

    fn make(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        input: (u32, u32),
        output: (u32, u32),
        fps: u32,
        format: DXGI_FORMAT,
        fit: bool,
    ) -> windows::core::Result<Self> {
        let nv12_out = format == DXGI_FORMAT_NV12;
        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input.0,
            InputHeight: input.1,
            OutputFrameRate: rate,
            OutputWidth: output.0,
            OutputHeight: output.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        // SAFETY: COM calls on valid interfaces with valid descriptors and out-pointers.
        unsafe {
            let vdev: ID3D11VideoDevice = dev.cast()?;
            let vctx: ID3D11VideoContext = ctx.cast()?;
            let venum = vdev.CreateVideoProcessorEnumerator(&content)?;
            let vp = vdev.CreateVideoProcessor(&venum, 0)?;
            if let Ok(v1) = vctx.cast::<ID3D11VideoContext1>() {
                v1.VideoProcessorSetStreamColorSpace1(
                    &vp,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                v1.VideoProcessorSetOutputColorSpace1(
                    &vp,
                    if nv12_out {
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                    } else {
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                    },
                );
            }
            // The mirror letterboxes nothing and keeps the whole picture: source and destination are the full frames.
            // A fitted picture keeps its aspect, centred on black.
            let full = |(w, h): (u32, u32)| RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            };
            let dest = if fit {
                let (l, t, w, h) = fit_rect(input, output);
                RECT {
                    left: l as i32,
                    top: t as i32,
                    right: (l + w) as i32,
                    bottom: (t + h) as i32,
                }
            } else {
                full(output)
            };
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&full(input)));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dest));
            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&full(output)));
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            vctx.VideoProcessorSetOutputBackgroundColor(&vp, false, &black);
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);

            let desc = D3D11_TEXTURE2D_DESC {
                Width: output.0,
                Height: output.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: if nv12_out {
                    D3D11_BIND_RENDER_TARGET.0 as u32
                } else {
                    (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32
                },
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut nv12 = None;
            dev.CreateTexture2D(&desc, None, Some(&mut nv12))?;
            let nv12: ID3D11Texture2D = nv12.unwrap();
            let ov = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view = None;
            vdev.CreateVideoProcessorOutputView(&nv12, &venum, &ov, Some(&mut out_view))?;
            Ok(Converter {
                vdev,
                vctx,
                venum,
                vp,
                nv12,
                out_view: out_view.unwrap(),
                in_views: HashMap::new(),
                sizes: (input, output),
            })
        }
    }

    /// Draws `src` into `self.nv12`. The GPU runs it in order before the encoder reads the texture; no wait here.
    pub fn convert(&mut self, src: &ID3D11Texture2D) -> windows::core::Result<()> {
        let key = src.as_raw() as usize;
        if !self.in_views.contains_key(&key) {
            let iv = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut view = None;
            // SAFETY: valid interfaces, descriptor and out-pointer.
            unsafe {
                self.vdev
                    .CreateVideoProcessorInputView(src, &self.venum, &iv, Some(&mut view))
                    .map_err(|e| said_of(e, "the video processor's view of", src, self.sizes))?
            };
            self.in_views.insert(key, view.unwrap());
        }
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(self.in_views[&key].clone())),
            ..Default::default()
        };
        let streams = [stream];
        // SAFETY: valid interfaces; the stream's view reference is dropped by hand below.
        let r = unsafe {
            self.vctx
                .VideoProcessorBlt(&self.vp, &self.out_view, 0, &streams)
        };
        let [mut s] = streams;
        // SAFETY: taken once, the struct is not used again.
        unsafe { ManuallyDrop::drop(&mut s.pInputSurface) };
        r.map_err(|e| said_of(e, "the video processor drawing", src, self.sizes))
    }
}

/// `e` with the step that failed, the picture it was given (its size, DXGI format, bind and misc flags) and the sizes
/// the processor was made for, so a report says what the video processor would not take (LUCH-A6: "convert: The
/// parameter is incorrect" alone told nothing; a picture of another size than the input would be one cause).
fn said_of(
    e: windows::core::Error,
    step: &str,
    src: &ID3D11Texture2D,
    ((iw, ih), (ow, oh)): ((u32, u32), (u32, u32)),
) -> windows::core::Error {
    let mut d = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: a valid texture and a local out-value.
    unsafe { src.GetDesc(&mut d) };
    windows::core::Error::new(
        e.code(),
        format!(
            "{}; {step} a {}x{} picture in DXGI format {} (bind {:#x}, misc {:#x}), the processor made for \
             {iw}x{ih} into {ow}x{oh}",
            e.message(),
            d.Width,
            d.Height,
            d.Format.0,
            d.BindFlags,
            d.MiscFlags
        ),
    )
}

/// The encoder's NV12 picture: drawn by the video processor, or on the processor when the device has none.
pub enum Nv12Input {
    Gpu(Converter),
    Cpu(Cpu),
}

/// Where the encoder reads the converted picture.
pub enum Nv12<'a> {
    Texture(&'a ID3D11Texture2D),
    Memory(&'a [u8]),
}

/// BGRA to NV12 on the processor: the capture copied into a staging texture, read there and converted (nv12.rs).
pub struct Cpu {
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    input: (u32, u32),
    /// The texture the capture is copied to and read from, made for the capture's format.
    staging: Option<(DXGI_FORMAT, ID3D11Texture2D)>,
    scale: ToNv12,
    /// The NV12 picture, black until the first is drawn.
    out: Vec<u8>,
}

impl Cpu {
    pub fn new(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        input: (u32, u32),
        output: (u32, u32),
    ) -> Self {
        Cpu {
            dev: dev.clone(),
            ctx: ctx.clone(),
            input,
            staging: None,
            scale: ToNv12::new(input, output),
            out: nv12::black(output.0, output.1),
        }
    }

    /// `src` (8-bit BGRA, BGRX or RGBA, the capture's formats) read back and converted. Waits for the GPU's copy.
    pub fn convert(&mut self, src: &ID3D11Texture2D) -> windows::core::Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: a valid texture and a local out-value.
        unsafe { src.GetDesc(&mut desc) };
        let order = match desc.Format {
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8X8_UNORM => Order::Bgra,
            DXGI_FORMAT_R8G8B8A8_UNORM => Order::Rgba,
            f => {
                return Err(windows::core::Error::new(
                    E_INVALIDARG,
                    format!(
                        "a picture in DXGI format {} is not converted on the processor",
                        f.0
                    ),
                ))
            }
        };
        let (w, h) = self.input;
        if self.staging.as_ref().is_none_or(|s| s.0 != desc.Format) {
            let sd = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut t = None;
            // SAFETY: a complete description and a local out-pointer.
            unsafe { self.dev.CreateTexture2D(&sd, None, Some(&mut t))? };
            self.staging = Some((desc.Format, t.unwrap()));
        }
        let staging = &self.staging.as_ref().unwrap().1;
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w.min(desc.Width),
            bottom: h.min(desc.Height),
            back: 1,
        };
        // SAFETY: COM calls on textures of our device, the box inside both; the mapping is read within its rows
        // (the last row only as far as its pixels go) and unmapped before it is used again.
        unsafe {
            self.ctx
                .CopySubresourceRegion(staging, 0, 0, 0, 0, src, 0, Some(&region));
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let pitch = m.RowPitch as usize;
            let bytes = std::slice::from_raw_parts(
                m.pData as *const u8,
                pitch * (h as usize - 1) + w as usize * 4,
            );
            self.scale.convert(bytes, pitch, order, &mut self.out);
            self.ctx.Unmap(staging, 0);
        }
        Ok(())
    }
}

/// The converter said last in the log: 0 none yet, 1 the video processor, 2 the processor.
static SAID: AtomicU8 = AtomicU8::new(0);

impl Nv12Input {
    /// The video processor for `input` into `output`, or the processor's converter when it cannot be made (or
    /// LUCH_CONVERT=cpu). Which one is said in the log when it differs from the last one made; the video processor
    /// refused is also reported once (non-fatal), as an encoder's refusal is.
    pub fn new(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        input: (u32, u32),
        output: (u32, u32),
        fps: u32,
    ) -> Result<Self, String> {
        let forced = nv12::forced_cpu(std::env::var(nv12::ENV).ok().as_deref()) || forced_here();
        let refused = if forced {
            None
        } else {
            match Converter::new(dev, ctx, input, output, fps) {
                Ok(c) => {
                    if SAID.swap(1, Ordering::Relaxed) != 1 {
                        eprintln!(
                            "[luch-win] the picture converted to NV12 by the GPU's video processor"
                        );
                    }
                    return Ok(Nv12Input::Gpu(c));
                }
                Err(e) => Some(e),
            }
        };
        if SAID.swap(2, Ordering::Relaxed) != 2 {
            let t = match &refused {
                None => format!("{}=cpu: the picture converted to NV12 on the processor", nv12::ENV),
                Some(e) => format!(
                    "no video processor on this device ({e}): the picture converted to NV12 on the processor"
                ),
            };
            eprintln!("[luch-win] {t}");
            if refused.is_some() {
                crate::crash::warning("converter", &t);
            }
        }
        Ok(Nv12Input::Cpu(Cpu::new(dev, ctx, input, output)))
    }

    /// Draws `src` into the NV12 picture.
    pub fn convert(&mut self, src: &ID3D11Texture2D) -> windows::core::Result<()> {
        match self {
            Nv12Input::Gpu(c) => c.convert(src),
            Nv12Input::Cpu(c) => c.convert(src),
        }
    }

    /// The NV12 picture as last drawn (before the first: what the texture was made with, or black).
    pub fn picture(&self) -> Nv12<'_> {
        match self {
            Nv12Input::Gpu(c) => Nv12::Texture(&c.nv12),
            Nv12Input::Cpu(c) => Nv12::Memory(&c.out),
        }
    }

    pub fn on_cpu(&self) -> bool {
        matches!(self, Nv12Input::Cpu(_))
    }

    /// The same kind of converter for a new capture size: once on the processor, the show stays there (the video
    /// processor refused, or LUCH_CONVERT=cpu, is not asked again).
    pub fn resized(
        &self,
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        input: (u32, u32),
        output: (u32, u32),
        fps: u32,
    ) -> Result<Self, String> {
        match self {
            Nv12Input::Cpu(_) => Ok(Nv12Input::Cpu(Cpu::new(dev, ctx, input, output))),
            Nv12Input::Gpu(_) => Nv12Input::new(dev, ctx, input, output, fps),
        }
    }
}

#[cfg(test)]
fn forced_here() -> bool {
    FORCE_CPU.with(|f| f.get())
}

#[cfg(not(test))]
fn forced_here() -> bool {
    false
}

#[cfg(test)]
thread_local! {
    /// LUCH_CONVERT=cpu for the tests on this thread only (the environment is the whole process's).
    pub static FORCE_CPU: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA;

    /// A BGRA texture of `w`x`h`, each pixel `rgb(x, y)`.
    fn bgra(
        dev: &ID3D11Device,
        (w, h): (u32, u32),
        rgb: impl Fn(u32, u32) -> [u8; 3],
    ) -> ID3D11Texture2D {
        let mut px = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let [r, g, b] = rgb(x, y);
                px.extend_from_slice(&[b, g, r, 255]);
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: px.as_ptr() as *const _,
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        // SAFETY: a texture made on our device from a complete description and pixels that outlive the call.
        unsafe { dev.CreateTexture2D(&desc, Some(&data), Some(&mut tex)) }.unwrap();
        tex.unwrap()
    }

    /// The NV12 picture as bytes: from memory, or the texture read back.
    fn bytes(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        p: Nv12<'_>,
        (w, h): (u32, u32),
    ) -> Vec<u8> {
        let t = match p {
            Nv12::Memory(m) => return m.to_vec(),
            Nv12::Texture(t) => t,
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        // SAFETY: COM calls on our device; the mapping is read within its pitch and the plane sizes, then unmapped.
        unsafe {
            let mut staging = None;
            dev.CreateTexture2D(&desc, None, Some(&mut staging))
                .unwrap();
            let staging: ID3D11Texture2D = staging.unwrap();
            ctx.CopyResource(&staging, t);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut m))
                .unwrap();
            let pitch = m.RowPitch as usize;
            let base = m.pData as *const u8;
            let mut out = Vec::new();
            // NV12's chroma plane follows the luma plane's `h` rows at the same pitch.
            for row in 0..(h + h / 2) as usize {
                out.extend_from_slice(std::slice::from_raw_parts(
                    base.add(row * pitch),
                    w as usize,
                ));
            }
            ctx.Unmap(&staging, 0);
            out
        }
    }

    fn convert(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        cpu: bool,
        src: &ID3D11Texture2D,
        input: (u32, u32),
        output: (u32, u32),
    ) -> Option<Vec<u8>> {
        FORCE_CPU.with(|f| f.set(cpu));
        let made = Nv12Input::new(dev, ctx, input, output, 60);
        FORCE_CPU.with(|f| f.set(false));
        let mut c = match made {
            Ok(c) => c,
            Err(e) if !cpu => {
                eprintln!("no video processor ({e})");
                return None;
            }
            Err(e) => panic!("the processor's converter: {e}"),
        };
        if cpu {
            assert!(c.on_cpu(), "LUCH_CONVERT=cpu");
        }
        c.convert(src).unwrap();
        Some(bytes(dev, ctx, c.picture(), output))
    }

    /// The processor's converter, on a real capture-like texture: red as BT.709 limited range has it, scaled.
    #[test]
    fn the_processors_converter_draws_a_texture_as_nv12() {
        let Ok((dev, ctx)) = super::super::decode::device() else {
            eprintln!("no D3D11 device: skipped");
            return;
        };
        let src = bgra(&dev, (64, 32), |_, _| [255, 0, 0]);
        let out = convert(&dev, &ctx, true, &src, (64, 32), (32, 16)).unwrap();
        assert_eq!(out.len(), 32 * 16 * 3 / 2);
        assert!(out[..32 * 16].iter().all(|&y| y == 63), "{:?}", &out[..32]);
        assert!(out[32 * 16..].chunks(2).all(|c| c == [102, 240]));
    }

    /// The processor's picture matches the video processor's, where there is one: a gradient and colour bars,
    /// scaled from 1920x1080 to 1280x720, every Y, Cb and Cr within a few steps.
    #[test]
    fn the_processors_converter_draws_what_the_video_processor_draws() {
        let Ok((dev, ctx)) = super::super::decode::device() else {
            eprintln!("no D3D11 device: skipped");
            return;
        };
        let (input, output) = ((1920, 1080), (1280, 720));
        let src = bgra(&dev, input, |x, y| {
            match (x * 8 / input.0, y < input.1 / 2) {
                (k, true) => [
                    if k & 4 != 0 { 255 } else { 0 },
                    if k & 2 != 0 { 255 } else { 0 },
                    if k & 1 != 0 { 255 } else { 0 },
                ],
                _ => {
                    let v = (x * 255 / (input.0 - 1)) as u8;
                    [v, v, v]
                }
            }
        });
        let Some(gpu) = convert(&dev, &ctx, false, &src, input, output) else {
            return;
        };
        let cpu = convert(&dev, &ctx, true, &src, input, output).unwrap();
        assert_eq!(gpu.len(), cpu.len());
        // Away from the bars' edges (each scaler blends its own way there): rows and columns not next to an edge.
        let (w, h) = (output.0 as usize, output.1 as usize);
        let edge = |x: usize| (1..8).any(|k| (x as i64 - (k * w / 8) as i64).abs() <= 3);
        let mut worst = (0i32, 0usize);
        for y in (4..h - 4).filter(|y| (*y as i64 - (h / 2) as i64).abs() > 3) {
            for x in (4..w - 4).filter(|x| !edge(*x)) {
                let i = y * w + x;
                let d = (gpu[i] as i32 - cpu[i] as i32).abs();
                if d > worst.0 {
                    worst = (d, i);
                }
                let c = w * h + (y / 2) * w + (x / 2) * 2;
                for k in 0..2 {
                    let d = (gpu[c + k] as i32 - cpu[c + k] as i32).abs();
                    if d > worst.0 {
                        worst = (d, c + k);
                    }
                }
            }
        }
        eprintln!("the largest difference: {} at byte {}", worst.0, worst.1);
        assert!(
            worst.0 <= 3,
            "the GPU's {} against the processor's {} at byte {}",
            gpu[worst.1],
            cpu[worst.1],
            worst.1
        );
    }
}
