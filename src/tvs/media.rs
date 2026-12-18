//! Files, links and photos played by a TV without Luch, for the tray, the command line and the browser extension:
//! luchd's `cast_to_tv` and its `Tvs` sessions (main.rs, tv/mod.rs). The same message a Luch receiver would get
//! (`cast::message` for this PC's files, `browser::media_message` for a page's link) becomes what the TV's own way
//! plays (`Media`, or an `Album` of pictures), served from this PC where it has to be: the files by a
//! `cast::FileServer`, a link the TV cannot fetch itself by a `relay::Relay`, each to that TV only and gone with the
//! session. One session per row; a new one leaves the TV to it.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::{json, Value};

use super::{album, castv2, dlna, Ask, Control, Device, Media, Session};
use crate::{cast::FileServer, relay};

/// What to play: this PC's files, or a Luch `media` message of a page's link (`browser::media_message`) with how
/// this PC fetches it when the TV cannot (`via: sender` or `browser`; None: the TV fetches it itself).
pub enum What {
    Files(Vec<PathBuf>),
    Link {
        msg: Value,
        fetch: Option<Arc<dyn relay::Fetch>>,
    },
}

/// A document's pages as pictures (PNG), made by the system (Windows.Data.Pdf: win/pdf.rs).
pub trait Pages: Send + Sync {
    fn count(&self) -> usize;
    /// Page `n` (from 0) `width` pixels wide, as a PNG.
    fn picture(&self, n: usize, width: u32) -> Result<Vec<u8>, String>;
}

/// Opens a PDF's pages.
pub type PagesOf = Arc<dyn Fn(&Path) -> Result<Arc<dyn Pages>, String> + Send + Sync>;

/// How wide a slide is made for a TV: 1080p's width.
pub const SLIDE_WIDTH: u32 = 1920;

/// A presentation's pictures, written as they are about to be shown (the one asked and the next) into a folder of
/// their own, served from there; the folder goes with the session.
struct Deck {
    pages: Arc<dyn Pages>,
    dir: PathBuf,
    /// One picture made at a time (as luchd's `Slides`): the next page made ahead and the same page asked for meanwhile
    /// would write one `.part` and the second rename would find it gone.
    busy: std::sync::Mutex<()>,
}

impl Deck {
    fn path(&self, n: usize) -> PathBuf {
        self.dir.join(format!("slide-{}.png", n + 1))
    }

    /// Page `n` made if it is not yet.
    fn make(&self, n: usize) -> Result<(), String> {
        let path = self.path(n);
        if n >= self.pages.count() || path.exists() {
            return Ok(());
        }
        let _one = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        if path.exists() {
            return Ok(());
        }
        let png = self.pages.picture(n, SLIDE_WIDTH)?;
        let tmp = path.with_extension("part");
        std::fs::write(&tmp, png).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
    }

    /// Page `n` made now, the next one after it in the background.
    async fn ready(self: Arc<Self>, n: usize) -> Result<(), String> {
        let d = self.clone();
        tokio::task::spawn_blocking(move || d.make(n))
            .await
            .map_err(|e| e.to_string())??;
        tokio::task::spawn_blocking(move || {
            let _ = self.make(n + 1);
        });
        Ok(())
    }
}

