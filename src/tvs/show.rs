//! One mirroring session to a TV without Luch, from the tray: the way is set up as luchd sets it up (main.rs's
//! `start_miracast`, `open_airplay`, mirror.rs with a Cast Streaming session), and this PC's picture and sound are fed
//! into it. Everything that is Windows is behind `Source` (the screen through Media Foundation, the sound through
//! WASAPI loopback) and `Ui` (the tray's steps and its code prompt), so a whole session runs in the tests against the
//! fake TVs with a made-up picture and sound.
//!
//! What each way takes:
//! - Cast Streaming: H.264 access units and Opus in 5 ms frames (or PCM, encoded to AAC in cast_stream), each with
//!   the moment it was captured: the TV plays it `delay` after that.
//! - Miracast: H.264 (Constrained Baseline when that is what the sink took) and 48 kHz PCM into the sink's MPEG-TS.
//! - AirPlay: H.264 access units, and 44.1 kHz 16-bit big-endian PCM (resampled here) that the session encodes; a
//!   speaker gets the sound alone.
//! - DLNA (the last resort, seconds late): H.264 at 30 a second with a keyframe every second, and AAC, muxed into a
//!   live MPEG-TS that the TV fetches from this PC (live_ts.rs).

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{atomic::Ordering, Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot};

use super::{
    airplay::{
        self,
        screen::{Frame, Screen},
        session::{self as ap, Auth, Chunk, Fail},
    },
    cast_stream::{self, aac, Want},
    mime::AVC,
    wfd::{self, mice::Mice, proto::Ours},
    Cmd, Control, Device, Kind,
};
use crate::pipeline::Signals;

/// How the picture is to be encoded for the way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Encode {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    /// H.264 Constrained Baseline (a Miracast sink that takes nothing else); High otherwise.
    pub baseline: bool,
    /// The TV's player buffers seconds before it plays (DLNA): settings.rs `vbv_bits`.
    pub buffered: bool,
}

/// One encoded picture: an Annex-B access unit, a keyframe with its parameter sets when `idr`, and when it was
/// captured (µs on the source's clock).
pub struct Au {
    pub data: Vec<u8>,
    pub idr: bool,
    pub pts_us: u64,
}

pub type OnAu = Box<dyn FnMut(Au) + Send>;
/// Interleaved float stereo at 48 kHz, and the capture time of its first sample (µs on the source's clock).
pub type OnPcm = Box<dyn FnMut(&[f32], u64) + Send>;

/// This PC's screen and sound. Both run on threads of their own until `signals.stop`; `signals.want_idr` asks the
/// picture for a keyframe. One that breaks off says why with `signals.fail`, which ends the session; a sound beside a
/// picture (`signals.pictured`) that cannot be captured goes on as silence instead.
pub trait Source: Send + Sync {
    /// The clock the times are on, now (µs).
    fn now_us(&self) -> u64;
    /// The size of what is shown (the screen, or the window).
    fn screen(&self) -> (u32, u32);
    /// Whether H.264 is encoded only on the processor here (no hardware encoder, LUCH_ENCODER=software): a size
    /// decided before the encoder starts is kept within 1080p then.
    fn software_only(&self) -> bool {
        false
    }
    fn picture(&self, e: Encode, signals: Arc<Signals>, on: OnAu)
        -> Result<JoinHandle<()>, String>;
    fn sound(&self, signals: Arc<Signals>, on: OnPcm) -> Result<JoinHandle<()>, String>;
}

/// What the person is told while a session starts, and asked.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// Reaching the TV.
    Connecting,
    /// The TV may ask its person to allow this PC (an LG's or a Samsung's AirPlay, a Chromecast's first time).
    AllowOnTv,
    /// The picture (or the sound alone) is on its way: the way's name ("Google Cast"...) and how.
    Showing { way: Kind, sound_only: bool },
}

/// What a TV asks for before it lets us in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    /// The digits it shows now: a Miracast sink's 8.
    Digits(usize),
    /// The code an AirPlay TV shows now: as many digits as the TV makes it (airplay::CODE_DIGITS, 4 to 8), `hint` how
    /// many it likely has (an Apple TV's or an LG's 4: airplay::code_hint) for the window's words alone. `wait_s`:
    /// the TV refuses tries that many seconds more (HomeKit's backoff) and checks the code on its screen after it:
    /// the window counts it down, and a code typed while more than AIRPLAY_PAIR_WAITS is left is refused there.
    AirPlay { hint: Option<usize>, wait_s: u64 },
    /// Its AirPlay password (set by its owner, not shown).
    Password,
}

pub trait Ui: Send + Sync {
    fn step(&self, s: Step);
    /// Asks the person for what `c` says and waits for it; None when they gave up. Called off the async threads.
    fn code(&self, c: Code) -> Option<String>;
}

/// What to show and to whom.
#[derive(Clone, Debug)]
pub struct Options {
    /// This PC's sound with the picture (always, for sound only).
    pub sound: bool,
    /// The sound alone (a speaker, or "Sound only" in the menu).
    pub sound_only: bool,
    /// The bitrate asked for (kbit/s); 0 for quality::kbps's choice.
    pub kbps: u32,
    pub sender_id: String,
    pub host: String,
    /// Where AirPlay pairings are kept (airplay.json).
    pub dir: PathBuf,
    /// The same TV's Google Cast way, if it has one: an AirPlay picture it ends at once (an Android TV behind its
    /// screensaver) is shown again after a Cast launch woke it (screen.rs `run_waking`).
    pub cast_way: Option<Device>,
}

/// The largest picture any way is sent at: what every one of them takes.
const MAX: (u32, u32) = (1920, 1080);
const FPS: u32 = 60;
/// The TV shows it: said to `ui`, and kept in `signals.started` (a move ends the old session then).
fn showing(ui: &Arc<dyn Ui>, signals: &Arc<Signals>, s: Step) {
    signals.started.store(true, Ordering::Relaxed);
    ui.step(s);
}

/// How often a stop asked here (`signals.stop`) is looked for.
const LOOK: Duration = Duration::from_millis(50);

/// Runs a session to `d` until it ends: stopped here (`signals.stop`), on the TV, or failed. Ok is how it ended in
/// words; Err why it could not start, or why it broke.
pub fn run(
    d: &Device,
    o: &Options,
    src: Arc<dyn Source>,
    ui: Arc<dyn Ui>,
    signals: Arc<Signals>,
) -> Result<String, String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("luch-tvs")
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(show(d, o, src, ui, signals))
}

