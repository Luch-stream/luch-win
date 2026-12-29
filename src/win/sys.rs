//! Process and thread settings for a steady, short path, as Sunshine sets them (docs/windows.md, "Timing"), each a
//! guard that puts things back when the session ends.

use std::os::windows::io::AsRawSocket;

use windows::core::{w, Interface};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter1, IDXGIAdapter3, IDXGIDevice, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
    DXGI_QUERY_VIDEO_MEMORY_INFO,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::NetworkManagement::QoS::{
    QOSAddSocketToFlow, QOSCloseHandle, QOSCreateHandle, QOSTrafficTypeAudioVideo,
    QOSTrafficTypeVoice, QOS_NON_ADAPTIVE_FLOW, QOS_VERSION,
};
use windows::Win32::NetworkManagement::WiFi::{
    wlan_interface_state_connected, wlan_intf_opcode_media_streaming_mode, WlanCloseHandle,
    WlanEnumInterfaces, WlanFreeMemory, WlanOpenHandle, WlanSetInterface, WLAN_INTERFACE_INFO,
    WLAN_INTERFACE_INFO_LIST,
};
use windows::Win32::Networking::WinSock::SOCKET;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetThreadDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
    DESKTOP_READOBJECTS, DF_ALLOWOTHERACCOUNTHOOK, HDESK,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateWaitableTimerExW,
    GetCurrentProcess, GetCurrentThreadId, SetPriorityClass, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, HIGH_PRIORITY_CLASS, INFINITE, NORMAL_PRIORITY_CLASS,
    TIMER_ALL_ACCESS,
};

use crate::lang::Lang;
use crate::pipeline::Clock;

/// The language the person reads: Windows' display language, as far as Luch has words for it (lang.rs).
pub fn ui_lang() -> Lang {
    // SAFETY: no arguments.
    Lang::of_windows(unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() })
}

/// QueryPerformanceCounter in microseconds: the clock DXGI stamps flips with (LastPresentTime) and WGC's
/// SystemRelativeTime is in, so capture times need no conversion between clocks.
pub struct Qpc {
    freq: u64,
}

impl Qpc {
    pub fn new() -> Self {
        let mut f = 0i64;
        // SAFETY: valid out-pointer; never fails on Windows XP and later.
        unsafe { QueryPerformanceFrequency(&mut f) }.ok();
        Qpc {
            freq: f.max(1) as u64,
        }
    }

    pub fn ticks_to_us(&self, ticks: i64) -> u64 {
        (ticks.max(0) as u128 * 1_000_000 / self.freq as u128) as u64
    }
}

impl Default for Qpc {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for Qpc {
    fn now_us(&self) -> u64 {
        let mut t = 0i64;
        // SAFETY: valid out-pointer.
        unsafe { QueryPerformanceCounter(&mut t) }.ok();
        self.ticks_to_us(t)
    }
}

/// For the session: 1 ms timer resolution, a high-priority process, the display and system kept awake, Wi-Fi in
/// media streaming mode (`WlanStreaming`). Sunshine
/// (src/platform/windows/misc.cpp:1216-1228, display_base.cpp:254-258) also asks NtSetTimerResolution for 0.5 ms
/// and raises the GPU scheduling class; the first is not done here, the second is `GpuClass`'s.
pub struct SessionGuard {
    _wlan: Option<WlanStreaming>,
}

impl SessionGuard {
    pub fn start() -> Self {
        // SAFETY: plain calls without pointers.
        unsafe {
            timeBeginPeriod(1);
            let _ = SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS);
            SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        }
        SessionGuard {
            _wlan: WlanStreaming::start(),
        }
    }
}

/// Every connected Wi-Fi adapter in media streaming mode while this lives: the driver keeps the radio out of power
/// save and puts off its background scans, each of which is tens of milliseconds off the channel (Moonlight asks the
/// same of the PC it plays on). Documented WLAN API, no administrator needed; Windows undoes it when the handle is
/// closed, the process's end included. None without Wi-Fi (the WLAN service not running) or with no adapter connected.
pub struct WlanStreaming(HANDLE);

// SAFETY: a WLAN client handle belongs to the process, not to the thread that opened it.
unsafe impl Send for WlanStreaming {}

impl WlanStreaming {
    pub fn start() -> Option<Self> {
        let mut version = 0u32;
        let mut h = HANDLE::default();
        // SAFETY: valid out-pointers; version 2 is the WLAN API of Vista and later.
        if unsafe { WlanOpenHandle(2, None, &mut version, &mut h) } != 0 {
            return None;
        }
        let guard = WlanStreaming(h);
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        // SAFETY: our handle and a valid out-pointer; the list is freed below.
        if unsafe { WlanEnumInterfaces(h, None, &mut list) } != 0 || list.is_null() {
            return None;
        }
        let on: i32 = 1; // BOOL TRUE
        let mut set = 0;
        // SAFETY: the list holds dwNumberOfItems entries from InterfaceInfo on (a C flexible array).
        unsafe {
            let n = (*list).dwNumberOfItems as usize;
            let first = std::ptr::addr_of!((*list).InterfaceInfo).cast::<WLAN_INTERFACE_INFO>();
            for i in 0..n {
                let info = &*first.add(i);
                if info.isState != wlan_interface_state_connected {
                    continue;
                }
                let r = WlanSetInterface(
                    h,
                    &info.InterfaceGuid,
                    wlan_intf_opcode_media_streaming_mode,
                    std::mem::size_of::<i32>() as u32,
                    (&on as *const i32).cast(),
                    None,
                );
                if r == 0 {
                    set += 1;
                }
            }
            WlanFreeMemory(list as *const _);
        }
        (set > 0).then_some(guard)
    }
}

