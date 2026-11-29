//! H.264 and HEVC decoding through Media Foundation, on the GPU: Microsoft's decoder MFTs hand the bitstream to the
//! driver's DXVA decoder (NVIDIA, AMD, Intel alike) when given a D3D11 device, and give back the picture as a slice of
//! a D3D11 texture array, which the presenter draws without a copy to the CPU. HEVC needs the HEVC Video Extensions
//! from the Microsoft Store (often preinstalled): without its MFT only H.264 is announced.
//!
//! The decoder is the synchronous kind: one access unit in, its picture out (CODECAPI_AVLowLatencyMode, so it does
//! not hold pictures back for reordering; Luch streams have no B-frames).

use std::mem::ManuallyDrop;

use windows::core::{Interface, GUID};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;

/// A decoded picture: the texture (a slice of the decoder's array) and the sample that keeps it from being reused.
pub struct Picture {
    pub texture: ID3D11Texture2D,
    pub slice: u32,
    /// The part of the texture that is picture (decoders round 1080 up to 1088).
    pub width: u32,
    pub height: u32,
    _sample: IMFSample,
}

/// The decoder MFTs for `subtype`, best first (their merit order).
fn decoders(subtype: GUID) -> windows::core::Result<Vec<(IMFActivate, String)>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    // SAFETY: MFTEnumEx fills a CoTaskMem array of n activates; each is taken out and the array freed.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            None,
            &mut list,
            &mut n,
        )?;
        let all: Vec<Option<IMFActivate>> =
            (0..n as usize).map(|i| (*list.add(i)).take()).collect();
        if !list.is_null() {
            CoTaskMemFree(Some(list as *const _));
        }
        Ok(all
            .into_iter()
            .flatten()
            .map(|a| {
                let mut buf = [0u16; 256];
                let mut len = 0u32;
                let name = match a.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len))
                {
                    Ok(()) => String::from_utf16_lossy(&buf[..len as usize]),
                    Err(_) => String::new(),
                };
                (a, name)
            })
            .collect())
    }
}

/// The MIME types this PC can decode, and the decoder for each: what the welcome lists.
pub fn available() -> Vec<(&'static str, String)> {
    // SAFETY: MFStartup has no pointers; balanced by MFShutdown.
    if unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.is_err() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (mime, sub) in [
        ("video/avc", MFVideoFormat_H264),
        ("video/hevc", MFVideoFormat_HEVC),
    ] {
        if let Some((_, name)) = decoders(sub).ok().and_then(|d| d.into_iter().next()) {
            out.push((mime, name));
        }
    }
    // SAFETY: as above.
    let _ = unsafe { MFShutdown() };
    out
}

pub struct Decoder {
    mft: IMFTransform,
    name: String,
    /// The decoder allocates its own output samples (it does, given a D3D device).
    _manager: IMFDXGIDeviceManager,
    width: u32,
    height: u32,
    /// The visible part of the picture, from the output type.
    visible: (u32, u32),
    frame: i64,
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

impl Decoder {
    /// A decoder for `mime` on `dev` (which must have video support and multithread protection), for pictures of
    /// about `width` x `height` (the stream may change it).
    pub fn new(dev: &ID3D11Device, mime: &str, width: u32, height: u32) -> Result<Self, String> {
        // SAFETY: MFStartup has no pointers; balanced in Drop.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| format!("MFStartup: {e}"))?;
        let sub = if mime == "video/hevc" {
            MFVideoFormat_HEVC
        } else {
            MFVideoFormat_H264
        };
        let mut why = Vec::new();
        for (activate, name) in decoders(sub).map_err(|e| e.to_string())? {
            match Self::open(&activate, name.clone(), sub, dev, width, height) {
                Ok(d) => return Ok(d),
                Err(e) => {
                    // SAFETY: valid activate; frees the MFT it made.
                    let _ = unsafe { activate.ShutdownObject() };
                    why.push(format!("{name}: {e}"));
                }
            }
        }
        if why.is_empty() {
            why.push(format!("no decoder for {mime}"));
        }
        Err(why.join("; "))
    }

