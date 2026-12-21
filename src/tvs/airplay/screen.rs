//! AirPlay screen mirroring (docs/airplay.md, "The screen"): this computer's picture and sound on an Apple TV or an
//! AirPlay 2 TV, as tvpipe's sender spec (`docs/airplay-mirroring.md`, Apache-2.0) describes the "HAP profile":
//!
//! 1. the link of every AirPlay 2 session (session.rs `link`: `/info`, a pairing, the RTSP sealed);
//! 2. `SETUP` of the session (`isScreenMirroringSession`, NTP timing with our timing port), the events connection,
//!    `GET /info` again for the picture's size (`displays`), `RECORD`;
//! 3. `SETUP` of the sound (type 96, ALAC, a ChaCha20 key of ours in `shk`) and of the picture (type 110), which
//!    answers a TCP port;
//! 4. on that TCP connection each frame behind a 128-byte header: a codec packet (avcC or hvc1) before each new
//!    SPS/PPS, then every access unit sealed with ChaCha20-Poly1305 under a key from the pairing's secret
//!    (`DataStream-Salt<id>`), the header as AAD, and a heartbeat each second; `POST /feedback` every 2 s;
//! 5. the sound as RTP to the device's data port, sealed like AirPlay 2 audio, with a sync each second.
//!
//! With the HomeKit pairing the picture's key comes from the pairing, and an Apple TV 4K (tvOS 26), LG and Samsung TVs
//! take it so (tvpipe's measurements). Devices of the old way (an Apple TV 3, a projector's AirPlay receiver: no HomeKit
//! pairing, FairPlay SAP announced) get the same session with what FairPlay gave (session.rs `legacy_link`): the RTSP
//! plain, `ekey`, `eiv` and `et` 32 at the session's root, no `shk` in the sound's descriptor, `eiv` as the picture's
//! `shiv`; the sound's packets under AES-128-CBC, the frames under one AES-128-CTR keystream (fairplay.rs), the
//! sequence doubletake's sender uses and UxPlay's receiver takes.
//!
//! Timing is NTP: the device asks our clock on our timing port, and every picture and sound is stamped with the
//! moment it was captured on that clock plus the lead of the latency profile (`Latency`).

use std::{
    collections::VecDeque,
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpStream, UdpSocket},
    sync::mpsc,
};

use super::{
    fairplay, hap,
    plist::{self, Plist},
    rtp, rtsp,
    session::{self, Ask, Asks, Chunk, Events, Fail, Link, Stats, Target},
};

// ---------- the latency profile ----------

/// How far ahead of its capture each picture and sound is played: the leads Apple's senders use (tvpipe §2.7).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Latency {
    pub name: &'static str,
    pub video_ms: u32,
    pub audio_ms: u32,
    /// The sound's buffer is `latencyMin` too (LG TVs, which ignore the syncs' lead).
    pub fixed_audio: bool,
}

impl Latency {
    /// The profile for a session: `asked` "low", "normal", "wireless", a number of ms, or "" / "auto": the lowest that
    /// plays without gaps on that route, "normal" on a wire and "wireless" over Wi-Fi (Apple's own choice; the
    /// "normal" sound lead glitched once a second on an Apple TV over Wi-Fi in tvpipe's measurements). An LG TV with
    /// sound takes 300 ms for both, or its sound crackles.
    pub fn pick(asked: &str, wireless: bool, lg: bool, audio: bool) -> Latency {
        let p = |name, video_ms, audio_ms| Latency {
            name,
            video_ms,
            audio_ms,
            fixed_audio: lg,
        };
        match asked.trim() {
            "low" => p("low", 40, 50),
            "normal" => p("normal", 75, 85),
            "wireless" => p("wireless", 100, 170),
            ms if ms.parse::<u32>().is_ok() => {
                let ms = ms.parse::<u32>().unwrap().clamp(5, 2000);
                p("fixed", ms, ms)
            }
            _ if lg && audio => p("lg", 300, 300),
            _ if wireless => p("wireless", 100, 170),
            _ => p("normal", 75, 85),
        }
    }

    /// The sound's lead in samples (truncated, as Apple's senders do).
    pub fn audio_samples(&self) -> u32 {
        (self.audio_ms as u64 * rtp::RATE as u64 / 1000) as u32
    }
}

// ---------- the picture's size ----------

/// The device's screen as its `/info` `displays` says (tvpipe §2.6).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Canvas {
    pub width: u32,
    pub height: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
}

impl Canvas {
    /// From an `/info` dictionary; without `displays`, 1920x1080 or 1280x720 by feature 28.
    pub fn of(info: &Plist, features: u64) -> Canvas {
        let d = info
            .get("displays")
            .and_then(Plist::as_array)
            .and_then(|a| a.first());
        let int = |k: &str| {
            d.and_then(|d| d.get(k))
                .and_then(Plist::as_u64)
                .filter(|v| *v > 0)
                .map(|v| v as u32)
        };
        let (width, height) = match (int("widthPixels"), int("heightPixels")) {
            (Some(w), Some(h)) => (w, h),
            _ => match (int("width"), int("height")) {
                (Some(w), Some(h)) => (w, h),
                _ if super::has(features, 28) => (1920, 1080),
                _ => (1280, 720),
            },
        };
        let (max_width, max_height) = match (int("widthPixelsMax"), int("heightPixelsMax")) {
            (Some(w), Some(h)) => (w, h),
            _ => (width, height),
        };
        Canvas {
            width,
            height,
            max_width,
            max_height,
            max_fps: int("maxFPS").unwrap_or(30),
        }
    }

    /// Whether `/info` said anything of the screen.
    pub fn known(info: &Plist) -> bool {
        info.get("displays")
            .and_then(Plist::as_array)
            .is_some_and(|a| !a.is_empty())
    }

    /// The size to encode at: the screen's, or the larger of it and the decoder's maximum when that is no more than
    /// 1080p; `asked` (both sides) when it fits, else scaled into it. Even sides.
    pub fn size(&self, asked: Option<(u32, u32)>) -> (u32, u32) {
        let (mut w, mut h) = (self.width, self.height);
        if self.max_width <= 1920 && self.max_height <= 1080 {
            w = w.max(self.max_width);
            h = h.max(self.max_height);
        }
        if let Some((aw, ah)) = asked.filter(|(a, b)| *a > 0 && *b > 0) {
            if aw <= w && ah <= h {
                (w, h) = (aw, ah);
            } else {
                let k = (w as f64 / aw as f64).min(h as f64 / ah as f64);
                (w, h) = (
                    (aw as f64 * k).round() as u32,
                    (ah as f64 * k).round() as u32,
                );
            }
        }
        (w & !1, h & !1)
    }
}

// ---------- the picture's packets ----------

pub const HEADER: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn mime(self) -> &'static str {
        match self {
            Codec::H264 => crate::tvs::mime::AVC,
            Codec::Hevc => crate::tvs::mime::HEVC,
        }
    }
}

/// NTP seconds from 1900 to 1970: the picture's times are our clock without them (tvpipe §7.3).
const NTP_UNIX: u64 = 2_208_988_800 << 32;

/// The time a picture captured at `t` is shown at: our clock (as the device follows it, less the NTP era) plus
/// `lead`, in 32.32 seconds.
pub fn picture_time(clock: &rtp::Clock, t: Instant, lead: Duration) -> u64 {
    let lead = (lead.as_secs() << 32) | (((lead.subsec_nanos() as u64) << 32) / 1_000_000_000);
    clock.at(t).wrapping_sub(NTP_UNIX).wrapping_add(lead)
}

/// The codec packet's header (type 1): the encoded size in three places, no rectangle origin.
pub fn codec_header(payload: usize, time: u64, (w, h): (u32, u32), codec: Codec) -> [u8; HEADER] {
    let mut b = [0u8; HEADER];
    b[0..4].copy_from_slice(&(payload as u32).to_le_bytes());
    b[4] = 0x01;
    b[6] = match codec {
        Codec::H264 => 0x16,
        Codec::Hevc => 0x1e,
    };
    b[7] = 0x01;
    b[8..16].copy_from_slice(&time.to_le_bytes());
    for at in [16, 40, 56] {
        b[at..at + 4].copy_from_slice(&(w as f32).to_le_bytes());
        b[at + 4..at + 8].copy_from_slice(&(h as f32).to_le_bytes());
    }
    b
}

/// A frame's header (type 0): its sealed length, whether it holds an IDR, its time. The timeline field stays 0 with
/// NTP timing.
pub fn frame_header(sealed_len: usize, idr: bool, time: u64) -> [u8; HEADER] {
    let mut b = [0u8; HEADER];
    b[0..4].copy_from_slice(&(sealed_len as u32).to_le_bytes());
    b[5] = if idr { 0x10 } else { 0 };
    b[8..16].copy_from_slice(&time.to_le_bytes());
    b
}

/// The heartbeat sent each second (type 2).
pub fn heartbeat() -> [u8; HEADER] {
    let mut b = [0u8; HEADER];
    b[4] = 0x02;
    b[6] = 0x1e;
    b
}

/// The picture's key: HKDF-SHA512 of the pairing's secret with "DataStream-Salt" and the stream's id.
pub fn picture_key(secret: &[u8], stream_id: u64) -> [u8; 32] {
    hap::derive(
        &format!("DataStream-Salt{stream_id}"),
        "DataStream-Output-Encryption-Key",
        secret,
    )
}

/// A frame of the old way: its header (the plain length) and the access unit under the stream's AES-CTR, which goes on
/// from frame to frame.
pub fn ctr_frame(ctr: &mut fairplay::Ctr, idr: bool, time: u64, plain: &[u8]) -> Vec<u8> {
    let mut out = frame_header(plain.len(), idr, time).to_vec();
    let at = out.len();
    out.extend_from_slice(plain);
    ctr.apply(&mut out[at..]);
    out
}

/// How a session's frames are keyed: from the pairing (ChaCha20-Poly1305), or the old way (AES-CTR of FairPlay's key).
pub enum Sealer {
    Pairing(FrameSeal),
    FairPlay(Box<fairplay::Ctr>),
}

impl Sealer {
    pub fn frame(&mut self, idr: bool, time: u64, plain: &[u8]) -> Vec<u8> {
        match self {
            Sealer::Pairing(s) => s.frame(idr, time, plain),
            Sealer::FairPlay(c) => ctr_frame(c, idr, time, plain),
        }
    }
}

