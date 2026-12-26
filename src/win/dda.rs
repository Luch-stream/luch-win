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
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC,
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
    /// None only while it is opened again.
    dup: Option<IDXGIOutputDuplication>,
    output: IDXGIOutput,
    /// An HDR show: the pictures are drawn as the encoder takes them.
    pq: Option<super::pq::Pq>,
    /// Counted among this monitor's captures in this process while it lives.
    _open: Open,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    pool: Vec<ID3D11Texture2D>,
    /// The size and format the copies were made for: the pictures', not the mode's.
    made_for: Option<(u32, u32, DXGI_FORMAT)>,
    next: usize,
    size: (u32, u32),
    qpc: Qpc,
    held: bool,
    /// The last desktop picture without the pointer: a move of the pointer alone is drawn over it again.
    clean: Option<ID3D11Texture2D>,
    has_picture: bool,
    /// The display was woken once for the first picture (monitor.rs, `wake_display`).
    woken: bool,
    /// Where this monitor is on the desktop.
    desktop_at: Option<(i32, i32)>,
    /// The same, for the pointer's position; None when the pointer cannot be drawn (a format GDI cannot draw into).
    origin: Option<(i32, i32)>,
}

impl Dda {
    pub fn open(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        output: &IDXGIOutput,
    ) -> Result<Self, String> {
        follow_input_desktop();
        // SAFETY: plain struct out-value.
        let monitor = unsafe { output.GetDesc() }.map_or(0, |d| d.Monitor.0 as isize);
        let dup = duplicate(dev, output, false).map_err(|err| refused(err, monitor))?;
        let open = Open::new(monitor);
        // SAFETY: plain struct out-value.
        let desc = unsafe { dup.GetDesc() };
        let size = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        // SAFETY: plain struct out-value.
        let rect = unsafe { output.GetDesc() }
            .map(|d| d.DesktopCoordinates)
            .ok();
        // The copies are made for the first picture: its format is not the mode's. An HDR (Advanced Color) desktop's
        // mode is R16G16B16A16_FLOAT, while the pictures come converted to one of `formats` (DuplicateOutput1) or to
        // BGRA (DuplicateOutput); copies made in the mode's format took no copy and the video processor refused
        // them (LUCH-BU, LUCH-BV: "the video processor's view of a 2560x1440 picture in DXGI format 10").
        Ok(Dda {
            dup: Some(dup),
            output: output.clone(),
            pq: None,
            _open: open,
            dev: dev.clone(),
            ctx: ctx.clone(),
            pool: Vec::new(),
            made_for: None,
            next: 0,
            size,
            qpc: Qpc::new(),
            held: false,
            clean: None,
            has_picture: false,
            woken: false,
            desktop_at: rect.map(|r| (r.left, r.top)),
            origin: None,
        })
    }

    /// The copies (and the clean picture, when the pointer can be drawn) for pictures of `src`'s size and format,
    /// made again when they change.
    fn fit_pool(&mut self, src: &ID3D11Texture2D) -> Result<(), String> {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: a valid texture and a local out-value.
        unsafe { src.GetDesc(&mut d) };
        let key = (d.Width, d.Height, d.Format);
        if self.made_for == Some(key) {
            return Ok(());
        }
        let (pool, clean, gdi) = make_pool(&self.dev, key)?;
        if self.made_for.is_some() {
            eprintln!(
                "[luch-win] the monitor's pictures are now {}x{} in DXGI format {}",
                key.0, key.1, key.2 .0
            );
        }
        self.pool = pool;
        self.clean = clean;
        self.next = 0;
        self.has_picture = false;
        self.origin = self.desktop_at.filter(|_| gdi);
        self.made_for = Some(key);
        if let Some(pq) = &mut self.pq {
            pq.renew();
        }
        Ok(())
    }
}

