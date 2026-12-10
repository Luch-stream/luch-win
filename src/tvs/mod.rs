//! TVs without the Luch app: Google Cast (Cast Streaming, and the Default Media Receiver for files and links),
//! AirPlay (screen mirroring by the HomeKit pairing, the sound alone to speakers, links and photos by the play queue,
//! speakers in a group's step), DLNA renderers (files, links, photos, found over SSDP) and Miracast (MS-MICE on the
//! LAN). docs/other-tvs.md says how each is reached and why it is ranked where it is.
//!
//! The protocol code is luchd's (luch-linux `luchd/src/tv/` and `luchd/src/airplay/`, GPL-3.0-or-later like this
//! program), vendored from luch-linux commit a8a7e3388582da635ff8802cd2d745faf4c37ef1 and kept as close to it as
//! Windows allows, so that a fix there can be carried here. What is Linux there is a small trait or function here:
//!
//! - the picture: encoded access units from this PC's own capture and Media Foundation encoder (`show::Picture`);
//! - the sound: PCM from WASAPI loopback (`show::Sound`), AAC from Media Foundation's encoder (`show::Aac`);
//! - finding the TVs: this program's own mDNS question (crate::mdns, `mdns` here) instead of Avahi, and SSDP sent
//!   out of each LAN address (`ssdp`);
//! - HTTP to a TV (DLNA's SOAP, descriptions): a small client bound to the LAN address (`http`) instead of reqwest;
//!   a link fetched for a TV goes through `relay::Fetch` (WinHTTP on Windows);
//! - binding to the TV's network: the LAN address the TV was found from (`Device::local`), as every socket of this
//!   program to a receiver is bound (tx.rs `open_udp`), instead of SO_BINDTODEVICE.
//!
//! Since ported from luch-linux main 16b4dfa2: DLNA, Cast and AirPlay playing files and links (`media`), AirPlay
//! speakers in a group (`airplay::group`). Ahead of luchd: this PC's screen to a DLNA TV as a live MPEG-TS
//! (`live_ts`), the last resort. Left out from luchd: AirPlay photos mirrored as stills and albums,
//! FairPlay's old way, presentations as pictures, Wi-Fi Direct groups (a Miracast TV that is not on the LAN is
//! found here, p2p.rs, and shown through Windows' own Connect, see docs/other-tvs.md); docs/parity.md says why.

pub mod airplay;
pub mod album;
pub mod cast_stream;
pub mod castv2;
pub mod dlna;
pub mod http;
pub mod live_sound;
pub mod live_ts;
pub mod mdns;
pub mod media;
pub mod p2p;
pub mod remote;
pub mod show;
pub mod ssdp;
pub mod wfd;
pub mod words;
mod xml;

#[cfg(test)]
pub(crate) mod fake_cast;
#[cfg(test)]
pub(crate) mod fake_dlna;
#[cfg(test)]
mod tests;

use std::{
    collections::HashMap,
    future::Future,
    net::IpAddr,
    pin::Pin,
    sync::OnceLock,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, watch};

/// A boxed future that may cross threads, as luchd's `futures_util::future::BoxFuture` is.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// What the mirroring session tells a TV's session, as luchd's `mirror::run` tells a Luch receiver's control channel:
/// a message (`start`, `stop`), or that it is leaving.
#[derive(Debug)]
pub enum Cmd {
    Bye,
    Send(Value),
}

/// Where a mirroring session's frames go (luchd's `mirror::MediaSink`): a Miracast sink's stream (wfd/send.rs).
/// DLNA's live stream (live_ts.rs) takes AAC rather than PCM, so it has calls of its own.
pub trait MediaSink: Send + Sync {
    /// One encoded picture; `idr` when it is a keyframe with its parameter sets. `pts_us` is the capture time.
    fn video(&self, data: &[u8], idr: bool, pts_us: u64);
    /// A frame of sound in the session's format (PCM for a sink).
    fn audio(&self, data: &[u8], pts_us: u64);
}

/// The codecs' MIME names, as luch-proto's `session` module names them in luchd (the luch-proto this program builds
/// with is older than those).
pub mod mime {
    pub const AVC: &str = "video/avc";
    pub const HEVC: &str = "video/hevc";
    pub const AV1: &str = "video/av01";
}

