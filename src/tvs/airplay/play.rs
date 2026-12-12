//! Videos and photos by link on an AirPlay device (docs/airplay.md, "Videos and photos by link"): the TV fetches the
//! file from `cast::Server` itself, as a Chromecast or a DLNA TV does, and its state is told as Luch's `media_state`
//! (tvs/mod.rs `Teller`).
//!
//! - **The play queue** (AirPlay "video v2"; Apple TVs on tvOS 26 and later, LG, Samsung and other TVs with Apple's
//!   receiver SDK, feature 49): after the link and a session `SETUP` (NTP timing, the events connection, `RECORD`,
//!   `/feedback` every 2 s), a remote-control stream (`SETUP` type 130, `controlType` 1, channel
//!   `<device id>-RCS-2`) takes commands as `POST /command` with `X-Apple-StreamID`, each a property list inside
//!   `params.data`: `insertPlayQueueItem` (the link, `mediaType` `file` or `streaming` for HLS, `Start-Position` as a
//!   CMTime), `setProperty actionAtItemEnd`, `setRate`, `seek`, `stop`, `playbackInfo`. The TV tells `playbackState`,
//!   `itemPlayedToEnd` and the answers to `playbackInfo` on the events connection. As macOS does it, per pyatv's
//!   pull requests #2846 and #2941 (MIT) and dart_cast's notes (MIT); an `unhandledURL` request (tvOS 27: "fetch it
//!   for me") is answered with the file's bytes (pyatv #2948).
//! - **`/play`** (AirPlay 1's video; older Apple TVs, feature 0 without 49): `POST /play` with the link,
//!   `/rate`, `/scrub`, `/stop`, and `GET /playback-info` polled once a second.
//! - **`PUT /photo`** with the JPEG's bytes where the device has feature 1 and takes it; anything else shows a photo
//!   by mirroring it as a still picture where that is ported (not yet here: such a photo is refused).
//!
//! What this PC fetches for the TV goes through `relay::Fetch` (WinHTTP on Windows), on a blocking thread.

use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tokio::{
    net::UdpSocket,
    sync::{mpsc, Semaphore},
};

use super::{
    hap,
    plist::{self, Plist},
    rtp, rtsp,
    session::{self, Events, Fail, Link, Target},
};
use crate::relay::Fetch;
use crate::tvs::{self as tv, Ask, Ends, Media};

/// How this PC fetches for the TV: shared with the blocking threads that do it.
pub type Http = Arc<dyn Fetch>;

/// The client type of the remote-control stream (Apple's, from the receivers' own code: pyatv, dart_cast).
const CLIENT_TYPE: &str = "A6B27562-B43A-4F2D-B75F-82391E250194";
const BPLIST: &str = "application/x-apple-binary-plist";

/// What is said when a photo has to go another way: the device has no `/photo`, or refused it.
pub const NO_PHOTO: &str = "it shows no photos by link";

/// Why a track cannot be chosen: AirPlay tells a sender no tracks (`playbackInfo` has none), and its play queue picks
/// one only by naming a rendition of an HLS playlist; a file's tracks are the TV player's own.
pub const NO_TRACKS: &str =
    "this AirPlay TV lets a sender choose subtitles and sound tracks only in an HLS stream: \
choose them with the TV's remote";

/// A CMTime of `secs`, as the play queue takes times.
pub fn cmtime(secs: f64) -> Plist {
    Plist::dict([
        ("flags", 1u64.into()),
        ("value", ((secs.max(0.0) * 1e9) as u64).into()),
        ("epoch", 0u64.into()),
        ("timescale", 1_000_000_000u64.into()),
    ])
}

/// Seconds of a CMTime (valid when bit 0 of `flags` is set) or of a plain number.
pub fn seconds(p: Option<&Plist>) -> Option<f64> {
    let p = p?;
    if let Some(x) = p.as_f64() {
        return Some(x).filter(|x| x.is_finite());
    }
    let valid = p
        .get("flags")
        .and_then(Plist::as_u64)
        .is_none_or(|f| f & 1 == 1);
    let value = p.get("value").and_then(Plist::as_f64)?;
    let scale = p
        .get("timescale")
        .and_then(Plist::as_f64)
        .filter(|s| *s > 0.0)?;
    valid.then_some(value / scale)
}

/// HLS goes as `streaming` (a live playlist sent as `file` never starts), anything else as `file`.
fn hls(m: &Media) -> bool {
    let path = m
        .url
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    path.ends_with(".m3u8") || path.ends_with(".m3u") || m.mime.contains("mpegurl")
}

/// The play queue's item for `m`.
pub fn queue_item(uuid: &str, m: &Media) -> Plist {
    let mut d = vec![
        ("uuid".to_string(), Plist::from(uuid)),
        ("Content-Location".into(), m.url.as_str().into()),
        ("playbackRestrictions".into(), 0u64.into()),
        ("referenceRestrictions".into(), 3u64.into()),
        ("supportsIntegratedTimeline".into(), false.into()),
        ("allowedCommonMediaClientDataKeys".into(), 0u64.into()),
        ("snapTimeToPausePlayback".into(), false.into()),
        ("clientBundleID".into(), "org.luch.sender".into()),
    ];
    if hls(m) {
        let invalid = Plist::dict([
            ("flags", 0u64.into()),
            ("value", 0u64.into()),
            ("epoch", 0u64.into()),
            ("timescale", 0u64.into()),
        ]);
        d.push(("mediaType".into(), "streaming".into()));
        d.push(("timeToPausePlayback".into(), invalid.clone()));
        d.push(("timeToPauseBuffering".into(), invalid));
        if m.start > 0.0 {
            d.push(("Start-Position".into(), cmtime(m.start)));
        }
    } else {
        d.push(("mediaType".into(), "file".into()));
        d.push(("Start-Position".into(), cmtime(m.start)));
    }
    if !m.title.is_empty() {
        d.push(("title".into(), m.title.as_str().into()));
    }
    Plist::Dict(d)
}

/// A command for the remote-control stream: the property list of `cmd` inside `params.data`.
pub fn command_body(cmd: &Plist) -> Vec<u8> {
    plist::encode(&Plist::dict([(
        "params",
        Plist::dict([("data", Plist::Data(plist::encode(cmd)))]),
    )]))
}

fn other(e: impl std::fmt::Display) -> Fail {
    Fail::Other(e.to_string())
}

