//! Process and thread settings for a steady, short path, as Sunshine sets them (docs/windows.md, "Timing"), each a
//! guard that puts things back when the session ends.

use std::os::windows::io::AsRawSocket;

use windows::core::w;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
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
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
    DF_ALLOWOTHERACCOUNTHOOK,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateWaitableTimerExW,
    GetCurrentProcess, SetPriorityClass, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, HIGH_PRIORITY_CLASS, INFINITE, NORMAL_PRIORITY_CLASS,
    TIMER_ALL_ACCESS,
};

use crate::pipeline::Clock;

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
/// and raises the GPU scheduling class; those are undocumented and come after measuring.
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
/// whether it has a gateway (a real LAN, worth sweeping; a virtual machine's or a capture driver's network has none).
pub fn lan_addresses() -> Vec<(std::net::Ipv4Addr, bool)> {
    lans().into_iter().map(|(ip, _, gw, _)| (ip, gw)).collect()
}

/// Whether `ip` is this PC's address on a Wi-Fi adapter: AirPlay plays further ahead over Wi-Fi (tvs::wireless).
pub fn is_wifi(ip: std::net::IpAddr) -> bool {
    lans()
        .into_iter()
        .any(|(a, _, _, wifi)| wifi && std::net::IpAddr::V4(a) == ip)
}

/// The LAN address to reach `to` from: the one on `to`'s network (PROTOCOL.md 2), so that neither a VPN's default
/// route nor a proxy's TUN adapter takes the connection. Windows sends from the interface of the bound address.
pub fn local_for(to: std::net::Ipv4Addr) -> Option<std::net::Ipv4Addr> {
    let lans: Vec<_> = lans().into_iter().map(|(ip, p, _, _)| (ip, p)).collect();
    crate::find::local_for(&lans, to)
}

/// `lan_addresses` with each address's on-link prefix length, and whether its adapter is Wi-Fi.
fn lans() -> Vec<(std::net::Ipv4Addr, u8, bool, bool)> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
        GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};
    const LOOPBACK: u32 = 24;
    const TUNNEL: u32 = 131;
    const WIFI: u32 = 71; // IF_TYPE_IEEE80211
    let flags = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_INCLUDE_GATEWAYS;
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
            if ad.OperStatus == IfOperStatusUp && ad.IfType != LOOPBACK && ad.IfType != TUNNEL {
                let gateway = !ad.FirstGatewayAddress.is_null();
                let mut u = ad.FirstUnicastAddress;
                while !u.is_null() {
                    let sa = (*u).Address.lpSockaddr;
                    if !sa.is_null() && (*sa).sa_family == AF_INET {
                        let sin = &*(sa as *const SOCKADDR_IN);
                        let ip = std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.S_un.S_addr));
                        if !ip.is_loopback() && !ip.is_link_local() {
                            out.push((ip, (*u).OnLinkPrefixLength, gateway, ad.IfType == WIFI));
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

/// Every LAN receiver: mDNS over each interface, then a sweep of those with a gateway if that found none.
/// `scan`: the sweep alone, as the Mac app's "Ask Every Address of This Network".
pub fn find_receivers(scan: bool) -> Vec<(crate::mdns::Found, crate::find::Via)> {
    let lans = lan_addresses();
    let all: Vec<std::net::Ipv4Addr> = lans.iter().map(|l| l.0).collect();
    if !scan {
        let heard =
            crate::mdns::browse(&all, std::time::Duration::from_millis(2500)).unwrap_or_default();
        if !heard.is_empty() {
            return heard
                .into_iter()
                .map(|f| (f, crate::find::Via::Mdns))
                .collect();
        }
    }
    let wired: Vec<std::net::Ipv4Addr> = lans.iter().filter(|l| l.1).map(|l| l.0).collect();
    let (id, name) = (super::sender_id(), super::host_name());
    crate::find::sweep(&wired, (&id, &name))
        .into_iter()
        .map(|f| (f, crate::find::Via::Scan))
        .collect()
}

pub fn follow_input_desktop() -> bool {
    // SAFETY: the desktop handle is closed after use; SetThreadDesktop keeps its own reference.
    unsafe {
        let Ok(d) = OpenInputDesktop(
            DF_ALLOWOTHERACCOUNTHOOK,
            false,
            DESKTOP_ACCESS_FLAGS(0x10000000),
        ) else {
            return false;
        };
        let ok = SetThreadDesktop(d).is_ok();
        let _ = CloseDesktop(d);
        ok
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
