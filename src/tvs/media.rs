//! Files, links and photos played by a TV without Luch, for the tray, the command line and the browser extension:
//! luchd's `cast_to_tv` and its `Tvs` sessions (main.rs, tv/mod.rs). The same message a Luch receiver would get
//! (`cast::message` for this PC's files, `browser::media_message` for a page's link) becomes what the TV's own way
//! plays (`Media`, or an `Album` of pictures), served from this PC where it has to be: the files by a
//! `cast::FileServer`, a link the TV cannot fetch itself by a `relay::Relay`, each to that TV only and gone with the
//! session. One session per row; a new one leaves the TV to it.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use serde_json::Value;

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

/// Where the TV fetches from on this PC; kept as long as its session (a relay stops serving when dropped).
enum Serves {
    Files(FileServer),
    Relay(#[allow(dead_code)] relay::Relay),
    Nothing,
}

struct Playing {
    session: Session,
    _serves: Arc<Serves>,
}

/// The sessions of the TVs without Luch, by row (the id the caller names the TV by), on a runtime of their own.
pub struct Player {
    rt: tokio::runtime::Runtime,
    sessions: Arc<Mutex<HashMap<String, Playing>>>,
    /// How this PC fetches a link that needs the page's headers (WinHTTP on Windows).
    fetch: Arc<dyn relay::Fetch>,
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
        })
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
        if matches!(d.control, Control::Mice) {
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
        let (msg, serves) = message(what, me, tv, &self.fetch)?;
        let kind = msg["t"].as_str().unwrap_or("").to_string();
        let mut m = Media::from_message(&msg)?;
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
        let album = album::from_message(&msg)
            .ok()
            .filter(|a| a.items.len() > 1 || interval.is_some());
        let d2 = d.clone();
        let (session, states) = self.rt.block_on(async move {
            let (s, st) = match album {
                Some(a) => super::show_photos(&d2, a).await?,
                None => super::play(&d2, m).await?,
            };
            Ok::<_, String>(match interval {
                Some(secs) if kind == "photo" => {
                    album::slideshow(s, st, Duration::from_secs_f64(secs.max(0.0)))
                }
                _ => (s, st),
            })
        })?;
        let serves = Arc::new(serves);
        let old = self.sessions.lock().unwrap().insert(
            row.to_string(),
            Playing {
                session: session.clone(),
                _serves: serves.clone(),
            },
        );
        if let Some(old) = old {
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
        Ok(msg["t"].as_str().unwrap_or("media").to_string())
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
        self.sessions.lock().unwrap().remove(row);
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

/// The Luch message for `what` and what serves its links to `tv` from `me`.
fn message(
    what: What,
    me: Ipv4Addr,
    tv: Ipv4Addr,
    default: &Arc<dyn relay::Fetch>,
) -> Result<(Value, Serves), String> {
    match what {
        What::Files(files) => {
            let srv = FileServer::start(me, tv).map_err(|e| format!("cannot serve files: {e}"))?;
            let msg = crate::cast::message(&files, |p, m| srv.share(p, m))?;
            if msg["t"] == "doc" {
                return Err(
                    "a PDF goes to a TV without Luch as pictures of its pages, which this program does not make yet: \
                     show it on a Luch TV, or mirror the screen"
                        .into(),
                );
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
                    let r = relay::Relay::start(me, tv, f)
                        .map_err(|e| format!("passing the link on: {e}"))?;
                    Ok((relay::relayed(&msg, &r), Serves::Relay(r)))
                }
                None => Ok((msg, Serves::Nothing)),
            }
        }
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
        let asked = std::thread::spawn(move || {
            let (mut s, _) = origin.accept().unwrap();
            let mut got = vec![0u8; 4096];
            let n = s.read(&mut got).unwrap();
            s.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Length: 4\r\nContent-Range: bytes 0-3/4\r\n\r\nftyp").unwrap();
            String::from_utf8_lossy(&got[..n]).into_owned()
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
        let req = asked.join().unwrap();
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
}
