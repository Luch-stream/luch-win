//! Luch in the notification area, as the Mac app's menu bar item and the GNOME extension: the TVs on the LAN (found
//! with mDNS, and the ones added for Explorer's menu), a click shows this PC's screen on one, the same click or Stop
//! ends it; the heat badge, starting with Windows and Explorer's "Show on TV" as items. What happens is said in a
//! notification (Allow on the TV, a refusal, the end).
//!
//! One UI thread owns the window and the menu; the search and each mirroring session run on threads of their own and
//! post to the window when something is to be said.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    GetLastError, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, POINT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateDIBSection, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD,
    NIM_DELETE, NIM_MODIFY, NIN_BALLOONUSERCLICK, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::sys::ui_lang;
use crate::cli::Options;
use crate::lang::Lang;
use crate::mdns::Found;
use crate::pipeline::Signals;
use crate::quality::{Preset, BITRATES, PRESETS};
use crate::shell::{self, Key};

const WM_TRAY: u32 = WM_APP + 1;
const WM_NOTE: u32 = WM_APP + 2;

const ID_STOP: usize = 1;
const ID_SEARCH: usize = 2;
const ID_WATCH: usize = 3;
const ID_AUTOSTART: usize = 4;
const ID_EXPLORER: usize = 5;
const ID_QUIT: usize = 6;
const ID_SOUND: usize = 7;
const ID_ADD: usize = 8;
const ID_AT_START: usize = 10;
const ID_INPUT: usize = 11;
const ID_REPORTS_CHECK: usize = 12;
const ID_REPORTS_FOLDER: usize = 13;
/// The paired TVs' own logs (PROTOCOL.md 6a), saved as text files and opened.
const ID_REPORTS_LOG: usize = 19;
/// While several TVs play: their sound's delay measured with the microphone.
const ID_CALIBRATE: usize = 20;
/// Crash reports of this program sent by themselves (crash.rs); only in a build with a report address.
const ID_AUTO_REPORTS: usize = 21;
/// The update: install it (or open its page), check now, check by itself.
const ID_UPDATE: usize = 22;
const ID_UPDATE_CHECK: usize = 23;
const ID_UPDATE_AUTO: usize = 24;
/// Receive on This PC asks senders for the sound uncompressed (PCM before Opus in its welcome).
const ID_RECEIVE_PCM: usize = 25;
/// Report a Problem… (report_form.rs).
const ID_REPORT_PROBLEM: usize = 26;
/// Looking for Miracast TVs over Wi-Fi Direct while the menu is open (win/p2p.rs).
const ID_MIRACAST_SEARCH: usize = 27;
/// A kept problem report, ID_REPORT + its place in the newest-first list.
const ID_REPORT: usize = 500;
const REPORTS_SHOWN: usize = 8;
const ID_RECEIVE: usize = 14;
const ID_GROUP: usize = 15;
/// The web receiver: on or off, its address copied, its QR code; a browser in (ID_WEB_BROWSER + its place) and an
/// allowed one forgotten (ID_WEB_FORGET + its place).
const ID_WEB: usize = 16;
const ID_WEB_COPY: usize = 17;
const ID_WEB_QR: usize = 18;
const ID_WEB_BROWSER: usize = 700;
const ID_WEB_FORGET: usize = 720;
const WEB_SHOWN: usize = 20;
/// The monitor to show, ID_OUTPUT + its index; the codec, ID_CODEC + 0 (auto), 1 (H.264), 2 (HEVC), 3 (AV1).
const ID_OUTPUT: usize = 100;
const ID_CODEC: usize = 200;
/// The quality preset, ID_QUALITY + its index in PRESETS; the bitrate, ID_BITRATE + its index in BITRATES.
const ID_QUALITY: usize = 300;
const ID_BITRATE: usize = 400;
/// The sound's format, ID_SOUND_FORMAT + its index in sound_format::Choice::ALL.
const ID_SOUND_FORMAT: usize = 450;
const CODECS: [&str; 4] = ["", "avc", "hevc", "av1"];
const ID_TV: usize = 1000;
/// Items per TV in its submenu, numbered from ID_TV + index * PER_TV.
const PER_TV: usize = 16;
const TV_SHOW: usize = 0;
const TV_SOUND_ONLY: usize = 1;
const TV_LOUDER: usize = 2;
const TV_QUIETER: usize = 3;
const TV_MUTE: usize = 4;
const TV_OFF: usize = 5;
const TV_FORGET: usize = 6;
const TV_FILE: usize = 7;
const TV_LATENCY: usize = 8;
const TV_PRESENT: usize = 9;
/// A way in "Other ways…": shown to be read; the one in use is checked.
const TV_WAY: usize = 10;
/// A TV known but off now: ID_OFF + index * PER_OFF, Turn On and Forget.
/// TVs without Luch (tvs/): a row each, its items from here.
const ID_OTHER: usize = 12_000;
const PER_OTHER: usize = 20;
const OTHER_SHOW: usize = 0;
const OTHER_SOUND: usize = 1;
const OTHER_FORGET: usize = 2;
const OTHER_NATIVE: usize = 3;
/// A file played there by the TV itself (tvs/media.rs), and while it plays: pause, stop, its volume.
const OTHER_FILE: usize = 4;
const OTHER_TOGGLE: usize = 5;
const OTHER_STOP_PLAYING: usize = 6;
const OTHER_LOUDER: usize = 7;
const OTHER_QUIETER: usize = 8;
const OTHER_MUTE: usize = 9;
/// "Other ways…" of a row, by the way's place in it (as TV_WAY on a Luch row).
const OTHER_WAY: usize = 12;
const ID_OFF: usize = 6000;
const PER_OFF: usize = 4;
const OFF_WAKE: usize = 0;
const OFF_FORGET: usize = 1;
const ID_FORGET: usize = 9000;
/// A paired TV's setting for its requests for the screen (PROTOCOL.md 4n): paired TV i's choice k is
/// ID_ASK + i * PER_ASK + k.
/// After the show buttons (ID_SHOW + SHOW_TVS * PER_SHOW) and under 65536, as a menu id is 16 bits.
const ID_ASK: usize = 64_800;
const PER_ASK: usize = 4;
const ASK_SHOWN: usize = 150;
/// One Window in a TV's submenu: TV i's window j is ID_WINDOW + i * PER_TV_WINDOWS + j.
const ID_WINDOW: usize = 20_000;
const PER_TV_WINDOWS: usize = 200;
/// The controls of what Luch TV i shows (PROTOCOL.md 4o): ID_SHOW + i * PER_SHOW + the button's place, after the
/// windows' ids (which end before 60 000).
const ID_SHOW: usize = 60_000;
const PER_SHOW: usize = 8;
/// So many Luch TVs get the controls: their ids stay within 16 bits.
const SHOW_TVS: usize = 600;
/// "Move to ▸" (PROTOCOL.md 4p): ID_MOVE + the item's place in the menu's list of moves (`moves()`), after the
/// requests' settings, to the last 16-bit id.
const ID_MOVE: usize = ID_ASK + ASK_SHOWN * PER_ASK;
const MOVE_MAX: usize = 65_536 - ID_MOVE;
const _: () = assert!(ID_SHOW + SHOW_TVS * PER_SHOW <= ID_ASK && MOVE_MAX >= 100);

