//! This PC as a receiver (receiver/) with Windows' parts: what the welcome says it can do (the codecs decoded, which
//! of them on the graphics card, the monitor's mode), the questions in small windows (prompt.rs), the picture (view.rs), the sound
//! (play.rs), and the mDNS announcement (announce.rs). `luch-win receive` runs it from a console; the tray's "Receive
//! on This PC" runs the same in its own process.

use std::sync::Arc;

use luch_proto::msg::Welcome;
use serde_json::Value;

use super::announce::{self, Announced};
use crate::lang::Lang;
use crate::receiver::{self, Answer, AudioOut, Config, Event, Host, Prompt, Start, VideoOut};

/// The words the person reads, in the language Windows speaks (lang.rs).
pub struct Words {
    pub allow: &'static str,
    pub deny: &'static str,
    pub wants_show: &'static str,
    pub wants_pair: &'static str,
    pub allowed: &'static str,
    pub paired: &'static str,
    pub refused: &'static str,
    pub showing: &'static str,
    pub playing: &'static str,
    pub ended: &'static str,
    pub control_on: &'static str,
    pub control_off: &'static str,
    pub title_control: &'static str,
    pub title_paused: &'static str,
}

const EN: Words = Words {
    allow: "Allow",
    deny: "Deny",
    wants_show: "wants to show its screen on this PC. The connection is not encrypted.",
    wants_pair: "wants to show its screen on this PC. Type this code on it:",
    allowed: "allowed on this PC",
    paired: "paired: from now on it is let in by itself",
    refused: "refused",
    showing: "shows its screen here",
    playing: "plays its sound here",
    ended: "stopped showing",
    control_on: "takes this PC's keyboard, mouse and gamepads in its window now. Right Ctrl stops (and starts) it",
    control_off: "no longer takes this PC's keyboard and mouse",
    title_control: "controlled from here (Right Ctrl: let go)",
    title_paused: "Right Ctrl: control it from here",
};

const RU: Words = Words {
    allow: "Разрешить",
    deny: "Запретить",
    wants_show: "хочет показать свой экран на этом ПК. Соединение не зашифровано.",
    wants_pair: "хочет показать свой экран на этом ПК. Введите на нём этот код:",
    allowed: "разрешён на этом ПК",
    paired: "сопряжён: дальше его пустят без вопросов",
    refused: "отказано",
    showing: "показывает здесь свой экран",
    playing: "играет здесь свой звук",
    ended: "перестал показывать",
    control_on: "теперь управляется клавиатурой, мышью и геймпадами этого ПК в своём окне. Правый Ctrl выключает (и включает) это",
    control_off: "больше не управляется с этого ПК",
    title_control: "управляется отсюда (правый Ctrl: отпустить)",
    title_paused: "правый Ctrl: управлять отсюда",
};

const UK: Words = Words {
    allow: "Дозволити",
    deny: "Не дозволяти",
    wants_show: "хоче показати свій екран на цьому комп’ютері. З’єднання не зашифроване.",
    wants_pair: "хоче показати свій екран на цьому комп’ютері. Введіть на тому пристрої цей код:",
    allowed: "дозволено на цьому комп’ютері",
    paired: "сполучено: надалі під’єднуватиметься без запитань",
    refused: "відмовлено",
    showing: "показує тут свій екран",
    playing: "відтворює тут свій звук",
    ended: "припинив показ",
    control_on: "тепер керується клавіатурою, мишею та геймпадами цього комп’ютера у своєму вікні. Правий Ctrl вимикає (і вмикає) це",
    control_off: "більше не керується з цього комп’ютера",
    title_control: "керується звідси (правий Ctrl: відпустити)",
    title_paused: "правий Ctrl: керувати звідси",
};

pub fn words() -> &'static Words {
    match super::sys::ui_lang() {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
}

/// Windows' language as receiver::no_picture::words takes it: en, ru, uk or it.
pub fn lang() -> &'static str {
    // SAFETY: no arguments.
    let id = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
    // Italian has words only there.
    if id & 0x3FF == 0x10 {
        "it"
    } else {
        Lang::of_windows(id).code()
    }
}

/// The receiver's id, made once and kept, apart from the sender's: a sender pins receivers by id.
pub fn receiver_id() -> String {
    let file = std::env::var_os("APPDATA")
        .map(|d| std::path::PathBuf::from(d).join("Luch").join("receiver-id"));
    if let Some(id) = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()) {
        if uuid::Uuid::parse_str(id.trim()).is_ok() {
            return id.trim().to_string();
        }
    }
    let id = uuid::Uuid::new_v4().to_string();
    if let Some(f) = file {
        let _ = f.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(f, &id);
    }
    id
}

