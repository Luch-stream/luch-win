//! Finding receivers the way the Mac app and luchd climb their ladder: mDNS first, and when it finds nothing (a
//! network that drops multicast, a guest Wi-Fi), every address of each LAN asked on the control port with a probe
//! hello (PROTOCOL.md 1b), which a receiver answers without asking its person anything and without keeping it.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use luch_proto::{control, CONTROL_PORT, MAX_LINE, VERSION as PROTOCOL_VERSION};
use serde_json::{json, Value};

use crate::mdns::Found;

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
pub fn from_welcome(w: &Value, to: SocketAddr) -> Option<Found> {
    if w["t"] != "welcome" || w["v"].as_u64() != Some(PROTOCOL_VERSION as u64) {
        return None;
    }
    let id = w["id"].as_str().filter(|s| !s.is_empty())?;
    Some(Found {
        id: id.into(),
        name: w["name"].as_str().unwrap_or(id).into(),
        model: w["model"].as_str().unwrap_or("").into(),
        to,
        ways: vec![to],
        tls_port: w["tls_port"].as_u64().unwrap_or(0) as u16,
    })
}

/// Who is at `to`: a probe hello, its welcome, a bye.
pub fn probe(to: SocketAddr, me: (&str, &str)) -> Option<Found> {
    probe_from(to, None, me)
}

/// `probe` from the local address `from` (PROTOCOL.md 1b, 2): bound before connecting, so the connection leaves by
/// that adapter, whatever a VPN's default route says. Either family.
pub fn probe_from(to: SocketAddr, from: Option<IpAddr>, me: (&str, &str)) -> Option<Found> {
    let s = connect_from(to, from)?;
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

fn connect_from(to: SocketAddr, from: Option<IpAddr>) -> Option<TcpStream> {
    crate::addr::connect(to, from, CONNECT).ok()
}

/// An IPv4 address of an adapter, with what decides whether its network is swept (PROTOCOL.md 1b).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lan {
    /// The adapter's friendly name ("Wi-Fi", "Local Area Connection* 12").
    pub name: String,
    pub addr: Ipv4Addr,
    pub prefix: u8,
    /// OperStatus up.
    pub up: bool,
    /// IF_TYPE: 6 Ethernet, 71 Wi-Fi, 24 loopback, 131 tunnel, 23 PPP, 53 virtual, 243/244 mobile broadband.
    pub if_type: u32,
    /// Its default gateway, if it has one.
    pub gateway: Option<Ipv4Addr>,
}

/// Adapter types never swept: loopback, tunnel, PPP, virtual (WireGuard's and Wintun's VPNs), mobile broadband.
pub const NEVER_SWEPT: [u32; 6] = [24, 131, 23, 53, 243, 244];
/// Wi-Fi (IF_TYPE_IEEE80211).
pub const WIFI: u32 = 71;
/// Internet Connection Sharing's own address: Mobile Hotspot's and a shared Ethernet's.
pub const ICS_HOST: Ipv4Addr = Ipv4Addr::new(192, 168, 137, 1);
/// At most this many addresses per adapter: the /22 around ours.
pub const MAX_HOSTS: u32 = 1024;

/// Whether `l`'s network is asked for receivers: up, a /8 or smaller, of no type that is a VPN, a tunnel or a cellular link, and a
/// real LAN: it has a gateway, is Wi-Fi (Mobile Hotspot's Wi-Fi Direct adapter has no gateway) or holds ICS's
/// address. A virtual machine's or a capture driver's Ethernet has none of these.
pub fn sweepable(l: &Lan) -> bool {
    l.up && l.prefix >= 8
        && !NEVER_SWEPT.contains(&l.if_type)
        && (l.gateway.is_some() || l.if_type == WIFI || l.addr == ICS_HOST)
}

fn mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix.min(32) as u32)
    }
}