fn upper_uuid() -> String {
    let b = hap::random::<16>();
    let h: String = b.iter().map(|x| format!("{x:02X}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

/// The device id as its channel name wants it: "A2:8C:C9:00:40:60" from its `/info`, else from our id for it.
fn device_id(info: &Plist, row: &str) -> String {
    if let Some(d) = info.get("deviceID").and_then(Plist::as_str) {
        return d.to_ascii_uppercase();
    }
    let hex = row.trim_start_matches("airplay:").to_ascii_uppercase();
    (0..hex.len())
        .step_by(2)
        .filter_map(|i| hex.get(i..i + 2))
        .collect::<Vec<_>>()
        .join(":")
}

/// How the TV is driven.
enum Way {
    /// The play queue, on stream `id`.
    Queue { id: i128 },
    /// AirPlay 1's `/play`.
    V1,
    /// A photo shown with `/photo`.
    Photo,
}

/// Plays `m` on the device `link` is paired with; returns once the TV took it, with the session and its states.
pub async fn play(
    t: &Target,
    row: &str,
    link: Link,
    m: Media,
    http: &Http,
    photo: Option<Vec<u8>>,
) -> Result<(tv::Session, mpsc::UnboundedReceiver<Value>), Fail> {
    let features = link.features(t);
    let queue = super::has(features, super::F_VIDEO_V2);
    let v1 = super::has(features, super::F_VIDEO_V1);
    let mut p = Player::new(t, link)?;
    let way = if m.photo {
        if !super::has(features, super::F_PHOTO) {
            return Err(Fail::Other(NO_PHOTO.into()));
        }
        // Only a JPEG goes as it is; anything else is shown by mirroring it.
        match photo.filter(|b| b.starts_with(&[0xff, 0xd8])) {
            Some(b) => p.photo(&b).await?,
            None => return Err(Fail::Other(NO_PHOTO.into())),
        }
        Way::Photo
    } else if queue {
        match p.queue(t, row, &m).await {
            Ok(id) => Way::Queue { id },
            // A device that also has `/play` and refuses the queue (an older tvOS) gets the link the old way, on the
            // same connection (dart_cast does the same).
            Err(e) if v1 => {
                eprintln!("[luch-win] {}: the play queue: {e}; trying /play", t.name);
                p.play_v1(&m).await?;
                Way::V1
            }
            Err(e) => return Err(e),
        }
    } else if v1 {
        p.play_v1(&m).await?;
        Way::V1
    } else {
        return Err(Fail::Other("it plays no videos by link, only sound".into()));
    };
    let (s, mut ends, states) = tv::session();
    let fetchable = Fetchable::new(&m.url);
    // An HLS stream's tracks can be chosen (by naming its renditions); a file's cannot: none are told for it.
    // A playlist this PC converted has one sound track and is served to the TV alone: nothing to fetch or choose.
    if matches!(way, Way::Queue { .. }) && hls(&m) && !m.fmp4 {
        p.renditions = fetch_renditions(http, &m.url, &fetchable).await;
        ends.tell.with("tracks", tracks_json(&p.renditions));
    }
    ends.tell.asked();
    ends.tell.tell(
        match way {
            Way::Photo => "playing",
            _ => "loading",
        },
        m.start,
        None,
        if m.paused { 0.0 } else { 1.0 },
    );
    p.rate = if m.paused { 0.0 } else { 1.0 };
    p.way = Some(way);
    let http = http.clone();
    tokio::spawn(async move { p.run(ends, http, fetchable).await });
    Ok((s, states))
}

struct Player {
    rtsp: rtsp::Client,
    name: String,
    secret: Vec<u8>,
    events: Option<Events>,
    timing: Option<UdpSocket>,
    clock: rtp::Clock,
    way: Option<Way>,
    item: String,
    rate: f64,
    seek_id: u64,
    message_id: u64,
    asked_info: Option<u64>,
    /// The last state told, the position and when.
    last: (String, f64, Instant),
    dur: Option<f64>,
    /// AirPlay 1 on an old way's web server (XGIMI's APS): its `/playback-info` says nothing (`readyToPlay` 0
    /// throughout), so what plays is told from what it was asked, until stopped.
    silent: bool,
    level: f64,
    feedback: bool,
    /// The HLS playlist's renditions (`#EXT-X-MEDIA`), what tracks can be chosen from; none for a file.
    renditions: Vec<Rendition>,
    /// The ids chosen ("audio", "sub").
    selected: serde_json::Map<String, Value>,
    /// What the TV said of the end, in words, for the `stopped` state.
    detail: String,
}

/// A sound or subtitle rendition of an HLS master playlist: the play queue selects it by its name, language and
/// place among those of its kind (`selectedMediaArray`, dart_cast).
#[derive(Clone, Debug, PartialEq)]
pub struct Rendition {
    /// "audio" or "sub".
    pub kind: &'static str,
    pub index: usize,
    pub name: String,
    pub lang: String,
}

impl Rendition {
    pub fn id(&self) -> String {
        format!(
            "{}{}",
            if self.kind == "audio" { "a" } else { "s" },
            self.index
        )
    }

    /// The `selectedMediaArray` entry that picks it.
    pub fn option(&self) -> Plist {
        Plist::dict([
            (
                "MediaSelectionOptionsMediaType",
                (if self.kind == "audio" { "soun" } else { "sbtl" }).into(),
            ),
            ("MediaSelectionOptionsName", self.name.as_str().into()),
            (
                "MediaSelectionOptionsExtendedLanguageTag",
                self.lang.as_str().into(),
            ),
            (
                "MediaSelectionOptionsLanguageCode",
                self.lang.as_str().into(),
            ),
            (
                "MediaSelectionOptionsPersistentID",
                (self.index as u64).into(),
            ),
            (
                "MediaSelectionOptionsTaggedMediaCharacteristics",
                Plist::Array(Vec::new()),
            ),
        ])
    }
}

/// The sound and subtitle renditions an HLS master playlist names, in its order.
pub fn renditions(playlist: &str) -> Vec<Rendition> {
    let attr = |line: &str, k: &str| -> Option<String> {
        let at = line.find(&format!("{k}="))? + k.len() + 1;
        let rest = &line[at..];
        Some(match rest.strip_prefix('"') {
            Some(q) => q.split('"').next().unwrap_or("").to_string(),
            None => rest.split(',').next().unwrap_or("").to_string(),
        })
    };
    let (mut audio, mut subs) = (0, 0);
    let mut out = Vec::new();
    for line in playlist.lines().map(str::trim) {
        let Some(l) = line.strip_prefix("#EXT-X-MEDIA:") else {
            continue;
        };
        let (kind, n) = match attr(l, "TYPE").as_deref() {
            Some("AUDIO") => ("audio", &mut audio),
            Some("SUBTITLES") => ("sub", &mut subs),
            _ => continue,
        };
        out.push(Rendition {
            kind,
            index: *n,
            name: attr(l, "NAME").unwrap_or_default(),
            lang: attr(l, "LANGUAGE").unwrap_or_default(),
        });
        *n += 1;
    }
    out
}

/// The renditions of the HLS playlist at `url`: none when it cannot be read (or is a media playlist). Where it
/// redirected to and the places it names become fetchable for the TV.
async fn fetch_renditions(http: &Http, url: &str, f: &Fetchable) -> Vec<Rendition> {
    let (http, u) = (http.clone(), url.to_string());
    let got = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::task::spawn_blocking(move || fetch_capped(&*http, &u, &[], 1 << 20)),
    )
    .await;
    match got {
        Ok(Ok(Ok((_, final_url, _, b)))) => {
            f.add(&final_url);
            let t = String::from_utf8_lossy(&b);
            f.add_named_in(&t);
            renditions(&t)
        }
        _ => Vec::new(),
    }
}

/// The most a fetch for the TV brings back, and how many run at once and wait.
const FETCH_MAX: usize = 8 << 20;
const FETCHES_AT_ONCE: usize = 2;
const FETCHES_WAITING: usize = 16;
/// The most places fetchable in a session.
const ORIGINS_MAX: usize = 32;

/// A GET through `http`, its body read as it comes and given up past `max` bytes: status, the link it ended at,
/// headers, body.
type Fetched = (u16, String, Vec<(String, String)>, Vec<u8>);

fn fetch_capped(
    http: &dyn Fetch,
    url: &str,
    headers: &[(String, String)],
    max: usize,
) -> std::io::Result<Fetched> {
    use std::io::Read;
    let r = http.get(url, headers)?;
    let too_big = || std::io::Error::other("too big");
    if r.headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("content-length") && v.parse::<u64>().is_ok_and(|n| n > max as u64)
    }) {
        return Err(too_big());
    }
    let mut out = Vec::new();
    r.body.take(max as u64 + 1).read_to_end(&mut out)?;
    if out.len() > max {
        return Err(too_big());
    }
    Ok((r.status, r.url, r.headers, out))
}

