//! The TV's levels next to its name (PROTOCOL.md 4e): its volume, and its battery when it has one, the same text on
//! every sender ("🔊 35% · 🔋 80%"). A Luch receiver tells them in its welcome (a probe hello asks for it when the
//! menu opens, `query`) and pushes `volume` and `device` after a change; a Cast TV in its receiver status; a DLNA
//! renderer through RenderingControl. luch-linux's `luch_proto::levels` is the same model; luch-parity's
//! `spec/levels.json` holds both, and the Mac's, to the same text.

use std::net::SocketAddr;
use std::time::Duration;

use serde_json::Value;

/// What a sender knows of a TV's levels; `None` is not known (or the TV has no battery).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Levels {
    pub volume: Option<u8>,
    pub muted: bool,
    pub battery: Option<u8>,
    pub charging: bool,
}

/// A battery at this percent or less, off power, is shown as low.
const LOW: u8 = 20;
/// How long a TV has to answer the probe: connecting and its welcome together.
pub const QUERY: Duration = Duration::from_millis(1500);
/// A TV is asked at most once in this long, answered or not.
pub const ASK_GAP: Duration = Duration::from_secs(5);
/// After a failed query the values stay while they are younger than this, and are cleared once older.
pub const STALE: Duration = Duration::from_secs(120);

/// A percent from a JSON number: rounded, halves up, and held to 0..100. Anything else is not a percent.
fn percent(v: &Value) -> Option<u8> {
    let x = v.as_f64()?;
    if !x.is_finite() {
        return None;
    }
    Some((x + 0.5).floor().clamp(0.0, 100.0) as u8)
}

impl Levels {
    /// The volume as `{"level","muted"}` (welcome.volume, a pushed `volume`): each of them that is there and of its
    /// type; a missing or wrong one keeps what was known.
    fn take_volume(&mut self, v: &Value) {
        if let Some(level) = percent(&v["level"]) {
            self.volume = Some(level);
        }
        if let Some(m) = v["muted"].as_bool() {
            self.muted = m;
        }
    }

    /// The device fields (welcome.hw.device, a pushed `device`, `stats`): each one that is there and of its type.
    fn take_device(&mut self, d: &Value) {
        if let Some(b) = percent(&d["battery"]) {
            self.battery = Some(b);
        }
        if let Some(c) = d["charging"].as_bool() {
            self.charging = c;
        }
    }

    /// A Luch receiver's welcome.
    pub fn apply_welcome(&mut self, w: &Value) {
        if w["volume"].is_object() {
            self.take_volume(&w["volume"]);
        }
        if w["hw"]["device"].is_object() {
            self.take_device(&w["hw"]["device"]);
        }
    }

    /// A line the receiver pushed: `volume`, `device` or `stats` (which repeats the device fields when they change).
    /// Anything else changes nothing.
    pub fn apply(&mut self, m: &Value) {
        match m["t"].as_str() {
            Some("volume") => self.take_volume(m),
            Some("device") | Some("stats") => self.take_device(m),
            _ => {}
        }
    }

    /// A Cast `RECEIVER_STATUS`'s status object: `volume.level` is 0..1 there.
    pub fn apply_cast(&mut self, status: &Value) {
        let v = &status["volume"];
        let level = v["level"].as_f64().map(|l| l * 100.0);
        self.take_volume(&serde_json::json!({"level": level, "muted": v["muted"]}));
    }

    /// A DLNA renderer's `CurrentVolume` (GetVolume) and `CurrentMute` (GetMute), as the SOAP answers carry them.
    pub fn apply_dlna(&mut self, volume: Option<&str>, mute: Option<&str>) {
        let level = volume.and_then(|v| v.trim().parse::<f64>().ok());
        let muted = match mute.map(|m| m.trim().to_ascii_lowercase()).as_deref() {
            Some("1") | Some("true") => Some(true),
            Some("0") | Some("false") => Some(false),
            _ => None,
        };
        self.take_volume(&serde_json::json!({"level": level, "muted": muted}));
    }

    /// A query of this TV failed (no connection, or no welcome in time) `heard_ago` after the values were last heard:
    /// young values stay, older ones are cleared and nothing shows until it answers again.
    pub fn query_failed(&mut self, heard_ago: Duration) {
        if heard_ago >= STALE {
            *self = Levels::default();
        }
    }

    /// The text shown next to the TV's name, with 🪫 for a low battery; empty when nothing is known.
    pub fn text(&self) -> String {
        self.text_with(true)
    }

    /// `text`, as this system shows it: Windows 10 has no 🪫.
    pub fn text_here(&self) -> String {
        self.text_with(low_glyph())
    }

    /// The text; without `low_glyph` (a system without 🪫, U+1FAAB) a low battery reads "🔋 15% !". A full
    /// battery (100%) is not shown.
    pub fn text_with(&self, low_glyph: bool) -> String {
        let mut parts = Vec::new();
        if let Some(v) = self.volume {
            parts.push(format!("{} {v}%", if self.muted { "🔇" } else { "🔊" }));
        }
        if let Some(b) = self.battery.filter(|&b| b < 100) {
            parts.push(if self.charging {
                format!("🔌 {b}%")
            } else if b <= LOW && low_glyph {
                format!("🪫 {b}%")
            } else if b <= LOW {
                format!("🔋 {b}% !")
            } else {
                format!("🔋 {b}%")
            });
        }
        parts.join(" · ")
    }

