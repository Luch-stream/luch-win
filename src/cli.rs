//! Command line of `luch-win`. Discovery (mDNS) comes later; for now the receiver's address is given.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use crate::shell;

pub const USAGE: &str = "usage: luch-win                 Luch in the notification area (a double click)
       luch-win list [--scan]   the receivers on this network (--scan: ask every address, not mDNS)
       luch-win add LINK|IP[:PORT]   add a TV by the link of its QR code (luch://connect?...) or its address
       luch-win sound --to IP   the TV as this PC's speaker, no picture
       luch-win volume up|down|mute|unmute|0..100 --to IP      the TV's volume
       luch-win sleep --to IP   turn the TV off
       luch-win browser install|uninstall [--all-users]   the browser extension's link to this program
                                (Chrome, Edge, Brave, Vivaldi, Chromium, Firefox; for this user, or as an
                                administrator for every user: the installer does that)
       luch-win windows         the windows --window can show (handle and title)
       luch-win update [--check]   install the newest release (the installed copy; Windows asks once), or only
                                say whether there is one
       luch-win reports [--log [--keep-names]]   the TVs' problem reports: asked of the paired TVs found, then
                                listed; --log: each paired TV's own log too, saved as a text file (addresses and
                                names replaced unless --keep-names)
       luch-win report [--file FILE]... [--join REPORT_ID] TEXT   report a problem to the developers: TEXT (what
                                went wrong), this PC's facts and the paired TVs' logs and reports in a zip, and the
                                files given; --join: add to a TV's report (its id, 32 hex digits). Says the number
                                (LUCH-...) and the files that did not go; a build without a report address only
                                saves the zip
       luch-win wake [TV [set mac|ble VALUE]]   turn a TV on (its name, id or last address); alone: the TVs known
       luch-win [mirror] --to IP[:PORT] [--from LOCAL_IP] [--output N] [--codec avc|hevc|av1] [--quality auto|720p|1080p|2k|4k] [--bitrate KBPS|NM] [--size WxH|auto] [--window TITLE|HWND] [--latency] [--watch-device] [--input] [--guest] [--no-sound] [--sound-format auto|opus|pcm]
       luch-win group IP[=video|audio|both] IP[=ROLE]... [--airplay NAME|ID]... [--music] [--mode watch|interactive] [--calibrate] [--here] [mirror options]
                                several TVs at once, in step (the first shows the picture and its sound; the
                                others are its speakers unless given a role; --music: this PC's sound on all;
                                --calibrate: once playing, each one's sound delay measured with the microphone;
                                --here: this PC's own speakers in step too, one TV is then enough; --airplay:
                                an AirPlay speaker or TV, by its name or id as `tvs` lists it, plays the sound)
       luch-win cast --to IP[:PORT] [--from LOCAL_IP] FILE...   photos (a slideshow), a video, a sound or a PDF
       luch-win tvs             the TVs without Luch on this network (Google Cast, AirPlay, DLNA, Miracast)
       luch-win play TV FILE...|LINK [--interval S] [--way cast|dlna|airplay]   a video, a sound, photos or a
                                link played by a TV without Luch itself (its name, id or address), until it ends;
                                a TV with Luch too by its other ways
       luch-win playing [TV] pause|play|toggle|seek S|next|prev|stop|state|volume 0..100|louder|quieter|mute|unmute
                                tell a running play what to do (its TV when several play)
       luch-win present --to IP[:PORT] FILE...   a PDF (its notes from a .pdfpc beside it) or photos as slides, the
                                presenter view in the browser here: next slide, notes, timer, laser, ink, black
       luch-win install-shell [--to IP[:PORT] [--name NAME]]   Show on TV in Explorer's menu and in Send To
       luch-win uninstall-shell
       luch-win web [--port N] [--bind IP] [mirror options]   a browser as the receiver: https://THIS-PC:47801/
                                in any browser on the LAN shows this screen (a new browser is allowed here)
       luch-win receive [--name NAME] [--port N] [--tls-port N] [--media-port N] [--no-announce] [--prefer-pcm]   this PC as a
                                receiver: another computer's screen and sound shown here (--media-port: fixed UDP
                                ports N and N+1; --prefer-pcm: senders asked for the sound uncompressed)
       luch-win ask [NAME]      ask another device for its screen, shown on this PC (its name or a part of it, or
                                its id); alone: the devices that can be asked
  --quality: the height sent, in the TV's aspect (auto: the TV's screen); --size beats it. --bitrate: kbit/s, or
  20M for Mbit/s; automatic by default (it grows with the size).
  --window: one window alone (its title, or a part of it only one window has; or its handle), at its own size.
  --latency: the latency lab: a page here that counts this screen's refreshes, the TV's own pattern over the picture.
  --input: let the TV's touch screen, keyboard and mouse control this PC (when the TV offers it).
  --watch-device: watch the TV's heat (a badge on a hot TV; off by default).
  --sound-format: the sound as Opus or as raw PCM (no compression: more bits, no codec delay); auto: what the TV
  lists first (PCM for one without Opus). A TV that does not play the chosen one gets the other.
  The first time, the TV shows a code to type here (pairing); then it lets this PC in by itself. --guest: no
  pairing, the TV asks its person to Allow this PC each time. install-shell adds a receiver
  each time it is run with --to; without, it writes the menus again (after luch-win.exe was moved).";

/// `report`: what went wrong, the files attached, the TV's report joined.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Report {
    pub text: String,
    pub files: Vec<String>,
    /// A TV's report id (32 lowercase hex digits).
    pub join: Option<String>,
}

impl Report {
    /// What the report says of the TV it joins (its name is not known here, nor written): Some with `--join`.
    pub fn joins(&self) -> Option<&'static str> {
        self.join.as_ref().map(|_| "a TV")
    }
}

fn report(args: &[String]) -> Result<Report, String> {
    let mut r = Report::default();
    let mut words = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--file" => r
                .files
                .push(it.next().ok_or("--file needs a file")?.clone()),
            "--join" => {
                let id = it.next().ok_or("--join needs a report id")?.to_lowercase();
                if !luch_proto::report_files::is_report_id(&id) {
                    return Err(format!("not a report id (32 hex digits): {id}"));
                }
                r.join = Some(id);
            }
            "--" => words.extend(it.by_ref().cloned()),
            o if o.starts_with("--") => return Err(format!("unknown option {o}\n{USAGE}")),
            o => words.push(o.to_string()),
        }
    }
    r.text = words.join(" ");
    if r.text.trim().is_empty() {
        return Err(format!("say what went wrong\n{USAGE}"));
    }
    Ok(r)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cast {
    pub to: SocketAddr,
    pub from: Option<IpAddr>,
    pub files: Vec<String>,
    /// Started from Explorer's menu or Send To: no console, refusals in a message box, one selection gathered.
    pub shell: bool,
}