pub async fn show(
    d: &Device,
    o: &Options,
    src: Arc<dyn Source>,
    ui: Arc<dyn Ui>,
    signals: Arc<Signals>,
) -> Result<String, String> {
    ui.step(Step::Connecting);
    let r = match &d.control {
        Control::Cast => cast(d, o, &src, &ui, &signals).await,
        // A speaker group plays only what it fetches: this PC's sound as a live HTTP stream (live_sound.rs).
        Control::CastSpeaker { group: true } => speaker(d, o, &src, &ui, &signals).await,
        // A speaker: Cast Streaming's audio when it has the app (a fraction of a second), the live stream when not.
        Control::CastSpeaker { group: false } => {
            let streamed = if super::live_sound::fell_back(&d.id) {
                None
            } else {
                Some(
                    cast(
                        d,
                        &Options {
                            sound_only: true,
                            ..o.clone()
                        },
                        &src,
                        &ui,
                        &signals,
                    )
                    .await,
                )
            };
            match streamed {
                Some(Err(e)) if super::live_sound::worth_the_stream(&e) => {
                    eprintln!(
                        "[luch-win] {}: no Cast Streaming ({e}), the live stream instead",
                        d.name
                    );
                    super::live_sound::falls_back(&d.id);
                    speaker(d, o, &src, &ui, &signals).await
                }
                Some(r) => r,
                None => speaker(d, o, &src, &ui, &signals).await,
            }
        }
        // A DLNA renderer's sound alone: the live stream of sound, not the MPEG-TS of the screen.
        // A DLNA speaker gets it even when the screen was asked: it is never sent a video.
        Control::Dlna { sink, .. } if o.sound_only || super::live_sound::sink_is_speaker(sink) => {
            speaker(d, o, &src, &ui, &signals).await
        }
        Control::Mice => miracast(d, o, &src, &ui, &signals).await,
        // Windows keeps Wi-Fi Direct as a Miracast source to itself (docs/other-tvs.md): the tray opens its Connect.
        Control::WifiDirect { .. } => Err(format!(
            "{} is reached over Wi-Fi Direct, which only Windows' own Connect (Win+K) shows to",
            d.name
        )),
        Control::AirPlay(info) => airplay(d, info, o, &src, &ui, &signals).await,
        // The last resort: the screen as a live MPEG-TS video, seconds late (live_ts.rs).
        Control::Dlna { .. } => dlna(d, o, &src, &ui, &signals).await,
    };
    signals.stop.store(true, Ordering::Relaxed);
    // A picture or sound that broke off ended it: that is the end to tell, not "stopped".
    match signals.failed.lock().unwrap().take() {
        Some(why) => Err(why),
        None => r,
    }
}

/// The biggest even size with the shape of `screen` inside `max`.
pub fn fit(screen: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    let (w, h) = (screen.0.max(2), screen.1.max(2));
    let s = (max.0 as f64 / w as f64)
        .min(max.1 as f64 / h as f64)
        .min(1.0);
    let even = |x: f64| ((x.round() as u32) & !1).max(2);
    (even(w as f64 * s), even(h as f64 * s))
}

/// The smallest 16:9 size `screen` fits in whole.
/// An AirPlay picture's size, told to the device in every codec packet: the screen fitted into the device's
/// (`device`), within 1080p when this PC encodes H.264 only on the processor (`software_only`, quality::software_cap):
/// decided before the encoder starts, as the stream keeps it.
pub fn airplay_size(screen: (u32, u32), device: (u32, u32), software_only: bool) -> (u32, u32) {
    let size = fit(screen, device);
    if software_only {
        crate::quality::software_cap(size)
    } else {
        size
    }
}

pub fn widened(screen: (u32, u32)) -> (u32, u32) {
    let (w, h) = screen;
    if w as u64 * 9 >= h as u64 * 16 {
        (w, (w * 9).div_ceil(16))
    } else {
        ((h * 16).div_ceil(9), h)
    }
}

/// The moment `pts_us` (on the source's clock) was, as an Instant.
fn instant_of(src: &dyn Source, pts_us: u64) -> Instant {
    let ago = src.now_us().saturating_sub(pts_us);
    Instant::now()
        .checked_sub(Duration::from_micros(ago))
        .unwrap_or_else(Instant::now)
}

/// Waits for a stop asked here.
async fn stopped_here(signals: &Signals) {
    while !signals.stop.load(Ordering::Relaxed) {
        tokio::time::sleep(LOOK).await;
    }
}

/// Threads to wait for when the session ends (the picture's, the sound's).
#[derive(Default)]
struct Threads(Vec<JoinHandle<()>>);

impl Threads {
    fn add(&mut self, t: Result<JoinHandle<()>, String>, what: &str) -> Result<(), String> {
        self.0.push(t.map_err(|e| format!("{what}: {e}"))?);
        Ok(())
    }

    /// Stops them and waits, off the async threads.
    async fn end(self, signals: &Arc<Signals>) {
        signals.stop.store(true, Ordering::Relaxed);
        let _ = tokio::task::spawn_blocking(move || {
            for t in self.0 {
                let _ = t.join();
            }
        })
        .await;
    }
}

/// Sends `start` and waits for `ready` (or a refusal), as mirror.rs does with a receiver.
async fn started(
    cmd: &mpsc::Sender<Cmd>,
    events: &mut broadcast::Receiver<Value>,
    sound: bool,
) -> Result<(), String> {
    let mut start = json!({"t": "start"});
    if sound {
        start["audio"] = json!({});
    }
    cmd.send(Cmd::Send(start))
        .await
        .map_err(|_| "the TV went away".to_string())?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match events.recv().await {
                Ok(v) if v["t"] == "ready" || v["t"] == "error" => return Ok(()),
                Ok(v) if v["t"] == "stop" => {
                    return Err(format!("the TV stopped it ({})", v["reason"]))
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return Err("the TV went away".into()),
            }
        }
    })
    .await
    .map_err(|_| "the TV did not get ready".to_string())?
}

/// Follows a session's events until it stops (`stop`, or the end of the channel) or a stop is asked here: a
/// `keyframe` asks the picture for one. Returns how it ended.
async fn follow(events: &mut broadcast::Receiver<Value>, signals: &Signals) -> Option<String> {
    loop {
        tokio::select! {
            e = events.recv() => match e {
                Ok(v) if v["t"] == "keyframe" => signals.want_idr.store(true, Ordering::Relaxed),
                Ok(v) if v["t"] == "stop" => {
                    return Some(format!("stopped on the TV ({})", v["reason"].as_str().unwrap_or("")))
                }
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => return Some("the TV went away".into()),
            },
            _ = stopped_here(signals) => return None,
        }
    }
}

// ---------- Google Cast ----------

async fn cast(
    d: &Device,
    o: &Options,
    src: &Arc<dyn Source>,
    ui: &Arc<dyn Ui>,
    signals: &Arc<Signals>,
) -> Result<String, String> {
    // A Chromecast fills its screen with the picture it gets: a 16:10 screen at its own shape lost its top and bottom
    // on a Google TV. In a 16:9 picture the conversion puts bars around it (fit_rect), as Chrome does with a tab.
    let (w, h) = fit(widened(src.screen()), MAX);
    let want = Want {
        codecs: if o.sound_only { vec![] } else { vec![AVC] },
        width: w,
        height: h,
        fps: FPS,
        kbps: crate::quality::kbps(o.kbps, (w, h)),
        audio: o.sound || o.sound_only,
        delay_ms: cast_stream::start_delay(),
    };
    ui.step(Step::AllowOnTv);
    let mut s = cast_stream::start(d, want)
        .await
        .map_err(|e| format!("{}: {e}", d.name))?;
    started(&s.cmd, &mut s.events, s.media.audio.is_some()).await?;
    showing(
        ui,
        signals,
        Step::Showing {
            way: Kind::Cast,
            sound_only: s.codec.is_none(),
        },
    );
    let mut threads = Threads::default();
    if let Some(v) = s.media.video.clone() {
        let e = Encode {
            width: s.width,
            height: s.height,
            fps: FPS,
            kbps: s.kbps,
            baseline: false,
            buffered: false,
        };
        let clock = src.clone();
        let on: OnAu = Box::new(move |a: Au| {
            v.send_frame(&a.data, a.idr, a.pts_us, instant_of(&*clock, a.pts_us))
        });
        signals.pictured.store(true, Ordering::Relaxed);
        threads.add(src.picture(e, signals.clone(), on), "the picture")?;
    }
    if let Some(a) = s.media.audio.clone() {
        let on = cast_sound(a, s.media.sound, src.clone())?;
        threads.add(src.sound(signals.clone(), on), "the sound")?;
    }
    let end = follow(&mut s.events, signals).await;
    // Our end: the mirroring app is closed on the TV.
    let _ = s.cmd.send(Cmd::Bye).await;
    threads.end(signals).await;
    for _ in 0..40 {
        if s.session.ended() {
            break;
        }
        tokio::time::sleep(LOOK).await;
    }
    Ok(end.unwrap_or_else(|| "stopped".into()))
}