/// A TV is listed this long after its last answer: a few searches may go unanswered on Wi-Fi.
const KEEP: Duration = Duration::from_secs(70);
const SEARCH_EVERY: Duration = Duration::from_secs(15);
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// The words, in the language Windows speaks (lang.rs).
struct Words {
    showing_on: &'static str,
    none_yet: &'static str,
    stop: &'static str,
    search: &'static str,
    watch: &'static str,
    /// The setting for the Wi-Fi Direct search, and the mark of a TV it heard without its Miracast details.
    miracast_search: &'static str,
    maybe_screen: &'static str,
    no_wifi_direct: &'static str,
    autostart: &'static str,
    explorer: &'static str,
    quit: &'static str,
    allow: &'static str,
    ended: &'static str,
    failed: &'static str,
    explorer_done: &'static str,
    started: &'static str,
    paired: &'static str,
    sound: &'static str,
    show_screen: &'static str,
    sound_only: &'static str,
    /// The section of the rows without a screen, and their item for this PC's sound with how far behind it plays
    /// ("{}": seconds).
    speakers: &'static str,
    play_sound_late: &'static str,
    louder: &'static str,
    quieter: &'static str,
    mute: &'static str,
    turn_off: &'static str,
    show_file: &'static str,
    add_tv: &'static str,
    add_title: &'static str,
    add_text: &'static str,
    added: &'static str,
    screen: &'static str,
    codec: &'static str,
    codec_auto: &'static str,
    quality: &'static str,
    /// Auto, Low, Balanced, High, Max (as PRESETS).
    presets: [&'static str; 5],
    bitrate: &'static str,
    sound_format: &'static str,
    /// Automatic, Opus, PCM (as sound_format::Choice::ALL).
    sound_formats: [&'static str; 3],
    receive_pcm: &'static str,
    turned_off: &'static str,
    volume: &'static str,
    muted: &'static str,
    forget: &'static str,
    forgotten: &'static str,
    receive: &'static str,
    receive_failed: &'static str,
    off: &'static str,
    turn_on: &'static str,
    turning_on: &'static str,
    by: &'static str,
    wol: &'static str,
    ble: &'static str,
    no_way: &'static str,
    no_way_xgimi: &'static str,
    forget_tv: &'static str,
    at_start: &'static str,
    allow_input: &'static str,
    reports: &'static str,
    reports_check: &'static str,
    reports_folder: &'static str,
    reports_none: &'static str,
    reports_new: &'static str,
    reports_log: &'static str,
    auto_reports: &'static str,
    /// The update (win/update.rs); `{v}` is the new version.
    update_to: &'static str,
    update_page: &'static str,
    update_after: &'static str,
    updating: &'static str,
    update_check: &'static str,
    update_auto: &'static str,
    update_ready: &'static str,
    update_ready_text: &'static str,
    update_out_text: &'static str,
    update_none: &'static str,
    update_waits: &'static str,
    update_now_text: &'static str,
    update_failed: &'static str,
    updated: &'static str,
    calibrate: &'static str,
    one_window: &'static str,
    no_windows: &'static str,
    several: &'static str,
    latency: &'static str,
    present: &'static str,
    present_filter: &'static str,
    group: super::group_dialog::Texts,
    tick_two: &'static str,
}

const EN: Words = Words {
    showing_on: "Showing on",
    none_yet: "No TVs found yet",
    stop: "Stop Showing",
    search: "Search Again",
    watch: "Watch the TV's Heat",
    miracast_search: "Look for Miracast TVs While This Menu Is Open",
    maybe_screen: "maybe a screen",
    no_wifi_direct: "This PC does not search over Wi-Fi Direct",
    autostart: "Start with Windows",
    explorer: "Add \"Show on TV\" to Explorer's Menu",
    quit: "Quit Luch",
    allow: "Allow this PC on the TV",
    ended: "Showing ended",
    failed: "Could not show the screen",
    explorer_done: "\"Show on TV\" is in Explorer's menu and in Send To for",
    started: "Luch is in the notification area: click it to pick a TV",
    paired: "Paired: from now on it lets this PC in by itself",
    sound: "Send This PC's Sound",
    show_screen: "Show the Screen",
    sound_only: "Sound Only (as a Speaker)",
    speakers: "Speakers",
    play_sound_late: "Play This PC's Sound (about {} s behind)",
    louder: "Louder",
    quieter: "Quieter",
    mute: "Mute",
    turn_off: "Turn Off the TV",
    show_file: "Show File…",
    add_tv: "Add TV by Address or Link…",
    add_title: "Add a TV",
    add_text: "The TV's address, or the link of its QR code:",
    added: "Added: it is in the menu now",
    screen: "Screen",
    codec: "Codec",
    codec_auto: "Automatic",
    quality: "Quality",
    presets: [
        "Auto · the TV's Screen",
        "Low · 720p",
        "Balanced · 1080p",
        "High · 2K",
        "Max · 4K",
    ],
    bitrate: "Bitrate",
    sound_format: "Sound Format",
    sound_formats: ["Automatic", "Opus", "PCM (Uncompressed)"],
    receive_pcm: "Receive Sound Uncompressed (PCM)",
    turned_off: "Turned off",
    volume: "Volume",
    muted: ", muted",
    forget: "Forget Pairing",
    forgotten: "Forgotten: the next time it shows a code again",
    receive: "Receive on This PC",
    receive_failed: "Could not receive on this PC",
    off: "off",
    turn_on: "Turn On",
    turning_on: "Turning on",
    by: "By",
    wol: "Wake-on-LAN",
    ble: "the remote's Bluetooth signal, sent by another Luch device",
    no_way: "No way to wake it known yet: show something on it once while it is on",
    no_way_xgimi: "Leaves the network in standby: only its remote's Bluetooth signal wakes it",
    forget_tv: "Forget This TV",
    at_start: "Mirror When Luch Starts",
    allow_input: "Allow TV to Control This PC",
    reports: "Problem Reports from the TVs",
    reports_check: "Ask the TVs Now",
    reports_folder: "Open the Folder",
    reports_none: "None kept",
    reports_new: "New problem reports",
    reports_log: "Save the TVs' Logs (Addresses and Names Hidden)",
    auto_reports: "Send Crash Reports Automatically",
    update_to: "Update to {v}",
    update_page: "Download Luch {v}…",
    update_after: "Update to {v} When the Showing Ends",
    updating: "Updating to {v}…",
    update_check: "Check for Updates",
    update_auto: "Check for Updates Automatically",
    update_ready: "Luch {v} is ready",
    update_ready_text:
        "Click here to update. Windows asks once whether Luch may make changes: click Yes.",
    update_out_text: "Click here to open its page and download it.",
    update_none: "This Luch ({v}) is the latest",
    update_waits: "Luch updates when the showing ends",
    update_now_text: "The showing has ended: click here to update. Windows asks whether Luch may make changes: click Yes.",
    update_failed: "Could not update Luch",
    updated: "Luch is updated to {v}",
    calibrate: "Calibrate the Sound with the Microphone",
    one_window: "One Window",
    no_windows: "No windows to show",
    several: "Play on Several TVs…",
    latency: "Latency Lab",
    present: "Present…",
    present_filter: "PDF or photos",
    group: super::group_dialog::Texts {
        title: "Play on Several TVs",
        presets: [
            (
                "This Screen on All TVs",
                "Picture and sound everywhere, all in step",
            ),
            (
                "Music in Every Room",
                "Only this PC's sound, the TVs as speakers",
            ),
            (
                "Screen Here, Sound There",
                "The picture on one TV at once, its sound on the others, matched to it",
            ),
        ],
        tvs: "TVs:",
        picture_on: "The picture on:",
        here: "This PC's speakers too, in step with the TVs",
        here_detail: "Its sound waits with theirs; this screen itself stays ahead",
        play: "Play",
        cancel: "Cancel",
    },
    tick_two: "Tick two TVs or more (or one, with this PC's speakers)",
};

const RU: Words = Words {
    showing_on: "Показывает на",
    none_yet: "ТВ пока не найдены",
    stop: "Остановить показ",
    search: "Искать ещё раз",
    watch: "Следить за нагревом ТВ",
    miracast_search: "Искать Miracast-ТВ, пока открыто это меню",
    maybe_screen: "возможно, экран",
    no_wifi_direct: "Этот ПК не ищет по Wi-Fi Direct",
    autostart: "Запускать вместе с Windows",
    explorer: "Добавить «Показать на ТВ» в меню Проводника",
    quit: "Выйти из Луча",
    allow: "Разрешите этот ПК на ТВ",
    ended: "Показ закончен",
    failed: "Не получилось показать экран",
    explorer_done: "«Показать на ТВ» теперь в меню Проводника и в «Отправить» для",
    started: "Луч в области уведомлений: нажмите на значок, чтобы выбрать ТВ",
    paired: "Сопряжено: дальше ТВ будет пускать этот ПК сам",
    sound: "Передавать звук ПК",
    show_screen: "Показать экран",
    sound_only: "Только звук (как колонка)",
    speakers: "Колонки",
    play_sound_late: "Играть звук этого ПК (отставание около {} с)",
    louder: "Громче",
    quieter: "Тише",
    mute: "Без звука",
    turn_off: "Выключить ТВ",
    show_file: "Показать файл…",
    add_tv: "Добавить ТВ по адресу или ссылке…",
    add_title: "Добавить ТВ",
    add_text: "Адрес ТВ или ссылка из его QR-кода:",
    added: "Добавлен: теперь он в меню",
    screen: "Экран",
    codec: "Кодек",
    codec_auto: "Автоматически",
    quality: "Качество",
    presets: [
        "Авто · экран ТВ",
        "Низкое · 720p",
        "Среднее · 1080p",
        "Высокое · 2K",
        "Максимум · 4K",
    ],
    bitrate: "Битрейт",
    sound_format: "Формат звука",
    sound_formats: ["Автоматически", "Opus", "PCM (без сжатия)"],
    receive_pcm: "Принимать звук без сжатия (PCM)",
    turned_off: "Выключен",
    volume: "Громкость",
    muted: ", без звука",
    forget: "Забыть сопряжение",
    forgotten: "Забыто: в следующий раз ТВ снова покажет код",
    receive: "Принимать на этом ПК",
    receive_failed: "Не удалось принимать на этом ПК",
    off: "выключен",
    turn_on: "Включить",
    turning_on: "Включаю",
    by: "Через",
    wol: "Wake-on-LAN",
    ble: "сигнал пульта по Bluetooth, через другое устройство с Лучом",
    no_way: "Пока не известно, как его включить: покажите на нём что-нибудь, пока он включён",
    no_way_xgimi: "В режиме ожидания уходит из сети: будит только сигнал его пульта по Bluetooth",
    forget_tv: "Забыть этот ТВ",
    at_start: "Показывать экран при запуске Луча",
    allow_input: "Разрешить ТВ управлять этим ПК",
    reports: "Отчёты о проблемах с ТВ",
    reports_check: "Спросить ТВ сейчас",
    reports_folder: "Открыть папку",
    reports_none: "Нет сохранённых",
    reports_new: "Новые отчёты о проблемах",
    reports_log: "Сохранить журналы ТВ (без адресов и имён)",
    auto_reports: "Отправлять отчёты о сбоях автоматически",
    update_to: "Обновить до {v}",
    update_page: "Скачать Луч {v}…",
    update_after: "Обновить до {v}, когда показ закончится",
    updating: "Обновление до {v}…",
    update_check: "Проверить обновления",
    update_auto: "Проверять обновления автоматически",
    update_ready: "Луч {v} готов к установке",
    update_ready_text: "Нажмите здесь, чтобы обновить. Windows один раз спросит, разрешить ли Лучу вносить изменения: нажмите «Да».",
    update_out_text: "Нажмите здесь, чтобы открыть его страницу и скачать.",
    update_none: "У вас последняя версия Луча ({v})",
    update_waits: "Луч обновится, когда показ закончится",
    update_now_text: "Показ закончился: нажмите здесь, чтобы обновить. Windows спросит, разрешить ли Лучу вносить изменения: нажмите «Да».",
    update_failed: "Не удалось обновить Луч",
    updated: "Луч обновлён до {v}",
    calibrate: "Выровнять звук по микрофону",
    one_window: "Одно окно",
    no_windows: "Нет окон для показа",
    several: "Показать на нескольких ТВ…",
    latency: "Лаборатория задержки",
    present: "Презентация…",
    present_filter: "PDF или фото",
    group: super::group_dialog::Texts {
        title: "Показать на нескольких ТВ",
        presets: [
            (
                "Этот экран на всех ТВ",
                "Картинка и звук везде, одновременно",
            ),
            (
                "Музыка во всех комнатах",
                "Только звук этого ПК, ТВ как колонки",
            ),
            (
                "Экран здесь, звук там",
                "Картинка на одном ТВ сразу, её звук на остальных, вровень с ней",
            ),
        ],
        tvs: "ТВ:",
        picture_on: "Картинка на:",
        here: "И колонки этого ПК, вровень с ТВ",
        here_detail: "Его звук ждёт вместе с ними; сам этот экран остаётся впереди",
        play: "Показать",
        cancel: "Отмена",
    },
    tick_two: "Отметьте два ТВ или больше (или один, с колонками этого ПК)",
};

const UK: Words = Words {
    showing_on: "Показ на",
    none_yet: "Телевізорів поки не знайдено",
    stop: "Зупинити показ",
    search: "Шукати ще раз",
    watch: "Стежити за нагрівом ТБ",
    miracast_search: "Шукати Miracast-ТБ, поки відкрите це меню",
    maybe_screen: "можливо, екран",
    no_wifi_direct: "Цей комп’ютер не шукає через Wi-Fi Direct",
    autostart: "Запускати разом із Windows",
    explorer: "Додати «Show on TV» у меню Провідника",
    quit: "Вимкнути Luch",
    allow: "Дозвольте на ТБ підключення цього комп’ютера",
    ended: "Показ закінчено",
    failed: "Не вдалося показати екран",
    explorer_done: "«Show on TV» тепер є в меню Провідника та в «Надіслати» для",
    started: "Luch в області сповіщень: клацніть його значок, щоб вибрати ТБ",
    paired: "Сполучено: надалі ТБ сам пускатиме цей комп’ютер",
    sound: "Передавати звук комп’ютера",
    show_screen: "Показати екран",
    sound_only: "Тільки звук (як колонка)",
    speakers: "Колонки",
    play_sound_late: "Відтворювати звук цього комп’ютера (відстає приблизно на {} с)",
    louder: "Гучніше",
    quieter: "Тихіше",
    mute: "Вимкнути звук",
    turn_off: "Вимкнути ТБ",
    show_file: "Показати файл…",
    add_tv: "Додати ТБ за адресою чи посиланням…",
    add_title: "Додати ТБ",
    add_text: "Адреса телевізора або посилання з його QR-коду:",
    added: "Додано: тепер він є в меню",
    screen: "Екран",
    codec: "Кодек",
    codec_auto: "Автоматично",
    quality: "Якість",
    presets: [
        "Авто · екран ТБ",
        "Низька · 720p",
        "Середня · 1080p",
        "Висока · 2K",
        "Максимум · 4K",
    ],
    bitrate: "Бітрейт",
    sound_format: "Формат звуку",
    sound_formats: ["Автоматично", "Opus", "PCM (без стиснення)"],
    receive_pcm: "Приймати звук без стиснення (PCM)",
    turned_off: "Вимкнено",
    volume: "Гучність",
    muted: ", без звуку",
    forget: "Забути сполучення",
    forgotten: "Забуто: наступного разу ТБ знову покаже код",
    receive: "Приймати на цьому комп’ютері",
    receive_failed: "Не вдалося ввімкнути приймання на цьому комп’ютері",
    off: "вимкнено",
    turn_on: "Увімкнути",
    turning_on: "Вмикаю",
    by: "Через",
    wol: "Wake-on-LAN",
    ble: "Bluetooth-сигнал пульта з іншого пристрою з Luch",
    no_way: "Поки невідомо, як його ввімкнути: покажіть на ньому щось, поки він увімкнений",
    no_way_xgimi: "У режимі очікування зникає з мережі: вмикається лише Bluetooth-сигналом свого пульта",
    forget_tv: "Забути цей ТБ",
    at_start: "Показувати екран після запуску Luch",
    allow_input: "Дозволити ТБ керувати цим комп’ютером",
    reports: "Звіти про проблеми від ТБ",
    reports_check: "Запитати ТБ зараз",
    reports_folder: "Відкрити теку",
    reports_none: "Немає збережених",
    reports_new: "Нові звіти про проблеми",
    reports_log: "Зберегти журнали ТБ (адреси й назви приховано)",
    auto_reports: "Автоматично надсилати звіти про збої",
    update_to: "Оновити до {v}",
    update_page: "Завантажити Luch {v}…",
    update_after: "Оновити до {v}, коли показ закінчиться",
    updating: "Оновлюю до {v}…",
    update_check: "Перевірити оновлення",
    update_auto: "Перевіряти оновлення автоматично",
    update_ready: "Luch {v} готовий",
    update_ready_text: "Клацніть тут, щоб оновити. Windows один раз запитає, чи дозволити Luch вносити зміни: натисніть «Так».",
    update_out_text: "Клацніть тут, щоб відкрити його сторінку й завантажити.",
    update_none: "Це найновіша версія Luch ({v})",
    update_waits: "Luch оновиться, коли показ закінчиться",
    update_now_text: "Показ закінчився: клацніть тут, щоб оновити. Windows запитає, чи дозволити Luch вносити зміни: натисніть «Так».",
    update_failed: "Не вдалося оновити Luch",
    updated: "Luch оновлено до {v}",
    calibrate: "Вирівняти звук за допомогою мікрофона",
    one_window: "Одне вікно",
    no_windows: "Немає вікон для показу",
    several: "Показати на кількох ТБ…",
    latency: "Лабораторія затримки",
    present: "Показати презентацію…",
    present_filter: "PDF або фото",
    group: super::group_dialog::Texts {
        title: "Показати на кількох ТБ",
        presets: [
            (
                "Цей екран на всіх ТБ",
                "Картинка й звук усюди, все в такт",
            ),
            (
                "Музика в усіх кімнатах",
                "Тільки звук цього комп’ютера, ТБ — як колонки",
            ),
            (
                "Екран тут, звук там",
                "Картинка на одному ТБ одразу, звук на інших — підлаштований під неї",
            ),
        ],
        tvs: "ТБ:",
        picture_on: "Картинка на:",
        here: "Також колонки цього комп’ютера, у такт із ТБ",
        here_detail: "Його звук чекає разом з їхнім; сам цей екран лишається попереду",
        play: "Показати",
        cancel: "Скасувати",
    },
    tick_two: "Позначте два ТБ або більше (чи один і колонки цього комп’ютера)",
};

fn words() -> &'static Words {
    match ui_lang() {
        Lang::En => &EN,
        Lang::Ru => &RU,
        Lang::Uk => &UK,
    }
}

struct Session {
    name: String,
    to: SocketAddr,
    /// The TV as a speaker only, no picture.
    sound_only: bool,
    /// One window alone instead of the monitor.
    window: Option<isize>,
    /// A browser's (the web receiver), by its id, instead of a TV.
    web: Option<String>,
    /// Several TVs at once (it can be calibrated with the microphone).
    group: bool,
    /// A TV without Luch (tvs/), by its device id.
    tv: Option<String>,
    /// Started because the TV asked for this screen (PROTOCOL.md 4n): its name, said in the menu while it shows.
    asked: Option<String>,
    signals: Arc<Signals>,
}

struct Shared {
    found: Vec<(Found, Instant)>,
    /// TVs without Luch heard lately: Chromecasts, AirPlay devices, Miracast sinks on the LAN (tvs/mdns.rs).
    others: Vec<(crate::tvs::Device, Instant)>,
    session: Option<Session>,
    /// A screen or a sound being moved (PROTOCOL.md 4p): its new session's signals and the old one's, until the new
    /// TV takes it or not. One at a time; a Stop or another start calls it off.
    moving: Option<(Arc<Signals>, Arc<Signals>)>,
    notes: Vec<(String, String, bool)>,
    watch_device: bool,
    /// Miracast TVs looked for over Wi-Fi Direct while the menu is open (win/p2p.rs): on unless turned off.
    miracast_search: bool,
    /// This PC's sound on the TV too: on unless the person turned it off.
    no_sound: bool,
    /// This PC as a receiver too (receive.rs), while the tray runs.
    receive: bool,
    /// The receiver asks for PCM before Opus.
    receive_pcm: bool,
    /// The sound's format for the next session (sound_format.rs).
    sound_format: crate::sound_format::Choice,
    /// The web receiver (web.rs) while the tray runs.
    web: bool,
    /// Which monitor (`--output`) and codec ("", "avc", "hevc", "av1") the next session takes.
    output: u32,
    codec: String,
    /// The quality preset and the bitrate (kbit/s, 0 automatic) the next session takes.
    quality: Preset,
    kbps: u32,
    /// Mirror to the last TV shown on (or the only one found) when Luch starts.
    at_start: bool,
    /// The TV's touch screen, keyboard and mouse may control this PC (PROTOCOL.md 4i).
    allow_input: bool,
    /// The TV the screen was last shown on: (id, name, address).
    last: Option<(String, String, SocketAddr)>,
    /// Play on Several TVs has this PC's speakers play in step too (speakers.rs).
    group_here: bool,
    /// Asking GitHub for a newer Luch once a day (on unless the person turned it off).
    auto_update: bool,
    /// When it last asked (Unix seconds), the newest version it told of in a notification, and the version that
    /// ran last (a different one: the update is said once).
    update_checked: u64,
    update_told: String,
    ran: String,
    /// A newer release, its installer once downloaded and checked, and whether the person asked for it while a
    /// showing ran (it is installed when the showing ends).
    update: Option<crate::update::Release>,
    update_file: Option<std::path::PathBuf>,
    update_pending: bool,
    updating: bool,
}

impl Default for Shared {
    fn default() -> Self {
        Shared {
            found: Vec::new(),
            others: Vec::new(),
            session: None,
            moving: None,
            notes: Vec::new(),
            watch_device: false,
            no_sound: false,
            output: 0,
            codec: String::new(),
            // 1080p, as before there was a choice.
            quality: Preset::Balanced,
            kbps: 0,
            at_start: false,
            allow_input: false,
            last: None,
            receive: false,
            receive_pcm: false,
            sound_format: Default::default(),
            web: false,
            group_here: false,
            auto_update: true,
            miracast_search: true,
            update_checked: 0,
            update_told: String::new(),
            ran: String::new(),
            update: None,
            update_file: None,
            update_pending: false,
            updating: false,
        }
    }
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

/// A session or a feature failed: the person is told in a notification, the developers by a crash report of
/// `component` (crash.rs) without the TV's name, unless it was what a person decided (pair.rs, `persons_answer`).
fn failed(component: &str, title: &str, who: &str, e: &str) {
    crate::crash::private(who);
    if !crate::pair::persons_answer(e) {
        crate::crash::error(component, e);
    }
    // An AirPlay pairing that failed at a step: in the person's words, with the step (tvs::words::pair_step).
    let e = crate::tvs::words::pair_step(e, ui_lang(), crate::tvs::show::is_pairing_failure(e))
        .unwrap_or_else(|| e.to_string());
    let text = if who.is_empty() {
        e
    } else {
        format!("{who}: {e}")
    };
    note(title, &text, true);
}

/// A screen or a sound moved here from the session on another TV (PROTOCOL.md 4p): the new session runs alongside
/// it, and becomes the tray's session only once the new TV took it (`crate::handover::mirror`).
struct Moving {
    /// The old TV's name.
    from: String,
    old: Arc<Signals>,
    /// The new session's.
    new: Arc<Signals>,
}

/// A session starting: the tray's session at once, or for a move (`moving`) only once the new TV took it, and the
/// old one stopped then; a move that fails leaves the old one as it was. The move's words said either way. What
/// the new session's thread keeps of its end, for the move to see.
fn begin(entry: Session, moving: Option<Moving>) -> Arc<crate::handover::End> {
    let end = Arc::new(crate::handover::End::default());
    let Some(m) = moving else {
        stop_session();
        shared().lock().unwrap().session = Some(entry);
        return end;
    };
    let kept = end.clone();
    let (to, new, sound_only) = (entry.name.clone(), entry.signals.clone(), entry.sound_only);
    // Nothing left to move from (its session ended before the move began): the new one is the tray's session at
    // once, so Stop reaches it while it starts.
    let mut entry = Some(entry);
    if m.old.stop.load(Ordering::Relaxed) {
        shared().lock().unwrap().session = entry.take();
    }
    std::thread::spawn(move || {
        let moved =
            crate::handover::mirror(&m.from, &to, &new, &kept, &m.old, crate::handover::TIMEOUT);
        {
            // Under the tray's lock, as `ended` lets go of it: one that ended meanwhile is not put back.
            let mut s = shared().lock().unwrap();
            let ours = s.moving.as_ref().is_some_and(|(n, _)| Arc::ptr_eq(n, &new));
            // Still the tray's session the move began from, this one, or none: else something else started meanwhile.
            let free = s
                .session
                .as_ref()
                .is_none_or(|x| Arc::ptr_eq(&x.signals, &m.old) || Arc::ptr_eq(&x.signals, &new));
            if ours {
                s.moving = None;
            }
            if !ours || (moved.ok && !free) {
                // Called off (Stop, another start): the new one goes too, and the move says nothing.
                new.moved.store(true, Ordering::Relaxed);
                new.stop.store(true, Ordering::Relaxed);
                return;
            }
            if moved.ok && kept.lock().unwrap().is_none() {
                if let Some(e) = entry.take() {
                    s.session = Some(e);
                }
            }
        }
        // "Moved to" once the new TV has its picture (the monitor the old session let go of): one that fails before
        // says only its own failure (`ended`).
        if moved.ok && !sound_only {
            let until = Instant::now() + super::dda::HELD_WAIT + Duration::from_secs(2);
            while !new.captured.load(Ordering::Relaxed)
                && kept.lock().unwrap().is_none()
                && Instant::now() < until
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            if !new.captured.load(Ordering::Relaxed) && kept.lock().unwrap().is_some() {
                return;
            }
        }
        crate::crash::private(&to);
        note(
            if moved.ok { "Luch" } else { words().failed },
            &crate::handover::said(&moved.words, ui_lang()),
            !moved.ok,
        );
    });
    end
}

/// The end of a session, `r` its error: kept for a move, and the tray's entry let go of if it is still this one's.
/// False when the session is not to say how it ended: a move stopped it (the move says it), or it was a move's new
/// session that never started (its failure is the move's, and is reported here).
fn ended(
    signals: &Arc<Signals>,
    end: &crate::handover::End,
    r: Option<&str>,
    moving: bool,
    component: &str,
) -> bool {
    *end.lock().unwrap() = Some(r.map(str::to_string));
    // Over: a move from it sees it gone (it is not said to be still on).
    signals.stop.store(true, Ordering::Relaxed);
    let_go(signals);
    if signals.moved.load(Ordering::Relaxed) {
        return false;
    }
    if moving && !signals.started.load(Ordering::Relaxed) {
        if let Some(e) = r.filter(|e| !crate::pair::persons_answer(e)) {
            crate::crash::error(component, e);
        }
        return false;
    }
    true
}

/// The tray's session let go of, if it is still the one of `signals` (a move may have put another in its place).
fn let_go(signals: &Arc<Signals>) {
    let mut s = shared().lock().unwrap_or_else(|p| p.into_inner());
    if s.session
        .as_ref()
        .is_some_and(|m| Arc::ptr_eq(&m.signals, signals))
    {
        s.session = None;
    }
}

/// What a move picked in the menu starts from: the tray's session, the one the menu showed (gone meanwhile: a
/// stopped one, so the move's words do not speak of it), kept as the tray's move. None while another one is.
fn moving_from() -> Option<Moving> {
    let mut s = shared().lock().unwrap();
    if s.moving.is_some() {
        return None;
    }
    let (from, old) = match s.session.as_ref() {
        Some(m) => (m.name.clone(), m.signals.clone()),
        None => {
            let old = Arc::new(Signals::default());
            old.stop.store(true, Ordering::Relaxed);
            (String::new(), old)
        }
    };
    let new = Arc::new(Signals::default());
    new.handover.store(true, Ordering::Relaxed);
    s.moving = Some((new.clone(), old.clone()));
    Some(Moving { from, old, new })
}

/// A show that did not go on: nobody opened it on the TV (said plainly, not under "failed"), stopped here (nothing
/// to say), or a failure.
fn show_failed(component: &str, tv: &str, e: &str) {
    if e == crate::cast::STOPPED_HERE {
        return;
    }
    if e == crate::cast::NOBODY_OPENED {
        note(tv, crate::tvs::words::get(ui_lang()).nobody_opened, false);
        return;
    }
    // Another device stopped it (PROTOCOL.md 4o): who, not a failure.
    if let Some(who) = crate::cast::stopped_elsewhere(e) {
        note(tv, &crate::show::stopped_text(who, ui_lang()), false);
        return;
    }
    failed(component, words().failed, tv, e);
}

/// Says something in a notification, from any thread.
pub(super) fn note(title: &str, text: &str, warn: bool) {
    // A notification shown since is not the update's, nor a TV's report (an empty one only redraws the icon).
    if !text.is_empty() {
        UPDATE_NOTE.store(false, Ordering::Relaxed);
        *REPORT_NOTE.lock().unwrap() = None;
    }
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
    let mut s = shared().lock().unwrap();
    s.watch_device = v["watch_device"].as_bool().unwrap_or(false);
    s.no_sound = !v["sound"].as_bool().unwrap_or(true);
    s.output = v["output"].as_u64().unwrap_or(0) as u32;
    s.codec = v["codec"].as_str().unwrap_or("").to_string();
    s.quality = v["quality"]
        .as_str()
        .and_then(Preset::parse)
        .unwrap_or(Preset::Balanced);
    s.kbps = v["kbps"].as_u64().unwrap_or(0) as u32;
    s.at_start = v["mirror_at_start"].as_bool().unwrap_or(false);
    s.allow_input = v["allow_input"].as_bool().unwrap_or(false);
    s.receive = v["receive"].as_bool().unwrap_or(false);
    s.receive_pcm = v["receive_pcm"].as_bool().unwrap_or(false);
    s.sound_format = v["sound_format"]
        .as_str()
        .and_then(crate::sound_format::Choice::parse)
        .unwrap_or_default();
    s.web = v["web_receiver"].as_bool().unwrap_or(false);
    s.group_here = v["group_here"].as_bool().unwrap_or(false);
    s.auto_update = v["auto_update"].as_bool().unwrap_or(true);
    s.miracast_search = v["miracast_search"].as_bool().unwrap_or(true);
    s.update_checked = v["update_checked"].as_u64().unwrap_or(0);
    s.update_told = v["update_told"].as_str().unwrap_or("").to_string();
    s.ran = v["ran"].as_str().unwrap_or("").to_string();
    s.last = (|| {
        let l = &v["last_tv"];
        Some((
            l["id"].as_str()?.to_string(),
            l["name"].as_str()?.to_string(),
            l["to"].as_str()?.parse().ok()?,
        ))
    })();
}

fn save_settings() {
    let v = {
        let s = shared().lock().unwrap();
        serde_json::json!({
            "watch_device": s.watch_device,
            "sound": !s.no_sound,
            "output": s.output,
            "codec": s.codec,
            "quality": s.quality.short(),
            "kbps": s.kbps,
            "mirror_at_start": s.at_start,
            "allow_input": s.allow_input,
            "receive": s.receive,
            "receive_pcm": s.receive_pcm,
            "sound_format": s.sound_format.short(),
            "web_receiver": s.web,
            "group_here": s.group_here,
            "auto_update": s.auto_update,
            "miracast_search": s.miracast_search,
            "update_checked": s.update_checked,
            "update_told": s.update_told,
            "ran": s.ran,
            "last_tv": s.last.as_ref().map(|(id, name, to)| {
                serde_json::json!({"id": id, "name": name, "to": crate::addr::without_zone(*to).to_string()})
            }),
        })
    };
    if let Some(f) = settings_file() {
        let _ = f.parent().map(std::fs::create_dir_all);
        let _ = std::fs::write(f, v.to_string());
    }
}

fn exe() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

/// Started with Windows for this user (the tray's own item).
fn autostart() -> bool {
    run_entry(HKEY_CURRENT_USER)
}

/// Started with Windows for every user: the installer's choice, which only an administrator undoes.
fn autostart_for_all() -> bool {
    run_entry(windows::Win32::System::Registry::HKEY_LOCAL_MACHINE)
}

fn run_entry(root: windows::Win32::System::Registry::HKEY) -> bool {
    let mut size = 0u32;
    // SAFETY: asks only for the size; no buffer.
    unsafe {
        RegGetValueW(
            root,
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

/// What the Run entry of this luch-win.exe is.
fn autostart_entry() -> String {
    format!("\"{}\" --autostart", exe())
}

/// This user's Run entry, whichever copy it starts.
fn own_autostart() -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: a REG_SZ read into `buf`, `size` its length in bytes.
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            &HSTRING::from(RUN_KEY),
            w!("Luch"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    let n = (size as usize / 2).min(buf.len());
    Some(
        String::from_utf16_lossy(&buf[..n])
            .trim_end_matches('\0')
            .to_string(),
    )
}

fn set_autostart(on: bool) {
    if on {
        let _ = super::shell::set_key(&Key {
            path: RUN_KEY.into(),
            values: vec![("Luch", autostart_entry())],
        });
    } else {
        // SAFETY: deletes one value of our own under HKCU.
        let _ =
            unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(RUN_KEY), w!("Luch")) };
    }
}

// ---- the icon -------------------------------------------------------------------------------------------------

/// How the taskbar looks, for the icon's colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taskbar {
    Dark,
    /// Windows' light mode for the taskbar (SystemUsesLightTheme).
    Light,
    /// A high-contrast theme: the icon in its text colour (0x00BBGGRR, as GetSysColor gives it).
    Contrast(u32),
}

fn taskbar() -> Taskbar {
    use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
    let mut hc = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: a HIGHCONTRASTW of ours, its size given.
    let on = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cbSize,
            Some(&mut hc as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    }
    .is_ok()
        && hc.dwFlags.0 & HCF_HIGHCONTRASTON.0 != 0;
    if on {
        // SAFETY: no pointers.
        let c = unsafe {
            windows::Win32::Graphics::Gdi::GetSysColor(
                windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT,
            )
        };
        return Taskbar::Contrast(c);
    }
    let mut v = 0u32;
    let mut size = 4u32;
    // SAFETY: a DWORD read into `v`, `size` its length in bytes.
    let light = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            windows::Win32::System::Registry::RRF_RT_REG_DWORD,
            None,
            Some(&mut v as *mut u32 as *mut _),
            Some(&mut size),
        )
    }
    .is_ok()
        && v != 0;
    // Missing (Windows 10 before 1903): the taskbar is dark.
    if light {
        Taskbar::Light
    } else {
        Taskbar::Dark
    }
}

