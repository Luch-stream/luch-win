//! A file the TV cannot play as it is, converted as the TV asks for it (PROTOCOL.md 4b, "What the TV cannot play"):
//! conv.c reads what is in it and makes the pieces of an HLS playlist of fMP4; luch_proto::convert decides how far to
//! go. A `Job` makes pieces on a thread of its own, the one asked for first, and a few ahead of where the TV plays, so
//! seeking anywhere costs one piece; cast.rs serves the playlist, the init piece and the pieces.
//!
//! luchd's conv.rs and conv.c (luch-linux), as they are but for the encoders: Media Foundation's (the graphics
//! driver's hardware H.264, HEVC and AV1) here, and no H.264 on the processor (LGPL: no libx264).

use std::{
    collections::HashMap,
    ffi::{c_char, c_int, CStr, CString},
    path::Path,
    sync::{
        atomic::{AtomicI32, Ordering},
        Arc, Condvar, Mutex,
    },
    time::{Duration, Instant},
};

use luch_proto::convert::{
    self, Encoders, Plan, Probe, SoundTrack, SubTrack, VideoTrack, Way, AC3, HLS,
};
use luch_proto::session::{AV1, AVC, HEVC};
use serde_json::{json, Value};

/// The playlist's MIME type.
pub const HLS_MIME: &str = HLS;
/// A piece's length: re-encoded pictures are cut exactly there; copied ones at the first keyframe past it.
pub const PIECE_S: f64 = 4.0;
/// Pieces made ahead of the one the TV asked for last.
const AHEAD: usize = 4;
/// Pieces kept in memory at most (about a minute behind and ahead); older ones are made again if asked.
const KEEP: usize = 30;
/// Bytes of pieces kept in memory at most.
const KEEP_BYTES: usize = 256 << 20;
/// How long a request for a piece waits for it.
pub const WAIT: Duration = Duration::from_secs(60);
const MAX_TRACKS: usize = 16;
/// conv.h's LUCH_MAX_SUBS: the subtitle tracks LuchProbe has room for (the same size here, or C writes past it).
const MAX_SUBS: usize = 48;
/// Seconds every output time is moved on by (conv.h's LUCH_CONV_SHIFT).
#[cfg(test)]
const LUCH_SHIFT: f64 = 10.0;

#[repr(C)]
struct CTrack {
    codec: [c_char; 48],
    ch: c_int,
    index: c_int,
    lang: [c_char; 8],
    title: [c_char; 128],
}

#[repr(C)]
struct CSub {
    codec: [c_char; 48],
    index: c_int,
    lang: [c_char; 8],
    title: [c_char; 128],
    def: c_int,
    forced: c_int,
}

#[repr(C)]
struct CProbe {
    container: [c_char; 48],
    dur: f64,
    vindex: c_int,
    vcodec: [c_char; 48],
    vprofile: [c_char; 16],
    bits: c_int,
    w: c_int,
    h: c_int,
    fps: f64,
    hdr: [c_char; 8],
    na: c_int,
    a: [CTrack; MAX_TRACKS],
    ns: c_int,
    s: [CSub; MAX_SUBS],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CCfg {
    venc: [c_char; 32],
    device: [c_char; 64],
    w: c_int,
    h: c_int,
    bits: c_int,
    kbps: c_int,
    fps: f64,
    aenc: [c_char; 16],
    ch: c_int,
    akbps: c_int,
    audio: c_int,
    seg: f64,
    tol: f64,
    novideo: c_int,
    burn: c_int,
}

#[repr(C)]
struct CConv {
    _p: [u8; 0],
}

#[repr(C)]
struct CReader {
    open: extern "C" fn(*const c_char) -> *mut std::ffi::c_void,
    read: extern "C" fn(*mut std::ffi::c_void, *mut u8, c_int) -> c_int,
    seek: extern "C" fn(*mut std::ffi::c_void, i64, c_int) -> i64,
    close: extern "C" fn(*mut std::ffi::c_void),
}

extern "C" {
    fn luch_conv_set_reader(r: *const CReader);
    fn luch_conv_probe(path: *const c_char, out: *mut CProbe, err: *mut c_char, en: usize)
        -> c_int;
    fn luch_conv_keys(
        path: *const c_char,
        out: *mut f64,
        max: c_int,
        err: *mut c_char,
        en: usize,
    ) -> c_int;
    fn luch_conv_open(
        path: *const c_char,
        cfg: *const CCfg,
        err: *mut c_char,
        en: usize,
    ) -> *mut CConv;
    fn luch_conv_init(c: *mut CConv, data: *mut *const u8, len: *mut usize) -> c_int;
    fn luch_conv_seek(c: *mut CConv, start: f64, err: *mut c_char, en: usize) -> c_int;
    fn luch_conv_piece(
        c: *mut CConv,
        end: f64,
        data: *mut *const u8,
        len: *mut usize,
        err: *mut c_char,
        en: usize,
    ) -> c_int;
    fn luch_conv_close(c: *mut CConv);
    #[allow(clippy::too_many_arguments)]
    fn luch_conv_vtt(
        path: *const c_char,
        index: *const c_int,
        n: c_int,
        stop: *const c_int,
        out: *mut *mut c_char,
        len: *mut usize,
        err: *mut c_char,
        en: usize,
    ) -> c_int;
    fn luch_conv_free(p: *mut std::ffi::c_void);
    #[cfg(test)]
    fn luch_conv_struct_size(which: c_int) -> usize;
    #[cfg(test)]
    fn luch_conv_blend_test(fmt: c_int, trc: c_int, out: *mut c_int);
    fn luch_conv_has_encoder(name: *const c_char) -> c_int;
    fn luch_conv_encoder_opens(name: *const c_char, device: *const c_char, bits: c_int) -> c_int;
    fn luch_conv_tonemap_px(trc: c_int, peak_nits: f64, px: *mut u16);
    #[cfg(test)]
    fn luch_conv_threads(n: c_int);
}

fn text(b: &[c_char]) -> String {
    // SAFETY: the C side writes NUL-terminated strings into these arrays (snprintf).
    unsafe { CStr::from_ptr(b.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

fn put(dst: &mut [c_char], s: &str) {
    let n = dst.len() - 1;
    for (d, b) in dst.iter_mut().zip(s.bytes().take(n)) {
        *d = b as c_char;
    }
}

fn c_path(p: &Path) -> Result<CString, String> {
    link::ready();
    CString::new(p.as_os_str().as_encoded_bytes()).map_err(|_| "a path with a NUL".to_string())
}

/// What is in a file, and each sound track's stream index in it.
#[derive(Debug, Clone)]
pub struct Probed {
    pub probe: Probe,
    pub streams: Vec<i32>,
    /// Each sound track's language and title as the file tags them (empty when not).
    pub names: Vec<(String, String)>,
    /// Each subtitle track's stream index in it.
    pub sub_streams: Vec<i32>,
}

pub fn probe(path: &Path) -> Result<Probed, String> {
    let p = c_path(path)?;
    // SAFETY: CProbe is plain data; zeroes are a valid start for it.
    let mut out: CProbe = unsafe { std::mem::zeroed() };
    let mut err = [0 as c_char; 256];
    // SAFETY: valid pointers and lengths; the C side only writes within them.
    if unsafe { luch_conv_probe(p.as_ptr(), &mut out, err.as_mut_ptr(), err.len()) } < 0 {
        return Err(text(&err));
    }
    let n = (out.na.max(0) as usize).min(MAX_TRACKS);
    let ns = (out.ns.max(0) as usize).min(MAX_SUBS);
    let v = (out.vindex >= 0).then(|| VideoTrack {
        codec: text(&out.vcodec),
        profile: text(&out.vprofile),
        bits: out.bits.max(8) as u32,
        w: out.w.max(0) as u32,
        h: out.h.max(0) as u32,
        fps: out.fps,
        hdr: text(&out.hdr),
    });
    Ok(Probed {
        probe: Probe {
            container: text(&out.container),
            dur: out.dur,
            v,
            a: out.a[..n]
                .iter()
                .map(|t| SoundTrack {
                    codec: text(&t.codec),
                    ch: t.ch.max(0) as u32,
                })
                .collect(),
            s: out.s[..ns]
                .iter()
                .map(|t| SubTrack {
                    codec: text(&t.codec),
                    lang: text(&t.lang),
                    title: text(&t.title),
                    default: t.def != 0,
                    forced: t.forced != 0,
                })
                .collect(),
        },
        streams: out.a[..n].iter().map(|t| t.index).collect(),
        sub_streams: out.s[..ns].iter().map(|t| t.index).collect(),
        names: out.a[..n]
            .iter()
            .map(|t| (text(&t.lang), text(&t.title)))
            .collect(),
    })
}

/// The text subtitle tracks of streams `index`, each as one WebVTT file whose cues line up with the pieces' times,
/// read in one pass over the file; `stop` set ends it early (an error).
pub fn vtts(path: &Path, index: &[i32], stop: &AtomicI32) -> Result<Vec<Vec<u8>>, String> {
    let p = c_path(path)?;
    let n = index.len();
    let mut out: Vec<*mut c_char> = vec![std::ptr::null_mut(); n];
    let mut len = vec![0usize; n];
    let mut err = [0 as c_char; 256];
    // SAFETY: valid pointers and lengths (n of each); `stop` is an i32 read by the C side between packets; what it
    // hands back is copied, then let go of by it.
    let r = unsafe {
        luch_conv_vtt(
            p.as_ptr(),
            index.as_ptr(),
            n as c_int,
            stop.as_ptr(),
            out.as_mut_ptr(),
            len.as_mut_ptr(),
            err.as_mut_ptr(),
            err.len(),
        )
    };
    if r < 0 {
        return Err(text(&err));
    }
    Ok(out
        .into_iter()
        .zip(len)
        .map(|(o, l)| {
            // A picture track that came out as no file.
            if o.is_null() {
                return Vec::new();
            }
            // SAFETY: `l` bytes at `o`, made by luch_conv_vtt.
            let v = unsafe { std::slice::from_raw_parts(o as *const u8, l) }.to_vec();
            unsafe { luch_conv_free(o.cast()) };
            v
        })
        .collect())
}

/// The video's keyframe times, seconds.
pub fn keys(path: &Path) -> Result<Vec<f64>, String> {
    let p = c_path(path)?;
    let mut out = vec![0f64; 200_000];
    let mut err = [0 as c_char; 256];
    // SAFETY: as in probe.
    let n = unsafe {
        luch_conv_keys(
            p.as_ptr(),
            out.as_mut_ptr(),
            out.len() as c_int,
            err.as_mut_ptr(),
            err.len(),
        )
    };
    if n < 0 {
        return Err(text(&err));
    }
    out.truncate(n as usize);
    Ok(out)
}

/// The tone map of one 16-bit BT.2020 RGB pixel coded in PQ (`trc` 16) or HLG (18) to 16-bit BT.709 SDR, for a
/// picture whose peak is `peak_nits` (for tests and the parity runner's driver, spec/convert.json's `tonemap`).
pub fn tonemap_px(trc: i32, peak_nits: f64, px: [u16; 3]) -> [u16; 3] {
    let mut px = px;
    // SAFETY: three u16s, written in place.
    unsafe { luch_conv_tonemap_px(trc, peak_nits, px.as_mut_ptr()) };
    px
}

pub fn has_encoder(name: &str) -> bool {
    let n = CString::new(name).unwrap_or_default();
    // SAFETY: a valid C string.
    unsafe { luch_conv_has_encoder(n.as_ptr()) == 1 }
}

/// Whether the encoder `name` opens on this PC for `bits` (8, or 10: HDR kept): Media Foundation's are built in
/// whether or not the graphics driver has one behind them. Opened and let go on a thread of its own, COM held
/// meanwhile (see `Com`).
pub fn encoder_opens(name: &str, bits: u32) -> bool {
    let n = CString::new(name).unwrap_or_default();
    // On a thread of its own, in COM's multithreaded apartment whatever the caller's apartment is.
    std::thread::spawn(move || {
        let _com = Com::here();
        // SAFETY: valid C strings.
        unsafe { luch_conv_encoder_opens(n.as_ptr(), c"".as_ptr(), bits as c_int) == 1 }
    })
    .join()
    .unwrap_or(false)
}

/// COM (multithreaded) held by a thread that opens or closes a converter: Media Foundation's encoders take it as they
/// open and let it go as they close, so the converter is opened, reopened (each seek) and closed on one thread, its
/// worker, which holds COM of its own throughout.
struct Com(bool);

impl Com {
    fn here() -> Com {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        // SAFETY: paired with CoUninitialize in Drop, on this thread, when it took.
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: this thread's own CoInitializeEx above.
            unsafe { windows::Win32::System::Com::CoUninitialize() }
        }
    }
}

/// Where the pieces start: every PIECE_S seconds for a re-encoded picture (cut there exactly), else at the first
/// keyframe at least PIECE_S after the last start (a copied picture can only be cut at its keyframes). Also the
/// tolerance conv.c cuts a copied picture with: half the closest keyframes' distance, at most a quarter second.
pub fn starts(dur: f64, keys: Option<&[f64]>) -> (Vec<f64>, f64) {
    let mut out = vec![0.0];
    match keys {
        Some(k) if k.len() > 1 => {
            for t in k {
                if *t - out[out.len() - 1] >= PIECE_S - 1e-6 {
                    out.push(*t);
                }
            }
            let gap = k
                .windows(2)
                .map(|w| w[1] - w[0])
                .fold(f64::INFINITY, f64::min);
            (out, (gap / 2.0).clamp(0.001, 0.25))
        }
        _ => {
            let mut t = PIECE_S;
            while t < dur - 0.5 {
                out.push(t);
                t += PIECE_S;
            }
            (out, 0.25)
        }
    }
}

/// The VOD playlist of pieces starting at `starts`, the last one ending at `dur`.
pub fn playlist(starts: &[f64], dur: f64) -> String {
    let lens: Vec<f64> = starts
        .iter()
        .enumerate()
        .map(|(i, s)| starts.get(i + 1).copied().unwrap_or(dur.max(*s + 0.1)) - s)
        .collect();
    let target = lens.iter().fold(1.0f64, |a, b| a.max(*b)).ceil() as u32;
    let mut s = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{target}\n#EXT-X-PLAYLIST-TYPE:VOD\n\
         #EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-MAP:URI=\"init.mp4\"\n"
    );
    for (i, l) in lens.iter().enumerate() {
        s.push_str(&format!("#EXTINF:{l:.3},\n{i}.m4s\n"));
    }
    s.push_str("#EXT-X-ENDLIST\n");
    s
}

/// The encoders a plan's codecs are made with on this machine.
#[derive(Debug, Clone, Default)]
pub struct Tools {
    /// Per video MIME type, its hardware encoder's FFmpeg name.
    pub hw: Vec<(&'static str, &'static str)>,
    /// H.264 on the processor: OpenH264 (SOFT_H264) where it opens.
    pub soft: Option<&'static str>,
    /// No device to name: Media Foundation finds the adapter itself.
    pub device: String,
    /// The video MIME types of `hw` that also encode in 10 bits (HDR kept for a screen that shows it).
    pub ten_bit: Vec<&'static str>,
}

/// H.264 on the processor: OpenH264 (BSD-2), built into luch-win's FFmpeg (ffmpeg/build.sh).
pub const SOFT_H264: &str = "libopenh264";

impl Tools {
    /// Media Foundation's hardware encoders that open on this PC (the graphics driver has one behind it), the best
    /// codec first, and OpenH264 for H.264 on the processor where none of them opens (a PC without a GPU's encoder, a
    /// Windows Server without its media features); `prepare` still leaves one that will not open for a file for the
    /// next.
    pub fn here() -> Tools {
        Tools {
            hw: [(AV1, "av1_mf"), (HEVC, "hevc_mf"), (AVC, "h264_mf")]
                .into_iter()
                .filter(|(_, n)| encoder_opens(n, 8))
                .collect(),
            soft: Some(SOFT_H264).filter(|n| encoder_opens(n, 8)),
            device: String::new(),
            // FFmpeg's Media Foundation encoders take 8-bit pictures only (NV12): none in 10 bits yet.
            ten_bit: Vec::new(),
        }
    }

    fn mimes(&self) -> Vec<&'static str> {
        self.hw.iter().map(|(m, _)| *m).collect()
    }

    fn name(&self, mime: &str) -> Option<&'static str> {
        self.hw
            .iter()
            .find(|(m, _)| *m == mime)
            .map(|(_, n)| *n)
            .or(if mime == AVC { self.soft } else { None })
    }
}

