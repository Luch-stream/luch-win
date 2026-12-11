//! A cast from this PC (PROTOCOL.md 4a, 4b, 4g): photos, a video or a sound, or a PDF, handed to the receiver to
//! show by itself, the files served from here over HTTP to that receiver only. luchd's cast.rs, smaller: files only
//! (no links, subtitles or qualities), no office files (Windows has no LibreOffice to count on), the receiver given
//! by its address, and the plain control port, where the TV asks its person to Allow each connection (section 3a).

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::control::Channel;
use crate::lang::Lang;

/// The receiver takes at most so many photos in one list (PROTOCOL.md 4a).
pub const MAX_PHOTOS: usize = 200;

fn extension(p: &Path) -> String {
    p.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

/// As luchd's `mime_of`, for files.
pub fn mime(p: &Path) -> &'static str {
    match extension(p).as_str() {
        "mp4" | "m4v" | "mov" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "ts" | "m2ts" => "video/mp2t",
        "3gp" => "video/3gpp",
        // Containers few TVs list: offered as video all the same, the plan converts them (PROTOCOL.md 4b).
        "avi" => "video/x-msvideo",
        "flv" => "video/x-flv",
        "wmv" | "asf" => "video/x-ms-asf",
        "mpg" | "mpeg" | "vob" => "video/mpeg",
        "mp3" => "audio/mpeg",
        "m4a" | "m4b" => "audio/mp4",
        "aac" => "audio/aac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "heic" | "heif" => "image/heif",
        "pdf" => "application/pdf",
        _ => "",
    }
}

fn name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The message for `files`, as luchd chooses: a PDF first, then photos when all are photos, then the first video
/// or sound. `share` gives the link the receiver fetches a file by.
pub fn message(
    files: &[PathBuf],
    mut share: impl FnMut(&Path, &'static str) -> String,
) -> Result<Value, String> {
    if let Some(pdf) = files.iter().find(|f| extension(f) == "pdf") {
        return Ok(json!({"t": "doc", "url": share(pdf, "application/pdf"),
                         "mime": "application/pdf", "name": name(pdf), "page": 0}));
    }
    let photos: Vec<_> = files
        .iter()
        .filter(|f| mime(f).starts_with("image/"))
        .collect();
    let first = files
        .iter()
        .find(|f| mime(f).starts_with("video/") || mime(f).starts_with("audio/"));
    if let Some(f) = first {
        let m = mime(f);
        let title = f
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Ok(
            json!({"t": "media", "via": "sender", "src": [{"url": share(f, m), "mime": m}],
                         "title": title}),
        );
    }
    if photos.is_empty() {
        let f = files.first().ok_or("nothing to show")?;
        return Err(
            if ["doc", "docx", "odt", "ppt", "pptx", "odp", "xls", "xlsx"]
                .contains(&extension(f).as_str())
            {
                format!(
                    "{}: from Windows only PDF documents for now (save it as PDF)",
                    name(f)
                )
            } else {
                format!("{}: not a photo, video, sound or PDF", name(f))
            },
        );
    }
    let items: Vec<Value> = photos
        .into_iter()
        .take(MAX_PHOTOS)
        .map(|f| {
            let m = mime(f);
            json!({"url": share(f, m), "mime": m, "name": name(f)})
        })
        .collect();
    Ok(json!({"t": "photo", "index": 0, "items": items}))
}

/// 128 random bits as hex: the token in a file's link. RandomState is seeded from the system's random source.
pub fn token() -> String {
    let half = || {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
        );
        h.finish()
    };
    format!("{:016x}{:016x}", half(), half())
}

fn percent(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// What a `Range` header asks of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    Whole,
    /// First and last byte, inclusive (206).
    Bytes(u64, u64),
    /// Nothing the file has (416).
    Outside,
}

pub fn range(header: Option<&str>, len: u64) -> Part {
    match bytes(header, len) {
        Ok(None) => Part::Whole,
        Ok(Some((a, b))) => Part::Bytes(a, b),
        Err(()) => Part::Outside,
    }
}

fn bytes(header: Option<&str>, len: u64) -> Result<Option<(u64, u64)>, ()> {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return Ok(None);
    };
    // Several ranges are answered with the first only, as a single range is what players ask for.
    let spec = spec.split(',').next().unwrap_or("").trim();
    let (a, b) = spec.split_once('-').ok_or(())?;
    let (first, last) = match (a.trim(), b.trim()) {
        ("", n) => {
            let n: u64 = n.parse().map_err(|_| ())?;
            if n == 0 {
                return Err(());
            }
            (len.saturating_sub(n), len.wrapping_sub(1))
        }
        (a, "") => (a.parse().map_err(|_| ())?, len.wrapping_sub(1)),
        (a, b) => {
            let (a, b): (u64, u64) = (a.parse().map_err(|_| ())?, b.parse().map_err(|_| ())?);
            (a, b.min(len.wrapping_sub(1)))
        }
    };
    if len == 0 || first >= len || first > last {
        return Err(());
    }
    Ok(Some((first, last)))
}

/// `contentFeatures.dlna.org` for what plays (DLNA 7.4.1.3.17): byte seeks work (OP=01), streaming transfer, DLNA
/// 1.5 (luchd's cast.rs).
pub const DLNA_STREAM: &str =
    "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";
/// The same for a playlist converted here (PROTOCOL.md 4b): made as it is asked for, so no byte seeks; converted.
pub const DLNA_MADE: &str =
    "DLNA.ORG_OP=00;DLNA.ORG_CI=1;DLNA.ORG_FLAGS=01700000000000000000000000000000";
/// The same for a picture: no seeking, interactive transfer.
pub const DLNA_PHOTO: &str =
    "DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=00D00000000000000000000000000000";

/// One shared file: where it is, what it is, the headers sent with it (a DLNA TV's `CaptionInfo.sec`), and whether
/// it is SubRip served as WebVTT (a Chromecast's page reads WebVTT only).
#[derive(Clone)]
struct Entry {
    path: PathBuf,
    mime: String,
    headers: Vec<(String, String)>,
    vtt: bool,
    /// Made on request rather than read from `path` (a converted file's playlist and pieces, win/conv.rs): the
    /// answer to the path after the token, and whether it is a HEAD.
    made: Option<Made>,
}

type Files = Arc<Mutex<HashMap<String, Entry>>>;

/// What answers a `made` entry: the path after its token and whether it is a HEAD; its status, type and body.
pub type Made = Arc<dyn Fn(&str, bool) -> (u16, &'static str, Arc<Vec<u8>>) + Send + Sync>;

/// The files of one cast over HTTP/1.1 with Range (a player seeks), each under a random token, to `client` only.
/// TVs without Luch are answered as they ask (luchd's `cast::Server`): DLNA's content features and transfer mode, CORS
/// for a Chromecast's page.
pub struct FileServer {
    addr: SocketAddr,
    files: Files,
    stop: Arc<AtomicBool>,
}

impl Drop for FileServer {
    /// The port closes with the session (the tray runs many in one process) within 50 ms; answers under way
    /// finish. Nothing has to reach the listener to wake it, so it closes also when the network it is on went away
    /// (often why the session ended).
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl FileServer {
    /// Any free port: the link carries it, and an older cast's server may still hold another. Either family: `bind`
    /// is this PC's address the TV knows (the control connection's own), `client` the TV's; a fetch from another
    /// address of a global IPv6 client's /64 is taken too (it may fetch from a temporary address, PROTOCOL.md 2).
    pub fn start(
        bind: impl crate::addr::Local,
        client: impl Into<IpAddr>,
    ) -> io::Result<FileServer> {
        let client = crate::addr::canonical(client.into());
        let l = crate::addr::listen_on(bind)?;
        let addr = l.local_addr()?;
        let files: Files = Arc::default();
        let served = files.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        // Not blocking: the thread looks at `stop` between connections, 50 ms apart at most (and a TV's new
        // connection waits no longer).
        l.set_nonblocking(true)?;
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let (s, peer) = match l.accept() {
                    Ok(c) => c,
                    // None yet, or an error that passes (a connection reset before it was taken): wait a little.
                    Err(_) => {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                };
                if !may_fetch(peer.ip(), client) || s.set_nonblocking(false).is_err() {
                    continue;
                }
                let files = served.clone();
                std::thread::spawn(move || {
                    let _ = serve(s, &files);
                });
            }
        });
        Ok(FileServer { addr, files, stop })
    }

    /// The link the receiver fetches `path` by.
    pub fn share(&self, path: &Path, mime: &str) -> String {
        let t = token();
        let url = format!(
            "{}/{t}/{}",
            crate::addr::http_base(self.addr),
            percent(&name(path))
        );
        self.files.lock().unwrap().insert(
            t,
            Entry {
                path: path.to_path_buf(),
                mime: mime.to_string(),
                headers: Vec::new(),
                vtt: false,
                made: None,
            },
        );
        url
    }

    /// Shares what `made` answers under a new token, as `<token>/<name>` (a converted file: its playlist); the one
    /// shared that way before ends (the receiver plays one conversion at a time).
    pub fn share_made(&self, name: &str, mime: &str, made: Made) -> String {
        let t = token();
        let url = format!("{}/{t}/{name}", crate::addr::http_base(self.addr));
        let mut files = self.files.lock().unwrap();
        files.retain(|_, e| e.made.is_none());
        files.insert(
            t,
            Entry {
                path: PathBuf::new(),
                mime: mime.to_string(),
                headers: Vec::new(),
                vtt: false,
                made: Some(made),
            },
        );
        url
    }

    /// Serves the shared link `url` (a converted playlist's) under `mime` from now on: the name a DLNA TV was told in
    /// its DIDL, which some compare with the answer's Content-Type. Its playlists only; its pieces keep their own.
    pub fn set_mime(&self, url: &str, mime: &str) {
        let Some(t) = self.token_of(url) else { return };
        if let Some(e) = self.files.lock().unwrap().get_mut(&t) {
            e.mime = mime.to_string();
        }
    }

    /// Ends the conversion shared by `share_made`: its job let go, its links answered no more.
    pub fn end_made(&self) {
        self.files.lock().unwrap().retain(|_, e| e.made.is_none());
    }

    /// The token of one of our links.
    fn token_of(&self, url: &str) -> Option<String> {
        let rest = url.strip_prefix(&format!("{}/", crate::addr::http_base(self.addr)))?;
        Some(rest.split('/').next()?.to_string())
    }

    /// Adds a header to every answer for the shared link `url`.
    pub fn add_header(&self, url: &str, name: &str, value: &str) {
        let Some(t) = self.token_of(url) else { return };
        if let Some(e) = self.files.lock().unwrap().get_mut(&t) {
            e.headers.push((name.to_string(), value.to_string()));
        }
    }

    /// Serves the shared SubRip file `url` as WebVTT from now on; false when it is no SubRip file of ours.
    pub fn as_vtt(&self, url: &str) -> bool {
        let Some(t) = self.token_of(url) else {
            return false;
        };
        match self.files.lock().unwrap().get_mut(&t) {
            Some(e) if extension(&e.path) == "srt" => {
                e.vtt = true;
                e.mime = "text/vtt".into();
                true
            }
            _ => false,
        }
    }

    /// The bytes of the shared file `url` (an AirPlay device is sent a photo's bytes, not its link).
    pub fn read(&self, url: &str) -> io::Result<Vec<u8>> {
        let e = self
            .token_of(url)
            .and_then(|t| self.files.lock().unwrap().get(&t).cloned())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "not one of ours"))?;
        std::fs::read(e.path)
    }
}

