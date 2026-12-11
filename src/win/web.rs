//! The web receiver with Windows' parts (web/ has the server): the question about a new browser in a small window
//! with its code (prompt.rs), the session to a browser (the screen or a window, H.264 through Media Foundation, the
//! sound as for a TV, both over its websocket), the page's address as a QR code in a window of its own, and `luch-win
//! web` from a console.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use luch_proto::{control, session, wire};
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint, FillRect, GetStockObject,
    SetBkMode, DT_CENTER, DT_NOPREFIX, DT_WORDBREAK, HBRUSH, PAINTSTRUCT, TRANSPARENT, WHITE_BRUSH,
};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use super::{mf, sound, sys, Picture};
use crate::cli::Options;
use crate::lang::Lang;
use crate::pipeline::{Encoder, Signals};
use crate::receiver::{Answer, Prompt};
use crate::settings::LowLatency;
use crate::tx::Tx;
use crate::web::{self, auth, Browser};

pub struct Words {
    pub title: &'static str,
    pub on: &'static str,
    pub open_on_tv: &'static str,
    pub no_network: &'static str,
    pub copy: &'static str,
    pub qr: &'static str,
    pub show_on: &'static str,
    pub allowed: &'static str,
    pub forget: &'static str,
    pub ask_title: &'static str,
    pub ask_text: &'static str,
    pub allow: &'static str,
    pub deny: &'static str,
    pub failed: &'static str,
    pub came: &'static str,
}

const EN: Words = Words {
    title: "Web Receiver",
    on: "Let Browsers Watch This Screen",
    open_on_tv: "Open in a browser on the TV:",
    no_network: "No network",
    copy: "Copy Address",
    qr: "Show QR Code",
    show_on: "Show the Screen on",
    allowed: "Allowed browsers:",
    forget: "Forget",
    ask_title: "Let a browser watch this screen?",
    ask_text: "wants to show this screen. Allow it only if it shows this code:",
    allow: "Allow",
    deny: "Deny",
    failed: "The web receiver is off",
    came: "A browser is in",
};

const RU: Words = Words {
    title: "Веб-приёмник",
    on: "Разрешить браузерам смотреть этот экран",
    open_on_tv: "Откройте в браузере на ТВ:",
    no_network: "Нет сети",
    copy: "Скопировать адрес",
    qr: "Показать QR-код",
    show_on: "Показать экран на",
    allowed: "Разрешённые браузеры:",
    forget: "Забыть",
    ask_title: "Разрешить браузеру смотреть этот экран?",
    ask_text: "хочет показывать этот экран. Разрешите, только если там этот код:",
    allow: "Разрешить",
    deny: "Запретить",
    failed: "Веб-приёмник выключен",
    came: "Подключился браузер",
};

const UK: Words = Words {
    title: "Веб-приймач",
    on: "Дозволити браузерам дивитися цей екран",
    open_on_tv: "Відкрийте в браузері на ТБ:",
    no_network: "Немає мережі",
    copy: "Скопіювати адресу",
    qr: "Показати QR-код",
    show_on: "Показати екран на",
    allowed: "Дозволені браузери:",
    forget: "Забути",
    ask_title: "Дозволити браузеру дивитися цей екран?",
    ask_text: "хоче показувати цей екран. Дозвольте, лише якщо там той самий код:",
    allow: "Дозволити",
    deny: "Не дозволяти",
    failed: "Веб-приймач вимкнено",
    came: "Підключився браузер",
};

pub fn words() -> &'static Words {
    match sys::ui_lang() {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
}

