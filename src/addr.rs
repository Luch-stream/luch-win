//! Addresses of both families (PROTOCOL.md 1e, 2): how a link's host is read and written, which of a receiver's
//! addresses is taken, what limits count a peer by, and the sockets that take either family. The same rule as
//! luch-mac's LuchProto/Address.swift and luch-parity's runner/addresses.py; spec/addresses.json (a copy in
//! addr_cases.json) is its test. Kept to plain std types (IpAddr, SocketAddr, strings), so that luch-proto can take
//! it over as it is.

use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, TcpListener, TcpStream, UdpSocket};
use std::time::Duration;

/// Names that are never a LAN with a TV on it: VPNs and other tunnels, cellular links, the networks of containers
/// and virtual machines (PROTOCOL.md 1b; luch-parity spec/sweep.json `not_a_lan`). Windows names its adapters
/// otherwise ("Wi-Fi", "Ethernet 2"): there the adapter's type decides (find::sweepable), and the zone a receiver is
/// reached with is the interface's number.
pub const NOT_A_LAN: [&str; 36] = [
    "tun",
    "tap",
    "wg",
    "ppp",
    "ipsec",
    "utun",
    "gif",
    "stf",
    "tailscale",
    "zt",
    "nordlynx",
    "proton",
    "docker",
    "br-",
    "veth",
    "virbr",
    "lxc",
    "podman",
    "vmnet",
    "vboxnet",
    "awdl",
    "llw",
    "anpi",
    "rmnet",
    "r_rmnet",
    "rev_rmnet",
    "v4-",
    "clat",
    "ccmni",
    "pdp",
    "seth_lte",
    "wwan",
    "epdg",
    "dummy",
    "sit",
    "ip6tnl",
];

/// Apple's peer-to-peer Wi-Fi: no LAN, but a service found on it is reached there with its IPv6 link-local address.
/// Windows has none; the rule takes it all the same, as the spec says.
pub const PEER_TO_PEER: [&str; 2] = ["awdl", "llw"];

/// fe80::/10.
pub fn is_link_local_v6(a: &Ipv6Addr) -> bool {
    a.segments()[0] & 0xffc0 == 0xfe80
}

/// 169.254/16 or fe80::/10.
pub fn is_link_local(a: &IpAddr) -> bool {
    match a {
        IpAddr::V4(a) => a.is_link_local(),
        IpAddr::V6(a) => is_link_local_v6(a),
    }
}

/// An IPv4-mapped IPv6 address (`::ffff:a.b.c.d`, what a dual-stack socket says an IPv4 peer as) is the IPv4 one.
pub fn canonical(a: IpAddr) -> IpAddr {
    a.to_canonical()
}

/// The same, for a socket address; its port and an IPv6 one's scope kept.
pub fn canonical_sock(a: SocketAddr) -> SocketAddr {
    match canonical(a.ip()) {
        IpAddr::V4(v4) => SocketAddr::new(IpAddr::V4(v4), a.port()),
        IpAddr::V6(_) => a,
    }
}

/// An address of either family with its zone: `192.168.1.20`, `2001:db8::20`, `fe80::1%en0`, the same in brackets.
/// None for a name, an IPv4 address with a zone, an empty zone or anything else. An IPv4-mapped one is the IPv4 one
/// (its zone dropped).
pub fn parse_zoned(text: &str) -> Option<(IpAddr, String)> {
    let mut t = text;
    if t.starts_with('[') || t.ends_with(']') {
        t = t.strip_prefix('[')?.strip_suffix(']')?;
    }
    let (a, zone) = match t.split_once('%') {
        Some((a, z)) if !z.is_empty() && !z.contains('%') => (a, z),
        Some(_) => return None,
        None => (t, ""),
    };
    if !a.contains(':') {
        if !zone.is_empty() {
            return None;
        }
        return a.parse().ok().map(|a| (IpAddr::V4(a), String::new()));
    }
    let ip = IpAddr::V6(a.parse().ok()?);
    let c = canonical(ip);
    Some(if c.is_ipv4() {
        (c, String::new())
    } else {
        (ip, zone.to_string())
    })
}

