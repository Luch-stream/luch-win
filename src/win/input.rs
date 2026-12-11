//! The receiver's input injected here (PROTOCOL.md 4i): datagrams read off the session's video socket on a thread of
//! their own, turned into events (`crate::input::state`) and SendInput calls (`crate::input`), a stylus into a
//! synthetic pen where Windows has one (1809 and later). Nothing is injected before the grant, nor from anything but
//! the TV's video port (the socket is connected to it), nor with another token, nor in the clear once sealed input
//! was granted (version 1, the session's media key); the watchdog lets everything go when the TV falls silent with
//! something held.

use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

use crate::control::Stream;
use crate::input::map::WinKey;
use crate::input::{self, state::Tracker, wire, Geometry, Injector, Out, PenOut};

type CreateDevice =
    unsafe extern "system" fn(
        windows::Win32::UI::WindowsAndMessaging::POINTER_INPUT_TYPE,
        u32,
        windows::Win32::UI::Controls::POINTER_FEEDBACK_MODE,
    ) -> windows::Win32::UI::Controls::HSYNTHETICPOINTERDEVICE;
type InjectInput = unsafe extern "system" fn(
    windows::Win32::UI::Controls::HSYNTHETICPOINTERDEVICE,
    *const windows::Win32::UI::Controls::POINTER_TYPE_INFO,
    u32,
) -> windows::core::BOOL;
type DestroyDevice =
    unsafe extern "system" fn(windows::Win32::UI::Controls::HSYNTHETICPOINTERDEVICE);

/// user32's synthetic pointer calls, looked up at run time: Windows 10 before 1809 has none, and a program that
/// imported them would not start there.
fn pen_calls() -> Option<(CreateDevice, InjectInput, DestroyDevice)> {
    use windows::core::s;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    // SAFETY: user32 is loaded in every GUI process; the functions found have these signatures (winuser.h).
    unsafe {
        let user32 = GetModuleHandleW(windows::core::w!("user32.dll")).ok()?;
        let create = GetProcAddress(user32, s!("CreateSyntheticPointerDevice"))?;
        let inject = GetProcAddress(user32, s!("InjectSyntheticPointerInput"))?;
        let destroy = GetProcAddress(user32, s!("DestroySyntheticPointerDevice"))?;
        Some((
            std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateDevice>(create),
            std::mem::transmute::<unsafe extern "system" fn() -> isize, InjectInput>(inject),
            std::mem::transmute::<unsafe extern "system" fn() -> isize, DestroyDevice>(destroy),
        ))
    }
}

/// Whether a real pen can be injected here (the grant then accepts "pen").
pub fn pen_available() -> bool {
    pen_calls().is_some()
}

/// One synthetic pen for a session, as a tablet's: drawing programs see its pressure, tilt, rotation, barrel button
/// and eraser, and Windows Ink its hovering.
struct PenDevice {
    dev: windows::Win32::UI::Controls::HSYNTHETICPOINTERDEVICE,
    inject: InjectInput,
    destroy: DestroyDevice,
}

impl PenDevice {
    fn new() -> Option<PenDevice> {
        use windows::Win32::UI::Controls::POINTER_FEEDBACK_DEFAULT;
        use windows::Win32::UI::WindowsAndMessaging::PT_PEN;
        let (create, inject, destroy) = pen_calls()?;
        // SAFETY: a call found in user32 with its own signature; one pen.
        let dev = unsafe { create(PT_PEN, 1, POINTER_FEEDBACK_DEFAULT) };
        (!dev.is_invalid()).then_some(PenDevice {
            dev,
            inject,
            destroy,
        })
    }

