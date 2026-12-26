//! A game's picture straight from the game (direct.rs), while a game fills the monitor shown or is the one window
//! shown; the ordinary capture of the screen the rest of the time: another window in front, the game minimised, a
//! game that shows nothing or does not let the DLL in, an anti-cheat (crate::game). Followed on a thread of its own,
//! so that neither the look around nor the way into a game holds the show up.

mod direct;
pub mod vulkan;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Module32FirstW, Module32NextW, MODULEENTRY32W, TH32CS_SNAPMODULE,
};
use windows::Win32::System::Threading::{
    IsWow64Process, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindow,
};

use super::hdr::Light;
use super::sys::Qpc;
use crate::game;
use crate::pipeline::{CaptureError, Captured, Clock, Want};
pub(super) use direct::{shaders, CURSOR};
use direct::{Direct, Refused, Section};

/// How the show's picture is taken now ("DX12 Direct"), for the tray; None: the ordinary capture.
static NOW: Mutex<Option<String>> = Mutex::new(None);

pub fn now() -> Option<String> {
    NOW.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

fn say_now(how: Option<String>) {
    *NOW.lock().unwrap_or_else(|p| p.into_inner()) = how;
}

/// Turned off in the tray's menu.
pub static OFF: AtomicBool = AtomicBool::new(false);

fn env() -> Option<String> {
    std::env::var(game::ENV).ok().filter(|v| !v.is_empty())
}

/// What the show shows.
#[derive(Clone, Copy, Debug)]
pub enum Place {
    /// A monitor, where it is on the desktop.
    Monitor(RECT),
    Window(isize),
}

/// What the thread and the show's own share.
struct Common {
    direct: Mutex<Option<Direct>>,
    want: Mutex<Option<Want>>,
    /// The game is what the show shows now.
    front: AtomicBool,
    done: AtomicBool,
}

pub struct Games {
    c: Arc<Common>,
    qpc: Qpc,
    /// The last picture came from the game, and when.
    direct: Option<Instant>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// No picture of the game's for this long: the screen is shown again (a game that loads, or draws by another way).
const QUIET: Duration = Duration::from_secs(1);

impl Games {
    pub fn follow(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        place: Place,
        light: Light,
    ) -> Option<Games> {
        if env().is_some_and(|v| v == "off") {
            return None;
        }
        vulkan::refresh();
        let c = Arc::new(Common {
            direct: Mutex::new(None),
            want: Mutex::new(None),
            front: AtomicBool::new(false),
            done: AtomicBool::new(false),
        });
        let mut w = Watch {
            c: c.clone(),
            dev: dev.clone(),
            ctx: ctx.clone(),
            place,
            light,
            verdicts: HashMap::new(),
            mine: None,
            since: Instant::now(),
            vulkan: HashMap::new(),
            pointer: 0,
        };
        let thread = std::thread::Builder::new()
            .name("luch-game".into())
            .spawn(move || w.run())
            .ok()?;
        Some(Games {
            c,
            qpc: Qpc::new(),
            direct: None,
            thread: Some(thread),
        })
    }

    pub fn fit(&mut self, want: Want) {
        *self.c.want.lock().unwrap_or_else(|p| p.into_inner()) = Some(want);
    }

    /// The game's next picture, waited for `timeout` while the show is on the game's; None: the ordinary capture is
    /// to be asked.
    pub fn next(
        &mut self,
        timeout: Duration,
    ) -> Option<Result<Captured<ID3D11Texture2D>, CaptureError>> {
        let r = self.ask(timeout);
        if r.is_none() && self.direct.take().is_some() {
            say_now(None);
            eprintln!("[luch-win] the picture is the screen's again");
        }
        r
    }

    fn ask(
        &mut self,
        timeout: Duration,
    ) -> Option<Result<Captured<ID3D11Texture2D>, CaptureError>> {
        if !self.c.front.load(Ordering::Relaxed) {
            return None;
        }
        let mut held = self.c.direct.lock().unwrap_or_else(|p| p.into_inner());
        let d = held.as_mut()?;
        // Another encoder with another picture took over: the thread makes the game's anew.
        if *self.c.want.lock().unwrap_or_else(|p| p.into_inner()) != Some(d.want) {
            return None;
        }
        let quiet = self.direct.map(|t| t.elapsed());
        // Not shown from yet: only a look, the ordinary capture goes on meanwhile.
        let within = if quiet.is_some() {
            timeout
        } else {
            Duration::ZERO
        };
        match d.next(within) {
            // One left from before the game was away from the screen.
            Ok(Some((_, drawn)))
                if quiet.is_none()
                    && Clock::now_us(&self.qpc).saturating_sub(self.qpc.ticks_to_us(drawn))
                        > 300_000 =>
            {
                None
            }
            Ok(Some((frame, drawn))) => {
                let changed = d.changed();
                if quiet.is_none() || changed {
                    let (api, hdr, (w, h)) = d.game();
                    let how = game::label(api, hdr);
                    eprintln!("[luch-win] the picture is the game's own: {how}, {w}x{h}");
                    say_now(Some(how));
                }
                self.direct = Some(Instant::now());
                Some(Ok(Captured {
                    frame,
                    captured_us: self.qpc.ticks_to_us(drawn),
                }))
            }
            Ok(None) if quiet.is_some_and(|q| q < QUIET) => Some(Err(CaptureError::Timeout)),
            Ok(None) => None,
            Err(e) => {
                eprintln!(
                    "[luch-win] the game's own picture ended: {e} ({})",
                    d.words()
                );
                *held = None;
                None
            }
        }
    }
}

impl Drop for Games {
    fn drop(&mut self) {
        self.c.done.store(true, Ordering::Relaxed);
        if self.direct.is_some() {
            say_now(None);
        }
        let d = self
            .c
            .direct
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(d) = d {
            eprintln!("[luch-win] the game's own picture: {}", d.words());
        }
        // Not waited for: it may be on its way into a game, and lets go of that by itself.
        drop(self.thread.take());
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Verdict {
    /// Not a game, or one left alone.
    No,
    Yes,
    /// It did not work; asked again at the time, `n` times it failed.
    Later(Instant, u32),
}

struct Watch {
    c: Arc<Common>,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    place: Place,
    light: Light,
    verdicts: HashMap<u32, Verdict>,
    /// The game Luch is in: its section, its process, what was asked of it.
    mine: Option<(Arc<Section>, u32, Want)>,
    since: Instant,
    /// Games that load Vulkan and not our layer: their paths.
    vulkan: HashMap<u32, String>,
    /// The pointer whose picture the DLL has (its HCURSOR).
    pointer: isize,
}

impl Watch {
    fn run(&mut self) {
        // Several window sizes and DPIs: measured in real pixels (a thread's own awareness, the process's kept).
        // SAFETY: a plain call for this thread.
        unsafe {
            windows::Win32::UI::HiDpi::SetThreadDpiAwarenessContext(
                windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            );
        }
        let mut looked: Option<Instant> = None;
        let mut game: Option<(HWND, u32)> = None;
        while !self.c.done.load(Ordering::Relaxed) {
            if looked.is_none_or(|t| t.elapsed() >= Duration::from_millis(200)) {
                looked = Some(Instant::now());
                game = self.look();
            }
            let on = game.is_some_and(|(h, pid)| self.keep(h, pid));
            self.c.front.store(on, Ordering::Relaxed);
            if let (false, Some((s, ..))) = (on, &self.mine) {
                s.on(false);
            }
            std::thread::sleep(Duration::from_millis(if on { 6 } else { 100 }));
        }
    }

    /// The window that is all the show shows, and its process.
    fn look(&self) -> Option<(HWND, u32)> {
        if OFF.load(Ordering::Relaxed) {
            return None;
        }
        // SAFETY: plain queries of window handles, out-values are locals.
        unsafe {
            let h = match self.place {
                Place::Monitor(m) => {
                    let h = GetForegroundWindow();
                    let r = client(h)?;
                    (r.left <= m.left
                        && r.top <= m.top
                        && r.right >= m.right
                        && r.bottom >= m.bottom)
                        .then_some(h)?
                }
                Place::Window(h) => HWND(h as *mut _),
            };
            if !IsWindow(Some(h)).as_bool() || IsIconic(h).as_bool() {
                return None;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(h, Some(&mut pid));
            (pid != 0).then_some((h, pid))
        }
    }

    /// The game's pictures asked for and the pointer told, the DLL put into it first when it is not there. Whether
    /// its pictures are to be shown.
    fn keep(&mut self, h: HWND, pid: u32) -> bool {
        let Some(want) = *self.c.want.lock().unwrap_or_else(|p| p.into_inner()) else {
            return false;
        };
        if let Some((s, p, w)) = &self.mine {
            if *p == pid && *w == want && s.alive() {
                s.on(true);
                tell_pointer(s, h, &mut self.pointer);
                return true;
            }
            self.mine = None;
            // It worked for a while (a Vulkan game changed its size): no failure to wait longer after.
            if self.since.elapsed() > Duration::from_secs(10) {
                self.verdicts.insert(pid, Verdict::Yes);
            }
            // The show's thread may be waiting for a picture of it: a moment at most.
            let old = self
                .c
                .direct
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take();
            if let Some(d) = old {
                eprintln!("[luch-win] the game's own picture ended: {}", d.words());
            }
        }
        let verdict = match self.verdicts.get(&pid) {
            Some(v) => *v,
            None => {
                let v = verdict(pid, &mut self.vulkan);
                self.verdicts.insert(pid, v);
                if v == Verdict::No {
                    self.next_start(pid);
                }
                v
            }
        };
        let tried = match verdict {
            Verdict::No => return false,
            Verdict::Later(at, _) if Instant::now() < at => return false,
            Verdict::Later(_, n) => n,
            Verdict::Yes => 0,
        };
        self.pointer = 0;
        match Direct::attach(&self.dev, &self.ctx, pid, h.0 as isize, want, self.light) {
            Ok(d) => {
                let (api, _, (w, hh)) = d.game();
                eprintln!(
                    "[luch-win] in the game: {} {w}x{hh}, asked for {}x{}{}",
                    game::label(api, false),
                    want.width,
                    want.height,
                    if want.ten { " HDR" } else { "" }
                );
                // Tried again soon if it stops, later and later if it keeps stopping.
                self.verdicts
                    .insert(pid, again(tried, Duration::from_secs(2)));
                let section = d.section();
                section.on(true);
                self.mine = Some((section, pid, want));
                self.since = Instant::now();
                self.vulkan.remove(&pid);
                *self.c.direct.lock().unwrap_or_else(|p| p.into_inner()) = Some(d);
                true
            }
            Err(Refused::Busy) => {
                self.verdicts
                    .insert(pid, again(tried, Duration::from_millis(300)));
                false
            }
            Err(Refused::Said(e)) => {
                eprintln!("[luch-win] the game's own picture not taken, the screen's goes on: {e}");
                self.next_start(pid);
                self.verdicts
                    .insert(pid, again(tried, Duration::from_secs(5)));
                false
            }
        }
    }
}

impl Watch {
    /// A game that draws with Vulkan and started without our layer has it from its next start.
    fn next_start(&mut self, pid: u32) {
        let Some(path) = self.vulkan.remove(&pid) else {
            return;
        };
        match vulkan::list(&path) {
            Ok(true) => {
                eprintln!("[luch-win] {path}: a Vulkan game, its own picture from its next start")
            }
            Ok(false) => {}
            Err(e) => {
                eprintln!("[luch-win] {path}: a Vulkan game, its picture is the screen's: {e}")
            }
        }
    }
}

/// After failure number `n`: twice as long each time, not at all after the sixth.
fn again(n: u32, first: Duration) -> Verdict {
    if n >= 6 {
        Verdict::No
    } else {
        Verdict::Later(Instant::now() + first * (1 << n), n + 1)
    }
}

/// The window's inside on the desktop.
fn client(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    let mut p = POINT::default();
    // SAFETY: plain queries of a window handle (a stale one fails), out-values are locals.
    unsafe {
        GetClientRect(h, &mut r).ok()?;
        ClientToScreen(h, &mut p).ok().ok()?;
    }
    (r.right > 0 && r.bottom > 0).then_some(RECT {
        left: p.x,
        top: p.y,
        right: p.x + r.right,
        bottom: p.y + r.bottom,
    })
}

/// Whether the DLL goes into the program `pid`: a 64-bit game with DirectX and no anti-cheat known to us. One with an
/// anti-cheat is said to the person, once while Luch runs.
fn verdict(pid: u32, vulkan: &mut HashMap<u32, String>) -> Verdict {
    let Some((path, narrow)) = program(pid) else {
        // Not ours to look at (another user's, an anti-cheat's protection).
        return Verdict::No;
    };
    let extra = env();
    if !game::is_game(&path, &listed(), extra.as_deref()) {
        return Verdict::No;
    }
    let beside: Vec<String> = game::folders(&path)
        .iter()
        .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
        .map(|f| f.file_name().to_string_lossy().into_owned())
        .collect();
    let mut guard = game::guarded(&path, beside.iter().map(String::as_str));
    let mut loaded = Vec::new();
    if guard.is_none() && !narrow {
        loaded = modules(pid);
        guard = game::guarded(&path, loaded.iter().map(|m| m.0.as_str()));
    }
    let name = path
        .rsplit('\\')
        .next()
        .unwrap_or("")
        .trim_end_matches(".exe")
        .to_string();
    if let Some(g) = guard {
        eprintln!("[luch-win] {path}: {g}, its picture is the screen's");
        static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let mut said = SAID.lock().unwrap_or_else(|p| p.into_inner());
        if !said.contains(&path) {
            said.push(path.clone());
            super::tray::game_guarded(&name, g);
        }
        return Verdict::No;
    }
    if narrow {
        eprintln!("[luch-win] {path}: a 32-bit game, its picture is the screen's");
        return Verdict::No;
    }
    let has = |dll: &str| loaded.iter().any(|m| m.0.to_lowercase().ends_with(dll));
    let layer = loaded.iter().any(|m| {
        let n = m.0.rsplit('\\').next().unwrap_or("").to_lowercase();
        n.starts_with("luch-game-")
    });
    if has(r"\vulkan-1.dll") {
        if layer {
            return Verdict::Yes;
        }
        vulkan.insert(pid, path.clone());
    }
    if has(r"\dxgi.dll") && (has(r"\d3d12.dll") || has(r"\d3d11.dll")) {
        Verdict::Yes
    } else if has(r"\vulkan-1.dll") {
        Verdict::No
    } else {
        // Started just now, or draws by OpenGL.
        again(0, Duration::from_secs(3))
    }
}

/// The program's path, and whether it is a 32-bit one.
fn program(pid: u32) -> Option<(String, bool)> {
    let mut buf = [0u16; 1024];
    let mut n = buf.len() as u32;
    let mut narrow = windows::core::BOOL(0);
    // SAFETY: a handle opened and closed here, buffers of the sizes given.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let r = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_WIN32,
            windows::core::PWSTR(buf.as_mut_ptr()),
            &mut n,
        )
        .and_then(|()| IsWow64Process(h, &mut narrow));
        let _ = CloseHandle(h);
        r.ok()?;
    }
    Some((
        String::from_utf16_lossy(&buf[..n as usize]),
        narrow.as_bool(),
    ))
}

/// The modules loaded into `pid`: their paths and where they are.
fn modules(pid: u32) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut m = MODULEENTRY32W {
        dwSize: std::mem::size_of::<MODULEENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: a snapshot made and closed here; the entry says its size.
    unsafe {
        // ERROR_BAD_LENGTH while modules come and go: asked again (its documentation).
        let Some(s) = (0..5).find_map(|_| CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid).ok())
        else {
            return out;
        };
        let mut r = Module32FirstW(s, &mut m);
        while r.is_ok() {
            let end = m.szExePath.iter().position(|&c| c == 0).unwrap_or(0);
            out.push((
                String::from_utf16_lossy(&m.szExePath[..end]),
                m.modBaseAddr as usize,
            ));
            r = Module32NextW(s, &mut m);
        }
        let _ = CloseHandle(s);
    }
    out
}

/// The games Windows knows this person plays (GameConfigStore, what the Game Bar remembers).
fn listed() -> Vec<String> {
    use windows::core::{w, HSTRING, PCWSTR, PWSTR};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
        RRF_RT_REG_SZ,
    };
    let mut out = Vec::new();
    // SAFETY: registry reads into buffers of the sizes given; the key is closed.
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"System\GameConfigStore\Children"),
            None,
            KEY_READ,
            &mut k,
        )
        .is_err()
        {
            return out;
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut n = name.len() as u32;
            if RegEnumKeyExW(
                k,
                i,
                Some(PWSTR(name.as_mut_ptr())),
                &mut n,
                None,
                None,
                None,
                None,
            )
            .is_err()
            {
                break;
            }
            let mut v = [0u16; 1024];
            let mut bytes = (v.len() * 2) as u32;
            if RegGetValueW(
                k,
                PCWSTR(name.as_ptr()),
                &HSTRING::from("MatchedExeFullPath"),
                RRF_RT_REG_SZ,
                None,
                Some(v.as_mut_ptr().cast()),
                Some(&mut bytes),
            )
            .is_ok()
            {
                let end = v.iter().position(|&c| c == 0).unwrap_or(v.len());
                out.push(String::from_utf16_lossy(&v[..end]));
            }
        }
        let _ = RegCloseKey(k);
    }
    out
}