/// What a link names as its host: the address without its zone (a zone names the receiver's own interface, which
/// means nothing here); None for a name or the unspecified address.
pub fn host(text: &str) -> Option<IpAddr> {
    parse_zoned(text)
        .map(|(a, _)| a)
        .filter(|a| !a.is_unspecified())
}

/// How a URL or a QR link names `a` (RFC 3986): IPv4 as it is, IPv6 in brackets (RFC 5952), never a zone.
pub fn url_host(a: IpAddr) -> String {
    match canonical(a) {
        IpAddr::V4(a) => a.to_string(),
        IpAddr::V6(a) => format!("[{a}]"),
    }
}

/// `url_host` of an address written as text, its zone left out (spec/addresses.json `hosts`).
pub fn write_host(address: &str) -> Option<String> {
    parse_zoned(address).map(|(a, _)| url_host(a))
}

/// The address a receiver tells others to reach it at (its QR link's `host=`, PROTOCOL.md 1e), of its LAN
/// addresses, each with whether it is temporary (RFC 4941): IPv4 first (outside 169.254/16); IPv6 only without one
/// (an IPv6-only network): a stable global or unique-local address, else its link-local one. Written by `url_host`
/// (brackets, no zone).
pub fn own_host(addrs: &[(IpAddr, bool)]) -> Option<IpAddr> {
    addrs
        .iter()
        .map(|(a, temporary)| (canonical(*a), *temporary))
        .filter_map(|(a, temporary)| {
            let rank = match a {
                _ if a.is_loopback() || a.is_unspecified() => return None,
                IpAddr::V4(_) if is_link_local(&a) => return None,
                IpAddr::V4(_) => 0,
                // A temporary address rotates: never one to tell others.
                IpAddr::V6(_) if is_link_local(&a) => 2,
                IpAddr::V6(_) if temporary => return None,
                IpAddr::V6(_) => 1,
            };
            Some((rank, a))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, a)| a)
}

/// `host:port` for a log or a person: `[2001:db8::20]:47800`, a zone kept (`[fe80::1%12]:47800`). SocketAddr's own
/// Display says the same.
pub fn host_port(a: SocketAddr) -> String {
    a.to_string()
}

/// Percent-decoding of a query value (`%25` is the `%` of a zone); bytes that are not UTF-8 make it None.
fn unquote(v: &str) -> Option<String> {
    let b = v.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(x) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).ok()?, 16) {
                out.push(x);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// A port written as digits alone (no sign, no spaces), 1..65535.
fn port(v: &str) -> Option<u16> {
    if v.is_empty() || !v.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    v.parse::<u32>()
        .ok()
        .filter(|p| (1..65536).contains(p))
        .map(|p| p as u16)
}

/// What a QR link or a person's text says (PROTOCOL.md 1e).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadLink {
    pub host: IpAddr,
    pub port: u16,
    /// 8 hex digits, lower case.
    pub token: Option<String>,
    /// The `id` parameter as written, lower case ("" when none).
    pub id: String,
    /// A `luch://connect?` link, not an address typed.
    pub qr: bool,
}

/// The `luch://connect?` prefix of a receiver's QR link.
pub const LINK_PREFIX: &str = "luch://connect?";