/// The addresses of `l`'s network (cut to the /22 around ours), nearest to ours first, without ours, the network
/// and the broadcast address.
pub fn targets(l: &Lan) -> Vec<Ipv4Addr> {
    let prefix = l.prefix.max(32 - MAX_HOSTS.trailing_zeros() as u8);
    if prefix >= 31 {
        return Vec::new();
    }
    let me = u32::from(l.addr);
    let m = mask(prefix);
    let (net, last) = (me & m, (me & m) | !m);
    let mut hosts: Vec<u32> = (net + 1..last).filter(|&h| h != me).collect();
    hosts.sort_by_key(|&h| (h.abs_diff(me), h));
    hosts.into_iter().map(Ipv4Addr::from).collect()
}

/// The order of the sweep (PROTOCOL.md 1b): every swept adapter's gateway (on its network, even outside the /22,
/// and not ours: on a phone's hotspot, the phone, at a random address since Android 11), then the neighbours
/// Windows knows (`arp`: address and adapter name), then the rest of each network nearest first. Each target with
/// the local address it is asked from.
pub fn order(lans: &[Lan], arp: &[(Ipv4Addr, String)]) -> Vec<(Ipv4Addr, Ipv4Addr)> {
    let swept: Vec<&Lan> = lans.iter().filter(|l| sweepable(l)).collect();
    // Never an address of this PC (two adapters on one network: its own receiver would answer).
    let mut taken: std::collections::HashSet<u32> =
        lans.iter().map(|l| u32::from(l.addr)).collect();
    let mut out = Vec::new();
    for l in &swept {
        let m = mask(l.prefix);
        let (me, host) = (u32::from(l.addr), |g: u32| g & !m);
        if let Some(g) = l
            .gateway
            .map(u32::from)
            .filter(|&g| g & m == me & m && host(g) != 0 && host(g) != !m)
        {
            if taken.insert(g) {
                out.push((Ipv4Addr::from(g), l.addr));
            }
        }
    }
    let plans: Vec<Vec<Ipv4Addr>> = swept.iter().map(|l| targets(l)).collect();
    for (l, plan) in swept.iter().zip(&plans) {
        for (a, _) in arp.iter().filter(|(_, n)| *n == l.name) {
            if plan.contains(a) && taken.insert(u32::from(*a)) {
                out.push((*a, l.addr));
            }
        }
    }
    for (l, plan) in swept.iter().zip(plans) {
        for a in plan {
            if taken.insert(u32::from(a)) {
                out.push((a, l.addr));
            }
        }
    }
    out
}

/// The whole sweep is given up after this (PROTOCOL.md 1b): no new address is asked later.
const ALL: Duration = Duration::from_secs(20);