/// Seals frames: ChaCha20-Poly1305, the nonce a counter of frames from 0, the header (with the sealed length) as AAD.
pub struct FrameSeal {
    key: [u8; 32],
    n: u64,
}

impl FrameSeal {
    pub fn new(key: [u8; 32]) -> FrameSeal {
        FrameSeal { key, n: 0 }
    }

    /// The header and the sealed access unit, ready to write.
    pub fn frame(&mut self, idr: bool, time: u64, plain: &[u8]) -> Vec<u8> {
        let h = frame_header(plain.len() + 16, idr, time);
        let sealed = hap::seal(&self.key, self.n.to_le_bytes(), &h, plain);
        self.n += 1;
        let mut out = Vec::with_capacity(HEADER + sealed.len());
        out.extend_from_slice(&h);
        out.extend_from_slice(&sealed);
        out
    }
}

/// The NAL units of an Annex-B access unit, without their start codes.
pub fn nal_units(b: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(b.len(), |n| n - 3);
        // A four-byte start code leaves a zero at the end of the unit before it; trailing zeros are no data either.
        while e > s && b[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.push(&b[s..e]);
        }
    }
    out
}

/// The `AVCDecoderConfigurationRecord` of one SPS and one PPS, 4-byte lengths, with the 4-byte trailer Apple's
/// senders add (tvpipe §6.2).
pub fn avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut b = vec![1, sps[1], sps[2], sps[3], 0xff, 0xe1];
    b.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    b.extend_from_slice(sps);
    b.push(1);
    b.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    b.extend_from_slice(pps);
    b.extend_from_slice(&[2, 0, 0, 0]);
    b
}

/// A NAL unit's payload without its emulation-prevention bytes (00 00 03).
fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &x in nal {
        if zeros >= 2 && x == 3 {
            zeros = 0;
            continue;
        }
        zeros = if x == 0 { zeros + 1 } else { 0 };
        out.push(x);
    }
    out
}

/// The `HEVCDecoderConfigurationRecord` (ISO/IEC 14496-15, 8.3.3) of one VPS, SPS and PPS: the profile, tier and
/// level from the SPS, 4:2:0, 4-byte lengths.
pub fn hvcc(vps: &[u8], sps: &[u8], pps: &[u8]) -> Result<Vec<u8>, String> {
    let r = rbsp(sps);
    // Two bytes of NAL header, one of ids and sub-layers, then general_profile_tier_level: 12 bytes.
    if r.len() < 15 {
        return Err("an HEVC SPS too short".into());
    }
    let sub_layers = (r[2] >> 1 & 7) + 1;
    let nesting = r[2] & 1;
    let profile_idc = r[3] & 0x1f;
    let mut b = vec![1];
    b.extend_from_slice(&r[3..15]);
    b.extend_from_slice(&[0xf0, 0x00, 0xfc, 0xfd]);
    // Main10 is 10 bits; Main and Main Still Picture 8.
    let depth = if profile_idc == 2 { 2 } else { 0 };
    b.extend_from_slice(&[0xf8 | depth, 0xf8 | depth, 0, 0]);
    b.push(sub_layers << 3 | nesting << 2 | 3);
    b.push(3);
    for (ty, nal) in [(32u8, vps), (33, sps), (34, pps)] {
        b.push(0x80 | ty);
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&(nal.len() as u16).to_be_bytes());
        b.extend_from_slice(nal);
    }
    Ok(b)
}

/// HEVC's codec packet: an `hvc1` visual sample entry (ISO/IEC 14496-12) whose only child is the `hvcC` box.
pub fn hvc1(record: &[u8], (w, h): (u32, u32)) -> Vec<u8> {
    let mut e = Vec::new();
    e.extend_from_slice(&[0; 6]);
    e.extend_from_slice(&1u16.to_be_bytes());
    e.extend_from_slice(&[0; 16]);
    e.extend_from_slice(&(w as u16).to_be_bytes());
    e.extend_from_slice(&(h as u16).to_be_bytes());
    e.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    e.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    e.extend_from_slice(&[0; 4]);
    e.extend_from_slice(&1u16.to_be_bytes());
    e.extend_from_slice(&[0; 32]);
    e.extend_from_slice(&0x0018u16.to_be_bytes());
    e.extend_from_slice(&0xffffu16.to_be_bytes());
    e.extend_from_slice(&((record.len() + 8) as u32).to_be_bytes());
    e.extend_from_slice(b"hvcC");
    e.extend_from_slice(record);
    let mut b = ((e.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend_from_slice(b"hvc1");
    b.extend_from_slice(&e);
    b
}

/// An encoded picture as the device takes it: a codec packet's payload when its parameter sets are new, then the
/// access unit with 4-byte lengths and without parameter sets or delimiters.
pub struct Packed {
    pub config: Option<Vec<u8>>,
    pub unit: Vec<u8>,
    pub idr: bool,
}

/// Turns the encoder's Annex-B access units into what the device takes, remembering the parameter sets sent.
pub struct Packer {
    codec: Codec,
    size: (u32, u32),
    sent: Option<Vec<u8>>,
}

impl Packer {
    pub fn new(codec: Codec, size: (u32, u32)) -> Packer {
        Packer {
            codec,
            size,
            sent: None,
        }
    }

    /// None while no codec packet could be made yet (the encoder's first frames came without parameter sets).
    pub fn pack(&mut self, annexb: &[u8]) -> Option<Packed> {
        let (mut vps, mut sps, mut pps) = (None, None, None);
        let mut unit = Vec::with_capacity(annexb.len());
        let mut idr = false;
        for n in nal_units(annexb) {
            let keep = match self.codec {
                Codec::H264 => match n[0] & 0x1f {
                    7 => {
                        sps = Some(n);
                        false
                    }
                    8 => {
                        pps = Some(n);
                        false
                    }
                    // Access unit delimiters, and SEI: XGIMI's receiver takes a picture as a key frame only when
                    // its first unit is the IDR's.
                    9 | 6 => false,
                    t => {
                        idr |= t == 5;
                        true
                    }
                },
                Codec::Hevc => match n[0] >> 1 & 0x3f {
                    32 => {
                        vps = Some(n);
                        false
                    }
                    33 => {
                        sps = Some(n);
                        false
                    }
                    34 => {
                        pps = Some(n);
                        false
                    }
                    35 => false,
                    t => {
                        idr |= (16..=21).contains(&t);
                        true
                    }
                },
            };
            if keep {
                unit.extend_from_slice(&(n.len() as u32).to_be_bytes());
                unit.extend_from_slice(n);
            }
        }
        let config = match (self.codec, vps, sps, pps) {
            (Codec::H264, _, Some(s), Some(p)) if s.len() >= 4 => Some(avcc(s, p)),
            (Codec::Hevc, Some(v), Some(s), Some(p)) => {
                hvcc(v, s, p).ok().map(|r| hvc1(&r, self.size))
            }
            _ => None,
        };
        let config = config.filter(|c| self.sent.as_ref() != Some(c));
        if let Some(c) = &config {
            self.sent = Some(c.clone());
        }
        if self.sent.is_none() || unit.is_empty() {
            return None;
        }
        Some(Packed { config, unit, idr })
    }
}

// ---------- the sound's packets ----------

/// One ALAC frame of 352 stereo samples stored as they are ("verbatim", tvpipe §8.7): what every AirPlay device
/// decodes without an encoder here. `pcm` is 16-bit big-endian stereo.
pub fn alac_verbatim(pcm: &[u8]) -> Vec<u8> {
    struct Bits {
        out: Vec<u8>,
        acc: u64,
        n: u32,
    }
    impl Bits {
        fn put(&mut self, v: u64, bits: u32) {
            self.acc = self.acc << bits | (v & ((1 << bits) - 1));
            self.n += bits;
            while self.n >= 8 {
                self.n -= 8;
                self.out.push((self.acc >> self.n) as u8);
            }
        }
    }
    let frames = pcm.len() / 4;
    let mut b = Bits {
        out: Vec::with_capacity(pcm.len() + 12),
        acc: 0,
        n: 0,
    };
    // A channel pair, instance 0, 12 unused bits, the sample count follows, no shift, not compressed.
    b.put(1, 3);
    b.put(0, 4);
    b.put(0, 12);
    b.put(1, 1);
    b.put(0, 2);
    b.put(1, 1);
    b.put(frames as u64, 32);
    for s in pcm.as_chunks::<2>().0 {
        b.put(u16::from_be_bytes(*s) as u64, 16);
    }
    b.put(7, 3);
    if b.n > 0 {
        let pad = 8 - b.n;
        b.put(0, pad);
    }
    b.out
}

/// A sound packet of a mirroring session: payload type 96, no marker, SSRC 0, the payload sealed with the stream's
/// key and the counter `n` as nonce (appended), the time and SSRC as AAD (tvpipe §8.2, §8.3).
pub fn audio_packet(seq: u16, rtptime: u32, payload: &[u8], key: &[u8; 32], n: u64) -> Vec<u8> {
    let mut p = vec![0x80, 0x60];
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&rtptime.to_be_bytes());
    p.extend_from_slice(&[0; 4]);
    let sealed = hap::seal(key, n.to_le_bytes(), &p[4..12], payload);
    p.extend_from_slice(&sealed);
    p.extend_from_slice(&n.to_le_bytes());
    p
}

/// A sound packet of the old way: the same header, the payload's whole 16-byte blocks under AES-128-CBC from `iv`
/// (afresh for each packet), the rest as it is.
pub fn legacy_audio_packet(
    seq: u16,
    rtptime: u32,
    payload: &[u8],
    key: &[u8; 16],
    iv: &[u8; 16],
) -> Vec<u8> {
    let mut p = vec![0x80, 0x60];
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(&rtptime.to_be_bytes());
    p.extend_from_slice(&[0; 4]);
    let at = p.len();
    p.extend_from_slice(payload);
    fairplay::cbc_encrypt(key, iv, &mut p[at..]);
    p
}

/// The NTP sync of a mirroring session (tvpipe §8.5): sample `rtp_play` (= `rtp_now` less the lead) is heard at `ntp`.
pub fn sync(first: bool, rtp_play: u32, ntp: u64, rtp_now: u32) -> [u8; 20] {
    let mut p = [0u8; 20];
    p[0] = if first { 0x90 } else { 0x80 };
    p[1] = 0xd4;
    p[2..4].copy_from_slice(&4u16.to_be_bytes());
    p[4..8].copy_from_slice(&rtp_play.to_be_bytes());
    p[8..16].copy_from_slice(&ntp.to_be_bytes());
    p[16..20].copy_from_slice(&rtp_now.to_be_bytes());
    p
}

/// The answers to a resend request (`0x80 0xd5 id first count`, tvpipe §8.6): each kept packet behind
/// `0x80 0xd6 id`, and at the first one gone the 8-byte "expired" answer, which ends it.
pub fn resend_answers(req: &[u8], kept: impl Fn(u16) -> Option<Vec<u8>>) -> Vec<Vec<u8>> {
    if req.len() != 8 || req[0] != 0x80 || req[1] != 0xd5 {
        return Vec::new();
    }
    let id = [req[2], req[3]];
    let first = u16::from_be_bytes([req[4], req[5]]);
    let count = u16::from_be_bytes([req[6], req[7]]).min(513);
    let mut out = Vec::new();
    for seq in (0..count).map(|i| first.wrapping_add(i)) {
        let mut a = vec![0x80, 0xd6, id[0], id[1]];
        match kept(seq) {
            Some(p) => {
                a.extend_from_slice(&p);
                out.push(a);
            }
            None => {
                a.extend_from_slice(&seq.to_be_bytes());
                a.extend_from_slice(&[0, 0]);
                out.push(a);
                break;
            }
        }
    }
    out
}

/// The sound formats of `/info` `supportedFormats.screenStream` (else feature bits 18-21).
const FMT_PCM: u64 = 0x800;
const FMT_ALAC: u64 = 0x40000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sound {
    /// Verbatim ALAC, `ct` 2.
    Alac,
    /// 16-bit big-endian PCM, `ct` 1 (a device without ALAC).
    Pcm,
}

impl Sound {
    /// What the device takes; None when only AAC (AirServer-like receivers): the picture goes without sound then.
    pub fn of(info: &Plist, features: u64) -> Option<Sound> {
        let mask = info
            .get("supportedFormats")
            .and_then(|f| f.get("screenStream"))
            .and_then(Plist::as_bits)
            .unwrap_or_else(|| {
                [
                    (18, FMT_PCM),
                    (19, FMT_ALAC),
                    (20, 0x400000),
                    (21, 0x1000000),
                ]
                .iter()
                .filter(|(b, _)| super::has(features, *b))
                .fold(0, |m, (_, f)| m | f)
            });
        match mask {
            0 => Some(Sound::Alac),
            m if m & FMT_ALAC != 0 => Some(Sound::Alac),
            m if m & FMT_PCM != 0 => Some(Sound::Pcm),
            _ => None,
        }
    }

    fn ct(self) -> u64 {
        match self {
            Sound::Alac => 2,
            Sound::Pcm => 1,
        }
    }

    fn format(self) -> u64 {
        match self {
            Sound::Alac => FMT_ALAC,
            Sound::Pcm => FMT_PCM,
        }
    }

    fn payload(self, pcm: &[u8]) -> Vec<u8> {
        match self {
            Sound::Alac => alac_verbatim(pcm),
            Sound::Pcm => pcm.to_vec(),
        }
    }
}

// ---------- the volume at the start ----------

/// The volume to set at the start, in AirPlay's dB, if any (tvpipe §8.9, the reference sender's policy): a device
/// that does not say its own gets -20 dB; a TV of another maker that says it keeps it; one that is not Apple's at all
/// and says full or nothing is turned down to -20, one at the bottom up to -27.
pub fn start_volume(
    model: &str,
    manufacturer: &str,
    features: u64,
    initial: Option<f64>,
) -> Option<f64> {
    let m = model.to_ascii_lowercase();
    let apple = manufacturer.to_ascii_lowercase().starts_with("apple");
    let (quiet, loud, resend) = if m.starts_with("audioaccessory") {
        (false, false, false)
    } else if m.starts_with("appletv") || m.starts_with("airport") {
        (true, false, false)
    } else if apple || (super::third_party(features) && super::has(features, 49)) {
        (false, false, false)
    } else {
        (true, true, true)
    };
    match initial.filter(|v| v.is_finite()) {
        None => Some(-20.0),
        Some(v) if v.trunc() >= 0.0 && loud => Some(-20.0),
        Some(v) if v.trunc() <= -30.0 && quiet => Some(-27.0),
        Some(v) if resend || v == -144.0 => Some(v),
        Some(_) => None,
    }
}

// ---------- the session ----------

/// An encoded picture to show: one Annex-B access unit and when it was captured here.
pub struct Frame {
    pub data: Vec<u8>,
    pub at: Instant,
}

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// The latency profile asked for (`Latency::pick`): "" for the automatic one.
    pub latency: String,
    /// HEVC when the device takes it (feature 42) and this computer encodes it.
    pub hevc: bool,
    /// A size asked for, else the device's screen.
    pub size: Option<(u32, u32)>,
    /// With this computer's sound.
    pub audio: bool,
}

