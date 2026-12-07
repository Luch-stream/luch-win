//! Finding Luch receivers on the LAN: one mDNS question for `_luch._tcp.local` to the multicast group, and the
//! answers read for a moment (RFC 6762). Each answer names the receiver (its TXT `name` and `id`) and its port
//! (SRV); its address is where the answer came from. Plain sockets, so it is tested off Windows too.
//!
//! The same question finds the TVs without Luch (tvs/mdns.rs): any DNS-SD service types can be asked at once, and
//! every service in an answer is read the same way (`services`).

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

use luch_proto::CONTROL_PORT;

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
const A: u16 = 1;
const PTR: u16 = 12;
const TXT: u16 = 16;
const SRV: u16 = 33;
pub const LUCH: &str = "_luch._tcp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub id: String,
    pub name: String,
    pub model: String,
    pub to: SocketAddrV4,
    /// The TLS port (TXT `tls`, protocol v1): 0 on an older receiver.
    pub tls_port: u16,
}

/// One DNS-SD service an answer describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Service {
    /// The instance's own name ("Living room TV"), without its type and domain.
    pub instance: String,
    /// Its type as asked: "_googlecast._tcp".
    pub kind: String,
    /// From its SRV; 0 when the answer had none.
    pub port: u16,
    /// Its TXT, keys in lower case.
    pub txt: HashMap<String, String>,
    /// Its SRV target's A record when the answer has one, else where the answer came from.
    pub address: Ipv4Addr,
}

/// The question: PTR records of `_luch._tcp.local`, asked for a multicast answer.
pub fn query() -> Vec<u8> {
    question(&[LUCH])
}

/// One message asking the PTR records of each service type (`_googlecast._tcp`...).
pub fn question(types: &[&str]) -> Vec<u8> {
    let mut q = vec![0, 0, 0, 0, 0, types.len() as u8, 0, 0, 0, 0, 0, 0];
    for t in types {
        for label in t.split('.').chain(["local"]) {
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&PTR.to_be_bytes());
        q.extend_from_slice(&1u16.to_be_bytes());
    }
    q
}

/// A name at `at`, following compression pointers; the offset just past it in the record.
fn name(msg: &[u8], mut at: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut end = None;
    for _ in 0..64 {
        let len = *msg.get(at)? as usize;
        if len & 0xC0 == 0xC0 {
            let ptr = ((len & 0x3F) << 8) | *msg.get(at + 1)? as usize;
            end.get_or_insert(at + 2);
            at = ptr;
            continue;
        }
        if len == 0 {
            return Some((labels.join("."), end.unwrap_or(at + 1)));
        }
        labels.push(String::from_utf8_lossy(msg.get(at + 1..at + 1 + len)?).into_owned());
        at += 1 + len;
    }
    None
}

fn u16_at(msg: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*msg.get(at)?, *msg.get(at + 1)?]))
}