/// Whether the taskbar wants the white mark (`tray-*-dark.ico`): a dark one, or a high-contrast theme whose text is
/// light; else the black one. Windows does not tint a tray icon itself.
fn white_mark(bar: Taskbar) -> bool {
    match bar {
        Taskbar::Dark => true,
        Taskbar::Light => false,
        Taskbar::Contrast(c) => {
            let (r, g, b) = (c & 0xFF, (c >> 8) & 0xFF, (c >> 16) & 0xFF);
            299 * r + 587 * g + 114 * b > 128_000
        }
    }
}

/// The notification area's icon size in pixels at the primary monitor's DPI now (the taskbar is there); the
/// system DPI Windows started with can be stale after the scale was changed.
fn tray_icon_size() -> i32 {
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI};
    let (mut x, mut y) = (0u32, 0u32);
    // SAFETY: the primary monitor's handle and two out-values of ours.
    unsafe {
        let m = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_ok() && x > 0 {
            return GetSystemMetricsForDpi(SM_CXSMICON, x);
        }
        GetSystemMetrics(SM_CXSMICON)
    }
}

/// Luch's mark in the state `id` (crate::icons::tray), at `size` pixels, black or white for the taskbar: the
/// .ico of luch-linux's icons (assets/icons/), the image nearest that size scaled by Windows.
fn icon(size: i32, id: &str) -> HICON {
    let n = size.max(16);
    let ico = crate::icons::tray_ico(id, white_mark(taskbar()))
        .or_else(|| crate::icons::tray_ico("tray-idle", false))
        .unwrap_or_default();
    let Some(png) = crate::icons::ico_image(ico, n as u32) else {
        // SAFETY: a system icon, no pointers.
        return unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() };
    };
    // SAFETY: one PNG image of an icon (Vista and later take PNG here), read and copied by the call.
    unsafe {
        CreateIconFromResourceEx(png, true, 0x0003_0000, n, n, LR_DEFAULTCOLOR)
            .or_else(|_| LoadIconW(None, IDI_APPLICATION))
            .unwrap_or_default()
    }
}

/// A pairing code or the TV's Allow is asked, or the TV waits for its person to open the show: the mark says `!`
/// (each flow's TrayUi holds its part).
static ATTENTION: crate::icons::Attention = crate::icons::Attention::new();

/// The tray's state now (luch-parity spec/icons.json `tray`).
fn tray_state() -> &'static str {
    let receiving = receiving_now();
    let showing = shared().lock().unwrap().session.is_some() || CASTS.load(Ordering::Relaxed) > 0;
    crate::icons::tray(crate::icons::Now {
        showing,
        receiving,
        attention: ATTENTION.on(),
        ..Default::default()
    })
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
    let w = words();
    let tip = match &shared().lock().unwrap().session {
        Some(m) => format!("Luch: {} {}", w.showing_on, m.name),
        None => "Luch".into(),
    };
    let size = tray_icon_size();
    let mut d = base_data();
    d.uFlags = NIF_ICON | NIF_TIP | NIF_MESSAGE;
    d.uCallbackMessage = WM_TRAY;
    d.hIcon = icon(size, tray_state());
    d.szTip = wide(&tip);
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

/// A TV in the menu: found lately (with its id and TLS port), or added for Explorer's menu by address.
#[derive(Clone)]
struct Tv {
    name: String,
    to: SocketAddr,
    id: String,
    tls_port: u16,
}

/// Every receiver found lately, then the ones added for Explorer's menu that did not answer (by address).
fn tvs() -> Vec<Tv> {
    let now = Instant::now();
    let s = shared().lock().unwrap();
    let mut out: Vec<Tv> = s
        .found
        .iter()
        .filter(|(_, at)| now.duration_since(*at) < KEEP)
        .map(|(f, _)| Tv {
            name: f.name.clone(),
            to: f.to,
            id: f.id.clone(),
            tls_port: f.tls_port,
        })
        .collect();
    drop(s);
    let off: Vec<String> = asleep()
        .into_iter()
        .filter_map(|(_, r)| r["address"].as_str().map(String::from))
        .collect();
    for r in super::shell::receivers() {
        if !out.iter().any(|t| t.to.ip() == r.to.ip()) && !off.contains(&r.to.ip().to_string()) {
            out.push(Tv {
                name: r.name,
                to: r.to,
                id: String::new(),
                tls_port: 0,
            });
        }
    }
    out
}

/// The TVs seen before that are not found now (off, or away): (id, what is known of it), by name.
fn asleep() -> Vec<(String, serde_json::Value)> {
    let now = Instant::now();
    let here: Vec<String> = shared()
        .lock()
        .unwrap()
        .found
        .iter()
        .filter(|(_, at)| now.duration_since(*at) < KEEP)
        .map(|(f, _)| f.id.clone())
        .collect();
    let mut out: Vec<_> = super::wake::known()
        .into_iter()
        .filter(|(id, _)| !here.contains(id))
        .collect();
    out.sort_by_key(|(_, r)| r["name"].as_str().unwrap_or("").to_lowercase());
    out
}

/// "Turn On": the magic packet, and the remote's signal through a paired TV that is on, said in a notification; the
/// TVs searched for again once it has had time to start.
fn wake_tv(id: String, name: String) {
    std::thread::spawn(move || {
        let w = words();
        let relays: Vec<crate::control::Target> = tvs()
            .into_iter()
            .filter(|t| !t.id.is_empty())
            .map(|t| crate::control::Target {
                to: t.to,
                tls_port: t.tls_port,
                id: t.id,
                name: t.name,
            })
            .collect();
        match super::wake::wake(&id, &relays) {
            Ok(how) => {
                note(
                    &name,
                    &format!("{}: {}", w.turning_on, how.join(", ")),
                    false,
                );
                for _ in 0..4 {
                    std::thread::sleep(Duration::from_secs(10));
                    let (lock, cv) = search_now();
                    *lock.lock().unwrap() = true;
                    cv.notify_one();
                }
            }
            Err(e) => note(w.failed, &format!("{name}: {e}"), true),
        }
    });
}

/// The tray's side of pairing: what the TV asks, in a notification; the code it shows, in a small window. One per
/// flow (a show, a cast, a command): what it asks of the person shows as the mark's `!` until answered, and goes
/// with it however the flow ends.
struct TrayUi(crate::icons::Asking<'static>);

impl TrayUi {
    fn new() -> Self {
        TrayUi(crate::icons::Asking::new(&ATTENTION))
    }
}

impl Drop for TrayUi {
    fn drop(&mut self) {
        self.0.answered();
        self.0.shown();
        note("", "", false);
    }
}

impl crate::control::PairUi for TrayUi {
    fn asking_on_tv(&mut self, tv: &str) {
        self.0.asking_on_tv();
        note(tv, words().allow, false);
    }
    fn answered(&mut self, _tv: &str) {
        self.0.answered();
        note("", "", false);
    }
    fn code(&mut self, tv: &str, gone: &dyn Fn() -> bool) -> Option<String> {
        let code = {
            let _typing = ATTENTION.hold();
            note("", "", false); // the mark says `!`
            super::code::ask_code(tv, gone)
        };
        note("", "", false);
        code
    }
    fn paired(&mut self, tv: &str) {
        self.0.answered();
        note(tv, words().paired, false);
    }
    fn not_shown(&mut self, tv: &str) {
        self.0.not_shown();
        note(tv, crate::tvs::words::get(ui_lang()).not_shown, true);
    }
    fn shown_late(&mut self, _tv: &str) {
        self.0.shown();
        note("", "", false);
    }
    fn nobody_opened(&mut self, _tv: &str) {
        self.0.shown();
        note("", "", false);
    }
}

fn search_loop() {
    loop {
        if QUITTING.load(Ordering::Relaxed) {
            return;
        }
        {
            // The TVs without Luch are asked for at the same time, from every LAN address.
            let lans: Vec<std::net::Ipv4Addr> = super::sys::lan_addresses()
                .into_iter()
                .map(|l| l.0)
                .collect();
            let others = std::thread::spawn(move || crate::tvs::find(&lans, crate::tvs::LOOK));
            let list = super::sys::find_receivers(false);
            let others = others.join().unwrap_or_default();
            super::wake::remember(&list.iter().map(|f| f.0.clone()).collect::<Vec<_>>());
            let now = Instant::now();
            let mut s = shared().lock().unwrap();
            for (f, _) in list {
                // TVs are named after rooms and people: never in a crash report.
                crate::crash::private(&f.name);
                s.found.retain(|(x, _)| x.id != f.id);
                s.found.push((f, now));
            }
            s.found.sort_by_key(|f| f.0.name.to_lowercase());
            for d in others {
                crate::crash::private(&d.name);
                s.others.retain(|(x, _)| x.id != d.id);
                s.others.push((d, now));
            }
        }
        let (lock, cv) = search_now();
        let mut asked = lock.lock().unwrap();
        if !*asked {
            asked = cv.wait_timeout(asked, SEARCH_EVERY).unwrap().0;
        }
        *asked = false;
    }
}

/// How long after the start Luch waits for the TV to mirror to: a TV just turned on takes a while to be found.
const AT_START_WAIT: Duration = Duration::from_secs(90);

/// "Mirror When Luch Starts": the screen to the TV it was last shown on once that TV is found (by its id, or its
/// address for one added by address), or, with none kept, to the only TV found; nothing when a session was started
/// by hand meanwhile or there are several TVs and no last one.
fn mirror_at_start() {
    let until = Instant::now() + AT_START_WAIT;
    let last = shared().lock().unwrap().last.clone();
    while Instant::now() < until && !QUITTING.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_secs(1));
        if shared().lock().unwrap().session.is_some() {
            return;
        }
        let found: Vec<Tv> = tvs().into_iter().filter(|t| !t.id.is_empty()).collect();
        if let Some(tv) = pick_at_start(&found, last.as_ref()) {
            start_session(tv, false, None);
            return;
        }
    }
}

fn pick_at_start(found: &[Tv], last: Option<&(String, String, SocketAddr)>) -> Option<Tv> {
    match last {
        Some((id, _, to)) => found
            .iter()
            .find(|t| &t.id == id)
            .or_else(|| found.iter().find(|t| t.to == *to))
            .cloned(),
        None if found.len() == 1 => found.first().cloned(),
        None => None,
    }
}

