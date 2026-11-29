//! The TV's own log (PROTOCOL.md 6a), as luchd's problem.rs asks for it: a connection that wants nothing but the log
//! and the reports (nothing shows on the TV), `{"t":"logs"}`, the gzip slices joined and unpacked, and the text kept in
//! %APPDATA%\\Luch\\reports as a file the person reads and sends on as they choose. Unlike a crash report the log
//! has addresses and names in it: they are replaced with stand-ins (luchd's redaction, the same stand-ins each time
//! within a file) unless the person keeps them. Only a paired TV hands it over (TLS); nothing is asked of another.

use std::collections::HashMap;
use std::io::{self, Read};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};

/// As much as luchd asks each receiver for.
const LOG_KB: u64 = 1024;
/// How long a receiver has to hand its log over.
const WAIT: Duration = Duration::from_secs(10);
/// A receiver's log unpacked is cut here: a slice that unpacks endlessly fills no memory.
const MAX_TEXT: u64 = 8 * 1024 * 1024;
/// About 1 MB of gzip comes in some 30 slices of 48 KB of base64; more is not a log.
const MAX_PARTS: u64 = 512;

/// Words that may be a name but are also what Luch's own lines say: never replaced.
const COMMON: [&str; 12] = [
    "linux",
    "localhost",
    "luch",
    "luchd",
    "receiver",
    "computer",
    "user",
    "root",
    "android",
    "unknown",
    "none",
    "home",
];

/// Replaces addresses and names with stand-ins, the same one each time within a report: IPv4 → 192.0.2.N (then the
/// other documentation blocks), IPv6 → 2001:db8::N, MAC → 02:00:00:00:00:NN, the computer's name → "Computer", a
/// receiver's → "Receiver N", the login name → "user", the home directory → "~". Loopback, multicast and the like
/// stay: they say nothing about anyone. Off, nothing is changed.
pub struct Redact {
    on: bool,
    /// What → its stand-in, longest first (a name inside a longer one does not cut it).
    names: Vec<(String, String)>,
    home: Option<String>,
    receivers: HashMap<String, String>,
    v4: HashMap<Ipv4Addr, String>,
    v6: HashMap<Ipv6Addr, String>,
    macs: HashMap<String, String>,
}

impl Redact {
    pub fn new(on: bool) -> Redact {
        Redact {
            on,
            names: Vec::new(),
            home: None,
            receivers: HashMap::new(),
            v4: HashMap::new(),
            v6: HashMap::new(),
            macs: HashMap::new(),
        }
    }

    pub fn computer(&mut self, host: &str, sender_id: &str) {
        self.name(host, "Computer");
        self.name(sender_id, "computer-id");
    }

    pub fn login(&mut self, user: &str, home: &str) {
        let home = home.trim_end_matches('/');
        if home.len() > 1 {
            self.home = Some(home.to_string());
        }
        self.name(user, "user");
    }

    /// A receiver's label, "Receiver N" for every name it goes by (discovery, its welcome) and its id; its name when
    /// names are kept.
    pub fn receiver(&mut self, id: &str, names: &[&str]) -> String {
        if !self.on {
            let name = names.iter().find(|n| !n.trim().is_empty()).unwrap_or(&id);
            return name.to_string();
        }
        if let Some(l) = self.receivers.get(id) {
            return l.clone();
        }
        let n = self.receivers.len() + 1;
        let label = format!("Receiver {n}");
        for name in names {
            self.name(name, &label);
        }
        self.name(id, &format!("receiver-{n}-id"));
        self.receivers.insert(id.to_string(), label.clone());
        label
    }