/// The monitor's duplication, its pictures 8-bit (an HDR desktop's come converted to that by DXGI: DuplicateOutput1's
/// remarks), or with `hdr` an HDR desktop's own, linear scRGB, as Sunshine takes them (display_vram.cpp:2025-2046).
fn duplicate(
    dev: &ID3D11Device,
    output: &IDXGIOutput,
    hdr: bool,
) -> windows::core::Result<IDXGIOutputDuplication> {
    let formats: [DXGI_FORMAT; 4] = [
        DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_B8G8R8X8_UNORM,
        DXGI_FORMAT_R8G8B8A8_UNORM,
    ];
    // SAFETY: COM calls on valid interfaces.
    unsafe {
        match output.cast::<IDXGIOutput5>() {
            // DuplicateOutput1 gives the picture in a format we listed: the desktop's own, or converted to one.
            Ok(o5) => o5.DuplicateOutput1(dev, 0, &formats[usize::from(!hdr)..]),
            Err(_) => output
                .cast::<IDXGIOutput1>()
                .and_then(|o1| o1.DuplicateOutput(dev)),
        }
    }
}

/// `POOL` copies for pictures of this size and format, and the clean picture the pointer is drawn over: only for 8-bit
/// BGRA, the one format GDI draws into (when made GDI-compatible). Whether the pointer can be drawn is the third.
fn make_pool(
    dev: &ID3D11Device,
    (w, h, format): (u32, u32, DXGI_FORMAT),
) -> Result<(Vec<ID3D11Texture2D>, Option<ID3D11Texture2D>, bool), String> {
    let tex = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let gdi = format == DXGI_FORMAT_B8G8R8A8_UNORM;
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
        unsafe { dev.CreateTexture2D(d, None, Some(&mut t)) }
            .map_err(|e| format!("CreateTexture2D: {e}"))?;
        t.ok_or_else(|| "CreateTexture2D: no texture".into())
    };
    let mut pool = Vec::with_capacity(POOL);
    for _ in 0..POOL {
        pool.push(make(&pool_desc)?);
    }
    let clean = if gdi { Some(make(&tex)?) } else { None };
    Ok((pool, clean, gdi))
}

/// The captures of each monitor (by HMONITOR) open in this process.
static OPEN: std::sync::Mutex<Vec<(isize, usize)>> = std::sync::Mutex::new(Vec::new());

fn open_here(monitor: isize) -> usize {
    let open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    open.iter()
        .find(|(m, _)| *m == monitor)
        .map_or(0, |(_, n)| *n)
}

/// One capture of a monitor counted in `OPEN` until dropped.
struct Open(isize);

impl Open {
    fn new(monitor: isize) -> Open {
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        match open.iter_mut().find(|(m, _)| *m == monitor) {
            Some((_, n)) => *n += 1,
            None => open.push((monitor, 1)),
        }
        Open(monitor)
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, n)) = open.iter_mut().find(|(m, _)| *m == self.0) {
            *n = n.saturating_sub(1);
        }
        open.retain(|(_, n)| *n > 0);
    }
}

/// What DuplicateOutput's refusal says. E_INVALIDARG is either this process duplicating the monitor already or a
/// device not made on the monitor's adapter (its remarks); which one is said, the second not waited out as the first
/// (LUCH-C2: "DuplicateOutput: The parameter is incorrect" alone told neither).
fn refused(err: windows::core::Error, monitor: isize) -> String {
    if err.code() != windows::Win32::Foundation::E_INVALIDARG {
        return format!("DuplicateOutput: {err}");
    }
    match open_here(monitor) {
        0 => format!("DuplicateOutput: {err}; {NOT_HELD}"),
        n => format!("DuplicateOutput: {err}; {n} capture(s) of this monitor open in Luch"),
    }
}

const NOT_HELD: &str =
    "no other capture of this monitor is open in Luch: the device is not on the monitor's adapter?";