/// Ends the running session, if any, and waits a moment for it to let go of the screen and the encoder.
fn stop_session() {
    // A move under way is called off: its new session ends, and says nothing.
    if let Some((new, _)) = shared().lock().unwrap().moving.take() {
        new.moved.store(true, Ordering::Relaxed);
        new.stop.store(true, Ordering::Relaxed);
    }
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

fn start_session(tv: Tv, sound_only: bool, window: Option<isize>) {
    start_session_as(tv, sound_only, window, None, None);
}

/// A session; `asked`: the name of the TV that asked for this screen (PROTOCOL.md 4n); `moving`: a show moved here
/// from another TV (PROTOCOL.md 4p, `begin`).
fn start_session_as(
    tv: Tv,
    sound_only: bool,
    window: Option<isize>,
    asked: Option<String>,
    moving: Option<Moving>,
) {
    let Tv {
        name,
        to,
        id,
        tls_port,
    } = tv;
    std::thread::spawn(move || {
        let signals = moving.as_ref().map_or_else(Arc::default, |m| m.new.clone());
        let is_move = moving.is_some();
        let end = begin(
            Session {
                name: name.clone(),
                to,
                sound_only,
                window,
                web: None,
                group: false,
                tv: None,
                asked,
                signals: signals.clone(),
            },
            moving,
        );
        signals
            .allow_input
            .store(shared().lock().unwrap().allow_input, Ordering::Relaxed);
        if !sound_only {
            shared().lock().unwrap().last = Some((id.clone(), name.clone(), to));
            save_settings();
        }
        note("", "", false); // the mark shows its dot
        let o = session_options(
            &Tv {
                name: name.clone(),
                to,
                id,
                tls_port,
            },
            window,
        );
        let w = words();
        let r = if sound_only {
            super::run_sound_only(&o, signals.clone(), &mut TrayUi::new())
        } else {
            super::run_with(&o, signals.clone(), &mut TrayUi::new())
        };
        let e = r.as_ref().err().map(|e| e.to_string());
        if !ended(&signals, &end, e.as_deref(), is_move, "session") {
            return;
        }
        // The TV ended it because nobody opened it there (screen_not_shown), or another device stopped it
        // (stopped_elsewhere, PROTOCOL.md 4o: who did): said so, not "ended".
        let reason = signals.stop_reason.lock().unwrap().clone();
        let by = signals.stopped_by.lock().unwrap().clone();
        match r {
            Ok(()) => note(
                &name,
                &crate::cast::ended_text(reason.as_deref(), by.as_deref(), ui_lang())
                    .unwrap_or_else(|| w.ended.to_string()),
                false,
            ),
            Err(e) => failed("session", w.failed, &name, &e.to_string()),
        }
    });
}

/// The options of a session to `tv` as the menu has them set.
fn session_options(tv: &Tv, window: Option<isize>) -> Options {
    let s = shared().lock().unwrap();
    Options {
        to: tv.to,
        from: None,
        output: s.output,
        codec: s.codec.clone(),
        size: None,
        quality: Some(s.quality),
        kbps: s.kbps,
        watch_device: s.watch_device,
        receiver_id: tv.id.clone(),
        receiver_name: tv.name.clone(),
        tls_port: tv.tls_port,
        guest: false,
        sound: !s.no_sound,
        sound_format: s.sound_format,
        // the session's signals carry it, and follow the menu during the session
        input: false,
        window: window.map(|h| h.to_string()),
        latency: false,
    }
}

/// The AirPlay devices that play sound, one per TV without Luch (not those at a Luch receiver's address in `luch`):
/// speakers of a group.
fn airplay_speakers(luch: &[std::net::IpAddr]) -> Vec<crate::tvs::Device> {
    crate::tvs::rows(luch, &others_now())
        .1
        .into_iter()
        .filter_map(|row| {
            row.into_iter().find(|d| {
                d.kind == crate::tvs::Kind::AirPlay
                    && crate::tvs::Entry::from(d).can.contains(&"audio")
            })
        })
        .collect()
}

/// Play on Several TVs: the window asks which TVs and how, then one session plays to all of them in step. AirPlay
/// speakers and TVs are listed after the Luch receivers and play the sound.
fn start_group(list: Vec<Tv>) {
    std::thread::spawn(move || {
        let w = words();
        let luch: Vec<std::net::IpAddr> = list.iter().map(|t| t.to.ip()).collect();
        let airplay = airplay_speakers(&luch);
        let mut names: Vec<String> = list.iter().map(|t| t.name.clone()).collect();
        names.extend(airplay.iter().map(|d| format!("{} (AirPlay)", d.name)));
        let here_before = shared().lock().unwrap().group_here;
        let Some((preset, ticked, picture, here)) =
            super::group_dialog::ask(&w.group, &names, here_before)
        else {
            return;
        };
        if here != here_before {
            shared().lock().unwrap().group_here = here;
            save_settings();
        }
        let keys: Vec<String> = ticked
            .iter()
            .filter(|i| **i < list.len())
            .map(|i| i.to_string())
            .collect();
        let speakers: Vec<crate::tvs::Device> = ticked
            .iter()
            .filter_map(|i| {
                i.checked_sub(list.len())
                    .and_then(|k| airplay.get(k))
                    .cloned()
            })
            .collect();
        let picture = picture.filter(|p| *p < list.len()).map(|p| p.to_string());
        let plan = if keys.is_empty() && speakers.len() >= if here { 1 } else { 2 } {
            // AirPlay speakers alone: the sound.
            Ok(crate::sync::Plan {
                members: Vec::new(),
                mode: crate::sync::Mode::Watching,
                sound_only: true,
            })
        } else if keys.is_empty() {
            Err(String::new())
        } else {
            crate::sync::plan(
                preset,
                &keys,
                picture.as_deref(),
                here || !speakers.is_empty(),
            )
        };
        let plan = match plan {
            Ok(p) => p,
            Err(_) => {
                note(w.group.title, w.tick_two, true);
                return;
            }
        };
        let members: Vec<super::group::Member> = plan
            .members
            .iter()
            .filter_map(|(k, role)| {
                let tv = list.get(k.parse::<usize>().ok()?)?;
                Some(super::group::Member {
                    target: crate::control::Target {
                        to: tv.to,
                        tls_port: tv.tls_port,
                        id: tv.id.clone(),
                        name: tv.name.clone(),
                    },
                    role: *role,
                })
            })
            .collect();
        let lead = match (members.first(), speakers.first()) {
            (Some(m), _) => m.target.clone(),
            // Speakers alone: no receiver leads (the options' address is unused by a group).
            (None, Some(d)) => crate::control::Target {
                to: SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0)),
                tls_port: 0,
                id: d.id.clone(),
                name: d.name.clone(),
            },
            (None, None) => return,
        };
        stop_session();
        let signals = Arc::new(Signals::default());
        let name = members
            .iter()
            .map(|m| m.target.name.as_str())
            .chain(speakers.iter().map(|d| d.name.as_str()))
            .collect::<Vec<_>>()
            .join(" + ");
        shared().lock().unwrap().session = Some(Session {
            name: name.clone(),
            to: lead.to,
            sound_only: plan.sound_only,
            window: None,
            web: None,
            group: true,
            tv: None,
            asked: None,
            signals: signals.clone(),
        });
        note("", "", false);
        let o = session_options(
            &Tv {
                name: lead.name,
                to: lead.to,
                id: lead.id,
                tls_port: lead.tls_port,
            },
            None,
        );
        let r = super::group::run(
            &members,
            &speakers,
            plan.mode,
            plan.sound_only,
            here,
            &o,
            signals.clone(),
            &mut TrayUi::new(),
            Arc::new(|text: &str| note(words().calibrate, text, false)),
        );
        let_go(&signals);
        match r {
            Ok(()) => note(&name, w.ended, false),
            Err(e) => failed("session", w.failed, &name, &e.to_string()),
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

/// Whether the tray's menus want white icons: a high-contrast theme whose menu text is light. Else they are Windows'
/// light menus, and the icons black.
fn menu_white() -> bool {
    if !matches!(taskbar(), Taskbar::Contrast(_)) {
        return false;
    }
    // SAFETY: no pointers.
    let text = unsafe {
        windows::Win32::Graphics::Gdi::GetSysColor(windows::Win32::Graphics::Gdi::COLOR_MENUTEXT)
    };
    white_mark(Taskbar::Contrast(text))
}

/// An icon as a menu bitmap at the size of small icons on this screen, made once and kept for the menu's life: a way
/// (`way-<way>`, in its colour) or a kind's or state's (crate::icons, in the menu's text colour, `menu_white`).
fn icon_bitmap(id: &str) -> Option<HBITMAP> {
    static MADE: OnceLock<Mutex<Vec<(String, isize)>>> = OnceLock::new();
    let made = MADE.get_or_init(Default::default);
    let white = !id.starts_with("way-") && menu_white();
    let key = format!("{id}{}", if white { ":white" } else { "" });
    if let Some((_, h)) = made.lock().unwrap().iter().find(|(w, _)| *w == key) {
        return Some(HBITMAP(*h as *mut _));
    }
    // SAFETY: no arguments.
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16) as u32;
    let (w, h, px) = match id.strip_prefix("way-") {
        Some(way) => crate::ways::icon_bgra(way, size)?,
        None => crate::icons::menu_bgra(id, white, size)?,
    };
    // SAFETY: a top-down 32-bit DIB section of w x h, filled from `px` (premultiplied BGRA, as menus draw it).
    let bitmap = unsafe {
        let mut bits = std::ptr::null_mut();
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let b = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
        std::ptr::copy_nonoverlapping(px.as_ptr(), bits as *mut u32, px.len());
        b
    };
    made.lock().unwrap().push((key, bitmap.0 as isize));
    Some(bitmap)
}

/// Puts a way's icon on the item appended last to `menu`.
fn way_icon(menu: HMENU, way: &str) {
    row_icon(menu, &format!("way-{way}"));
}

/// Puts the icon `id` (crate::icons::row: a way's, a state's, a kind's) on the item appended last to `menu`.
fn row_icon(menu: HMENU, id: &str) {
    let Some(bitmap) = icon_bitmap(id) else {
        return;
    };
    // SAFETY: a menu of ours; the bitmap lives as long as the program.
    unsafe {
        let last = GetMenuItemCount(Some(menu)) - 1;
        if last < 0 {
            return;
        }
        let info = MENUITEMINFOW {
            cbSize: std::mem::size_of::<MENUITEMINFOW>() as u32,
            fMask: MIIM_BITMAP,
            hbmpItem: bitmap,
            ..Default::default()
        };
        let _ = SetMenuItemInfoW(menu, last as u32, true, &info);
    }
}

/// "Other ways…" of a TV: every way this PC has to it (`ways`: the way and what it does here), each with its icon and
/// one line on what it is, the automatic one (`used`) checked; item `first + i` takes way `i`.
fn other_ways(menu: HMENU, first: usize, ways: &[(&str, Vec<String>)], used: &str) {
    let lang = ui_lang();
    // SAFETY: a submenu of ours, appended to `menu`, which destroys it with itself.
    unsafe {
        let Ok(sub) = CreatePopupMenu() else { return };
        add(sub, 0, &crate::ways::word("auto_hint", lang), false, false);
        separator(sub);
        for (i, (way, can)) in ways.iter().enumerate() {
            let text = crate::ways::choice(way, can, *way == used, lang);
            add(sub, first + i, &text, *way == used, true);
            way_icon(sub, way);
        }
        let _ = AppendMenuW(
            menu,
            MF_POPUP,
            sub.0 as usize,
            &HSTRING::from(crate::ways::word("other_ways", lang)),
        );
    }
}

/// The TVs without Luch heard lately: on the LAN, and Miracast TVs over Wi-Fi Direct (tvs/p2p.rs).
fn others_now() -> Vec<crate::tvs::Device> {
    let now = Instant::now();
    let mut lan: Vec<crate::tvs::Device> = shared()
        .lock()
        .unwrap()
        .others
        .iter()
        .filter(|(_, at)| now.duration_since(*at) < KEEP)
        .map(|(d, _)| d.clone())
        .collect();
    // Switched off: what was heard goes with it.
    if miracast_search_on() {
        let p2p = crate::tvs::p2p::devices(&super::p2p::seen(), &lan);
        lan.extend(p2p);
    }
    lan
}

/// Whether the Wi-Fi Direct search may run: the setting.
fn miracast_search_on() -> bool {
    shared().lock().unwrap().miracast_search
}

/// Whether something is shown from here or to here: a mirror, a file a TV plays for us, a show this PC receives.
/// The radio stays on its channel then.
fn showing_now() -> bool {
    // `idle`: no mirror, no file a Luch TV plays from here, no show received; and no file another TV plays for us.
    !idle() || player_made().is_some_and(|p| !p.playing().is_empty())
}

/// What a way does here, for its line in "Other ways…" and the row's badges.
fn way_can(d: &crate::tvs::Device) -> Vec<String> {
    crate::tvs::Entry::from(d)
        .can
        .iter()
        .map(|c| c.to_string())
        .collect()
}

/// The ids of the AirPlay devices this PC keeps a pairing with (airplay.json).
fn airplay_paired() -> Vec<String> {
    crate::pair::config_dir()
        .map(|dir| {
            crate::tvs::airplay::paired(&dir)
                .into_iter()
                .filter_map(|v| v["id"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// A row's levels: what its Cast or DLNA way told last (the others tell nothing).
fn row_levels(row: &[crate::tvs::Device]) -> String {
    row.iter()
        .filter(|d| levels_way(d))
        .map(|d| crate::levels::board().text(&d.id))
        .find(|t| !t.is_empty())
        .unwrap_or_default()
}

/// Whether the TV tells its volume by its own protocol: Cast's receiver status, DLNA's RenderingControl.
fn levels_way(d: &crate::tvs::Device) -> bool {
    matches!(
        d.control,
        crate::tvs::Control::Cast
            | crate::tvs::Control::CastSpeaker { .. }
            | crate::tvs::Control::Dlna {
                rendering: Some(_),
                ..
            }
    )
}

/// The levels next to each TV's name (PROTOCOL.md 4e), asked again in the background: as the pointer comes over the
/// icon (so the menu a click opens has them) and when the menu opens (`opening`). The menu never waits for them.
/// Each TV is asked at most once in 5 s, never while this PC is connected or sending to it (its session's own lines
/// keep it current), and a Luch older than 0.5 (no `tls_port`) never: it takes a probe for a real hello. A TV that
/// does not answer keeps its values for 2 minutes after they were last heard, then shows nothing.
fn refresh_levels(opening: bool) {
    // Mouse moves come many a second: the list of TVs is looked at once a second at most for them.
    static LOOKED: Mutex<Option<Instant>> = Mutex::new(None);
    {
        let mut l = LOOKED.lock().unwrap();
        let now = Instant::now();
        if !opening && l.is_some_and(|t| now.duration_since(t) < Duration::from_secs(1)) {
            return;
        }
        *l = Some(now);
    }
    let board = crate::levels::board();
    let (session_to, session_tv) = {
        let s = shared().lock().unwrap();
        (
            s.session.as_ref().map(|m| m.to),
            s.session.as_ref().and_then(|m| m.tv.clone()),
        )
    };
    let luch: Vec<Tv> = tvs()
        .into_iter()
        .filter(|t| {
            let key = crate::levels::key(&t.to);
            board.owner(&key, &t.id);
            let busy = session_to == Some(t.to) || crate::levels::connected(t.to.ip());
            board.claim(&key, t.tls_port > 0, busy)
        })
        .collect();
    let others: Vec<crate::tvs::Device> = others_now()
        .into_iter()
        .filter(levels_way)
        .filter(|d| {
            let busy = session_tv.as_deref() == Some(d.id.as_str()) || playing_other(&d.id);
            board.claim(&d.id, true, busy)
        })
        .collect();
    if luch.is_empty() && others.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let me = (super::sender_id(), super::host_name());
        std::thread::scope(|s| {
            let o = s.spawn(|| crate::tvs::levels_now(&others, crate::levels::QUERY));
            for t in &luch {
                let me = &me;
                s.spawn(move || {
                    let key = crate::levels::key(&t.to);
                    // A paired TV over TLS with its pin: its welcome says what it shows too (PROTOCOL.md 4o).
                    match crate::levels::ask_tv(
                        t.to,
                        t.tls_port,
                        &t.id,
                        crate::levels::QUERY,
                        (&me.0, &me.1),
                    ) {
                        Some((w, show)) => board.asked(&key, &w, show),
                        None => board.failed(&key),
                    };
                });
            }
            for (d, got) in others.iter().zip(o.join().unwrap_or_default()) {
                match got {
                    Some(got) => board.answer(&d.id, &got),
                    None => board.failed(&d.id),
                };
            }
        });
    });
}

/// The rows of the TVs without Luch, after the Luch ones: Google Cast, then Miracast, then AirPlay, then speakers
/// (tvs::RANKING), each with its best way's icon, its badges, and its items.
fn other_rows_menu(
    menu: HMENU,
    rows: &[Vec<crate::tvs::Device>],
    showing: Option<&str>,
    mine: Option<&Mine>,
    dests: &[Dest],
) {
    let (w, tw, lang) = (words(), crate::tvs::words::get(ui_lang()), ui_lang());
    let paired = airplay_paired();
    let mut speakers_said = false;
    for (k, row) in rows
        .iter()
        .enumerate()
        .take((ID_WINDOW - ID_OTHER) / PER_OTHER)
    {
        let Some(first) = row.first() else { continue };
        let g = crate::tvs::Group {
            ways: row.iter().map(crate::tvs::Entry::from).collect(),
        };
        let mirror = crate::tvs::best_for(&g, "mirror");
        let audio = crate::tvs::best_for(&g, "audio");
        let on = showing.is_some_and(|id| row.iter().any(|d| d.id == id));
        let base = ID_OTHER + k * PER_OTHER;
        // Rows without a screen come last (Group::order): a "Speakers" heading above them.
        if mirror.is_none() && !speakers_said {
            speakers_said = true;
            separator(menu);
            add(menu, 0, w.speakers, false, false);
        }
        let sound_live = row
            .iter()
            .any(|d| crate::tvs::live_sound::is_playing(&d.id));
        // SAFETY: a submenu of ours, appended to `menu`, which destroys it with itself.
        unsafe {
            let Ok(sub) = CreatePopupMenu() else { continue };
            // DLNA's screen is a live video, seconds late: its item says so.
            match mirror {
                Some(m) if m.kind == crate::tvs::Kind::Dlna => {
                    add(sub, base + OTHER_SHOW, tw.show_screen_slow, false, true)
                }
                Some(_) => add(sub, base + OTHER_SHOW, w.show_screen, false, true),
                None => {}
            }
            // A way seconds behind (a speaker group, DLNA) says so in its item.
            match audio.and_then(crate::tvs::sound_ms) {
                Some(ms) if ms >= 1000 => {
                    let s = w.play_sound_late.replace("{}", &(ms / 1000).to_string());
                    add(sub, base + OTHER_SOUND, &s, false, true)
                }
                _ if audio.is_some() => add(sub, base + OTHER_SOUND, w.sound_only, false, true),
                _ => {}
            }
            // Files played by the TV itself, and what plays there now.
            let media = crate::tvs::best_for(&g, "media");
            if media.is_some() {
                add(sub, base + OTHER_FILE, w.show_file, false, true);
            }
            if playing_other(&first.id) {
                add(sub, base + OTHER_TOGGLE, tw.toggle, false, true);
                add(sub, base + OTHER_STOP_PLAYING, tw.stop_playing, false, true);
                if media.is_some_and(|e| e.can.contains(&"volume")) {
                    add(sub, base + OTHER_LOUDER, w.louder, false, true);
                    add(sub, base + OTHER_QUIETER, w.quieter, false, true);
                    add(sub, base + OTHER_MUTE, w.mute, false, true);
                }
            } else if sound_live {
                // This PC's sound on a speaker: its own volume (Cast's, DLNA's RenderingControl).
                add(sub, base + OTHER_LOUDER, w.louder, false, true);
                add(sub, base + OTHER_QUIETER, w.quieter, false, true);
                add(sub, base + OTHER_MUTE, w.mute, false, true);
            }
            // This PC's own show here moves to another TV, next to its controls (PROTOCOL.md 4p).
            let here = mine.filter(|m| {
                m.tv.as_ref()
                    .is_some_and(|id| row.iter().any(|d| &d.id == id))
            });
            if let Some((kind, window)) = own_kind(&first.id, here) {
                move_menu(sub, &first.id, kind, window, dests);
            }
            // Wi-Fi Direct is Windows' own: its Connect panel, honestly named, for a Miracast TV.
            if row.iter().any(|d| d.kind == crate::tvs::Kind::Miracast) {
                add(sub, base + OTHER_NATIVE, tw.native, false, true);
            }
            if row.iter().any(|d| paired.contains(&d.id)) {
                add(sub, base + OTHER_FORGET, tw.forget_pairing, false, true);
            }
            let auto = mirror.or(audio).map_or(first.kind.way(), |e| e.way());
            let ways: Vec<(&str, Vec<String>)> = row
                .iter()
                .take(PER_OTHER - OTHER_WAY)
                .map(|d| (d.kind.way(), way_can(d)))
                .collect();
            separator(sub);
            other_ways(sub, base + OTHER_WAY, &ways, auto);
            let can: Vec<String> = crate::tvs::can(&g).iter().map(|c| c.to_string()).collect();
            let badges = crate::ways::row_note(auto, &can, crate::tvs::screen(&g), lang);
            let mark = if on {
                "● "
            } else if playing_other(&first.id) {
                "▶ "
            } else {
                ""
            };
            let mut name = crate::levels::with_name(&first.name, &row_levels(row));
            // Heard over Wi-Fi Direct without its Miracast details: maybe a screen, said so.
            if row
                .iter()
                .all(|d| d.control == crate::tvs::Control::WifiDirect { possible: true })
            {
                name = format!("{name} · {}", w.maybe_screen);
            }
            let label = format!("{mark}{name}\t{badges}");
            let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(label));
            let shown = crate::icons::Row {
                way: auto,
                showing: on || playing_other(&first.id),
                ..Default::default()
            };
            row_icon(menu, &crate::icons::row(shown));
        }
    }
}

/// An item of a TV without Luch, by its place from ID_OTHER.
fn other_command(at: usize, rows: &[Vec<crate::tvs::Device>]) {
    let (k, item) = (at / PER_OTHER, at % PER_OTHER);
    let Some(row) = rows.get(k) else { return };
    let g = crate::tvs::Group {
        ways: row.iter().map(crate::tvs::Entry::from).collect(),
    };
    let device =
        |e: Option<&crate::tvs::Entry>| e.and_then(|e| row.iter().find(|d| d.id == e.id)).cloned();
    match item {
        OTHER_SHOW => {
            if let Some(d) = device(crate::tvs::best_for(&g, "mirror")) {
                start_other(d, false);
            }
        }
        OTHER_SOUND => {
            if let Some(d) = device(crate::tvs::best_for(&g, "audio")) {
                start_other(d, true);
            }
        }
        OTHER_NATIVE => open_connect(&row[0].name),
        OTHER_FILE => {
            if let Some(d) = device(crate::tvs::best_for(&g, "media")) {
                play_file_other(row[0].id.clone(), d);
            }
        }
        OTHER_TOGGLE => other_ask(row, serde_json::json!({"do": "toggle"})),
        OTHER_STOP_PLAYING => {
            if let Some(p) = player() {
                let id = row[0].id.clone();
                std::thread::spawn(move || p.stop(&id));
            }
        }
        OTHER_LOUDER => other_ask(row, serde_json::json!({"t": "volume", "step": 1})),
        OTHER_QUIETER => other_ask(row, serde_json::json!({"t": "volume", "step": -1})),
        OTHER_MUTE => other_ask(row, serde_json::json!({"t": "volume", "muted": true})),
        OTHER_FORGET => {
            if let Ok(dir) = crate::pair::config_dir() {
                for d in row {
                    let _ = crate::tvs::airplay::forget(&dir, &d.id);
                }
            }
            note(&row[0].name, words().forgotten, false);
        }
        i if i >= OTHER_WAY => {
            if let Some(d) = row.get(i - OTHER_WAY) {
                // A way that shows no screen (a speaker's AirPlay) plays the sound alone.
                let screen = crate::tvs::Entry::from(d).can.contains(&"mirror");
                start_other(d.clone(), !screen);
            }
        }
        _ => {}
    }
}

static PLAYER: OnceLock<Option<crate::tvs::media::Player>> = OnceLock::new();

/// The player if something made it already (never made just to ask it).
fn player_made() -> Option<&'static crate::tvs::media::Player> {
    PLAYER.get().and_then(Option::as_ref)
}

/// What plays on the TVs without Luch from here (tvs/media.rs); links that need the page's headers fetched by
/// WinHTTP. None when it could not be made (said once).
fn player() -> Option<&'static crate::tvs::media::Player> {
    PLAYER
        .get_or_init(|| {
            let fetch: Arc<dyn crate::relay::Fetch> = match super::http::WinHttp::new() {
                Ok(h) => Arc::new(h),
                Err(_) => Arc::new(crate::relay::PlainHttp),
            };
            match crate::tvs::media::Player::new() {
                Ok(p) => {
                    let p = p
                        .with_fetch(fetch)
                        .with_pages(super::pdf::pages_of())
                        .with_cast_way(Arc::new(|d| {
                            crate::tvs::media::cast_way_in(&others_now(), d)
                        }));
                    Some(match crate::pair::config_dir() {
                        Ok(dir) => p.with_airplay(dir, super::sender_id(), super::host_name()),
                        Err(_) => p,
                    })
                }
                Err(e) => {
                    failed("tv", words().failed, "", &e);
                    None
                }
            }
        })
        .as_ref()
}

/// Whether something plays on the row `id` for us now.
fn playing_other(id: &str) -> bool {
    player().is_some_and(|p| p.playing().iter().any(|r| r == id))
}

/// A file (or several photos) picked here, played by the TV `d` of row `row` itself.
fn play_file_other(row: String, d: crate::tvs::Device) {
    let (w, tw) = (words(), crate::tvs::words::get(ui_lang()));
    let Some(files) = pick_files(
        &format!("{} {}", w.show_file, d.name),
        w.show_file,
        "*.jpg;*.jpeg;*.png;*.webp;*.gif;*.pdf;*.mp4;*.mkv;*.webm;*.mov;*.avi;*.flv;*.wmv;*.asf;*.mpg;*.mpeg;*.vob;*.mp3;*.m4a;*.flac;*.ogg;*.wav",
    ) else {
        return;
    };
    let Some(p) = player() else { return };
    std::thread::spawn(move || {
        // A video or a sound is kept, to be moved to another TV (PROTOCOL.md 4p).
        let shows = crate::handover::shows();
        let flag = crate::handover::kind_of(&files)
            .map(|k| {
                shows.keep(
                    &row,
                    k,
                    &files,
                    d.kind.way(),
                    &d.name,
                    &serde_json::json!({}),
                )
            })
            .unwrap_or_default();
        let (told, key, f) = (other_tell(d.name.clone()), row.clone(), flag.clone());
        let tell = Arc::new(move |v: serde_json::Value| {
            shows.heard(&key, &f, &v);
            told(v);
        });
        let r = p.start(&row, &d, crate::tvs::media::What::Files(files), None, tell);
        if r.is_err() {
            shows.ended(&row, &flag);
        }
        match r {
            Ok(_) => note(
                "Luch",
                &crate::tvs::words::fill(
                    tw.plays,
                    &d.name,
                    &crate::ways::name(d.kind.way(), ui_lang()),
                    0,
                ),
                false,
            ),
            Err(e) => failed("tv", w.failed, &d.name, &e),
        }
    });
}

/// What a TV without Luch says of a file it plays, in a notification: its error, or its end.
fn other_tell(name: String) -> Arc<dyn Fn(serde_json::Value) + Send + Sync> {
    Arc::new(move |v: serde_json::Value| {
        let tw = crate::tvs::words::get(ui_lang());
        match v["state"].as_str() {
            Some("error") => note(
                words().failed,
                &format!("{name}: {}", v["detail"].as_str().unwrap_or("?")),
                true,
            ),
            Some("stopped") if v["reason"] == "ended" => note(
                "Luch",
                &crate::tvs::words::fill(tw.ended, &name, "", 0),
                false,
            ),
            _ => {}
        }
    })
}

/// A command or a volume message to what plays on a row (a file, or this PC's sound on a speaker); the volume
/// after it said.
fn other_ask(row: &[crate::tvs::Device], v: serde_json::Value) {
    let live = row
        .iter()
        .find(|d| v["t"] == "volume" && crate::tvs::live_sound::is_playing(&d.id))
        .map(|d| d.id.clone());
    let p = if live.is_some() { None } else { player() };
    if live.is_none() && p.is_none() {
        return;
    }
    let (id, name) = (row[0].id.clone(), row[0].name.clone());
    std::thread::spawn(move || {
        let w = words();
        let r = match (&live, p) {
            (Some(l), _) => crate::tvs::live_sound::volume(l, v),
            (None, Some(p)) if v["t"] == "volume" => p.volume(&id, v),
            (None, Some(p)) => p.cmd(&id, v),
            _ => None,
        };
        match r {
            Some(Ok(v)) if v["level"].is_number() => {
                crate::levels::board().update(&id, |l| {
                    l.apply(&serde_json::json!({"t": "volume",
                    "level": v["level"], "muted": v["muted"]}))
                });
                let level = v["level"].as_u64().unwrap_or(0);
                let muted = v["muted"].as_bool().unwrap_or(false);
                note(
                    &name,
                    &format!("{}: {level}%{}", w.volume, if muted { w.muted } else { "" }),
                    false,
                )
            }
            Some(Err(e)) => note(w.failed, &format!("{name}: {e}"), true),
            _ => {}
        }
    });
}

/// Windows' own Connect panel (Win+K), for a Miracast TV over Wi-Fi Direct: Windows does not let an app drive Wi-Fi
/// Direct as a Miracast source, nor pick the TV in that panel, so the person picks it there (docs/other-tvs.md).
fn open_connect(tv: &str) {
    let tw = crate::tvs::words::get(ui_lang());
    note(
        tv,
        &crate::tvs::words::fill(tw.native_note, tv, "", 0),
        false,
    );
    // SAFETY: plain strings for the call.
    unsafe {
        windows::Win32::UI::Shell::ShellExecuteW(
            None,
            &HSTRING::from("open"),
            &HSTRING::from("ms-settings-connectabledevices:devicediscovery"),
            None,
            None,
            SW_SHOWNORMAL,
        );
    }
}

/// The tray's side of a session to a TV without Luch: its steps in notifications, its code or PIN in the code
/// window (which closes when the session is stopped meanwhile).
struct TvUi {
    name: String,
    signals: Arc<Signals>,
}

impl crate::tvs::show::Ui for TvUi {
    fn step(&self, s: crate::tvs::show::Step) {
        use crate::tvs::{show::Step, words::fill};
        let (t, lang) = (crate::tvs::words::get(ui_lang()), ui_lang());
        let text = match s {
            Step::Connecting => fill(t.connecting, &self.name, "", 0),
            Step::AllowOnTv => fill(t.allow_on_tv, &self.name, "", 0),
            Step::Showing { way, sound_only } => fill(
                if sound_only {
                    t.sound_over
                } else if way == crate::tvs::Kind::Dlna {
                    t.showing_slow
                } else {
                    t.showing
                },
                &self.name,
                &crate::ways::name(way.way(), lang),
                0,
            ),
        };
        note("Luch", &text, false);
    }

    fn code(&self, c: crate::tvs::show::Code) -> Option<String> {
        use crate::tvs::{show::Code, words::fill};
        let t = crate::tvs::words::get(ui_lang());
        let title = fill(t.pair_title, &self.name, "", 0);
        let gone = || self.signals.stop.load(Ordering::Relaxed);
        match c {
            Code::Digits(n) => super::code::ask_digits(
                &title,
                &fill(t.code_prompt, &self.name, "", n),
                &fill(t.code_hint, &self.name, "", n),
                n..=n,
                None,
                &gone,
            ),
            // As long as the TV makes it: "the code on the TV", its likely length (an Apple TV's or an LG's 4) only
            // as a hint.
            // A TV in HomeKit's backoff: the window counts its wait down and refuses a code typed too early.
            Code::AirPlay { hint, wait_s } => super::code::ask_digits(
                &title,
                &fill(t.airplay_prompt, &self.name, "", 0),
                &match hint {
                    Some(n) => fill(t.airplay_hint, &self.name, "", n),
                    None => fill(t.airplay_hint_unknown, &self.name, "", 0),
                },
                crate::tvs::airplay::CODE_DIGITS,
                (wait_s > 0).then(|| super::code::Wait {
                    until: std::time::Instant::now() + std::time::Duration::from_secs(wait_s),
                    waiting: t.airplay_wait.to_string(),
                    early: t.airplay_early.replace("{tv}", &self.name),
                    refuse_over: crate::tvs::show::AIRPLAY_PAIR_WAITS,
                    refused: false,
                }),
                &gone,
            ),
            Code::Password => {
                super::code::ask_secret(&title, &fill(t.password_prompt, &self.name, "", 0), &gone)
            }
        }
    }
}

/// Mirrors to (or, `sound_only`, plays this PC's sound on) a TV without Luch, in place of any session running.
fn start_other(d: crate::tvs::Device, sound_only: bool) {
    start_other_as(d, sound_only, None, None);
}

/// `start_other` of one `window`, or as a show moved here (`start_session_as`).
fn start_other_as(
    d: crate::tvs::Device,
    sound_only: bool,
    window: Option<isize>,
    moving: Option<Moving>,
) {
    // Over Wi-Fi Direct only Windows shows to a Miracast TV: its Connect panel, the TV to pick there.
    if matches!(d.control, crate::tvs::Control::WifiDirect { .. }) {
        // A move held for it is let go (no move goes to a Wi-Fi Direct row; this only keeps the tray right).
        if let Some(m) = moving {
            let mut s = shared().lock().unwrap();
            if s.moving
                .as_ref()
                .is_some_and(|(n, _)| Arc::ptr_eq(n, &m.new))
            {
                s.moving = None;
            }
        }
        open_connect(&d.name);
        return;
    }
    // An AirPlay TV whose code waits in the open code window, or that refuses new tries for a while after wrong
    // codes: a click again starts nothing (it would end that window and put a new code on the TV), and says why.
    if moving.is_none() {
        if let Some(why) = crate::tvs::show::airplay_held(&d.id, &d.name) {
            note(&d.name, &why, false);
            return;
        }
    }
    std::thread::spawn(move || {
        let signals = moving.as_ref().map_or_else(Arc::default, |m| m.new.clone());
        let is_move = moving.is_some();
        let to = SocketAddr::new(d.address, d.port);
        let end = begin(
            Session {
                name: d.name.clone(),
                to,
                sound_only,
                window,
                web: None,
                group: false,
                tv: Some(d.id.clone()),
                asked: None,
                signals: signals.clone(),
            },
            moving,
        );
        note("", "", false); // the mark shows its dot
        let w = words();
        let run = || -> Result<String, String> {
            let tv = Tv {
                name: d.name.clone(),
                to,
                id: String::new(),
                tls_port: 0,
            };
            let o = session_options(&tv, window);
            let src = Arc::new(super::tvs::WinSource::new_as(&o, is_move)?);
            let opts = crate::tvs::show::Options {
                sound: o.sound,
                sound_only,
                kbps: o.kbps,
                sender_id: super::sender_id(),
                host: super::host_name(),
                dir: crate::pair::config_dir().map_err(|e| e.to_string())?,
                cast_way: others_now()
                    .into_iter()
                    .find(|c| c.control == crate::tvs::Control::Cast && c.address == d.address),
            };
            let ui = Arc::new(TvUi {
                name: d.name.clone(),
                signals: signals.clone(),
            });
            crate::tvs::show::run(&d, &opts, src, ui, signals.clone())
        };
        // A panic in the protocol code ends this session like an error, never leaving the tray "in session".
        let r = crate::crash::caught(run);
        // Only this session's own entry: one started meanwhile (stop_session waits 3 s at most) stays.
        if !ended(
            &signals,
            &end,
            r.as_ref().err().map(String::as_str),
            is_move,
            "tv",
        ) {
            return;
        }
        match r {
            Ok(why) if why == "stopped" => note(&d.name, w.ended, false),
            Ok(why) => note(&d.name, &format!("{}: {why}", w.ended), false),
            Err(e) => failed("tv", w.failed, &d.name, &e),
        }
    });
}

fn separator(menu: HMENU) {
    // SAFETY: as above.
    let _ = unsafe { AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null()) };
}

fn show_menu() {
    let w = words();
    let list = tvs();
    // A TV that asked for this screen shows it (PROTOCOL.md 4n, 5).
    let asked = shared()
        .lock()
        .unwrap()
        .session
        .as_ref()
        .is_some_and(|m| m.asked.is_some());
    let (showing, watch, sound, shown_window) = {
        let s = shared().lock().unwrap();
        (
            s.session
                .as_ref()
                .map(|m| (m.name.clone(), m.to, m.sound_only)),
            s.watch_device,
            !s.no_sound,
            s.session.as_ref().and_then(|m| m.window),
        )
    };
    let lab_on = shared()
        .lock()
        .unwrap()
        .session
        .as_ref()
        .is_some_and(|m| m.signals.latency.load(Ordering::Relaxed));
    let windows = if super::wgc::supported() {
        super::wgc::windows()
    } else {
        Vec::new()
    };
    let addresses: Vec<std::net::IpAddr> = list.iter().map(|t| t.to.ip()).collect();
    let (luch_ways, other_rows) = crate::tvs::rows(&addresses, &others_now());
    // What each Luch TV shows (PROTOCOL.md 4o): its line after the levels, and its controls for a paired one.
    let own_id = super::sender_id();
    let paired_now: Vec<String> = paired_list().into_iter().map(|p| p.0).collect();
    let show_rows: Vec<(String, Vec<crate::show::Button>)> = list
        .iter()
        .map(|t| {
            crate::show::row(
                &crate::levels::key(&t.to),
                &own_id,
                paired_now.contains(&t.id),
            )
        })
        .collect();
    let showing_tv = shared()
        .lock()
        .unwrap()
        .session
        .as_ref()
        .and_then(|m| m.tv.clone());
    let mine = mine_now();
    // Every TV a show of this PC's may move to (PROTOCOL.md 4p), in the menu's order.
    moves().lock().unwrap().clear();
    let dests: Vec<Dest> = list
        .iter()
        .enumerate()
        .map(|(i, tv)| Dest::Luch(tv.clone(), luch_ways.get(i).cloned().unwrap_or_default()))
        .chain(other_rows.iter().map(|r| Dest::Other(r.clone())))
        .collect();
    // SAFETY: a popup menu made, shown and destroyed here, on the window's thread.
    unsafe {
        let sleeping = asleep();
        let Ok(menu) = CreatePopupMenu() else { return };
        match &showing {
            // A TV that asked shows this screen (PROTOCOL.md 4n, 5): said so, Stop is right there.
            Some((name, _, false)) if asked => add(
                menu,
                0,
                &super::screen_ask::words().showing.replace("{tv}", name),
                false,
                false,
            ),
            Some((name, _, _)) => add(menu, 0, &format!("{} {name}", w.showing_on), false, false),
            None => add(menu, 0, "Luch", false, false),
        }
        separator(menu);
        let update = {
            let s = shared().lock().unwrap();
            s.update
                .as_ref()
                .map(|r| (r.version, r.setup.is_some(), s.update_pending, s.updating))
        };
        if let Some((v, has_setup, pending, updating)) = update {
            let label = if !has_setup || !super::update::installed() {
                w.update_page
            } else if updating {
                w.updating
            } else if pending {
                w.update_after
            } else {
                w.update_to
            };
            add(menu, ID_UPDATE, &with_version(label, v), false, !updating);
            separator(menu);
        }
        if list.is_empty() && sleeping.is_empty() && other_rows.is_empty() {
            add(menu, 0, w.none_yet, false, false);
        }
        let paired_ids = &paired_now;
        for (i, tv) in list.iter().enumerate() {
            let on = showing.as_ref().filter(|(_, t, _)| *t == tv.to);
            let Ok(sub) = CreatePopupMenu() else { continue };
            let base = ID_TV + i * PER_TV;
            add(
                sub,
                base + TV_SHOW,
                w.show_screen,
                on.is_some_and(|o| !o.2) && shown_window.is_none(),
                true,
            );
            if super::wgc::supported() && i < 200 {
                if let Ok(wins) = CreatePopupMenu() {
                    if windows.is_empty() {
                        add(wins, 0, w.no_windows, false, false);
                    }
                    for (j, (h, title)) in windows.iter().take(PER_TV_WINDOWS).enumerate() {
                        let mut t: String = title.chars().take(60).collect();
                        if t.len() < title.len() {
                            t.push('…');
                        }
                        let here = on.is_some() && shown_window == Some(*h);
                        add(wins, ID_WINDOW + i * PER_TV_WINDOWS + j, &t, here, true);
                    }
                    let _ =
                        AppendMenuW(sub, MF_POPUP, wins.0 as usize, &HSTRING::from(w.one_window));
                }
            }
            add(
                sub,
                base + TV_SOUND_ONLY,
                w.sound_only,
                on.is_some_and(|o| o.2),
                true,
            );
            add(sub, base + TV_FILE, w.show_file, false, true);
            add(sub, base + TV_PRESENT, w.present, false, true);
            // While the screen is shown here: the page that counts this screen's refreshes, the TV's pattern on it.
            if on.is_some_and(|o| !o.2) {
                add(sub, base + TV_LATENCY, w.latency, lab_on, true);
            }
            // What the TV shows, whoever shows it, and its controls (PROTOCOL.md 4o).
            if let Some((text, buttons)) = show_rows.get(i).filter(|r| !r.1.is_empty()) {
                if i < SHOW_TVS {
                    if let Ok(ctl) = CreatePopupMenu() {
                        for (j, b) in buttons.iter().take(PER_SHOW).enumerate() {
                            add(
                                ctl,
                                ID_SHOW + i * PER_SHOW + j,
                                crate::show::label(b, ui_lang()),
                                false,
                                true,
                            );
                        }
                        let _ = AppendMenuW(
                            sub,
                            MF_POPUP,
                            ctl.0 as usize,
                            &HSTRING::from(crate::show::menu_text(text)),
                        );
                    }
                }
            }
            // This PC's own show here moves to another TV, next to its controls (PROTOCOL.md 4p): a file it
            // plays, or its screen or sound by Luch or by one of the TV's other ways.
            let key = crate::levels::key(&tv.to);
            let ways_here = luch_ways.get(i).map(Vec::as_slice).unwrap_or_default();
            let here = mine.as_ref().filter(|m| match &m.tv {
                None => m.to == tv.to,
                Some(id) => ways_here.iter().any(|d| &d.id == id),
            });
            if let Some((kind, window)) = own_kind(&key, here) {
                move_menu(sub, &key, kind, window, &dests);
            }
            separator(sub);
            add(sub, base + TV_LOUDER, w.louder, false, true);
            add(sub, base + TV_QUIETER, w.quieter, false, true);
            add(sub, base + TV_MUTE, w.mute, false, true);
            separator(sub);
            add(sub, base + TV_OFF, w.turn_off, false, true);
            if paired_ids.contains(&tv.id) {
                add(sub, base + TV_FORGET, w.forget, false, true);
            }
            // How this TV is reached: its way's icon on the row, what it can do on the right, the ways in a submenu
            // (Luch first, then the TV's other ways heard at its address).
            let way = crate::ways::way_of("luch", &tv.id).unwrap_or("luch");
            let mut ways = vec![(way, crate::ways::can(way))];
            for d in luch_ways
                .get(i)
                .into_iter()
                .flatten()
                .take(PER_TV - TV_WAY - 1)
            {
                ways.push((d.kind.way(), way_can(d)));
            }
            separator(sub);
            other_ways(sub, base + TV_WAY, &ways, way);
            let note = crate::ways::row_note(way, &crate::ways::can(way), None, ui_lang());
            // `&` as itself: a TV's name and the show's title are made up elsewhere.
            let name = crate::show::menu_text(&crate::levels::with_name(
                &tv.name,
                &crate::levels::board().row_text(&crate::levels::key(&tv.to), &own_id),
            ));
            let label = if on.is_some() {
                format!("● {name}\t{note}")
            } else {
                format!("{name}\t{note}")
            };
            let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(label));
            let shown = crate::icons::Row {
                way,
                showing: on.is_some(),
                ..Default::default()
            };
            row_icon(menu, &crate::icons::row(shown));
        }
        other_rows_menu(
            menu,
            &other_rows,
            showing_tv.as_deref(),
            mine.as_ref(),
            &dests,
        );
        for (i, (_, r)) in sleeping
            .iter()
            .enumerate()
            .take((ID_FORGET - ID_OFF) / PER_OFF)
        {
            let Ok(sub) = CreatePopupMenu() else { continue };
            let base = ID_OFF + i * PER_OFF;
            let ways = crate::wake::methods(r);
            add(sub, base + OFF_WAKE, w.turn_on, false, !ways.is_empty());
            let how = if ways.is_empty() {
                if r["model"]
                    .as_str()
                    .unwrap_or("")
                    .to_lowercase()
                    .contains("xgimi")
                {
                    w.no_way_xgimi.to_string()
                } else {
                    w.no_way.to_string()
                }
            } else {
                let names: Vec<&str> = ways
                    .iter()
                    .map(|m| if *m == "wol" { w.wol } else { w.ble })
                    .collect();
                format!("{} {}", w.by, names.join(" + "))
            };
            add(sub, 0, &how, false, false);
            separator(sub);
            add(sub, base + OFF_FORGET, w.forget_tv, false, true);
            let name = r["name"].as_str().unwrap_or("TV");
            // greyed in look only: a disabled popup would not open
            let _ = AppendMenuW(
                menu,
                MF_POPUP,
                sub.0 as usize,
                &HSTRING::from(format!("{name} · {}", w.off)),
            );
            let off = crate::icons::Row {
                way: "luch",
                asleep: true,
                ..Default::default()
            };
            row_icon(menu, &crate::icons::row(off));
        }
        separator(menu);
        if showing.is_some() {
            add(menu, ID_STOP, w.stop, false, true);
        }
        let group = shared()
            .lock()
            .unwrap()
            .session
            .as_ref()
            .is_some_and(|m| m.group);
        if group {
            add(menu, ID_CALIBRATE, w.calibrate, false, true);
        }
        add(menu, ID_SEARCH, w.search, false, true);
        add(menu, ID_ADD, w.add_tv, false, true);
        // Two TVs, or a TV and an AirPlay speaker, or two of those.
        let luch: Vec<std::net::IpAddr> = list.iter().map(|t| t.to.ip()).collect();
        let several = list.len() + airplay_speakers(&luch).len() >= 2;
        add(menu, ID_GROUP, w.several, false, several);
        let group = crate::icons::Row {
            group: true,
            ..Default::default()
        };
        row_icon(menu, &crate::icons::row(group));
        separator(menu);
        let (output, codec) = {
            let s = shared().lock().unwrap();
            (s.output, s.codec.clone())
        };
        let monitors = super::dda::outputs();
        if monitors.len() > 1 {
            if let Ok(sub) = CreatePopupMenu() {
                for (i, m) in monitors.iter().enumerate() {
                    add(sub, ID_OUTPUT + i, m, i as u32 == output, true);
                }
                let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(w.screen));
            }
        }
        if let Ok(sub) = CreatePopupMenu() {
            for (i, (c, label)) in CODECS
                .iter()
                .zip([w.codec_auto, "H.264", "HEVC", "AV1"])
                .enumerate()
            {
                add(sub, ID_CODEC + i, label, *c == codec, true);
            }
            let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(w.codec));
        }
        let (quality, kbps) = {
            let s = shared().lock().unwrap();
            (s.quality, s.kbps)
        };
        if let Ok(sub) = CreatePopupMenu() {
            for (i, (p, label)) in PRESETS.iter().zip(w.presets).enumerate() {
                add(sub, ID_QUALITY + i, label, *p == quality, true);
            }
            let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(w.quality));
        }
        if let Ok(sub) = CreatePopupMenu() {
            for (i, k) in BITRATES.iter().enumerate() {
                let label = match k {
                    0 => w.codec_auto.to_string(),
                    k => format!("{} Mbit/s", k / 1000),
                };
                add(sub, ID_BITRATE + i, &label, *k == kbps, true);
            }
            let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(w.bitrate));
        }
        add(menu, ID_SOUND, w.sound, sound, true);
        let format = shared().lock().unwrap().sound_format;
        if let Ok(sub) = CreatePopupMenu() {
            for (i, (c, label)) in crate::sound_format::Choice::ALL
                .iter()
                .zip(w.sound_formats)
                .enumerate()
            {
                add(sub, ID_SOUND_FORMAT + i, label, *c == format, true);
            }
            let _ = AppendMenuW(
                menu,
                MF_POPUP,
                sub.0 as usize,
                &HSTRING::from(w.sound_format),
            );
        }
        let at_start = shared().lock().unwrap().at_start;
        add(menu, ID_AT_START, w.at_start, at_start, true);
        let allow_input = shared().lock().unwrap().allow_input;
        add(menu, ID_INPUT, w.allow_input, allow_input, true);
        add(menu, ID_WATCH, w.watch, watch, true);
        let miracast = shared().lock().unwrap().miracast_search;
        add(menu, ID_MIRACAST_SEARCH, w.miracast_search, miracast, true);
        // This PC cannot search over Wi-Fi Direct: why, under the setting.
        if let Some(why) = super::p2p::cannot().filter(|_| miracast) {
            add(
                menu,
                0,
                &format!("{}: {why}", w.no_wifi_direct),
                false,
                false,
            );
        }
        add(
            menu,
            ID_RECEIVE,
            w.receive,
            shared().lock().unwrap().receive,
            true,
        );
        add(
            menu,
            ID_RECEIVE_PCM,
            w.receive_pcm,
            shared().lock().unwrap().receive_pcm,
            true,
        );
        let web_browsers = web_menu(menu);
        // Installed for everyone with Windows starting it for all: shown, not changed from here.
        let for_all = autostart_for_all();
        add(
            menu,
            ID_AUTOSTART,
            w.autostart,
            for_all || autostart(),
            !for_all,
        );
        add(menu, ID_EXPLORER, w.explorer, false, !list.is_empty());
        let paired = paired_list();
        if !paired.is_empty() {
            if let Ok(sub) = CreatePopupMenu() {
                for (i, (_, name)) in paired.iter().enumerate() {
                    add(sub, ID_FORGET + i, name, false, true);
                }
                let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(w.forget));
            }
            // What each paired TV is answered when it asks for this screen (PROTOCOL.md 4n).
            if let (Ok(sub), Ok(dir)) = (CreatePopupMenu(), crate::pair::config_dir()) {
                for (i, (id, name)) in paired.iter().take(ASK_SHOWN).enumerate() {
                    let Ok(tv) = CreatePopupMenu() else { continue };
                    let (now, always) = crate::ask::setting(&dir, id);
                    for (k, (s, label)) in super::screen_ask::choices(always).iter().enumerate() {
                        add(tv, ID_ASK + i * PER_ASK + k, label, *s == now, true);
                    }
                    let _ =
                        AppendMenuW(sub, MF_POPUP, tv.0 as usize, &HSTRING::from(name.as_str()));
                }
                let _ = AppendMenuW(
                    menu,
                    MF_POPUP,
                    sub.0 as usize,
                    &HSTRING::from(super::screen_ask::words().menu),
                );
            }
        }
        let kept = super::reports_dir()
            .map(|d| crate::reports::list(&d))
            .unwrap_or_default();
        if let Ok(sub) = CreatePopupMenu() {
            add(sub, ID_REPORTS_CHECK, w.reports_check, false, true);
            add(sub, ID_REPORTS_LOG, w.reports_log, false, true);
            separator(sub);
            if kept.is_empty() {
                add(sub, 0, w.reports_none, false, false);
            }
            for (i, r) in kept.iter().take(REPORTS_SHOWN).enumerate() {
                add(sub, ID_REPORT + i, &crate::reports::summary(r), false, true);
            }
            separator(sub);
            add(sub, ID_REPORTS_FOLDER, w.reports_folder, false, true);
            let label = if kept.is_empty() {
                w.reports.to_string()
            } else {
                format!("{} ({})", w.reports, kept.len())
            };
            let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(label));
        }
        add(
            menu,
            ID_REPORT_PROBLEM,
            super::report_form::words().menu,
            false,
            true,
        );
        add(menu, ID_UPDATE_CHECK, w.update_check, false, true);
        let auto_update = shared().lock().unwrap().auto_update;
        add(menu, ID_UPDATE_AUTO, w.update_auto, auto_update, true);
        if crate::crash::available() {
            add(
                menu,
                ID_AUTO_REPORTS,
                w.auto_reports,
                crate::crash::enabled(),
                true,
            );
        }
        separator(menu);
        add(menu, ID_QUIT, w.quit, false, true);

        let mut at = POINT::default();
        let _ = GetCursorPos(&mut at);
        // The menu closes when clicked elsewhere only if our window is in front (a documented quirk).
        let _ = SetForegroundWindow(hwnd());
        // While the menu is open, Miracast TVs are looked for over Wi-Fi Direct (win/p2p.rs); they are in the next one.
        super::p2p::menu(true);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            at.x,
            at.y,
            None,
            hwnd(),
            None,
        );
        super::p2p::menu(false);
        let _ = PostMessageW(Some(hwnd()), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        if let Some(b) = (cmd.0 as usize)
            .checked_sub(ID_WEB_BROWSER)
            .and_then(|i| web_browsers.get(i))
        {
            start_web_session(b.clone());
            return;
        }
        let cmd_id = cmd.0 as usize;
        if (ID_ASK..ID_ASK + ASK_SHOWN * PER_ASK).contains(&cmd_id) {
            let (i, k) = ((cmd_id - ID_ASK) / PER_ASK, (cmd_id - ID_ASK) % PER_ASK);
            if let (Some((id, _)), Ok(dir)) = (paired_list().get(i), crate::pair::config_dir()) {
                let (_, always) = crate::ask::setting(&dir, id);
                if let Some((s, _)) = super::screen_ask::choices(always).get(k) {
                    let _ = crate::ask::choose(&dir, id, *s);
                }
            }
            return;
        }
        if (ID_MOVE..ID_MOVE + MOVE_MAX).contains(&cmd_id) {
            let m = moves().lock().unwrap().get(cmd_id - ID_MOVE).cloned();
            if let Some(m) = m {
                move_show(m);
            }
            return;
        }
        if cmd_id >= ID_SHOW {
            let (i, j) = ((cmd_id - ID_SHOW) / PER_SHOW, (cmd_id - ID_SHOW) % PER_SHOW);
            if let (Some(tv), Some(b)) = (list.get(i), show_rows.get(i).and_then(|r| r.1.get(j))) {
                show_button(tv.clone(), b.clone());
            }
            return;
        }
        if (ID_OTHER..ID_WINDOW).contains(&cmd_id) {
            other_command(cmd_id - ID_OTHER, &other_rows);
            return;
        }
        // "Other ways…" of a Luch row: Luch itself is its "Show Screen", another way mirrors over that way.
        if (ID_TV..ID_OFF).contains(&cmd_id) && (cmd_id - ID_TV) % PER_TV >= TV_WAY {
            let (i, j) = (
                (cmd_id - ID_TV) / PER_TV,
                (cmd_id - ID_TV) % PER_TV - TV_WAY,
            );
            match (j, list.get(i)) {
                (0, Some(tv)) => start_session(tv.clone(), false, None),
                (j, Some(_)) => {
                    if let Some(d) = luch_ways.get(i).and_then(|w| w.get(j - 1)) {
                        start_other(d.clone(), false);
                    }
                }
                _ => {}
            }
            return;
        }
        run_command(
            cmd.0 as usize,
            &list,
            &sleeping,
            showing.map(|(_, to, only)| (to, only)),
            &windows,
        );
    }
}

