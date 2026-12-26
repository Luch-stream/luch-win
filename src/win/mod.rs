//! The Windows half: Desktop Duplication in, the D3D11 video processor to NV12, the Media Foundation hardware
//! encoder, all on the GPU that drives the monitor; then the shared pipeline, control channel and sender. As a
//! receiver (receive.rs) the other way: the card's decoder through the FFmpeg built in (decode.rs), the video
//! processor into a window, WASAPI.

pub mod aac;
pub mod announce;
pub mod audio;
pub mod bridge;
pub mod browser;
pub mod calibrate;
pub mod code;
pub mod conv;
pub mod convert;
pub mod dda;
pub mod decode;
pub mod game;
pub mod group;
pub mod group_dialog;
pub mod hdr;
pub mod http;
pub mod input;
pub mod media;
pub mod mf;
#[cfg(test)]
mod move_test;
pub mod p2p;
pub mod pdf;
pub mod play;
pub mod pq;
pub mod present;
pub mod prompt;
pub mod receive;
pub mod report_form;
pub mod screen_ask;
pub mod shell;
pub mod sound;
pub mod speakers;
pub mod still;
pub mod sys;
pub mod tray;
pub mod tvs;
pub mod update;
pub mod view;
pub mod wake;
pub mod web;
pub mod wgc;

use std::cell::RefCell;
use std::net::SocketAddr;
use std::sync::Arc;

use luch_proto::{control, session, wire};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use crate::cli::Options;
use crate::control::{ConsoleUi, PairUi};
use crate::pipeline::{pump, Encoder, Signals};
use crate::settings::LowLatency;
use crate::tx::{open_udp, Tx};

/// The sender's id, made once and kept (PROTOCOL.md section 1), in %APPDATA%\\Luch.
pub fn sender_id() -> String {
    let file = std::env::var_os("APPDATA")
        .map(|d| std::path::PathBuf::from(d).join("Luch").join("sender-id"));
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

pub fn host_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows PC".into())
}

pub fn run(o: &Options) -> Result<(), String> {
    let signals = Arc::new(Signals::default());
    signals
        .allow_input
        .store(o.input, std::sync::atomic::Ordering::Relaxed);
    signals
        .latency
        .store(o.latency, std::sync::atomic::Ordering::Relaxed);
    run_with(o, signals, &mut ConsoleUi)
}

/// `group`: several TVs at once from a console, until Ctrl-C or the last one leaves.
pub fn group_command(g: &crate::cli::Group) -> Result<(), String> {
    let members: Vec<group::Member> = g
        .members
        .iter()
        .map(|(to, role)| group::Member {
            target: crate::control::Target {
                to: *to,
                tls_port: 0,
                id: String::new(),
                name: to.ip().to_string(),
            },
            role: *role,
        })
        .collect();
    // The AirPlay speakers named, found on the LANs.
    let airplay = if g.airplay.is_empty() {
        Vec::new()
    } else {
        let lans: Vec<std::net::Ipv4Addr> = sys::lan_addresses().into_iter().map(|l| l.0).collect();
        let found = crate::tvs::find(&lans, crate::tvs::LOOK);
        g.airplay
            .iter()
            .map(|who| {
                crate::tvs::media::pick(&found, &[], who, Some(crate::tvs::Kind::AirPlay))
                    .map(|(_, d)| d)
            })
            .collect::<Result<Vec<_>, String>>()?
    };
    // What a crash left turned down for this PC's speakers is put back first.
    speakers::watch_left();
    let signals = Arc::new(Signals::default());
    if g.calibrate {
        // Once the members' clocks are in step: a few seconds after the start.
        let s = signals.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(8));
            s.calibrate
                .store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    group::run(
        &members,
        &airplay,
        g.mode,
        g.sound_only,
        g.here,
        &g.options,
        signals,
        &mut ConsoleUi,
        Arc::new(|text: &str| eprintln!("[luch-win] {text}")),
    )
}