/// The answer to a request for `what` (the path after the playlist's token): status, type and body. A HEAD makes
/// nothing; a piece out of range, or one past the source's real end with nothing in it, is not there.
pub fn answer(job: &Job, what: &str, head: bool) -> (u16, &'static str, Arc<Vec<u8>>) {
    let none = || (404, "", Arc::new(Vec::new()));
    // A text subtitle track's rendition (`s<k>/`): its playlist, or its one WebVTT piece made first.
    if let Some((part, rest)) = what.split_once('/').filter(|(p, _)| p.starts_with('s')) {
        // Asking what it is makes nothing.
        let found = if head && rest == "0.vtt" {
            job.sub_file(part, "index.m3u8")
                .map(|r| r.map(|_| (Arc::new(Vec::new()), false)))
        } else {
            job.sub_file(part, rest)
        };
        return match found {
            Some(Ok((body, list))) => (
                200,
                if list {
                    HLS_MIME
                } else {
                    "text/vtt; charset=utf-8"
                },
                if head { Arc::new(Vec::new()) } else { body },
            ),
            Some(Err(e)) => {
                eprintln!("[luch-win] conversion: {what}: {e}");
                (503, "", Arc::new(Vec::new()))
            }
            None => none(),
        };
    }
    // A picture subtitle track's Matroska file (`p<k>.mks`), read first if need be; asking what it is makes nothing.
    if what.starts_with('p') && what.ends_with(".mks") {
        return match job.pic_file(what, !head) {
            Some(Ok(body)) => (200, "video/x-matroska", body),
            Some(Err(e)) => {
                eprintln!("[luch-win] conversion: {what}: {e}");
                (503, "", Arc::new(Vec::new()))
            }
            None => none(),
        };
    }
    // A part of it (a film of several sound tracks: `v/` the picture alone, `a<k>/` a track): that part's job.
    if let Some((part, rest)) = what.split_once('/') {
        return match job.part(part) {
            Some(Ok(p)) => answer(&p, rest, head),
            Some(Err(e)) => {
                eprintln!("[luch-win] conversion: {what}: {e}");
                (503, "", Arc::new(Vec::new()))
            }
            None => none(),
        };
    }
    if what == "index.m3u8" {
        return (200, HLS_MIME, Arc::new(job.playlist().into_bytes()));
    }
    if what == "master.m3u8" || what == "subs.m3u8" {
        if head {
            return (200, HLS_MIME, Arc::new(Vec::new()));
        }
        // Its codecs are read from the init piece, made first. subs.m3u8 (a Luch receiver's, Job::entry): the sound
        // chosen, in index.m3u8; master.m3u8: each a rendition.
        return match job.master(WAIT, what == "subs.m3u8") {
            Ok(m) => (200, HLS_MIME, Arc::new(m.into_bytes())),
            Err(e) => {
                eprintln!("[luch-win] conversion: {what}: {e}");
                (503, "", Arc::new(Vec::new()))
            }
        };
    }
    let piece = what
        .strip_suffix(".m4s")
        .and_then(|n| n.parse::<usize>().ok());
    let init = what == "init.mp4";
    let mime = if init {
        "video/mp4"
    } else {
        "video/iso.segment"
    };
    if !init && piece.is_none_or(|i| i >= job.pieces()) {
        return none();
    }
    if head {
        return (200, mime, Arc::new(Vec::new()));
    }
    match piece.map_or_else(|| job.init(WAIT), |i| job.piece(i, WAIT)) {
        Ok(b) if b.is_empty() => none(),
        Ok(b) => (200, mime, b),
        Err(e) => {
            eprintln!("[luch-win] conversion: {what}: {e}");
            (503, "", Arc::new(Vec::new()))
        }
    }
}

/// What a `media` message's `src` says of a conversion: the playlist, its codec and size.
pub fn src(url: &str, probed: &Probed, plan: &Plan) -> Value {
    let mut s = json!({"url": url, "mime": HLS});
    let v = plan
        .video
        .as_ref()
        .map(|v| (v.codec.clone(), v.w, v.h, v.fps));
    let v = v.or(probed
        .probe
        .v
        .as_ref()
        .map(|v| (v.codec.clone(), v.w, v.h, v.fps)));
    if let Some((codec, w, h, fps)) = v {
        s["codec"] = json!(codec
            .trim_start_matches("video/")
            .replace("av01", "av1")
            .replace("x-vnd.on2.", ""));
        s["w"] = json!(w);
        s["h"] = json!(h);
        if fps > 0.0 {
            s["fps"] = json!((fps * 1000.0).round() / 1000.0);
        }
    }
    s
}

/// The picture subtitle tracks sent beside a conversion, as media's `subs` names them (PROTOCOL.md 4b): `p<k>.mks`
/// at `url` of its name, the track's format, language and name as a rendition's, the one shown first `default`, and
/// the file's forced mark. luchd's.
pub fn pic_subs(url: impl Fn(&str) -> String, probed: &Probed, plan: &Plan) -> Vec<Value> {
    let shown = convert::shown_sub(&probed.probe);
    plan.pics
        .iter()
        .filter_map(|k| {
            let s = probed.probe.s.get(*k)?;
            let name = format!("p{k}.mks");
            Some(
                json!({"id": format!("p{k}"), "url": url(&name), "mime": s.codec, "lang": s.lang,
                        "label": convert::sub_name(&s.title, &s.lang, k + 1),
                        "default": shown == Some(*k), "forced": s.forced}),
            )
        })
        .collect()
}

/// The peak rate a conversion of `path` is told at in a master playlist: what it is re-encoded at, else the file's
/// own mean rate with room for its peaks (half as much again). luchd's conv::bandwidth.
fn bandwidth(path: &Path, probed: &Probed, plan: &Plan) -> u64 {
    let sound = plan.sound.as_ref().map_or(192, |s| s.kbps.max(96)) as u64 * 1000;
    if let Some(v) = &plan.video {
        return v.kbps as u64 * 1000 + sound;
    }
    let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let dur = probed.probe.dur;
    if dur > 0.0 && bytes > 0 {
        (bytes as f64 * 8.0 / dur * 1.5) as u64
    } else {
        8_000_000
    }
}

/// A file's conversion, made piece by piece on its own thread as the TV asks.
pub struct Job {
    shared: Arc<(Mutex<State>, Condvar)>,
    starts: Vec<f64>,
    tol: f64,
    dur: f64,
    /// Its other parts when the file has several sound tracks (`part`).
    alts: Option<Alts>,
    /// Its text subtitle tracks, offered beside it (PROTOCOL.md 4b); only the whole has them, not its parts.
    texts: Option<Texts>,
    /// Its peak rate in bits a second and its picture's size, as a master playlist says them.
    bandwidth: u64,
    size: Option<(u32, u32)>,
    /// Made pieces and bytes, for the log and tests.
    pub plan: Plan,
}

#[derive(Default)]
struct State {
    init: Option<Arc<Vec<u8>>>,
    pieces: HashMap<usize, Arc<Vec<u8>>>,
    asked: Option<usize>,
    failed: Option<String>,
    stop: bool,
}

impl std::fmt::Debug for Job {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Job({:?}, {} pieces)", self.plan.way, self.starts.len())
    }
}

impl PartialEq for Job {
    fn eq(&self, o: &Job) -> bool {
        std::ptr::eq(self, o)
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.shared.0.lock().unwrap().stop = true;
        self.shared.1.notify_all();
    }
}

struct Conv(*mut CConv);
// SAFETY: the converter is used by one thread at a time (the job's), never shared.
unsafe impl Send for Conv {}
impl Drop for Conv {
    fn drop(&mut self) {
        // SAFETY: opened by luch_conv_open, closed once.
        unsafe { luch_conv_close(self.0) }
    }
}

/// What a job's renditions are made from, when the file has more than one sound track: every one to choose from in
/// the master playlist (EXT-X-MEDIA), each its own job, made when first asked for (PROTOCOL.md 4b).
struct Alts {
    path: std::path::PathBuf,
    probed: Probed,
    plan: Plan,
    tools: Tools,
    /// Each track's sound as the plan would convert it with that track chosen.
    sounds: Vec<Option<convert::SoundOut>>,
    /// The track played unless another is chosen.
    default: usize,
    made: Mutex<HashMap<String, Arc<Job>>>,
}

/// A subtitle rendition's file and whether it is its playlist.
pub type SubFile = Result<(Arc<Vec<u8>>, bool), String>;