/// The sound into a Cast stream: Opus in 5 ms frames, or PCM for the AAC stream to encode.
fn cast_sound(
    a: Arc<cast_stream::Stream>,
    codec: Option<&'static str>,
    clock: Arc<dyn Source>,
) -> Result<OnPcm, String> {
    let mut framer = crate::frames::Framer::new(2, luch_proto::session::AUDIO_FRAME_MS);
    let mut raw = Vec::new();
    if codec == Some(aac::MIME) {
        return Ok(Box::new(move |pcm: &[f32], at: u64| {
            framer.push(pcm, at, false, &mut |f, at| {
                crate::sound_format::to_s16le(f, &mut raw);
                a.send_frame(&raw, false, at, instant_of(&*clock, at));
            })
        }));
    }
    let mut enc = opus()?;
    let mut out = [0u8; 1500];
    Ok(Box::new(move |pcm: &[f32], at: u64| {
        framer.push(pcm, at, false, &mut |f, at| {
            if let Some(n) = enc(f, &mut out) {
                a.send_frame(&out[..n], true, at, instant_of(&*clock, at));
            }
        })
    }))
}

type OpusFn = Box<dyn FnMut(&[f32], &mut [u8]) -> Option<usize> + Send>;

/// An Opus encoder as luch-win's sound uses (restricted low delay, 128 kbit/s); a build without libopus has none.
fn opus() -> Result<OpusFn, String> {
    #[cfg(any(windows, test))]
    {
        let mut e = crate::opus::Encoder::new(2, luch_proto::session::AUDIO_BPS)?;
        Ok(Box::new(move |pcm, out| e.encode(pcm, out)))
    }
    #[cfg(not(any(windows, test)))]
    Err("no Opus encoder in this build".into())
}

// ---------- a speaker: this PC's sound as a live HTTP stream ----------

/// This PC's sound to a renderer that fetches it (a Cast speaker or group, a DLNA renderer), as live_sound.rs
/// serves it, until it is stopped here or on the speaker. The sound runs before the speaker is told, so its first
/// fetch finds a stream; the stream ends with the session, so every fetch of it ends too.
async fn speaker(
    d: &Device,
    o: &Options,
    src: &Arc<dyn Source>,
    ui: &Arc<dyn Ui>,
    signals: &Arc<Signals>,
) -> Result<String, String> {
    use super::live_sound::{self as ls, Kind as Form};
    let aac_ok = aac::available();
    let (format, way) = match &d.control {
        Control::Dlna { sink, .. } => (
            ls::for_dlna(sink, aac_ok).map_err(|e| format!("{}: {e}", d.name))?,
            Kind::Dlna,
        ),
        _ => (ls::for_cast(aac_ok), Kind::Cast),
    };
    let local =
        super::local_of(d).ok_or_else(|| format!("{}: {}", d.name, super::dlna::NOT_ON_LAN))?;
    let live = Arc::new(ls::Live::new(format.clone()));
    let server = ls::Server::start(local, d.address, live.clone())
        .map_err(|e| format!("{}: {e}", d.name))?;
    eprintln!(
        "[luch-win] {}: this PC's sound as a live stream at {} ({})",
        d.name,
        server.url(),
        format.mime
    );
    let mut threads = Threads::default();
    let l = live.clone();
    let mut raw = Vec::new();
    let on: OnPcm = if format.kind == Form::Adts {
        let mut enc = aac::Encoder::new()?;
        let (clock, fails) = (src.clone(), signals.clone());
        // An encoder that takes the sound and gives nothing back has failed: the session ends with that.
        let mut dry = 0u32;
        Box::new(move |pcm: &[f32], at: u64| {
            crate::sound_format::to_s16le(pcm, &mut raw);
            let frames = enc.push(&raw, at, instant_of(&*clock, at));
            dry = if frames.is_empty() { dry + 1 } else { 0 };
            if dry == AAC_DRY_BLOCKS {
                eprintln!("[luch-win] the AAC encoder gives nothing for the live stream");
                fails.fail("The AAC encoder stopped giving sound".into());
            }
            for (f, _, _) in frames {
                l.push(f);
            }
        })
    } else {
        let kind = format.kind;
        Box::new(move |pcm: &[f32], _at: u64| {
            crate::sound_format::to_s16le(pcm, &mut raw);
            l.push(ls::pcm_out(kind, &raw));
        })
    };
    if let Err(e) = threads.add(src.sound(signals.clone(), on), "the sound") {
        live.end();
        return Err(e);
    }
    let title = format!("Luch: {}", o.host);
    let url = server.url().to_string();
    let play = async {
        match way {
            Kind::Dlna => super::dlna::play_sound(d, &url, &title, &format).await,
            _ => {
                let m = super::Media {
                    url: url.clone(),
                    mime: format.mime.clone(),
                    title: title.clone(),
                    ours: true,
                    ..Default::default()
                };
                super::castv2::play_live(d, m).await
            }
        }
    };
    tokio::pin!(play);
    // Stopped here (or the sound broke off) while the speaker is being told: it gets a moment to answer, so its
    // session can be stopped; one that does not answer (a stream with no more bytes may never load) is let go of
    // and stopped on a connection of its own. Either way it is not left on a link that is gone.
    let played = tokio::select! {
        r = &mut play => Some(r),
        _ = stopped_here(signals) => tokio::time::timeout(SPEAKER_GRACE, &mut play).await.ok(),
    };
    let ended = |live: &ls::Live| live.end();
    let (session, mut states) = match played {
        Some(Ok((s, _))) if signals.stop.load(Ordering::Relaxed) => {
            let _ = s.ask(super::Ask::Stop).await;
            ended(&live);
            threads.end(signals).await;
            return Ok("stopped".into());
        }
        Some(Ok(x)) => x,
        Some(Err(e)) => {
            ended(&live);
            threads.end(signals).await;
            return Err(format!("{}: {e}", d.name));
        }
        None => {
            if let Err(e) = stop_speaker(d).await {
                eprintln!("[luch-win] {}: could not stop it: {e}", d.name);
            }
            ended(&live);
            threads.end(signals).await;
            return Ok("stopped".into());
        }
    };
    ls::playing(&d.id, Some(session.clone()));
    showing(
        ui,
        signals,
        Step::Showing {
            way,
            sound_only: true,
        },
    );
    // Its states until it ends: an error it tells (it could not play, did not start) ends the session as an error.
    let mut failed: Option<String> = None;
    let end: Option<String> = loop {
        tokio::select! {
            _ = stopped_here(signals) => break None,
            v = states.recv() => match v {
                Some(v) if v["state"] == "error" => {
                    failed = Some(v["detail"].as_str().unwrap_or("it could not play the stream").to_string());
                }
                Some(v) if v["state"] == "stopped" => {
                    break Some(v["reason"].as_str().unwrap_or("").to_string());
                }
                Some(_) => {}
                None => break Some("gone".into()),
            },
        }
    };
    let r = match (end.as_deref(), failed) {
        (None, _) => {
            let _ = session.ask(super::Ask::Stop).await;
            Ok("stopped".to_string())
        }
        (Some(_), Some(why)) => {
            let _ = stop_speaker(d).await;
            Err(format!("{}: {why}", d.name))
        }
        (Some("receiver"), None) => Ok("stopped on the TV".into()),
        (Some("replaced"), None) => Ok("something else plays on it now".into()),
        (Some("gone"), None) => Err(format!("{}: the speaker went away", d.name)),
        (Some(_), None) => {
            // A live stream has no end: one that "ended" was cut off.
            let _ = stop_speaker(d).await;
            Err(format!(
                "{}: the speaker stopped playing the stream",
                d.name
            ))
        }
    };
    ls::playing(&d.id, None);
    ended(&live);
    threads.end(signals).await;
    drop(server);
    r
}

