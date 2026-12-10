//! The questions this PC asks its person as a receiver (PROTOCOL.md 3a "On the TV"): a small window on top of
//! everything, centred, with a line saying who asks, the pairing code in large digits when there is one, and the
//! buttons. Each window has a thread of its own (its message loop), so the connection that asked goes on answering
//! pings; the answer is read from there, and dropping the question takes the window down. [`pick`] is the same
//! window with any buttons, answered by the button's place (a TV asking for this PC's screen: Allow, Allow always,
//! Deny).

use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetSysColorBrush, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    COLOR_WINDOW, DEFAULT_CHARSET, HFONT, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::receiver::{Answer, Prompt};

const WM_GO: u32 = WM_APP + 9;
/// Buttons are numbered from here, in the order given.
const ID_BUTTON: usize = 200;

/// What the person did: a button, by its place, or closed the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Button(usize),
    Dismissed,
}

struct State {
    answer: Mutex<Option<Pick>>,
    hwnd: AtomicIsize,
}

thread_local! {
    /// The question of this thread's window, and how many buttons it has.
    static HERE: RefCell<Option<(Arc<State>, usize)>> = const { RefCell::new(None) };
}

/// A question up, answered by a button's place; taken down when dropped.
pub struct Picked {
    state: Arc<State>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Picked {
    pub fn picked(&self) -> Option<Pick> {
        *self.state.answer.lock().unwrap()
    }
}

pub struct Asked {
    picked: Picked,
    answers: Vec<Answer>,
}

impl Prompt for Asked {
    fn answer(&self) -> Option<Answer> {
        self.picked.picked().map(|p| match p {
            Pick::Button(i) => self.answers.get(i).copied().unwrap_or(Answer::Dismissed),
            Pick::Dismissed => Answer::Dismissed,
        })
    }
}

impl Drop for Picked {
    fn drop(&mut self) {
        let h = self.state.hwnd.load(Ordering::Relaxed);
        if h != 0 {
            // SAFETY: posting to the question's window; its thread destroys it and ends.
            let _ = unsafe { PostMessageW(Some(HWND(h as *mut _)), WM_GO, WPARAM(0), LPARAM(0)) };
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn answered(hwnd: HWND, a: Pick) {
    HERE.with(|h| {
        if let Some((s, _)) = h.borrow().as_ref() {
            s.answer.lock().unwrap().get_or_insert(a);
        }
    });
    // SAFETY: our own window, on its thread.
    let _ = unsafe { DestroyWindow(hwnd) };
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COMMAND => {
            let id = wp.0 & 0xFFFF;
            let a = HERE.with(|h| {
                h.borrow().as_ref().and_then(|(_, n)| {
                    id.checked_sub(ID_BUTTON)
                        .filter(|i| i < n)
                        .map(Pick::Button)
                })
            });
            match a {
                Some(a) => answered(hwnd, a),
                // Esc in the dialog: as closing it.
                None if id == IDCANCEL.0 as usize => answered(hwnd, Pick::Dismissed),
                None => {}
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            answered(hwnd, Pick::Dismissed);
            LRESULT(0)
        }
        WM_GO => {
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

fn font(px: i32, weight: i32) -> HFONT {
    // SAFETY: a font made from constants; deleted by the caller.
    unsafe {
        CreateFontW(
            -px,
            0,
            0,
            0,
            weight,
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

/// Puts the question up: `text` (who asks, what for), `big` (the code) if any, and the buttons, the first the
/// default. Returns at once.
pub fn ask(title: &str, text: &str, big: Option<&str>, buttons: Vec<(String, Answer)>) -> Asked {
    let answers = buttons.iter().map(|b| b.1).collect();
    let labels = buttons.into_iter().map(|b| b.0).collect();
    Asked {
        picked: window(title, text, big, labels, true),
        answers,
    }
}

/// Puts a question up with these buttons, answered by the button's place; no button is the default, so a key
/// pressed by chance as it comes up answers nothing. Returns at once.
pub fn pick(title: &str, text: &str, labels: Vec<String>) -> Picked {
    window(title, text, None, labels, false)
}

/// `default`: the first button answers Enter and has the focus.
fn window(
    title: &str,
    text: &str,
    big: Option<&str>,
    buttons: Vec<String>,
    default: bool,
) -> Picked {
    let state = Arc::new(State {
        answer: Mutex::new(None),
        hwnd: AtomicIsize::new(0),
    });
    let (title, text, big) = (title.to_string(), text.to_string(), big.map(String::from));
    let s = state.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let thread = std::thread::spawn(move || {
        HERE.with(|h| *h.borrow_mut() = Some((s.clone(), buttons.len())));
        // SAFETY: a window and its controls made, run and destroyed on this thread.
        unsafe {
            let Ok(instance) = GetModuleHandleW(None) else {
                let _ = tx.send(());
                return;
            };
            let class = w!("LuchAsk");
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
            let code_h = if big.is_some() { 70 } else { 0 };
            let (cw, ch) = (px(440), px(150 + code_h));
            let x = (GetSystemMetrics(SM_CXSCREEN) - cw) / 2;
            let y = (GetSystemMetrics(SM_CYSCREEN) - ch) / 2;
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
                let _ = tx.send(());
                return;
            };
            s.hwnd.store(win.0 as isize, Ordering::Relaxed);
            let _ = tx.send(());
            let (normal, large) = (font(px(15), 400), font(px(44), 600));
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
                    Some(windows::Win32::UI::WindowsAndMessaging::HMENU(id as *mut _)),
                    Some(instance.into()),
                    None,
                )
                .unwrap_or_default();
                SendMessageW(c, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
                c
            };
            // SS_NOPREFIX: an & in a name is shown, not taken for a mnemonic.
            child(
                w!("STATIC"),
                &text,
                WINDOW_STYLE(0x80),
                (16, 12, 400, 44),
                0,
                normal,
            );
            if let Some(code) = &big {
                // SS_CENTER
                child(
                    w!("STATIC"),
                    code,
                    WINDOW_STYLE(0x1),
                    (16, 58, 400, 60),
                    0,
                    large,
                );
            }
            let top = 64 + code_h;
            let n = buttons.len() as i32;
            let mut first = None;
            for (i, label) in buttons.iter().enumerate() {
                let right = 424 - (n - i as i32) * 120;
                // BS_DEFPUSHBUTTON for the first
                let style = WS_TABSTOP | WINDOW_STYLE(if i == 0 && default { 0x1 } else { 0 });
                let b = child(
                    w!("BUTTON"),
                    label,
                    style,
                    (right, top, 108, 32),
                    ID_BUTTON + i,
                    normal,
                );
                first.get_or_insert(b);
            }
            let _ = SetForegroundWindow(win);
            if let Some(b) = first.filter(|_| default) {
                let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetFocus(Some(b));
            }
            let _ = windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_ICONQUESTION);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if !IsDialogMessageW(win, &msg).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            s.hwnd.store(0, Ordering::Relaxed);
            let _ = DeleteObject(normal.into());
            let _ = DeleteObject(large.into());
        }
        // A window that could not be made, or closed: as no answer.
        s.answer.lock().unwrap().get_or_insert(Pick::Dismissed);
    });
    let _ = rx.recv();
    Picked {
        state,
        thread: Some(thread),
    }
}
