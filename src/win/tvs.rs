//! This PC's screen and sound for a TV without Luch (tvs/show.rs): the same capture and Media Foundation encoder as
//! a Luch session (Desktop Duplication or one window, NV12 on the GPU, the GPU's own H.264 encoder) and the same
//! WASAPI loopback, each on a thread of its own, every time on the QPC clock.

use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;

use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use super::{audio, mf, sys, Picture};
use crate::cli::Options;
use crate::lang::Lang;
use crate::pipeline::{Capture, Clock, Encoder, Signals};
use crate::settings::LowLatency;
use crate::tvs::show::{Au, Encode, OnAu, OnPcm, Source};

/// What the TV ways need of Windows, set once at start: Media Foundation's AAC, and which addresses are Wi-Fi.
pub fn init() {
    super::aac::register();
    crate::tvs::set_wireless(sys::is_wifi);
    super::still::init();
}

pub struct WinSource {
    o: Options,
    screen: (u32, u32),
    software_only: bool,
    clock: sys::Qpc,
    /// Started for a move: may wait for the monitor the old session still captures.
    handover: bool,
}

impl WinSource {
    /// The monitor (or the window) of `o`, its size read now.
    pub fn new(o: &Options) -> Result<Self, String> {
        Self::new_as(o, false)
    }

    /// `new`, for a move (`handover`, PROTOCOL.md 4p): the monitor may still be captured by the old session.
    pub fn new_as(o: &Options, handover: bool) -> Result<Self, String> {
        // SAFETY: joins the multithreaded apartment; a second call on this thread is harmless.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        sys::dpi_aware();
        let (pic, first) = Picture::with_capture_or_later(o, handover, None)?;
        let screen = match first {
            Some(c) => c.size(),
            None => pic.desktop_size()?,
        };
        Ok(WinSource {
            o: o.clone(),
            screen,
            software_only: mf::software_only(pic.vendor),
            clock: sys::Qpc::new(),
            handover,
        })
    }
}

impl Source for WinSource {
    fn now_us(&self) -> u64 {
        self.clock.now_us()
    }

    fn screen(&self) -> (u32, u32) {
        self.screen
    }

    fn software_only(&self) -> bool {
        self.software_only
    }

