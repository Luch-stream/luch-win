//! A session's sound on this PC's speakers: packets go into the playout (receiver/playout.rs) as they come, and the
//! speakers' thread asks it for exactly what the device needs, when the device needs it. WASAPI in shared mode,
//! event driven, 48 kHz float stereo (the engine converting to the device's own format), on the engine's least
//! period where Windows has IAudioClient3 (often 128 to 480 frames), else on the device's 10 ms. The device is kept
//! a period ahead plus a margin for this thread's wake-up (`keep`): the playout holds what the network needs, the
//! device no more than it must. The thread joins MMCSS "Pro Audio", and so does the one that feeds the playout.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::receiver::pcm::PcmIn;
use crate::receiver::playout::{Codec, Playout, Stats, RATE};
use crate::receiver::{AudioOut, Start};

/// The device always gets stereo: a mono stream goes to both sides.
const OUT_CHANNELS: usize = 2;

/// What the network's thread and the speakers' thread share.
struct Shared {
    play: Mutex<Playout>,
    stop: AtomicBool,
    /// The clock both read: arrivals and the device's wake-ups on one time line.
    epoch: Instant,
}

impl Shared {
    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }
}

pub struct Player {
    sh: Arc<Shared>,
    device: Option<JoinHandle<()>>,
    /// The thread that opens the player reads the sound's packets into it (receiver/mod.rs): it joins MMCSS too, for
    /// as long as the player lives. At the default priority it may wake late for a packet, and the playout counts
    /// that as the network's lateness.
    _reader: Option<super::sys::Mmcss>,
}

impl Player {
    pub fn open(s: &Start) -> Result<Player, String> {
        let a = s.audio.ok_or("no audio block")?;
        let codec: Box<dyn Codec> = if a.pcm {
            Box::new(PcmIn::new(a.channels))
        } else {
            Box::new(crate::opus::Decoder::new(a.channels)?)
        };
        let sh = Arc::new(Shared {
            play: Mutex::new(Playout::new(codec, a.frame_ms)),
            stop: AtomicBool::new(false),
            epoch: Instant::now(),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let shd = sh.clone();
        let device = std::thread::spawn(move || {
            if let Err(e) = render(&shd, &tx) {
                let _ = tx.send(Err(e.to_string()));
            }
        });
        match rx.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let _ = device.join();
                return Err(format!("speakers: {e}"));
            }
            Err(_) => return Err("the speakers' thread ended".into()),
        }
        Ok(Player {
            sh,
            device: Some(device),
            _reader: super::sys::Mmcss::pro_audio(),
        })
    }
}

impl AudioOut for Player {
    fn config(&mut self, seq: u32, head: &[u8]) {
        let mut p = self.sh.play.lock().unwrap();
        p.config(head);
        p.config_seq(seq);
    }

    fn packet(&mut self, seq: u32, pts: u32, data: &[u8]) {
        let now = self.sh.now_us();
        self.sh.play.lock().unwrap().push(seq, pts, data, now);
    }

    fn repair(&mut self, seq: u32, pts: u32, data: &[u8]) {
        let now = self.sh.now_us();
        self.sh.play.lock().unwrap().repair(seq, pts, data, now);
    }

    fn stats(&mut self) -> Stats {
        self.sh.play.lock().unwrap().take_stats()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.sh.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.device.take() {
            let _ = t.join();
        }
    }
}

fn format() -> WAVEFORMATEXTENSIBLE {
    let block = (OUT_CHANNELS * 4) as u16;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: OUT_CHANNELS as u16,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * block as u32,
            nBlockAlign: block,
            wBitsPerSample: 32,
            cbSize: (std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
                - std::mem::size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: 0x3,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

const CONVERT: u32 = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

/// A shared-mode stream on `device`, event driven, and its period in frames: IAudioClient3's least period (Windows
/// 10 and later; converting from 48 kHz stereo where the engine allows, else in the engine's own format when that is
/// 48 kHz float stereo), else IAudioClient on the device's default period.
///
/// # Safety
/// COM initialised on this thread.
unsafe fn open(
    device: &IMMDevice,
    fmt: &WAVEFORMATEXTENSIBLE,
) -> windows::core::Result<(IAudioClient, u32)> {
    if let Ok(c3) = device.Activate::<IAudioClient3>(CLSCTX_ALL, None) {
        let (mut default, mut fundamental, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
        let known = c3
            .GetSharedModeEnginePeriod(
                &fmt.Format,
                &mut default,
                &mut fundamental,
                &mut min,
                &mut max,
            )
            .is_ok();
        if known && min > 0 {
            for flags in [
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK | CONVERT,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            ] {
                if c3
                    .InitializeSharedAudioStream(flags, min, &fmt.Format, None)
                    .is_ok()
                {
                    eprintln!(
                        "[luch-win] speakers: IAudioClient3, a period of {min} frames (the engine's default {default})"
                    );
                    return Ok((c3.cast()?, min));
                }
            }
        }
    }
    let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
    client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_EVENTCALLBACK | CONVERT,
        0,
        0,
        &fmt.Format,
        None,
    )?;
    let mut period = 0i64;
    client.GetDevicePeriod(Some(&mut period), None)?;
    let frames = (period.max(10_000) as u64 * RATE as u64 / 10_000_000) as u32;
    eprintln!("[luch-win] speakers: IAudioClient, a period of {frames} frames");
    Ok((client, frames))
}

/// What the device is topped up to on each wake-up, in frames: the period it plays next, and half a period more (at
/// least 3 ms) for this thread to wake up late without the device running dry.
pub fn keep(period: u32) -> u32 {
    period + (period / 2).max(RATE * 3 / 1000)
}

/// The speakers' thread: on each of the device's wake-ups, tops what it holds up to `keep` with what the playout
/// says is heard next, until `stop`. Says once whether it opened.
fn render(
    sh: &Shared,
    opened: &std::sync::mpsc::Sender<Result<(), String>>,
) -> windows::core::Result<()> {
    let _mmcss = super::sys::Mmcss::pro_audio();
    // SAFETY: COM initialised on this thread first; every pointer passed is valid for its call, and the buffer
    // from GetBuffer is written in full before ReleaseBuffer.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let (client, period) = open(&device, &format())?;
        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        let size = client.GetBufferSize()?;
        let keep = keep(period).min(size);
        let out: IAudioRenderClient = client.GetService()?;
        let fill = |padding: u32| -> windows::core::Result<()> {
            let n = keep.saturating_sub(padding);
            if n == 0 {
                return Ok(());
            }
            let buf = out.GetBuffer(n)? as *mut f32;
            let dst = std::slice::from_raw_parts_mut(buf, n as usize * OUT_CHANNELS);
            let queued_us = padding as u64 * 1_000_000 / RATE as u64;
            sh.play.lock().unwrap().render(dst, sh.now_us(), queued_us);
            out.ReleaseBuffer(n, 0)
        };
        // The first periods before the start, so that the device has something from its first wake-up.
        fill(0)?;
        client.Start()?;
        let _ = opened.send(Ok(()));
        while !sh.stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(event, 100) != WAIT_OBJECT_0 {
                continue;
            }
            fill(client.GetCurrentPadding()?)?;
        }
        let _ = client.Stop();
        let _ = CloseHandle(event);
    }
    Ok(())
}
