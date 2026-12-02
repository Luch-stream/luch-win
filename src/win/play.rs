//! A session's sound on this PC's speakers: Opus decoded as each packet comes, or raw PCM read as it is, played
//! through WASAPI in shared mode, event driven, the engine converting from 48 kHz float stereo to the device's own
//! format. Between the two a short queue: what is decoded waits there until the device takes it, at most `MAX_MS`;
//! past that the oldest goes, so a burst after a Wi-Fi stall never turns into lasting delay. A packet that never came
//! is concealed by Opus itself, or in PCM by a short fade to silence (receiver/pcm.rs), not a click.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use audiopus_sys as opus;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::receiver::pcm::PcmIn;
use crate::receiver::{AudioOut, Start};

const RATE: u32 = 48_000;
/// The device always gets stereo: a mono stream goes to both sides.
const OUT_CHANNELS: usize = 2;
/// Past this much waiting sound, the oldest goes down to `KEEP_MS`.
const MAX_MS: usize = 40;
const KEEP_MS: usize = 20;
/// What the device's own buffer is asked for (shared mode gives at least its period, 10 ms).
const BUFFER_100NS: i64 = 200_000;

fn ms(frames: usize) -> usize {
    frames * 1000 / RATE as usize
}

struct Decoder(*mut opus::OpusDecoder);

// SAFETY: used by one thread at a time (the session's audio thread owns it).
unsafe impl Send for Decoder {}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: made by opus_decoder_create, used no more.
        unsafe { opus::opus_decoder_destroy(self.0) }
    }
}

/// What turns a packet into samples.
enum Dec {
    Opus(Decoder),
    Pcm(PcmIn),
}

/// What the audio thread and the device's thread share.
#[derive(Default)]
struct Queue {
    /// Interleaved stereo samples waiting for the device.
    pcm: Mutex<VecDeque<f32>>,
    /// The device's own buffer as last seen, in frames.
    padding: AtomicU32,
    stop: AtomicBool,
}

pub struct Player {
    dec: Dec,
    channels: usize,
    /// Samples per channel in one packet, for concealment.
    frame: usize,
    /// Samples per channel still to drop at the start (OpusHead's pre-skip).
    skip: usize,
    pcm: Vec<f32>,
    q: Arc<Queue>,
    device: Option<JoinHandle<()>>,
}

impl Player {
    pub fn open(s: &Start) -> Result<Player, String> {
        let a = s.audio.ok_or("no audio block")?;
        let channels = a.channels.clamp(1, 2) as usize;
        let dec = if a.pcm {
            Dec::Pcm(PcmIn::new(a.channels, a.frame_ms))
        } else {
            let mut err = 0;
            // SAFETY: plain FFI; the decoder is destroyed in Drop.
            let d = unsafe { opus::opus_decoder_create(RATE as i32, channels as i32, &mut err) };
            if d.is_null() || err != 0 {
                return Err(format!("opus_decoder_create: {err}"));
            }
            Dec::Opus(Decoder(d))
        };
        let q = Arc::new(Queue::default());
        let (tx, rx) = std::sync::mpsc::channel();
        let qd = q.clone();
        let device = std::thread::spawn(move || {
            if let Err(e) = render(&qd, &tx) {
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
            dec,
            channels,
            frame: (RATE * a.frame_ms.clamp(2, 60) / 1000) as usize,
            skip: 0,
            pcm: vec![0.0; 5760 * 2],
            q,
            device: Some(device),
        })
    }

    fn push(&mut self, n: usize) {
        let skip = self.skip.min(n);
        self.skip -= skip;
        let mut q = self.q.pcm.lock().unwrap();
        for i in skip..n {
            if self.channels == 1 {
                let v = self.pcm[i];
                q.push_back(v);
                q.push_back(v);
            } else {
                q.push_back(self.pcm[2 * i]);
                q.push_back(self.pcm[2 * i + 1]);
            }
        }
        let frames = q.len() / OUT_CHANNELS;
        if ms(frames) > MAX_MS {
            let drop = (frames - KEEP_MS * RATE as usize / 1000) * OUT_CHANNELS;
            q.drain(..drop);
        }
    }
}

impl AudioOut for Player {
    fn config(&mut self, head: &[u8]) {
        if head.len() >= 12 && &head[..8] == b"OpusHead" {
            self.skip = u16::from_le_bytes([head[10], head[11]]) as usize;
        }
    }

    fn packet(&mut self, p: Option<&[u8]>) {
        let dec = match &mut self.dec {
            Dec::Opus(d) => d.0,
            Dec::Pcm(pcm) => {
                pcm.frame(p, &mut self.pcm);
                let n = self.pcm.len() / self.channels;
                self.push(n);
                return;
            }
        };
        let max = (self.pcm.len() / self.channels) as i32;
        // SAFETY: `pcm` holds `max` samples per channel; the packet is read for its length only.
        let n = unsafe {
            match p {
                Some(p) => opus::opus_decode_float(
                    dec,
                    p.as_ptr(),
                    p.len() as i32,
                    self.pcm.as_mut_ptr(),
                    max,
                    0,
                ),
                None => opus::opus_decode_float(
                    dec,
                    std::ptr::null(),
                    0,
                    self.pcm.as_mut_ptr(),
                    self.frame as i32,
                    0,
                ),
            }
        };
        if n > 0 {
            self.push(n as usize);
        }
    }

    fn latency_ms(&self) -> u32 {
        let waiting = self.q.pcm.lock().unwrap().len() / OUT_CHANNELS;
        ms(waiting + self.q.padding.load(Ordering::Relaxed) as usize) as u32
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.q.stop.store(true, Ordering::Relaxed);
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

/// The device's thread: hands it what waits whenever it has room, until `stop`. Says once whether it opened.
fn render(
    q: &Queue,
    opened: &std::sync::mpsc::Sender<Result<(), String>>,
) -> windows::core::Result<()> {
    let _mmcss = super::sys::Mmcss::pro_audio();
    // SAFETY: COM initialised on this thread first; every pointer passed is valid for its call, and the buffer
    // from GetBuffer is written before ReleaseBuffer.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let fmt = format();
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            BUFFER_100NS,
            0,
            &fmt.Format,
            None,
        )?;
        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        let size = client.GetBufferSize()?;
        let out: IAudioRenderClient = client.GetService()?;
        client.Start()?;
        let _ = opened.send(Ok(()));
        while !q.stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(event, 100) != WAIT_OBJECT_0 {
                continue;
            }
            let padding = client.GetCurrentPadding()?;
            q.padding.store(padding, Ordering::Relaxed);
            let room = (size - padding) as usize;
            let mut pcm = q.pcm.lock().unwrap();
            // Only what has come: an empty queue lets the device play silence by itself, adding no delay.
            let n = room.min(pcm.len() / OUT_CHANNELS);
            if n == 0 {
                continue;
            }
            let buf = out.GetBuffer(n as u32)? as *mut f32;
            let dst = std::slice::from_raw_parts_mut(buf, n * OUT_CHANNELS);
            for (d, s) in dst.iter_mut().zip(pcm.drain(..n * OUT_CHANNELS)) {
                *d = s;
            }
            drop(pcm);
            out.ReleaseBuffer(n as u32, 0)?;
        }
        let _ = client.Stop();
        let _ = CloseHandle(event);
    }
    Ok(())
}
