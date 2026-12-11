//! What a Luch TV shows (PROTOCOL.md 4o) and its controls, for the tray. What it shows is kept with its levels on the
//! levels' board (levels.rs): from every welcome (a session's, the short query's, which asks a paired TV over TLS with
//! its pin) and from the `show_state` the TV pushes on a session whose hello wants `show`. The line next to the TV's
//! name and the buttons of its menu are luch-proto's (`luch_proto::show`), the same on every sender; luch-parity's
//! `spec/show.json` holds them to it. A button is sent on a quiet connection of its own (`control`), or on this PC's
//! own session when the show is this PC's (`Own`).

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use luch_proto::msg::Message;
pub use luch_proto::show::{Button, Show};

use crate::lang::Lang;
use serde_json::{json, Value};

use crate::control::Stream;
use crate::pair;

/// How long a command waits for the TV's refusal; silence is a yes (the next show_state says what it did).
pub const ANSWER: Duration = Duration::from_millis(1500);

/// How long a button's connection may take to open, TLS and welcome included: a person is waiting on the menu.
pub const OPEN_WITHIN: Duration = Duration::from_secs(3);

/// The `media_cmd` a button sends (`{"t":"media_cmd","do",…}`), as luch-proto builds it.
pub fn command(b: &Button) -> Value {
    b.cmd().to_value()
}

/// Sends `cmd` (a `media_cmd`) to the receiver at `to` on a connection of its own: with `tls` (this PC's certificate
/// and the TV's pin) as a device paired with it, `to` its TLS address. `press` sends nothing to a TV it is not paired
/// with; None (the plain port) is for luch-parity's fake receiver, which has no TLS. Its hello wants only `control`,
/// so the TV lets it in quietly (no toast, not listed as connected); then the command, 1.5 s for the TV's refusal (a
/// `show_state` meanwhile only says what it shows now: a refusal may still follow), and bye. `who`: this PC's id and
/// name. `key`: the TV's key on the levels' board, where what it says it shows goes (its welcome over TLS, each
/// `show_state`): the menu shows the command's effect at once. Err: why it was not done, in words.
pub fn control(
    to: SocketAddr,
    local: Option<IpAddr>,
    tls: Option<(&pair::Identity, pair::Fingerprint)>,
    who: (&str, &str),
    cmd: &Value,
    key: Option<&str>,
) -> Result<(), String> {
    let hello = luch_proto::control::hello(who.0, who.1, &["control"]);
    let opened = match tls {
        Some((me, pin)) => crate::control::open_pinned(to, local, me, pin, &hello, OPEN_WITHIN),
        None => crate::control::open_plain(to, local, &hello, OPEN_WITHIN),
    };
    let (wr, mut rd, first) = opened.map_err(|e| match e.kind() {
        io::ErrorKind::TimedOut => "the TV did not answer".to_string(),
        _ if e.to_string().contains(pair::PIN_MISMATCH) => {
            format!("{}: forget the pairing to pair again", pair::PIN_MISMATCH)
        }
        _ => format!("the TV could not be reached: {e}"),
    })?;
    if first["t"] != "welcome" {
        let _ = wr.write_line(&json!({"t": "bye"}));
        wr.shutdown();
        return Err(match first["t"].as_str() {
            Some("pair" | "pair_refused") => "this PC is not paired with the TV".into(),
            _ => refusal(&first),
        });
    }
    // A paired welcome says what it shows (the plain port's only busy, to a stranger).
    if let (Some(k), Some(_)) = (key, tls) {
        crate::levels::board().welcome(k, &first);
    }
    wr.write_line(cmd)
        .map_err(|e| format!("the TV could not be reached: {e}"))?;
    let until = Instant::now() + ANSWER;
    // The show as last told, and whether it changed since the command: the TV tells a newcomer what it shows at
    // once, so a show_state alone is no sign the command arrived.
    let mut last = first.get("show").cloned();
    let mut heard = false;
    let answer = loop {
        let Some(left) = until.checked_duration_since(Instant::now()) else {
            break Ok(());
        };
        match rd.next(Some(left)) {
            Ok(Some(v)) if v["t"] == "error" && v["for"] == "media_cmd" => break Err(refusal(&v)),
            // What it shows now: a change is the command done, unless a refusal follows.
            Ok(Some(v)) if v["t"] == "show_state" => {
                if let Some(k) = key {
                    crate::levels::board().heard(k, &v);
                }
                if v.get("show") != last.as_ref() {
                    heard = true;
                    last = v.get("show").cloned();
                }
            }
            Ok(Some(v)) if v["t"] == "ping" => {
                let _ = wr.write_line(&json!({"t": "pong", "n": v["n"]}));
            }
            // Anything else pushed meanwhile (volume, device) is not the answer.
            Ok(Some(_)) => {}
            Err(e) if e.kind() == io::ErrorKind::TimedOut => break Ok(()),
            // Gone without a word (or a change): the command may never have arrived.
            Ok(None) | Err(_) if !heard => {
                break Err("the TV closed the connection before it answered".to_string())
            }
            Ok(None) | Err(_) => break Ok(()),
        }
    };
    let _ = wr.write_line(&json!({"t": "bye"}));
    wr.shutdown();
    answer
}

