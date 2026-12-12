//! The small window that asks this PC's person for one line: the code a TV shows while pairing (PROTOCOL.md 3a), or
//! a TV's address. It runs on the calling thread until OK or Cancel, in any of luch-win's processes (the tray,
//! Explorer's Show on TV, the browser extension's host). The code window says where the code is, takes only digits
//! and lets OK through only once the code can be whole (a Luch receiver's six digits, a Miracast PIN's eight, an AirPlay
//! TV's 4 to 8): a code of the wrong length never reaches the TV. It is sent on OK or Enter only, never by itself.

use std::cell::RefCell;

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetSysColorBrush, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    COLOR_WINDOW, DEFAULT_CHARSET, HFONT, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::lang::Lang;

const ID_EDIT: i32 = 100;
/// EN_CHANGE, in the high word of a WM_COMMAND from the edit box.
const EN_CHANGE: usize = 0x0300;

struct Words {
    allow_first: &'static str,
    allow_only: &'static str,
    the_tv: &'static str,
    title: &'static str,
    prompt: &'static str,
    hint: &'static str,
    cancel: &'static str,
}

const EN: Words = Words {
    allow_first: "asks its person first: press Allow on the TV, then type here the code it shows.",
    allow_only: "asks its person: press Allow on the TV.",
    the_tv: "The TV",
    title: "Pair with",
    prompt: "Type the 6-digit code the TV shows:",
    hint: "The code is in a corner of the TV's screen (or in its notifications); the TV may ask Allow first. OK \
           lights up once all six digits are in.",
    cancel: "Cancel",
};

const RU: Words = Words {
    allow_first: "сначала спрашивает на своём экране: нажмите «Разрешить» на ТВ, затем введите здесь код, который он покажет.",
    allow_only: "спрашивает на своём экране: нажмите «Разрешить» на ТВ.",
    the_tv: "ТВ",
    title: "Сопряжение с",
    prompt: "Введите 6-значный код с экрана ТВ:",
    hint: "Код — в углу экрана ТВ (или в его уведомлениях); сначала ТВ может спросить «Разрешить». OK загорится, \
           когда введены все шесть цифр.",
    cancel: "Отмена",
};

const UK: Words = Words {
    allow_first: "спершу питає на своєму екрані: натисніть «Дозволити» на ТБ, а потім введіть тут код, який він покаже.",
    allow_only: "питає на своєму екрані: натисніть «Дозволити» на ТБ.",
    the_tv: "ТБ",
    title: "Сполучення з",
    prompt: "Введіть 6-значний код з екрана ТБ:",
    hint: "Код — у кутку екрана ТБ (або в його сповіщеннях); спершу ТБ може попросити «Дозволити». OK запрацює, \
           коли введете всі шість цифр.",
    cancel: "Скасувати",
};

fn words() -> &'static Words {
    match super::sys::ui_lang() {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
}

/// An AirPlay TV in HomeKit's backoff (tvs::show `Code::AirPlay`'s `wait_s`): until when it refuses tries, the words
/// counting it down and those for a code typed while more than `refuse_over` is left (`{n}`: the seconds left),
/// which the window refuses and stays open.
#[derive(Clone)]
pub struct Wait {
    pub until: std::time::Instant,
    pub waiting: String,
    pub early: String,
    pub refuse_over: std::time::Duration,
    /// A code was typed too early: `early` stays said (counting down) instead of `waiting`.
    pub refused: bool,
}

impl Wait {
    fn left(&self) -> std::time::Duration {
        self.until
            .saturating_duration_since(std::time::Instant::now())
    }

    fn words(text: &str, left: std::time::Duration) -> String {
        text.replace("{n}", &left.as_secs_f64().ceil().to_string())
    }
}