/// Asks this PC's person about a browser (numeric comparison: the code on its page is the code here), for at most
/// `auth::ASK`; the window goes when answered or when the time is up.
pub fn ask_person(name: &str, address: &str, code: &str) -> Option<bool> {
    let w = words();
    let q = super::prompt::ask(
        w.ask_title,
        &format!("{name} ({address}) {}", w.ask_text),
        Some(code),
        vec![
            (w.allow.to_string(), Answer::Allow),
            (w.deny.to_string(), Answer::Deny),
        ],
    );
    let until = Instant::now() + auth::ASK;
    while Instant::now() < until {
        match q.answer() {
            Some(Answer::Allow) => return Some(true),
            Some(Answer::Deny) => return Some(false),
            Some(Answer::Dismissed) => return None,
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    None
}

/// The web receiver on `port` of `bind`, its certificate and allowed browsers in %APPDATA%\Luch.
pub fn serve(
    bind: std::net::IpAddr,
    port: u16,
    host: Arc<dyn web::Host>,
) -> Result<web::Server, String> {
    let dir = crate::pair::config_dir().map_err(|e| e.to_string())?;
    web::serve(
        web::Config {
            dir,
            bind,
            port,
            id: super::sender_id(),
            name: super::host_name(),
        },
        host,
    )
    .map_err(|e| format!("port {port}: {e}"))
}

/// The address a browser on the LAN opens (PROTOCOL.md 1e): this PC's IPv4 LAN address (not a VPN's); on an IPv6-only
/// network a stable global or unique-local IPv6 address, else its link-local one, in brackets without a zone.
pub fn address(port: u16) -> Option<String> {
    let ip = sys::lan_addresses()
        .into_iter()
        .map(|(ip, _)| std::net::IpAddr::V4(ip))
        .next()
        .or_else(|| web::lan_ip().map(Into::into))
        .or_else(|| crate::addr::own_host(&sys::own_addresses()))?;
    Some(web::url(ip, port))
}

/// Shows this PC's screen (or the window of `o.window`) in the browser `b` until `signals.stop`: H.264 (WebCodecs
/// has it everywhere) at the size its screen and the quality chosen make, and this PC's sound with it.
pub fn run_session(b: &Arc<Browser>, o: &Options, signals: Arc<Signals>) -> Result<(), String> {
    sys::dpi_aware();
    // SAFETY: once per thread, before any COM call.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|e| format!("CoInitializeEx: {e}"))?;
    let _session = sys::SessionGuard::start();
    let _mmcss = sys::Mmcss::capture();
    let (pic, first) = Picture::with_capture(o)?;
    let screen = crate::pipeline::Capture::size(&first);
    let welcome = b.welcome();
    let (w, h) = match (&o.size, o.quality) {
        // The browser is sent H.264 only.
        (None, Some(q)) => q.size(&welcome, "video/avc", session::FPS, Some(screen)),
        (size, _) => session::session_size(size.as_deref(), None),
    };
    let (w, h) = if pic.window.is_some() {
        crate::quality::fit_window(screen, (w, h))
    } else {
        (w, h)
    };
    let mut settings = LowLatency::new(w, h, session::FPS, crate::codec::Codec::Avc);
    settings.kbps = crate::quality::kbps(o.kbps, (w, h));
    // The processor's encoder within 1080p, as in a mirror (quality::rung_settings): the page is told the size the
    // encoder that started encodes at.
    let mut enc = mf::MfEncoder::first_of(
        &pic.dev,
        &pic.ctx,
        screen,
        &|r| crate::quality::rung_settings(&settings, r.codec, r.software),
        pic.vendor,
        &[settings.codec],
        &[],
    )
    .map_err(|e| format!("encoder: {e}"))?;
    let settings = crate::quality::rung_settings(&settings, settings.codec, enc.rung().software);
    let (w, h) = (settings.width, settings.height);
    let video = control::Video {
        codec: "video/avc",
        width: w,
        height: h,
        fps: session::FPS,
    };
    eprintln!(
        "[luch-win] web {}: {}x{} -> {w}x{h} video/avc {} kbit/s with {}",
        b.label(),
        screen.0,
        screen.1,
        settings.kbps,
        enc.name()
    );
    // Opus: the page decodes it with WebCodecs, and the browser lists no other.
    let audio = crate::sound_format::start_block(crate::sound_format::OPUS);
    // The colour said, as to any receiver (PROTOCOL.md 4): the page's decoder reads it from the stream too.
    let start =
        crate::color::mirror_start(Some(&video), o.sound.then_some(&audio), &welcome, false);
    if let Err(e) = b.start(&start, signals.clone()) {
        // The browser left (its tab closed, the TV turned off) as the showing began: nothing went wrong.
        if b.is_gone() {
            eprintln!("[luch-win] web {}: {e}", b.label());
            return Ok(());
        }
        return Err(e);
    }
    let mut video_tx = Tx::new(b.media(wire::KIND_VIDEO, signals.clone()), wire::KIND_VIDEO);
    let clock = sys::Qpc::new();
    let base = crate::pipeline::Clock::now_us(&clock);
    let sound_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sound = if o.sound {
        let tx = Tx::new(b.media(wire::KIND_AUDIO, signals.clone()), wire::KIND_AUDIO);
        sound::send_many(
            crate::sound_format::OPUS,
            Arc::new(Mutex::new(vec![(String::new(), tx)])),
            None,
            base,
            None,
            None,
            sound_stop.clone(),
        )
        .map_err(|e| eprintln!("[luch-win] no sound: {e}"))
        .ok()
    } else {
        None
    };
    let (mut since, mut bytes, mut frames, mut host_sum) = (Instant::now(), 0u64, 0u32, 0u64);
    // An encoder that breaks: the next H.264 one goes on from a keyframe (pump_one_codec).
    let counts = super::pump_one_codec(
        o,
        pic,
        first,
        &mut enc,
        &settings,
        &clock,
        session::FPS,
        &signals,
        |p, at, host| {
            let flags = if p.idr { wire::F_IDR } else { 0 };
            video_tx.send_frame(&p.data, flags, at.saturating_sub(base), host);
            bytes += p.data.len() as u64;
            frames += 1;
            host_sum += host as u64;
            let secs = since.elapsed().as_secs_f64();
            if secs >= 1.0 {
                b.send(&serde_json::json!({"t": "sender_stats",
                    "host_ms": (host_sum as f64 / frames.max(1) as f64).round() / 10.0,
                    "fps": (frames as f64 / secs * 10.0).round() / 10.0,
                    "mbps": (bytes as f64 * 8.0 / secs / 1e5).round() / 10.0,
                    "encoder": "h264_mf", "res": format!("{w}x{h}")}));
                (since, bytes, frames, host_sum) = (Instant::now(), 0, 0, 0);
            }
        },
    );
    sound_stop.store(true, Ordering::Relaxed);
    if let Some(t) = sound {
        let _ = t.join();
    }
    if !b.is_gone() {
        b.end();
    }
    let counts = counts?;
    eprintln!("[luch-win] web {}: done: {counts:?}", b.label());
    Ok(())
}

// ---- `luch-win web` ---------------------------------------------------------------------------------------------

/// The console's web receiver: each browser let in is shown the screen at once (unless its page asks to wait), one
/// at a time; the newest takes over.
struct Console {
    options: Options,
    session: Mutex<Option<Arc<Signals>>>,
}

impl web::Host for Console {
    fn ask(&self, name: &str, address: &str, code: &str) -> Option<bool> {
        eprintln!("[luch-win] a browser at {address} ({name}) shows the code {code}: answer in the window");
        ask_person(name, address, code)
    }

    fn arrived(&self, b: Arc<Browser>) {
        eprintln!("[luch-win] {} is in", b.label());
        if b.mode == "none" {
            return;
        }
        let signals = Arc::new(Signals::default());
        if let Some(old) = self.session.lock().unwrap().replace(signals.clone()) {
            old.stop.store(true, Ordering::Relaxed);
        }
        let o = self.options.clone();
        std::thread::spawn(move || {
            // The session before lets go of the screen and the encoder first.
            std::thread::sleep(Duration::from_millis(300));
            if let Err(e) = run_session(&b, &o, signals) {
                eprintln!("[luch-win] web {}: {e}", b.label());
            }
        });
    }

    fn gone(&self, b: &Browser) {
        eprintln!("[luch-win] {} went away", b.label());
    }
}

/// `web`: until Ctrl-C.
pub fn command(c: &crate::cli::Web) -> Result<(), String> {
    let host = Arc::new(Console {
        options: c.options.clone(),
        session: Mutex::new(None),
    });
    let server = serve(c.bind, c.port, host)?;
    let url = if c.bind.is_unspecified() {
        address(server.port)
    } else {
        Some(web::url(c.bind, server.port))
    };
    eprintln!(
        "[luch-win] the web receiver: open {} in a browser (its certificate is this PC's own: the browser asks once)",
        url.unwrap_or_else(|| format!("https://<this PC>:{}/", server.port))
    );
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

// ---- the QR code window -----------------------------------------------------------------------------------------

thread_local! {
    static QR: std::cell::RefCell<(Vec<bool>, usize, String)> = const { std::cell::RefCell::new((Vec::new(), 0, String::new())) };
}

extern "system" fn qr_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            // SAFETY: painting our own window between BeginPaint and EndPaint; the brush is deleted after.
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut r = RECT::default();
                let _ = GetClientRect(hwnd, &mut r);
                FillRect(dc, &r, HBRUSH(GetStockObject(WHITE_BRUSH).0));
                let black = CreateSolidBrush(COLORREF(0));
                QR.with(|q| {
                    let (dark, n, text) = &*q.borrow();
                    let text_h = (r.bottom / 8).max(24);
                    let side = (r.right.min(r.bottom - text_h) * 9 / 10).max(1);
                    let module = (side / (*n as i32 + 8)).max(1);
                    let total = module * (*n as i32 + 8);
                    let (x0, y0) = ((r.right - total) / 2, (r.bottom - text_h - total) / 2);
                    for y in 0..*n {
                        for x in 0..*n {
                            if dark[y * n + x] {
                                let l = x0 + module * (x as i32 + 4);
                                let t = y0 + module * (y as i32 + 4);
                                let m = RECT {
                                    left: l,
                                    top: t,
                                    right: l + module,
                                    bottom: t + module,
                                };
                                FillRect(dc, &m, black);
                            }
                        }
                    }
                    SetBkMode(dc, TRANSPARENT);
                    let mut tr = RECT {
                        left: 8,
                        top: r.bottom - text_h,
                        right: r.right - 8,
                        bottom: r.bottom,
                    };
                    let mut wide: Vec<u16> = text.encode_utf16().collect();
                    DrawTextW(
                        dc,
                        &mut wide,
                        &mut tr,
                        DT_CENTER | DT_WORDBREAK | DT_NOPREFIX,
                    );
                });
                let _ = DeleteObject(black.into());
                let _ = EndPaint(hwnd, &ps);
            }
            LRESULT(0)
        }
        WM_SIZE => {
            // SAFETY: our own window.
            let _ =
                unsafe { windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), None, true) };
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