/// Scheme, host and port of an http(s) link.
fn origin(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let default = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let authority = rest.split(['/', '?', '#']).next()?;
    // user:password@ is not part of the place.
    let hostport = authority.rsplit('@').next()?;
    let (host, port) = if let Some(v6) = hostport.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None if after.is_empty() => default,
            None => return None,
        };
        (h, port)
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (hostport, default),
        }
    };
    if host.is_empty() {
        return None;
    }
    Some((scheme, host.to_ascii_lowercase(), port))
}

/// The places the TV may have us fetch from (`unhandledURL`): the media link's, where it redirected to, and the
/// places a playlist from them names. Never one the TV brings: that would let it reach this computer and its
/// network (localhost, the router) through us.
#[derive(Clone, Default)]
struct Fetchable(Arc<Mutex<Vec<(String, String, u16)>>>);

impl Fetchable {
    fn new(media: &str) -> Fetchable {
        let f = Fetchable::default();
        f.add(media);
        f
    }

    fn add(&self, url: &str) {
        let Some(o) = origin(url) else { return };
        let mut l = self.0.lock().unwrap();
        if !l.contains(&o) && l.len() < ORIGINS_MAX {
            l.push(o);
        }
    }

    /// The absolute links an HLS playlist names (variants, renditions, segments, keys).
    fn add_named_in(&self, playlist: &str) {
        if !playlist.trim_start().starts_with("#EXTM3U") {
            return;
        }
        for scheme in ["http://", "https://"] {
            for (at, _) in playlist.match_indices(scheme) {
                let rest = &playlist[at..];
                let end = rest
                    .find(|c: char| c.is_whitespace() || c == '"' || c == ',')
                    .unwrap_or(rest.len());
                self.add(&rest[..end]);
            }
        }
    }

    fn allows(&self, url: &str) -> bool {
        origin(url).is_some_and(|o| self.0.lock().unwrap().contains(&o))
    }
}

/// The request headers of the TV's passed on: what a media fetch needs, never its cookies or credentials.
fn passed_header(k: &str) -> bool {
    matches!(
        k.to_ascii_lowercase().as_str(),
        "range"
            | "if-range"
            | "accept"
            | "accept-language"
            | "user-agent"
            | "if-none-match"
            | "if-modified-since"
            | "x-playback-session-id"
    )
}

/// `media_state`'s `tracks` of these renditions, or Null when there are none to choose from.
fn tracks_json(r: &[Rendition]) -> Value {
    let list = |kind: &str| -> Vec<Value> {
        r.iter()
            .filter(|x| x.kind == kind)
            .map(|x| json!({"id": x.id(), "lang": x.lang, "label": x.name}))
            .collect()
    };
    let (a, s) = (list("audio"), list("sub"));
    if a.is_empty() && s.is_empty() {
        return Value::Null;
    }
    json!({"audio": a, "sub": s})
}

impl Player {
    fn new(t: &Target, link: Link) -> Result<Player, Fail> {
        Ok(Player {
            silent: link.how == "plain",
            name: t.name.clone(),
            secret: link.secret,
            rtsp: link.rtsp,
            events: None,
            timing: None,
            clock: rtp::Clock::new(),
            way: None,
            item: upper_uuid(),
            rate: 1.0,
            seek_id: 1,
            message_id: 1,
            asked_info: None,
            last: (String::new(), 0.0, Instant::now()),
            dur: None,
            level: 50.0,
            feedback: false,
            renditions: Vec::new(),
            selected: serde_json::Map::new(),
            detail: String::new(),
        })
    }