/// Every service of `types` one mDNS answer from `from` describes, with its TXT and SRV (and the A record of its
/// target, when the answer carries it). A service may come with only its TXT and SRV (a repeated announcement): it
/// counts too.
pub fn services(msg: &[u8], from: Ipv4Addr, types: &[&str]) -> Vec<Service> {
    let Some(flags) = u16_at(msg, 2) else {
        return Vec::new();
    };
    if flags & 0x8000 == 0 {
        return Vec::new(); // a question, someone else's
    }
    let counts: Vec<usize> = (0..4)
        .filter_map(|i| u16_at(msg, 4 + 2 * i).map(usize::from))
        .collect();
    if counts.len() < 4 {
        return Vec::new();
    }
    let mut at = 12;
    for _ in 0..counts[0] {
        let Some((_, next)) = name(msg, at) else {
            return Vec::new();
        };
        at = next + 4;
    }
    let types: Vec<String> = types
        .iter()
        .map(|t| format!("{}.local", t.to_ascii_lowercase()))
        .collect();
    // The type a full name is an instance of, and the instance's own name.
    let of = |full: &str| -> Option<(String, String)> {
        let lower = full.to_ascii_lowercase();
        types.iter().find_map(|t| {
            let cut = lower.len().checked_sub(t.len() + 1)?;
            (lower.ends_with(t) && lower.as_bytes()[cut] == b'.').then(|| {
                (
                    full[..cut].to_string(),
                    t.trim_end_matches(".local").to_string(),
                )
            })
        })
    };
    // full instance name -> (txt, port, SRV target); host -> address
    let mut order: Vec<String> = Vec::new();
    let mut txts: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut srvs: HashMap<String, (u16, String)> = HashMap::new();
    let mut hosts: HashMap<String, Ipv4Addr> = HashMap::new();
    let note = |order: &mut Vec<String>, n: &str| {
        if !order.iter().any(|o| o == n) {
            order.push(n.to_string());
        }
    };
    for _ in 0..counts[1] + counts[2] + counts[3] {
        let Some((owner, next)) = name(msg, at) else {
            break;
        };
        let (Some(kind), Some(len)) = (u16_at(msg, next), u16_at(msg, next + 8)) else {
            break;
        };
        let data = next + 10;
        let len = len as usize;
        if data + len > msg.len() {
            break;
        }
        match kind {
            PTR if types.contains(&owner.to_ascii_lowercase()) => {
                if let Some((instance, _)) = name(msg, data) {
                    note(&mut order, &instance);
                }
            }
            TXT if of(&owner).is_some() => {
                let mut map = HashMap::new();
                let mut i = data;
                while i < data + len {
                    let n = msg[i] as usize;
                    let entry = String::from_utf8_lossy(
                        &msg[(i + 1).min(data + len)..(i + 1 + n).min(data + len)],
                    );
                    match entry.split_once('=') {
                        Some((k, v)) => map.insert(k.to_ascii_lowercase(), v.to_string()),
                        None if !entry.is_empty() => {
                            map.insert(entry.to_ascii_lowercase(), String::new())
                        }
                        None => None,
                    };
                    i += 1 + n;
                }
                note(&mut order, &owner);
                txts.insert(owner.clone(), map);
            }
            SRV if of(&owner).is_some() => {
                if let (Some(port), Some((target, _))) =
                    (u16_at(msg, data + 4), name(msg, data + 6))
                {
                    note(&mut order, &owner);
                    srvs.insert(owner.clone(), (port, target.to_ascii_lowercase()));
                }
            }
            A if len == 4 => {
                let b = &msg[data..data + 4];
                hosts.insert(
                    owner.to_ascii_lowercase(),
                    Ipv4Addr::new(b[0], b[1], b[2], b[3]),
                );
            }
            _ => {}
        }
        at = data + len;
    }
    order
        .into_iter()
        .filter_map(|full| {
            let (instance, kind) = of(&full)?;
            let (port, target) = srvs.get(&full).cloned().unwrap_or_default();
            Some(Service {
                instance,
                kind,
                port,
                txt: txts.get(&full).cloned().unwrap_or_default(),
                address: hosts.get(&target).copied().unwrap_or(from),
            })
        })
        .collect()
}

/// The receivers one mDNS answer from `from` describes: every `_luch._tcp` service in it with its TXT and SRV.
pub fn parse(msg: &[u8], from: Ipv4Addr) -> Vec<Found> {
    services(msg, from, &[LUCH])
        .into_iter()
        .filter_map(|s| {
            if s.txt.get("v").is_some_and(|v| v != "0") {
                return None; // another protocol version
            }
            Some(Found {
                id: s
                    .txt
                    .get("id")
                    .cloned()
                    .unwrap_or_else(|| s.instance.clone()),
                name: s.txt.get("name").cloned().unwrap_or(s.instance),
                model: s.txt.get("model").cloned().unwrap_or_default(),
                // Where the answer came from: a receiver's own address, as before.
                to: SocketAddrV4::new(from, if s.port == 0 { CONTROL_PORT } else { s.port }),
                tls_port: s.txt.get("tls").and_then(|p| p.parse().ok()).unwrap_or(0),
            })
        })
        .collect()
}

/// Asks the LAN from each of `locals` (the LAN interfaces' addresses; none: the system's choice) and collects the
/// answers for `wait`, one per id. A PC with a VPN, a virtual machine's network or a capture driver has several
/// interfaces, and the system's choice for multicast is often not the Wi-Fi the TV is on.
pub fn browse(locals: &[Ipv4Addr], wait: Duration) -> std::io::Result<Vec<Found>> {
    let mut found: Vec<Found> = Vec::new();
    listen(locals, &[LUCH], wait, |msg, from| {
        for f in parse(msg, from) {
            match found.iter_mut().find(|x| x.id == f.id) {
                Some(x) => *x = f,
                None => found.push(f),
            }
        }
    })?;
    found.sort_by_key(|f| f.name.to_lowercase());
    Ok(without_own(found, own_id().as_deref()))
}

/// This PC's own receiver ("Receive on this PC", win/receive.rs) is not one to show on: it would show the screen
/// inside itself. It answers whenever it runs, so it is told apart by its id, as the Mac does.
fn without_own(found: Vec<Found>, own: Option<&str>) -> Vec<Found> {
    found
        .into_iter()
        .filter(|f| Some(f.id.as_str()) != own)
        .collect()
}