    fn open(
        activate: &IMFActivate,
        name: String,
        sub: GUID,
        dev: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<Self, String> {
        let at = |step: &'static str| move |e: windows::core::Error| format!("{step}: {e}");
        // SAFETY: COM and MF calls on valid interfaces; attribute GUIDs are constants.
        unsafe {
            let mft: IMFTransform = activate.ActivateObject().map_err(at("ActivateObject"))?;
            let attrs = mft.GetAttributes().map_err(at("GetAttributes"))?;
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                return Err("not D3D11 aware: it would decode on the CPU".into());
            }
            let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            if let Ok(codec) = mft.cast::<ICodecAPI>() {
                let _ = codec.SetValue(&CODECAPI_AVLowLatencyMode, &true.into());
            }
            let mut token = 0u32;
            let mut manager = None;
            MFCreateDXGIDeviceManager(&mut token, &mut manager)
                .map_err(at("MFCreateDXGIDeviceManager"))?;
            let manager: IMFDXGIDeviceManager = manager.unwrap();
            manager.ResetDevice(dev, token).map_err(at("ResetDevice"))?;
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                .map_err(at("MFT_MESSAGE_SET_D3D_MANAGER"))?;
            let t = MFCreateMediaType().map_err(at("MFCreateMediaType"))?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .and_then(|_| t.SetGUID(&MF_MT_SUBTYPE, &sub))
                .and_then(|_| t.SetUINT64(&MF_MT_FRAME_SIZE, pack(width, height)))
                .and_then(|_| t.SetUINT64(&MF_MT_FRAME_RATE, pack(60, 1)))
                .and_then(|_| {
                    t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                })
                .map_err(at("input type"))?;
            mft.SetInputType(0, &t, 0).map_err(at("SetInputType"))?;
            let mut d = Decoder {
                mft,
                name,
                _manager: manager,
                width,
                height,
                visible: (width, height),
                frame: 0,
            };
            d.output_type()?;
            let info = d
                .mft
                .GetOutputStreamInfo(0)
                .map_err(at("GetOutputStreamInfo"))?;
            if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                return Err("does not give its own (GPU) pictures".into());
            }
            d.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(at("BEGIN_STREAMING"))?;
            d.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(at("START_OF_STREAM"))?;
            Ok(d)
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// NV12 out, at whatever size the decoder found in the stream (again after a stream change).
    fn output_type(&mut self) -> Result<(), String> {
        // SAFETY: MF calls on a valid MFT.
        unsafe {
            for i in 0.. {
                let t = self
                    .mft
                    .GetOutputAvailableType(0, i)
                    .map_err(|e| format!("no NV12 output: {e}"))?;
                if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                    continue;
                }
                self.mft
                    .SetOutputType(0, &t, 0)
                    .map_err(|e| format!("SetOutputType: {e}"))?;
                if let Ok(size) = t.GetUINT64(&MF_MT_FRAME_SIZE) {
                    self.width = (size >> 32) as u32;
                    self.height = size as u32;
                }
                self.visible = (self.width, self.height);
                // MFVideoArea: offsets (2 x 4 bytes), then the size (2 x i32).
                let mut area = [0u8; 16];
                let mut got = 0u32;
                if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, Some(&mut got))
                    .is_ok()
                    && got == 16
                {
                    let w = i32::from_le_bytes(area[8..12].try_into().unwrap());
                    let h = i32::from_le_bytes(area[12..16].try_into().unwrap());
                    if w > 0 && h > 0 {
                        self.visible = ((w as u32).min(self.width), (h as u32).min(self.height));
                    }
                }
                return Ok(());
            }
        }
        Err("no NV12 output".into())
    }

    /// One access unit in; the newest picture it gave, if any.
    pub fn decode(&mut self, au: &[u8], idr: bool) -> Result<Option<Picture>, String> {
        let e = |what: &'static str| move |err: windows::core::Error| format!("{what}: {err}");
        // SAFETY: MF calls on valid interfaces; the buffer is locked only while copied into.
        unsafe {
            let buf = MFCreateMemoryBuffer(au.len() as u32).map_err(e("MFCreateMemoryBuffer"))?;
            let mut ptr = std::ptr::null_mut();
            buf.Lock(&mut ptr, None, None).map_err(e("Lock"))?;
            std::ptr::copy_nonoverlapping(au.as_ptr(), ptr, au.len());
            buf.Unlock().map_err(e("Unlock"))?;
            buf.SetCurrentLength(au.len() as u32)
                .map_err(e("SetCurrentLength"))?;
            let sample = MFCreateSample().map_err(e("MFCreateSample"))?;
            sample.AddBuffer(&buf).map_err(e("AddBuffer"))?;
            // Times only order the pictures here: 60 a second.
            sample
                .SetSampleTime(self.frame * 166_667)
                .map_err(e("SetSampleTime"))?;
            sample
                .SetSampleDuration(166_667)
                .map_err(e("SetSampleDuration"))?;
            self.frame += 1;
            if idr {
                let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
            }
            let mut newest = None;
            match self.mft.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    // Pictures still inside: take them, then the access unit goes in.
                    newest = self.drain()?;
                    self.mft
                        .ProcessInput(0, &sample, 0)
                        .map_err(e("ProcessInput"))?;
                }
                Err(err) => return Err(format!("ProcessInput: {err}")),
            }
            Ok(self.drain()?.or(newest))
        }
    }

    /// Every picture the decoder has ready; the newest is kept ("of the frames decoded at once only the newest is
    /// drawn", PROTOCOL.md 4).
    fn drain(&mut self) -> Result<Option<Picture>, String> {
        let mut newest = None;
        loop {
            let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
            let mut status = 0u32;
            // SAFETY: the decoder provides its own samples; both COM fields of the buffer are taken out by hand.
            let (r, sample) = unsafe {
                let r = self.mft.ProcessOutput(0, &mut out, &mut status);
                let [mut b] = out;
                let sample = ManuallyDrop::take(&mut b.pSample);
                ManuallyDrop::drop(&mut b.pEvents);
                (r, sample)
            };
            match r {
                Ok(()) => {
                    if let Some(s) = sample {
                        newest = Some(self.picture(s)?);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(newest),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => self.output_type()?,
                Err(err) => return Err(format!("ProcessOutput: {err}")),
            }
        }
    }

    fn picture(&self, sample: IMFSample) -> Result<Picture, String> {
        // SAFETY: MF calls on a valid sample; GetResource writes an owned texture reference.
        unsafe {
            let buf = sample
                .GetBufferByIndex(0)
                .map_err(|e| format!("GetBufferByIndex: {e}"))?;
            let dxgi: IMFDXGIBuffer = buf.cast().map_err(|e| format!("not a GPU picture: {e}"))?;
            let mut raw = std::ptr::null_mut();
            dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw)
                .map_err(|e| format!("GetResource: {e}"))?;
            let texture = ID3D11Texture2D::from_raw(raw);
            let slice = dxgi.GetSubresourceIndex().unwrap_or(0);
            Ok(Picture {
                texture,
                slice,
                width: self.visible.0,
                height: self.visible.1,
                _sample: sample,
            })
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: valid MFT; shut down after its last use.
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = MFShutdown();
        }
    }
}
