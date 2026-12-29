//! Finding Luch receivers on the LAN: one mDNS question for `_luch._tcp.local` to the multicast group, and the
//! answers read for a moment (RFC 6762), over IPv4 (224.0.0.251) and IPv6 (ff02::fb on each LAN interface). Each
//! answer names the receiver (its TXT `name` and `id`) and its port (SRV); its addresses are its host's A and AAAA
//! records and where the answer came from, all kept in addr::order's order (PROTOCOL.md 2: IPv4 on this PC's LAN
//! first, then other IPv4, then a global IPv6, then link-local IPv6 with the interface it was heard on; none in this
//! PC's own virtual subnets), and a connection races them. Plain sockets, so it is tested off Windows too.
//!
//! The same question finds the TVs without Luch (tvs/mdns.rs): any DNS-SD service types can be asked at once, and
//! every service in an answer is read the same way (`services`).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
use std::time::{Duration, Instant};

use luch_proto::{CONTROL_PORT, SENDER_TYPE};

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const GROUP6: Ipv6Addr = Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0, 0xfb);
const PORT: u16 = 5353;
const A: u16 = 1;
const AAAA: u16 = 28;
const PTR: u16 = 12;
const TXT: u16 = 16;
const SRV: u16 = 33;
pub const LUCH: &str = "_luch._tcp";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub id: String,
    pub name: String,
    pub model: String,
    /// Its control address: IPv4, or IPv6 (a link-local one with its interface as the scope id). The first of
    /// `ways`.
    pub to: SocketAddr,
    /// Every address it was found at, in the order to try them (addr::order, PROTOCOL.md 2): a connection races
    /// them (addr::connect_raced), so one that refuses (an IPv6 address of a receiver listening on IPv4 alone) is not the
    /// end of it.
    pub ways: Vec<SocketAddr>,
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
    /// Its SRV target's A record when the answer has one, else where the answer came from (over IPv4; the
    /// unspecified address for an answer heard over IPv6 without an A record).
    pub address: Ipv4Addr,
    /// Every address it has, each with the interface it was heard on (Windows' interface number for an answer over
    /// IPv6, "" over IPv4): where the answer came from first (the address that surely reaches it: addr::pick takes the
    /// first of a rank), then its target's A and AAAA records (addr::pick's `found`).
    pub addresses: Vec<(IpAddr, String)>,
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

/// Every service of `types` one mDNS answer from `from` describes, with its TXT and SRV (and the A and AAAA records of
/// its target, when the answer carries them). A service may come with only its TXT and SRV (a repeated
/// announcement): it counts too. An answer heard over IPv6 comes from a link-local address with the interface's
/// scope: that interface is also where its target's link-local addresses are.
pub fn services(msg: &[u8], from: SocketAddr, types: &[&str]) -> Vec<Service> {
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
    let mut all: HashMap<String, Vec<IpAddr>> = HashMap::new();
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
                let a = Ipv4Addr::new(b[0], b[1], b[2], b[3]);
                hosts.entry(owner.to_ascii_lowercase()).or_insert(a);
                all.entry(owner.to_ascii_lowercase())
                    .or_default()
                    .push(a.into());
            }
            AAAA if len == 16 => {
                let b: [u8; 16] = msg[data..data + 16].try_into().unwrap_or_default();
                all.entry(owner.to_ascii_lowercase())
                    .or_default()
                    .push(Ipv6Addr::from(b).into());
            }
            _ => {}
        }
        at = data + len;
    }
    // The interface an answer over IPv6 came on: its link-local addresses are reached there.
    let iface = match from {
        SocketAddr::V6(f) if f.scope_id() != 0 => f.scope_id().to_string(),
        _ => String::new(),
    };
    let from_ip = crate::addr::canonical(from.ip());
    let heard_on = |a: &IpAddr| {
        if a.is_ipv6() {
            iface.clone()
        } else {
            String::new()
        }
    };
    order
        .into_iter()
        .filter_map(|full| {
            let (instance, kind) = of(&full)?;
            let (port, target) = srvs.get(&full).cloned().unwrap_or_default();
            let mut addresses: Vec<(IpAddr, String)> = vec![(from_ip, heard_on(&from_ip))];
            for a in all.get(&target).into_iter().flatten() {
                if *a != from_ip {
                    addresses.push((*a, heard_on(a)));
                }
            }
            let from_v4 = match from_ip {
                IpAddr::V4(a) => a,
                IpAddr::V6(_) => Ipv4Addr::UNSPECIFIED,
            };
            Some(Service {
                instance,
                kind,
                port,
                txt: txts.get(&full).cloned().unwrap_or_default(),
                address: hosts.get(&target).copied().unwrap_or(from_v4),
                addresses,
            })
        })
        .collect()
}

