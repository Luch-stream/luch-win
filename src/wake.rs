//! Every receiver this PC has seen, and how each can be turned on from standby, as the Mac app's Known.swift and
//! luchd's wake.rs keep it (%APPDATA%\Luch\known.json, the same fields): a TV that is off is not on the LAN.
//!
//! - `mac`: for a Wake-on-LAN magic packet, learned from the neighbour (ARP) table while it was on.
//! - `ble`: the Bluetooth LE advertisement its remote sends when the power key is pressed (company id 0x0046,
//!   PROTOCOL.md 4l); XGIMI projectors and others switch Wi-Fi off in standby and wake only on that. This PC does not
//!   put it on the air: it asks another receiver that is on (`ble_wake`). Learned by luchd or the Mac app, or set
//!   with `luch-win wake TV set ble HEX`.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::path::Path;

use serde_json::{json, Map, Value};

/// id → {name, model, address, mac, ble, seen}.
pub type Known = Map<String, Value>;

/// MediaTek's company id: the only one a receiver relays (PROTOCOL.md 4l).
pub const MEDIATEK: u16 = 0x0046;
/// About one press of the remote.
pub const HOLD_MS: u64 = 2000;
/// `seen` is written again after this long even when nothing else changed: the file is not rewritten every search.
pub const SEEN_EVERY_S: u64 = 3600;

pub fn load(file: &Path) -> Known {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn save(file: &Path, all: &Known) -> std::io::Result<()> {
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(all)?)?;
    std::fs::rename(tmp, file)
}

/// Notes a receiver just seen; true when something worth writing changed. A receiver app reinstalled comes back under
/// a new id: the same device (MAC) with the same name; its old entry goes, and its learned `ble` moves over.
pub fn merge(
    all: &mut Known,
    id: &str,
    name: &str,
    model: &str,
    address: Ipv4Addr,
    mac: Option<&str>,
    now: u64,
) -> bool {
    let mut changed = false;
    let mut carried = None;
    if let Some(mac) = mac {
        let old: Vec<String> = all
            .iter()
            .filter(|(k, v)| *k != id && v["mac"] == mac && v["name"] == name)
            .map(|(k, _)| k.clone())
            .collect();
        for k in old {
            if let Some(o) = all.remove(&k) {
                changed = true;
                if o.get("ble").is_some() {
                    carried = o.get("ble").cloned();
                }
            }
        }
    }
    let r = all
        .entry(id.to_string())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("an object");
    if let (Some(b), None) = (carried, r.get("ble")) {
        r.insert("ble".into(), b);
        changed = true;
    }
    let address = address.to_string();
    for (k, v) in [("name", name), ("model", model), ("address", &address)] {
        if r.get(k).and_then(Value::as_str) != Some(v) {
            r.insert(k.into(), json!(v));
            changed = true;
        }
    }
    if let Some(mac) = mac {
        if r.get("mac").and_then(Value::as_str) != Some(mac) {
            r.insert("mac".into(), json!(mac));
            changed = true;
        }
    }
    let seen = r.get("seen").and_then(Value::as_u64).unwrap_or(0);
    if changed || now.saturating_sub(seen) >= SEEN_EVERY_S {
        r.insert("seen".into(), json!(now));
        changed = true;
    }
    changed
}

/// Sets (or with "" clears) a receiver's `mac` or `ble`, checked first.
pub fn set(all: &mut Known, id: &str, kind: &str, value: &str) -> Result<(), String> {
    let normal = match (kind, value.trim()) {
        (_, "") => None,
        ("mac", v) => Some(format_mac(
            &parse_mac(v).ok_or(format!("not a MAC address: {v}"))?,
        )),
        ("ble", v) => {
            let b = parse_hex(v)
                .filter(|b| (2..=20).contains(&b.len()))
                .ok_or(format!(
                    "not the hex bytes of the remote's advertisement (2 to 20): {v}"
                ))?;
            Some(hex(&b))
        }
        _ => return Err(format!("unknown wake setting {kind} (mac or ble)")),
    };
    let r = all
        .get_mut(id)
        .and_then(Value::as_object_mut)
        .ok_or(format!("unknown TV {id}: show something on it once first"))?;
    match normal {
        Some(v) => r.insert(kind.into(), json!(v)),
        None => r.remove(kind),
    };
    Ok(())
}