impl Drop for WlanStreaming {
    fn drop(&mut self) {
        // SAFETY: our handle; closing it ends the media streaming mode it set.
        let _ = unsafe { WlanCloseHandle(self.0, None) };
    }
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        // SAFETY: as above.
        unsafe {
            SetThreadExecutionState(ES_CONTINUOUS);
            let _ = SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
            timeEndPeriod(1);
        }
    }
}

/// The process's GPU scheduling class raised while a picture is made (gpu_class.rs says where and why).
pub struct GpuClass(());

static GPU_CLASS: std::sync::Mutex<crate::gpu_class::Class> =
    std::sync::Mutex::new(crate::gpu_class::Class::new());

/// The GPU the last picture was made on, for a report (`GpuClass::trouble`).
static GPU: std::sync::Mutex<Option<IDXGIAdapter1>> = std::sync::Mutex::new(None);

/// D3DKMT_SCHEDULINGPRIORITYCLASS (d3dkmthk.h).
const GPU_CLASS_NORMAL: i32 = 2;
const GPU_CLASS_REALTIME: i32 = 5;

impl GpuClass {
    /// For a picture on `vendor`'s GPU, `adapter`; None where the class is left alone.
    pub fn raise(vendor: crate::settings::Vendor, adapter: &IDXGIAdapter1) -> Option<Self> {
        *GPU.lock().unwrap_or_else(|p| p.into_inner()) = Some(adapter.clone());
        let env = std::env::var(crate::gpu_class::ENV).ok();
        if !crate::gpu_class::wants(vendor, env.as_deref()) {
            return None;
        }
        // The lock is held over the call, so two sessions' calls do not change places.
        let mut class = GPU_CLASS.lock().unwrap_or_else(|p| p.into_inner());
        if class.hold() {
            match set_gpu_class(GPU_CLASS_REALTIME) {
                Ok(()) => {
                    class.raised();
                    eprintln!("[luch-win] GPU class: realtime");
                }
                Err(e) => eprintln!("[luch-win] GPU class: left as it was ({e})"),
            }
        }
        Some(GpuClass(()))
    }

    /// gpu_class::trouble.
    pub fn trouble() -> String {
        let (words, back) = {
            let mut class = GPU_CLASS.lock().unwrap_or_else(|p| p.into_inner());
            (class.words(), class.trouble())
        };
        // Asked on a thread of its own: a driver that hangs may not answer, and the report must go all the same.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(gpu_facts());
        });
        let facts = rx
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap_or_else(|_| "the driver does not answer".into());
        if back {
            let r = set_gpu_class(GPU_CLASS_NORMAL);
            eprintln!("[luch-win] GPU class: back to normal for good ({r:?})");
        }
        format!("GPU class {words}, {facts}")
    }
}

impl Drop for GpuClass {
    fn drop(&mut self) {
        let mut class = GPU_CLASS.lock().unwrap_or_else(|p| p.into_inner());
        if class.release() {
            let _ = set_gpu_class(GPU_CLASS_NORMAL);
        }
    }
}

/// The driver's version, hardware-accelerated GPU scheduling and the GPU's memory, as far as Windows says them.
fn gpu_facts() -> String {
    let Some(a) = GPU.lock().unwrap_or_else(|p| p.into_inner()).clone() else {
        return "no GPU yet".into();
    };
    // HwSchMode: 2 on, 1 off; not there on a PC that never had the switch.
    let mut mode = 0u32;
    let mut len = std::mem::size_of::<u32>() as u32;
    // SAFETY: a value of our own of the size given; COM calls on a valid adapter with owned out-values.
    unsafe {
        let hags = RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers"),
            w!("HwSchMode"),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut mode as *mut u32).cast()),
            Some(&mut len),
        );
        let hags = match (hags.is_ok(), mode) {
            (true, 2) => "on",
            (true, _) => "off",
            _ => "not set",
        };
        // As Device Manager writes it: four 16-bit numbers.
        let driver = a.CheckInterfaceSupport(&IDXGIDevice::IID).map_or_else(
            |_| "not known".to_string(),
            |v| {
                let v = v as u64;
                format!(
                    "{}.{}.{}.{}",
                    v >> 48,
                    v >> 32 & 0xffff,
                    v >> 16 & 0xffff,
                    v & 0xffff
                )
            },
        );
        let gb = |b: u64| b as f64 / (1u64 << 30) as f64;
        let total = a.GetDesc1().map_or(0, |d| d.DedicatedVideoMemory as u64);
        let mut m = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // What Windows lets this process have shrinks as others fill the GPU's memory.
        let memory = match a
            .cast::<IDXGIAdapter3>()
            .and_then(|a| a.QueryVideoMemoryInfo(0, DXGI_MEMORY_SEGMENT_GROUP_LOCAL, &mut m))
        {
            Ok(()) => format!(
                "memory for Luch {:.1} of {:.1} GB, {:.1} used by it",
                gb(m.Budget),
                gb(total),
                gb(m.CurrentUsage)
            ),
            Err(_) => format!("memory {:.1} GB", gb(total)),
        };
        format!("hardware scheduling {hags}, driver {driver}, {memory}")
    }
}