/// A window with the QR code of `url` and the address under it, for a phone or a TV's camera; closed by the person.
pub fn show_qr(url: &str) {
    let Ok(code) = qrcode::QrCode::with_error_correction_level(url, qrcode::EcLevel::M) else {
        return;
    };
    let n = code.width();
    let dark: Vec<bool> = code
        .to_colors()
        .into_iter()
        .map(|c| c == qrcode::Color::Dark)
        .collect();
    let text = url.to_string();
    std::thread::spawn(move || {
        QR.with(|q| *q.borrow_mut() = (dark, n, text.clone()));
        // SAFETY: a window made, run and destroyed on this thread.
        unsafe {
            let Ok(instance) = GetModuleHandleW(None) else {
                return;
            };
            let class = w!("LuchWebQr");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(qr_proc),
                hInstance: instance.into(),
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let k = windows::Win32::UI::HiDpi::GetDpiForSystem() as i32;
            let side = 420 * k / 96;
            let Ok(win) = CreateWindowExW(
                WS_EX_TOPMOST,
                class,
                &HSTRING::from(format!("Luch · {}", words().title)),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                side,
                side + side / 6,
                None,
                None,
                Some(instance.into()),
                None,
            ) else {
                return;
            };
            let _ = SetForegroundWindow(win);
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    });
}

/// Puts `text` on the clipboard.
pub fn copy(text: &str) {
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    // SAFETY: the clipboard opened and closed here; the memory handed to it is its own from then on.
    unsafe {
        if OpenClipboard(None).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        if let Ok(mem) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
            let p = GlobalLock(mem) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                let _ = GlobalUnlock(mem);
                // CF_UNICODETEXT
                let _ = SetClipboardData(13, Some(windows::Win32::Foundation::HANDLE(mem.0)));
            }
        }
        let _ = CloseClipboard();
    }
}
