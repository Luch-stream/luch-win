//! Moving this PC's own show to another TV (PROTOCOL.md 4p): luch-proto's rule (the TVs offered and why one is
//! greyed out, what the new TV is asked, its tracks, the order), what this PC keeps of its own shows to move them,
//! and the move itself between two TVs: the new one first, the old one stopped only once the new one plays.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub use luch_proto::handover::*;
use luch_proto::msg::MediaCmd;
use serde_json::{json, Value};

use crate::lang::Lang;

/// The ways luch-win shows its screen on (tvs::show::run): a mirror may move to a TV reached by any of them.
pub const MIRRORS: [&str; 5] = ["luch", "cast", "mice", "airplay", "dlna"];

/// How long after a move the new TV's tracks are waited for, when its first playing state listed none.
const TRACKS_WAIT: Duration = Duration::from_secs(5);

/// The way of `tv` a `kind` show goes by: its first way that takes it (the ways are in the TV's own order).
pub fn way_for(kind: &str, tv: &Tv, mirrors: &[&str]) -> Option<String> {
    tv.ways
        .iter()
        .find(|w| {
            let one = Tv {
                ways: vec![w.to_string()],
                ..tv.clone()
            };
            targets(kind, "", &[one], mirrors)
                .first()
                .is_some_and(|i| i.enabled)
        })
        .cloned()
}

/// What `files` show as, when it can move: "media" for a video or a sound; photos and documents offer no move.
pub fn kind_of(files: &[PathBuf]) -> Option<&'static str> {
    let m = crate::cast::message(files, |_, _| String::new()).ok()?;
    (m["t"] == "media").then_some("media")
}

/// What the new TV is sent with the show for `plan` on top of its usual message (4b): where to start, its speed
/// and whether it waits paused. Nothing for what is the default anyway.
pub fn extra(plan: &Plan) -> Value {
    let mut v = json!({});
    if let Some(s) = plan.start.filter(|s| *s > 0.0) {
        v["start"] = s.into();
    }
    if plan.rate > 0.0 && plan.rate != 1.0 {
        v["rate"] = plan.rate.into();
    }
    if plan.paused {
        v["paused"] = true.into();
    }
    v
}

// ---- Words ----

/// The submenu's own name.
pub fn move_to(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "Move to",
        Lang::Ru => "Перенести на",
        Lang::Uk => "Перенести на",
    }
}

fn reason_words(r: &str, lang: Lang) -> &str {
    // As [Russian, Ukrainian].
    let words = match r {
        NO_VIDEO => ["не воспроизводит видео", "не відтворює відео"],
        NO_SCREEN => ["не может показать этот экран", "не може показати цей екран"],
        NO_SOUND => [
            "не может воспроизвести этот звук",
            "не може відтворити цей звук",
        ],
        r => return r,
    };
    match lang {
        Lang::En => r,
        Lang::Ru => words[0],
        Lang::Uk => words[1],
    }
}

/// A TV under Move to as the menu shows it: its name, and why it is greyed out.
pub fn item_label(item: &Item, lang: Lang) -> String {
    match item.reason {
        Some(r) if lang != Lang::En => {
            let name = item
                .label
                .strip_suffix(&format!(" — {r}"))
                .unwrap_or(&item.label);
            format!("{name} — {}", reason_words(r, lang))
        }
        _ => item.label.clone(),
    }
}

/// Why a moved screen or sound did not start, in plain words: a receiver's refusal (its `error`, PROTOCOL.md 3,
/// 4) by its code; what a person decided or the TV's state, told as it is (pair::persons_answer); anything else,
/// the program's own text, as "it did not start" (that text goes to the log).
pub fn plain_why(e: &str) -> String {
    let refusal = e
        .find('{')
        .zip(e.rfind('}'))
        .and_then(|(a, b)| serde_json::from_str::<Value>(&e[a..=b]).ok())
        .filter(|v| v["t"] == "error");
    if let Some(v) = refusal {
        return match v["code"].as_str().unwrap_or("") {
            "not_allowed" => "it was not allowed on the TV",
            "busy" => "the TV is busy",
            "start_failed" => "the TV could not start it",
            "codec" | "cannot_decode" => "the TV cannot play this picture",
            _ => "the TV refused it",
        }
        .into();
    }
    if crate::pair::persons_answer(e) {
        // By its kind, in fixed words (said in the other languages too).
        use crate::{pair, tvs};
        let kinds: [(&str, &[&str]); 5] = [
            (
                "it was not allowed on the TV",
                &[
                    " refused the connection",
                    " was refused too often from here",
                    "the request was closed on ",
                    pair::REFUSED_ON_TV,
                ],
            ),
            (
                "the TV is busy",
                &[
                    " is already asking about another device",
                    pair::TV_BUSY,
                    "it is busy playing for another device",
                ],
            ),
            (
                "no code was entered",
                &[
                    "wrong code: try again",
                    "no code was typed",
                    tvs::show::NO_CODE_ENTERED,
                    tvs::show::NO_PASSWORD_ENTERED,
                    "digits, as shown on the TV",
                ],
            ),
            (
                "the TV cannot show this screen",
                &[
                    tvs::dlna::LIVE_REFUSED,
                    tvs::dlna::LIVE_UNFETCHED,
                    tvs::dlna::LIVE_FAILED,
                    tvs::airplay::NO_MIRRORING_WORDS,
                    tvs::airplay::AIRPLAY1_WORDS,
                ],
            ),
            (
                "nobody answered on the TV",
                &[pair::NOBODY_ALLOWED, "nobody answered on "],
            ),
        ];
        if let Some((why, _)) = kinds.iter().find(|(_, a)| a.iter().any(|a| e.contains(a))) {
            return (*why).into();
        }
        if [
            pair::NOT_ANSWERING,
            "(os error 10061)",
            "(os error 10060)",
            "(os error 10065)",
            "(os error 10051)",
            "Connection refused",
        ]
        .iter()
        .any(|a| e.contains(a))
        {
            return "the TV does not answer".into();
        }
        // Told as it is, without the step it failed at in front and the protocol's detail in brackets at the end.
        let mut e = e.trim().trim_end_matches('.');
        while let Some(rest) = ["control channel: ", "start: ", "cast: ", "tv: "]
            .iter()
            .find_map(|p| e.strip_prefix(p))
        {
            e = rest;
        }
        let plain = without_brackets(e).trim_end_matches('.').trim();
        if !plain.is_empty() {
            return plain.to_string();
        }
    }
    "it did not start".into()
}

/// `e` without the bracketed part it ends with, nested brackets and all.
fn without_brackets(e: &str) -> &str {
    if !e.ends_with(')') {
        return e;
    }
    let mut depth = 0;
    for (i, c) in e.char_indices().rev() {
        match c {
            ')' => depth += 1,
            '(' => {
                depth -= 1;
                if depth == 0 {
                    return e[..i].trim_end();
                }
            }
            _ => {}
        }
    }
    e
}

/// `why` in `lang`; words not known here as they are.
fn why_words(why: &str, lang: Lang) -> String {
    // As [Russian, Ukrainian].
    let words = match why {
        "it did not start" => ["не запустилось", "не почав показувати"],
        "it did not start within 30 s" => ["не запустилось за 30 с", "не почав показувати за 30 с"],
        "it was not allowed on the TV" => {
            ["на телевизоре не разрешили", "на телевізорі не дозволили"]
        }
        "the TV is busy" => ["телевизор занят", "телевізор зайнятий"],
        "the TV could not start it" => [
            "телевизор не смог его запустить",
            "телевізор не зміг це запустити",
        ],
        "the TV cannot play this picture" => [
            "телевизор не может показать такую картинку",
            "телевізор не може показати таку картинку",
        ],
        "the TV refused it" => ["телевизор отказал", "телевізор відмовив"],
        "nobody answered on the TV" => [
            "на телевизоре никто не ответил",
            "на телевізорі ніхто не відповів",
        ],
        "the TV does not answer" => ["телевизор не отвечает", "телевізор не відповідає"],
        "no code was entered" => ["код не введён", "код не введено"],
        "the TV cannot show this screen" => [
            "телевизор не может показать этот экран",
            "телевізор не може показати цей екран",
        ],
        w => return w.into(),
    };
    match lang {
        Lang::En => why.into(),
        Lang::Ru => words[0].into(),
        Lang::Uk => words[1].into(),
    }
}

/// A second move of a show picked while its first is under way.
pub fn moving_already(lang: Lang) -> &'static str {
    match lang {
        Lang::En => "This show is being moved already",
        Lang::Ru => "Этот показ уже переносится",
        Lang::Uk => "Цей показ уже переноситься",
    }
}

