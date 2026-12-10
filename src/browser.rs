//! The browser extension's host (luch-linux browser-extension, Chrome and Firefox native messaging), as luchctl's
//! native.rs speaks it to luchd. Windows has no daemon to pass requests on to, so this process is the sender itself:
//! the browser starts it, keeps it while the extension is connected, and each cast's session lives here.
//!
//! Each message is a 4-byte native-endian length and then JSON.
//! In:  {"id":1,"op":"receivers"}  → {"id":1,"ok":[{"id","name","model","connected","mirroring","media","kind",
//!                                                   "media_types","levels"}]}
//!      {"id":2,"op":"cast","receiver":R,"items":[url],"options":{...}} → {"id":2,"ok":"media"}
//!      {"id":3,"op":"cmd","receiver":R,"cmd":{"do":"pause"}}  → {"id":3,"ok":true}
//!      {"id":4,"op":"state","receiver":R}  → {"id":4,"ok":{the last media_state, or {}}}
//!      {"id":5,"op":"stop","receiver":R}   → {"id":5,"ok":true}
//!      {"id":6,"op":"version"}             → {"id":6,"ok":"0.5.1"}
//!      {"id":7,"op":"levels"}              → {"id":7,"ok":[{"id","levels"}]}  what is known now of the TVs
//!                                             listed before; then each is asked again and every change for 2.5 s
//!                                             comes as {"event":"levels","tvs":[{"id","levels"}]}
//!      {"id":8,"op":"nav","receiver":R,"nav":{...}|null} → {"id":8,"ok":true}: media_nav to a Luch receiver
//!      {"id":9,"op":"nav","receiver":R,"failed":"why"}   → {"id":9,"ok":true}: nav_failed for its media_go
//!      (a `failed` of any kind is a failure, its reason one line of 300 characters at most; the nav reaches the TV
//!      by the rule shared with luchd, the Mac and the receiver, PROTOCOL.md 4b: only its fields, texts one line)
//! Each row of "receivers" carries "levels" too: {"text":"🔊 35% · 🔋 80%","volume","muted","battery","charging"},
//! the fields only when known, {} when nothing is (PROTOCOL.md 4e; the same as the Mac's and luchctl's hosts), and
//! "show":{"text","buttons":[{"do","by"?,"label"}]} when the TV shows something (4o, as luchd's LevelsChanged); the
//! same in the "levels" answer and events.
//! Out, unasked: {"event":"state","receiver":R,"state":{...}} for every media_state, {"state":"stopped"} at the end;
//!      {"event":"go","receiver":R,"to":"next"|"prev"} when the TV asks for another episode (PROTOCOL.md 4b, Episodes),
//!      to this browser only (the one whose cast it is); a media_go to anywhere else is logged and ignored.
//!      The page answers with a cast (`options.nav` becomes media's `nav`) or a `failed`; after 30 s the host answers
//!      nav_failed itself. {"event":"levels",...} after a "levels" (above).
//! A failure answers {"id":n,"error":"<reason>"}.
//!
//! The TV fetches what it plays itself (`via: direct`), or, for a link only this PC reaches (`via: sender`: a private
//! address, a VPN, the page's login), from this PC, which fetches it with the page's headers and passes it on
//! (relay.rs), HLS playlists and DASH manifests rewritten to point back here. `via: browser` is passed on the same
//! way, but the browser fetches it (browser_way.rs: its proxy or VPN extension, its cookies), each request a `fetch`
//! to the extension answered with `head`, `body` and `end` on this same pipe (luch-linux
//! browser-extension/README.md, "The host's messages").

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::control::{Channel, PairUi, Stream, Target};

pub const HOST: &str = "dev.luch.host";
/// The ids Chromium browsers give the extension: a copy loaded unpacked has the one the `key` in its manifest.json
/// fixes; one from the Chrome Web Store has the store's. The same list as luch-linux's luchctl/src/native.rs
/// CHROME_IDS and luch-mac's NativeHost.swift (luch-linux browser-extension/store/README.md, "Extension ids").
pub const CHROME_IDS: &[&str] = &[
    "enoggfebgncdlpimolmheljkneecempd",
    "ekjbcgaelnobmdedabnbedpflgphhdfk",
];
pub const FIREFOX_ID: &str = "luch@toxblh.github.io";
/// Browsers cap a message to the host at 4 GB and from it at 1 MB; ours are small.
const MAX_IN: u32 = 1024 * 1024;
/// The headers a TV takes along when it fetches (PROTOCOL.md 4b).
const PASSED_HEADERS: [&str; 5] = ["Referer", "User-Agent", "Origin", "Cookie", "Authorization"];

/// How long after the "levels" op its events may come.
const LEVELS_FOR: Duration = Duration::from_millis(2500);

/// Asks the TVs given at once (Luch by a probe hello, the others by their own protocols; the caller picked them with
/// `Board::claim`) and tells each change as {"event":"levels","tvs":[{"id","levels"}]} as it comes, for at most
/// LEVELS_FOR. A TV that does not answer keeps young values; older ones are cleared, and that is told too.
fn ask_levels<W: Write + Send + 'static>(
    out: Arc<Mutex<W>>,
    me: (String, String),
    pairs: Option<std::path::PathBuf>,
    luch: Vec<Target>,
    others: Vec<(String, crate::tvs::Device)>,
) {
    let since = std::time::Instant::now();
    let paired = |id: &str| paired_in(pairs.as_deref(), id);
    let board = crate::levels::board();
    let tell = |id: &str, key: &str, changed: bool| {
        if changed && since.elapsed() < LEVELS_FOR {
            let tv = json!({"id": id, "levels": levels_json(key, &me.0, paired(id))});
            let _ = write_frame(
                &mut *out.lock().unwrap(),
                &json!({"event": "levels", "tvs": [tv]}),
            );
        }
    };
    std::thread::scope(|s| {
        for t in &luch {
            let (me, tell) = (&me, &tell);
            s.spawn(move || {
                let key = crate::levels::key(&t.to);
                // A paired TV over TLS with its pin: its welcome says what it shows too (PROTOCOL.md 4o).
                let changed = match crate::levels::ask_tv(
                    t.to,
                    t.tls_port,
                    &t.id,
                    crate::levels::QUERY,
                    (&me.0, &me.1),
                ) {
                    Some((w, show)) => board.asked(&key, &w, show),
                    None => board.failed(&key),
                };
                tell(&t.id, &key, changed);
            });
        }
        for (id, d) in &others {
            let tell = &tell;
            s.spawn(move || {
                let got = crate::tvs::levels_now(std::slice::from_ref(d), crate::levels::QUERY);
                let changed = match got.into_iter().next().flatten() {
                    Some(got) => board.answer(id, &got),
                    None => board.failed(id),
                };
                tell(id, id, changed);
            });
        }
    });
}

/// What the board knows of `key`, for a row: `{"text", "volume", "muted", "battery", "charging"}`, the fields known,
/// and `show` (`{"text", "buttons"}`, as luchd's LevelsChanged has it) when something is shown (PROTOCOL.md 4o), so the
/// popup can show it. `own_id`: this PC's hello id (its own show is "from this device"). Its buttons only when this
/// PC is `paired` with the TV or the show is its own: nothing else would be let through ("cmd").
fn levels_json(key: &str, own_id: &str, paired: bool) -> Value {
    let board = crate::levels::board();
    let mut v = board.get(key).unwrap_or_default().to_json();
    let s = board.show(key);
    let mut show = s.to_json(own_id);
    if show.get("text").is_some() {
        if !paired && !crate::show::is_own(&s, own_id) {
            show["buttons"] = json!([]);
        }
        v["show"] = show;
    }
    v
}

/// Whether the Luch TV `id` is pinned in `dir` (paired with this PC).
fn paired_in(dir: Option<&std::path::Path>, id: &str) -> bool {
    !id.is_empty() && dir.is_some_and(|d| crate::pair::pinned_fp(d, id).is_some())
}

/// A `media_cmd` from the page's `cmd` for another device's show (PROTOCOL.md 4o): its `do`, one the protocol
/// names, and `pos` and `by` when they are numbers; None for anything else.
fn show_cmd(cmd: &Value) -> Option<Value> {
    const DO: [&str; 8] = [
        "play", "pause", "toggle", "seek", "skip", "next", "prev", "stop",
    ];
    let d = cmd["do"].as_str().filter(|d| DO.contains(d))?;
    let mut m = json!({"t": "media_cmd", "do": d});
    for k in ["pos", "by"] {
        if let Some(x) = cmd[k].as_f64().filter(|x| x.is_finite()) {
            m[k] = json!(x);
        }
    }
    Some(m)
}

/// A Luch row's levels: its probe's welcome, kept on the board (a session's pushes keep it current there).
fn luch_levels(t: &Target, w: &Value, own_id: &str, paired: bool) -> Value {
    let key = crate::levels::key(&t.to);
    crate::levels::board().owner(&key, &t.id);
    if w["t"] == "welcome" {
        // The plain port's: what it says of the show is for a stranger (busy); a paired TV's query tells the rest.
        crate::levels::board().update(&key, |l| l.apply_welcome(w));
    }
    levels_json(&key, own_id, paired)
}

pub fn read_frame(r: &mut impl Read) -> io::Result<Option<Value>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_ne_bytes(len);
    if n > MAX_IN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too long",
        ));
    }
    let mut buf = vec![0u8; n as usize];
    r.read_exact(&mut buf)?;
    serde_json::from_slice(&buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

pub fn write_frame(w: &mut impl Write, v: &Value) -> io::Result<()> {
    let s = v.to_string();
    w.write_all(&(s.len() as u32).to_ne_bytes())?;
    w.write_all(s.as_bytes())?;
    w.flush()
}

/// Started by a browser: Chrome and its kin pass the extension's origin, Firefox the manifest and the extension id.
pub fn started_by_browser(args: &[String]) -> bool {
    args.iter()
        .any(|a| a.starts_with("chrome-extension://") || a == FIREFOX_ID)
}

/// The host manifest a browser reads.
pub fn manifest(path: &str, firefox: bool) -> Value {
    let mut m = json!({
        "name": HOST,
        "description": "Luch: cast a video from a web page to a TV",
        "path": path,
        "type": "stdio",
    });
    if firefox {
        m["allowed_extensions"] = json!([FIREFOX_ID]);
    } else {
        let origins: Vec<String> = CHROME_IDS
            .iter()
            .map(|id| format!("chrome-extension://{id}/"))
            .collect();
        m["allowed_origins"] = json!(origins);
    }
    m
}

/// Where each browser looks for the manifest of a host, under HKCU: (key, Firefox's manifest).
pub const REGISTRY: [(&str, bool); 6] = [
    (
        r"Software\Google\Chrome\NativeMessagingHosts\dev.luch.host",
        false,
    ),
    (
        r"Software\Chromium\NativeMessagingHosts\dev.luch.host",
        false,
    ),
    (
        r"Software\Microsoft\Edge\NativeMessagingHosts\dev.luch.host",
        false,
    ),
    (
        r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\dev.luch.host",
        false,
    ),
    (
        r"Software\Vivaldi\NativeMessagingHosts\dev.luch.host",
        false,
    ),
    (r"Software\Mozilla\NativeMessagingHosts\dev.luch.host", true),
];

/// The browser's own key a host key sits under (`Software\Google\Chrome` for Chrome's): there when it has run here.
pub fn vendor_key(key: &str) -> &str {
    key.split_once(r"\NativeMessagingHosts")
        .map_or(key, |(v, _)| v)
}

/// A YouTube video's id and start (s): it plays in the TV's own YouTube app (PROTOCOL.md 4f).
pub fn youtube(url: &str) -> Option<(String, f64)> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    let host = host.trim_start_matches("www.").trim_start_matches("m.");
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let param = |k: &str| {
        query
            .split('&')
            .find_map(|kv| kv.strip_prefix(k).and_then(|v| v.strip_prefix('=')))
    };
    let id = match host {
        "youtu.be" => path.split('/').next()?.to_string(),
        "youtube.com" | "music.youtube.com" if path == "watch" => param("v")?.to_string(),
        "youtube.com" => path
            .strip_prefix("shorts/")
            .or(path.strip_prefix("live/"))?
            .to_string(),
        _ => return None,
    };
    let ok = id.len() == 11
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let start = param("t")
        .map(|t| t.trim_end_matches('s'))
        .and_then(|t| t.parse::<f64>().ok())
        .unwrap_or(0.0);
    ok.then_some((id, start))
}