/// A conversion's text subtitle tracks, each an HLS subtitle rendition of one WebVTT piece. All are read in one pass
/// over the file, begun with the conversion (a Matroska file is read through to find them); a request waits for it.
struct Texts {
    path: std::path::PathBuf,
    /// The file's subtitle tracks, and each one's stream index.
    subs: Vec<SubTrack>,
    streams: Vec<i32>,
    /// Those offered (the plan's `subs`), and the one shown first.
    offered: Vec<usize>,
    /// The picture tracks sent beside (the plan's `pics`): each a Matroska file of it alone, read in the same pass.
    pics: Vec<usize>,
    shown: Option<usize>,
    made: Arc<(Mutex<TextsMade>, Condvar)>,
    /// Set when the conversion ends: the read stops.
    stop: Arc<AtomicI32>,
}

/// Each offered track's WebVTT (by its place among the file's subtitle tracks), or why the read failed.
type Vtts = Result<HashMap<usize, Arc<Vec<u8>>>, String>;

#[derive(Default)]
struct TextsMade {
    /// What the last read gave (one that failed is read again when next asked for).
    vtt: Option<Vtts>,
    reading: bool,
}

impl Texts {
    /// Reads every offered track on a thread of its own, unless that is under way.
    fn read(&self) {
        let (m, cv) = &*self.made;
        let mut st = m.lock().unwrap();
        if st.reading || matches!(st.vtt, Some(Ok(_))) {
            return;
        }
        st.reading = true;
        st.vtt = None;
        drop(st);
        let (path, made, stop) = (self.path.clone(), self.made.clone(), self.stop.clone());
        let ks: Vec<usize> = self.offered.iter().chain(&self.pics).copied().collect();
        let index: Vec<i32> = ks
            .iter()
            .map(|k| self.streams.get(*k).copied().unwrap_or(-1))
            .collect();
        let spawned = std::thread::Builder::new()
            .name("luch-vtt".into())
            .spawn(move || {
                let r = vtts(&path, &index, &stop)
                    .map(|v| ks.into_iter().zip(v.into_iter().map(Arc::new)).collect());
                if let Err(e) = &r {
                    eprintln!("[luchd] conversion: subtitles: {e}");
                }
                let (m, cv) = &*made;
                let mut st = m.lock().unwrap();
                st.vtt = Some(r);
                st.reading = false;
                cv.notify_all();
            });
        if let Err(e) = spawned {
            let mut st = m.lock().unwrap();
            st.vtt = Some(Err(e.to_string()));
            st.reading = false;
            cv.notify_all();
        }
    }

    /// Track `k`'s WebVTT, waiting up to `wait` for the read (begun again if the last one failed).
    fn vtt(&self, k: usize, wait: Duration) -> Result<Arc<Vec<u8>>, String> {
        if matches!(self.made.0.lock().unwrap().vtt, Some(Err(_))) {
            self.read();
        }
        let (m, cv) = &*self.made;
        let until = Instant::now() + wait;
        let mut st = m.lock().unwrap();
        loop {
            match &st.vtt {
                Some(Ok(v)) => {
                    return v
                        .get(&k)
                        .cloned()
                        .ok_or_else(|| "no such subtitle track".into())
                }
                Some(Err(e)) if !st.reading => return Err(e.clone()),
                _ => {}
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("the subtitles took too long to read".into());
            }
            st = cv.wait_timeout(st, left).unwrap().0;
        }
    }
}

impl Drop for Texts {
    fn drop(&mut self) {
        self.stop.store(1, Ordering::Relaxed);
    }
}

impl Job {
    /// Opens the conversion (an encoder that will not open fails here, before the TV is told of it) and starts its
    /// thread.
    pub fn start(
        path: &Path,
        probed: &Probed,
        plan: Plan,
        track: usize,
        welcome: &Value,
        tools: &Tools,
    ) -> Result<Arc<Job>, String> {
        Job::open(
            path,
            probed,
            plan,
            Some(track),
            false,
            tools,
            None,
            Some(welcome),
        )
    }

    /// `start` for a part of it: `audio` the sound track (None: none), `novideo` without the picture, `at` the pieces'
    /// starts and tolerance when they must be another job's (a rendition's pieces line up with the picture's).
    #[allow(clippy::too_many_arguments)]
    fn open(
        path: &Path,
        probed: &Probed,
        plan: Plan,
        audio: Option<usize>,
        novideo: bool,
        tools: &Tools,
        at: Option<(Vec<f64>, f64)>,
        // The receiver's welcome: given, a file of several sound tracks offers each (`part`).
        welcome: Option<&Value>,
    ) -> Result<Arc<Job>, String> {
        let mut cfg: CCfg = CCfg {
            venc: [0; 32],
            device: [0; 64],
            w: 0,
            h: 0,
            bits: 8,
            kbps: 0,
            fps: 0.0,
            aenc: [0; 16],
            ch: 2,
            akbps: 192,
            audio: audio
                .and_then(|t| probed.streams.get(t).or(probed.streams.first()))
                .copied()
                .unwrap_or(-1),
            seg: PIECE_S,
            tol: 0.25,
            novideo: novideo as c_int,
            // The picture subtitle track burnt into a picture made here (not into the sound alone).
            burn: plan
                .burn
                .filter(|_| !novideo)
                .and_then(|k| probed.sub_streams.get(k))
                .copied()
                .unwrap_or(-1),
        };
        if let (Some(v), false) = (&plan.video, novideo) {
            let name = tools
                .name(&v.codec)
                .ok_or_else(|| format!("no encoder for {}", v.codec))?;
            put(&mut cfg.venc, name);
            put(&mut cfg.device, &tools.device);
            cfg.w = v.w as c_int;
            cfg.h = v.h as c_int;
            cfg.bits = v.bits as c_int;
            cfg.kbps = v.kbps as c_int;
            cfg.fps = v.fps;
        }
        if let (Some(s), Some(_)) = (&plan.sound, audio) {
            // AC-3 where this FFmpeg has its encoder; else AAC stereo.
            let ac3 = s.codec == AC3 && has_encoder("ac3");
            put(&mut cfg.aenc, if ac3 { "ac3" } else { "aac" });
            cfg.ch = if ac3 { s.ch as c_int } else { 2 };
            cfg.akbps = if ac3 { s.kbps as c_int } else { 192 };
        }
        let (starts, tol) = match at {
            Some(a) => a,
            None => {
                let copied_video = probed.probe.v.is_some() && plan.video.is_none();
                let k = if copied_video {
                    Some(keys(path)?)
                } else {
                    None
                };
                starts(probed.probe.dur, k.as_deref())
            }
        };
        cfg.tol = tol;
        let p = c_path(path)?;
        // A film of several sound tracks, the whole of it (not a part): each to choose from in the master playlist.
        let several =
            audio.is_some() && !novideo && probed.probe.v.is_some() && probed.streams.len() > 1;
        // The whole (not a part) offers the text subtitle tracks the plan does.
        let texts =
            (welcome.is_some() && !(plan.subs.is_empty() && plan.pics.is_empty())).then(|| Texts {
                path: path.to_path_buf(),
                subs: probed.probe.s.clone(),
                streams: probed.sub_streams.clone(),
                offered: plan.subs.clone(),
                pics: plan.pics.clone(),
                shown: convert::shown_sub(&probed.probe),
                made: Arc::default(),
                stop: Arc::default(),
            });
        // Begun now: by the time the TV asks for them, a local film's are read.
        if let Some(t) = &texts {
            t.read();
        }
        let alts = welcome.filter(|_| several).map(|welcome| {
            let hw = tools.mimes();
            let enc = Encoders {
                hw: &hw,
                ten_bit: &tools.ten_bit,
            };
            Alts {
                path: path.to_path_buf(),
                probed: probed.clone(),
                plan: plan.clone(),
                tools: tools.clone(),
                sounds: convert::rendition_sounds(welcome, &probed.probe, &enc),
                // The track the whole has (the first when the one asked for is none).
                default: audio.filter(|t| *t < probed.streams.len()).unwrap_or(0),
                made: Mutex::default(),
            }
        });
        let job = Arc::new(Job {
            shared: Arc::default(),
            starts: starts.clone(),
            tol,
            dur: probed.probe.dur,
            bandwidth: bandwidth(path, probed, &plan),
            size: (!novideo)
                .then(|| {
                    plan.video.as_ref().map(|v| (v.w, v.h)).or(probed
                        .probe
                        .v
                        .as_ref()
                        .map(|v| (v.w, v.h)))
                })
                .flatten(),
            alts,
            texts,
            plan,
        });
        let shared = job.shared.clone();
        let dur = probed.probe.dur;
        // Opened, reopened and closed on its worker, which holds COM throughout (L7: Media Foundation's encoders take
        // and let go of COM on the thread that opens and closes them).
        let (opened, open) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("luch-conv".into())
            .spawn(move || {
                let _com = Com::here();
                let mut err = [0 as c_char; 256];
                // SAFETY: valid pointers; the converter is closed by Conv's Drop, on this thread.
                let c = unsafe { luch_conv_open(p.as_ptr(), &cfg, err.as_mut_ptr(), err.len()) };
                if c.is_null() {
                    let _ = opened.send(Err(text(&err)));
                    return;
                }
                let _ = opened.send(Ok(()));
                work(Conv(c), shared, starts, dur)
            })
            .map_err(|e| e.to_string())?;
        open.recv().map_err(|e| e.to_string())??;
        Ok(job)
    }

    /// A rendition of this job, made when first asked for: `v` the picture alone, `a<k>` sound track k alone; None
    /// when it has none such (one sound track, or no such track).
    pub fn part(&self, name: &str) -> Option<Result<Arc<Job>, String>> {
        let a = self.alts.as_ref()?;
        let mut made = a.made.lock().unwrap();
        if let Some(j) = made.get(name) {
            return Some(Ok(j.clone()));
        }
        let at = Some((self.starts.clone(), self.tol));
        let job = if name == "v" {
            Job::open(
                &a.path,
                &a.probed,
                a.plan.clone(),
                None,
                false,
                &a.tools,
                at,
                None,
            )
        } else {
            let k: usize = name.strip_prefix('a')?.parse().ok()?;
            // Only its one name ("a1", not "a01" nor "a+1"): each name is a job of its own.
            if format!("a{k}") != name {
                return None;
            }
            let sound = a.sounds.get(k)?.clone();
            let plan = Plan {
                video: None,
                sound,
                ..a.plan.clone()
            };
            Job::open(&a.path, &a.probed, plan, Some(k), true, &a.tools, at, None)
        };
        Some(job.inspect(|j| {
            made.insert(name.to_string(), j.clone());
        }))
    }

    pub fn playlist(&self) -> String {
        playlist(&self.starts, self.dur)
    }

