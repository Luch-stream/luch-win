//! The ask port on loopback, a TV made of a receiver identity of its own.
use super::*;

#[derive(Default)]
struct Fake {
    reported: Mutex<Vec<(String, String, String)>>,
}

impl Host for Fake {
    fn report_started(&self, tv: &str, name: &str, report: &str) {
        self.reported
            .lock()
            .unwrap()
            .push((tv.into(), name.into(), report.into()));
    }
}

struct Rig {
    dir: PathBuf,
    port: u16,
    sender: pair::Identity,
    tv: pair::Identity,
    fake: Arc<Fake>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

const TV: &str = "6f1c2a9e-4b7d-4e3a-9c21-0d5e8f7a6b13";

fn rig_with(hello: Duration) -> Rig {
    let dir = std::env::temp_dir().join(format!("luch-win-ask-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("tv")).unwrap();
    let sender = pair::Identity::load(&dir).unwrap();
    let tv = pair::Identity::load_receiver(&dir.join("tv")).unwrap();
    let fake = Arc::new(Fake::default());
    let mut asks = Asks::new(dir.clone(), &sender, fake.clone(), "Station".into()).unwrap();
    Arc::get_mut(&mut asks).unwrap().hello = hello;
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || asks.serve(l));
    Rig {
        dir,
        port,
        sender,
        tv,
        fake,
    }
}

fn rig() -> Rig {
    rig_with(HELLO)
}

type Tls = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

/// The TV's side: TLS with its certificate, this PC's checked against its pin.
fn connect(r: &Rig) -> Tls {
    let (config, _) = r.tv.config(Some(r.sender.fp)).unwrap();
    let name = rustls::pki_types::ServerName::try_from("luch").unwrap();
    let conn = rustls::ClientConnection::new(config, name).unwrap();
    let s = TcpStream::connect(("127.0.0.1", r.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    rustls::StreamOwned::new(conn, s)
}

/// Sends one line; what came back before the PC closed.
fn say(r: &Rig, line: &str) -> String {
    let mut tls = connect(r);
    tls.write_all(format!("{line}\n").as_bytes()).unwrap();
    let mut rest = Vec::new();
    let _ = tls.read_to_end(&mut rest);
    String::from_utf8_lossy(&rest).into_owned()
}

fn report(i: u32) -> String {
    format!("{i:032x}")
}

/// A TV's report_started; nothing comes back.
fn tell(r: &Rig, id: &str, report: &str) {
    let line = json!({"t": "report_started", "id": id, "name": "Living room TV", "report": report,
                      "app": "luch-android/0.6.3"});
    luch_proto::schema::assert_valid("report_started", &line);
    assert_eq!(say(r, &line.to_string()), "", "nothing is answered");
}

fn reported(r: &Rig) -> Vec<(String, String, String)> {
    r.fake.reported.lock().unwrap().clone()
}

#[test]
fn a_pinned_tvs_report_is_offered_once_under_its_pinned_name() {
    let r = rig();
    pair::pin(&r.dir, TV, &r.tv.fp, "Living\u{202E} room\nTV").unwrap();
    tell(&r, TV, &report(1));
    tell(&r, TV, &report(1));
    assert_eq!(
        reported(&r),
        [(TV.to_string(), "Living room TV".to_string(), report(1))]
    );
}

#[test]
fn a_report_from_a_tv_not_pinned_under_its_id_shows_nothing_and_keeps_nothing() {
    let r = rig();
    tell(&r, TV, &report(1));
    pair::pin(&r.dir, "another-tv", &r.tv.fp, "Kitchen TV").unwrap();
    tell(&r, TV, &report(2));
    // Pinned under its id with another key.
    pair::pin(&r.dir, TV, &[7; 32], "Living room TV").unwrap();
    tell(&r, TV, &report(3));
    assert!(reported(&r).is_empty());
    // Nothing was kept of them: paired now, the same report is offered.
    pair::pin(&r.dir, TV, &r.tv.fp, "Living room TV").unwrap();
    tell(&r, TV, &report(1));
    assert_eq!(reported(&r).len(), 1);
}

#[test]
fn a_report_id_that_is_not_one_is_ignored() {
    let r = rig();
    pair::pin(&r.dir, TV, &r.tv.fp, "Living room TV").unwrap();
    assert_eq!(
        say(
            &r,
            &json!({"t": "report_started", "id": TV, "name": "x", "report": "LUCH-1"}).to_string()
        ),
        ""
    );
    assert!(reported(&r).is_empty());
}

#[test]
fn at_most_five_reports_of_a_tv_in_ten_minutes() {
    let r = rig();
    pair::pin(&r.dir, TV, &r.tv.fp, "Living room TV").unwrap();
    for i in 0..6 {
        tell(&r, TV, &report(i));
    }
    assert_eq!(reported(&r).len(), 5, "the sixth within 600 s is not shown");
}

#[test]
fn a_screen_request_is_unavailable_from_a_pinned_tv_and_not_paired_from_any_other() {
    let r = rig();
    let ask = |id: &str| {
        let got = say(
            &r,
            &json!({"t": "screen_request", "id": id, "name": "Living room TV"}).to_string(),
        );
        let v: Value = serde_json::from_str(got.trim()).unwrap();
        luch_proto::schema::assert_valid("screen_answer", &v);
        assert_eq!(v["answer"], "no");
        v["reason"].as_str().unwrap().to_string()
    };
    assert_eq!(ask(TV), "not_paired");
    pair::pin(&r.dir, "another-tv", &r.tv.fp, "Kitchen TV").unwrap();
    assert_eq!(ask(TV), "not_paired", "pinned under another id");
    pair::pin(&r.dir, TV, &r.tv.fp, "Living room TV").unwrap();
    assert_eq!(ask(TV), "unavailable");
    assert!(reported(&r).is_empty());
}

#[test]
fn another_first_line_or_bad_json_is_unknown() {
    let r = rig();
    let got: Value = serde_json::from_str(say(&r, r#"{"t":"hello"}"#).trim()).unwrap();
    assert_eq!(
        got,
        json!({"t": "error", "code": "unknown", "for": "hello"})
    );
    luch_proto::schema::assert_valid("error", &got);
    let got: Value = serde_json::from_str(say(&r, "{not json").trim()).unwrap();
    assert_eq!(got, json!({"t": "error", "code": "unknown"}));
    luch_proto::schema::assert_valid("error", &got);
    let got: Value = serde_json::from_str(say(&r, r#"{"t":"Evil\u0007"}"#).trim()).unwrap();
    assert_eq!(got, json!({"t": "error", "code": "unknown"}), "not echoed");
    assert!(reported(&r).is_empty());
}

#[test]
fn a_tv_without_a_certificate_gets_nothing() {
    let r = rig();
    pair::pin(&r.dir, TV, &r.tv.fp, "Living room TV").unwrap();
    // TLS with no client certificate: the handshake is refused.
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    #[derive(Debug)]
    struct Any(Arc<rustls::crypto::CryptoProvider>);
    impl rustls::client::danger::ServerCertVerifier for Any {
        fn verify_server_cert(
            &self,
            _: &rustls::pki_types::CertificateDer<'_>,
            _: &[rustls::pki_types::CertificateDer<'_>],
            _: &rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: rustls::pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }
        fn verify_tls12_signature(
            &self,
            m: &[u8],
            c: &rustls::pki_types::CertificateDer<'_>,
            d: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(
                m,
                c,
                d,
                &self.0.signature_verification_algorithms,
            )
        }
        fn verify_tls13_signature(
            &self,
            m: &[u8],
            c: &rustls::pki_types::CertificateDer<'_>,
            d: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(
                m,
                c,
                d,
                &self.0.signature_verification_algorithms,
            )
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.0.signature_verification_algorithms.supported_schemes()
        }
    }
    let config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Any(provider)))
        .with_no_client_auth();
    let conn = rustls::ClientConnection::new(
        Arc::new(config),
        rustls::pki_types::ServerName::try_from("luch").unwrap(),
    )
    .unwrap();
    let s = TcpStream::connect(("127.0.0.1", r.port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, s);
    let line = json!({"t": "report_started", "id": TV, "name": "x", "report": report(1)});
    let _ = tls.write_all(format!("{line}\n").as_bytes());
    let mut rest = Vec::new();
    assert!(tls.read_to_end(&mut rest).is_err() || rest.is_empty());
    assert!(reported(&r).is_empty());
}

#[test]
fn a_tv_too_slow_or_holding_too_many_connections_is_closed() {
    let r = rig_with(Duration::from_millis(300));
    pair::pin(&r.dir, TV, &r.tv.fp, "Living room TV").unwrap();
    // Four idle connections from one address hold its share; a fifth is closed at once.
    let idle: Vec<TcpStream> = (0..4)
        .map(|_| TcpStream::connect(("127.0.0.1", r.port)).unwrap())
        .collect();
    std::thread::sleep(Duration::from_millis(50));
    let mut fifth = TcpStream::connect(("127.0.0.1", r.port)).unwrap();
    fifth
        .set_read_timeout(Some(Duration::from_millis(200)))
        .unwrap();
    let mut b = [0u8; 1];
    assert!(
        matches!(fifth.read(&mut b), Ok(0)),
        "closed at once, not left to time out"
    );
    // The idle ones run out of time and are closed; then the TV is heard again.
    for mut c in idle {
        c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        assert!(matches!(c.read(&mut b), Ok(0) | Err(_)));
    }
    std::thread::sleep(Duration::from_millis(100));
    tell(&r, TV, &report(1));
    assert_eq!(reported(&r).len(), 1);
}

#[test]
fn the_txt_says_the_port_takes_reports_only() {
    assert_eq!(
        txt("id-1", "Station", 47804, false),
        [
            ("v", "0".to_string()),
            ("id", "id-1".into()),
            ("name", "Station".into()),
            ("ask", "47804".into()),
            ("asks", "report".into()),
        ]
    );
}

#[test]
fn a_tvs_name_is_one_short_line_without_controls() {
    assert_eq!(clean_name("Living\nroom\u{7}TV"), "Living roomTV");
    assert_eq!(
        clean_name("Living\u{2067} room\t TV\u{200F}"),
        "Living room TV"
    );
    assert_eq!(clean_name(&"x".repeat(5000)).chars().count(), 200);
    assert_eq!(clean_name(" \t "), "A TV");
}

// The rows of luch-parity's spec/report_started.json.
#[test]
fn report_started_rule_rows() {
    assert!(started(true, false, &[]));
    assert!(!started(false, false, &[]));
    assert!(!started(true, true, &[30]));
    assert!(!started(true, false, &[10, 100, 200, 300, 400]));
    assert!(started(true, false, &[10, 100, 200, 300, 600]));
    assert!(started(true, false, &[10, 20, 30, 40]));
}

#[test]
fn a_tv_dribbling_its_handshake_is_closed_at_the_deadline() {
    let r = rig_with(Duration::from_millis(400));
    let s = TcpStream::connect(("127.0.0.1", r.port)).unwrap();
    let mut w = s.try_clone().unwrap();
    // A handshake record of 512 bytes, its bytes one at a time every 100 ms: each read gets something in time.
    std::thread::spawn(move || {
        if w.write_all(&[0x16, 0x03, 0x01, 0x02, 0x00]).is_err() {
            return;
        }
        for _ in 0..40 {
            std::thread::sleep(Duration::from_millis(100));
            if w.write_all(&[0x01]).is_err() {
                return;
            }
        }
    });
    let start = Instant::now();
    let mut rd = s;
    rd.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
    let mut b = [0u8; 64];
    let got = loop {
        match rd.read(&mut b) {
            Ok(0) => break Ok(()),
            Ok(_) => continue,
            Err(e) => break Err(e),
        }
    };
    let took = start.elapsed();
    assert!(
        !matches!(&got, Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut)),
        "still open after {took:?}"
    );
    assert!(took < Duration::from_millis(1500), "closed after {took:?}");
}

// ---------- a TV asking for the screen (PROTOCOL.md 4n) ----------

/// The person (an answer after a moment, or none until the question is taken away) and the show.
#[derive(Default)]
struct Person_ {
    answer: Mutex<Option<Person>>,
    asked: Mutex<Vec<(String, String, bool)>>,
    taken_away: Mutex<usize>,
    started: Mutex<Vec<String>>,
    showing: Mutex<Vec<String>>,
}

impl Host for Person_ {
    fn report_started(&self, _tv: &str, _name: &str, _report: &str) {}
    fn takes_screen(&self) -> bool {
        true
    }
    fn showing(&self, tv: &str) -> bool {
        self.showing.lock().unwrap().iter().any(|t| t == tv)
    }
    fn ask(&self, tv: &str, name: &str, always: bool, q: &Question) -> Person {
        self.asked
            .lock()
            .unwrap()
            .push((tv.into(), name.into(), always));
        let answer = *self.answer.lock().unwrap();
        match answer {
            Some(p) => {
                std::thread::sleep(Duration::from_millis(50));
                p
            }
            None => {
                while !q.wait(Duration::from_secs(10)) {}
                *self.taken_away.lock().unwrap() += 1;
                Person::Dismissed
            }
        }
    }
    fn start(&self, tv: &str, _name: &str) {
        self.started.lock().unwrap().push(tv.into());
    }
}

struct ScreenRig {
    dir: PathBuf,
    port: u16,
    sender: pair::Identity,
    tv: pair::Identity,
    person: Arc<Person_>,
}

impl Drop for ScreenRig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn screen_rig(ask_for: Duration) -> ScreenRig {
    let dir = std::env::temp_dir().join(format!("luch-win-ask-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("tv")).unwrap();
    let sender = pair::Identity::load(&dir).unwrap();
    let tv = pair::Identity::load_receiver(&dir.join("tv")).unwrap();
    let person = Arc::new(Person_::default());
    let mut asks = Asks::new(dir.clone(), &sender, person.clone(), "Station".into()).unwrap();
    Arc::get_mut(&mut asks).unwrap().ask_for = ask_for;
    let l = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = l.local_addr().unwrap().port();
    std::thread::spawn(move || asks.serve(l));
    ScreenRig {
        dir,
        port,
        sender,
        tv,
        person,
    }
}

impl ScreenRig {
    fn connect_as(&self, tv: &pair::Identity) -> Tls {
        let (config, _) = tv.config(Some(self.sender.fp)).unwrap();
        let name = rustls::pki_types::ServerName::try_from("luch").unwrap();
        let conn = rustls::ClientConnection::new(config, name).unwrap();
        let s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        rustls::StreamOwned::new(conn, s)
    }

    fn request(&self, tls: &mut Tls, id: &str) {
        let line = json!({"t": "screen_request", "id": id, "name": "Living room TV", "app": "luch-android/0.6.4"});
        luch_proto::schema::assert_valid("screen_request", &line);
        tls.write_all(format!("{line}\n").as_bytes()).unwrap();
    }

    /// The answers until this PC closes, each checked against the schema.
    fn ask_as(&self, tv: &pair::Identity, id: &str) -> Vec<Value> {
        let mut tls = self.connect_as(tv);
        self.request(&mut tls, id);
        let mut rest = Vec::new();
        let _ = tls.read_to_end(&mut rest);
        String::from_utf8_lossy(&rest)
            .lines()
            .map(|l| {
                let v: Value = serde_json::from_str(l).unwrap();
                luch_proto::schema::assert_valid("screen_answer", &v);
                v
            })
            .collect()
    }

    fn ask(&self) -> Vec<Value> {
        self.ask_as(&self.tv, TV)
    }

    fn pin(&self) {
        pair::pin(&self.dir, TV, &self.tv.fp, "Living room TV").unwrap();
    }
}

fn said(v: &[Value]) -> Vec<String> {
    v.iter()
        .map(|a| {
            [a["answer"].as_str(), a["reason"].as_str()]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect()
}

fn wait_for(what: &str, cond: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(3);
    while !cond() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(cond(), "{what}");
}

#[test]
fn the_txt_says_the_port_takes_both_when_it_takes_the_screen() {
    assert_eq!(
        txt("id-1", "Station", 47804, true),
        [
            ("v", "0".to_string()),
            ("id", "id-1".into()),
            ("name", "Station".into()),
            ("ask", "47804".into()),
        ]
    );
}

#[test]
fn a_stranger_is_not_paired_and_nobody_is_asked() {
    let r = screen_rig(ASK);
    assert_eq!(said(&r.ask()), ["no not_paired"]);
    pair::pin(&r.dir, TV, &[7; 32], "Living room TV").unwrap();
    assert_eq!(said(&r.ask()), ["no not_paired"], "pinned with another key");
    assert!(r.person.asked.lock().unwrap().is_empty());
    assert!(settings(&r.dir).is_empty(), "nothing kept");
}

#[test]
fn a_paired_tv_is_asked_and_an_allow_starts_the_show() {
    let r = screen_rig(ASK);
    r.pin();
    *r.person.answer.lock().unwrap() = Some(Person::Allow);
    assert_eq!(said(&r.ask()), ["asking", "yes"]);
    assert_eq!(
        *r.person.asked.lock().unwrap(),
        [(TV.to_string(), "Living room TV".to_string(), true)]
    );
    wait_for("started", || *r.person.started.lock().unwrap() == [TV]);
}

#[test]
fn allow_always_is_remembered_and_then_yes_unasked() {
    let r = screen_rig(ASK);
    r.pin();
    *r.person.answer.lock().unwrap() = Some(Person::AllowAlways);
    assert_eq!(said(&r.ask()), ["asking", "yes"]);
    let second = r.ask();
    assert_eq!(said(&second), ["yes"]);
    assert_eq!(second[0]["remembered"], true);
    assert_eq!(r.person.asked.lock().unwrap().len(), 1);
    wait_for("both started", || {
        r.person.started.lock().unwrap().len() == 2
    });
    // Paired again with another key: asked again.
    let other = pair::Identity::load_receiver(&r.dir.join("tv2")).unwrap_or_else(|_| {
        std::fs::create_dir_all(r.dir.join("tv2")).unwrap();
        pair::Identity::load_receiver(&r.dir.join("tv2")).unwrap()
    });
    pair::pin(&r.dir, TV, &other.fp, "Living room TV").unwrap();
    assert_eq!(said(&r.ask_as(&other, TV)), ["asking", "yes"]);
}

#[test]
fn never_is_refused_unasked_and_ask_every_time_offers_no_allow_always() {
    let r = screen_rig(ASK);
    r.pin();
    set(&r.dir, TV, Setting::Never, false).unwrap();
    let got = r.ask();
    assert_eq!(said(&got), ["no never"]);
    assert_eq!(
        got[0]["detail"],
        "Station is set to never show its screen on Living room TV"
    );
    choose(&r.dir, TV, Setting::Ask).unwrap();
    *r.person.answer.lock().unwrap() = Some(Person::AllowAlways);
    assert_eq!(said(&r.ask()), ["asking", "yes"]);
    assert!(
        !r.person.asked.lock().unwrap()[0].2,
        "no Allow always offered"
    );
    assert!(!setting(&r.dir, TV).1, "nothing remembered");
}

#[test]
fn already_showing_is_yes_and_starts_nothing_new() {
    let r = screen_rig(ASK);
    r.pin();
    r.person.showing.lock().unwrap().push(TV.into());
    assert_eq!(said(&r.ask()), ["yes"]);
    std::thread::sleep(Duration::from_millis(200));
    assert!(r.person.started.lock().unwrap().is_empty());
}

#[test]
fn three_denies_and_the_tv_is_denied_without_a_question() {
    let r = screen_rig(ASK);
    r.pin();
    *r.person.answer.lock().unwrap() = Some(Person::Deny);
    for _ in 0..3 {
        assert_eq!(said(&r.ask()), ["asking", "no denied"]);
    }
    let fourth = r.ask();
    assert_eq!(said(&fourth), ["no denied"]);
    assert!(fourth[0]["retry_s"].as_u64().unwrap() > 3500);
    assert_eq!(r.person.asked.lock().unwrap().len(), 3);
    assert!(r.person.started.lock().unwrap().is_empty());
}

#[test]
fn nobody_answering_is_a_timeout_and_the_question_goes() {
    let r = screen_rig(Duration::from_millis(500));
    r.pin();
    let got = r.ask();
    assert_eq!(said(&got), ["asking", "no timeout"]);
    assert_eq!(got[1]["detail"], "Nobody answered on Station");
    wait_for("taken away", || *r.person.taken_away.lock().unwrap() == 1);
}

#[test]
fn the_tv_going_takes_the_question_away_and_frees_the_one_question() {
    let r = screen_rig(ASK);
    r.pin();
    let mut tls = r.connect_as(&r.tv);
    r.request(&mut tls, TV);
    let mut b = [0u8; 256];
    let n = tls.read(&mut b).unwrap();
    let v: Value = serde_json::from_slice(b[..n].trim_ascii_end()).unwrap();
    assert_eq!(v, json!({"t": "screen_answer", "answer": "asking"}));
    // Another TV asking meanwhile: one question at a time.
    std::fs::create_dir_all(r.dir.join("tv2")).unwrap();
    let other = pair::Identity::load_receiver(&r.dir.join("tv2")).unwrap();
    pair::pin(&r.dir, "tv-2", &other.fp, "Kitchen TV").unwrap();
    let busy = r.ask_as(&other, "tv-2");
    assert_eq!(said(&busy), ["no busy"]);
    assert_eq!(busy[0]["retry_s"], 30);
    tls.conn.send_close_notify();
    let _ = tls.conn.complete_io(&mut tls.sock);
    drop(tls);
    wait_for("taken away", || *r.person.taken_away.lock().unwrap() == 1);
    *r.person.answer.lock().unwrap() = Some(Person::Allow);
    assert_eq!(said(&r.ask_as(&other, "tv-2")), ["asking", "yes"]);
}

#[test]
fn a_question_outlasts_the_deadline_of_the_request() {
    let r = screen_rig(Duration::from_millis(1500));
    // The deadline for the handshake and the request is shorter than the question.
    r.pin();
    let start = Instant::now();
    let got = r.ask();
    assert_eq!(said(&got), ["asking", "no timeout"]);
    assert!(start.elapsed() >= Duration::from_millis(1400));
}

#[test]
fn forgetting_the_pairing_forgets_the_setting() {
    let r = screen_rig(ASK);
    r.pin();
    set(&r.dir, TV, Setting::First, true).unwrap();
    assert!(setting(&r.dir, TV).1);
    pair::forget(&r.dir, TV).unwrap();
    assert_eq!(setting(&r.dir, TV), (Setting::First, false));
    assert!(settings(&r.dir).is_empty());
}

#[test]
fn paired_again_while_asked_is_not_paired_and_keeps_nothing() {
    let r = screen_rig(Duration::from_millis(800));
    r.pin();
    let mut tls = r.connect_as(&r.tv);
    r.request(&mut tls, TV);
    let mut b = [0u8; 256];
    let _ = tls.read(&mut b).unwrap();
    pair::pin(&r.dir, TV, &[7; 32], "Living room TV").unwrap();
    let mut rest = Vec::new();
    let _ = tls.read_to_end(&mut rest);
    let v: Value = serde_json::from_slice(rest.trim_ascii_end()).unwrap();
    assert_eq!(v["reason"], "not_paired");
    assert!(settings(&r.dir).is_empty());
    assert!(r.person.started.lock().unwrap().is_empty());
}

// The rows of luch-parity's spec/screen_request.json come from luch_proto::screen_ask, which this port answers with.