/// The primary monitor's mode: width, height, refresh.
fn display_mode() -> (u32, u32, u32) {
    use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};
    let mut dm = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: a local DEVMODEW with its size set.
    let ok = unsafe { EnumDisplaySettingsW(None, ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool();
    if ok && dm.dmPelsWidth > 0 {
        (
            dm.dmPelsWidth,
            dm.dmPelsHeight,
            dm.dmDisplayFrequency.max(1),
        )
    } else {
        (1920, 1080, 60)
    }
}

/// What the welcome says (PROTOCOL.md 5): the codecs decoded (decode.rs), under `hw.video` only those the graphics
/// card decodes, read from the card; no bench (as on a TV that has not measured yet); the monitor as the display; the
/// sound as Opus and raw PCM, PCM first when its person prefers it (receiver/caps.rs).
pub fn caps(prefer_pcm: bool) -> Welcome {
    let (hw, sw) = super::decode::available();
    crate::receiver::caps::of(&hw, &sw, display_mode(), prefer_pcm)
}

/// Tells the person what happened: who, and what.
pub type Say = Box<dyn Fn(&str, &str) + Send + Sync>;

/// Windows' half of the receiver. `say` tells the person what happened (a console line, or the tray's notification).
pub struct WinHost {
    caps: Welcome,
    say: Say,
    /// Wi-Fi in media streaming mode from a session's start to its end, as for the PC that sends.
    wlan: std::sync::Mutex<Option<super::sys::WlanStreaming>>,
}

impl WinHost {
    pub fn new(say: Say, prefer_pcm: bool) -> Self {
        WinHost {
            caps: caps(prefer_pcm),
            say,
            wlan: std::sync::Mutex::new(None),
        }
    }
}

impl Host for WinHost {
    fn caps(&self) -> Welcome {
        self.caps.clone()
    }

    fn ask_allow(&self, who: &str) -> Box<dyn Prompt> {
        let w = words();
        Box::new(super::prompt::ask(
            "Luch",
            &format!("{who} {}", w.wants_show),
            None,
            vec![
                (w.allow.into(), Answer::Allow),
                (w.deny.into(), Answer::Deny),
            ],
        ))
    }

    fn show_code(&self, who: &str, code: &str) -> Box<dyn Prompt> {
        let w = words();
        let spaced = format!(
            "{} {}",
            &code[..code.len().min(3)],
            &code[code.len().min(3)..]
        );
        Box::new(super::prompt::ask(
            "Luch",
            &format!("{who} {}", w.wants_pair),
            Some(&spaced),
            vec![(w.deny.into(), Answer::Deny)],
        ))
    }

    fn video(&self, s: &Start) -> Result<Box<dyn VideoOut>, String> {
        // SAFETY: once on this (the session's video) thread, before any COM call.
        let _ = unsafe {
            windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            )
        };
        Ok(Box::new(super::view::View::open(s)?))
    }

    fn audio(&self, s: &Start) -> Result<Box<dyn AudioOut>, String> {
        Ok(Box::new(super::play::Player::open(s)?))
    }

    fn now_playing(&self, v: &Value) {
        super::view::now_playing(v);
    }

    fn no_picture(&self, said: Option<(receiver::no_picture::Why, &str)>) {
        super::view::notice(said.map(|(why, who)| receiver::no_picture::words(why, who, lang())));
    }

    fn event(&self, e: Event) {
        match &e {
            Event::Showing { .. } => {
                let mut wlan = self.wlan.lock().unwrap();
                if wlan.is_none() {
                    *wlan = super::sys::WlanStreaming::start();
                }
            }
            Event::Ended(_) => *self.wlan.lock().unwrap() = None,
            _ => {}
        }
        let w = words();
        let (who, what) = match &e {
            Event::Allowed(n) => (n, w.allowed),
            Event::Paired(n) => (n, w.paired),
            Event::Refused(n) => (n, w.refused),
            Event::Showing { from, audio_only } => {
                (from, if *audio_only { w.playing } else { w.showing })
            }
            Event::Ended(n) => (n, w.ended),
            Event::Control { from, on } => (from, if *on { w.control_on } else { w.control_off }),
        };
        (self.say)(who, what);
    }
}

/// The receiver and its announcement while it runs.
pub struct Running {
    pub receiver: receiver::Receiver,
    _announced: Option<Announced>,
}

impl Running {
    pub fn stop(self) {
        drop(self._announced);
        self.receiver.stop();
    }
}

pub use crate::cli::Receive as Options;

/// Starts the receiver with Windows' host and announces it.
pub fn start(o: &Options, say: Say) -> Result<Running, String> {
    let dir = crate::pair::config_dir().map_err(|e| e.to_string())?;
    let name = o.name.clone().unwrap_or_else(super::host_name);
    let host = Arc::new(WinHost::new(say, o.prefer_pcm));
    let decoders: Vec<String> = (host.caps.decoders.iter().flatten())
        .map(|d| d.trim_start_matches("video/").to_string())
        .collect();
    if decoders.is_empty() {
        return Err("no video decoder on this PC".into());
    }
    let id = receiver_id();
    let cfg = Config {
        id: id.clone(),
        name: name.clone(),
        model: "Windows PC".into(),
        port: o.port.unwrap_or(luch_proto::CONTROL_PORT),
        tls_port: o.tls_port.unwrap_or(receiver::TLS_PORT),
        media_port: o.media_port,
        dir,
    };
    let r = receiver::Receiver::start(cfg, host).map_err(|e| format!("listen: {e}"))?;
    let announced = if o.announce {
        let txt = [
            ("v", "0".to_string()),
            ("id", id),
            ("name", name.clone()),
            ("model", "Windows PC".to_string()),
            ("dec", decoders.join(",")),
            ("tls", r.tls_port().to_string()),
        ];
        match announce::announce(&name, r.port(), &txt, r.listens()) {
            Ok(a) => Some(a),
            Err(e) => {
                eprintln!("[luch-win] not announced in mDNS: {e}");
                None
            }
        }
    } else {
        None
    };
    Ok(Running {
        receiver: r,
        _announced: announced,
    })
}

/// `receive`: until the process is ended (Ctrl-C).
pub fn run(o: &Options) -> Result<(), String> {
    super::sys::dpi_aware();
    let r = start(
        o,
        Box::new(|who, what| eprintln!("[luch-win] {who}: {what}")),
    )?;
    eprintln!(
        "[luch-win] receiving as {} on ports {} and {} (TLS); Ctrl-C ends it",
        o.name.clone().unwrap_or_else(super::host_name),
        r.receiver.port(),
        r.receiver.tls_port()
    );
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