// ---- moving this PC's show to another TV (PROTOCOL.md 4p) ------------------------------------------------------

/// A TV a show may move to: a Luch TV (with its other ways at its address) or a row of TVs without Luch.
#[derive(Clone)]
enum Dest {
    Luch(Tv, Vec<crate::tvs::Device>),
    Other(Vec<crate::tvs::Device>),
}

impl Dest {
    /// Its row's key, as its own shows are kept under (`handover::shows`).
    fn key(&self) -> String {
        match self {
            Dest::Luch(tv, _) => crate::levels::key(&tv.to),
            Dest::Other(row) => row.first().map(|d| d.id.clone()).unwrap_or_default(),
        }
    }

    fn name(&self) -> String {
        match self {
            Dest::Luch(tv, _) => tv.name.clone(),
            Dest::Other(row) => row.first().map(|d| d.name.clone()).unwrap_or_default(),
        }
    }

    fn devices(&self) -> &[crate::tvs::Device] {
        match self {
            Dest::Luch(_, ds) | Dest::Other(ds) => ds,
        }
    }

    /// As luch-proto's rule takes it for a `kind` show: its ways, Luch first, without a device that cannot take
    /// the kind (a speaker's Cast or AirPlay for a video or a screen). What a Luch TV plays is not known here
    /// (`modes`), so it is taken as able.
    fn tv(&self, kind: &str) -> crate::handover::Tv {
        let luch = matches!(self, Dest::Luch(..)).then(|| "luch".to_string());
        crate::handover::Tv {
            id: self.key(),
            name: self.name(),
            ways: luch
                .into_iter()
                .chain(
                    self.devices()
                        .iter()
                        .filter(|d| crate::tvs::Entry::from(*d).can.contains(&kind))
                        // Over Wi-Fi Direct only Windows' Connect panel shows: no show moves there.
                        .filter(|d| !matches!(d.control, crate::tvs::Control::WifiDirect { .. }))
                        .map(|d| d.kind.way().to_string()),
                )
                .collect(),
            modes: None,
        }
    }

