//! A photo as an AirPlay still (tvs/airplay/still.rs) on Windows: the picture decoded by WIC (JPEG, PNG, GIF, BMP,
//! TIFF, HEIF and WebP where their codecs are installed), turned upright and fitted there (`still::fit`), and encoded
//! as one H.264 IDR by Microsoft's software encoder (CLSID_MSH264EncoderMFT, in every Windows with Media Foundation):
//! one picture needs no GPU, and the software encoder takes it from memory.

use std::mem::ManuallyDrop;
use std::sync::Arc;

use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppBGRA, IWICImagingFactory,
    WICConvertBitmapSource, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

use super::mf::{pack, sample_bytes, set, software_h264};
use crate::tvs::airplay::still::{self, Bgra, I420};

/// The still's decoder and encoder, for the AirPlay stills: set once at start.
pub fn init() {
    still::set_render(Arc::new(|bytes: Vec<u8>, size: (u32, u32)| {
        let img = decode(&bytes)?;
        Ok(still::fit(&img, still::exif_orientation(&bytes), size))
    }));
    still::set_encoder("Media Foundation H.264 (software)", Arc::new(encode));
}

/// `bytes` decoded by WIC, as BGRA.
pub fn decode(bytes: &[u8]) -> Result<Bgra, String> {
    let at = |step: &'static str| move |e: windows::core::Error| format!("the photo: {step}: {e}");
    // SAFETY: COM calls on valid interfaces; `bytes` outlives the stream that reads it (all within this call).
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let f: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(at("WIC"))?;
        let stream = f.CreateStream().map_err(at("CreateStream"))?;
        stream
            .InitializeFromMemory(bytes)
            .map_err(at("InitializeFromMemory"))?;
        let dec = f
            .CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand)
            .map_err(|_| "the photo: not a picture Windows decodes".to_string())?;
        let frame = dec.GetFrame(0).map_err(at("GetFrame"))?;
        let bgra = WICConvertBitmapSource(&GUID_WICPixelFormat32bppBGRA, &frame)
            .map_err(at("WICConvertBitmapSource"))?;
        let (mut w, mut h) = (0u32, 0u32);
        bgra.GetSize(&mut w, &mut h).map_err(at("GetSize"))?;
        if w == 0 || h == 0 || (w as u64) * (h as u64) > 200_000_000 {
            return Err(format!("the photo: {w}x{h}"));
        }
        let mut data = vec![0u8; (w * h * 4) as usize];
        bgra.CopyPixels(std::ptr::null(), w * 4, &mut data)
            .map_err(at("CopyPixels"))?;
        Ok(Bgra { w, h, data })
    }
}

