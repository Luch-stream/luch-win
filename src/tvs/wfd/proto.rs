//! The words of a Wi-Fi Display session, without any I/O: RTSP messages as they come off the wire, the
//! `text/parameters` bodies, and what the sink's parameters mean (WFD Technical Specification v2.1, sections 6.1 and
//! 5.1.5; MS-WFDPE for the `microsoft_*` ones). The choice of what to send is made here too, so that it can be tested on
//! the sinks' real answers alone.

use std::fmt::Write as _;

// ---------- RTSP ----------

/// The first line of a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Start {
    Request { method: String, uri: String },
    Response { code: u16, reason: String },
}

/// One RTSP message: its first line, headers in their order, and a body (WFD bodies are text).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub start: Start,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Message {
    pub fn request(method: &str, uri: &str) -> Message {
        Message {
            start: Start::Request {
                method: method.into(),
                uri: uri.into(),
            },
            headers: Vec::new(),
            body: String::new(),
        }
    }

    pub fn response(code: u16, reason: &str) -> Message {
        Message {
            start: Start::Response {
                code,
                reason: reason.into(),
            },
            headers: Vec::new(),
            body: String::new(),
        }
    }

    pub fn header(mut self, k: &str, v: impl Into<String>) -> Message {
        self.headers.push((k.into(), v.into()));
        self
    }

    /// A `text/parameters` body.
    pub fn body(mut self, b: impl Into<String>) -> Message {
        self.body = b.into();
        self
    }

    /// A header's value, its name in any case (sinks write `Cseq`, `CSeq` and `CSEQ`).
    pub fn get(&self, k: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.trim())
    }

    pub fn cseq(&self) -> Option<u32> {
        self.get("CSeq")?.parse().ok()
    }

    pub fn method(&self) -> Option<&str> {
        match &self.start {
            Start::Request { method, .. } => Some(method),
            Start::Response { .. } => None,
        }
    }

    pub fn code(&self) -> Option<u16> {
        match &self.start {
            Start::Response { code, .. } => Some(*code),
            Start::Request { .. } => None,
        }
    }

    /// The session id of a `Session` header, without its `;timeout=`.
    #[cfg(test)]
    pub fn session(&self) -> Option<&str> {
        self.get("Session")
            .map(|s| s.split(';').next().unwrap_or("").trim())
    }

    /// The bytes on the wire: CRLF line ends, and Content-Type and Content-Length for a body.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut s = match &self.start {
            Start::Request { method, uri } => format!("{method} {uri} RTSP/1.0\r\n"),
            Start::Response { code, reason } => format!("RTSP/1.0 {code} {reason}\r\n"),
        };
        for (k, v) in &self.headers {
            let _ = write!(s, "{k}: {v}\r\n");
        }
        if !self.body.is_empty() {
            let _ = write!(
                s,
                "Content-Type: text/parameters\r\nContent-Length: {}\r\n",
                self.body.len()
            );
        }
        s.push_str("\r\n");
        s.push_str(&self.body);
        s.into_bytes()
    }
}

/// Cuts a byte stream into messages: a head up to an empty line (CRLF or a bare LF, which some sinks send), then
/// `Content-Length` bytes of body.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

/// More than this in a head is no RTSP peer.
const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 64 * 1024;

impl Decoder {
    pub fn feed(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }

    /// The next whole message, None until one is in; an error for bytes that are no RTSP.
    #[allow(clippy::should_implement_trait)] // it fails, so it is no Iterator
    pub fn next(&mut self) -> Result<Option<Message>, String> {
        // Keep-alive blank lines between messages are skipped.
        let lead = self
            .buf
            .iter()
            .take_while(|b| **b == b'\r' || **b == b'\n')
            .count();
        self.buf.drain(..lead);
        let Some((head_end, body_at)) = head_end(&self.buf) else {
            if self.buf.len() > MAX_HEAD {
                return Err("an RTSP head without its end".into());
            }
            return Ok(None);
        };
        let head = std::str::from_utf8(&self.buf[..head_end])
            .map_err(|_| "an RTSP head that is not text".to_string())?;
        let mut lines = head.lines();
        let first = lines.next().unwrap_or("").trim();
        let start = parse_start(first).ok_or_else(|| format!("not RTSP: {first:?}"))?;
        let mut headers = Vec::new();
        for l in lines {
            if let Some((k, v)) = l.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let len: usize = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Content-Length"))
            .map(|(_, v)| v.parse().map_err(|_| format!("bad Content-Length {v:?}")))
            .transpose()?
            .unwrap_or(0);
        if len > MAX_BODY {
            return Err(format!("an RTSP body of {len} bytes"));
        }
        if self.buf.len() < body_at + len {
            return Ok(None);
        }
        let body = String::from_utf8_lossy(&self.buf[body_at..body_at + len]).into_owned();
        self.buf.drain(..body_at + len);
        Ok(Some(Message {
            start,
            headers,
            body,
        }))
    }
}

/// Where the head ends and where the body starts.
fn head_end(b: &[u8]) -> Option<(usize, usize)> {
    let crlf = b
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, i + 4));
    let lf = b.windows(2).position(|w| w == b"\n\n").map(|i| (i, i + 2));
    match (crlf, lf) {
        (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
        (a, b) => a.or(b),
    }
}

