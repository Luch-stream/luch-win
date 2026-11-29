//! A panic in a real process reaches a stand-in for GlitchTip on loopback: sent at once when the process lives on,
//! kept when the server cannot be reached and sent on the next start. The test runs this binary again as the
//! program that panics (`child`), with its own config directory and DSN.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use luch_win::crash;
use serde_json::Value;

const CHILD: &str = "LUCH_CRASH_CHILD";

/// The program under test: what it does depends on `LUCH_CRASH_CHILD`; run by `cargo test` itself, nothing.
#[test]
fn child() {
    let Ok(mode) = std::env::var(CHILD) else {
        return;
    };
    crash::install("luch-test", "9.9.9");
    if mode != "start" {
        let message = match mode.as_str() {
            "panic" => "cannot reach 192.168.7.20 for alice in /home/alice/Videos",
            _ => "the second failure, kept for later",
        };
        let t = std::thread::Builder::new()
            .name("worker".into())
            .spawn(move || deep::down(message))
            .unwrap();
        assert!(t.join().is_err(), "the thread panicked");
    }
    crash::wait(Duration::from_secs(8));
}

mod deep {
    #[inline(never)]
    pub fn down(message: &str) {
        let v: Vec<u8> = Vec::new();
        if v.is_empty() {
            panic!("{message}");
        }
    }
}

struct Got {
    line: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

/// A loopback server answering every request 200, what it got on the channel.
fn fake_glitchtip() -> (u16, mpsc::Receiver<Got>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for mut c in l.incoming().flatten() {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let end = loop {
                let n = c.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break None;
                }
                buf.extend(&chunk[..n]);
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break Some(i);
                }
            };
            let Some(end) = end else { continue };
            let head = String::from_utf8_lossy(&buf[..end]).to_string();
            let mut lines = head.split("\r\n");
            let line = lines.next().unwrap_or("").to_string();
            let headers: HashMap<String, String> = lines
                .filter_map(|l| l.split_once(':'))
                .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
                .collect();
            let len: usize = headers
                .get("content-length")
                .and_then(|l| l.parse().ok())
                .unwrap_or(0);
            let mut body = buf[end + 4..].to_vec();
            while body.len() < len {
                let n = c.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                body.extend(&chunk[..n]);
            }
            let _ = c.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10\r\n\r\n{\"id\":\"x\"}",
            );
            let _ = tx.send(Got {
                line,
                headers,
                body,
            });
        }
    });
    (port, rx)
}

/// Runs the program under test with `mode`, a config directory of its own and a DSN to `port`.
fn run(mode: &str, dir: &Path, port: u16) {
    let home = dir.join("home").join("alice");
    std::fs::create_dir_all(&home).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(CHILD, mode)
        .env(
            "LUCH_REPORT_DSN",
            format!("http://testkey@127.0.0.1:{port}/5"),
        )
        .env("XDG_CONFIG_HOME", dir)
        .env("APPDATA", dir)
        .env("HOME", &home)
        .env("USER", "alice")
        .env("RUST_BACKTRACE", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{mode}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn config(dir: &Path) -> PathBuf {
    dir.join(if cfg!(windows) { "Luch" } else { "luch" })
}

/// The event of an envelope.
fn event_of(body: &[u8]) -> (Value, Value) {
    let text = String::from_utf8(body.to_vec()).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    let item: Value = serde_json::from_str(lines[1]).unwrap();
    assert_eq!(item["type"], "event");
    assert_eq!(item["length"], lines[2].len());
    (
        serde_json::from_str(lines[0]).unwrap(),
        serde_json::from_str(lines[2]).unwrap(),
    )
}

fn pending(dir: &Path) -> usize {
    std::fs::read_dir(config(dir).join("crashes"))
        .map(|d| {
            d.flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
                .count()
        })
        .unwrap_or(0)
}

#[test]
fn a_panic_reaches_the_server_at_once_or_on_the_next_start() {
    let dir = std::env::temp_dir().join(format!("luch-crash-it-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (port, got) = fake_glitchtip();

    // A thread panics, the program goes on: the event arrives now.
    run("panic", &dir, port);
    let g = got
        .recv_timeout(Duration::from_secs(10))
        .expect("the event");
    assert_eq!(g.line, "POST /api/5/envelope/ HTTP/1.1");
    assert_eq!(
        g.headers["x-sentry-auth"],
        "Sentry sentry_version=7, sentry_key=testkey, sentry_client=luch-test/9.9.9"
    );
    assert_eq!(g.headers["content-type"], "application/x-sentry-envelope");
    let (header, e) = event_of(&g.body);
    assert_eq!(header["event_id"], e["event_id"]);
    assert_eq!(e["level"], "fatal");
    assert_eq!(e["platform"], "native");
    assert_eq!(e["release"], "luch-test@9.9.9");
    let x = &e["exception"]["values"][0];
    assert_eq!(x["type"], "panic");
    assert_eq!(
        x["value"],
        "cannot reach <ip> for <user> in /home/<user>/Videos"
    );
    assert_eq!(e["tags"]["thread"], "worker");
    assert_eq!(e["tags"]["prog"], "luch-test");
    assert_eq!(e["tags"]["kind"], "panic");
    assert_eq!(e["tags"]["arch"], std::env::consts::ARCH);
    let frames = x["stacktrace"]["frames"].as_array().expect("a stack");
    let top = frames.last().unwrap();
    assert!(
        top["function"].as_str().unwrap().contains("deep::down"),
        "the innermost frame is where it panicked: {frames:?}"
    );
    assert_eq!(top["in_app"], true);
    let text = String::from_utf8_lossy(&g.body);
    assert!(
        !text.contains("alice") && !text.contains("192.168"),
        "{text}"
    );
    assert!(e["fingerprint"][0]
        .as_str()
        .unwrap()
        .starts_with("panic|panic|cannot reach <ip> for <user> in /home/<user>/Videos|"));
    assert_eq!(pending(&dir), 0, "sent: not kept");

    // No server: kept; the next start sends it.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let nobody = closed.local_addr().unwrap().port();
    drop(closed);
    run("later", &dir, nobody);
    assert_eq!(pending(&dir), 1, "kept for later");
    run("start", &dir, port);
    let g = got
        .recv_timeout(Duration::from_secs(10))
        .expect("the kept event");
    let (_, e) = event_of(&g.body);
    assert_eq!(
        e["exception"]["values"][0]["value"],
        "the second failure, kept for later"
    );
    assert_eq!(pending(&dir), 0);

    // The same panic again within the hour: not sent again.
    run("panic", &dir, port);
    assert!(got.recv_timeout(Duration::from_secs(2)).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}
