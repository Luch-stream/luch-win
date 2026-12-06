//! This PC's screen and sound for a TV without Luch (tvs/show.rs): the same capture and Media Foundation encoder as
//! a Luch session (Desktop Duplication or one window, NV12 on the GPU, the GPU's own H.264 encoder) and the same
//! WASAPI loopback, each on a thread of its own, every time on the QPC clock.

use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;

use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use super::{audio, mf, sys, Picture};
use crate::cli::Options;
use crate::pipeline::{pump, Capture, Clock, Encoder, Signals};
use crate::settings::LowLatency;
use crate::tvs::show::{Au, Encode, OnAu, OnPcm, Source};

/// What the TV ways need of Windows, set once at start: Media Foundation's AAC, and which addresses are Wi-Fi.
pub fn init() {
    super::aac::register();
    crate::tvs::set_wireless(sys::is_wifi);
}

pub struct WinSource {
    o: Options,
    screen: (u32, u32),
    clock: sys::Qpc,
}

impl WinSource {
    /// The monitor (or the window) of `o`, its size read now.
    pub fn new(o: &Options) -> Result<Self, String> {
        // SAFETY: joins the multithreaded apartment; a second call on this thread is harmless.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        sys::dpi_aware();
        let screen = Picture::new(o)?.open()?.size();
        Ok(WinSource {
            o: o.clone(),
            screen,
            clock: sys::Qpc::new(),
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

    fn picture(
        &self,
        e: Encode,
        signals: Arc<Signals>,
        mut on: OnAu,
    ) -> Result<JoinHandle<()>, String> {
        let o = self.o.clone();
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
                    let pic = Picture::new(&o)?;
                    let first = pic.open()?;
                    let mut s = LowLatency::new(e.width, e.height, e.fps, crate::codec::Codec::Avc);
                    s.kbps = e.kbps;
                    s.baseline = e.baseline;
                    let enc = mf::MfEncoder::new(&pic.dev, &pic.ctx, first.size(), &s, pic.vendor)
                        .map_err(|e| format!("encoder: {e}"))?;
                    eprintln!(
                        "[luch-win] TV picture: {}x{} -> {}x{} H.264{} {} kbit/s with {}",
                        first.size().0,
                        first.size().1,
                        e.width,
                        e.height,
                        if e.baseline { " baseline" } else { "" },
                        e.kbps,
                        enc.name()
                    );
                    Ok((pic, first, enc))
                };
                let (pic, first, mut enc) = match set_up() {
                    Ok(x) => {
                        let _ = ready_tx.send(Ok(()));
                        x
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut first = Some(first);
                let open = || match first.take() {
                    Some(c) => Ok(c),
                    None => pic.open(),
                };
                let clock = sys::Qpc::new();
                let r = pump(open, &mut enc, &clock, e.fps, &signals, |p, at, _| {
                    on(Au {
                        data: p.data.clone(),
                        idr: p.idr,
                        pts_us: at,
                    })
                });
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
                let r = audio::loopback(&signals.stop, |pcm, qpc_100ns, _lost| {
                    on(pcm, qpc_100ns / 10)
                });
                if let Err(e) = r {
                    eprintln!("[luch-win] TV sound: {e}");
                    signals.fail(format!("Sound capture stopped: {e}"));
                }
            })
            .map_err(|e| e.to_string())
    }
}

/// What a session from the command line (`luch-win other`) says: its steps in the console, a code asked for read
/// from the console (none when there is no console: the session then gives up, as a person closing the window).
struct ConsoleUi;

impl crate::tvs::show::Ui for ConsoleUi {
    fn step(&self, s: crate::tvs::show::Step) {
        eprintln!("[luch-win] {s:?}");
    }

    fn code(&self, c: crate::tvs::show::Code) -> Option<String> {
        eprintln!("[luch-win] the TV asks for {c:?}: type it and Enter");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).ok()?;
        Some(line.trim().to_string()).filter(|l| !l.is_empty())
    }
}

/// `luch-win other`: the TVs without Luch heard on the LAN, or a show to one of them (by a part of its name, its
/// address or its id, on `--way` or its best way) for `--seconds`, as the tray's menu starts it. For testing.
pub fn other_command(c: &crate::cli::Other) -> Result<(), String> {
    use crate::tvs::{best_for, Entry, Group};
    init();
    let lans: Vec<std::net::Ipv4Addr> = sys::lan_addresses().into_iter().map(|l| l.0).collect();
    let all = crate::tvs::mdns::browse(&lans, std::time::Duration::from_millis(3000))
        .map_err(|e| format!("mDNS: {e}"))?;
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
        for d in &all {
            let e = Entry::from(d);
            println!(
                "{}\t{}\t{}:{}\t{}\t{}\t{:?}",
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
    };
    let t0 = std::time::Instant::now();
    let r = crate::tvs::show::run(&d, &opts, src, Arc::new(ConsoleUi), signals)?;
    println!("ended after {:.1} s: {r}", t0.elapsed().as_secs_f64());
    Ok(())
}