/// `play`: what a TV without Luch plays itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Play {
    /// Its name, its row's id ("dlna:...", "cast:..."), or its address.
    pub tv: String,
    /// This PC's files, or one link.
    pub items: Vec<String>,
    /// Several photos turn by themselves every so many seconds.
    pub interval: Option<u32>,
    /// The way to take ("cast", "dlna", "airplay"); its best for links otherwise.
    pub way: Option<String>,
}

/// `playing [TV] ACTION [VALUE]`.
fn playing(args: &[String]) -> Result<Command, String> {
    use serde_json::json;
    const ACTIONS: [&str; 13] = [
        "pause", "play", "toggle", "seek", "next", "prev", "stop", "state", "volume", "louder",
        "quieter", "mute", "unmute",
    ];
    let (tv, rest) = match args.first() {
        Some(a) if !ACTIONS.contains(&a.as_str()) => (Some(a.clone()), &args[1..]),
        _ => (None, args),
    };
    let what = rest
        .first()
        .ok_or(format!("playing: what? {}\n{USAGE}", ACTIONS.join(", ")))?;
    let value = || rest.get(1).ok_or(format!("{what} needs a value"));
    let ask = match what.as_str() {
        "seek" => {
            let s: f64 = value()?.parse().map_err(|_| "seek: seconds")?;
            json!({"do": "seek", "pos": s})
        }
        "volume" => {
            let v: u8 = value()?
                .parse()
                .ok()
                .filter(|v| *v <= 100)
                .ok_or("volume: 0 to 100")?;
            json!({"t": "volume", "level": v})
        }
        "louder" => json!({"t": "volume", "step": 1}),
        "quieter" => json!({"t": "volume", "step": -1}),
        "mute" => json!({"t": "volume", "muted": true}),
        "unmute" => json!({"t": "volume", "muted": false}),
        a if ACTIONS.contains(&a) => json!({ "do": a }),
        a => return Err(format!("playing: {a}? {}", ACTIONS.join(", "))),
    };
    if rest.len()
        > if ["seek", "volume"].contains(&what.as_str()) {
            2
        } else {
            1
        }
    {
        return Err(format!("playing {what}: too much"));
    }
    Ok(Command::Playing { tv, ask })
}

fn play(args: impl IntoIterator<Item = String>) -> Result<Play, String> {
    let (mut tv, mut items, mut interval, mut way) = (None, Vec::new(), None, None);
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut v = || it.next().ok_or(format!("{a} needs a value"));
        match a.as_str() {
            "--interval" => {
                interval = Some(
                    v()?.parse::<u32>()
                        .map_err(|_| "--interval: whole seconds")?,
                )
            }
            "--way" => {
                let w = v()?;
                if !["cast", "dlna", "airplay"].contains(&w.as_str()) {
                    return Err(format!("--way: cast, dlna or airplay, not {w}"));
                }
                way = Some(w);
            }
            o if o.starts_with("--") => return Err(format!("unknown option {o}\n{USAGE}")),
            _ if tv.is_none() => tv = Some(a),
            _ => items.push(a),
        }
    }
    let tv = tv.ok_or(format!("play on which TV?\n{USAGE}"))?;
    if items.is_empty() {
        return Err(format!("play what? a file or a link\n{USAGE}"));
    }
    Ok(Play {
        tv,
        items,
        interval,
        way,
    })
}

/// `web`: a browser as the receiver (web/), until Ctrl-C.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Web {
    /// 47801 when not given (luchd's and the Mac's).
    pub port: u16,
    /// Where to listen: every interface when not given; 127.0.0.1 keeps it to this PC.
    pub bind: IpAddr,
    /// What each session takes (its `to` is unused).
    pub options: Options,
}

fn web(args: impl IntoIterator<Item = String>) -> Result<Web, String> {
    let (mut port, mut bind, mut rest) = (
        luch_proto::WEB_PORT,
        IpAddr::from(Ipv4Addr::UNSPECIFIED),
        Vec::new(),
    );
    let mut it = args.into_iter();
    while let Some(k) = it.next() {
        match k.as_str() {
            "--port" => {
                let v = it.next().ok_or("--port needs a value")?;
                port = v
                    .parse::<u16>()
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or(format!("--port: not a port: {v}"))?;
            }
            "--bind" => {
                let v = it.next().ok_or("--bind needs a value")?;
                bind = v
                    .parse()
                    .map_err(|_| format!("--bind: not an IP address: {v}"))?;
            }
            "--to" => return Err("web takes no --to: the browsers come here".into()),
            _ => rest.push(k),
        }
    }
    rest.extend(["--to".to_string(), "0.0.0.0:0".to_string()]);
    Ok(Web {
        port,
        bind,
        options: parse(rest)?,
    })
}

/// `receive`: this PC as a receiver (receiver/).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Receive {
    /// The name senders list; the computer's name when not given.
    pub name: Option<String>,
    /// The plain control port (47800 when not given; TLS is on 47802).
    pub port: Option<u16>,
    /// The TLS port (47802 when not given): another for a second receiver on the same PC.
    pub tls_port: Option<u16>,
    /// Fixed UDP ports for the media (video here, sound on the next), for a firewall rule; 0 = any.
    pub media_port: u16,
    /// Announced in mDNS (off with --no-announce: senders then find it by sweeping the subnet, or by address).
    pub announce: bool,
    /// `--prefer-pcm`: the welcome lists raw PCM before Opus, so senders that follow it send the sound uncompressed.
    pub prefer_pcm: bool,
}