    /// Nothing known. A full battery alone is known but shows nothing: `text` is empty then.
    pub fn is_empty(&self) -> bool {
        self.volume.is_none() && self.battery.is_none()
    }

    /// For the browser host: the text and the values that are known, `{}` when nothing is.
    pub fn to_json(&self) -> Value {
        let mut o = serde_json::Map::new();
        if !self.is_empty() {
            o.insert("text".into(), self.text_here().into());
        }
        if let Some(v) = self.volume {
            o.insert("volume".into(), v.into());
            o.insert("muted".into(), self.muted.into());
        }
        if let Some(b) = self.battery {
            o.insert("battery".into(), b.into());
            o.insert("charging".into(), self.charging.into());
        }
        Value::Object(o)
    }
}

/// A TV's name with its levels after it, as a menu row shows it: "Living room TV   🔊 35% · 🔋 80%"; the name alone
/// when nothing is known.
pub fn with_name(name: &str, levels: &str) -> String {
    if levels.is_empty() {
        name.to_string()
    } else {
        format!("{name}   {levels}")
    }
}

/// This sender's id and name, as its hellos say them.
pub fn me() -> (String, String) {
    #[cfg(windows)]
    {
        (crate::win::sender_id(), crate::win::host_name())
    }
    #[cfg(not(windows))]
    {
        let host = std::env::var("HOSTNAME").unwrap_or_else(|_| "PC".into());
        (format!("luch-win-{host}"), host)
    }
}

/// The levels of the Luch receiver at `addr`, from a probe hello on its plain port (PROTOCOL.md 1b: nothing shows on
/// the TV), within `timeout`; None when it does not answer in time.
pub fn query(addr: SocketAddr, timeout: Duration) -> Option<Levels> {
    let me = me();
    query_as(addr, timeout, (&me.0, &me.1))
}

/// `query`, saying this sender's id and name in the hello.
pub fn query_as(addr: SocketAddr, timeout: Duration, me: (&str, &str)) -> Option<Levels> {
    let w = welcome_of(addr, timeout, me)?;
    let mut l = Levels::default();
    l.apply_welcome(&w);
    Some(l)
}

/// The welcome a probe hello gets from the Luch receiver at `addr`, connecting and the welcome together within
/// `timeout` (not each of them); None when it does not come in time.
pub fn welcome_of(addr: SocketAddr, timeout: Duration, me: (&str, &str)) -> Option<Value> {
    use std::io::{Read, Write};
    let end = std::time::Instant::now() + timeout;
    let left = || {
        end.checked_duration_since(std::time::Instant::now())
            .filter(|d| !d.is_zero())
    };
    // From the LAN address on its network, in either family (PROTOCOL.md 2).
    let local = crate::control::local_for_sock(addr, None);
    let s = crate::addr::connect(addr, local, timeout).ok()?;
    s.set_write_timeout(Some(left()?)).ok()?;
    let mut hello = luch_proto::control::hello(me.0, me.1, &[]);
    hello["probe"] = serde_json::json!(true);
    (&s).write_all(luch_proto::control::line(&hello).as_bytes())
        .ok()?;
    // The welcome's line, read until its newline or the end of the time: a TV that trickles bytes gets no more.
    let mut line = Vec::new();
    let mut buf = [0u8; 4096];
    let complete = loop {
        let Some(t) = left() else { break false };
        s.set_read_timeout(Some(t)).ok()?;
        match (&s).read(&mut buf) {
            Ok(0) | Err(_) => break false,
            Ok(n) => {
                line.extend_from_slice(&buf[..n]);
                if let Some(at) = line.iter().position(|b| *b == b'\n') {
                    line.truncate(at);
                    break true;
                }
                if line.len() > luch_proto::MAX_LINE {
                    break false;
                }
            }
        }
    };
    let _ = s.set_write_timeout(Some(Duration::from_millis(100)));
    let _ = (&s).write_all(luch_proto::control::line(&serde_json::json!({"t": "bye"})).as_bytes());
    if !complete {
        return None;
    }
    let w: Value = serde_json::from_slice(&line).ok()?;
    (w["t"] == "welcome").then_some(w)
}

