//! The receiver against this crate's own sender (control.rs, tx.rs) over loopback: the plain port and its Allow, the
//! TLS port with the code check and the pin, sealed media.

use super::*;
use crate::control::{Channel, PairUi, Target, Unpaired};
use crate::tx::{open_udp, Tx};
use luch_proto::wire::{F_IDR, KIND_VIDEO};
use std::net::SocketAddr;

/// This PC's loopback, as the receiver's tests reach it.
const LO: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

/// The access units shown, and whether each was an IDR.
type Frames = Arc<Mutex<Vec<(Vec<u8>, bool)>>>;

/// The person at this PC and the screen, as a test drives them.
#[derive(Default)]
struct Fake {
    /// What the next question is answered (after a moment).
    answer: Mutex<Option<Answer>>,
    asked: Mutex<Vec<String>>,
    code: Arc<Mutex<Option<String>>>,
    frames: Frames,
    events: Mutex<Vec<Event>>,
    /// The picture's window captures input (its welcome offers it), and what the person does in it.
    offers_input: bool,
    input: Arc<Mutex<Vec<input::Change>>>,
    controlling: Arc<Mutex<Vec<bool>>>,
    /// What the screen was told of a missing picture, in order (None: the words taken down).
    no_picture: Mutex<Vec<Option<(no_picture::Why, String)>>>,
    /// The person closes the picture (`back`).
    closed: Arc<AtomicBool>,
}

struct Answered(Option<Answer>, Instant);

impl Prompt for Answered {
    fn answer(&self) -> Option<Answer> {
        // A person takes a moment: the connection's lines go on meanwhile.
        self.0
            .filter(|_| self.1.elapsed() > Duration::from_millis(300))
    }
}

struct CodeUp(Arc<Mutex<Option<String>>>);

impl Prompt for CodeUp {
    fn answer(&self) -> Option<Answer> {
        None
    }
}

impl Drop for CodeUp {
    fn drop(&mut self) {
        *self.0.lock().unwrap() = None;
    }
}

struct Screen(
    Frames,
    Arc<Mutex<Vec<input::Change>>>,
    Arc<Mutex<Vec<bool>>>,
    Arc<AtomicBool>,
);

impl VideoOut for Screen {
    fn frame(&mut self, au: &[u8], idr: bool) -> Result<bool, String> {
        self.0.lock().unwrap().push((au.to_vec(), idr));
        Ok(true)
    }
    fn input(&mut self) -> Vec<input::Change> {
        std::mem::take(&mut *self.1.lock().unwrap())
    }
    fn controlling(&mut self, on: bool) {
        self.2.lock().unwrap().push(on);
    }
    fn idle(&mut self) -> Option<&'static str> {
        self.3.load(Ordering::Relaxed).then_some("back")
    }
    fn decoder(&self) -> String {
        "test".into()
    }
}

impl Host for Fake {
    fn caps(&self) -> Welcome {
        // What Windows says on a PC that decodes H.264 on its processor only, its monitor at 1920x1080@60.
        let mut c = caps::of(&[], &[crate::codec::Codec::Avc], (1920, 1080, 60), false);
        if !self.offers_input {
            (c.input, c.input_sealed) = (None, None);
        }
        c
    }
    fn ask_allow(&self, who: &str) -> Box<dyn Prompt> {
        self.asked.lock().unwrap().push(who.into());
        Box::new(Answered(*self.answer.lock().unwrap(), Instant::now()))
    }
    fn show_code(&self, _who: &str, code: &str) -> Box<dyn Prompt> {
        *self.code.lock().unwrap() = Some(code.into());
        Box::new(CodeUp(self.code.clone()))
    }
    fn video(&self, _s: &Start) -> Result<Box<dyn VideoOut>, String> {
        Ok(Box::new(Screen(
            self.frames.clone(),
            self.input.clone(),
            self.controlling.clone(),
            self.closed.clone(),
        )))
    }
    fn audio(&self, _s: &Start) -> Result<Box<dyn AudioOut>, String> {
        Err("no sound in tests".into())
    }
    fn event(&self, e: Event) {
        self.events.lock().unwrap().push(e);
    }
    fn no_picture(&self, said: Option<(no_picture::Why, &str)>) {
        self.no_picture
            .lock()
            .unwrap()
            .push(said.map(|(w, who)| (w, who.to_string())));
    }
}

