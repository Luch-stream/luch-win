//! DXGI Desktop Duplication: the monitor's picture as a D3D11 texture on the GPU that drives the monitor, stamped
//! with the QPC time of the flip. Sunshine's first choice (display_base.cpp:1030); docs/windows.md compares it with
//! Windows.Graphics.Capture.

use std::time::Duration;

use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_RESOURCE_MISC_GDI_COMPATIBLE, D3D11_SDK_VERSION,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8X8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_DENIED,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};

use super::sys::{follow_input_desktop, Qpc};
use crate::pipeline::{Capture, CaptureError, Captured};
use crate::settings::Vendor;

/// The adapter and output for `index`, counting attached outputs over all adapters. On a hybrid laptop the internal
/// panel hangs off the iGPU and an external port often off the dGPU: the device must be made on the adapter that
/// owns the output, or DuplicateOutput fails (Sunshine display_base.cpp:449-527).
pub fn find_output(index: u32) -> windows::core::Result<(IDXGIAdapter1, IDXGIOutput, Vendor)> {
    // SAFETY: COM calls on valid interfaces; out-structs are owned values.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut seen = 0;
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let vendor = Vendor::from_pci(adapter.GetDesc1()?.VendorId);
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                if output.GetDesc()?.AttachedToDesktop.as_bool() {
                    if seen == index {
                        return Ok((adapter, output, vendor));
                    }
                    seen += 1;
                }
                o += 1;
            }
            a += 1;
        }
        // Not there: none in this session (another user has the screen), or not this many (monitor.rs).
        Err(windows::core::Error::new(
            DXGI_ERROR_ACCESS_LOST,
            crate::monitor::missing(index, seen),
        ))
    }
}

/// The display woken as a person's input would: a pointer move of nothing. A display asleep gives DDA no picture at
/// all, so a show started then stayed black until something on the screen changed.
fn wake() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
    };
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dwFlags: MOUSEEVENTF_MOVE,
                ..Default::default()
            },
        },
    };
    // SAFETY: one complete INPUT of the size given.
    let sent = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    eprintln!("[luch-win] no picture from the monitor yet: its display woken ({sent} input)");
}

/// A D3D11 device for capture, conversion and encoding at once: one thread uses it, so no keyed mutex or second
/// device is needed (Sunshine uses two devices and a keyed mutex because its capture and encode threads differ,
/// display_vram.cpp:1968-2006). Video support for the video processor and the encoder; GPU thread priority 7, the
/// highest, as Sunshine (display_base.cpp:718).
pub fn device(
    adapter: &IDXGIAdapter1,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut dev = None;
    let mut ctx = None;
    // SAFETY: out-pointers to locals; the adapter is valid.
    unsafe {
        let make = |flags, dev: &mut _, ctx: &mut _| {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                None,
                D3D11_SDK_VERSION,
                Some(dev),
                None,
                Some(ctx),
            )
        };
        // A driver older than WDDM 1.2 refuses a device with video support: one without, its picture converted on
        // the processor (convert.rs) and encoded by Microsoft's software encoder.
        make(
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            &mut dev,
            &mut ctx,
        )
        .or_else(|_| make(D3D11_CREATE_DEVICE_BGRA_SUPPORT, &mut dev, &mut ctx))?;
        let dev: ID3D11Device = dev.unwrap();
        // Media Foundation calls the device from its own threads.
        let _ = dev
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true);
        let _ = dev.cast::<IDXGIDevice>()?.SetGPUThreadPriority(7);
        Ok((dev, ctx.unwrap()))
    }
}

/// Pictures kept by us: the duplication's own texture must be released before the next AcquireNextFrame, and a
/// still screen is encoded again from the last copy. Two, so the copy never writes the texture being encoded.
const POOL: usize = 2;

pub struct Dda {
    dup: IDXGIOutputDuplication,
    ctx: ID3D11DeviceContext,
    pool: Vec<ID3D11Texture2D>,
    next: usize,
    size: (u32, u32),
    qpc: Qpc,
    held: bool,
    /// The last desktop picture without the pointer: a move of the pointer alone is drawn over it again.
    clean: Option<ID3D11Texture2D>,
    has_picture: bool,
    /// The display was woken once for the first picture (monitor.rs, `wake_display`).
    woken: bool,
    /// Where this monitor is on the desktop, for the pointer's position; None when the pointer cannot be drawn (a
    /// format GDI cannot draw into).
    origin: Option<(i32, i32)>,
}