/// The receivers one mDNS answer from `from` describes: every `_luch._tcp` service in it with its TXT and SRV, at
/// its addresses in addr::order's order.
pub fn parse(msg: &[u8], from: SocketAddr) -> Vec<Found> {
    heard(msg, from, LUCH, &|_| true, &[])
        .into_iter()
        .map(|(f, _)| f)
        .collect()
}

/// The ask port of a sender's TXT (PROTOCOL.md 1a, 4n) when it takes requests for its screen: `asks` left out, or
/// with `screen` in it.
fn ask_port(txt: &HashMap<String, String>) -> Option<u16> {
    let screen = txt
        .get("asks")
        .is_none_or(|a| a.split(',').any(|w| w.trim() == "screen"));
    let port = txt.get("ask")?.trim().parse().ok()?;
    (screen && port != 0).then_some(port)
}

/// `parse` for `kind` (a sender, `_luchsrc._tcp`, is listed at its ask port, one without it is not), each with all its addresses (to pick again with those of another answer), but those
/// `on_lan` says are on none of this PC's LANs: an address of the receiver's other network (a second adapter, a
/// VPN of its own) or of the family this PC has no LAN in is no way to it. Where the answer came from is always one,
/// and so is a link-local IPv6 address heard over IPv6 (its interface is known). `own`: this PC's own addresses
/// (addr::order: one in a virtual adapter's subnet here is left out).
fn heard(
    msg: &[u8],
    from: SocketAddr,
    kind: &str,
    on_lan: &dyn Fn(&IpAddr) -> bool,
    own: &[crate::addr::Own],
) -> Vec<(Found, Vec<(IpAddr, String)>)> {
    let from_ip = crate::addr::canonical(from.ip());
    services(msg, from, &[kind])
        .into_iter()
        .filter_map(|mut s| {
            if s.txt.get("v").is_some_and(|v| v != "0") {
                return None; // another protocol version
            }
            s.addresses.retain(|(a, i)| {
                *a == from_ip
                    || (crate::addr::is_link_local(a) && a.is_ipv6() && !i.is_empty())
                    || on_lan(a)
            });
            // A global IPv6 address is reached through the interface it was heard on (addr::connect).
            for (a, i) in &s.addresses {
                if let (IpAddr::V6(v6), Ok(i)) = (a, i.parse()) {
                    if !crate::addr::is_link_local_v6(v6) {
                        crate::addr::remember_interface(*v6, i);
                    }
                }
            }
            let port = match s.port {
                _ if kind == SENDER_TYPE => ask_port(&s.txt)?,
                0 => CONTROL_PORT,
                p => p,
            };
            let ways = reach_all(&s.addresses, port, own);
            let to = *ways.first()?;
            Some((
                Found {
                    id: s
                        .txt
                        .get("id")
                        .cloned()
                        .unwrap_or_else(|| s.instance.clone()),
                    name: s.txt.get("name").cloned().unwrap_or(s.instance),
                    model: s.txt.get("model").cloned().unwrap_or_default(),
                    to,
                    ways,
                    tls_port: s.txt.get("tls").and_then(|p| p.parse().ok()).unwrap_or(0),
                },
                s.addresses,
            ))
        })
        .collect()
}

/// The address to connect to first of a receiver's `addresses` (addr::pick), on `port`.
pub fn reach(addresses: &[(IpAddr, String)], port: u16) -> Option<SocketAddr> {
    reach_all(addresses, port, &[]).into_iter().next()
}