/// gdi32's D3DKMTSetProcessSchedulingPriorityClass, looked up at run time as Sunshine and OBS do: it is documented for
/// drivers' makers only.
fn set_gpu_class(class: i32) -> Result<(), String> {
    use windows::core::s;
    use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
    type SetClass = unsafe extern "system" fn(HANDLE, i32) -> i32;
    // SAFETY: gdi32 is loaded in every GUI process; the function has this signature (d3dkmthk.h), an NTSTATUS back.
    let status = unsafe {
        let gdi32 = GetModuleHandleW(w!("gdi32.dll")).map_err(|e| format!("gdi32: {e}"))?;
        let set = GetProcAddress(gdi32, s!("D3DKMTSetProcessSchedulingPriorityClass"))
            .ok_or("gdi32 has no such call")?;
        std::mem::transmute::<unsafe extern "system" fn() -> isize, SetClass>(set)(
            GetCurrentProcess(),
            class,
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(format!("NTSTATUS {status:#010x}"))
    }
}

/// MMCSS for the calling thread: "Capture" for the video thread, "Pro Audio" for WASAPI (Sunshine audio.cpp:701).
pub struct Mmcss(HANDLE);

impl Mmcss {
    pub fn join(task: windows::core::PCWSTR) -> Option<Self> {
        let mut index = 0u32;
        // SAFETY: task is a valid wide string, index a valid out-pointer.
        unsafe { AvSetMmThreadCharacteristicsW(task, &mut index) }
            .ok()
            .map(Mmcss)
    }

    pub fn capture() -> Option<Self> {
        Self::join(w!("Capture"))
    }

    pub fn pro_audio() -> Option<Self> {
        Self::join(w!("Pro Audio"))
    }
}

impl Drop for Mmcss {
    fn drop(&mut self) {
        // SAFETY: the handle came from AvSetMmThreadCharacteristicsW.
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

/// Moves the calling thread to the desktop that takes input now: the user's, the secure desktop of a UAC prompt or
/// the lock screen. Desktop Duplication only sees the desktop of its thread, so this goes before every
/// DuplicateOutput (Sunshine misc.cpp:247-263). Reaching the secure desktop needs SYSTEM (a service), see
/// docs/windows.md, "Privileges".
/// Per-monitor DPI aware (v2), before any window or capture: DuplicateOutput1 refuses a process that is not, with
/// DXGI_ERROR_UNSUPPORTED (0x887A0004), and a scaled monitor would otherwise be read at its scaled size.
pub fn dpi_aware() {
    use windows::Win32::UI::HiDpi::{
        SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    };
    // SAFETY: no pointers; fails harmlessly when already set (a manifest) or before Windows 10 1703.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// This PC's IPv4 addresses on interfaces that are up, but loopback, tunnels (a VPN) and link-local ones, each with
/// whether its network is swept for receivers (find::sweepable: a real LAN or this PC's own hotspot).
pub fn lan_addresses() -> Vec<(std::net::Ipv4Addr, bool)> {
    lans()
        .into_iter()
        .map(|l| (l.addr, crate::find::sweepable(&l)))
        .collect()
}

/// Whether `ip` is this PC's address on a Wi-Fi adapter: AirPlay plays further ahead over Wi-Fi (tvs::wireless).
pub fn is_wifi(ip: std::net::IpAddr) -> bool {
    lans().into_iter().any(|l| {
        l.if_type == crate::find::WIFI && std::net::IpAddr::V4(l.addr) == crate::addr::canonical(ip)
    })
}

/// The LAN address to reach `to` from: the one on `to`'s network (PROTOCOL.md 2), so that neither a VPN's default
/// route nor a proxy's TUN adapter takes the connection. Windows sends from the interface of the bound address.
/// IPv6: a stable address on `to`'s prefix (find::local_for_v6); a link-local `to` needs its scope (`local_for_scoped`).
pub fn local_for(to: std::net::IpAddr) -> Option<std::net::IpAddr> {
    match to {
        std::net::IpAddr::V4(to) => {
            let lans: Vec<_> = lans().into_iter().map(|l| (l.addr, l.prefix)).collect();
            crate::find::local_for(&lans, to).map(Into::into)
        }
        std::net::IpAddr::V6(v6) => match crate::addr::canonical(to) {
            std::net::IpAddr::V4(_) => local_for(crate::addr::canonical(to)),
            _ => crate::find::local_for_v6(&lan6s(), v6, 0).map(Into::into),
        },
    }
}

/// `local_for` with the scope of a link-local IPv6 address: the link-local address of that interface.
pub fn local_for_scoped(to: std::net::SocketAddr) -> Option<std::net::IpAddr> {
    match to {
        std::net::SocketAddr::V6(v) if crate::addr::canonical(to.ip()).is_ipv6() => {
            crate::find::local_for_v6(&lan6s(), *v.ip(), v.scope_id()).map(Into::into)
        }
        _ => local_for(to.ip()),
    }
}

/// The interface number of this PC's address `ip` (0: none of its LANs'): what an IPv6 socket is bound to
/// (IPV6_UNICAST_IF) and a link-local address's scope.
pub fn interface_of(ip: std::net::IpAddr) -> u32 {
    match crate::addr::canonical(ip) {
        std::net::IpAddr::V4(a) => adapters()
            .into_iter()
            .find(|(l, _)| l.addr == a)
            .map_or(0, |(_, i)| i),
        std::net::IpAddr::V6(a) => lan6s()
            .into_iter()
            .find(|l| l.addr == a)
            .map_or(0, |l| l.index),
    }
}

/// `lans6`, the LANs' alone (find::lan6): no VPN or virtual adapter gives the address a connection goes from.
fn lan6s() -> Vec<crate::find::Lan6> {
    lans6().into_iter().filter(crate::find::lan6).collect()
}

/// Whether a receiver's address (of its mDNS answer) is on one of this PC's LANs: an address of a network this PC
/// is not on is no way to it (mdns::browse_both).
fn on_lan(a: &std::net::IpAddr) -> bool {
    match crate::addr::canonical(*a) {
        std::net::IpAddr::V4(v4) => {
            let lans: Vec<_> = lans().into_iter().map(|l| (l.addr, l.prefix)).collect();
            crate::find::local_for(&lans, v4).is_some()
        }
        std::net::IpAddr::V6(v6) => crate::find::on_lan_v6(&lan6s(), v6),
    }
}

/// The interfaces of this PC's LANs that have IPv6, by number: where mDNS asks over IPv6, and where a link-local
/// address without a zone is tried (PROTOCOL.md 1e, 2).
pub fn lan_scopes() -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    for l in lans6().into_iter().filter(crate::find::lan6) {
        if crate::addr::is_link_local_v6(&l.addr) && !out.contains(&l.index) {
            out.push(l.index);
        }
    }
    out
}

/// This PC's LAN addresses of both families, each with whether it is a temporary IPv6 one: what addr::own_host
/// picks the address this PC is reached at from (the web receiver's link and QR code).
pub fn own_addresses() -> Vec<(std::net::IpAddr, bool)> {
    let mut out: Vec<(std::net::IpAddr, bool)> = lans()
        .into_iter()
        .filter(crate::find::sweepable)
        .map(|l| (l.addr.into(), false))
        .collect();
    out.extend(
        lans6()
            .into_iter()
            .filter(crate::find::lan6)
            .map(|l| (l.addr.into(), l.temporary)),
    );
    out
}

/// One adapter as GetAdaptersAddresses lists it, every unicast address of both families with its on-link prefix.
struct Adapter {
    name: String,
    index: u32,
    if_type: u32,
    up: bool,
    gateway: bool,
    lan: bool,
    addrs: Vec<(std::net::IpAddr, u8)>,
}

/// Every adapter, up or not, loopback, VPNs and virtual switches included, each judged a LAN or not by its type,
/// driver and gateway (find::lan_adapter).
fn every_adapter() -> Vec<Adapter> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{
        AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
    };
    let flags = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_INCLUDE_GATEWAYS;
    // SAFETY: `sa` is null or a sockaddr the adapter list holds; its family says which it is.
    let ip = |sa: *const SOCKADDR| -> Option<std::net::IpAddr> {
        if sa.is_null() {
            return None;
        }
        unsafe {
            if (*sa).sa_family == AF_INET {
                let sin = &*(sa as *const SOCKADDR_IN);
                Some(std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr)).into())
            } else if (*sa).sa_family == AF_INET6 {
                let sin = &*(sa as *const SOCKADDR_IN6);
                Some(std::net::Ipv6Addr::from(sin.sin6_addr.u.Byte).into())
            } else {
                None
            }
        }
    };
    let mut size = 32 * 1024u32;
    let mut buf: Vec<u64> = Vec::new();
    // SAFETY: as in `adapters`: a u64-aligned buffer of `size` bytes, walked while it lives.
    unsafe {
        for _ in 0..3 {
            buf = vec![0u64; size as usize / 8 + 1];
            let r = GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            );
            if r == 0 {
                break;
            }
            if r != 111 {
                return Vec::new(); // not ERROR_BUFFER_OVERFLOW
            }
        }
        let mut out = Vec::new();
        let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !a.is_null() {
            let ad = &*a;
            let name = ad.FriendlyName.to_string().unwrap_or_default();
            let description = ad.Description.to_string().unwrap_or_default();
            let gateway = !ad.FirstGatewayAddress.is_null();
            let mut addrs = Vec::new();
            let mut u = ad.FirstUnicastAddress;
            while !u.is_null() {
                if let Some(ip) = ip((*u).Address.lpSockaddr) {
                    addrs.push((ip, (*u).OnLinkPrefixLength));
                }
                u = (*u).Next;
            }
            let index = match ad.Anonymous1.Anonymous.IfIndex {
                0 => ad.Ipv6IfIndex,
                i => i,
            };
            out.push(Adapter {
                lan: crate::find::lan_adapter(ad.IfType, &name, &description, gateway),
                name,
                index,
                if_type: ad.IfType,
                up: ad.OperStatus == IfOperStatusUp,
                gateway,
                addrs,
            });
            a = ad.Next;
        }
        out
    }
}