/// SubRip as WebVTT: a header, and the decimal comma of the times made a point (luchd's `srt_to_vtt`).
pub fn srt_to_vtt(srt: &str) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for line in srt.trim_start_matches('\u{feff}').lines() {
        if line.contains("-->") {
            out.push_str(&line.replace(',', "."));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// What a Chromecast's page may ask before fetching (everything here is behind a token and one client anyway).
const CORS_PREFLIGHT: &str = "Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, HEAD, OPTIONS\r\n\
Access-Control-Allow-Headers: Range, Content-Type, Origin, Accept\r\nAccess-Control-Max-Age: 600\r\n";

fn serve(s: TcpStream, files: &Files) -> io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut rd = BufReader::new(s.try_clone()?);
    let mut wr = s;
    let mut request = String::new();
    rd.read_line(&mut request)?;
    let mut ranges = None;
    // What a TV without Luch asks for besides: DLNA's features and transfer mode, CORS for a page.
    let (mut dlna_features, mut transfer_mode, mut origin) = (false, None, false);
    loop {
        let mut line = String::new();
        if rd.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            if k == "range" {
                ranges = Some(v.to_string());
            } else if k == "getcontentfeatures.dlna.org" && v == "1" {
                dlna_features = true;
            } else if k == "transfermode.dlna.org" {
                transfer_mode = Some(v.to_string());
            } else if k == "origin" {
                origin = true;
            }
        }
    }
    let mut parts = request.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let token = path.trim_start_matches('/').split('/').next().unwrap_or("");
    let found = files.lock().unwrap().get(token).cloned();
    let say = |wr: &mut TcpStream, status: &str, headers: &str| {
        wr.write_all(format!("HTTP/1.1 {status}\r\n{headers}Connection: close\r\n\r\n").as_bytes())
    };
    if method == "OPTIONS" && found.is_some() {
        return say(&mut wr, "204 No Content", CORS_PREFLIGHT);
    }
    let Some(e) = found.filter(|_| method == "GET" || method == "HEAD") else {
        return say(&mut wr, "404 Not Found", "Content-Length: 0\r\n");
    };
    let mut extra = String::new();
    for (k, v) in &e.headers {
        extra.push_str(&format!("{k}: {v}\r\n"));
    }
    if dlna_features {
        let f = if e.mime.starts_with("image/") {
            DLNA_PHOTO
        } else if e.made.is_some() {
            DLNA_MADE
        } else {
            DLNA_STREAM
        };
        extra.push_str(&format!("contentFeatures.dlna.org: {f}\r\n"));
    }
    if let Some(m) = transfer_mode {
        extra.push_str(&format!("transferMode.dlna.org: {m}\r\n"));
    }
    if origin {
        extra.push_str("Access-Control-Allow-Origin: *\r\nAccess-Control-Expose-Headers: Content-Length, Content-Range, Accept-Ranges\r\n");
    }
    let mime = if e.mime.is_empty() {
        "application/octet-stream"
    } else {
        &e.mime
    };
    if let Some(made) = &e.made {
        let rest = path.trim_start_matches('/');
        let rest = rest.split_once('/').map(|(_, r)| r).unwrap_or("");
        let rest = rest.split('?').next().unwrap_or("");
        let (status, mime, body) = made(rest, method == "HEAD");
        // A playlist under the name it was told (set_mime), when one was.
        let mime = if mime.ends_with("mpegurl") && e.mime.ends_with("mpegurl") {
            e.mime.as_str()
        } else {
            mime
        };
        let status = match status {
            200 => "200 OK",
            404 => "404 Not Found",
            _ => "503 Service Unavailable",
        };
        let mut head = if mime.is_empty() {
            String::new()
        } else {
            format!("Content-Type: {mime}\r\n")
        };
        // A HEAD makes nothing, so it cannot say how long the piece will be.
        if method != "HEAD" {
            head.push_str(&format!("Content-Length: {}\r\n", body.len()));
        }
        say(&mut wr, status, &format!("{head}{extra}"))?;
        if method != "HEAD" {
            wr.write_all(&body)?;
        }
        return Ok(());
    }
    if e.vtt {
        let vtt = srt_to_vtt(&String::from_utf8_lossy(&std::fs::read(&e.path)?));
        say(
            &mut wr,
            "200 OK",
            &format!(
                "Content-Type: {mime}; charset=utf-8\r\nContent-Length: {}\r\n{extra}",
                vtt.len()
            ),
        )?;
        if method != "HEAD" {
            wr.write_all(vtt.as_bytes())?;
        }
        return Ok(());
    }
    let mut f = std::fs::File::open(&e.path)?;
    let len = f.metadata()?.len();
    let (status, first, count) = match range(ranges.as_deref(), len) {
        Part::Whole => ("200 OK", 0, len),
        Part::Bytes(a, b) => {
            extra.push_str(&format!("Content-Range: bytes {a}-{b}/{len}\r\n"));
            ("206 Partial Content", a, b - a + 1)
        }
        Part::Outside => {
            return say(
                &mut wr,
                "416 Range Not Satisfiable",
                &format!("Content-Range: bytes */{len}\r\nContent-Length: 0\r\n"),
            )
        }
    };
    say(
        &mut wr,
        status,
        &format!(
            "Content-Type: {mime}\r\nContent-Length: {count}\r\nAccept-Ranges: bytes\r\n{extra}"
        ),
    )?;
    if method == "HEAD" {
        return Ok(());
    }
    io::Seek::seek(&mut f, io::SeekFrom::Start(first))?;
    io::copy(&mut f.take(count), &mut wr)?;
    Ok(())
}

/// What a cast is doing, for the person: the TV asks them first, could not bring its screen up and waits for its
/// person to open Luch there (`tvs::words` `not_shown`; a late `Showing` follows when they do), or shows the files now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    WaitingForAllow,
    NotShown(String),
    Showing(String),
}

/// How long a sender waits for the TV's answer to a show. A TV that cannot bring its screen up says so only at about
/// 6.5 s (`screen_not_shown`, PROTOCOL.md 4, "When the screen does not come up"); its other answers come at once.
pub const FIRST_ANSWER: Duration = Duration::from_secs(10);

/// After `screen_not_shown` the TV keeps the show for a minute for its person to open Luch: the late ready, or the
/// stop that says nobody did, comes within it (some slack for the clocks).
pub const SCREEN_WAIT: Duration = Duration::from_secs(70);

/// The show waited on the TV and nobody opened Luch there (`stop` reason `screen_not_shown`).
pub const NOBODY_OPENED: &str = "nobody opened the show on the TV";

/// A cast's failure as the person reads it: the ones that are the TV's person's doing in the tray's language.
pub fn said(e: &str, lang: Lang) -> String {
    if e.contains(NOBODY_OPENED) {
        return crate::tvs::words::get(lang).nobody_opened.to_string();
    }
    e.to_string()
}

/// The person here stopped or cancelled a show while the TV waited for its own person: no news to tell.
pub const STOPPED_HERE: &str = "stopped on this PC";

/// The words for a session the TV ended with `reason`, when they are not the plain "ended": a mirror nobody opened on
/// the TV (`screen_not_shown`).
pub fn ended_words(reason: Option<&str>, lang: Lang) -> Option<&'static str> {
    (reason == Some("screen_not_shown")).then(|| crate::tvs::words::get(lang).nobody_opened)
}

