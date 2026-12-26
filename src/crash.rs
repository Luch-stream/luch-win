//! Automatic crash and error reports: what went wrong in luch-win reaches the developers' GlitchTip (a
//! Sentry-compatible server) by itself, as one small event. luchd, luchctl and luch-recv do the same with
//! luch-linux's `luch_proto::crash`; this is that module, sending through WinHTTP (the system's proxy and
//! certificates). A panic on any thread, and a fatal exception (`win::crash_filter`), is written to a spool directory
//! before the process goes and sent from there (right away when the process lives on, else on the next start); a
//! failure the program survives but that ends a session or a feature (`error`) goes the same way.
//!
//! What an event holds: the program and its version, the kind (panic or error), the part that failed, the message,
//! the function names and source lines of the stack, the thread's name, the OS, its version and the CPU
//! architecture; of an encoder that hangs, the graphics driver's version and the GPU's memory (`gpu_class::trouble`). Never logs, never the user's or the computer's name, the TVs' names, home directories, IP or MAC
//! addresses or e-mail addresses (`Scrub`). One event per kind of failure an hour and 30 a day per computer at most.
//!
//! Every build sends: to the DSN it was given (`LUCH_REPORT_DSN`), else to `FALLBACK_DSN` as environment `dev`;
//! `LUCH_REPORT_DSN` empty at run time turns it off. The person turns it off in the tray menu
//! (%APPDATA%\Luch\auto-reports: `off`). Reporting never blocks and never fails the program.

use std::collections::hash_map::RandomState;
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

/// Luch's own GlitchTip project (luch-parity spec/report_send.json): where a build given no DSN sends, so that local
/// and dev builds report too. A DSN is a public key that only lets events in; every release carries it.
pub const FALLBACK_DSN: &str = "https://7aa3cb49763641b895d881468fe74084@glitch.toxblh.ru/1";

/// The DSN given when building (`LUCH_REPORT_DSN=... cargo build`, CI's REPORT_DSN secret) and the environment its
/// events say: `production` with one, `dev` with the fallback (none given, or an empty one: a fork's CI).
const fn built(given: Option<&'static str>) -> (&'static str, &'static str) {
    match given {
        Some(d) if !d.is_empty() => (d, "production"),
        _ => (FALLBACK_DSN, "dev"),
    }
}
const BUILT: (&str, &str) = built(option_env!("LUCH_REPORT_DSN"));
/// The DSN this build sends to; `LUCH_REPORT_DSN` at run time overrides it (empty: off, as the tests run it).
const BUILT_DSN: &str = BUILT.0;
/// Every event's `environment`: `production` for a build given its DSN, `dev` for one on the fallback.
pub const ENVIRONMENT: &str = BUILT.1;
/// In the config directory: `off` turns automatic reports off.
pub const SWITCH: &str = "auto-reports";
/// In the config directory: reports not sent yet, and when each kind was last sent (`sent/`).
const SPOOL: &str = "crashes";
/// The same failure at most once in this long, and this many failures a day.
const PER_SIGNATURE: u64 = 3600;
const PER_DAY: usize = 30;
/// Reports waiting at most (the oldest go first), and for this long at most.
const PENDING: usize = 20;
const MAX_AGE: u64 = 7 * 86_400;
/// A report another process took for sending and did not finish is sent again after this long.
const STALE_CLAIM: u64 = 120;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FRAMES: usize = 40;
const MAX_TEXT: usize = 2000;

// ---------- the DSN ----------

/// Where a DSN says events go.
#[derive(Debug, PartialEq, Clone)]
pub struct Dsn {
    pub key: String,
    /// `<scheme>://<host>/<path>/api/<project>/envelope/`.
    pub url: String,
}

impl Dsn {
    /// `https://<public_key>@<host>[:port][/path]/<project_id>`.
    pub fn parse(dsn: &str) -> Result<Dsn, String> {
        let bad = || format!("not a DSN: {dsn}");
        let (scheme, rest) = dsn.trim().split_once("://").ok_or_else(bad)?;
        if scheme != "https" && scheme != "http" {
            return Err(bad());
        }
        let (key, rest) = rest.split_once('@').ok_or_else(bad)?;
        // A secret after the key (key:secret) is the old form; the key alone authenticates.
        let key = key.split(':').next().unwrap_or("");
        let (host, path) = rest.split_once('/').ok_or_else(bad)?;
        let path = path.trim_end_matches('/');
        let (prefix, project) = match path.rsplit_once('/') {
            Some((p, id)) => (format!("/{p}"), id),
            None => (String::new(), path),
        };
        if key.is_empty()
            || host.is_empty()
            || project.is_empty()
            || !project.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(bad());
        }
        Ok(Dsn {
            key: key.to_string(),
            url: format!("{scheme}://{host}{prefix}/api/{project}/envelope/"),
        })
    }

    /// The `X-Sentry-Auth` header's value for a client `prog/version`.
    pub fn auth(&self, client: &str) -> String {
        format!(
            "Sentry sentry_version=7, sentry_key={}, sentry_client={client}",
            self.key
        )
    }
}

/// The DSN to send to: `LUCH_REPORT_DSN` when set, else the build's; None when sending is off.
pub fn dsn() -> Option<Dsn> {
    let d = std::env::var("LUCH_REPORT_DSN").unwrap_or_else(|_| BUILT_DSN.to_string());
    if d.trim().is_empty() {
        return None;
    }
    Dsn::parse(&d)
        .map_err(|e| eprintln!("[luch] report: {e}"))
        .ok()
}

/// A Sentry envelope: the header line, then each item's header (with its payload's `length`) and payload.
pub fn envelope(header: &Value, items: &[(Value, &[u8])]) -> Vec<u8> {
    let mut out = header.to_string().into_bytes();
    out.push(b'\n');
    for (h, payload) in items {
        let mut h = h.clone();
        h["length"] = json!(payload.len());
        out.extend(h.to_string().as_bytes());
        out.push(b'\n');
        out.extend(*payload);
        out.push(b'\n');
    }
    out
}

/// `2026-01-02T03:04:05Z` for a unix time.
pub fn utc(secs: u64) -> String {
    let (days, s) = ((secs / 86400) as i64, secs % 86400);
    // Days to a civil date (H. Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

// ---------- the switch ----------

/// ~/.config/luch (Windows: %APPDATA%\Luch), not created here.
pub fn config_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        return std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("Luch"));
    }
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".config")))
        .map(|d| d.join("luch"))
}

/// Whether automatic reports are on in the config directory `dir` (on unless turned off).
fn enabled_in(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join(SWITCH)).map_or(true, |s| s.trim() != "off")
}

/// Whether automatic reports are on (they are unless the person turned them off). They go anywhere only with a
/// DSN: `available`.
pub fn enabled() -> bool {
    config_dir().is_none_or(|d| enabled_in(&d))
}

/// Whether this build (or `LUCH_REPORT_DSN`) has somewhere to send reports to.
pub fn available() -> bool {
    dsn().is_some()
}

/// Turns automatic reports on or off for every Luch program of this user; off also drops the reports waiting.
pub fn set_enabled(on: bool) -> io::Result<()> {
    let dir = config_dir().ok_or_else(|| io::Error::other("no config directory"))?;
    set_enabled_in(&dir, on)
}

fn set_enabled_in(dir: &Path, on: bool) -> io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(SWITCH), if on { "on\n" } else { "off\n" })?;
    if !on {
        for f in pending(&dir.join(SPOOL)) {
            let _ = std::fs::remove_file(f);
        }
    }
    Ok(())
}

// ---------- scrubbing ----------

