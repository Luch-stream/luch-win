//! The asker against the ask port itself (ask.rs) on loopback.
use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use luch_proto::screen_ask::Person;

use super::*;
use crate::ask::{Asks, Host, Question};

const PC: &str = "6f1c2a9e-4b7d-4e3a-9c21-0d5e8f7a6b13";
const LAPTOP: &str = "0b9d7c51-1c55-4d0e-8a55-3f7f6f1f2a10";

/// The asked device's person (None: does not answer until the question goes) and its show.
#[derive(Default)]
struct Laptop {
    answer: Mutex<Option<Person>>,
    asked: Mutex<Vec<String>>,
    withdrawn: AtomicBool,
    started: AtomicBool,
}

impl Host for Laptop {
    fn report_started(&self, _: &str, _: &str, _: &str) {}
    fn takes_screen(&self) -> bool {
        true
    }
    fn ask(&self, _: &str, name: &str, _: bool, q: &Question) -> Person {
        self.asked.lock().unwrap().push(name.into());
        let answer = *self.answer.lock().unwrap();
        answer.unwrap_or_else(|| {
            while !q.wait(Duration::from_secs(10)) {}
            self.withdrawn.store(true, Ordering::Relaxed);
            Person::Dismissed
        })
    }
    fn start(&self, _: &str, _: &str) {
        self.started.store(true, Ordering::Relaxed);
    }
}

struct Rig {
    dir: PathBuf,
    /// The asking PC's directory: its receiver's certificate and paired senders.
    pc: PathBuf,
    device: Found,
    laptop: Arc<Laptop>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn found(id: &str, name: &str, at: SocketAddr) -> Found {
    Found {
        id: id.into(),
        name: name.into(),
        model: String::new(),
        to: at,
        ways: vec![at],
        tls_port: 0,
    }
}

/// Both paired with each other, the laptop's ask port up.
fn rig() -> Rig {
    let dir = std::env::temp_dir().join(format!("luch-win-ask-for-{}", uuid::Uuid::new_v4()));
    let (pc, theirs) = (dir.join("pc"), dir.join("laptop"));
    std::fs::create_dir_all(&pc).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let sender = pair::Identity::load(&theirs).unwrap();
    let receiver = pair::Identity::load_receiver(&pc).unwrap();
    pair::pin(&theirs, PC, &receiver.fp, "Station").unwrap();
    pair::pin_sender(&pc, &sender.fp, LAPTOP, "Linux Laptop").unwrap();
    let laptop = Arc::new(Laptop::default());
    let asks = Asks::new(theirs, &sender, laptop.clone(), "Linux Laptop".into()).unwrap();
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let at = l.local_addr().unwrap();
    std::thread::spawn(move || asks.serve(l));
    Rig {
        dir,
        pc,
        device: found(LAPTOP, "Linux Laptop", at),
        laptop,
    }
}

impl Rig {
    fn ask(&self, came: &dyn Fn() -> bool) -> Vec<State> {
        let mut said = Vec::new();
        ask_within(
            Duration::from_secs(3),
            &self.pc,
            &self.device,
            (PC, "Station"),
            came,
            &AtomicBool::new(false),
            &mut |s| said.push(s),
        );
        said
    }
}

#[test]
fn a_yes_brings_the_screen() {
    let r = rig();
    *r.laptop.answer.lock().unwrap() = Some(Person::Allow);
    let came = || r.laptop.started.load(Ordering::Relaxed);
    assert_eq!(
        r.ask(&came),
        [State::Connecting, State::Asking, State::Yes, State::Shown]
    );
    assert_eq!(*r.laptop.asked.lock().unwrap(), ["Station"]);
}

#[test]
fn a_yes_without_a_mirror_is_said_so() {
    let r = rig();
    *r.laptop.answer.lock().unwrap() = Some(Person::Allow);
    let mut said = Vec::new();
    ask_within(
        Duration::from_millis(200),
        &r.pc,
        &r.device,
        (PC, "Station"),
        &|| false,
        &AtomicBool::new(false),
        &mut |s| said.push(s),
    );
    assert_eq!(said[2..], [State::Yes, State::NotStarted]);
}

#[test]
fn a_no_ends_it_with_its_reason() {
    let r = rig();
    *r.laptop.answer.lock().unwrap() = Some(Person::Deny);
    let said = r.ask(&|| false);
    assert_eq!(said.len(), 3);
    assert!(matches!(&said[2], State::No { reason, .. } if reason == "denied"));
    // Forgotten there: not paired, nobody asked again.
    pair::forget(&r.dir.join("laptop"), PC).unwrap();
    let said = r.ask(&|| false);
    assert!(matches!(&said[1], State::No { reason, .. } if reason == "not_paired"));
    assert_eq!(r.laptop.asked.lock().unwrap().len(), 1);
}

#[test]
fn a_cancel_withdraws_the_question() {
    let r = rig();
    let stop = AtomicBool::new(false);
    let mut said = Vec::new();
    ask(
        &r.pc,
        &r.device,
        (PC, "Station"),
        &|| false,
        &stop,
        &mut |s| {
            if s == State::Asking {
                stop.store(true, Ordering::Relaxed);
            }
            said.push(s);
        },
    );
    assert_eq!(said, [State::Connecting, State::Asking]);
    let until = Instant::now() + Duration::from_secs(3);
    while !r.laptop.withdrawn.load(Ordering::Relaxed) {
        assert!(Instant::now() < until, "the question stayed up");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!r.laptop.started.load(Ordering::Relaxed));
}

#[test]
fn another_certificate_at_its_address_gets_nothing() {
    let mut r = rig();
    let other = r.dir.join("other");
    std::fs::create_dir_all(&other).unwrap();
    let config = pair::Identity::load(&other)
        .unwrap()
        .server_config()
        .unwrap();
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    r.device = found(LAPTOP, "Linux Laptop", l.local_addr().unwrap());
    let stranger = std::thread::spawn(move || {
        let (s, _) = l.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let conn = rustls::ServerConnection::new(config).unwrap();
        let mut tls = rustls::StreamOwned::new(conn, s);
        let mut got = Vec::new();
        let _ = tls.read_to_end(&mut got);
        (got, tls.conn.peer_certificates().is_some())
    });
    assert_eq!(
        r.ask(&|| false),
        [State::Connecting, State::no("not_paired")]
    );
    assert_eq!(
        stranger.join().unwrap(),
        (Vec::new(), false),
        "neither the request nor this PC's certificate"
    );
}

#[test]
fn a_device_not_paired_is_not_even_connected_to() {
    let mut r = rig();
    r.device.id = "someone-else".into();
    assert_eq!(r.ask(&|| false), [State::no("not_paired")]);
}

#[test]
fn nobody_at_its_address_is_a_failure() {
    let mut r = rig();
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    r.device = found(LAPTOP, "Linux Laptop", l.local_addr().unwrap());
    drop(l);
    assert!(matches!(
        r.ask(&|| false)[..],
        [State::Connecting, State::Failed(_)]
    ));
}

#[test]
fn every_reason_has_its_words_in_every_language() {
    let no = |reason: &str, retry_s, detail: &str| State::No {
        reason: reason.into(),
        retry_s,
        detail: detail.into(),
    };
    for lang in Lang::ALL {
        let mut all: Vec<String> = [
            no("denied", None, ""),
            no("denied", Some(90), ""),
            no("never", None, ""),
            no("not_paired", None, ""),
            no("busy", None, ""),
            no("busy", Some(30), ""),
            no("timeout", None, ""),
            no("dismissed", None, ""),
            no("unavailable", None, "its own words"),
            State::Connecting,
            State::Asking,
            State::Yes,
            State::Shown,
            State::NotStarted,
            State::Failed("refused".into()),
        ]
        .iter()
        .map(|s| s.words("Linux Laptop", lang))
        .collect();
        assert!(all.iter().all(|w| w.contains("Linux Laptop")), "{all:?}");
        let n = all.len();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), n, "each its own");
    }
    let en = |s: State| s.words("Pixel", Lang::En);
    assert!(en(no("denied", Some(61), "")).contains("2 min"));
    assert!(en(no("busy", Some(30), "")).contains("30 s"));
    assert_eq!(
        en(no("asleep", None, "Pixel is\nasleep")),
        "Pixel is asleep"
    );
    assert_eq!(en(no("asleep", None, "")), en(State::no("unavailable")));
}