    /// The session (NTP timing on our port, the events connection, `RECORD`), the remote-control stream, and the
    /// item: its stream id.
    async fn queue(&mut self, t: &Target, row: &str, m: &Media) -> Result<i128, Fail> {
        let local = self.rtsp.local.ip();
        let timing = udp_on(local).map_err(other)?;
        let timing_port = timing.local_addr().map_err(other)?.port();
        self.timing = Some(timing);
        let info = {
            let r = self
                .rtsp
                .request("GET", Some("/info"), &[], None, &[])
                .await?;
            plist::decode(&r.body).unwrap_or(Plist::Dict(Vec::new()))
        };
        let body = Plist::dict([
            ("deviceID", t.our_id.as_str().into()),
            ("macAddress", t.our_id.as_str().into()),
            ("sessionUUID", upper_uuid().as_str().into()),
            ("sessionCorrelationUUID", upper_uuid().as_str().into()),
            ("timingPort", (timing_port as u64).into()),
            ("timingProtocol", "NTP".into()),
            ("name", t.our_name.as_str().into()),
            ("model", "Luch".into()),
            ("osName", "Windows".into()),
            ("sourceVersion", "870.14.1".into()),
        ]);
        let r = self
            .rtsp
            .request("SETUP", None, &[], Some(BPLIST), &plist::encode(&body))
            .await?;
        if r.code() != 200 {
            return Err(refused(r.code(), "SETUP", t));
        }
        let p = session::session_answer(&r.body, "SETUP");
        if let Some(port) = p
            .get("eventPort")
            .and_then(Plist::as_u64)
            .filter(|p| *p > 0)
        {
            self.events = Events::connect(&self.rtsp, port as u16, Some(&self.secret), t).await;
        }
        let r = self.rtsp.request("RECORD", None, &[], None, &[]).await?;
        if r.code() != 200 {
            return Err(refused(r.code(), "RECORD", t));
        }
        self.feedback = true;
        let stream = Plist::dict([(
            "streams",
            Plist::Array(vec![Plist::dict([
                ("type", 130u64.into()),
                ("controlType", 1u64.into()),
                (
                    "channelID",
                    format!("{}-RCS-2", device_id(&info, row)).as_str().into(),
                ),
                ("clientUUID", upper_uuid().as_str().into()),
                ("clientTypeUUID", CLIENT_TYPE.into()),
            ])]),
        )]);
        let r = self
            .rtsp
            .request("SETUP", None, &[], Some(BPLIST), &plist::encode(&stream))
            .await?;
        let p = answer(&r, "the remote-control SETUP", t)?;
        let id = match p
            .get("streams")
            .and_then(Plist::as_array)
            .and_then(|a| a.first())
            .and_then(|s| s.get("streamID"))
        {
            Some(Plist::Int(i)) => *i,
            _ => return Err(Fail::Other("the remote-control SETUP: no stream id".into())),
        };
        self.way = Some(Way::Queue { id });
        let r = self
            .command(&Plist::dict([
                ("type", "insertPlayQueueItem".into()),
                ("item", queue_item(&self.item, m)),
            ]))
            .await?;
        if r != 200 {
            return Err(refused(r, "the link", t));
        }
        // Pause at the end rather than go on to nothing, as iOS and macOS do; then play (or stay paused).
        let _ = self
            .command(&Plist::dict([
                ("type", "setProperty".into()),
                ("property", "actionAtItemEnd".into()),
                ("value", 1u64.into()),
            ]))
            .await;
        let rate = if m.paused { 0.0 } else { 1.0 };
        let r = self
            .command(&Plist::dict([
                ("type", "setRate".into()),
                ("rate", rate.into()),
            ]))
            .await?;
        if r != 200 {
            return Err(refused(r, "setRate", t));
        }
        Ok(id)
    }

    /// One command on the remote-control stream; its status code.
    async fn command(&mut self, cmd: &Plist) -> Result<u16, Fail> {
        let Some(Way::Queue { id }) = &self.way else {
            return Err(Fail::Other("no remote-control stream".into()));
        };
        let h = [("X-Apple-StreamID", id.to_string())];
        Ok(self
            .rtsp
            .request(
                "POST",
                Some("/command"),
                &h,
                Some(BPLIST),
                &command_body(cmd),
            )
            .await?
            .code())
    }

    /// AirPlay 1: `POST /play` with the link.
    async fn play_v1(&mut self, m: &Media) -> Result<(), Fail> {
        let body = Plist::dict([
            ("Content-Location", m.url.as_str().into()),
            ("Start-Position-Seconds", m.start.into()),
            ("uuid", self.item.as_str().into()),
            ("rate", (if m.paused { 0.0 } else { 1.0 }).into()),
        ]);
        let r = self
            .rtsp
            .request(
                "POST",
                Some("/play"),
                &[],
                Some(BPLIST),
                &plist::encode(&body),
            )
            .await?;
        if r.code() != 200 {
            return Err(Fail::Other(format!("it answered /play with {}", r.code())));
        }
        self.way = Some(Way::V1);
        Ok(())
    }

    /// `PUT /photo` with the picture's JPEG bytes.
    async fn photo(&mut self, bytes: &[u8]) -> Result<(), Fail> {
        if !bytes.starts_with(&[0xff, 0xd8]) {
            return Err(Fail::Other(NO_PHOTO.into()));
        }
        let h = [
            ("X-Apple-AssetKey", upper_uuid()),
            ("X-Apple-Transition", "Dissolve".to_string()),
        ];
        let r = self
            .rtsp
            .request("PUT", Some("/photo"), &h, Some("image/jpeg"), bytes)
            .await?;
        if r.code() != 200 {
            return Err(Fail::Other(NO_PHOTO.into()));
        }
        self.way = Some(Way::Photo);
        Ok(())
    }

    fn pos_now(&self) -> f64 {
        let (state, pos, at) = &self.last;
        if state == "playing" {
            pos + at.elapsed().as_secs_f64() * self.rate.max(0.0)
        } else {
            *pos
        }
    }

    fn tell(
        &mut self,
        tell: &mut tv::Teller,
        state: &str,
        pos: Option<f64>,
        dur: Option<f64>,
        rate: Option<f64>,
    ) {
        if let Some(d) = dur.filter(|d| *d > 0.0) {
            self.dur = Some(d);
        }
        if let Some(r) = rate {
            self.rate = r;
        }
        let pos = pos.unwrap_or_else(|| self.pos_now());
        self.last = (state.to_string(), pos, Instant::now());
        tell.tell(
            state,
            pos,
            self.dur,
            if state == "playing" { self.rate } else { 0.0 },
        );
    }