impl Dda {
    pub fn open(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        output: &IDXGIOutput,
    ) -> Result<Self, String> {
        let e = |what: &'static str| move |err: windows::core::Error| format!("{what}: {err}");
        follow_input_desktop();
        // Formats we can convert: 8-bit only for now. HDR would add R16G16B16A16_FLOAT first, as Sunshine does
        // (display_vram.cpp:2025-2046), and a P010 path.
        let formats: [DXGI_FORMAT; 3] = [
            DXGI_FORMAT_B8G8R8A8_UNORM,
            DXGI_FORMAT_B8G8R8X8_UNORM,
            DXGI_FORMAT_R8G8B8A8_UNORM,
        ];
        // SAFETY: COM calls on valid interfaces.
        let dup = unsafe {
            match output.cast::<IDXGIOutput5>() {
                // DuplicateOutput1 gives the picture in a format we listed, without a conversion by DWM.
                Ok(o5) => o5.DuplicateOutput1(dev, 0, &formats),
                Err(_) => output
                    .cast::<IDXGIOutput1>()
                    .and_then(|o1| o1.DuplicateOutput(dev)),
            }
        }
        .map_err(e("DuplicateOutput"))?;
        // SAFETY: plain struct out-value.
        let desc = unsafe { dup.GetDesc() };
        let size = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        let tex = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: desc.ModeDesc.Format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        // DDA's picture has no pointer: GDI draws it into our copy, which it can only for an 8-bit BGRA texture made
        // GDI-compatible.
        let gdi = desc.ModeDesc.Format == DXGI_FORMAT_B8G8R8A8_UNORM;
        let pool_desc = D3D11_TEXTURE2D_DESC {
            MiscFlags: if gdi {
                D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32
            } else {
                0
            },
            ..tex
        };
        let make = |d: &D3D11_TEXTURE2D_DESC| -> Result<ID3D11Texture2D, String> {
            let mut t = None;
            // SAFETY: desc and out-pointer are valid.
            unsafe { dev.CreateTexture2D(d, None, Some(&mut t)) }.map_err(e("CreateTexture2D"))?;
            Ok(t.unwrap())
        };
        let mut pool = Vec::with_capacity(POOL);
        for _ in 0..POOL {
            pool.push(make(&pool_desc)?);
        }
        // SAFETY: plain struct out-value.
        let rect = unsafe { output.GetDesc() }
            .map(|d| d.DesktopCoordinates)
            .ok();
        Ok(Dda {
            dup,
            ctx: ctx.clone(),
            pool,
            next: 0,
            size,
            qpc: Qpc::new(),
            held: false,
            clean: if gdi { Some(make(&tex)?) } else { None },
            has_picture: false,
            woken: false,
            origin: rect.filter(|_| gdi).map(|r| (r.left, r.top)),
        })
    }
}

/// DuplicateOutput refused because this process duplicates the monitor already (Windows answers E_INVALIDARG):
/// another session of it shows the same screen, as one moved to another TV does until the new TV takes it.
pub fn held_here(e: &str) -> bool {
    e.starts_with("DuplicateOutput") && e.contains("0x80070057")
}

/// A black picture of `size` as the capture gives one (8-bit BGRA), for the encoder while the monitor is still
/// another session's (crate::pipeline::while_held).
pub fn black(dev: &ID3D11Device, size: (u32, u32)) -> Result<ID3D11Texture2D, String> {
    let zeros = vec![0u8; size.0 as usize * size.1 as usize * 4];
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0,
        Height: size.1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: zeros.as_ptr().cast(),
        SysMemPitch: size.0 * 4,
        SysMemSlicePitch: 0,
    };
    let mut t = None;
    // SAFETY: desc, initial data (alive through the call) and out-pointer are valid.
    unsafe { dev.CreateTexture2D(&desc, Some(&data), Some(&mut t)) }
        .map_err(|e| format!("CreateTexture2D: {e}"))?;
    t.ok_or_else(|| "CreateTexture2D: no texture".into())
}

/// How long a capture waits for the session a move ended to let go of the monitor (the tray's stop waits 3 s).
pub const HELD_WAIT: Duration = Duration::from_secs(5);

impl Capture for Dda {
    type Frame = ID3D11Texture2D;

    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn shown(&self) -> bool {
        super::sys::capture_now(None) == crate::monitor::Capture::Screen
    }