fn parse_start(l: &str) -> Option<Start> {
    if let Some(rest) = l.strip_prefix("RTSP/1.0 ") {
        let (code, reason) = rest.split_once(' ').unwrap_or((rest, ""));
        return Some(Start::Response {
            code: code.parse().ok()?,
            reason: reason.to_string(),
        });
    }
    let mut it = l.split_whitespace();
    let (method, uri, version) = (it.next()?, it.next()?, it.next()?);
    (version == "RTSP/1.0").then(|| Start::Request {
        method: method.into(),
        uri: uri.into(),
    })
}

// ---------- text/parameters ----------

/// A `text/parameters` body: `name: value` lines, or names alone in a GET_PARAMETER. Names keep their order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Params(pub Vec<(String, String)>);

impl Params {
    pub fn parse(body: &str) -> Params {
        Params(
            body.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(|l| match l.split_once(':') {
                    Some((k, v)) => (k.trim().to_string(), v.trim().to_string()),
                    None => (l.to_string(), String::new()),
                })
                .collect(),
        )
    }

    pub fn get(&self, k: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(n, _)| n.as_str())
    }

    pub fn has(&self, k: &str) -> bool {
        self.names().any(|n| n.eq_ignore_ascii_case(k))
    }

    /// The body, CRLF after every line.
    pub fn body(&self) -> String {
        self.0
            .iter()
            .map(|(k, v)| {
                if v.is_empty() {
                    format!("{k}\r\n")
                } else {
                    format!("{k}: {v}\r\n")
                }
            })
            .collect()
    }

    pub fn set(mut self, k: &str, v: impl Into<String>) -> Params {
        self.0.push((k.into(), v.into()));
        self
    }
}

/// A body of names, for a GET_PARAMETER.
pub fn names_body(names: &[&str]) -> String {
    names.iter().map(|n| format!("{n}\r\n")).collect()
}

// ---------- video formats ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    H265,
}

/// Which table a resolution bit is in (Tables 34-36, and 71-73 for WFD R2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    Cea,
    Vesa,
    Hh,
}

/// One resolution and refresh rate of the tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mode {
    pub table: Table,
    pub bit: u8,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub interlaced: bool,
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        let pi = if self.interlaced { 'i' } else { 'p' };
        write!(f, "{}x{}{pi}{}", self.width, self.height, self.fps)
    }
}

const fn m(table: Table, bit: u8, width: u32, height: u32, fps: u32, interlaced: bool) -> Mode {
    Mode {
        table,
        bit,
        width,
        height,
        fps,
        interlaced,
    }
}

use Table::{Cea, Hh, Vesa};

/// Table 34 (R1, bits 0-16) and Table 71 (R2 adds 4K, bits 17-26).
pub const CEA: [Mode; 27] = [
    m(Cea, 0, 640, 480, 60, false),
    m(Cea, 1, 720, 480, 60, false),
    m(Cea, 2, 720, 480, 60, true),
    m(Cea, 3, 720, 576, 50, false),
    m(Cea, 4, 720, 576, 50, true),
    m(Cea, 5, 1280, 720, 30, false),
    m(Cea, 6, 1280, 720, 60, false),
    m(Cea, 7, 1920, 1080, 30, false),
    m(Cea, 8, 1920, 1080, 60, false),
    m(Cea, 9, 1920, 1080, 60, true),
    m(Cea, 10, 1280, 720, 25, false),
    m(Cea, 11, 1280, 720, 50, false),
    m(Cea, 12, 1920, 1080, 25, false),
    m(Cea, 13, 1920, 1080, 50, false),
    m(Cea, 14, 1920, 1080, 50, true),
    m(Cea, 15, 1280, 720, 24, false),
    m(Cea, 16, 1920, 1080, 24, false),
    m(Cea, 17, 3840, 2160, 24, false),
    m(Cea, 18, 3840, 2160, 25, false),
    m(Cea, 19, 3840, 2160, 30, false),
    m(Cea, 20, 3840, 2160, 50, false),
    m(Cea, 21, 3840, 2160, 60, false),
    m(Cea, 22, 4096, 2160, 24, false),
    m(Cea, 23, 4096, 2160, 25, false),
    m(Cea, 24, 4096, 2160, 30, false),
    m(Cea, 25, 4096, 2160, 50, false),
    m(Cea, 26, 4096, 2160, 60, false),
];

