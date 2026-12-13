//! "Report a problem…" (the tray's form, `luch-win report`): what went wrong, in the person's words, with this PC's
//! facts, the paired TVs' logs and kept reports in a zip, and the files the person attached, sent to the developers'
//! GlitchTip as PROTOCOL.md 6b says, the way luchd's report_send.rs does: one Sentry event (a new event id each send,
//! the report's id in its `report` tag), the small files in it (base64 in `extra`), the others PUT to luch-files next
//! to GlitchTip once the event is in, each tried again after the pause its answer calls for
//! (luch_proto::report_files: the plan, the names, `next`, `describe`). A file over 1 MiB is asked about first
//! (`OPTIONS <its address>?size=N`), so a refusal is not heard as a write cut short. GlitchTip throws Sentry
//! `attachment` items away, so none is sent.
//!
//! The HTTP goes through WinHTTP on Windows (the system's proxy and certificates, win/http.rs) and over plain HTTP in
//! the tests ([`Plain`]), as crash.rs posts. A report joining a TV's (PROTOCOL.md 6d, ask.rs) carries the TV's report
//! id instead of a new one: its own event, its own files, one number for both. Nothing is sent by itself; without a
//! DSN the zip is only saved.

use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use luch_proto::report_files as rules;
use rules::{Next, Reply, Way};
use serde_json::{json, Map, Value};

use crate::crash::{envelope, utc, Dsn};

/// Each text in the event at most (its tail), and all of them: GlitchTip takes events up to 1 MB.
const EACH: usize = 64 * 1024;
const TOTAL: usize = 700 * 1024;
/// An answer's body is read up to this much: luch-files' and GlitchTip's are small JSON.
const ANSWER_MAX: u64 = 64 * 1024;
/// An exchange that makes no progress (nothing more of the file taken, no answer) for this long is a network error.
pub const STALL: Duration = Duration::from_secs(60);

/// The number the person is shown: `LUCH-` and the report id's first 8 digits.
pub use rules::number;

/// A new report id (PROTOCOL.md 6b): 32 lowercase hex digits, made when the form opens.
pub fn new_report_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

// ---------- HTTP ----------

/// What a server answered.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Answer {
    pub status: u16,
    pub retry_after: Option<String>,
    pub body: String,
}

/// A request's body.
pub enum Body<'a> {
    None,
    Bytes(&'a [u8]),
    /// So many bytes read from here as they are sent (a file, never all in memory).
    Stream(&'a mut dyn Read, u64),
}

impl Body<'_> {
    fn len(&self) -> Option<u64> {
        match self {
            Body::None => None,
            Body::Bytes(b) => Some(b.len() as u64),
            Body::Stream(_, n) => Some(*n),
        }
    }
}

/// One HTTP exchange: Err is a network error (no answer: the connection failed, broke or stalled).
pub trait Http {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Body<'_>,
    ) -> Result<Answer, String>;
}

/// HTTP/1.1 over a plain TCP connection, one connection per request: the tests' (and any non-Windows build's).
pub struct Plain {
    /// No progress for this long is a network error.
    pub stall: Duration,
}

impl Default for Plain {
    fn default() -> Self {
        Plain { stall: STALL }
    }
}

/// The value of header `name` (lowercase) in a response's head.
fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