/// The pointer Windows shows now over the area `r` of the desktop: its picture, and where it is as parts of the area.
pub(super) fn pointer_over(r: RECT) -> Option<(Pointer, [f32; 4])> {
    use windows::Win32::UI::WindowsAndMessaging::{GetCursorInfo, CURSORINFO, CURSOR_SHOWING};
    let mut ci = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: an owned out-struct that says its size.
    let shown = unsafe { GetCursorInfo(&mut ci) }.is_ok()
        && ci.flags.0 & CURSOR_SHOWING.0 != 0
        && !ci.hCursor.is_invalid();
    if !shown {
        return None;
    }
    let p = pointer_picture(ci.hCursor)?;
    let (w, h) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
    let at = [
        (ci.ptScreenPos.x - r.left - p.hot.0) as f32 / w,
        (ci.ptScreenPos.y - r.top - p.hot.1) as f32 / h,
        p.size.0 as f32 / w,
        p.size.1 as f32 / h,
    ];
    Some((p, at))
}

/// The pointer over the game, for the DLL to draw: the game's own picture has none.
fn tell_pointer(d: &Section, h: HWND, had: &mut isize) {
    let Some((p, at)) = client(h).and_then(pointer_over) else {
        d.pointer(None);
        return d.pointer_at(None);
    };
    if *had != p.id {
        *had = p.id;
        d.pointer_is(p.size, &p.pixels);
    }
    d.pointer_at(Some(at));
    d.pointer(Some((p, at)));
}