/// A receiver's QR link (`luch://connect?host=…&port=…&id=…&t=…`) or an address typed (`192.168.1.20`,
/// `192.168.1.20:47801`, `2001:db8::20`, `[2001:db8::20]:47801`); `default_port` when none is said. None for a
/// name, the unspecified address, an unclosed bracket, a port that is not digits alone or out of range.
pub fn read_link(text: &str, default_port: u16) -> Option<ReadLink> {
    let text = text.trim();
    let (mut h, mut p, mut token, mut id) = (None, default_port, None, String::new());
    let qr = text.starts_with(LINK_PREFIX);
    if let Some(query) = text.strip_prefix(LINK_PREFIX) {
        for kv in query.split('&').filter(|kv| !kv.is_empty()) {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            match k {
                "host" => h = unquote(v).and_then(|v| host(&v)),
                "port" => p = port(v)?,
                "t" => {
                    token = (v.len() == 8 && v.bytes().all(|c| c.is_ascii_hexdigit()))
                        .then(|| v.to_ascii_lowercase())
                }
                "id" => id = v.to_lowercase(),
                _ => {}
            }
        }
    } else if text.starts_with('[') {
        let close = text.find(']')?;
        h = host(&text[..=close]);
        let rest = &text[close + 1..];
        if !rest.is_empty() {
            p = port(rest.strip_prefix(':')?)?;
        }
    } else if text.matches(':').count() == 1 {
        let (a, b) = text.split_once(':')?;
        h = host(a);
        p = port(b)?;
    } else {
        h = host(text);
    }
    Some(ReadLink {
        host: h?,
        port: p,
        token,
        id,
        qr,
    })
}

/// Which of a receiver's addresses to connect to, of all that were found, each with the interface it came on (a
/// name, or Windows' interface number; empty: not known), in the order they came (PROTOCOL.md 2, spec/addresses.json
/// `pick`): IPv4 outside 169.254/16 first; else a global or unique-local IPv6 one; else IPv6 link-local, with its
/// interface as its zone; IPv4 link-local last. Never through an interface that is not a LAN (`NOT_A_LAN`), but
/// Apple's peer-to-peer Wi-Fi for an IPv6 link-local address, after a LAN's of the same rank. Ties: the first found.
/// An address's own zone is kept only when no interface is named. The index into `found`, and the address (with its
/// zone) as text.
pub fn pick_at(found: &[(&str, &str)]) -> Option<(usize, String)> {
    let mut best: Option<((u8, bool, usize), IpAddr, String)> = None;
    for (at, (address, iface)) in found.iter().enumerate() {
        let Some((a, own_zone)) = parse_zoned(address) else {
            continue;
        };
        if a.is_unspecified() {
            continue;
        }
        let p2p = PEER_TO_PEER.iter().any(|p| iface.starts_with(p));
        if p2p {
            if !(a.is_ipv6() && is_link_local(&a)) {
                continue;
            }
        } else if NOT_A_LAN.iter().any(|n| iface.starts_with(n)) {
            continue;
        }
        let rank = match a {
            IpAddr::V4(_) if is_link_local(&a) => 3,
            IpAddr::V4(_) => 0,
            IpAddr::V6(_) if is_link_local(&a) => 2,
            IpAddr::V6(_) => 1,
        };
        let key = (rank, p2p, at);
        if best.as_ref().is_some_and(|(b, _, _)| *b <= key) {
            continue;
        }
        let zone = if iface.is_empty() {
            own_zone
        } else {
            iface.to_string()
        };
        best = Some((key, a, zone));
    }
    let ((_, _, at), a, zone) = best?;
    Some((
        at,
        if a.is_ipv6() && is_link_local(&a) && !zone.is_empty() {
            format!("{a}%{zone}")
        } else {
            a.to_string()
        },
    ))
}

/// `pick_at`'s address alone.
pub fn pick(found: &[(&str, &str)]) -> Option<String> {
    pick_at(found).map(|(_, a)| a)
}

/// The interface number of a zone: a number as it is; a name through the system (Windows, other systems: their
/// `if_nametoindex`), 0 when it names none.
pub fn zone_index(zone: &str) -> u32 {
    if zone.is_empty() {
        return 0;
    }
    if let Ok(n) = zone.parse() {
        return n;
    }
    name_to_index(zone)
}

#[cfg(windows)]
fn name_to_index(name: &str) -> u32 {
    let Ok(c) = std::ffi::CString::new(name) else {
        return 0;
    };
    // SAFETY: a NUL-terminated string that lives through the call.
    unsafe {
        windows::Win32::NetworkManagement::IpHelper::if_nametoindex(windows::core::PCSTR(
            c.as_ptr() as *const u8,
        ))
    }
}

#[cfg(not(windows))]
fn name_to_index(_name: &str) -> u32 {
    0
}

