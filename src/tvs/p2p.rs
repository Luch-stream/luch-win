//! Miracast TVs heard over Wi-Fi Direct, while the tray's menu is open (docs/other-tvs.md, "Over Wi-Fi Direct: found
//! here, shown by Windows"). Windows lists Wi-Fi Direct peers to an app (`Windows.Devices.WiFiDirect`, a watcher of
//! association endpoints) with the vendor IEs each one sent; what those IEs say is read with luchd's own reader
//! (`luch_proto::wfd`), and when the watcher runs with luchd's own schedule (`luch_proto::scout`): a search takes
//! this PC's Wi-Fi off its network's channel for moments, so only while a person picks a TV, in bursts, never while
//! something is shown.
//!
//! This is the part that runs anywhere and is tested here; win/p2p.rs is the watcher itself.
//!
//! A TV found so is a row of its own (kind Miracast): one that says where it is on the LAN as an MS-MICE sink (its
//! WSC vendor extension) is mirrored over MICE there, like one found over mDNS; the others go through Windows' own
//! Connect (Win+K), as an app cannot be a Wi-Fi Direct Miracast source on Windows. A peer that answered without a
//! WFD IE but may be a screen is listed too, marked (`Control::WifiDirect { possible: true }`).

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    time::{Duration, Instant},
};

use luch_proto::{
    scout::{Discovery, Next, Scout},
    wfd::{self, Ies, Listing},
};

use super::{Control, Device, Kind};

/// One vendor IE as Windows gives it (`WiFiDirectInformationElement`): its OUI, its OUI type, its value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Element {
    pub oui: [u8; 3],
    pub kind: u8,
    pub value: Vec<u8>,
}

/// The elements as the 802.11 IEs they came in (`dd`, length, OUI, type, value), a long value in fragments of the
/// same OUI and type, which the reader joins again.
pub fn ie_run(elements: &[Element]) -> Vec<u8> {
    let mut run = Vec::new();
    for e in elements {
        // An empty value is an IE all the same.
        let chunks: Vec<&[u8]> = if e.value.is_empty() {
            vec![&[][..]]
        } else {
            e.value.chunks(255 - 4).collect()
        };
        for c in chunks {
            run.extend([0xdd, (c.len() + 4) as u8]);
            run.extend(e.oui);
            run.push(e.kind);
            run.extend_from_slice(c);
        }
    }
    run
}

/// A Wi-Fi Direct peer worth a row.
#[derive(Clone, Debug, PartialEq)]
pub struct Sighting {
    /// Windows' id of the association endpoint.
    pub id: String,
    pub name: String,
    pub ies: Ies,
    pub listing: Listing,
}

impl Sighting {
    /// What names it in a row id: its P2P device address when its IEs said it, else Windows' id.
    pub fn key(&self) -> String {
        match self.ies.device {
            Some(a) => a
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(":"),
            None => self.id.clone(),
        }
    }
}

/// A peer as a row: a sink, or a possible screen; None for a source, a printer, a phone.
pub fn sighting(id: &str, name: &str, elements: &[Element]) -> Option<Sighting> {
    let ies = wfd::read(&ie_run(elements));
    let name = ies
        .name
        .clone()
        .filter(|_| name.is_empty())
        .unwrap_or_else(|| name.to_string());
    let listing = wfd::listing(ies.wfd.as_ref(), ies.category, &name, "");
    (listing != Listing::No).then(|| Sighting {
        id: id.to_string(),
        name,
        ies,
        listing,
    })
}