/// How long a speaker still being told when the session is stopped gets to answer before it is let go of.
const SPEAKER_GRACE: Duration = Duration::from_secs(3);
/// 10 ms blocks of sound the AAC encoder may take without giving a frame before it counts as failed (2 s).
const AAC_DRY_BLOCKS: u32 = 200;

/// Stops a speaker on a connection of its own: Cast's Default Media Receiver closed, a DLNA renderer stopped.
async fn stop_speaker(d: &Device) -> Result<(), String> {
    match &d.control {
        Control::Dlna { .. } => super::dlna::stop(d).await,
        _ => super::castv2::close_receiver(d).await,
    }
}

// ---------- Miracast (MS-MICE) ----------

async fn miracast(
    d: &Device,
    o: &Options,
    src: &Arc<dyn Source>,
    ui: &Arc<dyn Ui>,
    signals: &Arc<Signals>,
) -> Result<String, String> {
    if o.sound_only {
        return Err(format!(
            "{}: Miracast sends no sound without the picture",
            d.name
        ));
    }
    let sink = SocketAddr::new(d.address, d.port);
    let ours = Ours {
        codecs: vec![wfd::proto::Codec::H264],
        max: MAX,
        fps: FPS,
        baseline_only: false,
    };
    let mice = |o: &Options| Mice::new(sink, &o.host).map_err(|e| format!("{}: {e}", d.name));
    let opened = match wfd::open(Box::new(mice(o)?), &ours, &d.name).await {
        Ok(x) => x,
        // A sink set to ask for a PIN closes a plain invitation: the secure way, with the PIN it shows now.
        Err(e) if e.contains(wfd::mice::REFUSED) => {
            let mut m = mice(o)?;
            m.secure()
                .await
                .map_err(|e| format!("{}: no secure connection ({e})", d.name))?;
            let pin = ask(ui, Code::Digits(wfd::mice::PIN_DIGITS))
                .await
                .ok_or_else(|| format!("no PIN was entered for {}", d.name))?;
            m.pin(&pin).await.map_err(|e| format!("{}: {e}", d.name))?;
            wfd::open(Box::new(m), &ours, &d.name).await?
        }
        Err(e) => return Err(e),
    };
    let mode = opened.neg.video.mode;
    let e = Encode {
        width: mode.width,
        height: mode.height,
        fps: mode.fps,
        kbps: crate::quality::kbps(o.kbps, (mode.width, mode.height)),
        baseline: opened.profile() == Some("constrained_baseline"),
        buffered: false,
    };
    let sound = opened.neg.audio && o.sound;
    let sink = opened.sink();
    let (cmd, cmd_rx) = mpsc::channel(8);
    let (ev_tx, mut events) = broadcast::channel(64);
    let session = tokio::spawn(wfd::serve(opened, cmd_rx, ev_tx));
    started(&cmd, &mut events, false).await?;
    showing(
        ui,
        signals,
        Step::Showing {
            way: Kind::Miracast,
            sound_only: false,
        },
    );
    let mut threads = Threads::default();
    let s = sink.clone();
    let on: OnAu = Box::new(move |a: Au| s.video(&a.data, a.idr, a.pts_us));
    signals.pictured.store(true, Ordering::Relaxed);
    threads.add(src.picture(e, signals.clone(), on), "the picture")?;
    if sound {
        let mut raw = Vec::new();
        let on: OnPcm = Box::new(move |pcm: &[f32], at: u64| {
            crate::sound_format::to_s16le(pcm, &mut raw);
            sink.audio(&raw, at);
        });
        threads.add(src.sound(signals.clone(), on), "the sound")?;
    }
    let end = follow(&mut events, signals).await;
    let _ = cmd.send(Cmd::Bye).await;
    threads.end(signals).await;
    let why = tokio::time::timeout(Duration::from_secs(3), session)
        .await
        .ok()
        .and_then(Result::ok);
    Ok(end.or(why).unwrap_or_else(|| "stopped".into()))
}

// ---------- DLNA: the screen as a live video ----------

/// How often a renderer showing the screen is asked how it is.
const DLNA_POLL: Duration = Duration::from_secs(2);
/// How long a renderer may take to fetch the link after Play, and to say PLAYING after it.
const DLNA_START_WITHIN: Duration = Duration::from_secs(30);