/// The socket address of an address with its zone (`pick`'s answer, a link's host) and `port`: a link-local IPv6
/// address with the zone's interface as its scope id.
pub fn socket_addr(address: &str, port: u16) -> Option<SocketAddr> {
    let (a, zone) = parse_zoned(address)?;
    Some(match a {
        IpAddr::V4(_) => SocketAddr::new(a, port),
        IpAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(v6, port, 0, zone_index(&zone))),
    })
}

/// What limits and bans count a peer by (PROTOCOL.md 2, 3a, 4n): IPv4 and link-local IPv6 by the address, any
/// other IPv6 address by its /64, which one device has whole and changes addresses in (RFC 4941).
pub fn peer_key(a: IpAddr) -> String {
    match canonical(a) {
        IpAddr::V6(v6) if !is_link_local_v6(&v6) => {
            let s = v6.segments();
            format!("{}/64", Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        a => a.to_string(),
    }
}

/// The same peer for a share or a limit: the same IPv4 or link-local address, or an IPv6 address of the same /64 (a
/// receiver fetching from a temporary address of its own).
pub fn same_peer(a: IpAddr, b: IpAddr) -> bool {
    peer_key(a) == peer_key(b)
}

/// The same host: the same address, IPv4-mapped read as IPv4 (a zone is no part of an IpAddr).
pub fn same_host(a: IpAddr, b: IpAddr) -> bool {
    canonical(a) == canonical(b)
}

/// A listening socket on every address of both families: IPv6 with IPV6_V6ONLY off, set here since Windows has it
/// on by default (an IPv4 peer then comes as `::ffff:a.b.c.d`, which `canonical` reads as IPv4), else IPv4 alone
/// where this computer has no IPv6. `port` 0: any.
pub fn listen_any(port: u16) -> io::Result<TcpListener> {
    match dual_stack(port) {
        Ok(l) => Ok(l),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => Err(e),
        Err(_) => TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port)),
    }
}

fn dual_stack(port: u16) -> io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    s.set_only_v6(false)?;
    // As std's TcpListener::bind: SO_REUSEADDR off Windows only (on Windows it would let another take the port).
    #[cfg(not(windows))]
    s.set_reuse_address(true)?;
    s.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
    s.listen(128)?;
    Ok(s.into())
}

/// A listener on `at` (`127.0.0.1`, `::1`, an address of this computer, `::` for both families with IPV6_V6ONLY off).
pub fn listen_at(at: SocketAddr) -> io::Result<TcpListener> {
    if at.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED) {
        return listen_any(at.port());
    }
    TcpListener::bind(at)
}

/// The scope a local address is bound with: its own, else, for a link-local IPv6 one, the peer's (the same link),
/// else its interface's as the platform knows it.
fn bind_addr(local: SocketAddr, peer: Option<&SocketAddr>) -> SocketAddr {
    match (local, peer) {
        (SocketAddr::V6(mut l), Some(SocketAddr::V6(p)))
            if l.scope_id() == 0 && is_link_local_v6(l.ip()) && p.scope_id() != 0 =>
        {
            l.set_scope_id(p.scope_id());
            SocketAddr::V6(l)
        }
        _ => local_sock(local.ip(), local.port()),
    }
}

/// This computer's address `ip` with `port` to bind to: IPv4-mapped read as IPv4, a link-local IPv6 one with its
/// interface as the scope (a link the TV fetches comes to it: PROTOCOL.md 2, 4a, 4b).
pub fn local_sock(ip: IpAddr, port: u16) -> SocketAddr {
    match canonical(ip) {
        IpAddr::V6(v6) if is_link_local_v6(&v6) => {
            let scope = INTERFACE_OF.get().map(|f| f(IpAddr::V6(v6))).unwrap_or(0);
            SocketAddr::V6(SocketAddrV6::new(v6, port, 0, scope))
        }
        a => SocketAddr::new(a, port),
    }
}

/// A listener on a free port of this computer's address `ip` (a file server's, a relay's: the address the TV knows
/// this computer by), either family.
pub fn listen_on(ip: IpAddr) -> io::Result<TcpListener> {
    TcpListener::bind(local_sock(ip, 0))
}