/// The TV's refusal of a command in words: its own when it gave some, else by its code.
pub fn refusal(v: &Value) -> String {
    let detail = luch_proto::show::short(v["detail"].as_str().unwrap_or(""));
    if !detail.is_empty() {
        return detail;
    }
    match v["code"].as_str() {
        Some("not_allowed") => "only a paired device controls another's show".into(),
        Some("nothing_shown") => "nothing is shown on the TV".into(),
        Some("cannot") => "the show cannot do that now".into(),
        Some(c) => format!("the TV refused it ({})", luch_proto::show::short(c)),
        None => "the TV refused it".into(),
    }
}

/// The name in a `stop` of `stopped_elsewhere` (PROTOCOL.md 4o): made up on another device, so one short plain line
/// (as the show's line has names); empty when it has none.
pub fn who_stopped(v: &Value) -> String {
    luch_proto::show::short(v["who"].as_str().unwrap_or(""))
}

/// What the person is told when another device stopped this PC's show: `who`, already one plain line, or another
/// device when it is empty.
pub fn stopped_text(who: &str, lang: Lang) -> String {
    match (lang, who.is_empty()) {
        (Lang::Ru, true) => "Показ остановили с другого устройства".into(),
        (Lang::Ru, false) => format!("{who} остановил(а) показ"),
        (Lang::Uk, true) => "Показ зупинили з іншого пристрою".into(),
        (Lang::Uk, false) => format!("{who} зупинив(-ла) показ"),
        (Lang::En, true) => "Another device stopped the show".into(),
        (Lang::En, false) => format!("{who} stopped the show"),
    }
}

/// A TV's levels and the line of what it shows, as its menu row has them after its name: "🔊 35% · ▶ showing Film
/// from Phone"; either alone when the other is empty.
pub fn with_levels(levels: &str, show: &str) -> String {
    match (levels.is_empty(), show.is_empty()) {
        (_, true) => levels.to_string(),
        (true, false) => show.to_string(),
        (false, false) => format!("{levels} · {show}"),
    }
}

/// What a TV's menu row says of its show and offers for it: the line (empty when nothing is shown), and the buttons
/// only for a TV paired with this PC (`paired`): another device's show is controlled only by a paired one, and a
/// stranger is told only busy anyway. `key`: the TV's board key (levels::key); `own_id`: this PC's hello id.
pub fn row(key: &str, own_id: &str, paired: bool) -> (String, Vec<Button>) {
    let s = crate::levels::board().show(key);
    let buttons = if paired { s.buttons() } else { Vec::new() };
    (s.text(own_id), buttons)
}