/// A TXT record's strings as a map, keys in lower case (luchd's `txt_map`).
pub fn txt_map(txt: &[Vec<u8>]) -> HashMap<String, String> {
    txt.iter()
        .filter_map(|e| {
            let s = String::from_utf8_lossy(e);
            let (k, v) = s.split_once('=').unwrap_or((&s, ""));
            (!k.is_empty()).then(|| (k.to_ascii_lowercase(), v.to_string()))
        })
        .collect()
}

/// How this PC talks to a TV, in the order that names a row: Luch (its own receiver: the lowest latency, everything),
/// then Google Cast (mirroring through Cast Streaming at 100 ms of playout delay or so), then AirPlay (the screen of an
/// Apple TV or an AirPlay 2 TV, this PC's sound on speakers), then Miracast (mirroring only, over MS-MICE). An AirPlay
/// device that shows no screen goes last: `rank`. What is used for each thing asked is `RANKING`'s.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    Luch,
    Cast,
    AirPlay,
    Dlna,
    Miracast,
}

/// The ways to use for each thing asked, best first; the one place this order lives in code (docs/other-tvs.md,
/// luchd's `tv::RANKING`): mirroring goes Luch, Cast Streaming, Miracast, then AirPlay (its lead is longer), and last
/// of all DLNA's live MPEG-TS (live_ts.rs: seconds late, for a TV that has nothing else).
pub const RANKING: &[(&str, &[Kind])] = &[
    (
        "mirror",
        &[
            Kind::Luch,
            Kind::Cast,
            Kind::Miracast,
            Kind::AirPlay,
            Kind::Dlna,
        ],
    ),
    // This PC's sound: a DLNA renderer plays it as a live HTTP stream (live_sound.rs), seconds behind.
    (
        "audio",
        &[Kind::Luch, Kind::Cast, Kind::AirPlay, Kind::Dlna],
    ),
    // A link, a file, photos: the TV fetches them itself.
    (
        "media",
        &[Kind::Luch, Kind::Cast, Kind::AirPlay, Kind::Dlna],
    ),
];

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Luch => "luch",
            Kind::Cast => "cast",
            Kind::Miracast => "miracast",
            Kind::Dlna => "dlna",
            Kind::AirPlay => "airplay",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        [
            Kind::Luch,
            Kind::Cast,
            Kind::AirPlay,
            Kind::Dlna,
            Kind::Miracast,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
    }

    /// What this PC does over it (an AirPlay device says it itself, `Entry::can`). Less than luchd: no documents
    /// (presentations as pictures) to a TV without Luch.
    pub fn can(self) -> &'static [&'static str] {
        match self {
            Kind::Luch => &[
                "mirror", "media", "photo", "doc", "apps", "volume", "subs", "rate", "audio",
            ],
            Kind::Cast => &[
                "mirror", "media", "photo", "volume", "subs", "rate", "audio",
            ],
            Kind::Miracast => &["mirror"],
            // The screen too, but seconds late: the last resort (RANKING), marked slow wherever it is offered.
            Kind::Dlna => &["mirror", "media", "photo", "volume", "subs", "audio"],
            Kind::AirPlay => &["mirror", "media", "photo", "audio", "volume", "rate"],
        }
    }

    /// The way's name in `ways.json` (assets/ways): a Miracast sink on the LAN is the "mice" way.
    pub fn way(self) -> &'static str {
        match self {
            Kind::Miracast => "mice",
            k => k.as_str(),
        }
    }
}

/// A TV found on the network that is not (only) a Luch receiver.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    /// "dlna:<UDN>", "cast:<id>", "airplay:<device id>" or "miracast:<container id>": stable across restarts, never a Luch UUID.
    pub id: String,
    pub kind: Kind,
    pub name: String,
    pub model: String,
    pub address: IpAddr,
    pub port: u16,
    /// This PC's address on the network the TV was found on; None when that is not known (`local_of` works it out).
    pub local: Option<IpAddr>,
    pub control: Control,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Control {
    Dlna {
        av_transport: String,
        /// The service type as announced (AVTransport:1 or :2): SOAP actions are named with it.
        av_type: String,
        rendering: Option<(String, String)>,
        /// What it says it plays (ConnectionManager's GetProtocolInfo Sink), empty when it said nothing.
        sink: Vec<String>,
    },
    Cast,
    /// A Google Cast device without a screen: a speaker, or a speaker group (`group`, its own `_googlecast` entry
    /// at its leader's address). This PC's sound only.
    CastSpeaker {
        group: bool,
    },
    /// Its announcements, merged: `_airplay._tcp` and `_raop._tcp` come apart.
    AirPlay(airplay::Info),
    /// MS-MICE: told on TCP 7250 to connect to our RTSP port.
    Mice,
    /// A Miracast sink heard over Wi-Fi Direct alone (p2p.rs): Windows' own Connect shows to it, not this program.
    /// `possible`: it answered without a WFD IE (a TV that tells its IE only to sources that send theirs).
    WifiDirect {
        possible: bool,
    },
}