/// The ways a known receiver can be woken: "wol", "ble".
pub fn methods(r: &Value) -> Vec<&'static str> {
    let mut m = Vec::new();
    if r["mac"].as_str().and_then(parse_mac).is_some() {
        m.push("wol");
    }
    if r["ble"].as_str().and_then(parse_hex).is_some() {
        m.push("ble");
    }
    m
}

/// What to tell the person about a receiver that cannot be woken yet.
pub fn hint(r: &Value) -> &'static str {
    if r["model"]
        .as_str()
        .unwrap_or("")
        .to_lowercase()
        .contains("xgimi")
    {
        "it leaves the network in standby: only its remote's Bluetooth signal wakes it, learned with luchd or the Mac app"
    } else {
        "no way to wake it known yet: show something on it once while it is on (for its MAC)"
    }
}

/// The receiver a person names: its id, its name (any case) or its last address.
pub fn find<'a>(all: &'a Known, who: &str) -> Option<(&'a String, &'a Value)> {
    let who = who.trim();
    all.iter()
        .find(|(k, _)| k.as_str() == who)
        .or_else(|| {
            all.iter().find(|(_, v)| {
                v["name"]
                    .as_str()
                    .is_some_and(|n| n.eq_ignore_ascii_case(who))
            })
        })
        .or_else(|| all.iter().find(|(_, v)| v["address"] == who))
}

pub fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.trim().split([':', '-']).collect();
    if parts.len() != 6 {
        return None;
    }
    let mut mac = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        if p.len() != 2 {
            return None;
        }
        mac[i] = u8::from_str_radix(p, 16).ok()?;
    }
    (mac != [0; 6] && mac != [0xff; 6]).then_some(mac)
}