/// Takes out of a text what could tell who or where: the user's and the computer's names, home directories,
/// e-mail, IP and MAC addresses.
#[derive(Default, Clone)]
pub struct Scrub {
    home: Option<String>,
    /// (word, stand-in), longest first.
    names: Vec<(String, &'static str)>,
}

fn word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `hay` with every whole-word `needle` (ASCII case aside) replaced.
fn replace_word(hay: &str, needle: &str, with: &str) -> String {
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    let mut out = String::with_capacity(hay.len());
    let (mut i, mut last) = (0, 0);
    while i + n.len() <= h.len() {
        // Bytes outside ASCII only match themselves, so a match ends on a character boundary too.
        if hay.is_char_boundary(i)
            && h[i..i + n.len()].eq_ignore_ascii_case(n)
            && !hay[..i].chars().next_back().is_some_and(word_char)
            && !hay[i + n.len()..].chars().next().is_some_and(word_char)
        {
            out.push_str(&hay[last..i]);
            out.push_str(with);
            i += n.len();
            last = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&hay[last..]);
    out
}

/// `s` with each longest run of `in_run` characters that is not part of a word put through `f` (None: kept).
fn runs(s: &str, in_run: impl Fn(char) -> bool, f: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev: Option<char> = None;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if !in_run(c) {
            out.push(c);
            prev = Some(c);
            continue;
        }
        let mut end = i + c.len_utf8();
        while let Some(&(j, d)) = chars.peek() {
            if !in_run(d) {
                break;
            }
            end = j + d.len_utf8();
            chars.next();
        }
        let run = &s[i..end];
        let alone = !prev.is_some_and(word_char) && !s[end..].chars().next().is_some_and(word_char);
        match alone.then(|| f(run)).flatten() {
            Some(r) => out.push_str(&r),
            None => out.push_str(run),
        }
        prev = run.chars().next_back();
    }
    out
}

fn mac(run: &str) -> Option<String> {
    let core = run.trim_end_matches([':', '-']);
    let b = core.as_bytes();
    let sep = *b.get(2)?;
    let shaped = b.len() == 17
        && (sep == b':' || sep == b'-')
        && (0..17).all(|i| {
            if i % 3 == 2 {
                b[i] == sep
            } else {
                b[i].is_ascii_hexdigit()
            }
        });
    shaped.then(|| format!("<mac>{}", &run[core.len()..]))
}

/// Not anyone's: loopback and "any".
fn harmless(ip: IpAddr) -> bool {
    ip.is_loopback() || ip.is_unspecified()
}

fn ipv4(run: &str) -> Option<String> {
    let core = run.trim_end_matches('.');
    let ip: Ipv4Addr = core.parse().ok()?;
    (!harmless(ip.into())).then(|| format!("<ip>{}", &run[core.len()..]))
}

fn ipv6(run: &str) -> Option<String> {
    // A digit too: words of hex letters around "::" are Rust paths (a::b), not addresses.
    if (!run.contains("::") && run.matches(':').count() < 7)
        || !run.bytes().any(|b| b.is_ascii_digit())
    {
        return None;
    }
    // An address followed by a colon or a full stop: the address without them.
    let (core, ip) = [run, run.trim_end_matches(['.', ':'])]
        .into_iter()
        .find_map(|c| Some((c, c.parse::<Ipv6Addr>().ok()?)))?;
    (!harmless(ip.into())).then(|| format!("<ip>{}", &run[core.len()..]))
}

fn email(run: &str) -> Option<String> {
    let (user, domain) = run.split_once('@')?;
    (!user.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.'))
        .then(|| "<email>".to_string())
}

/// `/home/<name>`, `/Users/<name>`, `C:\Users\<name>` (any case and slash): the name replaced.
fn homes(s: &str) -> String {
    let lower = s.to_ascii_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    let mut i = 0;
    while i < s.len() {
        let at = ["/home/", "/users/", "\\users\\"]
            .iter()
            .find(|p| lower[i..].starts_with(*p));
        match at {
            Some(p) => {
                let name_at = i + p.len();
                // Windows names may have spaces; a path with slashes ends at one.
                let ends: &[char] = if p.starts_with('\\') {
                    &['\\', '/', '\'', '"', ':', ')', '\n']
                } else {
                    &['/', '\\', ' ', '\'', '"', ':', ')', '\n']
                };
                let end = s[name_at..].find(ends).map_or(s.len(), |e| name_at + e);
                if end > name_at && &s[name_at..end] != "<user>" {
                    out.push_str(&s[last..name_at]);
                    out.push_str("<user>");
                    last = end;
                }
                i = end.max(name_at);
            }
            None => i += s[i..].chars().next().map_or(1, char::len_utf8),
        }
    }
    out.push_str(&s[last..]);
    out
}

impl Scrub {
    /// For this computer: its user's home, the user's name and the computer's name.
    pub fn here() -> Scrub {
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let home = env(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        let mut users = vec![env("USER"), env("LOGNAME"), env("USERNAME")];
        users.push(home.as_deref().and_then(|h| {
            Path::new(h)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        }));
        let hosts = [
            env("HOSTNAME"),
            env("COMPUTERNAME"),
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|s| s.trim().to_string()),
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_string()),
        ];
        Scrub::new(
            home.as_deref(),
            &users.into_iter().flatten().collect::<Vec<_>>(),
            &hosts.into_iter().flatten().collect::<Vec<_>>(),
        )
    }

    pub fn new(home: Option<&str>, users: &[String], hosts: &[String]) -> Scrub {
        let mut s = Scrub {
            home: home
                .map(|h| h.trim_end_matches(['/', '\\']).to_string())
                .filter(|h| h.len() > 1),
            names: Vec::new(),
        };
        s.add(users, "<user>");
        s.add(hosts, "<host>");
        s
    }

    /// Also takes out `words` (the names of devices), as `with`.
    pub fn add(&mut self, words: &[String], with: &'static str) {
        for n in words {
            let n = n.trim();
            // Short or common words would take ordinary words with them.
            let common = [
                "root",
                "user",
                "admin",
                "localhost",
                "linux",
                "windows",
                "luch",
            ];
            if n.chars().count() >= 3
                && !common.contains(&n.to_lowercase().as_str())
                && !self.names.iter().any(|(m, _)| m.eq_ignore_ascii_case(n))
            {
                self.names.push((n.to_string(), with));
            }
        }
        self.names.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));
    }

    pub fn text(&self, s: &str) -> String {
        let mut out = match &self.home {
            Some(h) => s.replace(h.as_str(), "~"),
            None => s.to_string(),
        };
        out = homes(&out);
        for (w, with) in &self.names {
            out = replace_word(&out, w, with);
        }
        let out = runs(
            &out,
            |c| c.is_alphanumeric() || "._%+-@".contains(c),
            |r| r.contains('@').then(|| email(r)).flatten(),
        );
        let out = runs(&out, |c| c.is_ascii_hexdigit() || c == ':' || c == '-', mac);
        let out = runs(&out, |c| c.is_ascii_digit() || c == '.', ipv4);
        runs(
            &out,
            |c| c.is_ascii_hexdigit() || c == ':' || c == '.',
            ipv6,
        )
    }
}

// ---------- what a report is ----------

/// One function of a stack, innermost first as a backtrace prints it.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub function: String,
    pub file: Option<String>,
    pub line: Option<u32>,
}

/// The frames of a `std::backtrace::Backtrace` as text, without the panic machinery above the code that panicked and
/// the thread's start below it.
pub fn frames(backtrace: &str) -> Vec<Frame> {
    let mut all: Vec<Frame> = Vec::new();
    for line in backtrace.lines() {
        let t = line.trim_start();
        if let Some(at) = t.strip_prefix("at ") {
            if let Some(f) = all.last_mut() {
                let mut parts = at.rsplitn(3, ':');
                let (col, line, file) = (parts.next(), parts.next(), parts.next());
                match (file, line.and_then(|l| l.parse().ok()), col) {
                    (Some(file), Some(n), _) => {
                        f.file = Some(file.to_string());
                        f.line = Some(n);
                    }
                    _ => f.file = Some(at.to_string()),
                }
            }
        } else if let Some((n, name)) = t.split_once(": ") {
            if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) {
                all.push(Frame {
                    function: unhash(name.trim()).to_string(),
                    file: None,
                    line: None,
                });
            }
        }
    }
    // A frame of a stripped binary says nothing.
    all.retain(|f| f.function != "<unknown>" || f.file.is_some());
    // Above the code that panicked: taking the backtrace, the hook, the panic itself. Everything up to the first
    // other frame (lower down, std::panicking::try is the thread's or the task's own catch_unwind).
    let machinery = |f: &Frame| {
        let n = f.function.trim_start_matches('<');
        [
            "std::panicking::",
            "core::panicking::",
            "rust_begin_unwind",
            "__rustc::rust_begin_unwind",
            "std::rt::begin_panic",
            "std::sys::backtrace::__rust_end_short_backtrace",
            "std::backtrace::",
            "std::backtrace_rs::",
            "core::result::unwrap_failed",
            "core::option::unwrap_failed",
            "core::option::expect_failed",
            "luch_proto::crash::",
            "luch_win::crash::",
        ]
        .iter()
        .any(|p| n.starts_with(p))
            // The boxed hook being called: `<Box<dyn Fn(&PanicHookInfo)> as Fn<…>>::call`.
            || (n.starts_with("alloc::boxed::Box<") && n.contains("PanicHookInfo"))
    };
    // The panic itself: the last of its frames above the thread's start is where the panicking code begins. Found
    // first, as release builds on Windows can name a frame of the hook after something else (folded code:
    // `core::ptr::drop_glue<…>`), which the walk below would take for the code that panicked.
    let panic = |f: &Frame| {
        let n = f.function.trim_start_matches('<');
        [
            "core::panicking::",
            "rust_begin_unwind",
            "__rustc::rust_begin_unwind",
            "std::rt::begin_panic",
            "std::panicking::begin_panic",
            "std::panicking::panic_handler",
            "std::panicking::rust_panic_with_hook",
            "std::panicking::panic_with_hook",
            "std::panicking::panic_fmt",
            "std::sys::backtrace::__rust_end_short_backtrace",
            "core::result::unwrap_failed",
            "core::option::unwrap_failed",
            "core::option::expect_failed",
        ]
        .iter()
        .any(|p| n.starts_with(p))
    };
    let base = all
        .iter()
        .position(|f| f.function.contains("__rust_begin_short_backtrace"))
        .unwrap_or(all.len());
    let after_panic = all[..base].iter().rposition(panic).map_or(0, |i| i + 1);
    let start = after_panic
        + all[after_panic..]
            .iter()
            .position(|f| !machinery(f))
            .unwrap_or(all.len() - after_panic);
    let mut out: Vec<Frame> = all.drain(start..).collect();
    if let Some(end) = out
        .iter()
        .position(|f| f.function.contains("__rust_begin_short_backtrace"))
    {
        out.truncate(end);
    }
    out.truncate(MAX_FRAMES);
    out
}