/// The local address the TV is reached from: where it was found, else the LAN address on its network (control.rs
/// `local_for`, the routes and VPNs left out). Every socket to the TV is bound to it, as every socket of this program
/// to a receiver is: under a full-tunnel VPN the default route would carry it into the tunnel. None for a TV on no
/// LAN of ours (it then goes by the routes).
pub fn local_of(d: &Device) -> Option<IpAddr> {
    d.local.or_else(|| local_near(d.address))
}

/// The LAN address on `addr`'s network (IPv4; an IPv6 TV goes by the routes).
pub fn local_near(addr: IpAddr) -> Option<IpAddr> {
    match addr {
        IpAddr::V4(a) if a.is_loopback() => Some(addr),
        IpAddr::V4(a) => crate::control::local_for(a.into(), None).filter(IpAddr::is_ipv4),
        IpAddr::V6(a) if a.is_loopback() => Some(addr),
        IpAddr::V6(_) => None,
    }
}

/// Binds `s` to `local` (port 0) when it is of the same family as `to`.
pub fn bind_near(s: &socket2::Socket, local: Option<IpAddr>, to: IpAddr) -> std::io::Result<()> {
    if let Some(l) = local.filter(|l| l.is_ipv4() == to.is_ipv4()) {
        s.bind(&std::net::SocketAddr::new(l, 0).into())?;
    }
    Ok(())
}

static WIRELESS: OnceLock<fn(IpAddr) -> bool> = OnceLock::new();

/// Sets how to tell whether a local address is on Wi-Fi (once; win::sys on Windows).
pub fn set_wireless(f: fn(IpAddr) -> bool) {
    let _ = WIRELESS.set(f);
}

/// Whether `local` is an address on a Wi-Fi interface: AirPlay plays further ahead over Wi-Fi.
pub fn wireless(local: Option<IpAddr>) -> bool {
    local.is_some_and(|l| WIRELESS.get().is_some_and(|f| f(l)))
}

// ---------- one list ----------

/// One way to reach a TV, as the list is built from: Luch receivers and devices alike.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub kind: Kind,
    pub id: String,
    pub name: String,
    pub model: String,
    pub address: String,
    pub port: u16,
    /// What can be done over this way: the kind's, or what the AirPlay device announces.
    pub can: Vec<&'static str>,
    /// False for a device without a screen (an AirPlay speaker, a HomePod, an AirPort): sound only.
    pub screen: bool,
    /// An AirPlay device of the old way (FairPlay, no HomeKit pairing): its videos and links go by AirPlay 1's
    /// unpaired `/play`, which tells nothing of what plays or when it ends.
    pub old_way: bool,
}

impl From<&Device> for Entry {
    fn from(d: &Device) -> Entry {
        Entry {
            kind: d.kind,
            id: d.id.clone(),
            name: d.name.clone(),
            model: d.model.clone(),
            // A TV heard over Wi-Fi Direct alone is at no address of the LAN: a row of its own.
            address: match &d.control {
                Control::WifiDirect { .. } if d.address.is_unspecified() => {
                    d.id.strip_prefix("miracast:").unwrap_or(&d.id).to_string()
                }
                _ => d.address.to_string(),
            },
            port: d.port,
            can: match &d.control {
                // What this PC does over AirPlay: the screen (not on a speaker), the sound, the volume.
                Control::AirPlay(info) => info
                    .can()
                    .into_iter()
                    .filter(|c| Kind::AirPlay.can().contains(c))
                    .filter(|c| *c != "mirror" || !info.speaker(&d.model))
                    .collect(),
                Control::CastSpeaker { .. } => vec!["audio", "volume"],
                // A renderer of sound alone: music files and this PC's sound.
                Control::Dlna { sink, .. } if live_sound::sink_is_speaker(sink) => {
                    vec!["media", "volume", "audio"]
                }
                _ => d.kind.can().to_vec(),
            },
            screen: match &d.control {
                Control::AirPlay(info) => !info.speaker(&d.model),
                Control::CastSpeaker { .. } => false,
                Control::Dlna { sink, .. } => !live_sound::sink_is_speaker(sink),
                _ => true,
            },
            old_way: matches!(&d.control, Control::AirPlay(info) if info.old_way()),
        }
    }
}

