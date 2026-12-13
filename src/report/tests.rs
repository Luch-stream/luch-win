//! A report sent to a fake GlitchTip and luch-files on loopback (the same port: luch-files is next to GlitchTip).
use super::*;
use std::collections::HashMap;
use std::net::TcpListener;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

/// One request the fake server got: its first line, headers (names lowercased) and body.
struct Got {
    line: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// What the fake server does with one request.
enum Do {
    /// Status, body and headers.
    Reply(u16, String, Vec<(&'static str, String)>),
    /// Reads the request's head and closes without an answer.
    Drop,
}

fn reply(status: u16, body: &str) -> Do {
    Do::Reply(status, body.to_string(), Vec::new())
}

/// A loopback HTTP server answering each request with the next of `answers`; what it got comes back on the channel.
fn server(answers: Vec<Do>) -> (u16, mpsc::Receiver<Got>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for answer in answers {
            let (mut c, _) = l.accept().unwrap();
            let mut buf = Vec::new();
            let end = loop {
                let mut chunk = [0u8; 8192];
                let n = c.read(&mut chunk).unwrap();
                assert!(n > 0, "the request ended early");
                buf.extend(&chunk[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i;
                }
            };
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let mut lines = head.split("\r\n");
            let line = lines.next().unwrap().to_string();
            let headers: HashMap<String, String> = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
                .collect();
            let (status, text, extra) = match answer {
                Do::Drop => {
                    tx.send(Got {
                        line,
                        headers,
                        body: Vec::new(),
                    })
                    .unwrap();
                    drop(c);
                    continue;
                }
                Do::Reply(s, t, h) => (s, t, h),
            };
            let len: usize = headers
                .get("content-length")
                .map_or(0, |l| l.parse().unwrap());
            let mut body = buf[end + 4..].to_vec();
            while body.len() < len {
                let mut chunk = [0u8; 65536];
                let n = c.read(&mut chunk).unwrap();
                assert!(n > 0, "the body ended early");
                body.extend(&chunk[..n]);
            }
            tx.send(Got {
                line,
                headers,
                body,
            })
            .unwrap();
            let extra: String = extra.iter().map(|(k, v)| format!("{k}: {v}\r\n")).collect();
            let out = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}\
                 Connection: close\r\n\r\n{text}",
                text.len()
            );
            let _ = c.write_all(out.as_bytes());
        }
    });
    (port, rx)
}

/// An envelope's items: (item header, payload), taken by their `length`.
fn unframe(b: &[u8]) -> (Value, Vec<(Value, Vec<u8>)>) {
    let nl = b.iter().position(|&c| c == b'\n').unwrap();
    let header = serde_json::from_slice(&b[..nl]).unwrap();
    let mut rest = &b[nl + 1..];
    let mut out = Vec::new();
    while !rest.is_empty() {
        let nl = rest.iter().position(|&c| c == b'\n').unwrap();
        let h: Value = serde_json::from_slice(&rest[..nl]).unwrap();
        let len = h["length"].as_u64().unwrap() as usize;
        out.push((h, rest[nl + 1..nl + 1 + len].to_vec()));
        rest = &rest[nl + 2 + len..];
    }
    (header, out)
}

fn the_event(got: &Got) -> Value {
    let (_, items) = unframe(&got.body);
    assert_eq!(items.len(), 1, "one item: the event, no attachment");
    assert_eq!(items[0].0["type"], "event");
    serde_json::from_slice(&items[0].1).unwrap()
}

const REPORT: &str = "7f3c0a1b2c3d4e5f6a7b8c9d0e1f2a3b";