/// DuplicateOutput refused because this process duplicates the monitor already (Windows answers E_INVALIDARG):
/// another session of it shows the same screen, as one moved to another TV does until the new TV takes it.
pub fn held_here(e: &str) -> bool {
    e.starts_with("DuplicateOutput") && e.contains("0x80070057") && !e.contains(NOT_HELD)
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

    /// An HDR show: the desktop's own pictures from now on, drawn here as the encoder takes them.
    fn fit(&mut self, want: crate::pipeline::Want) {
        if !want.ten {
            return;
        }
        let light = super::hdr::Light::of(&self.output);
        let pq = match super::pq::Pq::new(&self.dev, &self.ctx, want, light.white) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("[luch-win] {e}");
                return;
            }
        };
        if light.hdr {
            // One duplication of a monitor in a process: the old one goes first.
            self.release();
            self.dup = None;
            self.dup = duplicate(&self.dev, &self.output, true)
                .or_else(|_| duplicate(&self.dev, &self.output, false))
                .map_err(|e| eprintln!("[luch-win] the HDR desktop: {e}"))
                .ok();
        }
        self.pq = Some(pq);
    }

    fn next(&mut self, timeout: Duration) -> Result<Captured<ID3D11Texture2D>, CaptureError> {
        self.release();
        let Some(dup) = self.dup.clone() else {
            return Err(CaptureError::Reinit("no duplication".into()));
        };
        // SAFETY: COM calls on valid interfaces; the frame is released before the next acquire.
        unsafe {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            match dup.AcquireNextFrame(timeout.as_millis() as u32, &mut info, &mut res) {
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
                if let (true, true, Some(last)) = (moved, self.has_picture, self.last_copy()) {
                    if self.pq.is_some() {
                        return self.in_pq(&last, info.LastMouseUpdateTime);
                    }
                }
                // Only the pointer moved: the last picture again with the pointer where it is now.
                if !moved || !self.has_picture || self.origin.is_none() {
                    return Err(CaptureError::Timeout);
                }
                let (Some(clean), Some(dst)) =
                    (self.clean.clone(), self.pool.get(self.next).cloned())
                else {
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
            self.fit_pool(&src).map_err(CaptureError::Fatal)?;
            let dst = self.pool[self.next].clone();
            self.next = (self.next + 1) % POOL;
            if let Some(clean) = &self.clean {
                self.ctx.CopyResource(clean, &src);
            }
            self.ctx.CopyResource(&dst, &src);
            self.has_picture = true;
            if self.pq.is_some() {
                return self.in_pq(&dst, info.LastPresentTime);
            }
            self.draw_pointer(&dst);
            Ok(Captured {
                frame: dst,
                captured_us: self.qpc.ticks_to_us(info.LastPresentTime),
            })
        }
    }
}

impl Dda {
    fn release(&mut self) {
        if let (true, Some(d)) = (std::mem::take(&mut self.held), &self.dup) {
            // SAFETY: a frame is held.
            let _ = unsafe { d.ReleaseFrame() };
        }
    }

    /// The copy made last.
    fn last_copy(&self) -> Option<ID3D11Texture2D> {
        self.pool.get((self.next + POOL - 1) % POOL).cloned()
    }

    /// `copy` as an HDR show's picture, the pointer over it.
    fn in_pq(
        &mut self,
        copy: &ID3D11Texture2D,
        at: i64,
    ) -> Result<Captured<ID3D11Texture2D>, CaptureError> {
        let pointer = self.desktop_at.and_then(|(l, t)| {
            super::game::pointer_over(windows::Win32::Foundation::RECT {
                left: l,
                top: t,
                right: l + self.size.0 as i32,
                bottom: t + self.size.1 as i32,
            })
        });
        let pq = self.pq.as_mut().expect("asked for by the caller");
        let frame = pq
            .draw(copy, true, pointer.as_ref().map(|(p, at)| (p, *at)))
            .map_err(CaptureError::Fatal)?;
        Ok(Captured {
            frame,
            captured_us: self.qpc.ticks_to_us(at),
        })
    }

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
        self.release();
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
    use super::*;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_USAGE_STAGING,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;

    /// A D3D11 device on WARP, Windows' own renderer: what GitHub's runners have.
    fn warp() -> (ID3D11Device, ID3D11DeviceContext) {
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
        let (mut dev, mut ctx) = (None, None);
        // SAFETY: out-pointers to locals.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
        }
        .unwrap();
        (dev.unwrap(), ctx.unwrap())
    }

    /// The first pixel of `t` read back through a staging texture (8-bit: 4 bytes).
    fn first_pixel(dev: &ID3D11Device, ctx: &ID3D11DeviceContext, t: &ID3D11Texture2D) -> [u8; 4] {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid textures, device and context; the map is read within its bounds and unmapped.
        unsafe {
            t.GetDesc(&mut d);
            let sd = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
                ..d
            };
            let mut s = None;
            dev.CreateTexture2D(&sd, None, Some(&mut s)).unwrap();
            let s: ID3D11Texture2D = s.unwrap();
            ctx.CopyResource(&s, t);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&s, 0, D3D11_MAP_READ, 0, Some(&mut m)).unwrap();
            let p = std::slice::from_raw_parts(m.pData as *const u8, 4);
            let out = [p[0], p[1], p[2], p[3]];
            ctx.Unmap(&s, 0);
            out
        }
    }

    /// An HDR desktop's mode is R16G16B16A16_FLOAT while its pictures come as 8-bit BGRA: the copies are made for
    /// the picture, as `fit_pool` does, so the picture reaches them; GDI draws the pointer only into 8-bit BGRA
    /// (LUCH-BU, LUCH-BV).
    #[test]
    fn the_copies_are_made_for_the_picture_not_the_mode() {
        let (dev, ctx) = warp();
        let (pool, clean, gdi) = make_pool(&dev, (64, 32, DXGI_FORMAT_R16G16B16A16_FLOAT)).unwrap();
        assert_eq!(pool.len(), POOL);
        assert!(
            clean.is_none() && !gdi,
            "no pointer drawn into a 16-bit picture"
        );
        let (pool, clean, gdi) = make_pool(&dev, (64, 32, DXGI_FORMAT_B8G8R8A8_UNORM)).unwrap();
        assert!(clean.is_some() && gdi);
        // A picture as DXGI gives it, white: copied into a copy made for it, it arrives.
        let white = vec![0xffu8; 64 * 32 * 4];
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 64,
            Height: 32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: white.as_ptr().cast(),
            SysMemPitch: 64 * 4,
            SysMemSlicePitch: 0,
        };
        let mut src = None;
        // SAFETY: desc, data (alive through the call) and out-pointer are valid.
        unsafe { dev.CreateTexture2D(&desc, Some(&data), Some(&mut src)) }.unwrap();
        let src: ID3D11Texture2D = src.unwrap();
        // SAFETY: two textures of the same size and format on one device.
        unsafe { ctx.CopyResource(&pool[0], &src) };
        assert_eq!(first_pixel(&dev, &ctx, &pool[0]), [0xff; 4]);
    }

    /// E_INVALIDARG from DuplicateOutput is waited out only while another capture of the monitor is open here.
    #[test]
    fn a_refusal_says_whether_luch_holds_the_monitor() {
        use windows::Win32::Foundation::E_INVALIDARG;
        let monitor = 0x7e57;
        let invalid = || windows::core::Error::new(E_INVALIDARG, "The parameter is incorrect.");
        let alone = refused(invalid(), monitor);
        assert!(
            alone.contains("0x80070057") && alone.contains(NOT_HELD),
            "{alone}"
        );
        assert!(!held_here(&alone));
        let first = Open::new(monitor);
        let held = refused(invalid(), monitor);
        assert!(held_here(&held), "{held}");
        assert!(held.contains("1 capture(s)"), "{held}");
        assert_eq!(open_here(monitor + 1), 0, "another monitor is not held");
        drop(first);
        assert_eq!(open_here(monitor), 0);
        // The words other code matches on stay as they were.
        assert!(held_here(
            "DuplicateOutput: The parameter is incorrect. (0x80070057)"
        ));
        let denied = refused(
            windows::core::Error::new(
                windows::Win32::Foundation::E_ACCESSDENIED,
                "Access is denied.",
            ),
            monitor,
        );
        assert!(
            denied.starts_with("DuplicateOutput: ") && !held_here(&denied),
            "{denied}"
        );
    }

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
