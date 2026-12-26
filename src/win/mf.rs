//! The hardware H.264/HEVC/AV1 encoder through Media Foundation: the one encoder API every vendor ships with its driver
//! (NVIDIA, AMD, Intel, Qualcomm), taking D3D11 textures without a copy to the CPU. It is the first encoder because it
//! needs no SDK; NVENC, AMF and oneVPL directly come next (docs/windows.md, "Encoders"), since their MFTs add a
//! little latency and lack some knobs (no slice or VBV control on some drivers).
//!
//! Hardware MFTs are asynchronous: they say when they want input (METransformNeedInput) and when output is ready
//! (METransformHaveOutput). One picture in, its packet out, before the next goes in: one frame in flight.
//!
//! With no hardware encoder at all (a virtual machine, a PC without its graphics driver) H.264 is encoded on the
//! processor by Microsoft's own encoder, synchronous, in the same low-latency settings: slower, but the show starts.
//!
//! An encoder's events are awaited for `STALL` at most: one that takes a picture and gives nothing back for that long
//! (a hung driver, a GPU that stopped) has broken, and the show goes on with the next rung (ladder.rs).

use std::mem::ManuallyDrop;

use windows::core::{implement, Interface, Ref, GUID};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::VARIANT;

use super::convert::{Nv12, Nv12Input};
use crate::codec::Codec;
use crate::ladder;
use crate::mft::Output;
use crate::pipeline::{Encoder, OnRung, Packet, Want};
use crate::settings::{Depth, LowLatency, Vendor};

pub struct MfEncoder {
    mft: IMFTransform,
    /// An asynchronous (hardware) MFT's events; None for a synchronous one (Microsoft's software encoder).
    events: Option<Events>,
    codec: ICodecAPI,
    /// The encoder's NV12 picture, drawn on the GPU or, with no video processor, on the processor.
    conv: Nv12Input,
    /// H.264: each IDR's SPS is made to say that pictures come out as they are decoded (h264.rs).
    avc: bool,
    /// Said once in the log whether this encoder's SPS needed it.
    told: bool,
    /// What a new converter is made with: the device, and the session's frame and rate.
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    size: (u32, u32),
    fps: u32,
    /// The next picture when it came as the encoder takes it (a game's own, an HDR screen's), not converted by `conv`.
    ready: Option<ID3D11Texture2D>,
    /// Its picture is P010 in BT.2020 PQ; `ready` then holds a blank one from the start, `conv` is not used.
    ten: bool,
    /// The encoder is another GPU's: the picture goes over to it through memory.
    far: Option<super::bridge::Bridge>,
    /// METransformNeedInput events not answered yet.
    credits: u32,
    /// The output type set up, and its codec: set again when the encoder changes its output format (mft.rs).
    out_type: IMFMediaType,
    subtype: GUID,
    /// The bytes of an output sample made here for an encoder that makes none of its own; read again after a format
    /// change.
    out_bytes: Option<u32>,
    /// A keyframe is asked for with the next picture: after a format change the receiver gets the new SPS and PPS.
    key_next: bool,
    frame: i64,
    frame_100ns: i64,
    name: String,
    /// The codec it makes, and whether a picture of the show has come out of it yet.
    codec_of: Codec,
    started: bool,
    /// Pictures of the show out of it, its last failure, and what a test asked of it (`LUCH_ENCODER`, ladder::trouble).
    shown: u64,
    failure: Option<String>,
    trouble: Option<(ladder::Trouble, u64)>,
    /// A test's stall: pictures go in no more, so none comes out.
    stalled: bool,
    _manager: Option<IMFDXGIDeviceManager>,
    /// Last: Media Foundation is shut down after every one of its objects above is released.
    _mf: Option<Mf>,
}

/// One MFStartup, shut down when dropped.
struct Mf;

impl Mf {
    fn start() -> Result<Mf, String> {
        // SAFETY: MFStartup has no pointers.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.map_err(|e| format!("MFStartup: {e}"))?;
        Ok(Mf)
    }
}

impl Drop for Mf {
    fn drop(&mut self) {
        // SAFETY: balances the MFStartup of `start`.
        let _ = unsafe { MFShutdown() };
    }
}

/// How a failure of the probe's picture begins (`MfEncoder::start`).
const PROBE: &str = "first picture: ";

/// Refusals new in this process, in the log and as non-fatal reports (with the screen's GPU), with what took over
/// (ladder.rs).
fn tell(new: &[ladder::Refusal], vendor: Vendor, took: Option<&ladder::Rung>) {
    for r in new {
        eprintln!("[luch-win] {}", ladder::refused_line(r, took));
        crate::crash::warning("encoder", &ladder::told(r, &format!("{vendor:?}"), took));
    }
}

/// eAVEncH264VProfile values for MF_MT_MPEG2_PROFILE.
const H264_CONSTRAINED_BASELINE: u32 = 256;
const H264_BASELINE: u32 = 66;
/// eAVEncH265VProfile_Main_420_10 and eAVEncAV1VProfile_Main_420_10, the same number.
const MAIN_10: u32 = 2;

/// MF_MT_FRAME_SIZE and MF_MT_FRAME_RATE pack two u32 into one u64, high first.
pub(super) fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub(super) fn set(codec: &ICodecAPI, api: &GUID, v: VARIANT) -> windows::core::Result<()> {
    // SAFETY: valid GUID and VARIANT for the call.
    unsafe { codec.SetValue(api, &v) }
}

fn subtype(c: Codec) -> GUID {
    match c {
        Codec::Avc => MFVideoFormat_H264,
        Codec::Hevc => MFVideoFormat_HEVC,
        Codec::Av1 => MFVideoFormat_AV1,
    }
}

/// The codecs this GPU's driver encodes in hardware (its own MFTs; with no vendor known, any hardware MFT).
pub fn encoders(vendor: Vendor) -> Vec<Codec> {
    // MFTEnumEx reads the registration: no MFStartup (a MFShutdown here would take Media Foundation down under an
    // encoder another thread runs).
    [Codec::Avc, Codec::Hevc, Codec::Av1]
        .into_iter()
        .filter(|c| {
            hardware_mfts(subtype(*c), vendor).is_ok_and(|l| {
                l.iter()
                    .any(|(_, _, of)| of.is_none() || vendor.mft_id().is_none())
            })
        })
        .collect()
}