/// Every address worth trying of a receiver's `addresses`, in the order tried (addr::order with this PC's own
/// addresses `own`), on `port`.
pub fn reach_all(
    addresses: &[(IpAddr, String)],
    port: u16,
    own: &[crate::addr::Own],
) -> Vec<SocketAddr> {
    let texts: Vec<(String, &str)> = addresses
        .iter()
        .map(|(a, i)| (a.to_string(), i.as_str()))
        .collect();
    let found: Vec<(&str, &str)> = texts.iter().map(|(a, i)| (a.as_str(), *i)).collect();
    crate::addr::order(&found, own)
        .iter()
        .filter_map(|a| crate::addr::socket_addr(a, port))
        .collect()
}

/// Asks the LAN from each of `locals` (the LAN interfaces' addresses; none: the system's choice) and collects the
/// answers for `wait`, one per id. A PC with a VPN, a virtual machine's network or a capture driver has several
/// interfaces, and the system's choice for multicast is often not the Wi-Fi the TV is on.
pub fn browse(locals: &[Ipv4Addr], wait: Duration) -> std::io::Result<Vec<Found>> {
    browse_both(locals, &[], &|_| true, &[], wait)
}

/// `browse` over IPv6 too, on the LAN interfaces numbered `v6` (ff02::fb joined on each): a receiver's addresses of
/// every answer are put together, those `on_lan` says are on one of this PC's LANs, and put in the order to try them
/// with this PC's own addresses `own` (PROTOCOL.md 2). Each receiver's addresses are what a connection to it races
/// (addr::remember_ways).
pub fn browse_both(
    locals: &[Ipv4Addr],
    v6: &[u32],
    on_lan: &dyn Fn(&IpAddr) -> bool,
    own: &[crate::addr::Own],
    wait: Duration,
) -> std::io::Result<Vec<Found>> {
    let found = browse_kind(LUCH, locals, v6, on_lan, own, wait)?;
    for f in &found {
        crate::addr::remember_ways(&f.id, &f.ways);
    }
    Ok(without_own(found, own_id("receiver-id").as_deref()))
}

/// `browse_both` for the senders that show their screen when asked (PROTOCOL.md 4n), each at its ask port, never this
/// PC itself. Their addresses are not remembered: a computer that is a receiver too has the same ones.
pub fn browse_senders(
    locals: &[Ipv4Addr],
    v6: &[u32],
    on_lan: &dyn Fn(&IpAddr) -> bool,
    own: &[crate::addr::Own],
    wait: Duration,
) -> std::io::Result<Vec<Found>> {
    let found = browse_kind(SENDER_TYPE, locals, v6, on_lan, own, wait)?;
    Ok(without_own(found, own_id("sender-id").as_deref()))
}

fn browse_kind(
    kind: &str,
    locals: &[Ipv4Addr],
    v6: &[u32],
    on_lan: &dyn Fn(&IpAddr) -> bool,
    own: &[crate::addr::Own],
    wait: Duration,
) -> std::io::Result<Vec<Found>> {
    let mut found: Vec<(Found, Vec<(IpAddr, String)>)> = Vec::new();
    listen(locals, v6, &[kind], wait, |msg, from| {
        merge(&mut found, heard(msg, from, kind, on_lan, own), own);
    })?;
    let mut found: Vec<Found> = found.into_iter().map(|(f, _)| f).collect();
    found.sort_by_key(|f| f.name.to_lowercase());
    Ok(found)
}

/// What one answer said of each receiver, put with what earlier ones said: the newest name and port, the addresses
/// of all, put in order again (`own`: this PC's own addresses).
fn merge(
    found: &mut Vec<(Found, Vec<(IpAddr, String)>)>,
    new: Vec<(Found, Vec<(IpAddr, String)>)>,
    own: &[crate::addr::Own],
) {
    for (f, addrs) in new {
        match found.iter_mut().find(|(x, _)| x.id == f.id) {
            Some((x, known)) => {
                for a in addrs {
                    if !known.contains(&a) {
                        known.push(a);
                    }
                }
                let port = f.to.port();
                let ways = reach_all(known, port, own);
                *x = Found {
                    to: ways.first().copied().unwrap_or(f.to),
                    ways: if ways.is_empty() {
                        f.ways.clone()
                    } else {
                        ways
                    },
                    ..f
                };
            }
            None => found.push((f, addrs)),
        }
    }
}