/// How the sound's packets are keyed.
enum AudioKey {
    /// Ours, in `shk` (ChaCha20-Poly1305).
    Pairing([u8; 32]),
    /// The old way: FairPlay's key and `eiv` (AES-128-CBC).
    FairPlay([u8; 16], [u8; 16]),
}

/// The sound's side of a session: its sockets and key.
struct Audio {
    data: UdpSocket,
    control: UdpSocket,
    their_control: SocketAddr,
    key: AudioKey,
    sound: Sound,
}

/// A mirroring session set up and ready for pictures.
pub struct Screen {
    rtsp: rtsp::Client,
    name: String,
    audio_uri: String,
    events: Option<Events>,
    data: Option<TcpStream>,
    audio: Option<Audio>,
    timing: Arc<UdpSocket>,
    clock: rtp::Clock,
    /// The picture's sealing, taken by `run`.
    sealer: Option<Sealer>,
    pub canvas: Canvas,
    pub size: (u32, u32),
    pub codec: Codec,
    pub latency: Latency,
    pub how: &'static str,
    level: f64,
    muted: bool,
}

fn other(e: impl std::fmt::Display) -> Fail {
    Fail::Other(e.to_string())
}

/// A status code as what it means for a mirroring session.
fn refused(code: u16, what: &str, t: &Target) -> Fail {
    match code {
        403 if t.home_only => Fail::Refused(session::HOME_ONLY_WORDS.into()),
        403 => Fail::Refused(session::REFUSED_WORDS.into()),
        453 => Fail::Busy(None),
        401 => Fail::Refused(
            "it asks for its AirPlay password once more for the session (HTTP digest), which Luch does not send yet: \
             turn the password off for this computer"
                .into(),
        ),
        c => Fail::Other(format!("it answered {what} with {c}")),
    }
}

/// Codes that mean "the other order of SETUPs" (tvpipe §4.1, §4.6).
fn wants_other_order(code: u16) -> bool {
    matches!(code, 400 | 405 | 406 | 415 | 455 | 501)
}

fn random_id() -> u64 {
    u64::from_be_bytes(hap::random::<8>()) >> 1
}

/// How long one packet of the picture may wait for the device to take it before it counts as stalled. (In tests a
/// minute: the fake device on a busy machine is slow, not stalled.)
const WRITE_STALL: Duration = if cfg!(test) {
    Duration::from_secs(60)
} else {
    Duration::from_secs(2)
};

