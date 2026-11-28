//! Luch in the notification area, as the Mac app's menu bar item and the GNOME extension: the TVs on the LAN (found
//! with mDNS, and the ones added for Explorer's menu), a click shows this PC's screen on one, the same click or Stop
//! ends it; the heat badge, starting with Windows and Explorer's "Show on TV" as items. What happens is said in a
//! notification (Allow on the TV, a refusal, the end).
//!
//! One UI thread owns the window and the menu; the search and each mirroring session run on threads of their own and
//! post to the window when something is to be said.

use std::net::SocketAddrV4;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateDIBSection, DeleteObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    DIB_RGB_COLORS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::cli::Options;
use crate::mdns::Found;
use crate::pipeline::Signals;
use crate::shell::{self, Key};

const WM_TRAY: u32 = WM_APP + 1;
const WM_NOTE: u32 = WM_APP + 2;

const ID_STOP: usize = 1;
const ID_SEARCH: usize = 2;
const ID_WATCH: usize = 3;
const ID_AUTOSTART: usize = 4;
const ID_EXPLORER: usize = 5;
const ID_QUIT: usize = 6;
const ID_TV: usize = 1000;

/// A TV is listed this long after its last answer: a few searches may go unanswered on Wi-Fi.
const KEEP: Duration = Duration::from_secs(70);
const SEARCH_EVERY: Duration = Duration::from_secs(15);
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// The words, in English or Russian as Windows speaks.
struct Words {
    showing_on: &'static str,
    none_yet: &'static str,
    stop: &'static str,
    search: &'static str,
    watch: &'static str,
    autostart: &'static str,
    explorer: &'static str,
    quit: &'static str,
    allow: &'static str,
    ended: &'static str,
    failed: &'static str,
    explorer_done: &'static str,
    started: &'static str,
}

const EN: Words = Words {
    showing_on: "Showing on",
    none_yet: "No TVs found yet",
    stop: "Stop Showing",
    search: "Search Again",
    watch: "Watch the TV's Heat and Battery",
    autostart: "Start with Windows",
    explorer: "Add \"Show on TV\" to Explorer's Menu",
    quit: "Quit Luch",
    allow: "Allow this PC on the TV",
    ended: "Showing ended",
    failed: "Could not show the screen",
    explorer_done: "\"Show on TV\" is in Explorer's menu and in Send To for",
    started: "Luch is in the notification area: click it to pick a TV",
};

const RU: Words = Words {
    showing_on: "Показывает на",
    none_yet: "ТВ пока не найдены",
    stop: "Остановить показ",
    search: "Искать ещё раз",
    watch: "Следить за нагревом и батареей ТВ",
    autostart: "Запускать вместе с Windows",
    explorer: "Добавить «Показать на ТВ» в меню Проводника",
    quit: "Выйти из Luch",
    allow: "Разрешите этот ПК на ТВ",
    ended: "Показ закончен",
    failed: "Не получилось показать экран",
    explorer_done: "«Показать на ТВ» теперь в меню Проводника и в «Отправить» для",
    started: "Luch в области уведомлений: нажмите на значок, чтобы выбрать ТВ",
};

fn words() -> &'static Words {
    // SAFETY: no arguments.
    let lang = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
    if lang & 0x3FF == 0x19 {
        &RU
    } else {
        &EN
    }
}

struct Session {
    name: String,
    to: SocketAddrV4,
    signals: Arc<Signals>,
}

#[derive(Default)]
struct Shared {
    found: Vec<(Found, Instant)>,
    session: Option<Session>,
    notes: Vec<(String, String, bool)>,
    watch_device: bool,
}

fn shared() -> &'static Mutex<Shared> {
    static S: OnceLock<Mutex<Shared>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Shared::default()))
}

static WINDOW: AtomicIsize = AtomicIsize::new(0);
static QUITTING: AtomicBool = AtomicBool::new(false);

/// Wakes the search thread for an immediate search.
fn search_now() -> &'static (Mutex<bool>, Condvar) {
    static S: OnceLock<(Mutex<bool>, Condvar)> = OnceLock::new();
    S.get_or_init(|| (Mutex::new(false), Condvar::new()))
}

fn hwnd() -> HWND {
    HWND(WINDOW.load(Ordering::Relaxed) as *mut _)
}

/// Says something in a notification, from any thread.
fn note(title: &str, text: &str, warn: bool) {
    shared()
        .lock()
        .unwrap()
        .notes
        .push((title.into(), text.into(), warn));
    // SAFETY: posting to our own window; fails harmlessly once it is gone.
    let _ = unsafe { PostMessageW(Some(hwnd()), WM_NOTE, WPARAM(0), LPARAM(0)) };
}