/// The window of this thread: what was typed (once OK), its edit box, OK button and hint, how many digits the code it
/// asks for may have (0 to 0: a line), and a TV's wait with the hint to put back after it.
struct State {
    typed: Option<String>,
    edit: HWND,
    ok: HWND,
    note: HWND,
    code: (usize, usize),
    wait: Option<Wait>,
    hint: String,
    /// What the hint says now: set again only when it changes.
    said: String,
}

thread_local! {
    static HERE: RefCell<State> = const {
        RefCell::new(State {
            typed: None,
            edit: HWND(std::ptr::null_mut()),
            ok: HWND(std::ptr::null_mut()),
            note: HWND(std::ptr::null_mut()),
            code: (0, 0),
            wait: None,
            hint: String::new(),
            said: String::new(),
        })
    };
}

/// A TV's wait, once more a quarter of a second on: its countdown in the hint, the hint back once it is over.
fn tick_wait() {
    let (note, text) = HERE.with(|h| {
        let mut h = h.borrow_mut();
        let Some(w) = h.wait.as_ref() else {
            return (h.note, None);
        };
        let left = w.left();
        let text = if left.is_zero() {
            h.wait = None;
            h.hint.clone()
        } else {
            Wait::words(if w.refused { &w.early } else { &w.waiting }, left)
        };
        if text == h.said {
            return (h.note, None);
        }
        h.said = text.clone();
        (h.note, Some(text))
    });
    if let Some(t) = text {
        // SAFETY: our own static control, on its thread.
        unsafe {
            let _ = SetWindowTextW(note, &HSTRING::from(t));
        }
    }
}