    /// A `media_cmd` as the play queue's command (or AirPlay 1's request).
    async fn cmd(&mut self, c: &Value) -> Result<Value, String> {
        let target = |s: &Player| if s.rate > 0.0 { s.rate } else { 1.0 };
        let rate = match c["do"].as_str().unwrap_or("") {
            "play" => Some(target(self)),
            "pause" => Some(0.0),
            "toggle" if self.last.0 == "playing" => Some(0.0),
            "toggle" => Some(target(self)),
            "rate" => Some(c["rate"].as_f64().ok_or("rate needs rate")?),
            "seek" | "skip" => None,
            "state" => {
                self.ask_info().await;
                return Ok(json!({}));
            }
            "sub" | "audio" => return Err(NO_TRACKS.into()),
            d => return Err(format!("unknown media command {d}")),
        };
        let pos = match c["do"].as_str() {
            Some("seek") => Some(c["pos"].as_f64().ok_or("seek needs pos")?.max(0.0)),
            Some("skip") => {
                Some((self.pos_now() + c["by"].as_f64().ok_or("skip needs by")?).max(0.0))
            }
            _ => None,
        };
        let ok = |code: u16| {
            (code == 200)
                .then(|| json!({}))
                .ok_or(format!("the TV answered {code}"))
        };
        match self.way {
            Some(Way::Queue { .. }) => {
                if let Some(pos) = pos {
                    let seek_id = self.seek_id;
                    self.seek_id += 1;
                    let code = self
                        .command(&Plist::dict([
                            ("type", "seek".into()),
                            ("time", cmtime(pos)),
                            ("item", Plist::dict([("uuid", self.item.as_str().into())])),
                            ("SeekID", seek_id.into()),
                        ]))
                        .await
                        .map_err(|e| e.to_string())?;
                    ok(code)?;
                    self.last.1 = pos;
                    self.last.2 = Instant::now();
                    // Without the rate again a TV's player stays "loading" after a seek (dart_cast).
                    if self.last.0 != "playing" {
                        return Ok(json!({}));
                    }
                }
                let r = rate.unwrap_or(self.rate.max(0.0));
                let code = self
                    .command(&Plist::dict([
                        ("type", "setRate".into()),
                        ("rate", r.into()),
                    ]))
                    .await
                    .map_err(|e| e.to_string())?;
                if r > 0.0 {
                    self.rate = r;
                }
                ok(code)
            }
            Some(Way::V1) => {
                let path = match (pos, rate) {
                    (Some(p), _) => format!("/scrub?position={p:.6}"),
                    (_, Some(r)) => format!("/rate?value={r:.6}"),
                    _ => return Ok(json!({})),
                };
                let code = self
                    .rtsp
                    .request("POST", Some(&path), &[], None, &[])
                    .await
                    .map_err(|e| e.to_string())?
                    .code();
                if code == 200 && self.silent {
                    // What it was asked is what it does now (it says nothing itself).
                    let now = Instant::now();
                    match (pos, rate) {
                        (Some(p), _) => self.last = (self.last.0.clone(), p, now),
                        (_, Some(r)) if r > 0.0 => {
                            self.last = ("playing".into(), self.pos_now(), now);
                            self.rate = r;
                        }
                        (_, Some(_)) => self.last = ("paused".into(), self.pos_now(), now),
                        _ => {}
                    }
                }
                ok(code)
            }
            _ => Err("a photo has nothing to play".into()),
        }
    }

    /// `{"do":"sub","id":"s1"|null}` or `{"do":"audio","id":"a0"}`: the rendition named to the TV's player.
    async fn select(&mut self, c: &Value, tell: &mut tv::Teller) -> Result<Value, String> {
        let kind = if c["do"] == "audio" { "audio" } else { "sub" };
        if self.renditions.iter().all(|r| r.kind != kind) {
            return Err(NO_TRACKS.into());
        }
        let picked = match c["id"].as_str() {
            None | Some("off") if kind == "sub" => None,
            Some(id) => Some(
                self.renditions
                    .iter()
                    .find(|r| r.kind == kind && r.id() == id)
                    .cloned()
                    .ok_or_else(|| format!("no track {id}"))?,
            ),
            None => return Err("audio needs an id".into()),
        };
        // The other kind's choice stays as it is: the array names every selection the item should have.
        let mut sel = self.selected.clone();
        sel.insert(
            kind.to_string(),
            picked.as_ref().map_or(Value::Null, |r| json!(r.id())),
        );
        let options: Vec<Plist> = self
            .renditions
            .iter()
            .filter(|r| sel.get(r.kind).and_then(Value::as_str) == Some(r.id().as_str()))
            .map(Rendition::option)
            .collect();
        let code = self
            .command(&Plist::dict([
                ("type", "setProperty".into()),
                ("property", "selectedMediaArray".into()),
                ("value", Plist::Array(options)),
                ("item", Plist::dict([("uuid", self.item.as_str().into())])),
            ]))
            .await
            .map_err(|e| e.to_string())?;
        if code != 200 {
            return Err(format!("the TV answered {code}"));
        }
        sel.retain(|_, v| !v.is_null());
        self.selected = sel.clone();
        tell.with("sel", Value::Object(sel));
        tell.again();
        Ok(json!({}))
    }

    /// Asks the queue's state (`playbackInfo`); its answer comes on the events connection.
    async fn ask_info(&mut self) {
        if let Some(Way::Queue { .. }) = self.way {
            let id = self.message_id;
            self.message_id += 1;
            self.asked_info = Some(id);
            let _ = self
                .command(&Plist::dict([
                    ("type", "playbackInfo".into()),
                    ("kind", "request".into()),
                    ("messageID", id.into()),
                ]))
                .await;
        }
    }

