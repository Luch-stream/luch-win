//! Addresses of both families (PROTOCOL.md 1e, 2): how a link's host is read and written, which of a receiver's
//! addresses is taken, what limits count a peer by, and the sockets that take either family. The same rule as
//! luch-mac's LuchProto/Address.swift and luch-parity's runner/addresses.py; spec/addresses.json (a copy in
//! addr_cases.json) is its test. Kept to plain std types (IpAddr, SocketAddr, strings), so that luch-proto can take
//! it over as it is.

use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, TcpListener, TcpStream, UdpSocket};
use std::time::Duration;

/// Names that are never a LAN with a TV on it: VPNs and other tunnels, cellular links, the networks of containers
/// and virtual machines, Kubernetes', LXD's and Incus' bridges (PROTOCOL.md 1b; luch-parity spec/sweep.json
/// `not_a_lan`, the same list in the same order). Windows names its adapters
/// otherwise ("Wi-Fi", "Ethernet 2"): there the adapter's type decides (find::sweepable), and the zone a receiver is
/// reached with is the interface's number.
pub const NOT_A_LAN: [&str; 45] = [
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
    "cni",
    "flannel",
    "cali",
    "cilium",
    "kube-",
    "vxlan",
    "weave",
    "lxdbr",
    "incusbr",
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
/// Read as runner/addresses.py reads it: the zone is everything after the first `%` (empty when nothing follows it);
/// an IPv4 address's zone and an IPv4-mapped one's are dropped (it is the IPv4 address). None for a name, an unclosed
/// bracket or anything else.
pub fn parse_zoned(text: &str) -> Option<(IpAddr, String)> {
    let mut t = text;
    if t.starts_with('[') || t.ends_with(']') {
        t = t.strip_prefix('[')?.strip_suffix(']')?;
    }
    let (a, zone) = t.split_once('%').unwrap_or((t, ""));
    if !a.contains(':') {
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

/// `a` without its zone: what is kept of a receiver's address (a zone is this PC's interface number, which may
/// change across restarts; a link-local address is reached through every LAN again) and what one TV's levels are
/// keyed by, whether mDNS or a QR link found it.
pub fn without_zone(a: SocketAddr) -> SocketAddr {
    match canonical_sock(a) {
        SocketAddr::V6(v) => SocketAddr::V6(SocketAddrV6::new(*v.ip(), v.port(), 0, 0)),
        a => a,
    }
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

/// Whether an interface's name says it is no LAN with a TV on it (`NOT_A_LAN`).
pub fn not_a_lan(iface: &str) -> bool {
    NOT_A_LAN.iter().any(|n| iface.starts_with(n))
}

/// Whether an interface's name is Apple's peer-to-peer Wi-Fi's (`PEER_TO_PEER`).
pub fn peer_to_peer(iface: &str) -> bool {
    PEER_TO_PEER.iter().any(|p| iface.starts_with(p))
}

/// One of this computer's own addresses with its prefix (`order`'s `own`), and whether the interface it is on is a
/// LAN: an address whose most specific subnet here is that of an interface that is not (this computer's own Docker
/// or VM bridge, a VPN) is no way to a receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Own {
    pub ip: IpAddr,
    pub prefix: u8,
    pub lan: bool,
}

impl Own {
    /// `cidr` (`192.168.0.10/24`) on the interface named `iface`, a LAN unless its name says otherwise (`NOT_A_LAN`;
    /// Apple's peer-to-peer Wi-Fi is no bridge into this computer). Windows' adapters have no such names: there the
    /// adapter's type says it (win::sys::own_nets).
    pub fn named(iface: &str, cidr: &str) -> Option<Own> {
        let (a, p) = cidr.split_once('/').unwrap_or((cidr, ""));
        let (ip, _) = parse_zoned(a)?;
        let max = if ip.is_ipv4() { 32 } else { 128 };
        let prefix = if p.is_empty() { max } else { p.parse().ok()? };
        (prefix <= max).then(|| Own {
            ip,
            prefix,
            lan: peer_to_peer(iface) || !not_a_lan(iface),
        })
    }

    /// Whether `a` is in this address's subnet.
    pub fn holds(&self, a: IpAddr) -> bool {
        let p = self.prefix as u32;
        match (canonical(self.ip), canonical(a)) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                let m = if p == 0 {
                    0
                } else {
                    u32::MAX << (32 - p.min(32))
                };
                u32::from(n) & m == u32::from(a) & m
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                let m = if p == 0 {
                    0
                } else {
                    u128::MAX << (128 - p.min(128))
                };
                u128::from(n) & m == u128::from(a) & m
            }
            _ => false,
        }
    }
}

/// Every address of a receiver worth trying, in the order a sender tries them (PROTOCOL.md 2, spec/addresses.json
/// `order`), of all that were found, each with the interface it came on (a name, or Windows' interface number;
/// empty: not known), in the order they came, and this computer's own addresses (`own`): IPv4 on a subnet of one of
/// this computer's LANs first; then other IPv4 outside 169.254/16; then global or unique-local IPv6; then IPv6
/// link-local, with the interface it was heard on as its zone (one per interface: the same fe80:: heard on two is two
/// addresses); IPv4 link-local last. Left out: an address heard on an interface that is not a LAN (`NOT_A_LAN`), but
/// Apple's peer-to-peer Wi-Fi for an IPv6 link-local address alone, after a LAN's of the same rank; an address (not
/// link-local) whose most specific subnet among `own` is that of an interface that is not a LAN (it would go into
/// this computer's own Docker or VM bridge); the same address twice (an IPv4-mapped one is the IPv4 one). Ties: the
/// order found. An address's own zone is kept only when no interface is named.
pub fn order(found: &[(&str, &str)], own: &[Own]) -> Vec<String> {
    let mut out: Vec<((u8, bool, usize), String)> = Vec::new();
    for (at, (address, iface)) in found.iter().enumerate() {
        let Some((a, own_zone)) = parse_zoned(address) else {
            continue;
        };
        if a.is_unspecified() {
            continue;
        }
        let p2p = peer_to_peer(iface);
        if p2p {
            if !(a.is_ipv6() && is_link_local(&a)) {
                continue;
            }
        } else if not_a_lan(iface) {
            continue;
        }
        let mut lan_v4 = false;
        if !is_link_local(&a) {
            // The most specific subnet that holds it; of two as specific, the first.
            let holding = own
                .iter()
                .filter(|o| o.holds(a))
                .min_by_key(|o| std::cmp::Reverse(o.prefix));
            if holding.is_some_and(|o| !o.lan) {
                continue;
            }
            lan_v4 = a.is_ipv4() && holding.is_some();
        }
        let rank = match a {
            IpAddr::V4(_) if is_link_local(&a) => 4,
            IpAddr::V4(_) if lan_v4 => 0,
            IpAddr::V4(_) => 1,
            IpAddr::V6(_) if is_link_local(&a) => 3,
            IpAddr::V6(_) => 2,
        };
        let zone = if iface.is_empty() {
            own_zone
        } else {
            iface.to_string()
        };
        let text = if a.is_ipv6() && is_link_local(&a) && !zone.is_empty() {
            format!("{a}%{zone}")
        } else {
            a.to_string()
        };
        if out.iter().any(|(_, t)| *t == text) {
            continue;
        }
        out.push(((rank, p2p, at), text));
    }
    out.sort_by_key(|(k, _)| *k);
    out.into_iter().map(|(_, t)| t).collect()
}

/// Which of a receiver's addresses to connect to first (spec/addresses.json `pick`): `order` with no own addresses,
/// its first.
pub fn pick(found: &[(&str, &str)]) -> Option<String> {
    order(found, &[]).into_iter().next()
}

/// The families a receiver's control ports take (`announce`'s `listens`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listens {
    Both,
    Ipv4,
    Ipv6,
}