/// This PC's own addresses with their prefixes, each with whether its adapter is a LAN (find::lan_adapter: a
/// Hyper-V or WSL switch without a gateway, a VPN, a tunnel is not): addr::order leaves out a receiver's address in a
/// subnet that is this PC's own virtual one.
pub fn own_nets() -> Vec<crate::addr::Own> {
    every_adapter()
        .into_iter()
        .filter(|a| a.up)
        .flat_map(|a| {
            let lan = a.lan;
            a.addrs
                .into_iter()
                .map(move |(ip, prefix)| crate::addr::Own { ip, prefix, lan })
        })
        .collect()
}

/// Every adapter as addr::announce takes it: its number, its addresses, up or not, loopback or not, with a gateway
/// (the default route) or not, a LAN by type (find::lan_adapter) rather than by a name.
pub fn ifaces() -> Vec<crate::addr::Iface> {
    every_adapter()
        .into_iter()
        .map(|a| crate::addr::Iface {
            name: a.name,
            index: a.index,
            addrs: a.addrs.into_iter().map(|(ip, _)| ip).collect(),
            up: a.up,
            loopback: a.if_type == 24,
            default_route: a.gateway,
            lan: a.lan,
        })
        .collect()
}

/// Every IPv6 address of the adapters that are up, but loopback, tunnels and VPNs' adapters (find::vpn_adapter), as
/// find::Lan6; an address that is not preferred (tentative, duplicate, deprecated) left out.
pub fn lans6() -> Vec<crate::find::Lan6> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
        IP_ADAPTER_ADDRESS_DNS_ELIGIBLE,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{
        IpDadStatePreferred, IpPrefixOriginRouterAdvertisement, IpSuffixOriginRandom, AF_INET6,
        AF_UNSPEC, SOCKADDR, SOCKADDR_IN6,
    };
    const LOOPBACK: u32 = 24;
    const TUNNEL: u32 = 131;
    let flags = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_INCLUDE_GATEWAYS;
    // SAFETY: `sa` is null or a sockaddr the adapter list holds; its family says which it is.
    let v6 = |sa: *const SOCKADDR| unsafe {
        (!sa.is_null() && (*sa).sa_family == AF_INET6).then(|| {
            let sin = &*(sa as *const SOCKADDR_IN6);
            std::net::Ipv6Addr::from(sin.sin6_addr.u.Byte)
        })
    };
    let mut size = 32 * 1024u32;
    let mut buf: Vec<u64> = Vec::new();
    // SAFETY: as in `adapters`: a u64-aligned buffer of `size` bytes, walked while it lives.
    unsafe {
        for _ in 0..3 {
            buf = vec![0u64; size as usize / 8 + 1];
            let r = GetAdaptersAddresses(
                AF_UNSPEC.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            );
            if r == 0 {
                break;
            }
            if r != 111 {
                return Vec::new(); // not ERROR_BUFFER_OVERFLOW
            }
        }
        let mut out = Vec::new();
        let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !a.is_null() {
            let ad = &*a;
            if ad.OperStatus == IfOperStatusUp
                && ad.IfType != LOOPBACK
                && ad.IfType != TUNNEL
                && ad.Ipv6IfIndex != 0
                && !crate::find::vpn_adapter(
                    &ad.FriendlyName.to_string().unwrap_or_default(),
                    &ad.Description.to_string().unwrap_or_default(),
                )
            {
                let gateway = !ad.FirstGatewayAddress.is_null();
                let name = ad.FriendlyName.to_string().unwrap_or_default();
                let mut u = ad.FirstUnicastAddress;
                while !u.is_null() {
                    let uu = &*u;
                    if let Some(ip) = v6(uu.Address.lpSockaddr) {
                        if !ip.is_loopback()
                            && !ip.is_unspecified()
                            && uu.DadState == IpDadStatePreferred
                        {
                            // A temporary address (RFC 4941): a random suffix on a router-advertised prefix, and
                            // never registered in DNS (Windows' stable address has a random suffix too, but is
                            // DNS-eligible).
                            let dns =
                                uu.Anonymous.Anonymous.Flags & IP_ADAPTER_ADDRESS_DNS_ELIGIBLE != 0;
                            let random = uu.SuffixOrigin == IpSuffixOriginRandom
                                && uu.PrefixOrigin == IpPrefixOriginRouterAdvertisement;
                            out.push(crate::find::Lan6 {
                                name: name.clone(),
                                addr: ip,
                                prefix: (*u).OnLinkPrefixLength,
                                index: ad.Ipv6IfIndex,
                                if_type: ad.IfType,
                                gateway,
                                temporary: random && !dns && !crate::addr::is_link_local_v6(&ip),
                            });
                        }
                    }
                    u = (*u).Next;
                }
            }
            a = ad.Next;
        }
        out
    }
}