/// Every hardware encoder MFT for `subtype` that takes NV12, those of `vendor` first, and of each that is not the
/// vendor's, whose it is (its PCI id; 0 not said). On a PC with two GPUs (an NVIDIA card and the processor's AMD or
/// Intel graphics) the merit order may put the other GPU's encoder first, which cannot take our device's textures (it
/// failed with E_OUTOFMEMORY): it gets a device of its own (`far_device`).
fn hardware_mfts(
    subtype: GUID,
    vendor: Vendor,
) -> windows::core::Result<Vec<(IMFActivate, String, Option<u32>)>> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: subtype,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    // SAFETY: MFTEnumEx fills a CoTaskMem array of n activates; each is taken out and the array freed.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&input),
            Some(&output),
            &mut list,
            &mut n,
        )?;
        let all: Vec<Option<IMFActivate>> =
            (0..n as usize).map(|i| (*list.add(i)).take()).collect();
        CoTaskMemFree(Some(list as *const _));
        let text = |a: &IMFActivate, key: &GUID| {
            let mut buf = [0u16; 256];
            let mut len = 0u32;
            match a.GetString(key, &mut buf, Some(&mut len)) {
                Ok(()) => String::from_utf16_lossy(&buf[..len as usize]),
                Err(_) => String::new(),
            }
        };
        let mut found: Vec<(IMFActivate, String, Option<u32>)> = all
            .into_iter()
            .flatten()
            .map(|a| {
                let of = text(&a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute);
                let ours = vendor.mft_id().is_some_and(|v| of.eq_ignore_ascii_case(v));
                let id = of
                    .get(4..)
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .unwrap_or(0);
                let name = text(&a, &MFT_FRIENDLY_NAME_Attribute);
                (a, name, (!ours).then_some(id))
            })
            .collect();
        found.sort_by_key(|f| f.2.is_some()); // stable: merit order within each group
        if found.is_empty() {
            return Err(windows::core::Error::new(
                MF_E_TOPO_CODEC_NOT_FOUND,
                "no hardware encoder",
            ));
        }
        Ok(found)
    }
}

/// A device on the PC's GPU of the maker `pci`, for its encoder, when that is another one than `dev`'s.
fn far_device(dev: &ID3D11Device, pci: u32) -> Option<(ID3D11Device, ID3D11DeviceContext)> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIDevice, IDXGIFactory1};
    // SAFETY: COM calls on valid interfaces, out-structs are owned values.
    unsafe {
        let own = dev
            .cast::<IDXGIDevice>()
            .and_then(|d| d.GetAdapter())
            .and_then(|a| a.GetDesc())
            .ok()?
            .AdapterLuid;
        let f: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        (0..)
            .map_while(|i| f.EnumAdapters1(i).ok())
            .find(|a| {
                a.GetDesc1()
                    .is_ok_and(|d| d.VendorId == pci && d.AdapterLuid != own)
            })
            .and_then(|a| super::dda::device(&a).ok())
    }
}

/// Microsoft's software H.264 encoder (CLSID_MSH264EncoderMFT), registered with every Windows that has Media
/// Foundation: the last resort when no graphics driver encodes. Low-latency mode, CBR and no B-frames are set on it
/// as on the hardware ones (`open`'s knobs).
pub(super) fn software_h264() -> windows::core::Result<IMFActivate> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    // SAFETY: MFTEnumEx fills a CoTaskMem array of n activates; each is taken out and the array freed.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_SYNCMFT,
            Some(&input),
            Some(&output),
            &mut list,
            &mut n,
        )?;
        let all: Vec<Option<IMFActivate>> =
            (0..n as usize).map(|i| (*list.add(i)).take()).collect();
        CoTaskMemFree(Some(list as *const _));
        all.into_iter()
            .flatten()
            .find(|a| {
                a.GetGUID(&MFT_TRANSFORM_CLSID_Attribute).ok() == Some(CLSID_MSH264EncoderMFT)
            })
            .ok_or_else(|| windows::core::Error::new(MF_E_TOPO_CODEC_NOT_FOUND, "not registered"))
    }
}

/// Whether this PC encodes H.264 only on the processor: no hardware H.264 encoder (a virtual machine, a PC with no
/// graphics driver) or `LUCH_ENCODER=software`. A show that tells its size before its encoder starts (AirPlay's)
/// keeps it within 1080p then (quality::software_cap).
pub fn software_only(vendor: Vendor) -> bool {
    ladder::forced_software(std::env::var(ladder::ENV).ok().as_deref())
        || hardware_mfts(subtype(Codec::Avc), vendor).map_or(true, |l| l.is_empty())
}

impl MfEncoder {
    /// An encoder of `s.codec`: the GPU's own hardware encoders, then any other GPU's, then for H.264 Microsoft's
    /// software encoder (a virtual machine, a PC with no graphics driver: LUCH-2D). `first_of` with one codec.
    pub fn new(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        capture: (u32, u32),
        s: &LowLatency,
        vendor: Vendor,
    ) -> Result<Self, String> {
        Self::first_of(
            dev,
            ctx,
            capture,
            &|r| LowLatency {
                codec: r.codec,
                ..*s
            },
            vendor,
            &[s.codec],
            &[],
        )
    }

    /// The first encoder of the ladder (ladder.rs) that starts: `codecs` best first, each on every hardware encoder
    /// that makes it, and Microsoft's software H.264 encoder only when none of them did. Starting is set up at the
    /// session's size and one picture encoded (`probe`), so that an encoder that would fail on the first picture is
    /// passed over before the receiver is told the codec. `codec()` says which one it is. `settings` gives each rung
    /// its own: a rung of another codec is sized for that codec's decoder, the software one smaller
    /// (quality::picture); `rung()` says which one started, for its settings. Each refusal new in this process is
    /// said in the log and reported (non-fatal), with what took over; none started: an error naming every refusal.
    pub fn first_of(
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        capture: (u32, u32),
        settings: &dyn Fn(&ladder::Rung) -> LowLatency,
        vendor: Vendor,
        codecs: &[Codec],
        broken: &[ladder::Rung],
    ) -> Result<Self, String> {
        let force = ladder::forced_software(std::env::var(ladder::ENV).ok().as_deref());
        let software = software_h264().is_ok();
        let walked = {
            let mut refused = ladder::refusals().lock().unwrap_or_else(|p| p.into_inner());
            let rungs = ladder::plan(
                codecs,
                |c| {
                    hardware_mfts(subtype(c), vendor)
                        .map(|l| l.into_iter().map(|(_, name, _)| name).collect())
                        .unwrap_or_default()
                },
                software,
                &refused,
                force,
                broken,
            );
            ladder::walk(rungs, &mut refused, |r| {
                Self::start(r, dev, ctx, capture, &settings(r), vendor)
            })
        };
        let took = walked.started.as_ref().ok().map(|(_, r)| r.clone());
        tell(&walked.new, vendor, took.as_ref());
        let (enc, rung) = walked.started?;
        if force {
            eprintln!(
                "[luch-win] {}=software: H.264 on the processor, no hardware encoder tried",
                ladder::ENV
            );
        } else if rung.software {
            eprintln!(
                "[luch-win] no hardware encoder started: H.264 on the processor, with {}",
                rung.name
            );
        }
        Ok(enc)
    }

    /// One rung: its MFT set up at the session's size, and one picture through it.
    fn start(
        rung: &ladder::Rung,
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        capture: (u32, u32),
        s: &LowLatency,
        vendor: Vendor,
    ) -> Result<Self, String> {
        let sub = subtype(rung.codec);
        let (activate, of) = if rung.software {
            (software_h264().map_err(|e| format!("{e}"))?, None)
        } else {
            hardware_mfts(sub, vendor)
                .map_err(|e| format!("{e}"))?
                .into_iter()
                .find(|(_, name, _)| *name == rung.name)
                .map(|(a, _, of)| (a, of))
                .ok_or("no longer registered")?
        };
        let s = LowLatency {
            codec: rung.codec,
            ..*s
        };
        // Another GPU's encoder, with a device of its own: behind this GPU's, before the processor.
        let far = of.and_then(|pci| far_device(dev, pci));
        if s.depth != Depth::Eight && rung.codec != Codec::Avc && !rung.software {
            match Self::start_as(rung, &activate, dev, ctx, capture, &s, true, far.as_ref()) {
                Err(e) if s.depth == Depth::TenOrEight => {
                    eprintln!("[luch-win] {}: no HDR ({e}), SDR", rung.name)
                }
                r => return r,
            }
        }
        Self::start_as(rung, &activate, dev, ctx, capture, &s, false, far.as_ref())
    }