// ---- settings -------------------------------------------------------------------------------------------------

fn settings_file() -> Option<std::path::PathBuf> {
    std::env::var_os("APPDATA").map(|d| std::path::PathBuf::from(d).join("Luch").join("tray.json"))
}

fn load_settings() {
    let v: serde_json::Value = settings_file()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    shared().lock().unwrap().watch_device = v["watch_device"].as_bool().unwrap_or(false);
}

fn save_settings() {
    let watch = shared().lock().unwrap().watch_device;
    if let Some(f) = settings_file() {
        let _ = f.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(f, serde_json::json!({ "watch_device": watch }).to_string());
    }
}

fn exe() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

fn autostart() -> bool {
    let mut size = 0u32;
    // SAFETY: asks only for the size; no buffer.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            w!("Luch"),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
    }
    .is_ok()
}

fn set_autostart(on: bool) {
    if on {
        let _ = super::shell::set_key(&Key {
            path: RUN_KEY.into(),
            values: vec![("Luch", format!("\"{}\" --autostart", exe()))],
        });
    } else {
        // SAFETY: deletes one value of our own under HKCU.
        let _ =
            unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(RUN_KEY), w!("Luch")) };
    }
}

// ---- the icon -------------------------------------------------------------------------------------------------

/// Luch's mark, drawn at `size` pixels: a dot with a wave on each side, light for the dark taskbar, amber while
/// showing.
fn icon(size: i32, active: bool) -> HICON {
    let n = size.max(16) as usize;
    let (r, g, b) = if active {
        (0xFF, 0xB0, 0x20)
    } else {
        (0xF2, 0xF2, 0xF2)
    };
    let mut px = vec![0u32; n * n];
    let c = (n as f32 - 1.0) / 2.0;
    let unit = n as f32 / 2.0;
    for y in 0..n {
        for x in 0..n {
            let (dx, dy) = (x as f32 - c, y as f32 - c);
            let d = (dx * dx + dy * dy).sqrt() / unit;
            let side = dx.abs() / unit;
            // coverage of the dot, and of two arcs left and right of it (within ±50° of the horizontal)
            let mut a: f32 = (0.22 - d) * unit + 0.5;
            if dy.abs() < dx.abs() * 1.2 && side > 0.25 {
                for ring in [0.55f32, 0.88] {
                    a = a.max(0.10 * unit - (d - ring).abs() * unit + 0.5);
                }
            }
            let a = a.clamp(0.0, 1.0);
            let al = (a * 255.0) as u32;
            let pm = |v: u32| v * al / 255;
            px[y * n + x] = (al << 24) | (pm(r) << 16) | (pm(g) << 8) | pm(b);
        }
    }
    // SAFETY: a top-down 32-bit DIB section of n x n filled from `px`, and an all-zero mask; the icon copies both.
    unsafe {
        let mut bits = std::ptr::null_mut();
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: n as i32,
                biHeight: -(n as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let Ok(color) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            return LoadIconW(None, IDI_APPLICATION).unwrap_or_default();
        };
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, n * n);
        let mask_bits = vec![0u8; n * n / 8 + n];
        let mask = CreateBitmap(
            n as i32,
            n as i32,
            1,
            1,
            Some(mask_bits.as_ptr() as *const _),
        );
        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask,
            hbmColor: color,
        };
        let h = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mask.into());
        h
    }
}

fn wide<const N: usize>(text: &str) -> [u16; N] {
    let mut out = [0u16; N];
    for (i, c) in text.encode_utf16().take(N - 1).enumerate() {
        out[i] = c;
    }
    out
}

fn base_data() -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd(),
        uID: 1,
        ..Default::default()
    }
}

/// The icon and its tooltip as things are now.
fn show_icon(add: bool) {
    let s = shared().lock().unwrap();
    let w = words();
    let tip = match &s.session {
        Some(m) => format!("Luch: {} {}", w.showing_on, m.name),
        None => "Luch".into(),
    };
    // SAFETY: GetSystemMetrics has no pointers.
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) };
    let mut d = base_data();
    d.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE;
    d.uCallbackMessage = WM_TRAY;
    d.hIcon = icon(size, s.session.is_some());
    d.szTip = wide(&tip);
    drop(s);
    // SAFETY: a complete NOTIFYICONDATAW for our window.
    unsafe {
        let _ = Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &d);
        let _ = DestroyIcon(d.hIcon);
    }
}

