//! Several pictures on a TV without Luch, one at a time: a `photo` message with several items (an album), and the
//! slides of a presentation rendered as pictures (`Present`, docs/presenting.md). Google Cast's Default Media Receiver
//! and a DLNA renderer show each picture by its link (castv2.rs, dlna.rs `show_photos`); an AirPlay device has it
//! mirrored as a still (airplay/still.rs). Each turns on `media_cmd` `{"do":"photo_index","index":n}`, `next` and
//! `prev` and tells `photo_index` and `photos` with its states, as a Luch receiver does.
//!
//! Here: what they share (`Album`), a slideshow in front of any of them (`slideshow`), and the presenter view's side
//! of a presentation shown this way (`deck`).

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use super::Cmd;
use super::{session, Ask, Media, Session, Teller};

/// Makes picture `n` ready to be fetched (a slide rendered when first needed); it may make the next ones ready too.
pub type Prepare =
    Arc<dyn Fn(usize) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> + Send + Sync>;

/// The pictures a TV turns through.
#[derive(Clone)]
pub struct Album {
    pub items: Vec<Media>,
    /// The one shown.
    pub index: usize,
    /// A black picture, shown for `{"do":"blank","on":true}` (a presentation's B key); None: no blanking.
    pub blank: Option<Media>,
    /// Whether the black picture is shown now.
    pub blanked: bool,
    pub prepare: Option<Prepare>,
}

/// What a `media_cmd` asks of an album.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Turn {
    To(usize),
    Blank(bool),
}

impl Album {
    pub fn new(items: Vec<Media>, index: usize) -> Album {
        let index = index.min(items.len().saturating_sub(1));
        Album {
            items,
            index,
            blank: None,
            blanked: false,
            prepare: None,
        }
    }

    /// The turn `c` asks for; None when it is no album command (the session answers it as it does for a video).
    pub fn turn(&self, c: &Value) -> Option<Result<Turn, String>> {
        let count = self.items.len();
        let to = match c["do"].as_str()? {
            "photo_index" => match c["index"].as_u64() {
                Some(n) if (n as usize) < count => n as usize,
                Some(n) => return Some(Err(format!("photo {n} of {count}: there is no such"))),
                None => return Some(Err("photo_index needs index".into())),
            },
            "next" => (self.index + 1).min(count.saturating_sub(1)),
            "prev" => self.index.saturating_sub(1),
            "blank" => {
                let on = c["on"].as_bool().unwrap_or(!self.blanked);
                if self.blank.is_none() && on {
                    return Some(Err("this TV cannot black its screen from here".into()));
                }
                return Some(Ok(Turn::Blank(on)));
            }
            _ => return None,
        };
        Some(Ok(Turn::To(to)))
    }

    /// What a turn shows.
    pub fn shows(&self, t: Turn) -> &Media {
        match t {
            Turn::Blank(true) => self.blank.as_ref().unwrap_or(&self.items[self.index]),
            Turn::Blank(false) => &self.items[self.index],
            Turn::To(n) => &self.items[n],
        }
    }

    /// Readies what a turn shows: the picture rendered, the ones next to it on their way.
    pub async fn ready(&self, t: Turn) -> Result<(), String> {
        match (t, &self.prepare) {
            (Turn::To(n), Some(p)) => p(n).await,
            (Turn::Blank(false), Some(p)) => p(self.index).await,
            _ => Ok(()),
        }
    }

    /// The turn is done: the TV shows it.
    pub fn turned(&mut self, t: Turn) {
        match t {
            Turn::To(n) => (self.index, self.blanked) = (n, false),
            Turn::Blank(on) => self.blanked = on,
        }
    }

    /// Whether a turn would change nothing on the TV.
    pub fn same(&self, t: Turn) -> bool {
        match t {
            Turn::To(n) => n == self.index && !self.blanked,
            Turn::Blank(on) => on == self.blanked,
        }
    }

    /// What is told with every state from now on: the picture and how many, whether the screen is black.
    pub fn tell(&self, tell: &mut Teller) {
        tell.with("photos", json!(self.items.len()));
        tell.with("photo_index", json!(self.index));
        tell.with(
            "blank",
            if self.blanked {
                json!(true)
            } else {
                Value::Null
            },
        );
    }
}