fn is_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// The message that plays `url` on the TV with the page's `options` (title, start, mime, rate, paused, poster,
/// headers, subs, sources), as luchd builds it for a link the TV fetches itself.
pub fn media_message(url: &str, o: &Value) -> Result<Value, String> {
    if !is_url(url) {
        // The page may only cast links, never this computer's files.
        return Err("only http and https links are cast from a browser".into());
    }
    let start = o["start"].as_f64().unwrap_or(0.0).max(0.0);
    if let Some((id, t)) = youtube(url) {
        let start = if start > 0.0 { start } else { t };
        return Ok(json!({"t": "open_app", "app": "youtube", "id": id, "start": start}));
    }
    let mime = o["mime"].as_str().unwrap_or("");
    let mut first = json!({"url": url});
    if !mime.is_empty() {
        first["mime"] = json!(mime);
    }
    let mut src: Vec<Value> = o["sources"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["url"].as_str().is_some_and(is_url))
        .take(12)
        .map(|s| {
            let mut e = json!({"url": s["url"]});
            for k in ["mime", "w", "h", "codec"] {
                if !s[k].is_null() {
                    e[k] = s[k].clone();
                }
            }
            if e["mime"].is_null() && !mime.is_empty() {
                e["mime"] = json!(mime);
            }
            e
        })
        .collect();
    if src.is_empty() {
        src.push(first);
    }
    let title = o["title"].as_str().map(String::from).unwrap_or_else(|| {
        let path = url.split(['?', '#']).next().unwrap_or(url);
        let name = path.rsplit('/').next().unwrap_or(path);
        name.rsplit_once('.').map_or(name, |(a, _)| a).to_string()
    });
    let mut msg = json!({"t": "media", "via": "direct", "src": src, "title": title});
    if start > 0.0 {
        msg["start"] = json!(start);
    }
    if o["paused"] == true {
        msg["paused"] = json!(true);
    }
    if let Some(r) = o["rate"].as_f64() {
        msg["rate"] = json!(r);
    }
    if let Some(p) = o["poster"].as_str().filter(|p| is_url(p)) {
        msg["poster"] = json!(p);
    }
    let headers: serde_json::Map<String, Value> = o["headers"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| {
            let name = PASSED_HEADERS.iter().find(|n| n.eq_ignore_ascii_case(k))?;
            let v = v.as_str().filter(|s| !s.contains(['\r', '\n']))?;
            Some((name.to_string(), json!(v)))
        })
        .collect();
    if !headers.is_empty() {
        msg["headers"] = Value::Object(headers);
    }
    let subs: Vec<Value> = o["subs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| is_url(s))
        .enumerate()
        .map(|(n, s)| {
            let name = s
                .split(['?', '#'])
                .next()
                .unwrap_or(s)
                .rsplit('/')
                .next()
                .unwrap_or(s);
            let mime = if name.ends_with(".srt") {
                "application/x-subrip"
            } else {
                "text/vtt"
            };
            json!({"id": format!("s{n}"), "url": s, "mime": mime, "label": name})
        })
        .collect();
    if !subs.is_empty() {
        msg["subs"] = json!(subs);
    }
    // Where the video sits in a series (PROTOCOL.md 4b, Episodes): the receiver offers the other episodes.
    if o["nav"].is_object() {
        msg["nav"] = clean_nav(&o["nav"]);
    }
    Ok(msg)
}

/// The longest text of the page's nav the TV gets (a title, the show's name), in characters.
const NAV_TEXT: usize = 200;
/// The longest reason of the page's `failed` the TV gets, in characters.
const FAILED_TEXT: usize = 300;

/// `s` as one line the TV can show as it is (the rule shared with luchd, the Mac and the receiver, PROTOCOL.md 4b):
/// control characters (C0, C1), line and paragraph separators, zero-width and invisible characters and direction
/// marks (which would turn the text around or hide part of it) become spaces, runs of white space one space, the ends
/// trimmed, then `cap` characters (code points) at most, trimmed again after the cut.
fn one_line(s: &str, cap: usize) -> String {
    let hidden = |c: char| {
        c.is_control()
            || matches!(c,
                '\u{2028}' | '\u{2029}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2060}'..='\u{2065}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{061C}')
    };
    let spaced: String = s.chars().map(|c| if hidden(c) { ' ' } else { c }).collect();
    spaced
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(cap)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// A text of the nav: one line of `NAV_TEXT` at most, or nothing when it is not text or nothing is left of it.
fn nav_text(v: &Value) -> Option<Value> {
    v.as_str()
        .map(|s| one_line(s, NAV_TEXT))
        .filter(|s| !s.is_empty())
        .map(Value::String)
}

/// A number of the nav: a JSON number from 0 to 2^53-1 (a number in a string is not one).
fn nav_number(v: &Value) -> Option<Value> {
    let n = v.as_f64()?;
    (n.is_finite() && (0.0..=9_007_199_254_740_991.0).contains(&n)).then(|| v.clone())
}

/// `prev` or `next`: its season, episode and title only, or null when it is not an object.
fn nav_episode(v: &Value) -> Value {
    if !v.is_object() {
        return Value::Null;
    }
    let mut o = serde_json::Map::new();
    for k in ["season", "episode"] {
        if let Some(n) = nav_number(&v[k]) {
            o.insert(k.into(), n);
        }
    }
    if let Some(t) = nav_text(&v["title"]) {
        o.insert("title".into(), t);
    }
    Value::Object(o)
}

/// The page's nav as the TV gets it, by the rule shared with luchd, the Mac and the receiver (PROTOCOL.md 4b): only
/// show and title (text), season, episode and outro_at (numbers), by (a plain lowercase name of 40 at most), prev and
/// next; whatever else the page put there is dropped.
fn clean_nav(v: &Value) -> Value {
    let mut o = serde_json::Map::new();
    for k in ["show", "title"] {
        if let Some(t) = nav_text(&v[k]) {
            o.insert(k.into(), t);
        }
    }
    for k in ["season", "episode", "outro_at"] {
        if let Some(n) = nav_number(&v[k]) {
            o.insert(k.into(), n);
        }
    }
    if let Some(by) = v["by"].as_str().map(str::to_lowercase).filter(|b| {
        (1..=40).contains(&b.len())
            && b.bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"_.-".contains(&c))
    }) {
        o.insert("by".into(), json!(by));
    }
    for k in ["prev", "next"] {
        if let Some(e) = v.get(k) {
            o.insert(k.into(), nav_episode(e));
        }
    }
    Value::Object(o)
}

/// Which episode a nav says plays: a cast of the same one again (another quality) does not answer a media_go.
fn episode_of(nav: &Value) -> Value {
    json!([nav["season"], nav["episode"], nav["title"]])
}

/// What an `op:"nav"` asks (as luchctl's nav_request): the page's episodes for media_nav (an object, or null to take
/// them away), or, with `failed` of any kind, that it could not switch: its reason, or a plain one.
fn nav_request(req: &Value) -> Result<Result<Value, String>, String> {
    if let Some(why) = req.get("failed") {
        let why = why
            .as_str()
            .map(|s| one_line(s, FAILED_TEXT))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "the page could not switch the episode".into());
        return Ok(Err(why));
    }
    match req.get("nav") {
        Some(n) if n.is_object() => Ok(Ok(clean_nav(n))),
        Some(Value::Null) => Ok(Ok(Value::Null)),
        _ => Err("nav must be an object or null".into()),
    }
}

/// Where a TV's media_go asks to go: "next" or "prev", or what else it said (for the log; it is ignored).
fn go_to(v: &Value) -> Result<&'static str, String> {
    match v["to"].as_str() {
        Some("next") => Ok("next"),
        Some("prev") => Ok("prev"),
        _ => Err(one_line(&v["to"].to_string(), 40)),
    }
}

/// What the TV is told when a media_go of its was not answered (PROTOCOL.md 4b, Episodes).
fn nav_failed(detail: &str) -> Value {
    json!({"t": "error", "code": "nav_failed", "for": "media_go", "detail": detail})
}

/// How long a TV's media_go waits for the page to switch before the host answers nav_failed itself (as luchd's).
const NAV_WAIT: Duration = Duration::from_secs(30);
/// How long a cast on the connection open to a TV waits for its media_ready. The TV answers once its player's screen
/// is up, which a slow TV opening it first takes a while: as long as the page is given to switch an episode. The two
/// do not add up: a media_go's wait ends when the page's cast is sent, not when the TV is ready.
const READY_WAIT: Duration = NAV_WAIT;

/// Each media_go's number, and each cast's waiting on an open connection, so that a wait for one is not taken for
/// another's.
static GOES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct Session {
    wr: Stream,
    state: Value,
    /// Ended from here: the reader says nothing more.
    stopped: bool,
    /// What passes the links on (`via: sender`); it stops with the session.
    _relay: Option<crate::relay::Relay>,
    /// A link passed on, converted for the TV (PROTOCOL.md 4b): its server; it stops with the session.
    _conv: Option<crate::cast::LinkConv>,
    /// The TV's welcome: what a later cast's link is converted to.
    welcome: Value,
    /// This PC's address as the TV sees it: a later cast on this connection passes its links on from there.
    me: Option<std::net::Ipv4Addr>,
    /// The TV answered media_nav `unknown` (a receiver from before episodes): it gets no more of it.
    no_nav: bool,
    /// The number of the TV's media_go waiting for the page to switch the episode; 0 when none waits.
    going: u64,
    /// The nav the TV has now (its media's, or the last media_nav), and which episode played when it asked to go:
    /// a cast answers the media_go only when it is another one.
    nav: Value,
    going_from: Value,
    /// A cast on this open connection waits here for the TV's media_ready or error.
    /// Its number (GOES) tells whether the cast that timed out is still the one waiting.
    answer: Option<(u64, std::sync::mpsc::Sender<Value>)>,
}

/// What a cast waiting on an open connection hears when it was ended here (a stop, another cast in its place) rather
/// than by the connection: it fails, and is not cast again on a fresh connection.
const ENDED_HERE: &str = "ended_here";

impl Session {
    /// Ends the wait of a cast on this connection, if one waits: `why` is its failure.
    fn end_wait(&mut self, why: &str) {
        if let Some((_, a)) = self.answer.take() {
            let _ = a.send(json!({"t": ENDED_HERE, "detail": why}));
        }
    }
}

/// One browser's host: the TVs it found and the casts it started.
pub struct Host<W: Write + Send + 'static> {
    out: Arc<Mutex<W>>,
    me: (String, String),
    discover: Box<dyn Fn() -> Vec<Target> + Send + Sync>,
    /// How this PC fetches a link it passes on.
    fetch: Arc<dyn crate::relay::Fetch>,
    /// How the browser fetches one for it (`via: browser`).
    browser: crate::browser_way::BrowserWay,
    known: Mutex<HashMap<String, Target>>,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    /// The YouTube links whose TV waits for its person to open Luch (screen_not_shown): set to end that wait.
    apps: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    /// Who types the code of a TV not paired yet (Windows: a window); nobody by default, and such a TV is not cast to.
    pairing: Box<dyn Fn() -> Box<dyn PairUi + Send> + Send + Sync>,
    /// The TVs without Luch on the network (tvs/): Google Cast, AirPlay, DLNA; none by default.
    others: Arc<dyn Fn() -> Vec<crate::tvs::Device> + Send + Sync>,
    /// Each such row by its id, as last listed: the way its links take.
    known_others: Mutex<HashMap<String, crate::tvs::Device>>,
    /// What plays on them, made with the first cast to one.
    player: std::sync::OnceLock<Result<crate::tvs::media::Player, String>>,
    /// How long a TV's media_go waits for the page to switch before the host answers nav_failed itself.
    nav_wait: Duration,
    /// Where the TVs' pins and this PC's certificate are kept (pair::config_dir): a TV pinned there is paired.
    pair_dir: Option<std::path::PathBuf>,
}

