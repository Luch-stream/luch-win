//! Several TVs at once (PROTOCOL.md 4k), as luchd's groups and the Mac's Play on Several TVs: one capture and one
//! encoder, the same picture and sound to every member of the role that wants it, each over its own socket and
//! sealed with its own key. Every packet carries the playout delay D the policy (sync.rs) chooses from the members'
//! stats, and the clock requests each member sends to its media socket are answered from the pts clock, so all of
//! them present each frame at pts + D: the sound of several rooms together, or a picture with its speakers.
//!
//! A member that leaves (its Back, its screen closed) is dropped and the others play on; the last one out ends the
//! group, as does Stop, which stops every member.
//!
//! AirPlay devices are members too, as speakers (tvs/airplay/group.rs): the group's sound before its encoder goes to
//! each with the moment it plays at, pts + D plus its own offset; they ask D for at least their buffer.
//!
//! With `here`, this PC's own speakers are a member too (speakers.rs): the apps' sound is played here at the same
//! pts + D, calibrated with the others; the picture on this PC's own screen stays ahead, it is the source.

use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use luch_proto::{control, session, wire};
use serde_json::{json, Value};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use super::{host_name, media, mf, sender_id, sound, sys, Picture};
use crate::cli::Options;
use crate::control::{Channel, PairUi, Target};
use crate::pipeline::{Clock, Signals};
use crate::settings::LowLatency;
use crate::sync::{self, Mode, Role};
use crate::tx::{open_udp, Tx};

/// A receiver to play to, and what it presents.
#[derive(Clone, Debug)]
pub struct Member {
    pub target: Target,
    pub role: Role,
}

/// One member while the group plays: its control channel's writer, what it said last, and whether it is still in.
struct Playing {
    id: String,
    name: String,
    role: Role,
    ctl: crate::control::Stream,
    signals: Arc<Signals>,
    report: Arc<Mutex<sync::Report>>,
    route: Option<String>,
    present: bool,
    /// It plays the calibration's sweeps (`sync.probe` in its welcome).
    probe: bool,
}

/// What the group says to its person while it plays (a calibration's outcome).
pub type Say = Arc<dyn Fn(&str) + Send + Sync>;