    #[allow(clippy::too_many_arguments)]
    fn start_as(
        rung: &ladder::Rung,
        activate: &IMFActivate,
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        capture: (u32, u32),
        s: &LowLatency,
        ten: bool,
        far: Option<&(ID3D11Device, ID3D11DeviceContext)>,
    ) -> Result<Self, String> {
        let sub = subtype(rung.codec);
        // Each encoder made holds its own MFStartup (`_mf`); a failed one's is shut down after its MFT is.
        let mf = Mf::start()?;
        let r = Self::open(
            activate,
            rung.name.clone(),
            sub,
            dev,
            ctx,
            capture,
            s,
            rung.software,
            ten,
            far,
        )
        .and_then(|mut enc| {
            enc.probe()?;
            Ok(enc)
        });
        match r {
            Ok(mut enc) => {
                enc._mf = Some(mf);
                Ok(enc)
            }
            Err(e) => {
                // SAFETY: valid activate; frees the MFT it made (released above), before Media Foundation goes.
                let _ = unsafe { activate.ShutdownObject() };
                drop(mf);
                Err(e)
            }
        }
    }

    /// The codec this encoder makes.
    pub fn codec(&self) -> Codec {
        self.codec_of
    }

    /// The rung of the ladder it is: its codec, its name, whether it is the software encoder.
    pub fn rung(&self) -> ladder::Rung {
        ladder::Rung {
            codec: self.codec_of,
            name: self.name.clone(),
            software: self.name == ladder::SOFTWARE_H264,
        }
    }

    /// Whether it makes HDR (BT.2020 PQ in 10 bits).
    pub fn ten(&self) -> bool {
        self.ten
    }

    /// Whether a picture of the show has come out of it (`encode`; the probe's does not count): until then a
    /// failure is its refusal, and the next rung may take over (ladder::first_picture_refusal).
    pub fn started(&self) -> bool {
        self.started
    }