/// Table 35: VESA sizes, each at 30 and 60 (but 1920x1200, only 30).
pub const VESA: [Mode; 29] = {
    const SIZES: [(u32, u32); 15] = [
        (800, 600),
        (1024, 768),
        (1152, 864),
        (1280, 768),
        (1280, 800),
        (1360, 768),
        (1366, 768),
        (1280, 1024),
        (1400, 1050),
        (1440, 900),
        (1600, 900),
        (1600, 1200),
        (1680, 1024),
        (1680, 1050),
        (1920, 1200),
    ];
    let mut t = [m(Vesa, 0, 0, 0, 0, false); 29];
    let mut i = 0;
    while i < 29 {
        let (w, h) = SIZES[i / 2];
        t[i] = m(Vesa, i as u8, w, h, if i % 2 == 0 { 30 } else { 60 }, false);
        i += 1;
    }
    t
};

/// Table 36: handheld sizes, each at 30 and 60.
pub const HH: [Mode; 12] = {
    const SIZES: [(u32, u32); 6] = [
        (800, 480),
        (854, 480),
        (864, 480),
        (640, 360),
        (960, 540),
        (848, 480),
    ];
    let mut t = [m(Hh, 0, 0, 0, 0, false); 12];
    let mut i = 0;
    while i < 12 {
        let (w, h) = SIZES[i / 2];
        t[i] = m(Hh, i as u8, w, h, if i % 2 == 0 { 30 } else { 60 }, false);
        i += 1;
    }
    t
};

/// One codec tuple of a sink's video formats: a profile (one bit, as the spec says; Roku sets two), its highest
/// level (a bit), and the modes it shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    pub codec: Codec,
    pub profiles: u8,
    pub level: u16,
    pub cea: u64,
    pub vesa: u64,
    pub hh: u64,
    /// Decoder latency in 5 ms units.
    pub latency: u8,
    pub min_slice: u16,
    pub frame_rate_control: u8,
}

/// `wfd_video_formats` or `wfd2_video_formats` of an M3 answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFormats {
    pub native: u8,
    pub formats: Vec<Format>,
    /// From `wfd2_video_formats`: 48-bit tables, a codec per tuple, 16-bit levels.
    pub r2: bool,
}

fn hex<T: TryFrom<u64>>(s: &str) -> Option<T> {
    T::try_from(u64::from_str_radix(s, 16).ok()?).ok()
}

/// `wfd_video_formats`: `native preferred profile level CEA VESA HH latency min-slice slice-enc frc max-h max-v`,
/// further codec tuples after commas. "none" (a secondary sink) is None.
pub fn video_formats(s: &str) -> Option<VideoFormats> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("none") {
        return None;
    }
    let mut tuples = s.split(',');
    let first: Vec<&str> = tuples.next()?.split_whitespace().collect();
    if first.len() < 11 {
        return None;
    }
    let native = hex(first[0])?;
    let r1 = |f: &[&str]| -> Option<Format> {
        Some(Format {
            codec: Codec::H264,
            profiles: hex(f[0])?,
            level: hex::<u16>(f[1])?,
            cea: hex(f[2])?,
            vesa: hex(f[3])?,
            hh: hex(f[4])?,
            latency: hex(f[5])?,
            min_slice: hex(f[6])?,
            frame_rate_control: hex(f[8])?,
        })
    };
    let mut formats = vec![r1(&first[2..])?];
    for t in tuples {
        let f: Vec<&str> = t.split_whitespace().collect();
        if f.len() >= 9 {
            formats.extend(r1(&f));
        }
    }
    Some(VideoFormats {
        native,
        formats,
        r2: false,
    })
}