/// `http://host:port` of a listener's address, IPv6 in brackets without a zone (PROTOCOL.md 2: a link names no zone).
pub fn http_base(a: SocketAddr) -> String {
    format!("http://{}:{}", url_host(a.ip()), a.port())
}

/// The interface an IPv6 socket is bound to, by number (PROTOCOL.md 2: IPV6_UNICAST_IF on Windows), so that
/// neither a VPN's route nor the system's choice takes it elsewhere. Off Windows the bound address does it.
pub fn bind_interface_v6(s: &socket2::Socket, index: u32) -> io::Result<()> {
    if index == 0 {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows::Win32::Networking::WinSock::{
            setsockopt, IPPROTO_IPV6, IPV6_UNICAST_IF, SOCKET,
        };
        // IPV6_UNICAST_IF takes the index in host order (IP_UNICAST_IF's is in network order).
        let v = index.to_ne_bytes();
        // SAFETY: the socket is open for the call; the option's value is 4 bytes.
        let r = unsafe {
            setsockopt(
                SOCKET(s.as_raw_socket() as usize),
                IPPROTO_IPV6.0,
                IPV6_UNICAST_IF,
                Some(&v),
            )
        };
        if r != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(windows))]
    let _ = s;
    Ok(())
}

/// The interface number of this computer's address `a`, as the platform knows it (0: not known). Set once by the
/// platform (Windows: its adapters).
static INTERFACE_OF: std::sync::OnceLock<fn(IpAddr) -> u32> = std::sync::OnceLock::new();

/// Sets how an address of this computer is told its interface (once; later calls do nothing).
pub fn set_interface_of(f: fn(IpAddr) -> u32) {
    let _ = INTERFACE_OF.set(f);
}

/// The interface to bind an IPv6 socket to: the peer's scope (a link-local address), else the local address's.
fn interface_for(peer: &SocketAddr, local: Option<IpAddr>) -> u32 {
    match peer {
        SocketAddr::V6(p) if p.scope_id() != 0 => p.scope_id(),
        SocketAddr::V6(_) => local
            .and_then(|l| INTERFACE_OF.get().map(|f| f(l)))
            .unwrap_or(0),
        SocketAddr::V4(_) => 0,
    }
}

/// The interfaces of this computer's LANs with IPv6, by number: a link-local address without a zone (a QR link's,
/// PROTOCOL.md 1e) is tried on each in turn. Set once by the platform.
static LAN_SCOPES: std::sync::OnceLock<fn() -> Vec<u32>> = std::sync::OnceLock::new();

/// Sets how the LANs' interfaces are listed (once).
pub fn set_lan_scopes(f: fn() -> Vec<u32>) {
    let _ = LAN_SCOPES.set(f);
}

/// The ways to `to`: itself, or a link-local IPv6 address without a zone with each LAN interface's scope.
pub fn scoped(to: SocketAddr) -> Vec<SocketAddr> {
    match to {
        SocketAddr::V6(v) if v.scope_id() == 0 && is_link_local_v6(v.ip()) => {
            let scopes = LAN_SCOPES.get().map(|f| f()).unwrap_or_default();
            if scopes.is_empty() {
                return vec![to];
            }
            scopes
                .into_iter()
                .map(|i| SocketAddr::V6(SocketAddrV6::new(*v.ip(), v.port(), 0, i)))
                .collect()
        }
        _ => vec![to],
    }
}

