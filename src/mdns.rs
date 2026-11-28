//! Finding Luch receivers on the LAN: one mDNS question for `_luch._tcp.local` to the multicast group, and the
//! answers read for a moment (RFC 6762). Each answer names the receiver (its TXT `name` and `id`) and its port
//! (SRV); its address is where the answer came from. Plain sockets, so it is tested off Windows too.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant};

use luch_proto::CONTROL_PORT;

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const PORT: u16 = 5353;
const PTR: u16 = 12;
const TXT: u16 = 16;
const SRV: u16 = 33;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub id: String,
    pub name: String,
    pub model: String,
    pub to: SocketAddrV4,
    /// The TLS port (TXT `tls`, protocol v1): 0 on an older receiver.
    pub tls_port: u16,
}

/// The question: PTR records of `_luch._tcp.local`, asked for a multicast answer.
pub fn query() -> Vec<u8> {
    let mut q = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in ["_luch", "_tcp", "local"] {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&PTR.to_be_bytes());
    q.extend_from_slice(&1u16.to_be_bytes());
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

/// The receivers one mDNS answer from `from` describes: every `_luch._tcp` service in it with its TXT and SRV.
pub fn parse(msg: &[u8], from: Ipv4Addr) -> Vec<Found> {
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
    // instance name -> (txt, port)
    let mut services: Vec<String> = Vec::new();
    let mut txts: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut ports: HashMap<String, u16> = HashMap::new();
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
        let lower = owner.to_ascii_lowercase();
        match kind {
            PTR if lower == "_luch._tcp.local" => {
                if let Some((instance, _)) = name(msg, data) {
                    if !services.contains(&instance) {
                        services.push(instance);
                    }
                }
            }
            TXT if lower.ends_with("._luch._tcp.local") => {
                let mut map = HashMap::new();
                let mut i = data;
                while i < data + len {
                    let n = msg[i] as usize;
                    let entry = String::from_utf8_lossy(
                        &msg[(i + 1).min(data + len)..(i + 1 + n).min(data + len)],
                    );
                    if let Some((k, v)) = entry.split_once('=') {
                        map.insert(k.to_ascii_lowercase(), v.to_string());
                    }
                    i += 1 + n;
                }
                txts.insert(owner.clone(), map);
            }
            SRV if lower.ends_with("._luch._tcp.local") => {
                if let Some(port) = u16_at(msg, data + 4) {
                    ports.insert(owner.clone(), port);
                }
            }
            _ => {}
        }
        at = data + len;
    }
    // A receiver may answer with only its TXT and SRV (a repeated announcement): those count too.
    for owner in txts.keys().chain(ports.keys()) {
        if !services.contains(owner) {
            services.push(owner.clone());
        }
    }
    services
        .into_iter()
        .filter_map(|instance| {
            let txt = txts.get(&instance).cloned().unwrap_or_default();
            if txt.get("v").is_some_and(|v| v != "0") {
                return None; // another protocol version
            }
            let label = instance
                .split("._luch")
                .next()
                .unwrap_or(&instance)
                .to_string();
            Some(Found {
                id: txt.get("id").cloned().unwrap_or_else(|| label.clone()),
                name: txt.get("name").cloned().unwrap_or(label),
                model: txt.get("model").cloned().unwrap_or_default(),
                to: SocketAddrV4::new(from, ports.get(&instance).copied().unwrap_or(CONTROL_PORT)),
                tls_port: txt.get("tls").and_then(|p| p.parse().ok()).unwrap_or(0),
            })
        })
        .collect()
}

/// Asks the LAN from each of `locals` (the LAN interfaces' addresses; none: the system's choice) and collects the
/// answers for `wait`, one per id. A PC with a VPN, a virtual machine's network or a capture driver has several
/// interfaces, and the system's choice for multicast is often not the Wi-Fi the TV is on.
pub fn browse(locals: &[Ipv4Addr], wait: Duration) -> std::io::Result<Vec<Found>> {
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
            let _ = s.send_to(&query(), &SocketAddrV4::new(GROUP, PORT).into());
        }
    };
    ask(&s);
    let until = Instant::now() + wait;
    let mut found: Vec<Found> = Vec::new();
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
        for f in parse(&buf[..n], *from.ip()) {
            match found.iter_mut().find(|x| x.id == f.id) {
                Some(x) => *x = f,
                None => found.push(f),
            }
        }
    }
    found.sort_by_key(|f| f.name.to_lowercase());
    Ok(found)
}

#[cfg(test)]
mod tests {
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
}
