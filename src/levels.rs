//! The TV's levels next to its name (PROTOCOL.md 4e): its volume, and its battery when it has one, the same text on
//! every sender ("🔊 35% · 🔋 80%"). A Luch receiver tells them in its welcome (a probe hello asks for it when the
//! menu opens, `query`) and pushes `volume` and `device` after a change; a Cast TV in its receiver status; a DLNA
//! renderer through RenderingControl. luch-linux's `luch_proto::levels` is the same model; luch-parity's
//! `spec/levels.json` holds both, and the Mac's, to the same text.

use std::net::{SocketAddr, SocketAddrV4};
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
/// How long a TV has to answer the probe.
pub const QUERY: Duration = Duration::from_millis(1500);

/// A percent from a JSON number: rounded, halves up, and held to 0..100. Anything else is not a percent.
fn percent(v: &Value) -> Option<u8> {
    let x = v.as_f64()?;
    if !x.is_finite() {
        return None;
    }
    Some((x + 0.5).floor().clamp(0.0, 100.0) as u8)
}

impl Levels {
    /// The volume as `{"level","muted"}` (welcome.volume, a pushed `volume`): a level that is not a number leaves the
    /// volume unknown.
    fn take_volume(&mut self, v: &Value) {
        if let Some(level) = percent(&v["level"]) {
            self.volume = Some(level);
            self.muted = v["muted"].as_bool().unwrap_or(false);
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
        if let Some(level) = v["level"].as_f64() {
            self.take_volume(&serde_json::json!({"level": level * 100.0, "muted": v["muted"]}));
        }
    }

    /// A DLNA renderer's `CurrentVolume` (GetVolume) and `CurrentMute` (GetMute), as the SOAP answers carry them.
    pub fn apply_dlna(&mut self, volume: Option<&str>, mute: Option<&str>) {
        let Some(level) = volume.and_then(|v| v.trim().parse::<f64>().ok()) else {
            return;
        };
        let muted = matches!(
            mute.map(str::trim),
            Some("1") | Some("true") | Some("True") | Some("TRUE")
        );
        self.take_volume(&serde_json::json!({"level": level, "muted": muted}));
    }

    /// The text shown next to the TV's name; empty when nothing is known.
    pub fn text(&self) -> String {
        let mut parts = Vec::new();
        if let Some(v) = self.volume {
            parts.push(format!("{} {v}%", if self.muted { "🔇" } else { "🔊" }));
        }
        if let Some(b) = self.battery {
            let icon = if self.charging {
                "🔌"
            } else if b <= LOW {
                "🪫"
            } else {
                "🔋"
            };
            parts.push(format!("{icon} {b}%"));
        }
        parts.join(" · ")
    }

    /// Nothing known: no text to show.
    pub fn is_empty(&self) -> bool {
        self.volume.is_none() && self.battery.is_none()
    }

    /// For the browser host: the text and the values that are known, `{}` when nothing is.
    pub fn to_json(&self) -> Value {
        let mut o = serde_json::Map::new();
        if !self.is_empty() {
            o.insert("text".into(), self.text().into());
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

/// The levels of the Luch receiver at `addr`, from a probe hello on its plain port (PROTOCOL.md 1b: nothing shows on
/// the TV), within `timeout`; None when it does not answer in time.
pub fn query(addr: SocketAddr, timeout: Duration) -> Option<Levels> {
    query_as(addr, timeout, ("luch-win", "Windows PC"))
}

/// `query`, saying this sender's id and name in the hello.
pub fn query_as(addr: SocketAddr, timeout: Duration, me: (&str, &str)) -> Option<Levels> {
    use std::io::{BufRead, BufReader, Read, Write};
    let SocketAddr::V4(to) = addr else {
        return None;
    };
    let to: SocketAddrV4 = to;
    let s = std::net::TcpStream::connect_timeout(&to.into(), timeout).ok()?;
    s.set_read_timeout(Some(timeout)).ok()?;
    s.set_write_timeout(Some(timeout)).ok()?;
    let mut hello = luch_proto::control::hello(me.0, me.1, &[]);
    hello["probe"] = serde_json::json!(true);
    (&s).write_all(luch_proto::control::line(&hello).as_bytes())
        .ok()?;
    let mut line = String::new();
    let n = BufReader::new((&s).take(luch_proto::MAX_LINE as u64))
        .read_line(&mut line)
        .ok()?;
    let _ = (&s).write_all(luch_proto::control::line(&serde_json::json!({"t": "bye"})).as_bytes());
    if n == 0 {
        return None;
    }
    let w: Value = serde_json::from_str(&line).ok()?;
    if w["t"] != "welcome" {
        return None;
    }
    let mut l = Levels::default();
    l.apply_welcome(&w);
    Some(l)
}

/// `query` of every one of `addrs` at once (a menu asks all its TVs together), each within `timeout`: the answers in
/// the order asked, None where nothing came.
pub fn query_all(addrs: &[SocketAddr], timeout: Duration) -> Vec<Option<Levels>> {
    std::thread::scope(|s| {
        let asks: Vec<_> = addrs
            .iter()
            .map(|a| s.spawn(move || query(*a, timeout)))
            .collect();
        asks.into_iter().map(|h| h.join().ok().flatten()).collect()
    })
}

/// What this program knows of each TV's levels, shared by the tray, the sessions and the browser host: by key, a Luch
/// receiver's control address ("192.168.1.5:47800"), any other TV's device id ("cast:…", "dlna:…"). Values stay until a newer one
/// comes: a TV that does not answer keeps its last.
#[derive(Default)]
pub struct Board {
    known: std::sync::Mutex<std::collections::HashMap<String, Levels>>,
    asked: std::sync::Mutex<Option<std::time::Instant>>,
}

impl Board {
    pub fn get(&self, key: &str) -> Option<Levels> {
        self.known.lock().unwrap().get(key).cloned()
    }

    /// The text for `key`, empty when nothing is known.
    pub fn text(&self, key: &str) -> String {
        self.get(key).map(|l| l.text()).unwrap_or_default()
    }

    /// Changes what is known of `key` (a pushed line, a welcome); true when its text changed.
    pub fn update(&self, key: &str, f: impl FnOnce(&mut Levels)) -> bool {
        let mut k = self.known.lock().unwrap();
        let l = k.entry(key.to_string()).or_default();
        let before = l.text();
        f(l);
        l.text() != before
    }

    /// An answer to a query: what it tells replaces what was known of those fields.
    pub fn answer(&self, key: &str, got: &Levels) -> bool {
        self.update(key, |l| {
            if got.volume.is_some() {
                l.volume = got.volume;
                l.muted = got.muted;
            }
            if got.battery.is_some() {
                l.battery = got.battery;
            }
            l.charging = got.charging;
        })
    }

    /// Whether a new round of queries may start: at most one every `gap` (hovering over the tray icon sends many
    /// mouse moves).
    pub fn may_ask(&self, gap: Duration) -> bool {
        let mut a = self.asked.lock().unwrap();
        let now = std::time::Instant::now();
        if a.is_some_and(|t| now.duration_since(t) < gap) {
            return false;
        }
        *a = Some(now);
        true
    }
}

/// The program's one board.
pub fn board() -> &'static Board {
    static B: std::sync::OnceLock<Board> = std::sync::OnceLock::new();
    B.get_or_init(Board::default)
}

/// The board's key for a Luch receiver at `to` (its control port's address).
pub fn key(to: &SocketAddrV4) -> String {
    to.to_string()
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
                }
            }
            if l.text() != row["text"].as_str().unwrap() {
                bad.push(format!(
                    "{}: {:?} != {:?}",
                    row["name"],
                    l.text(),
                    row["text"]
                ));
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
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
        assert!(b.may_ask(Duration::from_secs(3)));
        assert!(
            !b.may_ask(Duration::from_secs(3)),
            "one round of queries at a time"
        );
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