impl Screen {
    /// Sets the session up on a paired `link`: everything up to the picture's TCP connection.
    pub async fn start(t: &Target, link: Link, o: &Options) -> Result<Screen, Fail> {
        let Link {
            rtsp: mut c,
            secret,
            info,
            how,
            fair,
        } = link;
        // The events come sealed with the pairing's secret, the old way plain.
        let ev_secret = fair.is_none().then_some(&secret[..]);
        let features = info
            .get("features")
            .and_then(Plist::as_bits)
            .unwrap_or(t.features);
        if !super::has(features, super::F_SCREEN) {
            return Err(Fail::Other(
                "it takes no screen mirroring, only sound".into(),
            ));
        }
        let model = info
            .get("model")
            .and_then(Plist::as_str)
            .unwrap_or("")
            .to_string();
        let maker = info
            .get("manufacturer")
            .and_then(Plist::as_str)
            .unwrap_or("")
            .to_string();
        let lg = maker.eq_ignore_ascii_case("lg") || maker.to_ascii_lowercase().starts_with("lg ");
        let local = c.local.ip();
        let peer = c.peer;
        let udp = || udp_near(local).map_err(other);
        let timing = Arc::new(udp()?);
        let timing_port = timing.local_addr().map_err(other)?.port();
        let clock = rtp::Clock::new();
        // An LG TV asks our time during the setup and answers no SETUP until it has it.
        let _answering = session::AnswerTiming::start(timing.clone(), clock);
        let (audio_id, video_id) = (random_id(), random_id());
        let host = match peer.ip() {
            IpAddr::V6(a) => format!("[{a}]"),
            a => a.to_string(),
        };
        let audio_uri = format!("rtsp://{host}:{}/{audio_id}", peer.port());
        let video_uri = format!("rtsp://{host}:{}/{video_id}", peer.port());
        let session_uuid = uuid_lower();
        let bplist = Some("application/x-apple-binary-plist");
        let session_keys = |media_first: bool| {
            let mut d = vec![
                ("deviceID".to_string(), Plist::from(t.our_id.as_str())),
                ("macAddress".into(), t.our_id.as_str().into()),
                ("sessionUUID".into(), session_uuid.as_str().into()),
                ("sourceVersion".into(), "980.71.1".into()),
                ("isScreenMirroringSession".into(), true.into()),
                ("timingProtocol".into(), "NTP".into()),
                ("timingPort".into(), (timing_port as u64).into()),
                ("osBuildVersion".into(), "13F69".into()),
                ("model".into(), "Linux".into()),
                ("name".into(), t.our_name.as_str().into()),
            ];
            if !media_first {
                d.push(("updateSessionRequest".into(), false.into()));
                d.push(("combinedGetInfoWithControlSetup".into(), true.into()));
            }
            // The old way: our key, wrapped by FairPlay, at the root of the SETUP that makes the session.
            if let Some(f) = &fair {
                d.extend(f.root());
            }
            d
        };
        // 1. The session (control first; a device that refuses it wants it with the sound's SETUP).
        let r = c
            .request(
                "SETUP",
                Some(&audio_uri),
                &[],
                bplist,
                &plist::encode(&Plist::Dict(session_keys(false))),
            )
            .await?;
        let (media_first, mut first) = match r.code() {
            200 => (
                false,
                Some(super::session::session_answer(&r.body, "SETUP")),
            ),
            code if wants_other_order(code) => (true, None),
            code => return Err(refused(code, "the mirroring SETUP", t)),
        };
        let mut events = None;
        let mut said = SessionAnswer::default();
        if let Some(p) = &first {
            said = SessionAnswer::of(p);
        }
        if let Some(port) = said.events {
            events = Events::connect(&c, port, ev_secret, t).await;
        }
        // 2. The screen: in the SETUP's answer, else from /info now that a session exists.
        let mut screen_info = first
            .as_mut()
            .and_then(|p| p.get("info").cloned())
            .filter(Canvas::known);
        if screen_info.is_none() && !media_first {
            screen_info = refresh_info(&mut c, t).await?;
        }
        // 3. RECORD early, unless the device wants it after the streams (455).
        let mut record_pending = !said.skip_record && media_first;
        if !said.skip_record && !media_first {
            let r = record(&mut c, &audio_uri, &session_uuid).await?;
            match r {
                200 => {}
                455 => record_pending = true,
                code => return Err(refused(code, "RECORD", t)),
            }
        }
        let canvas = Canvas::of(screen_info.as_ref().unwrap_or(&info), features);
        let codec = if o.hevc && super::has(features, 42) {
            Codec::Hevc
        } else {
            Codec::H264
        };
        let latency = Latency::pick(&o.latency, crate::tvs::wireless(t.local), lg, o.audio);
        // 4. The sound, set up even without sound (the picture's session wants it), in the layout the device has.
        let sound = Sound::of(screen_info.as_ref().unwrap_or(&info), features);
        let control = udp()?;
        let control_port = control.local_addr().map_err(other)?.port();
        let akey = hap::random::<32>();
        let lead = latency.audio_samples() as u64;
        let descriptor = |layout_s: bool| {
            let s = sound.unwrap_or(Sound::Alac);
            let mut d = vec![
                ("type".to_string(), Plist::from(96u64)),
                ("streamConnectionID".into(), audio_id.into()),
                ("ct".into(), s.ct().into()),
                ("spf".into(), (rtp::FRAMES as u64).into()),
                ("sr".into(), (rtp::RATE as u64).into()),
                ("audioFormat".into(), s.format().into()),
                ("audioMode".into(), "default".into()),
                ("usingScreen".into(), true.into()),
                (
                    "latencyMin".into(),
                    (if latency.fixed_audio { lead } else { 0 }).into(),
                ),
                ("latencyMax".into(), lead.into()),
                ("redundantAudio".into(), 2u64.into()),
            ];
            // The old way keys the sound with the session's key (`ekey`): no key of its own.
            if fair.is_none() {
                d.push(("shk".into(), Plist::Data(akey.to_vec())));
            }
            if layout_s {
                d.push(("isMedia".into(), false.into()));
                d.push(("supportsDynamicStreamID".into(), true.into()));
                d.push((
                    "streamConnections".into(),
                    Plist::dict([
                        (
                            "streamConnectionTypeRTP",
                            Plist::dict([(
                                "streamConnectionKeyUseStreamEncryptionKey",
                                true.into(),
                            )]),
                        ),
                        (
                            "streamConnectionTypeRTCP",
                            Plist::dict([(
                                "streamConnectionKeyPort",
                                (control_port as u64).into(),
                            )]),
                        ),
                    ]),
                ));
            } else {
                d.push(("controlPort".into(), (control_port as u64).into()));
            }
            Plist::Dict(d)
        };
        let audio_setup = |layout_s: bool| {
            let mut body = if media_first {
                session_keys(true)
            } else {
                Vec::new()
            };
            body.push(("streams".into(), Plist::Array(vec![descriptor(layout_s)])));
            plist::encode(&Plist::Dict(body))
        };
        let mut layout_s = super::has(features, 59);
        let mut r = c
            .request(
                "SETUP",
                Some(&audio_uri),
                &[],
                bplist,
                &audio_setup(layout_s),
            )
            .await?;
        if wants_other_order(r.code()) {
            layout_s = !layout_s;
            r = c
                .request(
                    "SETUP",
                    Some(&audio_uri),
                    &[],
                    bplist,
                    &audio_setup(layout_s),
                )
                .await?;
        }
        if r.code() != 200 {
            return Err(refused(r.code(), "the sound's SETUP", t));
        }
        // A 200 with no property list (LUCH-72) is taken as the session's SETUP is (LUCH-48): it says nothing, and
        // without a port for the sound the picture goes without it.
        let answer = super::session::session_answer(&r.body, "the sound's SETUP");
        if media_first {
            said = SessionAnswer::of(&answer);
            record_pending = !said.skip_record;
            if let Some(port) = said.events {
                events = Events::connect(&c, port, ev_secret, t).await;
            }
            screen_info = refresh_info(&mut c, t).await?;
        }
        let st = answer
            .get("streams")
            .and_then(Plist::as_array)
            .and_then(|a| a.first());
        let port_of = |kind: &str, flat: &str| {
            st.and_then(|s| s.get("streamConnections"))
                .and_then(|s| s.get(kind))
                .and_then(|s| s.get("streamConnectionKeyPort"))
                .or_else(|| st.and_then(|s| s.get(flat)))
                .and_then(Plist::as_u64)
                .map(|p| p as u16)
                .filter(|p| *p > 0)
        };
        let audio = match (
            sound,
            port_of("streamConnectionTypeRTP", "dataPort"),
            o.audio,
        ) {
            (Some(sound), Some(dp), true) => {
                let data = udp()?;
                data.connect(SocketAddr::new(peer.ip(), dp))
                    .await
                    .map_err(other)?;
                let cp = port_of("streamConnectionTypeRTCP", "controlPort").unwrap_or(dp + 1);
                Some(Audio {
                    data,
                    control,
                    their_control: SocketAddr::new(peer.ip(), cp),
                    key: match &fair {
                        Some(f) => AudioKey::FairPlay(f.key, f.eiv),
                        None => AudioKey::Pairing(akey),
                    },
                    sound,
                })
            }
            (Some(_), None, true) => {
                eprintln!(
                    "[luch-win] {}: the sound's SETUP gave no port: the picture goes without sound",
                    t.name
                );
                None
            }
            (None, _, true) => {
                eprintln!(
                    "[luch-win] {}: it takes AAC sound only: the picture goes without sound",
                    t.name
                );
                None
            }
            _ => None,
        };
        // 5. The picture: its placeholders `shk` and `shiv` are the control keys' first bytes (nothing is keyed by
        // them without FairPlay); its key comes from the pairing. The old way: `eiv` as `shiv`, no `shk` (it would
        // show the key on the plain connection); the key comes from the session's.
        let ck = |info: &str| hap::derive("Control-Salt", info, &secret)[..16].to_vec();
        let mut vd = vec![
            ("type".to_string(), Plist::from(110u64)),
            ("streamConnectionID".into(), video_id.into()),
            ("latencyMs".into(), (latency.video_ms as u64).into()),
            (
                "timestampInfo".into(),
                Plist::Array(
                    ["SubSu", "BePxT", "AfPxT", "BefEn", "EmEnc"]
                        .iter()
                        .map(|n| Plist::dict([("name", (*n).into())]))
                        .collect(),
                ),
            ),
        ];
        match &fair {
            Some(f) => vd.push(("shiv".into(), Plist::Data(f.eiv.to_vec()))),
            None => {
                vd.push((
                    "shk".into(),
                    Plist::Data(ck("Control-Write-Encryption-Key")),
                ));
                vd.push((
                    "shiv".into(),
                    Plist::Data(ck("Control-Read-Encryption-Key")),
                ));
            }
        }
        let video = Plist::dict([("streams", Plist::Array(vec![Plist::Dict(vd)]))]);
        let r = c
            .request(
                "SETUP",
                Some(&video_uri),
                &[],
                bplist,
                &plist::encode(&video),
            )
            .await?;
        if r.code() != 200 {
            return Err(refused(r.code(), "the picture's SETUP", t));
        }
        let answer =
            plist::decode(&r.body).map_err(|e| Fail::Other(format!("the picture's SETUP: {e}")))?;
        let data_port = answer
            .get("streams")
            .and_then(Plist::as_array)
            .and_then(|a| a.first())
            .and_then(|s| s.get("dataPort"))
            .and_then(Plist::as_u64)
            .filter(|p| *p > 0)
            .ok_or_else(|| Fail::Other("the picture's SETUP: no data port".into()))?;
        if events.is_none() {
            if let Some(port) = answer
                .get("eventPort")
                .and_then(Plist::as_u64)
                .filter(|p| *p > 0)
            {
                events = Events::connect(&c, port as u16, ev_secret, t).await;
            }
        }
        let data = data_connection(SocketAddr::new(peer.ip(), data_port as u16), t).await?;
        if record_pending {
            let code = record(&mut c, &audio_uri, &session_uuid).await?;
            if code != 200 {
                return Err(refused(code, "RECORD", t));
            }
        }
        // The canvas may have come late (media first): the size follows it.
        let canvas = match &screen_info {
            Some(i) if Canvas::known(i) => Canvas::of(i, features),
            _ => canvas,
        };
        let size = canvas.size(o.size);
        let mut s = Screen {
            rtsp: c,
            name: t.name.clone(),
            audio_uri,
            events,
            data: Some(data),
            audio,
            timing,
            clock,
            sealer: Some(match &fair {
                Some(f) => {
                    let (key, iv) = fairplay::video_keys(&f.key, video_id);
                    Sealer::FairPlay(Box::new(fairplay::Ctr::new(&key, &iv)))
                }
                None => Sealer::Pairing(FrameSeal::new(picture_key(&secret, video_id))),
            }),
            canvas,
            size,
            codec,
            latency,
            how,
            level: 50.0,
            muted: false,
        };
        if let Some(port) = said.timing {
            s.ask_their_clock(port).await;
        }
        let initial = info.get("initialVolume").and_then(Plist::as_f64);
        if s.audio.is_some() {
            if let Some(db) = start_volume(&model, &maker, features, initial) {
                s.level = if db <= -144.0 {
                    0.0
                } else {
                    ((db + 30.0) / 30.0 * 100.0).clamp(0.0, 100.0)
                };
                s.muted = db <= -144.0;
                let _ = s.set_volume(db).await;
            }
        }
        Ok(s)
    }