/// Presses `b` for the show on the TV at `to` (its plain control address; `tls_port`, `tv_id` as discovery says
/// them), as the tray's button does: this PC's own show (its `from.id` is `who.0`) on the session that shows it,
/// when it is still open; any show on a connection of its own over TLS with the TV's pin (`control`), as a device
/// paired with it. Nothing is sent to a TV this PC is not paired with. `dir`: where the pins and this PC's
/// certificate are kept (pair::config_dir). Err: why it was not done, in words.
pub fn press(
    dir: &std::path::Path,
    to: SocketAddr,
    tls_port: u16,
    tv_id: &str,
    who: (&str, &str),
    b: &Button,
) -> Result<(), String> {
    press_cmd(dir, to, tls_port, tv_id, who, &command(b))
}

/// `press` with the `media_cmd` itself (`cmd`), as the browser extension's host sends one of its page's.
pub fn press_cmd(
    dir: &std::path::Path,
    to: SocketAddr,
    tls_port: u16,
    tv_id: &str,
    who: (&str, &str),
    cmd: &Value,
) -> Result<(), String> {
    let cmd = cmd.clone();
    let key = crate::levels::key(&to);
    if is_own(&crate::levels::board().show(&key), who.0) && send_own(&key, &cmd) {
        return Ok(());
    }
    let Some(pin) = pair::pinned_fp(dir, tv_id) else {
        return Err(
            "this PC is not paired with the TV: only a paired device controls what it shows".into(),
        );
    };
    if tls_port == 0 {
        return Err("the TV was paired but now offers no encryption: refused".into());
    }
    let me = pair::Identity::load(dir).map_err(|e| format!("this PC's certificate: {e}"))?;
    let mut tls_to = to;
    tls_to.set_port(tls_port);
    control(tls_to, None, Some((&me, pin)), who, &cmd, Some(&key))
}

/// A button's label in the tray's language: luch-proto's English, or its translation.
pub fn label(b: &Button, lang: Lang) -> &'static str {
    // As [Russian, Ukrainian].
    let words = match b.label {
        "Previous" => ["Предыдущее", "Попереднє"],
        "Play" => ["Воспроизвести", "Відтворити"],
        "Pause" => ["Пауза", "Пауза"],
        "Back 10 s" => ["Назад на 10 с", "Назад на 10 с"],
        "Forward 10 s" => ["Вперёд на 10 с", "Вперед на 10 с"],
        "Next" => ["Следующее", "Наступне"],
        "Stop the show" => ["Остановить показ", "Зупинити показ"],
        other => return other,
    };
    match lang {
        Lang::En => b.label,
        Lang::Ru => words[0],
        Lang::Uk => words[1],
    }
}

/// Text for a Windows menu item: `&` is shown as itself, not as the next letter's shortcut.
pub fn menu_text(s: &str) -> String {
    s.replace('&', "&&")
}

/// A line the TV sent on a session that the session itself does not take: its levels and what it shows go on the
/// board under `key` (levels::key), a refusal of a command sent on it (`media_cmd`) is logged.
pub fn session_heard(key: &str, v: &Value) {
    if v["t"] == "error" && v["for"] == "media_cmd" {
        eprintln!("[luch-win] the TV did not do it: {}", refusal(v));
        return;
    }
    crate::levels::board().heard(key, v);
}

/// The connections this PC's own shows are on, by the TV's board key (levels::key): a command for this PC's own show
/// goes on the connection that started it (PROTOCOL.md 4o, "Who may"), as luchd does.
fn own() -> &'static Mutex<HashMap<String, Stream>> {
    static O: OnceLock<Mutex<HashMap<String, Stream>>> = OnceLock::new();
    O.get_or_init(Default::default)
}

/// A show of this PC's (its hello id `own_id`) on the connection `wr` to the TV at board key `key`, known while this
/// lives; when it goes, what the board says this PC shows there goes with it.
pub struct Own {
    key: String,
    wr: Stream,
    own_id: String,
}

impl Own {
    pub fn new(key: String, wr: Stream, own_id: String) -> Own {
        own().lock().unwrap().insert(key.clone(), wr.clone());
        Own { key, wr, own_id }
    }
}