    /// What a `playbackState`, a notification or the answer to `playbackInfo` says; Some(reason) when it ends.
    fn event(&mut self, p: &Plist, tell: &mut tv::Teller) -> Option<&'static str> {
        let s = |k: &str| p.get(k).and_then(Plist::as_str);
        let params = p.get("params");
        let pget = |k: &str| params.and_then(|x| x.get(k)).or_else(|| p.get(k));
        match (s("type"), s("name"), s("kind")) {
            (Some("notification"), Some("itemPlayedToEnd"), _) => {
                let d = self.dur;
                self.tell(tell, "ended", d, d, None);
                Some("ended")
            }
            (Some("notification"), Some("itemFailedToPlayToEnd"), _) => {
                // Its words when it gives them (an NSError's description in the notification's parameters).
                let why = [
                    "error",
                    "errorDescription",
                    "reason",
                    "localizedDescription",
                ]
                .iter()
                .find_map(|k| {
                    pget(k)
                        .and_then(Plist::as_str)
                        .or_else(|| pget(k)?.get("description")?.as_str())
                });
                self.detail = match why {
                    Some(w) => format!("the TV could not play it: {w}"),
                    None => "the TV could not play it".into(),
                };
                tell.error(&self.detail);
                Some("receiver")
            }
            (Some("playbackState"), name, _) => {
                let name = name
                    .or_else(|| pget("playbackState").and_then(Plist::as_str))
                    .unwrap_or("");
                self.state(name, pget, tell, s("reason"))
            }
            (_, _, Some("response")) => {
                let id = p.get("messageID").and_then(Plist::as_u64);
                if id.is_none() || id != self.asked_info {
                    return None;
                }
                let info = p.get("info").or(p.get("response")).unwrap_or(p);
                let iget = |k: &str| info.get(k);
                let name = info
                    .get("playbackState")
                    .and_then(Plist::as_str)
                    .unwrap_or("")
                    .to_string();
                self.state(&name, iget, tell, None)
            }
            _ => None,
        }
    }

    fn state<'a>(
        &mut self,
        name: &str,
        get: impl Fn(&str) -> Option<&'a Plist>,
        tell: &mut tv::Teller,
        reason: Option<&str>,
    ) -> Option<&'static str> {
        let pos = seconds(get("position")).or(seconds(get("currentTime")));
        let dur = seconds(get("duration"));
        let rate = get("rate").and_then(Plist::as_f64);
        match name {
            "playing" => self.tell(tell, "playing", pos, dur, rate.filter(|r| *r > 0.0)),
            "paused" => self.tell(tell, "paused", pos, dur, None),
            "loading" | "waiting" | "buffering" => self.tell(tell, "loading", pos, dur, None),
            "stopped" | "ended" => {
                if reason == Some("ended") || name == "ended" {
                    let d = self.dur;
                    self.tell(tell, "ended", d, d, None);
                    return Some("ended");
                }
                self.detail = match reason {
                    Some(r) if !r.is_empty() => format!("the TV stopped it ({r})"),
                    _ => "the TV stopped it (on its remote, or another device took it over)".into(),
                };
                return Some("receiver");
            }
            _ => {}
        }
        None
    }

    /// AirPlay 1's `/playback-info`: the state now; Some(reason) once nothing plays any more.
    async fn poll_v1(&mut self, tell: &mut tv::Teller, idle: &mut u32) -> Option<&'static str> {
        let r = match self
            .rtsp
            .request("GET", Some("/playback-info"), &[], None, &[])
            .await
        {
            Ok(r) => r,
            Err(e) => {
                // Seen playing: a silent one (it tells nothing) once it has been "playing" a while.
                let played = match self.last.0.as_str() {
                    "playing" | "paused" => !self.silent || self.pos_now() >= SILENT_PLAYED,
                    _ => false,
                };
                let (why, detail) = poll_lost(&e, played);
                self.detail = detail;
                return Some(why);
            }
        };
        let p = match plist::decode(&r.body) {
            Ok(p) => p,
            Err(_) if self.silent => Plist::Dict(Vec::new()),
            Err(_) => return None,
        };
        let dur = seconds(p.get("duration"));
        let pos = seconds(p.get("position"));
        let rate = p.get("rate").and_then(Plist::as_f64).unwrap_or(0.0);
        match dur {
            Some(d) if d > 0.0 => {
                *idle = 0;
                let state = if rate > 0.0 { "playing" } else { "paused" };
                self.tell(tell, state, pos, Some(d), (rate > 0.0).then_some(rate));
                // Played to its end: at the end and stopped.
                if rate == 0.0 && pos.is_some_and(|p| p >= d - 0.5) {
                    self.tell(tell, "ended", Some(d), Some(d), None);
                    return Some("ended");
                }
                None
            }
            _ if self.silent && self.dur.is_none() && r.code() == 200 => {
                // It says nothing: told from what it was asked (`cmd`), as long as it answers.
                let state = if self.last.0 == "paused" {
                    "paused"
                } else {
                    "playing"
                };
                let pos = self.pos_now();
                self.tell(tell, state, Some(pos), None, None);
                None
            }
            _ => {
                *idle += 1;
                // Nothing loaded for a while after it started: stopped on the TV.
                let gone = *idle > 5 && self.last.0 != "loading" || *idle > 30;
                if gone {
                    self.detail = "nothing plays on the TV any more".into();
                }
                gone.then_some("receiver")
            }
        }
    }

    async fn stop(&mut self) {
        match self.way {
            Some(Way::Queue { .. }) => {
                let _ = self.command(&Plist::dict([("type", "stop".into())])).await;
                let body = plist::encode(&Plist::Dict(Vec::new()));
                let _ = tokio::time::timeout(
                    Duration::from_secs(2),
                    self.rtsp
                        .request("TEARDOWN", None, &[], Some(BPLIST), &body),
                )
                .await;
            }
            Some(Way::V1) | Some(Way::Photo) => {
                let _ = self
                    .rtsp
                    .request("POST", Some("/stop"), &[], None, &[])
                    .await;
            }
            None => {}
        }
    }

    /// The TV asks us to fetch a link it could not (tvOS 27's `unhandledURL`): what it gets back. Only from the
    /// media's own places, with only a media fetch's headers, at most 8 MB.
    async fn fetch_for_it(req: Plist, http: Http, f: Fetchable) -> Plist {
        let r = req.get("request");
        let url = r
            .and_then(|r| r.get("FCUP_Response_URL"))
            .and_then(Plist::as_str)
            .unwrap_or("")
            .to_string();
        let (code, headers, data) = if !f.allows(&url) {
            eprintln!(
                "[luch-win] the TV asked to fetch {url}, not from the media's places: refused"
            );
            (403, Vec::new(), Vec::new())
        } else {
            let mut hs = Vec::new();
            if let Some(Plist::Dict(h)) = r.and_then(|r| r.get("FCUP_Response_Headers")) {
                for (k, v) in h {
                    if let Some(v) = v.as_str().filter(|_| passed_header(k)) {
                        hs.push((k.clone(), v.to_string()));
                    }
                }
            }
            let u = url.clone();
            let got = tokio::time::timeout(
                Duration::from_secs(20),
                tokio::task::spawn_blocking(move || fetch_capped(&*http, &u, &hs, FETCH_MAX)),
            )
            .await;
            match got {
                Ok(Ok(Ok((code, final_url, headers, data)))) => {
                    f.add(&final_url);
                    f.add_named_in(&String::from_utf8_lossy(&data));
                    let headers = headers
                        .into_iter()
                        .map(|(k, v)| (k, Plist::from(v.as_str())))
                        .collect();
                    (code as u64, headers, data)
                }
                _ => (502, Vec::new(), Vec::new()),
            }
        };
        Player::fetched(&req, code, headers, data)
    }

    /// The answer to an `unhandledURL`.
    fn fetched(req: &Plist, code: u64, headers: Vec<(String, Plist)>, data: Vec<u8>) -> Plist {
        let r = req.get("request");
        let url = r
            .and_then(|r| r.get("FCUP_Response_URL"))
            .and_then(Plist::as_str)
            .unwrap_or("");
        let rid = r
            .and_then(|r| r.get("FCUP_Response_RequestID"))
            .cloned()
            .unwrap_or(Plist::Int(0));
        Plist::dict([
            ("kind", "response".into()),
            ("type", "unhandledURL".into()),
            (
                "messageID",
                req.get("messageID").cloned().unwrap_or(Plist::Int(0)),
            ),
            (
                "response",
                Plist::dict([
                    ("FCUP_Response_URL", url.into()),
                    ("FCUP_Response_RequestID", rid),
                    ("FCUP_Response_StatusCode", code.into()),
                    ("FCUP_Response_Headers", Plist::Dict(headers)),
                    ("FCUP_Response_Data", Plist::Data(data)),
                ]),
            ),
        ])
    }

    async fn run(mut self, mut ends: Ends, http: Http, fetchable: Fetchable) {
        let mut feedback = tokio::time::interval(Duration::from_secs(2));
        let mut poll = tokio::time::interval(Duration::from_secs(1));
        let mut tbuf = [0u8; 128];
        let mut events = self.events.take();
        let mut idle = 0u32;
        let (fetched_tx, mut fetched) = mpsc::channel::<Plist>(2);
        let at_once = Arc::new(Semaphore::new(FETCHES_AT_ONCE));
        let waiting = Arc::new(Semaphore::new(FETCHES_WAITING));
        let why = loop {
            tokio::select! {
                a = ends.asks.recv() => {
                    let Some((a, reply)) = a else { break "replaced" };
                    match a {
                        Ask::Leave => {
                            let _ = reply.send(Ok(json!({})));
                            break "replaced";
                        }
                        Ask::Stop => {
                            self.stop().await;
                            let _ = reply.send(Ok(json!({})));
                            break "sender";
                        }
                        Ask::Cmd(c) if matches!(c["do"].as_str(), Some("sub" | "audio")) => {
                            ends.tell.asked();
                            let r = self.select(&c, &mut ends.tell).await;
                            let _ = reply.send(r);
                        }
                        Ask::Cmd(c) => {
                            ends.tell.asked();
                            let r = self.cmd(&c).await;
                            if r.is_ok() && matches!(self.way, Some(Way::Queue { .. })) {
                                self.ask_info().await;
                            }
                            let _ = reply.send(r);
                        }
                        Ask::Volume(v) => {
                            if let Some(l) = v["level"].as_f64() {
                                self.level = l.clamp(0.0, 100.0);
                            }
                            if let Some(s) = v["step"].as_f64() {
                                self.level = (self.level + 5.0 * s).clamp(0.0, 100.0);
                            }
                            let muted = v["muted"].as_bool().unwrap_or(false);
                            let db = if muted || self.level <= 0.0 { -144.0 } else { -30.0 + 0.3 * self.level };
                            let body = format!("volume: {db:.6}\r\n");
                            let r = self.rtsp.request("SET_PARAMETER", None, &[], Some("text/parameters"), body.as_bytes()).await;
                            let _ = reply.send(match r {
                                Ok(r) if r.code() == 200 => Ok(json!({"level": self.level.round() as u64, "muted": muted})),
                                Ok(r) => Err(format!("the TV answered the volume with {}", r.code())),
                                Err(e) => Err(e),
                            });
                        }
                    }
                }
                _ = feedback.tick(), if self.feedback => {
                    if let Err(e) = self.rtsp.request("POST", Some("/feedback"), &[], None, &[]).await {
                        eprintln!("[luch-win] {}: {e}", self.name);
                        self.detail = format!("the TV went away: {e}");
                        break "gone";
                    }
                }
                _ = poll.tick() => match self.way {
                    Some(Way::Queue { .. }) if self.last.0 == "playing" || self.last.0 == "loading" => self.ask_info().await,
                    Some(Way::V1) => if let Some(why) = self.poll_v1(&mut ends.tell, &mut idle).await { break why },
                    _ => {}
                },
                r = recv_timing(&self.timing, &mut tbuf) => if let Some((n, from)) = r {
                    let got = self.clock.now();
                    if let Some(reply) = rtp::timing_reply(&tbuf[..n], got, self.clock.now()) {
                        if let Some(t) = &self.timing {
                            let _ = t.send_to(&reply, from).await;
                        }
                    }
                },
                e = session::next_event(&mut events) => {
                    let Some(m) = e else {
                        // The events connection closed: the TV ended the session.
                        self.detail = "the TV ended the session (on its remote, or another device took it over)".into();
                        break "receiver";
                    };
                    let Some(p) = session::event_body(&m) else { continue };
                    if p.get("type").and_then(Plist::as_str) == Some("unhandledURL") {
                        let Ok(queued) = waiting.clone().try_acquire_owned() else {
                            eprintln!("[luch-win] {}: too many fetches asked by the TV at once: one refused", self.name);
                            let _ = self.command(&Player::fetched(&p, 503, Vec::new(), Vec::new())).await;
                            continue;
                        };
                        let (tx, http, f, at_once) = (fetched_tx.clone(), http.clone(), fetchable.clone(), at_once.clone());
                        tokio::spawn(async move {
                            let _queued = queued;
                            let Ok(_running) = at_once.acquire_owned().await else { return };
                            let _ = tx.send(Player::fetch_for_it(p, http, f).await).await;
                        });
                        continue;
                    }
                    if let Some(why) = self.event(&p, &mut ends.tell) { break why; }
                }
                Some(answer) = fetched.recv() => {
                    let _ = self.command(&answer).await;
                }
            }
        };
        ends.tell.stopped_because(why, &self.detail);
    }
}