fn receive(args: impl IntoIterator<Item = String>) -> Result<Receive, String> {
    let mut r = Receive {
        announce: true,
        ..Default::default()
    };
    let mut it = args.into_iter();
    while let Some(k) = it.next() {
        let mut v = || it.next().ok_or(format!("{k} needs a value"));
        let port = |s: String| {
            s.parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or(format!("{k}: not a port: {s}"))
        };
        match k.as_str() {
            "--name" => r.name = Some(v()?).filter(|n| !n.trim().is_empty()),
            "--port" => r.port = Some(port(v()?)?),
            "--tls-port" => r.tls_port = Some(port(v()?)?),
            "--media-port" => r.media_port = port(v()?)?.min(65534),
            "--no-announce" => r.announce = false,
            "--prefer-pcm" => r.prefer_pcm = true,
            _ => return Err(format!("unknown option {k}\n{USAGE}")),
        }
    }
    Ok(r)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Mirror(Options),
    Cast(Cast),
    /// A PDF or photos as slides, with the presenter view here (PROTOCOL.md 4g, 4h).
    Present(Cast),
    InstallShell(Option<shell::Receiver>),
    UninstallShell,
    /// The installer's: only when the menus start this copy, and the list of TVs stays.
    UninstallShellIfMine,
    /// What DXGI sees: adapters, monitors and whether each can be duplicated.
    Diag,
    /// No arguments (a double click, or Windows starting it): Luch in the notification area.
    Tray,
    /// The receivers on the LAN, as `luchctl list`; `--scan` asks every address instead of mDNS.
    List {
        scan: bool,
    },
    /// The TV as this PC's speaker, no picture.
    Sound(Options),
    /// This PC as a receiver, until the process is ended.
    Receive(Receive),
    /// Another device asked for its screen, by its name or id (PROTOCOL.md 4n); with none, those that can be asked.
    Ask(Option<String>),
    /// A browser as the receiver (the web receiver), until the process is ended.
    Web(Web),
    /// Turn a known TV on; with `set`, keep its MAC or its remote's Bluetooth signal (hex) for that; with no TV,
    /// the TVs known and how each can be woken.
    Wake {
        who: Option<String>,
        set: Option<(String, String)>,
    },
    /// The TVs' problem reports (PROTOCOL.md 6); `--log`: their logs too (6a), addresses and names replaced unless
    /// `--keep-names`.
    Reports {
        log: bool,
        keep_names: bool,
    },
    /// A problem report sent to the developers (PROTOCOL.md 6b): what went wrong, the files attached, and the TV's
    /// report it joins (6d) if any.
    Report(Report),
    /// The windows `--window` can show.
    Windows,
    /// The newest release installed, or (`check`) only said.
    Update {
        check: bool,
    },
    /// The browser extension's host: `browser install`/`uninstall`, or started by a browser (`Host`).
    Browser(BrowserOp),
    /// A TV added by its QR code's link or its address, listed from then on where mDNS does not reach.
    Add(String),
    /// Several TVs at once, in step (PROTOCOL.md 4k).
    Group(Group),
    /// Started by a group that turned the apps down for this PC's speakers (speakers.rs): waits for that process to
    /// end and puts back what it left turned down. Not for people.
    SpeakersGuard(u32),
    /// A TV without Luch (Google Cast, AirPlay, Miracast on the LAN) shown from the command line, as its row in the
    /// tray's menu does: for testing, not listed in the usage (docs/other-tvs.md).
    Other(Other),
    /// The TVs without Luch on the LAN (Google Cast, AirPlay, DLNA, Miracast) and their ways, as `luchctl devices`.
    Tvs,
    /// Files or a link played by a TV without Luch itself, until it ends (tvs/media.rs).
    Play(Play),
    /// A running `play` told what to do (its TV's name or id when several play): a `media_cmd` (`{"do":...}`) or a
    /// `volume` message.
    Playing {
        tv: Option<String>,
        ask: serde_json::Value,
    },
    /// A command to the TV: `volume up|down|mute|unmute|0..100`, or `sleep`.
    Tv {
        to: SocketAddr,
        msg: serde_json::Value,
        answer: &'static str,
    },
}

/// `other WHO [--way cast|airplay|miracast|dlna] [--seconds N] [--sound-only] [mirror options]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Other {
    /// A part of its name, its address or its id, as `luch-win other` lists them.
    pub who: String,
    /// The way, if not the best one for it (tvs::RANKING).
    pub way: Option<String>,
    /// Stopped after this long; 0: until the TV or Ctrl-C ends it.
    pub seconds: u64,
    pub sound_only: bool,
    /// `--no-sound`, `--bitrate`, `--output`, `--window` as for mirroring.
    pub options: Options,
}

fn other(args: impl IntoIterator<Item = String>) -> Result<Other, String> {
    let (mut who, mut way, mut seconds, mut sound_only, mut rest) =
        (String::new(), None, 0, false, Vec::new());
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--way" => {
                let w = it.next().ok_or("--way needs a value")?;
                if !["cast", "airplay", "miracast", "dlna"].contains(&w.as_str()) {
                    return Err(format!("--way is cast, airplay, miracast or dlna, not {w}"));
                }
                way = Some(w);
            }
            "--seconds" => {
                let v = it.next().ok_or("--seconds needs a value")?;
                seconds = v
                    .parse()
                    .map_err(|_| format!("--seconds: not a number: {v}"))?;
            }
            "--sound-only" => sound_only = true,
            o if o.starts_with("--") => {
                rest.push(a.clone());
                if VALUED.contains(&o) {
                    rest.push(it.next().ok_or(format!("{o} needs a value"))?);
                }
            }
            _ if who.is_empty() => who = a,
            _ => return Err(format!("one TV at a time, not also {a}")),
        }
    }
    rest.extend(["--to".to_string(), "0.0.0.0:0".to_string()]);
    Ok(Other {
        who,
        way,
        seconds,
        sound_only,
        options: parse(rest)?,
    })
}