    fn picture(
        &self,
        e: Encode,
        signals: Arc<Signals>,
        mut on: OnAu,
    ) -> Result<JoinHandle<()>, String> {
        let (o, handover) = (self.o.clone(), self.handover);
        // The encoder is made on the thread that uses it; whether it could be is sent back before frames flow.
        let (ready_tx, ready) = mpsc::channel::<Result<(), String>>();
        let t = std::thread::Builder::new()
            .name("luch-tv-picture".into())
            .spawn(move || {
                // SAFETY: once per thread, before any COM call.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                let _session = sys::SessionGuard::start();
                let _mmcss = sys::Mmcss::capture();
                let set_up = || -> Result<_, String> {
                    // The monitor still shown to the TV a move leaves (PROTOCOL.md 4p): captured once that ends.
                    let (pic, first) =
                        Picture::with_capture_or_later(&o, handover, Some(&signals))?;
                    let size = match &first {
                        Some(c) => c.size(),
                        None => pic.desktop_size()?,
                    };
                    let mut s = LowLatency::new(e.width, e.height, e.fps, crate::codec::Codec::Avc);
                    s.kbps = e.kbps;
                    s.baseline = e.baseline;
                    s.buffered = e.buffered;
                    let enc = mf::MfEncoder::new(&pic.dev, &pic.ctx, size, &s, pic.vendor)
                        .map_err(|e| format!("encoder: {e}"))?;
                    eprintln!(
                        "[luch-win] TV picture: {}x{} -> {}x{} H.264{} {} kbit/s with {}",
                        size.0,
                        size.1,
                        e.width,
                        e.height,
                        if e.baseline { " baseline" } else { "" },
                        e.kbps,
                        enc.name()
                    );
                    Ok((pic, first, enc, s, size))
                };
                let (pic, first, mut enc, s, size) = match set_up() {
                    Ok(x) => {
                        let _ = ready_tx.send(Ok(()));
                        x
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                // Held by the session a move ends: waited for, for as long as this one runs (the new TV may take
                // the show only once it plays, as a DLNA TV does).
                let clock = sys::Qpc::new();
                // Held by the session a move ends: still black pictures meanwhile, so a TV that probes its stream
                // before it plays (DLNA) finds a picture (pipeline::while_held).
                let first = match first {
                    Some(c) => c,
                    None => {
                        let black = match super::dda::black(&pic.dev, size) {
                            Ok(b) => b,
                            Err(e) => {
                                signals.fail(format!("Screen capture stopped: {e}"));
                                return;
                            }
                        };
                        let r = crate::pipeline::while_held(
                            &signals,
                            super::dda::HELD_WAIT,
                            || match pic.open_within(std::time::Duration::ZERO) {
                                Err(e) if super::dda::held_here(&e) => Ok(None),
                                r => r.map(Some),
                            },
                            || {
                                let p = crate::pipeline::Encoder::encode(&mut enc, &black, true)?;
                                on(Au {
                                    data: p.data.clone(),
                                    idr: p.idr,
                                    pts_us: clock.now_us(),
                                });
                                Ok(())
                            },
                        );
                        match r {
                            // Another size than the desktop said (the mode changed meanwhile): scaled into the
                            // stream's frame, as a capture opened again is.
                            Ok(Some(c)) if c.size() != size => {
                                if let Err(e) = enc.new_input(c.size()) {
                                    signals.fail(format!("Screen capture stopped: {e}"));
                                    return;
                                }
                                c
                            }
                            Ok(Some(c)) => c,
                            Ok(None) => return,
                            Err(e) => {
                                eprintln!("[luch-win] TV picture: {e}");
                                signals.fail(format!("Screen capture stopped: {e}"));
                                return;
                            }
                        }
                    }
                };
                // An encoder that breaks: the next H.264 one goes on from a keyframe (pump_one_codec).
                let r = super::pump_one_codec(
                    &o,
                    pic,
                    first,
                    &mut enc,
                    &s,
                    &clock,
                    e.fps,
                    &signals,
                    |p, at, _| {
                        on(Au {
                            data: p.data.clone(),
                            idr: p.idr,
                            pts_us: at,
                        })
                    },
                );
                // The picture is gone: an error ends the session with its reason; the window closed, or a stop, with
                // none.
                match r {
                    Err(e) => {
                        eprintln!("[luch-win] TV picture: {e}");
                        signals.fail(format!("Screen capture stopped: {e}"));
                    }
                    Ok(_) => signals
                        .stop
                        .store(true, std::sync::atomic::Ordering::Relaxed),
                }
            })
            .map_err(|e| e.to_string())?;
        match ready.recv() {
            Ok(Ok(())) => Ok(t),
            Ok(Err(e)) => {
                let _ = t.join();
                Err(e)
            }
            Err(_) => Err("the picture's thread ended".into()),
        }
    }

    fn sound(&self, signals: Arc<Signals>, mut on: OnPcm) -> Result<JoinHandle<()>, String> {
        std::thread::Builder::new()
            .name("luch-tv-sound".into())
            .spawn(move || {
                // SAFETY: once per thread, before WASAPI.
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                audio::loopback_lasting(
                    &signals.stop,
                    |pcm, qpc_100ns, _lost| on(pcm, qpc_100ns / 10),
                    |e| {
                        // The picture goes on without it; a speaker has nothing else.
                        let on = signals.pictured.load(std::sync::atomic::Ordering::Relaxed);
                        if on {
                            super::tray::sound_lost(&e.to_string());
                        } else {
                            signals.fail(format!("{}{e}", crate::sound_again::STOPPED));
                        }
                        on
                    },
                );
            })
            .map_err(|e| e.to_string())
    }
}

/// What a session from the command line (`luch-win other`) says: its steps in the console, a code asked for read
/// from the console and asked again with why when mistyped (none when there is no console: the session then gives up,
/// as a person closing the window).
struct ConsoleUi;

impl crate::tvs::show::Ui for ConsoleUi {
    fn step(&self, s: crate::tvs::show::Step) {
        eprintln!("[luch-win] {s:?}");
    }

    fn code(&self, c: crate::tvs::show::Code) -> Option<String> {
        eprintln!("[luch-win] the TV asks for {c:?}: type it and Enter");
        crate::tvs::show::console_code(c, &mut std::io::stdin().lock(), &mut |why| {
            eprintln!("[luch-win] {why}")
        })
    }
}

/// `luch-win other`: the TVs without Luch heard on the LAN, or a show to one of them (by a part of its name, its
/// address or its id, on `--way` or its best way) for `--seconds`, as the tray's menu starts it. For testing.
pub fn other_command(c: &crate::cli::Other) -> Result<(), String> {
    use crate::tvs::{best_for, Entry, Group};
    init();
    let lans: Vec<std::net::Ipv4Addr> = sys::lan_addresses().into_iter().map(|l| l.0).collect();
    let all = crate::tvs::find(&lans, crate::tvs::LOOK);
    let who = c.who.to_lowercase();
    let row: Vec<crate::tvs::Device> = all
        .iter()
        .filter(|d| {
            who.is_empty()
                || d.name.to_lowercase().contains(&who)
                || d.address.to_string() == who
                || d.id.to_lowercase() == who
        })
        .cloned()
        .collect();
    if c.who.is_empty() || row.is_empty() {
        // The same list as `luch-win tvs`, one line per TV, then each way of each.
        for l in crate::tvs::media::listing(&all, &[]) {
            println!("{l}");
        }
        for d in &all {
            let e = Entry::from(d);
            println!(
                "  {}\t{}\t{}:{}\t{}\t{}\t{:?}",
                e.kind.as_str(),
                d.name,
                d.address,
                d.port,
                d.model,
                d.id,
                e.can
            );
        }
        return if c.who.is_empty() {
            Ok(())
        } else {
            Err(format!("no TV without Luch is {}", c.who))
        };
    }
    let g = Group {
        ways: row.iter().map(Entry::from).collect(),
    };
    let pick = match &c.way {
        Some(w) => g.ways.iter().find(|e| e.kind.as_str() == w.as_str()),
        None => best_for(&g, if c.sound_only { "audio" } else { "mirror" }),
    }
    .ok_or(format!("{} has no such way", c.who))?;
    let d = row
        .iter()
        .find(|d| d.id == pick.id)
        .cloned()
        .ok_or("gone")?;
    eprintln!(
        "[luch-win] {} by {} at {}:{}",
        d.name,
        d.kind.as_str(),
        d.address,
        d.port
    );
    let signals = Arc::new(Signals::default());
    if c.seconds > 0 {
        let (sig, secs) = (signals.clone(), c.seconds);
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(secs));
            eprintln!("[luch-win] {secs} s: stopped here");
            sig.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    let o = &c.options;
    let src = Arc::new(WinSource::new(o)?);
    let opts = crate::tvs::show::Options {
        sound: o.sound,
        sound_only: c.sound_only,
        kbps: o.kbps,
        sender_id: super::sender_id(),
        host: super::host_name(),
        dir: crate::pair::config_dir().map_err(|e| e.to_string())?,
        cast_way: all
            .iter()
            .find(|x| x.control == crate::tvs::Control::Cast && x.address == d.address)
            .cloned(),
    };
    let t0 = std::time::Instant::now();
    let r = crate::tvs::show::run(&d, &opts, src, Arc::new(ConsoleUi), signals)?;
    println!("ended after {:.1} s: {r}", t0.elapsed().as_secs_f64());
    Ok(())
}

// ---------- the command line: `tvs` and `play` ----------

/// The TVs without Luch on the LANs, and the addresses of the Luch receivers (whose other ways are theirs), asked at
/// once.
fn found() -> (Vec<crate::tvs::Device>, Vec<std::net::IpAddr>) {
    found_in(crate::tvs::LOOK)
}

/// What answers within `wait`: a projector's AirPlay responder can take a few seconds.
fn found_in(wait: std::time::Duration) -> (Vec<crate::tvs::Device>, Vec<std::net::IpAddr>) {
    let lans: Vec<std::net::Ipv4Addr> = sys::lan_addresses().into_iter().map(|l| l.0).collect();
    let luch = std::thread::spawn(|| {
        sys::find_receivers(false)
            .into_iter()
            .map(|(f, _)| f.to.ip())
            .collect::<Vec<_>>()
    });
    let devices = crate::tvs::find(&lans, wait);
    (devices, luch.join().unwrap_or_default())
}

/// `luch-win tvs`: one line per TV without Luch: name, address, id, its ways, what it does from here.
pub fn list_command() -> Result<(), String> {
    let (devices, luch) = found();
    let lines = crate::tvs::media::listing(&devices, &luch);
    if lines.is_empty() {
        eprintln!("no TVs without Luch found (the same network? the firewall allowing luch-win?)");
    }
    for l in lines {
        println!("{l}");
    }
    Ok(())
}

static CTRL_C: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

unsafe extern "system" fn on_ctrl_c(_: u32) -> windows::core::BOOL {
    CTRL_C.store(true, std::sync::atomic::Ordering::Relaxed);
    true.into()
}

/// `luch-win play TV ITEM...`: the TV plays it itself, its states said here, until it ends there or Ctrl-C stops it.
pub fn play_command(p: &crate::cli::Play) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    init();
    let (mut devices, luch) = found();
    let way = p.way.as_deref().and_then(crate::tvs::Kind::parse);
    let (row, d) = match crate::tvs::media::pick(&devices, &luch, &p.tv, way) {
        Ok(r) => r,
        // Not heard yet (the way asked, or the TV): listened to longer once.
        Err(_) => {
            let (more, _) = found_in(std::time::Duration::from_secs(8));
            for m in more {
                if !devices.iter().any(|d| d.id == m.id) {
                    devices.push(m);
                }
            }
            crate::tvs::media::pick(&devices, &luch, &p.tv, way)?
        }
    };
    let what = crate::tvs::media::what(&p.items)?;
    let player = crate::tvs::media::Player::new()?
        .with_fetch(Arc::new(super::http::WinHttp::new()?))
        .with_pages(super::pdf::pages_of())
        .with_cast_way({
            let devices = devices.clone();
            Arc::new(move |d| crate::tvs::media::cast_way_in(&devices, d))
        });
    let player = match crate::pair::config_dir() {
        Ok(dir) => player.with_airplay(dir, super::sender_id(), super::host_name()),
        Err(_) => player,
    };
    let (tx, rx) = mpsc::channel::<serde_json::Value>();
    let tx = std::sync::Mutex::new(tx);
    let tell = Arc::new(move |v: serde_json::Value| {
        let _ = tx.lock().unwrap().send(v);
    });
    // SAFETY: a handler of ours that only sets a flag.
    let _ =
        unsafe { windows::Win32::System::Console::SetConsoleCtrlHandler(Some(on_ctrl_c), true) };
    let kind = player.start(&row, &d, what, p.interval.map(f64::from), tell)?;
    let player = Arc::new(player);
    // `luch-win playing` from another console.
    let _served = {
        let (player, id) = (player.clone(), row.clone());
        let row = id.clone();
        let on: crate::tvs::remote::On = Arc::new(move |ask: serde_json::Value| {
            let none = || "it is no longer playing".to_string();
            if ask["t"] == "volume" {
                return player.volume(&row, ask).ok_or_else(none)?;
            }
            match ask["do"].as_str() {
                Some("stop") => player.stop(&row).ok_or_else(none)?,
                Some("state") => player.state(&row).ok_or_else(none),
                _ => player.cmd(&row, ask).ok_or_else(none)?,
            }
        });
        crate::tvs::remote::dir()
            .and_then(|dir| {
                crate::tvs::remote::serve(&dir, &id, &d.name, on).map_err(|e| e.to_string())
            })
            .map_err(|e| eprintln!("[luch-win] `luch-win playing` will not reach this play: {e}"))
            .ok()
    };
    eprintln!(
        "{} plays the {kind} over {}; Ctrl-C stops it, `luch-win playing` tells it what to do",
        d.name,
        crate::ways::name(d.kind.way(), Lang::En)
    );
    let mut last = String::new();
    // What the TV said went wrong, if it did: the play's end is a failure then.
    let mut failure: Option<String> = None;
    loop {
        if CTRL_C.swap(false, Ordering::Relaxed) {
            player.stop(&row);
        }
        let Ok(v) = rx.recv_timeout(std::time::Duration::from_millis(200)) else {
            continue;
        };
        let line = match v["state"].as_str().unwrap_or("") {
            "stopped" => {
                eprintln!("stopped ({})", v["reason"].as_str().unwrap_or("?"));
                let end = crate::tvs::play_ended(&v, failure.as_deref());
                // A failure is said once, by main.
                if let (Ok(()), Some(d)) = (&end, v["detail"].as_str().filter(|d| !d.is_empty())) {
                    eprintln!("{d}");
                }
                return end;
            }
            "error" => {
                let d = v["detail"].as_str().unwrap_or("?").to_string();
                failure = Some(d.clone());
                format!("error: {d}")
            }
            s => match (v["photo_index"].as_u64(), v["photos"].as_u64()) {
                (Some(i), Some(n)) => format!("{s}: photo {} of {n}", i + 1),
                _ => match (v["pos"].as_f64(), v["dur"].as_f64()) {
                    (Some(pos), Some(dur)) => format!("{s} {pos:.0}/{dur:.0} s"),
                    (Some(pos), None) => format!("{s} {pos:.0} s"),
                    _ => s.to_string(),
                },
            },
        };
        if line != last {
            eprintln!("{line}");
            last = line;
        }
    }
}