/// Every IPv4 address of the adapters that are up, but loopback, tunnels and link-local ones, as find::Lan (with
/// the adapter's type and gateway, for find::sweepable), and the adapter's index.
fn adapters() -> Vec<(crate::find::Lan, u32)> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR, SOCKADDR_IN};
    const LOOPBACK: u32 = 24;
    const TUNNEL: u32 = 131;
    let flags = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_INCLUDE_GATEWAYS;
    // SAFETY: `sa` is null or a sockaddr the adapter list holds; its family says which it is.
    let v4 = |sa: *const SOCKADDR| unsafe {
        (!sa.is_null() && (*sa).sa_family == AF_INET).then(|| {
            let sin = &*(sa as *const SOCKADDR_IN);
            std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr))
        })
    };
    let mut size = 32 * 1024u32;
    let mut buf: Vec<u64> = Vec::new();
    // SAFETY: the buffer is u64-aligned and `size` bytes long; the list it holds is walked while it lives.
    unsafe {
        for _ in 0..3 {
            buf = vec![0u64; size as usize / 8 + 1];
            let r = GetAdaptersAddresses(
                AF_INET.0 as u32,
                flags,
                None,
                Some(buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH),
                &mut size,
            );
            if r == 0 {
                break;
            }
            if r != 111 {
                return Vec::new(); // not ERROR_BUFFER_OVERFLOW
            }
        }
        let mut out = Vec::new();
        let mut a = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
        while !a.is_null() {
            let ad = &*a;
            if ad.OperStatus == IfOperStatusUp
                && ad.IfType != LOOPBACK
                && ad.IfType != TUNNEL
                && !crate::find::vpn_adapter(
                    &ad.FriendlyName.to_string().unwrap_or_default(),
                    &ad.Description.to_string().unwrap_or_default(),
                )
            {
                let mut gateway = None;
                let mut g = ad.FirstGatewayAddress;
                while !g.is_null() && gateway.is_none() {
                    gateway = v4((*g).Address.lpSockaddr);
                    g = (*g).Next;
                }
                let name = ad.FriendlyName.to_string().unwrap_or_default();
                let index = ad.Anonymous1.Anonymous.IfIndex;
                let mut u = ad.FirstUnicastAddress;
                while !u.is_null() {
                    if let Some(ip) = v4((*u).Address.lpSockaddr) {
                        if !ip.is_loopback() && !ip.is_link_local() {
                            out.push((
                                crate::find::Lan {
                                    name: name.clone(),
                                    addr: ip,
                                    prefix: (*u).OnLinkPrefixLength,
                                    up: true,
                                    if_type: ad.IfType,
                                    gateway,
                                },
                                index,
                            ));
                        }
                    }
                    u = (*u).Next;
                }
            }
            a = ad.Next;
        }
        out
    }
}

