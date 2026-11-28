//! Finding receivers the way the Mac app and luchd climb their ladder: mDNS first, and when it finds nothing (a
//! network that drops multicast, a guest Wi-Fi), every address of each LAN asked on the control port with a probe
//! hello (PROTOCOL.md 1b), which a receiver answers without asking its person anything and without keeping it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use luch_proto::{control, CONTROL_PORT, MAX_LINE, VERSION as PROTOCOL_VERSION};
use serde_json::{json, Value};

use crate::mdns::{self, Found};

/// How the receivers were found, for `luch-win list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Mdns,
    Scan,
}

const CONNECT: Duration = Duration::from_millis(400);
const WELCOME: Duration = Duration::from_millis(1500);
/// Addresses asked at once in a sweep.
const AT_ONCE: usize = 64;

/// A receiver from a probe's welcome: only a welcome of this protocol with an id counts.
pub fn from_welcome(w: &Value, to: SocketAddrV4) -> Option<Found> {
    if w["t"] != "welcome" || w["v"].as_u64() != Some(PROTOCOL_VERSION as u64) {
        return None;
    }
    let id = w["id"].as_str().filter(|s| !s.is_empty())?;
    Some(Found {
        id: id.into(),
        name: w["name"].as_str().unwrap_or(id).into(),
        model: w["model"].as_str().unwrap_or("").into(),
        to,
        tls_port: w["tls_port"].as_u64().unwrap_or(0) as u16,
    })
}

/// Who is at `to`: a probe hello, its welcome, a bye.
pub fn probe(to: SocketAddrV4, me: (&str, &str)) -> Option<Found> {
    let s = TcpStream::connect_timeout(&to.into(), CONNECT).ok()?;
    s.set_read_timeout(Some(WELCOME)).ok()?;
    s.set_write_timeout(Some(WELCOME)).ok()?;
    let mut hello = control::hello(me.0, me.1, &[]);
    hello["probe"] = json!(true);
    (&s).write_all(control::line(&hello).as_bytes()).ok()?;
    let mut line = String::new();
    if BufReader::new((&s).take(MAX_LINE as u64))
        .read_line(&mut line)
        .ok()?
        == 0
    {
        return None;
    }
    let _ = (&s).write_all(control::line(&json!({"t": "bye"})).as_bytes());
    from_welcome(&serde_json::from_str(&line).ok()?, to)
}

/// The addresses of `local`'s /24 but its own, the network and the broadcast address.
pub fn neighbours(local: Ipv4Addr) -> Vec<Ipv4Addr> {
    let o = local.octets();
    (1..255u8)
        .map(|last| Ipv4Addr::new(o[0], o[1], o[2], last))
        .filter(|ip| *ip != local)
        .collect()
}

/// Every address of each local /24 probed, `AT_ONCE` at a time.
pub fn sweep(locals: &[Ipv4Addr], me: (&str, &str)) -> Vec<Found> {
    let targets: Vec<Ipv4Addr> = locals.iter().flat_map(|l| neighbours(*l)).collect();
    let queue = Arc::new(Mutex::new(targets));
    let found = Arc::new(Mutex::new(Vec::new()));
    let me = (me.0.to_string(), me.1.to_string());
    let workers: Vec<_> = (0..AT_ONCE)
        .map(|_| {
            let (queue, found, me) = (queue.clone(), found.clone(), me.clone());
            std::thread::spawn(move || loop {
                let Some(ip) = queue.lock().unwrap().pop() else {
                    return;
                };
                if let Some(f) = probe(SocketAddrV4::new(ip, CONTROL_PORT), (&me.0, &me.1)) {
                    found.lock().unwrap().push(f);
                }
            })
        })
        .collect();
    for w in workers {
        let _ = w.join();
    }
    let mut out = std::mem::take(&mut *found.lock().unwrap());
    out.sort_by_key(|f| f.name.to_lowercase());
    out
}

/// mDNS over every LAN interface; the sweep only if it found nobody.
pub fn all(locals: &[Ipv4Addr], me: (&str, &str)) -> Vec<(Found, Via)> {
    let heard = mdns::browse(locals, Duration::from_millis(2500)).unwrap_or_default();
    if !heard.is_empty() {
        return heard.into_iter().map(|f| (f, Via::Mdns)).collect();
    }
    sweep(locals, me)
        .into_iter()
        .map(|f| (f, Via::Scan))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn a_sweep_asks_every_neighbour_but_itself() {
        let n = neighbours(Ipv4Addr::new(192, 168, 1, 20));
        assert_eq!(n.len(), 253);
        assert!(!n.contains(&Ipv4Addr::new(192, 168, 1, 20)));
        assert!(
            !n.contains(&Ipv4Addr::new(192, 168, 1, 0))
                && !n.contains(&Ipv4Addr::new(192, 168, 1, 255))
        );
    }

    #[test]
    fn only_a_welcome_of_this_protocol_with_an_id_is_a_receiver() {
        let to: SocketAddrV4 = "192.168.1.5:47800".parse().unwrap();
        let w =
            json!({"t": "welcome", "v": PROTOCOL_VERSION, "id": "abc", "name": "Living room TV"});
        assert_eq!(from_welcome(&w, to).unwrap().name, "Living room TV");
        assert!(from_welcome(&json!({"t": "welcome", "v": 99, "id": "abc"}), to).is_none());
        assert!(from_welcome(&json!({"t": "welcome", "v": PROTOCOL_VERSION}), to).is_none());
    }

    /// A receiver that answers a probe hello: it must be a probe, and nothing is asked of its person.
    #[test]
    fn a_probe_says_it_is_one_and_reads_the_welcome() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = match l.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            let hello: Value = serde_json::from_str(&line).unwrap();
            let w = json!({"t": "welcome", "v": PROTOCOL_VERSION, "id": "tv-1", "name": "Pixel", "probe": true});
            (&s).write_all(control::line(&w).as_bytes()).unwrap();
            hello
        });
        let f = probe(to, ("pc-1", "Windows PC")).unwrap();
        assert_eq!(
            (f.id.as_str(), f.name.as_str(), f.to),
            ("tv-1", "Pixel", to)
        );
        let hello = tv.join().unwrap();
        assert_eq!(hello["probe"], true);
        assert_eq!(hello["want"], json!([]));
    }

    #[test]
    fn nobody_there_is_nothing() {
        // A port nothing listens on: refused at once.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = match l.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        drop(l);
        assert!(probe(to, ("pc-1", "Windows PC")).is_none());
    }
}
