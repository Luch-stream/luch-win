//! AAC-LC for a Chromecast that takes no Opus (tvs/cast_stream/aac.rs): Media Foundation's AAC encoder, the one
//! every Windows since 7 has (AACMFTEncoder), 48 kHz stereo 16-bit in, raw AAC frames of 1024 samples out at
//! 128 kbit/s. luchd uses FFmpeg's; this program links no FFmpeg encoder, and the system's is as good for this.

use std::mem::ManuallyDrop;

use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

use crate::tvs::cast_stream::aac::{self, Codec};

/// The encoder's output: 16000 bytes a second is 128 kbit/s, one of the four rates it takes.
const BYTES_PER_SECOND: u32 = aac::BPS / 8;
/// 100 ns units of a sample at 48 kHz, as Media Foundation times samples.
const HNS: i64 = 10_000_000;

pub struct MfAac {
    mft: IMFTransform,
    /// Bytes the encoder's output sample needs (its stream info).
    out_size: u32,
}

// SAFETY: the AAC encoder is an in-process MFT made in the multithreaded apartment (`new`), which any thread of the
// apartment may call; one thread at a time uses it (cast_stream holds it behind a mutex).
unsafe impl Send for MfAac {}

/// Sets this encoder as cast_stream's AAC (once, at start).
pub fn register() {
    aac::set_codec(|| Ok(Box::new(MfAac::new()?)));
}

fn audio_type(
    subtype: &windows::core::GUID,
    f: impl Fn(&IMFMediaType) -> windows::core::Result<()>,
) -> windows::core::Result<IMFMediaType> {
    // SAFETY: MF calls on a type made here; attribute GUIDs are constants.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, aac::RATE)?;
        t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, aac::CHANNELS)?;
        f(&t)?;
        Ok(t)
    }
}

impl MfAac {
    pub fn new() -> Result<Self, String> {
        let at = |step: &'static str| move |e: windows::core::Error| format!("AAC {step}: {e}");
        // SAFETY: COM and MF calls with valid arguments; the types are made here and kept by the MFT.
        unsafe {
            // The caller may be an async worker thread: the apartment is joined here (a second call is harmless).
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(at("MFStartup"))?;
            let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)
                .map_err(at("encoder"))?;
            // The input first: the encoder lists its output types for it.
            let input = audio_type(&MFAudioFormat_PCM, |t| {
                t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2 * aac::CHANNELS)?;
                t.SetUINT32(
                    &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                    aac::RATE * 2 * aac::CHANNELS,
                )
            })
            .map_err(at("input type"))?;
            mft.SetInputType(0, &input, 0).map_err(at("SetInputType"))?;
            let output = audio_type(&MFAudioFormat_AAC, |t| {
                t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, BYTES_PER_SECOND)?;
                // Raw frames: cast_stream puts the ADTS header on each.
                t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                // AAC Profile, level 2 (0x29): LC at 48 kHz stereo.
                t.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
            })
            .map_err(at("output type"))?;
            mft.SetOutputType(0, &output, 0)
                .map_err(at("SetOutputType"))?;
            let info = mft.GetOutputStreamInfo(0).map_err(at("stream info"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(at("BEGIN_STREAMING"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(at("START_OF_STREAM"))?;
            Ok(MfAac {
                mft,
                out_size: info.cbSize.max(1536),
            })
        }
    }

    fn output(&mut self) -> windows::core::Result<Option<(Vec<u8>, i64)>> {
        // SAFETY: the output sample and its buffer are made here (the AAC encoder does not make its own); both COM
        // fields of the data buffer are dropped by hand; the locked buffer is read before Unlock.
        unsafe {
            let buf = MFCreateMemoryBuffer(self.out_size)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                pSample: ManuallyDrop::new(Some(sample.clone())),
                ..Default::default()
            }];
            let mut status = 0u32;
            let r = self.mft.ProcessOutput(0, &mut out, &mut status);
            let [mut b] = out;
            ManuallyDrop::drop(&mut b.pSample);
            ManuallyDrop::drop(&mut b.pEvents);
            match r {
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                r => r?,
            }
            let time = sample.GetSampleTime().unwrap_or(0);
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            buf.Unlock()?;
            Ok(Some((data, time * aac::RATE as i64 / HNS)))
        }
    }
}

impl Codec for MfAac {
    fn frame(&self) -> usize {
        1024
    }

    fn send(&mut self, pcm: &[i16], sample: i64) -> Result<(), String> {
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let e = |step: &'static str| move |e: windows::core::Error| format!("AAC {step}: {e}");
        // SAFETY: a buffer made here, written within its length while locked; MF calls on valid interfaces.
        unsafe {
            let buf = MFCreateMemoryBuffer(bytes.len() as u32).map_err(e("buffer"))?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).map_err(e("Lock"))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            buf.Unlock().map_err(e("Unlock"))?;
            buf.SetCurrentLength(bytes.len() as u32)
                .map_err(e("SetCurrentLength"))?;
            let s = MFCreateSample().map_err(e("MFCreateSample"))?;
            s.AddBuffer(&buf).map_err(e("AddBuffer"))?;
            s.SetSampleTime(sample * HNS / aac::RATE as i64)
                .map_err(e("SetSampleTime"))?;
            let frames = (pcm.len() / aac::CHANNELS as usize) as i64;
            s.SetSampleDuration(frames * HNS / aac::RATE as i64)
                .map_err(e("SetSampleDuration"))?;
            self.mft.ProcessInput(0, &s, 0).map_err(e("ProcessInput"))
        }
    }

    fn receive(&mut self) -> Option<(Vec<u8>, i64)> {
        match self.output() {
            Ok(f) => f,
            Err(e) => {
                eprintln!("[luch-win] AAC: {e}");
                None
            }
        }
    }
}