/// This PC's own receiver ("Receive on this PC", win/receive.rs) is not one to show on: it would show the screen
/// inside itself. It answers whenever it runs, so it is told apart by its id, as the Mac does.
fn without_own(found: Vec<Found>, own: Option<&str>) -> Vec<Found> {
    found
        .into_iter()
        .filter(|f| Some(f.id.as_str()) != own)
        .collect()
}

/// An id this PC announces (`%APPDATA%\Luch\receiver-id`, `sender-id`), only read: none where it never did.
fn own_id(file: &str) -> Option<String> {
    let file = std::path::PathBuf::from(std::env::var_os("APPDATA")?)
        .join("Luch")
        .join(file);
    let id = std::fs::read_to_string(file).ok()?;
    Some(id.trim().to_string()).filter(|s| !s.is_empty())
}

/// `browse` for any service types: every service heard within `wait`, the newest answer of each instance kept.
/// IPv4 only: the TVs without Luch (tvs/) are reached at `Service::address`, and their own protocols (Cast, AirPlay,
/// DLNA) are not taken over IPv6 here.
pub fn browse_services(
    locals: &[Ipv4Addr],
    types: &[&str],
    wait: Duration,
) -> std::io::Result<Vec<Service>> {
    let mut found: Vec<Service> = Vec::new();
    listen(locals, &[], types, wait, |msg, from| {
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
                    x.addresses = s.addresses;
                }
                None => found.push(s),
            }
        }
    })?;
    Ok(found)
}

/// Sends the question for `types` from each of `locals` (IPv4) and on each interface of `v6` (IPv6), again
/// halfway, and hands every answer to `heard` for `wait`.
fn listen(
    locals: &[Ipv4Addr],
    v6: &[u32],
    types: &[&str],
    wait: Duration,
    mut heard: impl FnMut(&[u8], SocketAddr),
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
    // IPv6: one socket joined on each LAN interface; none where IPv6 is off or no LAN has it.
    let s6 = (!v6.is_empty()).then(|| listen6(v6)).and_then(|r| {
        r.map_err(|e| eprintln!("[luch-win] mDNS over IPv6: {e}"))
            .ok()
    });
    let ask = |s: Option<&Socket>, s6: Option<&Socket>| {
        if let Some(s) = s {
            for i in &ifaces {
                if let Some(ip) = i {
                    if s.set_multicast_if_v4(ip).is_err() {
                        continue;
                    }
                }
                let _ = s.send_to(&question(types), &SocketAddrV4::new(GROUP, PORT).into());
            }
        }
        if let Some(s6) = s6 {
            for &i in v6 {
                if s6.set_multicast_if_v6(i).is_ok() {
                    let _ = s6.send_to(
                        &question(types),
                        &SocketAddrV6::new(GROUP6, PORT, 0, i).into(),
                    );
                }
            }
        }
    };
    ask(Some(&s), s6.as_ref());
    let until = Instant::now() + wait;
    let mut buf = [0u8; 9000];
    let mut asked_again = false;
    let v4: UdpSocket = s.into();
    // The IPv6 socket is dropped when it fails: IPv4's answers go on.
    let mut v6s: Option<UdpSocket> = s6.map(Into::into);
    while let Some(left) = until.checked_duration_since(Instant::now()) {
        // A second question halfway: one lost datagram on Wi-Fi should not hide a TV.
        if !asked_again && left < wait / 2 {
            asked_again = true;
            let again = |u: &UdpSocket| u.try_clone().ok().map(Socket::from);
            ask(again(&v4).as_ref(), v6s.as_ref().and_then(again).as_ref());
        }
        // Each socket is read in turn for a moment when there are two.
        let slice = if v6s.is_some() {
            Duration::from_millis(25)
        } else {
            left
        };
        let timeout = left.min(slice).max(Duration::from_millis(1));
        let quiet = |e: &std::io::Error| {
            matches!(
                e.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            )
        };
        v4.set_read_timeout(Some(timeout))?;
        match v4.recv_from(&mut buf) {
            Ok((n, from)) => heard(&buf[..n], from),
            Err(e) if quiet(&e) => {}
            Err(e) => return Err(e),
        }
        if let Some(u) = &v6s {
            let got = u
                .set_read_timeout(Some(timeout))
                .and_then(|_| u.recv_from(&mut buf));
            match got {
                Ok((n, from)) => heard(&buf[..n], from),
                Err(e) if quiet(&e) => {}
                Err(e) => {
                    eprintln!("[luch-win] mDNS over IPv6 stopped: {e}");
                    v6s = None;
                }
            }
        }
    }
    Ok(())
}

