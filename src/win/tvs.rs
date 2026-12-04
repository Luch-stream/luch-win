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
