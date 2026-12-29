//! The picture of a session: a window of its own (full screen at first, as on a TV; F11, a double click or Esc
//! switch), a flip-model swap chain, and the D3D11 video processor drawing the decoder's NV12 picture into it, scaled
//! to fit with black bars, BT.709 limited range to full-range RGB. The same fixed-function block the sender converts
//! with (convert.rs), the other way round: no shader code, every vendor has it. A device without one (no graphics
//! driver, WARP) has its pictures decoded into memory and drawn on the processor instead (`draw_in_memory`).
//!
//! The window has a thread of its own that only pumps its messages, so moving or resizing it never stops the
//! stream; the video thread decodes and presents, and takes a new size from the window when it changes.
//!
//! A sender that takes input (PROTOCOL.md 4i) is driven from the window: its keys, the mouse over the picture (the
//! black bars are its edges), the wheel and XInput gamepads go to `receiver::input`, which sends them once the
//! sender grants it. Right Ctrl takes that back here and gives it again; the title says which; losing the focus
//! lets everything go. While the sender is controlled every key goes to it (Esc, F11 and Alt+F4 too).

use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::Mutex;

use windows::core::{w, Interface, HSTRING};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, GetStockObject, MonitorFromWindow, BLACK_BRUSH, HBRUSH, MONITORINFO,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_ESCAPE, VK_F11};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::decode::{Decoder, Picture};
use crate::receiver::input::{on_picture, xinput_pad, Change};
use crate::receiver::{Start, VideoOut};

const WM_GO: u32 = WM_APP + 7;
/// The words of a missing picture changed (`notice`): shown, moved or taken down on the window's thread.
const WM_NOTICE: u32 = WM_APP + 8;

/// Why no picture came (receiver::no_picture), over the middle of the picture until it comes; None: nothing. Kept
/// while no window is up, which shows it when it comes.
static NOTICE: Mutex<Option<String>> = Mutex::new(None);
/// The small window the words are in, owned by the picture's (so above it, full screen too); 0 when none.
static NOTICE_HWND: AtomicIsize = AtomicIsize::new(0);

/// The one picture window (one session at a time): what its thread and the video thread share.
static HWND_NOW: AtomicIsize = AtomicIsize::new(0);
/// The client size, width << 32 | height.
static SIZE: AtomicU64 = AtomicU64::new(0);
static CLOSED: AtomicBool = AtomicBool::new(false);
static FULL: AtomicBool = AtomicBool::new(false);
/// Where the window was before it went full screen.
static WINDOWED: Mutex<Option<RECT>> = Mutex::new(None);
/// Media keys pressed on the window, for the sender.
static KEYS: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
/// Who shows the picture: the window's title, with what plays there.
static FROM: Mutex<String> = Mutex::new(String::new());
/// What plays there, for the title.
static PLAYING: Mutex<String> = Mutex::new(String::new());
/// What the person did in the window, for the sender (PROTOCOL.md 4i).
static INPUT: Mutex<Vec<Change>> = Mutex::new(Vec::new());
/// The person's own switch (Right Ctrl): this PC's input goes to the sender. On at the start of a session.
static CAPTURE: AtomicBool = AtomicBool::new(true);
/// The sender takes it now.
static CONTROLLING: AtomicBool = AtomicBool::new(false);
/// The stream's size, width << 32 | height: where the picture is in the window.
static PIC: AtomicU64 = AtomicU64::new(0);
/// Mouse buttons held in the window, by the record's bits: the mouse is captured while any is.
static BUTTONS: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Why no picture came, in plain words over the picture; None takes them down (any thread).
pub fn notice(text: Option<String>) {
    *NOTICE.lock().unwrap() = text;
    let h = HWND_NOW.load(Ordering::Relaxed);
    if h != 0 {
        // SAFETY: posting to our own window; fails harmlessly once it is gone.
        let _ = unsafe { PostMessageW(Some(HWND(h as *mut _)), WM_NOTICE, WPARAM(0), LPARAM(0)) };
    }
}

