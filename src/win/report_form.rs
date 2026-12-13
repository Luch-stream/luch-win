//! "Report a Problem…" (report.rs): a small window with what went wrong (text), Attach Files… (Windows' Open window,
//! several at once) and Send, which sends it all at once: the text, the files, the paired TVs' logs and kept reports,
//! this PC's facts (pressing Report and then Send is the consent). Only a build that sends nothing (LUCH_REPORT_DSN
//! empty) has Save instead, and says so. Opened from the tray, or from a TV's notification (PROTOCOL.md 6d) joined to
//! that TV's report. The report is made and sent on a thread of its own once the window goes; "Thanks for the
//! feedback!" with its number (LUCH-…) and the files that did not go, or that it goes by itself as soon as the server
//! can be reached (report/queue.rs), are said in a small window with one button, Close. One form at a time: a TV's
//! report while one is open does not replace it.

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetSysColorBrush, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    COLOR_WINDOW, DEFAULT_CHARSET, HFONT, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

const ID_TEXT: usize = 100;
const ID_ATTACH: usize = 101;
const ID_SEND: usize = 102;
const ID_CANCEL: usize = 103;
const ID_FILES: usize = 104;

pub(super) use crate::report_words::Words;

/// The form's words, in the language Windows speaks (lang.rs).
pub(super) fn words() -> &'static Words {
    crate::report_words::words(super::sys::ui_lang())
}

/// The form open now (its window), so a second is not opened.
static OPEN: AtomicBool = AtomicBool::new(false);
static WINDOW: AtomicIsize = AtomicIsize::new(0);

struct State {
    report: String,
    /// The TV whose report this joins.
    tv: Option<String>,
    files: Vec<PathBuf>,
    text: HWND,
    list: HWND,
}

