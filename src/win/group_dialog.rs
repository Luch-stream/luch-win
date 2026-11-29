//! The Play on Several TVs window, as the Mac's: one of three ready choices, the TVs (all ticked to begin with: the
//! usual wish is "everywhere"), for Screen Here, Sound There the TV that shows the picture, and whether this PC's
//! own speakers play in step too. No roles or modes to understand; sync.rs `plan` turns the answer into them.

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateFontW, DeleteObject, GetSysColorBrush, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    COLOR_WINDOW, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::sync::{Preset, PRESETS};

/// The texts of the window, in the tray's language.
pub struct Texts {
    pub title: &'static str,
    /// Title and line under it, per choice (as PRESETS).
    pub presets: [(&'static str, &'static str); 3],
    pub tvs: &'static str,
    pub picture_on: &'static str,
    /// This PC's speakers in step too, and the line under it.
    pub here: &'static str,
    pub here_detail: &'static str,
    pub play: &'static str,
    pub cancel: &'static str,
}

const ID_PRESET: i32 = 100;
const ID_TV: i32 = 200;
const ID_PICTURE: i32 = 300;
const ID_HERE: i32 = 400;
const BM_GETCHECK: u32 = 0x00F0;
const BM_SETCHECK: u32 = 0x00F1;
const CB_ADDSTRING: u32 = 0x0143;
const CB_GETCURSEL: u32 = 0x0147;
const CB_SETCURSEL: u32 = 0x014E;

/// What was chosen: the choice, the TVs ticked (their indexes in the list, in its order), the picture's TV, and
/// whether this PC's speakers play in step too.
pub type Answer = (Preset, Vec<usize>, Option<usize>, bool);

/// The answer once given, the choices' radio buttons, the TVs' boxes, the picture's list and the speakers' box.
type State = (Option<Answer>, Vec<HWND>, Vec<HWND>, HWND, HWND);

thread_local! {
    static STATE: std::cell::RefCell<State> = const {
        std::cell::RefCell::new((
            None,
            Vec::new(),
            Vec::new(),
            HWND(std::ptr::null_mut()),
            HWND(std::ptr::null_mut()),
        ))
    };
}