async fn dlna(
    d: &Device,
    o: &Options,
    src: &Arc<dyn Source>,
    ui: &Arc<dyn Ui>,
    signals: &Arc<Signals>,
) -> Result<String, String> {
    use super::{dlna, live_ts};
    if o.sound_only {
        return Err(format!("{}: {}", d.name, dlna::NO_SOUND_ALONE));
    }
    let local = super::local_of(d).ok_or_else(|| format!("{}: {}", d.name, dlna::NOT_ON_LAN))?;
    let (width, height) = fit(src.screen(), MAX);
    let e = Encode {
        width,
        height,
        fps: live_ts::FPS,
        kbps: if o.kbps > 0 { o.kbps } else { live_ts::KBPS },
        baseline: false,
        buffered: true,
    };
    let sound = o.sound && aac::available();
    let idr = signals.clone();
    let live = Arc::new(live_ts::Live::new(
        sound,
        Box::new(move || idr.want_idr.store(true, Ordering::Relaxed)),
    ));
    let server = live_ts::Server::start(local, d.address, live.clone())
        .map_err(|e| format!("{}: {e}", d.name))?;
    eprintln!(
        "[luch-win] {}: the screen over DLNA as a live MPEG-TS at {} ({}x{}, {} kbit/s{})",
        d.name,
        server.url(),
        width,
        height,
        e.kbps,
        if sound { ", AAC" } else { "" }
    );
    // The picture and the sound run before the TV is told, so its first fetch finds a stream.
    let mut threads = Threads::default();
    let l = live.clone();
    let on: OnAu = Box::new(move |a: Au| l.video(&a.data, a.idr, a.pts_us));
    signals.pictured.store(true, Ordering::Relaxed);
    threads.add(src.picture(e, signals.clone(), on), "the picture")?;
    if sound {
        let mut enc = aac::Encoder::new()?;
        let (l, clock) = (live.clone(), src.clone());
        let mut raw = Vec::new();
        let on: OnPcm = Box::new(move |pcm: &[f32], at: u64| {
            crate::sound_format::to_s16le(pcm, &mut raw);
            for (f, pts, _) in enc.push(&raw, at, instant_of(&*clock, at)) {
                l.aac(&f, pts);
            }
        });
        threads.add(src.sound(signals.clone(), on), "the sound")?;
    }
    // A keyframe every GOP: a renderer that connects again (a probe, then the play) starts at once.
    let gop = {
        let s = signals.clone();
        tokio::spawn(async move {
            let mut t = tokio::time::interval(live_ts::GOP);
            while !s.stop.load(Ordering::Relaxed) {
                t.tick().await;
                s.want_idr.store(true, Ordering::Relaxed);
            }
        })
    };
    let title = format!("Luch: {}", o.host);
    let av = match dlna::play_live(d, server.url(), &title).await {
        Ok(av) => av,
        Err(e) => {
            gop.abort();
            threads.end(signals).await;
            return Err(e);
        }
    };
    showing(
        ui,
        signals,
        Step::Showing {
            way: Kind::Dlna,
            sound_only: false,
        },
    );
    let started = Instant::now();
    let (mut played, mut failures) = (false, 0);
    let mut tick = tokio::time::interval(DLNA_POLL);
    let end: Result<Option<String>, String> = loop {
        tokio::select! {
            _ = stopped_here(signals) => break Ok(None),
            _ = tick.tick() => {}
        }
        let fetched = server.fetches.load(Ordering::Relaxed) > 0;
        let (state, uri) = match dlna::live_state(&av).await {
            Ok(x) => {
                failures = 0;
                x
            }
            Err(e) => {
                failures += 1;
                if failures >= 3 {
                    eprintln!("[luch-win] DLNA: {e}");
                    break Ok(Some("the TV went away".into()));
                }
                continue;
            }
        };
        if !uri.is_empty() && !dlna::is_link(&uri, server.url()) {
            break Ok(Some("something else plays on the TV now".into()));
        }
        match state.as_str() {
            "PLAYING" => played = true,
            "ERROR" => break Err(format!("{} {}", d.name, dlna::LIVE_FAILED)),
            "STOPPED" | "NO_MEDIA_PRESENT" if played => break Ok(Some("stopped on the TV".into())),
            _ if started.elapsed() > DLNA_START_WITHIN && !fetched => {
                break Err(format!("{} {}", d.name, dlna::LIVE_UNFETCHED))
            }
            _ if started.elapsed() > DLNA_START_WITHIN && !played => {
                break Err(format!(
                    "{} {} (it says {state})",
                    d.name,
                    dlna::LIVE_FAILED
                ))
            }
            _ => {}
        }
    };
    eprintln!("[luch-win] {}: DLNA stream {:?}", d.name, live.counters);
    // Our end, or the TV's: it is stopped, so it does not sit on a stream that is gone.
    if !matches!(&end, Ok(Some(w)) if w.starts_with("stopped on") || w.starts_with("something else"))
    {
        let _ = av.call("Stop", &[("InstanceID", "0")]).await;
    }
    gop.abort();
    threads.end(signals).await;
    drop(server);
    end.map(|e| e.unwrap_or_else(|| "stopped".into()))
}

/// Asks the person, off the async threads. A code comes back as its digits alone (spaces and dashes typed between
/// them dropped); a password as typed.
async fn ask(ui: &Arc<dyn Ui>, c: Code) -> Option<String> {
    let ui = ui.clone();
    let typed = tokio::task::spawn_blocking(move || ui.code(c))
        .await
        .ok()
        .flatten()?;
    let typed = match c {
        Code::Digits(_) => typed.chars().filter(|c| !matches!(c, ' ' | '-')).collect(),
        // The window lets only a code that can be the TV's through; anything else is no code.
        Code::AirPlay { .. } => airplay::clean_code(&typed).ok()?,
        Code::Password => typed,
    };
    (!typed.trim().is_empty()).then_some(typed)
}

/// How many times a console asks for a code typed so that it cannot be the TV's.
pub const CONSOLE_TRIES: usize = 3;

/// A code typed in a console (`luch-win other`), read from `input` line by line: one that cannot be the TV's (letters,
/// too few or too many digits) is asked for again with why on `say`, at most CONSOLE_TRIES times; a password as typed.
/// None when the person gives up (an empty line, the end of the input) or the tries run out.
pub fn console_code(
    c: Code,
    input: &mut dyn std::io::BufRead,
    say: &mut dyn FnMut(String),
) -> Option<String> {
    for n in 1..=CONSOLE_TRIES {
        let mut line = String::new();
        if input.read_line(&mut line).ok()? == 0 || line.trim().is_empty() {
            return None;
        }
        let line = line.trim();
        let why = match c {
            Code::Password => return Some(line.into()),
            Code::AirPlay { .. } => match airplay::clean_code(line) {
                Ok(digits) => return Some(digits),
                Err(why) => format!(
                    "{why} ({} to {} digits)",
                    airplay::CODE_DIGITS.start(),
                    airplay::CODE_DIGITS.end()
                ),
            },
            Code::Digits(want) => {
                let digits: String = line.chars().filter(|c| !matches!(c, ' ' | '-')).collect();
                if digits.len() == want && digits.bytes().all(|b| b.is_ascii_digit()) {
                    return Some(digits);
                }
                format!("type the {want} digits shown on the TV")
            }
        };
        say(if n < CONSOLE_TRIES {
            format!("{why}: type it again")
        } else {
            format!("{why}: no more tries")
        });
    }
    None
}

// ---------- AirPlay ----------

/// The person closed the window that asks for the code an AirPlay TV shows, or its password, without one: their
/// answer, not a failure (pair.rs `persons_answer`; LUCH-4A).
pub const NO_CODE_ENTERED: &str = "no code was entered for";
pub const NO_PASSWORD_ENTERED: &str = "no password was entered for";

/// AirPlay TVs that locked pair-setup out after wrong codes, until when, and those a try goes to now (connecting,
/// a code waiting in the code window, the code typed being checked): nothing more goes to either meanwhile (LUCH-5J,
/// LUCH-6K). A second try while a code waits would make the TV show another one (and may count as a wrong code); one
/// while it is locked out would only lengthen the lockout.
static AIRPLAY_LOCKED: std::sync::Mutex<
    Option<std::collections::HashMap<String, std::time::Instant>>,
> = std::sync::Mutex::new(None);
static AIRPLAY_TRYING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// The last AirPlay pairings that failed at a step, as their words went out of `paired`: the tray says those in the
/// person's words even when no kind of its own names them (tvs::words::pair_step's generic one), and only those (a
/// Miracast failure's "(M6)" is another protocol's step).
static PAIRING_FAILED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// `words` of an AirPlay pairing that failed, kept when they name a step (`is_pairing_failure`).
fn pairing_failed(words: String) -> String {
    if ap::step_in(&words).is_some() {
        let mut f = held(&PAIRING_FAILED);
        if f.len() >= 8 {
            f.remove(0);
        }
        f.push(words.clone());
    }
    words
}

/// Whether `text` holds the words of an AirPlay pairing that failed at a step, as `paired` gave them.
pub fn is_pairing_failure(text: &str) -> bool {
    held(&PAIRING_FAILED)
        .iter()
        .any(|w| text.contains(w.as_str()))
}