    fn name(&mut self, what: &str, label: &str) {
        let w = what.trim();
        if w.chars().count() < 3
            || COMMON.contains(&w.to_lowercase().as_str())
            || self.names.iter().any(|(n, _)| n.eq_ignore_ascii_case(w))
        {
            return;
        }
        self.names.push((w.to_string(), label.to_string()));
        self.names.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));
    }

    pub fn text(&mut self, s: &str) -> String {
        if !self.on {
            return s.to_string();
        }
        let mut out = match &self.home {
            Some(h) => s.replace(h.as_str(), "~"),
            None => s.to_string(),
        };
        for (w, label) in &self.names {
            out = replace_word(&out, w, label);
        }
        let out = runs(
            &out,
            |c| c.is_ascii_hexdigit() || c == ':' || c == '-',
            |r| self.mac(r),
        );
        let out = runs(&out, |c| c.is_ascii_digit() || c == '.', |r| self.ipv4(r));
        runs(
            &out,
            |c| c.is_ascii_hexdigit() || c == ':' || c == '.',
            |r| self.ipv6(r),
        )
    }

    fn mac(&mut self, run: &str) -> Option<String> {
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
        if !shaped {
            return None;
        }
        let key = core.to_ascii_lowercase().replace('-', ":");
        if key == "00:00:00:00:00:00"
            || key == "ff:ff:ff:ff:ff:ff"
            || key.starts_with("02:00:00:00:")
        {
            return None;
        }
        let n = self.macs.len() + 1;
        let stand_in = self
            .macs
            .entry(key)
            .or_insert_with(|| format!("02:00:00:00:{:02x}:{:02x}", n >> 8, n & 0xff));
        Some(format!("{stand_in}{}", &run[core.len()..]))
    }

    fn ipv4(&mut self, run: &str) -> Option<String> {
        let core = run.trim_end_matches('.');
        let ip: Ipv4Addr = core.parse().ok()?;
        let o = ip.octets();
        let documentation = matches!(o, [192, 0, 2, _] | [198, 51, 100, _] | [203, 0, 113, _]);
        if ip.is_loopback() || ip.is_multicast() || ip.is_broadcast() || o[0] == 0 || documentation
        {
            return None;
        }
        let n = self.v4.len() + 1;
        let stand_in = self.v4.entry(ip).or_insert_with(|| match n {
            1..=254 => format!("192.0.2.{n}"),
            255..=508 => format!("198.51.100.{}", n - 254),
            _ => format!("203.0.113.{}", (n - 509) % 254 + 1),
        });
        Some(format!("{stand_in}{}", &run[core.len()..]))
    }

    fn ipv6(&mut self, run: &str) -> Option<String> {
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
        let documentation = ip.segments()[..2] == [0x2001, 0xdb8];
        if ip.is_loopback() || ip.is_unspecified() || ip.is_multicast() || documentation {
            return None;
        }
        let n = self.v6.len() + 1;
        let stand_in = self
            .v6
            .entry(ip)
            .or_insert_with(|| format!("2001:db8::{n:x}"));
        Some(format!("{stand_in}{}", &run[core.len()..]))
    }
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
fn runs(
    s: &str,
    in_run: impl Fn(char) -> bool,
    mut f: impl FnMut(&str) -> Option<String>,
) -> String {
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

/// What a sender asks a receiver for.
pub fn request() -> Value {
    json!({"t": "logs", "max_kb": LOG_KB})
}

/// Whether the receiver hands its log over (`"logs"` in its modes; an older Luch does not).
pub fn hands_over(welcome: &Value) -> bool {
    welcome["modes"]
        .as_array()
        .is_some_and(|m| m.iter().any(|x| x == "logs"))
}

/// A receiver's log as it comes: `logs` lines, each a slice of one gzip, joined and unpacked once all are in. `part`
/// counts from 0; one counting from 1 is taken too.
#[derive(Default)]
pub struct Slices {
    parts: Vec<Option<Vec<u8>>>,
}

impl Slices {
    /// Takes one message: the log once it is whole, or why there is none (an `error` for `logs`, a bad slice).
    pub fn take(&mut self, v: &Value) -> Option<Result<String, String>> {
        if v["t"] == "error" && v["for"] == "logs" {
            let code = v["code"].as_str().unwrap_or("error");
            return Some(Err(match v["detail"].as_str() {
                Some(d) => format!("{code}: {d}"),
                None => code.to_string(),
            }));
        }
        if v["t"] != "logs" {
            return None;
        }
        let (Some(n), Some(i)) = (v["parts"].as_u64(), v["part"].as_u64()) else {
            return Some(Err("a slice of the log without part and parts".into()));
        };
        if n == 0 || n > MAX_PARTS || i > n {
            return Some(Err(format!("slice {i} of {n} of the log")));
        }
        if self.parts.is_empty() {
            self.parts = vec![None; n as usize + 1];
        } else if self.parts.len() != n as usize + 1 {
            return Some(Err("the number of slices of the log changed".into()));
        }
        let gz = match base64::engine::general_purpose::STANDARD
            .decode(v["gz"].as_str().unwrap_or(""))
        {
            Ok(b) => b,
            Err(e) => return Some(Err(format!("slice {i} of the log: {e}"))),
        };
        self.parts[i as usize] = Some(gz);
        let n = n as usize;
        let whole = if self.parts[..n].iter().all(Option::is_some) {
            0..n
        } else if self.parts[1..].iter().all(Option::is_some) {
            1..n + 1
        } else {
            return None;
        };
        let gz: Vec<u8> = self.parts[whole]
            .iter()
            .flatten()
            .flatten()
            .copied()
            .collect();
        Some(gunzip(&gz))
    }
}

fn gunzip(gz: &[u8]) -> Result<String, String> {
    let mut text = Vec::new();
    flate2::read::MultiGzDecoder::new(gz)
        .take(MAX_TEXT)
        .read_to_end(&mut text)
        .map_err(|e| format!("the log is not gzip: {e}"))?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// What is left of a name once it cannot be a path.
fn file_safe(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -_.".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    match s.trim_matches(['.', ' ']) {
        "" => "receiver".into(),
        t => t.to_string(),
    }
}

/// Who asks and how the file is made: this PC's id and name (and the login, replaced in the text with the rest),
/// and whether addresses and names are replaced.
pub struct Me<'a> {
    pub id: &'a str,
    pub name: &'a str,
    pub user: &'a str,
    pub home: &'a str,
    pub hide: bool,
}

