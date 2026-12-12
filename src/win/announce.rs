//! This PC in mDNS (PROTOCOL.md 1a): as a receiver `_luch._tcp`, as a sender `_luchsrc._tcp` (its ask port, ask.rs),
//! each with its TXT record, through Windows' own DNS-SD
//! (DnsServiceRegister, Windows 10 1809 and later). Windows' responder already owns port 5353 and is allowed through
//! the firewall on private networks, so answering there ourselves would mean sharing its socket and a firewall rule
//! for this program; the system service needs neither. One registration per LAN interface (addr::announce: never a
//! Hyper-V or WSL switch, a VPN or a tunnel), by its number.

use std::sync::mpsc;
use std::time::Duration;

use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::DNS_REQUEST_PENDING;
use windows::Win32::NetworkManagement::Dns::{
    DnsServiceConstructInstance, DnsServiceDeRegister, DnsServiceFreeInstance, DnsServiceRegister,
    DNS_QUERY_REQUEST_VERSION1, DNS_SERVICE_INSTANCE, DNS_SERVICE_REGISTER_REQUEST,
};

/// The registrations while they last, one per interface announced on; dropped, the service is withdrawn (a goodbye
/// on the network).
pub struct Announced {
    _regs: Vec<Registration>,
}

/// One registration on one interface (0: every one).
struct Registration {
    req: DNS_SERVICE_REGISTER_REQUEST,
    instance: *mut DNS_SERVICE_INSTANCE,
    /// The completion callback's sender, kept alive as long as Windows may call it.
    _done: Box<mpsc::SyncSender<u32>>,
}

// SAFETY: the pointers are owned by this value and used only from whichever thread drops it.
unsafe impl Send for Registration {}

unsafe extern "system" fn registered(
    status: u32,
    ctx: *const core::ffi::c_void,
    instance: *const DNS_SERVICE_INSTANCE,
) {
    // SAFETY: `ctx` is the Box<SyncSender> of `announce`, alive until DnsServiceDeRegister; the instance Windows
    // hands back is ours to free.
    unsafe {
        if !ctx.is_null() {
            let _ = (*(ctx as *const mpsc::SyncSender<u32>)).try_send(status);
        }
        if !instance.is_null() {
            DnsServiceFreeInstance(instance);
        }
    }
}

/// The DNS label of a service instance: mDNS takes UTF-8 up to 63 bytes, dots would split it.
fn label(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().map(|c| if c == '.' { ' ' } else { c }) {
        if out.len() + c.len_utf8() > 63 {
            break;
        }
        out.push(c);
    }
    out
}

/// Announces `_luch._tcp` on `port` with the TXT record `txt` (v, id, name, model, dec, tls), on the interfaces
/// addr::announce gives for a receiver whose ports take `listens`. Waits a moment for Windows to say whether it took
/// it.
pub fn announce(
    name: &str,
    port: u16,
    txt: &[(&str, String)],
    listens: crate::addr::Listens,
) -> Result<Announced, String> {
    announce_as("_luch._tcp", name, port, txt, listens)
}

/// The interfaces to register on, by number, in addr::announce's order (PROTOCOL.md 2: the LANs, not a Hyper-V or
/// WSL switch, a VPN or a tunnel; when none has an address, every one that is up): DNS_SERVICE_REGISTER_REQUEST's
/// InterfaceIndex takes one each. Windows' responder answers there with that interface's own addresses: it takes no
/// list of addresses per family, but a receiver listens on both (addr::listen_any) unless this PC has no IPv6, and
/// then it has no IPv6 address to announce either. None known: every interface (0), as before.
fn interfaces(listens: crate::addr::Listens) -> Vec<u32> {
    let ifaces = super::sys::ifaces();
    let mut out: Vec<u32> = Vec::new();
    for (i, _) in crate::addr::announce(&ifaces, listens, None) {
        if i.index != 0 && !out.contains(&i.index) {
            out.push(i.index);
        }
    }
    out
}