pub fn format_mac(m: &[u8]) -> String {
    m.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// Bytes of a hex string; spaces, colons and a leading 0x allowed.
pub fn parse_hex(s: &str) -> Option<Vec<u8>> {
    let t: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .collect();
    let t = t.strip_prefix("0x").unwrap_or(&t);
    if t.is_empty() || !t.len().is_multiple_of(2) {
        return None;
    }
    (0..t.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(t.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Six 0xff and the MAC sixteen times.
pub fn magic_packet(mac: &[u8; 6]) -> Vec<u8> {
    let mut p = vec![0xff; 6];
    for _ in 0..16 {
        p.extend_from_slice(mac);
    }
    p
}

/// Where the magic packet goes, and from which of this PC's LAN addresses: the limited broadcast from the LAN that
/// holds the receiver's last address (its /24, as find.rs sweeps), else from every LAN; and that /24's own broadcast.
/// From a LAN address, never through a VPN.
pub fn wol_targets(last: Option<Ipv4Addr>, lans: &[Ipv4Addr]) -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let net = |ip: Ipv4Addr| u32::from(ip) & 0xffff_ff00;
    let same: Vec<Ipv4Addr> = lans
        .iter()
        .copied()
        .filter(|l| last.is_some_and(|ip| net(*l) == net(ip)))
        .collect();
    let from = if same.is_empty() { lans.to_vec() } else { same };
    let mut out = Vec::new();
    for l in from {
        out.push((l, Ipv4Addr::BROADCAST));
        if let Some(ip) = last {
            out.push((l, Ipv4Addr::from(u32::from(ip) | 0xff)));
        }
    }
    out
}

/// Sends the magic packet for `mac` to each target, on ports 9 and 7; Ok when at least one went.
pub fn send_wol(mac: &[u8; 6], targets: &[(Ipv4Addr, Ipv4Addr)]) -> Result<(), String> {
    let packet = magic_packet(mac);
    let mut sent = false;
    let mut last_err = "no LAN to send it on".to_string();
    for (from, to) in targets {
        let s = match UdpSocket::bind(SocketAddrV4::new(*from, 0)) {
            Ok(s) => s,
            Err(e) => {
                last_err = format!("{from}: {e}");
                continue;
            }
        };
        let _ = s.set_broadcast(true);
        for port in [9, 7] {
            match s.send_to(&packet, SocketAddrV4::new(*to, port)) {
                Ok(n) if n == packet.len() => sent = true,
                Ok(_) => {}
                Err(e) => last_err = format!("{to}: {e}"),
            }
        }
    }
    if sent {
        Ok(())
    } else {
        Err(last_err)
    }
}

/// The request to a receiver that is on, to put the remote's signal on the air (PROTOCOL.md 4l).
pub fn ble_request(data: &[u8]) -> Value {
    json!({"t": "ble_wake", "company": MEDIATEK, "data": hex(data), "ms": HOLD_MS})
}

/// What a receiver answered, as a note for the person: None when it sent the signal.
pub fn refusal(answer: &Value, from: &str) -> Option<String> {
    if answer["t"] == "ble_wake" && answer["ok"] == true {
        return None;
    }
    let detail = answer["detail"].as_str();
    Some(match answer["code"].as_str() {
        Some("no_ble") => format!("{from} has no Bluetooth that can advertise"),
        Some("not_allowed") => format!(
            "{from}: {}",
            detail.unwrap_or("must let this PC in first (pair with it)")
        ),
        Some("busy") => format!("{from} is sending another signal"),
        Some("unknown") => format!("{from} cannot send it yet: update Luch on it"),
        code => format!("{from}: {}", detail.or(code).unwrap_or("refused")),
    })
}

/// Asks the first of `relays` (receivers that are on; the caller keeps to paired ones, so nothing is asked on their
/// screens) that can to put the remote's signal `data` on the air; the name of the one that did.
pub fn relay(
    relays: &[crate::control::Target],
    data: &[u8],
    me: (&str, &str),
    ui: &mut dyn crate::control::PairUi,
) -> Result<String, String> {
    let mut notes = Vec::new();
    for r in relays {
        let mut ch = match crate::control::Channel::connect(r, None, me.0, me.1, &[], false, ui) {
            Ok(c) => c,
            Err(e) => {
                notes.push(format!("{}: {e}", r.name));
                continue;
            }
        };
        let name = ch.welcome["name"].as_str().unwrap_or(&r.name).to_string();
        let can = ch.welcome["modes"]
            .as_array()
            .is_some_and(|m| m.iter().any(|x| x == "ble_wake"));
        if !can {
            let _ = ch.send(&json!({"t": "bye"}));
            notes.push(format!(
                "{name} cannot send it (an older Luch, or no Bluetooth)"
            ));
            continue;
        }
        let answer = ch.send(&ble_request(data)).and_then(|_| {
            let until =
                std::time::Instant::now() + std::time::Duration::from_millis(HOLD_MS + 3000);
            loop {
                let left = until
                    .checked_duration_since(std::time::Instant::now())
                    .unwrap_or_default();
                match ch.recv(left)? {
                    Some(v)
                        if v["t"] == "ble_wake"
                            || (v["t"] == "error" && v["for"] == "ble_wake") =>
                    {
                        return Ok(v)
                    }
                    Some(_) => {}
                    None => return Ok(Value::Null),
                }
            }
        });
        let _ = ch.send(&json!({"t": "bye"}));
        match answer {
            Ok(v) if v.is_null() => notes.push(format!("{name} did not answer")),
            Ok(v) => match refusal(&v, &name) {
                None => return Ok(name),
                Some(why) => notes.push(why),
            },
            Err(e) => notes.push(format!("{name}: {e}")),
        }
    }
    Err(if notes.is_empty() {
        "no other Luch device is on to send it".into()
    } else {
        notes.join("; ")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: &str = "a4:5e:60:12:34:56";

    #[test]
    fn remembered_once_then_only_on_change() {
        let mut all = Known::new();
        let ip: Ipv4Addr = "192.168.1.20".parse().unwrap();
        assert!(merge(&mut all, "id-1", "Den", "XGIMI", ip, Some(MAC), 1000));
        assert!(!merge(&mut all, "id-1", "Den", "XGIMI", ip, None, 1100));
        assert_eq!(all["id-1"]["mac"], MAC, "kept without a new one");
        assert_eq!(all["id-1"]["seen"], 1000);
        assert!(merge(
            &mut all,
            "id-1",
            "Den",
            "XGIMI",
            ip,
            None,
            1000 + SEEN_EVERY_S
        ));
        let moved: Ipv4Addr = "192.168.1.21".parse().unwrap();
        assert!(merge(&mut all, "id-1", "Den", "XGIMI", moved, None, 5000));
        assert_eq!(all["id-1"]["address"], "192.168.1.21");
    }

    #[test]
    fn a_reinstalled_receiver_keeps_what_was_learned() {
        let mut all = Known::new();
        let ip: Ipv4Addr = "192.168.1.20".parse().unwrap();
        merge(&mut all, "old", "Den", "XGIMI", ip, Some(MAC), 1);
        set(&mut all, "old", "ble", "01 02 03 04").unwrap();
        merge(&mut all, "new", "Den", "XGIMI", ip, Some(MAC), 2);
        assert!(all.get("old").is_none());
        assert_eq!(all["new"]["ble"], "01020304");
        assert_eq!(methods(&all["new"]), ["wol", "ble"]);
    }

    #[test]
    fn settings_are_checked() {
        let mut all = Known::new();
        merge(
            &mut all,
            "id",
            "Den",
            "",
            "10.0.0.5".parse().unwrap(),
            None,
            1,
        );
        assert!(methods(&all["id"]).is_empty());
        assert!(set(&mut all, "id", "mac", "nonsense").is_err());
        assert!(set(&mut all, "id", "mac", "00:00:00:00:00:00").is_err());
        assert!(set(&mut all, "id", "ble", "zz").is_err());
        assert!(set(&mut all, "id", "wifi", "1").is_err());
        assert!(set(&mut all, "nobody", "mac", MAC).is_err());
        set(&mut all, "id", "mac", "A4-5E-60-12-34-56").unwrap();
        assert_eq!(all["id"]["mac"], MAC);
        set(&mut all, "id", "mac", "").unwrap();
        assert!(all["id"].get("mac").is_none());
        assert_eq!(find(&all, "den").unwrap().0, "id");
        assert_eq!(find(&all, "10.0.0.5").unwrap().0, "id");
        assert!(find(&all, "kitchen").is_none());
    }

    #[test]
    fn the_magic_packet() {
        let mac = parse_mac(MAC).unwrap();
        let p = magic_packet(&mac);
        assert_eq!(p.len(), 102);
        assert_eq!(&p[..6], &[0xff; 6]);
        assert_eq!(&p[6..12], &mac);
        assert_eq!(&p[96..], &mac);
        assert_eq!(parse_hex("0x01:02 0a"), Some(vec![1, 2, 10]));
        assert_eq!(parse_hex("123"), None);
    }

    #[test]
    fn broadcast_from_the_tvs_lan() {
        let lan: Ipv4Addr = "192.168.1.10".parse().unwrap();
        let other: Ipv4Addr = "10.8.0.2".parse().unwrap();
        let t = wol_targets(Some("192.168.1.20".parse().unwrap()), &[other, lan]);
        assert_eq!(
            t,
            [
                (lan, Ipv4Addr::BROADCAST),
                (lan, "192.168.1.255".parse().unwrap())
            ]
        );
        assert_eq!(wol_targets(None, &[other, lan]).len(), 2, "every LAN");
        assert!(wol_targets(None, &[]).is_empty());
    }

    #[test]
    fn a_wake_packet_goes_out() {
        let mac = parse_mac(MAC).unwrap();
        assert!(send_wol(&mac, &[(Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST)]).is_ok());
        assert!(send_wol(&mac, &[]).is_err());
    }

    struct Nobody;
    impl crate::control::PairUi for Nobody {
        fn asking_on_tv(&mut self, _: &str) {}
        fn code(&mut self, _: &str) -> Option<String> {
            None
        }
    }

    /// A receiver that is on: says `modes`, answers ble_wake with `answer`; returns what it got.
    fn relay_tv(
        modes: Value,
        answer: Value,
    ) -> (crate::control::Target, std::thread::JoinHandle<Vec<Value>>) {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = match l.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let (mut got, mut line) = (Vec::new(), String::new());
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                let reply = match v["t"].as_str() {
                    Some("hello") => Some(
                        json!({"t": "welcome", "v": 0, "id": "relay", "name": "Phone", "modes": modes}),
                    ),
                    Some("ble_wake") => Some(answer.clone()),
                    _ => None,
                };
                let bye = v["t"] == "bye";
                got.push(v);
                if let Some(r) = reply {
                    wr.write_all(luch_proto::control::line(&r).as_bytes())
                        .unwrap();
                }
                if bye {
                    break;
                }
            }
            got
        });
        let t = crate::control::Target {
            to,
            tls_port: 0,
            id: "relay".into(),
            name: "Phone".into(),
        };
        (t, h)
    }

    #[test]
    fn a_receiver_that_is_on_sends_the_remotes_signal() {
        let (t, rx) = relay_tv(
            json!(["mirror", "ble_wake"]),
            json!({"t": "ble_wake", "ok": true}),
        );
        assert_eq!(
            relay(&[t], &[1, 2, 3], ("pc", "PC"), &mut Nobody).unwrap(),
            "Phone"
        );
        let got = rx.join().unwrap();
        let kinds: Vec<&str> = got.iter().map(|v| v["t"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["hello", "ble_wake", "bye"]);
        assert_eq!(got[1]["data"], "010203");
    }

    #[test]
    fn a_receiver_that_cannot_says_why() {
        let (t, rx) = relay_tv(json!(["mirror"]), json!({}));
        let e = relay(&[t], &[1, 2], ("pc", "PC"), &mut Nobody).unwrap_err();
        assert!(e.contains("cannot send"), "{e}");
        rx.join().unwrap();
        let (t, rx) = relay_tv(
            json!(["ble_wake"]),
            json!({"t": "error", "code": "no_ble", "for": "ble_wake"}),
        );
        let e = relay(&[t], &[1, 2], ("pc", "PC"), &mut Nobody).unwrap_err();
        assert!(e.contains("Bluetooth"), "{e}");
        rx.join().unwrap();
        assert!(relay(&[], &[1, 2], ("pc", "PC"), &mut Nobody)
            .unwrap_err()
            .contains("no other"));
    }

    #[test]
    fn relay_answers() {
        let r = ble_request(&[1, 2, 3]);
        assert_eq!(r["company"], 70);
        assert_eq!(r["data"], "010203");
        assert_eq!(refusal(&json!({"t": "ble_wake", "ok": true}), "TV"), None);
        assert!(refusal(&json!({"t": "error", "code": "no_ble"}), "Den")
            .unwrap()
            .contains("Bluetooth"));
        assert!(refusal(&json!({"t": "error", "code": "unknown"}), "Den")
            .unwrap()
            .contains("update"));
    }
}