/// A registry's lock, also after a panic elsewhere held it: what it keeps stays usable.
fn held<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// AirPlay TV `id` refuses new tries for `d` (as it said, at most an hour: hap::locked_out).
pub fn airplay_lock(id: &str, d: std::time::Duration) {
    let until = std::time::Instant::now()
        .checked_add(d)
        .unwrap_or_else(std::time::Instant::now);
    held(&AIRPLAY_LOCKED)
        .get_or_insert_with(Default::default)
        .insert(id.to_string(), until);
}

/// How long AirPlay TV `id` still refuses new tries, if it does.
fn airplay_locked_left(id: &str) -> Option<std::time::Duration> {
    let mut l = held(&AIRPLAY_LOCKED);
    let map = l.get_or_insert_with(Default::default);
    let until = *map.get(id)?;
    let now = std::time::Instant::now();
    if until > now {
        return Some(until - now);
    }
    map.remove(id);
    None
}

/// Why a try to AirPlay TV `id` (`name`) must not start now, in words: it is locked out for a while, or a try to it
/// goes on (its code waits in the window that asks for it). The tray says it instead of starting.
pub fn airplay_held(id: &str, name: &str) -> Option<String> {
    let trying = held(&AIRPLAY_TRYING);
    airplay_held_locked(id, name, &trying)
}

/// A try to AirPlay TV `id`, as long as it lives: none other starts meanwhile.
pub struct Trying(String);

/// Starts a try to AirPlay TV `id`, unless it is held (`airplay_held`): then why, and nothing is sent to it.
pub fn airplay_try(id: &str, name: &str) -> Result<Trying, String> {
    let mut t = held(&AIRPLAY_TRYING);
    if let Some(why) = airplay_held_locked(id, name, &t) {
        eprintln!("[luch-win] {name}: AirPlay: not tried, {why}");
        return Err(why);
    }
    t.push(id.to_string());
    Ok(Trying(id.to_string()))
}

/// `airplay_held` with the tries' registry already locked.
fn airplay_held_locked(id: &str, name: &str, trying: &[String]) -> Option<String> {
    if let Some(left) = airplay_locked_left(id) {
        return Some(format!("{name}: {}", Fail::Locked(left, None)));
    }
    trying.iter().any(|w| w == id).then(|| {
        format!(
            "{name}: connecting or pairing with it now (a code it shows is typed in the window that asks for it)"
        )
    })
}

impl Drop for Trying {
    fn drop(&mut self) {
        let mut w = held(&AIRPLAY_TRYING);
        if let Some(i) = w.iter().position(|x| *x == self.0) {
            w.remove(i);
        }
    }
}

/// An AirPlay refusal as words for the person.
fn refusal(name: &str, f: Fail) -> String {
    match f {
        f @ Fail::Locked(..) => format!("{name}: {f}"),
        Fail::Busy(None) => format!("{name} is busy with another AirPlay sender"),
        f @ Fail::Busy(Some(_)) => format!("{name}: {f}"),
        Fail::Refused(why) => format!("{name}: {why}"),
        Fail::Unpaired(why) => format!("{name} no longer knows this PC: {why}"),
        Fail::Code(_) | Fail::Password => format!("{name} wants to be paired"),
        Fail::Other(why) => format!("{name}: {why}"),
    }
}

/// Opens a session with `open`, pairing on the way as the device asks: the code it shows, or its password, typed
/// here and kept (airplay.json); a kept pairing it forgot is dropped and asked again once.
async fn paired<T, F, Fut>(
    t: &ap::Target,
    model: &str,
    id: &str,
    o: &Options,
    ui: &Arc<dyn Ui>,
    mut open: F,
) -> Result<T, String>
where
    F: FnMut(Auth) -> Fut,
    Fut: std::future::Future<Output = Result<T, Fail>>,
{
    // One try at a time to this TV, the code window and the check of the code typed included.
    let _trying = airplay_try(id, &t.name)?;
    let mut auth = airplay::auth(&o.dir, id);
    for _ in 0..3 {
        if let Some(left) = airplay_locked_left(id) {
            let e = Fail::Locked(left, None);
            eprintln!("[luch-win] {}: AirPlay: not tried, {e}", t.name);
            return Err(format!("{}: {e}", t.name));
        }
        let fail = match open(auth.clone()).await {
            Ok(x) => return Ok(x),
            Err(f) => f,
        };
        if let Fail::Locked(d, _) = &fail {
            airplay_lock(id, *d);
        }
        let pairing = match fail {
            Fail::Unpaired(why) if matches!(auth, Auth::Paired(_)) => {
                eprintln!(
                    "[luch-win] {}: its AirPlay pairing no longer works ({why}): forgotten",
                    t.name
                );
                let _ = airplay::forget(&o.dir, id);
                auth = Auth::None;
                continue;
            }
            Fail::Code(p) => {
                airplay::showed_code(id, true);
                let hint = airplay::code_hint(model, "", airplay::third_party(t.features));
                airplay_code(&t.name, id, hint, *p, ui).await?
            }
            Fail::Password => {
                airplay::showed_code(id, false);
                let pw = ask(ui, Code::Password)
                    .await
                    .ok_or_else(|| format!("{NO_PASSWORD_ENTERED} {}", t.name))?;
                match t.proto {
                    ap::Proto::AirPlay2 | ap::Proto::FairPlay => {
                        ap::pair_with_password(t, &pw).await
                    }
                    ap::Proto::Raop => {
                        airplay::save_password(&o.dir, id, &t.name, &pw)
                            .map_err(|e| e.to_string())?;
                        auth = airplay::auth(&o.dir, id);
                        continue;
                    }
                }
            }
            f => return Err(pairing_failed(refusal(&t.name, f))),
        };
        if let Err(Fail::Locked(d, _)) = &pairing {
            airplay_lock(id, *d);
        }
        let pairing = pairing.map_err(|e| pairing_failed(format!("{}: {e}", t.name)))?;
        airplay::save_pairing(&o.dir, id, &t.name, &pairing).map_err(|e| e.to_string())?;
        auth = Auth::Paired(pairing);
    }
    Err(format!("{} would not pair", t.name))
}

/// The longest a code typed waits for a TV still refusing tries (`PendingCode::wait_left`) before it goes; typed
/// while more is left, it is refused (the code window says so and stays open) and nothing goes to the TV.
pub const AIRPLAY_PAIR_WAITS: Duration = ap::FINISH_WAITS;

/// A code typed while AirPlay TV `name` refuses tries for `w` (HomeKit's backoff): kept, to be typed again then.
pub fn airplay_code_later(name: &str, w: Duration) -> String {
    format!(
        "{name} refuses tries for {}: then type the code on its screen again",
        ap::wait_words(w)
    )
}