fn checked(h: HWND) -> bool {
    // SAFETY: a message to a control of ours.
    unsafe { SendMessageW(h, BM_GETCHECK, None, None) }.0 == 1
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: Win32 calls on our own window and its controls, on its thread.
    unsafe {
        match msg {
            WM_COMMAND => {
                let id = (wp.0 & 0xFFFF) as i32;
                if id == IDOK.0 {
                    STATE.with(|s| {
                        let mut s = s.borrow_mut();
                        let preset =
                            s.1.iter()
                                .position(|h| checked(*h))
                                .map_or(Preset::Screen, |i| PRESETS[i]);
                        let ticked: Vec<usize> =
                            (0..s.2.len()).filter(|i| checked(s.2[*i])).collect();
                        let pic = SendMessageW(s.3, CB_GETCURSEL, None, None).0;
                        let here = checked(s.4);
                        s.0 = Some((preset, ticked, (pic >= 0).then_some(pic as usize), here));
                    });
                    let _ = DestroyWindow(hwnd);
                } else if id == IDCANCEL.0 {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            // Labels, boxes and buttons on the window's own white, not the dialog grey.
            WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
                let dc = windows::Win32::Graphics::Gdi::HDC(wp.0 as *mut _);
                windows::Win32::Graphics::Gdi::SetBkMode(
                    dc,
                    windows::Win32::Graphics::Gdi::TRANSPARENT,
                );
                LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize)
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

/// Asks on the calling thread until Play or Cancel. `tvs`: the names, in the menu's order; `here`: whether this PC's
/// speakers are ticked to begin with (as last time).
pub fn ask(t: &Texts, tvs: &[String], here: bool) -> Option<Answer> {
    // SAFETY: a window and its controls made, run and destroyed on this thread.
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let class = w!("LuchGroup");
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
        let n = tvs.len() as i32;
        let height = 12 + 3 * 46 + 30 + n * 26 + 58 + 50 + 44;
        let (cw, ch) = (px(500), px(height + 40));
        let x = (GetSystemMetrics(SM_CXSCREEN) - cw) / 2;
        let y = (GetSystemMetrics(SM_CYSCREEN) - ch) / 2;
        let win = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_CONTROLPARENT | WS_EX_DLGMODALFRAME,
            class,
            &HSTRING::from(t.title),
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
        let font = |size: i32, weight: i32| {
            CreateFontW(
                -px(size),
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
        };
        let (normal, small, bold) = (font(15, 400), font(13, 400), font(15, 600));
        let child = |cls: PCWSTR, text: &str, style: u32, r: (i32, i32, i32, i32), id: i32, f| {
            let h = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                cls,
                &HSTRING::from(text),
                WS_CHILD | WS_VISIBLE | WINDOW_STYLE(style),
                px(r.0),
                px(r.1),
                px(r.2),
                px(r.3),
                Some(win),
                Some(HMENU(id as usize as *mut _)),
                Some(instance.into()),
                None,
            )
            .unwrap_or_default();
            SendMessageW(h, WM_SETFONT, Some(WPARAM(f as usize)), Some(LPARAM(1)));
            h
        };
        const RADIO: u32 = 0x9; // BS_AUTORADIOBUTTON
        const CHECK: u32 = 0x3; // BS_AUTOCHECKBOX
        let mut y = 12;
        let mut radios = Vec::new();
        for (i, (title, detail)) in t.presets.iter().enumerate() {
            let group = if i == 0 { WS_GROUP.0 } else { 0 };
            let r = child(
                w!("BUTTON"),
                title,
                RADIO | WS_TABSTOP.0 | group,
                (16, y, 460, 22),
                ID_PRESET + i as i32,
                bold.0,
            );
            child(w!("STATIC"), detail, 0, (36, y + 22, 440, 20), -1, small.0);
            radios.push(r);
            y += 46;
        }
        SendMessageW(radios[0], BM_SETCHECK, Some(WPARAM(1)), None);
        y += 6;
        child(w!("STATIC"), t.tvs, 0, (16, y, 460, 22), -1, normal.0);
        y += 24;
        let mut boxes = Vec::new();
        for (i, name) in tvs.iter().enumerate() {
            let b = child(
                w!("BUTTON"),
                name,
                CHECK | WS_TABSTOP.0 | if i == 0 { WS_GROUP.0 } else { 0 },
                (24, y, 450, 22),
                ID_TV + i as i32,
                normal.0,
            );
            SendMessageW(b, BM_SETCHECK, Some(WPARAM(1)), None);
            boxes.push(b);
            y += 26;
        }
        y += 8;
        child(
            w!("STATIC"),
            t.picture_on,
            0,
            (16, y + 4, 170, 22),
            -1,
            normal.0,
        );
        let combo = child(
            w!("COMBOBOX"),
            "",
            0x3 /* CBS_DROPDOWNLIST */ | WS_TABSTOP.0 | WS_VSCROLL.0 | WS_GROUP.0,
            (190, y, 286, 200),
            ID_PICTURE,
            normal.0,
        );
        for name in tvs {
            let text = HSTRING::from(name.as_str());
            SendMessageW(
                combo,
                CB_ADDSTRING,
                None,
                Some(LPARAM(text.as_ptr() as isize)),
            );
        }
        SendMessageW(combo, CB_SETCURSEL, Some(WPARAM(0)), None);
        y += 42;
        let here_box = child(
            w!("BUTTON"),
            t.here,
            CHECK | WS_TABSTOP.0 | WS_GROUP.0,
            (16, y, 460, 22),
            ID_HERE,
            normal.0,
        );
        child(
            w!("STATIC"),
            t.here_detail,
            0,
            (36, y + 22, 440, 20),
            -1,
            small.0,
        );
        if here {
            SendMessageW(here_box, BM_SETCHECK, Some(WPARAM(1)), None);
        }
        y += 58;
        child(
            w!("BUTTON"),
            t.play,
            0x1 /* BS_DEFPUSHBUTTON */ | WS_TABSTOP.0 | WS_GROUP.0,
            (256, y, 108, 32),
            IDOK.0,
            normal.0,
        );
        child(
            w!("BUTTON"),
            t.cancel,
            WS_TABSTOP.0,
            (372, y, 104, 32),
            IDCANCEL.0,
            normal.0,
        );
        STATE.with(|s| *s.borrow_mut() = (None, radios, boxes, combo, here_box));
        let _ = SetForegroundWindow(win);
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !IsDialogMessageW(win, &msg).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        for f in [normal, small, bold] {
            let _ = DeleteObject(f.into());
        }
        STATE.with(|s| s.borrow_mut().0.take())
    }
}