    /// Receivers of the AirServer kind want the sender to start the clock exchange: three requests to their port.
    async fn ask_their_clock(&self, port: u16) {
        let to = SocketAddr::new(self.rtsp.peer.ip(), port);
        session::ask_clock(&self.timing, to, &self.clock).await;
    }

    async fn set_volume(&mut self, db: f64) -> Result<(), Fail> {
        let body = format!("volume: {db:.6}\r\n");
        let r = self
            .rtsp
            .request(
                "SET_PARAMETER",
                Some(&self.audio_uri.clone()),
                &[],
                Some("text/parameters"),
                body.as_bytes(),
            )
            .await?;
        if r.code() != 200 {
            return Err(Fail::Other(format!(
                "it answered the volume with {}",
                r.code()
            )));
        }
        Ok(())
    }

    fn db(&self) -> f64 {
        if self.muted || self.level <= 0.0 {
            -144.0
        } else {
            -30.0 + 30.0 * self.level / 100.0
        }
    }

    fn volume_json(&self) -> Value {
        json!({"level": self.level.round() as u64, "muted": self.muted})
    }

    /// Ends the session: one TEARDOWN with an empty dictionary (an LG restarts its AirPlay service on one without a
    /// body); an Apple TV may close the connection instead of answering, which ends it as well.
    async fn teardown(&mut self) {
        let body = plist::encode(&Plist::Dict(Vec::new()));
        let uri = self.audio_uri.clone();
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            self.rtsp.request(
                "TEARDOWN",
                Some(&uri),
                &[],
                Some("application/x-apple-binary-plist"),
                &body,
            ),
        )
        .await;
    }

    /// `run_on` with channels of its own (the tests; luchd runs a session through `run_waking`).
    #[cfg(test)]
    pub async fn run(
        self,
        mut frames: mpsc::Receiver<Frame>,
        mut pcm: Option<mpsc::Receiver<Chunk>>,
        mut asks: Asks,
        keyframe: impl Fn(),
        stats: Stats,
    ) -> End {
        self.run_on(&mut frames, &mut pcm, &mut asks, &keyframe, &stats)
            .await
    }

    /// Shows `frames` (and plays `pcm`) until stopped, the pictures end, or the device ends it; returns why.
    /// `keyframe` is called when the device asks for an IDR (or one was dropped on a slow network). The channels are
    /// borrowed: what is left of them goes on to another session (`run_waking`).
    async fn run_on(
        mut self,
        frames: &mut mpsc::Receiver<Frame>,
        pcm: &mut Option<mpsc::Receiver<Chunk>>,
        asks: &mut Asks,
        keyframe: &impl Fn(),
        stats: &Stats,
    ) -> End {
        let Some(data) = self.data.take() else {
            return End::new("error", "the session ran already");
        };
        let (rd, mut wr) = data.into_split();
        // One writer for the picture's connection, whole packets in order; the loop never waits on the network.
        let (wtx, mut wrx) = mpsc::channel::<Vec<u8>>(6);
        let gone = Arc::new(AtomicBool::new(false));
        let writer = {
            let gone = gone.clone();
            tokio::spawn(async move {
                while let Some(p) = wrx.recv().await {
                    // 2 s, and a second a megabyte more for a large picture (a still's I_PCM IDR).
                    let wait = WRITE_STALL + Duration::from_millis(p.len() as u64 / 1000);
                    let ok = tokio::time::timeout(wait, wr.write_all(&p)).await;
                    if !matches!(ok, Ok(Ok(()))) {
                        gone.store(true, Ordering::Relaxed);
                        break;
                    }
                }
                let _ = wr.shutdown().await;
            })
        };
        // The device sends nothing on it; its end is the session's end.
        let mut closed = {
            let mut rd = rd;
            tokio::spawn(async move {
                let mut b = [0u8; 256];
                while matches!(rd.read(&mut b).await, Ok(n) if n > 0) {}
            })
        };
        let mut packer = Packer::new(self.codec, self.size);
        let Some(mut seal) = self.sealer.take() else {
            return End::new("error", "the session ran already");
        };
        let lead = Duration::from_millis(self.latency.video_ms as u64);
        let mut last_time = 0u64;
        let mut started: Option<Instant> = None;
        let mut beat = tokio::time::interval(Duration::from_secs(1));
        let mut feedback = tokio::time::interval(Duration::from_secs(2));
        let mut second = tokio::time::interval(Duration::from_secs(1));
        let mut sound = SoundOut::default();
        let mut tbuf = [0u8; 128];
        let mut cbuf = [0u8; 128];
        let mut n = Numbers::new();
        let mut events = self.events.take();
        // The device's last event other than a keyframe request: what it said before it ended.
        let mut last_event: Option<String> = None;
        let why = loop {
            tokio::select! {
                f = frames.recv() => {
                    let Some(f) = f else {
                        self.teardown().await;
                        break End::new("sender", "the picture ended");
                    };
                    let Some(p) = packer.pack(&f.data) else { continue };
                    let mut time = picture_time(&self.clock, f.at, lead);
                    if time <= last_time {
                        time = last_time + 1;
                    }
                    last_time = time;
                    if let Some(cfg) = &p.config {
                        let mut pkt = codec_header(cfg.len(), time, self.size, self.codec).to_vec();
                        pkt.extend_from_slice(cfg);
                        if wtx.try_send(pkt).is_err() {
                            n.dropped += 1;
                            keyframe();
                            continue;
                        }
                    }
                    // A full queue: the network is slower than the picture; this frame goes, and an IDR repairs it.
                    if wtx.capacity() == 0 {
                        n.dropped += 1;
                        keyframe();
                        continue;
                    }
                    let pkt = seal.frame(p.idr, time, &p.unit);
                    n.bytes += pkt.len() as u64;
                    n.frames += 1;
                    n.idrs += p.idr as u64;
                    let _ = wtx.try_send(pkt);
                    if started.is_none() {
                        started = Some(Instant::now());
                        beat.reset();
                    }
                }
                _ = beat.tick(), if started.is_some() => {
                    let _ = wtx.try_send(heartbeat().to_vec());
                    if gone.load(Ordering::Relaxed) {
                        break End::new("error", "the device stopped taking the picture (the network or the device stalled)");
                    }
                }
                _ = feedback.tick() => {
                    match self.rtsp.request("POST", Some("/feedback"), &[], None, &[]).await {
                        Ok(r) if r.code() == 200 => n.feedback += 1,
                        Ok(r) => {
                            n.feedback_failed += 1;
                            eprintln!("[luch-win] {}: /feedback answered {}", self.name, r.code());
                        }
                        Err(e) => break End::new("gone", &format!("the device went away: {e}")),
                    }
                }
                c = recv_pcm(pcm) => match c {
                    Some(c) if started.is_some() => {
                        if let Some(a) = &self.audio {
                            sound.take(c, a, &self.clock, &self.latency);
                        }
                    }
                    Some(_) => {}
                    None => *pcm = None,
                },
                _ = second.tick() => {
                    if let Some(a) = &self.audio {
                        sound.sync(a, &self.clock, &self.latency, false);
                    }
                    *stats.lock().unwrap() = n.json(&self, &sound);
                }
                r = self.timing.recv_from(&mut tbuf) => if let Ok((len, from)) = r {
                    let got = self.clock.now();
                    if let Some(reply) = rtp::timing_reply(&tbuf[..len], got, self.clock.now()) {
                        let _ = self.timing.send_to(&reply, from).await;
                        n.timing_asks += 1;
                    }
                },
                r = recv_control(&self.audio, &mut cbuf) => if let Some((len, from)) = r {
                    let a = self.audio.as_ref().unwrap();
                    if from.ip() == self.rtsp.peer.ip() {
                        for p in resend_answers(&cbuf[..len], |seq| sound.kept(seq)) {
                            let _ = a.control.send_to(&p, from).await;
                            n.resent += 1;
                        }
                    }
                },
                Some(m) = session::next_event(&mut events) => {
                    let body = session::event_body(&m);
                    match body.as_ref().and_then(|b| b.get("type")).and_then(Plist::as_str) {
                        Some("forceKeyFrame") => {
                            n.asked_idr += 1;
                            keyframe();
                        }
                        Some(other) => {
                            eprintln!("[luch-win] {}: AirPlay event {other}", self.name);
                            last_event = Some(other.to_string());
                        }
                        None => {}
                    }
                }
                _ = &mut closed => {
                    // On the TV's remote, or another sender took it over.
                    let detail = match &last_event {
                        Some(e) => format!("the device ended the mirroring (it said {e})"),
                        None => "the device ended the mirroring (on its remote, or another device took it over)".into(),
                    };
                    break End::new("receiver", &detail);
                }
                a = asks.recv() => match a {
                    Some((Ask::Stop, reply)) => {
                        self.teardown().await;
                        let _ = reply.send(Ok(json!({})));
                        break End::new("sender", "stopped");
                    }
                    Some((Ask::Volume(v), reply)) => {
                        if let Some(l) = v["level"].as_f64() {
                            (self.level, self.muted) = (l.clamp(0.0, 100.0), false);
                        }
                        if let Some(s) = v["step"].as_f64() {
                            (self.level, self.muted) = ((self.level + 5.0 * s).clamp(0.0, 100.0), false);
                        }
                        if let Some(m) = v["muted"].as_bool() {
                            self.muted = m;
                        }
                        let db = self.db();
                        let r = self.set_volume(db).await.map(|_| self.volume_json()).map_err(|e| e.to_string());
                        let _ = reply.send(r);
                    }
                    None => {
                        self.teardown().await;
                        break End::new("sender", "stopped");
                    }
                },
            }
        };
        *stats.lock().unwrap() = n.json(&self, &sound);
        drop(wtx);
        closed.abort();
        let _ = tokio::time::timeout(Duration::from_secs(1), writer).await;
        why
    }
}

/// How long a link made before the first picture is used as it is; an older one is made again (a device may close an
/// idle connection while the person is still choosing a window in the portal's dialog).
const FRESH: Duration = Duration::from_secs(15);