/// The notice's font: a thirtieth of the picture's height.
fn notice_font(owner_h: i32) -> windows::Win32::Graphics::Gdi::HFONT {
    use windows::Win32::Graphics::Gdi::*;
    // SAFETY: a font made from constants; the caller deletes it.
    unsafe {
        CreateFontW(
            -(owner_h / 30).max(18),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    }
}

/// The picture's client height the notice was measured for: its painting uses the same font and padding.
static NOTICE_FOR: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(1080);

/// The notice's padding for a picture `owner_h` high: a line's height each side, half of it above and below.
fn notice_pad(owner_h: i32) -> (i32, i32) {
    let line = (owner_h / 30).max(18);
    (line, line / 2)
}

/// The notice's window paints its words, white on black, centred.
extern "system" fn notice_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    use windows::Win32::Graphics::Gdi::*;
    match msg {
        WM_PAINT => {
            let text = NOTICE.lock().unwrap().clone().unwrap_or_default();
            // SAFETY: painting our own window between BeginPaint and EndPaint; the font is deleted after use.
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                FillRect(dc, &r, HBRUSH(GetStockObject(BLACK_BRUSH).0));
                let owner_h = NOTICE_FOR.load(Ordering::Relaxed);
                let font = notice_font(owner_h);
                let old = SelectObject(dc, font.into());
                SetTextColor(dc, windows::Win32::Foundation::COLORREF(0x00FF_FFFF));
                SetBkMode(dc, TRANSPARENT);
                let (px, py) = notice_pad(owner_h);
                let mut inner = RECT {
                    left: r.left + px,
                    top: r.top + py,
                    right: r.right - px,
                    bottom: r.bottom - py,
                };
                let mut wide: Vec<u16> = text.encode_utf16().collect();
                DrawTextW(
                    dc,
                    &mut wide,
                    &mut inner,
                    DT_CENTER | DT_WORDBREAK | DT_NOPREFIX | DT_NOCLIP,
                );
                SelectObject(dc, old);
                let _ = DeleteObject(font.into());
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        // Clicks go through to the picture.
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        // SAFETY: the default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// The notice as NOTICE says: made, sized to its words and put over the middle of `owner`, or taken down. On the
/// picture window's thread.
fn place_notice(owner: HWND) {
    use windows::Win32::Graphics::Gdi::*;
    let text = NOTICE.lock().unwrap().clone();
    let mine = NOTICE_HWND.load(Ordering::Relaxed);
    // SAFETY: Win32 calls on windows of this thread; the font and the DC are let go of after use.
    unsafe {
        let Some(text) = text else {
            if mine != 0 {
                NOTICE_HWND.store(0, Ordering::Relaxed);
                let _ = DestroyWindow(HWND(mine as *mut _));
            }
            return;
        };
        let mut win = RECT::default();
        let _ = GetWindowRect(owner, &mut win);
        let (ow, oh) = (win.right - win.left, win.bottom - win.top);
        // Measured as it is painted: the picture's client height sets the font and the padding.
        let ch = client_size(owner).1 as i32;
        NOTICE_FOR.store(ch, Ordering::Relaxed);
        let (px, py) = notice_pad(ch);
        // The words' size at the notice's width: seven tenths of the picture.
        let width = (ow * 7 / 10).max(320);
        let font = notice_font(ch);
        let dc = GetDC(Some(owner));
        let old = SelectObject(dc, font.into());
        let mut r = RECT {
            left: 0,
            top: 0,
            right: width - px * 2,
            bottom: 0,
        };
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        DrawTextW(
            dc,
            &mut wide,
            &mut r,
            DT_CENTER | DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT,
        );
        SelectObject(dc, old);
        ReleaseDC(Some(owner), dc);
        let _ = DeleteObject(font.into());
        let height = (r.bottom - r.top) + py * 2;
        let (x, y) = (win.left + (ow - width) / 2, win.top + (oh - height) / 2);
        let hwnd = if mine != 0 {
            HWND(mine as *mut _)
        } else {
            let instance = GetModuleHandleW(None).unwrap_or_default();
            let class = w!("LuchNotice");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(notice_proc),
                hInstance: instance.into(),
                lpszClassName: class,
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let Ok(h) = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                class,
                w!("Luch"),
                WS_POPUP,
                x,
                y,
                width,
                height,
                Some(owner),
                None,
                Some(instance.into()),
                None,
            ) else {
                return;
            };
            NOTICE_HWND.store(h.0 as isize, Ordering::Relaxed);
            h
        };
        let _ = SetWindowPos(
            hwnd,
            None,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
        );
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

/// The title: who shows, what plays, and whether this PC drives it.
fn retitle() {
    let h = HWND_NOW.load(Ordering::Relaxed);
    if h == 0 {
        return;
    }
    let mut title = format!("Luch: {}", FROM.lock().unwrap());
    let playing = PLAYING.lock().unwrap().clone();
    if !playing.is_empty() {
        title = format!("{title} \u{2014} {playing}");
    }
    if CONTROLLING.load(Ordering::Relaxed) {
        let w = super::receive::words();
        let state = if CAPTURE.load(Ordering::Relaxed) {
            w.title_control
        } else {
            w.title_paused
        };
        title = format!("{title} \u{2014} {state}");
    }
    // SAFETY: the window is ours; SetWindowText sends to its thread, which pumps its messages.
    let _ = unsafe { SetWindowTextW(HWND(h as *mut _), &HSTRING::from(title)) };
}

fn push(c: Change) {
    INPUT.lock().unwrap().push(c);
}

/// A point of the client area on the picture, 0..65535 each way.
fn pointer_at(hwnd: HWND, lp: LPARAM) -> Change {
    let (x, y) = (
        (lp.0 & 0xFFFF) as i16 as i32,
        ((lp.0 >> 16) & 0xFFFF) as i16 as i32,
    );
    let p = PIC.load(Ordering::Relaxed);
    let (_, d) = fit(
        (((p >> 32) as u32).max(1), (p as u32).max(1)),
        client_size(hwnd),
    );
    let (x, y) = on_picture(x, y, (d.left, d.top, d.right - d.left, d.bottom - d.top));
    Change::PointerAt { x, y }
}

/// A mouse button in the window: its bit in the pointer record, down or up; the mouse captured while any is held,
/// so a drag out of the window still ends here.
fn button(hwnd: HWND, lp: LPARAM, bit: u8, down: bool) {
    push(pointer_at(hwnd, lp));
    push(Change::Button { bit, down });
    let held = if down {
        BUTTONS.fetch_or(1 << bit, Ordering::Relaxed) | 1 << bit
    } else {
        BUTTONS.fetch_and(!(1 << bit), Ordering::Relaxed) & !(1 << bit)
    };
    // SAFETY: our own window, on its thread.
    unsafe {
        if held != 0 {
            SetCapture(hwnd);
        } else {
            let _ = ReleaseCapture();
        }
    }
}

/// Everything let go: the focus went elsewhere, or the person took control back here.
fn let_go() {
    BUTTONS.store(0, Ordering::Relaxed);
    push(Change::ReleaseAll);
}

/// The mouse and keys go to the sender (and not to this window's own uses) now.
fn driving() -> bool {
    CAPTURE.load(Ordering::Relaxed) && CONTROLLING.load(Ordering::Relaxed)
}

/// What plays on the sender (PROTOCOL.md 4d), in the window's title.
pub fn now_playing(v: &serde_json::Value) {
    let h = HWND_NOW.load(Ordering::Relaxed);
    if h == 0 {
        return;
    }
    let what: Vec<&str> = ["artist", "title"]
        .iter()
        .filter_map(|k| v[*k].as_str().filter(|s| !s.is_empty()))
        .collect();
    *PLAYING.lock().unwrap() = what.join(" \u{00b7} ");
    retitle();
}

/// The protocol's name for a WM_APPCOMMAND.
fn media_key(cmd: u32) -> Option<&'static str> {
    Some(match cmd {
        14 => "play_pause",
        46 => "play",
        47 => "pause",
        11 => "next",
        12 => "previous",
        13 => "stop",
        49 => "seek_forward",
        50 => "seek_back",
        _ => return None,
    })
}

fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT::default();
    // SAFETY: our window, a local out-pointer.
    let _ = unsafe { GetClientRect(hwnd, &mut r) };
    (
        (r.right - r.left).max(1) as u32,
        (r.bottom - r.top).max(1) as u32,
    )
}

/// Full screen (a borderless window over the whole monitor, which keeps the flip model's low latency and lets other
/// windows come on top), or back to where the window was.
fn set_full(hwnd: HWND, on: bool) {
    // SAFETY: Win32 calls on our own window, on its thread.
    unsafe {
        if on {
            let mut r = RECT::default();
            let _ = GetWindowRect(hwnd, &mut r);
            *WINDOWED.lock().unwrap() = Some(r);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
            let m = mi.rcMonitor;
            SetWindowLongPtrW(hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as isize);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOP),
                m.left,
                m.top,
                m.right - m.left,
                m.bottom - m.top,
                SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        } else {
            SetWindowLongPtrW(
                hwnd,
                GWL_STYLE,
                (WS_OVERLAPPEDWINDOW | WS_VISIBLE).0 as isize,
            );
            let r = WINDOWED.lock().unwrap().take().unwrap_or(RECT {
                left: 100,
                top: 100,
                right: 1380,
                bottom: 820,
            });
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_NOTOPMOST),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
        }
    }
    FULL.store(on, Ordering::Relaxed);
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            let (w, h) = client_size(hwnd);
            SIZE.store(((w as u64) << 32) | h as u64, Ordering::Relaxed);
            if NOTICE_HWND.load(Ordering::Relaxed) != 0 {
                place_notice(hwnd);
            }
            LRESULT(0)
        }
        WM_NOTICE => {
            place_notice(hwnd);
            LRESULT(0)
        }
        WM_MOVE if NOTICE_HWND.load(Ordering::Relaxed) != 0 => {
            place_notice(hwnd);
            LRESULT(0)
        }
        // The window's double click is the sender's while it is driven (a double click there).
        WM_LBUTTONDBLCLK if driving() => {
            button(hwnd, lp, 0, true);
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            set_full(hwnd, !FULL.load(Ordering::Relaxed));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if CAPTURE.load(Ordering::Relaxed) {
                push(pointer_at(hwnd, lp));
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP | WM_MBUTTONDOWN
        | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP
            if CAPTURE.load(Ordering::Relaxed) =>
        {
            let (bit, down) = match msg {
                WM_LBUTTONDOWN => (0, true),
                WM_LBUTTONUP => (0, false),
                WM_RBUTTONDOWN => (1, true),
                WM_RBUTTONUP => (1, false),
                WM_MBUTTONDOWN => (2, true),
                WM_MBUTTONUP => (2, false),
                // XBUTTON1 is back, XBUTTON2 forward.
                _ => (
                    if (wp.0 >> 16) & 0xFFFF == 1 { 3 } else { 4 },
                    msg == WM_XBUTTONDOWN,
                ),
            };
            button(hwnd, lp, bit, down);
            if msg == WM_XBUTTONDOWN || msg == WM_XBUTTONUP {
                LRESULT(1)
            } else {
                LRESULT(0)
            }
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL if CAPTURE.load(Ordering::Relaxed) => {
            // 120 a notch; Windows' up (away from the person) is the protocol's negative.
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as i32;
            push(if msg == WM_MOUSEWHEEL {
                Change::Wheel { dy: -delta, dx: 0 }
            } else {
                Change::Wheel { dy: 0, dx: delta }
            });
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            let_go();
            // SAFETY: the default handling.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let scan = ((lp.0 >> 16) & 0xFF) as u16;
            let extended = (lp.0 >> 24) & 1 != 0;
            let repeat = (lp.0 >> 30) & 1 != 0;
            // Right Ctrl is this PC's own: control taken back here, or given again.
            if scan == 0x1d && extended {
                if down && !repeat {
                    let on = !CAPTURE.load(Ordering::Relaxed);
                    CAPTURE.store(on, Ordering::Relaxed);
                    if !on {
                        let_go();
                    }
                    retitle();
                }
                return LRESULT(0);
            }
            if CAPTURE.load(Ordering::Relaxed) && !(down && repeat) {
                if let Some(code) = crate::input::map::evdev(wp.0 as u16, scan, extended) {
                    push(Change::Key { code, down });
                }
            }
            if driving() {
                return LRESULT(0);
            }
            if !down {
                // SAFETY: the default handling.
                return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
            }
            let k = wp.0 as u16;
            if k == VK_F11.0 {
                set_full(hwnd, !FULL.load(Ordering::Relaxed));
            } else if k == VK_ESCAPE.0 && FULL.load(Ordering::Relaxed) {
                set_full(hwnd, false);
            } else {
                // SAFETY: the default handling (Alt+F4 among it).
                return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
            }
            LRESULT(0)
        }
        WM_SETCURSOR if FULL.load(Ordering::Relaxed) && (lp.0 & 0xFFFF) as u32 == HTCLIENT => {
            // No pointer over the picture in full screen.
            // SAFETY: no arguments that matter.
            unsafe { SetCursor(None) };
            LRESULT(1)
        }
        WM_APPCOMMAND => {
            // The keyboard's media keys, while the picture has the focus: for the sender's player.
            match media_key(((lp.0 >> 16) as u32) & 0x0FFF) {
                Some(k) => {
                    KEYS.lock().unwrap().push(k);
                    LRESULT(1)
                }
                // SAFETY: the default handling.
                None => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
            }
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_CLOSE => {
            // The session ends; the video thread then takes the window down (WM_GO).
            CLOSED.store(true, Ordering::Relaxed);
            LRESULT(0)
        }
        WM_GO => {
            // SAFETY: our own window, on its thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // Its owned notice goes with it.
            NOTICE_HWND.store(0, Ordering::Relaxed);
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: the default handling of everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Opens the window on a thread of its own; its handle once it is up.
fn open_window(
    title: String,
    aspect: (u32, u32),
) -> Result<(HWND, std::thread::JoinHandle<()>), String> {
    let (tx, rx) = std::sync::mpsc::channel();
    CLOSED.store(false, Ordering::Relaxed);
    let t = std::thread::spawn(move || {
        // SAFETY: a window made, run and destroyed on this thread.
        unsafe {
            let made = (|| -> windows::core::Result<HWND> {
                let instance = GetModuleHandleW(None)?;
                let class = w!("LuchView");
                let wc = WNDCLASSW {
                    style: CS_DBLCLKS | CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(proc),
                    hInstance: instance.into(),
                    lpszClassName: class,
                    hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    hIcon: LoadIconW(Some(instance.into()), windows::core::PCWSTR(1 as _))
                        .unwrap_or_default(),
                    ..Default::default()
                };
                RegisterClassW(&wc);
                // Windowed: two thirds of the screen, the stream's shape; then full screen at once.
                let (sw, sh) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
                let w = sw * 2 / 3;
                let h = (w as i64 * aspect.1.max(1) as i64 / aspect.0.max(1) as i64) as i32;
                let hwnd = CreateWindowExW(
                    WINDOW_EX_STYLE::default(),
                    class,
                    &HSTRING::from(title),
                    WS_OVERLAPPEDWINDOW,
                    (sw - w) / 2,
                    (sh - h).max(0) / 2,
                    w,
                    h,
                    None,
                    None,
                    Some(instance.into()),
                    None,
                )?;
                Ok(hwnd)
            })();
            let hwnd = match made {
                Ok(h) => h,
                Err(e) => {
                    let _ = tx.send(Err(format!("window: {e}")));
                    return;
                }
            };
            HWND_NOW.store(hwnd.0 as isize, Ordering::Relaxed);
            let _ = ShowWindow(hwnd, SW_SHOW);
            set_full(hwnd, true);
            let _ = SetForegroundWindow(hwnd);
            let (w, h) = client_size(hwnd);
            SIZE.store(((w as u64) << 32) | h as u64, Ordering::Relaxed);
            // Words said while the window was being made.
            place_notice(hwnd);
            let _ = tx.send(Ok(hwnd.0 as isize));
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            HWND_NOW.store(0, Ordering::Relaxed);
        }
    });
    match rx.recv() {
        Ok(Ok(h)) => Ok((HWND(h as *mut _), t)),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("the window's thread ended".into()),
    }
}

/// The video processor for one input size and one output size.
struct Blit {
    input: (u32, u32),
    output: (u32, u32),
    venum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    out_view: Option<ID3D11VideoProcessorOutputView>,
    in_views: HashMap<(usize, u32), ID3D11VideoProcessorInputView>,
}

pub struct View {
    hwnd: HWND,
    thread: Option<std::thread::JoinHandle<()>>,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    /// The video processor's interfaces; None on a device without them (no graphics driver, WARP, or
    /// LUCH_CONVERT=cpu): the decoder's pictures are then in memory and drawn on the processor (`draw_in_memory`).
    video: Option<(ID3D11VideoDevice, ID3D11VideoContext)>,
    chain: IDXGISwapChain1,
    /// Tried (`LUCH_TRY=tear`): a picture replaces the one being scanned out, without waiting for the refresh.
    tears: bool,
    /// The window's client size; the swap chain's buffers have it when the video processor draws.
    size: (u32, u32),
    /// Drawn on the processor: the buffers' size (the window's aspect, holding the picture: nv12::cover) and the
    /// frame drawn into them.
    buffers: (u32, u32),
    frame: Vec<u8>,
    blit: Option<Blit>,
    dec: Decoder,
    last: Option<Picture>,
    pads: Pads,
}

/// The XInput gamepads as last seen: each slot's packet number and state; empty slots are looked at again only
/// every 2 s (asking an empty slot is slow).
#[derive(Default)]
struct Pads {
    seen: [Option<u32>; 4],
    next_look: Option<std::time::Instant>,
}

impl Pads {
    fn poll(&mut self, out: &mut Vec<Change>) {
        use windows::Win32::UI::Input::XboxController::{XInputGetState, XINPUT_STATE};
        let now = std::time::Instant::now();
        let look_empty = self.next_look.is_none_or(|t| now >= t);
        if look_empty {
            self.next_look = Some(now + std::time::Duration::from_secs(2));
        }
        for i in 0..4u8 {
            if self.seen[i as usize].is_none() && !look_empty {
                continue;
            }
            let mut st = XINPUT_STATE::default();
            // SAFETY: a state of ours for one slot.
            let r = unsafe { XInputGetState(i as u32, &mut st) };
            match (r, self.seen[i as usize]) {
                (0, seen) if seen != Some(st.dwPacketNumber) => {
                    self.seen[i as usize] = Some(st.dwPacketNumber);
                    let g = st.Gamepad;
                    out.push(Change::Pad(xinput_pad(
                        i,
                        g.wButtons.0,
                        g.bLeftTrigger,
                        g.bRightTrigger,
                        g.sThumbLX,
                        g.sThumbLY,
                        g.sThumbRX,
                        g.sThumbRY,
                    )));
                }
                (0, _) => {}
                (_, Some(_)) => {
                    self.seen[i as usize] = None;
                    out.push(Change::Pad(crate::input::wire::Pad {
                        index: i,
                        connected: false,
                        ..Default::default()
                    }));
                }
                _ => {}
            }
        }
    }
}

impl View {
    pub fn open(s: &Start) -> Result<View, String> {
        *FROM.lock().unwrap() = s.from.clone();
        PLAYING.lock().unwrap().clear();
        KEYS.lock().unwrap().clear();
        INPUT.lock().unwrap().clear();
        CAPTURE.store(true, Ordering::Relaxed);
        CONTROLLING.store(false, Ordering::Relaxed);
        BUTTONS.store(0, Ordering::Relaxed);
        PIC.store(
            ((s.width as u64) << 32) | s.height as u64,
            Ordering::Relaxed,
        );
        let (hwnd, thread) = open_window(format!("Luch: {}", s.from), (s.width, s.height))?;
        let e = |what: &'static str| move |err: windows::core::Error| format!("{what}: {err}");
        let made = (|| -> Result<View, String> {
            let (dev, ctx) = super::decode::device().map_err(e("D3D11CreateDevice"))?;
            // SAFETY: COM calls on valid interfaces with valid descriptors; the window is ours.
            unsafe {
                let video = if super::decode::in_memory(&dev) {
                    eprintln!(
                        "[luch-win] no video processor on this device (or LUCH_CONVERT=cpu): the picture drawn on \
                         the processor"
                    );
                    None
                } else {
                    let vdev: ID3D11VideoDevice = dev.cast().map_err(e("ID3D11VideoDevice"))?;
                    let vctx: ID3D11VideoContext = ctx.cast().map_err(e("ID3D11VideoContext"))?;
                    Some((vdev, vctx))
                };
                let factory: IDXGIFactory2 = dev
                    .cast::<IDXGIDevice>()
                    .and_then(|d| d.GetAdapter())
                    .and_then(|a| a.GetParent())
                    .map_err(e("IDXGIFactory2"))?;
                let tears = luch_proto::trying::on("tear") && can_tear(&factory);
                if tears {
                    eprintln!(
                        "[luch-win] pictures go to the screen without waiting for its refresh"
                    );
                }
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Flags: if tears {
                        DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                    } else {
                        0
                    },
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    ..Default::default()
                };
                let chain = factory
                    .CreateSwapChainForHwnd(&dev, hwnd, &desc, None, None)
                    .map_err(e("CreateSwapChainForHwnd"))?;
                let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
                let dec = Decoder::new(&dev, &s.codec, s.width, s.height)?;
                Ok(View {
                    hwnd,
                    thread: None,
                    dev,
                    ctx,
                    video,
                    chain,
                    tears,
                    size: (0, 0),
                    buffers: (0, 0),
                    frame: Vec::new(),
                    blit: None,
                    dec,
                    last: None,
                    pads: Pads::default(),
                })
            }
        })();
        match made {
            Ok(mut v) => {
                v.thread = Some(thread);
                v.resize();
                Ok(v)
            }
            Err(err) => {
                // SAFETY: posting to our own window; its thread ends with it.
                let _ = unsafe { PostMessageW(Some(hwnd), WM_GO, WPARAM(0), LPARAM(0)) };
                let _ = thread.join();
                Err(err)
            }
        }
    }

    /// The swap chain at the window's size, if it changed.
    fn resize(&mut self) -> bool {
        let s = SIZE.load(Ordering::Relaxed);
        let size = (((s >> 32) as u32).max(1), (s as u32).max(1));
        if size == self.size {
            return false;
        }
        if self.video.is_none() {
            // The buffers follow the picture and the window's aspect, when it is drawn.
            self.size = size;
            return true;
        }
        if let Some(b) = &mut self.blit {
            b.out_view = None; // it holds the old buffer
        }
        // SAFETY: no view of the buffers is held any more.
        let r = unsafe {
            self.chain
                .ResizeBuffers(0, size.0, size.1, DXGI_FORMAT_UNKNOWN, self.chain_flags())
        };
        if let Err(e) = r {
            eprintln!("[luch-win] ResizeBuffers: {e}");
            return false;
        }
        self.size = size;
        true
    }

    /// The video processor for this picture and the window's size, made again when either changes.
    fn blit(&mut self, input: (u32, u32)) -> windows::core::Result<&mut Blit> {
        let output = self.size;
        if self
            .blit
            .as_ref()
            .is_none_or(|b| b.input != input || b.output != output)
        {
            let rate = DXGI_RATIONAL {
                Numerator: 60,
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
            let Some((vdev, vctx)) = self.video.as_ref() else {
                return Err(windows::core::Error::from(
                    windows::Win32::Foundation::E_NOINTERFACE,
                ));
            };
            // SAFETY: COM calls on valid interfaces with valid descriptors.
            unsafe {
                let venum = vdev.CreateVideoProcessorEnumerator(&content)?;
                let vp = vdev.CreateVideoProcessor(&venum, 0)?;
                if let Ok(v1) = vctx.cast::<ID3D11VideoContext1>() {
                    v1.VideoProcessorSetStreamColorSpace1(
                        &vp,
                        0,
                        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
                    );
                    v1.VideoProcessorSetOutputColorSpace1(
                        &vp,
                        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                    );
                }
                vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
                vctx.VideoProcessorSetStreamFrameFormat(
                    &vp,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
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
                let (src, dst) = fit(input, output);
                vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src));
                vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst));
                vctx.VideoProcessorSetOutputTargetRect(
                    &vp,
                    true,
                    Some(&RECT {
                        left: 0,
                        top: 0,
                        right: output.0 as i32,
                        bottom: output.1 as i32,
                    }),
                );
                self.blit = Some(Blit {
                    input,
                    output,
                    venum,
                    vp,
                    out_view: None,
                    in_views: HashMap::new(),
                });
            }
        }
        Ok(self.blit.as_mut().unwrap())
    }

    /// Draws `p` (or the last picture) and presents it.
    fn draw(&mut self, p: Option<Picture>) -> Result<(), String> {
        let e = |what: &'static str| move |err: windows::core::Error| format!("{what}: {err}");
        if let Some(p) = p {
            self.last = Some(p);
        }
        let Some(p) = self.last.as_ref() else {
            return Ok(());
        };
        let Some((vdev, vctx)) = self.video.clone() else {
            return self.draw_in_memory();
        };
        let (texture, slice, input) = (
            p.texture
                .clone()
                .ok_or("a picture in memory, with a video processor")?,
            p.slice,
            (p.width, p.height),
        );
        let (chain, present) = (self.chain.clone(), self.tear_present());
        let b = self.blit(input).map_err(e("video processor"))?;
        // SAFETY: COM calls on valid interfaces; the stream's view reference is dropped by hand below.
        unsafe {
            if b.out_view.is_none() {
                let back: ID3D11Texture2D = chain.GetBuffer(0).map_err(e("GetBuffer"))?;
                let ov = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut view = None;
                vdev.CreateVideoProcessorOutputView(&back, &b.venum, &ov, Some(&mut view))
                    .map_err(e("output view"))?;
                b.out_view = view;
            }
            let key = (texture.as_raw() as usize, slice);
            if !b.in_views.contains_key(&key) {
                if b.in_views.len() > 64 {
                    b.in_views.clear(); // a decoder that made new textures (a stream change)
                }
                let iv = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: slice,
                        },
                    },
                };
                let mut view = None;
                vdev.CreateVideoProcessorInputView(&texture, &b.venum, &iv, Some(&mut view))
                    .map_err(e("input view"))?;
                b.in_views.insert(key, view.unwrap());
            }
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(b.in_views[&key].clone())),
                ..Default::default()
            };
            let streams = [stream];
            let r = vctx.VideoProcessorBlt(&b.vp, b.out_view.as_ref().unwrap(), 0, &streams);
            let [mut s] = streams;
            ManuallyDrop::drop(&mut s.pInputSurface);
            r.map_err(e("VideoProcessorBlt"))?;
            // Sync interval 0: the newest picture goes to the compositor at once, none waits for a vblank here.
            chain.Present(0, present).ok().map_err(e("Present"))?;
        }
        Ok(())
    }
}