fn lans() -> Vec<crate::find::Lan> {
    adapters().into_iter().map(|(l, _)| l).collect()
}

/// The neighbours Windows knows (its ARP table), each with its adapter's name: hosts known to be up, asked first.
fn neighbours(adapters: &[(crate::find::Lan, u32)]) -> Vec<(std::net::Ipv4Addr, String)> {
    use windows::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIpNetTable2, MIB_IPNET_ROW2, MIB_IPNET_TABLE2,
    };
    use windows::Win32::Networking::WinSock::AF_INET;
    let mut table: *mut MIB_IPNET_TABLE2 = std::ptr::null_mut();
    // SAFETY: GetIpNetTable2 allocates the table, read while it lives and freed once with FreeMibTable.
    unsafe {
        if GetIpNetTable2(AF_INET, &mut table).is_err() || table.is_null() {
            return Vec::new();
        }
        // The rows follow the header: the array is declared with one, the table holds NumEntries.
        let first = std::ptr::addr_of!((*table).Table) as *const MIB_IPNET_ROW2;
        let rows = std::slice::from_raw_parts(first, (*table).NumEntries as usize);
        let out = rows
            .iter()
            // Incomplete (1) and unreachable (0) are no host; probe, delay, stale, reachable and permanent are.
            .filter(|r| r.State.0 >= 2 && r.Address.si_family == AF_INET)
            .filter_map(|r| {
                let ip =
                    std::net::Ipv4Addr::from(u32::from_be(r.Address.Ipv4.sin_addr.S_un.S_addr));
                let name = adapters
                    .iter()
                    .find(|(_, i)| *i == r.InterfaceIndex)?
                    .0
                    .name
                    .clone();
                Some((ip, name))
            })
            .collect();
        FreeMibTable(table as *const _);
        out
    }
}

/// The devices that show their screen when asked (PROTOCOL.md 4n), by mDNS alone (1b: they are not swept for).
pub fn find_senders() -> Vec<crate::mdns::Found> {
    let all: Vec<std::net::Ipv4Addr> = lans().into_iter().map(|l| l.addr).collect();
    crate::mdns::browse_senders(
        &all,
        &lan_scopes(),
        &on_lan,
        &own_nets(),
        std::time::Duration::from_millis(2500),
    )
    .unwrap_or_default()
}