/// The code AirPlay TV `name` shows, asked for and checked: the code on its screen stays the one asked for through a
/// backoff at M2 (`finish` giving it back with its wait), the window told the wait to count down; one typed before
/// the wait is over goes nowhere. Given up while the TV still refuses tries, it is left alone for the rest (`id`).
async fn airplay_code(
    name: &str,
    id: &str,
    hint: Option<usize>,
    mut p: ap::PendingCode,
    ui: &Arc<dyn Ui>,
) -> Result<Result<airplay::Pairing, Fail>, String> {
    loop {
        // Closed in its wait: the code went with the connection, and the TV still refuses tries that long.
        if let Some(w) = p.wait_left().filter(|_| p.closed()) {
            eprintln!(
                "[luch-win] {name}: AirPlay pairing: it ended the pairing while it refused tries"
            );
            return Ok(Err(Fail::Locked(w, Some(ap::Step::M2))));
        }
        let wait_s = p.wait_left().map_or(0, |w| w.as_secs_f64().ceil() as u64);
        let Some(code) = ask(ui, Code::AirPlay { hint, wait_s }).await else {
            if let Some(w) = p.wait_left() {
                airplay_lock(id, w);
            }
            eprintln!("[luch-win] {name}: AirPlay pairing given up");
            return Err(format!("{NO_CODE_ENTERED} {name}"));
        };
        if let Some(w) = p.wait_left().filter(|w| *w > AIRPLAY_PAIR_WAITS) {
            eprintln!(
                "[luch-win] {name}: AirPlay pairing: a code typed while the TV refuses tries, not sent: {}",
                airplay_code_later(name, w)
            );
            continue;
        }
        eprintln!("[luch-win] {name}: AirPlay pairing: the code typed goes to the TV");
        match p.finish(&code).await {
            Err(Fail::Code(again)) => p = *again,
            r => return Ok(r),
        }
    }
}

async fn airplay(
    d: &Device,
    info: &airplay::Info,
    o: &Options,
    src: &Arc<dyn Source>,
    ui: &Arc<dyn Ui>,
    signals: &Arc<Signals>,
) -> Result<String, String> {
    let t = airplay::target(d, info, &o.sender_id, &o.host)
        .ok_or_else(|| format!("{} cannot play from here", d.name))?;
    // A speaker plays the sound alone; a TV whose screen is not ours to show (FairPlay only) says why.
    let speaker = info.speaker(&d.model);
    if !o.sound_only && !speaker {
        if let Some(why) = info.no_screen() {
            return Err(format!("{}: {why}", d.name));
        }
    }
    let sound_only = o.sound_only || speaker;
    ui.step(Step::AllowOnTv);
    let (asks_tx, asks) = mpsc::channel(4);
    let stats: ap::Stats = Arc::default();
    let (pcm_tx, pcm_rx) = mpsc::channel::<Chunk>(64);
    let mut threads = Threads::default();
    let run = if sound_only {
        let s = paired(&t, &d.model, &d.id, o, ui, |auth| {
            let t = t.clone();
            async move { ap::Session::start(&t, &auth, &ap::Options::default()).await }
        })
        .await?;
        showing(
            ui,
            signals,
            Step::Showing {
                way: Kind::AirPlay,
                sound_only: true,
            },
        );
        threads.add(
            src.sound(signals.clone(), airplay_sound(pcm_tx, src.clone())),
            "the sound",
        )?;
        tokio::spawn(s.run(pcm_rx, asks, stats))
    } else {
        let link = paired(&t, &d.model, &d.id, o, ui, |auth| {
            let t = t.clone();
            async move { ap::link(&t, &auth).await }
        })
        .await?;
        let opt = airplay::screen::Options {
            audio: o.sound,
            ..Default::default()
        };
        let mut s = Screen::start(&t, link, &opt)
            .await
            .map_err(|f| refusal(&d.name, f))?;
        s.size = airplay_size(src.screen(), s.size, src.software_only());
        eprintln!(
            "[luch-win] {}: AirPlay mirroring ({}, {}x{} on a {}x{} screen, {} ms ahead)",
            d.name, s.how, s.size.0, s.size.1, s.canvas.width, s.canvas.height, s.latency.video_ms
        );
        showing(
            ui,
            signals,
            Step::Showing {
                way: Kind::AirPlay,
                sound_only: false,
            },
        );
        let e = Encode {
            width: s.size.0,
            height: s.size.1,
            fps: FPS,
            kbps: crate::quality::kbps(o.kbps, s.size),
            baseline: false,
            buffered: false,
        };
        let (frames_tx, frames) = mpsc::channel::<Frame>(8);
        let (clock, idr) = (src.clone(), signals.clone());
        let on: OnAu = Box::new(move |a: Au| {
            let f = Frame {
                at: instant_of(&*clock, a.pts_us),
                data: a.data,
            };
            // A full queue (a slow network): the frame goes, and the next keyframe mends it.
            if frames_tx.try_send(f).is_err() {
                idr.want_idr.store(true, Ordering::Relaxed);
            }
        });
        signals.pictured.store(true, Ordering::Relaxed);
        threads.add(src.picture(e, signals.clone(), on), "the picture")?;
        if o.sound {
            threads.add(
                src.sound(signals.clone(), airplay_sound(pcm_tx, src.clone())),
                "the sound",
            )?;
        }
        let idr = signals.clone();
        let keyframe = move || idr.want_idr.store(true, Ordering::Relaxed);
        let pcm = o.sound.then_some(pcm_rx);
        let again = o.cast_way.clone().map(|cast| {
            let (t, dir, id) = (t.clone(), o.dir.clone(), d.id.clone());
            Arc::new(move || {
                let (t, dir, id, cast) = (t.clone(), dir.clone(), id.clone(), cast.clone());
                Box::pin(async move {
                    crate::tvs::castv2::wake(&cast).await?;
                    eprintln!(
                        "[luch-win] {}: the TV ended AirPlay at once (asleep or a screensaver?); woke it through \
                         Cast, trying again",
                        t.name
                    );
                    let _trying = airplay_try(&id, &t.name)?;
                    ap::link(&t, &airplay::auth(&dir, &id))
                        .await
                        .map_err(|e| {
                            if let Fail::Locked(d, _) = &e {
                                airplay_lock(&id, *d);
                            }
                            e.to_string()
                        })
                }) as std::pin::Pin<Box<dyn std::future::Future<Output = Result<ap::Link, String>> + Send>>
            }) as airplay::screen::Again
        });
        let opt2 = opt.clone();
        let t2 = t.clone();
        tokio::spawn(async move {
            airplay::screen::run_waking(s, &t2, &opt2, again, frames, pcm, asks, keyframe, stats)
                .await
                .to_string()
        })
    };
    tokio::pin!(run);
    let end = tokio::select! {
        why = &mut run => Some(why.unwrap_or_else(|e| e.to_string())),
        _ = stopped_here(signals) => None,
    };
    let end = match end {
        // Stopped here: the capture ended first and the session with it.
        Some(_) if signals.stop.load(Ordering::Relaxed) => "stopped".into(),
        Some(why) => why,
        None => {
            let (tx, rx) = oneshot::channel();
            let _ = asks_tx.send((ap::Ask::Stop, tx)).await;
            let _ = tokio::time::timeout(Duration::from_secs(3), rx).await;
            let _ = tokio::time::timeout(Duration::from_secs(3), run).await;
            "stopped".into()
        }
    };
    threads.end(signals).await;
    Ok(end)
}

/// The sound into an AirPlay session: 48 kHz float resampled to 44.1 kHz, 16-bit big-endian stereo, in chunks timed
/// by their capture.
fn airplay_sound(tx: mpsc::Sender<Chunk>, clock: Arc<dyn Source>) -> OnPcm {
    let mut r = Resampler::default();
    Box::new(move |pcm: &[f32], at: u64| {
        let out = r.push(pcm);
        if out.is_empty() {
            return;
        }
        let mut be = Vec::with_capacity(out.len() * 2);
        for s in out {
            be.extend_from_slice(&s.to_be_bytes());
        }
        // A sound that cannot keep up is dropped, never waited for: the picture's thread is not held.
        let _ = tx.try_send(Chunk {
            pcm: be,
            at: instant_of(&*clock, at),
            delay: None,
        });
    })
}