fn temp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("luch-win-recv-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn receiver(tag: &str, host: Arc<Fake>) -> (Receiver, PathBuf) {
    let dir = temp(tag);
    let r = Receiver::start(
        Config {
            id: "00000000-0000-4000-8000-000000000001".into(),
            name: "Windows PC".into(),
            model: "Test".into(),
            port: 0,
            tls_port: 0,
            media_port: 0,
            dir: dir.clone(),
        },
        host,
    )
    .unwrap();
    (r, dir)
}

fn video() -> luch_proto::control::Video {
    luch_proto::control::Video {
        codec: "video/avc",
        width: 1280,
        height: 720,
        fps: 60,
    }
}

/// Sends an IDR and a P-frame a few times, as a sender would while the receiver asks for its keyframe.
fn send_frames(to: SocketAddr, key: Option<Vec<u8>>, rounds: usize) {
    let mut tx = Tx::new(open_udp(Some(LO), to).unwrap(), KIND_VIDEO).sealed(key.as_deref());
    let idr: Vec<u8> = (0..4000).map(|i| i as u8).collect();
    for _ in 0..rounds {
        tx.send_frame(&idr, F_IDR, 0, 1);
        tx.send_frame(&[5; 200], 0, 0, 1);
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn wait_for(mut what: impl FnMut() -> bool) -> bool {
    for _ in 0..300 {
        if what() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}

/// Sends frames from `local` (the control connection's own address, PROTOCOL.md 4) to `to`.
fn send_frames_from(local: std::net::IpAddr, to: SocketAddr, rounds: usize) {
    let mut tx = Tx::new(open_udp(Some(local), to).unwrap(), KIND_VIDEO);
    let idr: Vec<u8> = (0..4000).map(|i| i as u8).collect();
    for _ in 0..rounds {
        tx.send_frame(&idr, F_IDR, 0, 1);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The receiver listens on IPv4 and IPv6 on the same port (PROTOCOL.md 2): a sender over IPv6 gets its media
/// sockets on the address it came to and takes its media from the control connection's IPv6 address.
#[test]
fn a_sender_over_ipv6_shows_its_screen_and_its_media_comes_from_its_address() {
    let host = Arc::new(Fake::default());
    *host.answer.lock().unwrap() = Some(Answer::Allow);
    let (rx, dir) = receiver("v6", host.clone());
    let lo6: std::net::IpAddr = "::1".parse().unwrap();
    // Both families on the same port.
    let probe = Channel::ask(SocketAddr::new(LO, rx.port()), Some(LO), "pc-4", "Four").unwrap();
    assert_eq!(probe.tls_port, rx.tls_port());
    let to = SocketAddr::new(lo6, rx.port());
    let mut ch = Channel::open(to, Some(lo6), "pc-6", "Six", &["mirror"]).unwrap();
    assert_eq!(ch.local_ip().unwrap(), lo6);
    assert_eq!(ch.peer(), to, "the TV as reached");
    let ready = ch.start(Some(&video()), None, false, &mut || {}).unwrap();
    let media = SocketAddr::new(lo6, ready.video_port);
    send_frames_from(lo6, media, 10);
    assert!(wait_for(|| !host.frames.lock().unwrap().is_empty()));
    assert!(host.frames.lock().unwrap()[0].1, "the IDR, over IPv6");
    ch.send(&json!({"t": "stop"})).unwrap();
    drop(ch);
    rx.stop();
    let _ = std::fs::remove_dir_all(dir);
}

/// An older sender on the plain port: the welcome at once with the TLS port; `start` is refused until the person
/// allows it, then answered with ports and no key; the picture comes from the first IDR.
#[test]
fn a_plain_sender_is_allowed_then_shows_its_screen() {
    let host = Arc::new(Fake::default());
    *host.answer.lock().unwrap() = Some(Answer::Allow);
    let (rx, dir) = receiver("plain", host.clone());
    let to = SocketAddr::new(LO, rx.port());
    let mut ch = Channel::open(to, Some(LO), "pc-1", "Linux Laptop", &["mirror"]).unwrap();
    assert_eq!(ch.welcome["v"], 0);
    assert_eq!(ch.welcome["tls_port"], rx.tls_port());
    assert_eq!(ch.welcome["decoders"], json!(["video/avc"]));
    luch_proto::schema::assert_valid("welcome", &ch.welcome);
    let mut waited = 0;
    let ready = ch
        .start(Some(&video()), None, false, &mut || waited += 1)
        .unwrap();
    assert_eq!(waited, 1, "not allowed at first");
    assert_eq!(host.asked.lock().unwrap().as_slice(), ["Linux Laptop"]);
    assert!(ready.key.is_none(), "nothing sealed on the plain port");
    send_frames(SocketAddr::new(LO, ready.video_port), None, 10);
    assert!(wait_for(|| host.frames.lock().unwrap().len() >= 2));
    let f = host.frames.lock().unwrap();
    assert!(f[0].1 && f[0].0.len() == 4000);
    assert_eq!(f[1], (vec![5; 200], false));
    drop(f);
    // The receiver asked for the keyframe after ready, and says its display.
    let mut saw = Vec::new();
    while let Ok(Some(v)) = ch.recv(Duration::from_millis(300)) {
        if v["t"] == "display" {
            luch_proto::schema::assert_valid("display", &v);
        }
        saw.push(v["t"].as_str().unwrap_or("").to_string());
        if saw.contains(&"stats".to_string()) {
            break;
        }
    }
    assert!(
        saw.contains(&"keyframe".into()) && saw.contains(&"display".into()),
        "{saw:?}"
    );
    ch.send(&json!({"t": "volume", "step": 1})).unwrap();
    ch.send(&json!({"t": "nonsense"})).unwrap();
    let mut errors = Vec::new();
    while let Ok(Some(v)) = ch.recv(Duration::from_millis(500)) {
        if v["t"] == "error" {
            errors.push(format!(
                "{}/{}",
                v["code"].as_str().unwrap(),
                v["for"].as_str().unwrap()
            ));
            if errors.len() == 2 {
                break;
            }
        }
    }
    assert_eq!(errors, ["no_volume/volume", "unknown/nonsense"]);
    ch.send(&json!({"t": "stop"})).unwrap();
    assert!(wait_for(|| host
        .events
        .lock()
        .unwrap()
        .contains(&Event::Ended("Linux Laptop".into()))));
    rx.stop();
    std::fs::remove_dir_all(dir).unwrap();
}

/// The person closes the picture here: the session is over at once for whoever asks whether this PC is busy (the
/// tray's mark stops saying "receiving"), before the sender's connection goes.
#[test]
fn a_picture_closed_here_leaves_this_pc_not_busy() {
    let host = Arc::new(Fake::default());
    *host.answer.lock().unwrap() = Some(Answer::Allow);
    let (rx, dir) = receiver("closed", host.clone());
    let to = SocketAddr::new(LO, rx.port());
    let mut ch = Channel::open(to, Some(LO), "pc-1", "Linux Laptop", &["mirror"]).unwrap();
    let ready = ch.start(Some(&video()), None, false, &mut || {}).unwrap();
    send_frames(SocketAddr::new(LO, ready.video_port), None, 3);
    assert!(wait_for(|| !host.frames.lock().unwrap().is_empty()));
    assert!(rx.busy());
    assert!(rx.shows("pc-1") && !rx.shows("pc-2") && session_on(&dir));
    let busy = rx.busy_check();
    assert!(busy());
    host.closed.store(true, Ordering::Relaxed);
    assert!(wait_for(|| host
        .events
        .lock()
        .unwrap()
        .contains(&Event::Ended("Linux Laptop".into()))));
    assert!(
        !rx.busy(),
        "the sender is still connected, but nothing is shown here"
    );
    assert!(!rx.shows("pc-1"));
    assert!(wait_for(|| !session_on(&dir)));
    drop(ch);
    rx.stop();
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_plain_sender_denied_is_told_and_closed() {
    let host = Arc::new(Fake::default());
    *host.answer.lock().unwrap() = Some(Answer::Deny);
    let (rx, dir) = receiver("deny", host.clone());
    let to = SocketAddr::new(LO, rx.port());
    let mut ch = Channel::open(to, None, "pc-2", "Stranger", &["mirror"]).unwrap();
    let e = ch
        .start(Some(&video()), None, false, &mut || {})
        .unwrap_err();
    assert!(
        e.to_string().contains("refused") || e.to_string().contains("closed"),
        "{e}"
    );
    rx.stop();
    std::fs::remove_dir_all(dir).unwrap();
}

/// The sender keeps its identity and pins under APPDATA, one variable for the whole process: the tests that pair
/// take turns.
static SENDER_HOME: Mutex<()> = Mutex::new(());

/// The code typed on the sender, read off this PC's screen.
struct Typist(Arc<Mutex<Option<String>>>, bool);

impl PairUi for Typist {
    fn asking_on_tv(&mut self, _: &str) {}
    fn code(&mut self, _: &str, _: &dyn Fn() -> bool) -> Option<String> {
        let mut code = None;
        wait_for(|| {
            code = self.0.lock().unwrap().clone();
            code.is_some()
        });
        let code = code?;
        if self.1 {
            // A typo in the last digit.
            let last = code.as_bytes()[5];
            return Some(format!(
                "{}{}",
                &code[..5],
                if last == b'9' { 0 } else { last - b'0' + 1 }
            ));
        }
        Some(code)
    }
}

/// A TLS sender pairs with the code shown here, is let in by itself the next time, and its media is sealed with the
/// session's key.
#[test]
fn a_sender_pairs_over_tls_and_its_media_is_sealed() {
    let host = Arc::new(Fake::default());
    let (rx, dir) = receiver("tls", host.clone());
    // The sender's own pins go to a folder of this test.
    let _turn = SENDER_HOME.lock().unwrap_or_else(|e| e.into_inner());
    let sender_dir = temp("tls-sender");
    std::env::set_var("APPDATA", &sender_dir);
    let target = Target {
        to: SocketAddr::new(LO, rx.port()),
        tls_port: rx.tls_port(),
        id: "00000000-0000-4000-8000-000000000001".into(),
        name: "Windows PC".into(),
    };
    let mut typist = Typist(host.code.clone(), false);
    let mut ch = Channel::connect(
        &target,
        None,
        "pc-3",
        "Mac",
        &["mirror"],
        Unpaired::Pair,
        &mut typist,
    )
    .unwrap();
    assert!(ch.is_tls());
    assert_eq!(ch.welcome["v"], 1);
    luch_proto::schema::assert_valid("welcome", &ch.welcome);
    assert!(
        host.code.lock().unwrap().is_none(),
        "the code is taken down"
    );
    assert!(host
        .events
        .lock()
        .unwrap()
        .contains(&Event::Paired("Mac".into())));
    let ready = ch
        .start(Some(&video()), None, false, &mut || panic!("asked"))
        .unwrap();
    let key = ready.key.clone().expect("a media key over TLS");
    assert_eq!(key.len(), 16);
    // A frame sealed with another key is lost; the session's own is shown.
    let vto = SocketAddr::new(LO, ready.video_port);
    send_frames(vto, Some(vec![1; 16]), 10);
    assert!(host.frames.lock().unwrap().is_empty());
    // A new Tx counts from 0 again: its first 20 frames are as old as those, the rest are new.
    send_frames(vto, Some(key), 20);
    assert!(wait_for(|| host.frames.lock().unwrap().len() >= 2));
    assert_eq!(host.frames.lock().unwrap()[0].0.len(), 4000);
    drop(ch);
    // Paired now: no code the second time.
    let mut nobody = Typist(Arc::new(Mutex::new(None)), false);
    let ch = Channel::connect(
        &target,
        None,
        "pc-3",
        "Mac",
        &["mirror"],
        Unpaired::Pair,
        &mut nobody,
    )
    .unwrap();
    assert_eq!(ch.welcome["v"], 1);
    drop(ch);
    rx.stop();
    std::fs::remove_dir_all(dir).unwrap();
    std::fs::remove_dir_all(sender_dir).unwrap();
}

/// An errand (reports, logs, waking another TV) to a TV not paired with puts nothing on its screen; once paired it
/// goes over TLS without a question.
#[test]
fn an_errand_asks_nothing_of_a_tv_not_paired() {
    let host = Arc::new(Fake::default());
    let (rx, dir) = receiver("errand", host.clone());
    let _turn = SENDER_HOME.lock().unwrap_or_else(|e| e.into_inner());
    let sender_dir = temp("errand-sender");
    std::env::set_var("APPDATA", &sender_dir);
    let target = Target {
        to: SocketAddr::new(LO, rx.port()),
        tls_port: rx.tls_port(),
        id: "00000000-0000-4000-8000-000000000003".into(),
        name: "Windows PC".into(),
    };
    let mut nobody = crate::control::Nobody;
    let e = Channel::connect(
        &target,
        None,
        "pc-5",
        "Mac",
        &["reports"],
        Unpaired::Leave,
        &mut nobody,
    )
    .err()
    .expect("not paired");
    assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    assert!(e.to_string().contains("not paired"), "{e}");
    assert!(host.code.lock().unwrap().is_none());
    assert!(
        host.events.lock().unwrap().is_empty(),
        "nothing reached the TV"
    );
    let mut typist = Typist(host.code.clone(), false);
    drop(
        Channel::connect(
            &target,
            None,
            "pc-5",
            "Mac",
            &["mirror"],
            Unpaired::Pair,
            &mut typist,
        )
        .unwrap(),
    );
    let ch = Channel::connect(
        &target,
        None,
        "pc-5",
        "Mac",
        &["reports"],
        Unpaired::Leave,
        &mut nobody,
    )
    .unwrap();
    assert!(ch.is_tls());
    drop(ch);
    rx.stop();
    std::fs::remove_dir_all(dir).unwrap();
    let _ = std::fs::remove_dir_all(sender_dir);
}

/// A sender that lost its pin of this PC says "pair": it is shown a code again rather than let in unchecked (which
/// it would refuse), and pairs again.
#[test]
fn a_sender_that_lost_its_pin_pairs_again() {
    let host = Arc::new(Fake::default());
    let (rx, dir) = receiver("again", host.clone());
    let _turn = SENDER_HOME.lock().unwrap_or_else(|e| e.into_inner());
    let sender_dir = temp("again-sender");
    std::env::set_var("APPDATA", &sender_dir);
    let target = Target {
        to: SocketAddr::new(LO, rx.port()),
        tls_port: rx.tls_port(),
        id: "00000000-0000-4000-8000-000000000004".into(),
        name: "Windows PC".into(),
    };
    let mut typist = Typist(host.code.clone(), false);
    drop(
        Channel::connect(
            &target,
            None,
            "pc-6",
            "Mac",
            &["mirror"],
            Unpaired::Pair,
            &mut typist,
        )
        .unwrap(),
    );
    let pins = pair::config_dir().unwrap();
    assert!(pair::forget(&pins, &target.id).unwrap());
    let ch = Channel::connect(
        &target,
        None,
        "pc-6",
        "Mac",
        &["mirror"],
        Unpaired::Pair,
        &mut typist,
    )
    .unwrap();
    assert!(ch.is_tls());
    assert!(pair::pinned_fp(&pins, &target.id).is_some(), "pinned again");
    let paired = host
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| **e == Event::Paired("Mac".into()))
        .count();
    assert_eq!(paired, 2);
    drop(ch);
    rx.stop();
    std::fs::remove_dir_all(dir).unwrap();
    let _ = std::fs::remove_dir_all(sender_dir);
}

/// This PC drives a paired sender (PROTOCOL.md 4i): the first key asks for input, the sender grants it sealed, and
/// what is typed then reaches the sender's video socket sealed under the session's key, from the video's own path.
#[test]
fn this_pcs_keys_reach_the_sender_sealed_once_granted() {
    let host = Arc::new(Fake {
        offers_input: true,
        ..Default::default()
    });
    let (rx, dir) = receiver("input", host.clone());
    let _turn = SENDER_HOME.lock().unwrap_or_else(|e| e.into_inner());
    let sender_dir = temp("input-sender");
    std::env::set_var("APPDATA", &sender_dir);
    let target = Target {
        to: SocketAddr::new(LO, rx.port()),
        tls_port: rx.tls_port(),
        id: "00000000-0000-4000-8000-000000000005".into(),
        name: "Windows PC".into(),
    };
    let mut typist = Typist(host.code.clone(), false);
    let mut ch = Channel::connect(
        &target,
        None,
        "pc-7",
        "Laptop",
        &["mirror", "input"],
        Unpaired::Pair,
        &mut typist,
    )
    .unwrap();
    assert_eq!(ch.welcome["input"], json!(["keyboard", "mouse", "gamepad"]));
    assert_eq!(ch.welcome["input_sealed"], true);
    luch_proto::schema::assert_valid("welcome", &ch.welcome);
    let ready = ch
        .start(Some(&video()), None, false, &mut || panic!("asked"))
        .unwrap();
    let key = ready.key.clone().unwrap();
    let vto = SocketAddr::new(LO, ready.video_port);
    let sock = open_udp(Some(LO), vto).unwrap();
    sock.set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let mut tx = Tx::new(sock.try_clone().unwrap(), KIND_VIDEO).sealed(Some(&key));
    tx.send_frame(&[7; 300], F_IDR, 0, 1);
    host.input.lock().unwrap().push(input::Change::Key {
        code: 30,
        down: true,
    });
    let mut asked = None;
    for _ in 0..100 {
        match ch.recv(Duration::from_millis(50)) {
            Ok(Some(v)) if v["t"] == "input_request" => {
                asked = Some(v);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(asked.unwrap()["devices"], json!(["keyboard"]));
    ch.send(&crate::input::grant(0xfeed, (1280, 720), false, true))
        .unwrap();
    assert!(wait_for(|| host
        .controlling
        .lock()
        .unwrap()
        .contains(&true)));
    host.input.lock().unwrap().push(input::Change::Key {
        code: 31,
        down: true,
    });
    let k = crate::input::wire::key(&key).unwrap();
    let mut buf = [0u8; 2048];
    let mut held = None;
    for _ in 0..100 {
        tx.send_frame(&[5; 100], 0, 0, 1);
        let Ok(n) = sock.recv(&mut buf) else { continue };
        assert_eq!(
            buf[1],
            crate::input::wire::VERSION_SEALED,
            "never in the clear"
        );
        let p = crate::input::wire::open(&buf[..n], Some(&k)).unwrap();
        assert_eq!(p.token, 0xfeed);
        if let Some(crate::input::wire::Record::Keys(keys)) = p.records.first() {
            if !keys.held.is_empty() {
                held = Some(keys.held.clone());
                break;
            }
        }
    }
    assert_eq!(
        held,
        Some(vec![31]),
        "the key held before the grant is not sent"
    );
    assert!(host.events.lock().unwrap().contains(&Event::Control {
        from: "Laptop".into(),
        on: true
    }));
    drop(ch);
    rx.stop();
    std::fs::remove_dir_all(dir).unwrap();
    let _ = std::fs::remove_dir_all(sender_dir);
}

#[test]
fn a_wrong_code_pairs_nothing() {
    let host = Arc::new(Fake::default());
    let (rx, dir) = receiver("wrong", host.clone());
    let _turn = SENDER_HOME.lock().unwrap_or_else(|e| e.into_inner());
    let sender_dir = temp("wrong-sender");
    std::env::set_var("APPDATA", &sender_dir);
    let target = Target {
        to: SocketAddr::new(LO, rx.port()),
        tls_port: rx.tls_port(),
        id: "00000000-0000-4000-8000-000000000002".into(),
        name: "Windows PC".into(),
    };
    let mut typist = Typist(host.code.clone(), true);
    let e = Channel::connect(
        &target,
        None,
        "pc-4",
        "Mac",
        &["mirror"],
        Unpaired::Pair,
        &mut typist,
    )
    .err()
    .expect("refused");
    assert!(e.to_string().contains("code"), "{e}");
    assert!(pair::senders(&dir).is_empty());
    rx.stop();
    std::fs::remove_dir_all(dir).unwrap();
    let _ = std::fs::remove_dir_all(sender_dir);
}

#[test]
fn start_is_read_as_the_protocol_says() {
    let dec = vec!["video/avc".to_string(), "video/hevc".to_string()];
    let s = parse_start(
        &json!({"t": "start", "mode": "mirror", "video": {"codec": "video/hevc", "width": 3840, "height": 2160,
            "fps": 60}, "audio": {"codec": "audio/opus", "rate": 48000, "channels": 2, "frame_ms": 5}}),
        &dec,
        "Mac",
    )
    .unwrap();
    assert_eq!(
        (s.codec.as_str(), s.width, s.height, s.audio_only),
        ("video/hevc", 3840, 2160, false)
    );
    assert_eq!(s.audio.unwrap().frame_us, 5_000);
    let a = parse_start(
        &json!({"t": "start", "mode": "audio", "audio": {"codec": "audio/opus", "rate": 48000, "channels": 2,
            "frame_ms": 2.5}}),
        &dec,
        "Mac",
    )
    .unwrap();
    assert_eq!(
        a.audio.unwrap().frame_us,
        2_500,
        "a fraction of a millisecond is no default 5"
    );
    let a = parse_start(
        &json!({"t": "start", "mode": "audio", "audio": {"codec": "audio/opus", "rate": 48000, "channels": 2}}),
        &dec,
        "Mac",
    )
    .unwrap();
    assert!(a.audio_only);
    assert!(!a.audio.unwrap().pcm);
    let pcm = parse_start(
        &json!({"t": "start", "mode": "audio", "audio": {"codec": "audio/pcm", "rate": 48000, "channels": 2,
            "frame_ms": 5}}),
        &dec,
        "iPad",
    )
    .unwrap();
    assert!(pcm.audio.unwrap().pcm);
    // A format not played here is refused by its name alone (sent as code `codec`): the sender may drop the sound.
    assert_eq!(
        parse_start(
            &json!({"mode": "audio", "audio": {"codec": "audio/aac", "rate": 48000, "channels": 2}}),
            &dec,
            "Mac"
        )
        .err()
        .as_deref(),
        Some("audio/aac")
    );
    assert!(parse_start(&json!({"mode": "audio"}), &dec, "Mac").is_err());
    assert!(parse_start(
        &json!({"mode": "mirror", "video": {"codec": "video/av01"}}),
        &dec,
        "Mac"
    )
    .is_err());
    assert!(parse_start(&json!({"mode": "photo"}), &dec, "Mac").is_err());
}

/// A sound format not played here is refused as `codec` with the format, as the iOS app does: this crate's sender
/// then shows the picture without sound; a start of sound only stays refused.
#[test]
fn a_sound_format_not_played_here_is_refused_by_name() {
    let host = Arc::new(Fake::default());
    *host.answer.lock().unwrap() = Some(Answer::Allow);
    let (rx, dir) = receiver("aac", host.clone());
    let to = SocketAddr::new(LO, rx.port());
    let mut ch = Channel::open(to, Some(LO), "pc-1", "Linux Laptop", &["mirror"]).unwrap();
    let aac = json!({"codec": "audio/aac", "rate": 48000, "channels": 2, "frame_ms": 5});
    let ready = ch
        .start(Some(&video()), Some(&aac), false, &mut || {})
        .unwrap();
    assert!(ready.video_port > 0 && ready.audio_port == 0, "{ready:?}");
    drop(ch);
    let mut ch = Channel::open(to, Some(LO), "pc-1", "Linux Laptop", &["mirror"]).unwrap();
    let e = ch
        .start(None, Some(&aac), false, &mut || {})
        .expect_err("refused");
    assert!(
        e.to_string().contains("codec") && e.to_string().contains("audio/aac"),
        "{e}"
    );
    rx.stop();
    std::fs::remove_dir_all(dir).unwrap();
}

/// What this PC says of itself is a welcome by protocol/schema, whatever its card decodes and its monitor runs at;
/// `hw.display.hdr` a list (0.6.4 said `false`, protocol/legacy).
#[test]
fn the_welcome_of_any_pc_is_the_schemas() {
    use crate::codec::{Codec, HwDecoder};
    let card = |codec, max, ten_bit| HwDecoder {
        codec,
        decoder: "D3D11VA NVIDIA GeForce RTX 4070 Ti".into(),
        max,
        ten_bit,
    };
    for (hw, sw, mode, pcm) in [
        (
            vec![
                card(Codec::Av1, (7680, 4320), true),
                card(Codec::Avc, (4096, 2304), false),
            ],
            vec![Codec::Avc, Codec::Hevc],
            (2560, 1440, 144),
            false,
        ),
        (vec![], vec![Codec::Avc], (1366, 768, 60), true),
        (vec![], vec![], (3840, 2160, 30), false),
    ] {
        let c = caps::of(&hw, &sw, mode, pcm);
        assert_eq!(c.display().hdr, Some(vec![]));
        // hw.display.output is the Android receiver's alone (PROTOCOL.md 5): a sender reads its absence as current.
        assert_eq!(c.display().output, None);
        let cfg = Config {
            id: "00000000-0000-4000-8000-000000000001".into(),
            name: "Windows PC".into(),
            model: "Windows".into(),
            port: 0,
            tls_port: 0,
            media_port: 0,
            dir: PathBuf::new(),
        };
        for secure in [false, true] {
            luch_proto::schema::assert_valid(
                "welcome",
                &welcome_of(c.clone(), &cfg, 47802, secure),
            );
        }
    }
    luch_proto::schema::assert_valid("display", &display_message("2560x1440@144".into(), None));
}

/// A later `start` of the same session (the sender's encoder refused or broke, or a new size): said in the log as
/// what changed, as on every receiver (PROTOCOL.md 4).
#[test]
fn a_start_again_in_the_session_says_what_changed() {
    let decoders = vec!["video/av01".to_string(), "video/avc".to_string()];
    let start = |codec: &str, w: u32, h: u32| {
        let v = serde_json::json!({"t": "start", "mode": "mirror",
            "video": {"codec": codec, "width": w, "height": h, "fps": 60}});
        parse_start(&v, &decoders, "Linux Laptop").unwrap()
    };
    assert_eq!(
        start_again_line(&start("video/av01", 1920, 1080), &start("video/avc", 1920, 1080)),
        "start again in this session: video/av01 1920x1080 -> video/avc 1920x1080; decoder reopened"
    );
    assert_eq!(
        start_again_line(
            &start("video/avc", 1920, 1080),
            &start("video/avc", 1280, 720)
        ),
        "start again in this session: video/avc 1920x1080 -> video/avc 1280x720; decoder reopened"
    );
    let sound = parse_start(
        &serde_json::json!({"t": "start", "mode": "audio", "audio": {"codec": "audio/opus", "rate": 48000, "channels": 2}}),
        &decoders,
        "Linux Laptop",
    )
    .unwrap();
    assert_eq!(
        start_again_line(&sound, &start("video/avc", 1920, 1080)),
        "start again in this session: sound only -> video/avc 1920x1080; decoder reopened"
    );
}

/// PROTOCOL.md 4, "When sound comes and no picture": a sender whose stats say 0 fps and no video datagram in 5 s is
/// said on the screen as a picture not made, in the log and in the last session's file a report reads; the words go
/// when the picture comes, and the end's line counts the datagrams and the sound packets.
#[test]
fn sound_and_no_picture_is_said_and_goes_when_the_picture_comes() {
    let host = Arc::new(Fake::default());
    *host.answer.lock().unwrap() = Some(Answer::Allow);
    let dir0 = temp("nopic");
    // What a session before this receiver started said is not its last session.
    std::fs::write(
        dir0.join(no_picture::LAST_SESSION),
        "start from an old one\n",
    )
    .unwrap();
    let r0 = Receiver::start(
        Config {
            id: "00000000-0000-4000-8000-000000000001".into(),
            name: "Windows PC".into(),
            model: "Test".into(),
            port: 0,
            tls_port: 0,
            media_port: 0,
            dir: dir0.clone(),
        },
        host.clone(),
    )
    .unwrap();
    assert_eq!(last_session(&dir0), None, "dropped at the receiver's start");
    r0.stop();
    let _ = std::fs::remove_dir_all(dir0);
    let (rx, dir) = receiver("nopic", host.clone());
    let to = SocketAddr::new(LO, rx.port());
    let mut ch = Channel::open(to, Some(LO), "pc-1", "Linux Laptop", &["mirror"]).unwrap();
    let ready = ch.start(Some(&video()), None, false, &mut || {}).unwrap();
    ch.send(&json!({"t": "sender_stats", "fps": 0, "encoder": "test"}))
        .unwrap();
    let said = |h: &Fake| h.no_picture.lock().unwrap().clone();
    let mut told = false;
    for _ in 0..100 {
        if said(&host).iter().flatten().count() > 0 {
            told = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(told, "said within 10 s: {:?}", said(&host));
    assert_eq!(
        said(&host).into_iter().flatten().collect::<Vec<_>>(),
        [(no_picture::Why::NotMade, "Linux Laptop".to_string())]
    );
    let last = last_session(&dir).unwrap();
    // The sender's name is not written: a report carries this file (its "start" says when, in UTC).
    assert!(!last.contains("Linux Laptop"), "{last}");
    assert!(
        last.contains("Z: start from a sender: video/avc 1280x720"),
        "{last}"
    );
    assert!(
        last.contains(
            "no picture 5 s after the start: not_made; sound packets 0, video datagrams 0, sender says fps 0"
        ),
        "{last}"
    );
    send_frames(SocketAddr::new(LO, ready.video_port), None, 10);
    assert!(
        wait_for(|| said(&host).last() == Some(&None)),
        "{:?}",
        said(&host)
    );
    ch.send(&json!({"t": "stop"})).unwrap();
    let ended = |l: &str| {
        l.lines()
            .find_map(|x| x.split(" datagrams=").nth(1))
            .and_then(|x| x.strip_suffix(" sound=0"))
            .and_then(|n| n.parse::<u64>().ok())
    };
    assert!(
        wait_for(|| last_session(&dir)
            .and_then(|l| ended(&l))
            .is_some_and(|n| n >= 20)),
        "{:?}",
        last_session(&dir)
    );
    rx.stop();
    std::fs::remove_dir_all(dir).unwrap();
}