    /// One picture through the encoder (the NV12 input as it is, black), before the show: its first ProcessOutput
    /// at the session's size. Its packet is not sent; the show's first picture is a keyframe again.
    fn probe(&mut self) -> Result<(), String> {
        let p = self.encode_nv12(true).map_err(|e| format!("{PROBE}{e}"))?;
        if p.data.is_empty() {
            return Err(format!("{PROBE}an empty packet"));
        }
        self.key_next = true;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn open(
        activate: &IMFActivate,
        name: String,
        subtype: GUID,
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        capture: (u32, u32),
        s: &LowLatency,
        software: bool,
        ten: bool,
        far: Option<&(ID3D11Device, ID3D11DeviceContext)>,
    ) -> Result<Self, String> {
        let at = |step: &'static str| move |e: windows::core::Error| format!("{step}: {e}");
        // SAFETY: COM and MF calls on valid interfaces; attribute GUIDs are constants.
        unsafe {
            let mft: IMFTransform = activate.ActivateObject().map_err(at("ActivateObject"))?;
            // The software encoder is synchronous and reads the picture from memory (the DXGI buffer's Lock copies
            // it there): no events, no device.
            let manager = if software {
                None
            } else {
                // Hardware MFTs refuse every call until the caller says it handles their events itself.
                mft.GetAttributes()
                    .and_then(|a| a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1))
                    .map_err(at("MF_TRANSFORM_ASYNC_UNLOCK"))?;

                let mut token = 0u32;
                let mut manager = None;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)
                    .map_err(at("MFCreateDXGIDeviceManager"))?;
                let manager: IMFDXGIDeviceManager = manager.unwrap();
                manager
                    .ResetDevice(far.map_or(dev, |f| &f.0), token)
                    .map_err(at("ResetDevice"))?;
                mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                    .map_err(at("MFT_MESSAGE_SET_D3D_MANAGER"))?;
                Some(manager)
            };

            // The encoder's knobs, before the media types (NVIDIA's MFT takes the rate control only then) and again
            // after (others only then); a driver that refuses one still encodes, with a little larger frames.
            let codec: ICodecAPI = mft.cast().map_err(at("ICodecAPI"))?;
            let knobs = |codec: &ICodecAPI| {
                let _ = set(codec, &CODECAPI_AVLowLatencyMode, true.into());
                let _ = set(
                    codec,
                    &CODECAPI_AVEncCommonRateControlMode,
                    (eAVEncCommonRateControlMode_CBR.0 as u32).into(),
                );
                let _ = set(
                    codec,
                    &CODECAPI_AVEncCommonMeanBitRate,
                    (s.kbps * 1000).into(),
                );
                let _ = set(codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0u32.into());
                // GOP 0: no automatic IDR, only on request.
                let _ = set(codec, &CODECAPI_AVEncMPVGOPSize, 0u32.into());
                let _ = set(codec, &CODECAPI_AVEncCommonBufferSize, s.vbv_bits().into());
                let _ = set(codec, &CODECAPI_AVEncVideoMaxNumRefFrame, 1u32.into());
                let _ = set(codec, &CODECAPI_AVEncCommonQualityVsSpeed, 0u32.into());
            };
            knobs(&codec);

            let video = |sub: &GUID, color: bool| -> windows::core::Result<IMFMediaType> {
                let t = MFCreateMediaType()?;
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                t.SetGUID(&MF_MT_SUBTYPE, sub)?;
                t.SetUINT64(&MF_MT_FRAME_SIZE, pack(s.width, s.height))?;
                t.SetUINT64(&MF_MT_FRAME_RATE, pack(s.fps, 1))?;
                t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                // SDR BT.709, limited range, said on both types (PROTOCOL.md 4, start.video.color): the converter
                // makes exactly that (convert.rs), and an encoder that writes the VUI from the type says so in the
                // stream instead of leaving the TV to guess. A type it refuses with them goes again without.
                if !color {
                    return Ok(t);
                }
                // An HDR one is BT.2020 PQ (color.rs).
                let (primaries, transfer, matrix) = if ten {
                    (
                        MFVideoPrimaries_BT2020.0,
                        MFVideoTransFunc_2084.0,
                        MFVideoTransferMatrix_BT2020_10.0,
                    )
                } else {
                    (
                        MFVideoPrimaries_BT709.0,
                        MFVideoTransFunc_709.0,
                        MFVideoTransferMatrix_BT709.0,
                    )
                };
                let _ = t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, primaries as u32);
                let _ = t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, transfer as u32);
                let _ = t.SetUINT32(&MF_MT_YUV_MATRIX, matrix as u32);
                let _ = t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32);
                Ok(t)
            };
            // The output type goes first: encoders list their input types only once they know it.
            // The type that took is kept (`out_type`): a stream change none of the offered types fits sets it again.
            let output = |color: bool| -> windows::core::Result<IMFMediaType> {
                let out = video(&subtype, color)?;
                out.SetUINT32(&MF_MT_AVG_BITRATE, s.kbps * 1000)?;
                if ten {
                    out.SetUINT32(&MF_MT_MPEG2_PROFILE, MAIN_10)?;
                }
                if s.baseline && s.codec == Codec::Avc {
                    // Constrained Baseline (eAVEncH264VProfile_ConstrainedBase); an older driver knows only Baseline
                    // (66), which without B-frames, FMO or ASO is the same stream.
                    let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, H264_CONSTRAINED_BASELINE);
                    if mft.SetOutputType(0, &out, 0).is_err() {
                        let _ = out.SetUINT32(&MF_MT_MPEG2_PROFILE, H264_BASELINE);
                    }
                }
                mft.SetOutputType(0, &out, 0)?;
                Ok(out)
            };
            let out = output(true)
                .or_else(|_| output(false))
                .map_err(at("SetOutputType"))?;
            let input = |color: bool| -> windows::core::Result<()> {
                let sub = if ten {
                    MFVideoFormat_P010
                } else {
                    MFVideoFormat_NV12
                };
                mft.SetInputType(0, &video(&sub, color)?, 0)
            };
            input(true)
                .or_else(|_| input(false))
                .map_err(at("SetInputType"))?;
            knobs(&codec);

            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(at("BEGIN_STREAMING"))?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(at("START_OF_STREAM"))?;
            let events = if software {
                None
            } else {
                Some(Events::new(
                    mft.cast().map_err(at("IMFMediaEventGenerator"))?,
                ))
            };
            let conv = Nv12Input::new(dev, ctx, capture, (s.width, s.height), s.fps)?;
            let far = far
                .map(|f| {
                    let format = if ten {
                        DXGI_FORMAT_P010
                    } else {
                        DXGI_FORMAT_NV12
                    };
                    super::bridge::Bridge::new(
                        (dev, ctx),
                        (&f.0, &f.1),
                        (s.width, s.height),
                        format,
                    )
                })
                .transpose()
                .map_err(at("the bridge to the other GPU"))?;
            let ready = if ten {
                Some(blank_p010(dev, (s.width, s.height)).map_err(at("P010"))?)
            } else {
                None
            };
            if far.is_some() {
                eprintln!(
                    "[luch-win] {name}: on the PC's other GPU, the pictures go over through memory"
                );
            }
            let out_bytes =
                sample_bytes(&mft, (s.width, s.height)).map_err(at("GetOutputStreamInfo"))?;
            let trouble = ladder::trouble(std::env::var(ladder::ENV).ok().as_deref(), &name);
            Ok(MfEncoder {
                mft,
                events,
                codec,
                conv,
                avc: s.codec == Codec::Avc,
                told: false,
                dev: dev.clone(),
                ctx: ctx.clone(),
                size: (s.width, s.height),
                fps: s.fps,
                ready,
                ten,
                far,
                credits: 0,
                out_type: out,
                subtype,
                out_bytes,
                key_next: false,
                frame: 0,
                frame_100ns: 10_000_000 / s.fps.max(1) as i64,
                name,
                codec_of: s.codec,
                started: false,
                shown: 0,
                failure: None,
                trouble,
                stalled: false,
                _manager: manager,
                _mf: None,
            })
        }
    }

    /// Waits for the MFT's next event, `STALL` at most, and returns its type.
    fn event(&mut self) -> Result<u32, String> {
        self.events
            .as_mut()
            .ok_or("GetEvent: a synchronous encoder has no events")?
            .next(STALL)
    }

    /// One ProcessOutput: a picture, nothing yet, or a format change (handled here: the output type is set again).
    fn take_output(&mut self) -> windows::core::Result<Took> {
        let mut out = [MFT_OUTPUT_DATA_BUFFER::default()];
        let mut status = 0u32;
        // SAFETY: the output sample is the MFT's own (hardware encoders) or one made here of the size it asked for;
        // both COM fields of the buffer are dropped by hand.
        unsafe {
            if let Some(n) = self.out_bytes {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(n)?)?;
                out[0].pSample = ManuallyDrop::new(Some(sample));
            }
            let r = self.mft.ProcessOutput(0, &mut out, &mut status);
            let [mut b] = out;
            let sample = ManuallyDrop::take(&mut b.pSample);
            ManuallyDrop::drop(&mut b.pEvents);
            let hr = r.as_ref().err().map_or(0, |e| e.code().0);
            match crate::mft::output_step(hr, b.dwStatus) {
                Output::Renegotiate => {
                    self.renegotiate()?;
                    return Ok(Took::Changed);
                }
                Output::NoneYet => return Ok(Took::Nothing),
                Output::Failed => return r.map(|()| Took::Nothing),
                Output::Sample => {}
            }
            let sample = sample
                .ok_or_else(|| windows::core::Error::new(MF_E_UNEXPECTED, "no output sample"))?;
            let idr = sample.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            let buf = sample.ConvertToContiguousBuffer()?;
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut len))?;
            let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
            buf.Unlock()?;
            Ok(Took::Packet(Packet { data, idr }))
        }
    }

    /// The encoder changed its output format (MF_E_TRANSFORM_STREAM_CHANGE): one of the types it offers now, of the
    /// same codec, is set; failing that the one it had. What an output sample needs is read again.
    fn renegotiate(&mut self) -> windows::core::Result<()> {
        // SAFETY: MF calls on a valid MFT.
        unsafe {
            let offered: Vec<IMFMediaType> = (0..32)
                .map_while(|i| self.mft.GetOutputAvailableType(0, i).ok())
                .collect();
            let subtypes: Vec<GUID> = offered
                .iter()
                .map(|t| t.GetGUID(&MF_MT_SUBTYPE).unwrap_or(GUID::zeroed()))
                .collect();
            let set = match crate::mft::pick_type(&subtypes, &self.subtype) {
                Some(k) => self.mft.SetOutputType(0, &offered[k], 0),
                None => Err(windows::core::Error::from(MF_E_INVALIDMEDIATYPE)),
            };
            if let Err(e) = set {
                eprintln!(
                    "[luch-win] {}: an offered output type not taken ({e}): the one set up again",
                    self.name
                );
                self.mft.SetOutputType(0, &self.out_type, 0)?;
            }
            self.out_bytes = sample_bytes(&self.mft, self.size)?;
            eprintln!(
                "[luch-win] {}: the encoder changed its output format: set again ({} types offered)",
                self.name,
                offered.len()
            );
        }
        self.key_next = true;
        Ok(())
    }
}

/// An asynchronous MFT's events, awaited with a time limit: BeginGetEvent, its callback sending the event's type.
struct Events {
    generator: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    got: std::sync::mpsc::Receiver<windows::core::Result<u32>>,
    /// A BeginGetEvent not answered yet (a wait that timed out leaves it so).
    pending: bool,
}

#[implement(IMFAsyncCallback)]
struct EventArrived {
    generator: IMFMediaEventGenerator,
    tx: std::sync::mpsc::Sender<windows::core::Result<u32>>,
}