/// luch-proto's sentence of a move (`Moved to …`, `Could not move to …: why. Still on ….`) in the menu's language.
pub fn said(s: &str, lang: Lang) -> String {
    let (moved, failed, stays) = match lang {
        Lang::En => return s.into(),
        Lang::Ru => ("Перенесено на", "Не удалось перенести на", "Всё ещё на"),
        Lang::Uk => ("Перенесено на", "Не вдалося перенести на", "Залишилося на"),
    };
    if let Some(to) = s.strip_prefix("Moved to ") {
        return format!("{moved} {to}");
    }
    let Some(rest) = s.strip_prefix("Could not move to ") else {
        return s.into();
    };
    let (rest, still) = match rest.rsplit_once(". Still on ") {
        Some((r, on)) => (r, Some(on.trim_end_matches('.'))),
        None => (rest.strip_suffix('.').unwrap_or(rest), None),
    };
    let Some((to, why)) = rest.split_once(": ") else {
        return s.into();
    };
    let why = why_words(why, lang);
    match still {
        Some(on) => format!("{failed} {to}: {why}. {stays} {on}."),
        None => format!("{failed} {to}: {why}."),
    }
}

// ---- This PC's own shows ----

/// One show this PC started, kept to move it: what it shows, how, and what its TV last said of it.
#[derive(Clone, Debug)]
pub struct Own {
    pub kind: &'static str,
    pub files: Vec<PathBuf>,
    /// The way it went by ("luch", "cast", "dlna", "airplay").
    pub way: String,
    /// Its TV's name.
    pub tv: String,
    /// Set to end this show (a cast's stop); also who it is, as a newer show on the same row has its own.
    pub stop: Arc<AtomicBool>,
    sent: Value,
    heard: Option<(Value, Instant)>,
}

impl Own {
    fn new(kind: &'static str, files: &[PathBuf], way: &str, tv: &str, sent: &Value) -> Own {
        Own {
            kind,
            files: files.to_vec(),
            way: way.into(),
            tv: tv.into(),
            stop: Arc::new(AtomicBool::new(false)),
            sent: sent.clone(),
            heard: None,
        }
    }
}

/// This PC's own shows by the menu row they play on, and the shows being moved to a row, kept apart until they
/// play there (a row's show stays its own meanwhile, and a failed move leaves nothing behind).
#[derive(Default)]
pub struct Shows(Mutex<Rows>);

#[derive(Default)]
struct Rows {
    on: HashMap<String, Own>,
    coming: HashMap<String, Own>,
}

/// The shows of this process.
pub fn shows() -> &'static Shows {
    static SHOWS: OnceLock<Shows> = OnceLock::new();
    SHOWS.get_or_init(Shows::default)
}

impl Shows {
    /// A show started on row `key` with `sent` (its start, rate, paused): its stop flag.
    pub fn keep(
        &self,
        key: &str,
        kind: &'static str,
        files: &[PathBuf],
        way: &str,
        tv: &str,
        sent: &Value,
    ) -> Arc<AtomicBool> {
        let o = Own::new(kind, files, way, tv, sent);
        let stop = o.stop.clone();
        self.0.lock().unwrap().on.insert(key.into(), o);
        stop
    }

    /// A show being moved to row `key`: not the row's own (`own`, `has`) until `settled`.
    pub fn coming(
        &self,
        key: &str,
        kind: &'static str,
        files: &[PathBuf],
        way: &str,
        tv: &str,
    ) -> Arc<AtomicBool> {
        let o = Own::new(kind, files, way, tv, &json!({}));
        let stop = o.stop.clone();
        self.0.lock().unwrap().coming.insert(key.into(), o);
        stop
    }

    /// The show moved to row `key` plays there: it is the row's own now.
    pub fn settled(&self, key: &str, stop: &Arc<AtomicBool>) {
        let mut all = self.0.lock().unwrap();
        if all
            .coming
            .get(key)
            .is_some_and(|o| Arc::ptr_eq(&o.stop, stop))
        {
            let o = all.coming.remove(key).unwrap();
            all.on.insert(key.into(), o);
        }
    }

    /// What the TV of row `key` said of the show `stop` stands for: its `media_state`s are kept, `stop` and `bye`
    /// or a state that is over end it.
    pub fn heard(&self, key: &str, stop: &Arc<AtomicBool>, v: &Value) {
        let over = v["t"] == "stop"
            || v["t"] == "bye"
            || matches!(v["state"].as_str(), Some("ended" | "error" | "stopped"));
        if over {
            return self.ended(key, stop);
        }
        if v["t"] != "media_state" && v.get("t").is_some() {
            return;
        }
        let mut all = self.0.lock().unwrap();
        let Rows { on, coming } = &mut *all;
        for o in [on.get_mut(key), coming.get_mut(key)].into_iter().flatten() {
            if Arc::ptr_eq(&o.stop, stop) {
                o.heard = Some((v.clone(), Instant::now()));
            }
        }
    }

    fn mine(&self, key: &str, stop: &Arc<AtomicBool>) -> Option<Own> {
        self.0
            .lock()
            .unwrap()
            .on
            .get(key)
            .filter(|o| Arc::ptr_eq(&o.stop, stop))
            .cloned()
    }

    /// The show `stop` stands for is over (or its move failed); a newer one on the row stays.
    pub fn ended(&self, key: &str, stop: &Arc<AtomicBool>) {
        let mut all = self.0.lock().unwrap();
        let Rows { on, coming } = &mut *all;
        for m in [on, coming] {
            if m.get(key).is_some_and(|o| Arc::ptr_eq(&o.stop, stop)) {
                m.remove(key);
            }
        }
    }

    /// Whether the show `stop` stands for still plays on row `key`.
    pub fn has(&self, key: &str, stop: &Arc<AtomicBool>) -> bool {
        self.mine(key, stop).is_some()
    }

    /// The show on row `key`, its TV's last state and how long ago it was heard. Before the TV's first state, the
    /// state is what was sent, with no time gone by (4p): where it started, its speed, paused or loading.
    pub fn own(&self, key: &str) -> Option<(Own, Value, Duration)> {
        let o = self.0.lock().unwrap().on.get(key).cloned()?;
        let (state, elapsed) = match &o.heard {
            Some((v, at)) => (v.clone(), at.elapsed()),
            None => {
                let paused = o.sent["paused"] == true;
                (
                    json!({
                        "state": if paused { "paused" } else { "loading" },
                        "pos": o.sent["start"].as_f64().unwrap_or(0.0),
                        "rate": o.sent["rate"].as_f64().unwrap_or(1.0),
                    }),
                    Duration::ZERO,
                )
            }
        };
        Some((o, state, elapsed))
    }
}

// ---- The move ----

/// What the new TV says while it starts.
#[derive(Debug, Clone, PartialEq)]
pub enum News {
    /// It took the show (its ready): the 30 s for it to play start now. Until then the new TV's side ends the
    /// wait by itself (pairing, its person's Allow, a connection that fails).
    Taken,
    /// A `media_state`.
    State(Value),
    /// It refused, stopped it or went away: why, when it said.
    Failed(Option<String>),
}

/// What the new TV is sent on top of its usual message (`extra()`), made when it is sent: once its connection
/// and pairing are done, so the old show's place is the one of that moment.
pub type Extra = Box<dyn FnOnce() -> Value + Send>;

/// The plan of a move as of now (`plan()` of the old show's last state, heard that long ago).
pub type PlanNow = Arc<dyn Fn() -> Plan + Send + Sync>;

/// The TV a show moves to.
pub trait NewTv {
    /// Sends it the show with `extra`; what it says goes to `news`. Returns at once or once taken.
    fn start(&mut self, extra: Extra, news: mpsc::Sender<News>);
    /// The old show's tracks, asked once its tracks are known.
    fn tracks(&mut self, cmds: &[MediaCmd]);
    /// It chooses its own tracks (DLNA, AirPlay): none are asked of it.
    fn keeps_own_tracks(&self) -> bool {
        false
    }
    /// It plays: what its message could not carry (Cast's speed).
    fn playing(&mut self) {}
    /// The move failed: it stops.
    fn stop(&mut self);
}

/// The TV a show moves from.
pub trait OldTv {
    fn stop(&mut self);
    /// Its show ended meanwhile (it is not stopped then).
    fn gone(&self) -> bool;
}

/// How a move went: whether the show is on the new TV now, and the words for the person.
#[derive(Debug, Clone, PartialEq)]
pub struct Moved {
    pub ok: bool,
    pub words: String,
}