/// `img` as one H.264 IDR access unit (Annex B, SPS and PPS in it), Main profile, by Microsoft's software encoder.
pub fn encode(img: &I420) -> Result<Vec<u8>, String> {
    let at = |step: &'static str| move |e: windows::core::Error| format!("{step}: {e}");
    let (w, h) = (img.w, img.h);
    // SAFETY: COM and MF calls on valid interfaces; the sample's buffer is written within its Lock; the output's COM
    // fields are dropped by hand.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(at("MFStartup"))?;
        struct Shut;
        impl Drop for Shut {
            fn drop(&mut self) {
                // SAFETY: balances the MFStartup above.
                let _ = unsafe { MFShutdown() };
            }
        }
        let _shut = Shut;
        let mft: IMFTransform = software_h264()
            .map_err(at("the software H.264 encoder"))?
            .ActivateObject()
            .map_err(at("ActivateObject"))?;
        // A still: one picture a second with bits for it to be sharp (text on a slide).
        let bitrate = (w * h * 6).clamp(2_000_000, 24_000_000);
        if let Ok(codec) = windows::core::Interface::cast::<ICodecAPI>(&mft) {
            let _ = set(
                &codec,
                &CODECAPI_AVEncCommonRateControlMode,
                (eAVEncCommonRateControlMode_Quality.0 as u32).into(),
            );
            let _ = set(&codec, &CODECAPI_AVEncCommonQuality, 90u32.into());
            let _ = set(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
        }
        let video = |sub: &windows::core::GUID| -> windows::core::Result<IMFMediaType> {
            let t = MFCreateMediaType()?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            t.SetGUID(&MF_MT_SUBTYPE, sub)?;
            t.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
            t.SetUINT64(&MF_MT_FRAME_RATE, pack(1, 1))?;
            t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            Ok(t)
        };
        let out = video(&MFVideoFormat_H264).map_err(at("output type"))?;
        out.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)
            .map_err(at("MF_MT_AVG_BITRATE"))?;
        // eAVEncH264VProfile_Main.
        let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, 77);
        mft.SetOutputType(0, &out, 0).map_err(at("SetOutputType"))?;
        mft.SetInputType(0, &video(&MFVideoFormat_NV12).map_err(at("input type"))?, 0)
            .map_err(at("SetInputType"))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
            .map_err(at("BEGIN_STREAMING"))?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
            .map_err(at("START_OF_STREAM"))?;

        // The picture as NV12: Y, then U and V interleaved.
        let nv12 = to_nv12(img);
        let buf = MFCreateMemoryBuffer(nv12.len() as u32).map_err(at("MFCreateMemoryBuffer"))?;
        let mut ptr = std::ptr::null_mut();
        buf.Lock(&mut ptr, None, None).map_err(at("Lock"))?;
        std::ptr::copy_nonoverlapping(nv12.as_ptr(), ptr, nv12.len());
        buf.Unlock().map_err(at("Unlock"))?;
        buf.SetCurrentLength(nv12.len() as u32)
            .map_err(at("SetCurrentLength"))?;
        let sample = MFCreateSample().map_err(at("MFCreateSample"))?;
        sample.AddBuffer(&buf).map_err(at("AddBuffer"))?;
        sample.SetSampleTime(0).map_err(at("SetSampleTime"))?;
        sample
            .SetSampleDuration(10_000_000)
            .map_err(at("SetSampleDuration"))?;
        let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
        mft.ProcessInput(0, &sample, 0)
            .map_err(at("ProcessInput"))?;
        mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)
            .map_err(at("DRAIN"))?;

        let out_bytes = sample_bytes(&mft, (w, h)).map_err(at("GetOutputStreamInfo"))?;
        let mut au = Vec::new();
        for _ in 0..8 {
            let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0u32;
            if let Some(n) = out_bytes {
                let s = MFCreateSample().map_err(at("MFCreateSample"))?;
                s.AddBuffer(&MFCreateMemoryBuffer(n).map_err(at("MFCreateMemoryBuffer"))?)
                    .map_err(at("AddBuffer"))?;
                out[0].pSample = ManuallyDrop::new(Some(s));
            }
            let r = mft.ProcessOutput(0, &mut out, &mut status);
            let [mut b] = out;
            let s = ManuallyDrop::take(&mut b.pSample);
            ManuallyDrop::drop(&mut b.pEvents);
            match r {
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) => return Err(format!("ProcessOutput: {e}")),
                Ok(()) => {}
            }
            let Some(s) = s else { continue };
            let cb = s
                .ConvertToContiguousBuffer()
                .map_err(at("ConvertToContiguousBuffer"))?;
            let mut p = std::ptr::null_mut();
            let mut len = 0u32;
            cb.Lock(&mut p, None, Some(&mut len)).map_err(at("Lock"))?;
            au.extend_from_slice(std::slice::from_raw_parts(p, len as usize));
            cb.Unlock().map_err(at("Unlock"))?;
            if !au.is_empty() {
                break;
            }
        }
        let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        if au.is_empty() {
            return Err("the encoder gave no picture".into());
        }
        // A decoder told nothing holds pictures back: the SPS says they come out at once.
        Ok(crate::h264::low_delay_access_unit(&au).unwrap_or(au))
    }
}

/// I420 (Y, U, V planes) as NV12 (Y, then U and V interleaved).
fn to_nv12(img: &I420) -> Vec<u8> {
    let (ys, cs) = ((img.w * img.h) as usize, (img.w * img.h / 4) as usize);
    let mut out = Vec::with_capacity(ys + 2 * cs);
    out.extend_from_slice(&img.data[..ys]);
    for i in 0..cs {
        out.push(img.data[ys + i]);
        out.push(img.data[ys + cs + i]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One picture through Microsoft's software encoder: an IDR with its SPS and PPS, a different id on the second
    /// (still.rs `Coder::pictures`), and a PNG of WIC's own back through `decode`.
    #[test]
    fn a_still_is_one_idr_from_the_software_encoder() {
        let img = I420::filled(320, 240, (100, 120, 140));
        let au = encode(&img).expect("the software encoder gives a picture");
        let types: Vec<u8> = crate::tvs::airplay::screen::nal_units(&au)
            .iter()
            .map(|u| u[0] & 0x1f)
            .collect();
        for t in [7, 8, 5] {
            assert!(types.contains(&t), "NAL types {types:?}");
        }
        // Shown at once: the SPS says nothing is held back for reordering (an XGIMI's decoder otherwise keeps it).
        let sps = crate::tvs::airplay::screen::nal_units(&au)
            .into_iter()
            .find_map(crate::h264::read_sps)
            .expect("an SPS");
        assert_eq!(sps.restriction.map(|r| r.0), Some(0), "{sps:?}");
        let c = still::Coder::System {
            name: "mf",
            encode: Arc::new(encode),
        };
        let [a, b] = c.pictures(&img).unwrap();
        assert_ne!(still::idr_pic_id(&a), still::idr_pic_id(&b));
        assert!(decode(b"not a picture").is_err());
    }
}