/// A show's end as the person is told it when the TV said why: nobody opened it (`ended_words`), or another device
/// stopped it (`stopped_elsewhere`, PROTOCOL.md 4o), named by `by` (`Signals::stopped_by`).
pub fn ended_text(reason: Option<&str>, by: Option<&str>, lang: Lang) -> Option<String> {
    if reason == Some("stopped_elsewhere") {
        return Some(crate::show::stopped_text(by.unwrap_or(""), lang));
    }
    ended_words(reason, lang).map(String::from)
}

/// The end of a cast that another device stopped (PROTOCOL.md 4o), as `run_to` says it: this, ": ", and who.
pub const STOPPED_ELSEWHERE: &str = "another device stopped the show";

/// Who stopped a cast from another device, when `e` (a cast's end) says so: their name, empty when the TV did not
/// say.
pub fn stopped_elsewhere(e: &str) -> Option<&str> {
    e.strip_prefix(STOPPED_ELSEWHERE)?.strip_prefix(": ")
}

/// The TV's refusal of a show (an `error` for it) in words: the same whether it comes as the first answer or late.
fn refusal(answer: &Value) -> String {
    match answer["code"].as_str() {
        Some("busy") => crate::pair::TV_BUSY.into(),
        _ => answer["detail"]
            .as_str()
            .or(answer["code"].as_str())
            .unwrap_or("refused")
            .to_string(),
    }
}

/// `shown`, ended early when `stop` is set (Err(STOPPED_HERE)) while the TV waits for its person to open Luch.
pub fn shown_until(
    ch: &mut Channel,
    msg: &Value,
    step: &mut dyn FnMut(Step),
    stop: &AtomicBool,
) -> Result<(), String> {
    let ready = format!("{}_ready", msg["t"].as_str().unwrap_or(""));
    match taken(ch, msg, &ready, step)? {
        Taken::Ready => Ok(()),
        Taken::NotShown => late(ch, msg, &ready, step, stop),
    }
}

/// How a show was taken: at once, or held on the TV until its person opens Luch there (`screen_not_shown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    Ready,
    NotShown,
}

fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// The receiver asks its person about this computer and answers not_allowed until they press Allow, saying nothing
/// when they do, so the message is sent again every 1.5 s for a minute (as the Mac's Engine does); Deny closes.
pub fn shown(ch: &mut Channel, msg: &Value, step: &mut dyn FnMut(Step)) -> Result<(), String> {
    let kind = msg["t"].as_str().unwrap_or("").to_string();
    shown_as(ch, msg, &format!("{kind}_ready"), step)
}

/// `shown`, for a message whose taking is said by `ready` (`open_app` is answered by `app_opened`). A TV that could
/// not bring its screen up holds the show: the wait goes on for its late ready (`late`).
pub fn shown_as(
    ch: &mut Channel,
    msg: &Value,
    ready: &str,
    step: &mut dyn FnMut(Step),
) -> Result<(), String> {
    match taken(ch, msg, ready, step)? {
        Taken::Ready => Ok(()),
        Taken::NotShown => late(ch, msg, ready, step, &AtomicBool::new(false)),
    }
}

/// `shown_as` up to the TV's first say: its ready, or `screen_not_shown` (said as `Step::NotShown`), when the show
/// waits there for its person and the caller decides how to wait on (`late`).
pub fn taken(
    ch: &mut Channel,
    msg: &Value,
    ready: &str,
    step: &mut dyn FnMut(Step),
) -> Result<Taken, String> {
    taken_why(ch, msg, ready, step, &mut None)
}

/// `taken`, keeping the TV's refusal in `refused` (a `media` it cannot decode is sent again, converted).
pub fn taken_why(
    ch: &mut Channel,
    msg: &Value,
    ready: &str,
    step: &mut dyn FnMut(Step),
    refused: &mut Option<Value>,
) -> Result<Taken, String> {
    let kind = msg["t"].as_str().unwrap_or("").to_string();
    let until = Instant::now() + Duration::from_secs(60);
    let mut told = false;
    while Instant::now() < until {
        ch.send(msg).map_err(|e| e.to_string())?;
        let answer = loop {
            match ch.recv(FIRST_ANSWER) {
                Ok(Some(v)) if v["t"] == ready || crate::control::refuses(&v, &kind) => break v,
                Ok(Some(_)) => {}
                Ok(None) => return Err(crate::pair::REFUSED_ON_TV.into()),
                Err(e) if timed_out(&e) => return Err("the receiver did not answer".into()),
                Err(e) => return Err(e.to_string()),
            }
        };
        if answer["t"] == ready {
            step(Step::Showing(kind));
            return Ok(Taken::Ready);
        }
        if answer["code"] == "screen_not_shown" {
            step(Step::NotShown(kind));
            return Ok(Taken::NotShown);
        }
        let said = refusal(&answer);
        if answer["code"] != "not_allowed" || said.contains("refused") {
            *refused = Some(answer);
            return Err(said);
        }
        if !told {
            told = true;
            step(Step::WaitingForAllow);
        }
        std::thread::sleep(Duration::from_millis(1500));
    }
    Err(crate::pair::NOBODY_ALLOWED.into())
}

/// After `screen_not_shown`: the show is not over, the TV holds it for a minute (the files stay served, the message is
/// not sent again). Its ready comes late once the person opens Luch there (`Step::Showing`), or a stop says nobody did;
/// a late refusal (no app, a file it could not show) ends it in the words the first answer would have had. `stop`, set
/// here (the person stopped or cancelled it), ends the wait with Err(STOPPED_HERE).
pub fn late(
    ch: &mut Channel,
    msg: &Value,
    ready: &str,
    step: &mut dyn FnMut(Step),
    stop: &AtomicBool,
) -> Result<(), String> {
    late_why(ch, msg, ready, step, stop, &mut None)
}