/// Whether this system lets a window's picture change in the middle of a refresh (Windows 10 1607 and later).
fn can_tear(factory: &IDXGIFactory2) -> bool {
    let mut yes = windows::core::BOOL(0);
    // SAFETY: a COM call on a valid interface; the out value is a local of the size given.
    factory.cast::<IDXGIFactory5>().is_ok_and(|f| unsafe {
        f.CheckFeatureSupport(
            DXGI_FEATURE_PRESENT_ALLOW_TEARING,
            &mut yes as *mut _ as *mut _,
            std::mem::size_of_val(&yes) as u32,
        )
        .is_ok()
    }) && yes.as_bool()
}

impl View {
    /// What the swap chain was made with: a resize has to say the same.
    fn chain_flags(&self) -> DXGI_SWAP_CHAIN_FLAG {
        match self.tears {
            true => DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
            false => DXGI_SWAP_CHAIN_FLAG(0),
        }
    }

    fn tear_present(&self) -> DXGI_PRESENT {
        match self.tears {
            true => DXGI_PRESENT_ALLOW_TEARING,
            false => DXGI_PRESENT(0),
        }
    }

    /// The last picture, in memory, drawn on the processor: BT.709 limited range to full-range BGRA, not scaled, in
    /// the middle of a frame of the window's aspect (nv12::cover), which the swap chain stretches over the window
    /// (DXGI_SCALING_STRETCH): the picture keeps its aspect, black around it, as the video processor draws it.
    fn draw_in_memory(&mut self) -> Result<(), String> {
        let e = |what: &'static str| move |err: windows::core::Error| format!("{what}: {err}");
        let Some(p) = self.last.as_ref() else {
            return Ok(());
        };
        let (y, uv) = p
            .planes()
            .ok_or("a picture in a texture, with no video processor to draw it")?;
        let pic = (p.width, p.height);
        let want = crate::nv12::cover(pic, self.size);
        if want != self.buffers {
            // SAFETY: no view of the buffers is held (this path makes none).
            unsafe {
                self.chain
                    .ResizeBuffers(0, want.0, want.1, DXGI_FORMAT_UNKNOWN, self.chain_flags())
            }
            .map_err(e("ResizeBuffers"))?;
            self.buffers = want;
        }
        let pitch = want.0 as usize * 4;
        self.frame.resize(pitch * want.1 as usize, 0);
        crate::nv12::to_bgra(y, uv, pic, &mut self.frame, pitch, want);
        // SAFETY: COM calls on valid interfaces; the frame holds the buffer's whole size at `pitch`.
        unsafe {
            let back: ID3D11Texture2D = self.chain.GetBuffer(0).map_err(e("GetBuffer"))?;
            self.ctx.UpdateSubresource(
                &back,
                0,
                None,
                self.frame.as_ptr() as *const _,
                pitch as u32,
                0,
            );
            // Sync interval 0, as the video processor's path.
            self.chain
                .Present(0, self.tear_present())
                .ok()
                .map_err(e("Present"))?;
        }
        Ok(())
    }
}