/// How a moved screen's or sound's new session ended, as its thread keeps it: `None` while it runs; its error, or
/// `Some(None)` when it ended without one.
pub type End = Mutex<Option<Option<String>>>;

/// A screen or a sound moved (PROTOCOL.md 4p): the new session (`new`, its end kept in `end`) runs alongside the old
/// one (`old`) until the new TV takes it (`new.started`), and only then is the old one stopped. Its error, its end
/// or `timeout` before then leave the old one as it was (a new one still starting is stopped). Ended meanwhile, the
/// old one is not spoken of. Both stopped here are marked `moved`. Watched until it is over; the words in English.
pub fn mirror(
    from: &str,
    to: &str,
    new: &crate::pipeline::Signals,
    end: &End,
    old: &crate::pipeline::Signals,
    timeout: Duration,
) -> Moved {
    let mut h = Handover::new(from, to);
    h.start();
    let deadline = Instant::now() + timeout;
    loop {
        if old.stop.load(Ordering::Relaxed) {
            h.old_gone();
        }
        let taken = new.started.load(Ordering::Relaxed);
        // Read and let go at once: a guard in the `if let` below would be held through the wait (edition 2021),
        // keeping the session's thread from writing its end.
        let ended = end.lock().unwrap().clone();
        let did = if taken {
            h.new_state("playing", None)
        } else if let Some(e) = ended {
            if let Some(raw) = &e {
                eprintln!("[luch-win] the move to {to} did not start: {raw}");
            }
            h.failed(Some(
                &e.as_deref()
                    .map_or_else(|| "it did not start".into(), plain_why),
            ))
        } else if Instant::now() >= deadline {
            h.timeout()
        } else {
            std::thread::sleep(Duration::from_millis(20));
            continue;
        };
        let mut words = String::new();
        for d in &did {
            match d {
                Did::StopOld => {
                    old.moved.store(true, Ordering::Relaxed);
                    old.stop.store(true, Ordering::Relaxed);
                }
                Did::StopNew => {
                    new.moved.store(true, Ordering::Relaxed);
                    new.stop.store(true, Ordering::Relaxed);
                }
                Did::Say(s) => words = s.clone(),
                Did::StartNew => {}
            }
        }
        return Moved { ok: taken, words };
    }
}

fn lists_tracks(v: &Value) -> bool {
    ["audio", "sub"]
        .iter()
        .any(|k| v["tracks"][k].as_array().is_some_and(|a| !a.is_empty()))
}

/// Moves the show from the TV named `from` to the one named `to` (4p): the new TV is started with `plan` as of
/// the moment it is sent, its tracks asked once a state of it lists them, and the old one stopped only once the
/// new one plays or holds it paused. A refusal, or `timeout` from its taking without playing, stops the new one
/// and leaves the old one as it was; a start it never took (refused outright) is not stopped, as whatever it shows
/// then is not this move's. `over` hears how it went at once; the new TV's tracks may be waited for
/// after that.
pub fn run(
    from: &str,
    to: &str,
    plan: PlanNow,
    new: &mut dyn NewTv,
    old: &mut dyn OldTv,
    timeout: Duration,
    over: &mut dyn FnMut(&Moved),
) -> Moved {
    let (tx, rx) = mpsc::channel();
    let mut h = Handover::new(from, to);
    let mut words = String::new();
    // Tracks follow by what they are, which does not change while the show plays on.
    let first = plan();
    let mut tracked =
        new.keeps_own_tracks() || (first.audio.is_none() && first.sub == Sub::Unknown);
    // Whether the new TV took the start (it said so, or told a state of it): only what this move started is stopped.
    let mut started = false;
    let mut apply = |did: Vec<Did>, started: bool, new: &mut dyn NewTv, old: &mut dyn OldTv| {
        for d in did {
            match d {
                Did::StartNew => {
                    let plan = plan.clone();
                    new.start(Box::new(move || extra(&plan())), tx.clone())
                }
                Did::StopOld => old.stop(),
                Did::StopNew if started => new.stop(),
                Did::StopNew => {}
                Did::Say(s) => words = s,
            }
        }
    };
    let mut deadline: Option<Instant> = None;
    apply(h.start(), started, new, old);
    let mut ok = false;
    while !h.over() {
        if old.gone() {
            h.old_gone();
        }
        // Checked before each message too: states that keep coming do not hold the time off.
        if deadline.is_some_and(|d| Instant::now() >= d) {
            apply(h.timeout(), started, new, old);
            continue;
        }
        let left = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let did = match rx.recv_timeout(left.unwrap_or(timeout).min(Duration::from_millis(200))) {
            Ok(News::Taken) => {
                started = true;
                deadline.get_or_insert_with(|| Instant::now() + timeout);
                continue;
            }
            Ok(News::State(v)) => {
                started = true;
                if !tracked && lists_tracks(&v) {
                    tracked = true;
                    new.tracks(&tracks(&first, &v));
                }
                let state = v["state"].as_str().unwrap_or("");
                ok = matches!(state, "playing" | "paused");
                h.new_state(state, v["detail"].as_str())
            }
            Ok(News::Failed(why)) => h.failed(why.as_deref()),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            // The new TV's side is gone without a word.
            Err(mpsc::RecvTimeoutError::Disconnected) => h.failed(None),
        };
        apply(did, started, new, old);
    }
    let moved = Moved { ok, words };
    over(&moved);
    if ok {
        new.playing();
        // The first playing state may come before the tracks are known; the show on the new TV is its own now,
        // and whatever it says beyond its tracks is said by its own side.
        let until = Instant::now() + TRACKS_WAIT.min(timeout);
        while !tracked {
            match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(News::State(v)) if lists_tracks(&v) => {
                    tracked = true;
                    new.tracks(&tracks(&first, &v));
                }
                Ok(News::State(v)) if v["state"] == "playing" || v["state"] == "paused" => {}
                Ok(News::State(_) | News::Failed(_)) | Err(_) => break,
                Ok(News::Taken) => {}
            }
        }
    }
    moved
}

// ---- The two kinds of new TV ----

/// What a moved cast does at its end: told how it ended.
pub type Ended = Box<dyn FnOnce(Result<(), String>) + Send>;

/// A Luch receiver as the new TV: the files cast to it (`cast::run_media`) on a thread of their own, which goes on
/// as the show once moved. `heard` gets every line of it, `ended` its end.
pub struct LuchNew {
    pub target: crate::control::Target,
    pub files: Vec<PathBuf>,
    pub id: String,
    pub host: String,
    pub stop: Arc<AtomicBool>,
    pub ui: Option<Box<dyn crate::control::PairUi + Send>>,
    pub heard: Arc<dyn Fn(&Value) + Send + Sync>,
    pub ended: Option<Ended>,
    writer: Arc<Mutex<Option<crate::control::Stream>>>,
}

impl LuchNew {
    pub fn new(
        target: crate::control::Target,
        files: Vec<PathBuf>,
        id: &str,
        host: &str,
        stop: Arc<AtomicBool>,
    ) -> LuchNew {
        LuchNew {
            target,
            files,
            id: id.into(),
            host: host.into(),
            stop,
            ui: None,
            heard: Arc::new(|_| {}),
            ended: None,
            writer: Arc::default(),
        }
    }
}

impl NewTv for LuchNew {
    fn start(&mut self, extra: Extra, news: mpsc::Sender<News>) {
        let (target, files, id, host) = (
            self.target.clone(),
            self.files.clone(),
            self.id.clone(),
            self.host.clone(),
        );
        let (extra, stop, writer, heard) = (
            Mutex::new(Some(extra)),
            self.stop.clone(),
            self.writer.clone(),
            self.heard.clone(),
        );
        let mut ui = self
            .ui
            .take()
            .unwrap_or_else(|| Box::new(crate::control::Nobody));
        let ended = self.ended.take();
        std::thread::spawn(move || {
            let tell = news.clone();
            let r = crate::cast::run_media(
                &target,
                None,
                &files,
                &|| {
                    extra
                        .lock()
                        .unwrap()
                        .take()
                        .map_or_else(|| json!({}), |f| f())
                },
                &id,
                &host,
                &mut *ui,
                &mut |_| {},
                &mut |h| match h {
                    crate::cast::Heard::Taken(w) => {
                        *writer.lock().unwrap() = Some(w);
                        let _ = tell.send(News::Taken);
                    }
                    crate::cast::Heard::Line(v) => {
                        heard(v);
                        let _ = tell.send(match v["t"].as_str() {
                            Some("media_state") => News::State(v.clone()),
                            // An error for something else (a volume, a command) is not the show's.
                            Some("error") if matches!(v["for"].as_str(), None | Some("media")) => {
                                News::Failed(v["detail"].as_str().map(String::from))
                            }
                            Some("stop" | "bye") => News::Failed(None),
                            _ => return,
                        });
                    }
                },
                &stop,
            );
            let _ = news.send(News::Failed(r.as_ref().err().cloned()));
            if let Some(f) = ended {
                f(r);
            }
        });
    }