/// `late`, with the late refusal kept in `refused` (a `cannot_decode` there is tried once more, converted to fit).
pub fn late_why(
    ch: &mut Channel,
    msg: &Value,
    ready: &str,
    step: &mut dyn FnMut(Step),
    stop: &AtomicBool,
    refused: &mut Option<Value>,
) -> Result<(), String> {
    let kind = msg["t"].as_str().unwrap_or("").to_string();
    let until = Instant::now() + SCREEN_WAIT;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(STOPPED_HERE.into());
        }
        let Some(left) = until.checked_duration_since(Instant::now()) else {
            return Err(NOBODY_OPENED.into());
        };
        match ch.recv(left.min(Duration::from_millis(250))) {
            Ok(Some(v)) if v["t"] == ready => {
                step(Step::Showing(kind));
                return Ok(());
            }
            Ok(Some(v)) if v["t"] == "stop" && v["reason"] == "screen_not_shown" => {
                return Err(NOBODY_OPENED.into())
            }
            Ok(Some(v)) if v["t"] == "stop" || v["t"] == "bye" => {
                return Err(format!(
                    "the TV stopped it ({})",
                    v["reason"].as_str().unwrap_or("bye")
                ))
            }
            Ok(Some(v))
                if v["t"] == "error"
                    && v["code"] != "screen_not_shown"
                    && (v["for"] == kind.as_str() || v["for"].is_null()) =>
            {
                let said = refusal(&v);
                *refused = Some(v);
                return Err(said);
            }
            Ok(Some(_)) => {}
            Ok(None) => return Err(crate::pair::REFUSED_ON_TV.into()),
            Err(e) if timed_out(&e) => {}
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// The plan for a file the receiver of `welcome` may not play as it is (PROTOCOL.md 4b): luch-proto's rule, as luchd
/// and the Mac take it; `failed`, the codec the TV said it cannot decode. win/conv.rs makes what it says.
pub fn plan(
    welcome: &Value,
    probe: &luch_proto::convert::Probe,
    track: usize,
    enc: &luch_proto::convert::Encoders,
    failed: Option<&str>,
) -> luch_proto::convert::Plan {
    match failed {
        Some(f) => luch_proto::convert::plan_after_failure(welcome, probe, track, enc, f),
        None => luch_proto::convert::plan(welcome, probe, track, enc),
    }
}

/// `plan` from JSON (what is in the file as luch-proto's `Probe` says it, the hardware encoders and those in 10
/// bits), as JSON: for the parity runner's driver (spec/convert.json).
pub fn plan_json(
    welcome: &Value,
    probe: &Value,
    track: usize,
    hw: &[&str],
    ten_bit: &[&str],
    failed: Option<&str>,
) -> Value {
    let probe: luch_proto::convert::Probe =
        serde_json::from_value(probe.clone()).unwrap_or_default();
    let enc = luch_proto::convert::Encoders { hw, ten_bit };
    json!(plan(welcome, &probe, track, &enc, failed))
}

/// The plan for a file on a Cast, AirPlay or DLNA TV (`tv`: its `way`, `model` and DLNA `sink`, as
/// tvs::media::welcome_of takes them), as JSON: for the parity runner's driver (spec/convert.json's `tvs`).
pub fn tv_plan_json(tv: &Value, probe: &Value, hw: &[&str], ten_bit: &[&str]) -> Value {
    let sink: Vec<String> = tv["sink"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str().map(String::from))
        .collect();
    let w = luch_proto::convert::tv_welcome(
        tv["way"].as_str().unwrap_or(""),
        tv["model"].as_str().unwrap_or(""),
        &sink,
    );
    plan_json(&w, probe, 0, hw, ten_bit, None)
}

/// The RFC 6381 names of an fMP4 init piece's tracks, as a converted playlist's master playlist gives them in its
/// CODECS (luch-proto's init_codecs; for the parity runner's driver, spec/codecs.json).
pub fn init_codecs(init: &[u8]) -> Vec<String> {
    luch_proto::convert::init_codecs(init)
}

/// A converted film's master playlist, every sound track an audio rendition and every text subtitle track a subtitle
/// one (conv::Job::master), and the name each is listed under: luch-proto's, for the parity runner's driver
/// (spec/codecs.json's `masters`).
pub use luch_proto::convert::{
    alt_name, master_playlist_alts, master_playlist_subs, sub_name, AudioAlt, SubAlt,
};

/// The local file a cast's `media` plays: the first video or sound among `files`, as `message` picks it.
pub(crate) fn media_file(files: &[PathBuf]) -> Option<PathBuf> {
    files
        .iter()
        .find(|f| mime(f).starts_with("video/") || mime(f).starts_with("audio/"))
        .cloned()
}

/// The codec a TV's refusal or error says it cannot decode (`"why":"cannot_decode"`, PROTOCOL.md 4b; "" when it
/// names none), or None for any other.
pub fn cannot_decode(v: Option<&Value>) -> Option<String> {
    let v = v.filter(|v| v["why"] == "cannot_decode")?;
    Some(v["format"]["codec"].as_str().unwrap_or("").to_string())
}

/// `base` (a `media` of `file`) converted for the receiver of `welcome` when it cannot play the file as it is
/// (win/conv.rs), its playlist shared on `server`; None when it goes as it is or cannot be converted. `failed`: the
/// codec the TV said it cannot decode.
#[cfg(windows)]
pub(crate) fn converted(
    base: &Value,
    file: &Path,
    welcome: &Value,
    failed: Option<&str>,
    server: &FileServer,
) -> Option<Value> {
    use crate::win::conv;
    static TOOLS: std::sync::OnceLock<conv::Tools> = std::sync::OnceLock::new();
    let tools = TOOLS.get_or_init(conv::Tools::here);
    match conv::prepare(file, welcome, 0, failed, tools) {
        Ok(Some((job, probed))) => {
            let j = job.clone();
            // The master playlist when the film's subtitles go beside it (its renditions), else the media playlist.
            let url = server.share_made(
                job.entry(),
                conv::HLS_MIME,
                Arc::new(move |what: &str, head: bool| conv::answer(&j, what, head)),
            );
            let mut m = base.clone();
            m["via"] = json!("sender");
            m["src"] = json!([conv::src(&url, &probed, &job.plan)]);
            // Its picture subtitle tracks beside it, for a receiver that shows them (PROTOCOL.md 4b), after the
            // sender's own.
            let base = url.strip_suffix(job.entry()).unwrap_or(&url).to_string();
            let pics = conv::pic_subs(|name| format!("{base}{name}"), &probed, &job.plan);
            if !pics.is_empty() {
                let mut subs = m["subs"].as_array().cloned().unwrap_or_default();
                subs.extend(pics);
                m["subs"] = json!(subs);
            }
            Some(m)
        }
        Ok(None) => None,
        Err(e) => {
            eprintln!("[luch-win] {}: not converted: {e}", file.display());
            None
        }
    }
}

/// A link this PC relays, converted: its playlist's server, and the link kept readable by the converter.
pub(crate) struct LinkConv {
    pub server: FileServer,
    #[cfg(windows)]
    _link: crate::win::conv::link::Link,
}

/// The file a cast's `media` (as asked, before its links were made ours) names: a link this PC is to relay, not a
/// playlist or manifest; its URL and the page's headers. luchd's media_link.
// Only the Windows build converts (link_converted); its tests run everywhere.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn relayed_file(orig: &Value) -> Option<(String, Vec<(String, String)>)> {
    if orig["t"] != "media" {
        return None;
    }
    // One file: a cast of several qualities goes as it is (luchd and the Mac convert none of them either).
    let src = orig["src"].as_array().filter(|a| a.len() == 1)?.first()?;
    let url = src["url"]
        .as_str()
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))?;
    let mime = src["mime"].as_str().unwrap_or("").to_ascii_lowercase();
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let playlist = ["mpegurl", "dash+xml"].iter().any(|m| mime.contains(m))
        || [".m3u8", ".m3u", ".mpd"].iter().any(|e| path.ends_with(e));
    if playlist {
        return None;
    }
    let headers = orig["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string())))
        .collect();
    Some((url.to_string(), headers))
}

/// `relayed` (`orig` with its links made ours) converted for the receiver of `welcome` when it cannot play the link
/// it names as it is (PROTOCOL.md 4b): the converter reads the link through `fetch`, as the relay does; its playlist
/// is served to `tv` from `me` by a server of its own, which goes with the cast.
#[cfg(windows)]
pub(crate) fn link_converted(
    orig: &Value,
    relayed: &Value,
    fetch: &Arc<dyn crate::relay::Fetch>,
    me: std::net::SocketAddr,
    tv: IpAddr,
    welcome: &Value,
) -> Option<(Value, LinkConv)> {
    let (url, headers) = relayed_file(orig)?;
    let link = crate::win::conv::link::Link::new(&url, &headers, fetch.clone());
    let server = FileServer::start(me, tv).ok()?;
    let m = converted(relayed, &link.path(), welcome, None, &server)?;
    Some((
        m,
        LinkConv {
            server,
            _link: link,
        },
    ))
}

#[cfg(not(windows))]
pub(crate) fn link_converted(
    _orig: &Value,
    _relayed: &Value,
    _fetch: &Arc<dyn crate::relay::Fetch>,
    _me: std::net::SocketAddr,
    _tv: IpAddr,
    _welcome: &Value,
) -> Option<(Value, LinkConv)> {
    None
}

/// A moved show's `start` (where the old TV was when it was asked) moved on by `took`, the time its conversion took
/// to open: the old TV played on meanwhile. Not when it was paused, nor when it starts from the beginning. Only for a
/// moved show: the callers apply it when `extra` (a move's) gave the start.
/// Whether a connection from `peer` may fetch what is shared with the TV at `client`: the same address (IPv4, an
/// IPv4-mapped one read as IPv4, link-local IPv6), or a global IPv6 one of the same /64 (the TV fetching from a
/// temporary address of its own, PROTOCOL.md 4a). The relay takes the same (relay.rs).
pub(crate) fn may_fetch(peer: IpAddr, client: IpAddr) -> bool {
    crate::addr::same_peer(peer, client)
}

pub fn started_later(msg: &mut Value, took: Duration) {
    if msg["paused"] == true {
        return;
    }
    if let Some(at) = msg["start"].as_f64().filter(|s| *s > 0.0) {
        // To the millisecond (PROTOCOL.md 4p).
        let later = at + took.as_secs_f64() * msg["rate"].as_f64().unwrap_or(1.0);
        msg["start"] = json!((later * 1000.0).round() / 1000.0);
    }
}

/// Only the Windows build has the converter's FFmpeg: elsewhere (the tests on other systems) a file goes as it is.
#[cfg(not(windows))]
pub(crate) fn converted(
    _base: &Value,
    _file: &Path,
    _welcome: &Value,
    _failed: Option<&str>,
    _server: &FileServer,
) -> Option<Value> {
    None
}

/// `converted` with the TV's connection kept while the file is probed and the converter opened (a long MPEG-TS
/// without an index is read through first): its pings are answered, and what else it says meanwhile is returned for
/// the caller to take as it comes.
fn converting(
    ch: &mut Channel,
    base: &Value,
    file: &Path,
    failed: Option<&str>,
    server: &FileServer,
) -> (Option<Value>, Vec<Value>) {
    let welcome = ch.welcome.clone();
    let mut held = Vec::new();
    let made = std::thread::scope(|sc| {
        let job = sc.spawn(|| converted(base, file, &welcome, failed, server));
        while !job.is_finished() {
            match ch.recv(Duration::from_millis(250)) {
                Ok(Some(v)) => held.push(v),
                Err(e) if timed_out(&e) => {}
                // Gone: what was being made is let go once it is.
                Ok(None) | Err(_) => break,
            }
        }
        job.join().ok().flatten()
    });
    (made, held)
}

/// Shows `files` on the receiver at `to` and serves them until it is done with them: Back on the remote, the end
/// of a video, another show taking the screen, or the receiver gone (30 s of silence, PROTOCOL.md 3). Over TLS as
/// mirroring is: a receiver not paired yet shows a code, asked for through `ui`.
pub fn run(
    to: SocketAddr,
    from: Option<IpAddr>,
    files: &[PathBuf],
    id: &str,
    host: &str,
    ui: &mut dyn crate::control::PairUi,
    step: &mut dyn FnMut(Step),
) -> Result<(), String> {
    for f in files {
        if !f.is_file() {
            return Err(format!("{}: not a file", f.display()));
        }
    }
    run_to(
        &crate::control::Target {
            to,
            tls_port: 0,
            id: String::new(),
            name: String::new(),
        },
        from,
        files,
        id,
        host,
        ui,
        step,
    )
}

/// `run` to a receiver whose id may be known: known and without TLS, it is reached at once on the plain port.
pub fn run_to(
    target: &crate::control::Target,
    from: Option<IpAddr>,
    files: &[PathBuf],
    id: &str,
    host: &str,
    ui: &mut dyn crate::control::PairUi,
    step: &mut dyn FnMut(Step),
) -> Result<(), String> {
    run_media(
        target,
        from,
        files,
        &|| json!({}),
        id,
        host,
        ui,
        step,
        &mut |_| {},
        &AtomicBool::new(false),
    )
}