/// Plays to `members` until `signals.stop` or until every member has left. `sound_only`: no picture captured at all
/// (Music in Every Room); `here`: this PC's speakers play in step too. The members that cannot be reached or refuse
/// are left out, with a note; at least one must play.
#[allow(clippy::too_many_arguments)]
pub fn run(
    members: &[Member],
    airplay: &[crate::tvs::Device],
    mode: Mode,
    sound_only: bool,
    here: bool,
    o: &Options,
    signals: Arc<Signals>,
    ui: &mut dyn PairUi,
    say: Say,
) -> Result<(), String> {
    sys::dpi_aware();
    // SAFETY: once per thread, before any COM call.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|e| format!("CoInitializeEx: {e}"))?;
    let _session = sys::SessionGuard::start();
    let _mmcss = sys::Mmcss::capture();
    let with_video = !sound_only && members.iter().any(|m| m.role.video());
    let (pic, first) = match with_video {
        true => {
            let (p, c) = Picture::with_capture(o)?;
            (Some(p), Some(c))
        }
        false => (None, None),
    };
    let screen = first.as_ref().map(crate::pipeline::Capture::size);
    let mut first = first;

    // Every member's channel, paired as for one TV.
    let (id, host) = (sender_id(), host_name());
    let mut chans: Vec<(Member, Channel)> = Vec::new();
    let mut left_out: Vec<String> = Vec::new();
    for m in members {
        let role = if sound_only { Role::Audio } else { m.role };
        let want: &[&str] = if role.video() {
            &["mirror"]
        } else {
            &["audio"]
        };
        let ch = if o.guest {
            Channel::open(m.target.to, o.from, &id, &host, want)
        } else {
            Channel::connect(
                &m.target,
                o.from,
                &id,
                &host,
                want,
                crate::control::Unpaired::Pair,
                ui,
            )
        };
        match ch {
            Ok(ch) if !role.video() && !modes(&ch.welcome).contains(&"audio".to_string()) => {
                left_out.push(format!("{}: cannot play sound only", m.target.name))
            }
            Ok(ch) => chans.push((
                Member {
                    target: m.target.clone(),
                    role,
                },
                ch,
            )),
            Err(e) => left_out.push(format!("{}: {e}", m.target.name)),
        }
    }
    // The AirPlay speakers, each through its pairing kept from when it played this PC's sound (or a transient one).
    let da = Arc::new(AtomicU16::new(0));
    let speakers = crate::tvs::airplay::group::Speakers::new(da.clone())?;
    let dir = crate::pair::config_dir().map_err(|e| e.to_string())?;
    for d in airplay {
        let crate::tvs::Control::AirPlay(info) = &d.control else {
            left_out.push(format!("{}: not an AirPlay device", d.name));
            continue;
        };
        let Some(t) = crate::tvs::airplay::target(d, info, &id, &host) else {
            left_out.push(format!("{}: plays no sound we can send", d.name));
            continue;
        };
        let auth = crate::tvs::airplay::auth(&dir, &d.id);
        use crate::tvs::airplay::session::Fail;
        match speakers.open(&d.id, &t, &auth, 0.0) {
            Ok(()) => eprintln!("[luch-win] group: {} plays the sound over AirPlay", d.name),
            Err(f @ (Fail::Code(_) | Fail::Password | Fail::Unpaired(_))) => left_out.push({
                // A code shown: its next try goes straight to it (airplay::showed_code).
                match f {
                    Fail::Code(_) => crate::tvs::airplay::showed_code(&d.id, true),
                    Fail::Password => crate::tvs::airplay::showed_code(&d.id, false),
                    _ => {}
                }
                format!(
                    "{}: wants to be paired first: play this PC's sound on it alone once",
                    d.name
                )
            }),
            Err(e) => left_out.push(format!("{}: {e}", d.name)),
        }
    }
    for why in &left_out {
        eprintln!("[luch-win] left out of the group: {why}");
    }
    if chans.is_empty() && speakers.members().is_empty() {
        return Err(format!("no TV of the group plays: {}", left_out.join("; ")));
    }

    // One picture for all: the best codec every TV of the picture takes (codec.rs), the smallest size any of them
    // asks for.
    let video_tvs: Vec<&Value> = chans
        .iter()
        .filter(|(m, _)| m.role.video())
        .map(|(_, c)| &c.welcome)
        .collect();
    let mut enc = None;
    let mut video = None;
    let mut picture_settings = None;
    if let (Some(pic), Some(screen), false) = (&pic, screen, video_tvs.is_empty()) {
        // Then what they take only from another GPU's encoders; the first whose encoder starts (ladder.rs).
        let codecs = crate::ladder::codecs(
            crate::codec::common_ranked(&video_tvs, &o.codec, &mf::encoders(pic.vendor)),
            crate::codec::common_ranked(
                &video_tvs,
                &o.codec,
                &mf::encoders(crate::settings::Vendor::Other),
            ),
        );
        // Each rung sized for its own codec, the smallest any TV asks for (quality::picture).
        let ask = crate::quality::Ask {
            size: o.size.as_deref(),
            quality: o.quality,
            fps: session::FPS,
            own: Some(screen),
            window: pic.window.map(|_| screen),
        };
        let settings_of = |r: &crate::ladder::Rung| {
            let (w, h) = crate::quality::picture(&video_tvs, &ask, r.codec, r.software);
            let mut s = LowLatency::new(w, h, session::FPS, r.codec);
            s.kbps = crate::quality::kbps(o.kbps, (w, h));
            s
        };
        let e = mf::MfEncoder::first_of(
            &pic.dev,
            &pic.ctx,
            screen,
            &settings_of,
            pic.vendor,
            &codecs,
            &[],
        )
        .map_err(|e| format!("encoder: {e}"))?;
        let settings = settings_of(&e.rung());
        let (w, h) = (settings.width, settings.height);
        let codec = e.codec().mime();
        eprintln!(
            "[luch-win] group: {}x{} -> {w}x{h} {codec} {} kbit/s with {}",
            screen.0,
            screen.1,
            settings.kbps,
            crate::pipeline::Encoder::name(&e)
        );
        enc = Some(e);
        picture_settings = Some(settings);
        video = Some(control::Video {
            codec,
            width: w,
            height: h,
            fps: session::FPS,
        });
    }

    // The group's identity, and D for each kind, shared by every member's stream of that kind.
    let gid = uuid::Uuid::new_v4().to_string();
    let timeline = uuid::Uuid::new_v4().as_u128() as u32;
    let dv = Arc::new(AtomicU16::new(0));
    let clock = Arc::new(sys::Qpc::new());
    let base = clock.now_us();
    let now: sync::Now = {
        let clock = clock.clone();
        Arc::new(move || Some(clock.now_us().saturating_sub(base)))
    };
    let qos = sys::Qos::new();
    let video_sinks: sound::Sinks = Arc::new(Mutex::new(Vec::new()));
    let audio_sinks: sound::Sinks = Arc::new(Mutex::new(Vec::new()));
    let clock_stop = Arc::new(AtomicBool::new(false));
    let mut clocks = Vec::new();
    let mut playing: Vec<Playing> = Vec::new();
    // The members' answers to a calibration's probes, from their channels' readers.
    let inbox = Arc::new(crate::calibrate::Inbox::default());
    // One sound for all, as one picture: the format every member with sound plays (sound_format.rs), in the
    // first one's order unless the person chose one; a member that plays none of it goes without sound.
    let sound_codec = crate::sound_format::agree(
        o.sound_format,
        &chans
            .iter()
            .filter(|(m, _)| m.role.audio())
            .map(|(_, ch)| crate::sound_format::plays(&ch.welcome))
            .collect::<Vec<_>>(),
    )
    .unwrap_or(crate::sound_format::OPUS);
    let sound_block = crate::sound_format::start_block(sound_codec);
    // Copies of earlier frames only if every member with sound reads them: one stream for all.
    let sound_red = crate::sound_format::redundant(
        sound_codec,
        chans
            .iter()
            .filter(|(m, ch)| {
                m.role.audio() && crate::sound_format::plays(&ch.welcome).contains(&sound_codec)
            })
            .map(|(_, ch)| &ch.welcome),
    );
    for (m, mut ch) in chans {
        // The TV's own name, rather than the address a command line gave.
        let tv = ch.welcome["name"]
            .as_str()
            .unwrap_or(&m.target.name)
            .to_string();
        let capable = sync::capable(&ch.welcome);
        let sounds =
            m.role.audio() && crate::sound_format::plays(&ch.welcome).contains(&sound_codec);
        if m.role.audio() && !sounds {
            if !m.role.video() {
                eprintln!("[luch-win] left out of the group: {tv}: plays no {sound_codec}");
                continue;
            }
            eprintln!("[luch-win] group: {tv} plays no {sound_codec}: no sound for it");
        }
        let mut start = sync::member_start(
            video.as_ref(),
            sounds.then_some(&sound_block),
            m.role,
            (gid.as_str(), timeline, mode),
            o.watch_device,
        );
        crate::color::stamp(&mut start, &ch.welcome);
        let started = ch.start_with(&start, &mut || ui.asking_on_tv(&tv));
        ui.answered(&tv);
        let ready = match started {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[luch-win] left out of the group: {tv}: {e}");
                continue;
            }
        };
        // To the TV as reached (a zoneless link-local address with its scope), from the control connection's own
        // address (PROTOCOL.md 4), in its family.
        let ip = ch.peer();
        let local = super::from_local(ch.local_addr().ok(), o.from);
        // D > 0 only to a receiver that plays at pts + D: an older one plays at once (PROTOCOL.md 4k).
        let delay = |d: &Arc<AtomicU16>| {
            if capable {
                d.clone()
            } else {
                Arc::new(AtomicU16::new(0))
            }
        };
        let open = |port: u16| -> Result<std::net::UdpSocket, String> {
            open_udp(local, {
                let mut to = ip;
                to.set_port(port);
                to
            })
            .map_err(|e| format!("udp: {e}"))
        };
        let member_id = if m.target.id.is_empty() {
            ch.welcome["id"].as_str().unwrap_or(&tv).to_string()
        } else {
            m.target.id.clone()
        };
        // The clock requests come to the sound's socket when it has one, else to the picture's.
        let mut clock_sock = None;
        if m.role.video() && ready.video_port > 0 && video.is_some() {
            let s = open(ready.video_port)?;
            if let Some(q) = &qos {
                q.add(&s, false);
            }
            clock_sock = s.try_clone().ok();
            let tx = Tx::new(s, wire::KIND_VIDEO)
                .sealed(ready.key.as_deref())
                .in_group(delay(&dv));
            video_sinks.lock().unwrap().push((member_id.clone(), tx));
        }
        if sounds && ready.audio_port > 0 {
            let s = open(ready.audio_port)?;
            if let Some(q) = &qos {
                q.add(&s, true);
            }
            clock_sock = s.try_clone().ok();
            let tx = Tx::new(s, wire::KIND_AUDIO)
                .sealed(ready.key.as_deref())
                .in_group(delay(&da))
                .redundant(sound_red, luch_proto::session::AUDIO_FRAME_MS);
            audio_sinks.lock().unwrap().push((member_id.clone(), tx));
        }
        if let Some(s) = clock_sock.filter(|_| capable) {
            clocks.push(sync::answer_clock(s, now.clone(), clock_stop.clone()));
        }
        let report = Arc::new(Mutex::new(sync::Report::default()));
        let member_signals = Arc::new(Signals::default());
        let r = report.clone();
        let probe = ch.welcome["sync"]["probe"] == true;
        let (inbox, who) = (inbox.clone(), member_id.clone());
        // Its levels and what it shows for the tray (PROTOCOL.md 4e, 4o).
        let levels_key = crate::levels::key(&m.target.to);
        crate::levels::board().welcome(&levels_key, &ch.welcome);
        let ctl = match ch.follow(member_signals.clone(), move |v: &Value| {
            match v["t"].as_str() {
                Some("stats") => *r.lock().unwrap() = sync::Report::from_stats(v),
                Some("media_key") => media::press(v["key"].as_str().unwrap_or("")),
                Some("probe_done") => inbox.put(&who, v),
                Some("error") if v["for"] != "media_cmd" => inbox.put(&who, v),
                _ => crate::show::session_heard(&levels_key, v),
            }
        }) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[luch-win] left out of the group: {tv}: {e}");
                continue;
            }
        };
        eprintln!(
            "[luch-win] group: {tv} plays {}{}",
            m.role.wire(),
            if capable {
                ""
            } else {
                " (not in step: an older receiver)"
            }
        );
        playing.push(Playing {
            id: member_id,
            name: tv,
            role: m.role,
            ctl,
            signals: member_signals,
            report,
            route: None,
            present: true,
            probe,
        });
    }
    if playing.is_empty() && speakers.members().is_empty() {
        return Err("no TV of the group answered its start".into());
    }

    // This PC's speakers, a member that plays the apps' sound at the group's D (Windows 10 2004 and later).
    let here = if !here {
        None
    } else if super::speakers::available() {
        eprintln!("[luch-win] group: this PC's speakers play in step");
        Some(super::speakers::Here::new(da.clone(), base))
    } else {
        say("This PC's speakers cannot play in step on this Windows (it needs Windows 10 version 2004 or later)");
        None
    };
    let player = here.as_ref().map(|h| h.start());
    let sound_stop = Arc::new(AtomicBool::new(false));
    let tap: Option<sound::Tap> = (!speakers.members().is_empty()).then(|| {
        let (speakers, clock) = (speakers.clone(), clock.clone());
        Arc::new(move |pcm: &[f32], at_us: u64| {
            // The block's moment on the monotonic clock, from the QPC read now.
            let ago = clock.now_us().saturating_sub(at_us);
            let at = Instant::now()
                .checked_sub(Duration::from_micros(ago))
                .unwrap_or_else(Instant::now);
            speakers.feed(pcm, at);
        }) as sound::Tap
    });
    let sound = if audio_sinks.lock().unwrap().is_empty() && here.is_none() && tap.is_none() {
        None
    } else {
        match sound::send_many(
            sound_codec,
            audio_sinks.clone(),
            None,
            base,
            here.clone(),
            tap,
            sound_stop.clone(),
        ) {
            Ok(t) => Some(t),
            Err(e) => {
                eprintln!("[luch-win] no sound: {e}");
                None
            }
        }
    };

    // The members' keyframe requests and departures, and D once a second, on a thread of their own.
    let playing = Arc::new(Mutex::new(playing));
    let watcher = {
        let (playing, signals, video_sinks, audio_sinks, here, speakers) = (
            playing.clone(),
            signals.clone(),
            video_sinks.clone(),
            audio_sinks.clone(),
            here.clone(),
            speakers.clone(),
        );
        let (dv, da) = (dv.clone(), da.clone());
        std::thread::spawn(move || {
            let mut policy = sync::Policy::new(mode, sync::TOLERANCE_MS, sync::FLOOR_MS);
            let started = Instant::now();
            let mut next_tick = Instant::now();
            while !signals.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(20));
                let mut all = playing.lock().unwrap();
                for p in all.iter_mut().filter(|p| p.present) {
                    if p.signals.want_idr.swap(false, Ordering::Relaxed) {
                        signals.want_idr.store(true, Ordering::Relaxed);
                    }
                    if p.signals.stop.load(Ordering::Relaxed) {
                        p.present = false;
                        video_sinks.lock().unwrap().retain(|s| s.0 != p.id);
                        audio_sinks.lock().unwrap().retain(|s| s.0 != p.id);
                        eprintln!("[luch-win] group: {} left", p.name);
                    }
                }
                for (_, why) in speakers.gone() {
                    eprintln!("[luch-win] group: an AirPlay speaker left ({why})");
                }
                if !all.iter().any(|p| p.present) && speakers.members().is_empty() {
                    eprintln!("[luch-win] group: the last TV left");
                    signals.stop.store(true, Ordering::Relaxed);
                    break;
                }
                if Instant::now() < next_tick {
                    continue;
                }
                next_tick += Duration::from_secs(1);
                let live: Vec<(Role, sync::Report)> = all
                    .iter()
                    .filter(|p| p.present)
                    .map(|p| (p.role, p.report.lock().unwrap().clone()))
                    .collect();
                let video_pts: Vec<f64> = live
                    .iter()
                    .filter(|(r, _)| r.video())
                    .filter_map(|(_, r)| r.video_pts_ms)
                    .collect();
                let mut need: Vec<f64> = live
                    .iter()
                    .filter(|(r, _)| mode == Mode::Watching || r.audio())
                    .filter_map(|(_, r)| r.need_ms)
                    .collect();
                need.extend(here.as_ref().and_then(|h| h.need_ms()));
                need.extend(speakers.need_ms());
                let (v, a) = policy.update(started.elapsed().as_secs_f64(), &video_pts, &need);
                dv.store(sync::header_units(v), Ordering::Relaxed);
                da.store(sync::header_units(a), Ordering::Relaxed);
                // A new output route (a soundbar turned on): its preset correction, at once.
                for p in all.iter_mut().filter(|p| p.present) {
                    let r = p.report.lock().unwrap().clone();
                    if let Some(route) = r.route.filter(|rt| p.route.as_ref() != Some(rt)) {
                        let ms = sync::route_preset_ms(&route, r.audio_ms);
                        let _ = p.ctl.write_line(&json!({"t": "offset", "ms": ms}));
                        p.route = Some(route);
                    }
                }
            }
        })
    };

    // A calibration with the microphone when asked for (the tray, `--calibrate`), while the group plays on.
    let calibrator = {
        let (playing, signals, da, clock, inbox, here) = (
            playing.clone(),
            signals.clone(),
            da.clone(),
            clock.clone(),
            inbox.clone(),
            here.clone(),
        );
        std::thread::spawn(move || {
            while !signals.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
                if !signals.calibrate.swap(false, Ordering::Relaxed) {
                    continue;
                }
                let mut members: Vec<crate::calibrate::Member> = playing
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|p| p.present && p.role.audio() && p.probe)
                    .map(|p| {
                        let ctl = p.ctl.clone();
                        crate::calibrate::Member {
                            id: p.id.clone(),
                            name: p.name.clone(),
                            send: Box::new(move |v| ctl.write_line(v).is_ok()),
                        }
                    })
                    .collect();
                if let Some(h) = &here {
                    members.push(h.member(&host_name(), inbox.clone()));
                }
                say(&format!(
                    "calibrating {} receivers with the microphone: keep the room quiet",
                    members.len()
                ));
                let now = || clock.now_us().saturating_sub(base) as i64;
                let d = || da.load(Ordering::Relaxed) as f64 / 10.0;
                let sleep = |us: i64| std::thread::sleep(Duration::from_micros(us.max(0) as u64));
                let g = crate::calibrate::Group {
                    members: &members,
                    inbox: &inbox,
                    now_us: &now,
                    d_ms: &d,
                    sleep_us: &sleep,
                };
                let mut mic = super::calibrate::Wasapi::new(base);
                match crate::calibrate::run(&g, &mut mic, &crate::calibrate::STANDARD) {
                    Ok(out) => {
                        let lines: Vec<String> = out.iter().map(|o| o.line()).collect();
                        say(&lines.join("\n"));
                    }
                    Err(e) => say(&format!("calibration: {e}")),
                }
            }
        })
    };

    let result = match (pic, enc, picture_settings) {
        (Some(pic), Some(mut enc), Some(settings)) => {
            let sinks = video_sinks.clone();
            // An encoder that refuses or breaks: the next one of the same codec goes on from a keyframe; every
            // member would need a new start for another, so the group ends then.
            match first.take() {
                Some(first) => super::pump_one_codec(
                    o,
                    pic,
                    first,
                    &mut enc,
                    &settings,
                    &*clock,
                    session::FPS,
                    &signals,
                    |p, at, host| {
                        let flags = if p.idr { wire::F_IDR } else { 0 };
                        for (_, tx) in sinks.lock().unwrap().iter_mut() {
                            tx.send_frame(&p.data, flags, at.saturating_sub(base), host);
                        }
                    },
                ),
                None => Err("no capture".into()),
            }
            .map(|_| ())
        }
        _ => {
            while !signals.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(100));
            }
            Ok(())
        }
    };
    signals.stop.store(true, Ordering::Relaxed);
    sound_stop.store(true, Ordering::Relaxed);
    clock_stop.store(true, Ordering::Relaxed);
    if let Some(t) = sound {
        let _ = t.join();
    }
    // The apps are put back as they were once the sound's thread ends; then the player here stops.
    if let Some(h) = &here {
        h.stop();
    }
    if let Some(t) = player {
        let _ = t.join();
    }
    let _ = watcher.join();
    let _ = calibrator.join();
    for t in clocks {
        let _ = t.join();
    }
    speakers.stop_all();
    // Stop on all: every member still playing is told.
    for p in playing.lock().unwrap().iter().filter(|p| p.present) {
        let _ = p.ctl.write_line(&json!({"t": "stop"}));
    }
    eprintln!("[luch-win] group ended");
    result
}

fn modes(welcome: &Value) -> Vec<String> {
    welcome["modes"]
        .as_array()
        .map(|m| {
            m.iter()
                .filter_map(|x| x.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}