    fn send(&self, p: &PenOut) {
        use windows::Win32::UI::Controls::{POINTER_TYPE_INFO, POINTER_TYPE_INFO_0};
        use windows::Win32::UI::Input::Pointer::{POINTER_FLAGS, POINTER_INFO, POINTER_PEN_INFO};
        use windows::Win32::UI::WindowsAndMessaging::PT_PEN;
        let info = POINTER_TYPE_INFO {
            r#type: PT_PEN,
            Anonymous: POINTER_TYPE_INFO_0 {
                penInfo: POINTER_PEN_INFO {
                    pointerInfo: POINTER_INFO {
                        pointerType: PT_PEN,
                        pointerId: 0,
                        pointerFlags: POINTER_FLAGS(p.flags),
                        ptPixelLocation: POINT { x: p.x, y: p.y },
                        ..Default::default()
                    },
                    penFlags: p.pen_flags,
                    penMask: p.mask,
                    pressure: p.pressure,
                    rotation: p.rotation,
                    tiltX: p.tilt.0,
                    tiltY: p.tilt.1,
                },
            },
        };
        // SAFETY: our device and one complete POINTER_TYPE_INFO.
        let ok = unsafe { (self.inject)(self.dev, &info, 1) };
        if !ok.as_bool() {
            eprintln!(
                "[luch-win] the pen: {}",
                windows::core::Error::from_thread()
            );
        }
    }
}

impl Drop for PenDevice {
    fn drop(&mut self) {
        // SAFETY: our device, not used after this.
        unsafe { (self.destroy)(self.dev) }
    }
}

/// A random token for the grant: it keeps out a blind injection from elsewhere on the LAN.
pub fn token() -> u64 {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 8];
    let _ = ring::rand::SystemRandom::new().fill(&mut b);
    u64::from_be_bytes(b).max(1)
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// One action as SendInput's INPUT (None for the pen, which goes its own way); `geo` clamps relative motion to the
/// monitor shown.
fn to_input(o: Out, geo: &Geometry) -> Option<INPUT> {
    // SAFETY: GetSystemMetrics and GetCursorPos take no pointers but the POINT here.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
        )
    };
    let absolute = |(x, y): (i32, i32)| {
        // 0..65535 over the whole virtual desktop
        let nx = ((x - vx) as i64 * 65535 / (vw - 1) as i64) as i32;
        let ny = ((y - vy) as i64 * 65535 / (vh - 1) as i64) as i32;
        mouse(
            nx,
            ny,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )
    };
    Some(match o {
        Out::Pen(_) => return None,
        Out::MoveTo(x, y) => absolute((x, y)),
        Out::MoveBy(dx, dy) => {
            let mut p = POINT::default();
            // SAFETY: a POINT of ours.
            let _ = unsafe { GetCursorPos(&mut p) };
            absolute(geo.clamp((p.x + dx, p.y + dy)))
        }
        Out::Button(b, down) => {
            let (flags, data) = match (b, down) {
                (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (0, false) => (MOUSEEVENTF_LEFTUP, 0),
                (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (x, true) => (MOUSEEVENTF_XDOWN, if x == 3 { 1 } else { 2 }),
                (x, false) => (MOUSEEVENTF_XUP, if x == 3 { 1 } else { 2 }),
            };
            mouse(0, 0, data, flags)
        }
        Out::Wheel { delta, horizontal } => mouse(
            0,
            0,
            delta,
            if horizontal {
                MOUSEEVENTF_HWHEEL
            } else {
                MOUSEEVENTF_WHEEL
            },
        ),
        Out::Key(WinKey::Scan(scan, extended), down) => {
            let mut f = KEYEVENTF_SCANCODE;
            if extended {
                f |= KEYEVENTF_EXTENDEDKEY;
            }
            if !down {
                f |= KEYEVENTF_KEYUP;
            }
            keyboard(0, scan, f)
        }
        Out::Key(WinKey::Vk(vk), down) => keyboard(
            vk,
            0,
            if down {
                KEYBD_EVENT_FLAGS(0)
            } else {
                KEYEVENTF_KEYUP
            },
        ),
    })
}

/// The actions in order: SendInput for runs of mouse and keyboard ones, the pen device for the pen's.
fn send(outs: &[Out], geo: &Geometry, pen: Option<&PenDevice>) {
    let mut batch: Vec<INPUT> = Vec::new();
    let flush = |batch: &mut Vec<INPUT>| {
        if !batch.is_empty() {
            // SAFETY: a slice of complete INPUTs and their size.
            unsafe { SendInput(batch, std::mem::size_of::<INPUT>() as i32) };
            batch.clear();
        }
    };
    for o in outs {
        match (o, pen) {
            (Out::Pen(p), Some(dev)) => {
                flush(&mut batch);
                dev.send(p);
            }
            _ => batch.extend(to_input(*o, geo)),
        }
    }
    flush(&mut batch);
}

/// What a session shows, for where the TV's input goes: it is looked at again while the session runs, so a new
/// resolution, a monitor moved in the layout or a window moved or resized is followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    /// An HMONITOR.
    Monitor(isize),
    /// The window shown alone.
    Window(isize),
}