impl Entry {
    /// The way's name in `ways.json`.
    pub fn way(&self) -> &'static str {
        if self.id.starts_with("web-") {
            "browser"
        } else {
            self.kind.way()
        }
    }
}

/// Where a way stands among a TV's ways, for naming its row: the kind's order, an AirPlay device that shows no
/// screen after Miracast.
fn rank(e: &Entry) -> u8 {
    match e.kind {
        Kind::AirPlay if !e.can.contains(&"mirror") => Kind::Miracast as u8 + 1,
        k => k as u8,
    }
}

/// A TV with every way to reach it, best first; `ways[0]` names the row.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub ways: Vec<Entry>,
}

impl Group {
    /// Where the row goes in the menu: Luch rows first, then by the way mirroring takes (`RANKING`), then the rows
    /// that only play sound (speakers), by name within each.
    pub fn order(&self) -> (usize, String) {
        let place = best_for(self, "mirror")
            .and_then(|w| RANKING[0].1.iter().position(|k| *k == w.kind))
            .unwrap_or(RANKING[0].1.len());
        (place, self.ways[0].name.to_lowercase())
    }
}

/// Puts the ways that lead to one TV together: the same address, each kind once (two Chromecasts at one address are
/// a TV and a speaker group, two rows). Groups come in the menu's order (`Group::order`).
pub fn group(entries: impl IntoIterator<Item = Entry>) -> Vec<Group> {
    let mut all: Vec<Entry> = entries.into_iter().collect();
    all.sort_by(|a, b| (rank(a), a.kind, &a.id).cmp(&(rank(b), b.kind, &b.id)));
    let mut groups: Vec<Group> = Vec::new();
    for e in all {
        // A Cast speaker group is announced from its leader's address: a row of its own, never a way to that device.
        match groups.iter_mut().find(|g| {
            !cast_group(&e)
                && !cast_group(&g.ways[0])
                && g.ways[0].address == e.address
                && g.ways.iter().all(|w| w.kind != e.kind)
        }) {
            Some(g) => g.ways.push(e),
            None => groups.push(Group { ways: vec![e] }),
        }
    }
    groups.sort_by_key(|g| g.order());
    groups
}

/// A Google Cast speaker group's entry.
pub fn cast_group(e: &Entry) -> bool {
    e.kind == Kind::Cast && e.model == live_sound::CAST_GROUP_MODEL
}

/// About how far behind this PC a way plays its sound alone (ms), for a way of seconds: a Cast speaker through Cast
/// Streaming, a Cast group or a DLNA renderer through a live HTTP stream (live_sound.rs). None for the rest.
pub fn sound_ms(e: &Entry) -> Option<u32> {
    if !e.can.contains(&"audio") {
        return None;
    }
    match e.kind {
        Kind::Cast if cast_group(e) => Some(live_sound::CAST_HTTP_MS),
        Kind::Cast if !e.screen && live_sound::fell_back(&e.id) => Some(live_sound::CAST_HTTP_MS),
        Kind::Cast if !e.screen => Some(live_sound::CAST_STREAM_MS),
        Kind::Dlna => Some(live_sound::DLNA_MS),
        _ => None,
    }
}

/// The TV's best way that does `need`, by `RANKING`: one whose own `can` has it (an AirPlay speaker shows no screen),
/// and for "media" an old-way AirPlay after the rest (Luch, Cast, DLNA, then it: docs/other-tvs.md);
/// "audio" is done by every way that mirrors but Miracast, and by AirPlay's sound.
pub fn best_for<'a>(g: &'a Group, need: &str) -> Option<&'a Entry> {
    let order = RANKING
        .iter()
        .find(|(n, _)| *n == need)
        .map_or(&[][..], |(_, o)| *o);
    let pick = |after_all: bool| {
        order.iter().find_map(|k| {
            g.ways
                .iter()
                .find(|w| w.kind == *k && does(w, need) && !(after_all && w.old_way))
        })
    };
    // Links, files and photos: an old-way AirPlay tells nothing of what plays, so it goes after every other way.
    if need == "media" {
        pick(true).or_else(|| pick(false))
    } else {
        pick(false)
    }
}