/// The rows of `seen` beside the TVs found on the LAN (`lan`): a sink with MS-MICE details at one of its IPv4
/// addresses, unless an MS-MICE sink is found there already; the rest over Wi-Fi Direct, at the LAN address its WFD IE
/// gives (so it joins that TV's row) or at none.
pub fn devices(seen: &[Sighting], lan: &[Device]) -> Vec<Device> {
    let mice_at = |ip: &IpAddr| {
        lan.iter()
            .any(|d| d.control == Control::Mice && d.address == *ip)
    };
    seen.iter()
        .filter_map(|s| {
            let id = format!("miracast:p2p:{}", s.key());
            let model = "Miracast".to_string();
            let mice_ips: Vec<&IpAddr> = s
                .ies
                .mice
                .iter()
                .filter(|_| s.listing == Listing::Sink)
                .flat_map(|m| m.ips.iter().filter(|ip| ip.is_ipv4()))
                .collect();
            // Found over mDNS already, at any address it says (its MICE details or its WFD IE): that row is it.
            let wfd_ip = s.ies.wfd.as_ref().and_then(|w| w.local_ip).map(IpAddr::V4);
            if mice_ips.iter().any(|ip| mice_at(ip)) || wfd_ip.as_ref().is_some_and(mice_at) {
                return None;
            }
            match mice_ips.first().copied() {
                Some(ip) => Some(Device {
                    id,
                    kind: Kind::Miracast,
                    name: s.name.clone(),
                    model,
                    address: *ip,
                    port: super::wfd::mice::PORT,
                    local: None,
                    control: Control::Mice,
                }),
                None => Some(Device {
                    id,
                    kind: Kind::Miracast,
                    name: s.name.clone(),
                    model,
                    address: s
                        .ies
                        .wfd
                        .as_ref()
                        .and_then(|w| w.local_ip)
                        .map_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED), IpAddr::V4),
                    port: wfd::RTSP_PORT,
                    local: None,
                    control: Control::WifiDirect {
                        possible: s.listing == Listing::Possible,
                    },
                }),
            }
        })
        .collect()
}

/// A sighting stays listed this long after it was last heard (luchd's `sightings::FORGET_AFTER`).
pub const FORGET_AFTER: Duration = Duration::from_secs(300);

/// The peers heard lately, by Windows' id.
#[derive(Default)]
pub struct Seen {
    all: HashMap<String, (Sighting, Instant)>,
}

impl Seen {
    pub fn note(&mut self, s: Sighting, now: Instant) {
        self.all.insert(s.id.clone(), (s, now));
    }

    /// Forgets a peer that left (the watcher's Removed); one that is no longer a row (a sink turned source).
    pub fn forget(&mut self, id: &str) {
        self.all.remove(id);
    }

    pub fn fresh(&mut self, now: Instant) -> Vec<Sighting> {
        self.all
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < FORGET_AFTER);
        let mut v: Vec<Sighting> = self.all.values().map(|(s, _)| s.clone()).collect();
        v.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        v
    }
}

/// What finds the peers: the watcher (win/p2p.rs), or a fake in the tests.
pub trait Radio {
    /// Starts finding; Err with why it cannot (no Wi-Fi Direct here).
    fn start(&mut self) -> Result<(), String>;
    fn stop(&mut self);
}

/// The schedule driven against a Radio: the watcher runs for a burst's length, stops, and starts again when due.
pub struct Bursts {
    scout: Scout,
    t0: Instant,
    /// A burst runs until then.
    until: Option<Instant>,
    /// Why the radio could not start, once it said so: it is not asked again.
    pub cannot: Option<String>,
    /// A burst asked for while it runs anyway.
    force: bool,
    /// Opened for a search asked from a menu that has closed since: closed again after that burst.
    transient: bool,
}

impl Bursts {
    pub fn new(t0: Instant) -> Bursts {
        Bursts {
            scout: Scout::default(),
            t0,
            until: None,
            cannot: None,
            force: false,
            transient: false,
        }
    }