#[derive(Clone)]
pub(super) struct Pointer {
    /// Its HCURSOR.
    pub id: isize,
    pub size: (u32, u32),
    hot: (i32, i32),
    pub pixels: Arc<Vec<u32>>,
}

/// The pointer's picture at the size the monitor's scale gives it, drawn over black and over white (game::pointer);
/// kept for the last one asked.
fn pointer_picture(cursor: windows::Win32::UI::WindowsAndMessaging::HCURSOR) -> Option<Pointer> {
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetObjectW, SelectObject,
        BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
    use windows::Win32::UI::WindowsAndMessaging::{
        DrawIconEx, GetIconInfo, DI_NORMAL, ICONINFO, SM_CXCURSOR,
    };
    thread_local! {
        static LAST: std::cell::RefCell<Option<(isize, Option<Pointer>)>> =
            const { std::cell::RefCell::new(None) };
    }
    let key = cursor.0 as isize;
    if let Some(p) = LAST.with_borrow(|l| {
        l.as_ref()
            .filter(|(k, _)| *k == key)
            .map(|(_, p)| p.clone())
    }) {
        return p;
    }
    // SAFETY: GDI objects made, selected out and deleted here; the bitmap's bits are read within its size.
    let made = (|| unsafe {
        let mut ii = ICONINFO::default();
        GetIconInfo(cursor.into(), &mut ii).ok()?;
        let mut bm = BITMAP::default();
        let probe = if ii.hbmColor.is_invalid() {
            ii.hbmMask
        } else {
            ii.hbmColor
        };
        GetObjectW(
            probe.into(),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut _),
        );
        for b in [ii.hbmColor, ii.hbmMask] {
            if !b.is_invalid() {
                let _ = DeleteObject(b.into());
            }
        }
        let natural = bm.bmWidth.max(1);
        let want = GetSystemMetricsForDpi(SM_CXCURSOR, GetDpiForSystem())
            .max(natural)
            .min(CURSOR as i32);
        let k = want as f32 / natural as f32;
        let n = (want * want) as usize;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: want,
                biHeight: -want,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let dc = CreateCompatibleDC(None);
        let bmp = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        let out = bmp.ok().map(|bmp| {
            let old = SelectObject(dc, bmp.into());
            let px = std::slice::from_raw_parts_mut(bits.cast::<u32>(), n);
            let mut over = |under: u32| {
                px.fill(under);
                let _ = DrawIconEx(dc, 0, 0, cursor.into(), want, want, 0, None, DI_NORMAL);
                let _ = windows::Win32::Graphics::Gdi::GdiFlush();
                px.to_vec()
            };
            let (b, w) = (over(0), over(0xff_ffff));
            SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
            Pointer {
                id: key,
                size: (want as u32, want as u32),
                hot: (
                    (ii.xHotspot as f32 * k) as i32,
                    (ii.yHotspot as f32 * k) as i32,
                ),
                pixels: Arc::new(game::pointer(&b, &w)),
            }
        });
        let _ = DeleteDC(dc);
        out
    })();
    LAST.set(Some((key, made.clone())));
    made
}