impl Drop for Own {
    fn drop(&mut self) {
        let mut o = own().lock().unwrap();
        if o.get(&self.key).is_some_and(|w| w.same(&self.wr)) {
            o.remove(&self.key);
        }
        drop(o);
        crate::levels::board().own_show_ended(&self.key, &self.own_id);
    }
}

/// Whether this PC's own session to the TV at `key` is open (it shows something there, or is about to).
pub fn own_open(key: &str) -> bool {
    own().lock().unwrap().contains_key(key)
}

/// Sends `cmd` on this PC's own session to the TV at `key`, when there is one; false when there is none.
pub fn send_own(key: &str, cmd: &Value) -> bool {
    let wr = own().lock().unwrap().get(key).cloned();
    wr.is_some_and(|w| w.write_line(cmd).is_ok())
}

/// Whether the show `s` is this PC's own (its `from.id` is this PC's hello id).
pub fn is_own(s: &Show, own_id: &str) -> bool {
    s.now
        .as_ref()
        .and_then(|n| n.from.as_ref())
        .is_some_and(|f| !f.id.is_empty() && f.id == own_id)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn temp(what: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("luch-show-{what}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// A fake paired receiver on TLS: its certificate, and what it does with the connection (`serve`: the hello, then
    /// lines through the stream). Returns its address, its pin, and what `serve` returns.
    pub(crate) fn tls_tv<T: Send + 'static>(
        serve: impl FnOnce(Value, &mut dyn FnMut() -> Option<Value>, &mut dyn FnMut(Value)) -> T
            + Send
            + 'static,
    ) -> (
        SocketAddr,
        pair::Fingerprint,
        std::thread::JoinHandle<Option<T>>,
    ) {
        let dir = temp("tv");
        let id = pair::Identity::load_receiver(&dir).unwrap();
        let config = id.server_config().unwrap();
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let conn = rustls::ServerConnection::new(config).unwrap();
            let tls = rustls::StreamOwned::new(conn, s);
            let tls = std::sync::Arc::new(Mutex::new(tls));
            let mut rd = BufReader::new(Shared(tls.clone()));
            let mut line = String::new();
            // A sender that refused the handshake says nothing.
            if rd.read_line(&mut line).unwrap_or(0) == 0 {
                let _ = std::fs::remove_dir_all(&dir);
                return None;
            }
            let hello: Value = serde_json::from_str(&line).unwrap();
            let mut next = || {
                let mut line = String::new();
                match rd.read_line(&mut line) {
                    Ok(n) if n > 0 => serde_json::from_str(&line).ok(),
                    _ => None,
                }
            };
            let w = tls.clone();
            let mut say = move |v: Value| {
                let mut t = w.lock().unwrap();
                let _ = t.write_all(luch_proto::control::line(&v).as_bytes());
                let _ = t.flush();
            };
            let r = serve(hello, &mut next, &mut say);
            let _ = std::fs::remove_dir_all(&dir);
            Some(r)
        });
        (at, id.fp, h)
    }

    /// One TLS stream read and written by the fake TV's one thread.
    struct Shared(
        std::sync::Arc<Mutex<rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>>>,
    );
    impl io::Read for Shared {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.lock().unwrap().read(buf)
        }
    }

    fn sender() -> (pair::Identity, std::path::PathBuf) {
        let dir = temp("sender");
        (pair::Identity::load(&dir).unwrap(), dir)
    }

    /// A button: hello wanting only control (over TLS, as version 1, no probe), the command, bye; the TV's refusal
    /// comes back in words, even after a show_state.
    #[test]
    fn a_button_is_sent_on_a_quiet_connection_of_its_own() {
        let (me, dir) = sender();
        for refuse in [false, true] {
            let (at, pin, tv) = tls_tv(move |hello, next, say| {
                say(json!({"t": "welcome", "v": 1}));
                let cmd = next().unwrap();
                say(
                    json!({"t": "show_state", "show": {"kind": "media", "title": "Film",
                    "from": {"id": "x", "name": "Phone"}}}),
                );
                if refuse {
                    say(json!({"t": "error", "code": "cannot", "for": "media_cmd"}));
                }
                let bye = next().unwrap();
                (hello, cmd, bye)
            });
            let forward = Button {
                do_: "skip",
                by: Some(10),
                label: "Forward 10 s",
            };
            let r = control(
                at,
                None,
                Some((&me, pin)),
                ("s", "Windows PC"),
                &command(&forward),
                Some("10.8.8.8:47800"),
            );
            let (hello, sent, bye) = tv.join().unwrap().unwrap();
            assert_eq!(hello["want"], json!(["control"]));
            assert_eq!((hello["v"].as_u64(), hello.get("probe")), (Some(1), None));
            assert_eq!(sent, json!({"t": "media_cmd", "do": "skip", "by": 10.0}));
            assert_eq!(bye["t"], "bye");
            // What it showed after the command is in the menu at once.
            assert_eq!(
                crate::levels::board().row_text("10.8.8.8:47800", "s"),
                "▶ showing Film from Phone"
            );
            if refuse {
                assert_eq!(r, Err("the show cannot do that now".to_string()));
            } else {
                assert_eq!(r, Ok(()));
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// luch-parity's fake receiver has no TLS: the same hello, command and bye on its plain port.
    #[test]
    fn the_command_goes_the_same_on_a_plain_port() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = l.local_addr().unwrap();
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut got = Vec::new();
            let mut line = String::new();
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                if v["t"] == "hello" {
                    (&s).write_all(b"{\"t\":\"welcome\",\"v\":0}\n").unwrap();
                }
                if v["t"] == "media_cmd" {
                    (&s).write_all(b"{\"t\":\"show_state\",\"show\":{\"kind\":\"none\"}}\n")
                        .unwrap();
                }
                got.push(v);
            }
            got
        });
        let cmd = json!({"t": "media_cmd", "do": "stop"});
        assert_eq!(
            control(at, None, None, ("s", "Windows PC"), &cmd, None),
            Ok(())
        );
        let got = tv.join().unwrap();
        let kinds: Vec<_> = got.iter().map(|v| v["t"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["hello", "media_cmd", "bye"]);
        assert_eq!(got[0]["want"], json!(["control"]));
    }

    /// A TV that hangs up after the command without a word: not a yes.
    #[test]
    fn a_tv_gone_without_an_answer_is_a_failure() {
        let (me, dir) = sender();
        let (at, pin, tv) = tls_tv(|_, next, say| {
            say(json!({"t": "welcome", "v": 1}));
            let _ = next();
        });
        let stop = command(&Button {
            do_: "stop",
            by: None,
            label: "Stop the show",
        });
        let r = control(at, None, Some((&me, pin)), ("s", "Windows PC"), &stop, None);
        tv.join().unwrap();
        assert!(r.unwrap_err().contains("closed"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The TV tells a newcomer what it shows at once: that same show again, then a hang-up, is no sign the command
    /// arrived.
    #[test]
    fn the_same_show_then_a_hang_up_is_not_a_yes() {
        let (me, dir) = sender();
        let film = json!({"kind": "media", "title": "Film", "state": "playing"});
        let (at, pin, tv) = tls_tv(move |_, next, say| {
            say(json!({"t": "welcome", "v": 1, "show": film}));
            say(json!({"t": "show_state", "show": film}));
            let _ = next();
        });
        let pause = json!({"t": "media_cmd", "do": "pause"});
        let r = control(
            at,
            None,
            Some((&me, pin)),
            ("s", "Windows PC"),
            &pause,
            None,
        );
        tv.join().unwrap();
        assert!(r.unwrap_err().contains("closed"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn labels_in_every_language_and_menu_text() {
        let b = Button {
            do_: "stop",
            by: None,
            label: "Stop the show",
        };
        assert_eq!(label(&b, Lang::En), "Stop the show");
        assert_eq!(label(&b, Lang::Ru), "Остановить показ");
        assert_eq!(label(&b, Lang::Uk), "Зупинити показ");
        assert_eq!(menu_text("Tom & Jerry"), "Tom && Jerry");
    }

    /// Another certificate than the pinned one: nothing is sent, and the person is told why.
    #[test]
    fn another_certificate_is_refused() {
        let (me, dir) = sender();
        let (at, _pin, tv) = tls_tv(|_, _, _| ());
        let r = control(
            at,
            None,
            Some((&me, [7; 32])),
            ("s", "Windows PC"),
            &json!({"t": "media_cmd"}),
            None,
        );
        assert!(r.unwrap_err().contains(pair::PIN_MISMATCH));
        assert!(tv.join().unwrap().is_none(), "nothing said");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn refusals_and_who_stopped_are_said_in_words() {
        assert_eq!(
            refusal(&json!({"t": "error", "code": "not_allowed", "for": "media_cmd"})),
            "only a paired device controls another's show"
        );
        assert_eq!(
            refusal(&json!({"t": "error", "code": "nothing_shown"})),
            "nothing is shown on the TV"
        );
        assert_eq!(
            refusal(&json!({"t": "error", "code": "x", "detail": " Not\nnow "})),
            "Not now"
        );
        let v =
            json!({"t": "stop", "reason": "stopped_elsewhere", "who": " Tom's\n\u{202e}Phone "});
        assert_eq!(who_stopped(&v), "Tom's Phone");
        assert_eq!(
            who_stopped(&json!({"who": "A".repeat(80)})),
            format!("{}…", "A".repeat(60))
        );
        assert_eq!(who_stopped(&json!({"who": 3})), "");
        assert_eq!(stopped_text("Phone", Lang::En), "Phone stopped the show");
        assert_eq!(
            stopped_text("", Lang::En),
            "Another device stopped the show"
        );
        assert_eq!(stopped_text("Phone", Lang::Ru), "Phone остановил(а) показ");
        assert_eq!(stopped_text("Phone", Lang::Uk), "Phone зупинив(-ла) показ");
        assert_eq!(
            stopped_text("", Lang::Uk),
            "Показ зупинили з іншого пристрою"
        );
    }

    /// A session's pushes keep the TV's row current: its show_state and volume; a refused command is not news.
    #[test]
    fn a_session_keeps_the_row_current() {
        let key = "10.7.7.7:47800";
        session_heard(key, &json!({"t": "volume", "level": 20, "muted": false}));
        session_heard(
            key,
            &json!({"t": "show_state", "show": {"kind": "mirror", "from": {"id": "pc", "name": "PC"}}}),
        );
        session_heard(
            key,
            &json!({"t": "error", "code": "cannot", "for": "media_cmd"}),
        );
        assert_eq!(
            crate::levels::board().row_text(key, "pc"),
            "🔊 20% · ▶ showing screen from this device"
        );
    }

    /// An app another device opened on the TV (open_app, kind app) is its show: its name, and only Stop the show.
    #[test]
    fn an_app_opened_on_the_tv_is_its_show() {
        let key = "10.7.7.8:47800";
        session_heard(
            key,
            &json!({"t": "show_state", "show": {"kind": "app", "from": {"id": "p", "name": "Pixel 8"},
                "title": "YouTube", "can": ["stop"]}}),
        );
        let (text, buttons) = row(key, "pc", true);
        assert_eq!(text, "▶ showing YouTube from Pixel 8");
        assert_eq!(
            buttons
                .iter()
                .map(|b| label(b, Lang::Ru))
                .collect::<Vec<_>>(),
            ["Остановить показ"]
        );
        session_heard(
            key,
            &json!({"t": "show_state", "show": {"kind": "app", "from": {"id": "pc"}, "can": ["stop"]}}),
        );
        assert_eq!(row(key, "pc", true).0, "▶ showing an app from this device");
    }

    /// The tray's button: to a paired TV over TLS with its pin; to one not paired, nothing at all; this PC's own show
    /// on the session that shows it. The row offers buttons only for a paired TV.
    #[test]
    fn a_button_goes_only_to_a_paired_tv() {
        let dir = temp("press");
        let pause = Button {
            do_: "pause",
            by: None,
            label: "Pause",
        };
        let (tls_at, pin, tv) = tls_tv(|hello, next, say| {
            say(json!({"t": "welcome", "v": 1}));
            let cmd = next();
            say(json!({"t": "show_state", "show": {"kind": "media", "state": "paused"}}));
            let _bye = next();
            (hello, cmd)
        });
        // Its plain port: nothing listens there, nor is anything sent to it.
        let to = SocketAddr::from(([127, 0, 0, 1], 9));
        let stranger = press(
            &dir,
            to,
            tls_at.port(),
            "tv-1",
            ("pc", "Windows PC"),
            &pause,
        );
        assert!(stranger.unwrap_err().contains("not paired"));
        pair::pin(&dir, "tv-1", &pin, "Living room TV").unwrap();
        assert_eq!(
            press(
                &dir,
                to,
                tls_at.port(),
                "tv-1",
                ("pc", "Windows PC"),
                &pause
            ),
            Ok(())
        );
        let (hello, cmd) = tv.join().unwrap().unwrap();
        assert_eq!(hello["want"], json!(["control"]));
        assert_eq!(cmd.unwrap(), json!({"t": "media_cmd", "do": "pause"}));
        assert!(press(&dir, to, 0, "tv-1", ("pc", "Windows PC"), &pause)
            .unwrap_err()
            .contains("encryption"));

        // This PC's own show, its session open: on that session.
        let key = crate::levels::key(&to);
        let film = json!({"t": "welcome", "show": {"kind": "media", "title": "Film", "state": "playing",
            "can": ["pause", "stop"], "from": {"id": "pc", "name": "Windows PC"}}});
        crate::levels::board().welcome(&key, &film);
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        let own = Own::new(
            key.clone(),
            Stream::Plain(std::sync::Arc::new(c)),
            "pc".into(),
        );
        assert_eq!(
            press(&dir, to, 0, "tv-1", ("pc", "Windows PC"), &pause),
            Ok(())
        );
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["do"], "pause");

        let (text, buttons) = row(&key, "other", true);
        assert_eq!(text, "▶ showing Film from Windows PC");
        let labels: Vec<_> = buttons.iter().map(|b| b.label).collect();
        assert_eq!(labels, ["Pause", "Stop the show"]);
        assert_eq!(
            row(&key, "pc", false),
            ("▶ showing Film from this device".into(), vec![])
        );
        // The session's end takes this PC's show off the row.
        drop(own);
        assert_eq!(row(&key, "pc", true), (String::new(), vec![]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_row_has_the_levels_then_the_show() {
        assert_eq!(
            with_levels("🔊 35%", "▶ showing Film from Phone"),
            "🔊 35% · ▶ showing Film from Phone"
        );
        assert_eq!(with_levels("", "▶ busy"), "▶ busy");
        assert_eq!(with_levels("🔊 35%", ""), "🔊 35%");
    }

    /// This PC's own show is commanded on its own session while it lasts; another's, or none, is not.
    #[test]
    fn its_own_show_goes_on_its_own_connection() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let c = std::net::TcpStream::connect(l.local_addr().unwrap()).unwrap();
        let (s, _) = l.accept().unwrap();
        let key = "10.1.2.3:47800";
        let own = Own::new(
            key.into(),
            Stream::Plain(std::sync::Arc::new(c)),
            "me".into(),
        );
        assert!(send_own(key, &json!({"t": "media_cmd", "do": "pause"})));
        let mut line = String::new();
        BufReader::new(&s).read_line(&mut line).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap(),
            json!({"t": "media_cmd", "do": "pause"})
        );
        drop(own);
        assert!(!send_own(key, &json!({"t": "media_cmd", "do": "pause"})));
        let mut mine = Show::default();
        mine.apply_welcome(&json!({"show": {"kind": "media", "from": {"id": "me"}}}));
        assert!(is_own(&mine, "me"));
        assert!(!is_own(&mine, "other"));
        assert!(!is_own(&Show::default(), "me"));
    }
}