/// Every LAN receiver: mDNS over each interface and, at the same time, a sweep (PROTOCOL.md 1b: both start at
/// once), so a receiver mDNS cannot reach (this PC's own Mobile Hotspot, a network that drops multicast) is found
/// next to those it does; one found both ways is listed as mDNS found it. `scan`: the sweep alone, as the Mac app's
/// "Ask Every Address of This Network".
pub fn find_receivers(scan: bool) -> Vec<(crate::mdns::Found, crate::find::Via)> {
    let adapters = adapters();
    let lans: Vec<crate::find::Lan> = adapters.iter().map(|(l, _)| l.clone()).collect();
    let (id, name) = (super::sender_id(), super::host_name());
    let targets = crate::find::order(&lans, &neighbours(&adapters));
    let swept = std::thread::spawn(move || crate::find::sweep(targets, (&id, &name)));
    let mut out: Vec<(crate::mdns::Found, crate::find::Via)> = Vec::new();
    if !scan {
        let all: Vec<std::net::Ipv4Addr> = lans.iter().map(|l| l.addr).collect();
        // Over IPv6 too, on each LAN interface that has it (PROTOCOL.md 1a, 2).
        let heard = crate::mdns::browse_both(
            &all,
            &lan_scopes(),
            &on_lan,
            &own_nets(),
            std::time::Duration::from_millis(2500),
        )
        .unwrap_or_default();
        out.extend(heard.into_iter().map(|f| (f, crate::find::Via::Mdns)));
    }
    for f in swept.join().unwrap_or_default() {
        if !out.iter().any(|(o, _)| o.id == f.id) {
            out.push((f, crate::find::Via::Scan));
        }
    }
    out
}

pub fn follow_input_desktop() -> bool {
    // SAFETY: a desktop a thread uses cannot be closed: the new one is closed only when the switch failed, the one
    // this thread opened before only after the switch; the one it started on belongs to the process and stays.
    unsafe {
        let Ok(d) = OpenInputDesktop(
            DF_ALLOWOTHERACCOUNTHOOK,
            false,
            DESKTOP_ACCESS_FLAGS(0x10000000),
        ) else {
            return false;
        };
        FOLLOWED.with(|f| {
            let mut f = f.borrow_mut();
            if f.opened.is_none() {
                f.home = GetThreadDesktop(GetCurrentThreadId()).ok();
            }
            if SetThreadDesktop(d).is_err() {
                let _ = CloseDesktop(d);
                return false;
            }
            if let Some(old) = f.opened.replace(d) {
                let _ = CloseDesktop(old);
            }
            true
        })
    }
}

/// What `follow_input_desktop` did on this thread: the desktop it started on, and the one Luch opened and it is on
/// now. When the thread ends it goes back home, and the opened one is closed: no handle stays behind a show.
struct Followed {
    home: Option<HDESK>,
    opened: Option<HDESK>,
}

impl Drop for Followed {
    fn drop(&mut self) {
        // SAFETY: the thread leaves the opened desktop for its own first one before closing it; if it cannot, the
        // handle stays (a desktop in use cannot be closed).
        unsafe {
            if let (Some(home), Some(opened)) = (self.home, self.opened.take()) {
                if SetThreadDesktop(home).is_ok() {
                    let _ = CloseDesktop(opened);
                } else {
                    eprintln!(
                        "a thread that followed the input desktop could not go back to its own"
                    );
                }
            }
        }
    }
}

thread_local! {
    static FOLLOWED: std::cell::RefCell<Followed> =
        const { std::cell::RefCell::new(Followed { home: None, opened: None }) };
}

/// Whether this process can open the desktop that takes input now: not while the secure desktop of a UAC prompt or
/// the lock screen is up (only SYSTEM opens that). Only looks: the thread's desktop stays as it is.
pub fn input_desktop_opens() -> bool {
    // SAFETY: the handle is closed at once; nothing else is done with it.
    unsafe {
        match OpenInputDesktop(DF_ALLOWOTHERACCOUNTHOOK, false, DESKTOP_READOBJECTS) {
            Ok(d) => {
                let _ = CloseDesktop(d);
                true
            }
            Err(_) => false,
        }
    }
}

/// A sleep to a deadline with the high-resolution waitable timer (Windows 10 1809+, Sunshine misc.cpp:1827-1833),
/// or a plain one before that.
pub struct Timer(HANDLE);

impl Timer {
    pub fn new() -> windows::core::Result<Self> {
        // SAFETY: no pointers but the optional name, None.
        unsafe {
            CreateWaitableTimerExW(
                None,
                None,
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS.0,
            )
            .or_else(|_| CreateWaitableTimerExW(None, None, 0, TIMER_ALL_ACCESS.0))
            .map(Timer)
        }
    }