/// Whether a way does `need`: its kind is ranked for it and its `can` says so; for this PC's sound alone a way that
/// mirrors does it too (Luch and Cast Streaming send the sound without the picture; Miracast does not).
pub fn does(w: &Entry, need: &str) -> bool {
    let ranked = RANKING
        .iter()
        .any(|(n, kinds)| *n == need && kinds.contains(&w.kind));
    ranked && (w.can.contains(&need) || (need == "audio" && w.can.contains(&"mirror")))
}

/// The way a mirror of the row takes for `need` ("mirror", or "audio" for this PC's sound alone): a way named by its
/// own id (chosen by hand in "Other ways…") when it does that, otherwise the TV's best way that does. The row's own
/// id (its first way's) means "the best".
pub fn mirror_way<'a>(g: &'a Group, id: &str, need: &str) -> Option<&'a Entry> {
    g.ways
        .iter()
        .skip(1)
        .find(|w| w.id == id && does(w, need))
        .or_else(|| best_for(g, need))
}

/// What a row says it can, as `Devices` in luchd: its best way's, and "mirror" and "audio" when another way does
/// them (a speaker's AirPlay next to a Cast TV).
pub fn can(g: &Group) -> Vec<&'static str> {
    let mut can: Vec<&str> = g.ways[0].can.clone();
    for extra in ["mirror", "audio"] {
        if !can.contains(&extra) && g.ways.iter().any(|w| w.can.contains(&extra)) {
            can.push(extra);
        }
    }
    can
}

/// None when a TV has a screen; `Some(false)` for a row that is only speakers.
pub fn screen(g: &Group) -> Option<bool> {
    g.ways.iter().all(|w| !w.screen).then_some(false)
}

/// The tray's rows: for each Luch receiver (by its address) the other ways to the same TV, best first; then the TVs
/// without Luch, one row each, its ways best first, the rows in the menu's order (`Group::order`).
pub fn rows(luch: &[IpAddr], devices: &[Device]) -> (Vec<Vec<Device>>, Vec<Vec<Device>>) {
    let ranked = |mut ds: Vec<Device>| {
        ds.sort_by_key(|d| (rank(&Entry::from(d)), d.kind, d.id.clone()));
        ds
    };
    let with_luch = luch
        .iter()
        .map(|a| {
            ranked(
                devices
                    .iter()
                    .filter(|d| d.address == *a && !cast_group(&Entry::from(*d)))
                    .cloned()
                    .collect(),
            )
        })
        .collect();
    let rest: Vec<&Device> = devices
        .iter()
        // A Cast speaker group at a Luch receiver's address (its leader) is a row of its own all the same.
        .filter(|d| !luch.contains(&d.address) || cast_group(&Entry::from(*d)))
        .collect();
    let others = group(rest.iter().map(|d| Entry::from(*d)))
        .into_iter()
        .map(|g| {
            g.ways
                .iter()
                .filter_map(|w| rest.iter().find(|d| d.id == w.id).map(|d| (*d).clone()))
                .collect()
        })
        .collect();
    (with_luch, others)
}

// ---------- what to play ----------

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sub {
    pub url: String,
    pub mime: String,
    pub lang: String,
}

/// One thing for a TV to play or show, from the message `cast::build` makes for a Luch receiver.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Media {
    pub url: String,
    pub mime: String,
    pub title: String,
    pub start: f64,
    pub paused: bool,
    pub poster: Option<String>,
    pub subs: Vec<Sub>,
    /// A picture rather than something that plays.
    pub photo: bool,
    /// Served by luchd (a local file or relayed), so byte ranges work; otherwise the TV fetches a site itself.
    pub ours: bool,
    /// A playlist this PC converted the file into (PROTOCOL.md 4b): its pieces are fragmented MP4, which a Cast
    /// receiver is told (it takes TS otherwise).
    pub fmp4: bool,
}