impl Shown {
    /// Where it is on the virtual desktop now.
    pub fn geometry(self) -> Option<Geometry> {
        let r = match self {
            Shown::Monitor(m) => {
                use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                // SAFETY: a monitor handle and a MONITORINFO of ours with its size set.
                unsafe { GetMonitorInfoW(HMONITOR(m as *mut _), &mut mi) }
                    .as_bool()
                    .then_some(mi.rcMonitor)?
            }
            Shown::Window(h) => super::wgc::bounds(windows::Win32::Foundation::HWND(h as *mut _))?,
        };
        (r.right > r.left && r.bottom > r.top).then_some(Geometry {
            left: r.left,
            top: r.top,
            width: r.right - r.left,
            height: r.bottom - r.top,
        })
    }
}

/// The shown area's size as the grant says it (`area`), width << 32 | height: shared by the control channel's
/// thread (which answers `input_request`) and the input thread (which follows a new size).
pub fn pack_area(g: &Geometry) -> u64 {
    ((g.width.max(0) as u64) << 32) | g.height.max(0) as u64
}

pub fn unpack_area(a: u64) -> (u32, u32) {
    ((a >> 32) as u32, a as u32)
}

/// One session's input: the thread reading the video socket, and whether control is granted now.
pub struct Link {
    pub token: u64,
    pub granted: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// What the session and its control channel share about the TV's input.
pub struct Shared {
    /// The token every datagram carries.
    pub token: u64,
    /// Control granted now; the control channel's thread sets it too when it answers `input_request`.
    pub granted: Arc<AtomicBool>,
    /// The session's media key when the TV seals its input (`input::wants_sealed`): then only sealed datagrams count.
    pub sealed: Option<Vec<u8>>,
    /// The shown area's size for the grant (`pack_area`), followed when it changes.
    pub area: Arc<std::sync::atomic::AtomicU64>,
    /// The TV's name, for what the person is told when Windows refuses its input (`input::Cannot`).
    pub tv: String,
}

impl Link {
    /// Reads input off (a clone of) the video socket. Every 100 ms it follows `signals.allow_input` (the person's
    /// switch in the menu): granted when it is on, taken back (`grant: off`) when it goes off, told to the TV over
    /// `ctl`. `geo` is where `shown` was at the start; it is followed from there, and `shown` itself when the show
    /// sets another (its picture on a new device after the GPU went away).
    pub fn start(
        sock: UdpSocket,
        geo: Geometry,
        shown: Arc<std::sync::Mutex<Shown>>,
        signals: Arc<crate::pipeline::Signals>,
        ctl: Stream,
        shared: Shared,
    ) -> std::io::Result<Link> {
        let Shared {
            token,
            granted,
            sealed,
            area,
            tv,
        } = shared;
        sock.set_read_timeout(Some(Duration::from_millis(100)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let (g, s) = (granted.clone(), stop.clone());
        let mut geo = geo;
        let thread = std::thread::Builder::new()
            .name("luch-input".into())
            .spawn(move || {
                // Injected into the desktop the person sees (a UAC prompt or the lock screen otherwise refuse it).
                super::sys::follow_input_desktop();
                let key = sealed.as_deref().and_then(wire::key);
                let pen = PenDevice::new();
                let mut tracker = Tracker::new(token);
                let mut inj = Injector::new(geo);
                if pen.is_some() {
                    inj = inj.with_pen();
                }
                let pen_ok = pen.is_some();
                let mut buf = [0u8; 2048];
                let mut tick = Instant::now();
                let (mut said, mut said_err) = (false, false);
                let mut told = input::Told::default();
                let mut looked = Instant::now() - Duration::from_secs(1);
                while !s.load(Ordering::Relaxed) {
                    match sock.recv(&mut buf) {
                        Ok(n) => {
                            let granted = g.load(Ordering::Relaxed);
                            if let Ok(events) = input::take(
                                &buf[..n],
                                granted,
                                key.as_ref(),
                                &mut tracker,
                                Instant::now(),
                            ) {
                                let outs: Vec<Out> =
                                    events.iter().flat_map(|e| inj.apply(e)).collect();
                                if !said && granted && buf[..n].first() == Some(&wire::KIND_INPUT) {
                                    said = true;
                                    eprintln!("[luch-win] the TV's input arrives");
                                }
                                // What Windows would drop without a word (UIPI, the secure desktop) is told, looked
                                // at twice a second at most.
                                if !outs.is_empty()
                                    && looked.elapsed() >= Duration::from_millis(500)
                                {
                                    looked = Instant::now();
                                    let above = elevated_aimed();
                                    let now = input::Cannot::of(
                                        super::sys::input_desktop_opens(),
                                        above.as_ref().map(Option::as_deref),
                                    );
                                    if told.news(now.as_ref()) {
                                        if let Some(c) = now {
                                            let (title, text) = c.words(&tv, super::sys::ui_lang());
                                            eprintln!("[luch-win] {title}: {text}");
                                            super::tray::note(&title, &text, true);
                                        }
                                    }
                                }
                                send(&outs, &geo, pen.as_ref());
                            }
                        }
                        Err(e)
                            if !said_err
                                && !matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) =>
                        {
                            said_err = true;
                            eprintln!("[luch-win] input socket: {e}");
                        }
                        Err(_) => {}
                    }
                    if tick.elapsed() >= Duration::from_millis(100) {
                        tick = Instant::now();
                        // A new resolution or place: positions go there from now on, and the TV hears the size.
                        let now = *shown.lock().unwrap_or_else(|p| p.into_inner());
                        if let Some(now) = now.geometry().filter(|n| *n != geo) {
                            eprintln!("[luch-win] the TV's input goes to {now:?} now");
                            geo = now;
                            inj.geometry = Some(now);
                            area.store(pack_area(&now), Ordering::Relaxed);
                            if g.load(Ordering::Relaxed) {
                                let a = unpack_area(pack_area(&now));
                                let _ =
                                    ctl.write_line(&input::grant(token, a, pen_ok, key.is_some()));
                            }
                        }
                        let area = unpack_area(area.load(Ordering::Relaxed));
                        let (want, have) = (
                            signals.allow_input.load(Ordering::Relaxed),
                            g.load(Ordering::Relaxed),
                        );
                        if want && !have {
                            g.store(true, Ordering::Relaxed);
                            let r =
                                ctl.write_line(&input::grant(token, area, pen_ok, key.is_some()));
                            eprintln!("[luch-win] the TV may control this PC ({area:?}): {r:?}");
                        } else if !want && have {
                            g.store(false, Ordering::Relaxed);
                            let _ = ctl.write_line(&input::off());
                            eprintln!("[luch-win] control taken back from the TV");
                        }
                        let outs: Vec<Out> = if g.load(Ordering::Relaxed) {
                            tracker.watchdog(Instant::now())
                        } else {
                            tracker.release_all()
                        }
                        .iter()
                        .flat_map(|e| inj.apply(e))
                        .collect();
                        send(&outs, &geo, pen.as_ref());
                    }
                }
                let outs: Vec<Out> = tracker
                    .release_all()
                    .iter()
                    .flat_map(|e| inj.apply(e))
                    .collect();
                send(&outs, &geo, pen.as_ref());
            })?;
        Ok(Link {
            token,
            granted,
            stop,
            thread: Some(thread),
        })
    }
}

/// The program the input is aimed at (the window in front, which takes the keys, or the one under the pointer, which
/// takes the mouse) when it runs above Luch: as administrator while Luch does not, or closed to Luch altogether (Luch
/// may not even query its process: another account's administrator, SYSTEM). User Interface Privilege Isolation then drops
/// what SendInput sends it, without an error. `Some(name)` by its file's name, `Some(None)` unnamed; None when
/// neither is above Luch, or Luch runs as administrator itself.
fn elevated_aimed() -> Option<Option<String>> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, OpenProcess, OpenProcessToken,
        QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId, WindowFromPoint,
        GA_ROOT,
    };
    /// Whether the process's token is elevated; None when it cannot be read.
    fn elevated(p: HANDLE) -> Option<bool> {
        let mut t = HANDLE::default();
        // SAFETY: a process handle we hold; the token is closed below.
        unsafe { OpenProcessToken(p, TOKEN_QUERY, &mut t) }.ok()?;
        let mut e = TOKEN_ELEVATION::default();
        let mut n = 0u32;
        // SAFETY: `e` is a TOKEN_ELEVATION and its size is given.
        let r = unsafe {
            GetTokenInformation(
                t,
                TokenElevation,
                Some(&mut e as *mut TOKEN_ELEVATION as *mut _),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut n,
            )
        };
        // SAFETY: our token handle, not used after this.
        let _ = unsafe { CloseHandle(t) };
        r.ok()?;
        Some(e.TokenIsElevated != 0)
    }
    /// The process of a window when it is above Luch: Some(its name, if Luch may read it).
    fn above(pid: u32) -> Option<Option<String>> {
        // SAFETY: the handle is closed below. Not even this much access: closed to Luch, so above it.
        let p = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(p) => p,
            // Refused: another account's administrator, SYSTEM. Gone meanwhile (or anything else): nothing known.
            Err(e) if e.code() == windows::Win32::Foundation::ERROR_ACCESS_DENIED.to_hresult() => {
                return Some(None)
            }
            Err(_) => return None,
        };
        let up = elevated(p);
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        // SAFETY: `buf` holds `len` UTF-16 units.
        let named = unsafe {
            QueryFullProcessImageNameW(p, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
        };
        // SAFETY: our process handle, not used after this.
        let _ = unsafe { CloseHandle(p) };
        // Its token unread (a protected process: an anti-cheat game) says nothing: only an elevated one is above.
        if up != Some(true) {
            return None;
        }
        let path = if named.is_ok() {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        };
        let name = path.rsplit('\\').next().unwrap_or("").to_string();
        Some((!name.is_empty()).then_some(name))
    }
    // SAFETY: the pseudo handle of this process needs no closing.
    if elevated(unsafe { GetCurrentProcess() }) != Some(false) {
        return None; // Luch runs as administrator itself (or it is unknown): nothing is above it
    }
    // SAFETY: no pointers but locals.
    let windows = unsafe {
        let mut at = windows::Win32::Foundation::POINT::default();
        // UIPI goes by the process of the window hit, which may differ from its top window's.
        let hit = GetCursorPos(&mut at).ok().map(|_| WindowFromPoint(at));
        [
            Some(GetForegroundWindow()),
            hit,
            hit.map(|w| GetAncestor(w, GA_ROOT)),
        ]
    };
    // SAFETY: no arguments.
    let me = unsafe { GetCurrentProcessId() };
    let mut seen = Vec::new();
    for w in windows.into_iter().flatten().filter(|w| !w.is_invalid()) {
        let mut pid = 0u32;
        // SAFETY: a window handle and a local for its process id.
        unsafe { GetWindowThreadProcessId(w, Some(&mut pid)) };
        if pid == 0 || pid == me || seen.contains(&pid) {
            continue;
        }
        seen.push(pid);
        if let Some(a) = above(pid) {
            return Some(a);
        }
    }
    None
}