    fn next(&mut self, timeout: Duration) -> Result<Captured<ID3D11Texture2D>, CaptureError> {
        // SAFETY: COM calls on valid interfaces; the frame is released before the next acquire.
        unsafe {
            if self.held {
                let _ = self.dup.ReleaseFrame();
                self.held = false;
            }
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match self
                .dup
                .AcquireNextFrame(timeout.as_millis() as u32, &mut info, &mut res)
            {
                Ok(()) => {}
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if crate::monitor::wake_display(self.has_picture, self.woken) {
                        self.woken = true;
                        wake();
                    }
                    return Err(CaptureError::Timeout);
                }
                Err(e)
                    if e.code() == DXGI_ERROR_ACCESS_LOST
                        || e.code() == DXGI_ERROR_ACCESS_DENIED =>
                {
                    return Err(CaptureError::Reinit(e.to_string()))
                }
                Err(e) => return Err(CaptureError::Reinit(format!("AcquireNextFrame: {e}"))),
            }
            self.held = true;
            let moved = info.LastMouseUpdateTime != 0;
            if info.LastPresentTime == 0 {
                // Only the pointer moved: the last picture again with the pointer where it is now.
                if !moved || !self.has_picture || self.origin.is_none() {
                    return Err(CaptureError::Timeout);
                }
                let (Some(clean), dst) = (self.clean.clone(), self.pool[self.next].clone()) else {
                    return Err(CaptureError::Timeout);
                };
                self.next = (self.next + 1) % POOL;
                self.ctx.CopyResource(&dst, &clean);
                self.draw_pointer(&dst);
                return Ok(Captured {
                    frame: dst,
                    captured_us: self.qpc.ticks_to_us(info.LastMouseUpdateTime),
                });
            }
            let src: ID3D11Texture2D = res
                .ok_or_else(|| CaptureError::Reinit("no desktop texture".into()))?
                .cast()
                .map_err(|e| CaptureError::Fatal(e.to_string()))?;
            let dst = self.pool[self.next].clone();
            self.next = (self.next + 1) % POOL;
            if let Some(clean) = &self.clean {
                self.ctx.CopyResource(clean, &src);
            }
            self.ctx.CopyResource(&dst, &src);
            self.has_picture = true;
            self.draw_pointer(&dst);
            Ok(Captured {
                frame: dst,
                captured_us: self.qpc.ticks_to_us(info.LastPresentTime),
            })
        }
    }
}

impl Dda {
    /// The pointer as Windows shows it, drawn by GDI into `dst` at its place on this monitor, at the size the
    /// monitor's scale gives it.
    fn draw_pointer(&self, dst: &ID3D11Texture2D) {
        use windows::Win32::Graphics::Dxgi::IDXGISurface1;
        use windows::Win32::Graphics::Gdi::{DeleteObject, GetObjectW, BITMAP};
        use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
        use windows::Win32::UI::WindowsAndMessaging::{
            DrawIconEx, GetCursorInfo, GetIconInfo, CURSORINFO, CURSOR_SHOWING, DI_NORMAL,
            ICONINFO, SM_CXCURSOR,
        };
        let Some((left, top)) = self.origin else {
            return;
        };
        // SAFETY: Win32 calls with owned out-structs; the icon's bitmaps are deleted, the DC is released.
        unsafe {
            let mut ci = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            if GetCursorInfo(&mut ci).is_err()
                || ci.flags.0 & CURSOR_SHOWING.0 == 0
                || ci.hCursor.is_invalid()
            {
                return;
            }
            let mut ii = ICONINFO::default();
            if GetIconInfo(ci.hCursor.into(), &mut ii).is_err() {
                return;
            }
            // The cursor's own size: its colour bitmap, or the mask (twice as high for a monochrome one).
            let mut bm = BITMAP::default();
            let probe = if !ii.hbmColor.is_invalid() {
                ii.hbmColor
            } else {
                ii.hbmMask
            };
            GetObjectW(
                probe.into(),
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut _ as *mut _),
            );
            let natural = bm.bmWidth.max(1);
            let want = GetSystemMetricsForDpi(SM_CXCURSOR, GetDpiForSystem()).max(natural);
            let k = want as f32 / natural as f32;
            let (hx, hy) = (
                (ii.xHotspot as f32 * k) as i32,
                (ii.yHotspot as f32 * k) as i32,
            );
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(ii.hbmColor.into());
            }
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(ii.hbmMask.into());
            }
            let Ok(surface) = dst.cast::<IDXGISurface1>() else {
                return;
            };
            let Ok(dc) = surface.GetDC(false) else { return };
            let _ = DrawIconEx(
                dc,
                ci.ptScreenPos.x - left - hx,
                ci.ptScreenPos.y - top - hy,
                ci.hCursor.into(),
                want,
                want,
                0,
                None,
                DI_NORMAL,
            );
            let _ = surface.ReleaseDC(None);
        }
    }
}

impl Drop for Dda {
    fn drop(&mut self) {
        if self.held {
            // SAFETY: a frame is held.
            let _ = unsafe { self.dup.ReleaseFrame() };
        }
    }
}