pub fn command(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let mut args: Vec<String> = args.into_iter().collect();
    if crate::browser::started_by_browser(&args) {
        return Ok(Command::Browser(BrowserOp::Host));
    }
    match args.first().map(String::as_str) {
        Some(verb @ ("cast" | "present")) => {
            let verb = verb.to_string();
            let present = verb == "present";
            let (mut to, mut from, mut files, mut from_shell) = (None, None, Vec::new(), false);
            let mut it = args.drain(1..);
            while let Some(a) = it.next() {
                let mut v = || it.next().ok_or(format!("{a} needs a value"));
                match a.as_str() {
                    "--to" => to = Some(shell::address(&v()?)?),
                    "--from" => from = Some(local_ip(&v()?)?),
                    "--shell" => from_shell = true,
                    o if o.starts_with("--") => return Err(format!("unknown option {o}\n{USAGE}")),
                    _ => files.push(a),
                }
            }
            if files.is_empty() {
                return Err(format!("{verb} what? a file\n{USAGE}"));
            }
            let c = Cast {
                to: to.ok_or(format!("{verb} needs --to\n{USAGE}"))?,
                from,
                files,
                shell: from_shell,
            };
            Ok(if present {
                Command::Present(c)
            } else {
                Command::Cast(c)
            })
        }
        Some("install-shell") => {
            let (mut to, mut name) = (None, None);
            let mut it = args.drain(1..);
            while let Some(a) = it.next() {
                let v = it.next().ok_or(format!("{a} needs a value"))?;
                match a.as_str() {
                    "--to" => to = Some(shell::address(&v)?),
                    "--name" => name = Some(v),
                    o => return Err(format!("unknown option {o}\n{USAGE}")),
                }
            }
            Ok(Command::InstallShell(match (to, name) {
                (Some(to), name) => Some(shell::Receiver {
                    name: name.unwrap_or_else(|| format!("TV {}", to.ip())),
                    to,
                }),
                (None, None) => None,
                (None, Some(_)) => return Err("--name goes with --to".into()),
            }))
        }
        Some("wake") => match &args[1..] {
            [] => Ok(Command::Wake {
                who: None,
                set: None,
            }),
            [who] => Ok(Command::Wake {
                who: Some(who.clone()),
                set: None,
            }),
            [who, set, kind, value] if set == "set" && (kind == "mac" || kind == "ble") => {
                Ok(Command::Wake {
                    who: Some(who.clone()),
                    set: Some((kind.clone(), value.clone())),
                })
            }
            [who, set, kind] if set == "set" && (kind == "mac" || kind == "ble") => {
                Ok(Command::Wake {
                    who: Some(who.clone()),
                    set: Some((kind.clone(), String::new())),
                })
            }
            _ => Err(format!("wake TV, or wake TV set mac|ble VALUE\n{USAGE}")),
        },
        Some("add") if args.len() == 2 => Ok(Command::Add(args[1].clone())),
        Some("add") => Err(format!(
            "add what? a TV's link (luch://connect?...) or address\n{USAGE}"
        )),
        Some("uninstall-shell") if args.len() == 1 => Ok(Command::UninstallShell),
        Some("uninstall-shell") if args.len() == 2 && args[1] == "--if-this-copy" => {
            Ok(Command::UninstallShellIfMine)
        }
        Some("receive") => receive(args.into_iter().skip(1)).map(Command::Receive),
        Some("ask") => Ok(Command::Ask((args.len() > 1).then(|| args[1..].join(" ")))),
        Some("web") => web(args.into_iter().skip(1)).map(Command::Web),
        Some("group") => group(args.into_iter().skip(1)).map(Command::Group),
        Some("speakers-guard") if args.len() == 2 => args[1]
            .parse()
            .map(Command::SpeakersGuard)
            .map_err(|_| "speakers-guard PID".to_string()),
        Some("diag") if args.len() == 1 => Ok(Command::Diag),
        Some("other") => other(args.into_iter().skip(1)).map(Command::Other),
        Some("tvs") if args.len() == 1 => Ok(Command::Tvs),
        Some("play") => play(args.into_iter().skip(1)).map(Command::Play),
        Some("playing") => playing(&args[1..]),
        Some("reports") => {
            let (mut log, mut keep_names) = (false, false);
            for a in &args[1..] {
                match a.as_str() {
                    "--log" => log = true,
                    "--keep-names" => keep_names = true,
                    o => return Err(format!("unknown option {o}\n{USAGE}")),
                }
            }
            if keep_names && !log {
                return Err("--keep-names goes with --log".into());
            }
            Ok(Command::Reports { log, keep_names })
        }
        Some("report") => report(&args[1..]).map(Command::Report),
        Some("windows") if args.len() == 1 => Ok(Command::Windows),
        Some("update") if args.len() == 1 => Ok(Command::Update { check: false }),
        Some("update") if args.len() == 2 && args[1] == "--check" => {
            Ok(Command::Update { check: true })
        }
        Some("browser") => match args.get(1).map(String::as_str) {
            Some("install") if args.len() == 2 => Ok(Command::Browser(BrowserOp::Install)),
            Some("uninstall") if args.len() == 2 => Ok(Command::Browser(BrowserOp::Uninstall)),
            Some("install") if args.len() == 3 && args[2] == "--all-users" => {
                Ok(Command::Browser(BrowserOp::InstallForAll))
            }
            Some("uninstall") if args.len() == 3 && args[2] == "--all-users" => {
                Ok(Command::Browser(BrowserOp::UninstallForAll))
            }
            Some("host") => Ok(Command::Browser(BrowserOp::Host)),
            _ => Err(format!("browser install or browser uninstall\n{USAGE}")),
        },
        None => Ok(Command::Tray),
        Some("list") if args.len() == 1 => Ok(Command::List { scan: false }),
        Some("sound") => parse(args.into_iter().skip(1)).map(Command::Sound),
        Some("sleep") => {
            let o = parse(args.into_iter().skip(1))?;
            Ok(Command::Tv {
                to: o.to,
                msg: serde_json::json!({"t": "sleep"}),
                answer: "sleeping",
            })
        }
        Some("volume") => {
            let what = args.get(1).cloned().ok_or(format!(
                "volume what? up, down, mute, unmute or 0..100\n{USAGE}"
            ))?;
            let msg = match what.as_str() {
                "up" => serde_json::json!({"t": "volume", "step": 1}),
                "down" => serde_json::json!({"t": "volume", "step": -1}),
                "mute" => serde_json::json!({"t": "volume", "muted": true}),
                "unmute" => serde_json::json!({"t": "volume", "muted": false}),
                n => match n.parse::<u8>() {
                    Ok(level) if level <= 100 => serde_json::json!({"t": "volume", "level": level}),
                    _ => return Err(format!("volume: up, down, mute, unmute or 0..100, not {n}")),
                },
            };
            let o = parse(args.into_iter().skip(2))?;
            Ok(Command::Tv {
                to: o.to,
                msg,
                answer: "volume",
            })
        }
        Some("list") if args.len() == 2 && args[1] == "--scan" => Ok(Command::List { scan: true }),
        Some("--autostart") if args.len() == 1 => Ok(Command::Tray),
        Some("mirror") => parse(args.into_iter().skip(1)).map(Command::Mirror),
        _ => parse(args).map(Command::Mirror),
    }
}

/// `group`: the members (address and role), the timing, and the mirror options for the picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub members: Vec<(SocketAddr, crate::sync::Role)>,
    /// AirPlay speakers (`--airplay`, a name or an id as `tvs` lists them): the sound, in step.
    pub airplay: Vec<String>,
    pub mode: crate::sync::Mode,
    /// `--music`: this PC's sound on every member, no picture.
    pub sound_only: bool,
    /// `--calibrate`: once it plays, the sound's delay measured with this PC's microphone (PROTOCOL.md 4k).
    pub calibrate: bool,
    /// `--here`: this PC's own speakers play in step with the TVs (speakers.rs).
    pub here: bool,
    pub options: Options,
}

/// The options of `mirror` that take a value, for telling them from the members of `group`.
const VALUED: [&str; 9] = [
    "--to",
    "--from",
    "--output",
    "--codec",
    "--size",
    "--quality",
    "--preset",
    "--bitrate",
    "--window",
];