/// The short query of a Luch receiver, all of it within `timeout`: a TV paired with this PC over TLS (`tls`: its TLS
/// address, this PC's certificate and the TV's pin), so that its welcome says what it shows (PROTOCOL.md 4o); any
/// other on its `plain` address, as `welcome_of`. A TLS answer that is no welcome, or a TLS failure that is not the
/// time running out (another certificate, a TV that asks to pair again), falls back to the plain port in the time
/// left. A plain port's welcome tells the levels, never the show in full, whether this PC is paired with the TV or
/// not: an unpaired sender sees busy or none at most (`Board::asked`). The welcome, and whether its show counts
/// (only over TLS).
pub fn ask_luch(
    plain: SocketAddr,
    tls: Option<(SocketAddr, &crate::pair::Identity, crate::pair::Fingerprint)>,
    timeout: Duration,
    me: (&str, &str),
) -> Option<(Value, bool)> {
    let end = std::time::Instant::now() + timeout;
    if let Some((at, ident, pin)) = tls {
        let mut hello = luch_proto::control::hello(me.0, me.1, &[]);
        hello["probe"] = serde_json::json!(true);
        match crate::control::open_pinned(at, None, ident, pin, &hello, timeout) {
            Ok((wr, _, w)) => {
                let _ = wr.write_line(&serde_json::json!({"t": "bye"}));
                wr.shutdown();
                if w["t"] == "welcome" {
                    return Some((w, true));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => return None,
            Err(_) => {}
        }
    }
    let left = end
        .checked_duration_since(std::time::Instant::now())
        .filter(|d| !d.is_zero())?;
    let w = welcome_of(plain, left, me)?;
    Some((w, false))
}

/// The short query of the Luch receiver at `to` whose TLS port is `tls_port` (0: none) and id `id`: over TLS with its
/// pin when this PC is paired with it (`ask_luch`), else on its plain port. The welcome, and whether its show counts.
pub fn ask_tv(
    to: SocketAddr,
    tls_port: u16,
    id: &str,
    timeout: Duration,
    me: (&str, &str),
) -> Option<(Value, bool)> {
    let dir = crate::pair::config_dir().ok();
    let pin = dir
        .as_deref()
        .filter(|_| tls_port > 0 && !id.is_empty())
        .and_then(|d| crate::pair::pinned_fp(d, id));
    let ident = match (&dir, pin) {
        (Some(d), Some(_)) => crate::pair::Identity::load(d).ok(),
        _ => None,
    };
    let tls = match (&ident, pin) {
        (Some(i), Some(p)) => {
            let mut at = to;
            at.set_port(tls_port);
            Some((at, i, p))
        }
        _ => None,
    };
    ask_luch(to, tls, timeout, me)
}

/// `query` of every one of `addrs` at once (a menu asks all its TVs together), each within `timeout`: the answers in
/// the order asked, None where nothing came.
pub fn query_all(addrs: &[SocketAddr], timeout: Duration) -> Vec<Option<Levels>> {
    let me = me();
    std::thread::scope(|s| {
        let asks: Vec<_> = addrs
            .iter()
            .map(|a| {
                let me = &me;
                s.spawn(move || query_as(*a, timeout, (&me.0, &me.1)))
            })
            .collect();
        asks.into_iter().map(|h| h.join().ok().flatten()).collect()
    })
}

/// What is kept of one TV: its levels, when a line last told or confirmed them, when it was last asked, and whose
/// they are (its id, where known: another TV given the same address later starts from nothing).
#[derive(Default)]
struct Entry {
    levels: Levels,
    /// What it shows (PROTOCOL.md 4o), kept as its levels are.
    show: crate::show::Show,
    heard: Option<std::time::Instant>,
    asked: Option<std::time::Instant>,
    owner: String,
}

/// What this program knows of each TV's levels, shared by the tray, the sessions and the browser host: by key, a Luch
/// receiver's control address ("192.168.1.5:47800"), any other TV's device id ("cast:…", "dlna:…"). Values stay until
/// a newer one comes; a TV that does not answer keeps them for 2 minutes after they were last heard.
#[derive(Default)]
pub struct Board {
    known: std::sync::Mutex<std::collections::HashMap<String, Entry>>,
}

impl Board {
    pub fn get(&self, key: &str) -> Option<Levels> {
        self.known
            .lock()
            .unwrap()
            .get(key)
            .map(|e| e.levels.clone())
    }

    /// The text for `key` as this system shows it, empty when nothing is known.
    pub fn text(&self, key: &str) -> String {
        self.get(key).map(|l| l.text_here()).unwrap_or_default()
    }

    /// What `key` shows (PROTOCOL.md 4o), as far as is known.
    pub fn show(&self, key: &str) -> crate::show::Show {
        self.known
            .lock()
            .unwrap()
            .get(key)
            .map(|e| e.show.clone())
            .unwrap_or_default()
    }

    /// The levels and the line of what `key` shows, as its menu row has them after its name; `own_id` is this PC's
    /// hello id (its own show is "from this device").
    pub fn row_text(&self, key: &str, own_id: &str) -> String {
        crate::show::with_levels(&self.text(key), &self.show(key).text(own_id))
    }

    /// Changes what is known of `key` (a pushed line, a welcome), heard now; true when its text changed.
    pub fn update(&self, key: &str, f: impl FnOnce(&mut Levels)) -> bool {
        self.change(key, |l, _| f(l))
    }

    /// Changes the levels and the show of `key`, heard now; true when either changed.
    fn change(&self, key: &str, f: impl FnOnce(&mut Levels, &mut crate::show::Show)) -> bool {
        let mut k = self.known.lock().unwrap();
        let e = k.entry(key.to_string()).or_default();
        let before = (e.levels.text(), e.show.clone());
        f(&mut e.levels, &mut e.show);
        e.heard = Some(std::time::Instant::now());
        (e.levels.text(), e.show.clone()) != before
    }

    /// A line a connected receiver pushed: its levels (`volume`, `device`, `stats`) and what it shows (`show_state`).
    pub fn heard(&self, key: &str, v: &Value) -> bool {
        self.change(key, |l, s| {
            l.apply(v);
            s.apply(v);
        })
    }

    /// An answer of a Cast or DLNA TV: the values it tells replace those known, the others stay.
    pub fn answer(&self, key: &str, got: &Levels) -> bool {
        self.update(key, |l| {
            if got.volume.is_some() {
                l.volume = got.volume;
                l.muted = got.muted;
            }
            if got.battery.is_some() {
                l.battery = got.battery;
                l.charging = got.charging;
            }
        })
    }

    /// A Luch receiver's welcome (a session's, a probe's): its levels and what it shows; one without `show` (an older
    /// receiver) clears that.
    pub fn welcome(&self, key: &str, w: &Value) -> bool {
        self.change(key, |l, s| {
            l.apply_welcome(w);
            s.apply_welcome(w);
        })
    }

    /// The short query's answer (`ask_luch`): the welcome, and whether what it says of the show counts. When it does
    /// not (the plain port's welcome: a TV this PC is not paired with, or a paired TV whose TLS refused this PC,
    /// which a forgotten pairing or another certificate does), its levels are taken and what it showed is forgotten
    /// (its buttons would go nowhere): it shows as to an unpaired sender, busy or none at most (PROTOCOL.md 4o).
    /// A plain answer that comes while a session to the TV is open (the query was claimed before it opened) takes
    /// only the levels: the session's own welcome and pushes say what it shows.
    pub fn asked(&self, key: &str, w: &Value, show_counts: bool) -> bool {
        let session = key
            .parse::<std::net::SocketAddr>()
            .is_ok_and(|a| connected(a.ip()))
            || crate::show::own_open(key);
        if show_counts {
            self.welcome(key, w)
        } else if session {
            self.update(key, |l| l.apply_welcome(w))
        } else {
            // Taken as an unpaired sender sees it: busy or none at most, so its last show and buttons are not
            // kept.
            let kind = match w["show"]["kind"].as_str() {
                Some(k @ ("busy" | "none")) => k,
                Some(_) => "busy",
                None => "none",
            };
            let only = serde_json::json!({"t": "welcome", "show": {"kind": kind}});
            self.change(key, |l, s| {
                l.apply_welcome(w);
                s.apply_welcome(&only);
            })
        }
    }

    /// This PC's own show on `key` ended here (its session closed): what it showed, when it was this PC's
    /// (`own_id`), is forgotten; the TV's next welcome or push says what it shows now.
    pub fn own_show_ended(&self, key: &str, own_id: &str) {
        let mut k = self.known.lock().unwrap();
        if let Some(e) = k.get_mut(key) {
            if crate::show::is_own(&e.show, own_id) {
                e.show = crate::show::Show::default();
            }
        }
    }

    /// A query of `key` failed: its values and its show stay while young, older ones are cleared. True when its text
    /// changed.
    pub fn failed(&self, key: &str) -> bool {
        let mut k = self.known.lock().unwrap();
        let Some(e) = k.get_mut(key) else {
            return false;
        };
        let before = (e.levels.text(), e.show.clone());
        let ago = e.heard.map(|h| h.elapsed()).unwrap_or(STALE);
        e.levels.query_failed(ago);
        e.show.query_failed(ago);
        (e.levels.text(), e.show.clone()) != before
    }

    /// Whether `key` is asked now (`should_ask`); when it is, it counts as asked from now.
    pub fn claim(&self, key: &str, tls: bool, connected: bool) -> bool {
        let mut k = self.known.lock().unwrap();
        let e = k.entry(key.to_string()).or_default();
        if !should_ask(tls, connected, e.asked.map(|a| a.elapsed())) {
            return false;
        }
        e.asked = Some(std::time::Instant::now());
        true
    }

    /// The TV at `key` is the one with id `id` (from discovery or a welcome): values another TV left at the same
    /// address are dropped.
    pub fn owner(&self, key: &str, id: &str) {
        if id.is_empty() {
            return;
        }
        let mut k = self.known.lock().unwrap();
        let e = k.entry(key.to_string()).or_default();
        if !e.owner.is_empty() && e.owner != id {
            *e = Entry::default();
        }
        e.owner = id.to_string();
    }
}

/// The program's one board.
pub fn board() -> &'static Board {
    static B: std::sync::OnceLock<Board> = std::sync::OnceLock::new();
    B.get_or_init(Board::default)
}

/// The board's key for a Luch receiver at `to` (its control port's address).
pub fn key(to: &SocketAddr) -> String {
    crate::addr::without_zone(*to).to_string()
}

/// Whether the short query asks a TV now (PROTOCOL.md 4e, "Whom it asks"): it speaks the probe (`tls`: its last
/// welcome carried `tls_port`, or its mDNS TXT `tls`; an older one takes a probe for a real hello), this sender is not
/// connected or sending to it (`connected`: the session's own lines keep it current), and it was not asked in the
/// last 5 s (`asked_ago`, None: never).
pub fn should_ask(tls: bool, connected: bool, asked_ago: Option<Duration>) -> bool {
    tls && !connected && asked_ago.is_none_or(|a| a >= ASK_GAP)
}

/// Whether this system draws 🪫 (U+1FAAB, Emoji 14): not Windows 10 (a build before 22000).
pub fn low_glyph() -> bool {
    #[cfg(windows)]
    {
        static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *HAS.get_or_init(|| crate::crash::windows_build() >= 22_000)
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// The TVs this program is connected to now (a session, a command), by address, as many as connections are open:
/// the query leaves them alone.
fn open() -> &'static std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>> {
    static O: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, usize>>,
    > = std::sync::OnceLock::new();
    O.get_or_init(Default::default)
}

/// Whether this program holds a connection to the TV at `ip`.
pub fn connected(ip: std::net::IpAddr) -> bool {
    let ip = crate::addr::canonical(ip);
    open().lock().unwrap().get(&ip).is_some_and(|n| *n > 0)
}

/// A connection to the TV at its address, held as long as this lives (control::Channel keeps one).
#[derive(Debug)]
pub struct Busy(std::net::IpAddr);

impl Busy {
    pub fn new(ip: std::net::IpAddr) -> Busy {
        let ip = crate::addr::canonical(ip);
        *open().lock().unwrap().entry(ip).or_default() += 1;
        Busy(ip)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut o = open().lock().unwrap();
        if let Some(n) = o.get_mut(&self.0) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                o.remove(&self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    /// Every row of luch-parity's spec/levels.json (copied into tests/fixtures).
    #[test]
    fn every_row_of_the_shared_table_reads_the_same() {
        let spec: Value =
            serde_json::from_str(include_str!("../tests/fixtures/levels.json")).unwrap();
        let mut bad = Vec::new();
        for row in spec["rows"].as_array().unwrap() {
            let mut l = Levels::default();
            for step in row["in"].as_array().unwrap() {
                if let Some(w) = step.get("welcome") {
                    l.apply_welcome(w);
                } else if let Some(m) = step.get("msg") {
                    l.apply(m);
                } else if let Some(c) = step.get("cast") {
                    l.apply_cast(c);
                } else if let Some(d) = step.get("dlna") {
                    l.apply_dlna(d["CurrentVolume"].as_str(), d["CurrentMute"].as_str());
                } else if let Some(f) = step.get("failed") {
                    l.query_failed(Duration::from_secs_f64(f["heard_s_ago"].as_f64().unwrap()));
                }
            }
            let text = row["text"].as_str().unwrap();
            if l.text() != text {
                bad.push(format!("{}: {:?} != {:?}", row["name"], l.text(), text));
            }
            // Where the system has no 🪫 (Windows 10).
            let no_low = row["text_no_low"].as_str().unwrap_or(text);
            if l.text_with(false) != no_low {
                bad.push(format!(
                    "{} (no 🪫): {:?} != {:?}",
                    row["name"],
                    l.text_with(false),
                    no_low
                ));
            }
        }
        assert!(bad.is_empty(), "{} bad: {bad:#?}", bad.len());
    }

    /// Whom the short query asks: luch-parity's spec/levels.json, "ask".
    #[test]
    fn every_row_of_the_ask_table_asks_the_same() {
        let spec: Value =
            serde_json::from_str(include_str!("../tests/fixtures/levels.json")).unwrap();
        let mut bad = Vec::new();
        for r in spec["ask"].as_array().unwrap() {
            let ago = r["asked_s_ago"].as_f64().map(Duration::from_secs_f64);
            let got = should_ask(r["tls"] == true, r["connected"] == true, ago);
            if got != r["ask"].as_bool().unwrap() {
                bad.push(format!("{}: {got}", r["name"]));
            }
        }
        assert!(bad.is_empty(), "{} bad: {bad:#?}", bad.len());
    }

    #[test]
    fn a_row_is_the_name_then_its_levels() {
        assert_eq!(
            with_name("Living room TV", "🔊 35% · 🔋 80%"),
            "Living room TV   🔊 35% · 🔋 80%"
        );
        assert_eq!(with_name("Living room TV", ""), "Living room TV");
    }

    #[test]
    fn the_host_gets_the_text_and_the_known_values() {
        let l = Levels {
            volume: Some(35),
            muted: false,
            battery: None,
            charging: true,
        };
        assert_eq!(
            l.to_json(),
            json!({"text": "🔊 35%", "volume": 35, "muted": false})
        );
        assert_eq!(Levels::default().to_json(), json!({}));
    }

    /// A fake receiver: the probe must say it is one, and the welcome's volume and battery are read.
    #[test]
    fn the_query_is_a_probe_and_reads_the_welcome() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut r = BufReader::new(&s);
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let hello: Value = serde_json::from_str(&line).unwrap();
            let w = json!({"t": "welcome", "v": 0, "id": "tv-1", "name": "Living room TV", "probe": true,
                "volume": {"level": 35, "muted": false}, "hw": {"device": {"battery": 80, "charging": false}}});
            (&s).write_all(format!("{w}\n").as_bytes()).unwrap();
            let mut bye = String::new();
            r.read_line(&mut bye).unwrap();
            (hello, bye)
        });
        let got = query(addr, QUERY).unwrap();
        assert_eq!(got.text(), "🔊 35% · 🔋 80%");
        let (hello, bye) = tv.join().unwrap();
        assert_eq!(hello["probe"], true);
        assert_eq!(serde_json::from_str::<Value>(&bye).unwrap()["t"], "bye");
    }

    /// A TV that takes the connection and says nothing: quietly nothing, within the time.
    #[test]
    fn a_silent_tv_times_out_quietly() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let hold = std::thread::spawn(move || {
            let c = l.accept().unwrap();
            std::thread::sleep(Duration::from_millis(600));
            drop(c);
        });
        let t = std::time::Instant::now();
        assert!(query(addr, Duration::from_millis(200)).is_none());
        assert!(t.elapsed() < Duration::from_millis(550));
        hold.join().unwrap();
    }

    #[test]
    fn the_board_keeps_the_last_values_and_says_what_changed() {
        let b = Board::default();
        assert_eq!(b.text("192.168.1.5"), "");
        let got = Levels {
            volume: Some(35),
            muted: false,
            battery: Some(80),
            charging: false,
        };
        assert!(b.answer("192.168.1.5", &got));
        assert!(
            !b.answer("192.168.1.5", &got),
            "the same again changes nothing"
        );
        // A session's push moves the volume; the battery stays.
        assert!(b.update("192.168.1.5", |l| l
            .apply(&json!({"t": "volume", "level": 50, "muted": true}))));
        assert_eq!(b.text("192.168.1.5"), "🔇 50% · 🔋 80%");
        // An answer without a volume (a TV whose amplifier keeps it) leaves the volume known as it was.
        b.answer(
            "192.168.1.5",
            &Levels {
                battery: Some(79),
                ..Default::default()
            },
        );
        assert_eq!(b.text("192.168.1.5"), "🔇 50% · 🔋 79%");
        // Asked at most once in 5 s, never while connected, never without the probe.
        assert!(!b.claim("192.168.1.5", false, false), "older than 0.5");
        assert!(!b.claim("192.168.1.5", true, true), "connected");
        assert!(b.claim("192.168.1.5", true, false));
        assert!(!b.claim("192.168.1.5", true, false), "once in 5 s");
        // A failed query right after it was heard keeps the values.
        assert!(!b.failed("192.168.1.5"));
        assert_eq!(b.text("192.168.1.5"), "🔇 50% · 🔋 79%");
    }

    /// Values older than 2 minutes go with a failed query; another TV at the same address starts from nothing.
    #[test]
    fn the_board_drops_old_and_foreign_values() {
        let b = Board::default();
        b.welcome(
            "10.0.0.2:47800",
            &json!({"t": "welcome", "volume": {"level": 35, "muted": false}}),
        );
        b.owner("10.0.0.2:47800", "tv-a");
        b.known
            .lock()
            .unwrap()
            .get_mut("10.0.0.2:47800")
            .unwrap()
            .heard = std::time::Instant::now().checked_sub(Duration::from_secs(121));
        assert!(b.failed("10.0.0.2:47800"));
        assert_eq!(b.text("10.0.0.2:47800"), "");
        b.welcome(
            "10.0.0.2:47800",
            &json!({"t": "welcome", "volume": {"level": 20, "muted": false}}),
        );
        b.owner("10.0.0.2:47800", "tv-a");
        assert_eq!(b.text("10.0.0.2:47800"), "🔊 20%");
        b.owner("10.0.0.2:47800", "tv-b");
        assert_eq!(b.text("10.0.0.2:47800"), "");
        assert!(
            !b.failed("10.0.0.9:47800"),
            "nothing known, nothing changes"
        );
    }

    /// What the TV shows (PROTOCOL.md 4o) is kept with its levels: from a welcome, a show_state push, and gone with
    /// them after a failed query 2 minutes on; a welcome without a show clears it, a push without one changes nothing.
    #[test]
    fn the_board_keeps_what_the_tv_shows_with_its_levels() {
        let b = Board::default();
        let key = "10.0.0.3:47800";
        let film = json!({"kind": "media", "title": "Film", "state": "playing", "can": ["play", "pause", "stop"],
            "from": {"id": "phone", "name": "Phone"}});
        assert!(b.welcome(
            key,
            &json!({"t": "welcome", "volume": {"level": 35, "muted": false}, "show": film})
        ));
        assert_eq!(b.row_text(key, "pc"), "🔊 35% · ▶ showing Film from Phone");
        assert_eq!(
            b.row_text(key, "phone"),
            "🔊 35% · ▶ showing Film from this device"
        );
        assert!(
            !b.heard(key, &json!({"t": "show_state"})),
            "no show: nothing"
        );
        let mut paused = film.clone();
        paused["state"] = json!("paused");
        assert!(b.heard(key, &json!({"t": "show_state", "show": paused})));
        assert_eq!(b.row_text(key, "pc"), "🔊 35% · ⏸ paused Film from Phone");
        assert_eq!(b.show(key).buttons()[0].label, "Play");
        // Young: a failed query keeps it; older than 2 minutes: gone with the levels.
        assert!(!b.failed(key));
        b.known.lock().unwrap().get_mut(key).unwrap().heard =
            std::time::Instant::now().checked_sub(Duration::from_secs(121));
        assert!(b.failed(key));
        assert_eq!(b.row_text(key, "pc"), "");
        b.welcome(key, &json!({"t": "welcome", "show": {"kind": "busy"}}));
        assert_eq!(b.row_text(key, "pc"), "▶ busy");
        b.welcome(key, &json!({"t": "welcome"}));
        assert_eq!(
            b.row_text(key, "pc"),
            "",
            "an older receiver's welcome clears it"
        );
    }

    /// A paired TV that answers only on its plain port (its TLS refused this PC): its levels are taken, and what it
    /// showed is forgotten, not kept for ever with buttons that go nowhere; it shows as to an unpaired sender, busy at
    /// most, whatever more its plain port says.
    #[test]
    fn a_paired_tv_heard_only_on_its_plain_port_shows_busy_at_most() {
        let b = Board::default();
        let key = "10.0.0.4:47800";
        b.welcome(
            key,
            &json!({"t": "welcome", "show": {"kind": "media", "title": "Film", "can": ["stop"]}}),
        );
        assert!(!b.show(key).buttons().is_empty());
        assert!(b.asked(
            key,
            &json!({"t": "welcome", "volume": {"level": 40, "muted": false}, "show": {"kind": "busy"}}),
            false
        ));
        assert_eq!(b.row_text(key, "pc"), "🔊 40% · ▶ busy");
        assert!(b.show(key).buttons().is_empty());
        b.asked(
            key,
            &json!({"t": "welcome", "show": {"kind": "media", "title": "Film", "can": ["stop"]}}),
            false,
        );
        assert_eq!(b.row_text(key, "pc"), "🔊 40% · ▶ busy");
        assert!(b.show(key).buttons().is_empty());
    }

    /// This PC's own show is forgotten when its session ends here; another's stays.
    #[test]
    fn its_own_show_goes_with_its_session() {
        let b = Board::default();
        let mine =
            json!({"t": "welcome", "show": {"kind": "mirror", "from": {"id": "pc", "name": "PC"}}});
        b.welcome("a", &mine);
        b.own_show_ended("a", "other");
        assert_eq!(b.row_text("a", "other"), "▶ showing screen from PC");
        b.own_show_ended("a", "pc");
        assert_eq!(b.row_text("a", "pc"), "");
    }

    /// A paired TV is asked over TLS with its pin: a probe (nothing shown on the TV, nothing to pair), and its welcome
    /// says what it shows.
    #[test]
    fn a_paired_tv_is_asked_over_tls_and_tells_its_show() {
        let dir = std::env::temp_dir().join(format!("luch-ask-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let me = crate::pair::Identity::load(&dir).unwrap();
        let (at, pin, tv) = crate::show::tests::tls_tv(|hello, next, say| {
            say(
                json!({"t": "welcome", "v": 1, "volume": {"level": 35, "muted": false},
                "show": {"kind": "media", "from": {"id": "x", "name": "Phone"}, "title": "Film",
                "state": "paused", "can": ["play"]}}),
            );
            (hello, next())
        });
        // Its plain port is never asked: nothing listens there.
        let plain: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let (w, counts) =
            ask_luch(plain, Some((at, &me, pin)), QUERY, ("s", "Windows PC")).unwrap();
        assert!(counts);
        let b = Board::default();
        b.asked("tv", &w, counts);
        assert_eq!(b.row_text("tv", "s"), "🔊 35% · ⏸ paused Film from Phone");
        let (hello, bye) = tv.join().unwrap().unwrap();
        assert_eq!(
            (hello["v"].as_u64(), hello["probe"].as_bool()),
            (Some(1), Some(true))
        );
        assert!(hello.get("pair").is_none(), "pinned: nothing to pair");
        assert_eq!(bye.unwrap()["t"], "bye");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A paired TV whose TLS port shows another certificate is still asked on its plain port, within the one
    /// deadline: its levels count, the show it tells an unpaired sender does not. Unpaired: the plain port, whose
    /// show does not count either.
    #[test]
    fn a_failed_tls_query_falls_back_to_the_plain_port_for_the_levels() {
        let dir = std::env::temp_dir().join(format!("luch-fallback-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let me = crate::pair::Identity::load(&dir).unwrap();
        let (tls_at, _, tv) = crate::show::tests::tls_tv(|_, _, _| ());
        let plain_tv = |w: Value| {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let at = l.local_addr().unwrap();
            let h = std::thread::spawn(move || {
                let (s, _) = l.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&s).read_line(&mut line).unwrap();
                (&s).write_all(format!("{w}\n").as_bytes()).unwrap();
                serde_json::from_str::<Value>(&line).unwrap()
            });
            (at, h)
        };
        let (plain, h) = plain_tv(
            json!({"t": "welcome", "v": 0, "volume": {"level": 35, "muted": false},
            "show": {"kind": "busy"}}),
        );
        let t = std::time::Instant::now();
        let (w, counts) = ask_luch(
            plain,
            Some((tls_at, &me, [7; 32])),
            QUERY,
            ("s", "Windows PC"),
        )
        .unwrap();
        assert!(t.elapsed() < QUERY);
        assert_eq!((w["volume"]["level"].as_u64(), counts), (Some(35), false));
        assert_eq!(h.join().unwrap()["probe"], true);
        assert!(tv.join().unwrap().is_none());
        // Unpaired: the plain port, whose show does not count either (an unpaired sender sees busy or none at most).
        let (plain, h) = plain_tv(json!({"t": "welcome", "v": 0, "show": {"kind": "busy"}}));
        let (_, counts) = ask_luch(plain, None, QUERY, ("s", "Windows PC")).unwrap();
        assert!(!counts);
        h.join().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An unpaired TV asked on its plain port that says more of its show than it should (PROTOCOL.md 4o: to an
    /// unpaired sender only busy or none) is shown busy: no title, no sender, no buttons. None stays none.
    #[test]
    fn an_unpaired_tvs_plain_welcome_shows_busy_at_most() {
        let plain_tv = |w: Value| {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            let at = l.local_addr().unwrap();
            let h = std::thread::spawn(move || {
                let (s, _) = l.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&s).read_line(&mut line).unwrap();
                (&s).write_all(format!("{w}\n").as_bytes()).unwrap();
            });
            (at, h)
        };
        let (plain, h) = plain_tv(
            json!({"t": "welcome", "v": 0, "volume": {"level": 20, "muted": false},
            "show": {"kind": "media", "from": {"id": "x", "name": "Phone"}, "title": "Film",
            "state": "playing", "can": ["pause", "stop"]}}),
        );
        let (w, counts) = ask_luch(plain, None, QUERY, ("s", "Windows PC")).unwrap();
        h.join().unwrap();
        let b = Board::default();
        b.asked("tv", &w, counts);
        assert_eq!(b.row_text("tv", "s"), "🔊 20% · ▶ busy");
        assert!(b.show("tv").buttons().is_empty());
        let (plain, h) = plain_tv(json!({"t": "welcome", "v": 0, "show": {"kind": "none"}}));
        let (w, counts) = ask_luch(plain, None, QUERY, ("s", "Windows PC")).unwrap();
        h.join().unwrap();
        b.asked("tv", &w, counts);
        assert_eq!(b.row_text("tv", "s"), "🔊 20%");
    }

    /// A short query's plain answer that comes while a session to the TV is open (asked before it opened) leaves the
    /// session's show alone: only its levels are taken. Once the TV is no longer connected, it is taken as busy.
    #[test]
    fn a_late_plain_answer_leaves_a_connected_tvs_show_alone() {
        let b = Board::default();
        let key = "10.66.0.1:47800";
        let ip: std::net::IpAddr = "10.66.0.1".parse().unwrap();
        b.welcome(
            key,
            &json!({"t": "welcome", "show": {"kind": "media", "from": {"id": "x", "name": "Phone"},
                "title": "Film", "can": ["stop"]}}),
        );
        let plain = json!({"t": "welcome", "volume": {"level": 15, "muted": false}, "show": {"kind": "busy"}});
        let session = Busy::new(ip);
        b.asked(key, &plain, false);
        assert_eq!(b.row_text(key, "s"), "🔊 15% · ▶ showing Film from Phone");
        assert_eq!(b.show(key).buttons().len(), 1);
        drop(session);
        b.asked(key, &plain, false);
        assert_eq!(b.row_text(key, "s"), "🔊 15% · ▶ busy");
    }

    #[test]
    fn a_connection_marks_its_tv_while_it_lasts() {
        let ip: std::net::IpAddr = "10.9.9.9".parse().unwrap();
        assert!(!connected(ip));
        let a = Busy::new(ip);
        let b = Busy::new(ip);
        drop(a);
        assert!(connected(ip));
        drop(b);
        assert!(!connected(ip));
    }

    /// 1.5 s in all: a TV that sends its welcome a byte at a time, slower than that, is given up on in time.
    #[test]
    fn the_query_takes_its_time_in_all_not_per_read() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            for b in br#"{"t":"welcome","volume":{"level":35}}"# {
                if (&s).write_all(&[*b]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let t = std::time::Instant::now();
        assert!(query(addr, Duration::from_millis(500)).is_none());
        assert!(
            t.elapsed() < Duration::from_millis(800),
            "{:?}",
            t.elapsed()
        );
        tv.join().unwrap();
    }

    #[test]
    fn a_low_battery_reads_without_the_glyph_where_there_is_none() {
        let l = Levels {
            battery: Some(15),
            ..Default::default()
        };
        assert_eq!(l.text(), "🪫 15%");
        assert_eq!(l.text_with(false), "🔋 15% !");
    }

    /// luch-parity's "query": receivers asked all at once; the silent one gives nothing, quietly, and all of them
    /// together take less than one silent TV twice.
    #[test]
    fn a_menu_asks_its_tvs_at_once_and_a_silent_one_says_nothing() {
        let spec: Value =
            serde_json::from_str(include_str!("../tests/fixtures/levels.json")).unwrap();
        let rows = spec["query"].as_array().unwrap();
        let mut addrs = Vec::new();
        let mut holds = Vec::new();
        for r in rows {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            addrs.push(l.local_addr().unwrap());
            let (w, silent) = (r["welcome"].clone(), r["silent"] == true);
            holds.push(std::thread::spawn(move || {
                let (s, _) = l.accept().unwrap();
                let mut line = String::new();
                BufReader::new(&s).read_line(&mut line).unwrap();
                let hello: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(hello["probe"], true);
                if silent {
                    std::thread::sleep(Duration::from_millis(2000));
                } else {
                    (&s).write_all(format!("{w}\n").as_bytes()).unwrap();
                }
            }));
        }
        let t = std::time::Instant::now();
        let got = query_all(&addrs, QUERY);
        let took = t.elapsed().as_secs_f64();
        for (r, g) in rows.iter().zip(&got) {
            let text = g.as_ref().map(|l| l.text()).unwrap_or_default();
            assert_eq!(text, r["text"].as_str().unwrap(), "{}", r["name"]);
        }
        assert!(took < spec["within_s"].as_f64().unwrap(), "took {took} s");
        for h in holds {
            h.join().unwrap();
        }
    }
}
