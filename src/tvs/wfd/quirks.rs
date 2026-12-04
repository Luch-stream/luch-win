//! What real sinks need beyond the spec, in one table. Each rule says which sinks it is for (by what they say of
//! themselves: their RTSP User-Agent, their name, their M3 answer), what it changes, and where it was learned
//! (docs/miracast.md lists the sources). A rule is only added for a behaviour someone has seen on a device.

use super::proto::Params;

/// What a sink said of itself before the choice of the session's format.
#[derive(Clone, Debug, Default)]
pub struct Sink {
    /// The User-Agent (or Server) header of its RTSP messages.
    pub agent: String,
    /// The name it was found by (mDNS instance, P2P device name).
    pub name: String,
    /// Its M3 answer.
    pub caps: Params,
}

impl Sink {
    fn says(&self, needle: &str) -> bool {
        let n = needle.to_ascii_lowercase();
        self.agent.to_ascii_lowercase().contains(&n) || self.name.to_ascii_lowercase().contains(&n)
    }
}

/// How a session with a sink goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quirks {
    /// M16 keep-alives (GET_PARAMETER) every `KEEPALIVE`; a sink that answers one with an error gets no more.
    pub keepalive: bool,
    /// `wfd_sec_low_latency_mode: on` after PLAY, once the sink has sent a `wfd_sec_*` parameter itself.
    pub sec_low_latency: bool,
    /// Ask a Samsung in Multi View for the full screen (`wfd_sec_view_mode: full`).
    pub sec_full_view: bool,
    /// `microsoft_latency_management_capability: low` in M4.
    pub ms_low_latency: bool,
    /// H.264 Constrained Baseline even where the sink names High too.
    pub baseline_only: bool,
    /// How far PTS run ahead of the PCR (ms).
    pub lead_ms: u32,
    /// The least TS rate, padded with null packets (kbit/s).
    pub floor_kbps: u32,
}

impl Default for Quirks {
    fn default() -> Quirks {
        Quirks {
            keepalive: true,
            sec_low_latency: false,
            sec_full_view: false,
            ms_low_latency: false,
            baseline_only: false,
            lead_ms: 100,
            floor_kbps: 4_000,
        }
    }
}

/// One line of the table: which sinks, and what changes.
pub struct Rule {
    pub name: &'static str,
    pub when: fn(&Sink) -> bool,
    pub then: fn(&mut Quirks),
}

/// The table. Later rules win where two touch the same knob.
pub const RULES: &[Rule] = &[
    Rule {
        // Samsung TVs (Tizen) list `wfd_sec_*` parameters and react to them: low latency mode shrinks their sound
        // buffer (sway-miracast, sinks/samsung-tizen65); in Multi View they show us in a corner until asked for the
        // full screen. The low latency mode only goes out after the TV sent one of its own: an unknown parameter
        // makes other sinks refuse a whole request.
        name: "samsung-sec",
        when: |s| {
            s.says("SEC-") || s.says("samsung") || s.caps.names().any(|n| n.starts_with("wfd_sec_"))
        },
        then: |q| {
            q.sec_low_latency = true;
            q.sec_full_view = true;
        },
    },
    Rule {
        // Constrained Baseline is the only H.264 profile Samsung's TVs take (sway-miracast's history), whatever
        // else a firmware lists.
        name: "samsung-cbp",
        when: |s| s.says("SEC-") || s.says("samsung"),
        then: |q| q.baseline_only = true,
    },
    Rule {
        // Sinks with Microsoft's extensions take a lower latency when asked (MS-WFDPE 2.4).
        name: "microsoft-latency",
        when: |s| s.caps.has("microsoft_latency_management_capability"),
        then: |q| q.ms_low_latency = true,
    },
    Rule {
        // The Microsoft Wireless Display Adapter ends the session on an M16 GET_PARAMETER (fluxcast); it watches
        // the TCP connection instead.
        name: "microsoft-adapter",
        when: |s| s.says("microsoft"),
        then: |q| {
            q.keepalive = false;
            q.ms_low_latency = true;
        },
    },
];

/// The quirks of a sink, and the names of the rules that made them (for the log and `Stats`). `LUCH_WFD_LEAD_MS`
/// and `LUCH_WFD_FLOOR_KBPS` set those two knobs for a measurement in the latency lab.
pub fn of(s: &Sink) -> (Quirks, Vec<&'static str>) {
    let mut q = Quirks::default();
    let mut used = Vec::new();
    for r in RULES {
        if (r.when)(s) {
            (r.then)(&mut q);
            used.push(r.name);
        }
    }
    let env = |k: &str| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
    };
    if let Some(ms) = env("LUCH_WFD_LEAD_MS") {
        q.lead_ms = ms.min(1000);
    }
    if let Some(kbps) = env("LUCH_WFD_FLOOR_KBPS") {
        q.floor_kbps = kbps.min(50_000);
    }
    (q, used)
}