thread_local! {
    static HERE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// The text of a window (an edit box's).
fn text_of(h: HWND) -> String {
    // SAFETY: a buffer of the length the window says, plus its end.
    unsafe {
        let n = GetWindowTextLengthW(h).max(0) as usize;
        let mut buf = vec![0u16; n + 1];
        let got = GetWindowTextW(h, &mut buf).max(0) as usize;
        String::from_utf16_lossy(&buf[..got.min(n)])
    }
}

fn set_text(h: HWND, s: &str) {
    // SAFETY: a string that lives through the call.
    let _ = unsafe { SetWindowTextW(h, &HSTRING::from(s)) };
}

/// The files picked, one per line.
fn show_files(s: &State) {
    let w = words();
    let shown = if s.files.is_empty() {
        w.no_files.to_string()
    } else {
        s.files
            .iter()
            .map(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default()
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    set_text(s.list, &shown);
}

/// The person pressed Send (or Save): the window goes and the report is made and sent on a thread of its own. Its
/// number is said only once it is in (the thanks); before that it is "the report".
fn send(hwnd: HWND) {
    let Some(s) = HERE.with(|h| h.borrow_mut().take()) else {
        return;
    };
    let what = text_of(s.text);
    // SAFETY: our own window, on its thread.
    let _ = unsafe { DestroyWindow(hwnd) };
    std::thread::spawn(move || {
        let w = words();
        super::tray::note(w.title, w.sending, false);
        let folder = |p: &std::path::Path| super::open_path(p.parent().unwrap_or(p));
        let (title, text) = match super::send_report(&what, &s.report, s.tv.as_deref(), &s.files) {
            Ok(super::ReportDone::Sent(sent)) => (w.thanks.to_string(), w.sent(&sent)),
            Ok(super::ReportDone::Queued) => (w.thanks.to_string(), w.thanks_later.to_string()),
            Ok(super::ReportDone::Saved(path)) => {
                folder(&path);
                (
                    w.title.to_string(),
                    format!("{}\n\n{}", w.cannot_send, path.display()),
                )
            }
            Ok(super::ReportDone::Refused(why, zip)) => {
                folder(&zip);
                (
                    w.failed.to_string(),
                    format!("{}\n\n{}", w.refused.replace("{why}", &why), zip.display()),
                )
            }
            Err(e) => (w.failed.to_string(), e),
        };
        done(&title, &text);
    });
}

/// The end of a report: a heading (the thanks, or why not), a few lines and one button, Close.
fn done(title: &str, text: &str) {
    extern "system" fn done_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            // Close, Enter (the default button) or Esc.
            WM_COMMAND if matches!(wp.0 & 0xFFFF, id if id == ID_CANCEL || id == IDOK.0 as usize || id == IDCANCEL.0 as usize) =>
            {
                // SAFETY: our own window, on its thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                LRESULT(0)
            }
            WM_CLOSE => {
                // SAFETY: our own window, on its thread.
                let _ = unsafe { DestroyWindow(hwnd) };
                LRESULT(0)
            }
            WM_DESTROY => {
                // SAFETY: ends this thread's message loop.
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            // SAFETY: the default handling of everything else.
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }
    let w = words();
    // SAFETY: a window and its controls made, run and destroyed on this thread.
    unsafe {
        let Ok(instance) = GetModuleHandleW(None) else {
            return;
        };
        let class = w!("LuchReportDone");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(done_proc),
            hInstance: instance.into(),
            lpszClassName: class,
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let k = windows::Win32::UI::HiDpi::GetDpiForSystem() as i32;
        let px = |v: i32| v * k / 96;
        let (cw, ch) = (px(460), px(250));
        let x = (GetSystemMetrics(SM_CXSCREEN) - cw) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - ch) / 2;
        let Ok(win) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_CONTROLPARENT | WS_EX_DLGMODALFRAME,
            class,
            w!("Luch"),
            WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x,
            y,
            cw,
            ch,
            None,
            None,
            Some(instance.into()),
            None,
        ) else {
            return;
        };
        let (big, normal) = (font(px(20)), font(px(15)));
        let child = |cls: PCWSTR,
                     text: &str,
                     style: WINDOW_STYLE,
                     r: (i32, i32, i32, i32),
                     id: usize,
                     f: HFONT| {
            let c = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                cls,
                &HSTRING::from(text),
                WS_CHILD | WS_VISIBLE | style,
                px(r.0),
                px(r.1),
                px(r.2),
                px(r.3),
                Some(win),
                Some(HMENU(id as *mut _)),
                Some(instance.into()),
                None,
            )
            .unwrap_or_default();
            SendMessageW(c, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
            c
        };
        // SS_NOPREFIX: an & in it is shown, not taken for a shortcut.
        child(
            w!("STATIC"),
            title,
            WINDOW_STYLE(0x80),
            (16, 14, 420, 30),
            0,
            big,
        );
        // A read-only edit box without a border (ES_MULTILINE | ES_AUTOVSCROLL | ES_READONLY): long lines (a folder's
        // path) wrap, more lines scroll, and the number can be selected and copied.
        child(
            w!("EDIT"),
            &text.replace('\n', "\r\n"),
            WS_VSCROLL | WINDOW_STYLE(0x4 | 0x40 | 0x800),
            (16, 50, 420, 110),
            0,
            normal,
        );
        // BS_DEFPUSHBUTTON
        let close = child(
            w!("BUTTON"),
            w.close,
            WS_TABSTOP | WINDOW_STYLE(0x1),
            (328, 168, 108, 32),
            ID_CANCEL,
            normal,
        );
        let _ = SetForegroundWindow(win);
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(close));
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(win, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let _ = DeleteObject(big.into());
        let _ = DeleteObject(normal.into());
    }
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            match wp.0 & 0xFFFF {
                ID_SEND => send(hwnd),
                ID_ATTACH => {
                    let w = words();
                    if let Some(picked) = super::tray::pick_files_for(
                        hwnd,
                        w.attach.trim_end_matches('…'),
                        "*",
                        "*.*",
                    ) {
                        HERE.with(|h| {
                            if let Some(s) = h.borrow_mut().as_mut() {
                                for p in picked {
                                    if !s.files.contains(&p) {
                                        s.files.push(p);
                                    }
                                }
                                show_files(s);
                            }
                        });
                    }
                }
                // Esc in the dialog, or Cancel.
                id if id == ID_CANCEL || id == IDCANCEL.0 as usize => {
                    // SAFETY: our own window, on its thread.
                    let _ = unsafe { DestroyWindow(hwnd) };
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: our own window, on its thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: the default handling of everything else.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn font(px: i32) -> HFONT {
    // SAFETY: a font made from constants; deleted by the caller.
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            400,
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

/// Opens the form: a report of its own, or joined to a TV's (`joined`: the TV's name, cleaned, and its report id).
/// Returns at once; with a form open already, that one comes to the front.
pub fn open(joined: Option<(String, String)>) {
    if OPEN.swap(true, Ordering::SeqCst) {
        let h = WINDOW.load(Ordering::Relaxed);
        if h != 0 {
            // SAFETY: a window of ours; harmless if it is going.
            let _ = unsafe { SetForegroundWindow(HWND(h as *mut _)) };
        }
        if joined.is_some() {
            eprintln!("[luch] a TV's report came while a report form is open: that form stays");
        }
        return;
    }
    std::thread::spawn(move || {
        let (tv, report) = match joined {
            Some((name, report)) => (Some(name), report),
            None => (None, crate::report::new_report_id()),
        };
        run(tv, report);
        WINDOW.store(0, Ordering::Relaxed);
        OPEN.store(false, Ordering::SeqCst);
    });
}

fn run(tv: Option<String>, report: String) {
    let w = words();
    let can_send = crate::crash::dsn().is_some();
    // SAFETY: a window and its controls made, run and destroyed on this thread.
    unsafe {
        let Ok(instance) = GetModuleHandleW(None) else {
            return;
        };
        let class = w!("LuchReport");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: instance.into(),
            lpszClassName: class,
            hbrBackground: GetSysColorBrush(COLOR_WINDOW),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let k = windows::Win32::UI::HiDpi::GetDpiForSystem() as i32;
        let px = |v: i32| v * k / 96;
        let (cw, ch) = (px(520), px(360));
        let x = (GetSystemMetrics(SM_CXSCREEN) - cw) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - ch) / 2;
        // No number yet: it is said with the thanks once the report is in.
        let title = w.title.to_string();
        let Ok(win) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_CONTROLPARENT | WS_EX_DLGMODALFRAME,
            class,
            &HSTRING::from(title),
            WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x,
            y,
            cw,
            ch,
            None,
            None,
            Some(instance.into()),
            None,
        ) else {
            return;
        };
        WINDOW.store(win.0 as isize, Ordering::Relaxed);
        let normal = font(px(15));
        let child =
            |cls: PCWSTR, text: &str, style: WINDOW_STYLE, r: (i32, i32, i32, i32), id: usize| {
                let edit = id == ID_TEXT;
                let c = CreateWindowExW(
                    if edit {
                        WS_EX_CLIENTEDGE
                    } else {
                        WINDOW_EX_STYLE(0)
                    },
                    cls,
                    &HSTRING::from(text),
                    WS_CHILD | WS_VISIBLE | style,
                    px(r.0),
                    px(r.1),
                    px(r.2),
                    px(r.3),
                    Some(win),
                    Some(HMENU(id as *mut _)),
                    Some(instance.into()),
                    None,
                )
                .unwrap_or_default();
                SendMessageW(
                    c,
                    WM_SETFONT,
                    Some(WPARAM(normal.0 as usize)),
                    Some(LPARAM(1)),
                );
                c
            };
        let heading = match &tv {
            Some(name) => w.tv.replace("{tv}", name),
            None => w.what.to_string(),
        };
        child(
            w!("STATIC"),
            &heading,
            WINDOW_STYLE(0),
            (16, 12, 480, 22),
            0,
        );
        // ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN
        let text = child(
            w!("EDIT"),
            "",
            WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(0x4 | 0x40 | 0x1000),
            (16, 38, 480, 170),
            ID_TEXT,
        );
        let list = child(
            w!("STATIC"),
            "",
            WINDOW_STYLE(0),
            (16, 216, 480, 40),
            ID_FILES,
        );
        child(
            w!("BUTTON"),
            w.attach,
            WS_TABSTOP,
            (16, 268, 150, 32),
            ID_ATTACH,
        );
        // BS_DEFPUSHBUTTON
        child(
            w!("BUTTON"),
            if can_send { w.send } else { w.save },
            WS_TABSTOP | WINDOW_STYLE(0x1),
            (276, 268, 108, 32),
            ID_SEND,
        );
        child(
            w!("BUTTON"),
            w.cancel,
            WS_TABSTOP,
            (388, 268, 108, 32),
            ID_CANCEL,
        );
        HERE.with(|h| {
            let s = State {
                report,
                tv,
                files: Vec::new(),
                text,
                list,
            };
            show_files(&s);
            *h.borrow_mut() = Some(s);
        });
        let _ = SetForegroundWindow(win);
        let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(text));
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(win, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        HERE.with(|h| h.borrow_mut().take());
        let _ = DeleteObject(normal.into());
    }
}