/// A TCP connection to `to` from `local` when it is given (PROTOCOL.md 2: bound before connecting, so it leaves by
/// that interface), an IPv6 one bound to its interface too; within `within`. A link-local IPv6 address without a
/// zone is tried on each LAN interface in turn, the time shared between them.
pub fn connect(to: SocketAddr, local: Option<IpAddr>, within: Duration) -> io::Result<TcpStream> {
    let ways = scoped(canonical_sock(to));
    let each = within / ways.len().max(1) as u32;
    let mut last = None;
    for to in ways {
        match connect_one(to, local, each) {
            Ok(s) => return Ok(s),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no way to it")))
}

fn connect_one(to: SocketAddr, local: Option<IpAddr>, within: Duration) -> io::Result<TcpStream> {
    use socket2::{Domain, Protocol, Socket, Type};
    // A local address of the other family (or a link-local one for a peer that is not) is no way to it.
    let local = local.map(canonical).filter(|l| {
        l.is_ipv4() == to.is_ipv4() && (!is_link_local(l) || is_link_local(&to.ip()) || l.is_ipv4())
    });
    let s = Socket::new(Domain::for_address(to), Type::STREAM, Some(Protocol::TCP))?;
    if to.is_ipv6() {
        let _ = bind_interface_v6(&s, interface_for(&to, local));
    }
    if let Some(ip) = local {
        s.bind(&bind_addr(SocketAddr::new(ip, 0), Some(&to)).into())?;
    }
    s.connect_timeout(&to.into(), within.max(Duration::from_millis(1)))?;
    Ok(s.into())
}

/// A UDP socket bound to `local` (port 0: any) in its family: a sender's media socket on the control connection's
/// own address (PROTOCOL.md 4: the receiver takes media only from it), a link-local IPv6 one with `peer`'s scope,
/// bound to its interface.
pub fn udp_from(local: SocketAddr, peer: Option<&SocketAddr>) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let local = bind_addr(local, peer);
    let s = Socket::new(Domain::for_address(local), Type::DGRAM, Some(Protocol::UDP))?;
    if let Some(p) = peer.filter(|p| p.is_ipv6()) {
        let _ = bind_interface_v6(&s, interface_for(p, Some(local.ip())));
    }
    s.bind(&local.into())?;
    Ok(s.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn spec() -> Value {
        serde_json::from_str(include_str!("addr_cases.json")).unwrap()
    }

    /// spec/addresses.json `links`: the host as RFC 5952 writes it, the port, the token; null when refused.
    #[test]
    fn links_are_read_as_the_spec_says() {
        for r in spec()["links"].as_array().unwrap() {
            let got = read_link(r["text"].as_str().unwrap(), 47800)
                .map(|l| json!({"host": l.host.to_string(), "port": l.port, "token": l.token}));
            assert_eq!(got.unwrap_or(Value::Null), r["want"], "{}", r["id"]);
        }
    }

    #[test]
    fn hosts_are_written_as_the_spec_says() {
        for r in spec()["hosts"].as_array().unwrap() {
            assert_eq!(
                json!(write_host(r["address"].as_str().unwrap())),
                r["want"],
                "{}",
                r["id"]
            );
        }
    }

    #[test]
    fn the_address_picked_is_the_specs() {
        for r in spec()["pick"].as_array().unwrap() {
            let found: Vec<(&str, &str)> = r["found"]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| (f["addr"].as_str().unwrap(), f["iface"].as_str().unwrap()))
                .collect();
            assert_eq!(json!(pick(&found)), r["want"], "{}", r["id"]);
        }
    }

    #[test]
    fn windows_zones_are_interface_numbers() {
        let a = socket_addr(&pick(&[("fe80::1", "12")]).unwrap(), 47800).unwrap();
        match a {
            SocketAddr::V6(v) => assert_eq!((v.scope_id(), v.port()), (12, 47800)),
            _ => panic!("{a}"),
        }
        assert_eq!(a.to_string(), "[fe80::1%12]:47800");
        assert_eq!(
            socket_addr("192.168.1.20", 5).unwrap().to_string(),
            "192.168.1.20:5"
        );
        assert_eq!(
            url_host("::ffff:192.168.1.20".parse().unwrap()),
            "192.168.1.20"
        );
    }

    #[test]
    fn a_receiver_writes_ipv4_first_then_a_stable_ipv6_then_link_local() {
        let a = |s: &str, t: bool| (s.parse::<IpAddr>().unwrap(), t);
        let host = |v: &[(IpAddr, bool)]| own_host(v).map(url_host);
        let all = [
            a("fe80::1", false),
            a("2001:db8::99", true),
            a("2001:db8::20", false),
            a("192.168.1.20", false),
        ];
        assert_eq!(host(&all).as_deref(), Some("192.168.1.20"));
        assert_eq!(
            host(&all[..3]).as_deref(),
            Some("[2001:db8::20]"),
            "an IPv6-only network"
        );
        assert_eq!(
            host(&all[..2]).as_deref(),
            Some("[fe80::1]"),
            "never a temporary address; no zone"
        );
        assert_eq!(
            host(&[a("fd12:3456:789a::20", false), a("169.254.3.4", false)]).as_deref(),
            Some("[fd12:3456:789a::20]")
        );
        assert_eq!(host(&[]), None);
    }

    #[test]
    fn a_global_ipv6_peer_is_counted_by_its_64() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        assert_eq!(peer_key(ip("2001:db8:0:1:aaaa::1")), "2001:db8:0:1::/64");
        assert!(same_peer(
            ip("2001:db8:0:1::20"),
            ip("2001:db8:0:1:1c2b:3cff:fe4d:5e6f")
        ));
        assert!(!same_peer(ip("2001:db8:0:1::20"), ip("2001:db8:0:2::20")));
        assert!(
            same_peer(ip("fd12:3456:789a:1::5"), ip("fd12:3456:789a:1::6")),
            "unique-local too"
        );
        assert!(
            !same_peer(ip("fe80::1"), ip("fe80::2")),
            "link-local by the address"
        );
        assert!(
            same_peer(ip("::ffff:192.168.1.20"), ip("192.168.1.20")),
            "IPv4-mapped is IPv4"
        );
        assert!(!same_peer(ip("192.168.1.20"), ip("192.168.1.21")));
    }

    #[test]
    fn a_v6_listener_has_v6only_off_set() {
        use socket2::Socket;
        // Not bound to every address here: a test asks no firewall (`listen_any` binds `::` the same way).
        let l = dual_stack_on_loopback();
        assert!(!Socket::from(l).only_v6().unwrap());
    }

    fn dual_stack_on_loopback() -> TcpListener {
        use socket2::{Domain, Protocol, Socket, Type};
        let s = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).unwrap();
        s.set_only_v6(false).unwrap();
        s.bind(&SocketAddr::from((Ipv6Addr::LOCALHOST, 0)).into())
            .unwrap();
        s.listen(8).unwrap();
        s.into()
    }

    /// One socket on `::` takes both families (on Linux, CI's and Docker's: a wildcard address asks no firewall there).
    #[cfg(target_os = "linux")]
    #[test]
    fn the_dual_stack_listener_takes_ipv4_and_ipv6() {
        let l = listen_any(0).unwrap();
        let port = l.local_addr().unwrap().port();
        for to in ["127.0.0.1", "::1"] {
            let to = SocketAddr::new(to.parse().unwrap(), port);
            let _c = connect(to, None, Duration::from_secs(2)).unwrap();
            let (_, peer) = l.accept().unwrap();
            assert_eq!(canonical(peer.ip()), to.ip(), "{peer}");
        }
    }

    #[test]
    fn a_connection_and_a_media_socket_go_from_the_address_given() {
        for (lo, lc) in [("127.0.0.1", "127.0.0.1"), ("::1", "::1")] {
            let l = TcpListener::bind(SocketAddr::new(lo.parse().unwrap(), 0)).unwrap();
            let c = connect(
                l.local_addr().unwrap(),
                Some(lc.parse().unwrap()),
                Duration::from_secs(2),
            )
            .unwrap();
            let (_, peer) = l.accept().unwrap();
            assert_eq!(peer.ip(), lc.parse::<IpAddr>().unwrap());
            // The media socket on the control connection's own address, the same family.
            let me = c.local_addr().unwrap();
            let u = udp_from(SocketAddr::new(me.ip(), 0), Some(&l.local_addr().unwrap())).unwrap();
            assert_eq!(u.local_addr().unwrap().ip(), me.ip());
        }
    }
}
