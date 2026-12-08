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
//! Each row of "receivers" carries "levels" too: {"text":"🔊 35% · 🔋 80%","volume","muted","battery","charging"},
//! the fields only when known, {} when nothing is (PROTOCOL.md 4e; the same as the Mac's and luchctl's hosts).
//! Out, unasked: {"event":"state","receiver":R,"state":{...}} for every media_state, {"state":"stopped"} at the end.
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
    luch: Vec<(String, std::net::SocketAddrV4)>,
    others: Vec<(String, crate::tvs::Device)>,
) {
    let since = std::time::Instant::now();
    let board = crate::levels::board();
    let tell = |id: &str, key: &str, changed: bool| {
        if changed && since.elapsed() < LEVELS_FOR {
            let tv = json!({"id": id, "levels": levels_json(key)});
            let _ = write_frame(
                &mut *out.lock().unwrap(),
                &json!({"event": "levels", "tvs": [tv]}),
            );
        }
    };
    std::thread::scope(|s| {
        for (id, to) in &luch {
            let (me, tell) = (&me, &tell);
            s.spawn(move || {
                let key = crate::levels::key(to);
                let changed = match crate::levels::welcome_of(
                    (*to).into(),
                    crate::levels::QUERY,
                    (&me.0, &me.1),
                ) {
                    Some(w) => board.welcome(&key, &w),
                    None => board.failed(&key),
                };
                tell(id, &key, changed);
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

/// What the board knows of `key`, for a row: `{"text", "volume", "muted", "battery", "charging"}`, the fields known.
fn levels_json(key: &str) -> Value {
    crate::levels::board()
        .get(key)
        .unwrap_or_default()
        .to_json()
}

/// A Luch row's levels: its probe's welcome, kept on the board (a session's pushes keep it current there).
fn luch_levels(t: &Target, w: &Value) -> Value {
    let key = crate::levels::key(&t.to);
    crate::levels::board().owner(&key, &t.id);
    if w["t"] == "welcome" {
        crate::levels::board().welcome(&key, w);
    }
    levels_json(&key)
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
    Ok(msg)
}

struct Session {
    wr: Stream,
    state: Value,
    /// Ended from here: the reader says nothing more.
    stopped: bool,
    /// What passes the links on (`via: sender`); it stops with the session.
    _relay: Option<crate::relay::Relay>,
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
    /// Who types the code of a TV not paired yet (Windows: a window); nobody by default, and such a TV is not cast to.
    pairing: Box<dyn Fn() -> Box<dyn PairUi> + Send + Sync>,
    /// The TVs without Luch on the network (tvs/): Google Cast, AirPlay, DLNA; none by default.
    others: Arc<dyn Fn() -> Vec<crate::tvs::Device> + Send + Sync>,
    /// Each such row by its id, as last listed: the way its links take.
    known_others: Mutex<HashMap<String, crate::tvs::Device>>,
    /// What plays on them, made with the first cast to one.
    player: std::sync::OnceLock<Result<crate::tvs::media::Player, String>>,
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
            pairing: Box::new(|| Box::new(crate::control::Nobody)),
            others: Arc::new(Vec::new),
            known_others: Mutex::new(HashMap::new()),
            player: std::sync::OnceLock::new(),
        }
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
        let luch: Vec<(String, std::net::SocketAddrV4)> = luch
            .into_iter()
            .filter(|t| {
                let busy = self.sessions.lock().unwrap().contains_key(&t.id)
                    || crate::levels::connected((*t.to.ip()).into());
                board.claim(&crate::levels::key(&t.to), t.tls_port > 0, busy)
            })
            .map(|t| (t.id, t.to))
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
        std::thread::spawn(move || ask_levels(out, me, luch, others));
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
        ui: impl Fn() -> Box<dyn PairUi> + Send + Sync + 'static,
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
                                "levels": luch_levels(t, &w)})
                        })
                        .collect();
                    for (id, d) in others.join().unwrap_or_default() {
                        rows.push(json!({"id": id, "name": d.name, "model": d.model,
                            "connected": self.playing_other(&id).is_some(), "mirroring": false,
                            "media": true, "kind": d.kind.as_str(), "media_types": Value::Null,
                            "levels": levels_json(&id)}));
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
                    .map(|t| json!({"id": t.id, "levels": levels_json(&crate::levels::key(&t.to))}))
                    .chain(
                        others
                            .iter()
                            .map(|id| json!({"id": id, "levels": levels_json(id)})),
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
                self.session_writer(req)?
                    .write_line(&m)
                    .map_err(|e| e.to_string())?;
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
            "stop" => {
                let id = req["receiver"].as_str().ok_or("no receiver")?;
                if let Some(p) = self.playing_other(id) {
                    p.stop(id);
                    return Ok(json!(true));
                }
                if let Some(mut s) = self.sessions.lock().unwrap().remove(id) {
                    s.stopped = true;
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
        // A new cast to the same TV replaces the one playing: the old connection goes.
        if let Some(old) = self.sessions.lock().unwrap().remove(&id) {
            let _ = old.wr.write_line(&json!({"t": "bye"}));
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
            let r = crate::cast::shown_as(&mut ch, &msg, "app_opened", &mut |_| {});
            let _ = ch.send(&json!({"t": "bye"}));
            return r.map(|_| json!("app"));
        }
        let (msg, relay) = if let Some(fetch) = relay {
            let me = ch.local_ip().map_err(|e| e.to_string())?;
            let r = crate::relay::Relay::start(me, *target.to.ip(), fetch)
                .map_err(|e| format!("passing the link on: {e}"))?;
            (crate::relay::relayed(&msg, &r), Some(r))
        } else {
            (msg, None)
        };
        crate::cast::shown(&mut ch, &msg, &mut |_| {})?;
        let wr = ch.writer();
        self.sessions.lock().unwrap().insert(
            id.clone(),
            Session {
                wr: wr.clone(),
                state: json!({}),
                stopped: false,
                _relay: relay,
            },
        );
        let (out, sessions) = (self.out.clone(), self.sessions.clone());
        std::thread::spawn(move || {
            loop {
                let line = ch.recv(Duration::from_secs(40));
                let mine =
                    |s: &HashMap<String, Session>| s.get(&id).is_some_and(|x| x.wr.same(&wr));
                match line {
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
                    Ok(Some(v)) if v["t"] != "stop" && v["t"] != "bye" => {}
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                        if !mine(&sessions.lock().unwrap()) {
                            return;
                        }
                    }
                    _ => {
                        // Stopped on the TV (Back, the end, another show) or the TV gone.
                        let mut s = sessions.lock().unwrap();
                        if mine(&s) {
                            s.remove(&id);
                            drop(s);
                            let _ = Self::say(
                                &out,
                                &json!({"event": "state", "receiver": id, "state": {"state": "stopped"}}),
                            );
                        }
                        return;
                    }
                }
            }
        });
        Ok(json!("media"))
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
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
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
        let cast = json!({"op": "cast", "receiver": "tv", "items": ["https://office.test/v/clip.mp4"],
            "options": {"title": "Office", "via": "browser", "headers": {"Referer": "https://office.test/watch"}}});
        assert_eq!(host.handle(&cast).unwrap(), "media");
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
            while let Ok(Some(v)) = read_frame(&mut r) {
                if v["t"] == "fetch" {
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