/// The pictures of a `photo` message (`cast::build`) and the one to show first.
pub fn from_message(m: &Value) -> Result<Album, String> {
    let s = |v: &Value| v.as_str().unwrap_or_default().to_string();
    let items: Vec<Media> = m["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|p| Media {
            url: s(&p["url"]),
            mime: s(&p["mime"]),
            title: s(&p["name"]),
            photo: true,
            ours: true,
            ..Default::default()
        })
        .collect();
    if m["t"] != "photo" || items.is_empty() {
        return Err("no photos".into());
    }
    Ok(Album::new(items, m["index"].as_u64().unwrap_or(0) as usize))
}

// ---------- a slideshow ----------

/// Every how long a slideshow may turn: shorter would be a video, and a TV that fetches each picture cannot keep up.
pub const MIN_INTERVAL: Duration = Duration::from_secs(2);

/// A slideshow in front of an album's session: the next picture every `every` (after the last the first again);
/// `pause`, `play` and `toggle` stop and go on, a turn by hand starts the interval again. Everything else goes to the
/// session behind; its states come through with `"interval"` (seconds) and, while it waits, `"paused"`.
pub fn slideshow(
    inner: Session,
    mut states: mpsc::UnboundedReceiver<Value>,
    every: Duration,
) -> (Session, mpsc::UnboundedReceiver<Value>) {
    let every = every.max(MIN_INTERVAL);
    let (outer, mut ends, out) = session();
    tokio::spawn(async move {
        let mut paused = false;
        let mut last = json!({});
        let tick = tokio::time::sleep(every);
        tokio::pin!(tick);
        let mark = |v: &Value, paused: bool| {
            let mut v = v.clone();
            if v["state"] != "stopped" {
                v["interval"] = json!(every.as_secs_f64());
                if paused && v["state"] == "playing" {
                    v["state"] = json!("paused");
                }
            }
            v
        };
        loop {
            tokio::select! {
                a = ends.asks.recv() => {
                    let Some((a, reply)) = a else {
                        let _ = inner.ask(Ask::Leave).await;
                        break;
                    };
                    let pause = match &a {
                        Ask::Cmd(c) => match c["do"].as_str() {
                            Some("pause") => Some(true),
                            Some("play") => Some(false),
                            Some("toggle") => Some(!paused),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(p) = pause {
                        paused = p;
                        tick.as_mut().reset(tokio::time::Instant::now() + every);
                        ends.tell.asked();
                        if last.is_object() && last["state"].is_string() {
                            let mut v = mark(&last, paused);
                            v["by"] = json!("sender");
                            ends.tell.pass(v);
                        }
                        let _ = reply.send(Ok(json!({})));
                        continue;
                    }
                    let turn = matches!(&a, Ask::Cmd(c) if matches!(c["do"].as_str(), Some("next" | "prev" | "photo_index")));
                    let end = matches!(a, Ask::Stop | Ask::Leave);
                    let r = inner.ask(a).await;
                    if turn {
                        tick.as_mut().reset(tokio::time::Instant::now() + every);
                    }
                    let _ = reply.send(r);
                    if end {
                        // The session behind tells its end; it comes through below.
                        while let Some(v) = states.recv().await {
                            let stop = v["state"] == "stopped";
                            ends.tell.pass(v);
                            if stop {
                                break;
                            }
                        }
                        break;
                    }
                }
                _ = &mut tick, if !paused => {
                    tick.as_mut().reset(tokio::time::Instant::now() + every);
                    let s = inner.state();
                    let (n, count) = (s["photo_index"].as_u64().unwrap_or(0), s["photos"].as_u64().unwrap_or(1));
                    if count > 1 {
                        let next = (n + 1) % count;
                        if let Err(e) = inner.ask(Ask::Cmd(json!({"do": "photo_index", "index": next}))).await {
                            eprintln!("[luch-win] slideshow: {e}");
                        }
                    }
                }
                v = states.recv() => {
                    let Some(v) = v else { break };
                    let stop = v["state"] == "stopped";
                    last = v.clone();
                    ends.tell.pass(mark(&v, paused));
                    if stop {
                        break;
                    }
                }
            }
        }
    });
    (outer, out)
}

// ---------- a presentation ----------

/// The presenter view's side of slides shown as pictures (present.rs's `Show` takes these as a receiver's): its page
/// turns and blanking become the session's turns, and what the TV shows comes back as `doc_page` and `blank`, also
/// when it was turned from elsewhere (`luchctl page`, `MediaCmd`). Pointer and ink are drawn by a Luch receiver only.
/// `{"t":"stop"}` when the session ends.
pub fn deck(s: Session) -> (mpsc::Sender<Cmd>, broadcast::Sender<Value>) {
    let (cmd, mut rx) = mpsc::channel::<Cmd>(64);
    let (events, _) = broadcast::channel::<Value>(32);
    let ev = events.clone();
    let mut watch = s.watch();
    tokio::spawn(async move {
        let (mut page, mut blank) = {
            let v = watch.borrow();
            (v["photo_index"].as_u64(), v["blank"] == true)
        };
        loop {
            tokio::select! {
                c = rx.recv() => {
                    let Some(Cmd::Send(mut v)) = c else { break };
                    // Pages turned faster than the TV shows them: only the last one is shown.
                    while v["t"] == "doc_page" {
                        match rx.try_recv() {
                            Ok(Cmd::Send(n)) if n["t"] == "doc_page" => v = n,
                            Ok(Cmd::Send(other)) => {
                                turn(&s, &v).await;
                                v = other;
                            }
                            Ok(Cmd::Bye) => return,
                            Err(_) => break,
                        }
                    }
                    turn(&s, &v).await;
                }
                r = watch.changed() => {
                    if r.is_err() {
                        let _ = ev.send(json!({"t": "stop"}));
                        break;
                    }
                    let v = watch.borrow_and_update().clone();
                    if v["state"] == "stopped" {
                        let _ = ev.send(json!({"t": "stop"}));
                        break;
                    }
                    if let Some(n) = v["photo_index"].as_u64().filter(|n| Some(*n) != page) {
                        page = Some(n);
                        let _ = ev.send(json!({"t": "doc_page", "page": n}));
                    }
                    let b = v["blank"] == true;
                    if b != blank {
                        blank = b;
                        let _ = ev.send(json!({"t": "blank", "on": b}));
                    }
                }
            }
        }
    });
    (cmd, events)
}

/// One message of the presenter view done on the TV.
async fn turn(s: &Session, v: &Value) {
    let ask = match v["t"].as_str() {
        Some("doc_page") => json!({"do": "photo_index", "index": v["page"]}),
        Some("blank") => json!({"do": "blank", "on": v["on"]}),
        // The laser pointer and the ink need a receiver that draws them.
        _ => return,
    };
    if let Err(e) = s.ask(Ask::Cmd(ask)).await {
        eprintln!("[luch-win] presenting: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pictures(n: usize) -> Vec<Media> {
        (0..n)
            .map(|i| Media {
                url: format!("http://127.0.0.1/{i}.jpg"),
                mime: "image/jpeg".into(),
                photo: true,
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn an_album_turns_within_its_pictures() {
        let mut a = Album::new(pictures(3), 7);
        assert_eq!(a.index, 2, "a start past the end is the last");
        a.turned(Turn::To(0));
        let t = |a: &Album, v: Value| a.turn(&v).unwrap();
        assert_eq!(t(&a, json!({"do": "prev"})), Ok(Turn::To(0)));
        assert_eq!(t(&a, json!({"do": "next"})), Ok(Turn::To(1)));
        assert_eq!(
            t(&a, json!({"do": "photo_index", "index": 2})),
            Ok(Turn::To(2))
        );
        assert!(t(&a, json!({"do": "photo_index", "index": 3})).is_err());
        assert!(a.turn(&json!({"do": "seek", "pos": 3})).is_none());
        // No black picture: blanking is refused, un-blanking is harmless.
        assert!(t(&a, json!({"do": "blank", "on": true})).is_err());
        assert_eq!(
            t(&a, json!({"do": "blank", "on": false})),
            Ok(Turn::Blank(false))
        );
        a.blank = Some(pictures(1).remove(0));
        assert_eq!(t(&a, json!({"do": "blank"})), Ok(Turn::Blank(true)));
        a.turned(Turn::Blank(true));
        assert!(a.same(Turn::Blank(true)) && !a.same(Turn::To(0)));
        assert_eq!(a.shows(Turn::Blank(true)).url, "http://127.0.0.1/0.jpg");
        a.turned(Turn::To(2));
        assert!(!a.blanked && a.same(Turn::To(2)));
    }

    #[test]
    fn a_photo_message_is_an_album() {
        let m = json!({"t": "photo", "index": 1, "items": [
            {"url": "http://h/a/1.jpg", "mime": "image/jpeg", "name": "1.jpg"},
            {"url": "http://h/b/2.png", "mime": "image/png", "name": "2.png"}]});
        let a = from_message(&m).unwrap();
        assert_eq!(a.items.len(), 2);
        assert_eq!(a.index, 1);
        assert_eq!(a.items[1].mime, "image/png");
        assert!(a.items.iter().all(|i| i.photo && i.ours));
        assert!(from_message(&json!({"t": "media", "src": []})).is_err());
    }

    /// A session that turns as a TV's would, telling each picture.
    fn fake_album(
        count: usize,
    ) -> (
        Session,
        mpsc::UnboundedReceiver<Value>,
        Arc<std::sync::Mutex<Vec<Value>>>,
    ) {
        let (s, mut ends, states) = session();
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = asked.clone();
        tokio::spawn(async move {
            let mut a = Album::new(pictures(count), 0);
            a.tell(&mut ends.tell);
            ends.tell.tell("playing", 0.0, None, 0.0);
            while let Some((ask, reply)) = ends.asks.recv().await {
                match ask {
                    Ask::Cmd(c) => {
                        log.lock().unwrap().push(c.clone());
                        ends.tell.asked();
                        let r = match a.turn(&c) {
                            Some(Ok(t)) => {
                                a.turned(t);
                                a.tell(&mut ends.tell);
                                ends.tell.tell("playing", 0.0, None, 0.0);
                                Ok(json!({}))
                            }
                            Some(Err(e)) => Err(e),
                            None => Ok(json!({})),
                        };
                        let _ = reply.send(r);
                    }
                    _ => {
                        let _ = reply.send(Ok(json!({})));
                        break;
                    }
                }
            }
            ends.tell.stopped("sender");
        });
        (s, states, asked)
    }

    #[tokio::test(start_paused = true)]
    async fn a_slideshow_turns_on_its_own_and_waits_when_paused() {
        let (inner, states, asked) = fake_album(3);
        let (s, mut out) = slideshow(inner, states, Duration::from_secs(5));
        let first = out.recv().await.unwrap();
        assert_eq!(first["photo_index"], 0);
        assert_eq!(first["interval"], 5.0);
        // 5 s on: the second picture, then the third, then the first again.
        for want in [1, 2, 0] {
            tokio::time::sleep(Duration::from_millis(5001)).await;
            let v = out.recv().await.unwrap();
            assert_eq!(v["photo_index"], want, "{v}");
        }
        // Paused: nothing turns; the state says so.
        s.ask(Ask::Cmd(json!({"do": "pause"}))).await.unwrap();
        let v = out.recv().await.unwrap();
        assert_eq!(v["state"], "paused");
        let n = asked.lock().unwrap().len();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(asked.lock().unwrap().len(), n);
        // A turn by hand goes through; playing again turns 5 s later.
        s.ask(Ask::Cmd(json!({"do": "next"}))).await.unwrap();
        assert_eq!(out.recv().await.unwrap()["photo_index"], 1);
        s.ask(Ask::Cmd(json!({"do": "play"}))).await.unwrap();
        assert_eq!(out.recv().await.unwrap()["state"], "playing");
        tokio::time::sleep(Duration::from_millis(5001)).await;
        assert_eq!(out.recv().await.unwrap()["photo_index"], 2);
        // Stop ends both.
        s.ask(Ask::Stop).await.unwrap();
        let mut last = json!({});
        while let Some(v) = out.recv().await {
            last = v;
        }
        assert_eq!(last["state"], "stopped");
        assert!(s.ended());
    }

    #[tokio::test]
    async fn the_presenter_view_turns_the_tv_and_follows_it() {
        let (s, mut states, asked) = fake_album(4);
        let (cmd, events) = deck(s.clone());
        let mut ev = events.subscribe();
        // Pages turned in a burst: the TV gets the last.
        for p in [1, 2, 3] {
            cmd.send(Cmd::Send(json!({"t": "doc_page", "page": p})))
                .await
                .unwrap();
        }
        let got = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let v = ev.recv().await.unwrap();
                if v["t"] == "doc_page" && v["page"] == 3 {
                    return v;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(got["page"], 3);
        assert!(asked.lock().unwrap().len() <= 3);
        // Pointer and ink are not for this TV; a turn from elsewhere is told to the view.
        cmd.send(Cmd::Send(json!({"t": "pointer", "x": 0.5, "y": 0.5})))
            .await
            .unwrap();
        s.ask(Ask::Cmd(json!({"do": "photo_index", "index": 0})))
            .await
            .unwrap();
        let v = tokio::time::timeout(Duration::from_secs(5), ev.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(v, json!({"t": "doc_page", "page": 0}));
        assert!(asked
            .lock()
            .unwrap()
            .iter()
            .all(|c| c["do"] == "photo_index"));
        // The end of the session ends the show.
        s.ask(Ask::Stop).await.unwrap();
        let v = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let v = ev.recv().await.unwrap();
                if v["t"] == "stop" {
                    return v;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(v["t"], "stop");
        while states.recv().await.is_some() {}
    }
}