impl Media {
    /// The first (best) source of a `media` message, or the picture of a `photo` one to show first (all of them:
    /// `album::from_message`). A document is shown as pictures of its pages (main.rs `slides_to_tv`); the TV's apps
    /// are Luch's alone.
    pub fn from_message(m: &Value) -> Result<Media, String> {
        let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
        match m["t"].as_str() {
            Some("media") => Ok(Media {
                url: s(&m["src"][0]["url"]),
                mime: s(&m["src"][0]["mime"]),
                title: s(&m["title"]),
                start: m["start"].as_f64().unwrap_or(0.0),
                paused: m["paused"].as_bool().unwrap_or(false),
                poster: m["poster"].as_str().map(String::from),
                subs: m["subs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|x| Sub {
                        url: s(&x["url"]),
                        mime: s(&x["mime"]),
                        lang: s(&x["lang"]),
                    })
                    .collect(),
                photo: false,
                ours: m["via"] == "sender",
                fmp4: false,
            }),
            Some("photo") => album::from_message(m).map(|a| a.items[a.index].clone()),
            Some("doc") => Err("a document goes to this TV as pictures of its pages".into()),
            Some("open_app") => {
                Err("this TV cannot open YouTube from here: only a Luch receiver can".into())
            }
            _ => Err("nothing this TV can play".into()),
        }
    }
}

// ---------- a session ----------

/// What a session is asked: a `media_cmd` (without "t"), a Luch `volume` message, to end (the TV stops), or to
/// leave (something newer plays there now: the TV is left alone).
#[derive(Debug)]
pub enum Ask {
    Cmd(Value),
    Volume(Value),
    Stop,
    Leave,
}

pub(crate) type Reply = oneshot::Sender<Result<Value, String>>;

/// A TV playing something for us. Its task reports `media_state`s and ends with a `stopped` one.
#[derive(Clone)]
pub struct Session {
    asks: mpsc::Sender<(Ask, Reply)>,
    state: watch::Receiver<Value>,
}

impl Session {
    pub async fn ask(&self, a: Ask) -> Result<Value, String> {
        let (tx, rx) = oneshot::channel();
        self.asks
            .send((a, tx))
            .await
            .map_err(|_| "the TV is no longer playing".to_string())?;
        tokio::time::timeout(Duration::from_secs(10), rx)
            .await
            .map_err(|_| "the TV did not answer".to_string())?
            .map_err(|_| "the TV is no longer playing".to_string())?
    }

    pub fn state(&self) -> Value {
        self.state.borrow().clone()
    }

    /// Its states as they change.
    pub fn watch(&self) -> watch::Receiver<Value> {
        self.state.clone()
    }

    pub fn ended(&self) -> bool {
        self.asks.is_closed()
    }

    /// Whether both handles are the one session.
    pub fn same(&self, other: &Session) -> bool {
        self.asks.same_channel(&other.asks)
    }
}

/// The ends a transport's task works with: asks to answer, states to tell.
pub struct Ends {
    pub asks: mpsc::Receiver<(Ask, Reply)>,
    pub tell: Teller,
}

pub fn session() -> (Session, Ends, mpsc::UnboundedReceiver<Value>) {
    let (atx, arx) = mpsc::channel(8);
    let (wtx, wrx) = watch::channel(json!({}));
    let (stx, srx) = mpsc::unbounded_channel();
    (
        Session {
            asks: atx,
            state: wrx,
        },
        Ends {
            asks: arx,
            tell: Teller {
                watch: wtx,
                out: stx,
                last: json!({}),
                last_sent: None,
                asked: None,
                force: false,
                extra: serde_json::Map::new(),
            },
        },
        srx,
    )
}

/// Tells states as Luch receivers do (PROTOCOL.md 4b): on every change of state or rate, on a jump of the position
/// (a seek), and every 5 s while playing; `by` says whether our ask or the TV's own remote caused it.
pub struct Teller {
    watch: watch::Sender<Value>,
    out: mpsc::UnboundedSender<Value>,
    last: Value,
    last_sent: Option<Instant>,
    asked: Option<Instant>,
    force: bool,
    /// Told with every state from now on: `tracks` and `sel`, a photo's `photo_index` and `photos`.
    extra: serde_json::Map<String, Value>,
}

impl Teller {
    /// Adds `k` to every state told from now on (Null removes it); the next state is told even if the same.
    pub fn with(&mut self, k: &str, v: Value) {
        if v.is_null() {
            self.extra.remove(k);
        } else {
            self.extra.insert(k.to_string(), v);
        }
        self.force = true;
    }