/// A symbol without its hash (`luchd::main::h0123456789abcdef`).
fn unhash(name: &str) -> &str {
    match name.rsplit_once("::h") {
        Some((head, h)) if h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()) => head,
        _ => name,
    }
}

/// Ours, not the standard library's or a dependency's.
fn in_app(function: &str) -> bool {
    function.trim_start_matches('<').starts_with("luch")
}

/// A source path as short as it can be: from the crate on for a dependency, the library for the standard one.
fn short_path(file: &str) -> String {
    let f = file.replace('\\', "/");
    if let Some(i) = f.find("/registry/src/") {
        let rest = &f[i + "/registry/src/".len()..];
        return rest.split_once('/').map_or(rest, |(_, r)| r).to_string();
    }
    if let Some(i) = f.find("/library/") {
        if f.starts_with("/rustc/") || f.contains("/rustlib/") {
            return f[i + 1..].to_string();
        }
    }
    file.to_string()
}

/// A text cut to `MAX_TEXT` bytes on a character boundary.
fn cut(s: &str) -> String {
    if s.len() <= MAX_TEXT {
        return s.to_string();
    }
    let mut i = MAX_TEXT;
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    format!("{}…", &s[..i])
}

/// The words of a message that change from one time to the next (numbers, hex) as `#`.
fn shape(message: &str) -> String {
    let mut out = String::with_capacity(message.len());
    let mut word = String::new();
    let flush = |w: &mut String, out: &mut String| {
        let varies = w.bytes().any(|b| b.is_ascii_digit())
            && w.bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'x' || b == b'X');
        out.push_str(if varies { "#" } else { w.as_str() });
        w.clear();
    };
    for c in message.chars() {
        if c.is_alphanumeric() {
            word.push(c);
        } else {
            flush(&mut word, &mut out);
            out.push(c);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// What tells two failures apart: the kind, the part, the message without its numbers, the first three functions
/// of ours (any three when none is ours) or, with no stack, where it panicked.
pub fn signature(
    kind: &str,
    component: &str,
    message: &str,
    frames: &[Frame],
    location: Option<&str>,
) -> String {
    let ours: Vec<&str> = frames
        .iter()
        .filter(|f| in_app(&f.function))
        .map(|f| f.function.as_str())
        .take(3)
        .collect();
    let top: Vec<&str> = if ours.is_empty() {
        frames.iter().map(|f| f.function.as_str()).take(3).collect()
    } else {
        ours
    };
    let place = if top.is_empty() {
        location
            .map(|l| l.rsplit_once(':').map_or(l, |(f, _)| f))
            .unwrap_or("")
            .to_string()
    } else {
        top.join(" < ")
    };
    format!("{kind}|{component}|{}|{place}", shape(message.trim()))
}

/// What this computer runs, as an event says it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct System {
    /// "Fedora Linux", "Windows".
    pub os: String,
    /// "41", "11 24H2 (26100)".
    pub version: String,
    pub kernel: String,
    pub arch: String,
}

impl System {
    pub fn here() -> System {
        let mut s = System {
            os: std::env::consts::OS.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            ..System::default()
        };
        if let Ok(release) = std::fs::read_to_string("/etc/os-release") {
            let get = |k: &str| {
                release.lines().find_map(|l| {
                    l.strip_prefix(k)
                        .and_then(|v| v.strip_prefix('='))
                        .map(|v| v.trim().trim_matches('"').to_string())
                })
            };
            if let Some(name) = get("NAME") {
                s.os = name;
            }
            s.version = get("VERSION_ID").unwrap_or_default();
        }
        s.kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|k| k.trim().to_string())
            .unwrap_or_default();
        #[cfg(windows)]
        {
            s.os = "Windows".into();
            (s.version, s.kernel) = windows_version();
        }
        s
    }
}

/// This Windows' build number ("22631"), 0 when it cannot be read: 22000 and later are Windows 11.
#[cfg(windows)]
pub fn windows_build() -> u32 {
    windows_version()
        .1
        .rsplit('.')
        .next()
        .and_then(|b| b.parse().ok())
        .unwrap_or(0)
}

/// "11 24H2" and "10.0.26100", from the registry (what winver says).
#[cfg(windows)]
fn windows_version() -> (String, String) {
    use windows::core::{w, PCWSTR};
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let get = |name: PCWSTR| -> Option<String> {
        let mut buf = [0u16; 128];
        let mut len = (buf.len() * 2) as u32;
        // SAFETY: a buffer of `len` bytes for a string value; the key and name are static strings.
        let r = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"),
                name,
                RRF_RT_REG_SZ,
                None,
                Some(buf.as_mut_ptr().cast()),
                Some(&mut len),
            )
        };
        r.is_ok().then(|| {
            String::from_utf16_lossy(&buf[..(len as usize / 2).min(buf.len())])
                .trim_end_matches('\0')
                .to_string()
        })
    };
    let build = get(w!("CurrentBuild")).unwrap_or_default();
    let display = get(w!("DisplayVersion")).unwrap_or_default();
    // Windows 11 still calls itself "Windows 10" in ProductName: the build tells.
    let major = if build.parse::<u32>().is_ok_and(|b| b >= 22_000) {
        "11"
    } else {
        "10"
    };
    (
        format!("{major} {display}").trim().to_string(),
        format!("10.0.{build}"),
    )
}

/// A report as the spool keeps it: everything the event needs, already scrubbed.
pub struct Record {
    pub kind: &'static str,
    pub component: String,
    pub message: String,
    pub location: Option<String>,
    pub frames: Vec<Frame>,
    pub thread: String,
}