/// What a cast tells while it lasts, for a show moved to another TV (handover.rs): its connection's writer once the
/// TV has taken it (commands for its tracks go on it), then every line the TV sends.
pub enum Heard<'a> {
    Taken(crate::control::Stream),
    Line(&'a Value),
}

/// `run_to`, with `extra` put into the message (a moved show's `start`, `rate`, `paused`, made once the TV is
/// connected and paired), what the TV says told to `watch`, and `stop` set here ending it: the TV is sent `stop`
/// and the files are no longer served.
#[allow(clippy::too_many_arguments)]
pub fn run_media(
    target: &crate::control::Target,
    from: Option<IpAddr>,
    files: &[PathBuf],
    extra: &dyn Fn() -> Value,
    id: &str,
    host: &str,
    ui: &mut dyn crate::control::PairUi,
    step: &mut dyn FnMut(Step),
    watch: &mut dyn FnMut(Heard),
    stop: &AtomicBool,
) -> Result<(), String> {
    let to = target.to;
    for f in files {
        if !f.is_file() {
            return Err(format!("{}: not a file", f.display()));
        }
    }
    let mut ch = Channel::connect(
        target,
        from,
        id,
        host,
        &["media", "photo"],
        crate::control::Unpaired::Pair,
        ui,
    )
    .map_err(|e| {
        if timed_out(&e) || e.kind() == io::ErrorKind::ConnectionRefused {
            format!("no receiver answers at {to}: is Luch open on the TV?")
        } else {
            format!("{to}: {e}")
        }
    })?;
    let me = ch.local_addr().map_err(|e| e.to_string())?;
    let server = FileServer::start(me, to.ip()).map_err(|e| format!("file server: {e}"))?;
    let mut base = message(files, |p, m| server.share(p, m))?;
    let extra = extra();
    if let (Some(m), Some(x)) = (base.as_object_mut(), extra.as_object()) {
        if m.get("t").and_then(Value::as_str) == Some("media") {
            m.extend(x.iter().map(|(k, v)| (k.clone(), v.clone())));
        }
    }
    // A local file the TV cannot play as it is goes converted (PROTOCOL.md 4b); once more, converted to fit, when the
    // TV says it cannot decode it after all, at once or while playing.
    let file = (base["t"] == "media").then(|| media_file(files)).flatten();
    let mut msg = base.clone();
    let mut tried = false;
    if let Some(f) = &file {
        let began = Instant::now();
        if let (Some(m), _) = converting(&mut ch, &base, f, None, &server) {
            (msg, tried) = (m, true);
            // A moved show's start (only a move gives one in `extra`) moves on by the conversion's time.
            if !extra["start"].is_null() {
                started_later(&mut msg, began.elapsed());
            }
        }
    }
    let ready = format!("{}_ready", msg["t"].as_str().unwrap_or(""));
    // Its refusal, at once or late (after screen_not_shown, once Luch is opened there), may say it cannot decode it.
    let mut refused = None;
    let shown = match taken_why(&mut ch, &msg, &ready, step, &mut refused) {
        Ok(Taken::NotShown) => late_why(&mut ch, &msg, &ready, step, stop, &mut refused),
        Ok(Taken::Ready) => Ok(()),
        Err(e) => Err(e),
    };
    if let Err(e) = shown {
        match (&file, cannot_decode(refused.as_ref())) {
            (Some(f), Some(codec)) if !tried => {
                let m = converting(&mut ch, &base, f, Some(&codec), &server)
                    .0
                    .ok_or(e)?;
                tried = true;
                msg = m;
                if taken(&mut ch, &msg, &ready, step)? == Taken::NotShown {
                    late(&mut ch, &msg, &ready, step, stop)?;
                }
            }
            _ => return Err(e),
        }
    }
    watch(Heard::Taken(ch.writer()));
    // The TV pings while it shows something: 35 s of silence is a TV gone (PROTOCOL.md 3).
    loop {
        if stop.load(Ordering::Relaxed) {
            let _ = ch.send(&json!({"t": "stop"}));
            return Ok(());
        }
        match ch.recv(Duration::from_millis(250)) {
            // The TV found out while playing that it cannot decode it: once more, converted, from where it was. Not
            // told to `watch` when it goes (a cannot_decode is not yet a refusal, PROTOCOL.md 4p).
            Ok(Some(v))
                if v["t"] == "media_state"
                    && v["state"] == "error"
                    && !tried
                    && file.is_some()
                    && cannot_decode(Some(&v)).is_some() =>
            {
                tried = true;
                let codec = cannot_decode(Some(&v)).unwrap_or_default();
                let (again, held) = converting(
                    &mut ch,
                    &base,
                    file.as_ref().unwrap(),
                    Some(&codec),
                    &server,
                );
                // What the TV said meanwhile (a Back, another show) still counts.
                for h in &held {
                    watch(Heard::Line(h));
                    if h["t"] == "stop" && h["reason"] == "stopped_elsewhere" {
                        return Err(format!(
                            "{STOPPED_ELSEWHERE}: {}",
                            crate::show::who_stopped(h)
                        ));
                    }
                    if h["t"] == "stop" || h["t"] == "bye" {
                        return Ok(());
                    }
                }
                match again {
                    Some(mut m) => {
                        if let Some(pos) = v["pos"].as_f64().filter(|p| *p > 0.0) {
                            m["start"] = json!(pos);
                        }
                        ch.send(&m).map_err(|e| e.to_string())?;
                    }
                    None => watch(Heard::Line(&v)),
                }
            }
            // Another device stopped it (PROTOCOL.md 4o): the person is told who.
            Ok(Some(v)) if v["t"] == "stop" && v["reason"] == "stopped_elsewhere" => {
                watch(Heard::Line(&v));
                return Err(format!(
                    "{STOPPED_ELSEWHERE}: {}",
                    crate::show::who_stopped(&v)
                ));
            }
            Ok(Some(v)) if v["t"] == "stop" || v["t"] == "bye" => {
                watch(Heard::Line(&v));
                return Ok(());
            }
            Ok(Some(v)) => watch(Heard::Line(&v)),
            Ok(None) => return Ok(()),
            Err(e) if timed_out(&e) && ch.quiet() < Duration::from_secs(35) => {}
            Err(e) if timed_out(&e) => return Ok(()),
            Err(e) => return Err(e.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn lo() -> IpAddr {
        IpAddr::from([127, 0, 0, 1])
    }

    /// A cast's link that is relayed and may go converted: a file, not a playlist or manifest, with the page's
    /// headers (luchd's media_link).
    #[test]
    fn a_relayed_file_is_a_file_not_a_playlist() {
        let m = |url: &str, mime: &str| json!({"t": "media", "src": [{"url": url, "mime": mime}], "headers": {"Referer": "http://site/"}});
        let (u, h) = relayed_file(&m("https://cdn.example/a.mkv?x=1", "video/x-matroska")).unwrap();
        assert_eq!(u, "https://cdn.example/a.mkv?x=1");
        assert_eq!(h, [("Referer".to_string(), "http://site/".to_string())]);
        assert!(relayed_file(&m("https://cdn.example/a.m3u8?x=1", "")).is_none());
        assert!(relayed_file(&m("https://cdn.example/a", "application/dash+xml")).is_none());
        assert!(
            relayed_file(&m("https://cdn.example/a", "application/vnd.apple.mpegurl")).is_none()
        );
        assert!(
            relayed_file(&json!({"t": "photo", "src": [{"url": "https://x/a.jpg"}]})).is_none()
        );
        let two =
            json!({"t": "media", "src": [{"url": "https://x/a.mkv"}, {"url": "https://x/b.mkv"}]});
        assert!(relayed_file(&two).is_none(), "several qualities");
    }
    use crate::control::Nobody;
    use luch_proto::control;

    /// A receiver known from discovery without TLS: one plain connection, as the fake receivers here take.
    fn known(to: SocketAddr) -> crate::control::Target {
        crate::control::Target {
            to,
            tls_port: 0,
            id: "tv".into(),
            name: "TV".into(),
        }
    }

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    fn link(p: &Path, m: &str) -> String {
        format!("http://pc/{}#{m}", name(p))
    }

    #[test]
    fn photos_a_video_or_a_pdf() {
        let m = message(&paths(&["/p/a.JPG", "/p/b.png"]), link).unwrap();
        assert_eq!(m["t"], "photo");
        assert_eq!(m["items"][1]["url"], "http://pc/b.png#image/png");
        assert_eq!(m["items"][0]["mime"], "image/jpeg");

        let m = message(&paths(&["a.jpg", "film.mkv"]), link).unwrap();
        assert_eq!(
            m["t"], "media",
            "a video among photos is played, as luchd does"
        );
        assert_eq!(m["title"], "film");
        assert_eq!(m["via"], "sender");
        assert_eq!(m["src"][0]["mime"], "video/x-matroska");

        let m = message(&paths(&["song.flac", "talk.pdf"]), link).unwrap();
        assert_eq!(m["t"], "doc");
        assert_eq!(m["name"], "talk.pdf");

        let many: Vec<_> = (0..250)
            .map(|i| PathBuf::from(format!("{i}.jpg")))
            .collect();
        assert_eq!(
            message(&many, link).unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            MAX_PHOTOS
        );
    }

    #[test]
    fn what_cannot_be_shown_from_windows() {
        let e = message(&paths(&["deck.pptx"]), link).unwrap_err();
        assert!(e.contains("save it as PDF"), "{e}");
        assert!(message(&paths(&["a.zip"]), link)
            .unwrap_err()
            .contains("not a photo"));
        assert!(message(&[], link).is_err());
        // Photos with something else among them: the photos.
        assert_eq!(
            message(&paths(&["a.jpg", "notes.txt"]), link).unwrap()["items"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn ranges() {
        assert_eq!(range(None, 100), Part::Whole);
        assert_eq!(range(Some("bytes=0-"), 100), Part::Bytes(0, 99));
        assert_eq!(range(Some("bytes=10-19"), 100), Part::Bytes(10, 19));
        assert_eq!(range(Some("bytes=90-200"), 100), Part::Bytes(90, 99));
        assert_eq!(range(Some("bytes=-10"), 100), Part::Bytes(90, 99));
        assert_eq!(range(Some("bytes=0-0,5-9"), 100), Part::Bytes(0, 0));
        assert_eq!(range(Some("bytes=100-"), 100), Part::Outside);
        assert_eq!(range(Some("bytes=5-2"), 100), Part::Outside);
        assert_eq!(range(Some("bytes=x-"), 100), Part::Outside);
        assert_eq!(range(Some("bytes=0-"), 0), Part::Outside);
    }

    #[test]
    fn tokens_differ_and_names_are_escaped() {
        assert_ne!(token(), token());
        assert_eq!(token().len(), 32);
        assert_eq!(percent("My film (1).mkv"), "My%20film%20%281%29.mkv");
        assert_eq!(percent("фото.jpg"), "%D1%84%D0%BE%D1%82%D0%BE.jpg");
    }

    fn get(url: &str, extra: &str) -> (String, Vec<u8>) {
        let rest = url.strip_prefix("http://").unwrap();
        let (host, path) = rest.split_once('/').unwrap();
        let mut s = TcpStream::connect(host).unwrap();
        write!(s, "GET /{path} HTTP/1.0\r\n{extra}\r\n").unwrap();
        let mut all = Vec::new();
        s.read_to_end(&mut all).unwrap();
        let at = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (
            String::from_utf8_lossy(&all[..at]).into_owned(),
            all[at + 4..].to_vec(),
        )
    }

    fn temp(name: &str, body: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("luch-win-test-{}", token()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    /// Over IPv6 the link names the address in brackets, without a zone (PROTOCOL.md 2), and the TV fetches it.
    #[test]
    fn an_ipv6_link_is_in_brackets_and_served() {
        let f = temp("photo.jpg", b"jpeg");
        let lo6: IpAddr = "::1".parse().unwrap();
        let srv = FileServer::start(lo6, lo6).unwrap();
        let url = srv.share(&f, "image/jpeg");
        assert!(url.starts_with("http://[::1]:"), "{url}");
        assert!(get(&url, "").0.starts_with("HTTP/1.1 200"));
        // A client by its /64: another IPv6 client, or the IPv4 one, is not served.
        let other = FileServer::start(lo6, "2001:db8::20".parse::<IpAddr>().unwrap()).unwrap();
        let url = other.share(&f, "image/jpeg");
        let host = url
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap()
            .to_string();
        let mut s = TcpStream::connect(host).unwrap();
        let _ = write!(s, "GET / HTTP/1.0\r\n\r\n");
        let mut all = Vec::new();
        let _ = s.read_to_end(&mut all);
        assert!(all.is_empty(), "not the client: closed unanswered");
        // Who may fetch: the TV's /64, not another one's.
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert!(
            may_fetch(ip("2001:db8::99"), ip("2001:db8::20")),
            "the same /64"
        );
        assert!(
            !may_fetch(ip("2001:db8:0:1::20"), ip("2001:db8::20")),
            "another /64"
        );
        assert!(
            !may_fetch(ip("fe80::2"), ip("fe80::1")),
            "link-local: the address"
        );
        assert!(may_fetch(ip("::ffff:192.168.1.20"), ip("192.168.1.20")));
        assert!(!may_fetch(ip("192.168.1.21"), ip("192.168.1.20")));
    }

    /// A session's server ends with it: the tray runs session after session in one process, and each left a thread
    /// waiting on its port, the port open to the TV and the session's links still served.
    #[test]
    fn a_dropped_server_lets_its_port_go() {
        let f = temp("cover.jpg", b"jpeg");
        let srv = FileServer::start(lo(), lo()).unwrap();
        let url = srv.share(&f, "image/jpeg");
        assert!(get(&url, "").0.starts_with("HTTP/1.1 200"));
        let addr = srv.addr;
        drop(srv);
        let until = Instant::now() + Duration::from_secs(2);
        while TcpStream::connect(addr).is_ok() {
            assert!(
                Instant::now() < until,
                "{addr} still listens after the server was dropped"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn the_server_gives_a_file_and_its_parts_to_the_receiver() {
        let f = temp("clip one.mp4", b"0123456789");
        let srv = FileServer::start(lo(), lo()).unwrap();
        let url = srv.share(&f, "video/mp4");
        assert!(url.ends_with("/clip%20one.mp4"), "{url}");
        let (head, body) = get(&url, "");
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("Content-Type: video/mp4"));
        assert_eq!(body, b"0123456789");
        let (head, body) = get(&url, "Range: bytes=2-4\r\n");
        assert!(head.starts_with("HTTP/1.1 206"), "{head}");
        assert!(head.contains("Content-Range: bytes 2-4/10"));
        assert_eq!(body, b"234");
        let (head, _) = get(&url, "Range: bytes=20-\r\n");
        assert!(head.starts_with("HTTP/1.1 416"), "{head}");
        let token = url.split('/').nth(3).unwrap();
        let wrong = url.replace(token, &"0".repeat(32));
        assert!(get(&wrong, "").0.starts_with("HTTP/1.1 404"));
    }

    /// What TVs without Luch ask of the file server (luchd's cast.rs test of the same name): DLNA's content features,
    /// CORS for a Chromecast's page (and its preflight), WebVTT made of SubRip, a header added for one link.
    #[test]
    fn a_made_playlist_is_served_under_the_name_told() {
        let srv = FileServer::start(lo(), lo()).unwrap();
        let url = srv.share_made(
            "index.m3u8",
            "application/vnd.apple.mpegurl",
            Arc::new(|what: &str, _head: bool| {
                let mime = if what.ends_with(".m3u8") {
                    "application/vnd.apple.mpegurl"
                } else {
                    "video/mp4"
                };
                (200, mime, Arc::new(b"#EXTM3U\n".to_vec()))
            }),
        );
        assert!(get(&url, "")
            .0
            .contains("Content-Type: application/vnd.apple.mpegurl\r\n"));
        srv.set_mime(&url, "application/x-mpegurl");
        for name in ["index.m3u8", "master.m3u8"] {
            let (head, _) = get(&url.replace("index.m3u8", name), "");
            assert!(
                head.contains("Content-Type: application/x-mpegurl\r\n"),
                "{name}: {head}"
            );
        }
        let (head, _) = get(&url.replace("index.m3u8", "init.mp4"), "");
        assert!(
            head.contains("Content-Type: video/mp4\r\n"),
            "pieces keep theirs: {head}"
        );
    }

    #[test]
    fn tvs_get_dlna_features_cors_and_webvtt() {
        let srv = FileServer::start(lo(), lo()).unwrap();
        let url = srv.share(&temp("a.mp4", b"0123456789"), "video/mp4");
        srv.add_header(&url, "CaptionInfo.sec", "http://127.0.0.1/s.srt");
        let (head, body) = get(
            &url,
            "getcontentFeatures.dlna.org: 1\r\ntransferMode.dlna.org: Streaming\r\n",
        );
        assert!(
            head.contains(&format!("contentFeatures.dlna.org: {DLNA_STREAM}\r\n")),
            "{head}"
        );
        assert!(head.contains("transferMode.dlna.org: Streaming"), "{head}");
        assert!(
            head.contains("CaptionInfo.sec: http://127.0.0.1/s.srt"),
            "{head}"
        );
        assert!(
            !head.contains("Access-Control"),
            "no CORS unless a page asks: {head}"
        );
        assert_eq!(body, b"0123456789");
        let photo = srv.share(&temp("a.jpg", b"x"), "image/jpeg");
        let (head, _) = get(&photo, "getcontentFeatures.dlna.org: 1\r\n");
        assert!(head.contains(DLNA_PHOTO), "{head}");
        let (head, _) = get(&url, "Origin: https://www.gstatic.com\r\n");
        assert!(
            head.contains("Access-Control-Allow-Origin: *\r\n"),
            "{head}"
        );
        let rest = url.strip_prefix("http://").unwrap();
        let (host, path) = rest.split_once('/').unwrap();
        let mut s = TcpStream::connect(host).unwrap();
        write!(s, "OPTIONS /{path} HTTP/1.0\r\nOrigin: https://www.gstatic.com\r\nAccess-Control-Request-Headers: range\r\n\r\n").unwrap();
        let mut all = String::new();
        s.read_to_string(&mut all).unwrap();
        assert!(
            all.starts_with("HTTP/1.1 204 ") && all.contains("Access-Control-Allow-Headers: Range"),
            "{all}"
        );

        let srt = srv.share(
            &temp(
                "a.en.srt",
                "\u{feff}1\r\n00:00:01,000 --> 00:00:02,500\r\nHello, world\r\n".as_bytes(),
            ),
            "application/x-subrip",
        );
        assert!(srv.as_vtt(&srt));
        assert!(!srv.as_vtt(&url), "only a SubRip file");
        assert!(!srv.as_vtt("http://127.0.0.1:1/nope/x.srt"));
        let (head, body) = get(&srt, "");
        assert!(head.contains("text/vtt"), "{head}");
        assert_eq!(
            String::from_utf8(body).unwrap(),
            "WEBVTT\n\n1\n00:00:01.000 --> 00:00:02.500\nHello, world\n"
        );
    }

    #[test]
    fn nobody_else_gets_the_files() {
        let f = temp("a.jpg", b"x");
        // The receiver is somewhere else: a connection from here is closed unanswered.
        let srv = FileServer::start(lo(), IpAddr::from([10, 0, 0, 9])).unwrap();
        let url = srv.share(&f, "image/jpeg");
        let host = url
            .strip_prefix("http://")
            .unwrap()
            .split('/')
            .next()
            .unwrap();
        let mut s = TcpStream::connect(host).unwrap();
        let _ = write!(s, "GET / HTTP/1.0\r\n\r\n");
        let mut all = Vec::new();
        let _ = s.read_to_end(&mut all);
        assert!(all.is_empty());
    }

    /// A receiver on the plain port: Allow pressed after `refusals` not_allowed answers, then it fetches the photo
    /// it was sent and the person presses Back.
    type Heard = std::thread::JoinHandle<(Vec<Value>, Vec<u8>)>;

    fn receiver(refusals: usize) -> (SocketAddr, Heard) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut got = Vec::new();
            let mut say = |v: Value| wr.write_all(control::line(&v).as_bytes()).unwrap();
            let mut left = refusals;
            let mut line = String::new();
            let mut body = Vec::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                got.push(v.clone());
                match v["t"].as_str() {
                    Some("hello") => {
                        say(json!({"t": "welcome", "v": 0, "modes": ["photo", "media"]}))
                    }
                    Some("photo") if left > 0 => {
                        left -= 1;
                        say(json!({"t": "error", "code": "not_allowed", "for": "photo",
                                   "detail": "allow this computer on the TV"}));
                    }
                    Some("photo") => {
                        say(json!({"t": "ping", "n": 7}));
                        say(json!({"t": "photo_ready"}));
                        body = get(v["items"][0]["url"].as_str().unwrap(), "").1;
                        say(json!({"t": "stop", "by": "receiver", "reason": "back"}));
                    }
                    _ => {}
                }
            }
            (got, body)
        });
        (addr, h)
    }

    /// A cast's connection keeps the tray's row of its TV current (PROTOCOL.md 4e, 4o): the welcome's levels and each
    /// show_state, as the short query leaves a TV alone while this PC is connected to it.
    #[test]
    fn a_cast_keeps_its_tvs_row_current() {
        let f = temp("IMG_3.jpg", b"jpeg bytes");
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut say = |v: Value| wr.write_all(control::line(&v).as_bytes()).unwrap();
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                match v["t"].as_str() {
                    Some("hello") => say(json!({"t": "welcome", "v": 0, "modes": ["photo"],
                        "volume": {"level": 30, "muted": false}})),
                    Some("photo") => {
                        say(
                            json!({"t": "show_state", "show": {"kind": "photo", "at": 0, "of": 1,
                            "from": {"id": "id-cast", "name": "Windows PC"}}}),
                        );
                        say(json!({"t": "photo_ready"}));
                        say(json!({"t": "stop", "by": "receiver", "reason": "back"}));
                    }
                    _ => {}
                }
            }
        });
        run_to(
            &known(addr),
            None,
            &[f],
            "id-cast",
            "Windows PC",
            &mut Nobody,
            &mut |_| {},
        )
        .unwrap();
        tv.join().unwrap();
        assert_eq!(
            crate::levels::board().row_text(&crate::levels::key(&addr), "id-cast"),
            "🔊 30% · ▶ showing photos 1/1 from this device"
        );
    }

    /// Another device stops the cast (PROTOCOL.md 4o): the end names who; a refusal of another request on the
    /// connection (a media_cmd) meanwhile is not the show's answer.
    #[test]
    fn a_cast_stopped_from_another_device_says_who() {
        let f = temp("IMG_2.jpg", b"jpeg bytes");
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut say = |v: Value| wr.write_all(control::line(&v).as_bytes()).unwrap();
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                match v["t"].as_str() {
                    Some("hello") => say(json!({"t": "welcome", "v": 0, "modes": ["photo"]})),
                    Some("photo") => {
                        say(json!({"t": "error", "code": "cannot", "for": "media_cmd"}));
                        say(json!({"t": "photo_ready"}));
                        say(
                            json!({"t": "stop", "by": "receiver", "reason": "stopped_elsewhere",
                                   "who": " Phone\n"}),
                        );
                    }
                    _ => {}
                }
            }
        });
        let mut steps = Vec::new();
        let e = run_to(
            &known(addr),
            None,
            &[f],
            "id-1",
            "Windows PC",
            &mut Nobody,
            &mut |s| steps.push(s),
        )
        .unwrap_err();
        assert_eq!(steps, [Step::Showing("photo".into())]);
        assert_eq!(stopped_elsewhere(&e), Some("Phone"));
        assert!(crate::pair::persons_answer(&e), "no error report: {e}");
        assert_eq!(stopped_elsewhere("the TV refused"), None);
        assert_eq!(
            ended_text(Some("stopped_elsewhere"), Some("Phone"), Lang::En).as_deref(),
            Some("Phone stopped the show")
        );
        assert_eq!(
            ended_text(Some("stopped_elsewhere"), None, Lang::En).as_deref(),
            Some("Another device stopped the show")
        );
        assert_eq!(ended_text(Some("back"), None, Lang::En), None);
        tv.join().unwrap();
    }

    #[test]
    fn a_cast_waits_for_allow_shows_and_ends_with_back() {
        let f = temp("IMG_1.jpg", b"jpeg bytes");
        let (addr, rx) = receiver(1);
        let mut steps = Vec::new();
        run_to(
            &known(addr),
            None,
            &[f],
            "id-1",
            "Windows PC",
            &mut Nobody,
            &mut |s| steps.push(s),
        )
        .unwrap();
        assert_eq!(
            steps,
            [Step::WaitingForAllow, Step::Showing("photo".into())]
        );
        let (got, body) = rx.join().unwrap();
        let kinds: Vec<_> = got.iter().map(|v| v["t"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["hello", "photo", "photo", "pong"]);
        // `show`: the TV's show_state on it, for the tray's line of what it shows (PROTOCOL.md 4o).
        assert_eq!(got[0]["want"], json!(["media", "photo", "show"]));
        assert_eq!(got[0]["name"], "Windows PC");
        assert_eq!(body, b"jpeg bytes");
    }

    /// A TV whose screen does not come up (PROTOCOL.md 4, "When the screen does not come up"): it says so after
    /// `after`, fetches the photo meanwhile, then `late` is what comes once the person did or did not open Luch.
    fn not_shown_receiver(after: Duration, late: Value) -> (SocketAddr, Heard) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut got = Vec::new();
            let mut say = |v: Value| wr.write_all(control::line(&v).as_bytes()).unwrap();
            let mut line = String::new();
            let mut body = Vec::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                got.push(v.clone());
                match v["t"].as_str() {
                    Some("hello") => {
                        say(json!({"t": "welcome", "v": 0, "modes": ["photo", "media"]}))
                    }
                    Some("photo") => {
                        std::thread::sleep(after);
                        say(json!({"t": "error", "code": "screen_not_shown", "for": "photo"}));
                        // The show is not over: the files are still served while the TV waits.
                        body = get(v["items"][0]["url"].as_str().unwrap(), "").1;
                        say(json!({"t": "ping", "n": 3}));
                        if late.is_null() {
                            continue;
                        }
                        say(late.clone());
                        if late["t"] != "stop" && late["t"] != "error" {
                            say(json!({"t": "stop", "by": "receiver", "reason": "back"}));
                        }
                    }
                    _ => {}
                }
            }
            (got, body)
        });
        (addr, h)
    }

    #[test]
    fn the_first_answer_is_waited_for_past_six_and_a_half_seconds() {
        // The TV says screen_not_shown at about 6.5 s: a sender waiting 5 s gave up before it.
        assert!(FIRST_ANSWER >= Duration::from_secs(10));
        let f = temp("IMG_late.jpg", b"late jpeg");
        let (addr, rx) =
            not_shown_receiver(Duration::from_millis(5600), json!({"t": "photo_ready"}));
        let mut steps = Vec::new();
        run_to(
            &known(addr),
            None,
            &[f],
            "id-1",
            "PC",
            &mut Nobody,
            &mut |s| steps.push(s),
        )
        .unwrap();
        assert_eq!(
            steps,
            [
                Step::NotShown("photo".into()),
                Step::Showing("photo".into())
            ]
        );
        let (got, body) = rx.join().unwrap();
        assert_eq!(body, b"late jpeg");
        let kinds: Vec<_> = got.iter().map(|v| v["t"].as_str().unwrap()).collect();
        // Sent once: the TV holds the show, it is not asked again.
        assert_eq!(kinds, ["hello", "photo", "pong"]);
    }

    #[test]
    fn nobody_opening_the_show_ends_it_in_words() {
        let f = temp("IMG_nobody.jpg", b"x");
        let (addr, _rx) = not_shown_receiver(
            Duration::ZERO,
            json!({"t": "stop", "by": "receiver", "reason": "screen_not_shown"}),
        );
        let mut steps = Vec::new();
        let e = run_to(
            &known(addr),
            None,
            &[f],
            "id-1",
            "PC",
            &mut Nobody,
            &mut |s| steps.push(s),
        )
        .unwrap_err();
        assert_eq!(e, NOBODY_OPENED);
        assert!(crate::pair::persons_answer(&e));
        assert_eq!(steps, [Step::NotShown("photo".into())]);
    }

    #[test]
    fn the_words_for_a_screen_not_shown() {
        let en = crate::tvs::words::get(Lang::En);
        let ru = crate::tvs::words::get(Lang::Ru);
        let uk = crate::tvs::words::get(Lang::Uk);
        assert_eq!(
            en.not_shown,
            "The TV did not open the player. Open Luch on the TV and the show opens (it waits a minute). \
             To have it open by itself: Luch's settings on the TV, \"Open shows by itself\"."
        );
        // One text on every platform, a colon where a dash was.
        assert_eq!(
            ru.not_shown,
            "ТВ не открыл плеер. Откройте Луч на ТВ: показ откроется сам (ждёт минуту). Чтобы открывалось \
             без этого: на ТВ Луч → Настройки → «Открывать показ самому»."
        );
        assert_eq!(
            uk.not_shown,
            "ТБ не відкрив плеєр. Відкрийте Luch на ТБ: показ відкриється сам (чекає хвилину). Щоб відкривалося \
             без цього: на ТБ Luch → Налаштування → «Відкривати показ самому»."
        );
        assert_eq!(en.nobody_opened, "Nobody opened the show on the TV");
        assert_eq!(ru.nobody_opened, "Никто не открыл показ на ТВ");
        assert_eq!(uk.nobody_opened, "Ніхто не відкрив показ на ТБ");
        assert_eq!(said(NOBODY_OPENED, Lang::Ru), "Никто не открыл показ на ТВ");
        assert_eq!(
            said(NOBODY_OPENED, Lang::Uk),
            "Ніхто не відкрив показ на ТБ"
        );
        assert_eq!(said("other", Lang::Ru), "other");
        // A mirror the TV ended because nobody opened it: the same words, not "ended".
        assert_eq!(
            ended_words(Some("screen_not_shown"), Lang::Ru),
            Some("Никто не открыл показ на ТВ")
        );
        assert_eq!(
            ended_words(Some("screen_not_shown"), Lang::En),
            Some("Nobody opened the show on the TV")
        );
        assert_eq!(ended_words(Some("back"), Lang::En), None);
        assert_eq!(ended_words(None, Lang::En), None);
    }

    #[test]
    fn a_late_error_ends_the_show_in_its_own_words() {
        let f = temp("IMG_err.jpg", b"x");
        let (addr, _rx) = not_shown_receiver(
            Duration::ZERO,
            json!({"t": "error", "code": "busy", "for": "photo"}),
        );
        let began = Instant::now();
        let e = run_to(
            &known(addr),
            None,
            &[f],
            "id-1",
            "PC",
            &mut Nobody,
            &mut |_| {},
        )
        .unwrap_err();
        // As the first answer would have said it, and at once, not as "nobody opened" a minute later.
        assert_eq!(e, crate::pair::TV_BUSY);
        assert!(began.elapsed() < Duration::from_secs(10));
    }

    /// A TV that held the show (screen_not_shown) and, once Luch is opened there, says it cannot decode the file gets
    /// it once more, converted to fit (PROTOCOL.md 4b), as one that says so at once does.
    #[cfg(windows)]
    #[test]
    fn a_late_cannot_decode_is_tried_once_more_converted() {
        let dir = std::env::temp_dir().join(format!("luch-win-late-{}", token()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("clip-hevc.mkv");
        std::fs::write(&f, include_bytes!("../tests/media/clip-hevc.mkv")).unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut got = Vec::new();
            let mut say = |v: Value| wr.write_all(control::line(&v).as_bytes()).unwrap();
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                match v["t"].as_str() {
                    Some("hello") => say(json!({"t": "welcome", "v": 0, "modes": ["media"],
                        "media_types": ["video/mp4", "video/x-matroska", "application/vnd.apple.mpegurl"],
                        "hw": {"display": {"current": "1920x1080@60"}, "play": {"v": 1, "video": {
                            "video/avc": {"decoder": "a", "hw": true, "max": "1920x1080", "max_fps": 60,
                                "fps": {"1080": 60, "720": 60, "480": 60}},
                            "video/hevc": {"decoder": "h", "hw": true, "max": "1920x1080", "max_fps": 60,
                                "fps": {"1080": 60, "720": 60, "480": 60}}},
                            "audio": {"audio/mp4a-latm": {"by": "decoder"}, "audio/opus": {"by": "decoder"}}}}})),
                    Some("media") if got.is_empty() => {
                        got.push(v);
                        say(json!({"t": "error", "code": "screen_not_shown", "for": "media"}));
                        say(
                            json!({"t": "error", "code": "cannot_play", "why": "cannot_decode",
                            "format": {"codec": "video/hevc"}, "for": "media"}),
                        );
                    }
                    Some("media") => {
                        got.push(v);
                        say(json!({"t": "media_ready"}));
                        say(json!({"t": "stop", "by": "receiver", "reason": "back"}));
                    }
                    _ => {}
                }
            }
            got
        });
        run_to(
            &known(addr),
            None,
            &[f],
            "id-1",
            "PC",
            &mut Nobody,
            &mut |_| {},
        )
        .unwrap();
        let got = h.join().unwrap();
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(
            !got[0].to_string().contains(".m3u8"),
            "the file as it is first: {}",
            got[0]
        );
        assert!(
            got[1]["src"][0]["url"]
                .as_str()
                .is_some_and(|u| u.ends_with("/index.m3u8")),
            "then converted: {}",
            got[1]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_stop_here_ends_the_wait_without_words() {
        let f = temp("IMG_stop.jpg", b"x");
        let (addr, _rx) = not_shown_receiver(Duration::ZERO, Value::Null);
        let mut ch = Channel::connect(
            &known(addr),
            None,
            "id-1",
            "PC",
            &["photo"],
            crate::control::Unpaired::Pair,
            &mut Nobody,
        )
        .unwrap();
        let me = ch.local_ip().unwrap();
        let server = FileServer::start(me, addr.ip()).unwrap();
        let msg = message(&[f], |p, m| server.share(p, m)).unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            s.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let began = Instant::now();
        let mut steps = Vec::new();
        let e = shown_until(&mut ch, &msg, &mut |s| steps.push(s), &stop).unwrap_err();
        assert_eq!(e, STOPPED_HERE);
        assert!(crate::pair::persons_answer(&e));
        assert_eq!(said(&e, Lang::Ru), STOPPED_HERE);
        assert!(began.elapsed() < Duration::from_secs(10));
        assert_eq!(steps, [Step::NotShown("photo".into())]);
    }

    #[test]
    fn a_refusal_is_said() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                let answer = match v["t"].as_str() {
                    Some("hello") => json!({"t": "welcome", "v": 0}),
                    _ => json!({"t": "error", "code": "busy", "for": "media"}),
                };
                wr.write_all(control::line(&answer).as_bytes()).unwrap();
            }
        });
        let f = temp("song.mp3", b"id3");
        let e = run_to(
            &known(addr),
            None,
            &[f],
            "id-1",
            "PC",
            &mut Nobody,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(e.contains("showing something else"), "{e}");
        let e = run(
            addr,
            None,
            &[PathBuf::from("/no/such.jpg")],
            "id-1",
            "PC",
            &mut Nobody,
            &mut |_| {},
        )
        .unwrap_err();
        assert!(e.contains("not a file"), "{e}");
    }

    /// AVI, FLV, WMV/ASF and MPEG program streams are offered as video (PROTOCOL.md 4b); the plan converts them.
    #[test]
    fn odd_containers_are_video() {
        for (f, m) in [
            ("a.avi", "video/x-msvideo"),
            ("a.flv", "video/x-flv"),
            ("a.wmv", "video/x-ms-asf"),
            ("a.asf", "video/x-ms-asf"),
            ("a.mpg", "video/mpeg"),
            ("a.vob", "video/mpeg"),
        ] {
            assert_eq!(mime(Path::new(f)), m, "{f}");
        }
    }

    /// A moved show converted starts where the old TV is by then, not where it was asked: unless it was paused.
    #[test]
    fn a_moved_show_starts_later_by_its_conversion() {
        let mut m = json!({"t": "media", "start": 100.0});
        started_later(&mut m, Duration::from_secs(3));
        assert_eq!(m["start"], 103.0);
        let mut m = json!({"t": "media", "start": 100.0, "rate": 2.0});
        started_later(&mut m, Duration::from_secs(3));
        assert_eq!(m["start"], 106.0);
        let mut m = json!({"t": "media", "start": 100.0, "paused": true});
        started_later(&mut m, Duration::from_secs(3));
        assert_eq!(m["start"], 100.0);
        let mut m = json!({"t": "media"});
        started_later(&mut m, Duration::from_secs(3));
        assert!(m["start"].is_null());
    }
}
