//! The calibration's microphone (calibrate.rs) on Windows: the default input through WASAPI (audio.rs), mixed to
//! mono, each buffer's first sample stamped with its capture time on the group's pts clock (QPC, from the group's
//! start), on a thread of its own until stopped.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use super::audio::{self, CHANNELS, RATE};
use crate::calibrate::{Mic, Recording};

pub struct Wasapi {
    /// The group's pts clock starts here, QPC µs.
    base_us: u64,
    rec: Arc<Mutex<Recording>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    failed: Arc<Mutex<Option<String>>>,
}

impl Wasapi {
    pub fn new(base_us: u64) -> Wasapi {
        Wasapi {
            base_us,
            rec: Arc::new(Mutex::new(Recording::default())),
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            failed: Arc::new(Mutex::new(None)),
        }
    }
}

impl Mic for Wasapi {
    fn start(&mut self) -> Result<(), String> {
        *self.rec.lock().unwrap() = Recording {
            samples: Vec::with_capacity(RATE as usize * 30),
            rate: RATE as f64,
            anchors: Vec::new(),
        };
        self.stop.store(false, Ordering::Relaxed);
        let (rec, stop, failed, base) = (
            self.rec.clone(),
            self.stop.clone(),
            self.failed.clone(),
            self.base_us as f64,
        );
        self.thread = Some(std::thread::spawn(move || {
            // SAFETY: once on this thread, before WASAPI.
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let r = audio::microphone(&stop, |pcm, qpc_100ns| {
                let mut r = rec.lock().unwrap();
                let at = r.samples.len();
                r.anchors.push((at, qpc_100ns as f64 / 10.0 - base));
                let ch = CHANNELS as usize;
                r.samples
                    .extend(pcm.chunks(ch).map(|f| f.iter().sum::<f32>() / ch as f32));
            });
            if let Err(e) = r {
                *failed.lock().unwrap() = Some(format!("the microphone: {e}"));
            }
        }));
        // A microphone that cannot open says so at once.
        std::thread::sleep(std::time::Duration::from_millis(300));
        match self.failed.lock().unwrap().take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn recording(&self) -> Recording {
        self.rec.lock().unwrap().clone()
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On Windows only, with a microphone (run with --ignored on the PC): a second of the default input, stamped.
    #[test]
    #[ignore]
    fn the_microphone_records_with_its_times() {
        let clock = crate::win::sys::Qpc::new();
        let base = crate::pipeline::Clock::now_us(&clock);
        let mut mic = Wasapi::new(base);
        mic.start().unwrap();
        std::thread::sleep(std::time::Duration::from_secs(1));
        mic.stop();
        let r = mic.recording();
        let n = r.samples.len();
        // The second, and the 0.3 s `start` waits for a microphone that cannot open.
        assert!((52_000..70_000).contains(&n), "{n} samples in 1.3 s");
        assert!(r.anchors.len() > 50, "{} buffers", r.anchors.len());
        let (first, last) = (r.anchors[0], *r.anchors.last().unwrap());
        let rate = (last.0 - first.0) as f64 / ((last.1 - first.1) / 1e6);
        assert!(
            (rate - 48_000.0).abs() < 500.0,
            "{rate} samples a second by the stamps"
        );
        assert!(first.1 > 0.0 && first.1 < 1_000_000.0, "{first:?}");
        eprintln!(
            "{n} samples, {} buffers, peak {}",
            r.anchors.len(),
            r.peak()
        );
    }
}