/// The JSON a spool file holds.
fn spool_json(app: &App, r: &Record, time: u64) -> Value {
    json!({
        "v": 1,
        "kind": r.kind,
        "prog": app.prog,
        "version": app.version,
        "component": r.component,
        "message": r.message,
        "location": r.location,
        "thread": r.thread,
        "frames": r.frames.iter().map(|f| json!({"function": f.function, "file": f.file, "line": f.line}))
            .collect::<Vec<_>>(),
        "time": time,
        "signature": signature(r.kind, &r.component, &r.message, &r.frames, r.location.as_deref()),
        "os": app.system.os,
        "os_version": app.system.version,
        "kernel": app.system.kernel,
        "arch": app.system.arch,
    })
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

/// The Sentry event for a spooled report.
pub fn event(r: &Value, event_id: &str) -> Value {
    let s = |k: &str| r[k].as_str().unwrap_or("").to_string();
    let (kind, component) = (s("kind"), s("component"));
    // A panic, or (luch-win) a fatal exception; an error the program lived through; a warning (something failed and
    // another way took over: the person noticed nothing).
    let fatal = kind != "error" && kind != "warning";
    let mut frames: Vec<Value> = r["frames"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            let function = f["function"].as_str().unwrap_or("?");
            let mut o = json!({"function": function, "in_app": in_app(function)});
            if let Some(file) = f["file"].as_str() {
                o["filename"] = json!(file);
            }
            if let Some(n) = f["line"].as_u64() {
                o["lineno"] = json!(n);
            }
            o
        })
        .collect();
    if frames.is_empty() {
        if let Some((file, line)) = r["location"].as_str().and_then(|l| l.rsplit_once(':')) {
            frames.push(
                json!({"filename": file, "lineno": line.parse::<u64>().ok(), "in_app": true}),
            );
        }
    }
    // Sentry lists the outermost call first.
    frames.reverse();
    let mut exception = json!({
        "type": if fatal { kind.clone() } else { component.clone() },
        "value": s("message"),
        "mechanism": {"type": kind, "handled": !fatal},
    });
    if !frames.is_empty() {
        exception["stacktrace"] = json!({ "frames": frames });
    }
    let mut tags = Map::new();
    for (k, v) in [
        ("prog", s("prog")),
        ("os", s("os")),
        ("os_version", s("os_version")),
        ("arch", s("arch")),
        ("kind", kind.clone()),
        ("component", component.clone()),
        ("thread", s("thread")),
    ] {
        if !v.is_empty() {
            tags.insert(k.into(), json!(tag(&v)));
        }
    }
    let mut ev = json!({
        "event_id": event_id,
        "timestamp": r["time"].as_u64().unwrap_or(0),
        "level": if fatal { "fatal" } else if kind == "warning" { "warning" } else { "error" },
        "platform": "native",
        "logger": "luch.crash",
        "release": format!("{}@{}", s("prog"), s("version")),
        "environment": ENVIRONMENT,
        "exception": {"values": [exception]},
        "fingerprint": [s("signature")],
        "tags": tags,
        "contexts": {
            "os": {"name": s("os"), "version": s("os_version"), "kernel_version": s("kernel")},
            "device": {"arch": s("arch")},
        },
    });
    if let Some(l) = r["location"].as_str() {
        ev["extra"] = json!({ "location": l });
    }
    ev
}

/// 32 hex digits, random enough for an event id.
fn random_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut a = RandomState::new().build_hasher();
    a.write_u128(nanos);
    a.write_u32(std::process::id());
    let x = a.finish();
    let mut b = RandomState::new().build_hasher();
    b.write_u64(x);
    b.write_u128(nanos);
    format!("{x:016x}{:016x}", b.finish())
}

/// FNV-1a: a short stable name for a signature's file.
fn hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------- the spool ----------

/// Reports waiting in a spool, oldest first.
fn pending(spool: &Path) -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = std::fs::read_dir(spool)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    all.sort();
    all
}

/// Keeps a report in `spool` (written whole, then renamed: a sender never reads half of one) and keeps the spool
/// small. Its path.
fn keep(spool: &Path, report: &Value, time_ms: u128) -> io::Result<PathBuf> {
    std::fs::create_dir_all(spool)?;
    let name = format!("{time_ms:013}-{}", &random_id()[..8]);
    let tmp = spool.join(format!("{name}.tmp"));
    let path = spool.join(format!("{name}.json"));
    std::fs::write(&tmp, report.to_string())?;
    std::fs::rename(&tmp, &path)?;
    let all = pending(spool);
    for old in &all[..all.len().saturating_sub(PENDING)] {
        let _ = std::fs::remove_file(old);
    }
    Ok(path)
}

/// When each signature was last sent: `sent/<hash>` holds the unix time.
fn last_sent(spool: &Path, sig: &str) -> Option<u64> {
    std::fs::read_to_string(spool.join("sent").join(hash(sig)))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// Whether a report of `sig` may go at `now`: not sent within the hour, and fewer than 30 sent in a day. Forgets
/// sendings older than a day.
fn allowed(spool: &Path, sig: &str, now: u64) -> bool {
    if last_sent(spool, sig).is_some_and(|t| now.saturating_sub(t) < PER_SIGNATURE) {
        return false;
    }
    let mut today = 0;
    for e in std::fs::read_dir(spool.join("sent"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let t: Option<u64> = std::fs::read_to_string(e.path())
            .ok()
            .and_then(|s| s.trim().parse().ok());
        match t {
            Some(t) if now.saturating_sub(t) < 86_400 => today += 1,
            _ => {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    today < PER_DAY
}

fn mark_sent(spool: &Path, sig: &str, now: u64) {
    let dir = spool.join("sent");
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(dir.join(hash(sig)), now.to_string());
}

/// Sends an envelope: (url, `X-Sentry-Auth`, body) → the HTTP status.
type Post<'a> = &'a dyn Fn(&str, &str, &[u8]) -> Result<u16, String>;

/// What became of one report.
#[derive(Debug, PartialEq)]
enum Outcome {
    Sent,
    /// Dropped: unreadable, too old, too many of its kind, or refused for good by the server.
    Dropped,
    /// Kept for later: no network, the server busy or down. Nothing more is tried now.
    Later,
}

/// Sends what waits in `spool`, oldest first, through `post` (url, auth, body → HTTP status). Stops at the first
/// report that must wait.
fn flush_spool(spool: &Path, dsn: &Dsn, client: &str, now: u64, post: Post<'_>) -> Vec<Outcome> {
    let mut out = Vec::new();
    // Taken by a sender that went away mid-way: back in the queue.
    for e in std::fs::read_dir(spool).into_iter().flatten().flatten() {
        let p = e.path();
        let stale = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| m.elapsed().ok())
            .is_some_and(|age| age.as_secs() >= STALE_CLAIM);
        if p.extension().is_some_and(|x| x == "sending" || x == "tmp") && stale {
            let _ = std::fs::rename(&p, p.with_extension("json"));
        }
    }
    for path in pending(spool) {
        // Taken: another process sending the same spool skips it.
        let claimed = path.with_extension("sending");
        if std::fs::rename(&path, &claimed).is_err() {
            continue;
        }
        let report: Option<Value> = std::fs::read_to_string(&claimed)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        let outcome = match report {
            None => Outcome::Dropped,
            Some(r) => {
                let sig = r["signature"].as_str().unwrap_or("").to_string();
                let time = r["time"].as_u64().unwrap_or(0);
                if now.saturating_sub(time) > MAX_AGE || !allowed(spool, &sig, now) {
                    Outcome::Dropped
                } else {
                    let id = random_id();
                    let ev = event(&r, &id).to_string();
                    let body = envelope(
                        &json!({"event_id": id, "sent_at": utc(now)}),
                        &[(json!({"type": "event"}), ev.as_bytes())],
                    );
                    match post(&dsn.url, &dsn.auth(client), &body) {
                        Ok(s) if (200..300).contains(&s) => {
                            mark_sent(spool, &sig, now);
                            Outcome::Sent
                        }
                        Ok(429) | Ok(500..) | Err(_) => Outcome::Later,
                        Ok(_) => Outcome::Dropped,
                    }
                }
            }
        };
        if outcome == Outcome::Later {
            let _ = std::fs::rename(&claimed, &path);
        } else {
            let _ = std::fs::remove_file(&claimed);
        }
        let stop = outcome == Outcome::Later;
        out.push(outcome);
        if stop {
            break;
        }
    }
    out
}

// ---------- sending ----------

/// `(tls, host, port, path)` of an http(s) URL.
fn split_url(url: &str) -> Option<(bool, String, u16, String)> {
    let (tls, rest) = match url.split_once("://")? {
        ("https", r) => (true, r),
        ("http", r) => (false, r),
        _ => return None,
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let default = if tls { 443 } else { 80 };
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        (h, after.strip_prefix(':').map(str::parse).transpose().ok()?)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p.parse().ok()?)),
            None => (authority, None),
        }
    };
    (!host.is_empty()).then(|| {
        (
            tls,
            host.to_string(),
            port.unwrap_or(default),
            path.to_string(),
        )
    })
}

/// The request written, the status line read: the status.
fn exchange(s: &mut (impl Read + Write), head: &str, body: &[u8]) -> Result<u16, String> {
    s.write_all(head.as_bytes())
        .and_then(|_| s.write_all(body))
        .and_then(|_| s.flush())
        .map_err(|e| e.to_string())?;
    let mut got = Vec::new();
    let mut b = [0u8; 256];
    while !got.windows(2).any(|w| w == b"\r\n") && got.len() < 4096 {
        match s.read(&mut b) {
            Ok(0) => break,
            Ok(n) => got.extend(&b[..n]),
            Err(e) => return Err(e.to_string()),
        }
    }
    let line = String::from_utf8_lossy(&got);
    line.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| format!("no HTTP answer: {}", line.lines().next().unwrap_or("")))
}

/// POSTs an envelope: through WinHTTP on Windows; elsewhere (the tests) plain HTTP only. The status.
pub fn post(url: &str, auth: &str, body: &[u8]) -> Result<u16, String> {
    #[cfg(windows)]
    return crate::win::http::post(url, auth, body, TIMEOUT);
    #[cfg(not(windows))]
    post_plain(url, auth, body)
}