fn text_of(edit: HWND) -> String {
    let mut buf = [0u16; 1024];
    // SAFETY: our own edit box, a buffer of its size.
    let n = unsafe { GetWindowTextW(edit, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// Whether OK may take `text`: anything for a line, six digits (spaces and dashes aside) for a Luch code, as many as
/// asked for another TV's code or PIN (`min` to `max`).
fn acceptable(text: &str, (min, max): (usize, usize)) -> bool {
    match (min, max) {
        (0, 0) => true,
        (6, 6) => crate::pair::clean_code(text).is_ok(),
        _ => {
            let digits: Vec<char> = text.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
            (min..=max).contains(&digits.len()) && digits.iter().all(char::is_ascii_digit)
        }
    }
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: Win32 calls on our own window and its controls, on its thread.
    unsafe {
        match msg {
            WM_COMMAND => {
                let (id, what) = ((wp.0 & 0xFFFF) as i32, (wp.0 >> 16) & 0xFFFF);
                let (edit, ok, code) = HERE.with(|h| {
                    let h = h.borrow();
                    (h.edit, h.ok, h.code)
                });
                if id == ID_EDIT && what == EN_CHANGE {
                    let _ = EnableWindow(ok, acceptable(&text_of(edit), code));
                } else if id == IDOK.0 {
                    let text = text_of(edit);
                    // Typed while the TV still refuses tries for longer than a code waits: said, not sent.
                    let early = acceptable(&text, code)
                        && HERE.with(|h| {
                            let mut h = h.borrow_mut();
                            match h.wait.as_mut() {
                                Some(w) if w.left() > w.refuse_over => {
                                    w.refused = true;
                                    true
                                }
                                _ => false,
                            }
                        });
                    if early {
                        tick_wait();
                        let _ =
                            windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_ICONWARNING);
                    } else if acceptable(&text, code) {
                        HERE.with(|h| h.borrow_mut().typed = Some(text));
                        let _ = DestroyWindow(hwnd);
                    } else {
                        // Enter before the code is whole: the window stays, the person types on.
                        let _ =
                            windows::Win32::System::Diagnostics::Debug::MessageBeep(MB_ICONWARNING);
                    }
                } else if id == IDCANCEL.0 {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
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

/// The code `tv` shows, as typed: six digits (spaces or a dash between them allowed); None when the person gave up,
/// or once `gone()` says the TV stopped waiting (the window closes by itself).
pub fn ask_code(tv: &str, gone: &dyn Fn() -> bool) -> Option<String> {
    let w = words();
    ask(
        &format!("{} {tv}", w.title),
        w.prompt,
        Some(w.hint),
        (6, 6),
        false,
        9,
        "",
        None,
        gone,
    )
}

/// The code or PIN a TV without Luch shows, of `digits` digits (a Miracast sink's 8, an AirPlay TV's 4 to 8), in the
/// same window; an AirPlay TV's `wait` counted down in it.
pub fn ask_digits(
    title: &str,
    prompt: &str,
    hint: &str,
    digits: std::ops::RangeInclusive<usize>,
    wait: Option<Wait>,
    gone: &dyn Fn() -> bool,
) -> Option<String> {
    // Room for a dash or spaces between the digits.
    ask(
        title,
        prompt,
        Some(hint),
        (*digits.start(), *digits.end()),
        false,
        digits.end() + 3,
        "",
        wait,
        gone,
    )
}

/// A password (an AirPlay device's), not shown as typed.
pub fn ask_secret(title: &str, prompt: &str, gone: &dyn Fn() -> bool) -> Option<String> {
    ask(title, prompt, None, (0, 0), true, 256, "", None, gone)
}

/// One line typed (an address, a link), `initial` in it to begin with; None on Cancel.
pub fn ask_line(title: &str, prompt: &str, limit: usize, initial: &str) -> Option<String> {
    ask(
        title,
        prompt,
        None,
        (0, 0),
        false,
        limit,
        initial,
        None,
        &|| false,
    )
}

/// A notice on this PC that `tv` (empty: "the TV") asks its own person to Allow, and, `then_code`, that a code to
/// type here comes after; taken down when dropped.
pub fn allow_notice(tv: &str, then_code: bool) -> super::prompt::Asked {
    let w = words();
    let tv = if tv.is_empty() { w.the_tv } else { tv };
    super::prompt::ask(
        "Luch",
        &format!(
            "{tv} {}",
            if then_code {
                w.allow_first
            } else {
                w.allow_only
            }
        ),
        None,
        vec![("OK".into(), crate::receiver::Answer::Dismissed)],
    )
}

/// A notice on this PC that the TV could not bring its screen up for the show and waits a minute for its person to
/// open Luch there (`screen_not_shown`); taken down when dropped (the late ready, the end).
pub fn not_shown_notice() -> super::prompt::Asked {
    super::prompt::ask(
        "Luch",
        crate::tvs::words::get(super::sys::ui_lang()).not_shown,
        None,
        vec![("OK".into(), crate::receiver::Answer::Dismissed)],
    )
}

/// The window: `prompt` over the edit box, OK and Cancel beside it; `hint` under them. A code (`digits` > 0) is
/// digits only, large, OK only once all are in; a `secret` is not shown as typed.
#[allow(clippy::too_many_arguments)]
fn ask(
    title: &str,
    prompt: &str,
    hint: Option<&str>,
    digits: (usize, usize),
    secret: bool,
    limit: usize,
    initial: &str,
    wait: Option<Wait>,
    gone: &dyn Fn() -> bool,
) -> Option<String> {
    let w = words();
    let code = digits.1 > 0;
    // SAFETY: a window and its controls made, run and destroyed on this thread.
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let class = w!("LuchCode");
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
        let (cw, ch) = (px(380), px(if hint.is_some() { 236 } else { 170 }));
        let x = (GetSystemMetrics(SM_CXSCREEN) - cw) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - ch) / 2;
        let win = CreateWindowExW(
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
        )
        .ok()?;
        let (small, big) = (font(px(15), 400), font(px(26), 600));
        let child =
            |cls: PCWSTR, text: &str, style: WINDOW_STYLE, r: (i32, i32, i32, i32), id: i32| {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    cls,
                    &HSTRING::from(text),
                    WS_CHILD | WS_VISIBLE | style,
                    px(r.0),
                    px(r.1),
                    px(r.2),
                    px(r.3),
                    Some(win),
                    Some(HMENU(id as isize as *mut _)),
                    Some(instance.into()),
                    None,
                )
                .unwrap_or_default()
            };
        let label = child(w!("STATIC"), prompt, WINDOW_STYLE(0), (16, 12, 340, 22), -1);
        let edit = child(
            w!("EDIT"),
            initial,
            WS_TABSTOP
                | WS_BORDER
                | WINDOW_STYLE(if code {
                    0x2000 /* ES_NUMBER */ | 0x1 /* ES_CENTER */
                } else if secret {
                    0x80 /* ES_AUTOHSCROLL */ | 0x20 /* ES_PASSWORD */
                } else {
                    0x80 /* ES_AUTOHSCROLL */
                }),
            (16, 40, 208, 38),
            ID_EDIT,
        );
        let ok = child(
            w!("BUTTON"),
            "OK",
            WS_TABSTOP | WINDOW_STYLE(0x1 /* BS_DEFPUSHBUTTON */),
            (236, 40, 120, 38),
            IDOK.0,
        );
        let cancel = child(
            w!("BUTTON"),
            w.cancel,
            WS_TABSTOP,
            (236, 86, 120, 30),
            IDCANCEL.0,
        );
        let note = hint.map(|h| child(w!("STATIC"), h, WINDOW_STYLE(0), (16, 128, 340, 66), -1));
        let edit_font = if code { big } else { small };
        for (c, f) in [
            (label, small),
            (edit, edit_font),
            (ok, small),
            (cancel, small),
        ]
        .into_iter()
        .chain(note.map(|n| (n, small)))
        {
            SendMessageW(c, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
        }
        SendMessageW(
            edit,
            0x00C5, /* EM_SETLIMITTEXT */
            Some(WPARAM(limit)),
            None,
        );
        HERE.with(|h| {
            *h.borrow_mut() = State {
                typed: None,
                edit,
                ok,
                note: note.unwrap_or_default(),
                code: digits,
                wait: wait.filter(|_| note.is_some()),
                hint: hint.unwrap_or("").to_string(),
                said: hint.unwrap_or("").to_string(),
            }
        });
        tick_wait();
        let _ = EnableWindow(ok, acceptable(initial, digits));
        let _ = SetForegroundWindow(win);
        let _ = SetFocus(Some(edit));
        // Four times a second: has the TV stopped waiting? Then the question goes.
        let _ = SetTimer(Some(win), 1, 250, None);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_TIMER && msg.hwnd == win {
                if gone() {
                    let _ = DestroyWindow(win);
                }
                tick_wait();
                continue;
            }
            if !IsDialogMessageW(win, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        let _ = DeleteObject(small.into());
        let _ = DeleteObject(big.into());
        HERE.with(|h| h.borrow_mut().typed.take())
    }
}

/// Pairing where there is no tray to tell things in (Explorer's Show on TV, the browser extension's host): a notice
/// while the TV asks Allow first, then the code in this window.
#[derive(Default)]
pub struct WindowUi {
    notice: Option<super::prompt::Asked>,
}

impl crate::control::PairUi for WindowUi {
    fn asking_on_tv(&mut self, tv: &str) {
        self.notice = Some(allow_notice(tv, true));
    }
    fn code(&mut self, tv: &str, gone: &dyn Fn() -> bool) -> Option<String> {
        self.notice = None;
        ask_code(tv, gone)
    }
    fn paired(&mut self, _tv: &str) {
        self.notice = None;
    }
    fn not_shown(&mut self, _tv: &str) {
        self.notice = Some(not_shown_notice());
    }
    fn shown_late(&mut self, _tv: &str) {
        self.notice = None;
    }
    fn nobody_opened(&mut self, tv: &str) {
        self.notice = None;
        super::shell::info(&format!(
            "{tv}: {}",
            crate::tvs::words::get(super::sys::ui_lang()).nobody_opened
        ));
    }
}