    /// Its device of `way` that takes a `kind` show.
    fn device(&self, way: &str, kind: &str) -> Option<crate::tvs::Device> {
        self.devices()
            .iter()
            .find(|d| {
                d.kind.way() == way
                    && crate::tvs::Entry::from(*d).can.contains(&kind)
                    && !matches!(d.control, crate::tvs::Control::WifiDirect { .. })
            })
            .cloned()
    }
}

/// One item under Move to: this PC's show of `kind` on row `from`, to `to`.
#[derive(Clone)]
struct MoveItem {
    from: String,
    kind: &'static str,
    /// The one window a screen shows: the new TV shows the same (every way captures by WinSource).
    window: Option<isize>,
    to: Dest,
}

/// The items under Move to of the menu last shown, by their place from ID_MOVE.
fn moves() -> &'static Mutex<Vec<MoveItem>> {
    static MOVES: Mutex<Vec<MoveItem>> = Mutex::new(Vec::new());
    &MOVES
}

/// What of this PC's own moves from row `key`: a file it plays there, else its screen or its sound (`mine`,
/// when this PC's session is there), with the one window it shows.
fn own_kind(key: &str, mine: Option<&Mine>) -> Option<(&'static str, Option<isize>)> {
    crate::handover::shows()
        .own(key)
        .map(|(o, _, _)| (o.kind, None))
        .or(mine.map(|m| (if m.sound_only { "audio" } else { "mirror" }, m.window)))
}

/// This PC's own session, as a move takes it: a TV's (by Luch at `to`, or by another way, `tv`), its sound
/// alone or one window. A group's or a browser's is no one TV's show and does not move.
struct Mine {
    to: SocketAddr,
    tv: Option<String>,
    sound_only: bool,
    window: Option<isize>,
}

fn mine_now() -> Option<Mine> {
    let s = shared().lock().unwrap();
    s.session
        .as_ref()
        .filter(|m| !m.group && m.web.is_none())
        .map(|m| Mine {
            to: m.to,
            tv: m.tv.clone(),
            sound_only: m.sound_only,
            window: m.window,
        })
}

/// "Move to ▸" in a row's submenu `sub`: every other TV, greyed out with the reason when none of its ways takes
/// a `kind` show.
fn move_menu(sub: HMENU, from: &str, kind: &'static str, window: Option<isize>, dests: &[Dest]) {
    let tvs: Vec<crate::handover::Tv> = dests.iter().map(|d| d.tv(kind)).collect();
    let items = crate::handover::targets(kind, from, &tvs, &crate::handover::MIRRORS);
    if items.is_empty() {
        return;
    }
    // SAFETY: a submenu of ours, appended to `sub`, which destroys it with itself.
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let mut all = moves().lock().unwrap();
        for it in &items {
            let Some(d) = dests.iter().find(|d| d.key() == it.id) else {
                continue;
            };
            if all.len() >= MOVE_MAX {
                break;
            }
            let label = crate::show::menu_text(&crate::handover::item_label(it, ui_lang()));
            add(m, ID_MOVE + all.len(), &label, false, it.enabled);
            all.push(MoveItem {
                from: from.into(),
                kind,
                window,
                to: d.clone(),
            });
        }
        separator(sub);
        let _ = AppendMenuW(
            sub,
            MF_POPUP,
            m.0 as usize,
            &HSTRING::from(crate::handover::move_to(ui_lang())),
        );
    }
}

/// A move picked in the menu. A screen or a sound: the new session alongside the old one until the new TV takes it
/// (`begin`). A file: `move_media`.
fn move_show(m: MoveItem) {
    if m.kind == "media" {
        std::thread::spawn(move || move_media(m));
        return;
    }
    let sound_only = m.kind == "audio";
    let way = crate::handover::way_for(m.kind, &m.to.tv(m.kind), &crate::handover::MIRRORS);
    let start: Box<dyn FnOnce(Moving)> = match (&m.to, way.as_deref()) {
        (Dest::Luch(tv, _), Some("luch")) => {
            let (tv, window) = (tv.clone(), m.window);
            Box::new(move |mv| start_session_as(tv, sound_only, window, None, Some(mv)))
        }
        (_, Some(way)) => match m.to.device(way, m.kind) {
            Some(d) => {
                let window = m.window;
                Box::new(move |mv| start_other_as(d, sound_only, window, Some(mv)))
            }
            None => return,
        },
        _ => return,
    };
    match moving_from() {
        Some(mv) => start(mv),
        None => note(
            &m.to.name(),
            crate::handover::moving_already(ui_lang()),
            true,
        ),
    }
}

/// The rows a file is being moved from or to: one move each at a time.
struct Claim([String; 2]);

impl Claim {
    /// Both rows of a move, taken together; None while either is in another move.
    fn take(from: &str, to: &str) -> Option<Claim> {
        let mut all = Claim::rows().lock().unwrap();
        if all.iter().any(|r| r == from || r == to) {
            return None;
        }
        all.extend([from.to_string(), to.to_string()]);
        Some(Claim([from.into(), to.into()]))
    }

    fn rows() -> &'static Mutex<Vec<String>> {
        static MOVING: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
        MOVING.get_or_init(Mutex::default)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        Claim::rows()
            .lock()
            .unwrap()
            .retain(|r| !self.0.contains(r));
    }
}

/// A file this PC plays moved to another TV (PROTOCOL.md 4p): started there at the place the old show has when
/// the new TV is sent it, with its speed and tracks; the old TV stopped once it plays; on a failure the old one
/// plays on. The new row's show is its own only once it plays there. The person reads how it went at once.
fn move_media(m: MoveItem) {
    let shows = crate::handover::shows();
    let (key, name) = (m.to.key(), m.to.name());
    let Some(_claim) = Claim::take(&m.from, &key) else {
        note(&name, crate::handover::moving_already(ui_lang()), true);
        return;
    };
    let Some((own, _, _)) = shows.own(&m.from) else {
        return;
    };
    let Some(way) = crate::handover::way_for("media", &m.to.tv("media"), &crate::handover::MIRRORS)
    else {
        return;
    };
    let (from, w) = (m.from.clone(), way.clone());
    let plan: crate::handover::PlanNow = Arc::new(move || {
        shows
            .own(&from)
            .map(|(_, state, elapsed)| crate::handover::plan(&state, &w, elapsed))
            .unwrap_or_default()
    });
    let (from, show, by_player) = (m.from.clone(), own.stop.clone(), own.way != "luch");
    let mut old = crate::handover::KeptOld {
        key: m.from.clone(),
        show: own.stop.clone(),
        stop: Box::new(move || {
            if by_player {
                if let Some(p) = player() {
                    let _ = p.stop(&from);
                }
            } else {
                show.store(true, Ordering::Relaxed);
            }
        }),
    };
    let flag = shows.coming(&key, "media", &own.files, &way, &name);
    // Until it has moved, what the new TV says is the move's to say.
    let moved = Arc::new(AtomicBool::new(false));
    let mut over = |r: &crate::handover::Moved| {
        moved.store(r.ok, Ordering::Relaxed);
        if r.ok {
            shows.settled(&key, &flag);
        } else {
            shows.ended(&key, &flag);
        }
        let title = if r.ok { name.as_str() } else { words().failed };
        note(title, &crate::handover::said(&r.words, ui_lang()), !r.ok);
    };
    match (&m.to, way.as_str()) {
        (Dest::Luch(tv, _), "luch") => {
            let target = crate::control::Target {
                to: tv.to,
                tls_port: tv.tls_port,
                id: tv.id.clone(),
                name: tv.name.clone(),
            };
            let mut new = crate::handover::LuchNew::new(
                target,
                own.files.clone(),
                &super::sender_id(),
                &super::host_name(),
                flag.clone(),
            );
            new.ui = Some(Box::new(TrayUi::new()));
            let (k, f) = (key.clone(), flag.clone());
            new.heard = Arc::new(move |v| shows.heard(&k, &f, v));
            let (k, f, mv, tv_name) = (key.clone(), flag.clone(), moved.clone(), tv.name.clone());
            let casting = Casting::start();
            new.ended = Some(Box::new(move |r| {
                let _casting = casting;
                shows.ended(&k, &f);
                match r {
                    Err(e) if mv.load(Ordering::Relaxed) => show_failed("cast", &tv_name, &e),
                    _ => {}
                }
            }));
            crate::handover::run(
                &own.tv,
                &name,
                plan,
                &mut new,
                &mut old,
                crate::handover::TIMEOUT,
                &mut over,
            );
        }
        (_, way) => {
            let (Some(p), Some(d)) = (player(), m.to.device(way, "media")) else {
                shows.ended(&key, &flag);
                return;
            };
            let (told, k, f, mv) = (
                other_tell(name.clone()),
                key.clone(),
                flag.clone(),
                moved.clone(),
            );
            let tell = Arc::new(move |v: serde_json::Value| {
                shows.heard(&k, &f, &v);
                if mv.load(Ordering::Relaxed) {
                    told(v);
                }
            });
            let mut new = crate::handover::PlayerNew::new(p, &key, d, own.files.clone(), tell);
            crate::handover::run(
                &own.tv,
                &name,
                plan,
                &mut new,
                &mut old,
                crate::handover::TIMEOUT,
                &mut over,
            );
        }
    }
}

/// A control of what a Luch TV shows (PROTOCOL.md 4o), pressed in its menu, on a thread of its own: this PC's own
/// show on its session, any other on a quiet connection of its own as a paired device. Silence is a yes (the TV's
/// next show_state says what it did); a refusal is said in a notification.
fn show_button(tv: Tv, b: crate::show::Button) {
    std::thread::spawn(move || {
        let r = crate::pair::config_dir()
            .map_err(|e| e.to_string())
            .and_then(|dir| {
                let me = (super::sender_id(), super::host_name());
                crate::show::press(&dir, tv.to, tv.tls_port, &tv.id, (&me.0, &me.1), &b)
            });
        if let Err(e) = r {
            note(
                &tv.name,
                &format!("{}: {e}", crate::show::label(&b, ui_lang())),
                true,
            );
        }
    });
}

/// One command to a TV (volume, sleep) on a thread of its own; its answer said in a notification.
fn tv_command(tv: Tv, msg: serde_json::Value) {
    std::thread::spawn(move || {
        let w = words();
        let target = crate::control::Target {
            to: tv.to,
            tls_port: tv.tls_port,
            id: tv.id.clone(),
            name: tv.name.clone(),
        };
        let answers: &[&str] = if msg["t"] == "sleep" {
            &["sleeping"]
        } else {
            &["volume"]
        };
        let id = super::sender_id();
        match crate::control::command(
            &target,
            None,
            &id,
            &super::host_name(),
            &msg,
            answers,
            &mut TrayUi::new(),
        ) {
            Ok(v) if v["t"] == "sleeping" => note(&tv.name, w.turned_off, false),
            Ok(v) => {
                crate::levels::board().update(&crate::levels::key(&tv.to), |l| l.apply(&v));
                let level = v["level"].as_u64().unwrap_or(0);
                let muted = v["muted"].as_bool().unwrap_or(false);
                note(
                    &tv.name,
                    &format!("{}: {level}%{}", w.volume, if muted { w.muted } else { "" }),
                    false,
                )
            }
            Err(e) => note(w.failed, &format!("{}: {e}", tv.name), true),
        }
    });
}

/// "Add TV by Address or Link…": an address (or host:port) typed, or the link of the QR code Luch shows on the TV
/// (taken from the clipboard when one is there); the TV asked who it is and kept with the TVs added for Explorer's
/// menu, so it is listed even where mDNS does not reach.
fn add_tv() {
    let w = words();
    let clip = clipboard_text()
        .map(|t| t.trim().to_string())
        .filter(|t| t.starts_with(crate::link::PREFIX))
        .unwrap_or_default();
    let Some(typed) = super::code::ask_line(w.add_title, w.add_text, 512, &clip) else {
        return;
    };
    if typed.trim().is_empty() {
        return;
    }
    match super::add_tv(&typed) {
        Ok((name, remark)) => {
            note(&name, w.added, false);
            if let Some(r) = remark {
                note(&name, &r, true);
            }
            let (lock, cv) = search_now();
            *lock.lock().unwrap() = true;
            cv.notify_one();
        }
        Err(e) => note(w.failed, &e, true),
    }
}

/// The clipboard's text, if it holds some.
fn clipboard_text() -> Option<String> {
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalUnlock};
    use windows::Win32::System::Ole::CF_UNICODETEXT;
    // SAFETY: the clipboard opened and closed here; the text read within GlobalLock's lifetime, up to its NUL and at
    // most 4096 characters.
    unsafe {
        OpenClipboard(None).ok()?;
        let out = (|| {
            let h = GetClipboardData(CF_UNICODETEXT.0 as u32).ok()?;
            let g = windows::Win32::Foundation::HGLOBAL(h.0);
            let p = GlobalLock(g) as *const u16;
            if p.is_null() {
                return None;
            }
            let mut n = 0;
            while n < 4096 && *p.add(n) != 0 {
                n += 1;
            }
            let text = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
            let _ = GlobalUnlock(g);
            Some(text)
        })();
        let _ = CloseClipboard();
        out
    }
}

