//! Windows.Graphics.Capture: one window instead of a monitor (`--window`, the tray's One Window), what Desktop
//! Duplication cannot do. The system draws the pointer into the picture and keeps a window that is covered or moved
//! to another monitor whole; it costs a frame pool, a yellow border on Windows 10 before 2104 (IsBorderRequired),
//! and 60 fps at most unless MinUpdateInterval is settable (Windows 11 24H2; Sunshine display_wgc.cpp:150-165).
//!
//! After Sunshine display_wgc.cpp:103-198: `CreateDirect3D11DeviceFromDXGIDevice` on our device, a
//! `GraphicsCaptureItem` for the window through `IGraphicsCaptureItemInterop::CreateForWindow`, a free-threaded pool
//! of two B8G8R8A8 buffers whose `FrameArrived` wakes `next()`, which keeps only the newest frame;
//! `SystemRelativeTime` is the capture time (QPC, the clock DDA stamps with).
//!
//! The session's frame stays the size the window had when it began (the encoder's input is fixed): a window made
//! bigger or smaller afterwards is scaled into it with its aspect kept, black around it (convert.rs `fit_bgra`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::core::{IInspectable, Interface, Ref};
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11RenderTargetView, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BOX, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetAncestor, GetWindow, GetWindowLongW, GetWindowTextW, GetWindowThreadProcessId,
    IsIconic, IsWindow, IsWindowVisible, GA_ROOTOWNER, GWL_EXSTYLE, GW_OWNER, WS_EX_TOOLWINDOW,
};

use super::convert::Converter;
use crate::pipeline::{Capture, CaptureError, Captured};

/// Whether this Windows has the API at all (Windows 10 1803+).
/// Whether one window can be captured: the capture API and its window interop. Windows 10 1803 and 1809 (LTSC 2019,
/// build 17763) answer IsSupported, but their GraphicsCaptureItem factory has no IGraphicsCaptureItemInterop
/// ("interface not supported", LUCH-9C); one window takes 1903 or later.
pub fn supported() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
        && windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().is_ok()
}

/// The windows one could show alone, as Alt+Tab lists them: visible, titled, not cloaked (another virtual desktop,
/// a suspended app), not a tool window, at least 100 px each way, not Luch's own. Handle and title, front first.
pub fn windows() -> Vec<(isize, String)> {
    struct Found(Vec<(isize, String)>, u32);
    extern "system" fn each(hwnd: HWND, lp: LPARAM) -> windows::core::BOOL {
        // SAFETY: lp is the &mut Found passed below, alive for the call of EnumWindows.
        let found = unsafe { &mut *(lp.0 as *mut Found) };
        if let Some(title) = listed(hwnd, found.1) {
            found.0.push((hwnd.0 as isize, title));
        }
        true.into()
    }
    let mut found = Found(Vec::new(), std::process::id());
    // SAFETY: the callback only reads windows; `found` outlives the call.
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&mut found as *mut Found as isize)) };
    found.0
}

/// The window's title when it is one of those `windows()` lists.
fn listed(hwnd: HWND, me: u32) -> Option<String> {
    // SAFETY: plain queries of a window handle; out-values are locals.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        // An owned window (a dialog) or a tool window is part of another; Alt+Tab leaves them out too.
        if GetWindow(hwnd, GW_OWNER).is_ok_and(|o| !o.0.is_null())
            || GetAncestor(hwnd, GA_ROOTOWNER) != hwnd
            || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
        {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4).is_ok()
            && cloaked != 0
        {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == me {
            return None;
        }
        let mut buf = [0u16; 256];
        let n = GetWindowTextW(hwnd, &mut buf);
        let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if title.trim().is_empty() {
            return None;
        }
        // A minimized window has no size now, but comes back with one: listed.
        let big = IsIconic(hwnd).as_bool()
            || bounds(hwnd).is_some_and(|r| r.right - r.left >= 100 && r.bottom - r.top >= 100);
        big.then_some(title)
    }
}

/// The window as it is drawn on the desktop (without the invisible resize borders of Windows 10 and 11).
pub fn bounds(hwnd: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    // SAFETY: out-struct of the attribute's size.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
    }
    .ok()
    .map(|_| r)
}

/// The window `--window` names: its handle (decimal or 0x hex), or its title (whole, or a part only one has).
pub fn find(spec: &str) -> Result<isize, String> {
    let all = windows();
    let h = crate::cli::pick_window(&all, spec)?;
    // SAFETY: a plain check of a handle.
    if !unsafe { IsWindow(Some(HWND(h as *mut _))) }.as_bool() {
        // Closed between the pick and the start: as one closed during the show, nothing went wrong (pair.rs).
        return Err(format!("no window {spec}: it was closed"));
    }
    Ok(h)
}