impl Http for Plain {
    fn request(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Body<'_>,
    ) -> Result<Answer, String> {
        let (tls, host, port, path) = crate::relay::split_url(url).ok_or("not a URL")?;
        if tls {
            return Err("HTTPS goes through WinHTTP, on Windows only".into());
        }
        let addrs = (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|e| e.to_string())?;
        let mut last = "no address".to_string();
        let mut tcp = None;
        for a in addrs {
            match TcpStream::connect_timeout(&a, self.stall) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => last = e.to_string(),
            }
        }
        let mut tcp = tcp.ok_or(last)?;
        let _ = tcp.set_read_timeout(Some(self.stall));
        let _ = tcp.set_write_timeout(Some(self.stall));
        let host_header = if port == 80 {
            host.clone()
        } else {
            format!("{host}:{port}")
        };
        let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\n");
        for (k, v) in headers {
            head.push_str(&format!("{k}: {}\r\n", v.replace(['\r', '\n'], "")));
        }
        if let Some(n) = body.len() {
            head.push_str(&format!("Content-Length: {n}\r\n"));
        }
        head.push_str("Connection: close\r\n\r\n");
        let net = |e: io::Error| e.to_string();
        tcp.write_all(head.as_bytes()).map_err(net)?;
        match body {
            Body::None => {}
            Body::Bytes(b) => tcp.write_all(b).map_err(net)?,
            Body::Stream(r, n) => {
                let copied = io::copy(&mut r.take(n), &mut tcp).map_err(net)?;
                if copied != n {
                    return Err("the file ended early".into());
                }
            }
        }
        tcp.flush().map_err(net)?;
        let mut got = Vec::new();
        let mut buf = [0u8; 8192];
        let end = loop {
            if let Some(i) = got.windows(4).position(|w| w == b"\r\n\r\n") {
                break i;
            }
            if got.len() > 64 * 1024 {
                return Err("no HTTP answer".into());
            }
            match tcp.read(&mut buf) {
                Ok(0) => return Err("the connection closed without an answer".into()),
                Ok(n) => got.extend(&buf[..n]),
                Err(e) => return Err(e.to_string()),
            }
        };
        let head = String::from_utf8_lossy(&got[..end]).to_string();
        let status: u16 = head
            .split_whitespace()
            .nth(1)
            .and_then(|c| c.parse().ok())
            .ok_or_else(|| "no HTTP answer".to_string())?;
        let mut rest = got[end + 4..].to_vec();
        let want = header(&head, "content-length")
            .and_then(|l| l.parse::<u64>().ok())
            .unwrap_or(ANSWER_MAX)
            .min(ANSWER_MAX) as usize;
        while rest.len() < want {
            match tcp.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => rest.extend(&buf[..n]),
                Err(e) => return Err(e.to_string()),
            }
        }
        rest.truncate(want);
        Ok(Answer {
            status,
            retry_after: header(&head, "retry-after").map(str::to_string),
            body: String::from_utf8_lossy(&rest).into_owned(),
        })
    }
}

/// This build's way: WinHTTP on Windows, plain HTTP elsewhere.
pub fn http() -> Box<dyn Http> {
    #[cfg(windows)]
    return Box::new(crate::win::http::Client);
    #[cfg(not(windows))]
    Box::new(Plain::default())
}

// ---------- the report ----------

/// A file the person attached: where it is, its name as they see it, and its size and time when attached (one changed
/// since is not sent).
#[derive(Clone, Debug, PartialEq)]
pub struct Attached {
    pub path: PathBuf,
    pub name: String,
    pub bytes: u64,
    pub mtime: Option<SystemTime>,
    /// Why it cannot go (empty, not a file, gone): it stays a row of the report, not sent.
    pub problem: Option<String>,
}

/// The files picked, each attached or kept with its problem, so one bad file never stops the report.
pub fn attach_each(paths: &[PathBuf]) -> Vec<Attached> {
    paths
        .iter()
        .map(|p| {
            attach(p).unwrap_or_else(|why| Attached {
                path: p.clone(),
                name: p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "file".into()),
                bytes: 0,
                mtime: None,
                problem: Some(why),
            })
        })
        .collect()
}