/// "Show File…": photos, a video, a sound or a PDF picked here, shown on `tv` as from Explorer's menu.
/// The files chosen in Windows' Open window, several at once; None when it was cancelled.
fn pick_files(title: &str, kind: &str, patterns: &str) -> Option<Vec<std::path::PathBuf>> {
    pick_files_for(hwnd(), title, kind, patterns)
}

/// [`pick_files`] over the window `owner`.
pub(super) fn pick_files_for(
    owner: HWND,
    title: &str,
    kind: &str,
    patterns: &str,
) -> Option<Vec<std::path::PathBuf>> {
    use windows::Win32::UI::Controls::Dialogs::{
        GetOpenFileNameW, OFN_ALLOWMULTISELECT, OFN_EXPLORER, OFN_FILEMUSTEXIST, OPENFILENAMEW,
    };
    let mut buf = vec![0u16; 32 * 1024];
    let filter: Vec<u16> = format!("{kind}\0{patterns}\0*.*\0*.*\0\0")
        .encode_utf16()
        .collect();
    let title = HSTRING::from(title);
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: owner,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        lpstrFile: windows::core::PWSTR(buf.as_mut_ptr()),
        nMaxFile: buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_EXPLORER | OFN_ALLOWMULTISELECT | OFN_FILEMUSTEXIST,
        ..Default::default()
    };
    // SAFETY: every pointer in `ofn` points into buffers that live through the call.
    if !unsafe { GetOpenFileNameW(&mut ofn) }.as_bool() {
        return None;
    }
    let parts: Vec<String> = buf
        .split(|&c| c == 0)
        .take_while(|p| !p.is_empty())
        .map(String::from_utf16_lossy)
        .collect();
    match parts.as_slice() {
        [one] => Some(vec![one.into()]),
        [dir, names @ ..] => Some(
            names
                .iter()
                .map(|n| std::path::Path::new(dir).join(n))
                .collect(),
        ),
        [] => None,
    }
}

/// Present…: a PDF or photos as slides on `tv`, the presenter view in the browser here.
fn present_files(tv: Tv) {
    let w = words();
    let Some(files) = pick_files(
        &format!("{} {}", w.present.trim_end_matches('…'), tv.name),
        w.present_filter,
        "*.pdf;*.jpg;*.jpeg;*.png;*.webp;*.heic;*.gif",
    ) else {
        return;
    };
    std::thread::spawn(move || {
        let target = crate::control::Target {
            to: tv.to,
            tls_port: tv.tls_port,
            id: tv.id.clone(),
            name: tv.name.clone(),
        };
        let _casting = Casting::start();
        let stop = Arc::new(AtomicBool::new(QUITTING.load(Ordering::Relaxed)));
        if let Err(e) = super::present::run(&target, None, &files, &mut TrayUi::new(), stop) {
            show_failed("present", &tv.name, &e.to_string());
        }
    });
}

fn show_files(tv: Tv) {
    let w = words();
    let Some(files) = pick_files(
        &format!("{} {}", w.show_file, tv.name),
        w.show_file,
        "*.jpg;*.jpeg;*.png;*.webp;*.heic;*.gif;*.mp4;*.mkv;*.webm;*.mov;*.avi;*.flv;*.wmv;*.asf;*.mpg;*.mpeg;*.vob;*.mp3;*.m4a;*.flac;*.ogg;*.wav;*.opus;*.pdf",
    ) else {
        return;
    };
    std::thread::spawn(move || {
        let _casting = Casting::start();
        let target = crate::control::Target {
            to: tv.to,
            tls_port: tv.tls_port,
            id: tv.id.clone(),
            name: tv.name.clone(),
        };
        let id = super::sender_id();
        // A video or a sound is kept, to be moved to another TV (PROTOCOL.md 4p): a move ends it by its flag.
        let (shows, key) = (crate::handover::shows(), crate::levels::key(&tv.to));
        let flag = crate::handover::kind_of(&files)
            .map(|k| shows.keep(&key, k, &files, "luch", &tv.name, &serde_json::json!({})))
            .unwrap_or_default();
        // The show's own asks (the TV's Allow, its person to open it): the mark's `!` until answered or the cast ends.
        let mut show = TrayUi::new();
        let r = crate::cast::run_media(
            &target,
            None,
            &files,
            &|| serde_json::json!({}),
            &id,
            &super::host_name(),
            &mut TrayUi::new(),
            &mut |step| match step {
                crate::cast::Step::WaitingForAllow => {
                    show.0.asking_on_tv();
                    note(&tv.name, words().allow, false)
                }
                crate::cast::Step::NotShown(_) => {
                    show.0.not_shown();
                    note(&tv.name, crate::tvs::words::get(ui_lang()).not_shown, true)
                }
                crate::cast::Step::Showing(_) => {
                    show.0.answered();
                    show.0.shown();
                    note("", "", false)
                }
            },
            &mut |h| {
                if let crate::cast::Heard::Line(v) = h {
                    shows.heard(&key, &flag, v);
                }
            },
            &flag,
        );
        shows.ended(&key, &flag);
        drop(show);
        if let Err(e) = r {
            show_failed("cast", &tv.name, &e);
        }
    });
}

/// The receivers this PC paired with: (id, name).
fn paired_list() -> Vec<(String, String)> {
    let Ok(dir) = crate::pair::config_dir() else {
        return Vec::new();
    };
    let mut all: Vec<(String, String)> = crate::pair::pinned(&dir)
        .into_iter()
        .map(|(id, v)| (id, v["name"].as_str().unwrap_or("TV").to_string()))
        .collect();
    all.sort_by_key(|p| p.1.to_lowercase());
    all
}

fn run_command(
    cmd: usize,
    list: &[Tv],
    sleeping: &[(String, serde_json::Value)],
    showing: Option<(SocketAddr, bool)>,
    windows: &[(isize, String)],
) {
    let w = words();
    match cmd {
        0 => {}
        id if id >= ID_WINDOW => {
            let (i, j) = (
                (id - ID_WINDOW) / PER_TV_WINDOWS,
                (id - ID_WINDOW) % PER_TV_WINDOWS,
            );
            if let (Some(tv), Some((h, _))) = (list.get(i), windows.get(j)) {
                start_session(tv.clone(), false, Some(*h));
            }
        }
        ID_STOP => {
            std::thread::spawn(stop_session);
        }
        ID_CALIBRATE => {
            if let Some(m) = &shared().lock().unwrap().session {
                m.signals.calibrate.store(true, Ordering::Relaxed);
            }
        }
        ID_SEARCH => {
            let (lock, cv) = search_now();
            *lock.lock().unwrap() = true;
            cv.notify_one();
            // Miracast TVs over Wi-Fi Direct too: a burst now, though the menu has closed.
            if miracast_search_on() {
                super::p2p::asked();
            }
        }
        ID_MIRACAST_SEARCH => {
            let mut s = shared().lock().unwrap();
            s.miracast_search = !s.miracast_search;
            drop(s);
            save_settings();
        }
        ID_WATCH => {
            let mut s = shared().lock().unwrap();
            s.watch_device = !s.watch_device;
            drop(s);
            save_settings();
        }
        ID_SOUND => {
            let mut s = shared().lock().unwrap();
            s.no_sound = !s.no_sound;
            drop(s);
            save_settings();
        }
        ID_AUTOSTART => set_autostart(!autostart()),
        ID_UPDATE => update_clicked(),
        ID_UPDATE_CHECK => {
            std::thread::spawn(|| check_update(true));
        }
        ID_UPDATE_AUTO => {
            let mut s = shared().lock().unwrap();
            s.auto_update = !s.auto_update;
            drop(s);
            save_settings();
        }
        ID_AUTO_REPORTS => {
            if let Err(e) = crate::crash::set_enabled(!crate::crash::enabled()) {
                note(w.failed, &e.to_string(), true);
            }
        }
        ID_REPORTS_CHECK => {
            let tvs: Vec<crate::control::Target> = list
                .iter()
                .filter(|t| !t.id.is_empty())
                .map(|t| crate::control::Target {
                    to: t.to,
                    tls_port: t.tls_port,
                    id: t.id.clone(),
                    name: t.name.clone(),
                })
                .collect();
            std::thread::spawn(move || {
                let w = words();
                match super::fetch_reports(&tvs) {
                    Ok((new, errors)) => {
                        if let Some(e) = errors.first() {
                            note(w.failed, e, true);
                        }
                        if new > 0 {
                            note(w.reports_new, &new.to_string(), false);
                            if let Some(dir) = super::reports_dir() {
                                if let Some(r) = crate::reports::list(&dir).first() {
                                    if let Ok(p) = crate::reports::write_text(&dir, r) {
                                        super::open_path(&p);
                                    }
                                }
                            }
                        } else if errors.is_empty() {
                            note(w.reports, w.reports_none, false);
                        }
                    }
                    Err(e) => note(w.reports, &e, true),
                }
            });
        }
        ID_REPORTS_LOG => {
            let tvs: Vec<crate::control::Target> = list
                .iter()
                .filter(|t| !t.id.is_empty())
                .map(|t| crate::control::Target {
                    to: t.to,
                    tls_port: t.tls_port,
                    id: t.id.clone(),
                    name: t.name.clone(),
                })
                .collect();
            std::thread::spawn(move || {
                let w = words();
                match super::fetch_logs(&tvs, true) {
                    Ok((files, errors)) => {
                        if let Some(e) = errors.first() {
                            note(w.failed, e, true);
                        }
                        for f in &files {
                            super::open_path(f);
                        }
                    }
                    Err(e) => note(w.reports, &e, true),
                }
            });
        }
        ID_REPORT_PROBLEM => super::report_form::open(None),
        ID_REPORTS_FOLDER => {
            if let Some(d) = super::reports_dir() {
                let _ = std::fs::create_dir_all(&d);
                super::open_path(&d);
            }
        }
        id if (ID_REPORT..ID_REPORT + REPORTS_SHOWN).contains(&id) => {
            if let Some(dir) = super::reports_dir() {
                if let Some(r) = crate::reports::list(&dir).get(id - ID_REPORT) {
                    match crate::reports::write_text(&dir, r) {
                        Ok(p) => super::open_path(&p),
                        Err(e) => balloon(w.failed, &e.to_string(), true),
                    }
                }
            }
        }
        ID_INPUT => {
            let mut s = shared().lock().unwrap();
            s.allow_input = !s.allow_input;
            // A session that runs follows at once: control granted, or taken back.
            if let Some(m) = &s.session {
                m.signals
                    .allow_input
                    .store(s.allow_input, Ordering::Relaxed);
            }
            drop(s);
            save_settings();
        }
        ID_AT_START => {
            let mut s = shared().lock().unwrap();
            s.at_start = !s.at_start;
            drop(s);
            save_settings();
        }
        ID_ADD => {
            std::thread::spawn(add_tv);
        }
        ID_GROUP => start_group(list.to_vec()),
        id if (ID_OUTPUT..ID_OUTPUT + 16).contains(&id) => {
            shared().lock().unwrap().output = (id - ID_OUTPUT) as u32;
            save_settings();
        }
        id if (ID_CODEC..ID_CODEC + CODECS.len()).contains(&id) => {
            shared().lock().unwrap().codec = CODECS[id - ID_CODEC].to_string();
            save_settings();
        }
        id if (ID_QUALITY..ID_QUALITY + PRESETS.len()).contains(&id) => {
            shared().lock().unwrap().quality = PRESETS[id - ID_QUALITY];
            save_settings();
        }
        id if (ID_SOUND_FORMAT..ID_SOUND_FORMAT + 3).contains(&id) => {
            shared().lock().unwrap().sound_format =
                crate::sound_format::Choice::ALL[id - ID_SOUND_FORMAT];
            save_settings();
        }
        id if (ID_BITRATE..ID_BITRATE + BITRATES.len()).contains(&id) => {
            shared().lock().unwrap().kbps = BITRATES[id - ID_BITRATE];
            save_settings();
        }
        ID_EXPLORER => {
            let mut names = Vec::new();
            let mut error = None;
            for tv in list {
                match super::shell::install(Some(shell::Receiver {
                    name: tv.name.clone(),
                    to: tv.to,
                })) {
                    Ok(_) => names.push(tv.name.clone()),
                    Err(e) => error = Some(e),
                }
            }
            match error {
                Some(e) => {
                    crate::crash::error("explorer", &e);
                    balloon(w.failed, &e, true)
                }
                None => balloon(
                    "Luch",
                    &format!("{}: {}", w.explorer_done, names.join(", ")),
                    false,
                ),
            }
        }
        ID_RECEIVE => {
            let on = {
                let mut s = shared().lock().unwrap();
                s.receive = !s.receive;
                s.receive
            };
            save_settings();
            std::thread::spawn(move || set_receiving(on));
        }
        ID_RECEIVE_PCM => {
            let on = {
                let mut s = shared().lock().unwrap();
                s.receive_pcm = !s.receive_pcm;
                s.receive
            };
            save_settings();
            // A running receiver starts again: its welcome lists the formats in the new order.
            if on {
                std::thread::spawn(|| {
                    set_receiving(false);
                    set_receiving(true);
                });
            }
        }
        ID_WEB => {
            let on = {
                let mut s = shared().lock().unwrap();
                s.web = !s.web;
                s.web
            };
            save_settings();
            std::thread::spawn(move || set_web(on));
        }
        ID_WEB_COPY => {
            if let Some(url) = web_address() {
                super::web::copy(&url);
            }
        }
        ID_WEB_QR => {
            if let Some(url) = web_address() {
                super::web::show_qr(&url);
            }
        }
        id if (ID_WEB_FORGET..ID_WEB_FORGET + WEB_SHOWN).contains(&id) => {
            if let Ok(dir) = crate::pair::config_dir() {
                if let Some(b) = crate::web::auth::list(&dir).get(id - ID_WEB_FORGET) {
                    let _ = crate::web::auth::forget(&dir, b["id"].as_str().unwrap_or(""));
                }
            }
        }
        ID_QUIT => {
            QUITTING.store(true, Ordering::Relaxed);
            stop_session();
            set_receiving(false);
            set_web(false);
            // SAFETY: our own window, on its thread.
            let _ = unsafe { DestroyWindow(hwnd()) };
        }
        id if id >= ID_FORGET => {
            if let (Some((rid, name)), Ok(dir)) =
                (paired_list().get(id - ID_FORGET), crate::pair::config_dir())
            {
                let _ = crate::pair::forget(&dir, rid);
                balloon(name, w.forgotten, false);
            }
        }
        id if (ID_OFF..ID_FORGET).contains(&id) => {
            let Some((tv_id, r)) = sleeping.get((id - ID_OFF) / PER_OFF) else {
                return;
            };
            let name = r["name"].as_str().unwrap_or("TV").to_string();
            match (id - ID_OFF) % PER_OFF {
                OFF_WAKE => wake_tv(tv_id.clone(), name),
                OFF_FORGET => {
                    if let Some(f) = super::wake::known_file() {
                        let mut all = crate::wake::load(&f);
                        all.remove(tv_id);
                        let _ = crate::wake::save(&f, &all);
                    }
                }
                _ => {}
            }
        }
        id if (ID_TV..ID_OFF).contains(&id) => {
            let Some(tv) = list.get((id - ID_TV) / PER_TV) else {
                return;
            };
            let this = showing.filter(|(to, _)| *to == tv.to);
            match (id - ID_TV) % PER_TV {
                TV_SHOW if this.is_some_and(|t| !t.1) => {
                    std::thread::spawn(stop_session);
                }
                TV_SHOW => start_session(tv.clone(), false, None),
                TV_SOUND_ONLY if this.is_some_and(|t| t.1) => {
                    std::thread::spawn(stop_session);
                }
                TV_SOUND_ONLY => start_session(tv.clone(), true, None),
                TV_LOUDER => tv_command(tv.clone(), serde_json::json!({"t": "volume", "step": 1})),
                TV_QUIETER => {
                    tv_command(tv.clone(), serde_json::json!({"t": "volume", "step": -1}))
                }
                TV_MUTE => tv_command(
                    tv.clone(),
                    serde_json::json!({"t": "volume", "muted": true}),
                ),
                TV_OFF => {
                    let (tv, showing_here) = (tv.clone(), this.is_some());
                    std::thread::spawn(move || {
                        if showing_here {
                            stop_session();
                        }
                        tv_command(tv, serde_json::json!({"t": "sleep"}));
                    });
                }
                TV_FILE => show_files(tv.clone()),
                TV_PRESENT => present_files(tv.clone()),
                TV_LATENCY => {
                    if let Some(m) = &shared().lock().unwrap().session {
                        m.signals.latency.fetch_xor(true, Ordering::Relaxed);
                    }
                }
                TV_FORGET => {
                    if let Ok(dir) = crate::pair::config_dir() {
                        let _ = crate::pair::forget(&dir, &tv.id);
                        balloon(&tv.name, w.forgotten, false);
                    }
                }
                _ => {}
            }
        }
        _ => {}
    }
}

// ---- this PC as a receiver ------------------------------------------------------------------------------------

/// The receiver while "Receive on This PC" is on.
/// Whether a sender shows on this PC now, without the receiver's own lock (set_receiving holds that across the
/// receiver's start and stop): the check it left when it started.
fn receiving_now() -> bool {
    let check = RECEIVER_BUSY.lock().unwrap().clone();
    check.is_some_and(|busy| busy())
}

type BusyCheck = Arc<dyn Fn() -> bool + Send + Sync>;
static RECEIVER_BUSY: Mutex<Option<BusyCheck>> = Mutex::new(None);

fn receiving() -> &'static Mutex<Option<super::receive::Running>> {
    static R: OnceLock<Mutex<Option<super::receive::Running>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(None))
}

/// Starts or stops this PC as a receiver; what senders do on it is said in notifications.
fn set_receiving(on: bool) {
    let mut r = receiving().lock().unwrap();
    match (on, r.is_some()) {
        (true, false) => {
            let o = super::receive::Options {
                announce: true,
                prefer_pcm: shared().lock().unwrap().receive_pcm,
                ..Default::default()
            };
            match super::receive::start(&o, Box::new(|who, what| note(who, what, false))) {
                Ok(run) => {
                    *RECEIVER_BUSY.lock().unwrap() = Some(run.receiver.busy_check());
                    *r = Some(run);
                }
                Err(e) => {
                    failed("receive", words().receive_failed, "", &e);
                    shared().lock().unwrap().receive = false;
                    drop(r);
                    save_settings();
                }
            }
        }
        (false, true) => {
            *RECEIVER_BUSY.lock().unwrap() = None;
            if let Some(run) = r.take() {
                run.stop();
            }
            note("", "", false); // the mark says "receiving" no more
        }
        _ => {}
    }
}

// ---- the web receiver -----------------------------------------------------------------------------------------

fn web_server() -> &'static Mutex<Option<crate::web::Server>> {
    static W: OnceLock<Mutex<Option<crate::web::Server>>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(None))
}

/// The web receiver's address while it runs.
fn web_address() -> Option<String> {
    let port = web_server().lock().unwrap().as_ref()?.port;
    super::web::address(port)
}

/// The tray's side of the web receiver: the question in a window, a browser let in shown the screen at once.
struct TrayWeb;

impl crate::web::Host for TrayWeb {
    fn ask(&self, name: &str, address: &str, code: &str) -> Option<bool> {
        super::web::ask_person(name, address, code)
    }
    fn arrived(&self, b: Arc<crate::web::Browser>) {
        if b.mode != "none" {
            start_web_session(b);
        } else {
            note(super::web::words().came, &b.label(), false);
        }
    }
    fn gone(&self, _b: &crate::web::Browser) {}
}

fn set_web(on: bool) {
    let mut server = web_server().lock().unwrap();
    match (on, server.is_some()) {
        (true, false) => match super::web::serve(
            std::net::Ipv4Addr::UNSPECIFIED.into(),
            luch_proto::WEB_PORT,
            Arc::new(TrayWeb),
        ) {
            Ok(s) => *server = Some(s),
            Err(e) => {
                failed("web", super::web::words().failed, "", &e);
                shared().lock().unwrap().web = false;
                drop(server);
                save_settings();
            }
        },
        (false, true) => {
            if let Some(s) = server.take() {
                s.stop();
            }
        }
        _ => {}
    }
}

/// The screen in a browser let in, as a session like a TV's (Stop ends it).
fn start_web_session(b: Arc<crate::web::Browser>) {
    std::thread::spawn(move || {
        stop_session();
        let signals = Arc::new(Signals::default());
        let name = b.label();
        shared().lock().unwrap().session = Some(Session {
            name: name.clone(),
            to: SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0)),
            sound_only: false,
            window: None,
            web: Some(b.id.clone()),
            group: false,
            tv: None,
            asked: None,
            signals: signals.clone(),
        });
        note("", "", false);
        let o = session_options(
            &Tv {
                name: name.clone(),
                to: SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, 0)),
                id: b.id.clone(),
                tls_port: 0,
            },
            None,
        );
        let r = super::web::run_session(&b, &o, signals.clone());
        let_go(&signals);
        let w = words();
        match r {
            Ok(()) => note(&name, w.ended, false),
            Err(e) => failed("session", w.failed, &name, &e.to_string()),
        }
    });
}