/// `luch-win diag`: every adapter and monitor as DXGI lists them, plainly and by GPU preference, and whether
/// Desktop Duplication opens each from a device on its adapter: where a two-GPU PC hands a monitor to the other GPU.
pub fn diag() -> String {
    use windows::Win32::Graphics::Dxgi::{IDXGIFactory6, DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE};
    let mut out = String::new();
    let name = |w: &[u16]| {
        String::from_utf16_lossy(&w[..w.iter().position(|&c| c == 0).unwrap_or(w.len())])
    };
    let try_dup = |adapter: &IDXGIAdapter1, output: &IDXGIOutput| -> String {
        let Ok((dev, _)) = device(adapter) else {
            return "no device".into();
        };
        let formats = [DXGI_FORMAT_B8G8R8A8_UNORM];
        // SAFETY: COM calls on valid interfaces.
        unsafe {
            // A first picture comes at once from a lit screen; none in half a second means the display is off.
            let one = output
                .cast::<IDXGIOutput5>()
                .and_then(|o5| o5.DuplicateOutput1(&dev, 0, &formats))
                .map(|d| {
                    let mut info = Default::default();
                    let mut res = None;
                    let t = std::time::Instant::now();
                    match d.AcquireNextFrame(500, &mut info, &mut res) {
                        Ok(()) => {
                            let _ = d.ReleaseFrame();
                            format!("ok, a picture in {} ms", t.elapsed().as_millis())
                        }
                        Err(e) => format!("ok, but no picture: {e}"),
                    }
                })
                .unwrap_or_else(|e| format!("{e}"));
            let old = output
                .cast::<IDXGIOutput1>()
                .and_then(|o1| o1.DuplicateOutput(&dev))
                .map(|_| "ok".to_string())
                .unwrap_or_else(|e| format!("{e}"));
            format!("DuplicateOutput1: {one}; DuplicateOutput: {old}")
        }
    };
    // SAFETY: COM calls on valid interfaces; out-structs are owned values.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return "no DXGI factory".into();
        };
        let mut lists: Vec<(&str, Vec<IDXGIAdapter1>)> = vec![("EnumAdapters1", Vec::new())];
        let mut a = 0;
        while let Ok(ad) = factory.EnumAdapters1(a) {
            lists[0].1.push(ad);
            a += 1;
        }
        if let Ok(f6) = factory.cast::<IDXGIFactory6>() {
            let mut v = Vec::new();
            let mut a = 0;
            while let Ok(ad) = f6.EnumAdapterByGpuPreference::<IDXGIAdapter1>(
                a,
                DXGI_GPU_PREFERENCE_HIGH_PERFORMANCE,
            ) {
                v.push(ad);
                a += 1;
            }
            lists.push(("by preference high performance", v));
        }
        for (how, adapters) in lists {
            out += &format!("{how}:\n");
            for (i, ad) in adapters.iter().enumerate() {
                let Ok(d) = ad.GetDesc1() else { continue };
                out += &format!(
                    "  adapter {i}: {} vendor {:04x} luid {}:{}\n",
                    name(&d.Description),
                    d.VendorId,
                    d.AdapterLuid.HighPart,
                    d.AdapterLuid.LowPart
                );
                let mut o = 0;
                while let Ok(output) = ad.EnumOutputs(o) {
                    if let Ok(od) = output.GetDesc() {
                        let r = od.DesktopCoordinates;
                        out += &format!(
                            "    output {o}: {} attached {} {}x{}: {}\n",
                            name(&od.DeviceName),
                            od.AttachedToDesktop.as_bool(),
                            r.right - r.left,
                            r.bottom - r.top,
                            try_dup(ad, &output)
                        );
                    }
                    o += 1;
                }
            }
        }
    }
    out
}

/// The monitors as `--output` counts them (attached outputs over all adapters, in DXGI order): "1: 3840x2160".
pub fn outputs() -> Vec<String> {
    let mut out = Vec::new();
    // SAFETY: COM calls on valid interfaces; out-structs are owned values.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return out;
        };
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                if let Ok(d) = output.GetDesc() {
                    if d.AttachedToDesktop.as_bool() {
                        let r = d.DesktopCoordinates;
                        out.push(format!(
                            "{}: {}x{}",
                            out.len() + 1,
                            r.right - r.left,
                            r.bottom - r.top
                        ));
                    }
                }
                o += 1;
            }
            a += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    /// The first monitor as this session has it: found, or worded as monitor.rs says. Run in a session with no screen
    /// (an SSH one, another user's at the console) it is the "not shown" one, which is no error report.
    #[test]
    fn the_first_monitor_or_why_not() {
        print!("{}", super::diag());
        match super::find_output(0) {
            Ok((_, o, v)) => {
                // SAFETY: a COM call on a valid output.
                let d = unsafe { o.GetDesc() }.unwrap();
                eprintln!("monitor 0 on {v:?}: {:?}", d.DesktopCoordinates);
            }
            Err(e) => {
                let said = format!("monitor 0: {e}");
                eprintln!("{said}");
                assert!(said.contains(crate::monitor::NOT_SHOWN), "{said}");
                assert!(crate::pair::persons_answer(&said));
            }
        }
    }
}