fn group(args: impl IntoIterator<Item = String>) -> Result<Group, String> {
    use crate::sync::{Mode, Role};
    let (mut members, mut rest, mut mode, mut music) = (Vec::new(), Vec::new(), None, false);
    let (mut calibrate, mut here, mut airplay) = (false, false, Vec::new());
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--music" => music = true,
            "--calibrate" => calibrate = true,
            "--here" => here = true,
            "--airplay" => airplay.push(it.next().ok_or("--airplay needs a name or an id")?),
            "--mode" => {
                let m = it.next().ok_or("--mode needs a value")?;
                mode = Some(
                    Mode::parse(&m).ok_or(format!("--mode is watch or interactive, not {m}"))?,
                );
            }
            o if o.starts_with("--") => {
                rest.push(a.clone());
                if VALUED.contains(&o) {
                    rest.push(it.next().ok_or(format!("{o} needs a value"))?);
                }
            }
            m => {
                let (addr, role) = match m.split_once('=') {
                    Some((a, r)) => (
                        a,
                        Some(Role::parse(r).ok_or(format!("role video, audio or both, not {r}"))?),
                    ),
                    None => (m, None),
                };
                let to = shell::address(addr)?;
                // The first shows the picture with its sound, the others are its speakers (luchctl's default).
                let role = role.unwrap_or(if members.is_empty() {
                    Role::Both
                } else {
                    Role::Audio
                });
                members.push((to, if music { Role::Audio } else { role }));
            }
        }
    }
    if members.len() + airplay.len() < if here { 1 } else { 2 } {
        return Err(format!(
            "a group is two TVs or more (or one and --here)\n{USAGE}"
        ));
    }
    if music {
        for m in &mut members {
            m.1 = Role::Audio;
        }
    }
    // Speakers alone play the sound only.
    let music = music || members.is_empty();
    // The options' address is unused by a group (each member has its own).
    let mut o = vec![
        "--to".to_string(),
        members
            .first()
            .map_or("127.0.0.1".to_string(), |m| m.0.to_string()),
    ];
    o.extend(rest);
    let mode = mode.unwrap_or(if members.iter().any(|m| m.1 == Role::Video) {
        Mode::Interactive
    } else {
        Mode::Watching
    });
    Ok(Group {
        members,
        airplay,
        mode,
        sound_only: music,
        calibrate,
        here,
        options: parse(o)?,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserOp {
    Install,
    Uninstall,
    /// For every user of this PC, from the installer (HKLM: an administrator's).
    InstallForAll,
    UninstallForAll,
    /// Started by a browser: native messaging on stdin and stdout.
    Host,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// The receiver's control port.
    pub to: SocketAddr,
    /// The address of the LAN interface to send from (PROTOCOL.md section 2), either family.
    pub from: Option<IpAddr>,
    /// Which monitor, in DXGI order over all adapters.
    pub output: u32,
    /// "avc", "hevc", "av1", or "" to let the receiver's hardware and bench decide (codec.rs).
    pub codec: String,
    /// As LUCH_SIZE for luchd: unset, `auto`, or `WxH`.
    pub size: Option<String>,
    /// The Mac's quality preset (`--quality`); `size` beats it, and with neither the picture is 1080p.
    pub quality: Option<crate::quality::Preset>,
    /// kbit/s; 0 is the size's own (`kbps_for`).
    pub kbps: u32,
    /// Ask for the receiver's heat badge (PROTOCOL.md 5); off by default.
    pub watch_device: bool,
    /// The receiver's id, name and TLS port when discovery said them; else asked on its plain port.
    pub receiver_id: String,
    pub receiver_name: String,
    pub tls_port: u16,
    /// `--guest`: the plain connection the TV asks Allow for, no pairing (a TV that is not one's own).
    pub guest: bool,
    /// This PC's sound on the TV too (on by default; `--no-sound`).
    pub sound: bool,
    /// `--sound-format`: Opus or raw PCM, or the receiver's own order (sound_format.rs).
    pub sound_format: crate::sound_format::Choice,
    /// `--input`: the TV may control this PC (PROTOCOL.md 4i).
    pub input: bool,
    /// `--window`: one window alone instead of a monitor, by its title or handle (win/wgc.rs).
    pub window: Option<String>,
    /// `--latency`: the latency lab from the start (PROTOCOL.md 4j).
    pub latency: bool,
}

/// `--from`: an address of this PC of either family (a zone, as in `fe80::1%12`, is left to the receiver's scope).
fn local_ip(v: &str) -> Result<IpAddr, String> {
    crate::addr::parse_zoned(v)
        .map(|(a, _)| a)
        .ok_or_else(|| format!("--from: not an IP address: {v}"))
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Options, String> {
    let mut to = None;
    let mut o = Options {
        to: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        from: None,
        output: 0,
        codec: String::new(),
        size: None,
        quality: None,
        kbps: 0,
        watch_device: false,
        receiver_id: String::new(),
        receiver_name: String::new(),
        tls_port: 0,
        guest: false,
        sound: true,
        sound_format: Default::default(),
        input: false,
        window: None,
        latency: false,
    };
    let mut it = args.into_iter();
    while let Some(k) = it.next() {
        let mut v = || it.next().ok_or(format!("{k} needs a value"));
        match k.as_str() {
            "--to" => {
                let v = v()?;
                to = Some(match v.parse::<SocketAddr>() {
                    Ok(a) => a,
                    Err(_) => shell::address(&v).map_err(|e| format!("--to: {e}"))?,
                });
            }
            "--from" => o.from = Some(local_ip(&v()?)?),
            "--output" => o.output = v()?.parse().map_err(|_| "--output: not a number")?,
            "--codec" => {
                o.codec = v()?;
                if crate::codec::Codec::from_name(&o.codec).is_none() {
                    return Err("--codec is avc, hevc or av1".into());
                }
            }
            "--size" => o.size = Some(v()?),
            "--quality" | "--preset" => {
                let t = v()?;
                o.quality = Some(
                    crate::quality::Preset::parse(&t)
                        .ok_or(format!("--quality is auto, 720p, 1080p, 2k or 4k, not {t}"))?,
                )
            }
            "--bitrate" => {
                let t = v()?;
                o.kbps = crate::quality::parse_bitrate(&t)
                    .ok_or(format!("--bitrate: kbit/s (1000..200000) or 20M, not {t}"))?
            }
            "--watch-device" => o.watch_device = true,
            "--guest" => o.guest = true,
            "--no-sound" => o.sound = false,
            "--sound-format" => {
                let t = v()?;
                o.sound_format = crate::sound_format::Choice::parse(&t)
                    .ok_or(format!("--sound-format is auto, opus or pcm, not {t}"))?
            }
            "--input" => o.input = true,
            "--latency" => o.latency = true,
            "--window" => o.window = Some(v()?).filter(|w| !w.trim().is_empty()),
            _ => return Err(format!("unknown option {k}\n{USAGE}")),
        }
    }
    o.to = to.ok_or(USAGE)?;
    Ok(o)
}

/// The window `--window` names among `all` (handle, title): its handle as a number (decimal or 0x hex), its whole
/// title (any case), or a part of the title that only one window has.
pub fn pick_window(all: &[(isize, String)], spec: &str) -> Result<isize, String> {
    let spec = spec.trim();
    let number = match spec.strip_prefix("0x").or_else(|| spec.strip_prefix("0X")) {
        Some(hex) => isize::from_str_radix(hex, 16).ok(),
        None => spec.parse::<isize>().ok(),
    };
    if let Some(h) = number.filter(|h| *h != 0) {
        return Ok(h);
    }
    let low = spec.to_lowercase();
    if let Some((h, _)) = all.iter().find(|(_, t)| t.to_lowercase() == low) {
        return Ok(*h);
    }
    let some: Vec<&(isize, String)> = all
        .iter()
        .filter(|(_, t)| t.to_lowercase().contains(&low))
        .collect();
    match some.as_slice() {
        [(h, _)] => Ok(*h),
        [] => Err(format!("no window has \"{spec}\" in its title")),
        many => Err(format!(
            "{} windows have \"{spec}\" in their titles: {}",
            many.len(),
            many.iter()
                .map(|(h, t)| format!("{t} ({h})"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn the_receiver_is_needed_and_its_port_defaults() {
        assert!(parse(args("")).is_err());
        let o = parse(args("--to 192.168.1.20")).unwrap();
        assert_eq!(o.to, "192.168.1.20:47800".parse().unwrap());
        assert_eq!((o.output, o.codec.as_str(), o.from), (0, "", None));
        assert!(!o.watch_device, "off by default");
    }

    #[test]
    fn the_sound_format_is_the_receivers_unless_chosen() {
        use crate::sound_format::Choice;
        assert_eq!(
            parse(args("--to 192.168.1.20")).unwrap().sound_format,
            Choice::Auto
        );
        let o = parse(args("--to 192.168.1.20 --sound-format pcm")).unwrap();
        assert_eq!(o.sound_format, Choice::Pcm);
        assert!(parse(args("--to 192.168.1.20 --sound-format flac")).is_err());
    }

    #[test]
    fn every_option() {
        let o = parse(args(
            "--to 192.168.1.20:5000 --from 192.168.1.10 --output 1 --codec hevc --size auto --watch-device",
        ))
        .unwrap();
        assert_eq!(o.to.port(), 5000);
        assert_eq!(o.from, Some(Ipv4Addr::new(192, 168, 1, 10).into()));
        assert_eq!((o.output, o.codec.as_str()), (1, "hevc"));
        assert_eq!(o.size.as_deref(), Some("auto"));
        assert!(o.watch_device);
        assert!(parse(args("--to 192.168.1.20 --input")).unwrap().input);
        assert!(parse(args("--to 192.168.1.20 --latency")).unwrap().latency);
        let q = parse(args("--to 192.168.1.20 --quality 2k --bitrate 30M")).unwrap();
        assert_eq!(q.quality, Some(crate::quality::Preset::High));
        assert_eq!(q.kbps, 30_000);
        let d = parse(args("--to 192.168.1.20")).unwrap();
        assert_eq!((d.quality, d.kbps), (None, 0));
    }

    #[test]
    fn the_commands() {
        assert_eq!(
            command(args("mirror --to 192.168.1.20")).unwrap(),
            command(args("--to 192.168.1.20")).unwrap()
        );
        let Command::Cast(c) =
            command(args("cast --shell --to 192.168.1.20 C:\\a.jpg C:\\b.jpg")).unwrap()
        else {
            panic!()
        };
        assert_eq!(c.to, "192.168.1.20:47800".parse().unwrap());
        assert!(c.shell);
        assert_eq!(c.files, ["C:\\a.jpg", "C:\\b.jpg"]);
        assert!(command(args("cast --to 192.168.1.20")).is_err());
        assert!(matches!(
            command(args("present --to 192.168.1.20 talk.pdf")).unwrap(),
            Command::Present(Cast { ref files, .. }) if files == &["talk.pdf"]
        ));
        assert!(command(args("cast a.jpg")).is_err());
        assert_eq!(
            command(args("install-shell --to 192.168.1.20:5000 --name Den")).unwrap(),
            Command::InstallShell(Some(shell::Receiver {
                name: "Den".into(),
                to: "192.168.1.20:5000".parse().unwrap()
            }))
        );
        let Command::InstallShell(Some(r)) =
            command(args("install-shell --to 192.168.1.20")).unwrap()
        else {
            panic!()
        };
        assert_eq!(r.name, "TV 192.168.1.20");
        assert_eq!(
            command(args("install-shell")).unwrap(),
            Command::InstallShell(None)
        );
        assert!(command(args("install-shell --name Den")).is_err());
        assert_eq!(
            command(args("add luch://connect?host=192.168.1.20&t=0badf00d")).unwrap(),
            Command::Add("luch://connect?host=192.168.1.20&t=0badf00d".into())
        );
        assert!(command(args("add")).is_err());
        assert_eq!(
            command(args("wake Den")).unwrap(),
            Command::Wake {
                who: Some("Den".into()),
                set: None
            }
        );
        assert_eq!(
            command(args("wake Den set ble 0102")).unwrap(),
            Command::Wake {
                who: Some("Den".into()),
                set: Some(("ble".into(), "0102".into()))
            }
        );
        assert!(command(args("wake Den set wifi x")).is_err());
        assert_eq!(
            command(args("uninstall-shell")).unwrap(),
            Command::UninstallShell
        );
        assert_eq!(
            command(args("uninstall-shell --if-this-copy")).unwrap(),
            Command::UninstallShellIfMine
        );
    }

    /// `other`: a TV without Luch from the command line (for testing the ways live).
    #[test]
    fn another_way_from_the_command_line() {
        let Command::Other(o) =
            command(args("other Horizon --way cast --seconds 40 --no-sound")).unwrap()
        else {
            panic!("not other")
        };
        assert_eq!(o.who, "Horizon");
        assert_eq!(o.way.as_deref(), Some("cast"));
        assert_eq!(o.seconds, 40);
        assert!(!o.sound_only && !o.options.sound);
        let Command::Other(o) = command(args("other")).unwrap() else {
            panic!("not other")
        };
        assert!(o.who.is_empty() && o.way.is_none() && o.seconds == 0 && o.options.sound);
        // DLNA's screen (the live stream, seconds late) can be asked for by hand; a way that is no way cannot.
        let Command::Other(o) = command(args("other MoGo --way dlna --seconds 60")).unwrap() else {
            panic!("not other")
        };
        assert_eq!(o.way.as_deref(), Some("dlna"));
        assert!(command(args("other x --way roku")).is_err());
        assert!(command(args("other x y")).is_err());
    }

    /// A double click (no arguments) and Windows starting it at sign-in are the tray; `list` and `diag` stand alone.
    /// What a running `play` is told from another console (luchctl's pause, seek, stop, volume).
    #[test]
    fn a_running_play_is_told_what_to_do() {
        use serde_json::json;
        let p = |a: &str| match command(args(a)).unwrap() {
            Command::Playing { tv, ask } => (tv, ask),
            c => panic!("{c:?}"),
        };
        assert_eq!(p("playing pause"), (None, json!({"do": "pause"})));
        assert_eq!(
            p("playing Den seek 90"),
            (Some("Den".into()), json!({"do": "seek", "pos": 90.0}))
        );
        assert_eq!(p("playing stop"), (None, json!({"do": "stop"})));
        assert_eq!(p("playing state"), (None, json!({"do": "state"})));
        assert_eq!(p("playing next"), (None, json!({"do": "next"})));
        assert_eq!(
            p("playing volume 3"),
            (None, json!({"t": "volume", "level": 3}))
        );
        assert_eq!(
            p("playing Den louder"),
            (Some("Den".into()), json!({"t": "volume", "step": 1}))
        );
        assert_eq!(
            p("playing mute"),
            (None, json!({"t": "volume", "muted": true}))
        );
        assert!(command(args("playing")).is_err());
        assert!(command(args("playing seek")).is_err());
        assert!(command(args("playing volume 200")).is_err());
        assert!(command(args("playing Den dance")).is_err());
    }

    /// TVs without Luch (luchctl's `devices` and `cast` to such a row): listed, and a file or link played by one.
    #[test]
    fn tvs_without_luch() {
        assert_eq!(command(args("tvs")).unwrap(), Command::Tvs);
        assert_eq!(
            command(args("play Den C:\\a.mp4")).unwrap(),
            Command::Play(Play {
                tv: "Den".into(),
                items: vec!["C:\\a.mp4".into()],
                interval: None,
                way: None,
            })
        );
        assert_eq!(
            command(args("play dlna:1234 a.jpg b.jpg --interval 5 --way dlna")).unwrap(),
            Command::Play(Play {
                tv: "dlna:1234".into(),
                items: vec!["a.jpg".into(), "b.jpg".into()],
                interval: Some(5),
                way: Some("dlna".into()),
            })
        );
        assert!(command(args("play Den")).is_err(), "nothing to play");
        assert!(command(args("play")).is_err());
        assert!(command(args("play Den a.mp4 --way roku")).is_err());
        assert!(command(args("play Den a.mp4 --interval x")).is_err());
    }

    #[test]
    fn no_arguments_is_the_tray() {
        assert_eq!(command(Vec::<String>::new()).unwrap(), Command::Tray);
        assert_eq!(command(args("--autostart")).unwrap(), Command::Tray);
        assert_eq!(
            command(args("list")).unwrap(),
            Command::List { scan: false }
        );
        assert_eq!(
            command(args("list --scan")).unwrap(),
            Command::List { scan: true }
        );
        assert_eq!(command(args("diag")).unwrap(), Command::Diag);
        assert_eq!(
            command(args("reports")).unwrap(),
            Command::Reports {
                log: false,
                keep_names: false
            }
        );
        assert_eq!(
            command(args("reports --log --keep-names")).unwrap(),
            Command::Reports {
                log: true,
                keep_names: true
            }
        );
        assert!(command(args("reports --keep-names")).is_err());
        assert_eq!(
            command(args("report --file a.mp4 --file b.png the picture froze")).unwrap(),
            Command::Report(Report {
                text: "the picture froze".into(),
                files: vec!["a.mp4".into(), "b.png".into()],
                join: None
            })
        );
        assert_eq!(
            command(args(
                "report --join 7F3C0A1B2C3D4E5F6A7B8C9D0E1F2A3B no sound"
            ))
            .unwrap(),
            Command::Report(Report {
                text: "no sound".into(),
                files: vec![],
                join: Some("7f3c0a1b2c3d4e5f6a7b8c9d0e1f2a3b".into())
            })
        );
        assert!(command(args("report --join LUCH-7F3C0A1B text")).is_err());
        let Command::Report(joined) =
            command(args("report --join 7f3c0a1b2c3d4e5f6a7b8c9d0e1f2a3b x")).unwrap()
        else {
            panic!()
        };
        assert_eq!(
            joined.joins(),
            Some("a TV"),
            "made as joining a TV's report"
        );
        let Command::Report(own) = command(args("report x")).unwrap() else {
            panic!()
        };
        assert_eq!(own.joins(), None);
        assert!(command(args("report --file a.mp4")).is_err(), "no text");
        assert!(command(args("report --file")).is_err());
        assert_eq!(command(args("windows")).unwrap(), Command::Windows);
        assert_eq!(
            command(args("update --check")).unwrap(),
            Command::Update { check: true }
        );
        assert_eq!(
            command(args("update")).unwrap(),
            Command::Update { check: false }
        );
        assert!(command(args("update --now")).is_err());
        assert_eq!(
            command(args("browser install")).unwrap(),
            Command::Browser(BrowserOp::Install)
        );
        assert_eq!(
            command(args("browser install --all-users")).unwrap(),
            Command::Browser(BrowserOp::InstallForAll)
        );
        assert_eq!(
            command(args("browser uninstall --all-users")).unwrap(),
            Command::Browser(BrowserOp::UninstallForAll)
        );
        assert!(command(args("browser install --everyone")).is_err());
        assert_eq!(
            command(args(
                "chrome-extension://enoggfebgncdlpimolmheljkneecempd/ --parent-window=0"
            ))
            .unwrap(),
            Command::Browser(BrowserOp::Host)
        );
        assert!(command(args("browser")).is_err());
        assert!(command(args("list --loud")).is_err());
        assert_eq!(
            command(args("volume up --to 192.168.1.20")).unwrap(),
            Command::Tv {
                to: "192.168.1.20:47800".parse().unwrap(),
                msg: serde_json::json!({"t": "volume", "step": 1}),
                answer: "volume"
            }
        );
        assert!(
            matches!(command(args("volume 40 --to 192.168.1.20")).unwrap(), Command::Tv { msg, .. } if msg["level"] == 40)
        );
        assert!(command(args("volume loud --to 192.168.1.20")).is_err());
        assert!(matches!(
            command(args("sleep --to 192.168.1.20")).unwrap(),
            Command::Tv {
                answer: "sleeping",
                ..
            }
        ));
        assert!(matches!(
            command(args("sound --to 192.168.1.20")).unwrap(),
            Command::Sound(_)
        ));
    }

    #[test]
    fn ask_takes_a_name_or_none() {
        assert_eq!(command(args("ask")).unwrap(), Command::Ask(None));
        assert_eq!(
            command(args("ask Linux Laptop")).unwrap(),
            Command::Ask(Some("Linux Laptop".into()))
        );
    }

    #[test]
    fn receive_and_its_options() {
        assert_eq!(
            command(args("receive")).unwrap(),
            Command::Receive(Receive {
                announce: true,
                ..Default::default()
            })
        );
        let Command::Receive(r) = command(args(
            "receive --name Den --port 5000 --tls-port 5002 --media-port 47810 --no-announce",
        ))
        .unwrap() else {
            panic!()
        };
        assert_eq!(r.name.as_deref(), Some("Den"));
        assert_eq!(r.tls_port, Some(5002));
        assert_eq!(
            (r.port, r.media_port, r.announce),
            (Some(5000), 47810, false)
        );
        let Command::Receive(r) = command(args("receive --prefer-pcm")).unwrap() else {
            panic!()
        };
        assert!(r.prefer_pcm && r.announce);
        assert!(command(args("receive --port 0")).is_err());
        assert!(command(args("receive --loud")).is_err());
    }

    #[test]
    fn the_web_receiver_and_its_options() {
        let Command::Web(w) = command(args("web")).unwrap() else {
            panic!()
        };
        assert_eq!((w.port, w.bind), (47801, Ipv4Addr::UNSPECIFIED.into()));
        assert!(w.options.sound);
        let Command::Web(w) = command(args(
            "web --port 47811 --bind 127.0.0.1 --no-sound --quality 720p",
        ))
        .unwrap() else {
            panic!()
        };
        assert_eq!((w.port, w.bind), (47811, Ipv4Addr::LOCALHOST.into()));
        assert!(!w.options.sound);
        assert_eq!(w.options.quality, Some(crate::quality::Preset::Low));
        assert!(command(args("web --to 192.168.1.2")).is_err());
        assert!(command(args("web --bind nowhere")).is_err());
    }

    #[test]
    fn a_group_of_tvs() {
        use crate::sync::{Mode, Role};
        let Command::Group(g) = command(args(
            "group 192.168.1.20 192.168.1.21 192.168.1.22=both --quality 720p --window Notepad",
        ))
        .unwrap() else {
            panic!()
        };
        assert_eq!(
            g.members.iter().map(|m| m.1).collect::<Vec<_>>(),
            [Role::Both, Role::Audio, Role::Both]
        );
        assert_eq!(g.members[1].0, "192.168.1.21:47800".parse().unwrap());
        assert_eq!((g.mode, g.sound_only), (Mode::Watching, false));
        assert_eq!(g.options.window.as_deref(), Some("Notepad"));
        assert_eq!(g.options.quality, Some(crate::quality::Preset::Low));
        let Command::Group(g) =
            command(args("group 192.168.1.20=video 192.168.1.21:5000")).unwrap()
        else {
            panic!()
        };
        assert_eq!(g.mode, Mode::Interactive, "a picture with its speakers");
        assert_eq!(g.members[1].0.port(), 5000);
        let Command::Group(g) = command(args(
            "group --music 192.168.1.20 192.168.1.21 --mode interactive",
        ))
        .unwrap() else {
            panic!()
        };
        assert!(g.sound_only && g.members.iter().all(|m| m.1 == Role::Audio));
        assert!(!g.calibrate);
        assert_eq!(g.mode, Mode::Interactive);
        let Command::Group(g) =
            command(args("group --music --calibrate 192.168.1.20 192.168.1.21")).unwrap()
        else {
            panic!()
        };
        assert!(g.calibrate && !g.here);
        assert!(command(args("group 192.168.1.20")).is_err());
        // One TV and this PC's speakers.
        let Command::Group(g) = command(args("group --music --here 192.168.1.20")).unwrap() else {
            panic!()
        };
        assert!(g.here && g.members.len() == 1);
        assert!(command(args("group 192.168.1.20 192.168.1.21=loud")).is_err());
        // AirPlay speakers by name or id, with a TV or by themselves.
        let Command::Group(g) = command(args(
            "group 192.168.1.20 --airplay Kitchen --airplay airplay:aabbcc",
        ))
        .unwrap() else {
            panic!()
        };
        assert_eq!(g.airplay, ["Kitchen", "airplay:aabbcc"]);
        assert_eq!(g.members.len(), 1);
        let Command::Group(g) = command(args("group --airplay Kitchen --airplay Den")).unwrap()
        else {
            panic!()
        };
        assert!(
            g.members.is_empty() && g.sound_only,
            "speakers alone: the sound only"
        );
        assert!(
            command(args("group --airplay Kitchen")).is_err(),
            "one is no group"
        );
        assert!(command(args("group --here --airplay Kitchen")).is_ok());
    }

    #[test]
    fn a_window_by_title_or_handle() {
        let all = vec![
            (100, "Notepad - notes.txt".to_string()),
            (200, "Firefox".to_string()),
            (300, "Firefox Developer Tools".to_string()),
        ];
        assert_eq!(pick_window(&all, "notepad"), Ok(100));
        assert_eq!(
            pick_window(&all, "firefox"),
            Ok(200),
            "the whole title first"
        );
        assert_eq!(pick_window(&all, "Developer"), Ok(300));
        assert_eq!(pick_window(&all, "0x12c"), Ok(300));
        assert_eq!(pick_window(&all, "200"), Ok(200));
        assert!(pick_window(&all, "fire").unwrap_err().contains("2 windows"));
        assert!(pick_window(&all, "Word").is_err());
        let o = parse(args("--to 192.168.1.20 --window Notepad")).unwrap();
        assert_eq!(o.window.as_deref(), Some("Notepad"));
        assert_eq!(parse(args("--to 192.168.1.20")).unwrap().window, None);
    }

    #[test]
    fn bad_values_are_refused() {
        assert!(parse(args("--to tv.local")).is_err());
        assert!(parse(args("--to 192.168.1.20 --codec vp9")).is_err());
        assert_eq!(
            parse(args("--to 192.168.1.20 --codec av1")).unwrap().codec,
            "av1"
        );
        assert!(parse(args("--to 192.168.1.20 --output")).is_err());
        assert!(parse(args("--to 192.168.1.20 --loud")).is_err());
        assert!(parse(args("--to 192.168.1.20 --quality 8k")).is_err());
        assert!(parse(args("--to 192.168.1.20 --bitrate fast")).is_err());
    }
}