/// `wfd2_video_formats`: `native codec profile level CEA VESA HH latency min-slice slice-enc frc`, further tuples
/// after commas, `non-transcoding` at the end of the last.
pub fn wfd2_video_formats(s: &str) -> Option<VideoFormats> {
    let s = s.trim();
    if s.is_empty() || s.eq_ignore_ascii_case("none") {
        return None;
    }
    let mut tuples = s.split(',');
    let first: Vec<&str> = tuples.next()?.split_whitespace().collect();
    if first.len() < 11 {
        return None;
    }
    let native = hex(first[0])?;
    let r2 = |f: &[&str]| -> Option<Format> {
        Some(Format {
            codec: match hex::<u8>(f[0])? {
                1 => Codec::H264,
                2 => Codec::H265,
                _ => return None,
            },
            profiles: hex(f[1])?,
            level: hex(f[2])?,
            cea: hex(f[3])?,
            vesa: hex(f[4])?,
            hh: hex(f[5])?,
            latency: hex(f[6])?,
            min_slice: hex(f[7])?,
            frame_rate_control: hex(f[9])?,
        })
    };
    let mut formats: Vec<Format> = r2(&first[1..]).into_iter().collect();
    for t in tuples {
        let f: Vec<&str> = t.split_whitespace().collect();
        if f.len() >= 10 {
            formats.extend(r2(&f));
        }
    }
    (!formats.is_empty()).then_some(VideoFormats {
        native,
        formats,
        r2: true,
    })
}

/// H.264 levels of the WFD bitmaps (Tables 39 and 78), as `level_idc` (31 is 3.1).
const H264_LEVELS: [u8; 8] = [31, 32, 40, 41, 42, 50, 51, 52];
/// H.265 levels of Table 78, as `general_level_idc / 3` (41 is 4.1).
const H265_LEVELS: [u8; 5] = [31, 40, 41, 50, 51];

/// The lowest level that carries `mode` at our bit rates, as a level number like 42 (4.2).
fn needed_level(codec: Codec, mode: &Mode) -> u8 {
    // Macroblocks per second, the limit that decides here (H.264 Table A-1; H.265 Table A.8 by luma samples).
    let mbs = (mode.width.div_ceil(16) * mode.height.div_ceil(16) * mode.fps) as u64;
    match codec {
        Codec::H264 => match mbs {
            0..=108_000 => 31,
            108_001..=216_000 => 32,
            216_001..=245_760 => 40,
            245_761..=522_240 => 42,
            522_241..=983_040 => 51,
            _ => 52,
        },
        Codec::H265 => {
            let samples = mode.width as u64 * mode.height as u64 * mode.fps as u64;
            match samples {
                0..=33_177_600 => 31,
                33_177_601..=66_846_720 => 40,
                66_846_721..=133_693_440 => 41,
                133_693_441..=267_386_880 => 50,
                _ => 51,
            }
        }
    }
}

/// The level a sink's bit says, as a level number; None for a bitmap with no known bit.
fn level_of(codec: Codec, bitmap: u16) -> Option<u8> {
    let table: &[u8] = match codec {
        Codec::H264 => &H264_LEVELS,
        Codec::H265 => &H265_LEVELS,
    };
    // The highest bit set is the maximum (a sink that sets several means the highest).
    (0..table.len())
        .rev()
        .find(|b| bitmap & (1 << b) != 0)
        .map(|b| table[b])
}

fn level_bit(codec: Codec, level: u8) -> u16 {
    let table: &[u8] = match codec {
        Codec::H264 => &H264_LEVELS,
        Codec::H265 => &H265_LEVELS,
    };
    table.iter().position(|l| *l == level).map_or(0, |b| 1 << b)
}

/// The H.264 profiles of the WFD bitmaps: CBP (bit 0) and CHP/RHP (bit 1). For H.265 bit 0 is Main.
pub const CBP: u8 = 1;
pub const CHP: u8 = 2;

impl Format {
    fn modes(&self) -> impl Iterator<Item = Mode> + '_ {
        let on =
            |bits: u64, t: &'static [Mode]| t.iter().filter(move |md| bits & (1 << md.bit) != 0);
        on(self.cea, &CEA)
            .chain(on(self.vesa, &VESA))
            .chain(on(self.hh, &HH))
            .copied()
    }
}

/// What we can send: the codecs this computer encodes, the biggest picture we want, at our frame rate.
#[derive(Clone, Debug)]
pub struct Ours {
    pub codecs: Vec<Codec>,
    pub max: (u32, u32),
    /// The capture's frame rate: only modes at it are taken (a 30 Hz mode would get twice its frames).
    pub fps: u32,
    /// Prefer CBP even where the sink takes CHP (a quirk of the sink, or of this GPU).
    pub baseline_only: bool,
}