/// HTTP/1.1 over a plain TCP connection.
#[cfg_attr(windows, allow(dead_code))]
fn post_plain(url: &str, auth: &str, body: &[u8]) -> Result<u16, String> {
    let (tls, host, port, path) = split_url(url).ok_or("not a URL")?;
    if tls {
        return Err("HTTPS goes through WinHTTP, on Windows only".into());
    }
    let addrs = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?;
    let mut last = "no address".to_string();
    let mut tcp = None;
    for a in addrs {
        match TcpStream::connect_timeout(&a, TIMEOUT) {
            Ok(s) => {
                tcp = Some(s);
                break;
            }
            Err(e) => last = e.to_string(),
        }
    }
    let mut tcp = tcp.ok_or(last)?;
    let _ = tcp.set_read_timeout(Some(TIMEOUT));
    let _ = tcp.set_write_timeout(Some(TIMEOUT));
    let host_header = match (host.contains(':'), port == 80) {
        (true, true) => format!("[{host}]"),
        (true, false) => format!("[{host}]:{port}"),
        (false, true) => host.clone(),
        (false, false) => format!("{host}:{port}"),
    };
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {host_header}\r\nX-Sentry-Auth: {auth}\r\n\
         Content-Type: application/x-sentry-envelope\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    exchange(&mut tcp, &head, body)
}

// ---------- the program's side ----------

/// The program reports are made for.
pub struct App {
    pub prog: String,
    pub version: String,
    pub system: System,
    pub scrub: Scrub,
    /// The config directory: the switch and the spool.
    pub dir: PathBuf,
    pub dsn: Dsn,
}

static APP: OnceLock<App> = OnceLock::new();
static FLUSHING: AtomicBool = AtomicBool::new(false);
static AGAIN: AtomicBool = AtomicBool::new(false);
/// Signatures kept by this process lately: a failure repeating in a loop is written once.
static SEEN: Mutex<Option<HashMap<String, Instant>>> = Mutex::new(None);
/// The names of the devices this process talked to (a TV's, a phone's): taken out of reports like the user's.
static PRIVATE: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// A name to keep out of reports (a receiver's or a sender's, which people name after themselves or their home).
pub fn private(name: &str) {
    let name = name.trim();
    if name.chars().count() < 3 {
        return;
    }
    if let Ok(mut all) = PRIVATE.lock() {
        if !all.iter().any(|n| n == name) && all.len() < 200 {
            all.push(name.to_string());
        }
    }
}

thread_local! {
    static IN_HOOK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Starts automatic reports for program `prog` (its version `version`): a panic on any thread is kept and sent,
/// and what an earlier run kept is sent now, in the background. Without a DSN nothing is done at all.
pub fn install(prog: &str, version: &str) {
    let (Some(dsn), Some(dir)) = (dsn(), config_dir()) else {
        return;
    };
    let app = App {
        prog: prog.to_string(),
        version: version.to_string(),
        system: System::here(),
        scrub: Scrub::here(),
        dir,
        dsn,
    };
    if APP.set(app).is_err() {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if !IN_HOOK.with(|h| h.replace(true)) {
            on_panic(info);
            IN_HOOK.with(|h| h.set(false));
        }
        previous(info);
    }));
    #[cfg(windows)]
    seh::install();
    kick();
}

/// A fatal exception (an access violation in a driver's code, a stack overflow): one short record, written from a
/// fresh thread (the crashing one may have no stack left), before Windows ends the process.
#[cfg(windows)]
mod seh {
    use windows::Win32::Foundation::NTSTATUS;
    use windows::Win32::System::Diagnostics::Debug::{
        SetUnhandledExceptionFilter, EXCEPTION_POINTERS,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    const CONTINUE_SEARCH: i32 = 0;

    pub fn install() {
        // SAFETY: a filter of ours for the whole process; the previous one (none in a Rust program) is not kept.
        unsafe {
            SetUnhandledExceptionFilter(Some(filter));
        }
    }

    pub fn name(code: u32) -> &'static str {
        match code {
            0xC000_0005 => "access violation",
            0xC000_00FD => "stack overflow",
            0xC000_0409 => "stack buffer overrun",
            0xC000_001D => "illegal instruction",
            0xC000_0094 => "integer divide by zero",
            0xC000_0006 => "in-page error",
            0xC000_0374 => "heap corruption",
            0xE06D_7363 => "C++ exception",
            _ => "exception",
        }
    }

    unsafe extern "system" fn filter(info: *const EXCEPTION_POINTERS) -> i32 {
        // SAFETY: Windows hands a valid EXCEPTION_POINTERS for the exception being raised.
        let (code, address) = unsafe {
            info.as_ref()
                .and_then(|p| p.ExceptionRecord.as_ref())
                .map(|r| (r.ExceptionCode, r.ExceptionAddress as usize))
                .unwrap_or((NTSTATUS(0), 0))
        };
        let code = code.0 as u32;
        // SAFETY: this program's own module, no reference taken.
        let base = unsafe { GetModuleHandleW(None) }.map_or(0, |m| m.0 as usize);
        // Where in luch-win.exe, without the random base: the same place each time (an address elsewhere, in a
        // driver or a system library, says nothing across computers).
        let location = address
            .checked_sub(base)
            .filter(|o| base != 0 && *o < 256 << 20)
            .map(|o| format!("luch-win.exe+0x{o:x}:0"));
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        let message = format!("{} (0x{code:08X})", name(code));
        let t = std::thread::Builder::new().spawn(move || {
            if let Some(app) = super::APP.get() {
                super::report(
                    app,
                    "exception",
                    "exception",
                    &message,
                    location,
                    Vec::new(),
                    &thread,
                );
                // A moment to send it now; the next start sends it otherwise.
                super::wait(std::time::Duration::from_secs(3));
            }
        });
        if let Ok(t) = t {
            let _ = t.join();
        }
        CONTINUE_SEARCH
    }
}

fn on_panic(info: &std::panic::PanicHookInfo<'_>) {
    let Some(app) = APP.get() else { return };
    let p = info.payload();
    let message = p
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "Box<dyn Any>".into());
    let location = info
        .location()
        .map(|l| format!("{}:{}", short_path(l.file()), l.line()));
    let trace = std::backtrace::Backtrace::force_capture().to_string();
    let thread = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_string();
    report(
        app,
        "panic",
        "panic",
        &message,
        location,
        frames(&trace),
        &thread,
    );
}

/// A failure the program lives through but the person notices (a session ended, the encoder did not start): kept
/// and sent like a panic, as an error of `component`. Nothing happens unless `install` was called.
pub fn error(component: &str, message: &str) {
    let Some(app) = APP.get() else { return };
    let thread = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_string();
    report(app, "error", component, message, None, Vec::new(), &thread);
}

/// Something failed and another way took over, so the person noticed nothing (an encoder that refused, another
/// that started): sent like `error`, at the level of a warning.
pub fn warning(component: &str, message: &str) {
    let Some(app) = APP.get() else { return };
    let thread = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .to_string();
    report(
        app,
        "warning",
        component,
        message,
        None,
        Vec::new(),
        &thread,
    );
}