/// Whether a file may be attached: a plain file (not a folder, not a link), not empty. Its facts as of now.
pub fn attach(path: &Path) -> Result<Attached, String> {
    let shown = path.display();
    let md = std::fs::symlink_metadata(path).map_err(|_| format!("{shown} is not a file"))?;
    if !md.file_type().is_file() {
        return Err(format!("{shown} is not a file"));
    }
    if md.len() == 0 {
        return Err(format!("{shown} is empty"));
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    Ok(Attached {
        path: path.to_path_buf(),
        name,
        bytes: md.len(),
        mtime: md.modified().ok(),
        problem: None,
    })
}

/// A report made: what goes in its event and its files.
#[derive(Clone, Debug, Default)]
pub struct Made {
    /// What went wrong, in the person's words.
    pub what: String,
    /// The zip's texts (name, text), about.txt first: their tails go in the event too.
    pub texts: Vec<(String, String)>,
    /// "luch-win/0.6.4".
    pub app: String,
    pub os: String,
    pub kernel: String,
    pub arch: String,
    /// The paired TVs' models whose logs are in it.
    pub models: Vec<String>,
    /// The report's id: this PC's own, or the TV's this report joins (6d).
    pub report: String,
    /// The zip of the texts, and the name it is shown and sent under.
    pub zip: PathBuf,
    pub zip_name: String,
    /// The person's files, in their order.
    pub attached: Vec<Attached>,
}

/// At most `max` bytes of `s`'s end, from a char boundary.
fn tail(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut i = s.len() - max;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    &s[i..]
}

/// A tag's value: one line, 200 characters at most (Sentry's limit).
fn tag(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(200)
        .collect()
}

/// The event of a report: titled by what went wrong's first line, the texts' tails in `extra` within what `files`
/// (the base64 of the files in it) leaves of the event's room.
pub fn event(m: &Made, event_id: &str, now: u64, files: usize) -> Value {
    let first = m.what.trim().lines().next().unwrap_or("").trim();
    let title: String = first.chars().take(100).collect();
    let mut tags = Map::new();
    for (k, v) in [
        ("app", m.app.clone()),
        ("os", m.os.clone()),
        ("receivers", m.models.join("; ")),
    ] {
        if !v.is_empty() {
            tags.insert(k.into(), json!(tag(&v)));
        }
    }
    let mut extra = Map::new();
    let mut left = TOTAL.saturating_sub(files);
    let what = tail(m.what.trim(), EACH.min(left));
    left -= what.len();
    extra.insert("what happened".into(), json!(what));
    for (name, text) in &m.texts {
        let t = tail(text, EACH.min(left));
        left -= t.len();
        extra.insert(name.clone(), json!(t));
    }
    let version = m.app.split('/').nth(1).unwrap_or("?");
    json!({
        "event_id": event_id,
        "timestamp": now,
        "level": "info",
        "platform": "other",
        "logger": "luch.report",
        "message": if title.is_empty() { "Problem report".to_string() } else { format!("Problem report: {title}") },
        "release": format!("luch-win@{version}"),
        "environment": crate::crash::ENVIRONMENT,
        "tags": tags,
        "contexts": {
            "os": {"name": m.os, "kernel_version": m.kernel},
            "device": {"arch": m.arch},
        },
        "extra": extra,
    })
}

/// GlitchTip's answer to the event, for the person: nothing on a 2xx, else why not.
pub fn event_answer(a: &Answer) -> Result<(), String> {
    let status = a.status;
    if (200..300).contains(&status) {
        return Ok(());
    }
    let detail = match serde_json::from_str::<Value>(&a.body) {
        Ok(v) => tag(v["detail"].as_str().or(v["error"].as_str()).unwrap_or("")),
        Err(_) => tag(&a.body),
    };
    Err(match status {
        429 => format!(
            "the developers' server takes no more reports now, try again {}",
            match a
                .retry_after
                .as_deref()
                .and_then(|s| s.trim().parse::<u64>().ok())
            {
                Some(s) if s >= 90 => format!("in {} min", s.div_ceil(60)),
                Some(s) => format!("in {s} s"),
                None => "later".into(),
            }
        ),
        401 | 403 => {
            format!("the developers' server did not take this build's key (HTTP {status})")
        }
        413 => "the report is too big for the developers' server".into(),
        _ if detail.is_empty() => format!("the developers' server answered HTTP {status}"),
        _ => format!("the developers' server answered HTTP {status}: {detail}"),
    })
}

/// A file's SHA-256 in hex (only for a 409: a lost answer told from another file of that name).
fn sha256(path: &Path) -> String {
    let Ok(mut f) = std::fs::File::open(path) else {
        return String::new();
    };
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => ctx.update(&buf[..n]),
            Err(_) => return String::new(),
        }
    }
    crate::pair::hex(ctx.finish().as_ref())
}

/// An answer of luch-files as `next` reads it: a 409's sha256 compared with the file's own.
fn reply(a: Result<Answer, String>, path: &Path) -> Reply {
    match a {
        Err(_) => Reply::Network,
        Ok(a) => {
            let sha = if a.status == 409 {
                sha256(path)
            } else {
                String::new()
            };
            rules::reply(a.status, &a.body, a.retry_after.as_deref(), &sha)
        }
    }
}