/// The format chosen for the session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub codec: Codec,
    /// One profile bit.
    pub profile: u8,
    /// The level used, as a level number (42 is 4.2).
    pub level: u8,
    pub mode: Mode,
    /// Said in `wfd2_video_formats` (the sink's R2 tuple was used).
    pub r2: bool,
}

impl Choice {
    /// The value for M4: R1 `wfd_video_formats` or R2 `wfd2_video_formats`, one tuple with one mode bit.
    pub fn m4(&self) -> String {
        let bit = 1u64 << self.mode.bit;
        let (cea, vesa, hh) = match self.mode.table {
            Cea => (bit, 0, 0),
            Vesa => (0, bit, 0),
            Hh => (0, 0, bit),
        };
        let level = level_bit(self.codec, self.level);
        if self.r2 {
            let codec = match self.codec {
                Codec::H264 => 1,
                Codec::H265 => 2,
            };
            format!(
                "00 {codec:02x} {:02x} {level:04x} {cea:012x} {vesa:012x} {hh:012x} 00 0000 0000 00 00",
                self.profile
            )
        } else {
            format!(
                "00 00 {:02x} {level:02x} {cea:08x} {vesa:08x} {hh:08x} 00 0000 0000 00 none none",
                self.profile
            )
        }
    }
}

/// The best format both sides have: progressive, at our frame rate (60: a sink buffers frames, not time, so more
/// frames is less delay), the most pixels up to `ours.max`; H.265 only where it gives a bigger picture than H.264
/// does (the 4K sinks), CHP before CBP for the same picture.
pub fn choose(r1: Option<&VideoFormats>, r2: Option<&VideoFormats>, ours: &Ours) -> Option<Choice> {
    let mut best: Option<(u64, u32, u8, Choice)> = None;
    for vf in [r1, r2].into_iter().flatten() {
        for f in &vf.formats {
            if !ours.codecs.contains(&f.codec) {
                continue;
            }
            let Some(max_level) = level_of(f.codec, f.level) else {
                continue;
            };
            // CHP where a tuple of its own offers it; CBP otherwise. A tuple with both bits (a Roku's, against the
            // spec's one bit) gets CBP, which is what such sinks have been seen to take (rokast).
            let profile = if f.codec == Codec::H264 && f.profiles == CHP && !ours.baseline_only {
                CHP
            } else if f.profiles & CBP != 0 {
                CBP
            } else {
                continue;
            };
            for mode in f.modes() {
                if mode.interlaced
                    || mode.fps != ours.fps
                    || mode.width > ours.max.0
                    || mode.height > ours.max.1
                {
                    continue;
                }
                let level = needed_level(f.codec, &mode);
                if level > max_level {
                    continue;
                }
                let pixels = mode.width as u64 * mode.height as u64;
                // Ties: H.264 first (every sink decodes it best), then the higher profile.
                let pref = (f.codec == Codec::H264) as u8 * 2 + (profile == CHP) as u8;
                let key = (pixels, mode.fps, pref);
                if best.as_ref().is_none_or(|b| key > (b.0, b.1, b.2)) {
                    best = Some((
                        pixels,
                        mode.fps,
                        pref,
                        Choice {
                            codec: f.codec,
                            profile,
                            level,
                            mode,
                            r2: vf.r2,
                        },
                    ));
                }
            }
        }
    }
    best.map(|b| b.3)
}

// ---------- audio ----------

/// One tuple of `wfd_audio_codecs`: `LPCM 00000003 00`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Audio {
    pub format: String,
    pub modes: u32,
    pub latency: u8,
}

pub fn audio_codecs(s: &str) -> Vec<Audio> {
    s.split(',')
        .filter_map(|t| {
            let f: Vec<&str> = t.split_whitespace().collect();
            (f.len() == 3).then_some(())?;
            Some(Audio {
                format: f[0].to_ascii_uppercase(),
                modes: hex(f[1])?,
                latency: hex(f[2])?,
            })
        })
        .collect()
}

/// LPCM 48 kHz, 16 bit, stereo: mode bit 1 of Table 43, the format every sink must play.
pub const LPCM_48K: &str = "LPCM 00000002 00";
/// What M4 names when we send no sound: Samsung ends the session after SETUP when M4 names no codec at all.
pub const NO_SOUND: &str = "AAC 00000001 00";