    /// The playlist a Luch receiver is sent: when the film offers subtitles, `subs.m3u8`, a master playlist of the
    /// media playlist (the sound chosen in it, as without them) and the subtitle renditions; else the media playlist.
    pub fn entry(&self) -> &'static str {
        if self.texts.as_ref().is_some_and(|t| !t.offered.is_empty()) {
            "subs.m3u8"
        } else {
            "index.m3u8"
        }
    }

    /// A subtitle rendition's file: `part` `s<k>` (k its place among the file's subtitle tracks), `name` its playlist
    /// (`index.m3u8`) or its one WebVTT piece (`0.vtt`, made when first asked for), with whether it is the playlist.
    /// None when it has no such.
    pub fn sub_file(&self, part: &str, name: &str) -> Option<SubFile> {
        let t = self.texts.as_ref()?;
        let k: usize = part.strip_prefix('s')?.parse().ok()?;
        // Only its one name ("s1", not "s01" nor "s+1").
        if format!("s{k}") != part || !t.offered.contains(&k) {
            return None;
        }
        match name {
            "index.m3u8" => Some(Ok((
                Arc::new(convert::subs_playlist(self.dur).into_bytes()),
                true,
            ))),
            "0.vtt" => Some(t.vtt(k, WAIT).map(|v| (v, false))),
            _ => None,
        }
    }

    /// A picture subtitle track's Matroska file, `name` `p<k>.mks` (k its place among the file's subtitle tracks), read
    /// when first asked for (`make`; else nothing is read and it is empty); None when it has no such, or the track came
    /// out as no file (nothing in it, or it could not be written).
    pub fn pic_file(&self, name: &str, make: bool) -> Option<Result<Arc<Vec<u8>>, String>> {
        let t = self.texts.as_ref()?;
        let k: usize = name.strip_prefix('p')?.strip_suffix(".mks")?.parse().ok()?;
        // Only its one name ("p2.mks", not "p02.mks").
        if format!("p{k}.mks") != name || !t.pics.contains(&k) {
            return None;
        }
        if !make {
            return Some(Ok(Arc::default()));
        }
        // A track with nothing in it (or that could not be written) is no file.
        match t.vtt(k, WAIT) {
            Ok(b) if b.is_empty() => None,
            r => Some(r),
        }
    }

    /// The subtitle renditions of the master playlist.
    fn sub_alts(&self) -> Vec<convert::SubAlt> {
        let Some(t) = &self.texts else {
            return Vec::new();
        };
        t.offered
            .iter()
            .filter_map(|k| {
                let s = t.subs.get(*k)?;
                Some(convert::SubAlt {
                    name: convert::sub_name(&s.title, &s.lang, k + 1),
                    lang: s.lang.clone(),
                    uri: format!("s{k}/index.m3u8"),
                    default: t.shown == Some(*k),
                    forced: s.forced,
                })
            })
            .collect()
    }

    /// The master playlist naming `index.m3u8` with its codecs (from the init piece, made first if need be), its
    /// rate and size: what a Cast TV is given (PROTOCOL.md 4b).
    /// `muxed`: the variant is `index.m3u8` even with several sound tracks (what a Luch receiver is given,
    /// `subs.m3u8`).
    pub fn master(&self, wait: Duration, muxed: bool) -> Result<String, String> {
        let Some(a) = self.alts.as_ref().filter(|_| !muxed) else {
            let init = self.init(wait)?;
            return Ok(convert::master_playlist_subs(
                "index.m3u8",
                &convert::init_codecs(&init),
                self.bandwidth,
                self.size,
                &[],
                &self.sub_alts(),
            ));
        };
        // Several sound tracks: the picture alone (v/), each track its own rendition (a<k>/), the codecs from each
        // part's init piece (none at all when one cannot be named).
        let mut codecs = Vec::new();
        let mut named = true;
        let mut one = |part: &str| -> Result<(), String> {
            let job = self.part(part).ok_or("no such part")??;
            let c = convert::init_codecs(&job.init(wait)?);
            named &= !c.is_empty();
            for c in c {
                if !codecs.contains(&c) {
                    codecs.push(c);
                }
            }
            Ok(())
        };
        one("v")?;
        let mut alts = Vec::new();
        for (k, sound) in a.probed.probe.a.iter().enumerate() {
            // A track that will not convert is left out (the film still plays with the others); only the one
            // chosen is needed.
            if let Err(e) = one(&format!("a{k}")) {
                if k == a.default {
                    return Err(e);
                }
                eprintln!("[luch-win] conversion: sound track {k} left out: {e}");
                continue;
            }
            let (lang, title) = a.probed.names.get(k).cloned().unwrap_or_default();
            let ch = a.sounds[k].as_ref().map_or(sound.ch, |s| {
                if s.codec == AC3 && has_encoder("ac3") {
                    s.ch
                } else {
                    2
                }
            });
            alts.push(convert::AudioAlt {
                name: convert::alt_name(&title, &lang, k + 1),
                lang,
                channels: ch,
                uri: format!("a{k}/index.m3u8"),
                default: k == a.default,
            });
        }
        if !named {
            codecs.clear();
        }
        Ok(convert::master_playlist_subs(
            "v/index.m3u8",
            &codecs,
            self.bandwidth,
            self.size,
            &alts,
            &self.sub_alts(),
        ))
    }

    pub fn pieces(&self) -> usize {
        self.starts.len()
    }

    /// Piece `i`, made if need be; waits for it up to `wait`.
    pub fn piece(&self, i: usize, wait: Duration) -> Result<Arc<Vec<u8>>, String> {
        if i >= self.starts.len() {
            return Err("no such piece".into());
        }
        let (m, cv) = &*self.shared;
        let mut s = m.lock().unwrap();
        s.asked = Some(i);
        cv.notify_all();
        let until = Instant::now() + wait;
        loop {
            if let Some(p) = s.pieces.get(&i) {
                return Ok(p.clone());
            }
            if let Some(e) = &s.failed {
                return Err(e.clone());
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("the piece took too long".into());
            }
            s = cv.wait_timeout(s, left).unwrap().0;
        }
    }

    /// The init piece: known once a first piece is made (the TV asks for it first, so that is piece 0 or where it
    /// starts).
    pub fn init(&self, wait: Duration) -> Result<Arc<Vec<u8>>, String> {
        let (m, cv) = &*self.shared;
        let mut s = m.lock().unwrap();
        if s.asked.is_none() {
            s.asked = Some(0);
            cv.notify_all();
        }
        let until = Instant::now() + wait;
        loop {
            if let Some(p) = &s.init {
                return Ok(p.clone());
            }
            if let Some(e) = &s.failed {
                return Err(e.clone());
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("the conversion took too long to start".into());
            }
            s = cv.wait_timeout(s, left).unwrap().0;
        }
    }
}