fn balloon(title: &str, text: &str, warn: bool) {
    let mut d = base_data();
    d.uFlags = NIF_INFO;
    d.szInfoTitle = wide(title);
    d.szInfo = wide(text);
    d.dwInfoFlags = if warn { NIIF_WARNING } else { NIIF_INFO };
    // SAFETY: as above.
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
}

// ---- the work threads -----------------------------------------------------------------------------------------

/// Every receiver found lately, then the ones added for Explorer's menu that did not answer (by address).
fn tvs() -> Vec<(String, SocketAddrV4)> {
    let now = Instant::now();
    let s = shared().lock().unwrap();
    let mut out: Vec<(String, SocketAddrV4)> = s
        .found
        .iter()
        .filter(|(_, at)| now.duration_since(*at) < KEEP)
        .map(|(f, _)| (f.name.clone(), f.to))
        .collect();
    drop(s);
    for r in super::shell::receivers() {
        if !out.iter().any(|(_, to)| to.ip() == r.to.ip()) {
            out.push((r.name, r.to));
        }
    }
    out
}

fn search_loop() {
    loop {
        if QUITTING.load(Ordering::Relaxed) {
            return;
        }
        {
            let list = super::sys::find_receivers(false);
            let now = Instant::now();
            let mut s = shared().lock().unwrap();
            for (f, _) in list {
                s.found.retain(|(x, _)| x.id != f.id);
                s.found.push((f, now));
            }
            s.found.sort_by_key(|f| f.0.name.to_lowercase());
        }
        let (lock, cv) = search_now();
        let mut asked = lock.lock().unwrap();
        if !*asked {
            asked = cv.wait_timeout(asked, SEARCH_EVERY).unwrap().0;
        }
        *asked = false;
    }
}