/// The window's title now (for the session's messages).
pub fn title(hwnd: isize) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: a plain query into a local buffer.
    let n = unsafe { GetWindowTextW(HWND(hwnd as *mut _), &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// The size a minimized window has when it is shown again; None for a window that is not minimized.
fn restored_size(hwnd: isize) -> Option<SizeInt32> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowPlacement, WINDOWPLACEMENT};
    let hwnd = HWND(hwnd as *mut _);
    let mut p = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: plain queries of a window handle into an owned struct.
    unsafe {
        if !IsIconic(hwnd).as_bool() || GetWindowPlacement(hwnd, &mut p).is_err() {
            return None;
        }
    }
    let r = p.rcNormalPosition;
    Some(SizeInt32 {
        Width: r.right - r.left,
        Height: r.bottom - r.top,
    })
}

/// Pictures kept by us, as DDA's: a still window is encoded again from the last copy, and the copy never writes the
/// texture being encoded.
const POOL: usize = 2;
const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;

type Wake = Arc<(Mutex<bool>, Condvar)>;

pub struct Wgc {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    _item: GraphicsCaptureItem,
    device: IDirect3DDevice,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    wake: Wake,
    closed: Arc<AtomicBool>,
    hwnd: isize,
    /// The size the pool's buffers have now (the window's, after a Recreate).
    pool_size: SizeInt32,
    /// The session's frame: the window's size when it began, even.
    size: (u32, u32),
    out: Vec<ID3D11Texture2D>,
    next: usize,
    /// For a window whose size is not the frame's any more: a copy of its picture at its own size, the scaler into
    /// the frame, and a view to clear a frame with when no scaler could be made (the picture is then cropped).
    fit: Option<((u32, u32), ID3D11Texture2D, Option<Converter>)>,
}

impl Wgc {
    pub fn open(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        hwnd: isize,
    ) -> Result<Self, String> {
        let e = |what: &'static str| move |err: windows::core::Error| format!("{what}: {err}");
        if !supported() {
            return Err("this Windows cannot capture one window (Windows 10 1903 or later)".into());
        }
        // SAFETY: COM and WinRT calls on valid interfaces; the handle is checked by CreateForWindow.
        unsafe {
            let interop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                    .map_err(e("GraphicsCaptureItem"))?;
            let item: GraphicsCaptureItem = interop
                .CreateForWindow(HWND(hwnd as *mut _))
                .map_err(e("CreateForWindow"))?;
            let dxgi: IDXGIDevice = dev.cast().map_err(e("IDXGIDevice"))?;
            let device: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
                .and_then(|d| d.cast())
                .map_err(e("CreateDirect3D11DeviceFromDXGIDevice"))?;
            // A minimized window's item is its title bar's size: the window's own, as it comes back, is wanted.
            let pool_size = restored_size(hwnd).unwrap_or(item.Size().map_err(e("Size"))?);
            let size = (
                (pool_size.Width.max(64) as u32) & !1,
                (pool_size.Height.max(64) as u32) & !1,
            );
            let pool =
                Direct3D11CaptureFramePool::CreateFreeThreaded(&device, FORMAT, 2, pool_size)
                    .map_err(e("CreateFreeThreaded"))?;
            let wake: Wake = Arc::new((Mutex::new(false), Condvar::new()));
            let w = wake.clone();
            pool.FrameArrived(&TypedEventHandler::new(
                move |_: Ref<Direct3D11CaptureFramePool>, _: Ref<IInspectable>| {
                    let (m, c) = &*w;
                    *m.lock().unwrap() = true;
                    c.notify_one();
                    Ok(())
                },
            ))
            .map_err(e("FrameArrived"))?;
            let closed = Arc::new(AtomicBool::new(false));
            let (c, w) = (closed.clone(), wake.clone());
            item.Closed(&TypedEventHandler::new(
                move |_: Ref<GraphicsCaptureItem>, _: Ref<IInspectable>| {
                    c.store(true, Ordering::Relaxed);
                    w.1.notify_one();
                    Ok(())
                },
            ))
            .map_err(e("Closed"))?;
            let session = pool
                .CreateCaptureSession(&item)
                .map_err(e("CreateCaptureSession"))?;
            // Where the system allows it: no yellow border (Windows 11), the window's own rate up to 1 ms apart
            // (Windows 11 24H2), the pointer drawn in.
            let _ = session.SetIsBorderRequired(false);
            let _ = session.SetMinUpdateInterval(TimeSpan { Duration: 10_000 });
            let _ = session.SetIsCursorCaptureEnabled(true);
            let mut out = Vec::with_capacity(POOL);
            for _ in 0..POOL {
                out.push(texture(dev, size).map_err(e("CreateTexture2D"))?);
            }
            session.StartCapture().map_err(e("StartCapture"))?;
            Ok(Wgc {
                pool,
                session,
                _item: item,
                device,
                dev: dev.clone(),
                ctx: ctx.clone(),
                wake,
                closed,
                hwnd,
                pool_size,
                size,
                out,
                next: 0,
                fit: None,
            })
        }
    }

    /// The newest frame there is now, None when none came since the last.
    fn newest(&self) -> Option<windows::Graphics::Capture::Direct3D11CaptureFrame> {
        let mut last = None;
        while let Ok(f) = self.pool.TryGetNextFrame() {
            if let Some(old) = last.replace(f) {
                let _ = old.Close();
            }
        }
        last
    }

