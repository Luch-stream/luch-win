use super::*;
use crate::tx::{Datagram, Tx};
use luch_proto::wire::{Header, KIND_AUDIO};
use std::sync::atomic::AtomicUsize;

#[derive(Default)]
struct Mock {
    answer: Option<bool>,
    asked: Mutex<Vec<(String, String)>>,
    arrived: Mutex<Vec<Arc<Browser>>>,
    gone: AtomicUsize,
}

struct Shared(Arc<Mock>);

impl Host for Shared {
    fn ask(&self, name: &str, _address: &str, code: &str) -> Option<bool> {
        self.0
            .asked
            .lock()
            .unwrap()
            .push((name.to_string(), code.to_string()));
        self.0.answer
    }
    fn arrived(&self, b: Arc<Browser>) {
        self.0.arrived.lock().unwrap().push(b);
    }
    fn gone(&self, _b: &Browser) {
        self.0.gone.fetch_add(1, Ordering::Relaxed);
    }
}

fn server(answer: Option<bool>) -> (Server, Arc<Mock>, PathBuf) {
    let dir = auth::tests_dir();
    let mock = Arc::new(Mock {
        answer,
        ..Default::default()
    });
    let s = serve(
        Config {
            dir: dir.clone(),
            bind: Ipv4Addr::LOCALHOST.into(),
            port: 0,
            id: "pc-id".into(),
            name: "Test PC".into(),
        },
        Arc::new(Shared(mock.clone())),
    )
    .unwrap();
    (s, mock, dir)
}

type Client = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

fn client(port: u16, dir: &std::path::Path) -> Client {
    let me = crate::pair::Identity::load(dir).unwrap();
    let (config, _) = me.config(None).unwrap();
    let sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost")
        .unwrap()
        .to_owned();
    rustls::StreamOwned::new(rustls::ClientConnection::new(config, name).unwrap(), sock)
}