/// How long a silent AirPlay 1 receiver (it tells nothing of what plays) has been "playing" before its closing the
/// connection counts as its own stop rather than a refusal.
const SILENT_PLAYED: f64 = 5.0;

/// AirPlay 1's `/playback-info` could not be asked. A TV that closed the connection once it was seen playing stopped
/// it itself (on its remote; LUCH-3P); one that closed it before anything played refused it (it could not fetch or
/// play the link, or it is behind its screensaver), and one that went silent or broke it went away.
fn poll_lost(e: &str, played: bool) -> (&'static str, String) {
    match (e.starts_with(rtsp::CLOSED), played) {
        (true, true) => (
            "receiver",
            "the TV ended the session (on its remote, or another device took it over)".into(),
        ),
        (true, false) => (
            "gone",
            format!("the TV closed the connection before it played anything ({e})"),
        ),
        _ => ("gone", format!("the TV went away: {e}")),
    }
}

async fn recv_timing(t: &Option<UdpSocket>, buf: &mut [u8]) -> Option<(usize, SocketAddr)> {
    match t {
        Some(t) => t.recv_from(buf).await.ok(),
        None => std::future::pending().await,
    }
}

fn answer(r: &rtsp::Message, what: &str, t: &Target) -> Result<Plist, Fail> {
    if r.code() != 200 {
        return Err(refused(r.code(), what, t));
    }
    plist::decode(&r.body).map_err(|e| Fail::Other(format!("{what}: {e}")))
}

fn refused(code: u16, what: &str, t: &Target) -> Fail {
    match code {
        403 if t.home_only => Fail::Refused(session::HOME_ONLY_WORDS.into()),
        403 => Fail::Refused(session::REFUSED_WORDS.into()),
        453 => Fail::Busy(None),
        c => Fail::Other(format!("it answered {what} with {c}")),
    }
}

/// A UDP socket on our address of the RTSP connection: the TV's network.
fn udp_on(local: IpAddr) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(
        if local.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        },
        Type::DGRAM,
        Some(Protocol::UDP),
    )?;
    s.bind(&SocketAddr::new(local, 0).into())?;
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s.into())
}

#[cfg(test)]
mod tests {
    /// LUCH-3P: an AirPlay 1 TV that closes the connection at `GET /playback-info` once it played stopped it on its
    /// remote; before it played, it refused it; one that does not answer went away. Only the stop on the TV is no
    /// failure.
    #[test]
    fn a_closed_poll_is_the_tvs_own_stop_once_it_played() {
        let closed = format!("{} GET", super::rtsp::CLOSED);
        let (why, detail) = super::poll_lost(&closed, true);
        assert_eq!(why, "receiver");
        assert!(detail.contains("ended the session"), "{detail}");
        let (why, detail) = super::poll_lost(&closed, false);
        assert_eq!(why, "gone");
        assert!(detail.contains("before it played anything"), "{detail}");
        let (why, detail) = super::poll_lost("the device did not answer GET", true);
        assert_eq!(why, "gone");
        assert!(detail.contains("did not answer GET"), "{detail}");
    }