    fn tracks(&mut self, cmds: &[MediaCmd]) {
        if let Some(w) = self.writer.lock().unwrap().as_ref() {
            for c in cmds {
                let mut v = serde_json::to_value(c).unwrap_or_default();
                v["t"] = "media_cmd".into();
                let _ = w.write_line(&v);
            }
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A TV without Luch (Cast, DLNA, AirPlay) as the new TV: the files played by it (`tvs::media::Player`) on row
/// `row`. `tell` gets its states after the move as before it.
pub struct PlayerNew<'a> {
    player: &'a crate::tvs::media::Player,
    row: String,
    device: crate::tvs::Device,
    files: Vec<PathBuf>,
    tell: Arc<dyn Fn(Value) + Send + Sync>,
    rate: f64,
    /// Whether it plays there for this move: a failed start leaves the row's own show alone.
    started: bool,
}

impl<'a> PlayerNew<'a> {
    pub fn new(
        player: &'a crate::tvs::media::Player,
        row: &str,
        device: crate::tvs::Device,
        files: Vec<PathBuf>,
        tell: Arc<dyn Fn(Value) + Send + Sync>,
    ) -> PlayerNew<'a> {
        PlayerNew {
            player,
            row: row.into(),
            device,
            files,
            tell,
            rate: 1.0,
            started: false,
        }
    }

    fn cast(&self) -> bool {
        self.device.kind.way() == "cast"
    }
}

/// What a player's start tells a move: its taking first, once, before any state of it, which may come while
/// its start still returns (a stop then is a failure of a start that was taken, and is stopped).
#[derive(Clone)]
struct Told(Arc<Mutex<(mpsc::Sender<News>, bool)>>);

impl Told {
    fn new(news: mpsc::Sender<News>) -> Told {
        Told(Arc::new(Mutex::new((news, false))))
    }

    /// `taken`: whether this says the start was taken (a state of it, or its start returned well).
    fn send(&self, taken: bool, n: Option<News>) {
        let mut t = self.0.lock().unwrap();
        if taken && !t.1 {
            t.1 = true;
            let _ = t.0.send(News::Taken);
        }
        if let Some(n) = n {
            let _ = t.0.send(n);
        }
    }

    /// A state of the show it started.
    fn state(&self, v: &Value) {
        let n = match v["state"].as_str() {
            Some("stopped") => News::Failed(None),
            _ => News::State(v.clone()),
        };
        self.send(true, Some(n));
    }

    /// How its start returned.
    fn started(&self, r: &Result<String, String>) {
        self.send(
            r.is_ok(),
            r.as_ref().err().map(|e| News::Failed(Some(e.clone()))),
        );
    }
}

impl NewTv for PlayerNew<'_> {
    fn start(&mut self, extra: Extra, news: mpsc::Sender<News>) {
        let (told, tell) = (Told::new(news), self.tell.clone());
        let extra = extra();
        self.rate = extra["rate"].as_f64().unwrap_or(1.0);
        let by_state = told.clone();
        let r = self.player.start_at(
            &self.row,
            &self.device,
            crate::tvs::media::What::Files(self.files.clone()),
            None,
            &extra,
            Arc::new(move |v: Value| {
                by_state.state(&v);
                tell(v);
            }),
        );
        self.started = r.is_ok();
        told.started(&r);
    }

    // Cast takes the old show's tracks by its own ids; DLNA and AirPlay keep their own (4p).
    fn keeps_own_tracks(&self) -> bool {
        !self.cast()
    }

    fn tracks(&mut self, cmds: &[MediaCmd]) {
        for c in cmds {
            let _ = self.player.cmd(
                &self.row,
                json!({"do": c.do_, "id": c.id.clone().flatten()}),
            );
        }
    }

    fn playing(&mut self) {
        if self.cast() && self.rate > 0.0 && self.rate != 1.0 {
            let _ = self
                .player
                .cmd(&self.row, json!({"do": "rate", "rate": self.rate}));
        }
    }

    fn stop(&mut self) {
        if self.started {
            let _ = self.player.stop(&self.row);
        }
    }
}

/// The old TV of a move, a show kept in `shows()`: `stop` ends it (a cast's flag set, or the player told).
pub struct KeptOld<'a> {
    pub key: String,
    pub show: Arc<AtomicBool>,
    pub stop: Box<dyn FnMut() + 'a>,
}