/// One file to luch-files, with its retries: Ok, or why not and whether the event's files after it are left out too.
/// A file over CHECK_OVER is asked about first (`OPTIONS ...?size=N`): a 2xx, 405 or 501 lets the PUT go, and 405 or
/// 501 (a service without the question) sets `no_check` for the rest of the report; any other answer is the file's
/// own. A retry after the PUT's 429 or 503 goes straight to the PUT (`ask_again_after`). `pause` waits so many
/// seconds (the tests only note them).
pub fn upload(
    http: &dyn Http,
    url: &str,
    path: &Path,
    bytes: u64,
    pause: &dyn Fn(u64),
    no_check: &mut bool,
) -> Result<(), (String, bool)> {
    let mut retries = 0;
    let mut ask = bytes > rules::CHECK_OVER;
    loop {
        let mut r = None;
        if ask && !*no_check {
            match reply(
                http.request("OPTIONS", &format!("{url}?size={bytes}"), &[], Body::None),
                path,
            ) {
                Reply::Answer { status, .. } if rules::check_lets_put(status) => {
                    *no_check = rules::check_unknown(status);
                }
                a => r = Some(a),
            }
        }
        let r = match r {
            Some(r) => r,
            None => {
                let mut f = std::fs::File::open(path)
                    .map_err(|e| (format!("cannot read it: {e}"), false))?;
                let a = http.request(
                    "PUT",
                    url,
                    &[("Content-Type", "application/octet-stream".into())],
                    Body::Stream(&mut f, bytes),
                );
                let r = reply(a, path);
                ask = bytes > rules::CHECK_OVER && rules::ask_again_after(&r);
                r
            }
        };
        match rules::next(&r, retries) {
            Next::Done => return Ok(()),
            Next::Retry(s) => {
                pause(s);
                retries += 1;
            }
            // The server's words as one short line, for the log and the person.
            Next::Failed { stop_rest } => return Err((tag(&rules::why(&r)), stop_rest)),
        }
    }
}

/// A file as it is now, if it is the one attached: its size, else why it is not sent.
fn still(a: &Attached) -> Result<u64, String> {
    if let Some(why) = &a.problem {
        return Err(why.clone());
    }
    let md = std::fs::symlink_metadata(&a.path).map_err(|e| format!("cannot read it: {e}"))?;
    if !md.file_type().is_file() {
        return Err("cannot read it: not a file any more".into());
    }
    if md.len() != a.bytes || md.modified().ok() != a.mtime {
        return Err("it changed after it was attached: attach it again".into());
    }
    Ok(a.bytes)
}

/// Exactly `bytes` of a file, or why not.
fn read_exactly(path: &Path, bytes: u64) -> Result<Vec<u8>, String> {
    let f = std::fs::File::open(path).map_err(|e| format!("cannot read it: {e}"))?;
    let mut b = Vec::with_capacity(bytes as usize);
    f.take(bytes)
        .read_to_end(&mut b)
        .map_err(|e| format!("cannot read it: {e}"))?;
    if b.len() as u64 != bytes {
        return Err("it changed after it was attached: attach it again".into());
    }
    Ok(b)
}

/// One file's outcome.
#[derive(Clone, Debug, PartialEq)]
pub struct FileSent {
    /// The safe name it went under.
    pub name: String,
    /// Its name as the person sees it.
    pub title: String,
    pub way: Way,
    pub bytes: Option<u64>,
    pub sent: bool,
    pub error: Option<String>,
}

/// What a send did: the number, the event, each file.
#[derive(Clone, Debug, PartialEq)]
pub struct Sent {
    pub number: String,
    pub report: String,
    pub event_id: String,
    pub files: Vec<FileSent>,
}

impl Sent {
    /// The files that did not go, as the person named them, and why.
    pub fn not_sent(&self) -> Vec<(String, String)> {
        self.files
            .iter()
            .filter(|f| !f.sent)
            .map(|f| (f.title.clone(), f.error.clone().unwrap_or_default()))
            .collect()
    }

    /// For the person: the number, then the files that did not go.
    pub fn words(&self) -> String {
        let mut s = format!("Sent as {}", self.number);
        let not = self.not_sent();
        if !not.is_empty() {
            s.push_str("\nNot sent:");
            for (t, why) in not {
                s.push_str(&format!("\n{t}: {why}"));
            }
        }
        s
    }
}

/// Sends the report: the event, then the files that do not fit in it. Err: the event was not taken (nothing sent).
pub fn send(http: &dyn Http, dsn: &Dsn, m: &Made, pause: &dyn Fn(u64)) -> Result<Sent, String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    try_send(http, dsn, m, &new_report_id(), now, pause).map_err(|f| f.why)
}