/// The picture's visible part, and where it goes in the window: as large as fits, centred, the rest black.
fn fit(input: (u32, u32), output: (u32, u32)) -> (RECT, RECT) {
    let src = RECT {
        left: 0,
        top: 0,
        right: input.0 as i32,
        bottom: input.1 as i32,
    };
    let (iw, ih, ow, oh) = (
        input.0 as i64,
        input.1 as i64,
        output.0 as i64,
        output.1 as i64,
    );
    let (w, h) = if iw * oh > ih * ow {
        (ow, (ow * ih / iw.max(1)).max(1))
    } else {
        ((oh * iw / ih.max(1)).max(1), oh)
    };
    let (x, y) = ((ow - w) / 2, (oh - h) / 2);
    let dst = RECT {
        left: x as i32,
        top: y as i32,
        right: (x + w) as i32,
        bottom: (y + h) as i32,
    };
    (src, dst)
}

impl VideoOut for View {
    fn frame(&mut self, au: &[u8], idr: bool) -> Result<bool, String> {
        self.resize();
        match self.dec.decode(au, idr)? {
            Some(p) => {
                self.draw(Some(p))?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn idle(&mut self) -> Option<&'static str> {
        if CLOSED.load(Ordering::Relaxed) {
            return Some("back");
        }
        if self.resize() {
            if let Err(e) = self.draw(None) {
                eprintln!("[luch-win] redraw: {e}");
            }
        }
        None
    }

    fn decoder(&self) -> String {
        self.dec.name()
    }

    fn keys(&mut self) -> Vec<&'static str> {
        std::mem::take(&mut *KEYS.lock().unwrap())
    }

    fn input(&mut self) -> Vec<Change> {
        let mut out = std::mem::take(&mut *INPUT.lock().unwrap());
        // Gamepads count only while the picture is in front and this PC's input goes to the sender.
        // SAFETY: no arguments.
        let front = unsafe { GetForegroundWindow() } == self.hwnd;
        if front && CAPTURE.load(Ordering::Relaxed) {
            self.pads.poll(&mut out);
        }
        out
    }

    fn controlling(&mut self, on: bool) {
        CONTROLLING.store(on, Ordering::Relaxed);
        retitle();
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.last = None;
        self.blit = None;
        // SAFETY: posting to our own window; its thread destroys it and ends.
        let _ = unsafe { PostMessageW(Some(self.hwnd), WM_GO, WPARAM(0), LPARAM(0)) };
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = &self.dev;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picture_fits_with_bars() {
        let (_, d) = fit((1920, 1080), (1920, 1200));
        assert_eq!((d.left, d.top, d.right, d.bottom), (0, 60, 1920, 1140));
        let (_, d) = fit((1440, 900), (3840, 2160));
        assert_eq!((d.left, d.top, d.right, d.bottom), (192, 0, 3648, 2160));
    }
}