/// The id this PC's receiver announces (`%APPDATA%\Luch\receiver-id`), only read: none where it never ran.
fn own_id() -> Option<String> {
    let file = std::path::PathBuf::from(std::env::var_os("APPDATA")?)
        .join("Luch")
        .join("receiver-id");
    let id = std::fs::read_to_string(file).ok()?;
    Some(id.trim().to_string()).filter(|s| !s.is_empty())
}

/// `browse` for any service types: every service heard within `wait`, the newest answer of each instance kept.
pub fn browse_services(
    locals: &[Ipv4Addr],
    types: &[&str],
    wait: Duration,
) -> std::io::Result<Vec<Service>> {
    let mut found: Vec<Service> = Vec::new();
    listen(locals, types, wait, |msg, from| {
        for s in services(msg, from, types) {
            match found
                .iter_mut()
                .find(|x| x.instance == s.instance && x.kind == s.kind)
            {
                // A later answer with only its PTR keeps what an earlier one said.
                Some(x) => {
                    if s.port != 0 {
                        x.port = s.port;
                    }
                    if !s.txt.is_empty() {
                        x.txt = s.txt;
                    }
                    x.address = s.address;
                }
                None => found.push(s),
            }
        }
    })?;
    Ok(found)
}

/// Sends the question for `types` from each of `locals`, again halfway, and hands every answer to `heard` for
/// `wait`.
fn listen(
    locals: &[Ipv4Addr],
    types: &[&str],
    wait: Duration,
    mut heard: impl FnMut(&[u8], Ipv4Addr),
) -> std::io::Result<()> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    let _ = s.set_reuse_port(true);
    s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, PORT).into())?;
    let ifaces: Vec<Option<Ipv4Addr>> = if locals.is_empty() {
        vec![None]
    } else {
        locals.iter().copied().map(Some).collect()
    };
    for i in &ifaces {
        let _ = s.join_multicast_v4(&GROUP, &i.unwrap_or(Ipv4Addr::UNSPECIFIED));
    }
    s.set_multicast_loop_v4(false)?;
    let ask = |s: &Socket| {
        for i in &ifaces {
            if let Some(ip) = i {
                if s.set_multicast_if_v4(ip).is_err() {
                    continue;
                }
            }
            let _ = s.send_to(&question(types), &SocketAddrV4::new(GROUP, PORT).into());
        }
    };
    ask(&s);
    let until = Instant::now() + wait;
    let mut buf = [0u8; 9000];
    let mut asked_again = false;
    let s: UdpSocket = s.into();
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        // A second question halfway: one lost datagram on Wi-Fi should not hide a TV.
        if !asked_again && left < wait / 2 {
            asked_again = true;
            if let Ok(c) = s.try_clone() {
                ask(&Socket::from(c));
            }
        }
        s.set_read_timeout(Some(left.max(Duration::from_millis(1))))?;
        let (n, from) = match s.recv_from(&mut buf) {
            Ok(r) => r,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break
            }
            Err(e) => return Err(e),
        };
        let std::net::SocketAddr::V4(from) = from else {
            continue;
        };
        heard(&buf[..n], *from.ip());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn this_pcs_own_receiver_is_not_listed() {
        let at = |id: &str, name: &str| Found {
            id: id.into(),
            name: name.into(),
            model: String::new(),
            to: "192.168.5.88:47800".parse().unwrap(),
            tls_port: 0,
        };
        let heard = vec![at("own-id", "Station"), at("tv-id", "MoGo")];
        let names = |v: Vec<Found>| v.into_iter().map(|f| f.name).collect::<Vec<_>>();
        assert_eq!(names(without_own(heard.clone(), Some("own-id"))), ["MoGo"]);
        assert_eq!(names(without_own(heard, None)), ["Station", "MoGo"]);
    }

    use super::*;

    fn label_name(out: &mut Vec<u8>, name: &str) {
        for l in name.split('.') {
            out.push(l.len() as u8);
            out.extend_from_slice(l.as_bytes());
        }
        out.push(0);
    }

    fn record(out: &mut Vec<u8>, owner: &[u8], kind: u16, data: &[u8]) {
        out.extend_from_slice(owner);
        out.extend_from_slice(&kind.to_be_bytes());
        out.extend_from_slice(&0x8001u16.to_be_bytes());
        out.extend_from_slice(&120u32.to_be_bytes());
        out.extend_from_slice(&(data.len() as u16).to_be_bytes());
        out.extend_from_slice(data);
    }

    /// What an Android receiver answers: the PTR, then its SRV and TXT, the instance name compressed.
    fn answer() -> Vec<u8> {
        let mut m = vec![0, 0, 0x84, 0, 0, 0, 0, 1, 0, 0, 0, 2];
        let service_at = m.len();
        let mut owner = Vec::new();
        label_name(&mut owner, "_luch._tcp.local");
        let mut instance = Vec::new();
        instance.push(9);
        instance.extend_from_slice(b"Pixel dev");
        instance.extend_from_slice(&[0xC0, service_at as u8]);
        record(&mut m, &owner, PTR, &instance);
        let instance_at = m.len() - instance.len();
        let ptr = [0xC0, instance_at as u8];
        let mut srv = vec![0, 0, 0, 0];
        srv.extend_from_slice(&41395u16.to_be_bytes());
        label_name(&mut srv, "Android.local");
        record(&mut m, &ptr, SRV, &srv);
        let mut txt = Vec::new();
        for e in [
            "v=0",
            "id=6568013f",
            "name=Pixel 10 Pro XL (dev)",
            "model=Google Pixel",
            "tls=47802",
        ] {
            txt.push(e.len() as u8);
            txt.extend_from_slice(e.as_bytes());
        }
        record(&mut m, &ptr, TXT, &txt);
        m
    }

    #[test]
    fn the_question_asks_for_luch_receivers() {
        let q = query();
        assert_eq!(&q[4..6], &[0, 1]);
        assert_eq!(name(&q, 12).unwrap().0, "_luch._tcp.local");
    }

    #[test]
    fn an_answer_gives_the_receiver_its_name_and_port() {
        let found = parse(&answer(), Ipv4Addr::new(192, 168, 1, 20));
        assert_eq!(
            found,
            vec![Found {
                id: "6568013f".into(),
                name: "Pixel 10 Pro XL (dev)".into(),
                model: "Google Pixel".into(),
                to: "192.168.1.20:41395".parse().unwrap(),
                tls_port: 47802,
            }]
        );
    }

    #[test]
    fn questions_and_broken_answers_give_nothing() {
        assert!(parse(&query(), Ipv4Addr::LOCALHOST).is_empty());
        let a = answer();
        for cut in [3, 12, 30, a.len() - 5] {
            let _ = parse(&a[..cut], Ipv4Addr::LOCALHOST); // no panic
        }
    }

    /// A TV that is a Chromecast and an AirPlay receiver answers both in one message, its host's A record with them:
    /// each service comes out with its own port and TXT, at the A record's address.
    #[test]
    fn one_answer_can_describe_several_services_of_several_types() {
        let types = ["_googlecast._tcp", "_airplay._tcp"];
        let q = question(&types);
        assert_eq!(&q[4..6], &[0, 2]);
        assert_eq!(name(&q, 12).unwrap().0, "_googlecast._tcp.local");

        let mut m = vec![0, 0, 0x84, 0, 0, 0, 0, 7, 0, 0, 0, 0];
        let host = {
            let mut h = Vec::new();
            label_name(&mut h, "tv-1c4f.local");
            h
        };
        for (kind, instance, port, txt) in [
            (
                "_googlecast._tcp.local",
                "Chromecast-1c4f",
                8009u16,
                vec!["id=1c4f", "fn=Living room TV"],
            ),
            (
                "_airplay._tcp.local",
                "Living room TV",
                7000,
                vec!["deviceid=A2:8C:C9:00:40:60"],
            ),
        ] {
            let mut owner = Vec::new();
            label_name(&mut owner, kind);
            let mut full = Vec::new();
            label_name(&mut full, &format!("{instance}.{kind}"));
            record(&mut m, &owner, PTR, &full);
            let mut srv = vec![0, 0, 0, 0];
            srv.extend_from_slice(&port.to_be_bytes());
            srv.extend_from_slice(&host);
            record(&mut m, &full, SRV, &srv);
            let mut t = Vec::new();
            for e in txt {
                t.push(e.len() as u8);
                t.extend_from_slice(e.as_bytes());
            }
            record(&mut m, &full, TXT, &t);
        }
        record(&mut m, &host, A, &[192, 168, 1, 41]);

        let heard = services(&m, Ipv4Addr::new(192, 168, 1, 99), &types);
        assert_eq!(heard.len(), 2, "{heard:?}");
        assert_eq!(
            (
                heard[0].instance.as_str(),
                heard[0].kind.as_str(),
                heard[0].port
            ),
            ("Chromecast-1c4f", "_googlecast._tcp", 8009)
        );
        assert_eq!(heard[0].txt["fn"], "Living room TV");
        assert_eq!(heard[1].instance, "Living room TV");
        assert_eq!(heard[1].txt["deviceid"], "A2:8C:C9:00:40:60");
        assert!(heard
            .iter()
            .all(|s| s.address == Ipv4Addr::new(192, 168, 1, 41)));
        // Not a type asked: left out; a Luch receiver's answer is no TV's.
        assert!(services(&m, Ipv4Addr::LOCALHOST, &["_raop._tcp"]).is_empty());
        assert!(services(&answer(), Ipv4Addr::LOCALHOST, &types).is_empty());
    }
}