/// A report with a small zip and these files attached (name, bytes), in a folder of its own.
fn made(files: &[(&str, Vec<u8>)]) -> (PathBuf, Made) {
    let dir = std::env::temp_dir().join(format!("luch-win-report-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let zip = dir.join("Luch-report-20260102-030405-7f3c0a1b.zip");
    std::fs::write(&zip, b"PK\x03\x04 zip bytes").unwrap();
    let mut attached = Vec::new();
    for (name, bytes) in files {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        attached.push(attach(&p).unwrap());
    }
    (
        dir,
        Made {
            what: "HEVC stutters on Receiver 1\nsecond line".into(),
            texts: vec![("about.txt".into(), "Luch problem report\r\n".into())],
            app: "luch-win/0.6.4".into(),
            os: "Windows 11 24H2".into(),
            kernel: "10.0.26100".into(),
            arch: "x86_64".into(),
            models: vec!["Receiver 1 (Acme Box)".into()],
            report: REPORT.into(),
            zip_name: "Luch-report-20260102-030405-7f3c0a1b.zip".into(),
            zip,
            attached,
        },
    )
}

/// The pauses a send took, without taking them.
fn pauses() -> (impl Fn(u64), Arc<Mutex<Vec<u64>>>) {
    let took = Arc::new(Mutex::new(Vec::new()));
    let t = took.clone();
    (move |s| t.lock().unwrap().push(s), took)
}

fn dsn(port: u16) -> Dsn {
    Dsn::parse(&format!("http://pubkey@127.0.0.1:{port}/3")).unwrap()
}

fn lines(rx: &mpsc::Receiver<Got>) -> Vec<String> {
    rx.try_iter().map(|g| g.line).collect()
}

fn not_sent(s: &Sent) -> Vec<String> {
    s.not_sent().into_iter().map(|(t, _)| t).collect()
}

#[test]
fn a_report_goes_as_one_event_with_its_small_files_in_it() {
    let (dir, m) = made(&[("voice.m4a", b"voice!".to_vec())]);
    let (port, got) = server(vec![reply(200, r#"{"id":"x"}"#)]);
    let (pause, took) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    let ev = got.recv().unwrap();
    assert_eq!(ev.line, "POST /api/3/envelope/ HTTP/1.1");
    assert_eq!(
        ev.headers["x-sentry-auth"],
        format!(
            "Sentry sentry_version=7, sentry_key=pubkey, sentry_client=luch/{}",
            env!("CARGO_PKG_VERSION")
        )
    );
    assert_eq!(ev.headers["content-type"], "application/x-sentry-envelope");
    let (header, _) = unframe(&ev.body);
    let id = header["event_id"].as_str().unwrap().to_string();
    assert!(rules::is_report_id(&id));
    assert_ne!(id, REPORT, "each send is an event of its own");
    let e = the_event(&ev);
    assert_eq!(e["event_id"], id.as_str());
    assert_eq!(e["message"], "Problem report: HEVC stutters on Receiver 1");
    assert_eq!(e["release"], "luch-win@0.6.4");
    assert_eq!(e["tags"]["report"], REPORT);
    assert_eq!(e["tags"]["app"], "luch-win/0.6.4");
    assert!(e["tags"].get("uploads").is_none());
    assert_eq!(e["extra"]["file:voice.m4a"], "dm9pY2Uh");
    assert_eq!(e["extra"]["about.txt"], "Luch problem report\r\n");
    let listed: Vec<&str> = e["extra"]["attachments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        ["voice.m4a", "Luch-report-20260102-030405-7f3c0a1b.zip"]
    );
    assert_eq!(s.number, "LUCH-7F3C0A1B");
    assert_eq!(s.event_id, id);
    assert!(s.not_sent().is_empty());
    assert_eq!(s.words(), "Sent as LUCH-7F3C0A1B");
    assert!(took.lock().unwrap().is_empty());
    assert!(got.try_recv().is_err(), "nothing but the event");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_big_file_goes_to_luch_files_after_the_event() {
    let video: Vec<u8> = (0..400_000u32).map(|i| (i % 251) as u8).collect();
    let (dir, m) = made(&[("Мой экран.mp4", video.clone())]);
    let (port, got) = server(vec![reply(200, "{}"), reply(201, "{}")]);
    let (pause, _) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    let ev = got.recv().unwrap();
    assert!(ev.line.starts_with("POST "), "the event first");
    let e = the_event(&ev);
    let id = s.event_id.clone();
    let url = format!("http://127.0.0.1:{port}/luch-files/{id}/---------.mp4");
    assert_eq!(e["tags"]["uploads"], "1");
    assert_eq!(
        e["extra"]["uploads"],
        json!([{"name": "---------.mp4", "mime": "video/mp4", "bytes": 400_000, "title": "Мой экран.mp4",
                "url": url}])
    );
    let put = got.recv().unwrap();
    assert_eq!(
        put.line,
        format!("PUT /luch-files/{id}/---------.mp4 HTTP/1.1")
    );
    assert_eq!(put.headers["content-length"], "400000");
    assert!(put.body == video, "the file as it is");
    assert_eq!(s.files[0].way, Way::Upload);
    assert!(s.files[0].sent);
    assert_eq!(s.files[1].way, Way::Inline, "the zip is small");
    assert!(s.not_sent().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_upload_is_tried_again_after_503_429_and_a_dropped_connection() {
    let (dir, m) = made(&[("a.mp4", vec![7; 300_000])]);
    let after = |s: &str| vec![("Retry-After", s.to_string())];
    let (port, got) = server(vec![
        reply(200, "{}"),
        Do::Reply(503, r#"{"error":"busy"}"#.into(), after("3")),
        Do::Drop,
        reply(400, r#"{"error":"incomplete"}"#),
        Do::Reply(429, r#"{"error":"rate_limited"}"#.into(), after("600")),
        reply(201, "{}"),
    ]);
    let (pause, took) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    assert_eq!(*took.lock().unwrap(), [3, 4, 8, 60]);
    assert!(s.files[0].sent);
    assert_eq!(lines(&got).len(), 6);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_event_still_in_glitchtips_queue_is_waited_for() {
    let (dir, m) = made(&[("a.mp4", vec![7; 300_000])]);
    let (port, _got) = server(vec![
        reply(200, "{}"),
        reply(403, r#"{"error":"event_unknown"}"#),
        reply(201, "{}"),
    ]);
    let (pause, took) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    assert_eq!(*took.lock().unwrap(), [5]);
    assert!(s.not_sent().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// Over CHECK_OVER: asked about first.
const BIG: usize = 1_100_000;

#[test]
fn a_big_file_is_asked_about_first_and_one_already_there_is_not_sent_again() {
    let (dir, m) = made(&[("a.mp4", vec![7; BIG])]);
    let sha = sha256(&dir.join("a.mp4"));
    assert_eq!(sha.len(), 64);
    let (port, got) = server(vec![
        reply(200, "{}"),
        reply(409, &format!(r#"{{"error":"exists","sha256":"{sha}"}}"#)),
    ]);
    let (pause, took) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    assert!(s.files[0].sent);
    assert!(took.lock().unwrap().is_empty());
    let l = lines(&got);
    assert_eq!(
        l[1..],
        [format!(
            "OPTIONS /luch-files/{}/a.mp4?size={BIG} HTTP/1.1",
            s.event_id
        )],
        "no PUT"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_big_file_asked_about_while_the_event_is_queued_then_put() {
    let (dir, m) = made(&[("a.mp4", vec![7; BIG])]);
    let (port, got) = server(vec![
        reply(200, "{}"),
        reply(403, r#"{"error":"event_unknown"}"#),
        reply(204, ""),
        reply(201, "{}"),
    ]);
    let (pause, took) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    assert_eq!(*took.lock().unwrap(), [5]);
    assert!(s.files[0].sent);
    let id = &s.event_id;
    let l: Vec<String> = got.try_iter().map(|g| g.line).collect();
    assert_eq!(
        l[1..],
        [
            format!("OPTIONS /luch-files/{id}/a.mp4?size={BIG} HTTP/1.1"),
            format!("OPTIONS /luch-files/{id}/a.mp4?size={BIG} HTTP/1.1"),
            format!("PUT /luch-files/{id}/a.mp4 HTTP/1.1"),
        ]
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_older_luch_files_without_the_check_takes_the_put() {
    let (dir, m) = made(&[("a.mp4", vec![7; BIG]), ("b.mp4", vec![8; 300_000])]);
    let (port, got) = server(vec![
        reply(200, "{}"),
        reply(405, ""),
        reply(201, "{}"),
        reply(201, "{}"),
    ]);
    let (pause, took) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    assert!(took.lock().unwrap().is_empty());
    assert!(s.not_sent().is_empty());
    let l = lines(&got);
    assert!(
        l[1].starts_with("OPTIONS ") && l[2].starts_with("PUT "),
        "{l:?}"
    );
    assert!(
        l[3].starts_with("PUT "),
        "a file of 1 MiB or less is not asked about: {l:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_refused_file_fails_alone_and_the_report_is_still_sent() {
    let (dir, m) = made(&[("a.mp4", vec![7; 300_000]), ("b.bin", vec![8; 300_000])]);
    let (port, _got) = server(vec![
        reply(200, "{}"),
        reply(413, r#"{"error":"file_too_large"}"#),
        reply(415, r#"{"error":"type_not_allowed"}"#),
    ]);
    let (pause, took) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    assert!(took.lock().unwrap().is_empty());
    assert_eq!(s.number, "LUCH-7F3C0A1B");
    assert_eq!(not_sent(&s), ["a.mp4", "b.bin"]);
    assert_eq!(
        s.files[1].error.as_deref(),
        Some("the server refused it: type_not_allowed (HTTP 415)")
    );
    assert!(s.files[2].sent, "the zip, in the event");
    assert!(s
        .words()
        .contains("Not sent:\na.mp4: the server refused it: file_too_large (HTTP 413)"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_full_event_leaves_the_files_after_it_out() {
    let (dir, m) = made(&[
        ("a.mp4", vec![7; 300_000]),
        ("b.mp4", vec![8; 300_000]),
        ("c.mp4", vec![9; 300_000]),
    ]);
    let (port, got) = server(vec![
        reply(200, "{}"),
        reply(413, r#"{"error":"too_many_files"}"#),
    ]);
    let (pause, _) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    assert_eq!(not_sent(&s), ["a.mp4", "b.mp4", "c.mp4"]);
    assert!(s.files[1]
        .error
        .as_deref()
        .unwrap()
        .starts_with("not sent after a.mp4"));
    assert_eq!(lines(&got).len(), 2, "b and c were not tried");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_refused_event_sends_nothing() {
    let (dir, m) = made(&[("a.mp4", vec![7; 300_000])]);
    let (port, got) = server(vec![Do::Reply(
        429,
        "{}".into(),
        vec![("Retry-After", "120".into())],
    )]);
    let (pause, _) = pauses();
    let e = send(&Plain::default(), &dsn(port), &m, &pause).unwrap_err();
    assert_eq!(
        e,
        "the developers' server takes no more reports now, try again in 2 min"
    );
    assert_eq!(lines(&got).len(), 1, "no upload without the event");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_file_changed_or_gone_since_it_was_attached_is_not_sent() {
    let (dir, m) = made(&[("a.mp4", vec![7; 400_000]), ("b.txt", b"note".to_vec())]);
    std::fs::write(dir.join("a.mp4"), vec![7; 400_001]).unwrap();
    std::fs::remove_file(dir.join("b.txt")).unwrap();
    let (port, got) = server(vec![reply(200, "{}")]);
    let (pause, took) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    assert_eq!(not_sent(&s), ["a.mp4", "b.txt"]);
    assert!(s.files[0].error.as_deref().unwrap().contains("changed"));
    assert!(s.files[1]
        .error
        .as_deref()
        .unwrap()
        .starts_with("cannot read it"));
    assert!(s.files[2].sent, "the zip");
    assert_eq!(lines(&got).len(), 1, "no upload tried");
    assert!(took.lock().unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn only_plain_files_that_are_not_empty_are_attached() {
    let dir = std::env::temp_dir().join(format!("luch-win-attach-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.png"), b"png").unwrap();
    std::fs::write(dir.join("empty.txt"), b"").unwrap();
    let a = attach(&dir.join("a.png")).unwrap();
    assert_eq!((a.name.as_str(), a.bytes), ("a.png", 3));
    assert!(attach(&dir.join("empty.txt"))
        .unwrap_err()
        .contains("empty"));
    assert!(attach(&dir).unwrap_err().contains("not a file"));
    assert!(attach(&dir.join("none"))
        .unwrap_err()
        .contains("not a file"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_event_keeps_within_its_room() {
    let (dir, mut m) = made(&[]);
    m.texts = (0..30)
        .map(|i| (format!("receivers/{i}.txt"), "é".repeat(50_000)))
        .collect();
    let e = event(&m, "0123456789abcdef0123456789abcdef", 0, 0);
    assert!(e.to_string().len() < 800 * 1024);
    assert_eq!(
        e["extra"]["receivers/29.txt"], "",
        "nothing left for the last ones"
    );
    m.what = String::new();
    assert_eq!(event(&m, "x", 0, 0)["message"], "Problem report");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_zip_holds_its_texts_as_written() {
    let dir = std::env::temp_dir().join(format!("luch-win-zip-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("r.zip");
    let text = "line\r\n".repeat(5000);
    write_zip(
        &path,
        &[
            ("about.txt".into(), b"Luch".to_vec()),
            ("receivers/Ж log.txt".into(), text.clone().into_bytes()),
        ],
        1_767_323_045,
    )
    .unwrap();
    assert!(!dir.join("r.zip.part").exists());
    let b = std::fs::read(&path).unwrap();
    assert_eq!(&b[..4], b"PK\x03\x04");
    // The second entry read back by its local header: deflated, its CRC and sizes.
    let second = b
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == b"PK\x03\x04")
        .nth(1)
        .unwrap()
        .0;
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as usize;
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
    assert_eq!(u16_at(second + 8), 8, "deflate");
    let (csize, size, nlen) = (
        u32_at(second + 18),
        u32_at(second + 22),
        u16_at(second + 26),
    );
    assert_eq!(size, text.len());
    let name = std::str::from_utf8(&b[second + 30..second + 30 + nlen]).unwrap();
    assert_eq!(name, "receivers/Ж log.txt");
    let start = second + 30 + nlen;
    let mut out = String::new();
    flate2::read::DeflateDecoder::new(&b[start..start + csize])
        .read_to_string(&mut out)
        .unwrap();
    assert_eq!(out, text);
    let mut crc = flate2::Crc::new();
    crc.update(text.as_bytes());
    assert_eq!(u32_at(second + 14) as u32, crc.sum());
    // The end record: two entries.
    let end = b.len() - 22;
    assert_eq!(&b[end..end + 4], b"PK\x05\x06");
    assert_eq!(u16_at(end + 10), 2);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_report_made_is_a_zip_of_its_texts_with_names_replaced() {
    let dir = std::env::temp_dir().join(format!("luch-win-make-{}", uuid::Uuid::new_v4()));
    let mk = Maker {
        me: crate::logs::Me {
            id: "5d1e0f6a-0000-4000-8000-000000000001",
            name: "DENS-PC",
            user: "den",
            home: r"C:\Users\den",
            hide: true,
        },
        app: "luch-win/0.6.4".into(),
        system: crate::crash::System {
            os: "Windows".into(),
            version: "11 24H2".into(),
            kernel: "10.0.26100".into(),
            arch: "x86_64".into(),
        },
        stamp: "20260102-030405".into(),
        received: Some(
            "2026-01-02T03:04:05Z: start from a sender: video/avc 1920x1080\nno picture 5 s after the start: not_made; sound packets 250, \
             video datagrams 0, sender says fps 0\n"
                .into(),
        ),
    };
    let m = make(
        &dir,
        &mk,
        r"DENS-PC froze, see C:\Users\den\video.mp4",
        REPORT,
        Some("Living room TV"),
        &[],
        Vec::new(),
    )
    .unwrap();
    assert_eq!(m.zip_name, "Luch-report-20260102-030405-7f3c0a1b.zip");
    assert!(m.zip.exists());
    assert!(
        !m.what.contains("DENS-PC") && !m.what.contains("den\\"),
        "{}",
        m.what
    );
    let about = &m.texts[0];
    assert_eq!(about.0, "about.txt");
    assert!(about
        .1
        .starts_with("Luch problem report LUCH-7F3C0A1B\r\nluch-win/0.6.4\r\n"));
    assert!(about.1.contains("Joins a TV's report"));
    // What this PC's receiver said of its last session (PROTOCOL.md 4, "When sound comes and no picture").
    assert!(
        about.1.contains(
            "Last session received here:\r\n2026-01-02T03:04:05Z: start from a sender: video/avc 1920x1080\r\n\
             no picture 5 s after the start: not_made"
        ),
        "{}",
        about.1
    );
    assert!(
        !about.1.contains("Living room"),
        "the TV's name is not written"
    );
    assert_eq!(
        (m.os.as_str(), m.report.as_str()),
        ("Windows 11 24H2", REPORT)
    );
    let b = std::fs::read(&m.zip).unwrap();
    assert!(b.windows(9).any(|w| w == b"about.txt"));
    assert!(b.windows(17).any(|w| w == b"what happened.txt"));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn every_report_event_says_its_environment() {
    let (dir, m) = made(&[]);
    assert_eq!(
        event(&m, "0123", 1, 0)["environment"],
        crate::crash::ENVIRONMENT
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_service_without_the_question_is_not_asked_again_in_that_report() {
    for unknown in [405, 501] {
        let (dir, m) = made(&[("a.mp4", vec![7; BIG]), ("b.mp4", vec![8; BIG])]);
        let (port, got) = server(vec![
            reply(200, "{}"),
            reply(unknown, ""),
            reply(201, "{}"),
            reply(201, "{}"),
        ]);
        let (pause, _) = pauses();
        let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
        assert!(s.not_sent().is_empty());
        let l = lines(&got);
        assert!(
            l[1].starts_with("OPTIONS ") && l[2].starts_with("PUT "),
            "{l:?}"
        );
        assert!(
            l[3].starts_with("PUT /luch-files/") && l[3].contains("/b.mp4 "),
            "{unknown}: {l:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_big_files_put_after_503_is_sent_again_without_asking_and_any_2xx_lets_it_go() {
    let (dir, m) = made(&[("a.mp4", vec![7; BIG])]);
    let (port, got) = server(vec![
        reply(200, "{}"),
        reply(200, ""),
        Do::Reply(
            503,
            r#"{"error":"busy"}"#.into(),
            vec![("Retry-After", "1".into())],
        ),
        reply(201, "{}"),
    ]);
    let (pause, took) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    assert!(s.files[0].sent);
    assert_eq!(*took.lock().unwrap(), [1]);
    let l = lines(&got);
    assert!(
        l[1].starts_with("OPTIONS ") && l[2].starts_with("PUT ") && l[3].starts_with("PUT "),
        "{l:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// On Windows: the same exchanges through WinHTTP (the event, the question, a PUT retried after its Retry-After).
#[cfg(windows)]
#[test]
fn winhttp_sends_the_event_asks_and_puts() {
    let video: Vec<u8> = (0..BIG as u32).map(|i| (i % 251) as u8).collect();
    let (dir, m) = made(&[("a.mp4", video.clone())]);
    let (port, got) = server(vec![
        reply(200, "{}"),
        reply(204, ""),
        Do::Reply(
            503,
            r#"{"error":"busy"}"#.into(),
            vec![("Retry-After", "3".into())],
        ),
        reply(201, "{}"),
    ]);
    let (pause, took) = pauses();
    let s = send(&crate::win::http::Client, &dsn(port), &m, &pause).unwrap();
    assert!(s.files[0].sent, "{s:?}");
    assert_eq!(*took.lock().unwrap(), [3]);
    let all: Vec<Got> = got.try_iter().collect();
    assert_eq!(all[0].line, "POST /api/3/envelope/ HTTP/1.1");
    assert_eq!(the_event(&all[0])["tags"]["report"], REPORT);
    assert!(all[1].line.starts_with("OPTIONS ") && all[1].line.contains(&format!("?size={BIG} ")));
    assert!(all[3].line.starts_with("PUT ") && all[3].body == video);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_zips_central_directory_points_at_each_entry() {
    let dir = std::env::temp_dir().join(format!("luch-win-zipdir-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("r.zip");
    let names = ["about.txt", "receivers/Ж log.txt", "what happened.txt"];
    let entries: Vec<(String, Vec<u8>)> = names
        .iter()
        .map(|n| (n.to_string(), format!("text of {n}").into_bytes()))
        .collect();
    write_zip(&path, &entries, 1_767_323_045).unwrap();
    let b = std::fs::read(&path).unwrap();
    let u16_at = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]) as usize;
    let u32_at = |i: usize| u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
    let end = b.len() - 22;
    assert_eq!(&b[end..end + 4], b"PK\x05\x06");
    let (count, size, at) = (u16_at(end + 10), u32_at(end + 12), u32_at(end + 16));
    assert_eq!(count, names.len());
    assert_eq!(
        at + size,
        end,
        "the central directory ends where the end record starts"
    );
    let mut i = at;
    for name in names {
        assert_eq!(&b[i..i + 4], b"PK\x01\x02", "an entry at {i}");
        let (nlen, xlen, clen) = (u16_at(i + 28), u16_at(i + 30), u16_at(i + 32));
        assert_eq!(&b[i + 46..i + 46 + nlen], name.as_bytes());
        let local = u32_at(i + 42);
        assert_eq!(&b[local..local + 4], b"PK\x03\x04", "{name}'s local header");
        i += 46 + nlen + xlen + clen;
    }
    assert_eq!(i, end);
    // Python's zipfile reads it, when there is one. Windows' python3 without Python is the Store's stand-in, which
    // only says Python was not found and fails: no Python either.
    let python = std::process::Command::new("python3")
        .args(["-I", "-c", ""])
        .output()
        .is_ok_and(|o| o.status.success());
    if !python {
        let _ = std::fs::remove_dir_all(dir);
        return;
    }
    if let Ok(out) = std::process::Command::new("python3")
        // UTF-8 mode: Windows' Python writes its stdout in the ANSI code page otherwise (cp1252 has no Cyrillic),
        // and -I ignores PYTHONIOENCODING.
        .args([
            "-I",
            "-X",
            "utf8",
            "-c",
            "import sys,zipfile;z=zipfile.ZipFile(sys.argv[1]);assert z.testzip() is None;print('\\n'.join(z.namelist()))",
        ])
        .arg(&path)
        .output()
    {
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n").trim(), names.join("\n"));
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_servers_words_are_one_short_line() {
    let long = format!("bad\nline {}", "x".repeat(5000));
    let body = json!({"detail": long}).to_string();
    let e = event_answer(&Answer {
        status: 400,
        retry_after: None,
        body,
    })
    .unwrap_err();
    assert!(!e.contains('\n') && e.chars().count() < 300, "{e}");
    let (dir, m) = made(&[("a.mp4", vec![7; 300_000])]);
    let refusal = json!({"error": format!("odd\nerror{}", "y".repeat(5000))}).to_string();
    let (port, _got) = server(vec![reply(200, "{}"), reply(418, &refusal)]);
    let (pause, _) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    let why = s.files[0].error.clone().unwrap();
    assert!(!why.contains('\n') && why.chars().count() <= 200, "{why}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_file_that_cannot_be_attached_is_a_row_not_sent_and_the_report_goes() {
    let (dir, mut m) = made(&[("ok.txt", b"note".to_vec())]);
    std::fs::write(dir.join("empty.txt"), b"").unwrap();
    m.attached = attach_each(&[
        dir.join("empty.txt"),
        dir.join("ok.txt"),
        dir.join("gone.mp4"),
    ]);
    assert_eq!(m.attached.len(), 3, "every file is kept, with its problem");
    let (port, got) = server(vec![reply(200, "{}")]);
    let (pause, _) = pauses();
    let s = send(&Plain::default(), &dsn(port), &m, &pause).unwrap();
    assert_eq!(not_sent(&s), ["empty.txt", "gone.mp4"]);
    assert!(s.files[0].error.as_deref().unwrap().contains("is empty"));
    assert!(s.files[2].error.as_deref().unwrap().contains("not a file"));
    assert!(
        s.files[1].sent && s.files[3].sent,
        "the note and the zip, in the event"
    );
    assert_eq!(lines(&got).len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// On Windows: a redirect is an answer, never followed (a POST or PUT followed would become a GET, its 200 taken for
/// success, and the key sent elsewhere).
#[cfg(windows)]
#[test]
fn winhttp_takes_a_redirect_as_the_answer() {
    let (dir, m) = made(&[]);
    let (port, got) = server(vec![Do::Reply(
        307,
        String::new(),
        vec![("Location", "/elsewhere".into())],
    )]);
    let (pause, _) = pauses();
    let e = send(&crate::win::http::Client, &dsn(port), &m, &pause).unwrap_err();
    assert!(e.contains("HTTP 307"), "{e}");
    assert_eq!(got.try_iter().count(), 1, "not followed");
    let _ = std::fs::remove_dir_all(dir);
}

// ---------- the queue (queue.rs) ----------

/// A port nothing listens on: a send there fails as the network does.
fn closed_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The event id a kept report goes as, every try.
const EVENT: &str = "e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0";

fn report_id(n: u8) -> String {
    format!("{n:02x}{}", &REPORT[2..])
}

#[test]
fn only_the_network_or_a_busy_or_failing_server_is_tried_later() {
    let (dir, m) = made(&[]);
    let (pause, _) = pauses();
    let e = try_send(&Plain::default(), &dsn(closed_port()), &m, EVENT, 1, &pause).unwrap_err();
    assert!(e.later && e.why.starts_with("cannot reach"), "{e:?}");
    for (status, later) in [
        (429, true),
        (500, true),
        (503, true),
        (403, false),
        (413, false),
        (400, false),
    ] {
        let (port, _got) = server(vec![reply(status, "{}")]);
        let e = try_send(&Plain::default(), &dsn(port), &m, EVENT, 1, &pause).unwrap_err();
        assert_eq!(e.later, later, "{status}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_report_kept_goes_later_with_its_files_and_is_gone_once_delivered() {
    let (dir, m) = made(&[("voice.m4a", b"voice!".to_vec())]);
    let q = queue::dir_of(&dir);
    queue::keep(&q, &m, EVENT, 1000).unwrap();
    // The person's own file may change or go meanwhile: the copy goes.
    std::fs::remove_file(dir.join("voice.m4a")).unwrap();
    assert_eq!(queue::waiting(&q), 1);
    let (pause, _) = pauses();
    // Not before its pause is over.
    let (port, got) = server(vec![reply(200, r#"{"id":"x"}"#)]);
    assert!(queue::flush(&q, &Plain::default(), Some(&dsn(port)), 1059, &pause).is_empty());
    assert!(lines(&got).is_empty());
    let out = queue::flush(&q, &Plain::default(), Some(&dsn(port)), 1060, &pause);
    let ev = got.recv().unwrap();
    let body = String::from_utf8_lossy(&ev.body);
    assert!(body.contains("HEVC stutters on Receiver 1"), "{body}");
    assert!(body.contains("voice.m4a"), "{body}");
    match &out[..] {
        [queue::Outcome::Delivered(s)] => {
            assert_eq!(s.number, "LUCH-7F3C0A1B");
            assert!(not_sent(s).is_empty(), "{:?}", s.files);
        }
        o => panic!("{o:?}"),
    }
    assert_eq!(queue::waiting(&q), 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_report_the_network_still_cannot_take_waits_longer_each_time() {
    let (dir, m) = made(&[]);
    let q = queue::dir_of(&dir);
    queue::keep(&q, &m, EVENT, 1000).unwrap();
    let (pause, _) = pauses();
    let gone = dsn(closed_port());
    assert!(queue::flush(&q, &Plain::default(), Some(&gone), 1060, &pause).is_empty());
    assert_eq!(queue::waiting(&q), 1);
    // Next in 120 s, then 240 s.
    let (port, got) = server(vec![reply(503, "{}")]);
    assert!(queue::flush(&q, &Plain::default(), Some(&dsn(port)), 1179, &pause).is_empty());
    assert!(lines(&got).is_empty());
    assert!(queue::flush(&q, &Plain::default(), Some(&dsn(port)), 1180, &pause).is_empty());
    assert_eq!(lines(&got).len(), 1);
    let r: Value =
        serde_json::from_str(&std::fs::read_to_string(q.join(REPORT).join("report.json")).unwrap())
            .unwrap();
    assert_eq!(
        (r["tries"].as_u64(), r["next"].as_u64()),
        (Some(2), Some(1420))
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_refused_report_or_one_a_week_old_is_given_up() {
    let (dir, m) = made(&[]);
    let q = queue::dir_of(&dir);
    queue::keep(&q, &m, EVENT, 1000).unwrap();
    let (pause, _) = pauses();
    let (port, _got) = server(vec![reply(403, "{}")]);
    match &queue::flush(&q, &Plain::default(), Some(&dsn(port)), 2000, &pause)[..] {
        [queue::Outcome::GaveUp(n, why)] => {
            assert!(n == "LUCH-7F3C0A1B" && why.contains("403"), "{why}")
        }
        o => panic!("{o:?}"),
    }
    assert_eq!(queue::waiting(&q), 0);
    queue::keep(&q, &m, EVENT, 1000).unwrap();
    let (port, got) = server(vec![reply(200, "{}")]);
    let out = queue::flush(
        &q,
        &Plain::default(),
        Some(&dsn(port)),
        1000 + queue::GIVE_UP + 1,
        &pause,
    );
    assert!(matches!(&out[..], [queue::Outcome::GaveUp(..)]), "{out:?}");
    assert!(lines(&got).is_empty(), "nothing sent");
    assert_eq!(queue::waiting(&q), 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn at_most_ten_reports_wait_the_oldest_going_first() {
    let (dir, mut m) = made(&[]);
    let q = queue::dir_of(&dir);
    for n in 0..12u8 {
        m.report = report_id(n);
        queue::keep(&q, &m, EVENT, 1000 + u64::from(n)).unwrap();
    }
    assert_eq!(queue::waiting(&q), queue::MAX);
    assert!(!q.join(report_id(0)).exists() && !q.join(report_id(1)).exists());
    assert!(q.join(report_id(2)).exists() && q.join(report_id(11)).exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_file_past_what_a_kept_report_may_hold_is_said_not_kept() {
    let (dir, mut m) = made(&[("a.txt", b"note".to_vec())]);
    // That big without writing it: a sparse file, never copied.
    let big = dir.join("a.txt");
    std::fs::File::options()
        .write(true)
        .open(&big)
        .unwrap()
        .set_len(queue::MAX_BYTES + 1)
        .unwrap();
    m.attached[0] = attach(&big).unwrap();
    let q = queue::dir_of(&dir);
    queue::keep(&q, &m, EVENT, 1000).unwrap();
    let (port, _got) = server(vec![reply(200, "{}")]);
    let (pause, _) = pauses();
    match &queue::flush(&q, &Plain::default(), Some(&dsn(port)), 1060, &pause)[..] {
        [queue::Outcome::Delivered(s)] => assert_eq!(
            s.not_sent(),
            [("a.txt".to_string(), "too big to keep for later".to_string())]
        ),
        o => panic!("{o:?}"),
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn every_try_of_a_kept_report_is_the_same_event_of_when_it_was_reported() {
    let (dir, m) = made(&[]);
    let q = queue::dir_of(&dir);
    queue::keep(&q, &m, EVENT, 1000).unwrap();
    let (pause, _) = pauses();
    // The first try's answer is lost (a timeout after GlitchTip took it); the next is answered as a repeat is: 200.
    let (port, got) = server(vec![reply(503, "{}"), reply(200, "{}")]);
    queue::flush(&q, &Plain::default(), Some(&dsn(port)), 1060, &pause);
    let out = queue::flush(&q, &Plain::default(), Some(&dsn(port)), 1180, &pause);
    assert!(
        matches!(&out[..], [queue::Outcome::Delivered(s)] if s.event_id == EVENT),
        "{out:?}"
    );
    for g in got.try_iter() {
        let body = String::from_utf8_lossy(&g.body).into_owned();
        assert!(
            body.starts_with(&format!(r#"{{"event_id":"{EVENT}""#)),
            "{body}"
        );
        assert!(
            body.contains(r#""timestamp":1000"#),
            "when it was reported: {body}"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_keep_half_made_is_never_taken_for_a_report() {
    let (dir, m) = made(&[]);
    let q = queue::dir_of(&dir);
    let half = q.join(format!("{REPORT}.tmp"));
    std::fs::create_dir_all(half.join("files")).unwrap();
    assert_eq!(queue::waiting(&q), 0);
    let (port, got) = server(vec![reply(200, "{}")]);
    let (pause, _) = pauses();
    assert!(queue::flush(&q, &Plain::default(), Some(&dsn(port)), 5000, &pause).is_empty());
    assert!(lines(&got).is_empty());
    assert!(half.exists(), "a keep under way is left alone");
    queue::keep(&q, &m, EVENT, 1000).unwrap();
    assert!(!half.exists() && q.join(REPORT).join("report.json").exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_file_changed_since_it_was_attached_is_not_kept() {
    let (dir, m) = made(&[("a.mp4", vec![7; 1000])]);
    std::fs::write(dir.join("a.mp4"), vec![7; 1001]).unwrap();
    let q = queue::dir_of(&dir);
    queue::keep(&q, &m, EVENT, 1000).unwrap();
    assert!(!q.join(REPORT).join("files").join("0").exists());
    let (port, _got) = server(vec![reply(200, "{}")]);
    let (pause, _) = pauses();
    match &queue::flush(&q, &Plain::default(), Some(&dsn(port)), 1060, &pause)[..] {
        [queue::Outcome::Delivered(s)] => assert_eq!(
            s.not_sent(),
            [(
                "a.mp4".to_string(),
                "it changed after it was attached: attach it again".to_string()
            )]
        ),
        o => panic!("{o:?}"),
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn with_sending_turned_off_nothing_goes_but_a_week_old_report_is_still_given_up() {
    let (dir, mut m) = made(&[]);
    let q = queue::dir_of(&dir);
    queue::keep(&q, &m, EVENT, 1000).unwrap();
    m.report = report_id(1);
    queue::keep(&q, &m, EVENT, 1000 + queue::GIVE_UP).unwrap();
    let (pause, _) = pauses();
    let out = queue::flush(
        &q,
        &Plain::default(),
        None,
        1000 + queue::GIVE_UP + 1,
        &pause,
    );
    assert!(
        matches!(&out[..], [queue::Outcome::GaveUp(n, _)] if n == "LUCH-7F3C0A1B"),
        "{out:?}"
    );
    assert_eq!(queue::waiting(&q), 1);
    let _ = std::fs::remove_dir_all(dir);
}