    pub fn sleep(&self, d: std::time::Duration) {
        // Negative: relative, in 100 ns.
        let due = -((d.as_nanos() / 100) as i64).max(1);
        // SAFETY: the timer handle is ours; due is a valid pointer for the call.
        unsafe {
            if SetWaitableTimer(self.0, &due, 0, None, None, false).is_ok() {
                WaitForSingleObject(self.0, INFINITE);
            }
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: our handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// DSCP marks through qWAVE: Windows drops IP_TOS from applications, but a QoS flow sets CS5 for video and CS6/7 for
/// voice, which Wi-Fi maps to its video and voice queues (Sunshine misc.cpp:1683-1777). qWAVE is missing on
/// Windows Server; then nothing is marked.
pub struct Qos(HANDLE);

// SAFETY: a qWAVE handle is not tied to the thread that made it; the sound thread keeps its flow while it sends.
unsafe impl Send for Qos {}

impl Qos {
    pub fn new() -> Option<Self> {
        let v = QOS_VERSION {
            MajorVersion: 1,
            MinorVersion: 0,
        };
        let mut h = HANDLE::default();
        // SAFETY: valid pointers for the call.
        unsafe { QOSCreateHandle(&v, &mut h) }
            .as_bool()
            .then_some(())?;
        Some(Qos(h))
    }

    /// Marks a connected UDP socket; `voice` for audio.
    pub fn add(&self, sock: &std::net::UdpSocket, voice: bool) -> bool {
        let kind = if voice {
            QOSTrafficTypeVoice
        } else {
            QOSTrafficTypeAudioVideo
        };
        let mut flow = 0u32;
        // SAFETY: the socket is connected (the destination is taken from it) and outlives the flow.
        unsafe {
            QOSAddSocketToFlow(
                self.0,
                SOCKET(sock.as_raw_socket() as usize),
                None,
                kind,
                Some(QOS_NON_ADAPTIVE_FLOW),
                &mut flow,
            )
        }
        .as_bool()
    }
}

impl Drop for Qos {
    fn drop(&mut self) {
        // SAFETY: our handle.
        let _ = unsafe { QOSCloseHandle(self.0) };
    }
}

/// The console's display: 0 off, 1 on, 2 dimmed (GUID_CONSOLE_DISPLAY_STATE), as the power manager last said; on
/// until it says otherwise.
static DISPLAY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// The power manager's word on the display (it calls once at once with the state now, then on each change).
unsafe extern "system" fn display_changed(
    _context: *const core::ffi::c_void,
    _type: u32,
    setting: *const core::ffi::c_void,
) -> u32 {
    use windows::Win32::System::Power::POWERBROADCAST_SETTING;
    let s = setting as *const POWERBROADCAST_SETTING;
    // SAFETY: the setting the power manager passes, its data a DWORD for this GUID.
    unsafe {
        if !s.is_null() && (*s).DataLength >= 4 {
            let v = std::ptr::read_unaligned((*s).Data.as_ptr() as *const u32);
            DISPLAY.store(v, std::sync::atomic::Ordering::Relaxed);
        }
    }
    0
}

/// Whether this PC's display is off (asleep): told by the power manager, which is asked once per process (no window
/// needed: a callback, DEVICE_NOTIFY_CALLBACK).
pub fn display_off() -> bool {
    use windows::Win32::System::Power::{
        PowerSettingRegisterNotification, DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS,
    };
    use windows::Win32::UI::WindowsAndMessaging::DEVICE_NOTIFY_CALLBACK;
    static ASKED: std::sync::Once = std::sync::Once::new();
    ASKED.call_once(|| {
        // GUID_CONSOLE_DISPLAY_STATE.
        static GUID: windows::core::GUID =
            windows::core::GUID::from_u128(0x6fe69556_704a_47a0_8f24_c28d936fda47);
        // Kept for the process: the registration reads it on each change.
        let params: &'static mut DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS =
            Box::leak(Box::new(DEVICE_NOTIFY_SUBSCRIBE_PARAMETERS {
                Callback: Some(display_changed),
                Context: std::ptr::null_mut(),
            }));
        let mut handle = std::ptr::null_mut();
        // SAFETY: the GUID and the parameters live for the process; the handle is an out-pointer to a local.
        let r = unsafe {
            PowerSettingRegisterNotification(
                &GUID,
                DEVICE_NOTIFY_CALLBACK,
                HANDLE(params as *mut _ as *mut _),
                &mut handle,
            )
        };
        if r.0 != 0 {
            eprintln!(
                "[luch-win] the display's state is not known here (error {})",
                r.0
            );
        }
    });
    DISPLAY.load(std::sync::atomic::Ordering::Relaxed) == 0
}

/// What a show's capture shows now (monitor::Capture): `window`, the one window shared, minimized; the display off;
/// the input desktop not this session's (locked, another user). A UAC prompt's secure desktop reads as screen_off too:
/// nothing of this session is captured while it is up, and it goes within moments.
pub fn capture_now(window: Option<isize>) -> crate::monitor::Capture {
    let hidden = window.is_some_and(|h| {
        // SAFETY: a plain query of a window handle.
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::IsIconic(windows::Win32::Foundation::HWND(
                h as *mut _,
            ))
        }
        .as_bool()
    });
    crate::monitor::Capture::of(hidden, display_off(), !input_desktop_opens())
}