    /// Draws a picture of `content` size from `src` into `dst`, the session's frame: copied as it is when the window
    /// has the frame's size, scaled into it otherwise.
    fn draw(
        &mut self,
        src: &ID3D11Texture2D,
        content: (u32, u32),
        dst: &ID3D11Texture2D,
    ) -> windows::core::Result<()> {
        let region = |w: u32, h: u32| D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: w,
            bottom: h,
            back: 1,
        };
        // SAFETY: COM calls on valid textures of our device; the boxes lie inside both textures.
        unsafe {
            if content == self.size {
                self.ctx.CopySubresourceRegion(
                    dst,
                    0,
                    0,
                    0,
                    0,
                    src,
                    0,
                    Some(&region(content.0, content.1)),
                );
                return Ok(());
            }
            if self.fit.as_ref().is_none_or(|f| f.0 != content) {
                let copy = texture(&self.dev, content)?;
                let scaler = Converter::fit_bgra(&self.dev, &self.ctx, content, self.size)
                    .map_err(|e| eprintln!("[luch-win] no scaler for the window ({e}): cropped"))
                    .ok();
                self.fit = Some((content, copy, scaler));
            }
            let Some((_, copy, scaler)) = self.fit.as_mut() else {
                return Ok(());
            };
            self.ctx.CopySubresourceRegion(
                &*copy,
                0,
                0,
                0,
                0,
                src,
                0,
                Some(&region(content.0, content.1)),
            );
            match scaler {
                Some(s) => {
                    s.convert(copy)?;
                    self.ctx.CopyResource(dst, &s.nv12);
                }
                None => {
                    let mut rtv: Option<ID3D11RenderTargetView> = None;
                    self.dev.CreateRenderTargetView(dst, None, Some(&mut rtv))?;
                    if let Some(rtv) = rtv {
                        self.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 1.0]);
                    }
                    let (w, h) = (content.0.min(self.size.0), content.1.min(self.size.1));
                    self.ctx
                        .CopySubresourceRegion(dst, 0, 0, 0, 0, &*copy, 0, Some(&region(w, h)));
                }
            }
            Ok(())
        }
    }
}

fn texture(dev: &ID3D11Device, (w, h): (u32, u32)) -> windows::core::Result<ID3D11Texture2D> {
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
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: desc and out-pointer are valid.
    unsafe { dev.CreateTexture2D(&desc, None, Some(&mut t)) }?;
    Ok(t.unwrap())
}

impl Capture for Wgc {
    type Frame = ID3D11Texture2D;

    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn shown(&self) -> bool {
        super::sys::capture_now(Some(self.hwnd)) == crate::monitor::Capture::Screen
    }

    fn next(&mut self, timeout: Duration) -> Result<Captured<ID3D11Texture2D>, CaptureError> {
        let until = Instant::now() + timeout;
        let frame = loop {
            // The item's Closed does not come for a window whose process was ended: its handle tells.
            // SAFETY: a plain check of a handle.
            let gone = !unsafe { IsWindow(Some(HWND(self.hwnd as *mut _))) }.as_bool();
            if gone || self.closed.load(Ordering::Relaxed) {
                return Err(CaptureError::Ended("the window was closed".into()));
            }
            if let Some(f) = self.newest() {
                break f;
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(CaptureError::Timeout);
            }
            let (m, c) = &*self.wake;
            let mut arrived = m.lock().unwrap();
            if !*arrived {
                arrived = c.wait_timeout(arrived, left).unwrap().0;
            }
            *arrived = false;
        };
        let fatal = |e: windows::core::Error| CaptureError::Fatal(e.to_string());
        let at = frame.SystemRelativeTime().map_err(fatal)?.Duration;
        let content = frame.ContentSize().map_err(fatal)?;
        let src: ID3D11Texture2D = frame
            .Surface()
            .and_then(|s| s.cast::<IDirect3DDxgiInterfaceAccess>())
            // SAFETY: the surface is the frame's D3D11 texture on our device.
            .and_then(|a| unsafe { a.GetInterface() })
            .map_err(fatal)?;
        // The buffers follow the window's size, so that the next frames hold all of it.
        let resized =
            content.Width != self.pool_size.Width || content.Height != self.pool_size.Height;
        if resized && content.Width > 0 && content.Height > 0 {
            let _ = self.pool.Recreate(&self.device, FORMAT, 2, content);
            self.pool_size = content;
        }
        // What of the window the buffer holds: its size now, within the buffer it came in.
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: plain out-struct.
        unsafe { src.GetDesc(&mut desc) };
        let have = (
            (content.Width.max(1) as u32).min(desc.Width),
            (content.Height.max(1) as u32).min(desc.Height),
        );
        let dst = self.out[self.next].clone();
        self.next = (self.next + 1) % POOL;
        self.draw(&src, have, &dst).map_err(fatal)?;
        let _ = frame.Close();
        Ok(Captured {
            frame: dst,
            captured_us: (at.max(0) / 10) as u64,
        })
    }
}

impl Drop for Wgc {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}