/// The lock, waited for a moment while another thread reports (with one try its names stayed in this report, or the
/// same failure was kept twice). Never for good: a panic while this very thread holds it must not wait for itself.
fn lock_soon<T>(m: &Mutex<T>) -> Option<std::sync::MutexGuard<'_, T>> {
    let until = Instant::now() + Duration::from_millis(100);
    loop {
        match m.try_lock() {
            Ok(g) => return Some(g),
            Err(std::sync::TryLockError::Poisoned(p)) => return Some(p.into_inner()),
            Err(_) if Instant::now() >= until => return None,
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

fn report(
    app: &App,
    kind: &'static str,
    component: &str,
    message: &str,
    location: Option<String>,
    frames: Vec<Frame>,
    thread: &str,
) {
    if !enabled_in(&app.dir) {
        return;
    }
    let mut sc = app.scrub.clone();
    if let Some(names) = lock_soon(&PRIVATE) {
        sc.add(&names, "<name>");
    }
    let r = Record {
        kind,
        component: tag(component),
        message: cut(&sc.text(message.trim())),
        location: location.map(|l| sc.text(&l)),
        frames: frames
            .into_iter()
            .map(|f| Frame {
                function: sc.text(&f.function),
                file: f.file.map(|p| sc.text(&short_path(&p))),
                line: f.line,
            })
            .collect(),
        thread: sc.text(thread),
    };
    let json = spool_json(app, &r, now());
    let sig = json["signature"].as_str().unwrap_or("").to_string();
    if let Some(mut seen) = lock_soon(&SEEN) {
        let seen = seen.get_or_insert_with(HashMap::new);
        if seen
            .get(&sig)
            .is_some_and(|t| t.elapsed().as_secs() < PER_SIGNATURE)
        {
            return;
        }
        seen.insert(sig.clone(), Instant::now());
    }
    let spool = app.dir.join(SPOOL);
    if last_sent(&spool, &sig).is_some_and(|t| now().saturating_sub(t) < PER_SIGNATURE) {
        return;
    }
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    if keep(&spool, &json, ms).is_ok() {
        kick();
    }
}

/// Sends the spool in a background thread (one at a time; asked again while sending, it goes once more).
fn kick() {
    AGAIN.store(true, Ordering::SeqCst);
    if FLUSHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("luch-reports".into())
        .spawn(|| loop {
            AGAIN.store(false, Ordering::SeqCst);
            if let Some(app) = APP.get() {
                let spool = app.dir.join(SPOOL);
                if enabled_in(&app.dir) {
                    let client = format!("{}/{}", app.prog, app.version);
                    flush_spool(&spool, &app.dsn, &client, now(), &post);
                } else {
                    for f in pending(&spool) {
                        let _ = std::fs::remove_file(f);
                    }
                }
            }
            FLUSHING.store(false, Ordering::SeqCst);
            if !AGAIN.load(Ordering::SeqCst) || FLUSHING.swap(true, Ordering::SeqCst) {
                break;
            }
        });
    if spawned.is_err() {
        FLUSHING.store(false, Ordering::SeqCst);
    }
}

/// Waits up to `max` for the reports being sent (a program about to exit on purpose).
pub fn wait(max: Duration) {
    let until = Instant::now() + max;
    while FLUSHING.load(Ordering::SeqCst) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `f`'s answer, a panic in it turned into an error (the hook has reported it already): a session's thread ends
/// through its usual way out, the tray's state put back, instead of dying with it.
pub fn caught<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|p| {
        Err(p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "a panic".into()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// luch-parity's spec/report_send.json, copied.
    fn report_send() -> Value {
        serde_json::from_str(include_str!("report_send_cases.json")).unwrap()
    }

    #[test]
    fn a_build_given_no_dsn_sends_to_luchs_own_as_dev() {
        let spec = report_send();
        let d = &spec["dsn"];
        assert_eq!(FALLBACK_DSN, d["fallback"].as_str().unwrap());
        let parsed = Dsn::parse(FALLBACK_DSN).unwrap();
        assert_eq!(parsed.key, d["key"].as_str().unwrap());
        assert_eq!(
            parsed.url,
            format!(
                "https://{}/api/{}/envelope/",
                d["host"].as_str().unwrap(),
                d["project"].as_str().unwrap()
            )
        );
        assert_eq!(built(None), (FALLBACK_DSN, "dev"));
        // An empty secret (a fork's CI) is no DSN either.
        assert_eq!(built(Some("")), (FALLBACK_DSN, "dev"));
        assert_eq!(
            built(Some("https://k@reports.example.org/3")),
            ("https://k@reports.example.org/3", "production")
        );
        assert_eq!(d["environment"]["fallback"], "dev");
        assert_eq!(d["environment"]["given_at_build"], "production");
        // Whatever this build was given, what it sends to parses.
        Dsn::parse(BUILT_DSN).unwrap();
        assert!(ENVIRONMENT == "dev" || ENVIRONMENT == "production");
    }

    #[test]
    fn every_crash_event_says_its_environment() {
        let r = json!({"prog": "luch-win", "version": "1.0", "kind": "panic", "message": "x", "signature": "s"});
        assert_eq!(event(&r, "0123")["environment"], ENVIRONMENT);
    }

    #[test]
    fn a_panic_is_caught_as_an_error() {
        assert_eq!(caught(|| Ok::<_, String>(5)), Ok(5));
        assert_eq!(caught(|| Err::<(), _>("no".to_string())), Err("no".into()));
        assert_eq!(
            caught::<()>(|| panic!("index out of range")),
            Err("index out of range".into())
        );
        let n = 3;
        assert_eq!(caught::<()>(|| panic!("at {n}")), Err("at 3".into()));
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("luch-crash-{name}-{}", random_id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn app(dir: &Path) -> App {
        App {
            prog: "luchd".into(),
            version: "0.4.0".into(),
            system: System {
                os: "Example Linux".into(),
                version: "41".into(),
                kernel: "6.8.0".into(),
                arch: "x86_64".into(),
            },
            scrub: Scrub::new(
                Some("/home/alice"),
                &["alice".into()],
                &["alices-laptop".into()],
            ),
            dir: dir.to_path_buf(),
            dsn: Dsn::parse("http://pubkey@127.0.0.1:9/3").unwrap(),
        }
    }

    #[test]
    fn a_dsn_names_the_key_and_the_envelope_endpoint() {
        assert_eq!(
            Dsn::parse("https://0123abcd@reports.example.org/7").unwrap(),
            Dsn {
                key: "0123abcd".into(),
                url: "https://reports.example.org/api/7/envelope/".into()
            }
        );
        assert_eq!(
            Dsn::parse("http://k:secret@127.0.0.1:8000/glitchtip/12/").unwrap(),
            Dsn {
                key: "k".into(),
                url: "http://127.0.0.1:8000/glitchtip/api/12/envelope/".into()
            }
        );
        for bad in [
            "",
            "reports.example.org/7",
            "https://reports.example.org/7",
            "https://k@reports.example.org",
            "https://k@reports.example.org/seven",
            "ftp://k@reports.example.org/7",
        ] {
            assert!(Dsn::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(
            Dsn::parse("https://k@r.example.org/1")
                .unwrap()
                .auth("luchd/0.4.0"),
            "Sentry sentry_version=7, sentry_key=k, sentry_client=luchd/0.4.0"
        );
    }

    /// The same bytes as the Mac's ReportSenderTests (the senders frame envelopes alike).
    #[test]
    fn an_envelope_frames_each_item_with_its_length() {
        let header =
            json!({"event_id": "0123456789abcdef0123456789abcdef", "sent_at": utc(1_767_323_045)});
        let b = envelope(
            &header,
            &[
                (json!({"type": "event"}), br#"{"a":1}"#),
                (
                    json!({"type": "attachment", "filename": "r.zip"}),
                    b"PK\x03\x04\n\n",
                ),
            ],
        );
        assert_eq!(
            b,
            b"{\"event_id\":\"0123456789abcdef0123456789abcdef\",\"sent_at\":\"2026-01-02T03:04:05Z\"}\n\
              {\"length\":7,\"type\":\"event\"}\n{\"a\":1}\n\
              {\"filename\":\"r.zip\",\"length\":6,\"type\":\"attachment\"}\nPK\x03\x04\n\n\n"
        );
    }

    #[test]
    fn utc_dates() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(951_868_799), "2000-02-29T23:59:59Z");
        assert_eq!(utc(1_767_323_045), "2026-01-02T03:04:05Z");
    }

    #[test]
    fn scrubbing_takes_out_names_paths_and_addresses() {
        let s = Scrub::new(
            Some("/srv/people/alice"),
            &["alice".into(), "al".into()],
            &["alices-laptop".into(), "localhost".into()],
        );
        assert_eq!(
            s.text("cannot open /srv/people/alice/Videos/a.mp4 on alices-laptop for ALICE"),
            "cannot open ~/Videos/a.mp4 on <host> for <user>"
        );
        assert_eq!(
            s.text("/home/bob/.config/luch and C:\\Users\\Bob Smith\\AppData and c:/users/eve/x"),
            "/home/<user>/.config/luch and C:\\Users\\<user>\\AppData and c:/users/<user>/x"
        );
        assert_eq!(
            s.text("connect to 192.168.1.5:47800 failed (fe80::1c2b:3aff:fe4d:5e6f%wlan0), via 127.0.0.1"),
            "connect to <ip>:47800 failed (<ip>%wlan0), via 127.0.0.1"
        );
        assert_eq!(
            s.text("[2a02:6b8::5]:443 and 10.0.0.1. then aa:bb:cc:dd:ee:ff"),
            "[<ip>]:443 and <ip>. then <mac>"
        );
        assert_eq!(s.text("mail bob.smith@example.org now"), "mail <email> now");
        let mut s2 = s.clone();
        s2.add(&["Living room TV".into(), "TV".into()], "<name>");
        assert_eq!(
            s2.text("Living room TV: control channel closed, TV off"),
            "<name>: control channel closed, TV off"
        );
        // Not addresses: Rust paths, source lines, versions of three parts, words with "al" in them.
        assert_eq!(
            s.text("luchd::mirror::run at src/mirror.rs:12:5, gstreamer 1.24.2, total"),
            "luchd::mirror::run at src/mirror.rs:12:5, gstreamer 1.24.2, total"
        );
    }

    const TRACE: &str = "   0: std::backtrace_rs::backtrace::libunwind::trace
             at /rustc/abc/library/std/src/../../backtrace/src/backtrace/libunwind.rs:116:5
   1: std::backtrace::Backtrace::create
             at /rustc/abc/library/std/src/backtrace.rs:331:13
   2: luch_win::crash::on_panic::h0123456789abcdef
             at ./luch-proto/src/crash.rs:600:17
   3: <alloc::boxed::Box<dyn for<'a, 'b> core::ops::function::Fn<(&'a std::panic::PanicHookInfo<'b>,), Output = ()> + core::marker::Send + core::marker::Sync> as core::ops::function::Fn<(&std::panic::PanicHookInfo,)>>::call
             at /rustc/abc/library/alloc/src/boxed.rs:2409:9
   3: std::panicking::rust_panic_with_hook
             at /rustc/abc/library/std/src/panicking.rs:841:13
   4: core::panicking::panic_bounds_check
             at /rustc/abc/library/core/src/panicking.rs:280:5
   5: luchd::mirror::frame_of::h1111111111111111
             at /home/alice/git/luch-linux/luchd/src/mirror.rs:77:9
   6: luchd::mirror::run::{{closure}}
             at ./luchd/src/mirror.rs:120:20
   7: tokio::runtime::task::core::Core<T,S>::poll
             at /home/runner/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.47.1/src/runtime/task/core.rs:365:24
   8: luchd::main
   9: std::sys::backtrace::__rust_begin_short_backtrace
             at /rustc/abc/library/std/src/sys/backtrace.rs:152:18
  10: main
  11: __libc_start_main
";

    /// A release build on Windows (CI): the hook's own frame named after folded code, not after the hook.
    const WINDOWS_TRACE: &str = "   0: std::backtrace_rs::backtrace::win64::trace
             at /rustc/abc/library/std/src/../../backtrace/src/backtrace/win64.rs:85
   1: core::ptr::drop_glue::<luch_win::crash::Frame>
   2: std::panicking::panic_with_hook
             at /rustc/abc/library/std/src/panicking.rs:842
   3: std::panicking::panic_handler::closure$0
             at /rustc/abc/library/std/src/panicking.rs:707
   4: std::sys::backtrace::__rust_end_short_backtrace<std::panicking::panic_handler::closure_env$0,never$>
             at /rustc/abc/library/std/src/sys/backtrace.rs:174
   5: std::panicking::panic_handler
             at /rustc/abc/library/std/src/panicking.rs:698
   6: core::panicking::panic_fmt
             at /rustc/abc/library/core/src/panicking.rs:80
   7: luch_crash::deep::down
   8: luch_crash::main
   9: std::sys::backtrace::__rust_begin_short_backtrace
  10: main
";

    #[test]
    fn a_misnamed_frame_of_the_hook_is_cut_with_the_panic() {
        let f = frames(WINDOWS_TRACE);
        assert_eq!(
            f.iter().map(|f| f.function.as_str()).collect::<Vec<_>>(),
            ["luch_crash::deep::down", "luch_crash::main"]
        );
    }

    #[test]
    fn a_backtrace_becomes_the_frames_below_the_panic() {
        let f = frames(TRACE);
        assert_eq!(
            f.iter().map(|f| f.function.as_str()).collect::<Vec<_>>(),
            [
                "luchd::mirror::frame_of",
                "luchd::mirror::run::{{closure}}",
                "tokio::runtime::task::core::Core<T,S>::poll",
                "luchd::main"
            ]
        );
        assert_eq!(
            f[0].file.as_deref(),
            Some("/home/alice/git/luch-linux/luchd/src/mirror.rs")
        );
        assert_eq!(f[0].line, Some(77));
        assert_eq!(f[3].file, None);
        assert_eq!(
            short_path(f[2].file.as_deref().unwrap()),
            "tokio-1.47.1/src/runtime/task/core.rs"
        );
        assert_eq!(
            short_path("/rustc/abc/library/core/src/panicking.rs"),
            "library/core/src/panicking.rs"
        );
    }

    #[test]
    fn the_signature_ignores_numbers_and_takes_our_first_three_frames() {
        let f = frames(TRACE);
        let a = signature(
            "panic",
            "panic",
            "index out of bounds: the len is 3 but the index is 5",
            &f,
            None,
        );
        assert_eq!(
            a,
            "panic|panic|index out of bounds: the len is # but the index is #|\
             luchd::mirror::frame_of < luchd::mirror::run::{{closure}} < luchd::main"
        );
        assert_eq!(
            a,
            signature(
                "panic",
                "panic",
                "index out of bounds: the len is 9 but the index is 12",
                &f,
                None
            )
        );
        assert_ne!(
            a,
            signature("error", "panic", "index out of bounds", &f, None)
        );
        assert_eq!(
            signature(
                "error",
                "video",
                "encoder h264 at 0x7f00ab failed",
                &[],
                None
            ),
            "error|video|encoder h264 at # failed|"
        );
        assert_eq!(
            signature("panic", "panic", "boom", &[], Some("luchd/src/main.rs:12")),
            "panic|panic|boom|luchd/src/main.rs"
        );
    }

    fn sample(dir: &Path) -> Value {
        let a = app(dir);
        let r = Record {
            kind: "panic",
            component: "panic".into(),
            message: "index out of bounds".into(),
            location: Some("luchd/src/mirror.rs:77".into()),
            frames: frames(TRACE),
            thread: "tokio-runtime-worker".into(),
        };
        spool_json(&a, &r, 1_767_323_045)
    }

    #[test]
    fn the_event_is_a_fatal_native_exception_with_its_stack() {
        let d = temp("event");
        let e = event(&sample(&d), "0123456789abcdef0123456789abcdef");
        assert_eq!(e["level"], "fatal");
        assert_eq!(e["platform"], "native");
        assert_eq!(e["release"], "luchd@0.4.0");
        assert_eq!(e["timestamp"], 1_767_323_045);
        let x = &e["exception"]["values"][0];
        assert_eq!(x["type"], "panic");
        assert_eq!(x["value"], "index out of bounds");
        assert_eq!(x["mechanism"], json!({"type": "panic", "handled": false}));
        let frames = x["stacktrace"]["frames"].as_array().unwrap();
        assert_eq!(frames.len(), 4);
        assert_eq!(frames[0]["function"], "luchd::main", "the outermost first");
        assert_eq!(frames[3]["function"], "luchd::mirror::frame_of");
        assert_eq!(frames[3]["lineno"], 77);
        assert_eq!(frames[1]["in_app"], false);
        assert_eq!(frames[3]["in_app"], true);
        assert_eq!(
            e["fingerprint"],
            json!([signature(
                "panic",
                "panic",
                "index out of bounds",
                &crate::crash::frames(TRACE),
                None
            )])
        );
        assert_eq!(
            e["tags"],
            json!({"prog": "luchd", "os": "Example Linux", "os_version": "41", "arch": "x86_64",
                   "kind": "panic", "component": "panic", "thread": "tokio-runtime-worker"})
        );
        assert_eq!(
            e["contexts"],
            json!({"os": {"name": "Example Linux", "version": "41", "kernel_version": "6.8.0"},
                   "device": {"arch": "x86_64"}})
        );
        assert_eq!(e["extra"], json!({"location": "luchd/src/mirror.rs:77"}));
        assert!(e.get("server_name").is_none() && e.get("user").is_none());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn an_error_without_a_stack_is_titled_by_its_part() {
        let d = temp("error");
        let a = app(&d);
        let r = Record {
            kind: "error",
            component: "session".into(),
            message: "pipeline: no encoder".into(),
            location: None,
            frames: vec![],
            thread: "main".into(),
        };
        let e = event(&spool_json(&a, &r, 5), "0123456789abcdef0123456789abcdef");
        assert_eq!(e["level"], "error");
        let x = &e["exception"]["values"][0];
        assert_eq!(x["type"], "session");
        assert_eq!(x["value"], "pipeline: no encoder");
        assert_eq!(x["mechanism"]["handled"], true);
        assert!(x.get("stacktrace").is_none());
        assert!(e.get("extra").is_none());
        let _ = std::fs::remove_dir_all(d);
    }

    /// An encoder that refused and another took over (ladder.rs): the show went on, so it is a warning, not an error.
    #[test]
    fn a_warning_is_neither_fatal_nor_an_error() {
        let d = temp("warning");
        let a = app(&d);
        let r = Record {
            kind: "warning",
            component: "encoder".into(),
            message: "HEVC with NVIDIA HEVC Encoder MFT on Nvidia would not start".into(),
            location: None,
            frames: vec![],
            thread: "main".into(),
        };
        let e = event(&spool_json(&a, &r, 5), "0123456789abcdef0123456789abcdef");
        assert_eq!(e["level"], "warning");
        let x = &e["exception"]["values"][0];
        assert_eq!(x["type"], "encoder");
        assert_eq!(x["mechanism"]["handled"], true);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_lock_another_thread_holds_for_a_moment_is_waited_for() {
        static M: Mutex<u32> = Mutex::new(1);
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let mut g = M.lock().unwrap();
            tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(5));
            *g = 2;
        });
        rx.recv().unwrap();
        assert_eq!(lock_soon(&M).map(|g| *g), Some(2));
        t.join().unwrap();
        let _held = M.lock().unwrap();
        assert!(lock_soon(&M).is_none(), "not for good");
    }

    #[test]
    fn a_report_is_scrubbed_kept_and_written_once() {
        let d = temp("report");
        let a = app(&d);
        let frames = vec![Frame {
            function: "luchd::x".into(),
            file: Some("/home/alice/git/luch/luchd/src/x.rs".into()),
            line: Some(3),
        }];
        report(
            &a,
            "panic",
            "panic",
            "no route to 10.1.2.3 for alice",
            None,
            frames.clone(),
            "main",
        );
        report(
            &a,
            "panic",
            "panic",
            "no route to 10.9.9.9 for alice",
            None,
            frames,
            "main",
        );
        let kept = pending(&d.join(SPOOL));
        assert_eq!(kept.len(), 1, "the same failure again is not kept again");
        let r: Value = serde_json::from_str(&std::fs::read_to_string(&kept[0]).unwrap()).unwrap();
        assert_eq!(r["message"], "no route to <ip> for <user>");
        assert_eq!(r["frames"][0]["file"], "~/git/luch/luchd/src/x.rs");
        assert_eq!(r["prog"], "luchd");
        assert!(!r.to_string().contains("alice"));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn turned_off_nothing_is_kept_and_the_waiting_ones_go() {
        let d = temp("off");
        let a = app(&d);
        report(&a, "error", "video", "first", None, vec![], "main");
        assert_eq!(pending(&d.join(SPOOL)).len(), 1);
        assert!(enabled_in(&d));
        set_enabled_in(&d, false).unwrap();
        assert!(!enabled_in(&d));
        assert!(pending(&d.join(SPOOL)).is_empty());
        report(&a, "error", "video", "second", None, vec![], "main");
        assert!(pending(&d.join(SPOOL)).is_empty());
        set_enabled_in(&d, true).unwrap();
        assert!(enabled_in(&d));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_spool_keeps_the_newest_twenty() {
        let d = temp("spool");
        for i in 0..25u128 {
            keep(&d, &json!({"n": i}), 1_000 + i).unwrap();
        }
        let all = pending(&d);
        assert_eq!(all.len(), PENDING);
        let first: Value =
            serde_json::from_str(&std::fs::read_to_string(&all[0]).unwrap()).unwrap();
        assert_eq!(first["n"], 5);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn once_an_hour_per_signature_thirty_a_day() {
        let d = temp("rate");
        let t = 1_800_000_000;
        assert!(allowed(&d, "a", t));
        mark_sent(&d, "a", t);
        assert!(!allowed(&d, "a", t + 3599));
        assert!(allowed(&d, "a", t + 3600));
        for i in 1..PER_DAY {
            mark_sent(&d, &format!("s{i}"), t + i as u64);
        }
        assert!(!allowed(&d, "new", t + 100), "30 sent today");
        assert!(allowed(&d, "new", t + 86_400 + 100), "a day later");
        assert_eq!(
            std::fs::read_dir(d.join("sent")).unwrap().count(),
            0,
            "the old ones forgotten"
        );
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn flushing_sends_marks_and_keeps_what_must_wait() {
        let d = temp("flush");
        let spool = d.join(SPOOL);
        let now = 1_800_000_000;
        let mut a = sample(&d);
        a["time"] = json!(now - 10);
        let mut b = a.clone();
        b["signature"] = json!("other");
        let mut old = a.clone();
        old["time"] = json!(now - MAX_AGE - 1);
        keep(&spool, &old, 1).unwrap();
        keep(&spool, &a, 2).unwrap();
        keep(&spool, &b, 3).unwrap();
        let dsn = Dsn::parse("http://pubkey@127.0.0.1:9/3").unwrap();
        let got = Mutex::new(Vec::new());
        let answers = Mutex::new(vec![Err("refused".to_string()), Ok(200)]);
        let post = |url: &str, auth: &str, body: &[u8]| {
            got.lock()
                .unwrap()
                .push((url.to_string(), auth.to_string(), body.to_vec()));
            answers.lock().unwrap().pop().unwrap()
        };
        assert_eq!(
            flush_spool(&spool, &dsn, "luchd/0.4.0", now, &post),
            [Outcome::Dropped, Outcome::Sent, Outcome::Later]
        );
        let sent = got.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, "http://127.0.0.1:9/api/3/envelope/");
        assert_eq!(
            sent[0].1,
            "Sentry sentry_version=7, sentry_key=pubkey, sentry_client=luchd/0.4.0"
        );
        let body = String::from_utf8(sent[0].2.clone()).unwrap();
        let lines: Vec<&str> = body.lines().collect();
        let header: Value = serde_json::from_str(lines[0]).unwrap();
        let item: Value = serde_json::from_str(lines[1]).unwrap();
        let ev: Value = serde_json::from_str(lines[2]).unwrap();
        assert_eq!(item["type"], "event");
        assert_eq!(item["length"], lines[2].len());
        assert_eq!(header["event_id"], ev["event_id"]);
        assert_eq!(ev["event_id"].as_str().unwrap().len(), 32);
        assert_eq!(pending(&spool).len(), 1, "the one that must wait is kept");
        assert!(!allowed(&spool, a["signature"].as_str().unwrap(), now + 1));
        assert!(allowed(&spool, "other", now + 1), "not sent: not marked");
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_refusal_for_good_drops_the_report() {
        let d = temp("refused");
        let spool = d.join(SPOOL);
        let mut a = sample(&d);
        a["time"] = json!(100);
        keep(&spool, &a, 1).unwrap();
        let dsn = Dsn::parse("http://k@127.0.0.1:9/3").unwrap();
        let post = |_: &str, _: &str, _: &[u8]| Ok(403);
        assert_eq!(
            flush_spool(&spool, &dsn, "x/1", 200, &post),
            [Outcome::Dropped]
        );
        assert!(pending(&spool).is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn urls_split() {
        assert_eq!(
            split_url("https://reports.example.org/api/7/envelope/"),
            Some((
                true,
                "reports.example.org".into(),
                443,
                "/api/7/envelope/".into()
            ))
        );
        assert_eq!(
            split_url("http://127.0.0.1:8000/x"),
            Some((false, "127.0.0.1".into(), 8000, "/x".into()))
        );
        assert_eq!(
            split_url("http://[::1]:9/"),
            Some((false, "::1".into(), 9, "/".into()))
        );
        assert_eq!(split_url("ftp://x/"), None);
    }

    #[test]
    fn posting_over_plain_http_reads_the_status() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut got = Vec::new();
            let mut b = [0u8; 4096];
            while !String::from_utf8_lossy(&got).ends_with("body!") {
                let n = c.read(&mut b).unwrap();
                assert!(n > 0);
                got.extend(&b[..n]);
            }
            c.write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                .unwrap();
            String::from_utf8(got).unwrap()
        });
        let status = post_plain(
            &format!("http://127.0.0.1:{port}/api/3/envelope/"),
            "Sentry k",
            b"body!",
        );
        assert_eq!(status, Ok(202));
        let req = server.join().unwrap();
        assert!(
            req.starts_with("POST /api/3/envelope/ HTTP/1.1\r\n"),
            "{req}"
        );
        assert!(req.contains(&format!("\r\nHost: 127.0.0.1:{port}\r\n")));
        assert!(req.contains("\r\nX-Sentry-Auth: Sentry k\r\n"));
        assert!(req.contains("\r\nContent-Type: application/x-sentry-envelope\r\n"));
        assert!(req.contains("\r\nContent-Length: 5\r\n"));
    }
}