/// Announces a service of type `kind` (`_luch._tcp`, `_luchsrc._tcp`) on `port` with the TXT record `txt`, on each
/// interface `interfaces` gives; if none takes it there, on every interface.
pub fn announce_as(
    kind: &str,
    name: &str,
    port: u16,
    txt: &[(&str, String)],
    listens: crate::addr::Listens,
) -> Result<Announced, String> {
    let on = interfaces(listens);
    let mut regs = Vec::new();
    let mut why = Vec::new();
    for &index in &on {
        match register(kind, name, port, txt, index) {
            Ok(r) => regs.push(r),
            Err(e) => why.push(format!("interface {index}: {e}")),
        }
    }
    if !why.is_empty() {
        eprintln!("[luch-win] {kind} not announced on {}", why.join("; "));
    }
    if !regs.is_empty() {
        eprintln!("[luch-win] {kind} announced on interfaces {on:?}");
    }
    if regs.is_empty() {
        if !on.is_empty() {
            eprintln!("[luch-win] {kind}: announced on every interface instead");
        }
        regs.push(register(kind, name, port, txt, 0)?);
    }
    Ok(Announced { _regs: regs })
}

/// One registration on interface `index` (0: every one).
fn register(
    kind: &str,
    name: &str,
    port: u16,
    txt: &[(&str, String)],
    index: u32,
) -> Result<Registration, String> {
    let host = std::env::var("COMPUTERNAME").unwrap_or_else(|_| "windows-pc".into());
    let service = HSTRING::from(format!("{}.{kind}.local", label(name)));
    let host = HSTRING::from(format!("{host}.local"));
    let keys: Vec<HSTRING> = txt.iter().map(|(k, _)| HSTRING::from(*k)).collect();
    let values: Vec<HSTRING> = txt.iter().map(|(_, v)| HSTRING::from(v.as_str())).collect();
    let kp: Vec<PCWSTR> = keys.iter().map(|k| PCWSTR(k.as_ptr())).collect();
    let vp: Vec<PCWSTR> = values.iter().map(|v| PCWSTR(v.as_ptr())).collect();
    // SAFETY: the strings live through the call, which copies them into the instance it returns.
    let instance = unsafe {
        DnsServiceConstructInstance(
            &service,
            &host,
            None,
            None,
            port,
            0,
            0,
            kp.len() as u32,
            kp.as_ptr(),
            vp.as_ptr(),
        )
    };
    if instance.is_null() {
        return Err("DnsServiceConstructInstance failed".into());
    }
    let (tx, rx) = mpsc::sync_channel(1);
    let done = Box::new(tx);
    let req = DNS_SERVICE_REGISTER_REQUEST {
        Version: DNS_QUERY_REQUEST_VERSION1.0,
        InterfaceIndex: index,
        pServiceInstance: instance,
        pRegisterCompletionCallback: Some(registered),
        pQueryContext: &*done as *const mpsc::SyncSender<u32> as *mut _,
        ..Default::default()
    };
    // SAFETY: the request and what it points to live in the returned value until it is withdrawn.
    let r = unsafe { DnsServiceRegister(&req, None) };
    let a = Registration {
        req,
        instance,
        _done: done,
    };
    if r != DNS_REQUEST_PENDING as u32 {
        return Err(format!("DnsServiceRegister: {r}"));
    }
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(0) | Err(_) => Ok(a),
        Ok(e) => Err(format!("DNS-SD registration failed: {e}")),
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        // SAFETY: the request registered in `register`; Windows calls back once more (freeing its copy), then the
        // instance made for it is freed.
        unsafe {
            let _ = DnsServiceDeRegister(&self.req, None);
            std::thread::sleep(Duration::from_millis(200));
            DnsServiceFreeInstance(self.instance);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_labels_have_no_dots_and_fit() {
        assert_eq!(label("Den PC v1.2"), "Den PC v1 2");
        assert!(label(&"ж".repeat(100)).len() <= 63);
    }
}