impl Drop for Deck {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Where the TV fetches from on this PC; kept as long as its session (a relay stops serving when dropped).
enum Serves {
    Files(FileServer),
    /// A presentation's pictures, and the server of them.
    Slides(FileServer, Arc<Deck>),
    /// A link passed on: the relay, the link as asked (before its links were made ours), how it is fetched, and
    /// its conversion when the TV cannot play it as it is.
    Relay(
        #[allow(dead_code)] relay::Relay,
        Value,
        Arc<dyn relay::Fetch>,
        Option<crate::cast::LinkConv>,
    ),
    Nothing,
}

impl Serves {
    /// The server of what was made for the TV (a conversion's playlist and pieces).
    fn made(&self) -> Option<&FileServer> {
        match self {
            Serves::Files(s) => Some(s),
            Serves::Relay(.., Some(c)) => Some(&c.server),
            _ => None,
        }
    }
}

struct Playing {
    session: Session,
    _serves: Arc<Serves>,
}

impl Playing {
    /// Its conversion no longer served, at once: not when the session says stopped (one that never does would keep
    /// it, its pieces in memory, served).
    fn end_made(&self) {
        if let Some(srv) = self._serves.made() {
            srv.end_made();
        }
    }
}

/// The sessions of the TVs without Luch, by row (the id the caller names the TV by), on a runtime of their own.
pub struct Player {
    rt: tokio::runtime::Runtime,
    sessions: Arc<Mutex<HashMap<String, Playing>>>,
    /// How this PC fetches a link that needs the page's headers (WinHTTP on Windows).
    fetch: Arc<dyn relay::Fetch>,
    /// Who we are to AirPlay devices and where their pairings are kept; None: AirPlay is not tried.
    airplay: Option<AirPlayUs>,
    /// How a PDF's pages become pictures; None: a PDF is refused.
    pages: Option<PagesOf>,
    /// The Google Cast way to the same TV as an AirPlay device, to wake it (`castv2::wake`) for AirPlay pictures.
    cast_way: Option<CastWay>,
}

/// The Google Cast way to the TV an AirPlay device is on, if it has one.
pub type CastWay = Arc<dyn Fn(&Device) -> Option<Device> + Send + Sync>;

/// The Google Cast way among `devices` to the TV `d` is on.
pub fn cast_way_in(devices: &[Device], d: &Device) -> Option<Device> {
    devices
        .iter()
        .find(|c| c.control == super::Control::Cast && c.address == d.address)
        .cloned()
}

#[derive(Clone)]
struct AirPlayUs {
    dir: PathBuf,
    sender_id: String,
    host: String,
}

/// How long a caller waits for a TV to answer a command.
const ANSWER: Duration = Duration::from_secs(12);

impl Player {
    /// Links that need the page's headers are fetched here with plain HTTP: `with_fetch` names another way.
    pub fn new() -> Result<Player, String> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("luch-tv-media")
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Player {
            rt,
            sessions: Arc::default(),
            fetch: Arc::new(relay::PlainHttp),
            airplay: None,
            pages: None,
            cast_way: None,
        })
    }

    /// AirPlay pictures woken through the same TV's Google Cast way (`ways` finds it): an XGIMI under its
    /// screensaver ends them at once.
    pub fn with_cast_way(mut self, ways: CastWay) -> Player {
        self.cast_way = Some(ways);
        self
    }

    /// PDFs too, as pictures of their pages made by `pages`.
    pub fn with_pages(mut self, pages: PagesOf) -> Player {
        self.pages = Some(pages);
        self
    }

    /// AirPlay devices too: their pairings (airplay.json in `dir`, made when their screen or sound was first
    /// played), this PC's sender id and name as they know it.
    pub fn with_airplay(mut self, dir: PathBuf, sender_id: String, host: String) -> Player {
        self.airplay = Some(AirPlayUs {
            dir,
            sender_id,
            host,
        });
        self
    }

    pub fn with_fetch(mut self, fetch: Arc<dyn relay::Fetch>) -> Player {
        self.fetch = fetch;
        self
    }

    /// Plays `what` on `d` for `row`, in place of what played there for us; returns what it is ("media" or "photo")
    /// once the TV has taken it. Every state comes to `tell` (Luch's `media_state`), the last a `stopped` one.
    /// `interval`: several photos turn by themselves every so many seconds.
    pub fn start(
        &self,
        row: &str,
        d: &Device,
        what: What,
        interval: Option<f64>,
        tell: Arc<dyn Fn(Value) + Send + Sync>,
    ) -> Result<String, String> {
        self.start_at(row, d, what, interval, &json!({}), tell)
    }

    /// `start`, with `extra` put into a video's or a sound's message: a moved show's `start` and `paused`
    /// (handover.rs).
    pub fn start_at(
        &self,
        row: &str,
        d: &Device,
        what: What,
        interval: Option<f64>,
        extra: &Value,
        tell: Arc<dyn Fn(Value) + Send + Sync>,
    ) -> Result<String, String> {
        if matches!(d.control, Control::Mice | Control::WifiDirect { .. }) {
            return Err(format!(
                "{} is a Miracast sink: it shows a mirrored screen, not files or links",
                d.name
            ));
        }
        let tv = match d.address {
            IpAddr::V4(a) => a,
            IpAddr::V6(_) => {
                return Err(format!("{}: files and links go to an IPv4 TV only", d.name))
            }
        };
        let me = match super::local_of(d).or_else(|| super::local_for(d.address).ok()) {
            Some(IpAddr::V4(a)) => a,
            _ => return Err(format!("{}: no way to it from this PC", d.name)),
        };
        let file = match &what {
            What::Files(f) => crate::cast::media_file(f),
            What::Link { .. } => None,
        };
        let (mut msg, mut serves) = message(what, me, tv, &self.fetch, self.pages.as_ref())?;
        if let (Some(m), Some(x)) = (msg.as_object_mut(), extra.as_object()) {
            if m.get("t").and_then(Value::as_str) == Some("media") {
                m.extend(x.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
        }
        // What can fail cheaply fails before a conversion is begun: the message, an AirPlay TV with no way here.
        Media::from_message(&msg)?;
        if matches!(d.control, Control::AirPlay(_)) && self.airplay.is_none() {
            return Err(format!(
                "{}: AirPlay plays no files or links from here",
                d.name
            ));
        }
        // A local file the TV cannot play as it is goes converted, planned from what such a TV plays (PROTOCOL.md 4b,
        // "Cast, AirPlay and DLNA TVs"); its job goes with the session's file server.
        let mut converted = false;
        let orig = msg.clone();
        if let (Some(f), Serves::Files(srv), Some(w)) = (&file, &serves, welcome_of(d)) {
            if msg["t"] == "media" {
                let began = std::time::Instant::now();
                if let Some(c) = crate::cast::converted(&msg, f, &w, None, srv) {
                    (msg, converted) = (c, true);
                    // A moved show's start (only a move gives one in `extra`) moves on by the conversion's time.
                    if !extra["start"].is_null() {
                        crate::cast::started_later(&mut msg, began.elapsed());
                    }
                }
            }
        }
        // So does a link passed on through this PC, read by the converter as the relay fetches it.
        if let (Serves::Relay(_, asked, fetch, conv), Some(w)) = (&mut serves, welcome_of(d)) {
            if msg["t"] == "media" {
                let began = std::time::Instant::now();
                if let Some((c, lc)) =
                    crate::cast::link_converted(asked, &msg, fetch, (me, 0).into(), tv.into(), &w)
                {
                    (msg, converted, *conv) = (c, true, Some(lc));
                    if !extra["start"].is_null() {
                        crate::cast::started_later(&mut msg, began.elapsed());
                    }
                }
            }
        }
        let deck = match &serves {
            Serves::Slides(_, deck) => Some(deck.clone()),
            _ => None,
        };
        // The first slide made before the TV asks for it (a broken PDF is said now).
        if let Some(deck) = &deck {
            let at = msg["index"].as_u64().unwrap_or(0) as usize;
            self.rt.block_on(deck.clone().ready(at))?;
        }
        let kind = msg["t"].as_str().unwrap_or("").to_string();
        let mut m = Media::from_message(&msg)?;
        m.fmp4 = converted;
        // A DLNA TV is told the playlist under the name its sink gave HLS (x-mpegurl or Apple's).
        if let (true, Control::Dlna { sink, .. }) = (converted, &d.control) {
            let video = match &file {
                Some(f) => !crate::cast::mime(f).starts_with("audio/"),
                None => !orig["src"][0]["mime"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("audio/"),
            };
            if let Some(name) = hls_name(sink, video) {
                // Served under the name it is told, which some TVs compare.
                if let Some(srv) = serves.made() {
                    srv.set_mime(&m.url, &name);
                }
                m.mime = name;
            }
        }
        if let Serves::Files(srv) = &serves {
            match d.control {
                Control::Dlna { .. } => dlna::prepare(srv, &m),
                Control::Cast => castv2::prepare(srv, &mut m),
                _ => {}
            }
        } else if d.control == Control::Cast {
            // A Chromecast's page reads WebVTT only.
            m.subs
                .retain(|s| s.mime.contains("vtt") || s.url.to_ascii_lowercase().contains(".vtt"));
        }
        // A DLNA TV that refuses the converted playlist (a SOAP error for SetAVTransportURI or Play) gets the file as
        // it is, once (PROTOCOL.md 4b): told ready, its links shared now.
        let as_it_is = match (&serves, &d.control) {
            (Serves::Files(srv), Control::Dlna { .. }) if converted => {
                let mut o = Media::from_message(&orig)?;
                dlna::prepare(srv, &o);
                o.fmp4 = false;
                Some(o)
            }
            (Serves::Relay(..), Control::Dlna { .. }) if converted => {
                let mut o = Media::from_message(&orig)?;
                o.fmp4 = false;
                Some(o)
            }
            _ => None,
        };
        let mut album = album::from_message(&msg)
            .ok()
            .filter(|a| a.items.len() > 1 || interval.is_some());
        if let (Some(a), Some(deck)) = (&mut album, &deck) {
            let deck = deck.clone();
            a.prepare = Some(Arc::new(move |n| Box::pin(deck.clone().ready(n))));
        }
        // Which way, to what, with what, as every sender logs it (no names, no links): a black screen on the TV is
        // otherwise a silent log.
        eprintln!(
            "[luch-win] show: {kind} x{} to {} ({}), {}",
            msg["items"].as_array().map_or(1, |a| a.len().max(1)),
            d.kind.as_str(),
            d.model,
            if converted { "converted" } else { "as it is" }
        );
        let d2 = d.clone();
        let serves = Arc::new(serves);
        let airplay = match &d.control {
            Control::AirPlay(info) => {
                let us = self.airplay.clone().ok_or_else(|| {
                    format!("{}: AirPlay plays no files or links from here", d.name)
                })?;
                // Photos: their bytes, read here (`PUT /photo`, or mirrored as stills).
                let urls: Vec<String> = msg["items"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|i| i["url"].as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let photos = (kind == "photo").then(|| Photos {
                    load: loader(
                        serves.clone(),
                        self.fetch.clone(),
                        urls.clone(),
                        deck.clone(),
                    ),
                    count: urls.len().max(1),
                    index: msg["index"].as_u64().unwrap_or(0) as usize,
                    // Several, or a device of the old way (no `/photo` by its pairing): mirrored as stills.
                    stills: album.is_some() || info.old_way(),
                });
                let cast = self.cast_way.as_ref().and_then(|f| f(d));
                Some((info.clone(), us, photos, self.fetch.clone(), cast))
            }
            _ => None,
        };
        let serves2 = serves.clone();
        let (session, states) = self.rt.block_on(async move {
            let (s, st) = match (album, airplay) {
                (_, Some((info, us, photos, http, cast))) => {
                    airplay_play(&d2, &info, &us, m, photos, http, cast).await?
                }
                (Some(a), None) => super::show_photos(&d2, a).await?,
                (None, None) => match (super::play(&d2, m).await, as_it_is) {
                    (Err(e), Some(o)) => {
                        eprintln!(
                            "[luch-win] {}: the converted playlist refused ({e}): the file as it is",
                            d2.name
                        );
                        if let Some(srv) = serves2.made() {
                            srv.end_made();
                        }
                        super::play(&d2, o).await?
                    }
                    (r, _) => r?,
                },
            };
            Ok::<_, String>(match interval {
                Some(secs) if kind == "photo" => {
                    album::slideshow(s, st, Duration::from_secs_f64(secs.max(0.0)))
                }
                _ => (s, st),
            })
        })?;
        let old = self.sessions.lock().unwrap().insert(
            row.to_string(),
            Playing {
                session: session.clone(),
                _serves: serves.clone(),
            },
        );
        if let Some(old) = old {
            // Another conversion of this row's ended with it (its own server's: this one's is new).
            old.end_made();
            let _ = self.rt.block_on(async {
                tokio::time::timeout(ANSWER, old.session.ask(Ask::Leave)).await
            });
        }
        // Its states go out as they come; once it stops, its files are no longer served.
        let (sessions, row) = (self.sessions.clone(), row.to_string());
        self.rt.spawn(async move {
            let mut states = states;
            while let Some(v) = states.recv().await {
                let stopped = v["state"] == "stopped";
                tell(v);
                if stopped {
                    break;
                }
            }
            let mut all = sessions.lock().unwrap();
            if all.get(&row).is_some_and(|p| p.session.same(&session)) {
                all.remove(&row);
            }
            drop(serves);
        });
        Ok(if deck.is_some() {
            "doc".to_string()
        } else {
            msg["t"].as_str().unwrap_or("media").to_string()
        })
    }

    fn session(&self, row: &str) -> Option<Session> {
        let mut all = self.sessions.lock().unwrap();
        if all.get(row).is_some_and(|p| p.session.ended()) {
            all.remove(row);
        }
        all.get(row).map(|p| p.session.clone())
    }

    fn ask(&self, row: &str, a: Ask) -> Option<Result<Value, String>> {
        let s = self.session(row)?;
        Some(self.rt.block_on(s.ask(a)))
    }

    /// A `media_cmd` (without "t": `{"do":"pause"}`) to what plays on `row`; None when nothing plays there for us.
    pub fn cmd(&self, row: &str, c: Value) -> Option<Result<Value, String>> {
        self.ask(row, Ask::Cmd(c))
    }

    /// A Luch `volume` message (`level`, `step` or `muted`) to the TV of `row`; the volume after it.
    pub fn volume(&self, row: &str, v: Value) -> Option<Result<Value, String>> {
        self.ask(row, Ask::Volume(v))
    }

    /// The last state of what plays on `row`.
    pub fn state(&self, row: &str) -> Option<Value> {
        self.session(row).map(|s| s.state())
    }

    /// Ends what plays on `row` (the TV stops).
    pub fn stop(&self, row: &str) -> Option<Result<Value, String>> {
        let r = self.ask(row, Ask::Stop);
        if let Some(p) = self.sessions.lock().unwrap().remove(row) {
            p.end_made();
        }
        r
    }

    /// The rows something plays on for us now.
    pub fn playing(&self) -> Vec<String> {
        let all = self.sessions.lock().unwrap();
        let mut rows: Vec<String> = all
            .iter()
            .filter(|(_, p)| !p.session.ended())
            .map(|(r, _)| r.clone())
            .collect();
        rows.sort();
        rows
    }
}

/// What a Cast, AirPlay or DLNA TV plays, as a welcome for the conversion's plan (luch-proto's tv_welcome, as luchd
/// and the Mac take it); None for one without a screen or a Miracast sink, which take no file.
pub fn welcome_of(d: &Device) -> Option<Value> {
    let (way, sink) = match &d.control {
        Control::Cast => ("cast", &[][..]),
        // An AirPlay speaker plays sound as it comes (luchd and the Mac leave a device without a screen alone).
        Control::AirPlay(i) if i.speaker(&d.model) => return None,
        Control::AirPlay(_) => ("airplay", &[][..]),
        Control::Dlna { sink, .. } => ("dlna", &sink[..]),
        Control::CastSpeaker { .. } | Control::Mice | Control::WifiDirect { .. } => return None,
    };
    Some(luch_proto::convert::tv_welcome(way, &d.model, sink))
}

/// How a DLNA sink names HLS, among `http-get` entries: Apple's name or one of the x-mpegurl ones.
fn hls_name(sink: &[String], video: bool) -> Option<String> {
    let names: Vec<String> = sink
        .iter()
        .filter_map(|e| {
            let mut f = e.split(':');
            (f.next()? == "http-get").then_some(())?;
            f.nth(1).map(str::to_ascii_lowercase)
        })
        .filter(|m| m.ends_with("mpegurl") && (!video || !m.starts_with("audio/")))
        .collect();
    ["application/vnd.apple.mpegurl", "application/x-mpegurl"]
        .iter()
        .find_map(|want| names.iter().find(|m| m == want))
        .or(names.first())
        .cloned()
}

/// The Luch message for `what` and what serves its links to `tv` from `me`.
fn message(
    what: What,
    me: Ipv4Addr,
    tv: Ipv4Addr,
    default: &Arc<dyn relay::Fetch>,
    pages: Option<&PagesOf>,
) -> Result<(Value, Serves), String> {
    match what {
        What::Files(files) => {
            let srv = FileServer::start(me, tv).map_err(|e| format!("cannot serve files: {e}"))?;
            let msg = crate::cast::message(&files, |p, m| srv.share(p, m))?;
            if msg["t"] == "doc" {
                let pdf = files
                    .iter()
                    .find(|f| f.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")))
                    .ok_or("no PDF")?;
                let pages = pages.ok_or(
                    "a PDF goes to a TV without Luch as pictures of its pages, which this PC cannot make: \
                     show it on a Luch TV, or mirror the screen",
                )?(pdf)?;
                let count = pages.count();
                if count == 0 {
                    return Err("the PDF has no pages".into());
                }
                let dir =
                    std::env::temp_dir().join(format!("luch-slides-{}", crate::cast::token()));
                std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
                let deck = Arc::new(Deck {
                    pages,
                    dir,
                    busy: Default::default(),
                });
                let name = pdf
                    .file_stem()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let items: Vec<Value> = (0..count)
                    .map(|n| {
                        json!({"url": srv.share(&deck.path(n), "image/png"), "mime": "image/png",
                               "name": format!("{name} {}/{count}", n + 1)})
                    })
                    .collect();
                let msg = json!({"t": "photo", "items": items, "index": 0});
                return Ok((msg, Serves::Slides(srv, deck)));
            }
            Ok((msg, Serves::Files(srv)))
        }
        What::Link { msg, fetch } => {
            // Such a TV cannot send a page's headers: a link that needs them goes through this PC.
            let fetch = fetch.or_else(|| {
                msg["headers"]
                    .as_object()
                    .is_some_and(|h| !h.is_empty())
                    .then(|| default.clone())
            });
            match fetch {
                Some(f) => {
                    let r = relay::Relay::start(me, tv, f.clone())
                        .map_err(|e| format!("passing the link on: {e}"))?;
                    let relayed = relay::relayed(&msg, &r);
                    Ok((relayed, Serves::Relay(r, msg, f, None)))
                }
                None => Ok((msg, Serves::Nothing)),
            }
        }
    }
}

/// `m` on the AirPlay device `d` through its pairing (play.rs): kept from when its screen or sound was played, else
/// a transient one. One that wants its code typed is told to be paired first: that is asked where its screen is
/// shown.
async fn airplay_play(
    d: &Device,
    info: &super::airplay::Info,
    us: &AirPlayUs,
    m: Media,
    photos: Option<Photos>,
    http: Arc<dyn relay::Fetch>,
    cast: Option<Device>,
) -> Result<(Session, tokio::sync::mpsc::UnboundedReceiver<Value>), String> {
    use super::airplay::{self, play, session::Fail, still};
    let t = airplay::target(d, info, &us.sender_id, &us.host)
        .ok_or_else(|| format!("{}: no AirPlay way to it from here", d.name))?;
    let said = |f: Fail| {
        match &f {
            // It showed a code: its next try goes straight to it (airplay::showed_code).
            Fail::Code(_) => airplay::showed_code(&d.id, true),
            Fail::Password => airplay::showed_code(&d.id, false),
            _ => {}
        }
        match f {
        Fail::Code(_) | Fail::Password | Fail::Unpaired(_) => format!(
            "{} wants to be paired first: show this PC's screen or sound on it once (it asks for its code), \
             then play it again",
            d.name
        ),
        Fail::Busy(None) => format!("{} is busy with another AirPlay sender", d.name),
        f => format!("{}: {f}", d.name),
    }
    };
    // Held back while another try to the TV goes on (its code window) or it is locked out (LUCH-6K, LUCH-5J).
    let link = || async {
        let _trying = super::show::airplay_try(&d.id, &d.name)?;
        airplay::session::link(&t, &airplay::auth(&us.dir, &d.id))
            .await
            .map_err(|f| {
                if let Fail::Locked(l, _) = &f {
                    super::show::airplay_lock(&d.id, *l);
                }
                said(f)
            })
    };
    // A picture the TV ends at once (asleep, its screensaver): woken through its Cast way and linked to again.
    let again: Option<airplay::screen::Again> = cast.clone().map(|c| {
        let (t, auth, name, id) = (t.clone(), airplay::auth(&us.dir, &d.id), d.name.clone(), d.id.clone());
        Arc::new(move || {
            let (t, auth, c, name, id) = (t.clone(), auth.clone(), c.clone(), name.clone(), id.clone());
            Box::pin(async move {
                castv2::wake(&c).await?;
                eprintln!("[luch-win] {name}: the TV ended the picture at once; woke it through Cast, again");
                let _trying = super::show::airplay_try(&id, &name)?;
                airplay::session::link(&t, &auth)
                    .await
                    .map_err(|e| e.to_string())
            }) as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
        }) as airplay::screen::Again
    });
    let stills = |p: &Photos, link: airplay::session::Link| {
        let (load, count, index) = (p.load.clone(), p.count, p.index);
        let (t, again) = (t.clone(), again.clone());
        async move {
            let render = still::render().ok_or(
                "photos are mirrored as stills only where this PC decodes pictures (Windows)",
            )?;
            let coder = tokio::task::spawn_blocking(still::Coder::best)
                .await
                .map_err(|e| e.to_string())?;
            still::show(&t, link, count, index, load, render, coder, again)
                .await
                .map_err(|e| e.to_string())
        }
    };
    // Woken before the pictures start (luchd 87d891b3): a screensaver ends them at once, and a Cast status cannot
    // tell it is up.
    let wake_first = || async {
        if let Some(c) = &cast {
            if let Err(e) = castv2::wake(c).await {
                eprintln!(
                    "[luch-win] {}: could not wake it through Cast ({e}); AirPlay anyway",
                    d.name
                );
            }
        }
    };
    match photos {
        Some(p) if p.stills => {
            wake_first().await;
            stills(&p, link().await?).await
        }
        Some(p) => {
            // One photo: as it is (`PUT /photo`, a JPEG); one it cannot take that way is mirrored as a still.
            let bytes = (p.load)(p.index).await?;
            let jpeg = bytes.starts_with(&[0xff, 0xd8]).then_some(bytes);
            match play::play(&t, &d.id, link().await?, m, &http, jpeg).await {
                Err(Fail::Other(w)) if w == play::NO_PHOTO => {
                    eprintln!("[luch-win] {}: {w}: mirroring the photo", d.name);
                    wake_first().await;
                    stills(&p, link().await?).await
                }
                r => r.map_err(said),
            }
        }
        None => {
            // The old way (FairPlay) has its videos by AirPlay 1's `/play` on its `_airplay._tcp` port, unpaired.
            let link = match info.ap2.as_ref().filter(|_| info.old_way()) {
                Some(a) => airplay::session::web_link(&t, a.port).await.map_err(said)?,
                None => link().await?,
            };
            play::play(&t, &d.id, link, m, &http, None)
                .await
                .map_err(said)
        }
    }
}

/// Photos for an AirPlay device: how each is read, how many, which first, and whether they go as stills.
struct Photos {
    load: super::airplay::still::Load,
    count: usize,
    index: usize,
    stills: bool,
}

/// Reads photo `n` of `urls`: from our file server, else fetched (a page's link).
fn loader(
    serves: Arc<Serves>,
    fetch: Arc<dyn relay::Fetch>,
    urls: Vec<String>,
    deck: Option<Arc<Deck>>,
) -> super::airplay::still::Load {
    let urls = Arc::new(urls);
    Arc::new(move |n| {
        let (serves, fetch, urls, deck) =
            (serves.clone(), fetch.clone(), urls.clone(), deck.clone());
        Box::pin(async move {
            if let Some(deck) = deck {
                deck.ready(n).await?;
            }
            let url = urls.get(n).cloned().ok_or("no such photo")?;
            tokio::task::spawn_blocking(move || match &*serves {
                Serves::Files(srv) | Serves::Slides(srv, _) => {
                    srv.read(&url).map_err(|e| format!("the photo: {e}"))
                }
                _ => {
                    use std::io::Read;
                    let r = fetch
                        .get(&url, &[])
                        .map_err(|e| format!("the photo: {e}"))?;
                    let mut b = Vec::new();
                    r.body
                        .take(64 << 20)
                        .read_to_end(&mut b)
                        .map_err(|e| e.to_string())?;
                    Ok(b)
                }
            })
            .await
            .map_err(|e| e.to_string())?
        })
    })
}

/// The rows of the TVs without Luch among `devices` (those at a Luch receiver's address in `luch` are that
/// receiver's), each a list of its ways, best first.
/// The TVs without Luch, then the other ways of those with Luch (the tray has them in their submenus).
fn rows_of(devices: &[Device], luch: &[IpAddr]) -> Vec<Vec<Device>> {
    // One row per TV: two Luch receivers at one address (the app and a test build of it) are the same TV.
    let mut at: Vec<IpAddr> = Vec::new();
    for a in luch {
        if !at.contains(a) {
            at.push(*a);
        }
    }
    let (with_luch, mut rows) = super::rows(&at, devices);
    rows.extend(with_luch.into_iter().filter(|r| !r.is_empty()));
    rows
}

/// The row `tv` names (its name or that of any of its ways, any of their ids, or its address; names without regard
/// to case) and the device
/// its links go to: the way `way` when given, else its best for links (`RANKING`). Returns the row's id with it.
pub fn pick(
    devices: &[Device],
    luch: &[IpAddr],
    tv: &str,
    way: Option<super::Kind>,
) -> Result<(String, Device), String> {
    let rows = rows_of(devices, luch);
    let row = rows
        .iter()
        .find(|r| r.iter().any(|d| d.id == tv))
        .or_else(|| rows.iter().find(|r| r[0].address.to_string() == tv))
        .or_else(|| rows.iter().find(|r| r[0].name.eq_ignore_ascii_case(tv)))
        // A TV says another name on each of its ways (LUCH-AC: "创维电视H5F" over one, "创维电视H5F Pro_8EA" over
        // the row's best): the name of any of them is the TV's.
        .or_else(|| {
            rows.iter()
                .find(|r| r.iter().any(|d| d.name.eq_ignore_ascii_case(tv)))
        })
        .ok_or_else(|| {
            let names: Vec<&str> = rows.iter().map(|r| r[0].name.as_str()).collect();
            if names.is_empty() {
                format!("no TV {tv} here, and no TV without Luch found on this network")
            } else {
                format!("no TV {tv} here; found: {}", names.join(", "))
            }
        })?;
    let g = super::Group {
        ways: row.iter().map(super::Entry::from).collect(),
    };
    let chosen = match way {
        Some(k) => g
            .ways
            .iter()
            .find(|w| w.kind == k)
            .ok_or_else(|| format!("{} cannot be reached over {}", row[0].name, k.as_str()))?,
        None => super::best_for(&g, "media").ok_or_else(|| {
            if row.iter().all(|d| d.kind == super::Kind::Miracast) {
                format!(
                    "{} is a Miracast sink: it shows a mirrored screen, not files or links",
                    row[0].name
                )
            } else {
                format!("{} plays no files or links from here", row[0].name)
            }
        })?,
    };
    let d = row
        .iter()
        .find(|d| d.id == chosen.id)
        .cloned()
        .ok_or("the TV went away")?;
    Ok((row[0].id.clone(), d))
}

/// One line per row: its name, address, id, its ways and what it does from here, tab-separated.
pub fn listing(devices: &[Device], luch: &[IpAddr]) -> Vec<String> {
    rows_of(devices, luch)
        .iter()
        .map(|row| {
            let g = super::Group {
                ways: row.iter().map(super::Entry::from).collect(),
            };
            let ways: Vec<&str> = luch
                .contains(&row[0].address)
                .then_some("luch")
                .into_iter()
                .chain(row.iter().map(|d| d.kind.as_str()))
                .collect();
            // A screen that only DLNA shows comes seconds late: said where it is offered.
            let slow = super::best_for(&g, "mirror").is_some_and(|w| w.kind == super::Kind::Dlna);
            let can: Vec<&str> = super::can(&g)
                .into_iter()
                .map(|c| {
                    if c == "mirror" && slow {
                        "mirror(slow)"
                    } else {
                        c
                    }
                })
                .collect();
            format!(
                "{}\t{}\t{}\t{}\t{}",
                row[0].name,
                row[0].address,
                row[0].id,
                ways.join(", "),
                can.join(" ")
            )
        })
        .collect()
}

/// What `items` from the command line are: this PC's files, or one link (fetched by the TV itself).
pub fn what(items: &[String]) -> Result<What, String> {
    let links = items
        .iter()
        .filter(|i| i.starts_with("http://") || i.starts_with("https://"))
        .count();
    match links {
        0 => Ok(What::Files(items.iter().map(PathBuf::from).collect())),
        1 if items.len() == 1 => Ok(What::Link {
            msg: crate::browser::media_message(&items[0], &Value::Null)?,
            fetch: None,
        }),
        _ => Err("one link at a time, or files: not both".into()),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::{Ipv4Addr, TcpListener},
        path::PathBuf,
        sync::{mpsc, Arc},
        time::Duration,
    };

    use serde_json::{json, Value};

    use super::*;
    use crate::tvs::{fake_cast::FakeCast, fake_dlna::FakeRenderer, mdns, ssdp, txt_map};

    fn fakes() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
    }

    fn temp(name: &str, data: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("luch-media-{}", crate::cast::token()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, data).unwrap();
        p
    }

    /// The states told, as they come.
    fn heard() -> (Arc<dyn Fn(Value) + Send + Sync>, mpsc::Receiver<Value>) {
        let (tx, rx) = mpsc::channel();
        let tx = std::sync::Mutex::new(tx);
        (
            Arc::new(move |v| {
                let _ = tx.lock().unwrap().send(v);
            }),
            rx,
        )
    }

    fn until(rx: &mpsc::Receiver<Value>, want: impl Fn(&Value) -> bool) -> Value {
        let mut seen = Vec::new();
        loop {
            match rx.recv_timeout(Duration::from_secs(15)) {
                Ok(v) if want(&v) => return v,
                Ok(v) => seen.push(v),
                Err(_) => panic!("no such state; told instead: {seen:?}"),
            }
        }
    }

    fn dlna(rt: &tokio::runtime::Runtime, dur: f64) -> (FakeRenderer, crate::tvs::Device) {
        rt.block_on(async {
            let fake = FakeRenderer::start(dur).await;
            let d = ssdp::describe(&fake.location, None).await.unwrap().unwrap();
            (fake, d)
        })
    }

    #[test]
    fn a_file_plays_on_a_dlna_tv_and_obeys_until_stopped() {
        let rt = fakes();
        let (fake, d) = dlna(&rt, 600.0);
        let p = Player::new().unwrap();
        let (tell, states) = heard();
        let kind = p
            .start(
                "dlna:row",
                &d,
                What::Files(vec![temp("Film.mp4", &[3u8; 4000])]),
                None,
                tell,
            )
            .unwrap();
        assert_eq!(kind, "media");
        until(&states, |v| v["state"] == "playing");
        assert!(fake.av.lock().unwrap().uri.ends_with("/Film.mp4"));
        assert_eq!(fake.av.lock().unwrap().fetches[0].status, 206);
        assert_eq!(p.playing(), ["dlna:row"]);
        p.cmd("dlna:row", json!({"do": "pause"})).unwrap().unwrap();
        until(&states, |v| v["state"] == "paused");
        assert_eq!(p.state("dlna:row").unwrap()["state"], "paused");
        assert_eq!(
            p.volume("dlna:row", json!({"t": "volume", "level": 30}))
                .unwrap()
                .unwrap(),
            json!({"level": 30, "muted": false})
        );
        p.stop("dlna:row").unwrap().unwrap();
        assert_eq!(
            until(&states, |v| v["state"] == "stopped")["reason"],
            "sender"
        );
        assert!(p.playing().is_empty());
        assert!(
            p.cmd("dlna:row", json!({"do": "play"})).is_none(),
            "nothing plays there now"
        );
    }

    /// What a TV without Luch plays, for the conversion's plan (PROTOCOL.md 4b): a Cast TV by its model, a DLNA one
    /// by its sink; a speaker or a Miracast sink takes no file.
    #[test]
    fn a_tv_without_luch_is_planned_for_by_its_kind_and_model() {
        let dev = |control: Control, model: &str| crate::tvs::Device {
            id: "x".into(),
            kind: crate::tvs::Kind::Cast,
            name: "Living room TV".into(),
            model: model.into(),
            address: "192.168.1.30".parse().unwrap(),
            port: 8009,
            local: None,
            control,
        };
        let w = welcome_of(&dev(Control::Cast, "Chromecast Ultra")).unwrap();
        assert_eq!(w["hw"]["play"]["video"]["video/hevc"]["max"], "3840x2160");
        let w = welcome_of(&dev(Control::Cast, "Chromecast HD")).unwrap();
        assert_eq!(w["hw"]["play"]["video"]["video/hevc"]["max"], "1920x1080");
        let dlna = Control::Dlna {
            av_transport: String::new(),
            av_type: String::new(),
            rendering: None,
            sink: vec!["http-get:*:video/mp4:*".into()],
        };
        assert_eq!(
            welcome_of(&dev(dlna, "")).unwrap()["media_types"],
            json!(["video/mp4"])
        );
        assert!(welcome_of(&dev(Control::Mice, "")).is_none());
        assert!(welcome_of(&dev(Control::CastSpeaker { group: false }, "")).is_none());
    }

    /// A DLNA TV is told a converted playlist under its own name for HLS.
    #[test]
    fn a_dlna_tv_names_hls_its_own_way() {
        let sink = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            hls_name(
                &sink(&[
                    "http-get:*:video/mp4:*",
                    "http-get:*:application/x-mpegURL:*"
                ]),
                true
            )
            .as_deref(),
            Some("application/x-mpegurl")
        );
        assert_eq!(
            hls_name(&sink(&["http-get:*:application/vnd.apple.mpegurl:*"]), true).as_deref(),
            Some("application/vnd.apple.mpegurl")
        );
        assert_eq!(
            hls_name(&sink(&["rtsp-rtp-udp:*:application/x-mpegurl:*"]), true),
            None
        );
        // An audio/ name listed first is passed over for a video (a TV would take it for music), kept for sound.
        let both = sink(&[
            "http-get:*:audio/x-mpegurl:*",
            "http-get:*:application/x-mpegurl:*",
        ]);
        assert_eq!(
            hls_name(&both, true).as_deref(),
            Some("application/x-mpegurl")
        );
        assert_eq!(hls_name(&sink(&["http-get:*:audio/mpegurl:*"]), true), None);
        assert_eq!(
            hls_name(&sink(&["http-get:*:audio/mpegurl:*"]), false).as_deref(),
            Some("audio/mpegurl")
        );
    }

    /// A DLNA TV that lists HLS but refuses the converted playlist gets the file as it is, once (PROTOCOL.md 4b). Only
    /// the Windows build converts: elsewhere the file goes as it is at once.
    #[test]
    fn a_dlna_tv_that_refuses_the_playlist_gets_the_file_as_it_is() {
        let rt = fakes();
        let fake = rt.block_on(FakeRenderer::start(30.0));
        {
            let mut av = fake.av.lock().unwrap();
            av.sink = vec![
                "http-get:*:video/mp4:*".into(),
                "http-get:*:application/x-mpegurl:*".into(),
            ];
            av.refuse = vec!["application/x-mpegurl".into()];
        }
        let d = rt
            .block_on(ssdp::describe(&fake.location, None))
            .unwrap()
            .unwrap();
        let film = temp("Film.mkv", include_bytes!("../../tests/media/clip-dts.mkv"));
        let p = Player::new().unwrap();
        let (tell, states) = heard();
        p.start("dlna:row", &d, What::Files(vec![film]), None, tell)
            .unwrap();
        until(&states, |v| v["state"] == "playing");
        assert!(fake.av.lock().unwrap().uri.ends_with("/Film.mkv"));
        let sets = fake
            .actions()
            .iter()
            .filter(|a| *a == "SetAVTransportURI")
            .count();
        assert_eq!(
            sets,
            if cfg!(windows) { 2 } else { 1 },
            "{:?}",
            fake.actions()
        );
        p.stop("dlna:row");
    }

    /// A film a Cast TV cannot play as it is (DTS sound) goes converted, as fMP4 pieces of a playlist served here;
    /// one it plays goes as it is. Only the Windows build has the converter: elsewhere both go as they are.
    #[test]
    fn a_cast_tv_gets_a_film_it_cannot_play_converted() {
        let rt = fakes();
        let fake = rt.block_on(FakeCast::start(30.0));
        let d = mdns::device(
            "127.0.0.1",
            fake.port,
            &txt_map(&[
                b"id=abc".to_vec(),
                b"fn=Den".to_vec(),
                b"md=Chromecast".to_vec(),
                b"ca=4101".to_vec(),
            ]),
        )
        .unwrap();
        let film = temp("Film.mkv", include_bytes!("../../tests/media/clip-dts.mkv"));
        let p = Player::new().unwrap();
        let (tell, states) = heard();
        p.start("cast:abc", &d, What::Files(vec![film]), None, tell)
            .unwrap();
        until(&states, |v| v["state"] == "playing");
        let url = fake.tv.lock().unwrap().loads[0].clone();
        if cfg!(windows) {
            assert!(
                url.ends_with("/master.m3u8"),
                "by its master playlist: {url}"
            );
        } else {
            assert!(url.ends_with("/Film.mkv"), "{url}");
        }
        p.stop("cast:abc").unwrap().unwrap();
    }

    #[test]
    fn photos_are_an_album_and_a_slideshow_turns_them() {
        let rt = fakes();
        let fake = rt.block_on(FakeCast::start(30.0));
        let d = mdns::device(
            "127.0.0.1",
            fake.port,
            &txt_map(&[b"id=abc".to_vec(), b"fn=Den".to_vec(), b"ca=4101".to_vec()]),
        )
        .unwrap();
        let photos: Vec<PathBuf> = (0..3)
            .map(|i| temp(&format!("{i}.jpg"), &[0xff, 0xd8, i]))
            .collect();
        let p = Player::new().unwrap();
        let (tell, states) = heard();
        let kind = p
            .start("cast:abc", &d, What::Files(photos), Some(2.0), tell)
            .unwrap();
        assert_eq!(kind, "photo");
        let v = until(&states, |v| v["state"] == "playing");
        assert_eq!(
            (v["photos"].as_u64(), v["interval"].as_f64()),
            (Some(3), Some(2.0))
        );
        until(&states, |v| v["photo_index"] == 1);
        p.cmd("cast:abc", json!({"do": "pause"})).unwrap().unwrap();
        until(&states, |v| v["state"] == "paused");
        p.stop("cast:abc").unwrap().unwrap();
        until(&states, |v| v["state"] == "stopped");
        assert_eq!(fake.tv.lock().unwrap().loads.len(), 2);
    }

    /// A link only this PC can fetch (`via: sender`): the TV is given one of ours, the origin is asked with the
    /// page's headers.
    #[test]
    fn a_link_passed_on_through_this_pc() {
        let origin = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let at = origin.local_addr().unwrap();
        // Every request answered: the converter's (it reads the link to see whether the TV plays it) and the TV's.
        let (said, asked) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while let Ok((mut s, _)) = origin.accept() {
                let mut got = vec![0u8; 4096];
                let n = s.read(&mut got).unwrap_or(0);
                let _ = s.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\nContent-Range: bytes 0-3/4\r\n\r\nftyp");
                let _ = said.send(String::from_utf8_lossy(&got[..n]).into_owned());
            }
        });
        let rt = fakes();
        let (fake, d) = dlna(&rt, 600.0);
        let url = format!("http://{at}/v/clip.mp4");
        let msg = crate::browser::media_message(
            &url,
            &json!({"title": "Clip", "via": "sender", "headers": {"Referer": "https://site.example/"}}),
        )
        .unwrap();
        let p = Player::new().unwrap();
        let (tell, states) = heard();
        let what = What::Link {
            msg,
            fetch: Some(Arc::new(crate::relay::PlainHttp)),
        };
        assert_eq!(p.start("dlna:row", &d, what, None, tell).unwrap(), "media");
        until(&states, |v| v["state"] == "playing");
        let uri = fake.av.lock().unwrap().uri.clone();
        assert!(
            uri.starts_with("http://127.0.0.1:") && uri.ends_with("/clip.mp4") && uri != url,
            "{uri}"
        );
        let req = asked
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(req.starts_with("GET /v/clip.mp4 "), "{req}");
        assert!(req.contains("Referer: https://site.example/"), "{req}");
        p.stop("dlna:row");
    }

    #[test]
    fn a_new_show_leaves_the_tv_to_it_and_what_cannot_play_is_said() {
        let rt = fakes();
        let (_fake, d) = dlna(&rt, 600.0);
        let p = Player::new().unwrap();
        let (tell, first) = heard();
        let file = || What::Files(vec![temp("a.mp4", &[1u8; 100])]);
        p.start("dlna:row", &d, file(), None, tell).unwrap();
        until(&first, |v| v["state"] == "playing");
        let (tell, second) = heard();
        p.start("dlna:row", &d, file(), None, tell).unwrap();
        assert_eq!(
            until(&first, |v| v["state"] == "stopped")["reason"],
            "replaced"
        );
        until(&second, |v| v["state"] == "playing");
        p.stop("dlna:row");
        let none = |_| {};
        let e = p
            .start(
                "dlna:row",
                &d,
                What::Files(vec![temp("deck.pdf", b"%PDF")]),
                None,
                Arc::new(none),
            )
            .unwrap_err();
        assert!(e.contains("PDF"), "{e}");
        let yt = crate::browser::media_message("https://youtu.be/dQw4w9WgXcQ", &json!({})).unwrap();
        let e = p
            .start(
                "dlna:row",
                &d,
                What::Link {
                    msg: yt,
                    fetch: None,
                },
                None,
                Arc::new(none),
            )
            .unwrap_err();
        assert!(e.contains("YouTube"), "{e}");
        let mut sink = d.clone();
        sink.control = crate::tvs::Control::Mice;
        let e = p
            .start("x", &sink, file(), None, Arc::new(none))
            .unwrap_err();
        assert!(e.contains("Miracast"), "{e}");
    }

    fn device(kind: crate::tvs::Kind, id: &str, name: &str, address: &str) -> crate::tvs::Device {
        let control = match kind {
            crate::tvs::Kind::Dlna => crate::tvs::Control::Dlna {
                av_transport: String::new(),
                av_type: String::new(),
                rendering: None,
                sink: Vec::new(),
            },
            crate::tvs::Kind::Miracast => crate::tvs::Control::Mice,
            _ => crate::tvs::Control::Cast,
        };
        crate::tvs::Device {
            id: id.into(),
            kind,
            name: name.into(),
            model: String::new(),
            address: address.parse().unwrap(),
            port: 1,
            local: None,
            control,
        }
    }

    /// The command line's `play TV`: a row by its name, its id or its address, the way its best for links unless
    /// named; `tvs` lists each row with its ways.
    #[test]
    fn a_row_is_picked_by_name_id_or_address_and_listed() {
        use crate::tvs::Kind;
        let all = [
            device(Kind::Dlna, "dlna:1", "Den", "192.0.2.5"),
            device(Kind::Cast, "cast:2", "Den", "192.0.2.5"),
            device(Kind::Miracast, "miracast:3", "Hall", "192.0.2.6"),
            device(Kind::Dlna, "dlna:4", "Office", "192.0.2.7"),
        ];
        let (row, d) = pick(&all, &[], "den", None).unwrap();
        assert_eq!(
            (row.as_str(), d.id.as_str()),
            ("cast:2", "cast:2"),
            "Cast before DLNA"
        );
        let (row, d) = pick(&all, &[], "Den", Some(Kind::Dlna)).unwrap();
        assert_eq!((row.as_str(), d.id.as_str()), ("cast:2", "dlna:1"));
        assert_eq!(
            pick(&all, &[], "dlna:1", None).unwrap().1.id,
            "cast:2",
            "an id names its row"
        );
        assert_eq!(pick(&all, &[], "192.0.2.7", None).unwrap().1.id, "dlna:4");
        assert!(pick(&all, &[], "Hall", None)
            .unwrap_err()
            .contains("Miracast"));
        assert!(
            pick(&all, &[], "Kitchen", None)
                .unwrap_err()
                .contains("Den"),
            "the TVs there are named"
        );
        assert!(pick(&all, &[], "Office", Some(Kind::Cast)).is_err());
        // LUCH-AC: the TV's name over its other way names it too.
        let named = [
            device(Kind::Cast, "cast:5", "创维电视H5F Pro_8EA", "192.0.2.8"),
            device(Kind::Dlna, "dlna:6", "创维电视H5F", "192.0.2.8"),
        ];
        assert_eq!(
            pick(&named, &[], "创维电视H5F", None).unwrap().1.id,
            "cast:5"
        );
        let lines = listing(&all, &[]);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[0].starts_with("Den\t192.0.2.5\tcast:2\tcast, dlna"),
            "{lines:?}"
        );
    }

    /// A TV that has Luch too keeps its other ways for the command line, as its submenu in the tray has them: it is
    /// listed with Luch first among its ways, and `play` reaches it by its name, id or address.
    #[test]
    fn a_tv_with_luch_is_played_on_by_its_other_ways_when_named() {
        use crate::tvs::Kind;
        let all = [
            device(Kind::Dlna, "dlna:1", "Den", "192.0.2.5"),
            device(Kind::Cast, "cast:2", "Den", "192.0.2.5"),
            device(Kind::Dlna, "dlna:4", "Office", "192.0.2.7"),
        ];
        let luch = ["192.0.2.5".parse().unwrap()];
        let (row, d) = pick(&all, &luch, "192.0.2.5", Some(Kind::Dlna)).unwrap();
        assert_eq!((row.as_str(), d.id.as_str()), ("cast:2", "dlna:1"));
        assert_eq!(pick(&all, &luch, "Den", None).unwrap().1.id, "cast:2");
        assert_eq!(pick(&all, &luch, "Office", None).unwrap().1.id, "dlna:4");
        let lines = listing(&all, &luch);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("Den\t192.0.2.5\tcast:2\tluch, cast, dlna")),
            "{lines:?}"
        );
    }

    /// Two Luch receivers at one address (a TV with the release and a test build of the app, each announcing itself)
    /// are one TV: its other ways are listed once, not once per receiver.
    #[test]
    fn two_luch_receivers_at_one_address_are_one_tv() {
        use crate::tvs::Kind;
        let all = [
            device(Kind::Dlna, "dlna:1", "Den", "192.0.2.5"),
            device(Kind::Cast, "cast:2", "Den", "192.0.2.5"),
        ];
        let luch = ["192.0.2.5".parse().unwrap(), "192.0.2.5".parse().unwrap()];
        let lines = listing(&all, &luch);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].starts_with("Den\t192.0.2.5\tcast:2\tluch, cast, dlna"),
            "{lines:?}"
        );
    }

    #[test]
    fn what_is_played_files_or_one_link() {
        match what(&["https://cdn.example/a.m3u8".into()]).unwrap() {
            What::Link { msg, fetch } => {
                assert_eq!(msg["src"][0]["url"], "https://cdn.example/a.m3u8");
                assert!(fetch.is_none());
            }
            What::Files(_) => panic!("a link"),
        }
        match what(&["C:\\a.jpg".into(), "C:\\b.jpg".into()]).unwrap() {
            What::Files(f) => assert_eq!(f.len(), 2),
            What::Link { .. } => panic!("files"),
        }
        assert!(what(&["https://a/1.mp4".into(), "C:\\b.jpg".into()]).is_err());
    }

    /// An AirPlay TV (HomeKit pairing, the play queue): a file goes by its link, the TV fetches it from our file
    /// server and its states come back; several photos are an album of stills; and without who we are to AirPlay
    /// (`with_airplay`) it is not tried.
    #[test]
    fn an_airplay_tv_plays_a_file_by_its_link() {
        use crate::tvs::airplay::{self, fake};
        let rt = fakes();
        let f = rt.block_on(fake::Fake::start(fake::Config {
            tv: true,
            ..Default::default()
        }));
        let bits = [0u32, 1, 7, 9, 48, 49].iter().fold(0u64, |a, b| a | 1 << b);
        let d = crate::tvs::Device {
            id: "airplay:aabbcc001122".into(),
            kind: crate::tvs::Kind::AirPlay,
            name: "Den".into(),
            model: "AppleTV14,1".into(),
            address: f.addr.ip(),
            port: f.addr.port(),
            local: Some(f.addr.ip()),
            control: crate::tvs::Control::AirPlay(airplay::Info {
                ap2: Some(airplay::Announce {
                    port: f.addr.port(),
                    features: bits,
                    flags: 0,
                    password: false,
                    et: Vec::new(),
                    home_only: false,
                }),
                raop: None,
            }),
        };
        let g = crate::tvs::Group {
            ways: vec![crate::tvs::Entry::from(&d)],
        };
        assert!(g.ways[0].can.contains(&"media"), "{:?}", g.ways[0].can);
        let film = temp("Film.mp4", b"\x00\x00\x00\x18ftypmp42 and the rest");
        let (tell, _) = heard();
        let e = Player::new()
            .unwrap()
            .start("r", &d, What::Files(vec![film.clone()]), None, tell)
            .unwrap_err();
        assert!(e.contains("AirPlay"), "{e}");
        let dir = std::env::temp_dir().join(format!("luch-media-ap-{}", crate::cast::token()));
        let p = Player::new()
            .unwrap()
            .with_airplay(dir, "sender-1".into(), "This PC".into());
        let (tell, states) = heard();
        let kind = p
            .start("airplay:row", &d, What::Files(vec![film]), None, tell)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(kind, "media");
        let playing = until(&states, |v| v["state"] == "playing");
        assert_eq!(playing["dur"], 10.0);
        // The TV's own fetch of the file may come after it says it plays (the fake's, too).
        let fetched = (0..300)
            .find_map(|_| {
                let got = f.log.lock().unwrap().fetched.first().map(|x| x.0);
                got.or_else(|| {
                    std::thread::sleep(Duration::from_millis(10));
                    None
                })
            })
            .expect("the TV fetched nothing");
        assert_eq!(fetched, 206, "the TV fetched it from us");
        p.cmd("airplay:row", json!({"do": "pause"}))
            .unwrap()
            .unwrap();
        until(&states, |v| v["state"] == "paused");
        p.stop("airplay:row").unwrap().unwrap();
        until(&states, |v| v["state"] == "stopped");
        let (tell, _) = heard();
        let photos = vec![temp("a.jpg", b"\xff\xd8a"), temp("b.jpg", b"\xff\xd8b")];
        // Several photos: an album, mirrored as stills (the pictures from the system's decoder).
        crate::tvs::airplay::still::set_render(Arc::new(|_b: Vec<u8>, (w, h): (u32, u32)| {
            Ok(crate::tvs::airplay::still::I420::filled(
                w,
                h,
                (90, 128, 128),
            ))
        }));
        let kind = p
            .start("airplay:row", &d, What::Files(photos), None, tell)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(kind, "photo");
        p.stop("airplay:row");
    }

    /// A projector of the old way (FairPlay, XGIMI's receiver): photos are mirrored as stills, turned on asking; the
    /// pictures come from the system's decoder (`still::set_render`, WIC on Windows) and encoder.
    #[test]
    fn an_old_way_airplay_tv_shows_photos_as_stills_that_turn() {
        use crate::tvs::airplay::{self, fake, still};
        still::set_render(Arc::new(|bytes: Vec<u8>, (w, h): (u32, u32)| {
            // Each photo's first byte is its grey.
            Ok(still::I420::filled(w, h, (bytes[2], 128, 128)))
        }));
        let rt = fakes();
        // A small screen keeps the stills cheap: a debug build's I_PCM pictures and AES on a busy machine.
        let f = rt.block_on(fake::Fake::start(fake::Config {
            tv: true,
            old_way: true,
            raw_pairing: true,
            lose: None,
            screen: (320, 180),
            ..Default::default()
        }));
        let ft: u64 = 0x1E_527F_FFF7 | 1 << 27;
        let d = crate::tvs::Device {
            id: "airplay:0200005e1022".into(),
            kind: crate::tvs::Kind::AirPlay,
            name: "Projector".into(),
            model: "AppleTV3,2".into(),
            address: f.addr.ip(),
            port: f.addr.port(),
            local: Some(f.addr.ip()),
            control: crate::tvs::Control::AirPlay(airplay::Info {
                ap2: None,
                raop: Some(airplay::Announce {
                    port: f.addr.port(),
                    features: ft,
                    flags: 0x4,
                    password: false,
                    et: vec![0, 3, 5],
                    home_only: false,
                }),
            }),
        };
        let dir = std::env::temp_dir().join(format!("luch-media-ap-{}", crate::cast::token()));
        let p = Player::new()
            .unwrap()
            .with_airplay(dir, "sender-1".into(), "This PC".into());
        let photos = vec![
            temp("a.jpg", &[0xff, 0xd8, 60, 0xff, 0xd9]),
            temp("b.jpg", &[0xff, 0xd8, 200, 0xff, 0xd9]),
        ];
        let (tell, states) = heard();
        let kind = p
            .start("airplay:row", &d, What::Files(photos), None, tell)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(kind, "photo");
        let first = until(&states, |v| v["state"] == "playing");
        assert_eq!(
            (first["photos"].as_u64(), first["photo_index"].as_u64()),
            (Some(2), Some(0))
        );
        // Up to a minute: the old way's FairPlay setup is slow in a debug build on a loaded machine.
        let frames = |n: usize| {
            for _ in 0..6000 {
                if f.log.lock().unwrap().frames.len() >= n {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("no {n} frames");
        };
        frames(1);
        p.cmd("airplay:row", json!({"do": "next"}))
            .unwrap()
            .unwrap();
        until(&states, |v| v["photo_index"] == 1);
        frames(2);
        p.stop("airplay:row").unwrap().unwrap();
        until(&states, |v| v["state"] == "stopped");
    }

    /// An XGIMI under its screensaver ends an AirPlay picture at once: one that has Google Cast too is woken through
    /// it before the stills start (luchd 87d891b3), and again when it ends them all the same (86f854e9).
    #[test]
    fn stills_on_a_tv_with_cast_too_wake_it_first_and_again() {
        use crate::tvs::airplay::{self, fake, still};
        still::set_render(Arc::new(|bytes: Vec<u8>, (w, h): (u32, u32)| {
            Ok(still::I420::filled(w, h, (bytes[2], 128, 128)))
        }));
        let rt = fakes();
        // A TV without `/photo`: its photo is mirrored as a still. (The old way's FairPlay setup is slow in a debug
        // build, and whether the TV ended the picture "at once", screen.rs AT_ONCE, must not hang on how busy the
        // machine is.)
        let f = rt.block_on(fake::Fake::start(fake::Config {
            tv: true,
            lose: None,
            ends: 1,
            screen: (320, 180),
            ..Default::default()
        }));
        let cast = rt.block_on(crate::tvs::fake_cast::FakeCast::start(10.0));
        let txt = crate::tvs::txt_map(&[
            b"id=1c4f3a2b9d8e7f60a1b2c3d4e5f60718".to_vec(),
            b"md=XGIMI MoGo 4".to_vec(),
            b"fn=Projector".to_vec(),
            b"ca=4101".to_vec(),
        ]);
        let cast_way = crate::tvs::mdns::device("127.0.0.1", cast.port, &txt).unwrap();
        let bits = [0u32, 1, 7, 9, 48, 49].iter().fold(0u64, |a, b| a | 1 << b);
        let d = crate::tvs::Device {
            id: "airplay:0200005e1023".into(),
            kind: crate::tvs::Kind::AirPlay,
            name: "Projector".into(),
            model: "AppleTV14,1".into(),
            address: f.addr.ip(),
            port: f.addr.port(),
            local: Some(f.addr.ip()),
            control: crate::tvs::Control::AirPlay(airplay::Info {
                ap2: Some(airplay::Announce {
                    port: f.addr.port(),
                    features: bits,
                    flags: 0,
                    password: false,
                    et: Vec::new(),
                    home_only: false,
                }),
                raop: None,
            }),
        };
        let dir = std::env::temp_dir().join(format!("luch-media-ap-{}", crate::cast::token()));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let a2 = asked.clone();
        let p = Player::new()
            .unwrap()
            .with_airplay(dir, "sender-1".into(), "This PC".into())
            .with_cast_way(Arc::new(move |d: &Device| {
                a2.lock().unwrap().push(d.id.clone());
                Some(cast_way.clone())
            }));
        let (tell, states) = heard();
        p.start(
            "airplay:row",
            &d,
            What::Files(vec![temp("a.jpg", &[0xff, 0xd8, 60, 0xff, 0xd9])]),
            None,
            tell,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        until(&states, |v| v["state"] == "playing");
        assert_eq!(*asked.lock().unwrap(), ["airplay:0200005e1023"]);
        let records = || {
            f.log
                .lock()
                .unwrap()
                .requests
                .iter()
                .filter(|r| r.starts_with("RECORD"))
                .count()
        };
        // Two wakes (a launch and 2 s each) and a session the fake ends at its first feedback: some seconds.
        for _ in 0..3000 {
            if records() >= 2 && !f.log.lock().unwrap().frames.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(records(), 2, "shown again after it ended");
        let launches = cast
            .tv
            .lock()
            .unwrap()
            .log
            .iter()
            .filter(|l| *l == "receiver LAUNCH")
            .count();
        assert_eq!(launches, 2, "woken before, and when it ended the picture");
        assert_ne!(p.state("airplay:row").unwrap()["state"], "stopped");
        p.stop("airplay:row").unwrap().unwrap();
    }

    /// An XGIMI's AirPlay (the old way, keyed by FairPlay) plays a video by AirPlay 1's `/play` on its `_airplay._tcp`
    /// port, with no pairing; its `/playback-info` says nothing (`readyToPlay` 0 throughout, 2026-12-06), so what it
    /// plays is told from what it was asked, and it plays until stopped.
    #[test]
    fn an_old_way_airplay_tv_plays_a_video_by_play_on_its_airplay_port() {
        use crate::tvs::airplay::{self, fake};
        let rt = fakes();
        let f = rt.block_on(fake::Fake::start(fake::Config {
            tv: true,
            old_way: true,
            raw_pairing: true,
            lose: None,
            ..Default::default()
        }));
        // Its RAOP port elsewhere (nothing answers there): the video must not go that way.
        let raop = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let ft: u64 = 0x1E_527F_FFF7 | 1 << 27;
        let announce = |port: u16| airplay::Announce {
            port,
            features: ft,
            flags: 0x44,
            password: false,
            et: vec![0, 3, 5],
            home_only: false,
        };
        let d = crate::tvs::Device {
            id: "airplay:040ccddf422c".into(),
            kind: crate::tvs::Kind::AirPlay,
            name: "Projector".into(),
            model: "AppleTV3,2".into(),
            address: f.addr.ip(),
            port: raop.local_addr().unwrap().port(),
            local: Some(f.addr.ip()),
            control: crate::tvs::Control::AirPlay(airplay::Info {
                ap2: Some(announce(f.addr.port())),
                raop: Some(announce(raop.local_addr().unwrap().port())),
            }),
        };
        let g = crate::tvs::Group {
            ways: vec![crate::tvs::Entry::from(&d)],
        };
        assert!(g.ways[0].can.contains(&"media"), "{:?}", g.ways[0].can);
        let dir = std::env::temp_dir().join(format!("luch-media-ap-{}", crate::cast::token()));
        let p = Player::new()
            .unwrap()
            .with_airplay(dir, "sender-1".into(), "This PC".into());
        let film = temp("Film.mp4", b"\x00\x00\x00\x18ftypmp42 and the rest");
        let (tell, states) = heard();
        let kind = p
            .start("airplay:row", &d, What::Files(vec![film]), None, tell)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(kind, "media");
        until(&states, |v| v["state"] == "playing");
        {
            let l = f.log.lock().unwrap();
            assert!(
                l.requests.iter().any(|r| r == "POST /play"),
                "{:?}",
                l.requests
            );
            assert!(
                !l.requests
                    .iter()
                    .any(|r| r.contains("pair") || r.contains("fp-setup")),
                "{:?}",
                l.requests
            );
            assert!(
                l.played.as_deref().unwrap_or("").ends_with("/Film.mp4"),
                "{:?}",
                l.played
            );
        }
        p.cmd("airplay:row", json!({"do": "pause"}))
            .unwrap()
            .unwrap();
        until(&states, |v| v["state"] == "paused");
        p.cmd("airplay:row", json!({"do": "seek", "pos": 20.0}))
            .unwrap()
            .unwrap();
        until(&states, |v| {
            v["pos"].as_f64().is_some_and(|x| (19.5..21.0).contains(&x))
        });
        p.cmd("airplay:row", json!({"do": "play"}))
            .unwrap()
            .unwrap();
        until(&states, |v| v["state"] == "playing");
        // Its silence is not taken for an end.
        std::thread::sleep(Duration::from_secs(7));
        assert_eq!(p.state("airplay:row").unwrap()["state"], "playing");
        p.stop("airplay:row").unwrap().unwrap();
        until(&states, |v| v["state"] == "stopped");
        let l = f.log.lock().unwrap();
        for r in [
            "POST /rate?value=0.000000",
            "POST /scrub?position=20.000000",
            "POST /stop",
        ] {
            assert!(l.requests.iter().any(|x| x == r), "{r}: {:?}", l.requests);
        }
    }

    /// A PDF to a TV without Luch: its pages as pictures (`with_pages`, Windows.Data.Pdf on Windows), made as they
    /// are about to be shown, an album the TV turns through.
    #[test]
    fn a_presentation_goes_as_pictures_of_its_pages() {
        struct Deck(std::sync::Mutex<Vec<usize>>);
        impl Pages for Deck {
            fn count(&self) -> usize {
                3
            }
            fn picture(&self, n: usize, width: u32) -> Result<Vec<u8>, String> {
                assert_eq!(width, SLIDE_WIDTH);
                self.0.lock().unwrap().push(n);
                Ok(format!("\u{89}PNG page {n}").into_bytes())
            }
        }
        let made = Arc::new(Deck(Default::default()));
        let m2 = made.clone();
        let rt = fakes();
        let (fake, d) = dlna(&rt, 600.0);
        let p = Player::new()
            .unwrap()
            .with_pages(Arc::new(move |path: &std::path::Path| {
                assert!(path.ends_with("deck.pdf"));
                Ok(m2.clone() as Arc<dyn Pages>)
            }));
        let (tell, states) = heard();
        let kind = p
            .start(
                "dlna:row",
                &d,
                What::Files(vec![temp("deck.pdf", b"%PDF-1.7")]),
                None,
                tell,
            )
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(kind, "doc");
        let first = until(&states, |v| v["state"] == "playing");
        assert_eq!(first["photos"], 3, "{first}");
        assert!(fake.av.lock().unwrap().uri.ends_with("/slide-1.png"));
        p.cmd("dlna:row", json!({"do": "next"})).unwrap().unwrap();
        until(&states, |v| v["photo_index"] == 1);
        assert!(fake.av.lock().unwrap().uri.ends_with("/slide-2.png"));
        let made = made.0.lock().unwrap().clone();
        assert!(made.contains(&0) && made.contains(&1), "{made:?}");
        assert!(
            !made.contains(&2) || made.len() <= 4,
            "made as they come: {made:?}"
        );
        p.stop("dlna:row");
    }
}