impl OldTv for KeptOld<'_> {
    // Only the show this move is of: one started on its row since then stays.
    fn stop(&mut self) {
        if !self.gone() {
            (self.stop)();
            shows().ended(&self.key, &self.show);
        }
    }

    fn gone(&self) -> bool {
        !shows().has(&self.key, &self.show)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{SocketAddr, TcpListener};

    fn tv(id: &str, name: &str, ways: &[&str], modes: Option<&[&str]>) -> Tv {
        Tv {
            id: id.into(),
            name: name.into(),
            ways: ways.iter().map(|w| w.to_string()).collect(),
            modes: modes.map(|m| m.iter().map(|x| x.to_string()).collect()),
        }
    }

    #[test]
    fn the_way_a_show_goes_by_is_the_tvs_first_that_takes_it() {
        let both = tv("a", "Den", &["luch", "cast"], Some(&["mirror"]));
        assert_eq!(way_for("media", &both, &MIRRORS).as_deref(), Some("cast"));
        assert_eq!(way_for("mirror", &both, &MIRRORS).as_deref(), Some("luch"));
        assert_eq!(way_for("audio", &both, &MIRRORS), None);
        let mice = tv("m", "Hall", &["mice"], None);
        assert_eq!(way_for("media", &mice, &MIRRORS), None);
        assert_eq!(way_for("mirror", &mice, &MIRRORS).as_deref(), Some("mice"));
    }

    #[test]
    fn only_videos_and_sounds_move() {
        let p = |n: &str| vec![PathBuf::from(n)];
        assert_eq!(kind_of(&p("film.mkv")), Some("media"));
        assert_eq!(kind_of(&p("song.flac")), Some("media"));
        assert_eq!(kind_of(&p("a.jpg")), None);
        assert_eq!(kind_of(&p("talk.pdf")), None);
    }

    #[test]
    fn the_new_tv_is_sent_only_what_differs_from_its_default() {
        let p = Plan {
            start: Some(61.5),
            rate: 1.5,
            paused: true,
            ..Plan::default()
        };
        assert_eq!(
            extra(&p),
            json!({"start": 61.5, "rate": 1.5, "paused": true})
        );
        let p = Plan {
            start: Some(0.0),
            rate: 1.0,
            ..Plan::default()
        };
        assert_eq!(extra(&p), json!({}));
    }

    #[test]
    fn words_in_every_language() {
        let items = targets(
            "media",
            "a",
            &[
                tv("b", "Hall", &["mice"], None),
                tv("c", "Den", &["cast"], None),
            ],
            &MIRRORS,
        );
        assert_eq!(
            item_label(&items[0], Lang::En),
            "Hall — does not play videos"
        );
        assert_eq!(
            item_label(&items[0], Lang::Ru),
            "Hall — не воспроизводит видео"
        );
        assert_eq!(item_label(&items[0], Lang::Uk), "Hall — не відтворює відео");
        assert_eq!(item_label(&items[1], Lang::Uk), "Den");
        assert_eq!(said("Moved to Den", Lang::Ru), "Перенесено на Den");
        assert_eq!(said("Moved to Den", Lang::Uk), "Перенесено на Den");
        let late = "Could not move to Den: it did not start within 30 s. Still on Hall.";
        assert_eq!(
            said(late, Lang::Ru),
            "Не удалось перенести на Den: не запустилось за 30 с. Всё ещё на Hall."
        );
        assert_eq!(
            said(late, Lang::Uk),
            "Не вдалося перенести на Den: не почав показувати за 30 с. Залишилося на Hall."
        );
        assert_eq!(
            said("Could not move to Den: busy.", Lang::Ru),
            "Не удалось перенести на Den: busy."
        );
        assert_eq!(said("Moved to Den", Lang::En), "Moved to Den");
        assert_eq!(
            said("Could not move to Den: it did not start.", Lang::Ru),
            "Не удалось перенести на Den: не запустилось."
        );
    }

    #[test]
    fn a_kept_show_is_its_sent_state_until_its_tv_says_one() {
        let s = Shows::default();
        let sent = json!({"start": 30.0, "rate": 1.25});
        let f = s.keep(
            "row",
            "media",
            &[PathBuf::from("f.mkv")],
            "cast",
            "Den",
            &sent,
        );
        std::thread::sleep(Duration::from_millis(20));
        let (o, st, elapsed) = s.own("row").unwrap();
        assert_eq!(
            elapsed,
            Duration::ZERO,
            "no time gone by before its first state"
        );
        assert_eq!(
            (o.kind, o.way.as_str(), o.tv.as_str()),
            ("media", "cast", "Den")
        );
        assert_eq!(st, json!({"state": "loading", "pos": 30.0, "rate": 1.25}));
        let v = json!({"t": "media_state", "state": "playing", "pos": 40.0});
        s.heard("row", &f, &v);
        assert_eq!(s.own("row").unwrap().1, v);
        // A newer show on the row is not ended by the older one's end.
        let g = s.keep("row", "media", &[], "cast", "Den", &json!({"paused": true}));
        assert_eq!(s.own("row").unwrap().1["state"], "paused");
        s.ended("row", &f);
        assert!(s.has("row", &g) && !s.has("row", &f));
        s.heard("row", &g, &json!({"state": "stopped"}));
        assert!(s.own("row").is_none());
    }

    /// A new TV whose answers are scripted: what it was asked, in order.
    #[derive(Default)]
    struct FakeNew {
        says: Vec<News>,
        log: Arc<Mutex<Vec<String>>>,
        own_tracks: bool,
    }

    impl NewTv for FakeNew {
        fn start(&mut self, extra: Extra, news: mpsc::Sender<News>) {
            self.log
                .lock()
                .unwrap()
                .push(format!("start_new {}", extra()));
            for n in self.says.drain(..) {
                news.send(n).unwrap();
            }
            // Kept open, as a real one's thread keeps its sender while it runs.
            std::mem::forget(news);
        }
        fn tracks(&mut self, cmds: &[MediaCmd]) {
            for c in cmds {
                self.log
                    .lock()
                    .unwrap()
                    .push(format!("{} {:?}", c.do_, c.id.clone().flatten()));
            }
        }
        fn playing(&mut self) {
            self.log.lock().unwrap().push("playing".into());
        }
        fn keeps_own_tracks(&self) -> bool {
            self.own_tracks
        }
        fn stop(&mut self) {
            self.log.lock().unwrap().push("stop_new".into());
        }
    }

    struct FakeOld {
        log: Arc<Mutex<Vec<String>>>,
        gone: bool,
    }

    impl OldTv for FakeOld {
        fn stop(&mut self) {
            self.log.lock().unwrap().push("stop_old".into());
        }
        fn gone(&self) -> bool {
            self.gone
        }
    }

    /// `run` with a plan that stays as it is and nothing to hear at its end.
    fn go(
        from: &str,
        to: &str,
        plan: Plan,
        new: &mut dyn NewTv,
        old: &mut dyn OldTv,
        timeout: Duration,
    ) -> Moved {
        run(
            from,
            to,
            Arc::new(move || plan.clone()),
            new,
            old,
            timeout,
            &mut |_| {},
        )
    }

    fn moved(says: Vec<News>, plan: &Plan, gone: bool, timeout: Duration) -> (Moved, Vec<String>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut new = FakeNew {
            says,
            log: log.clone(),
            own_tracks: false,
        };
        let mut old = FakeOld {
            log: log.clone(),
            gone,
        };
        let m = go(
            "Living room TV",
            "Bedroom TV",
            plan.clone(),
            &mut new,
            &mut old,
            timeout,
        );
        let log = log.lock().unwrap().clone();
        (m, log)
    }

    fn state(s: &str) -> News {
        News::State(json!({"t": "media_state", "state": s}))
    }

    #[test]
    fn the_old_tv_stops_only_once_the_new_one_plays() {
        let plan = Plan {
            start: Some(12.0),
            rate: 1.0,
            ..Plan::default()
        };
        let (m, log) = moved(
            vec![News::Taken, state("loading"), state("playing")],
            &plan,
            false,
            Duration::from_secs(5),
        );
        assert_eq!(
            m,
            Moved {
                ok: true,
                words: "Moved to Bedroom TV".into()
            }
        );
        assert_eq!(log, [r#"start_new {"start":12.0}"#, "stop_old", "playing"]);
    }

    #[test]
    fn a_refusal_leaves_the_old_tv_as_it_was() {
        let (m, log) = moved(
            vec![News::Failed(Some("The TV is busy.".into()))],
            &Plan::default(),
            false,
            Duration::from_secs(5),
        );
        assert!(!m.ok);
        assert_eq!(
            m.words,
            "Could not move to Bedroom TV: The TV is busy. Still on Living room TV."
        );
        // Refused outright, it never took the start: whatever it shows is someone else's and goes on (4p).
        assert_eq!(log, ["start_new {}"]);
        // An error state, with its own words; an end without any. Taken, the show there is this move's: stopped.
        let (m, log) = moved(
            vec![
                News::Taken,
                News::State(json!({"state": "error", "detail": "no codec"})),
            ],
            &Plan::default(),
            false,
            Duration::from_secs(5),
        );
        assert!(m.words.contains(": no codec. Still on"), "{}", m.words);
        assert_eq!(log, ["start_new {}", "stop_new"]);
        let (m, _) = moved(
            vec![state("ended")],
            &Plan::default(),
            false,
            Duration::from_secs(5),
        );
        assert!(
            m.words.contains(": it did not start. Still on"),
            "{}",
            m.words
        );
    }

    #[test]
    fn a_tv_that_does_not_play_in_time_is_given_up() {
        let began = Instant::now();
        let (m, log) = moved(
            vec![News::Taken, state("loading")],
            &Plan::default(),
            false,
            Duration::from_millis(300),
        );
        assert!(began.elapsed() < Duration::from_secs(3));
        assert_eq!(
            m.words,
            "Could not move to Bedroom TV: it did not start within 30 s. Still on Living room TV."
        );
        assert_eq!(log, ["start_new {}", "stop_new"]);
    }

    #[test]
    fn the_wait_for_playing_starts_once_the_tv_took_the_show() {
        // Not taken yet (its person pairs it, or presses Allow): the new TV's side decides, not the 30 s.
        struct Later(Option<mpsc::Receiver<News>>, Arc<Mutex<Vec<String>>>);
        impl NewTv for Later {
            fn start(&mut self, _: Extra, news: mpsc::Sender<News>) {
                let rx = self.0.take().unwrap();
                std::thread::spawn(move || {
                    for n in rx {
                        let _ = news.send(n);
                    }
                });
            }
            fn tracks(&mut self, _: &[MediaCmd]) {}
            fn stop(&mut self) {
                self.1.lock().unwrap().push("stop_new".into());
            }
        }
        let log = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = mpsc::channel::<News>();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            tx.send(News::Taken).unwrap();
            tx.send(state("playing")).unwrap();
            std::thread::sleep(Duration::from_secs(2));
        });
        let mut new = Later(Some(rx), log.clone());
        let mut old = FakeOld {
            log: log.clone(),
            gone: false,
        };
        let m = go(
            "A",
            "B",
            Plan::default(),
            &mut new,
            &mut old,
            Duration::from_millis(300),
        );
        assert!(m.ok, "{}", m.words);
        assert_eq!(*log.lock().unwrap(), ["stop_old"]);
    }

    #[test]
    fn a_stop_from_the_new_tv_before_any_state_is_a_refusal() {
        let (m, log) = moved(
            vec![News::Taken, News::Failed(None)],
            &Plan::default(),
            false,
            Duration::from_secs(5),
        );
        assert!(!m.ok);
        assert!(
            m.words.contains(": it did not start. Still on"),
            "{}",
            m.words
        );
        assert_eq!(log, ["start_new {}", "stop_new"]);
    }

    #[test]
    fn a_new_tv_that_took_the_start_and_then_failed_is_stopped() {
        let (m, log) = moved(
            vec![News::Taken, News::Failed(Some("The TV went away.".into()))],
            &Plan::default(),
            false,
            Duration::from_secs(5),
        );
        assert!(!m.ok);
        assert_eq!(
            m.words,
            "Could not move to Bedroom TV: The TV went away. Still on Living room TV."
        );
        assert_eq!(log, ["start_new {}", "stop_new"]);
    }

    #[test]
    fn a_player_that_started_is_taken_before_anything_it_says() {
        let all = |rx: &mpsc::Receiver<News>| rx.try_iter().collect::<Vec<_>>();
        // Its state comes while its start returns: taken first, then the stop, and taken once only.
        let (tx, rx) = mpsc::channel();
        let told = Told::new(tx);
        told.state(&json!({"state": "stopped"}));
        told.started(&Ok(String::new()));
        assert_eq!(all(&rx), [News::Taken, News::Failed(None)]);
        let (tx, rx) = mpsc::channel();
        let told = Told::new(tx);
        told.started(&Ok(String::new()));
        told.state(&json!({"state": "playing"}));
        assert_eq!(
            all(&rx),
            [News::Taken, News::State(json!({"state": "playing"}))]
        );
        // A start it refused is not taken.
        let (tx, rx) = mpsc::channel();
        Told::new(tx).started(&Err("busy".into()));
        assert_eq!(all(&rx), [News::Failed(Some("busy".into()))]);
    }

    #[test]
    fn an_old_show_ended_meanwhile_is_not_stopped() {
        let (m, log) = moved(
            vec![state("playing")],
            &Plan::default(),
            true,
            Duration::from_secs(5),
        );
        assert!(m.ok);
        assert!(!log.contains(&"stop_old".to_string()), "{log:?}");
        let (m, _) = moved(
            vec![state("error")],
            &Plan::default(),
            true,
            Duration::from_secs(5),
        );
        assert_eq!(m.words, "Could not move to Bedroom TV: it did not start.");
    }

    #[test]
    fn tracks_are_asked_once_when_a_state_lists_them() {
        let plan = Plan {
            rate: 1.0,
            audio: Some(Track {
                lang: Some("de".into()),
                label: None,
            }),
            sub: Sub::Off,
            ..Plan::default()
        };
        let listed = json!({"state": "playing",
            "tracks": {"audio": [{"id": "a1", "lang": "en"}, {"id": "a2", "lang": "de-DE"}],
                       "sub": [{"id": "s1", "lang": "en"}]},
            "sel": {"audio": "a1", "sub": "s1"}});
        // The first playing state without them: they are waited for after the move.
        let (m, log) = moved(
            vec![
                state("playing"),
                News::State(listed.clone()),
                News::State(listed),
            ],
            &plan,
            false,
            Duration::from_secs(5),
        );
        assert!(m.ok);
        assert_eq!(
            log,
            [
                "start_new {}",
                "stop_old",
                "playing",
                r#"audio Some("a2")"#,
                "sub None"
            ]
        );
    }

    /// A Luch receiver on loopback that takes a `media`, says `states` and records every line it was sent.
    fn luch_tv(states: Vec<Value>) -> (SocketAddr, mpsc::Receiver<Value>) {
        luch_tv_after(states, Duration::ZERO)
    }

    /// `luch_tv`, its welcome `after` the hello (a TV slow to answer, or its person pairing).
    fn luch_tv_after(states: Vec<Value>, after: Duration) -> (SocketAddr, mpsc::Receiver<Value>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let mut say = |v: Value| {
                let _ = wr.write_all(luch_proto::control::line(&v).as_bytes());
            };
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                match v["t"].as_str() {
                    Some("hello") => {
                        std::thread::sleep(after);
                        say(json!({"t": "welcome", "v": 0, "modes": ["media"]}))
                    }
                    Some("media") => {
                        say(json!({"t": "media_ready"}));
                        for s in &states {
                            say(s.clone());
                        }
                    }
                    _ => {}
                }
                let _ = tx.send(v);
            }
        });
        (addr, rx)
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("luch-move-{}", crate::cast::token()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, b"film").unwrap();
        p
    }

    fn sent(rx: &mpsc::Receiver<Value>, t: &str) -> Value {
        loop {
            let v = rx.recv_timeout(Duration::from_secs(10)).expect(t);
            if v["t"] == t {
                return v;
            }
        }
    }

    #[test]
    fn a_show_moves_to_a_luch_tv_at_its_place_with_its_tracks() {
        let (addr, rx) = luch_tv(vec![
            json!({"t": "media_state", "state": "playing", "pos": 61.5,
            "tracks": {"audio": [{"id": "1", "lang": "en"}, {"id": "2", "lang": "fr", "label": "VF"}]},
            "sel": {"audio": "1"}}),
        ]);
        let target = crate::control::Target {
            to: addr,
            tls_port: 0,
            id: "tv".into(),
            name: "Bedroom TV".into(),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let mut new = LuchNew::new(target, vec![temp("Film.mkv")], "id-1", "PC", stop.clone());
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut old = FakeOld {
            log: log.clone(),
            gone: false,
        };
        let plan = plan(
            &json!({"state": "playing", "pos": 60.0, "rate": 1.5,
                "tracks": {"audio": [{"id": "x", "lang": "fr", "label": "VF"}]}, "sel": {"audio": "x"}}),
            "luch",
            Duration::from_secs(1),
        );
        let m = go(
            "Living room TV",
            "Bedroom TV",
            plan.clone(),
            &mut new,
            &mut old,
            Duration::from_secs(10),
        );
        assert_eq!(
            m,
            Moved {
                ok: true,
                words: "Moved to Bedroom TV".into()
            }
        );
        assert_eq!(*log.lock().unwrap(), ["stop_old"]);
        let media = sent(&rx, "media");
        assert_eq!(
            (media["start"].as_f64(), media["rate"].as_f64()),
            (Some(61.5), Some(1.5))
        );
        assert!(media["src"][0]["url"]
            .as_str()
            .unwrap()
            .contains("Film.mkv"));
        assert_eq!(
            sent(&rx, "media_cmd"),
            json!({"t": "media_cmd", "do": "audio", "id": "2"})
        );
        // The show goes on there until stopped from here.
        stop.store(true, Ordering::Relaxed);
        sent(&rx, "stop");
    }

    fn bedroom(addr: SocketAddr) -> crate::control::Target {
        crate::control::Target {
            to: addr,
            tls_port: 0,
            id: "tv".into(),
            name: "Bedroom TV".into(),
        }
    }

    #[test]
    fn the_place_is_taken_when_the_start_is_sent_not_before() {
        let (addr, rx) = luch_tv_after(
            vec![json!({"t": "media_state", "state": "playing"})],
            Duration::from_millis(400),
        );
        let mut new = LuchNew::new(
            bedroom(addr),
            vec![temp("Film.mkv")],
            "id-1",
            "PC",
            Arc::default(),
        );
        let mut old = FakeOld {
            log: Arc::default(),
            gone: false,
        };
        let began = Instant::now();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let a = asked.clone();
        let plan: PlanNow = Arc::new(move || {
            let at = began.elapsed();
            a.lock().unwrap().push(at);
            Plan {
                start: Some(10.0 + at.as_secs_f64()),
                rate: 1.0,
                ..Plan::default()
            }
        });
        let m = run(
            "A",
            "B",
            plan,
            &mut new,
            &mut old,
            Duration::from_secs(10),
            &mut |_| {},
        );
        assert!(m.ok, "{}", m.words);
        let media = sent(&rx, "media");
        let last = *asked.lock().unwrap().last().unwrap();
        assert!(
            last >= Duration::from_millis(400),
            "made before the TV answered: {last:?}"
        );
        assert!(media["start"].as_f64().unwrap() >= 10.4, "{media}");
        new.stop();
    }

    #[test]
    fn an_error_for_something_else_is_not_a_refusal() {
        let (addr, rx) = luch_tv(vec![
            json!({"t": "error", "code": "bad", "for": "volume", "detail": "No such level."}),
            json!({"t": "media_state", "state": "playing"}),
        ]);
        let mut new = LuchNew::new(
            bedroom(addr),
            vec![temp("Film.mkv")],
            "id-1",
            "PC",
            Arc::default(),
        );
        let mut old = FakeOld {
            log: Arc::default(),
            gone: false,
        };
        let m = go(
            "A",
            "B",
            Plan::default(),
            &mut new,
            &mut old,
            Duration::from_secs(10),
        );
        assert_eq!(m.words, "Moved to B");
        sent(&rx, "media");
        new.stop();
    }

    #[test]
    fn the_time_runs_out_however_many_states_come() {
        struct Chatty;
        impl NewTv for Chatty {
            fn start(&mut self, _: Extra, news: mpsc::Sender<News>) {
                std::thread::spawn(move || {
                    let _ = news.send(News::Taken);
                    for _ in 0..100 {
                        if news.send(state("loading")).is_err() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(30));
                    }
                });
            }
            fn tracks(&mut self, _: &[MediaCmd]) {}
            fn stop(&mut self) {}
        }
        let began = Instant::now();
        let m = go(
            "A",
            "B",
            Plan::default(),
            &mut Chatty,
            &mut FakeOld {
                log: Arc::default(),
                gone: false,
            },
            Duration::from_millis(300),
        );
        assert!(m.words.contains("within 30 s"), "{}", m.words);
        assert!(
            began.elapsed() < Duration::from_secs(1),
            "{:?}",
            began.elapsed()
        );
    }

    #[test]
    fn no_tracks_are_waited_for_when_none_are_asked_and_the_words_come_first() {
        let fr = Plan {
            rate: 1.0,
            audio: Some(Track {
                lang: Some("fr".into()),
                label: None,
            }),
            ..Plan::default()
        };
        for (plan, own_tracks, waits) in [
            (Plan::default(), false, false),
            (fr.clone(), true, false),
            (fr, false, true),
        ] {
            let log = Arc::new(Mutex::new(Vec::new()));
            let mut new = FakeNew {
                says: vec![state("playing")],
                log: log.clone(),
                own_tracks,
            };
            let mut old = FakeOld {
                log: log.clone(),
                gone: false,
            };
            let began = Instant::now();
            let mut said_at = None;
            let m = run(
                "A",
                "B",
                Arc::new(move || plan.clone()),
                &mut new,
                &mut old,
                Duration::from_millis(800),
                &mut |m| said_at = Some((began.elapsed(), m.words.clone())),
            );
            let (at, words) = said_at.unwrap();
            assert_eq!((m.ok, words.as_str()), (true, "Moved to B"));
            assert!(at < Duration::from_millis(300), "said late: {at:?}");
            let took = began.elapsed();
            if waits {
                assert!(
                    took >= Duration::from_millis(700),
                    "no wait for the tracks: {took:?}"
                );
            } else {
                assert!(
                    took < Duration::from_millis(300),
                    "waited for nothing: {took:?}"
                );
            }
        }
    }

    #[test]
    fn a_show_coming_to_a_row_is_not_its_own_until_it_plays() {
        let s = Shows::default();
        let old = s.keep("row", "media", &[], "cast", "Den", &json!({}));
        let new = s.coming("row", "media", &[PathBuf::from("b.mkv")], "luch", "Den");
        assert!(s.has("row", &old) && !s.has("row", &new));
        assert_eq!(s.own("row").unwrap().0.files, Vec::<PathBuf>::new());
        s.heard(
            "row",
            &new,
            &json!({"t": "media_state", "state": "playing", "pos": 3.0}),
        );
        s.settled("row", &new);
        assert!(s.has("row", &new) && !s.has("row", &old));
        assert_eq!(s.own("row").unwrap().1["pos"], 3.0);
        // A failed move leaves nothing behind.
        let other = s.coming("other", "media", &[], "luch", "Hall");
        s.ended("other", &other);
        s.settled("other", &other);
        assert!(s.own("other").is_none());
    }

    #[test]
    fn a_luch_tv_that_refuses_is_told_nothing_more() {
        let (addr, rx) = luch_tv(vec![json!({"t": "media_state", "state": "error",
            "detail": "Cannot play this video."})]);
        let target = crate::control::Target {
            to: addr,
            tls_port: 0,
            id: "tv".into(),
            name: "Bedroom TV".into(),
        };
        let mut new = LuchNew::new(target, vec![temp("Film.mkv")], "id-1", "PC", Arc::default());
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut old = FakeOld {
            log: log.clone(),
            gone: false,
        };
        let m = go(
            "Living room TV",
            "Bedroom TV",
            Plan::default(),
            &mut new,
            &mut old,
            Duration::from_secs(10),
        );
        assert_eq!(
            m.words,
            "Could not move to Bedroom TV: Cannot play this video. Still on Living room TV."
        );
        assert!(log.lock().unwrap().is_empty());
        sent(&rx, "media");
        sent(&rx, "stop");
    }

    #[test]
    fn a_show_moves_to_a_chromecast_at_its_place_and_speed() {
        use crate::tvs::fake_cast::FakeCast;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let fake = rt.block_on(FakeCast::start(600.0));
        let d = crate::tvs::mdns::device(
            "127.0.0.1",
            fake.port,
            &crate::tvs::txt_map(&[b"id=abc".to_vec(), b"fn=Den".to_vec(), b"ca=4101".to_vec()]),
        )
        .unwrap();
        let player = crate::tvs::media::Player::new().unwrap();
        let mut new = PlayerNew::new(
            &player,
            "cast:abc",
            d,
            vec![temp("Film.mp4")],
            Arc::new(|_| {}),
        );
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut old = FakeOld {
            log: log.clone(),
            gone: false,
        };
        let plan = Plan {
            start: Some(42.0),
            rate: 1.5,
            ..Plan::default()
        };
        let m = go(
            "Living room TV",
            "Den",
            plan.clone(),
            &mut new,
            &mut old,
            Duration::from_secs(15),
        );
        assert_eq!(
            m,
            Moved {
                ok: true,
                words: "Moved to Den".into()
            }
        );
        assert_eq!(*log.lock().unwrap(), ["stop_old"]);
        let tv = fake.tv.lock().unwrap();
        assert_eq!(tv.loaded.last().unwrap()["currentTime"], 42.0);
        drop(tv);
        let until = Instant::now() + Duration::from_secs(10);
        while fake.tv.lock().unwrap().rate != 1.5 {
            assert!(Instant::now() < until, "the speed was never set");
            std::thread::sleep(Duration::from_millis(50));
        }
        player.stop("cast:abc");
    }

    #[test]
    fn a_failed_start_on_a_tv_without_luch_leaves_its_row_alone() {
        use crate::tvs::fake_cast::FakeCast;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let fake = rt.block_on(FakeCast::start(600.0));
        let d = crate::tvs::mdns::device(
            "127.0.0.1",
            fake.port,
            &crate::tvs::txt_map(&[b"id=abc".to_vec(), b"fn=Den".to_vec(), b"ca=4101".to_vec()]),
        )
        .unwrap();
        let player = crate::tvs::media::Player::new().unwrap();
        player
            .start(
                "cast:abc",
                &d,
                crate::tvs::media::What::Files(vec![temp("Own.mp4")]),
                None,
                Arc::new(|_| {}),
            )
            .unwrap();
        let mut new = PlayerNew::new(
            &player,
            "cast:abc",
            d,
            vec![PathBuf::from("/no/such.mp4")],
            Arc::new(|_| {}),
        );
        let m = go(
            "A",
            "Den",
            Plan::default(),
            &mut new,
            &mut FakeOld {
                log: Arc::default(),
                gone: false,
            },
            Duration::from_secs(5),
        );
        assert!(!m.ok);
        assert_eq!(
            player.playing(),
            ["cast:abc"],
            "the row's own show was stopped"
        );
        player.stop("cast:abc");
    }

    // ---- a screen or a sound moved: the new session alongside the old one ----

    use crate::pipeline::Signals;

    fn watch(
        new: &Arc<Signals>,
        end: &Arc<End>,
        old: &Arc<Signals>,
        timeout: Duration,
    ) -> std::thread::JoinHandle<Moved> {
        let (new, end, old) = (new.clone(), end.clone(), old.clone());
        std::thread::spawn(move || mirror("Living room TV", "Den", &new, &end, &old, timeout))
    }

    /// The old session is left running while the new one starts, and stopped (marked moved) once the new TV took it.
    #[test]
    fn a_moved_screen_stops_the_old_session_once_the_new_tv_takes_it() {
        let (new, old, end) = (
            Arc::new(Signals::default()),
            Arc::new(Signals::default()),
            Arc::new(End::default()),
        );
        let w = watch(&new, &end, &old, Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(200));
        assert!(!old.stop.load(Ordering::Relaxed), "still on the old TV");
        new.started.store(true, Ordering::Relaxed);
        let m = w.join().unwrap();
        assert_eq!((m.ok, m.words.as_str()), (true, "Moved to Den"));
        assert!(old.stop.load(Ordering::Relaxed) && old.moved.load(Ordering::Relaxed));
        assert!(!new.stop.load(Ordering::Relaxed) && !new.moved.load(Ordering::Relaxed));
    }

    /// A refusal leaves the old session as it was, and says where the show still is.
    #[test]
    fn a_refused_move_leaves_the_old_session_running() {
        let (new, old, end) = (
            Arc::new(Signals::default()),
            Arc::new(Signals::default()),
            Arc::new(End::default()),
        );
        let w = watch(&new, &end, &old, Duration::from_secs(5));
        *end.lock().unwrap() = Some(Some(
            r#"start: receiver: {"code":"busy","for":"start","t":"error"}"#.into(),
        ));
        let m = w.join().unwrap();
        assert!(!m.ok);
        assert_eq!(
            m.words,
            "Could not move to Den: the TV is busy. Still on Living room TV."
        );
        assert!(!old.stop.load(Ordering::Relaxed) && !old.moved.load(Ordering::Relaxed));
        // Ended without an error before it started: a refusal too.
        let (new, end) = (Arc::new(Signals::default()), Arc::new(End::default()));
        *end.lock().unwrap() = Some(None);
        let m = watch(&new, &end, &old, Duration::from_secs(5))
            .join()
            .unwrap();
        assert_eq!(
            m.words,
            "Could not move to Den: it did not start. Still on Living room TV."
        );
        assert!(!old.stop.load(Ordering::Relaxed));
    }

    /// A new session that does not start in time is stopped (marked moved, so it says nothing of its own end).
    #[test]
    fn a_new_session_that_does_not_start_in_time_is_stopped() {
        let (new, old, end) = (
            Arc::new(Signals::default()),
            Arc::new(Signals::default()),
            Arc::new(End::default()),
        );
        let m = watch(&new, &end, &old, Duration::from_millis(300))
            .join()
            .unwrap();
        assert!(!m.ok);
        assert_eq!(
            m.words,
            "Could not move to Den: it did not start within 30 s. Still on Living room TV."
        );
        assert!(new.stop.load(Ordering::Relaxed) && new.moved.load(Ordering::Relaxed));
        assert!(!old.stop.load(Ordering::Relaxed));
    }

    /// The old session ended meanwhile: neither stopped again nor said to be still on.
    #[test]
    fn an_old_session_that_ended_meanwhile_is_not_spoken_of() {
        let (new, old, end) = (
            Arc::new(Signals::default()),
            Arc::new(Signals::default()),
            Arc::new(End::default()),
        );
        old.stop.store(true, Ordering::Relaxed);
        *end.lock().unwrap() = Some(Some("busy".into()));
        let m = watch(&new, &end, &old, Duration::from_secs(5))
            .join()
            .unwrap();
        assert_eq!(m.words, "Could not move to Den: it did not start.");
        assert!(!old.moved.load(Ordering::Relaxed));
        let (new, end) = (Arc::new(Signals::default()), Arc::new(End::default()));
        new.started.store(true, Ordering::Relaxed);
        let m = watch(&new, &end, &old, Duration::from_secs(5))
            .join()
            .unwrap();
        assert_eq!((m.ok, m.words.as_str()), (true, "Moved to Den"));
        assert!(
            !old.moved.load(Ordering::Relaxed),
            "not stopped by the move"
        );
    }

    /// A receiver's refusal in plain words by its code, in every language; what the person decided as it is
    /// told; anything else (the program's own text) as "it did not start".
    #[test]
    fn a_refusal_is_said_in_plain_words() {
        let refused = |code: &str| {
            plain_why(&format!(
                r#"start: receiver: {{"code":"{code}","detail":"refused on this PC","t":"error"}}"#
            ))
        };
        assert_eq!(refused("not_allowed"), "it was not allowed on the TV");
        assert_eq!(refused("busy"), "the TV is busy");
        assert_eq!(refused("start_failed"), "the TV could not start it");
        assert_eq!(refused("codec"), "the TV cannot play this picture");
        assert_eq!(refused("cannot_decode"), "the TV cannot play this picture");
        assert_eq!(refused("something_new"), "the TV refused it");
        assert_eq!(
            plain_why("Living room TV refused the connection"),
            "it was not allowed on the TV"
        );
        assert_eq!(
            plain_why("control channel: Den refused the connection (os error 10061)"),
            "it was not allowed on the TV"
        );
        assert_eq!(plain_why("(no code was typed)"), "no code was entered");
        assert_eq!(plain_why("(Den)"), "it did not start");
        assert_eq!(
            plain_why(&format!(
                "Living room TV {} (SetAVTransportURI: UPnP error 714 (Illegal MIME-type))",
                "will not play this PC's screen as a live video"
            )),
            "the TV cannot show this screen"
        );
        assert_eq!(
            plain_why("DuplicateOutput: The parameter is incorrect. (0x80070057)"),
            "it did not start"
        );
        let busy = "Could not move to Den: the TV is busy. Still on Living room TV.";
        assert_eq!(
            said(busy, Lang::Ru),
            "Не удалось перенести на Den: телевизор занят. Всё ещё на Living room TV."
        );
        assert_eq!(
            said(busy, Lang::Uk),
            "Не вдалося перенести на Den: телевізор зайнятий. Залишилося на Living room TV."
        );
        for (en, ru, uk) in [
            (
                "it was not allowed on the TV",
                "на телевизоре не разрешили",
                "на телевізорі не дозволили",
            ),
            (
                "the TV could not start it",
                "телевизор не смог его запустить",
                "телевізор не зміг це запустити",
            ),
            (
                "the TV cannot play this picture",
                "телевизор не может показать такую картинку",
                "телевізор не може показати таку картинку",
            ),
            (
                "the TV refused it",
                "телевизор отказал",
                "телевізор відмовив",
            ),
        ] {
            let s = format!("Could not move to Den: {en}.");
            assert_eq!(
                said(&s, Lang::Ru),
                format!("Не удалось перенести на Den: {ru}.")
            );
            assert_eq!(
                said(&s, Lang::Uk),
                format!("Не вдалося перенести на Den: {uk}.")
            );
        }
    }

    /// What a person decided or the TV's state, by kind, as fixed words (translated too); a TV's own guidance (AirPlay's
    /// settings) as it is told.
    #[test]
    fn a_persons_answer_is_said_by_its_kind() {
        let cases = [
            ("start: refused on the TV", "it was not allowed on the TV"),
            (
                "Den was refused too often from here",
                "it was not allowed on the TV",
            ),
            (
                "the request was closed on Den",
                "it was not allowed on the TV",
            ),
            (
                "nobody pressed Allow on the TV",
                "nobody answered on the TV",
            ),
            ("nobody answered on Den", "nobody answered on the TV"),
            (
                "the TV does not answer: it is off, or Luch is not open on it",
                "the TV does not answer",
            ),
            (
                "control channel: Den: Подключение не установлено (os error 10060)",
                "the TV does not answer",
            ),
            ("Den: Connection refused", "the TV does not answer"),
            (
                "Den is already asking about another device",
                "the TV is busy",
            ),
            (
                "the TV is showing something else and did not let this in",
                "the TV is busy",
            ),
            ("wrong code: try again", "no code was entered"),
            ("no code was entered for Den", "no code was entered"),
            (
                "Den will not play this PC's screen as a live video (UPnP error 714)",
                "the TV cannot show this screen",
            ),
            (
                "Den did not fetch this PC's screen",
                "the TV cannot show this screen",
            ),
            (
                "it takes no screen mirroring, only sound",
                "the TV cannot show this screen",
            ),
        ];
        for (e, why) in cases {
            assert_eq!(plain_why(e), why, "{e}");
        }
        for (en, ru, uk) in [
            (
                "nobody answered on the TV",
                "на телевизоре никто не ответил",
                "на телевізорі ніхто не відповів",
            ),
            (
                "the TV does not answer",
                "телевизор не отвечает",
                "телевізор не відповідає",
            ),
            ("no code was entered", "код не введён", "код не введено"),
            (
                "the TV cannot show this screen",
                "телевизор не может показать этот экран",
                "телевізор не може показати цей екран",
            ),
        ] {
            let s = format!("Could not move to Den: {en}. Still on Hall.");
            assert_eq!(
                said(&s, Lang::Ru),
                format!("Не удалось перенести на Den: {ru}. Всё ещё на Hall.")
            );
            assert_eq!(
                said(&s, Lang::Uk),
                format!("Не вдалося перенести на Den: {uk}. Залишилося на Hall.")
            );
        }
    }

    /// A new session that ends while the move is watched is seen at once: the watcher never holds its end while
    /// it waits (a refusal was once seen only when the 30 s ran out, the session's thread kept from writing it).
    #[test]
    fn a_new_session_that_ends_while_watched_is_seen_at_once() {
        for _ in 0..5 {
            let (new, old, end) = (
                Arc::new(Signals::default()),
                Arc::new(Signals::default()),
                Arc::new(End::default()),
            );
            let w = watch(&new, &end, &old, Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(100));
            let at = Instant::now();
            *end.lock().unwrap() = Some(Some("start: busy".into()));
            let written = at.elapsed();
            let m = w.join().unwrap();
            assert!(
                written < Duration::from_millis(200),
                "the end waited {written:?}"
            );
            assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());
            assert!(!m.words.contains("30 s"), "{}", m.words);
        }
    }
}