impl Listens {
    /// As the spec writes it: `both`, `ipv4`, `ipv6`.
    pub fn parse(s: &str) -> Option<Listens> {
        match s {
            "both" => Some(Listens::Both),
            "ipv4" => Some(Listens::Ipv4),
            "ipv6" => Some(Listens::Ipv6),
            _ => None,
        }
    }

    /// What listeners bound to `at` take: `::` with IPV6_V6ONLY off (`listen_any`) both families, `0.0.0.0` IPv4.
    pub fn of(at: &[SocketAddr]) -> Listens {
        let dual = at
            .iter()
            .any(|a| a.ip() == IpAddr::V6(Ipv6Addr::UNSPECIFIED));
        let (v4, v6) = (
            at.iter().any(|a| a.is_ipv4()),
            at.iter().any(|a| a.is_ipv6()),
        );
        if dual || (v4 && v6) {
            Listens::Both
        } else if v6 {
            Listens::Ipv6
        } else {
            Listens::Ipv4
        }
    }

    fn takes(self, a: &IpAddr) -> bool {
        match self {
            Listens::Both => true,
            Listens::Ipv4 => a.is_ipv4(),
            Listens::Ipv6 => a.is_ipv6(),
        }
    }
}

/// One of a receiver's interfaces, as `announce` takes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Iface {
    pub name: String,
    /// Its number (Windows' IfIndex): what an mDNS registration is made on.
    pub index: u32,
    pub addrs: Vec<IpAddr>,
    pub up: bool,
    pub loopback: bool,
    /// It holds the default route.
    pub default_route: bool,
    /// It is a LAN: by its name (`NOT_A_LAN`), on Windows by the adapter's type (win::sys::ifaces).
    pub lan: bool,
}

impl Iface {
    /// An interface judged by its name (`NOT_A_LAN`), as the spec's rows and Linux name them.
    pub fn named(
        name: &str,
        addrs: Vec<IpAddr>,
        up: bool,
        loopback: bool,
        default_route: bool,
    ) -> Iface {
        Iface {
            name: name.to_string(),
            index: 0,
            addrs,
            up,
            loopback,
            default_route,
            lan: !not_a_lan(name),
        }
    }
}

/// Which of a receiver's own addresses it announces in mDNS, and on which interface (PROTOCOL.md 2,
/// spec/addresses.json `announce`): of the interfaces that are up and not loopback, the LANs' (not `NOT_A_LAN`;
/// Apple's peer-to-peer Wi-Fi with its IPv6 link-local address alone, last); when none has an address, every one's
/// (a VPN that is the only network). Only addresses of a family it `listens` on. The interface with the default
/// route first, then the order given. `only` names the interface a person chose: that one alone, when it is up with
/// an address; else the rule as if no `only`.
pub fn announce<'a>(
    ifaces: &'a [Iface],
    listens: Listens,
    only: Option<&str>,
) -> Vec<(&'a Iface, IpAddr)> {
    let addrs = |i: &'a Iface, p2p: bool| -> Vec<(&'a Iface, IpAddr)> {
        i.addrs
            .iter()
            .map(|a| canonical(*a))
            .filter(|a| listens.takes(a) && !a.is_loopback() && !a.is_multicast())
            .filter(|a| !a.is_unspecified())
            .filter(|a| !p2p || (a.is_ipv6() && is_link_local(a)))
            .map(|a| (i, a))
            .collect()
    };
    let up: Vec<&Iface> = ifaces.iter().filter(|i| i.up && !i.loopback).collect();
    if let Some(only) = only {
        if let Some(i) = up.iter().find(|i| i.name == only) {
            let chosen = addrs(i, false);
            if !chosen.is_empty() {
                return chosen;
            }
        }
    }
    let by_route = |mut v: Vec<&'a Iface>| {
        v.sort_by_key(|i| !i.default_route);
        v
    };
    let lans = by_route(up.iter().copied().filter(|i| i.lan).collect());
    let mut out: Vec<(&Iface, IpAddr)> = lans.into_iter().flat_map(|i| addrs(i, false)).collect();
    if out.is_empty() {
        out = by_route(up.clone())
            .into_iter()
            .filter(|i| !peer_to_peer(&i.name))
            .flat_map(|i| addrs(i, false))
            .collect();
    }
    out.extend(
        up.into_iter()
            .filter(|i| peer_to_peer(&i.name))
            .flat_map(|i| addrs(i, true)),
    );
    out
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