/// The job's thread: the piece asked for, then the next ones up to AHEAD past it; a request elsewhere starts a run
/// there (conv.c seeks).
fn work(conv: Conv, shared: Arc<(Mutex<State>, Condvar)>, starts: Vec<f64>, dur: f64) {
    let (m, cv) = &*shared;
    let mut at: Option<usize> = None; // the next piece the current run makes
    let mut err = [0 as c_char; 256];
    loop {
        let next = {
            let mut s = m.lock().unwrap();
            loop {
                if s.stop {
                    return;
                }
                if let Some(asked) = s.asked {
                    let missing = (asked..(asked + AHEAD + 1).min(starts.len()))
                        .find(|i| !s.pieces.contains_key(i));
                    if let Some(i) = missing {
                        break i;
                    }
                }
                s = cv.wait(s).unwrap();
            }
        };
        // Go on with the run when the piece is its next one (or just ahead of it), else start one there.
        let run_on = at.is_some_and(|a| a <= next && next <= a + 1);
        let i = if run_on { at.unwrap_or(next) } else { next };
        if !run_on {
            // SAFETY: the converter is this thread's.
            if unsafe { luch_conv_seek(conv.0, starts[i], err.as_mut_ptr(), err.len()) } < 0 {
                fail(&shared, text(&err));
                return;
            }
        }
        let end = starts.get(i + 1).copied().unwrap_or(dur + 3600.0);
        let (mut data, mut len): (*const u8, usize) = (std::ptr::null(), 0);
        // SAFETY: as above; data stays valid until the next call into the converter.
        let r = unsafe {
            luch_conv_piece(
                conv.0,
                end,
                &mut data,
                &mut len,
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if r < 0 {
            fail(&shared, text(&err));
            return;
        }
        // SAFETY: the C side says how many bytes it holds there.
        let bytes = if len == 0 {
            Vec::new()
        } else {
            unsafe { std::slice::from_raw_parts(data, len) }.to_vec()
        };
        let init = {
            let (mut d, mut l): (*const u8, usize) = (std::ptr::null(), 0);
            // SAFETY: as above.
            unsafe { luch_conv_init(conv.0, &mut d, &mut l) };
            (l > 0).then(|| unsafe { std::slice::from_raw_parts(d, l) }.to_vec())
        };
        let mut s = m.lock().unwrap();
        if s.init.is_none() {
            s.init = init.map(Arc::new);
        }
        s.pieces.insert(i, Arc::new(bytes));
        // Keep the pieces around the one asked last, by count and by size (a remux of a high-rate film is tens of
        // megabytes a piece): never the one just made nor those from the one asked to AHEAD past it (they would be
        // made again at once), and the ones behind it first.
        let asked = s.asked.unwrap_or(i);
        let keep = |k: usize| k == i || (asked..=asked + AHEAD).contains(&k);
        let mut far: Vec<usize> = s.pieces.keys().copied().filter(|k| !keep(*k)).collect();
        far.sort_by_key(|k| {
            (
                *k > asked,
                std::cmp::Reverse((*k as i64 - asked as i64).abs()),
            )
        });
        let mut bytes: usize = s.pieces.values().map(|p| p.len()).sum();
        for k in far {
            if s.pieces.len() <= KEEP && bytes <= KEEP_BYTES {
                break;
            }
            if let Some(p) = s.pieces.remove(&k) {
                bytes -= p.len();
            }
        }
        at = (r == 0).then_some(i + 1);
        cv.notify_all();
    }
}

fn fail(shared: &Arc<(Mutex<State>, Condvar)>, why: String) {
    eprintln!("[luch-win] conversion: {why}");
    let (m, cv) = &**shared;
    m.lock().unwrap().failed = Some(why);
    cv.notify_all();
}

/// The plan for `path` on the receiver of `welcome` and the job that makes it, or None when it plays as it is.
/// `failed`: the codec the receiver said it cannot decode (its retry). An encoder that will not open is left for
/// the next one down: the hardware ones, then H.264 on the processor.
pub fn prepare(
    path: &Path,
    welcome: &Value,
    track: usize,
    failed: Option<&str>,
    tools: &Tools,
) -> Result<Option<(Arc<Job>, Probed)>, String> {
    let probed = probe(path)?;
    // The encoders still to try: one that would not open is gone from both the plan's and the job's choice.
    let mut left = tools.clone();
    loop {
        let hw = left.mimes();
        let enc = Encoders {
            hw: &hw,
            ten_bit: &left.ten_bit,
        };
        let plan = crate::cast::plan(welcome, &probed.probe, track, &enc, failed);
        if plan.way == Way::Direct {
            return Ok(None);
        }
        let codec = plan.video.as_ref().map(|v| v.codec.clone());
        let ten = plan.video.as_ref().is_some_and(|v| v.bits > 8);
        match Job::start(path, &probed, plan.clone(), track, welcome, &left) {
            Ok(job) => {
                eprintln!(
                    "[luch-win] {}: converted ({:?}: {}){}",
                    path.display(),
                    plan.way,
                    plan.why.join(", "),
                    plan.video
                        .as_ref()
                        .map(|v| format!(" to {} {}x{}@{}", v.codec, v.w, v.h, v.fps))
                        .unwrap_or_default()
                );
                return Ok(Some((job, probed)));
            }
            Err(e) => match codec {
                // 10 bits that would not open: the same encoder in 8 next (HDR to SDR), then the next encoder.
                Some(c) if ten && left.ten_bit.contains(&c.as_str()) => {
                    eprintln!("[luch-win] {}: {e}; trying {c} in 8 bits", path.display());
                    left.ten_bit.retain(|m| *m != c);
                }
                Some(c) if hw.contains(&c.as_str()) => {
                    eprintln!(
                        "[luch-win] {}: {e}; trying the next encoder",
                        path.display()
                    );
                    left.hw.retain(|(m, _)| *m != c);
                }
                _ => return Err(e),
            },
        }
    }
}

/// A link this PC relays (PROTOCOL.md 4b), read by the converter through the relay's own fetch (WinHTTP, the page's
/// headers) with range requests: luchd's conv::link. A link is registered (`Link::new`) for as long as its conversion
/// may read it; its converter's path is `Link::path`.
pub mod link {
    use super::*;
    use crate::relay::{Fetch, Response};
    use std::collections::HashMap;
    use std::io::Read;
    use std::sync::Mutex;

    const SIZE: c_int = 0x10000; // AVSEEK_SIZE

    type Source = (String, Vec<(String, String)>, Arc<dyn Fetch>);

    fn sources() -> &'static Mutex<HashMap<String, Source>> {
        static S: std::sync::OnceLock<Mutex<HashMap<String, Source>>> = std::sync::OnceLock::new();
        S.get_or_init(Default::default)
    }

    /// A link the converter may read; dropped, it no longer can.
    pub struct Link(String);

    impl Link {
        pub fn new(url: &str, headers: &[(String, String)], fetch: Arc<dyn Fetch>) -> Link {
            let key = crate::cast::token();
            sources()
                .lock()
                .unwrap()
                .insert(key.clone(), (url.to_string(), headers.to_vec(), fetch));
            Link(key)
        }

        pub fn path(&self) -> std::path::PathBuf {
            std::path::PathBuf::from(format!("luchio:{}", self.0))
        }
    }

    impl Drop for Link {
        fn drop(&mut self) {
            sources().lock().unwrap().remove(&self.0);
        }
    }

    struct Open {
        src: Source,
        pos: u64,
        size: Option<u64>,
        body: Option<Box<dyn Read + Send>>,
    }

    impl Open {
        /// The body from `pos` on, a range asked for. An origin that reads no ranges is not converted from (each
        /// seek back would fetch it all again), nor a link of unknown length (a live stream: its keyframes would be
        /// read forever). luchd's conv::link.
        fn fetch(&mut self) -> Result<(), String> {
            let (url, headers, fetch) = &self.src;
            let mut h: Vec<(String, String)> = headers
                .iter()
                .filter(|(k, _)| !k.eq_ignore_ascii_case("range"))
                .cloned()
                .collect();
            h.push(("Range".into(), format!("bytes={}-", self.pos)));
            let r: Response = fetch.get(url, &h).map_err(|e| e.to_string())?;
            if r.status == 416 {
                self.size.get_or_insert(self.pos);
                self.body = None;
                return Ok(());
            }
            if r.status == 200 {
                return Err("the origin reads no ranges".into());
            }
            if r.status != 206 {
                return Err(format!("HTTP {}", r.status));
            }
            let total = r
                .header("content-range")
                .and_then(|v| v.rsplit('/').next())
                .and_then(|v| v.parse().ok());
            self.size = Some(total.ok_or("a link of unknown length")?);
            let body = r.body;
            self.body = Some(body);
            Ok(())
        }
    }

    extern "C" fn open(what: *const c_char) -> *mut std::ffi::c_void {
        // SAFETY: a C string from the converter.
        let key = unsafe { std::ffi::CStr::from_ptr(what) }
            .to_string_lossy()
            .into_owned();
        let Some(src) = sources().lock().unwrap().get(&key).cloned() else {
            return std::ptr::null_mut();
        };
        let mut o = Box::new(Open {
            src,
            pos: 0,
            size: None,
            body: None,
        });
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| o.fetch())) {
            Ok(Ok(())) => Box::into_raw(o).cast(),
            Ok(Err(e)) => {
                eprintln!("[luch-win] conversion: the link: {e}");
                std::ptr::null_mut()
            }
            Err(_) => std::ptr::null_mut(),
        }
    }

    extern "C" fn read(h: *mut std::ffi::c_void, buf: *mut u8, n: c_int) -> c_int {
        // SAFETY: a handle `open` made, used by one converter thread at a time; `buf` holds `n` bytes.
        let (o, buf) = unsafe {
            (
                &mut *h.cast::<Open>(),
                std::slice::from_raw_parts_mut(buf, n.max(0) as usize),
            )
        };
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // A body that ends or breaks before the end (an origin that closed it while the converter waited for
            // the TV) is asked for again from where it was, once.
            for again in [false, true] {
                if o.size.is_some_and(|s| o.pos >= s) {
                    return 0;
                }
                if o.body.is_none() && o.fetch().is_err() {
                    return -1;
                }
                let Some(b) = o.body.as_mut() else { return 0 };
                match b.read(buf) {
                    Ok(k) if k > 0 || buf.is_empty() => {
                        o.pos += k as u64;
                        return k as c_int;
                    }
                    _ if !again => o.body = None,
                    Ok(_) => return 0,
                    Err(_) => return -1,
                }
            }
            -1
        }))
        .unwrap_or(-1)
    }

    extern "C" fn seek(h: *mut std::ffi::c_void, off: i64, whence: c_int) -> i64 {
        // SAFETY: as in read.
        let o = unsafe { &mut *h.cast::<Open>() };
        let to = match whence {
            SIZE => return o.size.map_or(-1, |s| s as i64),
            0 => off,
            1 => o.pos as i64 + off,
            2 => match o.size {
                Some(s) => s as i64 + off,
                None => return -1,
            },
            _ => return -1,
        };
        if to < 0 {
            return -1;
        }
        if to as u64 != o.pos {
            o.pos = to as u64;
            o.body = None;
        }
        to
    }

    extern "C" fn close(h: *mut std::ffi::c_void) {
        // SAFETY: a handle `open` made, closed once.
        drop(unsafe { Box::from_raw(h.cast::<Open>()) });
    }

    /// Gives the converter this reader (once).
    pub(super) fn ready() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let r = CReader {
                open,
                read,
                seek,
                close,
            };
            // SAFETY: the C side copies the struct.
            unsafe { luch_conv_set_reader(&r) };
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn starts_from_keyframes_or_every_piece() {
        let (s, tol) = starts(20.0, Some(&[0.0, 2.0, 4.0, 5.0, 9.5, 12.0, 16.0, 18.0]));
        assert_eq!(s, [0.0, 4.0, 9.5, 16.0]);
        assert_eq!(tol, 0.25);
        let (s, tol) = starts(10.0, Some(&[0.0, 0.3, 4.2, 8.4]));
        assert_eq!(s, [0.0, 4.2, 8.4]);
        assert!((tol - 0.15).abs() < 1e-9);
        assert_eq!(starts(10.0, None).0, [0.0, 4.0, 8.0]);
        assert_eq!(
            starts(8.2, None).0,
            [0.0, 4.0],
            "a last piece of 0.2 s joins the one before"
        );
    }

    #[test]
    fn playlist_is_vod_with_every_piece() {
        let p = playlist(&[0.0, 4.0, 9.5], 12.0);
        assert!(p.contains("#EXT-X-PLAYLIST-TYPE:VOD\n"));
        assert!(p.contains("#EXT-X-TARGETDURATION:6\n"));
        assert!(p.contains("#EXT-X-MAP:URI=\"init.mp4\"\n"));
        assert!(p.contains("#EXTINF:5.500,\n1.m4s\n#EXTINF:2.500,\n2.m4s\n#EXT-X-ENDLIST\n"));
    }

    use crate::cast::FileServer;
    use luch_proto::convert::AAC;
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpStream};

    /// The test films, luchd's (luch-linux luchd/tests/media), built into the test program: Windows runs it without
    /// the repository.
    fn media(name: &str) -> std::path::PathBuf {
        let bytes: &[u8] = match name {
            "clip-dts.mkv" => include_bytes!("../../tests/media/clip-dts.mkv"),
            "clip-vp9.webm" => include_bytes!("../../tests/media/clip-vp9.webm"),
            "clip-ts.ts" => include_bytes!("../../tests/media/clip-ts.ts"),
            "clip-ac3-late.mkv" => include_bytes!("../../tests/media/clip-ac3-late.mkv"),
            "clip-hevc.mkv" => include_bytes!("../../tests/media/clip-hevc.mkv"),
            "clip-two-sounds.mkv" => include_bytes!("../../tests/media/clip-two-sounds.mkv"),
            "clip-hdr10.mkv" => include_bytes!("../../tests/media/clip-hdr10.mkv"),
            "clip-subs.mkv" => include_bytes!("../../tests/media/clip-subs.mkv"),
            "clip-subs.mp4" => include_bytes!("../../tests/media/clip-subs.mp4"),
            "clip-subs-odd.mkv" => include_bytes!("../../tests/media/clip-subs-odd.mkv"),
            "clip-pgs-empty.mkv" => include_bytes!("../../tests/media/clip-pgs-empty.mkv"),
            _ => panic!("no film {name}"),
        };
        // One thread a codec: the rest of the tests (timing ones among them) run beside these.
        // SAFETY: sets a plain int the converters read when they open.
        unsafe { luch_conv_threads(1) };
        let dir = std::env::temp_dir().join("luch-win-conv-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        if std::fs::metadata(&p).map(|m| m.len()).ok() != Some(bytes.len() as u64) {
            let part = dir.join(format!("{name}.{}", uuid::Uuid::new_v4()));
            std::fs::write(&part, bytes).unwrap();
            let _ = std::fs::rename(&part, &p);
        }
        p
    }

    /// A TV like the F-Droid build on a box without passthrough: H.264 and HEVC to 1080p, no DTS, no VP9.
    fn plain_tv() -> Value {
        json!({"media_types": ["video/mp4", "video/x-matroska", "video/webm", HLS],
          "hw": {"display": {"current": "1920x1080@60"},
            "play": {"v": 1, "video": {
              AVC: {"decoder": "a", "hw": true, "max": "1920x1080", "max_fps": 60,
                    "fps": {"1080": 60, "720": 60, "480": 60}},
              HEVC: {"decoder": "h", "hw": true, "max": "1920x1080", "max_fps": 60,
                     "fps": {"1080": 60, "720": 60, "480": 60}}},
              "audio": {AAC: {"by": "decoder"}, "audio/opus": {"by": "decoder"}}}}})
    }

    #[test]
    fn probe_reads_what_is_in_the_file() {
        let p = probe(&media("clip-dts.mkv")).unwrap();
        assert_eq!(p.probe.container, "video/x-matroska");
        let v = p.probe.v.as_ref().unwrap();
        assert_eq!(
            (v.codec.as_str(), v.profile.as_str(), v.bits, v.w, v.h),
            (AVC, "high", 8, 320, 180)
        );
        assert!((v.fps - 24.0).abs() < 0.01);
        assert_eq!(
            p.probe.a,
            [SoundTrack {
                codec: "audio/vnd.dts".into(),
                ch: 2
            }]
        );
        assert!((p.probe.dur - 9.0).abs() < 0.2, "{}", p.probe.dur);
        let w = probe(&media("clip-vp9.webm")).unwrap();
        assert_eq!(w.probe.container, "video/webm");
        assert_eq!(w.probe.v.unwrap().codec, "video/x-vnd.on2.vp9");
        let k = keys(&media("clip-dts.mkv")).unwrap();
        assert_eq!(k.len(), 9, "a keyframe a second: {k:?}");
    }

    /// The top-level boxes of an MP4 piece, (type, body).
    fn boxes(d: &[u8]) -> Vec<(&str, &[u8])> {
        let mut out = Vec::new();
        let mut at = 0;
        while at + 8 <= d.len() {
            let size = u32::from_be_bytes(d[at..at + 4].try_into().unwrap()) as usize;
            if size < 8 || at + size > d.len() {
                break;
            }
            out.push((
                std::str::from_utf8(&d[at + 4..at + 8]).unwrap_or("?"),
                &d[at + 8..at + size],
            ));
            at += size;
        }
        out
    }

    fn mdat(d: &[u8]) -> Vec<u8> {
        boxes(d)
            .into_iter()
            .filter(|b| b.0 == "mdat")
            .flat_map(|b| b.1.to_vec())
            .collect()
    }

    /// Every track's tfdt in a piece's moof (its trafs' tfdt boxes, as they are).
    fn tfdt(d: &[u8]) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for (t, moof) in boxes(d) {
            if t != "moof" {
                continue;
            }
            for (t, traf) in boxes(moof) {
                if t == "traf" {
                    out.extend(
                        boxes(traf)
                            .into_iter()
                            .filter(|b| b.0 == "tfdt")
                            .map(|b| b.1.to_vec()),
                    );
                }
            }
        }
        assert!(!out.is_empty(), "a piece has its start");
        out
    }

    /// The body of a GET of `url` (http://host:port/path), which must answer 200.
    fn get(url: &str) -> Vec<u8> {
        let rest = url.strip_prefix("http://").unwrap();
        let (host, path) = rest.split_once('/').unwrap();
        let mut s = TcpStream::connect(host).unwrap();
        write!(
            s,
            "GET /{path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        let end = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&all[..end]).to_string();
        assert!(head.starts_with("HTTP/1.1 200"), "{url}: {head}");
        all[end + 4..].to_vec()
    }

    /// Serves `job` on the loopback, fetches the playlist, the init piece and every piece (in `order`) as a TV
    /// would, and writes them one after the other into a file that is then read back as MP4.
    fn fetch_all(job: Arc<Job>, order: &[usize]) -> (Probed, Vec<Vec<u8>>, String) {
        let srv = FileServer::start(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST).unwrap();
        let n = job.pieces();
        let url = srv.share_made(
            "index.m3u8",
            HLS,
            Arc::new(move |what: &str, head: bool| answer(&job, what, head)),
        );
        let list = String::from_utf8(get(&url)).unwrap();
        let base = url.trim_end_matches("index.m3u8");
        let mut pieces = vec![Vec::new(); n];
        for i in order {
            pieces[*i] = get(&format!("{base}{i}.m4s"));
        }
        let mut all = get(&format!("{base}init.mp4"));
        for p in &pieces {
            all.extend_from_slice(p);
        }
        let out = std::env::temp_dir().join(format!("luch-conv-{}.mp4", uuid::Uuid::new_v4()));
        std::fs::write(&out, &all).unwrap();
        let back = probe(&out).unwrap();
        let _ = std::fs::remove_file(out);
        (back, pieces, list)
    }

    /// DTS on a TV without it: the picture copied, the sound AAC, every piece served; a piece made after a seek is
    /// the one made in order (but for the fragment's sequence number).
    /// A link this PC relays is converted the same way, read through the relay's fetch with range requests: in order
    /// and sought (pieces asked out of order), as from a file; luchd's a_relayed_link_is_converted_as_a_file.
    #[test]
    fn a_relayed_link_is_converted_as_a_file() {
        let srv = FileServer::start(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST).unwrap();
        let url = srv.share(&media("clip-dts.mkv"), "video/x-matroska");
        let fetch: Arc<dyn crate::relay::Fetch> = Arc::new(crate::relay::PlainHttp);
        let l = link::Link::new(
            &url,
            &[("Referer".into(), "http://site/".into())],
            fetch.clone(),
        );
        let (job, probed) = prepare(&l.path(), &plain_tv(), 0, None, &Tools::default())
            .unwrap()
            .expect("not direct");
        assert_eq!(probed.probe.container, "video/x-matroska");
        assert_eq!(job.plan.why, ["sound audio/vnd.dts"]);
        assert_eq!(job.pieces(), 3, "the keyframes read from the link");
        let (back, pieces, _) = fetch_all(job, &[2, 0, 1]);
        assert_eq!(back.probe.a[0].codec, AAC);
        assert!(pieces.iter().all(|p| !mdat(p).is_empty()));
        // A link that does not answer is no conversion, not a hang; one no longer registered neither.
        let gone = link::Link::new("http://127.0.0.1:9/none.mkv", &[], fetch);
        assert!(probe(&gone.path()).is_err());
        let p = l.path();
        drop(l);
        assert!(probe(&p).is_err());
    }

    #[test]
    fn dts_is_converted_and_served_as_hls() {
        let tools = Tools::default();
        let (job, probed) = prepare(&media("clip-dts.mkv"), &plain_tv(), 0, None, &tools)
            .unwrap()
            .expect("not direct");
        assert_eq!(job.plan.way, Way::Sound);
        assert_eq!(job.plan.why, ["sound audio/vnd.dts"]);
        assert_eq!(src("u", &probed, &job.plan)["codec"], "avc");
        let n = job.pieces();
        assert_eq!(n, 3, "keyframes every second, pieces from 4 s: 0, 4, 8");
        let order: Vec<usize> = (0..n).collect();
        let (back, pieces, list) = fetch_all(job, &order);
        assert!(list.contains("#EXT-X-PLAYLIST-TYPE:VOD"));
        assert_eq!(back.probe.v.as_ref().unwrap().codec, AVC);
        assert_eq!(back.probe.a.len(), 1);
        assert_eq!(back.probe.a[0].codec, AAC);
        assert!(pieces.iter().all(|p| !p.is_empty()), "every piece has data");

        // Pieces in another order, each a run of its own (a seek): the sound is encoded afresh from there, so
        // the bytes differ a little, but the pieces are there and about as long.
        let (job, _) = prepare(&media("clip-dts.mkv"), &plain_tv(), 0, None, &tools)
            .unwrap()
            .unwrap();
        let (back, seeked, _) = fetch_all(job, &[2, 0, 1]);
        assert_eq!(back.probe.a[0].codec, AAC);
        for i in 0..n {
            let (a, b) = (seeked[i].len() as f64, pieces[i].len() as f64);
            assert!((a - b).abs() / b < 0.02, "piece {i}: {a} against {b}");
        }
    }

    /// Streams the TV plays in a container it does not take: copied into HLS. A piece made by a run that started
    /// there (a seek) is the one made in order, byte for byte but for the fragment's sequence number.
    fn same_whichever_order(clip: &str, tv: &Value, track: usize, why: &str) {
        let tools = Tools::default();
        let (job, _) = prepare(&media(clip), tv, track, None, &tools)
            .unwrap()
            .unwrap();
        assert_eq!(
            (job.plan.way, job.plan.why.clone()),
            (Way::Remux, vec![why.to_string()])
        );
        let n = job.pieces();
        assert!(n >= 2, "{clip}: {n} pieces");
        let (_, pieces, _) = fetch_all(job, &(0..n).collect::<Vec<_>>());
        let (job, _) = prepare(&media(clip), tv, track, None, &tools)
            .unwrap()
            .unwrap();
        let mut order: Vec<usize> = (0..n).rev().collect();
        order.push(0);
        let (_, seeked, _) = fetch_all(job, &order);
        for i in 0..n {
            assert!(!pieces[i].is_empty(), "{clip}: piece {i} empty");
            assert_eq!(seeked[i].len(), pieces[i].len(), "{clip}: piece {i}");
            // The samples are the same, and so is where the piece starts (tfdt); the fragment's number and the
            // duration guessed for its last sample may not be.
            assert_eq!(
                mdat(&seeked[i]),
                mdat(&pieces[i]),
                "{clip}: piece {i}'s samples"
            );
            assert_eq!(
                tfdt(&seeked[i]),
                tfdt(&pieces[i]),
                "{clip}: piece {i}'s start"
            );
        }
    }

    #[test]
    fn remux_pieces_are_the_same_whichever_order() {
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/mp4", HLS]);
        tv["hw"]["play"]["video"]["video/x-vnd.on2.vp9"] = tv["hw"]["play"]["video"][AVC].clone();
        same_whichever_order("clip-vp9.webm", &tv, 0, "container video/webm");
        // MPEG-TS seeks by decoding time and lands past the keyframe asked for: the run starts before it.
        tv["hw"]["play"]["audio"][AC3] = json!({"by": "passthrough"});
        same_whichever_order("clip-ts.ts", &tv, 0, "container video/mp2t");
    }

    /// AAC in ADTS frames (MPEG-TS) has nothing an MP4 can describe it with: converted to AAC as it goes, and the
    /// pieces play.
    #[test]
    fn adts_sound_from_mpeg_ts_goes_into_the_pieces() {
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/mp4", HLS]);
        let (job, probed) = prepare(&media("clip-ts.ts"), &tv, 1, None, &Tools::default())
            .unwrap()
            .unwrap();
        assert_eq!(job.plan.way, Way::Remux);
        assert_eq!(probed.probe.a[1].codec, AAC);
        let n = job.pieces();
        let (back, pieces, _) = fetch_all(job, &(0..n).collect::<Vec<_>>());
        assert_eq!(
            back.probe.a.first().map(|a| a.codec.as_str()),
            Some(AAC),
            "the pieces' sound reads back"
        );
        for (i, p) in pieces.iter().enumerate() {
            assert!(mdat(p).len() > 1000, "piece {i}");
        }
    }

    /// A film of two sound tracks: its master playlist offers both (EXT-X-MEDIA, named and tagged as the file has
    /// them, the chosen one the default) beside the picture alone, each part made when asked for, its playlist the
    /// whole one's (PROTOCOL.md 4b). luchd's every_sound_track_is_offered_beside_the_picture.
    #[test]
    fn every_sound_track_is_offered_beside_the_picture() {
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/mp4", HLS]);
        let (job, probed) = prepare(
            &media("clip-two-sounds.mkv"),
            &tv,
            1,
            None,
            &Tools::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            probed.names,
            [
                ("eng".to_string(), "English".to_string()),
                ("fre".to_string(), "Français".to_string())
            ]
        );
        let text = |what: &str| {
            let (status, _, b) = answer(&job, what, false);
            assert_eq!(status, 200, "{what}");
            String::from_utf8(b.to_vec()).unwrap()
        };
        let master = text("master.m3u8");
        assert!(
            master.contains(
                "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"English\",LANGUAGE=\"eng\",DEFAULT=NO,AUTOSELECT=YES,CHANNELS=\"1\",URI=\"a0/index.m3u8\"\n"
            ),
            "{master}"
        );
        assert!(
            master.contains("NAME=\"Français\",LANGUAGE=\"fre\",DEFAULT=YES"),
            "{master}"
        );
        assert!(master.contains(",AUDIO=\"a\"\nv/index.m3u8\n"), "{master}");
        assert!(
            master.contains("CODECS=\"hvc1.1.6.L60.90,mp4a.40.2\""),
            "{master}"
        );
        assert_eq!(text("v/index.m3u8"), job.playlist());
        assert_eq!(text("a0/index.m3u8"), job.playlist());
        let piece = |what: &str| answer(&job, what, false).2.to_vec();
        assert_eq!(
            convert::init_codecs(&piece("v/init.mp4")),
            ["hvc1.1.6.L60.90"]
        );
        assert_eq!(convert::init_codecs(&piece("a0/init.mp4")), ["mp4a.40.2"]);
        assert!(!piece("a1/1.m4s").is_empty() && !piece("v/1.m4s").is_empty());
        assert_eq!(answer(&job, "a7/index.m3u8", false).0, 404, "no such track");
        assert_eq!(
            answer(&job, "a01/index.m3u8", false).0,
            404,
            "a track has one name"
        );
    }

    /// HEVC copied into the pieces is tagged hvc1, as Apple's players need (AirPlay, an Apple TV 4K).
    #[test]
    fn hevc_goes_as_hvc1() {
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/mp4", HLS]);
        let (job, _) = prepare(&media("clip-hevc.mkv"), &tv, 0, None, &Tools::default())
            .unwrap()
            .unwrap();
        assert_eq!(job.plan.way, Way::Remux);
        let init = job.init(WAIT).unwrap();
        let has = |tag: &[u8]| init.windows(4).any(|w| w == tag);
        assert!(has(b"hvc1") && !has(b"hev1"), "the sample entry is hvc1");
        let n = job.pieces();
        let (back, _, _) = fetch_all(job, &(0..n).collect::<Vec<_>>());
        assert_eq!(back.probe.v.unwrap().codec, HEVC);
    }

    /// AC-3 that starts late (here at 5 s of 9): an MP4 describes a copied AC-3 track from its first packet, which a
    /// run from the start has none of; it goes as AAC, and every piece is made, in order or after a seek.
    #[test]
    fn ac3_that_starts_late_goes_as_aac() {
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/mp4", HLS]);
        tv["hw"]["play"]["audio"][AC3] = json!({"by": "passthrough"});
        let tools = Tools::default();
        for order in [vec![0, 1], vec![1, 0]] {
            let (job, _) = prepare(&media("clip-ac3-late.mkv"), &tv, 0, None, &tools)
                .unwrap()
                .unwrap();
            assert_eq!(job.plan.way, Way::Remux);
            let n = job.pieces();
            let mut all: Vec<usize> = order.clone();
            all.extend(2..n);
            let (back, pieces, _) = fetch_all(job, &all);
            assert_eq!(
                back.probe.a.first().map(|a| a.codec.as_str()),
                Some(AAC),
                "{order:?}"
            );
            assert!(pieces.iter().all(|p| !mdat(p).is_empty()), "{order:?}");
        }
    }

    /// A TV that plays as `welcome` says, answering the first `media` with `first` (then media_ready), and saying
    /// `later` (if any) once it plays; what it was sent, and the bytes of the first piece of each converted playlist.
    fn cast_to(
        welcome: Value,
        first: Value,
        later: Option<Value>,
        film: &str,
    ) -> (Result<(), String>, Vec<Value>, Vec<usize>) {
        use std::io::{BufRead, BufReader};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            // Quiet for 2 s after saying `later`: nothing came again, so the TV stops (a PC without an encoder).
            s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut wr = s;
            let mut say = |v: &Value| {
                wr.write_all(luch_proto::control::line(v).as_bytes())
                    .unwrap()
            };
            let (mut sent, mut pieces) = (Vec::new(), Vec::new());
            let ready = json!({"t": "media_ready"});
            let mut line = String::new();
            loop {
                match rd.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(_) if later.is_some() && sent.len() == 1 => {
                        say(&json!({"t": "stop", "reason": "back"}));
                        continue;
                    }
                    Err(_) => continue,
                }
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                match v["t"].as_str() {
                    Some("hello") => {
                        let mut w = welcome.clone();
                        w["t"] = json!("welcome");
                        w["v"] = json!(1);
                        say(&w);
                    }
                    Some("media") => {
                        let n = sent.len();
                        let refused = n == 0 && first["t"] == "error";
                        // The answer first (the sender waits for it 10 s), then the first piece fetched.
                        say(if refused { &first } else { &ready });
                        if v["src"][0]["mime"] == HLS {
                            let url = v["src"][0]["url"].as_str().unwrap();
                            pieces.push(get(&url.replace("index.m3u8", "0.m4s")).len());
                        }
                        sent.push(v);
                        if refused {
                            continue;
                        }
                        match (&later, n) {
                            (Some(l), 0) => say(l),
                            _ => say(&json!({"t": "stop", "reason": "back"})),
                        }
                    }
                    _ => {}
                }
            }
            (sent, pieces)
        });
        let target = crate::control::Target {
            to: addr,
            tls_port: 0,
            id: "tv".into(),
            name: "Living room TV".into(),
        };
        let r = crate::cast::run_to(
            &target,
            None,
            &[media(film)],
            "id-1",
            "PC",
            &mut crate::control::Nobody,
            &mut |_| {},
        );
        let (sent, pieces) = tv.join().unwrap();
        (r, sent, pieces)
    }

    /// A DTS film to a TV without DTS goes as a playlist of this PC's, the sound AAC, its pieces served.
    #[test]
    fn a_film_the_tv_cannot_play_goes_converted() {
        let (r, sent, pieces) = cast_to(plain_tv(), json!({}), None, "clip-dts.mkv");
        r.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["src"][0]["mime"], HLS);
        assert_eq!(sent[0]["via"], "sender");
        assert_eq!(sent[0]["src"][0]["codec"], "avc");
        assert!(pieces[0] > 1000, "its first piece is served");
    }

    /// The TV says it cannot decode it after all, at once or while playing: once more, converted where an encoder
    /// opens (a PC without a hardware one has none, and the film is not sent again), never more than once.
    #[test]
    fn cannot_decode_has_it_sent_once_more_converted() {
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/x-matroska", HLS]);
        tv["hw"]["play"]["audio"]["audio/vnd.dts"] = json!({"by": "ext"});
        let refusal = json!({"t": "error", "for": "media", "code": "media_failed", "why": "cannot_decode",
                             "format": {"codec": AVC}});
        let state = json!({"t": "media_state", "state": "error", "why": "cannot_decode", "pos": 3.0,
                           "format": {"codec": AVC}});
        // Whether an encoder of this PC opens for the picture: Media Foundation's are compiled in everywhere, a
        // hardware one is there or not.
        // What it is converted to: another codec where this PC encodes one (H.264 again, by OpenH264, where only
        // that opens: the TV may yet decode H.264 at another profile or size).
        let made = prepare(&media("clip-dts.mkv"), &tv, 0, Some(AVC), &Tools::here());
        let can = matches!(made, Ok(Some(_)));
        let other = matches!(&made, Ok(Some((j, _))) if j.plan.video.as_ref().is_some_and(|v| v.codec != AVC));
        drop(made);
        if !can {
            eprintln!("[luch-win] NOT TESTED: no hardware encoder opens on this PC, the film is not sent again");
        }
        for (first, later) in [(refusal, None), (json!({}), Some(state))] {
            let at_once = later.is_none();
            let (_, sent, pieces) = cast_to(tv.clone(), first, later, "clip-dts.mkv");
            assert_ne!(sent[0]["src"][0]["mime"], HLS, "as it is first");
            assert_eq!(
                sent.len(),
                if can { 2 } else { 1 },
                "once more where an encoder opens, once only"
            );
            if sent.len() == 2 {
                assert!(
                    pieces.last().is_some_and(|n| *n > 0),
                    "its first piece made"
                );
                assert_eq!(sent[1]["src"][0]["mime"], HLS);
                if other {
                    assert_ne!(
                        sent[1]["src"][0]["codec"], "avc",
                        "another codec than the one that failed"
                    );
                }
                if !at_once {
                    assert_eq!(sent[1]["start"], 3.0, "from where it was");
                }
            }
        }
    }

    /// HDR to SDR, a pixel: black stays black, HDR's reference white (203 nits) a little under SDR's white, the
    /// picture's peak at SDR's white, brighter is brighter, and a BT.2020 colour BT.709 has not is clipped into it.
    #[test]
    fn hdr_is_tone_mapped_into_sdr() {
        let map = tonemap_px;
        const PQ: c_int = 16;
        const HLG: c_int = 18;
        assert_eq!(map(PQ, 1000.0, [0; 3]), [0; 3]);
        let white = map(PQ, 1000.0, [38055; 3]);
        assert!(
            white.iter().all(|v| (49000..51000).contains(v)),
            "{white:?}"
        );
        let peak = map(PQ, 1000.0, [49271; 3]);
        assert!(peak.iter().all(|v| *v > 65000), "{peak:?}");
        let dim = map(PQ, 1000.0, [33297; 3]);
        assert!(dim[0] < white[0] && dim[0] > 30000, "{dim:?}");
        // A dimmer peak (400 nits) leaves the same white brighter.
        assert!(map(PQ, 400.0, [38055; 3])[0] > white[0]);
        // Shadows keep their steps: 0.05, 0.1 and 0.5 nits each above black and apart.
        let dark: Vec<u16> = [3022, 4085, 7698]
            .iter()
            .map(|c| map(PQ, 1000.0, [*c; 3])[0])
            .collect();
        assert!(
            dark[0] > 0 && dark[0] < dark[1] && dark[1] < dark[2],
            "{dark:?}"
        );
        // Pure BT.2020 green: BT.709 green, no red nor blue.
        let green = map(PQ, 1000.0, [0, 38055, 0]);
        assert!(
            green[0] == 0 && green[2] == 0 && green[1] > 40000,
            "{green:?}"
        );
        // HLG: its nominal white (0.75) near SDR's white, black black.
        assert_eq!(map(HLG, 1000.0, [0; 3]), [0; 3]);
        let hw = map(HLG, 1000.0, [49151; 3]);
        assert!(hw.iter().all(|v| (45000..60000).contains(v)), "{hw:?}");
    }

    /// An HDR10 film re-encoded for a screen without HDR goes out in 8 bits, tagged BT.709 SDR, tone-mapped (not
    /// the washed-out picture of PQ read as gamma).
    #[test]
    fn hdr_goes_to_an_sdr_screen_tone_mapped() {
        let tools = Tools {
            hw: Vec::new(),
            soft: Some(SOFT_H264),
            device: String::new(),
            ten_bit: Vec::new(),
        };
        let mut tv = plain_tv();
        tv["hw"]["play"]["video"]
            .as_object_mut()
            .unwrap()
            .remove(HEVC);
        let (job, _) = prepare(&media("clip-hdr10.mkv"), &tv, 0, None, &tools)
            .unwrap()
            .unwrap();
        let v = job.plan.video.clone().unwrap();
        assert_eq!((v.codec.as_str(), v.bits), (AVC, 8));
        let n = job.pieces();
        let (back, pieces, _) = fetch_all(job, &(0..n).collect::<Vec<_>>());
        let b = back.probe.v.unwrap();
        assert_eq!((b.bits, b.hdr.as_str()), (8, ""), "SDR out");
        assert!(pieces.iter().all(|p| !mdat(p).is_empty()));
    }

    /// On a PC whose GPU encodes: a 10-bit HDR10 film the TV cannot play as it is is re-encoded, in 10 bits where
    /// an encoder takes them (HDR kept for a screen that shows it; none of Media Foundation's does yet). luchd's
    /// the_gpu_keeps_ten_bits_where_it_can. Not tested without one (CI).
    #[test]
    fn the_gpu_keeps_ten_bits_where_it_can() {
        let tools = Tools::here();
        if tools.hw.is_empty() {
            eprintln!("[luch-win] NOT TESTED: no GPU encoder here");
            return;
        }
        let rate = json!({"1080": 60, "720": 60, "480": 60});
        // No HEVC: the film is re-encoded, to AV1 where this GPU encodes it, else to H.264.
        let dec = |max: &str| json!({"decoder": "d", "hw": true, "max": max, "max_fps": 60, "10bit": true, "fps": rate});
        let tv = json!({"media_types": ["video/mp4", HLS],
          "hw": {"display": {"current": "1920x1080@60", "hdr": ["hdr10"]},
            "play": {"v": 1, "video": {AV1: dec("1920x1080"), AVC: dec("1920x1080")},
              "audio": {AAC: {"by": "decoder"}}}}});
        let (job, probed) = prepare(&media("clip-hdr10.mkv"), &tv, 0, None, &tools)
            .unwrap()
            .unwrap();
        assert_eq!(probed.probe.v.as_ref().map(|v| v.bits), Some(10));
        let v = job.plan.video.clone().unwrap();
        let ten = tools.ten_bit.contains(&v.codec.as_str());
        assert_eq!(
            v.bits,
            if ten { 10 } else { 8 },
            "{v:?} by {:?}",
            tools.ten_bit
        );
        let n = job.pieces();
        let (back, pieces, _) = fetch_all(job, &(0..n).collect::<Vec<_>>());
        let b = back.probe.v.unwrap();
        assert_eq!((b.codec.as_str(), b.bits), (v.codec.as_str(), v.bits));
        if ten {
            assert_eq!(b.hdr, "hdr10", "HDR kept");
        }
        assert!(pieces.iter().all(|p| !mdat(p).is_empty()));
        eprintln!(
            "[luch-win] the GPU made {} {}x{} in {} bits",
            v.codec, v.w, v.h, v.bits
        );
    }

    /// A PC with no hardware encoder (no GPU behind Media Foundation's, as on a CI runner) still converts: H.264 on
    /// the processor, OpenH264 built in, which this PC opens whatever it has.
    #[test]
    fn with_no_hardware_encoder_the_picture_goes_as_h264_on_the_processor() {
        assert_eq!(
            Tools::here().name(AVC).map(|n| n.is_empty()),
            Some(false),
            "H.264 is always there"
        );
        let tools = Tools {
            hw: Vec::new(),
            soft: Some(SOFT_H264),
            device: String::new(),
            ten_bit: Vec::new(),
        };
        let (job, _) = prepare(&media("clip-vp9.webm"), &plain_tv(), 0, None, &tools)
            .unwrap()
            .unwrap();
        let v = job.plan.video.as_ref().unwrap();
        assert_eq!(v.codec, AVC);
        let codecs = luch_proto::convert::init_codecs(&job.init(WAIT).unwrap());
        assert!(
            codecs.first().is_some_and(|c| c.starts_with("avc1.")),
            "{codecs:?}"
        );
        for i in 0..job.pieces() {
            assert!(
                !mdat(&job.piece(i, WAIT).unwrap()).is_empty(),
                "piece {i} has pictures"
            );
        }
    }

    /// A piece past the end, or a name that is none, is not there; a HEAD makes nothing.
    #[test]
    fn what_is_not_a_piece_is_not_there() {
        let (job, _) = prepare(
            &media("clip-dts.mkv"),
            &plain_tv(),
            0,
            None,
            &Tools::default(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(answer(&job, "9.m4s", false).0, 404);
        assert_eq!(answer(&job, "x.ts", false).0, 404);
        let (status, mime, body) = answer(&job, "0.m4s", true);
        assert_eq!((status, mime, body.len()), (200, "video/iso.segment", 0));
        assert_eq!(answer(&job, "index.m3u8", false).1, HLS_MIME);
    }

    /// The structs C fills are as big here as there (a smaller one here is written past: a crash).
    #[test]
    fn the_c_structs_are_as_big_here() {
        // SAFETY: no pointers.
        let (probe, cfg) = unsafe { (luch_conv_struct_size(0), luch_conv_struct_size(1)) };
        assert_eq!(
            (std::mem::size_of::<CProbe>(), std::mem::size_of::<CCfg>()),
            (probe, cfg)
        );
    }

    fn vtt1(path: &Path, index: i32) -> Result<Vec<u8>, String> {
        vtts(path, &[index], &AtomicI32::new(0)).map(|mut v| v.remove(0))
    }

    /// Both text tracks in one read are each as read alone; a read stopped ends with an error.
    #[test]
    fn subtitle_tracks_are_read_together_and_stop() {
        let path = media("clip-subs.mkv");
        let both = vtts(&path, &[2, 3], &AtomicI32::new(0)).unwrap();
        assert_eq!(both, [vtt1(&path, 2).unwrap(), vtt1(&path, 3).unwrap()]);
        assert_eq!(
            vtts(&path, &[2], &AtomicI32::new(1)).unwrap_err(),
            "stopped"
        );
    }

    /// A picture subtitle track comes out as a Matroska file of it alone, read in the same pass as the text ones: its
    /// packets as they are, its language, title and marks as the film's, with an index (Cues). luchd's.
    #[test]
    fn a_picture_track_comes_out_as_matroska() {
        let path = media("clip-subs.mkv");
        let both = vtts(&path, &[2, 4], &AtomicI32::new(0)).unwrap();
        assert_eq!(both[0], vtt1(&path, 2).unwrap());
        let mks = &both[1];
        assert_eq!(mks[..4], [0x1a, 0x45, 0xdf, 0xa3], "EBML");
        assert!(
            mks.windows(4).any(|w| w == [0x1c, 0x53, 0xbb, 0x6b]),
            "Cues"
        );
        let file = std::env::temp_dir().join(format!("luch-win-pics-{}.mks", std::process::id()));
        std::fs::write(&file, mks).unwrap();
        let p = probe(&file);
        let _ = std::fs::remove_file(&file);
        let p = p.unwrap();
        assert_eq!(
            p.probe.s,
            [SubTrack {
                codec: "application/pgs".into(),
                lang: "eng".into(),
                title: "Signs".into(),
                default: true,
                forced: true,
            }]
        );
        assert!(p.probe.v.is_none() && p.probe.a.is_empty());
        let film = probe(&path).unwrap().probe.dur;
        assert!(
            p.probe.dur > 1.0 && p.probe.dur <= film + 0.5,
            "{} of {film}",
            p.probe.dur
        );
    }

    /// SubRip's own markup and what is only text: a "<" that starts no tag, an ASS-style override, <s> and a font's
    /// tag, a byte that is no UTF-8.
    #[test]
    fn subrip_markup_and_text_apart() {
        let out = String::from_utf8(vtt1(&media("clip-subs-odd.mkv"), 0).unwrap()).unwrap();
        assert!(
            out.ends_with("00:00:01.000 --> 00:00:02.000\na &lt; b and c &gt; d x y\n\u{FFFD}\n\n"),
            "{out}"
        );
    }

    /// A file's subtitle tracks: each one's format as Media3 names it, its language, title and marks.
    #[test]
    fn probe_reads_the_subtitle_tracks() {
        let p = probe(&media("clip-subs.mkv")).unwrap();
        let s = |codec: &str, lang: &str, title: &str, default: bool, forced: bool| SubTrack {
            codec: codec.into(),
            lang: lang.into(),
            title: title.into(),
            default,
            forced,
        };
        assert_eq!(
            p.probe.s,
            [
                s("application/x-subrip", "eng", "English", false, false),
                s("text/x-ssa", "rus", "", false, false),
                s("application/pgs", "eng", "Signs", true, true),
            ]
        );
        assert_eq!(p.sub_streams, [2, 3, 4]);
        let m = probe(&media("clip-subs.mp4")).unwrap();
        assert_eq!(m.probe.s[0].codec, "application/x-quicktime-tx3g");
    }

    /// Each text format's cues as WebVTT: SubRip's italics kept and its font dropped, ASS's fields, override blocks
    /// and drawing dropped and \N a line break, MP4's timed text without its length; the time map at the pieces'
    /// shift, which is where the first piece's picture starts.
    #[test]
    fn text_subtitles_become_webvtt_on_the_pieces_times() {
        let path = media("clip-subs.mkv");
        // Where the first piece's picture starts (90 kHz, the picture's timescale): the shift, plus how far the
        // picture starts after the input does (FFmpeg's older demuxers count the sound's priming before it).
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/mp4", HLS]);
        let probed = probe(&path).unwrap();
        let plan = Plan {
            burn: None,
            video: None,
            way: Way::Remux,
            ..convert::plan(&tv, &probed.probe, 0, &Encoders::default())
        };
        let job = Job::start(&path, &probed, plan, 0, &tv, &Tools::default()).unwrap();
        let p0 = job.piece(0, WAIT).unwrap();
        let t = &tfdt(&p0)[0];
        let start = if t[0] == 1 {
            u64::from_be_bytes(t[4..12].try_into().unwrap())
        } else {
            u32::from_be_bytes(t[4..8].try_into().unwrap()) as u64
        };
        let mpegts = (LUCH_SHIFT * 90000.0).round() as u64;
        // A cue's time on the map is its time in the film plus `late`, the picture's own start: so the cue at 1 s of
        // the film is shown with the picture of 1 s.
        let late = (start - mpegts) as f64 / 90000.0;
        assert!(late < 0.1, "{late}");
        let at = |t: f64| {
            let ms = ((t + late) * 1000.0).round() as u64;
            format!(
                "{:02}:{:02}:{:02}.{:03}",
                ms / 3_600_000,
                ms / 60_000 % 60,
                ms / 1000 % 60,
                ms % 1000
            )
        };
        let head = format!("WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:{mpegts},LOCAL:00:00:00.000\n\n");
        let text = |b: Vec<u8>| String::from_utf8(b).unwrap();
        assert_eq!(
            text(vtt1(&path, 2).unwrap()),
            format!(
                "{head}{} --> {}\nHello <i>world</i> &amp; friends\n\n{} --> {}\nTwo lines,\nthe second\n\n",
                at(1.0),
                at(3.0),
                at(5.5),
                at(6.25)
            )
        );
        assert_eq!(
            text(vtt1(&path, 3).unwrap()),
            format!(
                "{head}{} --> {}\nПривет, мир\nвторая строка\n\n{} --> {}\nЗнак &lt; 5\n\n",
                at(2.0),
                at(4.0),
                at(7.0),
                at(8.0)
            )
        );
        assert!(
            vtt1(&path, 0).unwrap_err().contains("no subtitle track"),
            "the picture is none"
        );
        assert!(text(vtt1(&media("clip-subs.mp4"), 2).unwrap())
            .contains("\nHello world &amp; friends\n"));
    }

    /// A picture track with nothing in it comes out as no file, and the text tracks read with it still come; served,
    /// it is not found. luchd's.
    #[test]
    fn a_picture_track_with_nothing_in_it_is_no_file() {
        let path = media("clip-pgs-empty.mkv");
        let both = vtts(&path, &[1, 2], &AtomicI32::new(0)).unwrap();
        assert_eq!(both[0], vtt1(&path, 1).unwrap());
        assert!(both[1].is_empty());
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/mp4", HLS]);
        tv["sub_types"] = json!(["application/pgs"]);
        let probed = probe(&path).unwrap();
        let plan = convert::plan(&tv, &probed.probe, 0, &Encoders::default());
        assert_eq!(plan.pics, [1]);
        let job = Job::start(&path, &probed, plan, 0, &tv, &Tools::default()).unwrap();
        assert_eq!(answer(&job, "p1.mks", false).0, 404);
        assert_eq!(answer(&job, "s0/index.m3u8", false).0, 200);
    }

    /// To a receiver that shows picture subtitles (`sub_types`), each picture track goes beside the conversion as
    /// `p<k>.mks`, a Matroska file of it alone, named in media's `subs` with its marks; nothing burnt in. luchd's.
    #[test]
    fn picture_tracks_are_served_beside_the_film() {
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/mp4", HLS]);
        tv["sub_types"] = json!(["application/pgs"]);
        let path = media("clip-subs.mkv");
        let probed = probe(&path).unwrap();
        let plan = convert::plan(&tv, &probed.probe, 0, &Encoders::default());
        assert_eq!(
            (
                plan.way,
                plan.subs.as_slice(),
                plan.pics.as_slice(),
                plan.burn
            ),
            (Way::Remux, &[0usize, 1][..], &[2usize][..], None)
        );
        let job = Job::start(&path, &probed, plan.clone(), 0, &tv, &Tools::default()).unwrap();
        assert_eq!(job.entry(), "subs.m3u8");
        let (status, mime, body) = answer(&job, "p2.mks", false);
        assert_eq!((status, mime), (200, "video/x-matroska"));
        assert_eq!(*body, vtts(&path, &[4], &AtomicI32::new(0)).unwrap()[0]);
        assert!(
            answer(&job, "p2.mks", true).2.is_empty(),
            "a HEAD makes nothing"
        );
        for p in ["p0.mks", "p3.mks", "p02.mks", "p2.mkv"] {
            assert_eq!(answer(&job, p, false).0, 404, "{p}");
        }
        assert_eq!(
            pic_subs(|name| format!("http://h/t/{name}"), &probed, &plan),
            [
                json!({"id": "p2", "url": "http://h/t/p2.mks", "mime": "application/pgs", "lang": "eng",
                    "label": "Signs", "default": true, "forced": true})
            ]
        );
    }

    /// A conversion offers the text tracks as subtitle renditions of its master playlist, which a Luch receiver is
    /// then sent; each a playlist of one WebVTT piece.
    #[test]
    fn text_subtitles_are_renditions_of_the_master_playlist() {
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/mp4", HLS]);
        let probed = probe(&media("clip-subs.mkv")).unwrap();
        // The text tracks, not the PGS one (forced, so burnt in: a_picture_track_shown_first_is_burnt_in).
        let mut plan = convert::plan(&tv, &probed.probe, 0, &Encoders::default());
        assert_eq!(
            (plan.subs.as_slice(), plan.burn),
            (&[0usize, 1][..], Some(2))
        );
        // Here the renditions alone, the picture copied.
        plan.burn = None;
        plan.video = None;
        plan.way = Way::Remux;
        let job = Job::start(
            &media("clip-subs.mkv"),
            &probed,
            plan,
            0,
            &tv,
            &Tools::default(),
        )
        .unwrap();
        assert_eq!(job.entry(), "subs.m3u8");
        let text = |what: &str| {
            let (status, _, b) = answer(&job, what, false);
            assert_eq!(status, 200, "{what}");
            String::from_utf8(b.to_vec()).unwrap()
        };
        let master = text("master.m3u8");
        assert!(
            master.contains(
                "#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"English\",LANGUAGE=\"eng\",DEFAULT=NO,AUTOSELECT=YES,URI=\"s0/index.m3u8\"\n\
                 #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"s\",NAME=\"rus\",LANGUAGE=\"rus\",DEFAULT=NO,AUTOSELECT=YES,URI=\"s1/index.m3u8\"\n"
            ),
            "{master}"
        );
        assert!(
            master.ends_with(",SUBTITLES=\"s\"\nindex.m3u8\n"),
            "{master}"
        );
        // A Luch receiver's (one sound track here: the same).
        assert_eq!(text("subs.m3u8"), master);
        assert_eq!(answer(&job, "s1/0.vtt", false).1, "text/vtt; charset=utf-8");
        let list = text("s1/index.m3u8");
        assert_eq!(list, convert::subs_playlist(job.dur));
        let cues = text("s1/0.vtt");
        assert!(
            cues.starts_with("WEBVTT\n") && cues.contains("Привет, мир"),
            "{cues}"
        );
        for (path, why) in [
            ("s2/index.m3u8", "the picture track is no rendition"),
            ("s01/0.vtt", "a track has one name"),
            ("s0/1.vtt", "one piece"),
        ] {
            assert_eq!(answer(&job, path, false).0, 404, "{why}");
        }
    }

    /// The bitmap of a picture subtitle track blended in each encoder format, its white at SDR white, or at 203 nits
    /// in an HDR picture (PQ, HLG); around it the picture is left as it was.
    #[test]
    fn subtitle_bitmaps_are_blended_in_the_encoders_colours() {
        let blend = |fmt: i32, trc: i32| {
            let mut out = [0 as c_int; 4];
            // SAFETY: four ints written.
            unsafe { luch_conv_blend_test(fmt, trc, out.as_mut_ptr()) };
            out
        };
        assert_eq!(blend(0, 1), [235, 128, 128, 16], "yuv420p");
        assert_eq!(blend(1, 1), [235, 128, 128, 16], "nv12");
        assert_eq!(blend(2, 1), [940, 512, 512, 64], "p010");
        assert_eq!(blend(2, 16), [573, 512, 512, 64], "p010 PQ: 203 nits");
        assert_eq!(blend(2, 18), [721, 512, 512, 64], "p010 HLG: 75%");
    }

    /// A picture subtitle track shown first and marked forced is burnt in: the pieces where it shows differ from the
    /// same conversion without it, those where it does not are the same.
    #[test]
    fn a_picture_track_shown_first_is_burnt_in() {
        let path = media("clip-subs.mkv");
        let mut tv = plain_tv();
        tv["media_types"] = json!(["video/mp4", HLS]);
        let tools = Tools {
            soft: Some(SOFT_H264),
            ..Default::default()
        };
        let (burnt, probed) = prepare(&path, &tv, 0, None, &tools).unwrap().unwrap();
        assert_eq!(burnt.plan.way, Way::Video);
        assert_eq!(burnt.plan.burn, Some(2));
        assert!(
            burnt
                .plan
                .why
                .iter()
                .any(|w| w.contains("application/pgs burnt in")),
            "{:?}",
            burnt.plan.why
        );
        let plain = Job::start(
            &path,
            &probed,
            Plan {
                burn: None,
                ..burnt.plan.clone()
            },
            0,
            &tv,
            &tools,
        )
        .unwrap();
        assert_eq!(burnt.pieces(), 3);
        // Each from a run of its own: the last first, then the first.
        let pieces = |j: &Job| [2, 0].map(|i| mdat(&j.piece(i, WAIT).unwrap()));
        let (b, p) = (pieces(&burnt), pieces(&plain));
        assert_eq!(b[0], p[0], "8 s on: no subtitle shows");
        assert_ne!(b[1], p[1], "1 s to 3 s: the box is in the picture");
    }
}