    /// Tells the last state again now, with what `with` added since (a choice made that the TV does not echo).
    pub fn again(&mut self) {
        let Some(state) = self.last["state"].as_str().map(String::from) else {
            return;
        };
        if state == "stopped" {
            return;
        }
        self.force = true;
        let (pos, dur, rate) = (
            self.last["pos"].as_f64().unwrap_or(0.0),
            self.last["dur"].as_f64(),
            self.last["rate"].as_f64().unwrap_or(0.0),
        );
        self.tell(&state, pos, dur, rate);
    }

    /// We just asked the TV something: the next state is told even if it looks the same (a short seek, "do":
    /// "state"), and what follows is "by" the sender.
    pub fn asked(&mut self) {
        self.asked = Some(Instant::now());
        self.force = true;
    }

    /// The TV's state now: "loading", "playing", "paused", "ended" or "error", where it is and how long it is.
    pub fn tell(&mut self, state: &str, pos: f64, dur: Option<f64>, rate: f64) {
        let pos = (pos * 10.0).round() / 10.0;
        let since = self.last_sent.map(|t| t.elapsed().as_secs_f64());
        let was = self.last["state"].as_str().unwrap_or("");
        let expected = match (was, since) {
            ("playing", Some(s)) => {
                self.last["pos"].as_f64().unwrap_or(0.0)
                    + s * self.last["rate"].as_f64().unwrap_or(1.0)
            }
            _ => self.last["pos"].as_f64().unwrap_or(0.0),
        };
        let changed = was != state
            || self.last["rate"].as_f64() != Some(rate)
            || (pos - expected).abs() > 2.5
            || self.last["dur"].as_f64() != dur;
        let due = self.force || (state == "playing" && since.is_none_or(|s| s >= 5.0));
        if !changed && !due {
            return;
        }
        let by = if self
            .asked
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3))
        {
            "sender"
        } else {
            "receiver"
        };
        let mut v = json!({"t": "media_state", "state": state, "pos": pos, "dur": dur, "rate": rate,
                       "live": dur.is_none() && !matches!(state, "loading" | "error"), "by": by});
        for (k, x) in &self.extra {
            v[k] = x.clone();
        }
        self.send(v);
    }

    /// The end: `reason` "ended" (played to the end), "sender" (StopCast), "receiver" (stopped on the TV),
    /// "replaced" (something else plays there now) or "gone" (the TV went away).
    pub fn stopped(&mut self, reason: &str) {
        self.send(json!({"t": "media_state", "state": "stopped", "reason": reason}));
    }

    /// The end, with what the TV said of it in words (`detail`), when it said anything.
    pub fn stopped_because(&mut self, reason: &str, detail: &str) {
        if detail.is_empty() {
            return self.stopped(reason);
        }
        self.send(
            json!({"t": "media_state", "state": "stopped", "reason": reason, "detail": detail}),
        );
    }

    /// Tells a state as it is: a session in front of another passes that one's states on (album.rs).
    pub fn pass(&mut self, v: Value) {
        self.send(v);
    }

    pub fn error(&mut self, detail: &str) {
        self.send(json!({"t": "media_state", "state": "error", "detail": detail}));
    }

    fn send(&mut self, v: Value) {
        self.force = false;
        self.last = v.clone();
        self.last_sent = Some(Instant::now());
        let _ = self.watch.send(v.clone());
        let _ = self.out.send(v);
    }
}

/// How a play from the command line (`luch-win play`, Explorer's Show on TV) ended, from its `stopped` state and the
/// failure it told before, if any: a failure when the TV could not play it or went away; played to its end, stopped
/// here, on the TV's remote or replaced by another play is how a play ends, said and not reported (LUCH-3P).
pub fn play_ended(stopped: &Value, failure: Option<&str>) -> Result<(), String> {
    if stopped["reason"] == "gone" {
        return Err(stopped["detail"]
            .as_str()
            .unwrap_or("the TV went away")
            .to_string());
    }
    match failure {
        Some(f) => Err(f.to_string()),
        None => Ok(()),
    }
}

/// How long one look for the TVs without Luch listens. Chromecasts and Luch answer at once, but a projector's AirPlay
/// responder is slow: an XGIMI MoGo 4's (nbcast) answered Luch's question after 1.0 s, then after 3.2 s (2026-12-07),
/// so a 2.5 s look listed it without its AirPlay every other time.
pub const LOOK: Duration = Duration::from_secs(4);