/// Whether the sink plays our sound: LPCM at 48 kHz (we make no AAC).
pub fn plays_lpcm(list: &[Audio]) -> bool {
    list.iter().any(|a| a.format == "LPCM" && a.modes & 2 != 0)
}

// ---------- the rest of M3 ----------

/// The first RTP port of `wfd_client_rtp_ports` (`RTP/AVP/UDP;unicast 19000 0 mode=play`); None for TCP or a
/// missing port.
pub fn rtp_port(s: &str) -> Option<u16> {
    let mut it = s.split_whitespace();
    let profile = it.next()?;
    if !profile.to_ascii_uppercase().starts_with("RTP/AVP/UDP") {
        return None;
    }
    it.next()?.parse().ok().filter(|p| *p != 0)
}

/// `wfd_uibc_capability`: the categories the sink would send input in ("GENERIC", "HIDC"); empty for "none".
pub fn uibc_categories(s: &str) -> Vec<String> {
    s.split(';')
        .find_map(|p| p.trim().strip_prefix("input_category_list="))
        .map(|l| {
            l.split(',')
                .map(|c| c.trim().to_string())
                .filter(|c| !c.is_empty() && c != "none")
                .collect()
        })
        .unwrap_or_default()
}

/// `wfd_content_protection`: whether the sink has HDCP at all ("HDCP2.1 port=9999") — we send none either way.
pub fn has_hdcp(s: &str) -> bool {
    s.trim().to_ascii_uppercase().starts_with("HDCP")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_goes_out_and_comes_back_the_same() {
        let m = Message::request("SET_PARAMETER", "rtsp://localhost/wfd1.0")
            .header("CSeq", "3")
            .body("wfd_trigger_method: SETUP\r\n");
        let mut d = Decoder::default();
        let bytes = m.to_bytes();
        // In two pieces, as TCP may hand them.
        d.feed(&bytes[..10]);
        assert_eq!(d.next().unwrap(), None);
        d.feed(&bytes[10..]);
        let back = d.next().unwrap().unwrap();
        assert_eq!(back.method(), Some("SET_PARAMETER"));
        assert_eq!(back.cseq(), Some(3));
        assert_eq!(back.body, "wfd_trigger_method: SETUP\r\n");
        assert_eq!(back.get("content-length"), Some("27"));
        assert_eq!(d.next().unwrap(), None);
    }

    #[test]
    fn sinks_that_end_lines_with_a_bare_lf_are_read() {
        let mut d = Decoder::default();
        d.feed(b"RTSP/1.0 200 OK\nCseq: 1\nPublic: org.wfa.wfd1.0, GET_PARAMETER, SET_PARAMETER\n\nOPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n");
        let a = d.next().unwrap().unwrap();
        assert_eq!((a.code(), a.cseq()), (Some(200), Some(1)));
        let b = d.next().unwrap().unwrap();
        assert_eq!(b.method(), Some("OPTIONS"));
        assert!(d.next().unwrap().is_none());
        let mut bad = Decoder::default();
        bad.feed(b"HTTP/1.1 200 OK\r\n\r\n");
        assert!(bad.next().is_err());
    }

    #[test]
    fn a_session_header_gives_its_id_without_the_timeout() {
        let m = Message::response(200, "OK").header("Session", "6B8B4567;timeout=30");
        assert_eq!(m.session(), Some("6B8B4567"));
    }

    #[test]
    fn the_vesa_and_hh_tables_are_what_the_spec_lists() {
        assert_eq!(VESA[13].to_string(), "1366x768p60");
        assert_eq!(VESA[28].to_string(), "1920x1200p30");
        assert_eq!(HH[9].to_string(), "960x540p60");
        assert_eq!(CEA[8].to_string(), "1920x1080p60");
        assert_eq!(CEA[21].to_string(), "3840x2160p60");
    }

    #[test]
    fn levels_follow_the_picture() {
        let at = |w, h, fps| m(Cea, 0, w, h, fps, false);
        assert_eq!(needed_level(Codec::H264, &at(1920, 1080, 60)), 42);
        assert_eq!(needed_level(Codec::H264, &at(1920, 1080, 30)), 40);
        assert_eq!(needed_level(Codec::H264, &at(1280, 720, 60)), 32);
        assert_eq!(needed_level(Codec::H264, &at(3840, 2160, 30)), 51);
        assert_eq!(needed_level(Codec::H265, &at(3840, 2160, 60)), 51);
        assert_eq!(needed_level(Codec::H265, &at(1920, 1080, 60)), 41);
    }
}