/// The IPv6 socket of `listen`: port 5353 shared, ff02::fb joined on each interface of `v6`.
fn listen6(v6: &[u32]) -> std::io::Result<socket2::Socket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_only_v6(true)?;
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    let _ = s.set_reuse_port(true);
    s.bind(&SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, PORT, 0, 0).into())?;
    let joined = v6
        .iter()
        .filter(|&&i| s.join_multicast_v6(&GROUP6, i).is_ok())
        .count();
    if joined == 0 {
        return Err(std::io::Error::other("no interface took ff02::fb"));
    }
    s.set_multicast_loop_v6(false)?;
    Ok(s)
}

#[cfg(test)]
mod tests {
    #[test]
    fn this_pcs_own_receiver_is_not_listed() {
        let at = |id: &str, name: &str| Found {
            id: id.into(),
            name: name.into(),
            model: String::new(),
            to: "192.168.1.88:47800".parse().unwrap(),
            ways: vec!["192.168.1.88:47800".parse().unwrap()],
            tls_port: 0,
        };
        let heard = vec![at("own-id", "Station"), at("tv-id", "MoGo")];
        let names = |v: Vec<Found>| v.into_iter().map(|f| f.name).collect::<Vec<_>>();
        assert_eq!(names(without_own(heard.clone(), Some("own-id"))), ["MoGo"]);
        assert_eq!(names(without_own(heard, None)), ["Station", "MoGo"]);
    }

    use super::*;

    /// A sender's answer with this TXT.
    fn sender(txt: &[&str]) -> Vec<u8> {
        let mut m = vec![0, 0, 0x84, 0, 0, 0, 0, 2, 0, 0, 0, 0];
        let mut owner = Vec::new();
        label_name(&mut owner, "Laptop._luchsrc._tcp.local");
        let mut srv = vec![0, 0, 0, 0, 0, 9];
        label_name(&mut srv, "laptop.local");
        record(&mut m, &owner, SRV, &srv);
        let mut data = Vec::new();
        for e in txt {
            data.push(e.len() as u8);
            data.extend_from_slice(e.as_bytes());
        }
        record(&mut m, &owner, TXT, &data);
        m
    }