/// A mirroring session that starts at the first picture: the screen-sharing dialog may take the person a while, and a
/// device shown nothing for long gives up. Until then a stop (and the end of the pictures) ends it without a session;
/// `link`, made when it was asked for (so a pairing to do is said at once), is used when still fresh, else `relink`
/// makes another. `o.size`, the size the encoder was set up for, is the size the device is told.
#[allow(clippy::too_many_arguments)]
pub async fn serve<L, F>(
    t: Target,
    mut link: Option<(Link, Instant)>,
    relink: L,
    o: Options,
    mut frames: mpsc::Receiver<Frame>,
    pcm: Option<mpsc::Receiver<Chunk>>,
    mut asks: Asks,
    keyframe: impl Fn(),
    stats: Stats,
    again: Option<Again>,
) -> End
where
    L: FnOnce() -> F,
    F: std::future::Future<Output = Result<Link, String>>,
{
    let first = loop {
        tokio::select! {
            f = frames.recv() => match f {
                Some(f) => break f,
                None => return End::new("sender", "the picture ended before it began"),
            },
            a = asks.recv() => match a {
                Some((Ask::Stop, reply)) => {
                    let _ = reply.send(Ok(json!({})));
                    return End::new("sender", "stopped");
                }
                Some((Ask::Volume(_), reply)) => {
                    let _ = reply.send(Err("the picture has not started yet".into()));
                }
                None => return End::new("sender", "stopped"),
            },
        }
    };
    let link = match link.take() {
        Some((l, at)) if at.elapsed() < FRESH => l,
        _ => match relink().await {
            Ok(l) => l,
            Err(e) => return End::new("error", &e),
        },
    };
    let mut s = match Screen::start(&t, link, &o).await {
        Ok(s) => s,
        Err(e) => return End::new("error", &e.to_string()),
    };
    if let Some(size) = o.size {
        s.size = size;
    }
    eprintln!(
        "[luch-win] {}: AirPlay mirroring ({}, {}x{} on a {}x{} screen, {}, {} ms ahead)",
        t.name,
        s.how,
        s.size.0,
        s.size.1,
        s.canvas.width,
        s.canvas.height,
        s.codec.mime(),
        s.latency.video_ms,
    );
    let (tx, rx) = mpsc::channel(4);
    let _ = tx.send(first).await;
    tokio::spawn(async move {
        while let Some(f) = frames.recv().await {
            if tx.send(f).await.is_err() {
                break;
            }
        }
    });
    run_waking(s, &t, &o, again, rx, pcm, asks, keyframe, stats).await
}

/// How soon after its start a session the device ends is ended "at once": an Android TV behind its screensaver
/// (XGIMI's, 2026-12-04) ends any AirPlay picture within a second or two, its sound alone not.
pub const AT_ONCE: Duration = Duration::from_secs(4);

/// Wakes the device another way and links to it again (main.rs: a Google Cast launch on the same TV).
pub type Again =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<Link, String>> + Send>> + Send + Sync>;

/// `Screen::run`; a session the device ends at once (`End::at_once`) is started again after `again` woke it, once.
/// Without `again`, or ended at once again, the end says the device may be asleep.
#[allow(clippy::too_many_arguments)]
pub async fn run_waking(
    s: Screen,
    t: &Target,
    o: &Options,
    again: Option<Again>,
    mut frames: mpsc::Receiver<Frame>,
    mut pcm: Option<mpsc::Receiver<Chunk>>,
    mut asks: Asks,
    keyframe: impl Fn(),
    stats: Stats,
) -> End {
    let size = s.size;
    let began = Instant::now();
    let end = s
        .run_on(&mut frames, &mut pcm, &mut asks, &keyframe, &stats)
        .await;
    if !end.at_once(began.elapsed()) {
        return end;
    }
    let Some(again) = again else {
        return end.asleep();
    };
    let link = match again().await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[luch-win] {}: could not wake it: {e}", t.name);
            return end.asleep();
        }
    };
    let mut s = match Screen::start(t, link, o).await {
        Ok(s) => s,
        Err(e) => return End::new("error", &e.to_string()).asleep(),
    };
    // The encoder's size, as the first session was told.
    s.size = size;
    keyframe();
    let began = Instant::now();
    let end = s
        .run_on(&mut frames, &mut pcm, &mut asks, &keyframe, &stats)
        .await;
    if end.at_once(began.elapsed()) {
        end.asleep()
    } else {
        end
    }
}

/// Why a session ended, as a receiver's `stop` says it: `reason` "sender" (we stopped it), "receiver" (the device or
/// the person at it ended it), "gone" (the device went away) or "error"; `detail` in words.
#[derive(Clone, Debug, PartialEq)]
pub struct End {
    pub reason: &'static str,
    pub detail: String,
}

impl End {
    pub fn new(reason: &'static str, detail: &str) -> End {
        End {
            reason,
            detail: detail.to_string(),
        }
    }

    /// A failure to tell (`MirrorFailed`), not an end someone chose.
    pub fn failed(&self) -> bool {
        matches!(self.reason, "gone" | "error")
    }

    /// Ended by the device `ran` after the session started, sooner than `AT_ONCE`: no person at it does that.
    pub fn at_once(&self, ran: Duration) -> bool {
        matches!(self.reason, "gone" | "receiver") && ran < AT_ONCE
    }

    /// The same end, with what it likely means.
    pub fn asleep(mut self) -> End {
        self.detail +=
            "; the TV may be asleep or showing a screensaver: wake it (its remote) and try again";
        self
    }
}