    use super::*;

    #[test]
    fn items_and_times_as_the_play_queue_takes_them() {
        let m = Media {
            url: "http://192.0.2.4:47810/f/1/film.mp4".into(),
            mime: "video/mp4".into(),
            start: 2.5,
            ..Default::default()
        };
        let item = queue_item("U", &m);
        assert_eq!(item.get("mediaType").and_then(Plist::as_str), Some("file"));
        assert_eq!(seconds(item.get("Start-Position")), Some(2.5));
        assert_eq!(
            item.get("Start-Position")
                .and_then(|t| t.get("timescale"))
                .and_then(Plist::as_u64),
            Some(1_000_000_000)
        );
        let live = Media {
            url: "http://192.0.2.4/live/index.m3u8?x=1".into(),
            ..Default::default()
        };
        let item = queue_item("U", &live);
        assert_eq!(
            item.get("mediaType").and_then(Plist::as_str),
            Some("streaming")
        );
        assert!(
            item.get("Start-Position").is_none(),
            "a live playlist starts at its live edge"
        );
        assert!(item.get("timeToPausePlayback").is_some());
        // A command goes as a property list inside params.data.
        let body = command_body(&Plist::dict([
            ("type", "setRate".into()),
            ("rate", 1.0.into()),
        ]));
        let outer = plist::decode(&body).unwrap();
        let inner = plist::decode(
            outer
                .get("params")
                .unwrap()
                .get("data")
                .unwrap()
                .as_data()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(inner.get("type").and_then(Plist::as_str), Some("setRate"));
        assert_eq!(inner.get("rate").and_then(Plist::as_f64), Some(1.0));
        // Times as numbers, as CMTimes, and an invalid CMTime.
        assert_eq!(seconds(Some(&Plist::Real(3.0))), Some(3.0));
        let half = Plist::dict([
            ("value", 500u64.into()),
            ("timescale", 1000u64.into()),
            ("flags", 1u64.into()),
        ]);
        assert_eq!(seconds(Some(&half)), Some(0.5));
        let invalid = Plist::dict([
            ("value", 0u64.into()),
            ("timescale", 0u64.into()),
            ("flags", 0u64.into()),
        ]);
        assert_eq!(seconds(Some(&invalid)), None);
        assert_eq!(
            device_id(&Plist::Dict(vec![]), "airplay:a28cc9004060"),
            "A2:8C:C9:00:40:60"
        );
    }

    /// A server answering every request with `body`, telling each request's head it got.
    async fn server(body: Vec<u8>) -> (u16, mpsc::UnboundedReceiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut c, _)) = l.accept().await {
                let (tx, body) = (tx.clone(), body.clone());
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut b = [0u8; 4096];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        let Ok(n) = c.read(&mut b).await else { return };
                        if n == 0 {
                            return;
                        }
                        head.extend_from_slice(&b[..n]);
                    }
                    let _ = tx.send(String::from_utf8_lossy(&head).to_lowercase());
                    let h = "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nConnection: close\r\n\r\n";
                    let _ = c.write_all(h.as_bytes()).await;
                    let _ = c.write_all(&body).await;
                });
            }
        });
        (port, rx)
    }

    fn asked(url: &str, headers: &[(&str, &str)]) -> Plist {
        Plist::dict([
            ("type", "unhandledURL".into()),
            ("messageID", 7u64.into()),
            (
                "request",
                Plist::dict([
                    ("FCUP_Response_URL", url.into()),
                    ("FCUP_Response_RequestID", 3u64.into()),
                    (
                        "FCUP_Response_Headers",
                        Plist::Dict(
                            headers
                                .iter()
                                .map(|(k, v)| (k.to_string(), Plist::from(*v)))
                                .collect(),
                        ),
                    ),
                ]),
            ),
        ])
    }

    fn got(answer: &Plist) -> (u64, usize) {
        let r = answer.get("response").unwrap();
        (
            r.get("FCUP_Response_StatusCode")
                .and_then(Plist::as_u64)
                .unwrap(),
            r.get("FCUP_Response_Data")
                .and_then(Plist::as_data)
                .unwrap()
                .len(),
        )
    }

    #[tokio::test]
    async fn the_tv_has_us_fetch_only_from_the_medias_places() {
        let playlist =
            b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"http://cdn.example:8080/a.m3u8\"\nseg.ts\n"
                .to_vec();
        let (media, mut heads) = server(playlist).await;
        let (other, mut other_heads) = server(b"secret".to_vec()).await;
        let http: Http = Arc::new(crate::relay::PlainHttp);
        let f = Fetchable::new(&format!("http://127.0.0.1:{media}/live/index.m3u8"));
        // Another port on this computer: not asked at all.
        let a = Player::fetch_for_it(
            asked(&format!("http://127.0.0.1:{other}/admin"), &[]),
            http.clone(),
            f.clone(),
        )
        .await;
        assert_eq!(got(&a), (403, 0));
        assert!(other_heads.try_recv().is_err());
        assert!(!f.allows("file:///etc/passwd"));
        // The media's own place: fetched, with a media fetch's headers only.
        let a = Player::fetch_for_it(
            asked(
                &format!("http://127.0.0.1:{media}/live/seg.ts"),
                &[
                    ("Range", "bytes=0-99"),
                    ("Cookie", "sid=1"),
                    ("Authorization", "Basic eA=="),
                ],
            ),
            http.clone(),
            f.clone(),
        )
        .await;
        assert_eq!(got(&a).0, 200);
        let head = heads.recv().await.unwrap();
        assert!(head.contains("range: bytes=0-99"), "{head}");
        assert!(
            !head.contains("cookie") && !head.contains("authorization"),
            "{head}"
        );
        // The playlist named another place: that one is fetchable now.
        assert!(f.allows("http://cdn.example:8080/b/seg1.ts"));
        assert!(!f.allows("http://cdn.example:8081/b/seg1.ts"));
    }

    #[tokio::test]
    async fn a_fetch_for_the_tv_stops_at_8_mb() {
        let (media, _heads) = server(vec![b'x'; FETCH_MAX + 1]).await;
        let url = format!("http://127.0.0.1:{media}/big");
        let a = Player::fetch_for_it(
            asked(&url, &[]),
            Arc::new(crate::relay::PlainHttp),
            Fetchable::new(&url),
        )
        .await;
        assert_eq!(got(&a), (502, 0));
    }
}