    #[test]
    fn a_sender_that_shows_its_screen_when_asked_is_listed_at_its_ask_port_but_not_this_pc() {
        let from: SocketAddr = "192.168.1.20:5353".parse().unwrap();
        let list = |txt: &[&str]| -> Vec<Found> {
            heard(&sender(txt), from, SENDER_TYPE, &|_| true, &[])
                .into_iter()
                .map(|(f, _)| f)
                .collect()
        };
        let base = ["v=0", "id=laptop-id", "name=Linux Laptop"];
        let with = |more: &[&'static str]| list(&[&base[..], more].concat());
        let got = with(&["ask=47804"]);
        assert_eq!(got.len(), 1);
        assert_eq!(
            (got[0].id.as_str(), got[0].name.as_str()),
            ("laptop-id", "Linux Laptop")
        );
        assert_eq!(got[0].to, "192.168.1.20:47804".parse().unwrap());
        assert_eq!(with(&["ask=47804", "asks=report,screen"]).len(), 1);
        assert!(with(&["ask=47804", "asks=report"]).is_empty());
        assert!(with(&["ask=0"]).is_empty());
        assert!(with(&[]).is_empty(), "takes no requests");
        assert!(without_own(got, Some("laptop-id")).is_empty(), "this PC");
    }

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

    fn lo() -> SocketAddr {
        "127.0.0.1:5353".parse().unwrap()
    }

    /// `answer()` with the host's address records after it.
    fn answer_with(records: &[(u16, &[u8])]) -> Vec<u8> {
        let mut m = answer();
        let n = u16::from_be_bytes([m[10], m[11]]) + records.len() as u16;
        m[10..12].copy_from_slice(&n.to_be_bytes());
        let mut host = Vec::new();
        label_name(&mut host, "Android.local");
        for (kind, data) in records {
            record(&mut m, &host, *kind, data);
        }
        m
    }

    fn v6(s: &str) -> [u8; 16] {
        s.parse::<Ipv6Addr>().unwrap().octets()
    }

    /// An answer over IPv4 with A and AAAA records: the IPv4 address is taken (PROTOCOL.md 2).
    #[test]
    fn a_dual_stack_receiver_is_reached_over_ipv4() {
        let m = answer_with(&[(AAAA, &v6("2001:db8::20")), (A, &[192, 168, 1, 20])]);
        let f = parse(&m, "192.168.1.20:5353".parse().unwrap());
        assert_eq!(f[0].to, "192.168.1.20:41395".parse().unwrap());
    }

    /// On an IPv6-only network: the global address of the AAAA records, else the link-local one, scoped to the
    /// interface the answer came on.
    #[test]
    fn an_ipv6_only_receiver_is_reached_at_its_global_else_link_local_address() {
        let from: SocketAddr = SocketAddrV6::new("fe80::1c2b".parse().unwrap(), 5353, 0, 12).into();
        let m = answer_with(&[(AAAA, &v6("fe80::1c2b")), (AAAA, &v6("2001:db8::20"))]);
        assert_eq!(
            parse(&m, from)[0].to,
            "[2001:db8::20]:41395".parse().unwrap()
        );
        let only = answer_with(&[(AAAA, &v6("fe80::1c2b"))]);
        let to = parse(&only, from)[0].to;
        assert_eq!(to.to_string(), "[fe80::1c2b%12]:41395");
        // No address records at all: where the answer came from.
        assert_eq!(
            parse(&answer(), from)[0].to.to_string(),
            "[fe80::1c2b%12]:41395"
        );
    }

    /// The same receiver heard over IPv6 and then over IPv4: its IPv4 address, whichever answer came first.
    #[test]
    fn answers_of_both_families_are_put_together() {
        let from6: SocketAddr =
            SocketAddrV6::new("fe80::1c2b".parse().unwrap(), 5353, 0, 12).into();
        let mut found = Vec::new();
        let any = |_: &IpAddr| true;
        merge(&mut found, heard(&answer(), from6, LUCH, &any, &[]), &[]);
        merge(
            &mut found,
            heard(
                &answer(),
                "192.168.1.20:5353".parse().unwrap(),
                LUCH,
                &any,
                &[],
            ),
            &[],
        );
        merge(&mut found, heard(&answer(), from6, LUCH, &any, &[]), &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0.to, "192.168.1.20:41395".parse().unwrap());
    }

    /// A receiver with two networks lists both A records: the one the answer came from is taken (it surely reaches
    /// it), not the first listed.
    #[test]
    fn the_address_the_answer_came_from_goes_first_of_its_rank() {
        let m = answer_with(&[(A, &[10, 0, 0, 5]), (A, &[192, 168, 1, 20])]);
        let f = parse(&m, "192.168.1.20:5353".parse().unwrap());
        assert_eq!(f[0].to, "192.168.1.20:41395".parse().unwrap());
    }

    /// Addresses on none of this PC's LANs are left out: an IPv6-only PC hearing a dual-stack receiver takes its
    /// global IPv6 address on the PC's prefix, not its IPv4 one, and its link-local one (with the interface heard on)
    /// when nothing else is on a LAN here.
    #[test]
    fn addresses_off_this_pcs_lans_are_left_out() {
        let from6: SocketAddr =
            SocketAddrV6::new("fe80::1c2b".parse().unwrap(), 5353, 0, 12).into();
        let m = answer_with(&[
            (A, &[192, 168, 1, 20]),
            (AAAA, &v6("2001:db8:0:9::20")),
            (AAAA, &v6("2001:db8::20")),
        ]);
        let ipv6_only = |a: &IpAddr| match a {
            IpAddr::V6(v) => v.segments()[..4] == [0x2001, 0xdb8, 0, 0],
            IpAddr::V4(_) => false,
        };
        let f = heard(&m, from6, LUCH, &ipv6_only, &[]);
        assert_eq!(f[0].0.to, "[2001:db8::20]:41395".parse().unwrap());
        assert!(f[0].1.iter().all(|(a, _)| a.is_ipv6()), "{:?}", f[0].1);
        let none = heard(&m, from6, LUCH, &|_| false, &[]);
        assert_eq!(none[0].0.to.to_string(), "[fe80::1c2b%12]:41395");
        // Over IPv4 the answer's own address stays whatever the LANs say.
        let f4 = heard(
            &m,
            "192.168.1.20:5353".parse().unwrap(),
            LUCH,
            &|_| false,
            &[],
        );
        assert_eq!(f4[0].0.to, "192.168.1.20:41395".parse().unwrap());
    }

    /// The field report: a receiver on a PC with Docker heard over IPv6 announces its Docker bridge's IPv4 address
    /// and its Wi-Fi's IPv6 ones. Every address is kept, in the order to try them (its LAN IPv4 first, the bridge's
    /// left out where it is this PC's own virtual subnet too), and a connection races them.
    #[test]
    fn every_address_is_kept_in_the_order_tried() {
        let from6: SocketAddr =
            SocketAddrV6::new("fe80::1c78".parse().unwrap(), 5353, 0, 12).into();
        let m = answer_with(&[
            (AAAA, &v6("2001:db8::26")),
            (A, &[172, 17, 0, 1]),
            (A, &[192, 168, 0, 26]),
        ]);
        let own = [
            crate::addr::Own {
                ip: "192.168.0.10".parse().unwrap(),
                prefix: 24,
                lan: true,
            },
            crate::addr::Own {
                ip: "172.17.0.1".parse().unwrap(),
                prefix: 16,
                lan: false,
            },
        ];
        let f = heard(&m, from6, LUCH, &|_| true, &own);
        let ways: Vec<String> = f[0].0.ways.iter().map(|w| w.to_string()).collect();
        assert_eq!(
            ways,
            [
                "192.168.0.26:41395",
                "[2001:db8::26]:41395",
                "[fe80::1c78%12]:41395"
            ]
        );
        assert_eq!(f[0].0.to, f[0].0.ways[0]);
        // No own addresses known: the bridge's is tried too, after the LAN's of its rank.
        let all = heard(&m, from6, LUCH, &|_| true, &[]);
        assert_eq!(all[0].0.ways.len(), 4);
        assert_eq!(all[0].0.ways[1].to_string(), "192.168.0.26:41395");
    }

    #[test]
    fn the_question_asks_for_luch_receivers() {
        let q = query();
        assert_eq!(&q[4..6], &[0, 1]);
        assert_eq!(name(&q, 12).unwrap().0, "_luch._tcp.local");
    }

    #[test]
    fn an_answer_gives_the_receiver_its_name_and_port() {
        let found = parse(&answer(), "192.168.1.20:5353".parse().unwrap());
        assert_eq!(
            found,
            vec![Found {
                id: "6568013f".into(),
                name: "Pixel 10 Pro XL (dev)".into(),
                model: "Google Pixel".into(),
                to: "192.168.1.20:41395".parse().unwrap(),
                ways: vec!["192.168.1.20:41395".parse().unwrap()],
                tls_port: 47802,
            }]
        );
    }

    #[test]
    fn questions_and_broken_answers_give_nothing() {
        assert!(parse(&query(), lo()).is_empty());
        let a = answer();
        for cut in [3, 12, 30, a.len() - 5] {
            let _ = parse(&a[..cut], lo()); // no panic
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

        let heard = services(&m, "192.168.1.99:5353".parse().unwrap(), &types);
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
        assert!(services(&m, lo(), &["_raop._tcp"]).is_empty());
        assert!(services(&answer(), lo(), &types).is_empty());
    }
}
