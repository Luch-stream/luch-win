//! Turning a TV on: what `crate::wake` keeps, filled from what the tray finds (the MAC from Windows' neighbour table,
//! GetIpNetTable2), and the Wake-on-LAN packet or the remote's Bluetooth signal through another receiver that is on.

use std::net::Ipv4Addr;
use std::path::PathBuf;

use crate::mdns::Found;
use crate::wake::{self, Known};

pub fn known_file() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("Luch").join("known.json"))
}

pub fn known() -> Known {
    known_file().map(|f| wake::load(&f)).unwrap_or_default()
}

/// The MAC address Windows has for `ip` in its neighbour (ARP) table, once it has talked to it.
pub fn mac_of(ip: Ipv4Addr) -> Option<String> {
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIpNetTable2, MIB_IPNET_TABLE2,
    };
    use windows::Win32::Networking::WinSock::AF_INET;
    let mut table: *mut MIB_IPNET_TABLE2 = std::ptr::null_mut();
    // SAFETY: the table Windows allocates is read within its NumEntries and freed with FreeMibTable.
    unsafe {
        if GetIpNetTable2(AF_INET, &mut table).is_err() || table.is_null() {
            return None;
        }
        let rows =
            std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        let mut out = None;
        for r in rows {
            if r.Address.si_family != AF_INET {
                continue;
            }
            let a = Ipv4Addr::from(u32::from_be(r.Address.Ipv4.sin_addr.S_un.S_addr));
            // 0 unreachable, 1 incomplete: no address learned
            if a == ip && r.PhysicalAddressLength == 6 && r.State.0 > 1 {
                let mac = wake::format_mac(&r.PhysicalAddress[..6]);
                if wake::parse_mac(&mac).is_some() {
                    out = Some(mac);
                    break;
                }
            }
        }
        FreeMibTable(table as *const _);
        out
    }
}

/// Notes the receivers just found, with their MACs; the file is written only when something changed.
pub fn remember(found: &[Found]) {
    let Some(file) = known_file() else { return };
    let mut all = wake::load(&file);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut changed = false;
    for f in found {
        let mac = mac_of(*f.to.ip());
        changed |= wake::merge(
            &mut all,
            &f.id,
            &f.name,
            &f.model,
            *f.to.ip(),
            mac.as_deref(),
            now,
        );
    }
    if changed {
        let _ = wake::save(&file, &all);
    }
}

/// Turns on the known receiver `id`: the magic packet when its MAC is known, and the remote's signal through one of
/// `relays` (receivers on now, paired with: nothing is asked on their screens) when it was learned. The ways tried.
pub fn wake(
    id: &str,
    relays: &[crate::control::Target],
    ui: &mut dyn crate::control::PairUi,
) -> Result<Vec<String>, String> {
    let all = known();
    let r = all.get(id).ok_or(format!("unknown TV {id}"))?;
    let (mut tried, mut errors) = (Vec::new(), Vec::new());
    if let Some(mac) = r["mac"].as_str().and_then(wake::parse_mac) {
        let last = r["address"].as_str().and_then(|a| a.parse().ok());
        let lans: Vec<Ipv4Addr> = super::sys::lan_addresses()
            .into_iter()
            .map(|l| l.0)
            .collect();
        match wake::send_wol(&mac, &wake::wol_targets(last, &lans)) {
            Ok(()) => tried.push("Wake-on-LAN".to_string()),
            Err(e) => errors.push(format!("Wake-on-LAN: {e}")),
        }
    }
    if let Some(data) = r["ble"].as_str().and_then(wake::parse_hex) {
        let dir = crate::pair::config_dir().ok();
        let paired: Vec<_> = relays
            .iter()
            .filter(|t| t.id != id && t.tls_port > 0)
            .filter(|t| {
                dir.as_ref()
                    .is_some_and(|d| crate::pair::pinned_fp(d, &t.id).is_some())
            })
            .cloned()
            .collect();
        match wake::relay(
            &paired,
            &data,
            (&super::sender_id(), &super::host_name()),
            ui,
        ) {
            Ok(by) => tried.push(format!("the remote's signal, sent by {by}")),
            Err(e) => errors.push(format!("Bluetooth: {e}")),
        }
    }
    if tried.is_empty() {
        return Err(if errors.is_empty() {
            wake::hint(r).to_string()
        } else {
            errors.join("; ")
        });
    }
    Ok(tried)
}
