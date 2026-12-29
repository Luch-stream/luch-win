//! luch-win: mirror this Windows PC's screen to a Luch receiver, or show files on it. See docs/windows.md.
//! Without arguments it is Luch in the notification area; with them, a command line tool.

// A program of the notification area opens no console window; a command typed in one writes to it (main).
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;

// Printing that never panics on a closed pipe (lib.rs, LUCH-49).
#[allow(unused_imports)]
use luch_win::{eprint, eprintln, print, println};

use luch_win::cast::{self, Step};
use luch_win::cli::{self, Command};
use luch_win::gather;
use luch_win::lang::Lang;

fn main() {
    // Panics, fatal exceptions and the failures below reach the developers by themselves (crash.rs; the tray's
    // Send Crash Reports Automatically turns it off).
    luch_win::crash::install("luch-win", env!("CARGO_PKG_VERSION"));
    // Every connection to a TV from the LAN it is on, whatever a VPN does with the default route (PROTOCOL.md 2).
    // IPv6 too: a link-local receiver's scope, the interface a socket is bound to, the LANs a zoneless link-local
    // address is tried on.
    #[cfg(windows)]
    {
        luch_win::control::set_local_for(luch_win::win::sys::local_for);
        luch_win::control::set_local_for_scoped(luch_win::win::sys::local_for_scoped);
        luch_win::addr::set_interface_of(luch_win::win::sys::interface_of);
        luch_win::addr::set_lan_scopes(luch_win::win::sys::lan_scopes);
        // Each of a receiver's addresses raced from the LAN address on its own network.
        luch_win::addr::set_local_for_way(luch_win::win::sys::local_for_scoped);
    }
    // A browser starting the extension's host gives it pipes: no console for it.
    #[cfg(windows)]
    if std::env::args().len() > 1
        && !luch_win::browser::started_by_browser(&std::env::args().skip(1).collect::<Vec<_>>())
    {
        attach_console();
    }
    let cmd = match cli::command(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    // The commands whose failure is a session's or a feature's, not a mistyped name or a TV that is off.
    let component = match &cmd {
        Command::Mirror(_) | Command::Sound(_) | Command::Group(_) => Some("session"),
        Command::Tray => Some("tray"),
        Command::Receive(_) => Some("receive"),
        Command::Web(_) => Some("web"),
        Command::Play(_) => Some("tv"),
        _ => None,
    };
    let result = match cmd {
        Command::Cast(c) => show(c),
        #[cfg(windows)]
        Command::Mirror(o) => luch_win::win::run(&o),
        #[cfg(windows)]
        Command::InstallShell(r) => luch_win::win::shell::install(r).map(|list| {
            let names: Vec<_> = list.iter().map(|r| r.name.as_str()).collect();
            println!(
                "Show on TV is in Explorer's menu (Windows 11: Show more options) and in Send To, for: {}",
                names.join(", ")
            );
        }),
        #[cfg(windows)]
        Command::Wake { who, set } => luch_win::win::wake_command(
            who.as_deref(),
            set.as_ref().map(|(k, v)| (k.as_str(), v.as_str())),
        ),
        #[cfg(windows)]
        Command::Browser(op) => match op {
            cli::BrowserOp::Install => luch_win::win::browser::install().map(|keys| {
                println!(
                    "the Luch extension can reach luch-win now (restart the browser); written: {}",
                    keys.join(", ")
                )
            }),
            cli::BrowserOp::Uninstall => luch_win::win::browser::uninstall(),
            cli::BrowserOp::InstallForAll => luch_win::win::browser::install_for_all().map(|keys| {
                println!("the Luch extension can reach luch-win for every user; written: {}", keys.join(", "))
            }),
            cli::BrowserOp::UninstallForAll => luch_win::win::browser::uninstall_for_all(),
            cli::BrowserOp::Host => luch_win::win::browser::host(),
        },
        #[cfg(windows)]
        Command::Report(r) => luch_win::win::report_command(&r),
        #[cfg(windows)]
        Command::Reports { log, keep_names } => luch_win::win::reports_command(log, !keep_names),
        #[cfg(windows)]
        Command::Group(g) => luch_win::win::group_command(&g),
        #[cfg(windows)]
        Command::SpeakersGuard(pid) => luch_win::win::speakers::guard(pid),
        #[cfg(windows)]
        Command::Present(c) => luch_win::win::present_command(&c),
        #[cfg(windows)]
        Command::Other(c) => luch_win::win::tvs::other_command(&c),
        #[cfg(windows)]
        Command::Windows => {
            luch_win::win::sys::dpi_aware();
            for (h, title) in luch_win::win::wgc::windows() {
                println!("{h}\t{title}");
            }
            Ok(())
        }
        #[cfg(windows)]
        Command::Add(text) => luch_win::win::add_tv(&text).map(|(name, remark)| {
            println!("added {name}: it is listed in the menu and in Explorer's Show on TV");
            if let Some(r) = remark {
                eprintln!("{r}");
            }
        }),
        #[cfg(windows)]
        Command::UninstallShell => luch_win::win::shell::uninstall(),
        #[cfg(windows)]
        Command::UninstallShellIfMine => luch_win::win::shell::uninstall_if_mine(),
        #[cfg(windows)]
        Command::Update { check } => luch_win::win::update::command(check),
        #[cfg(windows)]
        Command::Tray => luch_win::win::tray::run(),
        #[cfg(windows)]
        Command::Receive(o) => luch_win::win::receive::run(&o),
        #[cfg(windows)]
        Command::Ask(who) => luch_win::win::ask_for::command(who.as_deref()),
        #[cfg(windows)]
        Command::Web(w) => luch_win::win::web::command(&w),
        #[cfg(windows)]
        Command::Sound(o) => luch_win::win::run_sound(&o),
        #[cfg(windows)]
        Command::Tv { to, msg, answer } => luch_win::win::tv_command(to, &msg, answer).map(|v| println!("{v}")),
        #[cfg(windows)]
        Command::List { scan } => {
            let lans = luch_win::win::sys::lan_addresses();
            eprintln!("asking from: {}", lans.iter().map(|l| l.0.to_string()).collect::<Vec<_>>().join(", "));
            let found = luch_win::win::sys::find_receivers(scan);
            luch_win::win::wake::remember(&found.iter().map(|f| f.0.clone()).collect::<Vec<_>>());
            if found.is_empty() {
                eprintln!("no receivers found (Luch open on the TV? the same network? the firewall allowing luch-win?)");
            }
            for (f, via) in found {
                println!("{}\t{}\t{}\t{:?}", f.name, f.to, f.model, via);
            }
            Ok(())
        }
        #[cfg(windows)]
        Command::Tvs => luch_win::win::tvs::list_command(),
        #[cfg(windows)]
        Command::Play(p) => luch_win::win::tvs::play_command(&p),
        Command::Playing { tv, ask } => luch_win::tvs::remote::dir()
            .and_then(|dir| luch_win::tvs::remote::tell(&dir, tv.as_deref(), &ask))
            .map(|v| println!("{v}")),
        #[cfg(windows)]
        Command::Diag => {
            luch_win::win::sys::dpi_aware();
            print!("{}", luch_win::win::dda::diag());
            print!("{}", luch_win::win::codecs_diag());
            let clock = luch_win::win::sys::Qpc::new();
            let now = luch_win::win::media::read(&clock);
            println!("playing now: {}", now.message(now.at_us, None));
            Ok(())
        }
        #[cfg(not(windows))]
        _ => Err("only cast works off Windows; on Linux use luchd".into()),
    };
    if let Err(e) = result {
        eprintln!("luch-win: {e}");
        if let Some(c) = component.filter(|_| !luch_win::pair::persons_answer(&e.to_string())) {
            luch_win::crash::error(c, &e.to_string());
            luch_win::crash::wait(std::time::Duration::from_secs(3));
        }
        std::process::exit(1);
    }
}

/// Typed in a console: its output goes there (a GUI-subsystem program has none of its own). Output redirected to a
/// file or pipe keeps going there.
#[cfg(windows)]
fn attach_console() {
    use windows::Win32::System::Console::{
        AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
    };
    // SAFETY: plain Win32 calls without pointers.
    unsafe {
        let redirected =
            GetStdHandle(STD_ERROR_HANDLE).is_ok_and(|h| !h.is_invalid() && !h.0.is_null());
        if !redirected {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// The id kept for this PC and its name, as the mirroring session says them.
fn identity() -> (String, String) {
    #[cfg(windows)]
    return (luch_win::win::sender_id(), luch_win::win::host_name());
    #[cfg(not(windows))]
    (
        cast::token(),
        std::env::var("HOSTNAME").unwrap_or_else(|_| "luch-win".into()),
    )
}

/// `cast`: until the receiver is done with the files (this process serves them).
fn show(c: cli::Cast) -> Result<(), String> {
    #[cfg(windows)]
    if c.shell {
        luch_win::win::shell::hide_console();
    }
    let files = if c.shell {
        match gather::gather(gather::PORT, c.files, gather::QUIET) {
            Some(all) => all,
            None => return Ok(()),
        }
    } else {
        c.files
    };
    let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
    let (id, host) = identity();
    let shell = c.shell;
    // Explorer's Show on TV has no console: a TV not paired yet asks for its code in a window.
    #[cfg(windows)]
    let mut window = luch_win::win::code::WindowUi::default();
    let mut console = luch_win::control::ConsoleUi;
    #[cfg(windows)]
    let ui: &mut dyn luch_win::control::PairUi = if shell { &mut window } else { &mut console };
    #[cfg(not(windows))]
    let ui: &mut dyn luch_win::control::PairUi = &mut console;
    // From Explorer, a notice on this PC while the TV asks its person to Allow.
    #[cfg(windows)]
    let mut notice: Option<luch_win::win::prompt::Asked> = None;
    let r = cast::run(c.to, c.from, &files, &id, &host, ui, &mut |s| {
        #[cfg(windows)]
        if shell {
            notice = match s {
                Step::WaitingForAllow => Some(luch_win::win::code::allow_notice("", false)),
                Step::NotShown(_) => Some(luch_win::win::code::not_shown_notice()),
                Step::Showing(_) => None,
            };
        }
        if !shell {
            eprintln!(
                "{}",
                match s {
                    Step::WaitingForAllow => "allow this PC on the TV".to_string(),
                    Step::NotShown(_) => luch_win::tvs::words::get(Lang::En).not_shown.to_string(),
                    Step::Showing(kind) => format!("on the TV ({kind}); Ctrl-C ends it"),
                }
            );
        }
    });
    #[cfg(windows)]
    if let (Err(e), true) = (&r, shell) {
        let said = cast::said(e, luch_win::win::sys::ui_lang());
        if e == cast::NOBODY_OPENED {
            luch_win::win::shell::info(&said);
        } else {
            luch_win::win::shell::message(&said);
        }
    }
    r
}