#[cfg(unix)]
fn name_to_index(name: &str) -> u32 {
    extern "C" {
        fn if_nametoindex(name: *const std::ffi::c_char) -> std::ffi::c_uint;
    }
    let Ok(c) = std::ffi::CString::new(name) else {
        return 0;
    };
    // SAFETY: a NUL-terminated string that lives through the call.
    unsafe { if_nametoindex(c.as_ptr()) }
}

#[cfg(not(any(windows, unix)))]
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
        Err(e) => {
            eprintln!("[luch-win] no IPv6 listener on port {port} ({e}): IPv4 only");
            TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port))
        }
    }
}

fn dual_stack(port: u16) -> io::Result<TcpListener> {
    let s = dual_stack_socket()?;
    s.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
    s.listen(128)?;
    Ok(s.into())
}

/// An IPv6 stream socket that takes IPv4 too, not bound yet: IPV6_V6ONLY set off.
fn dual_stack_socket() -> io::Result<socket2::Socket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    s.set_only_v6(false)?;
    // As std's TcpListener::bind: SO_REUSEADDR off Windows only (on Windows it would let another take the port).
    #[cfg(not(windows))]
    s.set_reuse_address(true)?;
    Ok(s)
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
    let local = canonical_sock(local);
    match (local, peer) {
        (SocketAddr::V6(l), _) if l.scope_id() != 0 || !is_link_local_v6(l.ip()) => local,
        (SocketAddr::V6(mut l), Some(SocketAddr::V6(p))) if p.scope_id() != 0 => {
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

/// An address of this computer a socket is bound to, at a free port: an address (a link-local IPv6 one with its
/// interface as the scope, `local_sock`), or a socket address as a connection has it (`Channel::local_addr`: its
/// scope kept, its port not).
pub trait Local: Copy {
    fn at(self) -> SocketAddr;
}

impl Local for IpAddr {
    fn at(self) -> SocketAddr {
        local_sock(self, 0)
    }
}

impl Local for std::net::Ipv4Addr {
    fn at(self) -> SocketAddr {
        SocketAddr::from((self, 0))
    }
}

impl Local for Ipv6Addr {
    fn at(self) -> SocketAddr {
        local_sock(IpAddr::V6(self), 0)
    }
}

impl Local for SocketAddr {
    fn at(self) -> SocketAddr {
        let mut a = bind_addr(self, None);
        a.set_port(0);
        a
    }
}

/// A listener on a free port of this computer's address `at` (a file server's, a relay's: the address the TV knows
/// this computer by, the control connection's own), either family, a link-local IPv6 one with its scope.
pub fn listen_on(at: impl Local) -> io::Result<TcpListener> {
    TcpListener::bind(at.at())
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

/// The interface to bind an IPv6 socket to: the peer's scope (a link-local address), else the local address's, else
/// the interface the peer was found on (mDNS: `remember_interface`), else this computer's only LAN with IPv6. A
/// global address off every on-link prefix (a routed one, or Windows' /128 of DHCPv6) is so kept off a VPN's IPv6
/// default route. 0: the system's choice.
fn interface_for(peer: &SocketAddr, local: Option<IpAddr>) -> u32 {
    match peer {
        SocketAddr::V6(p) if p.scope_id() != 0 => p.scope_id(),
        SocketAddr::V6(p) if p.ip().is_loopback() => 0,
        SocketAddr::V6(p) => local
            .and_then(|l| INTERFACE_OF.get().map(|f| f(l)))
            .filter(|&i| i != 0)
            .or_else(|| interface_heard(p.ip()))
            .or_else(|| {
                let lans = LAN_SCOPES.get().map(|f| f()).unwrap_or_default();
                (lans.len() == 1).then(|| lans[0])
            })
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

/// The interface each IPv6 address was last reached or found on: a link-local one without a zone is connected there
/// again (not walked over every LAN again), a global one bound to it.
static HEARD: std::sync::Mutex<Vec<(Ipv6Addr, u32)>> = std::sync::Mutex::new(Vec::new());

/// Remembers the interface (by number) IPv6 address `a` was found or reached on.
pub fn remember_interface(a: Ipv6Addr, index: u32) {
    if index == 0 {
        return;
    }
    let mut h = HEARD.lock().unwrap();
    h.retain(|(x, _)| *x != a);
    // A few dozen TVs at most: the oldest go first.
    if h.len() >= 64 {
        h.remove(0);
    }
    h.push((a, index));
}

fn forget_interface(a: &Ipv6Addr) {
    HEARD.lock().unwrap().retain(|(x, _)| x != a);
}

fn interface_heard(a: &Ipv6Addr) -> Option<u32> {
    HEARD
        .lock()
        .unwrap()
        .iter()
        .find(|(x, _)| x == a)
        .map(|(_, i)| *i)
}

/// A link-local IPv6 address without a zone with the scope it was last reached on (`connect`); any other as it is.
pub fn with_scope(to: SocketAddr) -> SocketAddr {
    match to {
        SocketAddr::V6(mut v) if v.scope_id() == 0 && is_link_local_v6(v.ip()) => {
            if let Some(i) = interface_heard(v.ip()) {
                v.set_scope_id(i);
            }
            SocketAddr::V6(v)
        }
        _ => to,
    }
}

/// `to` as connection `s` reached it: the address the race kept (`connect`: another of the receiver's addresses
/// when `to` did not answer), a link-local IPv6 address without a zone with the scope it was reached on (what the
/// media, TLS and every later connection to it use).
pub fn reached(to: SocketAddr, s: &TcpStream) -> SocketAddr {
    match (to, s.peer_addr().map(canonical_sock)) {
        (_, Ok(p)) if !same_host(p.ip(), to.ip()) => p,
        // The same link-local address on another interface: another way to it, the one that answered.
        (SocketAddr::V6(v), Ok(SocketAddr::V6(p)))
            if v.scope_id() != 0 && p.scope_id() != 0 && v.scope_id() != p.scope_id() =>
        {
            SocketAddr::V6(p)
        }
        (SocketAddr::V6(mut v), Ok(SocketAddr::V6(p)))
            if v.scope_id() == 0 && is_link_local_v6(v.ip()) && p.scope_id() != 0 =>
        {
            v.set_scope_id(p.scope_id());
            SocketAddr::V6(v)
        }
        _ => to,
    }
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

/// Every address each receiver was found at, in `order`'s order (mdns::browse_both), by its id, with when: a
/// connection to one of them races them all (`connect_raced`). A few dozen receivers at most: the oldest go first.
#[allow(clippy::type_complexity)]
static WAYS: std::sync::Mutex<Vec<(String, std::time::Instant, Vec<SocketAddr>)>> =
    std::sync::Mutex::new(Vec::new());

/// How long what mDNS said of a receiver's addresses is raced: an address given to another device since is then
/// not taken for it.
const WAYS_KEPT: Duration = Duration::from_secs(30 * 60);

/// The same address of a receiver: the same host, and for a link-local IPv6 one the same scope (none matches any).
fn same_way(a: &SocketAddr, b: &SocketAddr) -> bool {
    same_host(a.ip(), b.ip())
        && match (a, b) {
            (SocketAddr::V6(a), SocketAddr::V6(b)) if is_link_local_v6(a.ip()) => {
                a.scope_id() == b.scope_id() || a.scope_id() == 0 || b.scope_id() == 0
            }
            _ => true,
        }
}

/// Remembers every address receiver `id` was found at, in the order to try them, in place of what was remembered
/// of it before.
pub fn remember_ways(id: &str, ways: &[SocketAddr]) {
    let ways: Vec<SocketAddr> = ways.iter().map(|w| canonical_sock(*w)).collect();
    let mut all = WAYS.lock().unwrap();
    all.retain(|(known, at, _)| known != id && at.elapsed() < WAYS_KEPT);
    if ways.len() < 2 {
        return;
    }
    if all.len() >= 64 {
        all.remove(0);
    }
    all.push((id.to_string(), std::time::Instant::now(), ways));
}

/// The addresses to race for `to`: `to` first (the one asked for, often the one that answered last time), then the
/// receiver's other addresses in their order, each on `to`'s port; `to` alone when none are known, or when `to` is
/// an address of two receivers (a bridge both have): racing one's other addresses could reach the other.
pub fn ways_to(to: SocketAddr) -> Vec<SocketAddr> {
    let to = canonical_sock(to);
    let mut out = vec![to];
    let all = WAYS.lock().unwrap();
    let mut of = all
        .iter()
        .filter(|(_, at, k)| at.elapsed() < WAYS_KEPT && k.iter().any(|w| same_way(w, &to)));
    if let (Some((_, _, known)), None) = (of.next(), of.next()) {
        for w in known.iter().filter(|w| !same_way(w, &to)) {
            let mut w = *w;
            w.set_port(to.port());
            out.push(w);
        }
    }
    out
}

/// How long the race waits for one address before it starts the next (PROTOCOL.md 2, RFC 8305's Connection
/// Attempt Delay): a refusal starts the next at once.
pub const STAGGER: Duration = Duration::from_millis(250);

/// What a race over several addresses did: the connection kept and the address it went to (None: none answered),
/// and each address that failed with why, in the order they failed.
pub struct Raced {
    pub won: Option<(TcpStream, SocketAddr)>,
    pub failed: Vec<(SocketAddr, io::Error)>,
}

/// A race over `ways` (each an address and the local address to go from), in their order (PROTOCOL.md 2, RFC
/// 8305): the first at once, each next one when the one before failed or `STAGGER` after it started, whichever is
/// first; the first connection made is kept and the others closed (a late one as it comes). `dial` makes one
/// connection.
pub fn race_with<F>(ways: &[(SocketAddr, Option<IpAddr>)], dial: F) -> Raced
where
    F: Fn(SocketAddr, Option<IpAddr>) -> io::Result<TcpStream> + Send + Sync + 'static,
{
    use std::sync::mpsc;
    let dial = std::sync::Arc::new(dial);
    let (tx, rx) = mpsc::channel::<(usize, io::Result<TcpStream>)>();
    let start = |i: usize| {
        let (tx, dial, (to, local)) = (tx.clone(), dial.clone(), ways[i]);
        std::thread::spawn(move || {
            // A dial that panicked failed: the race does not wait for it.
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| dial(to, local)))
                .unwrap_or_else(|_| Err(io::Error::other("the connection's thread panicked")));
            // Sent after the race ended, it is dropped here: a late connection is closed.
            let _ = tx.send((i, r));
        });
    };
    let (mut next, mut pending, mut failed) = (0, 0, Vec::new());
    let mut started = std::time::Instant::now();
    loop {
        if next < ways.len() && pending == 0 {
            start(next);
            (next, pending, started) = (next + 1, pending + 1, std::time::Instant::now());
        }
        if pending == 0 {
            return Raced { won: None, failed };
        }
        let got = if next < ways.len() {
            rx.recv_timeout(STAGGER.saturating_sub(started.elapsed()))
        } else {
            rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };
        match got {
            Ok((i, Ok(s))) => {
                return Raced {
                    won: Some((s, ways[i].0)),
                    failed,
                }
            }
            Ok((i, Err(e))) => {
                pending -= 1;
                failed.push((ways[i].0, e));
                if next < ways.len() {
                    start(next);
                    (next, pending, started) = (next + 1, pending + 1, std::time::Instant::now());
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                start(next);
                (next, pending, started) = (next + 1, pending + 1, std::time::Instant::now());
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Raced { won: None, failed },
        }
    }
}

/// The local address for another of a receiver's addresses than the one asked for: what the platform says
/// (`set_local_for_way`: the LAN address on that address's own network, maybe another adapter's), else `local` when
/// it is of the same kind, else the system's choice.
fn local_for_way(way: SocketAddr, local: Option<IpAddr>) -> Option<IpAddr> {
    LOCAL_FOR_WAY.get().and_then(|f| f(way)).or_else(|| {
        local.map(canonical).filter(|l| {
            l.is_ipv4() == way.is_ipv4() && is_link_local(l) == is_link_local(&way.ip())
        })
    })
}

/// The local address this computer reaches an address from (PROTOCOL.md 2: the LAN address on its network), set once
/// by the platform (Windows: control::local_for_sock's way).
static LOCAL_FOR_WAY: std::sync::OnceLock<fn(SocketAddr) -> Option<IpAddr>> =
    std::sync::OnceLock::new();

/// Sets how the local address to each of a receiver's addresses is found (once).
pub fn set_local_for_way(f: fn(SocketAddr) -> Option<IpAddr>) {
    let _ = LOCAL_FOR_WAY.set(f);
}

/// Every failure of a race, each address with why, in one error of the first one's kind.
fn all_failed(failed: Vec<(SocketAddr, io::Error)>) -> io::Error {
    if failed.len() == 1 {
        return failed.into_iter().next().map(|(_, e)| e).unwrap();
    }
    let kind = failed
        .first()
        .map_or(io::ErrorKind::NotFound, |(_, e)| e.kind());
    let why: Vec<String> = failed.iter().map(|(a, e)| format!("{a}: {e}")).collect();
    io::Error::new(kind, why.join("; "))
}

/// `connect` to a receiver mDNS found: when it was found at several addresses (`remember_ways`), raced over them
/// all, `to` first (`race_with`), each from the LAN address on its own network: each that failed is logged with why,
/// and only when all failed does the connection fail. `within` is each address's: the race takes at most `within`
/// and `STAGGER` for each address after the first. The address reached, its scope included: `reached(to, &stream)`.
pub fn connect_raced(
    to: SocketAddr,
    local: Option<IpAddr>,
    within: Duration,
) -> io::Result<TcpStream> {
    let ways = ways_to(to);
    if ways.len() < 2 {
        return connect(to, local, within);
    }
    connect_ways(&ways, local, within)
}

/// The race of `connect_raced` over the addresses `ways`, in their order, the first from `local`.
pub fn connect_ways(
    ways: &[SocketAddr],
    local: Option<IpAddr>,
    within: Duration,
) -> io::Result<TcpStream> {
    let tried: Vec<(SocketAddr, Option<IpAddr>)> = ways
        .iter()
        .enumerate()
        .map(|(i, w)| {
            (
                *w,
                if i == 0 {
                    local
                } else {
                    local_for_way(*w, local)
                },
            )
        })
        .collect();
    let r = race_with(&tried, move |w, l| connect(w, l, within));
    for (a, e) in &r.failed {
        eprintln!("[luch-win] {a} did not answer: {e}");
    }
    match r.won {
        Some((s, _)) => Ok(s),
        None => Err(all_failed(r.failed)),
    }
}

/// A TCP connection to `to` from `local` when it is given (PROTOCOL.md 2: bound before connecting, so it leaves by
/// that interface), an IPv6 one bound to its interface too; within `within`. A link-local IPv6 address without a
/// zone goes by the interface it was last reached on; one never reached (or no longer there) is tried on each LAN
/// interface in turn, the time shared between them, and the one that answers is remembered (`with_scope`,
/// `reached`). The address reached, its scope included: `reached(to, &stream)`. This one address alone: a
/// receiver's others are raced by `connect_raced`.
pub fn connect(to: SocketAddr, local: Option<IpAddr>, within: Duration) -> io::Result<TcpStream> {
    let to = canonical_sock(to);
    let zoneless = match to {
        SocketAddr::V6(v) if v.scope_id() == 0 && is_link_local_v6(v.ip()) => Some(*v.ip()),
        _ => None,
    };
    if let Some(ip) = zoneless {
        let known = with_scope(to);
        if known != to {
            // Not walked again: a TV that is off would cost every LAN's share of the time. Gone from that
            // interface: the next connection walks them all.
            return connect_one(known, local, within).inspect_err(|_| forget_interface(&ip));
        }
    }
    let ways = scoped(to);
    let each = within / ways.len().max(1) as u32;
    let mut last = None;
    for way in ways {
        match connect_one(way, local, each) {
            Ok(s) => {
                if let (Some(ip), SocketAddr::V6(w)) = (zoneless, way) {
                    remember_interface(ip, w.scope_id());
                }
                return Ok(s);
            }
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
        let index = match local {
            SocketAddr::V6(l) if l.scope_id() != 0 => l.scope_id(),
            _ => interface_for(p, Some(local.ip())),
        };
        let _ = bind_interface_v6(&s, index);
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

    fn found_of(r: &Value) -> Vec<(&str, &str)> {
        r["found"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["addr"].as_str().unwrap(), f["iface"].as_str().unwrap()))
            .collect()
    }

    /// spec/addresses.json `order`: every address worth trying, in the order tried; and `pick` is its first with no
    /// own addresses.
    #[test]
    fn the_order_tried_is_the_specs() {
        let rows = spec()["order"].as_array().unwrap().clone();
        assert_eq!(rows.len(), 13);
        for r in &rows {
            let own: Vec<Own> = r["own"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| {
                    Own::named(o["iface"].as_str().unwrap(), o["addr"].as_str().unwrap()).unwrap()
                })
                .collect();
            assert_eq!(json!(order(&found_of(r), &own)), r["want"], "{}", r["id"]);
            if own.is_empty() {
                assert_eq!(
                    pick(&found_of(r)),
                    order(&found_of(r), &[]).into_iter().next(),
                    "{}",
                    r["id"]
                );
            }
        }
    }

    fn iface_of(i: &Value) -> Iface {
        let addrs = i["addrs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| Own::named("", c.as_str().unwrap()).unwrap().ip)
            .collect();
        Iface::named(
            i["name"].as_str().unwrap(),
            addrs,
            i["up"].as_bool().unwrap(),
            i["loopback"].as_bool().unwrap(),
            i["default_route"].as_bool().unwrap(),
        )
    }

    /// spec/addresses.json `announce`: what a receiver announces, on which interface.
    #[test]
    fn what_is_announced_is_the_specs() {
        let rows = spec()["announce"].as_array().unwrap().clone();
        assert_eq!(rows.len(), 11);
        for r in &rows {
            let ifaces: Vec<Iface> = r["ifaces"]
                .as_array()
                .unwrap()
                .iter()
                .map(iface_of)
                .collect();
            let listens = Listens::parse(r["listens"].as_str().unwrap()).unwrap();
            let got: Vec<Value> = announce(&ifaces, listens, r["only"].as_str())
                .into_iter()
                .map(|(i, a)| json!({"iface": i.name, "addr": a.to_string()}))
                .collect();
            assert_eq!(json!(got), r["want"], "{}", r["id"]);
        }
    }

    /// spec/addresses.json `fallback`: the race over real sockets on loopback, a port that refuses and one that
    /// listens; the whole race within the row's time (a refusal starts the next at once). Windows retries a SYN its
    /// peer refused (TcpMaxConnectRetransmissions, on loopback too), so there a refusal is known only after about
    /// 2 s: the next address starts at `STAGGER` instead, the same one is kept, and a refusal still pending when the
    /// race is won is not among those that failed.
    #[test]
    fn the_race_is_the_specs() {
        let rows = spec()["fallback"].as_array().unwrap().clone();
        assert_eq!(rows.len(), 3);
        for r in &rows {
            let mut keep = Vec::new();
            let mut ways = Vec::new();
            let mut no_v6 = false;
            for t in r["targets"].as_array().unwrap() {
                let ip: IpAddr = t["addr"].as_str().unwrap().parse().unwrap();
                let Ok(l) = TcpListener::bind(SocketAddr::new(ip, 0)) else {
                    no_v6 = true;
                    break;
                };
                ways.push((l.local_addr().unwrap(), None));
                if t["listens"].as_bool().unwrap() {
                    keep.push(l);
                } // else dropped: the port refuses now
            }
            if no_v6 {
                eprintln!("no IPv6 loopback here: {} skipped", r["id"]);
                continue;
            }
            let at = std::time::Instant::now();
            let got = race_with(&ways, |to, l| connect(to, l, Duration::from_secs(5)));
            let ms = at.elapsed().as_millis() as u64;
            // Windows: up to its own retries of a refused SYN later, and STAGGER for each address after the first.
            let late = if cfg!(windows) { 5000 } else { 0 };
            let want = &r["want"];
            assert_eq!(
                json!(got.won.as_ref().map(|(_, a)| a.ip().to_string())),
                want["connected"],
                "{}",
                r["id"]
            );
            let failed: Vec<String> = got.failed.iter().map(|(a, _)| a.ip().to_string()).collect();
            if cfg!(windows) {
                let all: Vec<&str> = want["failed"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap())
                    .collect();
                assert!(
                    all.starts_with(&failed.iter().map(|f| f.as_str()).collect::<Vec<_>>()),
                    "{}: {failed:?}",
                    r["id"]
                );
            } else {
                assert_eq!(json!(failed), want["failed"], "{}", r["id"]);
            }
            assert!(
                ms < want["within_ms"].as_u64().unwrap() + late,
                "{}: {ms} ms",
                r["id"]
            );
        }
    }

    /// luch-parity spec/sweep.json `not_a_lan`, in its order (a copy of the spec's list).
    #[test]
    fn not_a_lan_has_kubernetes_lxd_and_incus_bridges() {
        for n in [
            "cni", "flannel", "cali", "cilium", "kube-", "vxlan", "weave", "lxdbr", "incusbr",
        ] {
            assert!(NOT_A_LAN.contains(&n), "{n}");
        }
        assert!(not_a_lan("cni0") && not_a_lan("flannel.1") && !not_a_lan("wlan0"));
    }

    /// The field report (luchd and an OBS receiver): an IPv6 address and a Docker bridge's fe80:: heard first,
    /// 192.168.0.26 tried before them; on Windows the own side is judged by the adapter's type, not its name (a
    /// Hyper-V or WSL vEthernet without a gateway is no LAN), so a receiver's address in this PC's own WSL subnet is
    /// left out and the Wi-Fi's kept.
    #[test]
    fn a_docker_bridge_and_a_wsl_subnet_go_after_or_out() {
        let found = [
            ("fe80::1c78:19ff:fe7f:d6dd", "12"),
            ("172.29.0.7", ""),
            ("192.168.0.26", ""),
            ("2001:db8::26", "12"),
        ];
        let own = |ip: &str, prefix: u8, lan: bool| Own {
            ip: ip.parse().unwrap(),
            prefix,
            lan,
        };
        let pc = [
            own("192.168.0.10", 24, true),
            own("2001:db8::10", 64, true),
            own("172.29.0.1", 20, false), // vEthernet (WSL): no gateway
        ];
        assert_eq!(
            order(&found, &pc),
            [
                "192.168.0.26",
                "2001:db8::26",
                "fe80::1c78:19ff:fe7f:d6dd%12"
            ]
        );
        let ways: Vec<SocketAddr> = order(&found, &pc)
            .iter()
            .map(|a| socket_addr(a, 47800).unwrap())
            .collect();
        assert_eq!(ways[2].to_string(), "[fe80::1c78:19ff:fe7f:d6dd%12]:47800");
    }

    /// A receiver's IPv6 address refuses (it listens on IPv4 alone) and its IPv4 one answers: the connection is made
    /// all the same, to the IPv4 one, at once, and `reached` says it is there.
    #[test]
    fn an_ipv6_address_that_refuses_falls_back_to_ipv4() {
        let Ok(v6) = TcpListener::bind("[::1]:0") else {
            eprintln!("no IPv6 loopback: skipped");
            return;
        };
        let port = v6.local_addr().unwrap().port();
        drop(v6); // refuses now
        let Ok(v4) = TcpListener::bind(("127.0.0.1", port)) else {
            eprintln!("port {port} taken on IPv4: skipped");
            return;
        };
        let to: SocketAddr = format!("[::1]:{port}").parse().unwrap();
        let four: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        remember_ways("v6-refuses", &[to, four]);
        assert_eq!(ways_to(to), [to, four]);
        let at = std::time::Instant::now();
        let s = connect_raced(to, None, Duration::from_secs(2)).unwrap();
        // At once; on Windows, which retries a refused SYN, at STAGGER (`the_race_is_the_specs`).
        let soon = if cfg!(windows) { STAGGER * 2 } else { STAGGER };
        assert!(at.elapsed() < soon, "{:?}", at.elapsed());
        let _ = v4.accept().unwrap();
        assert_eq!(reached(to, &s), four);
        // The address that answered goes first next time, the other still raced, on the port asked for.
        let mut tls = four;
        tls.set_port(5);
        let mut other = to;
        other.set_port(5);
        assert_eq!(ways_to(tls), [tls, other]);
        // An address two receivers have (a bridge of both): neither's others are raced for it.
        let elsewhere: SocketAddr = format!("10.9.9.9:{port}").parse().unwrap();
        remember_ways("another", &[elsewhere, four]);
        assert_eq!(ways_to(four), [four]);
        assert_eq!(ways_to(to), [to, four], "still the first's alone");
        remember_ways("another", &[]);
        // A plain connect is to the address given alone.
        assert!(connect(to, None, Duration::from_secs(2)).is_err());
        // Found again at one address alone: nothing else is raced.
        remember_ways("v6-refuses", &[four]);
        assert_eq!(ways_to(to), [to]);
    }

    /// An address that does not answer at all (a lost SYN) holds the next one back no longer than `STAGGER`; the
    /// first connection made is kept, the slow one closed when it comes, every failure said.
    #[test]
    fn a_silent_address_holds_the_next_back_250_ms() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let good = l.local_addr().unwrap();
        let silent: SocketAddr = "192.0.2.1:47800".parse().unwrap();
        let refusing: SocketAddr = "192.0.2.2:47800".parse().unwrap();
        let dial = move |to: SocketAddr, _: Option<IpAddr>| -> io::Result<TcpStream> {
            if to == silent {
                std::thread::sleep(Duration::from_millis(1500));
                Err(io::Error::new(io::ErrorKind::TimedOut, "timed out"))
            } else if to == refusing {
                Err(io::Error::new(io::ErrorKind::ConnectionRefused, "refused"))
            } else {
                TcpStream::connect(to)
            }
        };
        let at = std::time::Instant::now();
        let r = race_with(&[(silent, None), (refusing, None), (good, None)], dial);
        let took = at.elapsed();
        assert_eq!(r.won.as_ref().map(|(_, a)| *a), Some(good));
        assert_eq!(r.failed.len(), 1);
        assert_eq!(r.failed[0].0, refusing);
        assert!(took >= STAGGER && took < STAGGER * 3, "{took:?}");
        // Every one failed: all said, in one error of the first one's kind.
        let none = race_with(&[(refusing, None), (silent, None)], dial);
        assert!(none.won.is_none());
        let e = all_failed(none.failed);
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused);
        assert!(
            e.to_string().contains("192.0.2.1:47800") && e.to_string().contains("192.0.2.2:47800"),
            "{e}"
        );
    }

    /// The families a receiver's listeners take: `::` with IPV6_V6ONLY off both.
    #[test]
    fn what_listeners_take() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(Listens::of(&[a("[::]:47800")]), Listens::Both);
        assert_eq!(Listens::of(&[a("0.0.0.0:47800")]), Listens::Ipv4);
        assert_eq!(
            Listens::of(&[a("127.0.0.1:1"), a("[::1]:1")]),
            Listens::Both
        );
        assert_eq!(Listens::of(&[a("[::1]:1")]), Listens::Ipv6);
    }

    /// A receiver on Windows: its interfaces judged by type (a Hyper-V switch, a VPN: no LAN), the one with the
    /// default route first, only the families it listens on.
    #[test]
    fn a_windows_receiver_announces_its_lans_by_type() {
        let i = |name: &str, index: u32, addrs: &[&str], gw: bool, lan: bool| Iface {
            name: name.into(),
            index,
            addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
            up: true,
            loopback: false,
            default_route: gw,
            lan,
        };
        let pc = [
            i(
                "vEthernet (Default Switch)",
                31,
                &["172.20.16.1", "fe80::5"],
                false,
                false,
            ),
            i("Ethernet", 7, &["10.0.0.5"], false, true),
            i("Wi-Fi", 12, &["192.168.1.20", "fe80::1"], true, true),
        ];
        let got: Vec<(u32, String)> = announce(&pc, Listens::Ipv4, None)
            .into_iter()
            .map(|(i, a)| (i.index, a.to_string()))
            .collect();
        assert_eq!(got, [(12, "192.168.1.20".into()), (7, "10.0.0.5".into())]);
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

    /// Windows has IPV6_V6ONLY on by default: the listeners set it off themselves (Linux also turns it on by itself
    /// for a socket bound to one IPv6 address, so it is read before binding; `listen_any` binds `::`).
    #[test]
    fn a_v6_listener_has_v6only_off_set() {
        assert!(!dual_stack_socket().unwrap().only_v6().unwrap());
    }

    /// One socket on `::` takes both families (on Linux, CI's and Docker's, and on Windows, where IPV6_V6ONLY is on
    /// unless set off: a connection over loopback asks no firewall).
    #[cfg(any(target_os = "linux", windows))]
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

    /// A receiver's listener on `::` takes both families, so it announces both (where this computer has IPv6).
    #[test]
    fn the_dual_stack_listener_announces_both_families() {
        let l = listen_any(0).unwrap();
        let at = l.local_addr().unwrap();
        if at.is_ipv4() {
            eprintln!("no IPv6 here: an IPv4 listener, IPv4 announced");
            assert_eq!(Listens::of(&[at]), Listens::Ipv4);
            return;
        }
        assert_eq!(at.ip(), IpAddr::V6(Ipv6Addr::UNSPECIFIED));
        assert_eq!(Listens::of(&[at]), Listens::Both);
    }

    /// Read as runner/addresses.py reads it: the zone is what follows the first `%`, empty or not; an IPv4 address's
    /// is dropped.
    #[test]
    fn zones_are_read_as_the_reference_reads_them() {
        let z = |t: &str| parse_zoned(t).map(|(a, z)| (a.to_string(), z));
        let p = |a: &str, z: &str| Some((a.to_string(), z.to_string()));
        assert_eq!(z("fe80::1%"), p("fe80::1", ""));
        assert_eq!(z("[fe80::1%12]"), p("fe80::1", "12"));
        assert_eq!(z("fe80::1%a%b"), p("fe80::1", "a%b"));
        assert_eq!(z("192.168.1.20%eth0"), p("192.168.1.20", ""));
        assert_eq!(z("::ffff:192.168.1.20%3"), p("192.168.1.20", ""));
        assert_eq!(z("[fe80::1"), None);
        assert_eq!(z("tv.local"), None);
        assert_eq!(host("fe80::1%"), Some("fe80::1".parse().unwrap()));
    }

    /// A zone named by its interface's name is that interface's number off Windows too.
    #[cfg(unix)]
    #[test]
    fn a_zone_name_is_its_interface_number() {
        assert!(zone_index("lo0") != 0 || zone_index("lo") != 0);
        assert_eq!(zone_index("no-such-interface"), 0);
        assert_eq!(zone_index("12"), 12);
    }

    /// A socket address keeps its scope when bound to (a link-local local address of a control connection), at a
    /// free port; what is kept of a receiver's address has no zone.
    #[test]
    fn a_local_address_keeps_its_scope() {
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert_eq!(at("[fe80::1%7]:47800").at(), at("[fe80::1%7]:0"));
        assert_eq!(at("[::ffff:192.168.1.20]:5").at(), at("192.168.1.20:0"));
        assert_eq!(
            bind_addr(at("[fe80::1%7]:0"), Some(&at("[fe80::2%9]:1"))),
            at("[fe80::1%7]:0"),
            "its own scope first"
        );
        assert_eq!(
            bind_addr(at("[fe80::1]:0"), Some(&at("[fe80::2%9]:1"))),
            at("[fe80::1%9]:0"),
            "else the peer's"
        );
        assert_eq!(without_zone(at("[fe80::1%7]:47800")), at("[fe80::1]:47800"));
        assert_eq!(
            crate::levels::key(&at("[fe80::1%7]:47800")),
            crate::levels::key(&at("[fe80::1]:47800")),
            "one TV, found by mDNS or by its QR link"
        );
    }

    /// The interface a zoneless link-local address answered on is kept: it is connected there again, and its media
    /// go there.
    #[test]
    fn a_zoneless_link_local_address_keeps_the_scope_it_answered_on() {
        let a: Ipv6Addr = "fe80::1c2b:3cff:fe4d:5e6f".parse().unwrap();
        let zoneless = SocketAddr::V6(SocketAddrV6::new(a, 47800, 0, 0));
        assert_eq!(with_scope(zoneless), zoneless, "never reached: walked");
        remember_interface(a, 12);
        assert_eq!(
            with_scope(zoneless).to_string(),
            "[fe80::1c2b:3cff:fe4d:5e6f%12]:47800"
        );
        let scoped = SocketAddr::V6(SocketAddrV6::new(a, 47800, 0, 5));
        assert_eq!(with_scope(scoped), scoped, "a zone given is kept");
        forget_interface(&a);
        assert_eq!(with_scope(zoneless), zoneless);
    }

    /// macOS has fe80::1 on lo0: a zoneless link-local address is walked over the LANs (a wrong one first), and the
    /// one it answered on is remembered and read off the connection.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_zoneless_link_local_connection_remembers_its_scope() {
        let lo0 = zone_index("lo0");
        let Ok(l) = TcpListener::bind(SocketAddr::V6(SocketAddrV6::new(
            "fe80::1".parse().unwrap(),
            0,
            0,
            lo0,
        ))) else {
            eprintln!("no fe80::1 on lo0: skipped");
            return;
        };
        fn scopes() -> Vec<u32> {
            vec![0xfff0, zone_index("lo0")]
        }
        set_lan_scopes(scopes);
        let port = l.local_addr().unwrap().port();
        let to: SocketAddr = format!("[fe80::1]:{port}").parse().unwrap();
        let c = connect(to, None, Duration::from_secs(4)).unwrap();
        let _ = l.accept().unwrap();
        assert_eq!(
            reached(to, &c).to_string(),
            format!("[fe80::1%{lo0}]:{port}")
        );
        assert_eq!(with_scope(to), reached(to, &c));
        // Again: straight to lo0.
        let _c2 = connect(to, None, Duration::from_secs(4)).unwrap();
        let _ = l.accept().unwrap();
        forget_interface(&"fe80::1".parse().unwrap());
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