/// Ends the running session, if any, and waits a moment for it to let go of the screen and the encoder.
fn stop_session() {
    let signals = shared()
        .lock()
        .unwrap()
        .session
        .as_ref()
        .map(|m| m.signals.clone());
    if let Some(sig) = signals {
        sig.stop.store(true, Ordering::Relaxed);
        let until = Instant::now() + Duration::from_secs(3);
        while shared().lock().unwrap().session.is_some() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn start_session(name: String, to: SocketAddrV4) {
    std::thread::spawn(move || {
        stop_session();
        let signals = Arc::new(Signals::default());
        let watch_device = {
            let mut s = shared().lock().unwrap();
            s.session = Some(Session {
                name: name.clone(),
                to,
                signals: signals.clone(),
            });
            s.watch_device
        };
        note("", "", false); // the icon turns amber
        let o = Options {
            to,
            from: None,
            output: 0,
            codec: String::new(),
            size: None,
            watch_device,
        };
        let w = words();
        let r = super::run_with(&o, signals.clone(), &mut || note(&name, w.allow, false));
        shared().lock().unwrap().session = None;
        match r {
            Ok(()) => note(&name, w.ended, false),
            Err(e) => note(w.failed, &format!("{name}: {e}"), true),
        }
    });
}

// ---- the menu -------------------------------------------------------------------------------------------------

fn add(menu: HMENU, id: usize, text: &str, checked: bool, enabled: bool) {
    let mut flags = MF_STRING;
    if checked {
        flags |= MF_CHECKED;
    }
    if !enabled {
        flags |= MF_GRAYED;
    }
    // SAFETY: a menu of ours; the text is copied.
    let _ = unsafe { AppendMenuW(menu, flags, id, &HSTRING::from(text)) };
}

fn separator(menu: HMENU) {
    // SAFETY: as above.
    let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
}

fn show_menu() {
    let w = words();
    let list = tvs();
    let (showing, watch) = {
        let s = shared().lock().unwrap();
        (
            s.session.as_ref().map(|m| (m.name.clone(), m.to)),
            s.watch_device,
        )
    };
    // SAFETY: a popup menu made, shown and destroyed here, on the window's thread.
    unsafe {
        let Ok(menu) = CreatePopupMenu() else { return };
        match &showing {
            Some((name, _)) => add(menu, 0, &format!("{} {name}", w.showing_on), false, false),
            None => add(menu, 0, "Luch", false, false),
        }
        separator(menu);
        if list.is_empty() {
            add(menu, 0, w.none_yet, false, false);
        }
        for (i, (name, to)) in list.iter().enumerate() {
            let on = showing.as_ref().is_some_and(|(_, t)| t == to);
            add(menu, ID_TV + i, name, on, true);
        }
        separator(menu);
        if showing.is_some() {
            add(menu, ID_STOP, w.stop, false, true);
        }
        add(menu, ID_SEARCH, w.search, false, true);
        separator(menu);
        add(menu, ID_WATCH, w.watch, watch, true);
        add(menu, ID_AUTOSTART, w.autostart, autostart(), true);
        add(menu, ID_EXPLORER, w.explorer, false, !list.is_empty());
        separator(menu);
        add(menu, ID_QUIT, w.quit, false, true);

        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // The menu closes when clicked elsewhere only if our window is in front (a documented quirk).
        let _ = SetForegroundWindow(hwnd());
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            at.x,
            at.y,
            None,
            hwnd(),
            None,
        );
        let _ = PostMessageW(Some(hwnd()), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        run_command(cmd.0 as usize, &list, showing.map(|(_, to)| to));
    }
}

fn run_command(cmd: usize, list: &[(String, SocketAddrV4)], showing: Option<SocketAddrV4>) {
    let w = words();
    match cmd {
        0 => {}
        ID_STOP => {
            std::thread::spawn(stop_session);
        }
        ID_SEARCH => {
            let (lock, cv) = search_now();
            *lock.lock().unwrap() = true;
            cv.notify_one();
        }
        ID_WATCH => {
            let mut s = shared().lock().unwrap();
            s.watch_device = !s.watch_device;
            drop(s);
            save_settings();
        }
        ID_AUTOSTART => set_autostart(!autostart()),
        ID_EXPLORER => {
            let mut names = Vec::new();
            let mut error = None;
            for (name, to) in list {
                match super::shell::install(Some(shell::Receiver {
                    name: name.clone(),
                    to: *to,
                })) {
                    Ok(_) => names.push(name.clone()),
                    Err(e) => error = Some(e),
                }
            }
            match error {
                Some(e) => balloon(w.failed, &e, true),
                None => balloon(
                    "Luch",
                    &format!("{}: {}", w.explorer_done, names.join(", ")),
                    false,
                ),
            }
        }
        ID_QUIT => {
            QUITTING.store(true, Ordering::Relaxed);
            stop_session();
            // SAFETY: our own window, on its thread.
            let _ = unsafe { DestroyWindow(hwnd()) };
        }
        id if id >= ID_TV => {
            if let Some((name, to)) = list.get(id - ID_TV) {
                if showing == Some(*to) {
                    std::thread::spawn(stop_session);
                } else {
                    start_session(name.clone(), *to);
                }
            }
        }
        _ => {}
    }
}

// ---- the window -----------------------------------------------------------------------------------------------

static TASKBAR_CREATED: AtomicIsize = AtomicIsize::new(0);

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            let event = (lp.0 & 0xFFFF) as u32;
            if event == WM_LBUTTONUP || event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                show_menu();
            }
            LRESULT(0)
        }
        WM_NOTE => {
            show_icon(false);
            let notes = std::mem::take(&mut shared().lock().unwrap().notes);
            for (title, text, warn) in notes.into_iter().filter(|n| !n.1.is_empty()) {
                balloon(&title, &text, warn);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: removes our icon; ends the message loop.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &base_data());
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        m if m != 0 && m as isize == TASKBAR_CREATED.load(Ordering::Relaxed) => {
            // Explorer restarted: the icon is gone with the old taskbar.
            show_icon(true);
            LRESULT(0)
        }
        // SAFETY: the default handling of everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// The tray program: until Quit. A second start only says that Luch is already there.
pub fn run() -> Result<(), String> {
    super::sys::dpi_aware();
    // SAFETY: Win32 calls on this thread with valid arguments; the window lives until the loop ends.
    unsafe {
        let _single = CreateMutexW(None, true, w!("Local\\Luch.Tray"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Ok(());
        }
        load_settings();
        // Started with Windows from where it was: moved since, the entry follows it.
        if autostart() {
            set_autostart(true);
        }
        let instance = GetModuleHandleW(None).map_err(|e| format!("GetModuleHandle: {e}"))?;
        let class = w!("LuchTray");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(w!("TaskbarCreated")) as isize,
            Ordering::Relaxed,
        );
        let h = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!("Luch"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|e| format!("CreateWindowEx: {e}"))?;
        WINDOW.store(h.0 as isize, Ordering::Relaxed);
        show_icon(true);
        std::thread::spawn(search_loop);
        // Started by hand (not with Windows): where it went, said once.
        if !std::env::args().any(|a| a == "--autostart") {
            balloon("Luch", words().started, false);
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}