/// The Web Receiver submenu: on or off, the address to open on the TV, its QR code, the browsers in (a click shows
/// the screen there) and the ones allowed (a click forgets one). The browsers listed, in the order of their items.
fn web_menu(menu: HMENU) -> Vec<Arc<crate::web::Browser>> {
    let ww = super::web::words();
    let on = shared().lock().unwrap().web;
    let browsers = web_server()
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| s.browsers())
        .unwrap_or_default();
    let showing = shared()
        .lock()
        .unwrap()
        .session
        .as_ref()
        .and_then(|s| s.web.clone());
    // SAFETY: a submenu of ours, appended to `menu`, which destroys it with itself.
    unsafe {
        let Ok(sub) = CreatePopupMenu() else {
            return Vec::new();
        };
        add(sub, ID_WEB, ww.on, on, true);
        if on {
            separator(sub);
            match web_address() {
                Some(url) => {
                    add(sub, 0, ww.open_on_tv, false, false);
                    add(sub, 0, &url, false, false);
                    add(sub, ID_WEB_COPY, ww.copy, false, true);
                    add(sub, ID_WEB_QR, ww.qr, false, true);
                }
                None => add(sub, 0, ww.no_network, false, false),
            }
            if !browsers.is_empty() {
                separator(sub);
                for (i, b) in browsers.iter().take(WEB_SHOWN).enumerate() {
                    let here = showing.as_deref() == Some(b.id.as_str());
                    add(
                        sub,
                        ID_WEB_BROWSER + i,
                        &format!("{} {}", ww.show_on, b.label()),
                        here,
                        true,
                    );
                    way_icon(sub, "browser");
                }
            }
        }
        let allowed = crate::pair::config_dir()
            .map(|d| crate::web::auth::list(&d))
            .unwrap_or_default();
        if !allowed.is_empty() {
            separator(sub);
            add(sub, 0, ww.allowed, false, false);
            for (i, b) in allowed.iter().take(WEB_SHOWN).enumerate() {
                add(
                    sub,
                    ID_WEB_FORGET + i,
                    &format!(
                        "{} {} ({})",
                        ww.forget,
                        b["name"].as_str().unwrap_or("?"),
                        b["address"].as_str().unwrap_or("")
                    ),
                    false,
                    true,
                );
            }
        }
        let _ = AppendMenuW(menu, MF_POPUP, sub.0 as usize, &HSTRING::from(ww.title));
    }
    browsers
}

// ---- updating itself -----------------------------------------------------------------------------------------

/// Files shown or presented on a TV right now (they are served from here while the TV shows them).
static CASTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// The notification last shown is the update's: a click on it updates.
static UPDATE_NOTE: AtomicBool = AtomicBool::new(false);
/// The TV whose report the last notification offered to join (its name and report id): a click opens the form.
static REPORT_NOTE: Mutex<Option<(String, String)>> = Mutex::new(None);

/// The ask port's host (ask.rs): a paired TV's request for the screen (PROTOCOL.md 4n) asked in a window and shown
/// as Show Screen does, and its report_started (6d) as a notification whose click opens the report form joined to
/// the TV's report.
struct AskHost;

impl crate::ask::Host for AskHost {
    fn report_started(&self, _tv: &str, name: &str, report: &str) {
        crate::crash::private(name);
        // A build with no report address has nothing to join the TV's report with.
        if crate::crash::dsn().is_none() {
            eprintln!("[luch] {name} is reporting a problem; this build sends no reports");
            return;
        }
        note(
            "Luch",
            &super::report_form::words().tv.replace("{tv}", name),
            false,
        );
        *REPORT_NOTE.lock().unwrap() = Some((name.to_string(), report.to_string()));
    }

    fn takes_screen(&self) -> bool {
        true
    }

    fn showing(&self, tv: &str) -> bool {
        let Some(to) = tvs().into_iter().find(|t| t.id == tv).map(|t| t.to) else {
            return false;
        };
        shared().lock().unwrap().session.as_ref().is_some_and(|m| {
            m.to == to && !m.sound_only && m.web.is_none() && !m.group && m.tv.is_none()
        })
    }

    fn ask(
        &self,
        _tv: &str,
        name: &str,
        always: bool,
        q: &crate::ask::Question,
    ) -> luch_proto::screen_ask::Person {
        super::screen_ask::ask(name, always, q)
    }

    fn start(&self, tv: &str, name: &str) {
        let (tv, name) = (tv.to_string(), name.to_string());
        std::thread::spawn(move || {
            // Found here already, or in a moment (asked for now).
            for i in 0..20 {
                if let Some(t) = tvs().into_iter().find(|t| t.id == tv) {
                    note(
                        &t.name,
                        &super::screen_ask::words().showing.replace("{tv}", &name),
                        false,
                    );
                    start_session_as(t, false, None, Some(name), None);
                    return;
                }
                if i == 0 {
                    let (wake, cv) = search_now();
                    *wake.lock().unwrap() = true;
                    cv.notify_all();
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            eprintln!("[luch] {name} asked for this screen but is not found here");
        });
    }
}

/// This PC's `_luchsrc._tcp` while the tray runs.
static ASKS: Mutex<Option<super::announce::Announced>> = Mutex::new(None);

/// One cast running while this lives.
struct Casting;

impl Casting {
    fn start() -> Casting {
        CASTS.fetch_add(1, Ordering::Relaxed);
        note("", "", false); // the mark shows its dot
        Casting
    }
}

impl Drop for Casting {
    fn drop(&mut self) {
        CASTS.fetch_sub(1, Ordering::Relaxed);
        note("", "", false);
    }
}

/// Nothing is shown from here or received here: the update may close Luch.
fn idle() -> bool {
    shared().lock().unwrap().session.is_none()
        && CASTS.load(Ordering::Relaxed) == 0
        && !receiving_now()
}

fn with_version(text: &str, v: impl std::fmt::Display) -> String {
    text.replace("{v}", &v.to_string())
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Asks GitHub for the latest release; a newer one is downloaded (the installed copy) and told of once, or every
/// time when asked by hand.
fn check_update(by_hand: bool) {
    let w = words();
    let _one = checking().lock().unwrap();
    let found = super::update::check();
    {
        let mut s = shared().lock().unwrap();
        if found.is_ok() {
            s.update_checked = unix_now();
        }
        if let Ok(r) = &found {
            if s.update.as_ref().map(|u| u.version) != r.as_ref().map(|u| u.version) {
                s.update_file = None;
            }
            s.update = r.clone();
        }
    }
    save_settings();
    let r = match found {
        Ok(Some(r)) => r,
        Ok(None) => {
            if by_hand {
                note(
                    "Luch",
                    &with_version(w.update_none, crate::update::Version::current()),
                    false,
                );
            }
            return;
        }
        Err(e) => {
            eprintln!("[luch-win] update: {e}");
            if by_hand {
                note(w.update_failed, &e, true);
            }
            return;
        }
    };
    let installed = super::update::installed();
    if installed && r.setup.is_some() {
        match super::update::download(&r) {
            Ok(f) => shared().lock().unwrap().update_file = Some(f),
            Err(e) => {
                // Asked again tomorrow (or now by hand); meanwhile the menu offers its page.
                eprintln!("[luch-win] update: {e}");
                if by_hand {
                    note(w.update_failed, &e, true);
                }
                return;
            }
        }
    }
    let version = r.version.to_string();
    let tell = by_hand || shared().lock().unwrap().update_told != version;
    if tell {
        shared().lock().unwrap().update_told = version.clone();
        save_settings();
        let text = if installed && r.setup.is_some() {
            w.update_ready_text
        } else {
            w.update_out_text
        };
        offer_update(&r, text);
    }
}

/// One check or download at a time (they share the download's file).
fn checking() -> &'static Mutex<()> {
    static C: Mutex<()> = Mutex::new(());
    &C
}

/// The update's menu item or notification was clicked (on the window's thread, right after the person's click): the
/// installer starts now, or the person is asked again when the showing ends; a portable copy opens the release's page
/// instead.
///
/// Only ever started from a click: Windows' question (UAC) then comes in front. Started from the background it only
/// blinks in the taskbar, where nobody sees it.
fn update_clicked() {
    let w = words();
    let (r, file, updating) = {
        let s = shared().lock().unwrap();
        (s.update.clone(), s.update_file.clone(), s.updating)
    };
    let Some(r) = r else { return };
    if !super::update::installed() || r.setup.is_none() {
        super::open_path(std::path::Path::new(&r.page));
        return;
    }
    if updating {
        return;
    }
    if !idle() {
        shared().lock().unwrap().update_pending = true;
        note("Luch", w.update_waits, false);
        return;
    }
    shared().lock().unwrap().update_pending = false;
    match file {
        Some(f) => install_update(&r, &f),
        // Not downloaded yet (a check by hand with the automatic ones off, or a failed download): downloaded now,
        // then offered again.
        None => {
            shared().lock().unwrap().updating = true;
            std::thread::spawn(move || {
                let got = {
                    let _one = checking().lock().unwrap();
                    super::update::download(&r)
                };
                shared().lock().unwrap().updating = false;
                match got {
                    Ok(f) => {
                        shared().lock().unwrap().update_file = Some(f);
                        offer_update(&r, w.update_ready_text);
                    }
                    Err(e) => {
                        eprintln!("[luch-win] update: {e}");
                        note(w.update_failed, &e, true);
                    }
                }
            });
        }
    }
}

/// A notification whose click installs the update.
fn offer_update(r: &crate::update::Release, text: &str) {
    note(&with_version(words().update_ready, r.version), text, false);
    UPDATE_NOTE.store(true, Ordering::Relaxed);
}

/// Starts the checked installer (Windows asks the person first); Luch then closes, the installer starts it again.
fn install_update(r: &crate::update::Release, file: &std::path::Path) {
    let w = words();
    // SAFETY: our own window, to the front after the person's click, so that Windows' question comes in front too.
    let _ = unsafe { SetForegroundWindow(hwnd()) };
    match super::update::run_installer(file, hwnd()) {
        Ok(()) => {
            eprintln!(
                "[luch-win] update: the installer of {} runs, Luch closes",
                r.version
            );
            QUITTING.store(true, Ordering::Relaxed);
            // The installer closes this Luch anyway; closing first takes the icon away cleanly.
            // SAFETY: our own window, on its thread.
            let _ = unsafe { DestroyWindow(hwnd()) };
        }
        Err(super::update::Refused::Cancelled) => {
            eprintln!("[luch-win] update: Windows was told No")
        }
        Err(super::update::Refused::Failed(e)) => {
            eprintln!("[luch-win] update: {e}");
            crate::crash::error("update", &e);
            note(w.update_failed, &e, true);
        }
    }
}

/// Asks once soon after the start and then once a day (while the person leaves it on); an update asked for during a
/// showing is offered again when it ends.
fn update_loop() {
    let start = Instant::now();
    // When it last asked in this run: once at the start, then when a day has gone by; after a failure (no network)
    // again in an hour.
    let mut asked: Option<Instant> = None;
    loop {
        std::thread::sleep(Duration::from_secs(10));
        if QUITTING.load(Ordering::Relaxed) {
            return;
        }
        let (auto, last, pending) = {
            let s = shared().lock().unwrap();
            (s.auto_update, s.update_checked, s.update_pending)
        };
        // At the start the network may not be up yet (started with Windows).
        let started = start.elapsed() >= Duration::from_secs(20);
        let ask = match asked {
            None => true,
            Some(at) => {
                crate::update::due(last, unix_now()) && at.elapsed() >= Duration::from_secs(3600)
            }
        };
        if auto && started && ask {
            asked = Some(Instant::now());
            check_update(false);
        }
        // Asked for during a showing: now that it has ended, asked again (a click brings Windows' question in front).
        if pending && idle() {
            let r = {
                let mut s = shared().lock().unwrap();
                s.update_pending = false;
                s.update.clone()
            };
            if let Some(r) = r {
                offer_update(&r, words().update_now_text);
            }
        }
    }
}

/// Started for the first time since an update (or an install over an older Luch): said once.
fn tell_if_updated() {
    let now = crate::update::Version::current();
    let ran = {
        let mut s = shared().lock().unwrap();
        std::mem::replace(&mut s.ran, now.to_string())
    };
    save_settings();
    if crate::update::Version::parse(&ran).is_some_and(|before| before < now) {
        note("Luch", &with_version(words().updated, now), false);
    }
}

// ---- the window -----------------------------------------------------------------------------------------------

static TASKBAR_CREATED: AtomicIsize = AtomicIsize::new(0);

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            let event = (lp.0 & 0xFFFF) as u32;
            if event == WM_MOUSEMOVE {
                refresh_levels(false);
            } else if event == WM_LBUTTONUP || event == WM_RBUTTONUP || event == WM_CONTEXTMENU {
                refresh_levels(true);
                show_menu();
            } else if event == NIN_BALLOONUSERCLICK {
                if UPDATE_NOTE.swap(false, Ordering::Relaxed) {
                    update_clicked();
                } else if let Some(joined) = REPORT_NOTE.lock().unwrap().take() {
                    super::report_form::open(Some(joined));
                }
            }
            LRESULT(0)
        }
        // Light or dark taskbar, high contrast, a new scale: the icon drawn again to suit (ImmersiveColorSet is the
        // theme's; any change is cheap to follow).
        WM_SETTINGCHANGE | WM_DISPLAYCHANGE | WM_DPICHANGED | WM_THEMECHANGED => {
            show_icon(false);
            // SAFETY: the default handling.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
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

/// `app` (%APPDATA%) is not the person's own Roaming folder `roaming` (Windows' known folder, wherever a redirected
/// profile keeps it): a test's tray beside theirs, which at its start leaves what is the person's for all their copies
/// alone (the browsers' keys, the Run entry). A trailing backslash or another case is the same folder.
fn separate_profile(app: &str, roaming: &str) -> bool {
    let (app, roaming) = (app.trim_end_matches('\\'), roaming.trim_end_matches('\\'));
    !app.is_empty() && !roaming.is_empty() && !app.eq_ignore_ascii_case(roaming)
}

/// This user's Roaming folder as Windows knows it; else %USERPROFILE%\AppData\Roaming.
fn roaming_folder() -> String {
    use windows::Win32::UI::Shell::{
        FOLDERID_RoamingAppData, SHGetKnownFolderPath, KF_FLAG_DEFAULT,
    };
    // SAFETY: the path Windows allocates is read once, then freed with CoTaskMemFree.
    let known = unsafe {
        SHGetKnownFolderPath(&FOLDERID_RoamingAppData, KF_FLAG_DEFAULT, None).map(|p| {
            let s = p.to_string().unwrap_or_default();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
            s
        })
    };
    if let Some(s) = known.ok().filter(|s| !s.is_empty()) {
        return s;
    }
    std::env::var("USERPROFILE")
        .map(|p| format!(r"{p}\AppData\Roaming"))
        .unwrap_or_default()
}

/// This tray runs with a settings folder of its own (separate_profile).
fn in_separate_profile() -> bool {
    separate_profile(
        &std::env::var("APPDATA").unwrap_or_default(),
        &roaming_folder(),
    )
}

/// One tray per settings folder: the person's own, or one given with %APPDATA% (a test's, beside the person's own
/// tray).
fn instance_name() -> String {
    let app = std::env::var("APPDATA").unwrap_or_default();
    if !in_separate_profile() {
        return r"Local\Luch.Tray".into();
    }
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    app.to_lowercase().hash(&mut h);
    format!(r"Local\Luch.Tray.{:016x}", h.finish())
}

/// The tray program: until Quit. A second start only says that Luch is already there.
pub fn run() -> Result<(), String> {
    super::sys::dpi_aware();
    // SAFETY: Win32 calls on this thread with valid arguments; the window lives until the loop ends.
    unsafe {
        let _single = CreateMutexW(None, true, &HSTRING::from(instance_name()));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return Ok(());
        }
        load_settings();
        // Problem reports the network kept from going, sent again now and every few minutes.
        super::send_waiting_reports();
        // The TV ways' Windows parts: Media Foundation's AAC, the Wi-Fi check.
        super::tvs::init();
        // What a crash left turned down for this PC's speakers is put back first.
        super::speakers::watch_left();
        if shared().lock().unwrap().receive {
            std::thread::spawn(|| set_receiving(true));
        }
        if shared().lock().unwrap().web {
            std::thread::spawn(|| set_web(true));
        }
        // The browser extension's host, for every browser here, at each start: a browser installed after Luch, or a
        // new copy of the extension the host allows, needs nothing done by hand (HKCU: no administrator).
        // No browser used here yet is no failure: the next start sees it.
        // A test's tray with its own %APPDATA% does neither, nor follows the Run entry below: the browsers and
        // Windows go on starting the person's own copy.
        let separate = in_separate_profile();
        if !separate {
            std::thread::spawn(|| {
                let _ = super::browser::install();
            });
        }
        // Started with Windows from where it was: moved since, the entry follows it.
        if !separate {
            if autostart_for_all() {
                // Started for everyone already: once is enough. A user's entry for another copy (a portable one) is
                // theirs and stays.
                if own_autostart().as_deref() == Some(autostart_entry().as_str()) {
                    set_autostart(false);
                }
            } else if autostart() {
                set_autostart(true);
            }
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
        std::thread::spawn(update_loop);
        super::p2p::start(super::p2p::Hooks {
            enabled: miracast_search_on,
            busy: showing_now,
        });
        // The ask port: a paired TV's request for this screen asked here, its report offered.
        std::thread::spawn(|| match super::start_asks(Arc::new(AskHost)) {
            Ok(a) => *ASKS.lock().unwrap() = Some(a),
            Err(e) => eprintln!("[luch] no ask port: {e}"),
        });
        tell_if_updated();
        if shared().lock().unwrap().at_start {
            std::thread::spawn(mirror_at_start);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tray_with_its_own_appdata_is_a_separate_profile() {
        let roaming = r"C:\Users\Anna\AppData\Roaming";
        assert!(!separate_profile("", roaming));
        assert!(!separate_profile(roaming, roaming));
        assert!(!separate_profile(
            r"c:\users\anna\appdata\roaming\",
            roaming
        ));
        // A redirected profile: its Roaming folder is where Windows says, not under USERPROFILE.
        let redirected = r"\\server\profiles\anna\AppData\Roaming";
        assert!(!separate_profile(redirected, redirected));
        assert!(separate_profile(
            r"C:\Users\Anna\luch-dev\test\appdata",
            roaming
        ));
        // Neither known: the person's own (the one tray there was before).
        assert!(!separate_profile("", ""));
        assert!(!separate_profile(roaming, ""));
    }

    /// Every state's mark loads as an icon of the size asked, from either .ico (Windows reads their PNG images).
    #[test]
    fn every_tray_mark_loads_at_the_tray_sizes() {
        for id in crate::icons::TRAY {
            for size in [16, 20, 24, 32, 40] {
                let h = icon(size, id);
                assert!(!h.is_invalid(), "{id} {size}");
                let mut info = ICONINFO::default();
                // SAFETY: an icon of ours; the bitmaps it gives are freed below.
                unsafe {
                    GetIconInfo(h, &mut info).unwrap();
                    let mut bm = windows::Win32::Graphics::Gdi::BITMAP::default();
                    windows::Win32::Graphics::Gdi::GetObjectW(
                        info.hbmColor.into(),
                        std::mem::size_of_val(&bm) as i32,
                        Some(&mut bm as *mut _ as *mut _),
                    );
                    assert_eq!((bm.bmWidth, bm.bmHeight), (size, size), "{id}");
                    let _ = windows::Win32::Graphics::Gdi::DeleteObject(info.hbmColor.into());
                    let _ = windows::Win32::Graphics::Gdi::DeleteObject(info.hbmMask.into());
                    let _ = DestroyIcon(h);
                }
            }
        }
    }

    #[test]
    fn a_light_high_contrast_text_takes_the_white_mark() {
        assert!(white_mark(Taskbar::Dark));
        assert!(!white_mark(Taskbar::Light));
        assert!(white_mark(Taskbar::Contrast(0x00FF_FFFF)));
        assert!(!white_mark(Taskbar::Contrast(0)));
        assert!(
            white_mark(Taskbar::Contrast(0x0000_FFFF)),
            "yellow text, as High Contrast Black has"
        );
    }
}