/// Every TV without Luch on the LANs of `lans` within `wait`: mDNS (Google Cast, AirPlay, Miracast) and SSDP (DLNA
/// renderers) asked at once.
pub fn find(lans: &[std::net::Ipv4Addr], wait: Duration) -> Vec<Device> {
    let l = lans.to_vec();
    let renderers = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map(|rt| rt.block_on(ssdp::renderers(ssdp::Target::default(), &l, wait)))
            .unwrap_or_default()
    });
    let mut all = mdns::browse(lans, wait).unwrap_or_default();
    all.extend(renderers.join().unwrap_or_default());
    all
}

/// `levels` of each of `ds` at once, from a thread with no runtime of its own (the tray's, the browser host's).
pub fn levels_now(ds: &[Device], within: Duration) -> Vec<Option<crate::levels::Levels>> {
    if ds.is_empty() {
        return Vec::new();
    }
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return vec![None; ds.len()];
    };
    rt.block_on(async {
        let asks: Vec<_> = ds
            .iter()
            .cloned()
            .map(|d| tokio::spawn(async move { levels(&d, within).await }))
            .collect();
        let mut out = Vec::new();
        for a in asks {
            out.push(a.await.ok().flatten());
        }
        out
    })
}

/// A TV's volume by its own protocol, for the levels next to its name (PROTOCOL.md 4e): Cast's receiver status,
/// DLNA's RenderingControl, within `within`. None for a way that tells nothing (AirPlay, Miracast) or no answer.
pub async fn levels(d: &Device, within: Duration) -> Option<crate::levels::Levels> {
    let ask = async {
        match &d.control {
            Control::Cast | Control::CastSpeaker { .. } => castv2::levels(d, within).await.ok(),
            Control::Dlna { .. } => dlna::levels(d).await.ok(),
            _ => None,
        }
    };
    tokio::time::timeout(within, ask).await.ok().flatten()
}

/// Starts playing `m` on `d`; returns once the TV has taken it, with the session and its states.
pub async fn play(
    d: &Device,
    m: Media,
) -> Result<(Session, mpsc::UnboundedReceiver<Value>), String> {
    match &d.control {
        Control::Dlna { .. } => dlna::play(d, m).await,
        Control::Cast | Control::CastSpeaker { .. } => castv2::play(d, m).await,
        Control::AirPlay(_) => Err(format!(
            "{}: an AirPlay device plays links through its pairing",
            d.name
        )),
        Control::Mice | Control::WifiDirect { .. } => {
            Err("a Miracast sink shows only a mirrored screen: Mirror it instead".into())
        }
    }
}

/// Shows the pictures of `a` on `d` one at a time (album.rs); returns once the TV shows the first, with the session
/// and its states.
pub async fn show_photos(
    d: &Device,
    a: album::Album,
) -> Result<(Session, mpsc::UnboundedReceiver<Value>), String> {
    match &d.control {
        Control::Dlna { .. } => dlna::show_photos(d, a).await,
        Control::Cast => castv2::show_photos(d, a).await,
        Control::CastSpeaker { .. } => Err(format!("{} is a speaker: it has no screen", d.name)),
        Control::AirPlay(_) => Err(format!(
            "{}: an AirPlay device shows pictures through its pairing",
            d.name
        )),
        Control::Mice | Control::WifiDirect { .. } => {
            Err("a Miracast sink shows only a mirrored screen: Mirror it instead".into())
        }
    }
}

/// "H:MM:SS", the time format of AVTransport.
pub fn hms(t: f64) -> String {
    let t = t.max(0.0) as u64;
    format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60)
}

/// "H+:MM:SS[.F+]" (also "MM:SS", fractions as decimals or "F0/F1") in seconds; None for "NOT_IMPLEMENTED" or "".
pub fn parse_hms(s: &str) -> Option<f64> {
    let s = s.trim();
    let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
    let mut t = 0.0;
    for part in whole.split(':') {
        t = t * 60.0 + part.parse::<u64>().ok()? as f64;
    }
    let f = match frac.split_once('/') {
        Some((a, b)) => a.parse::<f64>().ok()? / b.parse::<f64>().ok().filter(|b| *b > 0.0)?,
        None if frac.is_empty() => 0.0,
        None => format!("0.{frac}").parse().ok()?,
    };
    Some(t + f)
}

/// The address of this machine the TV reaches: the source the routing table picks for it.
pub fn local_for(tv: IpAddr) -> std::io::Result<IpAddr> {
    let s = std::net::UdpSocket::bind(if tv.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" })?;
    s.connect((tv, 9))?;
    Ok(s.local_addr()?.ip())
}