#[test]
fn an_error_is_unavailable_and_other_lines_are_no_answer() {
    use serde_json::json;
    assert_eq!(
        read(&json!({"t": "error", "code": "unknown", "for": "screen_request"})),
        Some(State::no("unavailable"))
    );
    assert_eq!(read(&json!({"t": "ping", "n": 1})), None);
    assert_eq!(
        read(&json!({"t": "screen_answer", "answer": "yes", "remembered": true})),
        Some(State::Yes)
    );
    luch_proto::schema::assert_valid(
        "screen_request",
        &ScreenRequest {
            id: PC.into(),
            name: "Station".into(),
            app: Some("luch-win/1.0.0".into()),
        }
        .to_value(),
    );
}

#[test]
fn a_device_is_named_by_id_name_or_a_part_only_one_has() {
    let at: SocketAddr = "192.168.1.20:47804".parse().unwrap();
    let list = [
        found("id-1", "Laptop", at),
        found("id-2", "Linux Laptop", at),
        found("id-3", "Pixel", at),
    ];
    let id = |who: &str| pick(&list, who).map(|f| f.id.as_str());
    assert_eq!(id("laptop"), Ok("id-1"));
    assert_eq!(id("id-2"), Ok("id-2"));
    assert_eq!(id("pix"), Ok("id-3"));
    assert!(id("lap").unwrap_err().contains("Linux Laptop"));
    assert!(id("Mac").is_err());
}