/// The receiver's `input_request`: granted when the person allows it, else refused for the session. `sealed` as
/// for `Link::start`.
pub fn answer(
    ctl: &Stream,
    signals: &crate::pipeline::Signals,
    token: u64,
    area: (u32, u32),
    sealed: bool,
    granted: &AtomicBool,
) {
    if signals.allow_input.load(Ordering::Relaxed) {
        granted.store(true, Ordering::Relaxed);
        let _ = ctl.write_line(&input::grant(token, area, pen_available(), sealed));
    } else {
        let _ = ctl.write_line(&input::refuse());
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On the PC (`--ignored`, by name, in a person's session, not elevated: an elevated test sees no window above
    /// itself): what the TV's input would be aimed at now, and what the person would be told. `LUCH_EXPECT`: `none`,
    /// `secure` (a UAC prompt or the lock screen up), `above:<file name>` (an administrator's window under the
    /// pointer, the name in any case), or `above:` (one whose program Luch may not even look at). Unset: only prints.
    #[test]
    #[ignore]
    fn what_the_input_is_aimed_at_now() {
        let opens = crate::win::sys::input_desktop_opens();
        let above = elevated_aimed();
        let now = input::Cannot::of(opens, above.as_ref().map(Option::as_deref));
        eprintln!("the input desktop opens: {opens}; above Luch: {above:?}; told: {now:?}");
        if let Some(c) = &now {
            let (title, text) = c.words("Living room TV", crate::lang::Lang::En);
            eprintln!("{title}: {text}");
        }
        let Ok(expect) = std::env::var("LUCH_EXPECT") else {
            return;
        };
        match expect.trim() {
            "none" => assert_eq!(now, None),
            "secure" => assert_eq!(now, Some(input::Cannot::SecureDesktop)),
            "above:" => assert_eq!(now, Some(input::Cannot::Elevated(None))),
            e if e.starts_with("above:") => match &now {
                Some(input::Cannot::Elevated(Some(name))) => {
                    assert!(name.eq_ignore_ascii_case(&e["above:".len()..]), "{name}")
                }
                other => panic!("expected {e}, told {other:?}"),
            },
            e => panic!("LUCH_EXPECT={e}: none, secure, above: or above:<name>"),
        }
    }

    /// On the PC (`--ignored`, by name: the count is the whole process's): following the input desktop again and
    /// again, and looking at it, leaves no handle behind, and neither do threads that followed it and ended (each
    /// show's input thread does).
    #[test]
    #[ignore]
    fn following_the_input_desktop_keeps_no_handles() {
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
        let count = || {
            let mut n = 0u32;
            // SAFETY: the pseudo handle of this process and a local for the count.
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) }.unwrap();
            n
        };
        assert!(crate::win::sys::follow_input_desktop());
        let before = count();
        for _ in 0..200 {
            assert!(crate::win::sys::follow_input_desktop());
            assert!(crate::win::sys::input_desktop_opens());
        }
        let after = count();
        eprintln!("handles: {before} before, {after} after 200 follows and looks");
        assert!(after <= before + 5, "{before} -> {after}");
        for _ in 0..50 {
            std::thread::spawn(|| {
                assert!(crate::win::sys::follow_input_desktop());
                assert!(crate::win::sys::follow_input_desktop());
            })
            .join()
            .unwrap();
        }
        let threads = count();
        eprintln!("handles: {threads} after 50 threads that followed twice and ended");
        assert!(threads <= before + 5, "{before} -> {threads}");
    }
}