    fn at(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.t0)
    }

    /// The menu opened.
    pub fn open(&mut self, now: Instant) {
        self.scout.open(self.at(now));
        self.transient = false;
    }

    /// The menu closed: the burst running stops now.
    pub fn close(&mut self, radio: &mut dyn Radio) {
        self.scout.close();
        (self.force, self.transient) = (false, false);
        if self.until.take().is_some() {
            radio.stop();
        }
    }

    /// The person asked for a search ("Search Again"): a burst now, whatever the schedule.
    pub fn asked(&mut self, now: Instant) {
        if self.scout.is_open() {
            self.force = self.until.is_none();
        } else {
            self.scout.open(self.at(now));
            self.transient = true;
        }
        self.scout.touch(self.at(now));
    }

    /// Whether a burst runs now.
    pub fn running(&self) -> bool {
        self.until.is_some()
    }

    /// Starts or stops the radio as due at `now`; returns how long until it is due again (None: until something
    /// happens: the menu opens, a show ends).
    pub fn tick(
        &mut self,
        now: Instant,
        enabled: bool,
        busy: bool,
        radio: &mut dyn Radio,
    ) -> Option<Duration> {
        if let Some(until) = self.until {
            if self.scout.is_open() && enabled && !busy && now < until {
                return Some(until - now);
            }
            radio.stop();
            self.until = None;
            if self.transient {
                self.scout.close();
                self.transient = false;
            }
        }
        if self.cannot.is_some() {
            return None;
        }
        let at = self.at(now);
        let next = match self.scout.next(at, enabled, busy) {
            Next::Wait(_) if self.force => Next::Search(self.scout.policy.burst, Discovery::Social),
            n => n,
        };
        self.force = false;
        // Opened for one search the person asked for, and there is none to make now (a show, the setting off):
        // it is not kept for later.
        if matches!(next, Next::Off(_)) && self.transient {
            self.scout.close();
            self.transient = false;
        }
        match next {
            Next::Search(len, _) => match radio.start() {
                Ok(()) => {
                    self.scout.started(at);
                    self.until = Some(now + len);
                    Some(len)
                }
                Err(e) => {
                    self.cannot = Some(e);
                    None
                }
            },
            Next::Wait(d) => Some(d),
            Next::Off(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WFA: [u8; 3] = [0x50, 0x6f, 0x9a];
    const MS_WSC: [u8; 3] = [0x00, 0x50, 0xf2];

    fn el(oui: [u8; 3], kind: u8, value: &[u8]) -> Element {
        Element {
            oui,
            kind,
            value: value.to_vec(),
        }
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// A WSC IE body: the primary device type (`category`) and, if any, an MS-MICE vendor extension.
    fn wsc(category: u16, mice: Option<(&str, &str)>) -> Vec<u8> {
        let mut v = hex("10540008");
        v.extend(category.to_be_bytes());
        v.extend(hex("0050f2040001"));
        if let Some((host, ip)) = mice {
            let mut ext = wfd::MICE_VENDOR.to_vec();
            ext.extend(hex("2002"));
            ext.extend((host.len() as u16).to_be_bytes());
            ext.extend(host.as_bytes());
            ext.extend(hex("2005"));
            ext.extend((ip.len() as u16).to_be_bytes());
            ext.extend(ip.as_bytes());
            v.extend(hex("1049"));
            v.extend((ext.len() as u16).to_be_bytes());
            v.extend(ext);
        }
        v
    }

    /// The P2P IE body of a probe response: its device address in the Device Info attribute, no group.
    fn p2p(addr: [u8; 6]) -> Vec<u8> {
        let mut info = addr.to_vec();
        info.extend(hex("0188"));
        info.extend(hex("00070050f2040001"));
        info.push(0);
        let mut v = vec![13];
        v.extend((info.len() as u16).to_le_bytes());
        v.extend(info);
        v
    }

    const SAMSUNG: [u8; 6] = [0x02, 0, 0, 0, 0, 0x11];
    const SINK_IE: &str = "00000601111c440036";

    #[test]
    fn the_elements_become_the_ies_they_came_in_and_are_read() {
        let els = [
            el(WFA, 0x09, &p2p(SAMSUNG)),
            el(WFA, 0x0a, &hex(SINK_IE)),
            el(MS_WSC, 0x04, &wsc(wfd::CATEGORY_DISPLAY, None)),
        ];
        let run = ie_run(&els);
        assert_eq!(&run[..6], &[0xdd, 4 + 20, 0x50, 0x6f, 0x9a, 0x09][..]);
        let s = sighting("WiFiDirect#1", "[TV] Samsung 7 Series", &els).unwrap();
        assert_eq!(s.listing, Listing::Sink);
        assert_eq!(s.key(), "02:00:00:00:00:11");
        assert_eq!(s.ies.wfd.as_ref().unwrap().rtsp_port, 7236);
        // A long value goes in fragments the reader joins.
        let long = vec![0x41; 600];
        let run = ie_run(&[el(MS_WSC, 0x04, &long)]);
        assert_eq!(run.len(), 600 + 3 * 6);
        assert_eq!(run[1], 255);
    }

    #[test]
    fn sinks_and_possible_screens_are_rows_sources_and_printers_are_not() {
        let phone = [el(WFA, 0x0a, &hex("00000601101c440032"))];
        assert_eq!(sighting("WiFiDirect#2", "Pixel", &phone), None);
        let printer = [el(MS_WSC, 0x04, &wsc(wfd::CATEGORY_PRINTER, None))];
        assert_eq!(sighting("WiFiDirect#3", "Office", &printer), None);
        // A TV that answered without its WFD IE, its category a display: possible.
        let strict = [el(MS_WSC, 0x04, &wsc(wfd::CATEGORY_DISPLAY, None))];
        let s = sighting("WiFiDirect#4", "Living room TV", &strict).unwrap();
        assert_eq!(s.listing, Listing::Possible);
        // Without a device address its key is Windows' id.
        assert_eq!(s.key(), "WiFiDirect#4");
        let d = devices(&[s], &[]);
        assert_eq!(d.len(), 1);
        assert_eq!(d[0].control, Control::WifiDirect { possible: true });
        assert_eq!(d[0].kind, Kind::Miracast);
        assert_eq!(d[0].id, "miracast:p2p:WiFiDirect#4");
        // Nothing at all said: by its name.
        assert!(sighting("WiFiDirect#5", "DIRECT-6B-HP OfficeJet", &[]).is_none());
        assert!(sighting("WiFiDirect#6", "Bedroom TV", &[]).is_some());
    }

    #[test]
    fn a_sink_with_mice_details_is_reached_over_mice_and_the_rest_over_windows_connect() {
        let office = [
            el(WFA, 0x09, &p2p([2, 0, 0, 0, 0, 0x81])),
            el(WFA, 0x0a, &hex(SINK_IE)),
            el(
                MS_WSC,
                0x04,
                &wsc(wfd::CATEGORY_COMPUTER, Some(("OFFICEPC", "192.168.1.60"))),
            ),
        ];
        let mut with_ip = hex(SINK_IE);
        with_ip.extend(hex("08000501c0a80115")); // its LAN address, 192.168.1.21
        let samsung = [el(WFA, 0x09, &p2p(SAMSUNG)), el(WFA, 0x0a, &with_ip)];
        let alone = [el(WFA, 0x0a, &hex(SINK_IE))];
        let seen = [
            sighting("WiFiDirect#a", "Office PC", &office).unwrap(),
            sighting("WiFiDirect#b", "[TV] Samsung", &samsung).unwrap(),
            sighting("WiFiDirect#c", "Hotel TV", &alone).unwrap(),
        ];
        let rows = devices(&seen, &[]);
        let mice = rows.iter().find(|d| d.name == "Office PC").unwrap();
        assert_eq!(
            (mice.control.clone(), mice.address, mice.port),
            (
                Control::Mice,
                "192.168.1.60".parse().unwrap(),
                super::super::wfd::mice::PORT
            )
        );
        assert_eq!(mice.id, "miracast:p2p:02:00:00:00:00:81");
        let tv = rows.iter().find(|d| d.name == "[TV] Samsung").unwrap();
        assert_eq!(tv.control, Control::WifiDirect { possible: false });
        assert_eq!(tv.address, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 21)));
        let hotel = rows.iter().find(|d| d.name == "Hotel TV").unwrap();
        assert!(hotel.address.is_unspecified());
        // Each Wi-Fi Direct-only TV is a row of its own, never two of them in one.
        let g = super::super::group(rows.iter().map(super::super::Entry::from));
        assert_eq!(g.len(), 3);
        assert_eq!(super::super::Entry::from(hotel).address, "p2p:WiFiDirect#c");
        // The Samsung joins its LAN row.
        let mut lan = rows.clone();
        lan.push(Device {
            id: "dlna:uuid:1".into(),
            kind: Kind::Dlna,
            name: "[TV] Samsung".into(),
            model: String::new(),
            address: "192.168.1.21".parse().unwrap(),
            port: 9197,
            local: None,
            control: Control::Dlna {
                av_transport: String::new(),
                av_type: String::new(),
                rendering: None,
                sink: Vec::new(),
            },
        });
        assert_eq!(
            super::super::group(lan.iter().map(super::super::Entry::from)).len(),
            3
        );
        // An MS-MICE sink found over mDNS at that address already: not a second MICE way.
        let known =
            super::super::wfd::mice::device("Office PC", "192.168.1.60", 7250, &HashMap::new())
                .unwrap();
        let rows = devices(&seen[..1], std::slice::from_ref(&known));
        assert!(rows.is_empty(), "{rows:?}");
    }

    #[test]
    fn a_sink_already_a_mice_row_on_the_lan_is_not_listed_again() {
        let known =
            super::super::wfd::mice::device("[TV] Samsung", "192.168.1.21", 7250, &HashMap::new())
                .unwrap();
        // Its WFD IE says its LAN address, no MICE details in its answer.
        let mut with_ip = hex(SINK_IE);
        with_ip.extend(hex("08000501c0a80115"));
        let samsung = [el(WFA, 0x09, &p2p(SAMSUNG)), el(WFA, 0x0a, &with_ip)];
        let seen = [sighting("WiFiDirect#b", "[TV] Samsung", &samsung).unwrap()];
        let rows = devices(&seen, std::slice::from_ref(&known));
        assert!(rows.is_empty(), "{rows:?}");
        // MICE details whose second address is the known row's.
        let mut ext = wfd::MICE_VENDOR.to_vec();
        for (t, v) in [
            ("2002", "LIVINGTV"),
            ("2005", "10.0.0.5"),
            ("2005", "192.168.1.21"),
        ] {
            ext.extend(hex(t));
            ext.extend((v.len() as u16).to_be_bytes());
            ext.extend(v.as_bytes());
        }
        let mut body = hex("10540008");
        body.extend(wfd::CATEGORY_DISPLAY.to_be_bytes());
        body.extend(hex("0050f2040001"));
        body.extend(hex("1049"));
        body.extend((ext.len() as u16).to_be_bytes());
        body.extend(ext);
        let both = [
            el(WFA, 0x09, &p2p(SAMSUNG)),
            el(WFA, 0x0a, &hex(SINK_IE)),
            el(MS_WSC, 0x04, &body),
        ];
        let s = sighting("WiFiDirect#d", "[TV] Samsung", &both).unwrap();
        assert_eq!(s.ies.mice.as_ref().map(|m| m.ips.len()), Some(2));
        let rows = devices(&[s], std::slice::from_ref(&known));
        assert!(rows.is_empty(), "{rows:?}");
    }

    #[test]
    fn a_sighting_is_kept_five_minutes() {
        let t0 = Instant::now();
        let mut seen = Seen::default();
        let s = sighting("WiFiDirect#c", "Hotel TV", &[el(WFA, 0x0a, &hex(SINK_IE))]).unwrap();
        seen.note(s, t0);
        assert_eq!(seen.fresh(t0 + Duration::from_secs(299)).len(), 1);
        assert!(seen.fresh(t0 + FORGET_AFTER).is_empty());
    }

    #[derive(Default)]
    struct FakeRadio {
        log: Vec<String>,
        fails: Option<String>,
        on: bool,
    }

    impl Radio for FakeRadio {
        fn start(&mut self) -> Result<(), String> {
            if let Some(e) = &self.fails {
                return Err(e.clone());
            }
            assert!(!self.on, "started twice");
            self.on = true;
            self.log.push("start".into());
            Ok(())
        }
        fn stop(&mut self) {
            if self.on {
                self.on = false;
                self.log.push("stop".into());
            }
        }
    }

    /// Ticks once a second from `from` to `to` (seconds after t0), noting when the radio starts and stops.
    fn run(
        b: &mut Bursts,
        r: &mut FakeRadio,
        t0: Instant,
        from: u64,
        to: u64,
        busy: bool,
    ) -> Vec<(u64, bool)> {
        let mut out = Vec::new();
        for t in from..to {
            let was = r.on;
            b.tick(t0 + Duration::from_secs(t), true, busy, r);
            if r.on != was {
                out.push((t, r.on));
            }
        }
        out
    }

    #[test]
    fn the_watcher_runs_in_bursts_while_the_menu_is_open_and_never_while_showing() {
        let t0 = Instant::now();
        let (mut b, mut r) = (Bursts::new(t0), FakeRadio::default());
        // Nothing before the menu opens.
        assert_eq!(b.tick(t0, true, false, &mut r), None);
        assert!(r.log.is_empty());
        b.open(t0);
        let on_off = run(&mut b, &mut r, t0, 0, 100, false);
        assert_eq!(
            on_off,
            vec![
                (0, true),
                (12, false),
                (42, true),
                (50, false),
                (84, true),
                (92, false)
            ]
        );
        // Opened afresh, closed mid-burst: stopped at once, and nothing after.
        b.close(&mut r);
        let t = t0 + Duration::from_secs(130);
        b.open(t);
        assert_eq!(
            b.tick(t, true, false, &mut r),
            Some(Duration::from_secs(12))
        );
        assert!(r.on && b.running());
        b.close(&mut r);
        assert!(!r.on && !b.running());
        assert_eq!(run(&mut b, &mut r, t0, 131, 200, false), vec![]);
        // Open again while a show runs: nothing; the show ends, the first burst.
        b.open(t0 + Duration::from_secs(200));
        assert_eq!(run(&mut b, &mut r, t0, 200, 210, true), vec![]);
        assert_eq!(run(&mut b, &mut r, t0, 210, 211, false), vec![(210, true)]);
        // A show starting mid-burst stops it.
        assert_eq!(run(&mut b, &mut r, t0, 211, 213, true), vec![(211, false)]);
        // Switched off: stopped, never started.
        b.close(&mut r);
        b.open(t0 + Duration::from_secs(300));
        assert_eq!(
            b.tick(t0 + Duration::from_secs(300), false, false, &mut r),
            None
        );
        assert!(!r.on);
    }

    #[test]
    fn a_search_asked_for_runs_now_and_a_radio_that_cannot_is_said_once() {
        let t0 = Instant::now();
        let (mut b, mut r) = (Bursts::new(t0), FakeRadio::default());
        b.open(t0);
        run(&mut b, &mut r, t0, 0, 20, false);
        b.asked(t0 + Duration::from_secs(20));
        assert_eq!(
            run(&mut b, &mut r, t0, 20, 30, false),
            vec![(20, true), (28, false)]
        );
        // The next one 42 s after it.
        assert_eq!(run(&mut b, &mut r, t0, 30, 63, false), vec![(62, true)]);
        // Asked from the menu, which closes as it is clicked: one full burst all the same, then nothing.
        let (mut b, mut r) = (Bursts::new(t0), FakeRadio::default());
        b.asked(t0);
        assert_eq!(
            run(&mut b, &mut r, t0, 0, 100, false),
            vec![(0, true), (12, false)]
        );
        let (mut b, mut r) = (
            Bursts::new(t0),
            FakeRadio {
                fails: Some("this PC has no Wi-Fi Direct".into()),
                ..Default::default()
            },
        );
        b.open(t0);
        assert_eq!(b.tick(t0, true, false, &mut r), None);
        assert_eq!(b.cannot.as_deref(), Some("this PC has no Wi-Fi Direct"));
        let _ = r;
        // Asked while something is shown (the menu closed): nothing then, nor when the show ends later.
        let (mut b, mut r) = (Bursts::new(t0), FakeRadio::default());
        b.asked(t0);
        assert_eq!(run(&mut b, &mut r, t0, 0, 180, true), vec![]);
        assert_eq!(run(&mut b, &mut r, t0, 180, 400, false), vec![]);
        assert_eq!(
            b.tick(t0 + Duration::from_secs(60), true, false, &mut r),
            None
        );
    }
}