/// Why the event was not taken, and whether the same report may go later (queue.rs): the network, or the server
/// busy (429) or failing (5xx). A refusal (a bad key, too big) would be refused again.
#[derive(Debug, PartialEq)]
pub struct NotTaken {
    pub why: String,
    pub later: bool,
}

impl NotTaken {
    fn now(why: impl Into<String>) -> NotTaken {
        NotTaken {
            why: why.into(),
            later: false,
        }
    }
}

/// `send` as event `id` of the time `when` (when the person reported it), saying whether a report not taken may go
/// later. A report tried again keeps its id: an event that did get in before its answer was lost is the same event
/// (GlitchTip takes a repeated id with 200), and so are its files at luch-files.
pub fn try_send(
    http: &dyn Http,
    dsn: &Dsn,
    m: &Made,
    id: &str,
    when: u64,
    pause: &dyn Fn(u64),
) -> Result<Sent, NotTaken> {
    if !rules::is_report_id(&m.report) {
        return Err(NotTaken::now("not a report id"));
    }
    // The person's files first, as attached, then the zip: (title, path, size or why it is not sent).
    let all: Vec<(String, PathBuf, Result<u64, String>)> = m
        .attached
        .iter()
        .map(|a| (a.name.clone(), a.path.clone(), still(a)))
        .chain([(
            m.zip_name.clone(),
            m.zip.clone(),
            std::fs::metadata(&m.zip)
                .map(|md| md.len())
                .map_err(|e| format!("cannot read it: {e}")),
        )])
        .collect();
    let sizes: Vec<(&str, Option<u64>)> = all
        .iter()
        .map(|(t, _, s)| (t.as_str(), s.as_ref().ok().copied()))
        .collect();
    let plan = rules::plan_files(&sizes);
    let id = id.to_string();
    let base = rules::files_base(&dsn.url)
        .ok_or_else(|| NotTaken::now("the report address has no host"))?;
    let mut out = Vec::new();
    let (mut inline, mut uploads, mut b64) = (Vec::new(), Vec::new(), 0);
    for ((title, p, size), planned) in all.iter().zip(&plan) {
        let mut row = FileSent {
            name: planned.name.clone(),
            title: title.clone(),
            way: planned.way,
            bytes: size.as_ref().ok().copied(),
            sent: false,
            error: None,
        };
        match size {
            Err(e) => row.error = Some(e.clone()),
            Ok(bytes) => {
                let mime = rules::mime_of(&planned.name).to_string();
                match planned.way {
                    Way::Inline => match read_exactly(p, *bytes) {
                        Ok(b) => {
                            b64 += b.len().div_ceil(3) * 4;
                            row.sent = true;
                            inline.push(rules::Inline {
                                name: planned.name.clone(),
                                mime,
                                title: title.clone(),
                                bytes: b,
                            });
                        }
                        Err(e) => row.error = Some(e),
                    },
                    Way::Upload => uploads.push(rules::Upload {
                        name: planned.name.clone(),
                        mime,
                        bytes: *bytes,
                        title: title.clone(),
                        url: rules::upload_url(&base, &id, &planned.name),
                    }),
                    Way::LeftOut => {
                        row.error = Some(
                            "too big: at most 200 MiB a file, 12 files and 400 MiB in one report"
                                .into(),
                        )
                    }
                }
            }
        }
        out.push(row);
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let header = json!({"event_id": id, "sent_at": utc(now)});
    let mut ev = event(m, &id, when, b64);
    rules::describe(&mut ev, &m.report, &inline, &uploads);
    let ev = ev.to_string();
    let body = envelope(&header, &[(json!({"type": "event"}), ev.as_bytes())]);
    let auth = dsn.auth(&format!("luch/{}", env!("CARGO_PKG_VERSION")));
    let a = http
        .request(
            "POST",
            &dsn.url,
            &[
                ("X-Sentry-Auth", auth),
                ("Content-Type", "application/x-sentry-envelope".into()),
            ],
            Body::Bytes(&body),
        )
        .map_err(|e| NotTaken {
            why: format!("cannot reach the developers' server: {e}"),
            later: true,
        })?;
    event_answer(&a).map_err(|why| NotTaken {
        why,
        later: a.status == 429 || a.status >= 500,
    })?;
    // The event is in: the report is sent, whatever the uploads do.
    let mut stop: Option<String> = None;
    let mut no_check = false;
    for u in &uploads {
        let i = plan
            .iter()
            .position(|p| p.name == u.name)
            .expect("an upload is planned");
        let row = &mut out[i];
        if let Some(why) = &stop {
            row.error = Some(why.clone());
            continue;
        }
        match upload(http, &u.url, &all[i].1, u.bytes, pause, &mut no_check) {
            Ok(()) => row.sent = true,
            Err((why, stop_rest)) => {
                eprintln!(
                    "[luch] report {}: {} did not go: {why}",
                    number(&m.report),
                    u.name
                );
                if stop_rest {
                    stop = Some(format!("not sent after {}: {why}", u.name));
                }
                row.error = Some(why);
            }
        }
    }
    Ok(Sent {
        number: number(&m.report),
        report: m.report.clone(),
        event_id: id,
        files: out,
    })
}

// ---------- the zip ----------

/// A zip of `entries` (name, bytes), deflated, written to `path` under another name and renamed when whole.
pub fn write_zip(path: &Path, entries: &[(String, Vec<u8>)], now: u64) -> io::Result<()> {
    use flate2::write::DeflateEncoder;
    // DOS time and date of `now` (UTC).
    let t = utc(now); // 2026-01-02T03:04:05Z
    let n = |a: usize, b: usize| t[a..b].parse::<u16>().unwrap_or(0);
    let time = (n(11, 13) << 11) | (n(14, 16) << 5) | (n(17, 19) / 2);
    let date = (n(0, 4).saturating_sub(1980) << 9) | (n(5, 7) << 5) | n(8, 10);
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let mut e = DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(data)?;
        let packed = e.finish()?;
        let too_big =
            |n: usize| u32::try_from(n).map_err(|_| io::Error::other("too big for a zip"));
        let (size, csize, offset) = (
            too_big(data.len())?,
            too_big(packed.len())?,
            too_big(out.len())?,
        );
        let fixed = |v: &mut Vec<u8>| {
            v.extend(20u16.to_le_bytes()); // version needed
            v.extend(0x0800u16.to_le_bytes()); // UTF-8 names
            v.extend(8u16.to_le_bytes()); // deflate
            v.extend(time.to_le_bytes());
            v.extend(date.to_le_bytes());
            v.extend(crc.sum().to_le_bytes());
            v.extend(csize.to_le_bytes());
            v.extend(size.to_le_bytes());
            v.extend((name.len() as u16).to_le_bytes());
            v.extend(0u16.to_le_bytes()); // extra
        };
        out.extend(0x0403_4b50u32.to_le_bytes());
        fixed(&mut out);
        out.extend(name.as_bytes());
        out.extend(&packed);
        central.extend(0x0201_4b50u32.to_le_bytes());
        central.extend(20u16.to_le_bytes()); // made by
        fixed(&mut central);
        central.extend([0u8; 6]); // comment length, disk, internal attributes
        central.extend(0u32.to_le_bytes()); // external attributes
        central.extend(offset.to_le_bytes());
        central.extend(name.as_bytes());
    }
    let at = u32::try_from(out.len()).map_err(|_| io::Error::other("too big for a zip"))?;
    let count = entries.len() as u16;
    out.extend(&central);
    out.extend(0x0605_4b50u32.to_le_bytes());
    out.extend([0u8; 4]);
    out.extend(count.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend((central.len() as u32).to_le_bytes());
    out.extend(at.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    let part = path.with_extension("zip.part");
    std::fs::write(&part, out)?;
    std::fs::rename(part, path)
}

// ---------- making one ----------

/// Who makes the report and how: this PC (its id and name, the login and home folder, replaced in the texts unless
/// `hide` is off), the program, the time.
pub struct Maker<'a> {
    pub me: crate::logs::Me<'a>,
    pub app: String,
    pub system: crate::crash::System,
    /// Local time as file names take it: "20261128-140509".
    pub stamp: String,
    /// What this PC's receiver said of its last session (receiver::last_session): its start, why no picture came
    /// (PROTOCOL.md 4, "When sound comes and no picture"), its end.
    pub received: Option<String>,
}

/// The report's facts: this PC, the program, the number, the TVs asked and what came of it.
fn about(mk: &Maker, report: &str, tvs: &[String], errors: &[String], joined: bool) -> String {
    let s = &mk.system;
    let mut t = format!(
        "Luch problem report {}\r\n{}\r\n{} {} ({}, {})\r\n",
        number(report),
        mk.app,
        s.os,
        s.version,
        s.kernel,
        s.arch
    );
    if joined {
        // The TV's name is not written: the TV's own event says which it is.
        t.push_str("Joins a TV's report (PROTOCOL.md 6d)\r\n");
    }
    if !tvs.is_empty() {
        t.push_str(&format!("TVs' logs: {}\r\n", tvs.join(", ")));
    }
    for e in errors {
        t.push_str(&format!("Not asked: {e}\r\n"));
    }
    t
}

/// What this PC's receiver said of its last session, for about.txt.
fn received(r: &str) -> String {
    let mut t = "Last session received here:\r\n".to_string();
    for line in r.lines() {
        t.push_str(&format!("{line}\r\n"));
    }
    t
}

/// Makes the report in `dir`: about.txt, the paired TVs' logs (`tvs`, each asked over a connection of its own) and the
/// TVs' kept reports in a zip; `report` its id (a new one, or the TV's it joins: `joined`, its name, which is not written).
#[allow(clippy::too_many_arguments)]
pub fn make(
    dir: &Path,
    mk: &Maker,
    what: &str,
    report: &str,
    joined: Option<&str>,
    tvs: &[crate::control::Target],
    attached: Vec<Attached>,
) -> Result<Made, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let pins = if tvs.is_empty() {
        None
    } else {
        crate::pair::config_dir().ok()
    };
    let mut texts = Vec::new();
    let (mut models, mut errors, mut asked) = (Vec::new(), Vec::new(), Vec::new());
    for t in tvs {
        let paired = t.tls_port > 0
            && pins
                .as_ref()
                .is_some_and(|d| crate::pair::pinned_fp(d, &t.id).is_some());
        if !paired {
            continue;
        }
        match crate::logs::fetch(dir, t, &mk.me, &mk.stamp) {
            Ok(p) => {
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                // The file's first line says whose log it is ("Luch log of Receiver 1 (model)").
                let label = text
                    .lines()
                    .next()
                    .and_then(|l| l.strip_prefix("Luch log of "))
                    .unwrap_or("a TV")
                    .to_string();
                asked.push(label.clone());
                models.push(label);
                texts.push((format!("receivers/{name}"), text));
            }
            Err(e) => {
                errors.push(e);
            }
        }
    }
    for r in crate::reports::list(dir).iter().take(10) {
        let id = r["id"].as_str().unwrap_or("report");
        texts.push((
            format!("receivers/reports/{id}.txt"),
            crate::reports::text(r),
        ));
    }
    let mut redact = crate::logs::Redact::new(mk.me.hide);
    redact.computer(mk.me.name, mk.me.id);
    redact.login(mk.me.user, mk.me.home);
    let what = redact.text(what);
    texts.insert(
        0,
        (
            "about.txt".to_string(),
            about(mk, report, &asked, &errors, joined.is_some())
                // The senders' names and addresses in it are replaced, as in the TVs' logs.
                + &mk
                    .received
                    .as_deref()
                    .map(|r| redact.text(&received(r)))
                    .unwrap_or_default(),
        ),
    );
    let mut entries: Vec<(String, Vec<u8>)> = texts
        .iter()
        .map(|(n, t)| (n.clone(), t.clone().into_bytes()))
        .collect();
    entries.push(("what happened.txt".into(), what.clone().into_bytes()));
    let zip_name = format!(
        "Luch-report-{}-{}.zip",
        mk.stamp,
        &report[..8.min(report.len())]
    );
    let zip = dir.join(&zip_name);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    write_zip(&zip, &entries, now).map_err(|e| format!("{}: {e}", zip.display()))?;
    Ok(Made {
        what,
        texts,
        app: mk.app.clone(),
        os: format!("{} {}", mk.system.os, mk.system.version)
            .trim()
            .to_string(),
        kernel: mk.system.kernel.clone(),
        arch: mk.system.arch.clone(),
        models,
        report: report.to_string(),
        zip,
        zip_name,
        attached,
    })
}

pub mod queue;

#[cfg(test)]
mod tests;