impl IMFAsyncCallback_Impl for EventArrived_Impl {
    fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> windows::core::Result<()> {
        // The defaults: a standard work queue.
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }

    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        // SAFETY: ends the BeginGetEvent this callback was given to, on its own result.
        let got = unsafe { self.generator.EndGetEvent(result.ok()?) }
            .and_then(|e| unsafe { e.GetType() });
        let _ = self.tx.send(got);
        Ok(())
    }
}

impl Events {
    fn new(generator: IMFMediaEventGenerator) -> Events {
        let (tx, got) = std::sync::mpsc::channel();
        let callback = EventArrived {
            generator: generator.clone(),
            tx,
        }
        .into();
        Events {
            generator,
            callback,
            got,
            pending: false,
        }
    }

    /// The next event's type, or an error when none came `within`.
    fn next(&mut self, within: std::time::Duration) -> Result<u32, String> {
        if !self.pending {
            // SAFETY: a valid generator and callback; one wait at a time.
            unsafe { self.generator.BeginGetEvent(&self.callback, None) }
                .map_err(|e| format!("GetEvent: {e}"))?;
            self.pending = true;
        }
        match self.got.recv_timeout(within) {
            Ok(r) => {
                self.pending = false;
                r.map_err(|e| format!("GetEvent: {e}"))
            }
            Err(_) => Err(format!("{} ({})", stalled(), crate::gpu_class::trouble())),
        }
    }
}

/// What one ProcessOutput gave.
enum Took {
    Packet(Packet),
    /// The encoder wants more input first.
    Nothing,
    /// Its output format changed and was set again: ask again (an asynchronous MFT says when, with its next
    /// METransformHaveOutput).
    Changed,
}

/// How large an output sample to make for this MFT, or None when it makes its own (mft.rs).
pub(super) fn sample_bytes(
    mft: &IMFTransform,
    size: (u32, u32),
) -> windows::core::Result<Option<u32>> {
    // SAFETY: plain call on a valid MFT.
    let info = unsafe { mft.GetOutputStreamInfo(0) }?;
    Ok(crate::mft::sample_bytes(info.dwFlags, info.cbSize, size))
}

impl Encoder for MfEncoder {
    type Frame = ID3D11Texture2D;

    fn name(&self) -> &str {
        &self.name
    }

    fn want(&self) -> Option<Want> {
        // Pictures converted on the processor are for a device that draws nothing.
        (!self.conv.on_cpu() || self.ten).then_some(Want {
            width: self.size.0,
            height: self.size.1,
            fps: self.fps,
            ten: self.ten,
        })
    }

    fn picture(&self, p: &Packet) -> bool {
        ladder::has_picture(self.codec_of, &p.data)
    }

    fn new_input(&mut self, size: (u32, u32)) -> Result<(), String> {
        // Drawn over the whole frame, as at the start; the old capture's input views (and textures) let go.
        self.conv = self
            .conv
            .resized(&self.dev, &self.ctx, size, self.size, self.fps)
            .map_err(|e| format!("converter for {}x{}: {e}", size.0, size.1))?;
        Ok(())
    }

    fn encode(&mut self, frame: &ID3D11Texture2D, idr: bool) -> Result<Packet, String> {
        let p = self.encode_show(frame, idr);
        if let Err(e) = &p {
            self.failure = Some(e.clone());
        }
        p
    }
}

impl OnRung for MfEncoder {
    fn rung(&self) -> ladder::Rung {
        ladder::Rung {
            codec: self.codec_of,
            name: self.name.clone(),
            software: self.name == ladder::SOFTWARE_H264,
        }
    }

    fn started(&self) -> bool {
        self.started
    }

    fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
}

/// How long an encoder that took a picture may give nothing back before it counts as broken: a hardware encoder
/// answers within milliseconds, its first picture within a few hundred.
const STALL: std::time::Duration = std::time::Duration::from_secs(3);

/// The words of an encoder that gave nothing back for `STALL`.
fn stalled() -> String {
    format!(
        "GetEvent: nothing out of the encoder for {} s",
        STALL.as_secs()
    )
}

impl MfEncoder {
    /// One picture of the show, with what a test asked of the encoder (`LUCH_ENCODER`).
    fn encode_show(&mut self, frame: &ID3D11Texture2D, idr: bool) -> Result<Packet, String> {
        if !self.started
            && ladder::fails_first(std::env::var(ladder::ENV).ok().as_deref(), &self.name)
        {
            return Err(format!(
                "{}=fail-first: {} refused the first picture, for a test",
                ladder::ENV,
                self.name
            ));
        }
        match self.trouble {
            Some((ladder::Trouble::Fail, n)) if self.shown >= n => {
                return Err(format!(
                    "{}=fail-after: {} broke after {n} pictures, for a test",
                    ladder::ENV,
                    self.name
                ))
            }
            Some((ladder::Trouble::Stall, n)) if self.shown >= n => {
                if self.events.is_none() {
                    // Microsoft's software encoder is synchronous: it would hang the show rather than time out.
                    return Err(stalled());
                }
                self.stalled = true;
            }
            _ => {}
        }
        let p = self.encode_from(Some(frame), idr)?;
        // Parameter sets alone are no picture of the show: a failure after them is still a refusal at the start.
        if ladder::has_picture(self.codec_of, &p.data) {
            self.started = true;
        }
        self.shown += 1;
        Ok(p)
    }
}

impl MfEncoder {
    /// `f` as the next picture: as it is when it came as the encoder takes it (Capture::fit), else converted.
    fn take(&mut self, f: &ID3D11Texture2D) -> windows::core::Result<()> {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: a valid texture and a local out-value.
        unsafe { f.GetDesc(&mut d) };
        let own = if self.ten {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        };
        if d.Format == own && (d.Width, d.Height) == self.size {
            self.ready = Some(f.clone());
            return Ok(());
        }
        if self.ten {
            return Err(windows::core::Error::new(
                windows::Win32::Foundation::E_INVALIDARG,
                format!("an HDR show's picture came in DXGI format {}", d.Format.0),
            ));
        }
        self.ready = None;
        self.conv.convert(f)
    }

    /// The NV12 input as it is into the encoder (the probe's picture).
    fn encode_nv12(&mut self, idr: bool) -> Result<Packet, String> {
        self.encode_from(None, idr)
    }

    /// `frame` converted into the NV12 input (None: that input as it is), then encoded.
    fn encode_from(
        &mut self,
        frame: Option<&ID3D11Texture2D>,
        idr: bool,
    ) -> Result<Packet, String> {
        let e = |what: &'static str| move |err: windows::core::Error| format!("{what}: {err}");
        if self.events.is_none() {
            if let Some(f) = frame {
                self.take(f).map_err(e(ladder::CONVERT))?;
            }
            return self.encode_sync(idr);
        }
        while self.credits == 0 {
            match self.event()? as i32 {
                t if t == METransformNeedInput.0 => self.credits += 1,
                t if t == METransformHaveOutput.0 => {
                    // A late packet of an earlier frame: no longer wanted. A format change is set again in there.
                    let _ = self.take_output();
                }
                _ => {}
            }
        }
        if let Some(f) = frame {
            self.take(f).map_err(e(ladder::CONVERT))?;
        }
        if !self.stalled {
            self.submit(idr).map_err(e("ProcessInput"))?;
        }
        self.credits -= 1;
        let mut changes = 0;
        loop {
            match self.event()? as i32 {
                t if t == METransformNeedInput.0 => self.credits += 1,
                t if t == METransformHaveOutput.0 => {
                    match self.take_output().map_err(e("ProcessOutput"))? {
                        Took::Packet(p) => return Ok(self.finish(p, idr)),
                        // The format was set again: the picture comes with the next METransformHaveOutput.
                        Took::Changed if changes < crate::mft::MAX_CHANGES => changes += 1,
                        Took::Changed => return Err(changed_too_often(changes)),
                        Took::Nothing => {}
                    }
                }
                _ => {}
            }
        }
    }
}