fn request(port: u16, dir: &std::path::Path, req: &str) -> String {
    let mut c = client(port, dir);
    c.write_all(req.as_bytes()).unwrap();
    let mut out = Vec::new();
    let _ = c.read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

/// A websocket from the "page", the upgrade answered.
fn page(port: u16, dir: &std::path::Path, cookie: Option<&str>) -> Client {
    let mut c = client(port, dir);
    let cookie = cookie
        .map(|t| format!("Cookie: luch_web={t}\r\n"))
        .unwrap_or_default();
    write!(
        c,
        "GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n{cookie}Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )
    .unwrap();
    let head = read_head(&mut c).unwrap();
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert!(head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));
    let hello = json!({"t": "hello", "v": 0, "name": "Web", "model": "Chrome/131.0",
                       "display": {"width": 2560, "height": 1440}, "mode": "fast"});
    ws::write_client_text(&mut c, &hello.to_string()).unwrap();
    c
}

/// The next text message from the server, pings skipped.
fn said(c: &mut Client) -> Value {
    loop {
        let (op, data) = ws::read_server_frame(c).unwrap();
        if op == 1 {
            let v: Value = serde_json::from_slice(&data).unwrap();
            if v["t"] != "ping" {
                return v;
            }
        }
    }
}

fn wait_for(what: impl Fn() -> bool) {
    for _ in 0..300 {
        if what() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("not in time");
}

#[test]
fn the_page_over_https_and_http_sent_there() {
    let (s, _, dir) = server(None);
    let r = request(
        s.port,
        &dir,
        "GET /anything HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    assert!(r.contains("VideoDecoder"), "luchd's page");
    let mut plain = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    write!(
        plain,
        "GET /?mode=none HTTP/1.1\r\nHost: 192.168.1.2:47801\r\n\r\n"
    )
    .unwrap();
    let mut out = String::new();
    let _ = plain.read_to_string(&mut out);
    assert!(out.starts_with("HTTP/1.1 302"), "{out}");
    assert!(
        out.contains("Location: https://192.168.1.2:47801/?mode=none"),
        "{out}"
    );
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_new_browser_is_asked_about_then_comes_in_with_its_cookie() {
    let (s, mock, dir) = server(Some(true));
    let mut c = page(s.port, &dir, None);
    let confirm = said(&mut c);
    assert_eq!(confirm["t"], "confirm");
    let code = confirm["code"].as_str().unwrap().to_string();
    let authorized = said(&mut c);
    assert_eq!(authorized["t"], "authorized");
    assert_eq!(
        *mock.asked.lock().unwrap(),
        vec![("Chrome/131.0".to_string(), code)],
        "the same code here as on the page"
    );
    let welcome = said(&mut c);
    assert_eq!(
        (welcome["t"].as_str(), welcome["name"].as_str()),
        (Some("welcome"), Some("Test PC"))
    );
    wait_for(|| mock.arrived.lock().unwrap().len() == 1);
    let token = authorized["token"].as_str().unwrap();
    // The page turns the token into a cookie it cannot read.
    let r = request(
        s.port,
        &dir,
        &format!(
            "POST /auth HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{token}",
            token.len()
        ),
    );
    assert!(r.starts_with("HTTP/1.1 204"), "{r}");
    assert!(r.contains(&format!(
        "Set-Cookie: luch_web={token}; Max-Age=31536000; Path=/; Secure; HttpOnly"
    )));
    let r = request(
        s.port,
        &dir,
        "POST /auth HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\n0000",
    );
    assert!(r.starts_with("HTTP/1.1 403"), "{r}");
    // Next time: in at once.
    let mut again = page(s.port, &dir, Some(token));
    assert_eq!(said(&mut again)["t"], "welcome");
    assert_eq!(mock.asked.lock().unwrap().len(), 1, "not asked again");
    wait_for(|| s.browsers().len() == 2);
    drop(c);
    wait_for(|| mock.gone.load(Ordering::Relaxed) == 1);
    assert_eq!(s.browsers().len(), 1);
    drop(again);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_browser_refused_is_told_and_not_let_in() {
    let (s, mock, dir) = server(Some(false));
    let mut c = page(s.port, &dir, None);
    assert_eq!(said(&mut c)["t"], "confirm");
    let denied = said(&mut c);
    assert_eq!(
        (denied["t"].as_str(), denied["reason"].as_str()),
        (Some("denied"), Some("refused on the computer"))
    );
    assert!(mock.arrived.lock().unwrap().is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_session_to_a_browser() {
    let (s, mock, dir) = server(Some(true));
    let mut c = page(s.port, &dir, None);
    while said(&mut c)["t"] != "welcome" {}
    wait_for(|| mock.arrived.lock().unwrap().len() == 1);
    let b = mock.arrived.lock().unwrap()[0].clone();
    assert_eq!(b.display, Some((2560, 1440)));
    assert_eq!(b.mode, "fast");
    assert_eq!(
        crate::quality::Preset::Balanced.size(&b.welcome(), "video/avc", 60, None),
        (1920, 1080),
        "sized for its screen as for a TV's"
    );
    let signals = Arc::new(Signals::default());
    let starter = {
        let (b, sig) = (b.clone(), signals.clone());
        std::thread::spawn(move || {
            b.start(&json!({"t": "start", "video": {"codec": "video/avc"}}), sig)
        })
    };
    let start = said(&mut c);
    assert_eq!(start["t"], "start");
    ws::write_client_text(&mut c, r#"{"t":"ready","video_port":0,"audio_port":0}"#).unwrap();
    ws::write_client_text(&mut c, r#"{"t":"keyframe"}"#).unwrap();
    starter.join().unwrap().unwrap();
    let mut video = Tx::new(b.media(KIND_VIDEO, signals.clone()), KIND_VIDEO);
    let mut audio = Tx::new(b.media(KIND_AUDIO, signals.clone()), KIND_AUDIO);
    let frame: Vec<u8> = (0..5000).map(|i| i as u8).collect();
    video.send_frame(&frame, F_IDR, 1000, 3);
    audio.send_frame(b"opus", 0, 1001, 50);
    let mut got = Vec::new();
    while got.len() < 2 {
        let (op, data) = ws::read_server_frame(&mut c).unwrap();
        if op == 2 {
            got.push(data);
        }
    }
    // Control first, then sound, then the picture: the sound was queued after the picture but may overtake it.
    got.sort_by_key(|m| m[0]);
    let (h, data) = Header::parse(&got[0]).unwrap();
    assert_eq!((h.kind, h.flags, h.pts_us), (KIND_VIDEO, F_IDR, 1000));
    assert_eq!(data, &frame[..]);
    assert_eq!(&got[1][24..], b"opus");
    wait_for(|| signals.want_idr.load(Ordering::Relaxed));
    b.end();
    assert_eq!(said(&mut c)["t"], "stop");
    // A page that goes away stops what plays to it.
    let signals2 = Arc::new(Signals::default());
    *b.session.lock().unwrap() = Some(signals2.clone());
    drop(c);
    wait_for(|| signals2.stop.load(Ordering::Relaxed) && b.is_gone());
    wait_for(|| mock.gone.load(Ordering::Relaxed) == 1);
    assert!(b.start(&json!({"t": "start"}), signals2).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

/// A browser that lags: pictures beyond the queue are refused and a keyframe is asked for; the deltas after are
/// dropped until it comes, and it goes before the older pictures still waiting.
#[test]
fn a_lagging_browser_skips_to_the_next_keyframe() {
    let out = Arc::new(Outbox::default());
    let signals = Arc::new(Signals::default());
    let m = Media {
        out: out.clone(),
        kind: KIND_VIDEO,
        signals: signals.clone(),
        skipping: AtomicBool::new(false),
    };
    let pic = |flags: u8, n: u8| {
        let mut b = luch_proto::wire::header(KIND_VIDEO, flags, 0, 1, n as u32, 0, 1, 0).to_vec();
        b.push(n);
        b
    };
    for i in 0..VIDEO_QUEUE as u8 {
        assert!(m.send(&pic(0, i)).unwrap() > 0);
    }
    assert!(!signals.want_idr.load(Ordering::Relaxed));
    assert_eq!(m.send(&pic(0, 9)).unwrap(), 0);
    assert!(
        signals.want_idr.load(Ordering::Relaxed),
        "a keyframe asked for"
    );
    out.q.lock().unwrap().video.pop_front();
    assert_eq!(
        m.send(&pic(0, 10)).unwrap(),
        0,
        "a delta after a gap is useless"
    );
    assert!(m.send(&pic(F_IDR, 11)).unwrap() > 0);
    let q = out.q.lock().unwrap();
    assert_eq!(q.video.len(), 1, "the older pictures went");
    assert_eq!(q.video[0][24], 11);
    drop(q);
    assert!(
        m.send(&pic(0, 12)).unwrap() > 0,
        "and the deltas after it go"
    );
    let a = Media {
        out: out.clone(),
        kind: KIND_AUDIO,
        signals,
        skipping: AtomicBool::new(false),
    };
    for _ in 0..AUDIO_QUEUE {
        assert!(a.send(&[2, 0, 0]).unwrap() > 0);
    }
    assert_eq!(a.send(&[2, 0, 0]).unwrap(), 0);
    // Control lines first, then sound, then the picture.
    out.text(&json!({"t": "ping"}));
    assert_eq!(out.next().unwrap()[0], 0x81);
    assert_eq!(out.next().unwrap()[2], 2, "a sound frame");
}