/// Every target probed in order, `AT_ONCE` at a time, each from the local address it is asked from.
pub fn sweep(targets: Vec<(Ipv4Addr, Ipv4Addr)>, me: (&str, &str)) -> Vec<Found> {
    let queue = Arc::new(Mutex::new(std::collections::VecDeque::from(targets)));
    let found = Arc::new(Mutex::new(Vec::new()));
    let me = (me.0.to_string(), me.1.to_string());
    let until = std::time::Instant::now() + ALL;
    let workers: Vec<_> = (0..AT_ONCE)
        .map(|_| {
            let (queue, found, me) = (queue.clone(), found.clone(), me.clone());
            std::thread::spawn(move || loop {
                if std::time::Instant::now() >= until {
                    return;
                }
                let Some((ip, from)) = queue.lock().unwrap().pop_front() else {
                    return;
                };
                let to = SocketAddr::from((ip, CONTROL_PORT));
                if let Some(f) = probe_from(to, Some(from.into()), (&me.0, &me.1)) {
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

/// Of this computer's LAN addresses with their on-link prefix lengths, the one whose network holds `to` (the longest
/// prefix if several do): where a connection to `to` is made from (PROTOCOL.md 2). None when `to` is on none of them
/// (a routed address): the system picks then.
pub fn local_for(lans: &[(Ipv4Addr, u8)], to: Ipv4Addr) -> Option<Ipv4Addr> {
    let mask = |p: u8| {
        if p == 0 {
            0
        } else {
            u32::MAX << (32 - p.min(32) as u32)
        }
    };
    lans.iter()
        .filter(|(ip, p)| *p > 0 && u32::from(*ip) & mask(*p) == u32::from(to) & mask(*p))
        .max_by_key(|(_, p)| *p)
        .map(|(ip, _)| *ip)
}

/// An IPv6 address of an adapter that is up (PROTOCOL.md 2), with what decides whether the adapter is a LAN and
/// which of its addresses a connection goes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lan6 {
    pub name: String,
    pub addr: std::net::Ipv6Addr,
    /// The on-link prefix length (64 on a LAN).
    pub prefix: u8,
    /// The interface's number: a link-local address's scope id.
    pub index: u32,
    /// IF_TYPE, as `Lan`'s.
    pub if_type: u32,
    /// The adapter has a default gateway (of either family).
    pub gateway: bool,
    /// A temporary address (RFC 4941): it rotates, so it is never what this computer tells others to reach it at.
    pub temporary: bool,
}

/// Words in an adapter's name or driver description that make it a VPN's, whatever type it says it is: TAP-Windows
/// (OpenVPN's and many others') says Ethernet (6), Wintun says virtual (53), ZeroTier's and some others' Ethernet too.
pub const VPN_DRIVERS: [&str; 9] = [
    "tap-windows",
    "tap-",
    "wintun",
    "wireguard",
    "openvpn",
    "zerotier",
    "tailscale",
    "nordlynx",
    "vpn",
];

/// Whether an adapter (its friendly name and its driver's description) is a VPN's: never a LAN, never where a
/// connection to a receiver goes from.
pub fn vpn_adapter(name: &str, description: &str) -> bool {
    let (n, d) = (name.to_lowercase(), description.to_lowercase());
    VPN_DRIVERS.iter().any(|w| n.contains(w) || d.contains(w))
}

/// Words in a driver's description that make an adapter a virtual machine's own switch: Hyper-V's (WSL's and the
/// Default Switch's vEthernet), VirtualBox's host-only network, VMware's VMnet. Without a gateway it leads only into
/// this PC's own machines (a Hyper-V external switch's vEthernet has the LAN's gateway: that one is the LAN).
pub const VM_SWITCHES: [&str; 3] = [
    "hyper-v virtual ethernet",
    "virtualbox host-only",
    "vmware virtual ethernet",
];

/// Whether an adapter is a virtual machine's switch with no way out (no gateway): Windows' names are no ifnames, so
/// it is told by its name (`vEthernet (WSL)`) or driver (`VM_SWITCHES`).
pub fn vm_switch(name: &str, description: &str, gateway: bool) -> bool {
    let (n, d) = (name.to_lowercase(), description.to_lowercase());
    !gateway && (n.starts_with("vethernet") || VM_SWITCHES.iter().any(|w| d.contains(w)))
}

/// Whether an adapter is a LAN a receiver may be on, for what is tried and announced (addr::order's `own`,
/// addr::announce): of no type that is never swept (loopback, a tunnel, PPP, a VPN's virtual adapter, mobile
/// broadband), no VPN's driver, no virtual machine's switch without a gateway. The judgement a name in
/// addr::NOT_A_LAN makes on Linux and macOS.
pub fn lan_adapter(if_type: u32, name: &str, description: &str, gateway: bool) -> bool {
    !NEVER_SWEPT.contains(&if_type)
        && !vpn_adapter(name, description)
        && !vm_switch(name, description, gateway)
}

/// Whether an adapter with IPv6 is a LAN a receiver may be on: of no type that is a VPN, a tunnel or a cellular
/// link, and with a gateway or Wi-Fi (an IPv6-only network has no IPv4 address to judge it by).
pub fn lan6(l: &Lan6) -> bool {
    !NEVER_SWEPT.contains(&l.if_type) && (l.gateway || l.if_type == WIFI)
}

/// Of this computer's LAN IPv6 addresses, the one to reach `to` from (PROTOCOL.md 2): for a link-local `to`, the
/// link-local address of the interface of its scope; else a stable (not temporary) address whose on-link prefix
/// holds `to`, the longest prefix, a temporary one only when there is no other. None: the system picks.
pub fn local_for_v6(
    lans: &[Lan6],
    to: std::net::Ipv6Addr,
    scope: u32,
) -> Option<std::net::Ipv6Addr> {
    use crate::addr::is_link_local_v6;
    if is_link_local_v6(&to) {
        return lans
            .iter()
            .find(|l| scope != 0 && l.index == scope && is_link_local_v6(&l.addr))
            .map(|l| l.addr);
    }
    let within = |l: &Lan6| {
        let p = l.prefix.min(128) as u32;
        let m = if p == 0 { 0 } else { u128::MAX << (128 - p) };
        p > 0 && u128::from(l.addr) & m == u128::from(to) & m
    };
    lans.iter()
        .filter(|l| !is_link_local_v6(&l.addr) && within(l))
        .max_by_key(|l| (!l.temporary, l.prefix))
        .map(|l| l.addr)
}

/// Whether `to` is on one of `lans`' networks: inside an on-link prefix, or in the /64 of an address (Windows says a
/// DHCPv6 address's prefix is /128, though its network is a /64).
pub fn on_lan_v6(lans: &[Lan6], to: std::net::Ipv6Addr) -> bool {
    use crate::addr::is_link_local_v6;
    is_link_local_v6(&to)
        || local_for_v6(lans, to, 0).is_some()
        || lans
            .iter()
            .any(|l| !is_link_local_v6(&l.addr) && u128::from(l.addr) >> 64 == u128::from(to) >> 64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Hyper-V, WSL, VirtualBox or VMware switch without a gateway is no LAN; one with the LAN's gateway (Hyper-V's
    /// external switch) is; a VPN's or a tunnel's never.
    #[test]
    fn virtual_switches_and_vpns_are_no_lan_by_type() {
        let ether = 6;
        assert!(!lan_adapter(
            ether,
            "vEthernet (WSL)",
            "Hyper-V Virtual Ethernet Adapter",
            false
        ));
        assert!(!lan_adapter(
            ether,
            "vEthernet (Default Switch)",
            "Hyper-V Virtual Ethernet Adapter #2",
            false
        ));
        assert!(!lan_adapter(
            ether,
            "Ethernet 4",
            "VirtualBox Host-Only Ethernet Adapter",
            false
        ));
        assert!(!lan_adapter(
            ether,
            "VMware Network Adapter VMnet8",
            "VMware Virtual Ethernet Adapter for VMnet8",
            false
        ));
        assert!(lan_adapter(
            ether,
            "vEthernet (External)",
            "Hyper-V Virtual Ethernet Adapter",
            true
        ));
        assert!(lan_adapter(
            ether,
            "Ethernet",
            "Realtek PCIe GbE Family Controller",
            false
        ));
        assert!(lan_adapter(
            WIFI,
            "Wi-Fi",
            "Intel(R) Wi-Fi 6E AX211 160MHz",
            true
        ));
        assert!(!lan_adapter(
            ether,
            "Ethernet 3",
            "TAP-Windows Adapter V9",
            true
        ));
        assert!(!lan_adapter(53, "WireGuard", "", false));
        assert!(!lan_adapter(24, "Loopback Pseudo-Interface 1", "", false));
    }

    #[test]
    fn a_vpns_adapter_is_never_a_lan_whatever_type_it_says() {
        assert!(vpn_adapter("Ethernet 3", "TAP-Windows Adapter V9"));
        assert!(vpn_adapter(
            "Local Area Connection",
            "Wintun Userspace Tunnel"
        ));
        assert!(vpn_adapter("WireGuard Tunnel", ""));
        assert!(vpn_adapter(
            "ZeroTier One [8056c2e21c000001]",
            "ZeroTier Virtual Port"
        ));
        assert!(!vpn_adapter("Wi-Fi", "Intel(R) Wi-Fi 6E AX211 160MHz"));
        assert!(!vpn_adapter(
            "Ethernet",
            "Realtek PCIe GbE Family Controller"
        ));
    }

    /// A receiver's address is on a LAN here when an on-link prefix holds it, or the /64 of an address does
    /// (Windows' /128 of a DHCPv6 address).
    #[test]
    fn an_ipv6_address_is_on_a_lan_by_its_prefix_or_64() {
        let l = |a: &str, prefix: u8| Lan6 {
            name: "Wi-Fi".into(),
            addr: a.parse().unwrap(),
            prefix,
            index: 12,
            if_type: WIFI,
            gateway: true,
            temporary: false,
        };
        let ip = |s: &str| s.parse::<std::net::Ipv6Addr>().unwrap();
        let ra = [l("2001:db8::5", 64)];
        assert!(on_lan_v6(&ra, ip("2001:db8::20")));
        assert!(!on_lan_v6(&ra, ip("2001:db8:0:9::20")));
        let dhcp6 = [l("2001:db8::5", 128)];
        assert!(on_lan_v6(&dhcp6, ip("2001:db8::20")));
        assert!(
            on_lan_v6(&[], ip("fe80::1")),
            "link-local: on the link it was heard on"
        );
    }

    #[test]
    fn a_connection_goes_from_the_lan_the_receiver_is_on() {
        let ip = |s: &str| s.parse::<Ipv4Addr>().unwrap();
        // Wi-Fi, a proxy's TUN adapter, a VPN's.
        let lans = [
            (ip("192.168.1.20"), 24),
            (ip("198.18.0.1"), 15),
            (ip("10.8.0.2"), 8),
        ];
        assert_eq!(
            local_for(&lans, ip("192.168.1.148")),
            Some(ip("192.168.1.20"))
        );
        assert_eq!(local_for(&lans, ip("10.8.3.4")), Some(ip("10.8.0.2")));
        assert_eq!(
            local_for(&lans, ip("192.168.2.5")),
            None,
            "routed: the system picks"
        );
        let nested = [(ip("10.0.0.2"), 8), (ip("10.1.2.3"), 16)];
        assert_eq!(
            local_for(&nested, ip("10.1.9.9")),
            Some(ip("10.1.2.3")),
            "the longest prefix"
        );
        assert_eq!(local_for(&[(ip("10.0.0.2"), 0)], ip("1.2.3.4")), None);
    }
    use std::net::TcpListener;

    fn lan(name: &str, cidr: &str, if_type: u32, gateway: Option<&str>) -> Lan {
        let (a, p) = cidr.split_once('/').unwrap();
        Lan {
            name: name.into(),
            addr: a.parse().unwrap(),
            prefix: p.parse().unwrap(),
            up: true,
            if_type,
            gateway: gateway.map(|g| g.parse().unwrap()),
        }
    }

    fn head(o: &[(Ipv4Addr, Ipv4Addr)], n: usize) -> Vec<String> {
        o.iter().take(n).map(|(a, _)| a.to_string()).collect()
    }

    #[test]
    fn a_sweep_asks_every_neighbour_but_itself() {
        let n = targets(&lan("Wi-Fi", "192.168.1.20/24", WIFI, Some("192.168.1.1")));
        assert_eq!(n.len(), 253);
        assert!(!n.contains(&Ipv4Addr::new(192, 168, 1, 20)));
        assert!(
            !n.contains(&Ipv4Addr::new(192, 168, 1, 0))
                && !n.contains(&Ipv4Addr::new(192, 168, 1, 255))
        );
        assert_eq!(
            &n[..2],
            &[
                Ipv4Addr::new(192, 168, 1, 19),
                Ipv4Addr::new(192, 168, 1, 21)
            ]
        );
        let big = targets(&lan("Wi-Fi", "10.20.130.7/16", WIFI, None));
        assert_eq!(
            big.len(),
            MAX_HOSTS as usize - 3,
            "a /16 is cut to the /22 around us"
        );
    }

    #[test]
    fn the_mobile_hotspot_is_swept_a_vpn_or_a_virtual_machine_not() {
        let hotspot = lan("Local Area Connection* 12", "192.168.137.1/24", WIFI, None);
        assert!(sweepable(&hotspot));
        assert!(
            sweepable(&lan("Ethernet 2", "192.168.137.1/24", 6, None)),
            "ICS over a cable"
        );
        assert!(sweepable(&lan(
            "Ethernet",
            "192.168.1.10/24",
            6,
            Some("192.168.1.1")
        )));
        assert!(
            !sweepable(&lan("vEthernet (WSL)", "172.29.0.1/20", 6, None)),
            "no gateway"
        );
        assert!(!sweepable(&lan(
            "WireGuard",
            "10.66.0.2/24",
            53,
            Some("10.66.0.1")
        )));
        assert!(!sweepable(&lan(
            "Tunnel",
            "10.8.0.2/24",
            131,
            Some("10.8.0.1")
        )));
        assert!(!sweepable(&lan(
            "Cellular",
            "10.41.7.2/29",
            243,
            Some("10.41.7.1")
        )));
        assert!(!sweepable(&Lan {
            up: false,
            ..hotspot
        }));
    }

    #[test]
    fn gateways_then_neighbours_then_the_rest() {
        let lans = [
            lan("Ethernet", "192.168.1.10/24", 6, Some("192.168.1.1")),
            lan("Local Area Connection* 12", "192.168.137.1/24", WIFI, None),
        ];
        let arp = [(
            Ipv4Addr::new(192, 168, 137, 44),
            "Local Area Connection* 12".to_string(),
        )];
        let o = order(&lans, &arp);
        assert_eq!(
            head(&o, 4),
            [
                "192.168.1.1",
                "192.168.137.44",
                "192.168.1.9",
                "192.168.1.11"
            ]
        );
        assert_eq!(
            o[1].1,
            Ipv4Addr::new(192, 168, 137, 1),
            "asked from the hotspot's address"
        );
        assert_eq!(o.len(), 2 * 253);
    }

    #[test]
    fn a_hotspots_client_asks_its_gateway_first_once() {
        let lans = [lan("Wi-Fi", "172.20.31.20/24", WIFI, Some("172.20.31.143"))];
        let arp = [
            (Ipv4Addr::new(172, 20, 31, 88), "Wi-Fi".to_string()),
            (Ipv4Addr::new(172, 20, 31, 143), "Wi-Fi".to_string()),
        ];
        let o = order(&lans, &arp);
        assert_eq!(
            head(&o, 4),
            [
                "172.20.31.143",
                "172.20.31.88",
                "172.20.31.19",
                "172.20.31.21"
            ]
        );
        assert_eq!(o.len(), 253);
        let off = [lan("Ethernet", "192.168.1.10/24", 6, Some("192.168.2.1"))];
        assert_eq!(
            head(&order(&off, &[]), 1),
            ["192.168.1.9"],
            "a gateway off the network is not asked"
        );
    }

    #[test]
    fn two_adapters_on_one_network_never_ask_themselves() {
        let lans = [
            lan("Ethernet", "192.168.1.10/24", 6, Some("192.168.1.1")),
            lan("Wi-Fi", "192.168.1.11/24", WIFI, Some("192.168.1.1")),
        ];
        let o = order(&lans, &[]);
        assert_eq!(
            head(&o, 4),
            ["192.168.1.1", "192.168.1.9", "192.168.1.8", "192.168.1.12"]
        );
        assert_eq!(o.len(), 252);
    }

    #[test]
    fn only_a_welcome_of_this_protocol_with_an_id_is_a_receiver() {
        let to: SocketAddr = "192.168.1.5:47800".parse().unwrap();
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
        let to = l.local_addr().unwrap();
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
    fn a_probe_goes_from_the_address_it_is_given() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = l.local_addr().unwrap();
        let tv = std::thread::spawn(move || {
            let (s, peer) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            let w = json!({"t": "welcome", "v": PROTOCOL_VERSION, "id": "tv-1", "name": "Car"});
            (&s).write_all(control::line(&w).as_bytes()).unwrap();
            peer.ip()
        });
        let f = probe_from(to, Some(Ipv4Addr::LOCALHOST.into()), ("pc-1", "Windows PC")).unwrap();
        assert_eq!(f.name, "Car");
        assert_eq!(
            tv.join().unwrap(),
            std::net::IpAddr::V4(Ipv4Addr::LOCALHOST)
        );
        assert!(
            probe_from(
                to,
                Some(Ipv4Addr::new(192, 0, 2, 1).into()),
                ("pc-1", "Windows PC")
            )
            .is_none(),
            "an address this computer does not have is no way out"
        );
    }

    /// A receiver on IPv6 is probed from the IPv6 address given (PROTOCOL.md 2).
    #[test]
    fn a_probe_reaches_an_ipv6_receiver_from_its_address() {
        let l = TcpListener::bind("[::1]:0").unwrap();
        let to = l.local_addr().unwrap();
        let tv = std::thread::spawn(move || {
            let (s, peer) = l.accept().unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            let w = json!({"t": "welcome", "v": PROTOCOL_VERSION, "id": "tv-6", "name": "Six"});
            (&s).write_all(control::line(&w).as_bytes()).unwrap();
            peer.ip()
        });
        let f = probe_from(to, Some("::1".parse().unwrap()), ("pc-1", "Windows PC")).unwrap();
        assert_eq!((f.name.as_str(), f.to), ("Six", to));
        assert_eq!(tv.join().unwrap(), "::1".parse::<IpAddr>().unwrap());
    }

    fn lan6(addr: &str, prefix: u8, index: u32, temporary: bool) -> Lan6 {
        Lan6 {
            name: "Wi-Fi".into(),
            addr: addr.parse().unwrap(),
            prefix,
            index,
            if_type: WIFI,
            gateway: true,
            temporary,
        }
    }

    #[test]
    fn an_ipv6_connection_goes_from_a_stable_address_on_the_receivers_prefix() {
        let ip = |s: &str| s.parse::<std::net::Ipv6Addr>().unwrap();
        let lans = [
            lan6("fe80::10", 64, 12, false),
            lan6("2001:db8:0:1::10", 64, 12, false),
            lan6("2001:db8:0:1:aaaa::1", 64, 12, true),
            lan6("fe80::99", 64, 30, false),
            lan6("fd12:3456:789a:1::10", 64, 30, false),
        ];
        assert_eq!(
            local_for_v6(&lans, ip("2001:db8:0:1::20"), 0),
            Some(ip("2001:db8:0:1::10"))
        );
        assert_eq!(
            local_for_v6(&lans, ip("fd12:3456:789a:1::20"), 0),
            Some(ip("fd12:3456:789a:1::10"))
        );
        assert_eq!(
            local_for_v6(&lans, ip("fe80::1"), 30),
            Some(ip("fe80::99")),
            "the scope's interface"
        );
        assert_eq!(local_for_v6(&lans, ip("fe80::1"), 0), None);
        assert_eq!(
            local_for_v6(&lans, ip("2001:db8:5::1"), 0),
            None,
            "routed: the system picks"
        );
        assert!(super::lan6(&lans[0]));
        let vpn = Lan6 {
            if_type: 53,
            ..lans[1].clone()
        };
        assert!(!super::lan6(&vpn));
    }

    #[test]
    fn nobody_there_is_nothing() {
        // A port nothing listens on: refused at once.
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let to = l.local_addr().unwrap();
        drop(l);
        assert!(probe(to, ("pc-1", "Windows PC")).is_none());
    }
}