/// A P010 picture nothing was drawn into, for the probe.
fn blank_p010(
    dev: &ID3D11Device,
    (width, height): (u32, u32),
) -> windows::core::Result<ID3D11Texture2D> {
    let d = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_P010,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut t = None;
    // SAFETY: a complete description and a local out-pointer.
    unsafe { dev.CreateTexture2D(&d, None, Some(&mut t))? };
    Ok(t.expect("a texture made"))
}

fn changed_too_often(n: u32) -> String {
    format!("ProcessOutput: the output format changed {n} times without a picture")
}

impl MfEncoder {
    /// The converted picture (`conv`) into the encoder, as the next frame.
    fn submit(&mut self, idr: bool) -> windows::core::Result<()> {
        // SAFETY: MF calls on valid interfaces; the sample holds its own reference to the texture.
        unsafe {
            if idr || self.key_next {
                self.key_next = false;
                let _ = set(&self.codec, &CODECAPI_AVEncVideoForceKeyFrame, 1u32.into());
            }
            let picture = match &self.ready {
                Some(t) => Nv12::Texture(t),
                None => self.conv.picture(),
            };
            let carried;
            let picture = match (&mut self.far, picture) {
                (Some(f), Nv12::Texture(t)) => {
                    carried = f.carry(t)?;
                    Nv12::Texture(&carried)
                }
                (_, p) => p,
            };
            let buf = match picture {
                // Microsoft's software encoder reads it with Lock, which copies the texture to memory.
                Nv12::Texture(t) => MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, t, 0, false)?,
                // Drawn on the processor: a buffer in memory, as the software encoder reads it anyway.
                Nv12::Memory(m) => {
                    let n = m.len() as u32;
                    let buf = MFCreateMemoryBuffer(n)?;
                    let mut ptr = std::ptr::null_mut();
                    buf.Lock(&mut ptr, None, None)?;
                    std::ptr::copy_nonoverlapping(m.as_ptr(), ptr, m.len());
                    buf.Unlock()?;
                    buf.SetCurrentLength(n)?;
                    buf
                }
            };
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buf)?;
            sample.SetSampleTime(self.frame * self.frame_100ns)?;
            sample.SetSampleDuration(self.frame_100ns)?;
            self.frame += 1;
            self.mft.ProcessInput(0, &sample, 0)
        }
    }

    /// A synchronous MFT (Microsoft's software H.264 encoder): the picture in, its packet asked for at once. In
    /// low-latency mode each picture comes out before the next goes in; one that does not is given the same picture
    /// again rather than waiting a frame.
    fn encode_sync(&mut self, idr: bool) -> Result<Packet, String> {
        let e = |what: &'static str| move |err: windows::core::Error| format!("{what}: {err}");
        let mut changes = 0;
        for _ in 0..SYNC_INPUTS {
            match self.submit(idr) {
                Err(err) if err.code() == MF_E_NOTACCEPTING => {
                    // It holds output not yet asked for: older pictures, no longer wanted.
                    for _ in 0..SYNC_INPUTS * 2 {
                        if let Took::Nothing = self.take_output().map_err(e("ProcessOutput"))? {
                            break;
                        }
                    }
                    self.submit(idr).map_err(e("ProcessInput"))?;
                }
                r => r.map_err(e("ProcessInput"))?,
            }
            loop {
                match self.take_output().map_err(e("ProcessOutput"))? {
                    Took::Packet(p) => return Ok(self.finish(p, idr)),
                    Took::Changed if changes < crate::mft::MAX_CHANGES => changes += 1,
                    Took::Changed => return Err(changed_too_often(changes)),
                    Took::Nothing => break,
                }
            }
        }
        Err(format!(
            "ProcessOutput: no picture out of {SYNC_INPUTS} given in"
        ))
    }

    /// The packet as sent: a keyframe if one was asked for, its SPS saying that pictures come out at once.
    fn finish(&mut self, mut p: Packet, idr: bool) -> Packet {
        p.idr |= idr;
        // Media Foundation's encoders need not write the VUI's bitstream restriction (no reordering): a decoder not
        // told so holds pictures back until its buffer is full.
        if self.avc && p.idr {
            let fixed = crate::h264::low_delay_access_unit(&p.data);
            if !self.told {
                self.told = true;
                eprintln!(
                    "[luch-win] {}: its SPS {}",
                    self.name,
                    if fixed.is_some() {
                        "lacked the bitstream restriction: written in"
                    } else {
                        "says pictures come out at once"
                    }
                );
            }
            if let Some(au) = fixed {
                p.data = au;
            }
        }
        p
    }
}

/// The same picture given to a synchronous encoder that wants more before it gives one out.
const SYNC_INPUTS: u32 = 4;