impl<W: Write + Send + 'static> Host<W> {
    pub fn new(
        out: W,
        me: (String, String),
        discover: impl Fn() -> Vec<Target> + Send + Sync + 'static,
        fetch: Arc<dyn crate::relay::Fetch>,
    ) -> Self {
        let out = Arc::new(Mutex::new(out));
        Host {
            browser: crate::browser_way::BrowserWay::new(crate::browser_way::sayer(out.clone())),
            out,
            me,
            discover: Box::new(discover),
            fetch,
            known: Mutex::new(HashMap::new()),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            apps: Arc::new(Mutex::new(HashMap::new())),
            pairing: Box::new(|| Box::new(crate::control::Nobody)),
            others: Arc::new(Vec::new),
            known_others: Mutex::new(HashMap::new()),
            player: std::sync::OnceLock::new(),
            nav_wait: NAV_WAIT,
            pair_dir: crate::pair::config_dir().ok(),
        }
    }

    /// The pins and this PC's certificate are kept in `dir` (the tests' own; pair::config_dir by default).
    pub fn with_pair_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.pair_dir = Some(dir);
        self
    }

    /// Whether this PC is paired with the Luch TV `id` (its pin is kept).
    fn paired(&self, id: &str) -> bool {
        paired_in(self.pair_dir.as_deref(), id)
    }

    /// The TVs without Luch are found by `find` and listed after the Luch ones, each row by its best way for links
    /// (tvs::RANKING, as luchd lists them).
    pub fn with_others(
        mut self,
        find: impl Fn() -> Vec<crate::tvs::Device> + Send + Sync + 'static,
    ) -> Self {
        self.others = Arc::new(find);
        self
    }

    /// The rows of the TVs without Luch (those at a Luch receiver's address are that receiver's), each with the
    /// device its links go to.
    fn other_rows(&self, luch: &[std::net::IpAddr]) -> Vec<(String, crate::tvs::Device)> {
        let devices = (self.others)();
        let (_, rows) = crate::tvs::rows(luch, &devices);
        let mut out = Vec::new();
        for row in rows {
            let g = crate::tvs::Group {
                ways: row.iter().map(crate::tvs::Entry::from).collect(),
            };
            let Some(way) = crate::tvs::best_for(&g, "media") else {
                continue;
            };
            if let Some(d) = row.iter().find(|d| d.id == way.id) {
                out.push((row[0].id.clone(), d.clone()));
            }
        }
        let mut k = self.known_others.lock().unwrap();
        for (id, d) in &out {
            k.insert(id.clone(), d.clone());
        }
        out
    }

    fn player(&self) -> Result<&crate::tvs::media::Player, String> {
        self.player
            .get_or_init(|| {
                crate::tvs::media::Player::new().map(|p| {
                    let others = self.others.clone();
                    let p = p
                        .with_fetch(self.fetch.clone())
                        .with_cast_way(Arc::new(move |d| {
                            crate::tvs::media::cast_way_in(&others(), d)
                        }));
                    // AirPlay devices with the pairings kept where their screen was shown.
                    match crate::pair::config_dir() {
                        Ok(dir) => p.with_airplay(dir, self.me.0.clone(), self.me.1.clone()),
                        Err(_) => p,
                    }
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The player, when something plays on row `id` for us.
    /// Asks, in the background, the TVs of `luch` and every TV without Luch known here that may be asked now
    /// (`Board::claim`: not one this host casts to, not a Luch older than 0.5, not twice in 5 s); their levels follow
    /// as events.
    fn ask_after(&self, luch: Vec<Target>) {
        let board = crate::levels::board();
        let luch: Vec<Target> = luch
            .into_iter()
            .filter(|t| {
                let busy = self.sessions.lock().unwrap().contains_key(&t.id)
                    || crate::levels::connected((*t.to.ip()).into());
                board.claim(&crate::levels::key(&t.to), t.tls_port > 0, busy)
            })
            .collect();
        let others: Vec<(String, crate::tvs::Device)> = self
            .known_others
            .lock()
            .unwrap()
            .iter()
            .map(|(k, d)| (k.clone(), d.clone()))
            .collect::<Vec<_>>()
            .into_iter()
            .filter(|(id, _)| board.claim(id, true, self.playing_other(id).is_some()))
            .collect();
        if luch.is_empty() && others.is_empty() {
            return;
        }
        let (out, me) = (self.out.clone(), self.me.clone());
        let pairs = self.pair_dir.clone();
        std::thread::spawn(move || ask_levels(out, me, pairs, luch, others));
    }

    fn playing_other(&self, id: &str) -> Option<&crate::tvs::media::Player> {
        self.player
            .get()
            .and_then(|p| p.as_ref().ok())
            .filter(|p| p.state(id).is_some())
    }

    /// A link on a TV without Luch: through its own way, fetched by it, by this PC or by the browser as asked.
    fn cast_other(
        &self,
        id: &str,
        d: crate::tvs::Device,
        msg: Value,
        fetch: Option<Arc<dyn crate::relay::Fetch>>,
    ) -> Result<Value, String> {
        let (out, receiver) = (self.out.clone(), id.to_string());
        let tell = Arc::new(move |v: Value| {
            let mut state = v;
            if let Some(o) = state.as_object_mut() {
                o.remove("t");
            }
            let _ = Self::say(
                &out,
                &json!({"event": "state", "receiver": receiver, "state": state}),
            );
        });
        let what = crate::tvs::media::What::Link { msg, fetch };
        self.player()?
            .start(id, &d, what, None, tell)
            .map(|k| json!(k))
            .map_err(|e| format!("{}: {e}", d.name))
    }

    /// A TV not paired yet is paired with the code typed through what `ui` makes, once per cast.
    pub fn with_pairing(
        mut self,
        ui: impl Fn() -> Box<dyn PairUi + Send> + Send + Sync + 'static,
    ) -> Self {
        self.pairing = Box::new(ui);
        self
    }

    fn say(out: &Mutex<W>, v: &Value) -> io::Result<()> {
        write_frame(&mut *out.lock().unwrap(), v)
    }

    fn find(&self) -> Vec<Target> {
        let list = (self.discover)();
        let mut k = self.known.lock().unwrap();
        for t in &list {
            k.insert(t.id.clone(), t.clone());
        }
        list
    }

    fn target(&self, req: &Value) -> Result<Target, String> {
        let id = req["receiver"].as_str().ok_or("no receiver")?;
        if let Some(t) = self.known.lock().unwrap().get(id) {
            return Ok(t.clone());
        }
        self.find()
            .into_iter()
            .find(|t| t.id == id)
            .ok_or_else(|| format!("no TV {id} on this network now"))
    }

    fn session_writer(&self, req: &Value) -> Result<Stream, String> {
        let id = req["receiver"].as_str().ok_or("no receiver")?;
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|s| s.wr.clone())
            .ok_or_else(|| "nothing is cast to that TV from this browser".into())
    }

    /// One request; the answer's `ok` value or the reason it failed.
    pub fn handle(&self, req: &Value) -> Result<Value, String> {
        match req["op"].as_str().unwrap_or("") {
            "version" => Ok(json!(env!("CARGO_PKG_VERSION"))),
            "receivers" => {
                let list = self.find();
                let me = self.me.clone();
                // Whether each plays media and what, from a probe's welcome (nothing shows on the TV), all at once.
                let rows: Vec<Value> = std::thread::scope(|s| {
                    let handles: Vec<_> = list
                        .iter()
                        .map(|t| {
                            let me = &me;
                            s.spawn(move || {
                                Channel::probe(t.to, None, &me.0, &me.1, None)
                                    .map(|(_, w)| w)
                                    .unwrap_or(Value::Null)
                            })
                        })
                        .collect();
                    let luch: Vec<std::net::IpAddr> =
                        list.iter().map(|t| (*t.to.ip()).into()).collect();
                    // The TVs without Luch, found while the probes run; their levels as known now (asked after the
                    // answer, below).
                    let others = s.spawn(move || self.other_rows(&luch));
                    let mut rows: Vec<Value> = list
                        .iter()
                        .zip(handles)
                        .map(|(t, h)| {
                            let w = h.join().unwrap_or(Value::Null);
                            let media = w["modes"]
                                .as_array()
                                .map(|m| json!(m.iter().any(|x| x == "media")))
                                .unwrap_or(Value::Null);
                            json!({"id": t.id, "name": t.name, "model": w["model"].as_str().unwrap_or(""),
                                "connected": self.sessions.lock().unwrap().contains_key(&t.id),
                                "mirroring": false, "media": media, "kind": "luch",
                                "media_types": w["media_types"].clone(),
                                "levels": luch_levels(t, &w, &self.me.0, self.paired(&t.id))})
                        })
                        .collect();
                    for (id, d) in others.join().unwrap_or_default() {
                        rows.push(json!({"id": id, "name": d.name, "model": d.model,
                            "connected": self.playing_other(&id).is_some(), "mirroring": false,
                            "media": true, "kind": d.kind.as_str(), "media_types": Value::Null,
                            "levels": levels_json(&id, &self.me.0, false)}));
                    }
                    rows
                });
                // The list never waits for the volumes of the TVs without Luch: they follow as events.
                self.ask_after(Vec::new());
                Ok(Value::Array(rows))
            }
            // The levels next to each TV listed before (PROTOCOL.md 4e): what is known now at once, then every TV
            // asked again without a search, each change for 2.5 s an {"event":"levels"} (the popup fills them in).
            "levels" => {
                let luch: Vec<Target> = self.known.lock().unwrap().values().cloned().collect();
                let others: Vec<String> =
                    self.known_others.lock().unwrap().keys().cloned().collect();
                let now: Vec<Value> = luch
                    .iter()
                    .map(|t| {
                        let key = crate::levels::key(&t.to);
                        json!({"id": t.id, "levels": levels_json(&key, &self.me.0, self.paired(&t.id))})
                    })
                    .chain(
                        others
                            .iter()
                            .map(|id| json!({"id": id, "levels": levels_json(id, &self.me.0, false)})),
                    )
                    .collect();
                self.ask_after(luch);
                Ok(Value::Array(now))
            }
            "cast" => {
                let url = req["items"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .find(|s| is_url(s))
                    .ok_or("nothing to cast")?
                    .to_string();
                let msg = media_message(&url, &req["options"])?;
                let fetch: Option<Arc<dyn crate::relay::Fetch>> =
                    match req["options"]["via"].as_str() {
                        Some("sender") => Some(self.fetch.clone()),
                        Some("browser") => Some(Arc::new(self.browser.clone())),
                        _ => None,
                    };
                let id = req["receiver"].as_str().ok_or("no receiver")?;
                let mut other = self.known_others.lock().unwrap().get(id).cloned();
                // A row of a TV without Luch not listed by this host yet (the browser kept it from before).
                if other.is_none()
                    && ["dlna:", "cast:", "airplay:"]
                        .iter()
                        .any(|p| id.starts_with(p))
                {
                    other = self
                        .other_rows(&[])
                        .into_iter()
                        .find(|(r, _)| r == id)
                        .map(|(_, d)| d);
                }
                if let Some(d) = other {
                    // Episodes are Luch's alone: Cast, DLNA and AirPlay have no place for them.
                    let mut msg = msg;
                    if let Some(o) = msg.as_object_mut() {
                        o.remove("nav");
                    }
                    return self.cast_other(id, d, msg, fetch);
                }
                let target = self.target(req)?;
                self.cast(target, msg, fetch)
            }
            "cmd" => {
                if !req["cmd"].is_object() {
                    return Err("no cmd".into());
                }
                let id = req["receiver"].as_str().unwrap_or("");
                if let Some(p) = self.playing_other(id) {
                    p.cmd(id, req["cmd"].clone())
                        .unwrap_or_else(|| Err("nothing is cast to that TV".into()))?;
                    return Ok(json!(true));
                }
                let mut m = req["cmd"].clone();
                m["t"] = json!("media_cmd");
                if let Ok(wr) = self.session_writer(req) {
                    wr.write_line(&m).map_err(|e| e.to_string())?;
                    return Ok(json!(true));
                }
                // Nothing of this browser's on that TV: another device's show (PROTOCOL.md 4o), pressed as the tray
                // does, over TLS with the TV's pin (or on this PC's own session when the show is its own).
                let t = self
                    .known
                    .lock()
                    .unwrap()
                    .get(id)
                    .cloned()
                    .ok_or("nothing is cast to that TV from this browser")?;
                let cmd = show_cmd(&req["cmd"]).ok_or("not a command for what the TV shows")?;
                let dir = self
                    .pair_dir
                    .as_deref()
                    .ok_or("this PC is not paired with the TV")?;
                crate::show::press_cmd(
                    dir,
                    t.to,
                    t.tls_port,
                    &t.id,
                    (&self.me.0, &self.me.1),
                    &cmd,
                )?;
                Ok(json!(true))
            }
            "state" => {
                let id = req["receiver"].as_str().unwrap_or("");
                if let Some(mut v) = self.playing_other(id).and_then(|p| p.state(id)) {
                    if let Some(o) = v.as_object_mut() {
                        o.remove("t");
                    }
                    return Ok(v);
                }
                let wr = self.session_writer(req)?;
                let _ = wr.write_line(&json!({"t": "media_cmd", "do": "state"}));
                let id = req["receiver"].as_str().unwrap_or("");
                Ok(self
                    .sessions
                    .lock()
                    .unwrap()
                    .get(id)
                    .map(|s| s.state.clone())
                    .map(|mut v| {
                        if let Some(o) = v.as_object_mut() {
                            o.remove("t");
                        }
                        v
                    })
                    .unwrap_or(json!({})))
            }
            "nav" => {
                // The page's episodes (PROTOCOL.md 4b): told to a Luch receiver playing our cast, or the page could
                // not switch the episode the TV asked for. Elsewhere (a TV without Luch, nothing cast) nothing to say.
                let id = req["receiver"].as_str().ok_or("no receiver")?;
                let asked = nav_request(req)?;
                let mut s = self.sessions.lock().unwrap();
                let Some(x) = s.get_mut(id) else {
                    return Ok(json!(true));
                };
                let m = match asked {
                    Err(why) => {
                        x.going = 0;
                        nav_failed(&why)
                    }
                    Ok(_) if x.no_nav => return Ok(json!(true)),
                    Ok(nav) => {
                        x.nav = nav.clone();
                        json!({"t": "media_nav", "nav": nav})
                    }
                };
                let wr = x.wr.clone();
                drop(s);
                wr.write_line(&m).map_err(|e| e.to_string())?;
                Ok(json!(true))
            }
            "stop" => {
                let id = req["receiver"].as_str().ok_or("no receiver")?;
                if let Some(app) = self.apps.lock().unwrap().remove(id) {
                    app.store(true, Ordering::Relaxed);
                }
                if let Some(p) = self.playing_other(id) {
                    p.stop(id);
                    return Ok(json!(true));
                }
                if let Some(mut s) = self.sessions.lock().unwrap().remove(id) {
                    s.stopped = true;
                    s.end_wait("stopped");
                    let _ = s.wr.write_line(&json!({"t": "stop"}));
                    let _ = s.wr.write_line(&json!({"t": "bye"}));
                }
                Ok(json!(true))
            }
            op => Err(format!("unknown op {op}")),
        }
    }

    /// Plays `msg` on `target`: a connection of its own (TLS, paired first if need be; plain only to an older TV), the
    /// message until the TV takes it, then a thread passing its media_state on to the browser. `relay`: its links are
    /// fetched that way (this PC's or the browser's) and passed on from the address the TV sees this PC at.
    fn cast(
        &self,
        target: Target,
        msg: Value,
        relay: Option<Arc<dyn crate::relay::Fetch>>,
    ) -> Result<Value, String> {
        let id = target.id.clone();
        // A new cast to a TV playing ours goes on the connection open to it, as luchd's does: the TV takes it in place
        // of what plays, and a media_go it asked there is answered there (PROTOCOL.md 4b, Episodes).
        if msg["t"] == "media" {
            if let Some(r) = self.cast_again(&target, &msg, relay.clone()) {
                return r;
            }
        }
        // Otherwise a new cast to the same TV replaces the one playing: the old connection goes.
        if let Some(mut old) = self.sessions.lock().unwrap().remove(&id) {
            old.end_wait("another cast took its place");
            let _ = old.wr.write_line(&json!({"t": "bye"}));
        }
        if let Some(app) = self.apps.lock().unwrap().remove(&id) {
            app.store(true, Ordering::Relaxed);
        }
        let mut ch = Channel::connect(
            &target,
            None,
            &self.me.0,
            &self.me.1,
            &["media"],
            crate::control::Unpaired::Pair,
            &mut *(self.pairing)(),
        )
        .map_err(|e| format!("{}: {e}", target.name))?;
        if msg["t"] == "open_app" {
            // The TV's own app plays it, outside Luch: no state to follow.
            let r = crate::cast::taken(&mut ch, &msg, "app_opened", &mut |_| {});
            if r == Ok(crate::cast::Taken::NotShown) {
                // The TV waits a minute for its person to open Luch, then opens the app late: kept until then, the
                // person here told (this host has no tray: the window `pairing` makes), a stop here ends the wait.
                let stop = Arc::new(AtomicBool::new(false));
                if let Some(old) = self.apps.lock().unwrap().insert(id.clone(), stop.clone()) {
                    old.store(true, Ordering::Relaxed);
                }
                let mut ui = (self.pairing)();
                let (apps, tv) = (self.apps.clone(), target.name.clone());
                ui.not_shown(&tv);
                std::thread::spawn(move || {
                    match crate::cast::late(&mut ch, &msg, "app_opened", &mut |_| {}, &stop) {
                        Ok(()) => ui.shown_late(&tv),
                        Err(e) if e == crate::cast::NOBODY_OPENED => ui.nobody_opened(&tv),
                        // Stopped here, or the TV's own refusal: nothing more to say here; the note goes with `ui`.
                        Err(_) => {}
                    }
                    let _ = ch.send(&json!({"t": "bye"}));
                    let mut a = apps.lock().unwrap();
                    if a.get(&id).is_some_and(|s| Arc::ptr_eq(s, &stop)) {
                        a.remove(&id);
                    }
                });
                return Ok(json!("app"));
            }
            let _ = ch.send(&json!({"t": "bye"}));
            return r.map(|_| json!("app"));
        }
        let (msg, relay, conv) = if let Some(fetch) = relay {
            let me = ch.local_ip().map_err(|e| e.to_string())?;
            let r = crate::relay::Relay::start(me, *target.to.ip(), fetch.clone())
                .map_err(|e| format!("passing the link on: {e}"))?;
            let relayed = crate::relay::relayed(&msg, &r);
            // A link the TV cannot play as it is goes converted (PROTOCOL.md 4b), read as the relay fetches it.
            match crate::cast::link_converted(
                &msg,
                &relayed,
                &fetch,
                me,
                *target.to.ip(),
                &ch.welcome,
            ) {
                Some((m, c)) => (m, Some(r), Some(c)),
                None => (relayed, Some(r), None),
            }
        } else {
            (msg, None, None)
        };
        // A TV that could not bring its screen up holds the show for a minute: the cast stands (its links passed on,
        // its commands taken), the browser hears that it waits, and the late media_ready brings its media_state.
        let waits = crate::cast::taken(&mut ch, &msg, "media_ready", &mut |_| {})?
            == crate::cast::Taken::NotShown;
        let wr = ch.writer();
        let state = if waits {
            json!({"state": "waiting", "reason": "screen_not_shown"})
        } else {
            json!({})
        };
        self.sessions.lock().unwrap().insert(
            id.clone(),
            Session {
                wr: wr.clone(),
                state: state.clone(),
                stopped: false,
                _relay: relay,
                _conv: conv,
                welcome: ch.welcome.clone(),
                me: ch.local_ip().ok(),
                no_nav: false,
                going: 0,
                nav: msg["nav"].clone(),
                going_from: Value::Null,
                answer: None,
            },
        );
        if waits {
            let _ = Self::say(
                &self.out,
                &json!({"event": "state", "receiver": id, "state": state}),
            );
        }
        let (out, sessions, nav_wait) = (self.out.clone(), self.sessions.clone(), self.nav_wait);
        std::thread::spawn(move || {
            loop {
                let line = ch.recv(Duration::from_secs(40));
                let mine =
                    |s: &HashMap<String, Session>| s.get(&id).is_some_and(|x| x.wr.same(&wr));
                match line {
                    Ok(Some(v))
                        if v["t"] == "media_ready"
                            || (v["t"] == "error"
                                && (v["for"] == "media" || v["for"].is_null())) =>
                    {
                        let mut s = sessions.lock().unwrap();
                        if !mine(&s) {
                            return;
                        }
                        let Some(x) = s.get_mut(&id) else { continue };
                        let not_shown = v["code"] == "screen_not_shown";
                        let ready = v["t"] == "media_ready";
                        let answered = x.answer.take();
                        // What the browser hears now, if anything. The state is set here, in the order the TV said
                        // things, so that an answer after this one (below) is not undone by the cast it answers.
                        let state = if not_shown {
                            // Its screen did not come up: the show waits for its person (see cast).
                            Some(json!({"state": "waiting", "reason": "screen_not_shown"}))
                        } else if answered.is_some() {
                            // The answer to a cast on this connection (cast_again): played, its states start afresh;
                            // refused, what played goes on.
                            if ready {
                                x.state = json!({});
                            }
                            None
                        } else if ready {
                            // The late start of a show the TV held: loading, as a start that just came, until the
                            // TV's own media_state. Otherwise the answer to a cast that crossed a held show's late
                            // ready (which that cast took for its own): it plays already.
                            (x.state["reason"] == "screen_not_shown")
                                .then(|| json!({"state": "loading"}))
                        } else if v["for"] == "media" {
                            // A late failure: of a held show, or of a cast that stopped waiting for its answer.
                            let why = v["detail"]
                                .as_str()
                                .or(v["code"].as_str())
                                .unwrap_or("refused");
                            Some(json!({"state": "error", "detail": why}))
                        } else {
                            None
                        };
                        if let Some(st) = &state {
                            x.state = st.clone();
                        }
                        drop(s);
                        if let Some((_, a)) = answered {
                            let _ = a.send(v);
                        }
                        if let Some(st) = state {
                            let _ = Self::say(
                                &out,
                                &json!({"event": "state", "receiver": id, "state": st}),
                            );
                        }
                    }
                    Ok(Some(v)) if v["t"] == "media_state" => {
                        let mut s = sessions.lock().unwrap();
                        if !mine(&s) {
                            return;
                        }
                        if let Some(x) = s.get_mut(&id) {
                            x.state = v.clone();
                        }
                        drop(s);
                        let mut state = v.clone();
                        if let Some(o) = state.as_object_mut() {
                            o.remove("t");
                        }
                        let _ = Self::say(
                            &out,
                            &json!({"event": "state", "receiver": id, "state": state}),
                        );
                    }
                    Ok(Some(v)) if v["t"] == "media_go" => {
                        // The TV asks for the other episode: the page switches it (a new cast) or says it failed;
                        // when neither came within nav_wait, the TV hears so from here.
                        let to = match go_to(&v) {
                            Ok(to) => to,
                            Err(to) => {
                                eprintln!("[luch-win] {id} asks for episode {to}: not next or prev, ignored");
                                continue;
                            }
                        };
                        let n = GOES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let mut s = sessions.lock().unwrap();
                        let Some(x) = s.get_mut(&id).filter(|x| x.wr.same(&wr)) else {
                            return;
                        };
                        x.going = n;
                        x.going_from = episode_of(&x.nav);
                        drop(s);
                        let _ = Self::say(&out, &json!({"event": "go", "receiver": id, "to": to}));
                        let (sessions, id, wr) = (sessions.clone(), id.clone(), wr.clone());
                        std::thread::spawn(move || {
                            std::thread::sleep(nav_wait);
                            let mut s = sessions.lock().unwrap();
                            if let Some(x) =
                                s.get_mut(&id).filter(|x| x.wr.same(&wr) && x.going == n)
                            {
                                x.going = 0;
                                drop(s);
                                let _ = wr.write_line(&nav_failed(
                                    "the browser did not switch the episode",
                                ));
                            }
                        });
                    }
                    Ok(Some(v)) if v["t"] == "error" && v["for"] == "media_nav" => {
                        if v["code"] == "unknown" {
                            if let Some(x) = sessions.lock().unwrap().get_mut(&id) {
                                if x.wr.same(&wr) {
                                    x.no_nav = true;
                                }
                            }
                        }
                    }
                    Ok(Some(v)) if v["t"] != "stop" && v["t"] != "bye" => {}
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                        if !mine(&sessions.lock().unwrap()) {
                            return;
                        }
                    }
                    _ => {
                        // Stopped on the TV (Back, the end, another show, nobody opened it: its reason goes on)
                        // or the TV gone.
                        let mut s = sessions.lock().unwrap();
                        if mine(&s) {
                            let mut x = s.remove(&id);
                            // A cast waiting on this connection fails when its person stopped the show on the TV
                            // (Back, its screen closed). The old show's own end (ended, its error) crossing that cast,
                            // or the TV gone: it is cast again on a new connection.
                            // Another paired device stopping it (PROTOCOL.md 4o) is a person's stop too.
                            if matches!(&line, Ok(Some(v)) if v["t"] == "stop"
                                && (v["reason"] == "back" || v["reason"] == "screen_closed"
                                    || v["reason"] == "stopped_elsewhere"))
                            {
                                if let Some(x) = x.as_mut() {
                                    x.end_wait("stopped on the TV");
                                }
                            }
                            drop(x);
                            drop(s);
                            let mut end = json!({"state": "stopped"});
                            if let Ok(Some(v)) = &line {
                                if v["reason"].is_string() {
                                    end["reason"] = v["reason"].clone();
                                }
                                // Who stopped it from another device, one short plain line.
                                if v["reason"] == "stopped_elsewhere" {
                                    end["who"] = json!(crate::show::who_stopped(v));
                                }
                            }
                            let _ = Self::say(
                                &out,
                                &json!({"event": "state", "receiver": id, "state": end}),
                            );
                        }
                        return;
                    }
                }
            }
        });
        Ok(json!("media"))
    }

    /// `msg` on the connection open to `target` for a cast of ours, if there is one: its answer, or None when there
    /// is no such connection or it has gone (a new one is then made). The links are passed on from the same address.
    fn cast_again(
        &self,
        target: &Target,
        msg: &Value,
        relay: Option<Arc<dyn crate::relay::Fetch>>,
    ) -> Option<Result<Value, String>> {
        let (tx, rx) = std::sync::mpsc::channel();
        let mine = GOES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nav = msg["nav"].clone();
        let (me, welcome) = {
            let s = self.sessions.lock().unwrap();
            let x = s.get(&target.id)?;
            (x.me, x.welcome.clone())
        };
        // The links passed on first: a cast that fails here awaits no answer.
        let (msg, relay, conv) = match relay {
            Some(fetch) => match crate::relay::Relay::start(me?, *target.to.ip(), fetch.clone()) {
                Ok(r) => {
                    let relayed = crate::relay::relayed(msg, &r);
                    match crate::cast::link_converted(
                        msg,
                        &relayed,
                        &fetch,
                        me?,
                        *target.to.ip(),
                        &welcome,
                    ) {
                        Some((m, c)) => (m, Some(r), Some(c)),
                        None => (relayed, Some(r), None),
                    }
                }
                Err(e) => return Some(Err(format!("passing the link on: {e}"))),
            },
            None => (msg.clone(), None, None),
        };
        let wr = {
            let mut s = self.sessions.lock().unwrap();
            let x = s.get_mut(&target.id)?;
            // A cast still waiting here is replaced by this one: it fails, it is not cast afresh.
            x.end_wait("another cast took its place");
            x.answer = Some((mine, tx));
            x.wr.clone()
        };
        if wr.write_line(&msg).is_err() {
            // Ended here meanwhile (a stop, another cast): that is its failure. Otherwise the connection is gone: a
            // new one, its wait no longer awaited here.
            if let Ok(v) = rx.try_recv() {
                if v["t"] == ENDED_HERE {
                    return Some(Err(v["detail"].as_str().unwrap_or("").into()));
                }
            }
            if let Some(x) = self.sessions.lock().unwrap().get_mut(&target.id) {
                if x.answer.as_ref().is_some_and(|(n, _)| *n == mine) {
                    x.answer = None;
                }
            }
            return None;
        }
        // The page switched the episode: a media_go waiting on it is answered now, however long the TV takes to be
        // ready. The same episode again (another quality) is no answer to it.
        if let Some(x) = self
            .sessions
            .lock()
            .unwrap()
            .get_mut(&target.id)
            .filter(|x| x.wr.same(&wr) && episode_of(&nav) != x.going_from)
        {
            x.going = 0;
        }
        let answer = rx.recv_timeout(READY_WAIT);
        let mut s = self.sessions.lock().unwrap();
        let x = s.get_mut(&target.id).filter(|x| x.wr.same(&wr));
        let answer = match answer {
            // The connection ended meanwhile (its session went): a new one.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(_) => Err("the receiver did not answer".to_string()),
            Ok(v) if v["t"] == ENDED_HERE => {
                return Some(Err(v["detail"].as_str().unwrap_or("").into()))
            }
            Ok(v) if v["t"] == "media_ready" => Ok(v),
            // The TV could not bring its screen up: it holds the show for a minute, as for a first cast (see cast).
            Ok(v) if v["code"] == "screen_not_shown" => Ok(v),
            Ok(v) => Err(v["detail"]
                .as_str()
                .or(v["code"].as_str())
                .unwrap_or("refused")
                .to_string()),
        };
        let Some(x) = x else {
            return Some(Err("the receiver went away".into()));
        };
        // Timed out: no answer is awaited any more (a late one is said as the show's state), unless another cast
        // waits by now.
        if x.answer.as_ref().is_some_and(|(n, _)| *n == mine) {
            x.answer = None;
        }
        // The new one plays (or waits for the TV's screen): the old one's links go. Its state was set by the reader as
        // the answer came (and the browser told if it waits).
        Some(answer.map(|_| {
            x.nav = nav;
            x._relay = relay;
            x._conv = conv;
            // A new cast asks the TV about episodes again: it may have been updated since it answered unknown.
            x.no_nav = false;
            json!("media")
        }))
    }

    /// Until the browser closes stdin: each request on a thread of its own (a cast waits for Allow on the TV).
    pub fn run(self: Arc<Self>, input: &mut impl Read) {
        while let Ok(Some(req)) = read_frame(input) {
            if req["t"].is_string() {
                // The extension's answer to one of the browser's fetches: in order, right here.
                self.browser.take(&req);
                continue;
            }
            let host = self.clone();
            std::thread::spawn(move || {
                let id = req["id"].clone();
                let msg = match host.handle(&req) {
                    Ok(v) => json!({"id": id, "ok": v}),
                    Err(e) => json!({"id": id, "error": e}),
                };
                let _ = Self::say(&host.out, &msg);
            });
        }
        // The extension let go: the casts stay on the TVs, their connections go, and what the browser passed on fails.
        self.browser.close();
        for (_, s) in self.sessions.lock().unwrap().drain() {
            let _ = s.wr.write_line(&json!({"t": "bye"}));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_end() {
        let mut buf = Vec::new();
        write_frame(&mut buf, &json!({"id": 1, "op": "receivers"})).unwrap();
        write_frame(&mut buf, &json!({"id": 2, "op": "état"})).unwrap();
        let mut r = io::Cursor::new(buf);
        assert_eq!(read_frame(&mut r).unwrap().unwrap()["op"], "receivers");
        assert_eq!(read_frame(&mut r).unwrap().unwrap()["op"], "état");
        assert!(read_frame(&mut r).unwrap().is_none());
        let mut big = io::Cursor::new((MAX_IN + 1).to_ne_bytes().to_vec());
        assert!(read_frame(&mut big).is_err());
    }

    #[test]
    fn who_starts_the_host() {
        let a = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(started_by_browser(&a(&[
            &format!("chrome-extension://{}/", CHROME_IDS[0]),
            "--parent-window=0"
        ])));
        assert!(started_by_browser(&a(&[r"C:\x\firefox.json", FIREFOX_ID])));
        assert!(!started_by_browser(&a(&["list"])));
        let m = manifest(r"C:\Luch\luch-win.exe", false);
        assert_eq!(m["name"], HOST);
        for (i, id) in CHROME_IDS.iter().enumerate() {
            assert_eq!(m["allowed_origins"][i], format!("chrome-extension://{id}/"));
        }
        assert_eq!(manifest("x", true)["allowed_extensions"][0], FIREFOX_ID);
        assert_eq!(vendor_key(REGISTRY[0].0), r"Software\Google\Chrome");
        assert_eq!(vendor_key(REGISTRY[5].0), r"Software\Mozilla");
    }

    #[test]
    fn a_link_to_play() {
        let o = json!({"title": "Clip", "start": 12.5, "via": "direct", "mime": "video/mp4", "rate": 1.5,
            "paused": true, "poster": "https://cdn.example/p.jpg",
            "headers": {"referer": "https://site.example/", "Host": "evil", "Cookie": "a=1\r\nX: y"},
            "subs": ["https://cdn.example/a.en.vtt", "file:///etc/passwd"]});
        let m = media_message("https://cdn.example/v.mp4", &o).unwrap();
        assert_eq!(m["t"], "media");
        assert_eq!(
            m["src"],
            json!([{"url": "https://cdn.example/v.mp4", "mime": "video/mp4"}])
        );
        assert_eq!(
            (m["start"].as_f64(), m["rate"].as_f64()),
            (Some(12.5), Some(1.5))
        );
        assert_eq!(m["paused"], true);
        assert_eq!(
            m["headers"],
            json!({"Referer": "https://site.example/"}),
            "only the passed, clean ones"
        );
        assert_eq!(m["subs"].as_array().unwrap().len(), 1);
        let plain = media_message("https://cdn.example/path/movie.mkv?x=1", &json!({})).unwrap();
        assert_eq!(plain["title"], "movie");
        assert!(plain.get("headers").is_none());
        let several = media_message(
            "https://cdn.example/360.mp4",
            &json!({"sources": [{"url": "https://cdn.example/1080.mp4", "h": 1080}, {"url": "file:///x"}]}),
        )
        .unwrap();
        assert_eq!(
            several["src"],
            json!([{"url": "https://cdn.example/1080.mp4", "h": 1080}])
        );
        assert!(media_message("file:///C:/a.mp4", &json!({})).is_err());
    }

    #[test]
    fn youtube_plays_in_its_app() {
        assert_eq!(
            youtube("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s"),
            Some(("dQw4w9WgXcQ".into(), 42.0))
        );
        assert_eq!(
            youtube("https://youtu.be/dQw4w9WgXcQ"),
            Some(("dQw4w9WgXcQ".into(), 0.0))
        );
        assert_eq!(
            youtube("https://youtube.com/shorts/dQw4w9WgXcQ"),
            Some(("dQw4w9WgXcQ".into(), 0.0))
        );
        assert_eq!(youtube("https://example.com/watch?v=dQw4w9WgXcQ"), None);
        assert_eq!(youtube("https://www.youtube.com/watch?v=short"), None);
        let m = media_message("https://youtu.be/dQw4w9WgXcQ", &json!({"start": 7.0})).unwrap();
        assert_eq!(
            m,
            json!({"t": "open_app", "app": "youtube", "id": "dQw4w9WgXcQ", "start": 7.0})
        );
    }

    /// A TV that plays what it is given: media_ready, one media_state, then stops when told.
    fn tv() -> (Target, std::thread::JoinHandle<Vec<Value>>) {
        tv_telling(None)
    }

    /// The same, telling `media` messages as they come (to fetch what they name while the cast goes on).
    fn tv_telling(
        tell: Option<std::sync::mpsc::Sender<Value>>,
    ) -> (Target, std::thread::JoinHandle<Vec<Value>>) {
        use std::io::{BufRead, BufReader};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = match l.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let h = std::thread::spawn(move || {
            let mut got = Vec::new();
            let mut state = "playing";
            // the probe of "receivers", then the cast's own connection
            for _ in 0..2 {
                let (s, _) = l.accept().unwrap();
                let mut rd = BufReader::new(s.try_clone().unwrap());
                let mut wr = s;
                let mut say = |v: Value| {
                    wr.write_all(luch_proto::control::line(&v).as_bytes())
                        .unwrap()
                };
                let mut line = String::new();
                while rd.read_line(&mut line).unwrap_or(0) > 0 {
                    let v: Value = serde_json::from_str(&line).unwrap();
                    line.clear();
                    match v["t"].as_str().unwrap_or("") {
                        "hello" => say(json!({"t": "welcome", "v": 0, "id": "tv", "name": "Den",
                            "model": "Pixel", "modes": ["media"], "media_types": ["video/mp4"]})),
                        "media" => {
                            if let Some(t) = &tell {
                                let _ = t.send(v.clone());
                            }
                            say(json!({"t": "media_ready"}));
                            say(json!({"t": "media_state", "state": "playing", "pos": 1.0}));
                        }
                        // "state" (the host asks while answering the extension's "state") tells what is
                        // playing; anything else pauses. Answering "paused" to both made the test a race on a
                        // slow runner: that answer could land before the host read its own copy.
                        "media_cmd" => {
                            if v["do"] != "state" {
                                state = "paused";
                            }
                            say(json!({"t": "media_state", "state": state, "pos": 2.0}))
                        }
                        "stop" => {
                            got.push(v);
                            break;
                        }
                        "bye" if got.is_empty() => break,
                        _ => {}
                    }
                    got.push(v);
                }
            }
            got
        });
        let t = Target {
            to,
            tls_port: 0,
            id: "tv".into(),
            name: "Den".into(),
        };
        (t, h)
    }

    #[derive(Clone, Default)]
    struct Out(Arc<Mutex<Vec<u8>>>);
    impl Write for Out {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(b)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// The levels next to each TV (PROTOCOL.md 4e): in the list from the probe's welcome, and asked again with
    /// "levels" without a search.
    #[test]
    fn each_row_carries_the_tvs_levels() {
        use std::io::{BufRead, BufReader};
        // An address of its own where there is one (Linux, Windows): a TV this program is connected to is not asked
        // (levels::connected, by address), and other tests hold connections to 127.0.0.1 while this one runs.
        let l = std::net::TcpListener::bind("127.0.0.2:0")
            .or_else(|_| std::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let to = match l.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let tv = std::thread::spawn(move || {
            for level in [35, 40] {
                let (s, _) = l.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&s).read_line(&mut line).unwrap();
                let hello: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(hello["probe"], true);
                let w = json!({"t": "welcome", "v": 0, "id": "tv-l", "name": "Den", "modes": ["media"],
                    "volume": {"level": level, "muted": false},
                    "hw": {"device": {"battery": 80, "charging": false}}});
                (&s).write_all(luch_proto::control::line(&w).as_bytes())
                    .unwrap();
            }
        });
        // tls_port: it speaks the probe (0.5 and later), so "levels" may ask it again.
        let t = Target {
            to,
            tls_port: 47802,
            id: "tv-l".into(),
            name: "Den".into(),
        };
        let out = Out::default();
        let host = Host::new(
            out.clone(),
            ("pc".into(), "PC".into()),
            move || vec![t.clone()],
            Arc::new(crate::relay::PlainHttp),
        );
        let list = host.handle(&json!({"op": "receivers"})).unwrap();
        assert_eq!(
            list[0]["levels"],
            json!({"text": "🔊 35% · 🔋 80%", "volume": 35, "muted": false, "battery": 80, "charging": false})
        );
        // "levels": what is known at once, then the TV asked again and its change told as an event.
        let again = host.handle(&json!({"op": "levels"})).unwrap();
        assert_eq!(
            again,
            json!([{"id": "tv-l", "levels": {"text": "🔊 35% · 🔋 80%", "volume": 35,
            "muted": false, "battery": 80, "charging": false}}])
        );
        // Without an address of its own (macOS has only 127.0.0.1), whether the TV is asked again depends on the other
        // tests' connections to that address at this moment (levels::connected): the rest is for Linux and Windows.
        if to.ip().octets() == [127, 0, 0, 1] {
            eprintln!("each_row_carries_the_tvs_levels: no 127.0.0.2 here, the second asking is not checked");
            return;
        }
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let event = loop {
            let mut r = io::Cursor::new(out.0.lock().unwrap().clone());
            let mut seen = None;
            while let Ok(Some(v)) = read_frame(&mut r) {
                if v["event"] == "levels" {
                    seen = Some(v);
                }
            }
            if let Some(v) = seen {
                break v;
            }
            assert!(std::time::Instant::now() < until, "no levels event");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(
            event,
            json!({"event": "levels", "tvs": [{"id": "tv-l", "levels": {"text": "🔊 40% · 🔋 80%",
            "volume": 40, "muted": false, "battery": 80, "charging": false}}]})
        );
        tv.join().unwrap();
    }

    /// A TV's levels for the popup carry what it shows (PROTOCOL.md 4o), as luchd's LevelsChanged does: `show` with
    /// its line and buttons when something is shown, none when nothing is; this PC's own show is "this device".
    #[test]
    fn the_levels_carry_the_show() {
        let board = crate::levels::board();
        let key = "10.77.0.1:47800";
        let levels_json = |key: &str, own: &str| levels_json(key, own, true);
        board.welcome(
            key,
            &json!({"t": "welcome", "volume": {"level": 35, "muted": false},
                "show": {"kind": "media", "from": {"id": "x", "name": "Phone"}, "title": "Film",
                "state": "paused", "can": ["play", "stop"]}}),
        );
        assert_eq!(
            levels_json(key, "pc"),
            json!({"text": "🔊 35%", "volume": 35, "muted": false,
                "show": {"text": "⏸ paused Film from Phone",
                "buttons": [{"do": "play", "label": "Play"}, {"do": "stop", "label": "Stop the show"}]}})
        );
        board.heard(
            key,
            &json!({"t": "show_state", "show": {"kind": "mirror", "from": {"id": "pc", "name": "PC"}}}),
        );
        assert_eq!(
            levels_json(key, "pc")["show"],
            json!({"text": "▶ showing screen from this device", "buttons": []})
        );
        board.heard(key, &json!({"t": "show_state", "show": {"kind": "none"}}));
        assert_eq!(
            levels_json(key, "pc"),
            json!({"text": "🔊 35%", "volume": 35, "muted": false})
        );
    }

    /// Buttons go out only for a TV this PC is paired with, or for this PC's own show: another device's show on an
    /// unpaired TV has its line alone (nothing pressed there would be let through).
    #[test]
    fn buttons_only_for_a_paired_tv_or_this_pcs_own_show() {
        let board = crate::levels::board();
        let key = "10.77.0.2:47800";
        board.welcome(
            key,
            &json!({"t": "welcome", "show": {"kind": "media", "from": {"id": "x", "name": "Phone"},
                "title": "Film", "state": "playing", "can": ["pause", "stop"]}}),
        );
        assert_eq!(
            levels_json(key, "pc", false)["show"],
            json!({"text": "▶ showing Film from Phone", "buttons": []})
        );
        assert_eq!(
            levels_json(key, "pc", true)["show"]["buttons"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        board.heard(
            key,
            &json!({"t": "show_state", "show": {"kind": "media", "from": {"id": "pc", "name": "PC"},
                "title": "Film", "state": "playing", "can": ["pause", "stop"]}}),
        );
        assert_eq!(
            levels_json(key, "pc", false)["show"]["buttons"]
                .as_array()
                .map(Vec::len),
            Some(2),
            "this PC's own show"
        );
    }

    /// "cmd" for a TV this browser casts nothing to: another device's show, pressed as the tray does (show::press)
    /// on a connection of its own over TLS with the TV's pin, hello wanting control. A TV not paired refuses.
    #[test]
    fn a_cmd_for_another_devices_show_goes_as_the_trays_button() {
        let dir = std::env::temp_dir().join(format!("luch-browser-cmd-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (tls_at, pin, tv) = crate::show::tests::tls_tv(|hello, next, say| {
            say(json!({"t": "welcome", "v": 1}));
            let cmd = next();
            let _bye = next();
            (hello, cmd)
        });
        let t = Target {
            to: std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 9),
            tls_port: tls_at.port(),
            id: "tv-cmd".into(),
            name: "Den".into(),
        };
        let host = Host::new(
            Out::default(),
            ("pc".into(), "PC".into()),
            Vec::new,
            Arc::new(crate::relay::PlainHttp),
        )
        .with_pair_dir(dir.clone());
        host.known.lock().unwrap().insert(t.id.clone(), t.clone());
        let cmd = json!({"op": "cmd", "receiver": "tv-cmd", "cmd": {"do": "skip", "by": 10}});
        assert!(host.handle(&cmd).unwrap_err().contains("not paired"));
        crate::pair::pin(&dir, "tv-cmd", &pin, "Den").unwrap();
        assert_eq!(host.handle(&cmd), Ok(json!(true)));
        let (hello, sent) = tv.join().unwrap().unwrap();
        assert_eq!(hello["want"], json!(["control"]));
        assert_eq!(
            sent.unwrap(),
            json!({"t": "media_cmd", "do": "skip", "by": 10.0})
        );
        let unknown = json!({"op": "cmd", "receiver": "nobody", "cmd": {"do": "pause"}});
        assert!(host.handle(&unknown).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The "levels" events carry the show (PROTOCOL.md 4o). Here a session to the TV is open (as other tests hold
    /// connections to 127.0.0.1 anyway, levels::connected): its plain answer gives the levels and leaves the
    /// session's show alone, whose buttons stay out for a TV this PC is not paired with. (An unpaired TV's own plain
    /// answer is busy at most: levels.rs, an_unpaired_tvs_plain_welcome_shows_busy_at_most.)
    #[test]
    fn a_levels_event_carries_the_show() {
        use std::io::{BufRead, BufReader};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = match l.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let _session = crate::levels::Busy::new((*to.ip()).into());
        crate::levels::board().welcome(
            &crate::levels::key(&to),
            &json!({"t": "welcome", "show": {"kind": "media", "from": {"id": "x", "name": "Phone"},
                "title": "Film", "state": "playing", "can": ["pause", "stop"]}}),
        );
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            let w = json!({"t": "welcome", "v": 0, "id": "tv-sh", "volume": {"level": 30, "muted": false},
                "show": {"kind": "busy"}});
            (&s).write_all(luch_proto::control::line(&w).as_bytes())
                .unwrap();
        });
        let t = Target {
            to,
            tls_port: 0,
            id: "tv-sh".into(),
            name: "Den".into(),
        };
        let out = Out::default();
        ask_levels(
            Arc::new(Mutex::new(out.clone())),
            ("pc".into(), "PC".into()),
            None,
            vec![t],
            Vec::new(),
        );
        tv.join().unwrap();
        let mut r = io::Cursor::new(out.0.lock().unwrap().clone());
        let mut seen = None;
        while let Ok(Some(v)) = read_frame(&mut r) {
            if v["event"] == "levels" {
                seen = Some(v);
            }
        }
        assert_eq!(
            seen.expect("a levels event"),
            json!({"event": "levels", "tvs": [{"id": "tv-sh", "levels": {"text": "🔊 30%", "volume": 30,
                "muted": false, "show": {"text": "▶ showing Film from Phone", "buttons": []}}}]})
        );
    }

    /// "receivers" answers at once with what is known of a TV without Luch, and its volume, slow to come, follows as
    /// an event (PROTOCOL.md 4e: a program asking the list never waits for the levels).
    #[test]
    fn the_list_does_not_wait_for_the_levels() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        // A DLNA renderer whose RenderingControl answers each request after 700 ms.
        std::thread::spawn(move || {
            for c in l.incoming().take(2) {
                let Ok(mut c) = c else { return };
                std::thread::spawn(move || {
                    // The whole request, its body too: a socket closed with unread bytes resets, and the client
                    // may lose the answer with it.
                    let mut req = Vec::new();
                    let mut buf = [0u8; 8192];
                    while !String::from_utf8_lossy(&req).contains("Envelope>") {
                        match c.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => req.extend_from_slice(&buf[..n]),
                        }
                    }
                    std::thread::sleep(Duration::from_millis(700));
                    let body = "<s:Envelope><s:Body><u:R><CurrentVolume>42</CurrentVolume>\
                        <CurrentMute>0</CurrentMute></u:R></s:Body></s:Envelope>";
                    let _ = write!(
                        c,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/xml\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        let d = crate::tvs::Device {
            id: "dlna:uuid:slow-tv".into(),
            kind: crate::tvs::Kind::Dlna,
            name: "Slow TV".into(),
            model: "Renderer".into(),
            address: "127.0.0.1".parse().unwrap(),
            port,
            local: None,
            control: crate::tvs::Control::Dlna {
                av_transport: format!("http://127.0.0.1:{port}/av"),
                av_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
                rendering: Some((
                    format!("http://127.0.0.1:{port}/rc"),
                    "urn:schemas-upnp-org:service:RenderingControl:1".into(),
                )),
                sink: Vec::new(),
            },
        };
        let out = Out::default();
        let host = Host::new(
            out.clone(),
            ("pc".into(), "PC".into()),
            Vec::new,
            Arc::new(crate::relay::PlainHttp),
        )
        .with_others(move || vec![d.clone()]);
        let t = std::time::Instant::now();
        let list = host.handle(&json!({"op": "receivers"})).unwrap();
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "{:?}",
            t.elapsed()
        );
        let row = list
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == "dlna:uuid:slow-tv")
            .expect("the TV listed")
            .clone();
        assert_eq!(row["levels"], json!({}));
        let until = std::time::Instant::now() + Duration::from_secs(5);
        let event = loop {
            let mut r = io::Cursor::new(out.0.lock().unwrap().clone());
            let mut seen = None;
            while let Ok(Some(v)) = read_frame(&mut r) {
                if v["event"] == "levels" {
                    seen = Some(v);
                }
            }
            if let Some(v) = seen {
                break v;
            }
            assert!(std::time::Instant::now() < until, "no levels event");
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(event["tvs"][0]["id"], "dlna:uuid:slow-tv");
        assert_eq!(event["tvs"][0]["levels"]["text"], "🔊 42%");
    }

    #[test]
    fn list_cast_command_and_stop() {
        let (t, rx) = tv();
        let out = Out::default();
        let found = t.clone();
        let host = Host::new(
            out.clone(),
            ("pc".into(), "PC".into()),
            move || vec![found.clone()],
            Arc::new(crate::relay::PlainHttp),
        );
        let list = host.handle(&json!({"op": "receivers"})).unwrap();
        assert_eq!(list[0]["id"], "tv");
        assert_eq!(list[0]["media"], true);
        assert_eq!(list[0]["media_types"], json!(["video/mp4"]));
        assert_eq!(list[0]["connected"], false);
        let cast = json!({"op": "cast", "receiver": "tv", "items": ["https://cdn.example/v.mp4"],
            "options": {"title": "Clip", "via": "direct"}});
        assert_eq!(host.handle(&cast).unwrap(), "media");
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            host.handle(&json!({"op": "state", "receiver": "tv"}))
                .unwrap()["state"],
            "playing"
        );
        assert_eq!(
            host.handle(&json!({"op": "cmd", "receiver": "tv", "cmd": {"do": "pause"}}))
                .unwrap(),
            true
        );
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            host.handle(&json!({"op": "stop", "receiver": "tv"}))
                .unwrap(),
            true
        );
        assert!(host
            .handle(&json!({"op": "cmd", "receiver": "tv", "cmd": {"do": "play"}}))
            .is_err());
        let got = rx.join().unwrap();
        let kinds: Vec<&str> = got.iter().map(|v| v["t"].as_str().unwrap()).collect();
        assert!(
            kinds.ends_with(&["media", "media_cmd", "media_cmd", "stop"]),
            "{kinds:?}"
        );
        assert_eq!(
            got.iter().find(|v| v["t"] == "media").unwrap()["src"][0]["url"],
            "https://cdn.example/v.mp4"
        );
        // the browser heard the states as events
        let bytes = out.0.lock().unwrap().clone();
        let mut r = io::Cursor::new(bytes);
        let mut events = Vec::new();
        while let Ok(Some(v)) = read_frame(&mut r) {
            events.push(v["state"]["state"].as_str().unwrap_or("").to_string());
        }
        // one for the cast, one for each media_cmd (the state asked for, the pause)
        assert_eq!(events, ["playing", "playing", "paused"]);
    }

    /// A TV whose screen does not come up at once: screen_not_shown for what it is sent (media or open_app), then at
    /// each `gate` the next step: (`late`, Luch opened on it) the late ready, its media_state, then a stop that says
    /// nobody opened the next show; else at once that stop.
    fn tv_not_shown(
        late: bool,
        gate: std::sync::mpsc::Receiver<()>,
    ) -> (Target, std::thread::JoinHandle<Vec<Value>>) {
        use std::io::{BufRead, BufReader};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = match l.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut say = |v: Value| {
                let _ = wr.write_all(luch_proto::control::line(&v).as_bytes());
            };
            let mut got = Vec::new();
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                got.push(v.clone());
                match v["t"].as_str().unwrap_or("") {
                    "hello" => say(json!({"t": "welcome", "v": 0, "id": "tv", "name": "Den",
                        "model": "Pixel", "modes": ["media"], "media_types": ["video/mp4"]})),
                    "media" => {
                        say(json!({"t": "error", "code": "screen_not_shown", "for": "media"}));
                        if late {
                            let _ = gate.recv();
                            say(json!({"t": "media_ready"}));
                            let _ = gate.recv();
                            say(json!({"t": "media_state", "state": "playing", "pos": 0.0}));
                        }
                        let _ = gate.recv();
                        say(json!({"t": "stop", "by": "receiver", "reason": "screen_not_shown"}));
                    }
                    "open_app" => {
                        say(json!({"t": "error", "code": "screen_not_shown", "for": "open_app"}));
                        if late {
                            let _ = gate.recv();
                            say(json!({"t": "app_opened"}));
                        }
                    }
                    _ => {}
                }
            }
            got
        });
        let t = Target {
            to,
            tls_port: 0,
            id: "tv".into(),
            name: "Den".into(),
        };
        (t, h)
    }

    /// The states the host told the browser, in order.
    fn states(out: &Out) -> Vec<Value> {
        let bytes = out.0.lock().unwrap().clone();
        let mut r = io::Cursor::new(bytes);
        let mut all = Vec::new();
        while let Ok(Some(v)) = read_frame(&mut r) {
            if v["event"] == "state" {
                all.push(v["state"].clone());
            }
        }
        all
    }

    /// Waits (up to 20 s, the machine may be busy) for `ok`.
    fn until(ok: impl Fn() -> bool) {
        for _ in 0..400 {
            if ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("not in time");
    }

    #[test]
    fn a_screen_not_shown_keeps_the_cast_and_says_it_waits() {
        for late in [true, false] {
            let (gate, wait) = std::sync::mpsc::channel();
            let (t, rx) = tv_not_shown(late, wait);
            let out = Out::default();
            let found = t.clone();
            let host = Host::new(
                out.clone(),
                ("pc".into(), "PC".into()),
                move || vec![found.clone()],
                Arc::new(crate::relay::PlainHttp),
            );
            let cast = json!({"op": "cast", "receiver": "tv", "items": ["https://cdn.example/v.mp4"],
                "options": {"via": "direct"}});
            assert_eq!(host.handle(&cast).unwrap(), "media", "late {late}");
            let state = || {
                host.handle(&json!({"op": "state", "receiver": "tv"}))
                    .unwrap_or(json!({}))
            };
            // Asked right after the answer, the state says the TV waits for its person.
            let waiting = json!({"state": "waiting", "reason": "screen_not_shown"});
            assert_eq!(state(), waiting, "late {late}");
            assert_eq!(states(&out), std::slice::from_ref(&waiting));
            if late {
                // The late media_ready: loading, as for a start that just came, until the TV's own state.
                gate.send(()).unwrap();
                until(|| state() == json!({"state": "loading"}));
                gate.send(()).unwrap();
                until(|| state()["state"] == "playing");
            }
            gate.send(()).unwrap();
            until(|| states(&out).last().unwrap()["state"] == "stopped");
            let ev = states(&out);
            let states: Vec<&str> = ev.iter().map(|v| v["state"].as_str().unwrap()).collect();
            let want: &[&str] = if late {
                &["waiting", "loading", "playing", "stopped"]
            } else {
                &["waiting", "stopped"]
            };
            assert_eq!(states, want, "late {late}");
            assert_eq!(ev.last().unwrap()["reason"], "screen_not_shown");
            drop(host);
            drop(gate);
            let _ = rx.join();
        }
    }

    /// What the person at this PC is told about a TV's screen, as the browser's host has no tray.
    #[derive(Clone, Default)]
    struct Told(Arc<Mutex<Vec<String>>>);
    impl PairUi for Told {
        fn asking_on_tv(&mut self, _: &str) {}
        fn code(&mut self, _: &str, _: &dyn Fn() -> bool) -> Option<String> {
            None
        }
        fn not_shown(&mut self, tv: &str) {
            self.0.lock().unwrap().push(format!("not_shown {tv}"));
        }
        fn shown_late(&mut self, tv: &str) {
            self.0.lock().unwrap().push(format!("shown_late {tv}"));
        }
        fn nobody_opened(&mut self, tv: &str) {
            self.0.lock().unwrap().push(format!("nobody_opened {tv}"));
        }
    }

    #[test]
    fn an_app_the_tv_did_not_open_is_told_here() {
        for late in [true, false] {
            let (gate, wait) = std::sync::mpsc::channel();
            let (t, rx) = tv_not_shown(late, wait);
            let found = t.clone();
            let told = Told::default();
            let ui = told.clone();
            let host = Host::new(
                Out::default(),
                ("pc".into(), "PC".into()),
                move || vec![found.clone()],
                Arc::new(crate::relay::PlainHttp),
            )
            .with_pairing(move || Box::new(ui.clone()));
            let cast = json!({"op": "cast", "receiver": "tv",
                "items": ["https://www.youtube.com/watch?v=dQw4w9WgXcQ"], "options": {}});
            assert_eq!(host.handle(&cast).unwrap(), "app");
            until(|| !told.0.lock().unwrap().is_empty());
            if late {
                // Luch opened on the TV: the app opens late and the note goes.
                gate.send(()).unwrap();
                until(|| told.0.lock().unwrap().len() == 2);
                assert_eq!(*told.0.lock().unwrap(), ["not_shown Den", "shown_late Den"]);
            } else {
                // Stopped here: the wait ends, and nobody is told that nobody opened it.
                host.handle(&json!({"op": "stop", "receiver": "tv"}))
                    .unwrap();
                let got = rx.join().unwrap();
                assert_eq!(got.last().unwrap()["t"], "bye");
                assert_eq!(*told.0.lock().unwrap(), ["not_shown Den"]);
                continue;
            }
            let got = rx.join().unwrap();
            assert_eq!(got.last().unwrap()["t"], "bye");
        }
    }

    /// `via: sender`: the TV is given links of this PC's, the page's headers stay here.
    #[test]
    fn a_link_passed_on_through_this_pc() {
        let (t, rx) = tv();
        let found = t.clone();
        let host = Host::new(
            Out::default(),
            ("pc".into(), "PC".into()),
            move || vec![found.clone()],
            Arc::new(crate::relay::PlainHttp),
        );
        host.handle(&json!({"op": "receivers"})).unwrap();
        let cast = json!({"op": "cast", "receiver": "tv", "items": ["http://10.8.0.1/live/master.m3u8"],
            "options": {"title": "Live", "via": "sender", "headers": {"Cookie": "s=1"}}});
        assert_eq!(host.handle(&cast).unwrap(), "media");
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
        let got = rx.join().unwrap();
        let m = got.iter().find(|v| v["t"] == "media").unwrap();
        assert_eq!(m["via"], "sender");
        let url = m["src"][0]["url"].as_str().unwrap();
        assert!(
            url.starts_with("http://127.0.0.1:") && url.ends_with("/master.m3u8"),
            "{m}"
        );
        assert!(m.get("headers").is_none(), "{m}");
    }

    /// `via: browser`: the TV is given links of this PC's too, and what it asks for them the browser fetches: the
    /// host sends a `fetch` on its pipe, the extension's answer comes in on it, the TV gets the bytes.
    #[test]
    fn a_link_passed_on_through_the_browser() {
        use base64::Engine;
        let (told, media) = std::sync::mpsc::channel();
        let (t, rx) = tv_telling(Some(told));
        let found = t.clone();
        let out = Out::default();
        let host = Arc::new(Host::new(
            out.clone(),
            ("pc".into(), "PC".into()),
            move || vec![found.clone()],
            Arc::new(crate::relay::PlainHttp),
        ));
        host.handle(&json!({"op": "receivers"})).unwrap();
        // The converter reads the link first, to see whether the TV plays it: through the browser too, which here
        // says it is not there.
        let refuses = {
            let (out, host) = (out.clone(), host.clone());
            std::thread::spawn(move || {
                for _ in 0..500 {
                    let bytes = out.0.lock().unwrap().clone();
                    let mut r = io::Cursor::new(bytes);
                    while let Ok(Some(v)) = read_frame(&mut r) {
                        if v["t"] == "fetch" && v["range"] == "bytes=0-" {
                            host.browser
                                .take(&json!({"t": "head", "id": v["id"], "status": 404,
                                "url": v["url"], "headers": {}}));
                            host.browser.take(&json!({"t": "end", "id": v["id"]}));
                            return;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        let cast = json!({"op": "cast", "receiver": "tv", "items": ["https://office.test/v/clip.mp4"],
            "options": {"title": "Office", "via": "browser", "headers": {"Referer": "https://office.test/watch"}}});
        assert_eq!(host.handle(&cast).unwrap(), "media");
        refuses.join().unwrap();
        let m = media.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(m["via"], "sender");
        assert!(m.get("headers").is_none(), "{m}");
        let url = m["src"][0]["url"].as_str().unwrap().to_string();
        assert!(url.starts_with("http://127.0.0.1:"), "{m}");
        // The TV's request, answered by the extension through the host's pipe (its replies fed to run()).
        let tv_fetch = std::thread::spawn(move || {
            let (_, host_, port, path) = crate::relay::split_url(&url).unwrap();
            let mut s = std::net::TcpStream::connect((host_.as_str(), port)).unwrap();
            write!(s, "GET {path} HTTP/1.1\r\nRange: bytes=0-3\r\n\r\n").unwrap();
            let mut all = Vec::new();
            s.read_to_end(&mut all).unwrap();
            String::from_utf8_lossy(&all).into_owned()
        });
        let ask = loop {
            let bytes = out.0.lock().unwrap().clone();
            let mut r = io::Cursor::new(bytes);
            let mut found = None;
            // The TV's (the converter asked first, to see whether the TV plays the link: unanswered, it gave up).
            while let Ok(Some(v)) = read_frame(&mut r) {
                if v["t"] == "fetch" && v["range"] == "bytes=0-3" {
                    found = Some(v);
                }
            }
            if let Some(f) = found {
                break f;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(ask["url"], "https://office.test/v/clip.mp4");
        assert_eq!(ask["range"], "bytes=0-3");
        assert_eq!(ask["referer"], "https://office.test/watch");
        let id = ask["id"].clone();
        let data = base64::engine::general_purpose::STANDARD.encode(b"ftyp");
        let mut replies = Vec::new();
        for v in [
            json!({"t": "head", "id": id, "status": 206, "url": "https://office.test/v/clip.mp4",
                "headers": {"content-type": "video/mp4", "content-length": "4", "content-range": "bytes 0-3/100"}}),
            json!({"t": "body", "id": id, "data": data}),
            json!({"t": "end", "id": id}),
        ] {
            write_frame(&mut replies, &v).unwrap();
        }
        // Not run(): at the end of its input it lets go of the casts, as when the browser closes.
        let mut r = io::Cursor::new(replies);
        while let Ok(Some(v)) = read_frame(&mut r) {
            host.browser.take(&v);
        }
        let answer = tv_fetch.join().unwrap();
        assert!(answer.starts_with("HTTP/1.1 206"), "{answer}");
        assert!(answer.ends_with("\r\n\r\nftyp"), "{answer}");
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
        rx.join().unwrap();
    }

    /// A TV that plays episodes: what it gets comes to `got`, what `say` is given it sends on the connection open now;
    /// `old` answers media_nav as a receiver from before episodes does. Every connection it took is counted.
    struct EpisodeTv {
        target: Target,
        got: std::sync::mpsc::Receiver<Value>,
        say: std::sync::mpsc::Sender<Value>,
        conns: Arc<std::sync::atomic::AtomicUsize>,
        /// How long (ms) the TV takes to answer a media with media_ready: a screen it opens first.
        slow: Arc<std::sync::atomic::AtomicU64>,
    }

    /// `EpisodeTv::slow` set to this: the TV answers media with screen_not_shown.
    const NOT_SHOWN: u64 = u64::MAX;
    /// `EpisodeTv::slow` set to this: the TV answers media with nothing; the test says what it answers (`say`).
    const SILENT: u64 = u64::MAX - 1;

    fn episode_tv(old: bool) -> EpisodeTv {
        use std::io::{BufRead, BufReader};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = match l.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let (got_tx, got) = std::sync::mpsc::channel();
        let (say, said) = std::sync::mpsc::channel::<Value>();
        let conns = Arc::new(AtomicUsize::new(0));
        let slow = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let now: Arc<Mutex<Option<std::net::TcpStream>>> = Arc::new(Mutex::new(None));
        let write = |s: &Mutex<Option<std::net::TcpStream>>, v: &Value| {
            if let Some(w) = s.lock().unwrap().as_mut() {
                let _ = w.write_all(luch_proto::control::line(v).as_bytes());
            }
        };
        let now2 = now.clone();
        std::thread::spawn(move || {
            for v in said {
                write(&now2, &v);
            }
        });
        let counted = conns.clone();
        let slowed = slow.clone();
        std::thread::spawn(move || {
            for s in l.incoming() {
                let Ok(s) = s else { return };
                counted.fetch_add(1, Ordering::SeqCst);
                *now.lock().unwrap() = Some(s.try_clone().unwrap());
                let (now, got_tx, slow) = (now.clone(), got_tx.clone(), slowed.clone());
                std::thread::spawn(move || {
                    let mut rd = BufReader::new(s);
                    let mut line = String::new();
                    while rd.read_line(&mut line).unwrap_or(0) > 0 {
                        let v: Value = serde_json::from_str(&line).unwrap();
                        line.clear();
                        match v["t"].as_str().unwrap_or("") {
                            "hello" => write(
                                &now,
                                &json!({"t": "welcome", "v": 0, "id": "tv",
                                "name": "Den", "model": "Pixel", "modes": ["media"]}),
                            ),
                            "media" => {
                                let now = now.clone();
                                let wait = slow.load(Ordering::SeqCst);
                                if wait == NOT_SHOWN {
                                    // Its screen does not come up: the show waits on it.
                                    write(
                                        &now,
                                        &json!({"t": "error", "code": "screen_not_shown", "for": "media"}),
                                    );
                                    let _ = got_tx.send(v);
                                    continue;
                                }
                                if wait == SILENT {
                                    let _ = got_tx.send(v);
                                    continue;
                                }
                                let ready = move || {
                                    std::thread::sleep(Duration::from_millis(wait));
                                    write(&now, &json!({"t": "media_ready"}));
                                    write(
                                        &now,
                                        &json!({"t": "media_state", "state": "playing", "pos": 0.0}),
                                    );
                                };
                                if wait == 0 {
                                    ready();
                                } else {
                                    std::thread::spawn(ready);
                                }
                            }
                            "media_nav" if old => write(
                                &now,
                                &json!({"t": "error", "code": "unknown", "for": "media_nav"}),
                            ),
                            _ => {}
                        }
                        let _ = got_tx.send(v);
                    }
                });
            }
        });
        let target = Target {
            to,
            tls_port: 0,
            id: "tv".into(),
            name: "Den".into(),
        };
        EpisodeTv {
            target,
            got,
            say,
            conns,
            slow,
        }
    }

    impl EpisodeTv {
        /// The next message of kind `t` the TV gets within `wait`, those before it passed over.
        fn next(&self, t: &str, wait: Duration) -> Option<Value> {
            let until = std::time::Instant::now() + wait;
            loop {
                let left = until.checked_duration_since(std::time::Instant::now())?;
                match self.got.recv_timeout(left) {
                    Ok(v) if v["t"] == t => return Some(v),
                    Ok(_) => {}
                    Err(_) => return None,
                }
            }
        }
    }

    fn episode_host(tv: &EpisodeTv, out: Out) -> Host<Out> {
        let found = tv.target.clone();
        Host::new(
            out,
            ("pc".into(), "PC".into()),
            move || vec![found.clone()],
            Arc::new(crate::relay::PlainHttp),
        )
    }

    fn events(out: &Out) -> Vec<Value> {
        let bytes = out.0.lock().unwrap().clone();
        let mut r = io::Cursor::new(bytes);
        let mut all = Vec::new();
        while let Ok(Some(v)) = read_frame(&mut r) {
            all.push(v);
        }
        all
    }

    fn nav5() -> Value {
        json!({"show": "Show", "season": 1, "episode": 5, "title": "Five",
            "prev": {"season": 1, "episode": 4, "title": "Four"}, "next": {"season": 1, "episode": 6},
            "outro_at": 1280.0, "by": "kodik"})
    }

    fn cast_episode(host: &Host<Out>, url: &str, nav: Value) -> Result<Value, String> {
        host.handle(&json!({"op": "cast", "receiver": "tv", "items": [url],
            "options": {"title": "Ep", "via": "direct", "nav": nav}}))
    }

    const SOON: Duration = Duration::from_secs(5);

    #[test]
    fn nav_of_the_cast_goes_into_media() {
        let m = media_message("https://cdn.example/e5.mp4", &json!({"nav": nav5()})).unwrap();
        assert_eq!(m["nav"], nav5());
        let plain = media_message("https://cdn.example/e5.mp4", &json!({"nav": "x"})).unwrap();
        assert!(plain.get("nav").is_none(), "{plain}");
        let app = media_message("https://youtu.be/dQw4w9WgXcQ", &json!({"nav": nav5()})).unwrap();
        assert!(app.get("nav").is_none(), "{app}");
        let tv = episode_tv(false);
        let host = episode_host(&tv, Out::default());
        assert_eq!(
            cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap(),
            "media"
        );
        let m = tv.next("media", SOON).unwrap();
        assert_eq!(m["nav"], nav5());
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    #[test]
    fn op_nav_is_media_nav_and_failed_is_nav_failed() {
        let tv = episode_tv(false);
        let host = episode_host(&tv, Out::default());
        cast_episode(&host, "https://cdn.example/e5.mp4", Value::Null).unwrap();
        assert_eq!(
            host.handle(&json!({"id": 7, "op": "nav", "receiver": "tv", "nav": nav5()}))
                .unwrap(),
            true
        );
        assert_eq!(
            tv.next("media_nav", SOON).unwrap(),
            json!({"t": "media_nav", "nav": nav5()})
        );
        host.handle(&json!({"op": "nav", "receiver": "tv", "nav": null}))
            .unwrap();
        assert_eq!(
            tv.next("media_nav", SOON).unwrap(),
            json!({"t": "media_nav", "nav": null})
        );
        assert_eq!(
            host.handle(&json!({"op": "nav", "receiver": "tv", "failed": "the page closed"}))
                .unwrap(),
            true
        );
        assert_eq!(
            tv.next("error", SOON).unwrap(),
            json!({"t": "error", "code": "nav_failed", "for": "media_go", "detail": "the page closed"})
        );
        // Nothing cast there, or a TV without Luch: nothing to tell, and no error for the page.
        assert_eq!(
            host.handle(&json!({"op": "nav", "receiver": "dlna:x", "nav": nav5()}))
                .unwrap(),
            true
        );
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// Another cast on the connection open to a TV whose screen then does not come up: the show waits there, as a
    /// first cast's would, and the browser hears so; no failure.
    #[test]
    fn a_cast_again_to_a_tv_whose_screen_is_down_waits() {
        let tv = episode_tv(false);
        let out = Out::default();
        let host = episode_host(&tv, out.clone());
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.slow
            .store(NOT_SHOWN, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            cast_episode(&host, "https://cdn.example/e6.mp4", json!({"episode": 6})),
            Ok(json!("media"))
        );
        assert_eq!(tv.conns.load(std::sync::atomic::Ordering::SeqCst), 1);
        let waiting = json!({"state": "waiting", "reason": "screen_not_shown"});
        until(|| {
            events(&out)
                .iter()
                .any(|v| v["event"] == "state" && v["state"] == waiting)
        });
        assert_eq!(
            host.sessions.lock().unwrap().get("tv").unwrap().state,
            waiting
        );
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// A cast on the open connection sent off; `tv` saw its media. The cast's answer comes from the thread joined.
    fn cast_again_waiting(
        host: &Arc<Host<Out>>,
        tv: &EpisodeTv,
        url: &'static str,
        n: u64,
    ) -> std::thread::JoinHandle<Result<Value, String>> {
        let h = host.clone();
        let t = std::thread::spawn(move || cast_episode(&h, url, json!({"episode": n})));
        let got = tv.next("media", SOON).expect("the TV got the cast");
        assert_eq!(got["nav"]["episode"], n);
        t
    }

    /// A stop while a cast on the open connection waits for the TV's answer ends that cast here: no fresh connection
    /// is made to cast it again after the person stopped it.
    #[test]
    fn a_stop_while_a_cast_again_waits_is_not_cast_afresh() {
        let tv = episode_tv(false);
        let host = Arc::new(episode_host(&tv, Out::default()));
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.slow.store(SILENT, std::sync::atomic::Ordering::SeqCst);
        let again = cast_again_waiting(&host, &tv, "https://cdn.example/e6.mp4", 6);
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
        assert!(again.join().unwrap().is_err());
        assert!(tv.next("media", Duration::from_millis(500)).is_none());
        assert_eq!(tv.conns.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(!host.sessions.lock().unwrap().contains_key("tv"));
    }

    /// A second cast while the first waits on the open connection: the first ends with a failure here (the second
    /// took its place), not a fresh connection that would replace the second.
    #[test]
    fn a_cast_again_replaced_meanwhile_is_not_cast_afresh() {
        let tv = episode_tv(false);
        let host = Arc::new(episode_host(&tv, Out::default()));
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.slow.store(SILENT, std::sync::atomic::Ordering::SeqCst);
        let first = cast_again_waiting(&host, &tv, "https://cdn.example/e6.mp4", 6);
        let second = cast_again_waiting(&host, &tv, "https://cdn.example/e7.mp4", 7);
        assert!(first.join().unwrap().is_err());
        tv.say.send(json!({"t": "media_ready"})).unwrap();
        assert_eq!(second.join().unwrap(), Ok(json!("media")));
        assert!(tv.next("media", Duration::from_millis(500)).is_none());
        assert_eq!(tv.conns.load(std::sync::atomic::Ordering::SeqCst), 1);
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// A held show's late media_ready, crossing the next cast on its way, is taken for that cast's answer (nothing
    /// tells them apart); the next cast's own answer after it still counts: its screen not shown, it waits.
    #[test]
    fn the_answer_after_a_held_shows_late_ready_still_counts() {
        let tv = episode_tv(false);
        let out = Out::default();
        let host = Arc::new(episode_host(&tv, out.clone()));
        tv.slow
            .store(NOT_SHOWN, std::sync::atomic::Ordering::SeqCst);
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.slow.store(SILENT, std::sync::atomic::Ordering::SeqCst);
        let again = cast_again_waiting(&host, &tv, "https://cdn.example/e6.mp4", 6);
        tv.say.send(json!({"t": "media_ready"})).unwrap();
        tv.say
            .send(json!({"t": "error", "code": "screen_not_shown", "for": "media"}))
            .unwrap();
        assert_eq!(again.join().unwrap(), Ok(json!("media")));
        let waiting = json!({"state": "waiting", "reason": "screen_not_shown"});
        until(|| host.sessions.lock().unwrap().get("tv").unwrap().state == waiting);
        // Said twice: for the held show, then for the cast after it.
        until(|| {
            events(&out)
                .iter()
                .filter(|v| v["event"] == "state" && v["state"] == waiting)
                .count()
                == 2
        });
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// A stop on the TV (Back) while a cast on its open connection waits: that cast fails, it is not cast afresh.
    #[test]
    fn a_stop_on_the_tv_while_a_cast_again_waits_is_not_cast_afresh() {
        let tv = episode_tv(false);
        let host = Arc::new(episode_host(&tv, Out::default()));
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.slow.store(SILENT, std::sync::atomic::Ordering::SeqCst);
        let again = cast_again_waiting(&host, &tv, "https://cdn.example/e6.mp4", 6);
        tv.say
            .send(json!({"t": "stop", "by": "receiver", "reason": "back"}))
            .unwrap();
        assert!(again.join().unwrap().is_err());
        assert!(tv.next("media", Duration::from_millis(500)).is_none());
        assert_eq!(tv.conns.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// The old show's own end on the TV (ended, or its error) crossing a cast again on its connection (the next
    /// episode cast as one ends): nobody stopped it, so the cast goes on, on a new connection.
    #[test]
    fn the_old_shows_end_crossing_a_cast_again_does_not_fail_it() {
        let tv = episode_tv(false);
        let host = Arc::new(episode_host(&tv, Out::default()));
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.slow.store(SILENT, std::sync::atomic::Ordering::SeqCst);
        let again = cast_again_waiting(&host, &tv, "https://cdn.example/e6.mp4", 6);
        tv.slow.store(0, std::sync::atomic::Ordering::SeqCst);
        tv.say
            .send(json!({"t": "stop", "by": "receiver", "reason": "ended"}))
            .unwrap();
        assert_eq!(again.join().unwrap(), Ok(json!("media")));
        let fresh = tv
            .next("media", SOON)
            .expect("cast again on a new connection");
        assert_eq!(fresh["nav"]["episode"], 6);
        assert_eq!(tv.conns.load(std::sync::atomic::Ordering::SeqCst), 2);
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// A cast again whose links cannot be passed on fails before it is sent, and awaits no answer: the TV's next
    /// word on that connection is the show's, as before.
    #[test]
    fn a_cast_again_that_could_not_pass_its_links_on_awaits_nothing() {
        let tv = episode_tv(false);
        let out = Out::default();
        let host = episode_host(&tv, out.clone());
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        // An address of this PC's that nothing can listen on.
        host.sessions.lock().unwrap().get_mut("tv").unwrap().me =
            Some(std::net::Ipv4Addr::new(203, 0, 113, 1));
        let r = host.handle(
            &json!({"op": "cast", "receiver": "tv", "items": ["https://cdn.example/e6.mp4"],
            "options": {"via": "sender", "nav": {"episode": 6}}}),
        );
        assert!(r.is_err(), "{r:?}");
        assert!(host
            .sessions
            .lock()
            .unwrap()
            .get("tv")
            .unwrap()
            .answer
            .is_none());
        tv.say
            .send(
                json!({"t": "error", "code": "media_failed", "for": "media", "detail": "no codec"}),
            )
            .unwrap();
        let failed = json!({"state": "error", "detail": "no codec"});
        until(|| host.sessions.lock().unwrap().get("tv").unwrap().state == failed);
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// A held show the TV then fails (its error comes late, nobody waits for an answer): the browser hears the
    /// error, the state no longer says it waits.
    #[test]
    fn a_late_error_for_a_held_show_is_said() {
        let tv = episode_tv(false);
        let out = Out::default();
        let host = episode_host(&tv, out.clone());
        tv.slow
            .store(NOT_SHOWN, std::sync::atomic::Ordering::SeqCst);
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.say
            .send(
                json!({"t": "error", "code": "media_failed", "for": "media", "detail": "no codec"}),
            )
            .unwrap();
        let failed = json!({"state": "error", "detail": "no codec"});
        until(|| host.sessions.lock().unwrap().get("tv").unwrap().state == failed);
        until(|| {
            events(&out)
                .iter()
                .any(|v| v["event"] == "state" && v["state"] == failed)
        });
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    #[test]
    fn the_tvs_media_go_reaches_the_browser_and_a_new_cast_answers_it() {
        let tv = episode_tv(false);
        let out = Out::default();
        let mut host = episode_host(&tv, out.clone());
        host.nav_wait = Duration::from_millis(600);
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.say.send(json!({"t": "media_go", "to": "next"})).unwrap();
        let deadline = std::time::Instant::now() + SOON;
        while !events(&out).iter().any(|v| v["event"] == "go") {
            assert!(std::time::Instant::now() < deadline, "{:?}", events(&out));
            std::thread::sleep(Duration::from_millis(20));
        }
        let go = events(&out)
            .into_iter()
            .find(|v| v["event"] == "go")
            .unwrap();
        assert_eq!(go, json!({"event": "go", "receiver": "tv", "to": "next"}));
        // The page switched: the next episode comes on the connection that asked, which the TV keeps.
        assert_eq!(
            cast_episode(&host, "https://cdn.example/e6.mp4", json!({"episode": 6})).unwrap(),
            "media"
        );
        let m = tv.next("media", SOON).unwrap();
        assert_eq!(m["src"][0]["url"], "https://cdn.example/e6.mp4");
        assert_eq!(m["nav"], json!({"episode": 6}));
        assert_eq!(tv.conns.load(std::sync::atomic::Ordering::SeqCst), 1);
        // and no nav_failed after the wait
        assert!(tv.next("error", Duration::from_millis(1200)).is_none());
        // One passed on through this PC goes there too, its links this PC's.
        let again = json!({"op": "cast", "receiver": "tv", "items": ["http://10.8.0.1/e7.mp4"],
            "options": {"via": "sender", "nav": {"episode": 7}}});
        assert_eq!(host.handle(&again).unwrap(), "media");
        let m = tv.next("media", SOON).unwrap();
        assert!(
            m["src"][0]["url"]
                .as_str()
                .unwrap()
                .starts_with("http://127.0.0.1:"),
            "{m}"
        );
        assert_eq!(
            (&m["via"], &m["nav"]),
            (&json!("sender"), &json!({"episode": 7}))
        );
        assert_eq!(tv.conns.load(std::sync::atomic::Ordering::SeqCst), 1);
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    #[test]
    fn a_media_go_nobody_answers_fails_by_itself() {
        let tv = episode_tv(false);
        let mut host = episode_host(&tv, Out::default());
        host.nav_wait = Duration::from_millis(300);
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.say.send(json!({"t": "media_go", "to": "prev"})).unwrap();
        let e = tv.next("error", SOON).unwrap();
        assert_eq!(
            (&e["code"], &e["for"]),
            (&json!("nav_failed"), &json!("media_go"))
        );
        assert_eq!(e["detail"], "the browser did not switch the episode");
        // The page's own failed answers it at once, and the wait then says nothing more.
        tv.say.send(json!({"t": "media_go", "to": "next"})).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        host.handle(&json!({"op": "nav", "receiver": "tv", "failed": "no next episode"}))
            .unwrap();
        assert_eq!(tv.next("error", SOON).unwrap()["detail"], "no next episode");
        assert!(tv.next("error", Duration::from_millis(800)).is_none());
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    #[test]
    fn an_older_tv_gets_no_more_media_nav() {
        let tv = episode_tv(true);
        let host = episode_host(&tv, Out::default());
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        host.handle(&json!({"op": "nav", "receiver": "tv", "nav": nav5()}))
            .unwrap();
        assert!(tv.next("media_nav", SOON).is_some());
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            host.handle(&json!({"op": "nav", "receiver": "tv", "nav": null}))
                .unwrap(),
            true
        );
        assert!(tv.next("media_nav", Duration::from_millis(500)).is_none());
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// The TV answers a cast with media_ready once its player's screen is up, which a slow TV opening it first takes
    /// a while: the page's answer to a media_go ends that media_go's wait, so no nav_failed comes while it loads.
    #[test]
    fn an_episode_slow_to_be_ready_is_not_failed_meanwhile() {
        let tv = episode_tv(false);
        let out = Out::default();
        let mut host = episode_host(&tv, out.clone());
        host.nav_wait = Duration::from_millis(300);
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.say.send(json!({"t": "media_go", "to": "next"})).unwrap();
        let deadline = std::time::Instant::now() + SOON;
        while !events(&out).iter().any(|v| v["event"] == "go") {
            assert!(std::time::Instant::now() < deadline, "{:?}", events(&out));
            std::thread::sleep(Duration::from_millis(20));
        }
        tv.slow.store(900, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            cast_episode(&host, "https://cdn.example/e6.mp4", json!({"episode": 6})).unwrap(),
            "media"
        );
        assert!(tv.next("error", Duration::from_millis(600)).is_none());
        // and the wait a cast on the open connection gives the TV is not shorter than the page's
        assert!(READY_WAIT >= NAV_WAIT);
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// `failed` of any kind is the page's failure, as luchctl's nav_request takes it; its text one line of 300 at most.
    #[test]
    fn a_failed_of_any_kind_is_a_failure() {
        let tv = episode_tv(false);
        let host = episode_host(&tv, Out::default());
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        for failed in [
            json!(5),
            json!({"why": "x"}),
            Value::Null,
            json!(""),
            json!([]),
        ] {
            host.handle(&json!({"op": "nav", "receiver": "tv", "failed": failed}))
                .unwrap();
            let e = tv.next("error", SOON).unwrap_or_else(|| panic!("{failed}"));
            assert_eq!(
                e,
                json!({"t": "error", "code": "nav_failed", "for": "media_go",
                    "detail": "the page could not switch the episode"}),
                "{failed}"
            );
        }
        let long = "ё".repeat(400);
        host.handle(
            &json!({"op": "nav", "receiver": "tv", "failed": format!("no\nnext\u{202E} {long}")}),
        )
        .unwrap();
        let detail = tv.next("error", SOON).unwrap()["detail"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(detail.chars().count(), 300, "{detail}");
        assert!(detail.starts_with("no next ё"), "{detail}");
        // Neither nav nor failed: nothing the page asks for.
        assert!(host
            .handle(&json!({"op": "nav", "receiver": "tv"}))
            .is_err());
        assert!(tv.next("media_nav", Duration::from_millis(300)).is_none());
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// The page's texts reach the TV as one clean line each: no line breaks, control or direction marks, a title of
    /// 200 characters at most; a nav that is not an object (or null to take it away) is refused.
    #[test]
    fn nav_text_is_one_clean_line() {
        let dirty = json!({"show": "\u{202E}Show\r\n", "season": 1, "episode": 5,
            "title": format!("Five\tand\u{0}a\u{85}half\u{2066}{}", "x".repeat(300)),
            "next": {"episode": 6, "title": "\u{200F}Six\u{061C}\u{7F}"}, "by": "ko\u{1B}dik"});
        let check = |n: &Value| {
            assert_eq!(n["show"], "Show", "{n}");
            let title = n["title"].as_str().unwrap();
            assert_eq!(title.chars().count(), 200, "{title}");
            assert!(title.starts_with("Five and a half x"), "{title}");
            assert_eq!(n["next"]["title"], "Six", "{n}");
            assert_eq!(n["next"]["episode"], 6, "{n}");
            assert!(n.get("by").is_none(), "{n}");
            assert_eq!(n["season"], 1, "{n}");
        };
        check(&media_message("https://cdn.example/e5.mp4", &json!({"nav": dirty})).unwrap()["nav"]);
        let tv = episode_tv(false);
        let host = episode_host(&tv, Out::default());
        cast_episode(&host, "https://cdn.example/e5.mp4", dirty.clone()).unwrap();
        check(&tv.next("media", SOON).unwrap()["nav"]);
        host.handle(&json!({"op": "nav", "receiver": "tv", "nav": dirty}))
            .unwrap();
        check(&tv.next("media_nav", SOON).unwrap()["nav"]);
        for bad in [json!("next"), json!([1]), json!(5), json!(true)] {
            assert!(
                host.handle(&json!({"op": "nav", "receiver": "tv", "nav": bad}))
                    .is_err(),
                "{bad}"
            );
        }
        assert!(tv.next("media_nav", Duration::from_millis(300)).is_none());
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// A TV that once answered media_nav unknown is asked again after a new cast to it, on the open connection or a
    /// new one: the receiver may have been updated meanwhile.
    #[test]
    fn a_new_cast_asks_an_older_tv_again() {
        let tv = episode_tv(true);
        let host = episode_host(&tv, Out::default());
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        host.handle(&json!({"op": "nav", "receiver": "tv", "nav": nav5()}))
            .unwrap();
        assert!(tv.next("media_nav", SOON).is_some());
        std::thread::sleep(Duration::from_millis(300));
        host.handle(&json!({"op": "nav", "receiver": "tv", "nav": null}))
            .unwrap();
        assert!(tv.next("media_nav", Duration::from_millis(300)).is_none());
        // A new cast on the connection open to it.
        cast_episode(&host, "https://cdn.example/e6.mp4", json!({"episode": 6})).unwrap();
        assert_eq!(tv.conns.load(std::sync::atomic::Ordering::SeqCst), 1);
        host.handle(&json!({"op": "nav", "receiver": "tv", "nav": nav5()}))
            .unwrap();
        assert!(tv.next("media_nav", SOON).is_some());
        std::thread::sleep(Duration::from_millis(300));
        // A new connection after a stop.
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
        cast_episode(&host, "https://cdn.example/e7.mp4", json!({"episode": 7})).unwrap();
        assert_eq!(tv.conns.load(std::sync::atomic::Ordering::SeqCst), 2);
        host.handle(&json!({"op": "nav", "receiver": "tv", "nav": nav5()}))
            .unwrap();
        assert!(tv.next("media_nav", SOON).is_some());
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// A media_go to anything but next or prev is not passed to the page and not answered; the next good one is.
    #[test]
    fn a_media_go_elsewhere_is_ignored() {
        assert_eq!(go_to(&json!({"t": "media_go", "to": "next"})), Ok("next"));
        assert_eq!(go_to(&json!({"t": "media_go", "to": "prev"})), Ok("prev"));
        assert_eq!(
            go_to(&json!({"t": "media_go", "to": "up\n"})),
            Err("\"up\\n\"".into())
        );
        assert_eq!(go_to(&json!({"t": "media_go"})), Err("null".into()));
        let tv = episode_tv(false);
        let out = Out::default();
        let mut host = episode_host(&tv, out.clone());
        host.nav_wait = Duration::from_millis(200);
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        for to in [json!("up"), json!(5), Value::Null] {
            tv.say.send(json!({"t": "media_go", "to": to})).unwrap();
        }
        assert!(tv.next("error", Duration::from_millis(600)).is_none());
        assert!(!events(&out).iter().any(|v| v["event"] == "go"));
        tv.say.send(json!({"t": "media_go", "to": "prev"})).unwrap();
        assert_eq!(tv.next("error", SOON).unwrap()["code"], "nav_failed");
        assert_eq!(
            events(&out)
                .into_iter()
                .filter(|v| v["event"] == "go")
                .collect::<Vec<_>>(),
            vec![json!({"event": "go", "receiver": "tv", "to": "prev"})]
        );
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// The nav the TV gets is the shared rule's (PROTOCOL.md 4b): only its fields, numbers that are JSON numbers from 0
    /// to 2^53-1, texts one line of 200 code points with invisible and direction characters as spaces, `by` a plain
    /// name; anything else dropped, a prev or next that is not an object null.
    #[test]
    fn nav_is_cleaned_to_the_shared_rule() {
        let nav = |n: Value| {
            media_message("https://cdn.example/e5.mp4", &json!({"nav": n})).unwrap()["nav"].clone()
        };
        let title = format!("{}😀😀", "a".repeat(199));
        assert_eq!(
            nav(
                json!({"show": "A\u{2028}B\u{200B}C \u{2060} \t D\u{FEFF}", "title": title,
                "season": 1, "episode": -1, "outro_at": "1280", "extra": "x", "by": "KoDik",
                "prev": [1], "next": {"season": 2, "episode": 1, "title": "\u{FEFF} \u{FFF9}", "url": "http://x"}})
            ),
            json!({"show": "A B C D", "title": format!("{}😀", "a".repeat(199)), "season": 1, "by": "kodik",
                "prev": null, "next": {"season": 2, "episode": 1}})
        );
        assert_eq!(
            nav(
                json!({"title": "  ", "season": 9007199254740991u64, "episode": 12.5,
                "outro_at": 9007199254740992u64, "by": "my player", "prev": "x", "next": null})
            ),
            json!({"season": 9007199254740991u64, "episode": 12.5, "prev": null, "next": null})
        );
        assert_eq!(
            nav(json!({"by": "a".repeat(41), "show": {"x": 1}, "season": "2", "title": ["x"]})),
            json!({})
        );
        assert_eq!(nav(json!({"by": "kodik.v2_x-1"}))["by"], "kodik.v2_x-1");
        // The same rule for media_nav.
        let tv = episode_tv(false);
        let host = episode_host(&tv, Out::default());
        cast_episode(&host, "https://cdn.example/e5.mp4", Value::Null).unwrap();
        host.handle(&json!({"op": "nav", "receiver": "tv",
            "nav": {"episode": 5, "extra": [1], "next": {"episode": 6, "x": 1}}}))
            .unwrap();
        assert_eq!(
            tv.next("media_nav", SOON).unwrap()["nav"],
            json!({"episode": 5, "next": {"episode": 6}})
        );
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// A text cut at its limit ends without a space: trimmed again after the cut, the nav's (200) and a failed's (300).
    #[test]
    fn a_cut_text_ends_without_a_space() {
        let m = media_message(
            "https://cdn.example/e5.mp4",
            &json!({"nav": {"title": format!("{} b", "a".repeat(199)), "next": {"title": format!("{}\n\nb", "c".repeat(199))}}}),
        )
        .unwrap();
        assert_eq!(m["nav"]["title"], "a".repeat(199));
        assert_eq!(m["nav"]["next"]["title"], "c".repeat(199));
        let tv = episode_tv(false);
        let host = episode_host(&tv, Out::default());
        cast_episode(&host, "https://cdn.example/e5.mp4", Value::Null).unwrap();
        host.handle(&json!({"op": "nav", "receiver": "tv", "failed": format!("{}\u{202E} y", "x".repeat(299))}))
            .unwrap();
        assert_eq!(tv.next("error", SOON).unwrap()["detail"], "x".repeat(299));
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// A media_go is answered by the other episode only: the same one cast again (another quality, the page's player
    /// reloaded) leaves it waiting, and nav_failed comes when nothing else did.
    #[test]
    fn the_same_episode_cast_again_does_not_answer_a_media_go() {
        let tv = episode_tv(false);
        let out = Out::default();
        let mut host = episode_host(&tv, out.clone());
        host.nav_wait = Duration::from_millis(500);
        let gone = |n: usize| {
            let deadline = std::time::Instant::now() + SOON;
            while events(&out).iter().filter(|v| v["event"] == "go").count() < n {
                assert!(std::time::Instant::now() < deadline, "{:?}", events(&out));
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        cast_episode(&host, "https://cdn.example/e5.mp4", nav5()).unwrap();
        tv.next("media", SOON).unwrap();
        tv.say.send(json!({"t": "media_go", "to": "next"})).unwrap();
        gone(1);
        cast_episode(&host, "https://cdn.example/e5-720.mp4", nav5()).unwrap();
        let e = tv.next("error", SOON).expect("the media_go still waits");
        assert_eq!(e["code"], "nav_failed");
        // The other episode does answer it.
        tv.say.send(json!({"t": "media_go", "to": "next"})).unwrap();
        gone(2);
        cast_episode(&host, "https://cdn.example/e6.mp4", json!({"episode": 6})).unwrap();
        assert!(tv.next("error", Duration::from_millis(900)).is_none());
        host.handle(&json!({"op": "stop", "receiver": "tv"}))
            .unwrap();
    }

    /// A TV without Luch (luchd lists every row): listed by its best way for links, played, driven and stopped there,
    /// its states told as events.
    #[test]
    fn a_tv_without_luch_plays_the_link_too() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (fake, d) = rt.block_on(async {
            let fake = crate::tvs::fake_dlna::FakeRenderer::start(600.0).await;
            let d = crate::tvs::ssdp::describe(&fake.location, None)
                .await
                .unwrap()
                .unwrap();
            (fake, d)
        });
        // The page's video, which the TV fetches itself.
        let video = crate::cast::FileServer::start(
            std::net::Ipv4Addr::LOCALHOST,
            std::net::Ipv4Addr::LOCALHOST,
        )
        .unwrap();
        let dir = std::env::temp_dir().join(format!("luch-host-{}", crate::cast::token()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("v.mp4"), [5u8; 100]).unwrap();
        let url = video.share(&dir.join("v.mp4"), "video/mp4");
        let out = Out::default();
        let found = d.clone();
        let host = Host::new(
            out.clone(),
            ("pc".into(), "PC".into()),
            Vec::new,
            Arc::new(crate::relay::PlainHttp),
        )
        .with_others(move || vec![found.clone()]);
        let list = host.handle(&json!({"op": "receivers"})).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1, "{list}");
        assert_eq!(list[0]["id"], d.id);
        assert_eq!(list[0]["name"], "Living room TV");
        assert_eq!(list[0]["kind"], "dlna");
        assert_eq!(list[0]["media"], true);
        let cast = json!({"op": "cast", "receiver": d.id, "items": [url],
            "options": {"title": "Clip", "via": "direct"}});
        assert_eq!(host.handle(&cast).unwrap(), "media");
        assert_eq!(fake.av.lock().unwrap().uri, url);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while host
            .handle(&json!({"op": "state", "receiver": d.id}))
            .unwrap()["state"]
            != "playing"
        {
            assert!(std::time::Instant::now() < deadline, "never playing");
            std::thread::sleep(Duration::from_millis(100));
        }
        let state = host
            .handle(&json!({"op": "state", "receiver": d.id}))
            .unwrap();
        assert!(state.get("t").is_none(), "{state}");
        assert_eq!(
            host.handle(&json!({"op": "cmd", "receiver": d.id, "cmd": {"do": "pause"}}))
                .unwrap(),
            true
        );
        assert_eq!(
            host.handle(&json!({"op": "stop", "receiver": d.id}))
                .unwrap(),
            true
        );
        assert!(host
            .handle(&json!({"op": "cmd", "receiver": d.id, "cmd": {"do": "play"}}))
            .is_err());
        std::thread::sleep(Duration::from_millis(300));
        let bytes = out.0.lock().unwrap().clone();
        let mut r = io::Cursor::new(bytes);
        let mut events = Vec::new();
        while let Ok(Some(v)) = read_frame(&mut r) {
            // The TV's volume, asked after the list.
            if v["event"] == "levels" {
                continue;
            }
            assert_eq!(v["receiver"], d.id);
            events.push(v["state"]["state"].as_str().unwrap_or("").to_string());
        }
        assert!(events.contains(&"playing".to_string()), "{events:?}");
        assert_eq!(
            events.last().map(String::as_str),
            Some("stopped"),
            "{events:?}"
        );
    }
}