impl std::fmt::Display for End {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

async fn recv_pcm(pcm: &mut Option<mpsc::Receiver<Chunk>>) -> Option<Chunk> {
    match pcm.as_mut() {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

async fn recv_control(a: &Option<Audio>, buf: &mut [u8]) -> Option<(usize, SocketAddr)> {
    match a {
        Some(a) => a.control.recv_from(buf).await.ok(),
        None => std::future::pending().await,
    }
}

/// What the session's SETUP answered that matters here.
#[derive(Default)]
struct SessionAnswer {
    events: Option<u16>,
    /// The device's timing port: it wants the sender to start the clock exchange.
    timing: Option<u16>,
    skip_record: bool,
}

impl SessionAnswer {
    fn of(p: &Plist) -> SessionAnswer {
        let port = |k: &str| {
            p.get(k)
                .and_then(Plist::as_u64)
                .filter(|p| *p > 0)
                .map(|p| p as u16)
        };
        SessionAnswer {
            events: port("eventPort"),
            timing: port("timingPort"),
            skip_record: p
                .get("skipRecord")
                .and_then(Plist::as_bool)
                .unwrap_or(false),
        }
    }
}

async fn refresh_info(c: &mut rtsp::Client, t: &Target) -> Result<Option<Plist>, Fail> {
    let r = c.request("GET", Some("/info"), &[], None, &[]).await?;
    match r.code() {
        200 => Ok(plist::decode(&r.body).ok()),
        401 => Err(refused(401, "/info", t)),
        _ => Ok(None),
    }
}

async fn record(c: &mut rtsp::Client, uri: &str, session: &str) -> Result<u16, Fail> {
    let h = [
        ("Session", session.to_string()),
        ("Range", "npt=0-".to_string()),
        ("RTP-Info", "seq=0;rtptime=0".to_string()),
    ];
    Ok(c.request("RECORD", Some(uri), &h, None, &[]).await?.code())
}

async fn data_connection(to: SocketAddr, t: &Target) -> Result<TcpStream, Fail> {
    let sock = match to {
        SocketAddr::V4(_) => tokio::net::TcpSocket::new_v4(),
        SocketAddr::V6(_) => tokio::net::TcpSocket::new_v6(),
    }
    .map_err(other)?;
    if let Some(l) = t.local.filter(|l| l.is_ipv4() == to.is_ipv4()) {
        sock.bind(SocketAddr::new(l, 0)).map_err(other)?;
    }
    // A small send buffer keeps the queue (and so the delay) short on a slow network.
    let _ = sock.set_send_buffer_size(64 * 1024);
    let s = tokio::time::timeout(Duration::from_secs(5), sock.connect(to))
        .await
        .map_err(|_| Fail::Other("it does not open the picture's connection".into()))?
        .map_err(|e| Fail::Other(format!("the picture's connection: {e}")))?;
    let _ = s.set_nodelay(true);
    Ok(s)
}

/// A UDP socket on our address of the RTSP connection: the TV's network.
fn udp_near(local: IpAddr) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(
        if local.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        },
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    s.bind(&SocketAddr::new(local, 0).into())?;
    s.set_nonblocking(true)?;
    if local.is_ipv4() {
        let _ = s.set_tos_v4(48 << 2);
    }
    UdpSocket::from_std(s.into())
}

/// A random UUID v4, lower case.
fn uuid_lower() -> String {
    let mut b = hap::random::<16>();
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    let h: String = b.iter().map(|x| format!("{x:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

/// The sound of a mirroring session: cut into packets of 352 frames as it comes, the last ones kept for resending.
#[derive(Default)]
struct SoundOut {
    pending: Vec<u8>,
    heard: Option<rtp::Heard>,
    /// Frames captured since the sound started, and those packed.
    captured: u64,
    packed: u64,
    sealed: u64,
    synced: bool,
    kept: VecDeque<(u16, Vec<u8>)>,
    stale: u32,
    packets: u64,
}

impl SoundOut {
    /// RTP time of frame `k` (RECORD said `rtptime=0`; the first packet is 352).
    fn rtp(k: u64) -> u32 {
        (rtp::FRAMES as u64 + k) as u32
    }

    fn take(&mut self, c: Chunk, a: &Audio, clock: &rtp::Clock, l: &Latency) {
        // Before the first packet, sound already too late to play goes (tvpipe §8.8).
        if self.heard.is_none() {
            let lead = Duration::from_millis(l.audio_ms as u64);
            if c.at + lead <= Instant::now() + Duration::from_millis(5) {
                self.stale += 1;
                return;
            }
        }
        let heard = self.heard.get_or_insert_with(rtp::Heard::default);
        heard.arrived(self.captured, c.at);
        self.captured += (c.pcm.len() / rtp::FRAME_BYTES) as u64;
        self.pending.extend_from_slice(&c.pcm);
        while self.pending.len() >= rtp::PAYLOAD {
            let pcm: Vec<u8> = self.pending.drain(..rtp::PAYLOAD).collect();
            if !self.synced {
                self.sync(a, clock, l, true);
            }
            let seq = (self.packets as u16).wrapping_add(1);
            let p = match &a.key {
                AudioKey::Pairing(k) => audio_packet(
                    seq,
                    Self::rtp(self.packed),
                    &a.sound.payload(&pcm),
                    k,
                    self.sealed,
                ),
                AudioKey::FairPlay(k, iv) => {
                    legacy_audio_packet(seq, Self::rtp(self.packed), &a.sound.payload(&pcm), k, iv)
                }
            };
            self.sealed += 1;
            let _ = a.data.try_send(&p);
            self.kept.push_back((seq, p));
            if self.kept.len() > 512 {
                self.kept.pop_front();
            }
            self.packets += 1;
            self.packed += rtp::FRAMES as u64;
        }
    }

    /// The sync naming the newest packed frame: heard at its capture moment, played `l` later.
    fn sync(&mut self, a: &Audio, clock: &rtp::Clock, l: &Latency, first: bool) {
        if !first && !self.synced {
            return;
        }
        let Some(at) = self.heard.as_ref().and_then(|h| h.when(self.packed)) else {
            return;
        };
        let now = Self::rtp(self.packed);
        let p = sync(
            first,
            now.wrapping_sub(l.audio_samples()),
            clock.at(at),
            now,
        );
        let _ = a.control.try_send_to(&p, a.their_control);
        self.synced = true;
    }

    fn kept(&self, seq: u16) -> Option<Vec<u8>> {
        self.kept
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, p)| p.clone())
    }
}

/// What `Stats` shows of a mirroring session.
struct Numbers {
    frames: u64,
    idrs: u64,
    bytes: u64,
    dropped: u64,
    asked_idr: u64,
    feedback: u64,
    feedback_failed: u64,
    timing_asks: u64,
    resent: u64,
    counted: (Instant, u64, u64),
}

impl Numbers {
    fn new() -> Numbers {
        Numbers {
            frames: 0,
            idrs: 0,
            bytes: 0,
            dropped: 0,
            asked_idr: 0,
            feedback: 0,
            feedback_failed: 0,
            timing_asks: 0,
            resent: 0,
            counted: (Instant::now(), 0, 0),
        }
    }

    fn json(&mut self, s: &Screen, a: &SoundOut) -> Value {
        let secs = self.counted.0.elapsed().as_secs_f64().max(0.001);
        let fps = (self.frames - self.counted.1) as f64 / secs;
        let mbps = (self.bytes - self.counted.2) as f64 * 8.0 / secs / 1e6;
        self.counted = (Instant::now(), self.frames, self.bytes);
        json!({
            "way": "airplay-mirror",
            "pairing": s.how,
            "codec": match s.codec { Codec::H264 => "h264", Codec::Hevc => "hevc" },
            "res": format!("{}x{}", s.size.0, s.size.1),
            "canvas": format!("{}x{}", s.canvas.width, s.canvas.height),
            "latency": s.latency.name,
            "video_lead_ms": s.latency.video_ms,
            "audio_lead_ms": s.latency.audio_ms,
            "fps": (fps * 10.0).round() / 10.0,
            "mbps": (mbps * 10.0).round() / 10.0,
            "frames": self.frames,
            "idrs": self.idrs,
            "dropped": self.dropped,
            "keyframes_asked": self.asked_idr,
            "feedback": self.feedback,
            "feedback_failed": self.feedback_failed,
            "timing_asks": self.timing_asks,
            "sound": match &s.audio { Some(a) => json!(format!("{:?}", a.sound).to_lowercase()), None => json!(null) },
            "sound_packets": a.packets,
            "sound_stale": a.stale,
            "resent": self.resent,
            "volume": s.volume_json(),
        })
    }
}

#[cfg(test)]
mod vectors {
    //! tvpipe's test vectors (`crates/tvpipe/tests/vectors/airplay-mirror/`, Apache-2.0): byte ramps through the
    //! reference sender's routines, cross-checked by its authors with Python's hashlib, openssl and ffmpeg.

    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    const SECRET: &str = "404142434445464748494a4b4c4d4e4f505152535455565758595a5b5c5d5e5f";

    #[test]
    fn the_picture_key_comes_from_the_pairing_and_the_stream_id() {
        let s = hex(SECRET);
        assert_eq!(
            picture_key(&s, 1794957874731085000).to_vec(),
            hex("5d664458f05910f73b85ca0e447b5de96ca5421dd54bbcdfe58f0b17c3aafd8b")
        );
        assert_eq!(
            picture_key(&s, 42).to_vec(),
            hex("743263973dd44a72ccba2b532f56f7c57d3eaa6213a02c1c6e2fb1894d161b93")
        );
        // The events connection's keys: the device writes what the sender reads, so they are the other way round.
        let sender_read = hex("606e587efbcc23dd0b3bae773101dda7ecd5169f9de1b846259ee01997496c6f");
        let sender_write = hex("d58f120c19a87e3897cc1bf7e34a3a8e39f0a032a3057317c4ebefc2c69ffae6");
        assert_eq!(
            hap::derive("Events-Salt", "Events-Write-Encryption-Key", &s).to_vec(),
            sender_read
        );
        assert_eq!(
            hap::derive("Events-Salt", "Events-Read-Encryption-Key", &s).to_vec(),
            sender_write
        );
    }

    #[test]
    fn frames_are_sealed_with_their_header_as_aad() {
        let key: [u8; 32] = hex("5d664458f05910f73b85ca0e447b5de96ca5421dd54bbcdfe58f0b17c3aafd8b")
            .try_into()
            .unwrap();
        let mut seal = FrameSeal::new(key);
        let t0 = u64::from_le_bytes(hex("382addc92b561200").try_into().unwrap());
        let f0 = seal.frame(true, t0, &hex("000000086588840033fffef6"));
        // The vectors' headers carry a PTP timeline at 40; with NTP it is 0, and the AAD with it.
        let mut h0 = hex(
            "1c00000000100000382addc92b56120000000000000000000000000000000000
             00000000000000000a0000feffccbbaa00000000000000000000000000000000
             0000000000000000000000000000000000000000000000000000000000000000
             0000000000000000000000000000000000000000000000000000000000000000",
        );
        h0[40..48].fill(0);
        assert_eq!(&f0[..HEADER], &h0[..]);
        // Check the sealing itself against the vector, with the vector's header as AAD.
        let mut k = FrameSeal::new(key);
        let sealed = hap::seal(
            &k.key,
            0u64.to_le_bytes(),
            &hex(
                "1c00000000100000382addc92b56120000000000000000000000000000000000
             00000000000000000a0000feffccbbaa00000000000000000000000000000000
             0000000000000000000000000000000000000000000000000000000000000000
             0000000000000000000000000000000000000000000000000000000000000000",
            ),
            &hex("000000086588840033fffef6"),
        );
        assert_eq!(
            sealed,
            hex("d29472ada8bc096f4f49463fbc6b76a32b1f7d3cdede0bdf694ff898")
        );
        k.n = 1;
        let sealed = hap::seal(
            &k.key,
            1u64.to_le_bytes(),
            &hex(
                "1900000000000000c0b265d22b56120000000000000000000000000000000000
             00000000000000000a0000feffccbbaa00000000000000000000000000000000
             0000000000000000000000000000000000000000000000000000000000000000
             0000000000000000000000000000000000000000000000000000000000000000",
            ),
            &hex("00000005419a3b118f"),
        );
        assert_eq!(
            sealed,
            hex("5a8f3c428e5be4fd0ea71e8d7fe32d2dd8cc63e9d4a318d5fe")
        );
        // Ours opens with our own header, and the counter moves on.
        let opened = hap::open(&key, 0u64.to_le_bytes(), &f0[..HEADER], &f0[HEADER..]).unwrap();
        assert_eq!(opened, hex("000000086588840033fffef6"));
        let f1 = seal.frame(false, t0 + 1, b"x");
        assert!(hap::open(&key, 1u64.to_le_bytes(), &f1[..HEADER], &f1[HEADER..]).is_ok());
    }

    #[test]
    fn the_codec_packet_and_the_heartbeat() {
        let sps = hex("67640028acb200f0044fcb8088000003000800000301e478c19240");
        let pps = hex("68ebc3cb22c0");
        let rec = avcc(&sps, &pps);
        assert_eq!(
            rec,
            hex(
                "01640028ffe1001b67640028acb200f0044fcb8088000003000800000301e478
                 c1924001000668ebc3cb22c002000000"
            )
        );
        let t = u64::from_le_bytes(hex("382addc92b561200").try_into().unwrap());
        assert_eq!(
            codec_header(rec.len(), t, (1920, 1080), Codec::H264).to_vec(),
            hex(
                "3000000001001601382addc92b5612000000f044000087440000000000000000
                 00000000000000000000f0440000874400000000000000000000f04400008744
                 0000000000000000000000000000000000000000000000000000000000000000
                 0000000000000000000000000000000000000000000000000000000000000000"
            )
        );
        assert_eq!(
            heartbeat().to_vec(),
            hex(
                "0000000002001e00000000000000000000000000000000000000000000000000
                 0000000000000000000000000000000000000000000000000000000000000000
                 0000000000000000000000000000000000000000000000000000000000000000
                 0000000000000000000000000000000000000000000000000000000000000000"
            )
        );
        assert_eq!(
            frame_header(5, false, t).to_vec(),
            hex(
                "0500000000000000382addc92b56120000000000000000000000000000000000
                 0000000000000000000000000000000000000000000000000000000000000000
                 0000000000000000000000000000000000000000000000000000000000000000
                 0000000000000000000000000000000000000000000000000000000000000000"
            )
        );
    }

    #[test]
    fn the_sound_packets_and_syncs() {
        let key: [u8; 32] = hex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
            .try_into()
            .unwrap();
        assert_eq!(
            audio_packet(
                1,
                352,
                &hex("202122232425262728292a2b2c2d2e2f3031323334"),
                &key,
                0
            ),
            hex(
                "8060000100000160000000000a7d388e1a7fc8ece5180fd488f0830546f9588a
                 f74f0e190c3cd5f7c5b6ea8db153f4aee30000000000000000"
            )
        );
        assert_eq!(
            audio_packet(2, 704, &hex("50515253545556"), &key, 1),
            hex(
                "80600002000002c000000000b340265e2a2a71e35541bd762b58d5f44730fb09
                 964de10100000000000000"
            )
        );
        let l = 3748u32;
        assert_eq!(
            sync(true, 352u32.wrapping_sub(l), 0x83bcd4ab72b020c4, 352).to_vec(),
            hex("90d40004fffff2bc83bcd4ab72b020c400000160")
        );
        assert_eq!(
            Latency::pick("normal", false, false, true).audio_samples(),
            l
        );
        // A resend request for 1..2 with 1 kept: it, then the expired answer for 2.
        let kept = hex(
            "8060000100000160000000002b5e19a9ddc6ba09cf19a4b7a323f6db912e5401
                        0000000000000000",
        );
        let k2 = kept.clone();
        let a = resend_answers(&hex("80d5000700010002"), move |s| {
            (s == 1).then(|| k2.clone())
        });
        assert_eq!(
            a,
            vec![
                hex(
                    "80d600078060000100000160000000002b5e19a9ddc6ba09cf19a4b7a323f6db
                     912e54010000000000000000"
                ),
                hex("80d6000700020000"),
            ]
        );
    }

    #[test]
    fn a_verbatim_alac_frame() {
        // L = 64 i - 11264, R = -3 i: the vector's PCM, here big-endian as captured.
        let mut pcm = Vec::new();
        for i in 0..352i32 {
            pcm.extend_from_slice(&((64 * i - 11264) as i16).to_be_bytes());
            pcm.extend_from_slice(&((-3 * i) as i16).to_be_bytes());
        }
        let f = alac_verbatim(&pcm);
        assert_eq!(f.len(), 1416);
        // The whole frame, as ffmpeg's ALAC decoder took it in tvpipe's check.
        assert_eq!(f, hex(include_str!("alac_verbatim.hex")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn annex_b_units_become_length_prefixed_and_the_parameter_sets_a_codec_packet() {
        let sps = [0x67, 0x64, 0x00, 0x28, 0xac];
        let pps = [0x68, 0xeb, 0xc3];
        let mut au = vec![0, 0, 0, 1, 0x09, 0xf0];
        au.extend_from_slice(&[0, 0, 0, 1]);
        au.extend_from_slice(&sps);
        au.extend_from_slice(&[0, 0, 1]);
        au.extend_from_slice(&pps);
        au.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x84, 0x00]);
        let mut p = Packer::new(Codec::H264, (1280, 720));
        let first = p.pack(&au).unwrap();
        assert!(first.idr);
        assert_eq!(first.config, Some(avcc(&sps, &pps)));
        // Zero bytes after a unit belong to the next start code (or are padding), not to the unit.
        assert_eq!(first.unit, vec![0, 0, 0, 3, 0x65, 0x88, 0x84]);
        // The same parameter sets again: no new codec packet.
        assert!(p.pack(&au).unwrap().config.is_none());
        let pf = p.pack(&[0, 0, 0, 1, 0x41, 0x9a, 0x3b]).unwrap();
        assert!(!pf.idr && pf.config.is_none());
        assert_eq!(pf.unit, vec![0, 0, 0, 3, 0x41, 0x9a, 0x3b]);
        // Before any parameter sets nothing can be shown.
        assert!(Packer::new(Codec::H264, (8, 8))
            .pack(&[0, 0, 1, 0x41, 1])
            .is_none());
    }

    /// Media Foundation's encoders put SEI before the slices. XGIMI's receiver (APS) takes a picture whose first unit
    /// is not the IDR's as no key frame, and its decoder shows nothing until a later one: SEI is left out, so the
    /// IDR comes first (as from luchd's encoders).
    #[test]
    fn sei_is_left_out_so_an_idr_comes_first() {
        let sps = [0x67, 0x4d, 0x00, 0x28, 0xac];
        let pps = [0x68, 0xeb, 0xc3];
        let mut au = vec![0, 0, 0, 1, 0x09, 0xf0, 0, 0, 0, 1];
        au.extend_from_slice(&sps);
        au.extend_from_slice(&[0, 0, 1]);
        au.extend_from_slice(&pps);
        au.extend_from_slice(&[0, 0, 1, 0x06, 0x05, 0x01, 0xaa, 0x80]);
        au.extend_from_slice(&[0, 0, 1, 0x06, 0x01, 0x01, 0xbb, 0x80]);
        au.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x84]);
        let p = Packer::new(Codec::H264, (1920, 1080)).pack(&au).unwrap();
        assert!(p.idr);
        assert_eq!(p.unit, vec![0, 0, 0, 3, 0x65, 0x88, 0x84]);
    }

    #[test]
    fn hevc_goes_as_an_hvc1_sample_entry() {
        let vps = [0x40, 0x01, 0x0c, 0x01];
        // NAL header 42 01, ids/sub-layers 01, profile space/tier/idc 01, compat 60000000, constraints 900000000000,
        // level 5d (3.1), then the rest.
        let sps = [
            0x42, 0x01, 0x01, 0x01, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x5d, 0xa0,
        ];
        let pps = [0x44, 0x01, 0xc1];
        let mut au = Vec::new();
        for n in [&vps[..], &sps, &pps, &[0x26, 0x01, 0xaf]] {
            au.extend_from_slice(&[0, 0, 0, 1]);
            au.extend_from_slice(n);
        }
        let p = Packer::new(Codec::Hevc, (1920, 1080)).pack(&au).unwrap();
        assert!(p.idr, "IDR_W_RADL (19) is a keyframe");
        let c = p.config.unwrap();
        assert_eq!(&c[4..8], b"hvc1");
        assert_eq!(
            u32::from_be_bytes(c[..4].try_into().unwrap()) as usize,
            c.len()
        );
        assert_eq!(u16::from_be_bytes([c[32], c[33]]), 1920);
        let at = c.windows(4).position(|w| w == b"hvcC").unwrap() + 4;
        let rec = &c[at..];
        assert_eq!(rec[0], 1);
        assert_eq!(&rec[1..13], &sps[3..15]);
        assert_eq!(rec[21] & 3, 3, "4-byte lengths");
        assert_eq!(rec[22], 3, "VPS, SPS, PPS");
        assert_eq!(p.unit, vec![0, 0, 0, 3, 0x26, 0x01, 0xaf]);
    }

    #[test]
    fn the_canvas_and_the_size_sent() {
        let info = Plist::dict([(
            "displays",
            Plist::Array(vec![Plist::dict([
                ("widthPixels", 1280u64.into()),
                ("heightPixels", 720u64.into()),
                ("widthPixelsMax", 3840u64.into()),
                ("heightPixelsMax", 2160u64.into()),
                ("maxFPS", 60u64.into()),
            ])]),
        )]);
        let c = Canvas::of(&info, 0);
        assert_eq!((c.width, c.height, c.max_fps), (1280, 720, 60));
        assert_eq!(
            c.size(None),
            (1280, 720),
            "a 4K decoder keeps the 720p canvas"
        );
        assert_eq!(c.size(Some((1920, 1080))), (1280, 720), "scaled into it");
        assert_eq!(c.size(Some((1000, 600))), (1000, 600));
        let small = Plist::dict([(
            "displays",
            Plist::Array(vec![Plist::dict([
                ("width", 1280u64.into()),
                ("height", 720u64.into()),
                ("widthPixelsMax", 1920u64.into()),
                ("heightPixelsMax", 1080u64.into()),
            ])]),
        )]);
        assert_eq!(Canvas::of(&small, 0).size(None), (1920, 1080));
        assert_eq!(
            Canvas::of(&Plist::Dict(vec![]), 1 << 28).size(None),
            (1920, 1080)
        );
        assert_eq!(Canvas::of(&Plist::Dict(vec![]), 0).size(None), (1280, 720));
    }

    #[test]
    fn latency_profiles() {
        let p = |a, w, lg, au| {
            let l = Latency::pick(a, w, lg, au);
            (l.name, l.video_ms, l.audio_ms, l.fixed_audio)
        };
        assert_eq!(p("", false, false, true), ("normal", 75, 85, false));
        assert_eq!(p("auto", true, false, true), ("wireless", 100, 170, false));
        assert_eq!(p("", true, true, true), ("lg", 300, 300, true));
        assert_eq!(p("", true, true, false), ("wireless", 100, 170, true));
        assert_eq!(p("low", true, false, true), ("low", 40, 50, false));
        assert_eq!(p("9000", false, false, true), ("fixed", 2000, 2000, false));
        assert_eq!(
            Latency::pick("wireless", false, false, true).audio_samples(),
            7497
        );
        assert_eq!(Latency::pick("", true, true, true).audio_samples(), 13230);
    }

    #[test]
    fn sound_formats_and_the_volume_at_the_start() {
        let fmt = |m: u64| {
            Plist::dict([(
                "supportedFormats",
                Plist::dict([("screenStream", m.into())]),
            )])
        };
        assert_eq!(Sound::of(&fmt(0x1440800), 0), Some(Sound::Alac));
        assert_eq!(Sound::of(&fmt(0x800), 0), Some(Sound::Pcm));
        assert_eq!(Sound::of(&fmt(0x1000000), 0), None, "AAC-ELD only");
        assert_eq!(Sound::of(&Plist::Dict(vec![]), 1 << 18), Some(Sound::Pcm));
        assert_eq!(Sound::of(&Plist::Dict(vec![]), 0), Some(Sound::Alac));
        assert_eq!(start_volume("AppleTV6,2", "Apple Inc.", 0, Some(0.0)), None);
        assert_eq!(
            start_volume("AppleTV6,2", "Apple Inc.", 0, Some(-30.0)),
            Some(-27.0)
        );
        assert_eq!(
            start_volume("AppleTV6,2", "Apple Inc.", 0, None),
            Some(-20.0)
        );
        let lg = 1 << 49 | 1 << 51;
        assert_eq!(
            start_volume("OLED65C5", "LG", lg, Some(-144.0)),
            Some(-144.0)
        );
        assert_eq!(start_volume("OLED65C5", "LG", lg, Some(-10.0)), None);
        assert_eq!(start_volume("Frame", "Samsung", 0, Some(0.0)), Some(-20.0));
        assert_eq!(
            start_volume("Frame", "Samsung", 0, Some(-12.0)),
            Some(-12.0)
        );
        assert_eq!(
            start_volume("Frame", "Samsung", 0, Some(-144.0)),
            Some(-27.0)
        );
    }
}