impl Drop for MfEncoder {
    fn drop(&mut self) {
        // SAFETY: valid MFT, after its last use (Media Foundation is shut down by `_mf`, after the fields).
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            // A stalled encoder still holds the wait for its event: shut down, it lets go of it.
            if self.events.as_ref().is_some_and(|e| e.pending) {
                if let Ok(s) = self.mft.cast::<IMFShutdown>() {
                    let _ = s.Shutdown();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    /// The NAL units of an Annex-B access unit (start codes taken out).
    fn nals(au: &[u8]) -> Vec<&[u8]> {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 3 <= au.len() {
            if au[i..i + 3] == [0, 0, 1] {
                starts.push(i + 3);
                i += 3;
            } else {
                i += 1;
            }
        }
        starts
            .iter()
            .enumerate()
            .map(|(k, &s)| {
                let mut e = starts.get(k + 1).map_or(au.len(), |n| n - 3);
                while e > s && au[e - 1] == 0 {
                    e -= 1;
                }
                &au[s..e]
            })
            .collect()
    }

    /// A BGRA picture of `size` on `dev`, as a capture gives.
    fn picture(dev: &ID3D11Device, (w, h): (u32, u32)) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let mut tex = None;
        // SAFETY: a texture made on our device from a complete description.
        unsafe { dev.CreateTexture2D(&desc, None, Some(&mut tex)) }.unwrap();
        tex.unwrap()
    }

    /// A D3D11 device on WARP, Windows' own software renderer: what GitHub's runners and a PC with no graphics
    /// driver have. Its device has no video processor.
    fn warp() -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, ID3D11Multithread, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
        };
        for flags in [
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        ] {
            let (mut dev, mut ctx) = (None, None);
            // SAFETY: out-pointers to locals.
            let made = unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    flags,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut dev),
                    None,
                    Some(&mut ctx),
                )
            };
            if made.is_ok() {
                let dev: ID3D11Device = dev.unwrap();
                // SAFETY: a valid device.
                let _ = unsafe {
                    dev.cast::<ID3D11Multithread>()
                        .map(|m| m.SetMultithreadProtected(true))
                };
                eprintln!("WARP device made with flags {:#x}", flags.0);
                return Some((dev, ctx.unwrap()));
            }
        }
        None
    }

    /// Microsoft's software H.264 encoder through the real ladder and pipeline, as LUCH_ENCODER=software (or a PC
    /// with no hardware encoder) has it, on `dev`: started with its probe picture, then a few pictures of a show, the
    /// first an IDR with its SPS and PPS, the others not. Returns whether its picture was drawn on the processor.
    fn software_show(dev: &ID3D11Device, ctx: &ID3D11DeviceContext, cpu: bool) -> bool {
        let (w, h) = (1280u32, 720u32);
        let s = LowLatency::new(w, h, 60, Codec::Avc);
        let rungs = ladder::plan(
            &[Codec::Hevc, Codec::Avc],
            |_| vec!["a hardware encoder".to_string()],
            software_h264().is_ok(),
            &ladder::Refusals::default(),
            true,
            &[],
        );
        assert_eq!(rungs.len(), 1, "registered: {rungs:?}");
        super::super::convert::FORCE_CPU.with(|f| f.set(cpu));
        let started = MfEncoder::start(&rungs[0], dev, ctx, (1920, 1080), &s, Vendor::Other);
        super::super::convert::FORCE_CPU.with(|f| f.set(false));
        let mut enc = started.expect("the software encoder starts");
        assert_eq!(enc.codec(), Codec::Avc);
        assert!(!enc.started(), "the probe's picture is not the show's");
        let on_cpu = enc.conv.on_cpu();
        let tex = picture(dev, (1920, 1080));
        let t0 = std::time::Instant::now();
        let idr = enc.encode(&tex, true).unwrap();
        assert!(enc.started());
        assert!(idr.idr);
        let types: Vec<u8> = nals(&idr.data).iter().map(|n| n[0] & 0x1f).collect();
        eprintln!(
            "{} (converted on the {}): IDR of {} bytes, NAL types {types:?}",
            enc.name(),
            if on_cpu { "processor" } else { "GPU" },
            idr.data.len()
        );
        assert!(types.contains(&7), "an SPS: {types:?}");
        assert!(types.contains(&8), "a PPS: {types:?}");
        assert!(types.contains(&5), "an IDR slice: {types:?}");
        let sps = nals(&idr.data)
            .into_iter()
            .find_map(crate::h264::read_sps)
            .expect("an SPS that reads");
        eprintln!("its SPS: {sps:?}");
        for _ in 0..10 {
            let p = enc.encode(&tex, false).unwrap();
            assert!(!p.idr);
            assert!(!p.data.is_empty());
        }
        eprintln!("11 pictures in {:?}", t0.elapsed());
        let again = enc.encode(&tex, true).unwrap();
        assert!(again.idr, "a keyframe on request");
        // A new capture size (a monitor's mode changed) keeps the same kind of converter.
        enc.new_input((1280, 1024)).unwrap();
        assert_eq!(enc.conv.on_cpu(), on_cpu);
        let other = picture(dev, (1280, 1024));
        assert!(!enc.encode(&other, false).unwrap().data.is_empty());
        // Released before Media Foundation is shut down (`_mf`): the other way round it crashed (0xC0000005).
        drop(enc);
        on_cpu
    }

    /// The software encoder on the graphics card's device: the video processor draws its picture. Fails where it
    /// is not registered (Windows N without its media pack).
    #[test]
    fn the_software_h264_encoder_gives_an_idr_with_its_parameter_sets() {
        let Ok((dev, ctx)) = super::super::decode::device() else {
            eprintln!("no D3D11 device: skipped");
            return;
        };
        software_show(&dev, &ctx, false);
    }

    /// LUCH_CONVERT=cpu: the same show with its picture drawn on the processor.
    #[test]
    fn the_software_h264_encoder_takes_a_picture_drawn_on_the_processor() {
        let Ok((dev, ctx)) = super::super::decode::device() else {
            eprintln!("no D3D11 device: skipped");
            return;
        };
        assert!(software_show(&dev, &ctx, true), "LUCH_CONVERT=cpu");
    }

    /// GitHub's runner, or a PC with no graphics driver: a WARP device, with no video processor. The show still
    /// starts, drawn on the processor.
    #[test]
    fn on_a_device_without_a_video_processor_the_show_still_starts() {
        let Some((dev, ctx)) = warp() else {
            eprintln!("no WARP device: skipped");
            return;
        };
        let has_vp = dev
            .cast::<windows::Win32::Graphics::Direct3D11::ID3D11VideoDevice>()
            .is_ok();
        let on_cpu = software_show(&dev, &ctx, false);
        eprintln!("WARP has a video device: {has_vp}; drawn on the processor: {on_cpu}");
    }

    /// A BGRA picture of `size` on `dev` in one colour.
    fn coloured(dev: &ID3D11Device, (w, h): (u32, u32), [r, g, b]: [u8; 3]) -> ID3D11Texture2D {
        use windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA;
        let px: Vec<u8> = [b, g, r, 255].repeat((w * h) as usize);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: px.as_ptr() as *const _,
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        // SAFETY: a texture made on our device from a complete description and pixels that outlive the call.
        unsafe { dev.CreateTexture2D(&desc, Some(&data), Some(&mut tex)) }.unwrap();
        tex.unwrap()
    }

    /// The receiver on a PC with no graphics driver: a WARP device, whose decoder cannot use D3D11VA (FFmpeg's
    /// D3D11VA device needs the video device it lacks). The stream is decoded on the processor into memory, and the
    /// picture is what was sent: red, as BT.709 limited range has it, give or take the encoder's loss.
    #[test]
    fn on_a_device_without_a_video_processor_the_receiver_decodes_into_memory() {
        let Some((dev, ctx)) = warp() else {
            eprintln!("no WARP device: skipped");
            return;
        };
        let (w, h) = (640u32, 360u32);
        let s = LowLatency::new(w, h, 60, Codec::Avc);
        let rungs = ladder::plan(
            &[Codec::Avc],
            |_| Vec::new(),
            software_h264().is_ok(),
            &ladder::Refusals::default(),
            true,
            &[],
        );
        let mut enc = MfEncoder::start(&rungs[0], &dev, &ctx, (w, h), &s, Vendor::Other)
            .expect("the software encoder starts");
        let red = coloured(&dev, (w, h), [255, 0, 0]);
        let mut dec = super::super::decode::Decoder::new(&dev, "video/avc", w, h)
            .expect("a decoder on a device without a video processor");
        eprintln!("decoder: {}", dec.name());
        let mut got = None;
        for k in 0..5 {
            let p = enc.encode(&red, k == 0).unwrap();
            if let Some(pic) = dec.decode(&p.data, p.idr).unwrap() {
                got = Some(pic);
            }
        }
        let pic = got.expect("a decoded picture");
        assert_eq!((pic.width, pic.height), (w, h));
        assert!(
            pic.texture.is_none(),
            "a picture in memory, not in a texture"
        );
        let ((ys, yp), (uv, uvp)) = pic.planes().expect("the picture's planes");
        let (y, cb, cr) = (ys[100 * yp + 100], uv[50 * uvp + 100], uv[50 * uvp + 101]);
        eprintln!("Y {y} Cb {cb} Cr {cr}");
        assert!(
            (y as i32 - 63).abs() <= 4
                && (cb as i32 - 102).abs() <= 4
                && (cr as i32 - 240).abs() <= 4
        );
        drop(dec);
        drop(enc);
    }

    /// The graphics card's H.264 encoder, as a session uses it: its IDR's SPS says that pictures come out as they
    /// are decoded (written by the encoder, or by h264.rs). Skipped where there is no hardware encoder.
    #[test]
    fn an_h264_idr_says_its_pictures_come_out_at_once() {
        let Ok((dev, ctx)) = super::super::decode::device() else {
            eprintln!("no D3D11 device: skipped");
            return;
        };
        let (w, h) = (640u32, 368u32);
        let s = LowLatency::new(w, h, 60, Codec::Avc);
        let mut enc = match MfEncoder::new(&dev, &ctx, (w, h), &s, Vendor::Other) {
            Ok(e) => e,
            Err(e) => {
                eprintln!("no hardware H.264 encoder ({e}): skipped");
                return;
            }
        };
        let tex = picture(&dev, (w, h));
        let idr = enc.encode(&tex, true).unwrap();
        assert!(idr.idr);
        let sps = nals(&idr.data)
            .into_iter()
            .find_map(crate::h264::read_sps)
            .expect("an SPS in the IDR");
        eprintln!("{} wrote {sps:?}", enc.name());
        let (reorder, buffering) = sps.restriction.expect("a bitstream restriction");
        assert_eq!(reorder, 0);
        assert!(buffering > sps.max_num_ref_frames, "{sps:?}");
        let p = enc.encode(&tex, false).unwrap();
        assert!(!p.idr);
    }

    /// Microsoft's software H.264 encoder told to break after 3 pictures (`fail-after`, as LUCH_ENCODER sets it):
    /// 3 pictures, then a failure that the ladder takes for a break mid-show.
    #[test]
    fn an_encoder_told_to_fail_after_3_pictures_breaks_mid_show() {
        let Ok((dev, ctx)) = super::super::decode::device() else {
            eprintln!("no D3D11 device: skipped");
            return;
        };
        let s = LowLatency::new(640, 368, 60, Codec::Avc);
        let rungs = ladder::plan(
            &[Codec::Avc],
            |_| Vec::new(),
            software_h264().is_ok(),
            &ladder::Refusals::default(),
            true,
            &[],
        );
        let mut enc = MfEncoder::start(&rungs[0], &dev, &ctx, (640, 368), &s, Vendor::Other)
            .expect("the software encoder starts");
        enc.trouble = Some((ladder::Trouble::Fail, 3));
        let tex = picture(&dev, (640, 368));
        for k in 0..3 {
            enc.encode(&tex, k == 0).expect("the first 3 pictures");
        }
        let e = enc.encode(&tex, false).unwrap_err();
        assert!(e.contains("fail-after"), "{e}");
        assert_eq!(enc.failure(), Some(e.as_str()));
        assert_eq!(
            ladder::failed(&e, enc.failure(), enc.started()),
            Some(ladder::Failed::MidShow(e.clone()))
        );
    }

    /// A hardware encoder that takes pictures and gives nothing back (`stall-after`: they go in no more) is broken
    /// after STALL, not waited for for ever; and it is let go of without hanging. Skipped without one.
    #[test]
    fn a_hardware_encoder_that_gives_nothing_back_breaks_after_the_stall_time() {
        let Ok((dev, ctx)) = super::super::decode::device() else {
            eprintln!("no D3D11 device: skipped");
            return;
        };
        let s = LowLatency::new(640, 368, 60, Codec::Avc);
        let mut enc = match MfEncoder::new(&dev, &ctx, (640, 368), &s, Vendor::Other) {
            Ok(e) if e.events.is_some() => e,
            _ => {
                eprintln!("no hardware H.264 encoder: skipped");
                return;
            }
        };
        enc.trouble = Some((ladder::Trouble::Stall, 2));
        let tex = picture(&dev, (640, 368));
        enc.encode(&tex, true).unwrap();
        enc.encode(&tex, false).unwrap();
        let t0 = std::time::Instant::now();
        let e = enc.encode(&tex, false).unwrap_err();
        let took = t0.elapsed();
        eprintln!("{}: {e} after {took:?}", enc.name());
        assert_eq!(e, stalled());
        assert!(took >= STALL && took < STALL * 2, "{took:?}");
        assert_eq!(
            ladder::failed(&e, enc.failure(), enc.started()),
            Some(ladder::Failed::MidShow(e.clone()))
        );
        let t0 = std::time::Instant::now();
        drop(enc);
        assert!(t0.elapsed() < STALL, "let go of at once");
    }

    /// The real encoders down the ladder: the first H.264 one breaks after 3 pictures of the show, and the next one
    /// (another GPU's, or the software one) goes on in the same stream from a keyframe, with no new start; the broken
    /// one is not taken again.
    #[test]
    fn a_real_encoder_that_breaks_mid_show_hands_over_to_the_next() {
        let Ok((dev, ctx)) = super::super::decode::device() else {
            eprintln!("no D3D11 device: skipped");
            return;
        };
        let s = LowLatency::new(640, 368, 60, Codec::Avc);
        let mut enc = MfEncoder::first_of(
            &dev,
            &ctx,
            (640, 368),
            &|_| s,
            Vendor::Other,
            &[Codec::Avc],
            &[],
        )
        .expect("an H.264 encoder");
        let first = enc.rung();
        enc.trouble = Some((ladder::Trouble::Fail, 3));
        let tex = picture(&dev, (640, 368));
        let mut sent: Vec<(String, bool)> = Vec::new();
        let mut starts = 0;
        let mut skipped = Vec::new();
        let r = crate::pipeline::climb(
            &mut enc,
            &|_| (640, 368),
            &|| "test".into(),
            &|| false,
            |enc| {
                for k in 0..4 {
                    let p = enc.encode(&tex, k == 0)?;
                    sent.push((enc.name().to_string(), p.idr));
                }
                Ok(crate::pipeline::Counts::default())
            },
            |_, broken| {
                skipped = broken.to_vec();
                MfEncoder::first_of(
                    &dev,
                    &ctx,
                    (640, 368),
                    &|_| s,
                    Vendor::Other,
                    &[Codec::Avc],
                    broken,
                )
            },
            |_, _| {
                starts += 1;
                Ok(())
            },
        );
        if let Err(e) = &r {
            assert!(e.contains("no other took over"), "{e}");
            eprintln!("only one H.264 encoder here: {e}");
            return;
        }
        eprintln!("{sent:?}");
        assert_eq!(skipped.as_slice(), std::slice::from_ref(&first));
        assert_eq!(starts, 0, "the same codec: no new start");
        assert_eq!(sent.len(), 7);
        assert!(sent[..3].iter().all(|(n, _)| *n == first.name));
        assert!(sent[3..].iter().all(|(n, _)| *n != first.name));
        assert!(
            sent[0].1 && sent[3].1,
            "each encoder starts from a keyframe"
        );
        assert!(!sent[4].1);
    }
}