/// The file of one receiver's log: a few lines of what it is, then the log, addresses and names replaced unless
/// `me.hide` is off. `stamp` names it (local time, "20261128-140509").
pub fn file_text(welcome: &Value, target_name: &str, log: &str, me: &Me) -> (String, String) {
    let mut r = Redact::new(me.hide);
    r.computer(me.name, me.id);
    r.login(me.user, me.home);
    let id = welcome["id"].as_str().unwrap_or("");
    let label = r.receiver(id, &[target_name, welcome["name"].as_str().unwrap_or("")]);
    let mut head = format!(
        "Luch log of {label}{}\r\n",
        welcome["model"]
            .as_str()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default()
    );
    if let Some(app) = welcome["app"].as_str() {
        head.push_str(&format!("Luch {app}\r\n"));
    }
    head.push_str(if me.hide {
        "Addresses and names: replaced (192.0.2.N, 2001:db8::N, 02:00:00:00:00:NN, Computer, Receiver N)\r\n"
    } else {
        "Addresses and names: kept\r\n"
    });
    head.push_str("\r\n");
    let body = r.text(log).replace("\r\n", "\n").replace('\n', "\r\n");
    (label, format!("{head}{body}"))
}

/// Asks one paired receiver for its log over a connection of its own (nothing shows on the TV) and keeps it in `dir`
/// as a text file; its path. Reports the receiver offers on the way are kept too (reports.rs).
pub fn fetch(
    dir: &Path,
    target: &crate::control::Target,
    me: &Me,
    stamp: &str,
    ui: &mut dyn crate::control::PairUi,
) -> Result<PathBuf, String> {
    let mut ch = crate::control::Channel::connect(
        target,
        None,
        me.id,
        me.name,
        &["logs", "reports"],
        false,
        ui,
    )
    .map_err(|e| e.to_string())?;
    if !ch.is_tls() {
        let _ = ch.send(&json!({"t": "bye"}));
        return Err("not paired with this PC: pair first (show the screen on it once)".into());
    }
    if !hands_over(&ch.welcome) {
        let _ = ch.send(&json!({"t": "bye"}));
        return Err("its Luch does not hand over logs yet (update it)".into());
    }
    let welcome = ch.welcome.clone();
    let model = welcome["model"]
        .as_str()
        .or(welcome["name"].as_str())
        .unwrap_or("receiver")
        .to_string();
    ch.send(&request()).map_err(|e| e.to_string())?;
    let until = std::time::Instant::now() + WAIT;
    let mut slices = Slices::default();
    let log = loop {
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break Err("no log within 10 s".to_string());
        }
        match ch.recv(left) {
            Ok(Some(v)) if v["t"] == "reports" => {
                let items = v["items"].as_array().cloned().unwrap_or_default();
                let (ids, _) = crate::reports::store(dir, &model, &items);
                if !ids.is_empty() {
                    let _ = ch.send(&json!({"t": "reports_taken", "ids": ids}));
                }
            }
            Ok(Some(v)) => {
                if let Some(r) = slices.take(&v) {
                    break r;
                }
            }
            Ok(None) => break Err("the TV closed the connection".into()),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {}
            Err(e) => break Err(e.to_string()),
        }
    };
    let _ = ch.send(&json!({"t": "bye"}));
    let (label, text) = file_text(&welcome, &target.name, &log?, me);
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{} log {stamp}.txt", file_safe(&label)));
    std::fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn gz(text: &str) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(text.as_bytes()).unwrap();
        e.finish().unwrap()
    }

    /// The receiver's side: `text` gzipped, cut into `parts` slices of base64, numbered from `from`.
    fn slices(text: &str, parts: usize, from: usize) -> Vec<Value> {
        let gz = gz(text);
        let size = gz.len().div_ceil(parts);
        gz.chunks(size)
            .enumerate()
            .map(|(i, c)| {
                json!({"t": "logs", "part": i + from, "parts": parts,
                       "gz": base64::engine::general_purpose::STANDARD.encode(c)})
            })
            .collect()
    }

    #[test]
    fn addresses_become_stand_ins_the_same_each_time() {
        let mut r = Redact::new(true);
        let line = "connected to 192.168.7.20:47800 via wlan0, then 10.1.2.3, again 192.168.7.20.";
        assert_eq!(
            r.text(line),
            "connected to 192.0.2.1:47800 via wlan0, then 192.0.2.2, again 192.0.2.1."
        );
        assert_eq!(
            r.text("from 10.1.2.3"),
            "from 192.0.2.2",
            "stable across texts of one report"
        );
        assert_eq!(
            r.text("v6 fe80::1c2b:3aff:fe4d:5e6f%wlan0 and [2a02:6b8::42]:47800, fe80::1c2b:3aff:fe4d:5e6f:"),
            "v6 2001:db8::1%wlan0 and [2001:db8::2]:47800, 2001:db8::1:"
        );
        assert_eq!(
            r.text("mac AA:BB:CC:11:22:33 or aa-bb-cc-11-22-33, then 0a:1b:2c:3d:4e:5f"),
            "mac 02:00:00:00:00:01 or 02:00:00:00:00:01, then 02:00:00:00:00:02"
        );
    }

    #[test]
    fn what_is_no_ones_address_is_left_alone() {
        let mut r = Redact::new(true);
        for kept in [
            "2026-11-28T14:05:09+0100 luchd[1234]: listening on 0.0.0.0:47801 and 127.0.0.1, mdns 224.0.0.251",
            "loopback ::1, any ::, multicast ff02::fb, broadcast ff:ff:ff:ff:ff:ff, 255.255.255.255",
            "luchd 0.4.0, gst 1.24.2, std::io::Error, luchd::main, a::b, id 3f0c2a8e-9d1b-4c7e-8a55-0b6f2d9e1c47",
            "deadbeef cafe 12:34:56 1.2.3 v192.168.1.1 already 192.0.2.7 2001:db8::5 02:00:00:00:00:09",
        ] {
            assert_eq!(r.text(kept), kept);
        }
    }

    #[test]
    fn names_become_labels_whole_words_only() {
        let mut r = Redact::new(true);
        r.computer("anna-laptop", "11111111-2222-3333-4444-555555555555");
        r.login("anna", "/home/anna");
        let tv = r.receiver(
            "aaaaaaaa-0000-4000-8000-000000000001",
            &["Living room TV", "Living room TV"],
        );
        let kitchen = r.receiver("aaaaaaaa-0000-4000-8000-000000000002", &["Кухня", "TV"]);
        assert_eq!(
            (tv.as_str(), kitchen.as_str()),
            ("Receiver 1", "Receiver 2")
        );
        assert_eq!(
            r.receiver("aaaaaaaa-0000-4000-8000-000000000001", &["other"]),
            "Receiver 1"
        );
        assert_eq!(
            r.text("anna-laptop: connected to living room tv (Кухня off); /home/anna/Videos/a.mkv by anna; annabelle"),
            "Computer: connected to Receiver 1 (Receiver 2 off); ~/Videos/a.mkv by user; annabelle"
        );
        assert_eq!(
            r.text("hello id=11111111-2222-3333-4444-555555555555 to aaaaaaaa-0000-4000-8000-000000000002"),
            "hello id=computer-id to receiver-2-id"
        );
        assert_eq!(
            r.text("a TV, linux, Luch"),
            "a TV, linux, Luch",
            "short and common words stay"
        );
    }

    #[test]
    fn kept_names_change_nothing() {
        let mut r = Redact::new(false);
        r.computer("anna-laptop", "x");
        assert_eq!(
            r.receiver("id-1", &["", "Living room TV"]),
            "Living room TV"
        );
        let line = "anna-laptop 192.168.7.20 aa:bb:cc:11:22:33 Living room TV";
        assert_eq!(r.text(line), line);
    }

    #[test]
    fn a_log_in_slices_is_joined_in_any_order_and_unpacked() {
        let text = "12-01 10:00:00.000 I Luch: session start hevc 1920x1080\n".repeat(500);
        let mut parts = slices(&text, 3, 0);
        parts.reverse();
        let mut s = Slices::default();
        assert!(s.take(&parts[0]).is_none());
        assert!(
            s.take(&json!({"t": "stats"})).is_none(),
            "other messages pass by"
        );
        assert!(s.take(&parts[1]).is_none());
        assert_eq!(s.take(&parts[2]), Some(Ok(text.clone())));

        let mut s = Slices::default();
        let one_based = slices(&text, 2, 1);
        assert!(s.take(&one_based[0]).is_none());
        assert_eq!(s.take(&one_based[1]), Some(Ok(text)));
    }

    #[test]
    fn a_refusal_or_a_bad_slice_ends_the_wait() {
        let mut s = Slices::default();
        let no =
            json!({"t": "error", "for": "logs", "code": "not_allowed", "detail": "pair first"});
        assert_eq!(s.take(&no), Some(Err("not_allowed: pair first".into())));
        assert!(Slices::default()
            .take(&json!({"t": "error", "for": "media", "code": "x"}))
            .is_none());
        let bad = json!({"t": "logs", "part": 0, "parts": 1, "gz": "@@@"});
        assert!(Slices::default().take(&bad).unwrap().is_err());
        let huge = json!({"t": "logs", "part": 0, "parts": 100000, "gz": ""});
        assert!(Slices::default().take(&huge).unwrap().is_err());
        let not_gz = json!({"t": "logs", "part": 0, "parts": 1, "gz": "aGVsbG8="});
        assert!(Slices::default().take(&not_gz).unwrap().is_err());
    }

    #[test]
    fn a_log_that_unpacks_endlessly_is_cut() {
        let zeros = vec![b'0'; MAX_TEXT as usize + 4096];
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        e.write_all(&zeros).unwrap();
        let gz = e.finish().unwrap();
        assert_eq!(gunzip(&gz).unwrap().len(), MAX_TEXT as usize);
    }

    #[test]
    fn the_file_says_what_it_is_and_hides_who() {
        let w = json!({"t": "welcome", "id": "aaaaaaaa-0000-4000-8000-000000000001", "name": "Living room TV",
                       "model": "Pixel 7", "app": "0.4.2", "modes": ["logs"]});
        assert!(hands_over(&w));
        assert!(!hands_over(&json!({"modes": ["mirror"]})));
        let me = Me {
            id: "11111111-2222-3333-4444-555555555555",
            name: "ANNA-PC",
            user: "anna",
            home: r"C:\Users\anna",
            hide: true,
        };
        let log = "2026-11-28 20:15:02.123+0100 I main: hello from ANNA-PC at 192.168.7.20 to Living room TV\n";
        let (label, text) = file_text(&w, "Living room TV", log, &me);
        assert_eq!(label, "Receiver 1");
        assert!(
            text.starts_with("Luch log of Receiver 1 (Pixel 7)\r\nLuch 0.4.2\r\n"),
            "{text}"
        );
        assert!(
            text.ends_with("hello from Computer at 192.0.2.1 to Receiver 1\r\n"),
            "{text}"
        );
        let kept = Me { hide: false, ..me };
        let (label, text) = file_text(&w, "Living room TV", log, &kept);
        assert_eq!(label, "Living room TV");
        assert!(text.contains("ANNA-PC at 192.168.7.20"));
        assert_eq!(file_safe("TV: <den>"), "TV_ _den_");
    }

    /// A paired TV over TLS is not at hand in a test: the plain one is refused before anything is asked.
    #[test]
    fn only_a_paired_tv_is_asked() {
        use std::io::{BufRead, BufReader};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = match l.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut got = Vec::new();
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                if v["t"] == "hello" {
                    let w = json!({"t": "welcome", "v": 0, "id": "tv", "name": "TV", "modes": ["logs"]});
                    wr.write_all(luch_proto::control::line(&w).as_bytes())
                        .unwrap();
                }
                got.push(v["t"].as_str().unwrap_or("").to_string());
            }
            got
        });
        struct Nobody;
        impl crate::control::PairUi for Nobody {
            fn asking_on_tv(&mut self, _: &str) {}
            fn code(&mut self, _: &str) -> Option<String> {
                None
            }
        }
        let me = Me {
            id: "pc",
            name: "PC",
            user: "u",
            home: "",
            hide: true,
        };
        let t = crate::control::Target {
            to,
            tls_port: 0,
            id: "tv".into(),
            name: "TV".into(),
        };
        let e = fetch(&std::env::temp_dir(), &t, &me, "x", &mut Nobody).unwrap_err();
        assert!(e.contains("pair"), "{e}");
        assert_eq!(tv.join().unwrap(), ["hello", "bye"], "no logs asked of it");
    }
}