/// 48 kHz to 44.1 kHz stereo, by cubic (Catmull-Rom) interpolation between the input's samples: the content above
/// 20 kHz that it folds is inaudible, and the session encodes the sound anyway.
#[derive(Default)]
pub struct Resampler {
    /// The last three input frames before the current block, and where the next output falls past the oldest kept.
    hist: Vec<[f32; 2]>,
    pos: f64,
}

const STEP: f64 = 48_000.0 / 44_100.0;

/// Catmull-Rom between `p1` and `p2` at `t`, as a 16-bit sample.
fn cubic(p0: f32, p1: f32, p2: f32, p3: f32, t: f32) -> i16 {
    let v = p1
        + 0.5
            * t
            * (p2 - p0
                + t * (2.0 * p0 - 5.0 * p1 + 4.0 * p2 - p3 + t * (3.0 * (p1 - p2) + p3 - p0)));
    (v.clamp(-1.0, 1.0) * 32767.0) as i16
}

impl Resampler {
    /// Interleaved float stereo at 48 kHz in, interleaved 16-bit stereo at 44.1 kHz out.
    pub fn push(&mut self, pcm: &[f32]) -> Vec<i16> {
        let mut x = std::mem::take(&mut self.hist);
        if x.is_empty() {
            // The first block: one frame before it, a copy of its first.
            x.push([
                pcm.first().copied().unwrap_or(0.0),
                pcm.get(1).copied().unwrap_or(0.0),
            ]);
            self.pos = 1.0;
        }
        x.extend_from_slice(pcm.as_chunks::<2>().0);
        let mut out = Vec::new();
        // Output at `pos` needs x[i-1..=i+2] with i = floor(pos).
        while self.pos + 2.0 < x.len() as f64 {
            let i = self.pos.floor() as usize;
            let t = (self.pos - i as f64) as f32;
            let w = &x[i - 1..i + 3];
            for c in [0, 1] {
                out.push(cubic(w[0][c], w[1][c], w[2][c], w[3][c], t));
            }
            self.pos += STEP;
        }
        // Keep what the next output needs: from i-1 on.
        let keep = (self.pos.floor() as usize).saturating_sub(1).min(x.len());
        self.pos -= keep as f64;
        self.hist = x.split_off(keep);
        out
    }
}

/// A made-up screen and sound, for the tests and `luch-win tv --test`: numbered access units at the asked rate,
/// each tenth a keyframe (or when one is asked), and a 440 Hz tone in 10 ms blocks.
pub struct Synthetic {
    start: Instant,
    /// What the picture was asked to be.
    pub asked: Mutex<Vec<Encode>>,
    /// The picture breaks off after this many frames, as a lost GPU or a failed encoder would.
    pub fail_after: Option<u64>,
    /// The sound breaks off after this many 10 ms blocks, as a lost audio device would.
    pub sound_fails_after: Option<u64>,
    /// The monitor is another session's (a move's old one, PROTOCOL.md 4p) until this long after the new TV took the
    /// show: meanwhile the picture is what `crate::pipeline::while_held` sends.
    pub held: Option<Duration>,
    /// The still pictures sent while held.
    pub stills: Arc<std::sync::atomic::AtomicU64>,
}

impl Default for Synthetic {
    fn default() -> Self {
        Synthetic {
            start: Instant::now(),
            asked: Mutex::new(Vec::new()),
            fail_after: None,
            sound_fails_after: None,
            held: None,
            stills: Default::default(),
        }
    }
}

impl Synthetic {
    /// An Annex-B access unit as an encoder gives it: SPS (High, level 4.0) and PPS before an IDR slice, else one
    /// slice; the slice's bytes carry `n`.
    pub fn au(n: u64, idr: bool) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, 0x09, 0xf0];
        if idr {
            v.extend_from_slice(&[0, 0, 0, 1, 0x67, 0x64, 0x00, 0x28, 0xac, 0xb2]);
            v.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xeb, 0xc3, 0xcb]);
            v.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]);
        } else {
            v.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9a]);
        }
        let len = if idr { 3000 } else { 600 };
        v.extend((0..len).map(|i| ((n as usize * 7 + i) % 251) as u8 | 1));
        v
    }
}

impl Source for Synthetic {
    fn now_us(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    fn screen(&self) -> (u32, u32) {
        (2560, 1440)
    }

    fn picture(
        &self,
        e: Encode,
        signals: Arc<Signals>,
        mut on: OnAu,
    ) -> Result<JoinHandle<()>, String> {
        self.asked.lock().unwrap().push(e);
        let (start, fail_after) = (self.start, self.fail_after);
        let (held, stills) = (self.held, self.stills.clone());
        Ok(std::thread::spawn(move || {
            if let Some(after) = held {
                // Free `after` once the new TV took the show (the old session lets go then).
                let mut taken: Option<Instant> = None;
                let free = crate::pipeline::while_held(
                    &signals,
                    Duration::from_secs(5),
                    || {
                        if signals.started.load(Ordering::Relaxed) {
                            let t = *taken.get_or_insert_with(Instant::now);
                            return Ok((t.elapsed() >= after).then_some(()));
                        }
                        Ok(None)
                    },
                    || {
                        stills.fetch_add(1, Ordering::Relaxed);
                        on(Au {
                            data: Self::au(0, true),
                            idr: true,
                            pts_us: start.elapsed().as_micros() as u64,
                        });
                        Ok(())
                    },
                );
                if !matches!(free, Ok(Some(()))) {
                    return;
                }
            }
            let every = Duration::from_micros(1_000_000 / e.fps.max(1) as u64);
            let mut n = 0u64;
            while !signals.stop.load(Ordering::Relaxed) {
                if fail_after == Some(n) {
                    signals.fail("Screen capture stopped: the graphics card was reset".into());
                    return;
                }
                let idr = n.is_multiple_of(10) || signals.want_idr.swap(false, Ordering::Relaxed);
                on(Au {
                    data: Self::au(n, idr),
                    idr,
                    pts_us: start.elapsed().as_micros() as u64,
                });
                n += 1;
                std::thread::sleep(every);
            }
        }))
    }

    fn sound(&self, signals: Arc<Signals>, mut on: OnPcm) -> Result<JoinHandle<()>, String> {
        let (start, fails_after) = (self.start, self.sound_fails_after);
        Ok(std::thread::spawn(move || {
            let mut i = 0u64;
            while !signals.stop.load(Ordering::Relaxed) {
                if fails_after == Some(i / 480) {
                    signals.fail("Sound capture stopped: the audio device was removed".into());
                    return;
                }
                let at = start.elapsed().as_micros() as u64;
                let block: Vec<f32> = (0..480)
                    .flat_map(|k| {
                        let v = (0.03
                            * (2.0 * std::f64::consts::PI * 440.0 * (i + k) as f64 / 48_000.0)
                                .sin()) as f32;
                        [v, v]
                    })
                    .collect();
                i += 480;
                on(&block, at);
                std::thread::sleep(Duration::from_millis(10));
            }
        }))
    }
}

#[cfg(test)]
mod tests;
