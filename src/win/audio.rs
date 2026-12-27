//! What the PC plays, from WASAPI loopback on the default output: shared mode, event driven, the engine converting
//! to 48 kHz float stereo, as Sunshine opens it (src/platform/windows/audio.cpp:395-403). Opus encoding (5 ms frames,
//! RESTRICTED_LOWDELAY, src/audio.cpp:121-138) and sending are the next step; this gives the PCM.
//!
//! Loopback hears the device only while something plays; silence comes as no packets at all. Those gaps are filled
//! here with zeros by the clock, so the receiver gets an even stream and keeps its buffer short; the filler stays
//! `FILL_LAG` behind the clock, so that it does not run into sound captured but not yet handed over (frames.rs mends
//! what still does). The local speakers keep playing: Sunshine switches the default device to a virtual sink
//! instead (audio.cpp:1131), which needs one installed.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use super::sys::Mmcss;

pub const RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
/// How far behind the clock the silence filler stays, in 100 ns: a period and a half of the engine (10 ms), the
/// longest a captured buffer waits before it is handed over.
const FILL_LAG: u64 = 150_000;

pub(super) fn format() -> WAVEFORMATEXTENSIBLE {
    let block = CHANNELS * 4;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: CHANNELS,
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
        dwChannelMask: 0x3, // front left, front right
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

/// Calls `f` with interleaved float stereo, the QPC time (100 ns units) of its first sample, and whether samples
/// were lost before it (the device's DATA_DISCONTINUITY, or its position jumping), until `stop`. Runs on the calling
/// thread, which joins MMCSS "Pro Audio" for the time.
pub fn loopback(stop: &AtomicBool, f: impl FnMut(&[f32], u64, bool)) -> windows::core::Result<()> {
    stream(true, stop, f)
}

/// `loopback` that does not give up (sound_again.rs): when it fails, silence goes to `f` until it opens again. `lost`
/// is told once when it keeps failing, and says whether to go on.
pub fn loopback_lasting(
    stop: &AtomicBool,
    mut f: impl FnMut(&[f32], u64, bool),
    mut lost: impl FnMut(&windows::core::Error) -> bool,
) {
    let clock = super::sys::Qpc::new();
    let now_100ns = || crate::pipeline::Clock::now_us(&clock) * 10;
    let silence = [0f32; RATE as usize / 200 * CHANNELS as usize];
    let mut tries = crate::sound_again::Tries::default();
    // Where what `f` has had ends.
    let mut until = now_100ns();
    while !stop.load(Ordering::Relaxed) {
        let began = std::time::Instant::now();
        let r = loopback(stop, |pcm, at, gap| {
            f(pcm, at, gap);
            until = at + (pcm.len() / CHANNELS as usize) as u64 * 10_000_000 / RATE as u64;
        });
        let Err(e) = r else { return };
        let next = tries.failed(began.elapsed());
        if next.tell || next.wait.as_millis() < 1000 {
            eprintln!("[luch-win] sound capture: {e}; {}", output_format());
        }
        if next.tell && !lost(&e) {
            return;
        }
        let again = std::time::Instant::now() + next.wait;
        while !stop.load(Ordering::Relaxed) && std::time::Instant::now() < again {
            while now_100ns() >= until + 50_000 + FILL_LAG {
                f(&silence, until, false);
                until += 50_000;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
}

/// The default output's own format, for the log beside a failure. Its name is not said: it may be a person's.
fn output_format() -> String {
    // SAFETY: COM is on this thread (loopback's); the format is freed after it is read.
    let f = unsafe {
        (|| -> windows::core::Result<String> {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let p = client.GetMixFormat()?;
            let f = std::ptr::read_unaligned(p);
            windows::Win32::System::Com::CoTaskMemFree(Some(p as *const _));
            let (rate, channels, bits) = (f.nSamplesPerSec, f.nChannels, f.wBitsPerSample);
            Ok(format!("{rate} Hz, {channels} channels, {bits} bits"))
        })()
    };
    match f {
        Ok(f) => format!("the output is {f}"),
        Err(e) => format!("the output says nothing: {e}"),
    }
}

/// The default microphone (the calibration's, calibrate.rs), the same way: 48 kHz float stereo (the engine converts
/// a mono one), each buffer with the QPC time of its first sample, which is when that sample was captured. Windows
/// asks the person the first time an app uses it, when "let desktop apps access your microphone" is off it records
/// silence.
pub fn microphone(stop: &AtomicBool, mut f: impl FnMut(&[f32], u64)) -> windows::core::Result<()> {
    stream(false, stop, |pcm, qpc, _| f(pcm, qpc))
}

fn stream(
    loopback: bool,
    stop: &AtomicBool,
    mut f: impl FnMut(&[f32], u64, bool),
) -> windows::core::Result<()> {
    let _mmcss = Mmcss::pro_audio();
    // SAFETY: COM must be initialised on this thread (CoInitializeEx in `win::run`); every pointer passed is valid
    // for its call, and the buffer from GetBuffer is read before ReleaseBuffer.
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device =
            devices.GetDefaultAudioEndpoint(if loopback { eRender } else { eCapture }, eConsole)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        let fmt = format();
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            if loopback {
                AUDCLNT_STREAMFLAGS_LOOPBACK
            } else {
                0
            } | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            0,
            0,
            &fmt.Format,
            None,
        )?;
        let event = CreateEventW(None, false, false, None)?;
        client.SetEventHandle(event)?;
        let capture: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        let mut pcm = Vec::new();
        let clock = super::sys::Qpc::new();
        let now_100ns = || crate::pipeline::Clock::now_us(&clock) * 10;
        // Where the sound handed on so far ends, in QPC 100 ns units, and in the device's frames.
        let mut until = now_100ns();
        let mut position: Option<u64> = None;
        // 5 ms of silence at a time, one Opus frame: handed on once it has passed by `FILL_LAG`, so the stream
        // stays even.
        let silence = vec![0f32; RATE as usize / 200 * CHANNELS as usize];
        while !stop.load(Ordering::Relaxed) {
            // The engine's period is 10 ms: a stretch past the last sound with no event is silence, sent as zeros in
            // 5 ms steps (the session has the timer at 1 ms). A microphone never is silent.
            if WaitForSingleObject(event, 5) != WAIT_OBJECT_0 {
                let now = now_100ns();
                while loopback && now >= until + 50_000 + FILL_LAG {
                    f(&silence, until, false);
                    until += 50_000;
                    position = None;
                }
                continue;
            }
            while capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut device_at = 0u64;
                let mut qpc = 0u64;
                capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    Some(&mut device_at),
                    Some(&mut qpc),
                )?;
                let n = frames as usize * CHANNELS as usize;
                pcm.clear();
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    pcm.resize(n, 0.0);
                } else {
                    pcm.extend_from_slice(std::slice::from_raw_parts(data as *const f32, n));
                }
                capture.ReleaseBuffer(frames)?;
                // Samples lost before this buffer: the device says so, or its position skipped some.
                let lost = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0
                    || position.is_some_and(|p| p != device_at);
                // A time the device could not give is where the last buffer ended.
                if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                    qpc = until;
                }
                f(&pcm, qpc, lost);
                until = qpc + frames as u64 * 10_000_000 / RATE as u64;
                position = Some(device_at + frames as u64);
            }
        }
        let _ = client.Stop();
        let _ = CloseHandle(event);
    }
    Ok(())
}