/// `present`: a PDF or photos as slides on the TV, the presenter view in the browser here; until the TV's Back.
pub fn present_command(c: &crate::cli::Cast) -> Result<(), String> {
    let files: Vec<std::path::PathBuf> = c.files.iter().map(std::path::PathBuf::from).collect();
    let target = crate::control::Target {
        to: c.to,
        tls_port: 0,
        id: String::new(),
        name: c.to.ip().to_string(),
    };
    present::run(
        &target,
        c.from,
        &files,
        &mut ConsoleUi,
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
}

/// `sound`: the TV as this PC's speaker, from a console.
pub fn run_sound(o: &Options) -> Result<(), String> {
    run_sound_only(o, Arc::new(Signals::default()), &mut ConsoleUi)
}

/// `volume`, `sleep`: one command to the TV from a console, paired as for mirroring.
pub fn tv_command(
    to: SocketAddr,
    msg: &serde_json::Value,
    answer: &str,
) -> Result<serde_json::Value, String> {
    let target = crate::control::Target {
        to,
        tls_port: 0,
        id: String::new(),
        name: String::new(),
    };
    crate::control::command(
        &target,
        None,
        &sender_id(),
        &host_name(),
        msg,
        &[answer],
        &mut ConsoleUi,
    )
    .map_err(|e| e.to_string())
}

/// Where the TVs' problem reports are kept.
pub fn reports_dir() -> Option<std::path::PathBuf> {
    std::env::var_os("APPDATA").map(|d| std::path::PathBuf::from(d).join("Luch").join("reports"))
}

/// Opens a file or folder as Explorer would (a report in Notepad, the folder in Explorer).
pub fn open_path(path: &std::path::Path) {
    use windows::core::HSTRING;
    // SAFETY: plain strings for the call.
    unsafe {
        windows::Win32::UI::Shell::ShellExecuteW(
            None,
            &HSTRING::from("open"),
            &HSTRING::from(path.as_os_str()),
            None,
            None,
            windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        );
    }
}

/// The problem reports of every TV in `tvs` this PC is paired with (only those hand them over without asking anything
/// on their screens): how many were new, and what went wrong on the way.
pub fn fetch_reports(tvs: &[crate::control::Target]) -> Result<(usize, Vec<String>), String> {
    let dir = reports_dir().ok_or("no %APPDATA%")?;
    let pins = crate::pair::config_dir().map_err(|e| e.to_string())?;
    let paired: Vec<_> = tvs
        .iter()
        .filter(|t| t.tls_port > 0 && crate::pair::pinned_fp(&pins, &t.id).is_some())
        .collect();
    if paired.is_empty() {
        return Err("no TV paired with this PC is on: only those hand their reports over".into());
    }
    let (id, name) = (sender_id(), host_name());
    let (mut new, mut errors) = (0, Vec::new());
    for t in paired {
        match crate::reports::fetch(&dir, t, (&id, &name)) {
            Ok(n) => new += n,
            Err(e) => errors.push(format!("{}: {e}", t.name)),
        }
    }
    Ok((new, errors))
}

/// The local time as file names take it: "20261128-140509".
pub fn stamp() -> String {
    // SAFETY: no arguments; a plain struct back.
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

/// The own logs of every TV in `tvs` this PC is paired with (PROTOCOL.md 6a), each kept as a text file with the
/// reports; addresses and names replaced when `hide`. The files, and what went wrong on the way.
pub fn fetch_logs(
    tvs: &[crate::control::Target],
    hide: bool,
) -> Result<(Vec<std::path::PathBuf>, Vec<String>), String> {
    let dir = reports_dir().ok_or("no %APPDATA%")?;
    let pins = crate::pair::config_dir().map_err(|e| e.to_string())?;
    let paired: Vec<_> = tvs
        .iter()
        .filter(|t| t.tls_port > 0 && crate::pair::pinned_fp(&pins, &t.id).is_some())
        .collect();
    if paired.is_empty() {
        return Err("no TV paired with this PC is on: only those hand their logs over".into());
    }
    let (id, name) = (sender_id(), host_name());
    let user = std::env::var("USERNAME").unwrap_or_default();
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let me = crate::logs::Me {
        id: &id,
        name: &name,
        user: &user,
        home: &home,
        hide,
    };
    let stamp = stamp();
    let (mut files, mut errors) = (Vec::new(), Vec::new());
    for t in paired {
        match crate::logs::fetch(&dir, t, &me, &stamp) {
            Ok(p) => files.push(p),
            Err(e) => errors.push(format!("{}: {e}", t.name)),
        }
    }
    Ok((files, errors))
}

/// What came of a report made here.
pub enum ReportDone {
    /// Sent: its number, its event, the files that did not go.
    Sent(crate::report::Sent),
    /// Only saved (a build without a report address): the zip.
    Saved(std::path::PathBuf),
    /// Not taken now (the network, the server busy): kept to go by itself (report/queue.rs).
    Queued,
    /// Refused (it would be refused again): why, and the zip, kept for the person to send.
    Refused(String, std::path::PathBuf),
}

/// Makes a problem report (PROTOCOL.md 6b) of `what`, the files at `files` and the paired TVs' logs and kept reports,
/// as `report` (a new id, or a TV's with `tv` its name, 6d), then sends it, or only saves the zip in a build without a
/// report address. Addresses and names in the texts are replaced, as in the TVs' logs.
pub fn send_report(
    what: &str,
    report: &str,
    tv: Option<&str>,
    files: &[std::path::PathBuf],
) -> Result<ReportDone, String> {
    if !luch_proto::report_files::is_report_id(report) {
        return Err(format!("not a report id: {report}"));
    }
    // A file that cannot go is a row not sent: the report and what the person wrote still go.
    let attached = crate::report::attach_each(files);
    let dir = reports_dir().ok_or("no %APPDATA%")?;
    let tvs: Vec<crate::control::Target> = sys::find_receivers(false)
        .into_iter()
        .map(|(f, _)| crate::control::Target {
            to: f.to,
            tls_port: f.tls_port,
            id: f.id,
            name: f.name,
        })
        .collect();
    let (id, name) = (sender_id(), host_name());
    let user = std::env::var("USERNAME").unwrap_or_default();
    let home = std::env::var("USERPROFILE").unwrap_or_default();
    let mk = crate::report::Maker {
        me: crate::logs::Me {
            id: &id,
            name: &name,
            user: &user,
            home: &home,
            hide: true,
        },
        app: format!("luch-win/{}", env!("CARGO_PKG_VERSION")),
        system: crate::crash::System::here(),
        stamp: stamp(),
        received: crate::pair::config_dir()
            .ok()
            .and_then(|d| crate::receiver::last_session(&d)),
    };
    let made = crate::report::make(&dir, &mk, what, report, tv, &tvs, attached)?;
    let Some(dsn) = crate::crash::dsn() else {
        return Ok(ReportDone::Saved(made.zip));
    };
    let http = crate::report::http();
    // One event id for every try (report/queue.rs): an event that got in before its answer was lost is not sent twice.
    let (event_id, when) = (crate::report::new_report_id(), now());
    match crate::report::try_send(http.as_ref(), &dsn, &made, &event_id, when, &|s| {
        std::thread::sleep(std::time::Duration::from_secs(s))
    }) {
        Ok(sent) => Ok(ReportDone::Sent(sent)),
        Err(e) if e.later => {
            eprintln!(
                "[luch] report {} kept to go later: {}",
                crate::report::number(report),
                e.why
            );
            match crate::report::queue::keep(
                &crate::report::queue::dir_of(&dir),
                &made,
                &event_id,
                when,
            ) {
                Ok(()) => Ok(ReportDone::Queued),
                Err(k) => Ok(ReportDone::Refused(
                    format!("{} (and it could not be kept: {k})", e.why),
                    made.zip,
                )),
            }
        }
        Err(e) => Ok(ReportDone::Refused(e.why, made.zip)),
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The reports waiting (report/queue.rs) sent again at the tray's start and every few minutes after; each one
/// delivered or given up is said in a notification.
pub fn send_waiting_reports() {
    std::thread::spawn(|| loop {
        if let Some(dir) = reports_dir() {
            let q = crate::report::queue::dir_of(&dir);
            // Also when none waits: a keep a process left half made is tidied here.
            {
                let w = report_form::words();
                let http = crate::report::http();
                let pause = |s| std::thread::sleep(std::time::Duration::from_secs(s));
                let dsn = crate::crash::dsn();
                for o in crate::report::queue::flush(&q, http.as_ref(), dsn.as_ref(), now(), &pause)
                {
                    let text = match o {
                        crate::report::queue::Outcome::Delivered(s) => {
                            let mut t = w.delivered.replace("{number}", &s.number);
                            let not: Vec<String> =
                                s.not_sent().into_iter().map(|(n, _)| n).collect();
                            if !not.is_empty() {
                                t.push_str(&format!("\n{} {}", w.files_not_sent, not.join(", ")));
                            }
                            t
                        }
                        crate::report::queue::Outcome::GaveUp(n, why) => {
                            w.given_up.replace("{number}", &n).replace("{why}", &why)
                        }
                    };
                    tray::note("Luch", &text, false);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(5 * 60));
    });
}

/// `report`: the same as the form, from the command line.
pub fn report_command(r: &crate::cli::Report) -> Result<(), String> {
    let report = r.join.clone().unwrap_or_else(crate::report::new_report_id);
    let files: Vec<std::path::PathBuf> = r.files.iter().map(Into::into).collect();
    eprintln!("making {}…", luch_proto::report_files::number(&report));
    match send_report(&r.text, &report, r.joins(), &files)? {
        ReportDone::Sent(s) => {
            println!("{}", s.words());
            Ok(())
        }
        ReportDone::Saved(p) => {
            println!(
                "saved {} (this build has no report address: send it yourself)",
                p.display()
            );
            Ok(())
        }
        ReportDone::Queued => {
            println!(
                "not sent yet: it goes by itself when the tray runs and the server can be reached"
            );
            Ok(())
        }
        ReportDone::Refused(why, zip) => {
            Err(format!("not sent: {why}; the report is {}", zip.display()))
        }
    }
}

/// The ask port (ask.rs: a TV's request for the screen, PROTOCOL.md 4n, and its report_started, 6d) and this PC's
/// `_luchsrc._tcp` saying it, while the tray runs. `host` asks the person, starts the show and offers to join a TV's
/// report.
pub fn start_asks(host: Arc<dyn crate::ask::Host>) -> Result<announce::Announced, String> {
    let dir = crate::pair::config_dir().map_err(|e| e.to_string())?;
    let ident = crate::pair::Identity::load(&dir).map_err(|e| e.to_string())?;
    let screen = host.takes_screen();
    let asks = crate::ask::Asks::new(dir, &ident, host, host_name()).map_err(|e| e.to_string())?;
    let listener = crate::ask::Asks::bind().map_err(|e| format!("the ask port: {e}"))?;
    let bound = listener.local_addr().map_err(|e| e.to_string())?;
    let port = bound.port();
    std::thread::spawn(move || asks.serve(listener));
    let (id, name) = (sender_id(), host_name());
    // The sender listens on no control port; 9 (discard) stands in, the TXT is what matters (as luchd).
    announce::announce_as(
        luch_proto::SENDER_TYPE,
        &name,
        9,
        &crate::ask::txt(&id, &name, port, screen),
        crate::addr::Listens::of(&[bound]),
    )
}

/// `reports`: asks the TVs found for their reports (`log`: and their logs), then lists what is kept, newest first,
/// with its text file.
pub fn reports_command(log: bool, hide: bool) -> Result<(), String> {
    let tvs: Vec<crate::control::Target> = sys::find_receivers(false)
        .into_iter()
        .map(|(f, _)| crate::control::Target {
            to: f.to,
            tls_port: f.tls_port,
            id: f.id,
            name: f.name,
        })
        .collect();
    match fetch_reports(&tvs) {
        Ok((new, errors)) => {
            eprintln!("{new} new report(s) from the TVs");
            for e in errors {
                eprintln!("{e}");
            }
        }
        Err(e) => eprintln!("{e}"),
    }
    if log {
        match fetch_logs(&tvs, hide) {
            Ok((files, errors)) => {
                for f in files {
                    println!("log\t{}", f.display());
                }
                for e in errors {
                    eprintln!("{e}");
                }
            }
            Err(e) => eprintln!("{e}"),
        }
    }
    let dir = reports_dir().ok_or("no %APPDATA%")?;
    let all = crate::reports::list(&dir);
    if all.is_empty() {
        println!("no problem reports kept");
    }
    for r in all {
        let file = crate::reports::write_text(&dir, &r)
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        println!("{}\t{file}", crate::reports::summary(&r));
    }
    Ok(())
}

/// `wake`: the TVs known and how each wakes; one turned on; or what wakes it set.
pub fn wake_command(who: Option<&str>, set: Option<(&str, &str)>) -> Result<(), String> {
    let file = wake::known_file().ok_or("no %APPDATA%")?;
    let mut all = crate::wake::load(&file);
    let Some(who) = who else {
        if all.is_empty() {
            println!("no TV known yet: they are noted when found (luch-win list, or the tray)");
        }
        for (id, r) in &all {
            let ways = crate::wake::methods(r);
            println!(
                "{}\t{}\t{}\t{}",
                r["name"].as_str().unwrap_or(id),
                r["address"].as_str().unwrap_or(""),
                id,
                if ways.is_empty() {
                    "-".to_string()
                } else {
                    ways.join(",")
                }
            );
        }
        return Ok(());
    };
    let id = crate::wake::find(&all, who)
        .map(|(id, _)| id.clone())
        .ok_or(format!("no TV known as {who} (luch-win wake lists them)"))?;
    if let Some((kind, value)) = set {
        crate::wake::set(&mut all, &id, kind, value)?;
        crate::wake::save(&file, &all).map_err(|e| format!("{}: {e}", file.display()))?;
        println!("{kind} kept for {who}");
        return Ok(());
    }
    let relays: Vec<crate::control::Target> = sys::find_receivers(false)
        .into_iter()
        .map(|(f, _)| crate::control::Target {
            to: f.to,
            tls_port: f.tls_port,
            id: f.id,
            name: f.name,
        })
        .collect();
    let how = wake::wake(&id, &relays)?;
    println!("turning {who} on: {}", how.join(", "));
    Ok(())
}

/// A TV added by its QR code's link or its address: asked who it is (the link checked against it) and kept with the
/// TVs of Explorer's menu, so it is listed even where mDNS does not reach. Its name, and a remark for the person.
pub fn add_tv(text: &str) -> Result<(String, Option<String>), String> {
    let (t, remark) = crate::link::reach(text, (&sender_id(), &host_name()))?;
    shell::install(Some(crate::shell::Receiver {
        name: t.name.clone(),
        to: t.to,
    }))?;
    Ok((t.name, remark))
}

/// Mirrors until `signals.stop` (set by the receiver's stop, or by the tray's Stop); `ui` is told when the TV asks
/// its person something, and asked for the pairing code the first time.
pub fn run_with(o: &Options, signals: Arc<Signals>, ui: &mut dyn PairUi) -> Result<(), String> {
    sys::dpi_aware();
    // SAFETY: once per thread, before any COM call.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|e| format!("CoInitializeEx: {e}"))?;
    let _session = sys::SessionGuard::start();
    let _mmcss = sys::Mmcss::capture();

    let later = signals.handover.load(std::sync::atomic::Ordering::Relaxed);
    let (pic, first) = Picture::with_capture_or_later(o, later, Some(&signals))?;
    let (window, geo, vendor) = (pic.window, pic.geo, pic.vendor);
    let screen = match &first {
        Some(c) => crate::pipeline::Capture::size(c),
        None => pic.desktop_size()?,
    };

    let id = sender_id();
    let target = crate::control::Target {
        to: o.to,
        tls_port: o.tls_port,
        id: o.receiver_id.clone(),
        name: o.receiver_name.clone(),
    };
    // "input" only when the person allows it now: else the receiver keeps its touch screen for its own controls.
    let allowed = signals
        .allow_input
        .load(std::sync::atomic::Ordering::Relaxed);
    // Its problem reports too, as the Mac app asks for them with every session (PROTOCOL.md 6).
    let want: &[&str] = if allowed && geo.is_some() {
        &["mirror", "reports", "input"]
    } else {
        &["mirror", "reports"]
    };
    let mut ch = if o.guest {
        crate::control::Channel::open(o.to, o.from, &id, &host_name(), want)
    } else {
        crate::control::Channel::connect(
            &target,
            o.from,
            &id,
            &host_name(),
            want,
            crate::control::Unpaired::Pair,
            ui,
        )
    }
    .map_err(|e| format!("control channel: {e}"))?;
    let tv = ch.welcome["name"].as_str().unwrap_or("the TV").to_string();
    let ch_welcome = ch.welcome.clone();
    // The TV's levels next to its name in the tray (PROTOCOL.md 4e): from this welcome, then from what it pushes.
    // And what it shows (PROTOCOL.md 4o): the hello wants `show`, so the TV pushes `show_state` on this connection.
    let levels_key = crate::levels::key(&o.to);
    crate::levels::board().welcome(&levels_key, &ch.welcome);
    let own_key = levels_key.clone();
    // What the TV decodes in hardware and this GPU encodes (codec.rs): AV1, HEVC, then H.264; then what it takes
    // only from another GPU's encoders. The first of them whose encoder starts (ladder.rs).
    // Ranked again, with the screen's size below, when the picture moves to a new device (the GPU went away).
    let codecs_for = |vendor| {
        crate::ladder::codecs(
            crate::codec::ranked(&ch_welcome, &o.codec, &mf::encoders(vendor)),
            crate::codec::ranked(
                &ch_welcome,
                &o.codec,
                &mf::encoders(crate::settings::Vendor::Other),
            ),
        )
    };
    let codecs = RefCell::new(codecs_for(vendor));
    let own = std::cell::Cell::new(screen);
    // HDR (color.rs): from an HDR monitor, in the codecs the TV shows it in. One window's picture is SDR.
    let hdr_screen = window.is_none() && pic.light().hdr;
    let hdr: &[&str] = if hdr_screen { &["pq"] } else { &[] };
    // The codec and depth the TV was told: a rung of the same codec keeps them, for only another codec is told anew.
    let told: std::cell::Cell<Option<(crate::codec::Codec, bool)>> = std::cell::Cell::new(None);
    let depth = |c: crate::codec::Codec| {
        let sender = crate::color::Sender {
            hdr,
            ten_bit: &[c.mime()],
        };
        if !crate::color::choose(&ch_welcome, c.mime(), &sender)
            .color
            .hdr()
        {
            return crate::settings::Depth::Eight;
        }
        match told.get() {
            Some((t, true)) if t == c => crate::settings::Depth::Ten,
            Some((t, false)) if t == c => crate::settings::Depth::Eight,
            _ => crate::settings::Depth::TenOrEight,
        }
    };
    // Each rung of the ladder sized for its own codec's decoder (the software encoder smaller), never more pixels
    // than this PC's screen has; a window at its own size and aspect, within that.
    let settings_of = |r: &crate::ladder::Rung| {
        let ask = crate::quality::Ask {
            size: o.size.as_deref(),
            quality: o.quality,
            fps: session::FPS,
            own: Some(own.get()),
            window: window.map(|_| own.get()),
        };
        let (w, h) = crate::quality::picture(&[&ch_welcome], &ask, r.codec, r.software);
        let mut s = LowLatency::new(w, h, session::FPS, r.codec);
        s.kbps = crate::quality::kbps(o.kbps, (w, h));
        s.depth = depth(r.codec);
        s
    };
    let mut enc = mf::MfEncoder::first_of(
        &pic.dev,
        &pic.ctx,
        screen,
        &settings_of,
        vendor,
        &codecs.borrow(),
        &[],
    )
    .map_err(|e| format!("encoder: {e}"))?;
    let settings = settings_of(&enc.rung());
    let (w, h) = (settings.width, settings.height);
    let video = |s: &LowLatency| control::Video {
        codec: s.codec.mime(),
        width: s.width,
        height: s.height,
        fps: session::FPS,
    };
    told.set(Some((enc.codec(), enc.ten())));
    eprintln!(
        "[luch-win] {}x{} -> {w}x{h} {}{} {} kbit/s with {} ({vendor:?})",
        screen.0,
        screen.1,
        enc.codec().mime(),
        if enc.ten() { " HDR10" } else { "" },
        settings.kbps,
        enc.name()
    );
    // The sound in a format the TV plays (sound_format.rs): Opus, or raw PCM for one without Opus or by choice.
    let sound_codec = crate::sound_format::pick(o.sound_format, &ch.welcome).filter(|_| o.sound);
    let sound_red = sound_codec.is_some_and(|c| crate::sound_format::redundant(c, [&ch.welcome]));
    if o.sound && sound_codec.is_none() {
        eprintln!("[luch-win] {tv} plays no sound format sent from here: no sound");
    }
    let ready = ch.start_in(
        Some(&video(&settings)),
        sound_codec.map(crate::sound_format::start_block).as_ref(),
        o.watch_device,
        &crate::color::Sender {
            hdr,
            ten_bit: &[enc.codec().mime()][usize::from(!enc.ten())..],
        },
        &mut || ui.asking_on_tv(&tv),
    );
    ui.answered(&tv);
    let ready = ready.map_err(|e| format!("start: {e}"))?;
    // The TV took it: a show moved here ends the old session now (PROTOCOL.md 4p).
    signals
        .started
        .store(true, std::sync::atomic::Ordering::Relaxed);
    // The TV's input on this PC (PROTOCOL.md 4i): its token, and whether it is granted now, shared by the reader of
    // the channel (which answers `input_request`) and the reader of the datagrams.
    let tv_input = geo.filter(|_| crate::input::offered(&ch.welcome));
    // Its input sealed under the session's key when the TV can (PROTOCOL.md 4i, version 1): keys typed there never
    // cross the network readable.
    let sealed_input = crate::input::wants_sealed(&ch.welcome, ready.key.as_deref());
    // The shown area's size for the grant, followed by the input thread when it changes.
    let area_now = Arc::new(std::sync::atomic::AtomicU64::new(
        tv_input.as_ref().map_or(0, input::pack_area),
    ));
    let (token, granted) = (
        input::token(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    );
    // The TV's remote for the player here, and what plays told to the TV (PROTOCOL.md 4d), the cover served from here.
    // The control connection's own address (its scope kept) and the TV's as reached (a zoneless link-local one with
    // the scope it answered on): the media go between them (PROTOCOL.md 4).
    let local = ch.local_addr().ok();
    let peer = ch.peer();
    let (answers_tx, answers) = std::sync::mpsc::channel::<serde_json::Value>();
    let answer = {
        let (w, sig, granted) = (ch.writer(), signals.clone(), granted.clone());
        let area = area_now.clone();
        let model = ch.welcome["model"].as_str().unwrap_or(&tv).to_string();
        move |v: &serde_json::Value| match v["t"].as_str() {
            Some("reports") => {
                let items = v["items"].as_array().cloned().unwrap_or_default();
                if let Some(dir) = reports_dir() {
                    let (ids, new) = crate::reports::store(&dir, &model, &items);
                    if !ids.is_empty() {
                        let _ =
                            w.write_line(&serde_json::json!({"t": "reports_taken", "ids": ids}));
                    }
                    if new > 0 {
                        eprintln!(
                            "[luch-win] {new} problem report(s) from {model}: luch-win reports"
                        );
                    }
                }
            }
            Some("media_key") => media::press(v["key"].as_str().unwrap_or("")),
            Some("input_request") if tv_input.is_some() => input::answer(
                &w,
                &sig,
                token,
                input::unpack_area(area.load(std::sync::atomic::Ordering::Relaxed)),
                sealed_input,
                &granted,
            ),
            Some("input_request") => {
                let _ = w.write_line(&crate::input::refuse());
            }
            // The answer to a `start` sent again mid-show, with another codec (`restart`): not another request's
            // refusal on this connection (a `media_cmd` for this show, PROTOCOL.md 4o).
            Some("ready") => {
                let _ = answers_tx.send(v.clone());
            }
            Some("error") if crate::control::refuses(v, "start") => {
                let _ = answers_tx.send(v.clone());
            }
            // `volume`, `device` and `stats` keep the levels in the tray current, `show_state` what it shows.
            _ => crate::show::session_heard(&levels_key, v),
        }
    };
    let ctl = ch
        .follow(signals.clone(), answer)
        .map_err(|e| e.to_string())?;
    // The tray's buttons for this show go on this connection while it lasts.
    let _own = crate::show::Own::new(own_key, ctl.clone(), id.clone());
    let playing = now_playing(&ctl, local, o.to.ip());

    let clock = sys::Qpc::new();
    // One start for the picture's and the sound's times (PROTOCOL.md 4: one clock for video and audio).
    let base = crate::pipeline::Clock::now_us(&clock);
    // The picture's device and its capture, made again when the GPU goes away mid-show; the session's `ready`, new
    // with each new start.
    // What is shown, for the TV's input to follow: another monitor's once the picture is on a new device.
    let shown = Arc::new(std::sync::Mutex::new(pic.shown()));
    let (pic, first) = (RefCell::new(pic), RefCell::new(first));
    let ready = RefCell::new(ready);
    // The session's numbers, once a second: to the receiver (`sender_stats`, PROTOCOL.md 4) and to the latency lab.
    let stats = Arc::new(std::sync::Mutex::new(serde_json::Value::Null));
    // What the capture shows now (sender_stats' capture, PROTOCOL.md 4), looked at by a thread of its own, which also
    // tells the person when the shared window goes off the screen and sends the stats while no frame goes.
    let watch = CaptureWatch::start(ctl.clone(), window, tv.clone());
    let lab = latency_lab(
        ctl.clone(),
        signals.clone(),
        stats.clone(),
        if window.is_some() { "window" } else { "mirror" },
        crate::latency::offered(&ch_welcome),
    );
    // What this start sends on, until a new start or the end.
    let live = crate::pipeline::PerStart::<Live>::default();
    // The show down its ladder (pipeline::climb): when its encoder refused its first picture or broke mid-show, the
    // next rung goes on, after a new `start` when its codec or size is another.
    let run = |enc: &mut mf::MfEncoder| {
        let ready = ready.borrow().clone();
        let pic = pic.borrow();
        let open = || match first.borrow_mut().take() {
            Some(c) => Ok(c),
            None => pic.open(),
        };
        // The streams of this start, made with its first rung; a rung that goes on in the same stream sends on them.
        let mut live = live.get(|| {
            // From the control connection's own address (PROTOCOL.md 4), in its family.
            let sock = open_udp(from_local(local, o.from), with_port(peer, ready.video_port))
                .map_err(|e| format!("udp: {e}"))?;
            let qos = sys::Qos::new();
            if let Some(q) = &qos {
                q.add(&sock, false);
            }
            eprintln!(
                "[luch-win] the TV's input: {}",
                match (tv_input, allowed) {
                    (Some(_), true) => "allowed",
                    (Some(_), false) => "offered, not allowed",
                    (None, _) => "not offered",
                }
            );
            let input_link = match (tv_input, sock.try_clone()) {
                (Some(g), Ok(rx)) => input::Link::start(
                    rx,
                    g,
                    shown.clone(),
                    signals.clone(),
                    ctl.clone(),
                    input::Shared {
                        token,
                        granted: granted.clone(),
                        sealed: ready.key.clone().filter(|_| sealed_input),
                        area: area_now.clone(),
                        tv: tv.to_string(),
                    },
                )
                .map_err(|e| eprintln!("[luch-win] no input from the TV: {e}"))
                .ok(),
                _ => None,
            };
            let video = Tx::new(sock, wire::KIND_VIDEO).sealed(ready.key.as_deref());
            let sound_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let sound = match (sound_codec, ready.audio_port) {
                (Some(codec), port) if port > 0 => {
                    match sound::send(
                        codec,
                        sound_red,
                        from_local(local, o.from),
                        with_port(peer, port),
                        ready.key.clone(),
                        base,
                        sound_stop.clone(),
                    ) {
                        Ok(t) => Some((sound_stop, t)),
                        Err(e) => {
                            eprintln!("[luch-win] no sound: {e}");
                            None
                        }
                    }
                }
                _ => None,
            };
            Ok(Live {
                video,
                _qos: qos,
                sound,
                _input: input_link,
            })
        })?;
        // This rung's own picture (another codec's may be another size).
        let now = settings_of(&enc.rung());
        let (w, h) = (now.width, now.height);
        let encoder = now.ffmpeg(crate::settings::Vendor::Other).0;
        let (mut since, mut bytes, mut frames, mut host_sum) =
            (std::time::Instant::now(), 0u64, 0u32, 0u64);
        let counts = pump(open, enc, &clock, session::FPS, &signals, |p, at, host| {
            let flags = if p.idr { wire::F_IDR } else { 0 };
            live.video
                .send_frame(&p.data, flags, at.saturating_sub(base), host);
            bytes += p.data.len() as u64;
            frames += 1;
            host_sum += host as u64;
            let secs = since.elapsed().as_secs_f64();
            if secs >= 1.0 {
                let s = serde_json::json!({"t": "sender_stats",
                        "host_ms": (host_sum as f64 / frames.max(1) as f64).round() / 10.0,
                        "fps": (frames as f64 / secs * 10.0).round() / 10.0,
                        "mbps": (bytes as f64 * 8.0 / secs / 1e5).round() / 10.0,
                        "encoder": encoder, "res": format!("{w}x{h}"),
                        "capture": watch.capture().wire()});
                let _ = ctl.write_line(&s);
                watch.sent();
                *stats.lock().unwrap() = serde_json::json!({"sender": s});
                (since, bytes, frames, host_sum) = (std::time::Instant::now(), 0, 0, 0);
            }
        });
        counts
    };
    // The next rung on the screen as it is now (its size may have changed since), on a new device when the GPU went
    // away (a reset, a driver update, an eGPU unplugged): nothing made on the old one works again, and its maker and
    // where the screen is are the new device's from then on (pipeline::renew_lost).
    let next = |failed: &crate::ladder::Failed, broken: &[crate::ladder::Rung]| {
        let renewed = crate::pipeline::renew_lost(failed, &pic, || {
            *first.borrow_mut() = None;
            let (p, c) = Picture::with_capture(o)?;
            *first.borrow_mut() = Some(c);
            Ok(p)
        })?;
        let pic = pic.borrow();
        if renewed {
            eprintln!(
                "[luch-win] the GPU went away: the picture starts again on a new device ({:?})",
                pic.vendor
            );
            *shown.lock().unwrap_or_else(|p| p.into_inner()) = pic.shown();
            *codecs.borrow_mut() = codecs_for(pic.vendor);
        }
        let capture = match first.borrow_mut().take() {
            Some(c) => c,
            None => pic.open()?,
        };
        let size = crate::pipeline::Capture::size(&capture);
        if renewed {
            own.set(size);
        }
        *first.borrow_mut() = Some(capture);
        mf::MfEncoder::first_of(
            &pic.dev,
            &pic.ctx,
            size,
            &settings_of,
            pic.vendor,
            &codecs.borrow(),
            broken,
        )
    };
    let new_start = |enc: &mf::MfEncoder, _: &str| {
        // The last start's streams end first (its sound stops): the next ones have new ports and a new key.
        live.renew();
        *ready.borrow_mut() = restart(
            &ctl,
            &answers,
            &video(&settings_of(&enc.rung())),
            sound_codec,
            &ch_welcome,
            o.watch_device,
            &crate::color::Sender {
                hdr,
                ten_bit: &[enc.codec().mime()][usize::from(!enc.ten())..],
            },
        )?;
        told.set(Some((enc.codec(), enc.ten())));
        Ok(())
    };
    let counts = crate::pipeline::climb(
        &mut enc,
        &|r| {
            let s = settings_of(r);
            (s.width, s.height)
        },
        &|| format!("{:?}", pic.borrow().vendor),
        &|| signals.stop.load(std::sync::atomic::Ordering::Relaxed),
        run,
        next,
        new_start,
    );
    // The sound stops, the TV's input ends.
    live.renew();
    drop(watch);
    signals
        .latency
        .store(false, std::sync::atomic::Ordering::Relaxed);
    let _ = lab.join();
    // Ended here (the tray's Stop, the window closed, a failure): the receiver is told, and closes its screen at once.
    playing.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = ctl.write_line(&serde_json::json!({"t": "stop"}));
    let counts = counts?;
    eprintln!("[luch-win] done: {counts:?}");
    Ok(())
}

/// A show that keeps its codec (a group's picture, a web page's, another make of TV's) on `pic`, from the capture
/// `first` on, down the ladder of that codec's encoders (pipeline::climb_one_codec): one that refuses or breaks hands
/// over to the next from a keyframe, and a GPU that went away makes the picture again on a new device first (LUCH-43).
#[allow(clippy::too_many_arguments)]
pub(crate) fn pump_one_codec(
    o: &Options,
    pic: Picture,
    first: Source,
    enc: &mut mf::MfEncoder,
    settings: &LowLatency,
    clock: &impl crate::pipeline::Clock,
    fps: u32,
    signals: &Signals,
    send: impl FnMut(&crate::pipeline::Packet, u64, u16),
) -> Result<crate::pipeline::Counts, String> {
    let codec = enc.codec();
    crate::pipeline::climb_one_codec(
        pic,
        first,
        enc,
        // One codec, one stream: every rung at the size the show started with, which its receivers were told and
        // take no new start for (the processor's encoder was kept within 1080p where that size was decided).
        (settings.width, settings.height),
        &|p: &Picture| format!("{:?}", p.vendor),
        || Picture::with_capture(o),
        |p: &Picture| p.open(),
        |p: &Picture, at, broken| {
            mf::MfEncoder::first_of(
                &p.dev,
                &p.ctx,
                at,
                &|r| LowLatency {
                    codec: r.codec,
                    ..*settings
                },
                p.vendor,
                &[codec],
                broken,
            )
        },
        clock,
        fps,
        signals,
        send,
    )
}

/// What a session's start sends on (pipeline::PerStart): the picture's stream, the sound's and the TV's input, all
/// under that start's key. The sound stops and the input ends with it.
struct Live {
    video: Tx<std::net::UdpSocket>,
    _qos: Option<sys::Qos>,
    sound: Option<(
        Arc<std::sync::atomic::AtomicBool>,
        std::thread::JoinHandle<()>,
    )>,
    _input: Option<input::Link>,
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some((stop, t)) = self.sound.take() {
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            let _ = t.join();
        }
    }
}

/// `start` again on the follow()ed connection, with another codec (its line in the log is climb's): the receiver's
/// `ready` (new ports and key) or why not. Its answer comes through the channel's reader (`answers`).
fn restart(
    ctl: &crate::control::Stream,
    answers: &std::sync::mpsc::Receiver<serde_json::Value>,
    video: &control::Video,
    sound_codec: Option<&'static str>,
    welcome: &serde_json::Value,
    watch_device: bool,
    sender: &crate::color::Sender,
) -> Result<crate::control::Ready, String> {
    while answers.try_recv().is_ok() {}
    // The same start as the first (colour included), in the next rung's codec.
    let start = crate::color::mirror_start(
        Some(video),
        sound_codec.map(crate::sound_format::start_block).as_ref(),
        welcome,
        watch_device,
        sender,
    );
    ctl.write_line(&start)
        .map_err(|e| format!("start again: {e}"))?;
    let v = answers
        .recv_timeout(std::time::Duration::from_secs(10))
        .map_err(|_| "start again: no answer from the TV".to_string())?;
    if v["t"] != "ready" {
        return Err(format!("start again: receiver: {v}"));
    }
    let (video_port, audio_port) =
        control::ready_ports(&v).ok_or_else(|| format!("start again: bad ready: {v}"))?;
    Ok(crate::control::Ready {
        video_port,
        audio_port,
        key: crate::control::media_key(&v)?,
    })
}

/// What `diag` says of the codecs: what the receiver's card decodes, and what each GPU's driver encodes.
pub fn codecs_diag() -> String {
    let mut out = String::from("decoding (the receiver):\n");
    let (hw, sw) = decode::available();
    for d in &hw {
        out += &format!(
            "  {} on the card: {}, up to {}x{}{}\n",
            d.codec.label(),
            d.decoder,
            d.max.0,
            d.max.1,
            if d.ten_bit { ", 10-bit" } else { "" }
        );
    }
    for c in sw.iter().filter(|c| !hw.iter().any(|d| d.codec == **c)) {
        out += &format!("  {} on the processor\n", c.label());
    }
    out += "encoding (Media Foundation, the drivers' own encoders):\n";
    for v in [
        crate::settings::Vendor::Nvidia,
        crate::settings::Vendor::Amd,
        crate::settings::Vendor::Intel,
    ] {
        let list: Vec<&str> = mf::encoders(v).iter().map(|c| c.label()).collect();
        if !list.is_empty() {
            out += &format!("  {v:?}: {}\n", list.join(", "));
        }
    }
    out
}

/// The picture's side of a session: a device on the GPU of the monitor (`--output`), the window shown alone if any,
/// and where the picture is on the desktop (where the TV's input goes, PROTOCOL.md 4i).
pub(crate) struct Picture {
    pub dev: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    pub ctx: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    pub vendor: crate::settings::Vendor,
    output: windows::Win32::Graphics::Dxgi::IDXGIOutput,
    pub window: Option<isize>,
    pub geo: Option<crate::input::Geometry>,
    /// A move's new session (`with_capture_or_later`): its stop ends a wait for the monitor, its `captured` is set
    /// when the capture opens.
    watch: Option<Arc<Signals>>,
    /// The GPU class raised while this picture is shown (gpu_class.rs).
    _class: Option<sys::GpuClass>,
}

impl Picture {
    pub fn new(o: &Options) -> Result<Self, String> {
        // One window alone (wgc.rs), or the monitor (DDA). The window's picture is made on the monitor's GPU: the
        // system brings it over from whichever draws it.
        let window = o.window.as_deref().map(wgc::find).transpose()?;
        let (adapter, output, vendor) =
            dda::find_output(o.output).map_err(|e| format!("monitor {}: {e}", o.output))?;
        let (dev, ctx) = dda::device(&adapter).map_err(|e| format!("D3D11CreateDevice: {e}"))?;
        // The window where it was when the session began.
        let geo = match window {
            Some(h) => wgc::bounds(windows::Win32::Foundation::HWND(h as *mut _)),
            // SAFETY: a COM call on a valid output; the description is an owned value.
            None => unsafe { output.GetDesc() }
                .map(|d| d.DesktopCoordinates)
                .ok(),
        }
        .map(|r| crate::input::Geometry {
            left: r.left,
            top: r.top,
            width: r.right - r.left,
            height: r.bottom - r.top,
        });
        if let Some(h) = window {
            eprintln!("[luch-win] the window \"{}\"", wgc::title(h));
        }
        Ok(Picture {
            dev,
            ctx,
            vendor,
            output,
            window,
            geo,
            watch: None,
            _class: sys::GpuClass::raise(vendor, &adapter),
        })
    }

    /// A picture and its first capture, both made again while the GPU goes away under them (a driver reset or update
    /// in progress: LUCH-43's "DuplicateOutput: … (0x887A0005)" on a device just made; pipeline::remake_while_lost).
    pub fn with_capture(o: &Options) -> Result<(Self, Source), String> {
        crate::pipeline::remake_while_lost(
            crate::pipeline::REMAKE_TRIES,
            crate::pipeline::REMAKE_PAUSE,
            || {
                let p = Picture::new(o)?;
                let c = p.open()?;
                Ok((p, c))
            },
        )
    }

    /// `with_capture`, or the picture alone while another session of this process duplicates the monitor: a show
    /// moved to another TV (PROTOCOL.md 4p) runs alongside the old one until the new TV takes it, and Windows lets a
    /// process duplicate a monitor once. Its capture is opened then (`open` waits for the old one to let go).
    /// Only for a move (`later`): otherwise `with_capture`, its error as it is.
    /// `watch`: the session's signals, kept by the picture of a move's new one (see `watch`).
    pub fn with_capture_or_later(
        o: &Options,
        later: bool,
        watch: Option<&Arc<Signals>>,
    ) -> Result<(Self, Option<Source>), String> {
        if !later {
            return Self::with_capture(o).map(|(p, c)| (p, Some(c)));
        }
        let t = std::time::Instant::now();
        let watched = |mut p: Picture| {
            p.watch = watch.cloned();
            p
        };
        let made = crate::pipeline::remake_while_lost(
            crate::pipeline::REMAKE_TRIES,
            crate::pipeline::REMAKE_PAUSE,
            || {
                let p = watched(Picture::new(o)?);
                let c = p.open_within(std::time::Duration::ZERO)?;
                Ok((p, c))
            },
        );
        match made {
            Ok((p, c)) => Ok((p, Some(c))),
            Err(e) if o.window.is_none() && dda::held_here(&e) => {
                eprintln!(
                    "[luch-win] the monitor is shown to another TV ({e}, {} ms): its picture once that one ends",
                    t.elapsed().as_millis()
                );
                Ok((watched(Picture::new(o)?), None))
            }
            Err(e) => Err(e),
        }
    }

    /// The monitor's (or the window's) size as the desktop has it, without a capture.
    /// A monitor's as Desktop Duplication gives it: its mode, unrotated (a portrait monitor's turned back).
    pub fn desktop_size(&self) -> Result<(u32, u32), String> {
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
        };
        let (w, h) = self
            .geo
            .filter(|g| g.width > 0 && g.height > 0)
            .map(|g| (g.width as u32, g.height as u32))
            .ok_or_else(|| "the monitor's size: not known".to_string())?;
        // SAFETY: a COM call on a valid output; the description is an owned value.
        let turned = self.window.is_none()
            && unsafe { self.output.GetDesc() }.is_ok_and(|d| {
                d.Rotation == DXGI_MODE_ROTATION_ROTATE90
                    || d.Rotation == DXGI_MODE_ROTATION_ROTATE270
            });
        Ok(if turned { (h, w) } else { (w, h) })
    }

    /// What is shown, for following where it is (win/input.rs).
    pub fn shown(&self) -> input::Shown {
        match self.window {
            Some(h) => input::Shown::Window(h),
            // SAFETY: a COM call on a valid output; the description is an owned value.
            None => input::Shown::Monitor(
                unsafe { self.output.GetDesc() }.map_or(0, |d| d.Monitor.0 as isize),
            ),
        }
    }

    pub fn open(&self) -> Result<Source, String> {
        self.open_within(dda::HELD_WAIT)
    }

    /// `open`, the monitor waited for `wait` at most while another session of this process holds it.
    fn open_within(&self, wait: std::time::Duration) -> Result<Source, String> {
        let r = self.open_waiting(wait);
        if let (Ok(_), Some(w)) = (&r, &self.watch) {
            w.captured.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        r
    }

    /// `of` with the games over it followed.
    fn source(&self, of: Of) -> Source {
        let place = match self.window {
            Some(h) => Some(game::Place::Window(h)),
            // SAFETY: a COM call on a valid output; the description is an owned value.
            None => unsafe { self.output.GetDesc() }
                .ok()
                .map(|d| game::Place::Monitor(d.DesktopCoordinates)),
        };
        Source {
            of,
            games: place.and_then(|p| game::Games::follow(&self.dev, &self.ctx, p, self.light())),
        }
    }

    /// Whether the monitor is in HDR now.
    pub fn light(&self) -> hdr::Light {
        hdr::Light::of(&self.output)
    }

    fn open_waiting(&self, wait: std::time::Duration) -> Result<Source, String> {
        let stopped = || {
            self.watch
                .as_ref()
                .is_some_and(|w| w.stop.load(std::sync::atomic::Ordering::Relaxed))
        };
        match self.window {
            Some(h) => wgc::Wgc::open(&self.dev, &self.ctx, h).map(|c| self.source(Of::Window(c))),
            None => {
                // Held by another session of this process for a moment more: the one a move ends (`with_capture_or_later`).
                let since = std::time::Instant::now();
                loop {
                    match dda::Dda::open(&self.dev, &self.ctx, &self.output) {
                        // A session stopped meanwhile (a move called off) does not wait on: the next start gets it.
                        Err(e) if dda::held_here(&e) && since.elapsed() < wait && !stopped() => {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                        }
                        r => return r.map(|c| self.source(Of::Screen(c))),
                    }
                }
            }
        }
    }
}

/// What a show's capture shows, looked at four times a second on a thread of its own (sys::capture_now): kept for
/// `sender_stats`, logged when it changes, told to the person when the one shared window stays minimized for a second
/// (the TV gets the sound alone), and sent to the TV in a `sender_stats` of its own when no frame has gone for a while
/// (no frame, no stats from the pump: the receiver then says why it has no picture, PROTOCOL.md 4). Ends when dropped.
struct CaptureWatch {
    state: Arc<std::sync::atomic::AtomicU8>,
    /// When the pump last sent its stats, ms from `began`.
    sent: Arc<std::sync::atomic::AtomicU64>,
    began: std::time::Instant,
    done: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl CaptureWatch {
    fn start(ctl: crate::control::Stream, window: Option<isize>, tv: String) -> CaptureWatch {
        use crate::monitor::Capture;
        use std::sync::atomic::Ordering;
        let state = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let sent = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let began = std::time::Instant::now();
        let (st, se, d) = (state.clone(), sent.clone(), done.clone());
        let thread = std::thread::spawn(move || {
            let ms = || began.elapsed().as_millis() as u64;
            let mut was = Capture::Screen;
            let (mut hidden_since, mut told) = (None, false);
            let mut idle_said = 0u64;
            while !d.load(Ordering::Relaxed) {
                let now = sys::capture_now(window);
                st.store(now as u8, Ordering::Relaxed);
                if now != was {
                    eprintln!("[luch-win] sender capture: {}", now.wire());
                    was = now;
                }
                if now == Capture::AppHidden {
                    hidden_since.get_or_insert(ms());
                } else {
                    (hidden_since, told) = (None, false);
                }
                if crate::monitor::tell_hidden(hidden_since, ms(), told) {
                    told = true;
                    let text = crate::monitor::hidden_words(&tv, sys::ui_lang());
                    eprintln!("[luch-win] {text}");
                    tray::note(&tv, &text, true);
                }
                // No frame went (and so no stats) for a second and a half: the TV hears why from here.
                let t = ms();
                if t.saturating_sub(se.load(Ordering::Relaxed)) >= 1500
                    && t.saturating_sub(idle_said) >= 1000
                {
                    idle_said = t;
                    let _ = ctl.write_line(&serde_json::json!({"t": "sender_stats", "fps": 0,
                        "mbps": 0, "capture": now.wire()}));
                }
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        });
        CaptureWatch {
            state,
            sent,
            began,
            done,
            thread: Some(thread),
        }
    }

    fn capture(&self) -> crate::monitor::Capture {
        use crate::monitor::Capture;
        match self.state.load(std::sync::atomic::Ordering::Relaxed) {
            1 => Capture::AppHidden,
            2 => Capture::ScreenOff,
            _ => Capture::Screen,
        }
    }

    /// The pump sent its stats now.
    fn sent(&self) {
        self.sent.store(
            self.began.elapsed().as_millis() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

impl Drop for CaptureWatch {
    fn drop(&mut self) {
        self.done.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// What a session shows: a monitor through Desktop Duplication, or one window through Windows.Graphics.Capture; a
/// game's own pictures while a game is all of it (game/).
pub(crate) struct Source {
    of: Of,
    games: Option<game::Games>,
}

enum Of {
    Screen(dda::Dda),
    Window(wgc::Wgc),
}

impl crate::pipeline::Capture for Source {
    type Frame = windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

    fn size(&self) -> (u32, u32) {
        match &self.of {
            Of::Screen(c) => c.size(),
            Of::Window(c) => c.size(),
        }
    }

    fn next(
        &mut self,
        timeout: std::time::Duration,
    ) -> Result<crate::pipeline::Captured<Self::Frame>, crate::pipeline::CaptureError> {
        if let Some(r) = self.games.as_mut().and_then(|g| g.next(timeout)) {
            return r;
        }
        match &mut self.of {
            Of::Screen(c) => c.next(timeout),
            Of::Window(c) => c.next(timeout),
        }
    }

    fn fit(&mut self, want: crate::pipeline::Want) {
        if let Of::Screen(c) = &mut self.of {
            c.fit(want);
        }
        if let Some(g) = &mut self.games {
            g.fit(want);
        }
    }

    fn shown(&self) -> bool {
        match &self.of {
            Of::Screen(c) => c.shown(),
            Of::Window(c) => c.shown(),
        }
    }
}

/// Sound only (PROTOCOL.md 4d): the TV as this PC's speaker, no picture, until `signals.stop`.
pub fn run_sound_only(
    o: &Options,
    signals: Arc<Signals>,
    ui: &mut dyn PairUi,
) -> Result<(), String> {
    // SAFETY: once per thread, before any COM call.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|e| format!("CoInitializeEx: {e}"))?;
    let id = sender_id();
    let target = crate::control::Target {
        to: o.to,
        tls_port: o.tls_port,
        id: o.receiver_id.clone(),
        name: o.receiver_name.clone(),
    };
    let mut ch = if o.guest {
        crate::control::Channel::open(o.to, o.from, &id, &host_name(), &["audio"])
    } else {
        crate::control::Channel::connect(
            &target,
            o.from,
            &id,
            &host_name(),
            &["audio"],
            crate::control::Unpaired::Pair,
            ui,
        )
    }
    .map_err(|e| format!("control channel: {e}"))?;
    let tv = ch.welcome["name"].as_str().unwrap_or("the TV").to_string();
    // Its levels and what it shows for the tray (PROTOCOL.md 4e, 4o), from this welcome and what it pushes.
    let levels_key = crate::levels::key(&o.to);
    crate::levels::board().welcome(&levels_key, &ch.welcome);
    let own_key = levels_key.clone();
    if !ch.welcome["modes"]
        .as_array()
        .is_some_and(|m| m.iter().any(|x| x == "audio"))
    {
        return Err(format!("{tv} cannot play sound only"));
    }
    let codec = crate::sound_format::pick(o.sound_format, &ch.welcome)
        .ok_or(format!("{tv} plays no sound format sent from here"))?;
    let red = crate::sound_format::redundant(codec, [&ch.welcome]);
    let ready = ch.start(
        None,
        Some(&crate::sound_format::start_block(codec)),
        false,
        &mut || ui.asking_on_tv(&tv),
    );
    ui.answered(&tv);
    let ready = ready.map_err(|e| format!("start: {e}"))?;
    // The TV took it: a show moved here ends the old session now (PROTOCOL.md 4p).
    signals
        .started
        .store(true, std::sync::atomic::Ordering::Relaxed);
    if ready.audio_port == 0 {
        return Err(format!("{tv} gave no port for the sound"));
    }
    // The TV's remote for the player here, and what plays told to the TV (PROTOCOL.md 4d), the cover served from here.
    // The control connection's own address (its scope kept) and the TV's as reached (a zoneless link-local one with
    // the scope it answered on): the media go between them (PROTOCOL.md 4).
    let local = ch.local_addr().ok();
    let peer = ch.peer();
    let ctl = ch
        .follow(signals.clone(), move |v| {
            if v["t"] == "media_key" {
                media::press(v["key"].as_str().unwrap_or(""));
            } else {
                crate::show::session_heard(&levels_key, v);
            }
        })
        .map_err(|e| e.to_string())?;
    let _own = crate::show::Own::new(own_key, ctl.clone(), id.clone());
    let playing = now_playing(&ctl, local, o.to.ip());
    let clock = sys::Qpc::new();
    let base = crate::pipeline::Clock::now_us(&clock);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let t = sound::send(
        codec,
        red,
        from_local(local, o.from),
        with_port(peer, ready.audio_port),
        ready.key.clone(),
        base,
        stop.clone(),
    )?;
    while !signals.stop.load(std::sync::atomic::Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = t.join();
    playing.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = ctl.write_line(&serde_json::json!({"t": "stop"}));
    Ok(())
}

/// The latency lab while the session runs (PROTOCOL.md 4j): whenever `signals.latency` turns on, the receiver is
/// asked for its pattern and this PC's page opens in the browser; off, the pattern goes and the page stops being
/// served (it keeps counting with what it has). Ends with the session.
fn latency_lab(
    ctl: crate::control::Stream,
    signals: Arc<Signals>,
    stats: Arc<std::sync::Mutex<serde_json::Value>>,
    mode: &'static str,
    offered: bool,
) -> std::thread::JoinHandle<()> {
    use std::sync::atomic::Ordering;
    std::thread::spawn(move || {
        let mut lab: Option<crate::latency::Lab> = None;
        loop {
            let stop = signals.stop.load(Ordering::Relaxed);
            let want = signals.latency.load(Ordering::Relaxed) && !stop;
            if want && lab.is_none() {
                if !offered {
                    eprintln!("[luch-win] the receiver draws no latency pattern (an older one): this PC's page only");
                }
                let _ = ctl.write_line(&crate::latency::message(true));
                let s = stats.clone();
                match crate::latency::Lab::open(Arc::new(move || {
                    (s.lock().unwrap().clone(), mode.to_string())
                })) {
                    Ok(l) => {
                        eprintln!("[luch-win] latency lab: {} (a click: full screen)", l.url);
                        open_path(std::path::Path::new(&l.url));
                        lab = Some(l);
                    }
                    Err(e) => eprintln!("[luch-win] latency lab: {e}"),
                }
            } else if !want && lab.is_some() {
                let _ = ctl.write_line(&crate::latency::message(false));
                lab = None;
            }
            if stop {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    })
}

/// The receiver's address `to` (its scope kept) at another of its ports.
fn with_port(mut to: SocketAddr, port: u16) -> SocketAddr {
    to.set_port(port);
    to
}

/// The address a media socket goes from: the control connection's own (its scope kept), else the one asked for.
fn from_local(local: Option<SocketAddr>, from: Option<std::net::IpAddr>) -> Option<SocketAddr> {
    local.or(from.map(crate::addr::Local::at))
}

/// Tells the TV what plays here while the session runs; the returned flag ends it. The cover goes out from a file
/// server of its own, reachable from the TV only.
fn now_playing(
    ctl: &crate::control::Stream,
    local: Option<std::net::SocketAddr>,
    tv: std::net::IpAddr,
) -> Arc<std::sync::atomic::AtomicBool> {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server = local.and_then(|at| crate::cast::FileServer::start(at, tv).ok());
    let ctl = ctl.clone();
    media::watch(
        stop.clone(),
        move |m| {
            let _ = ctl.write_line(&m);
        },
        move |path, mime| server.as_ref().map(|s| s.share(path, mime)),
    );
    stop
}
