//! Crash and error reports a receiver keeps and hands to a sender that asks (`"want": ["reports"]`, PROTOCOL.md 6),
//! as luchd's reports.rs keeps them: one JSON file per report in %APPDATA%\Luch\reports, `reports_taken` answered
//! once it is kept, and a text file of it with a ready-to-file issue link. Nothing is sent anywhere without the
//! person. A receiver hands reports only to a sender it lets in, so they are asked only of paired TVs (over TLS):
//! a plain connection would ask Allow on the TV for nothing it shows.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{json, Value};

/// Where receiver reports are filed: the receiver's repository.
pub const ISSUES: &str = "https://altlinux.space/Luch/luch-android/issues/new";
/// A browser takes long URLs, but not endlessly: the stack is cut to keep the link under this.
const MAX_URL: usize = 7000;
/// How long a receiver has to say its reports after the welcome.
const WAIT: Duration = Duration::from_secs(3);

/// A report id is the receiver's UUID; anything else (a path, "..") is refused before it names a file.
pub fn valid_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

/// Keeps the reports of a `{"t":"reports","items":[...]}` message in `dir`; returns the ids to answer `reports_taken`
/// with (every valid one, also those kept before) and how many were new.
pub fn store(dir: &Path, receiver: &str, items: &[Value]) -> (Vec<String>, usize) {
    let (mut ids, mut new) = (Vec::new(), 0);
    if std::fs::create_dir_all(dir).is_err() {
        return (ids, new);
    }
    for item in items {
        let Some(id) = item["id"].as_str().filter(|id| valid_id(id)) else {
            continue;
        };
        let path = dir.join(format!("{id}.json"));
        if !path.exists() {
            let mut r = item.clone();
            r["receiver_model"] = json!(receiver);
            if std::fs::write(&path, r.to_string()).is_err() {
                continue; // not kept: let the receiver offer it again
            }
            new += 1;
        }
        ids.push(id.to_string());
    }
    (ids, new)
}

/// Kept reports, newest first.
pub fn list(dir: &Path) -> Vec<Value> {
    let mut out: Vec<Value> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str(&s).ok())
        .collect();
    out.sort_by_key(|r: &Value| {
        std::cmp::Reverse(r["last_time"].as_i64().or(r["time"].as_i64()).unwrap_or(0))
    });
    out
}

/// One line for a menu and a notification.
pub fn summary(r: &Value) -> String {
    let kind = if r["kind"] == "crash" {
        "crashed"
    } else {
        "error"
    };
    let count = r["count"].as_i64().unwrap_or(1);
    format!(
        "{} {kind}: {}{} (Luch {}, Android {})",
        r["receiver_model"]
            .as_str()
            .or(r["device"].as_str())
            .unwrap_or("receiver"),
        r["what"].as_str().unwrap_or("?"),
        if count > 1 {
            format!(", {count} times")
        } else {
            String::new()
        },
        r["app"].as_str().unwrap_or("?"),
        r["android"].as_str().unwrap_or("?"),
    )
}

/// The issue to file, with the report in its body. The report holds no addresses or names (the receiver scrubs
/// them), and the person sees everything before sending.
pub fn issue_url(r: &Value) -> String {
    let title = format!(
        "{}: {}",
        if r["kind"] == "crash" {
            "Crash"
        } else {
            "Error"
        },
        r["what"].as_str().unwrap_or("?")
    );
    let head = format!(
        "Reported by the receiver, filed from luch-win.\n\n\
         - Luch: {}\n- Android: {} (SDK {})\n- Device: {} ({})\n- Times: {}\n- Thread: {}\n- Session: `{}`\n\n",
        r["app"].as_str().unwrap_or("?"),
        r["android"].as_str().unwrap_or("?"),
        r["sdk"],
        r["device"].as_str().unwrap_or("?"),
        r["hardware"].as_str().unwrap_or("?"),
        r["count"],
        r["thread"].as_str().unwrap_or("?"),
        r["details"],
    );
    let mut stack = r["stack"].as_str().unwrap_or("").to_string();
    loop {
        let body = format!("{head}```\n{stack}\n```\n");
        let url = format!("{ISSUES}?title={}&body={}", encode(&title), encode(&body));
        if url.len() <= MAX_URL || stack.is_empty() {
            return url;
        }
        // Keep the top of the stack: the exception and the frames nearest to it.
        let keep = stack.len() * 3 / 4;
        let cut = stack
            .char_indices()
            .map(|(i, _)| i)
            .take_while(|i| *i <= keep)
            .last()
            .unwrap_or(0);
        stack.truncate(cut);
        stack.push('…');
    }
}

/// Percent-encoding for a URL query value.
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The report as a person reads it (CRLF: Notepad opens it).
pub fn text(r: &Value) -> String {
    let when = |k: &str| r[k].as_i64().map(|ms| format!("{} UTC", utc(ms / 1000)));
    let mut t = format!("{}\n\n", summary(r));
    for (k, v) in [
        ("Kind", r["kind"].as_str().map(String::from)),
        ("First", when("time")),
        ("Last", when("last_time")),
        ("Times", r["count"].as_i64().map(|n| n.to_string())),
        ("Thread", r["thread"].as_str().map(String::from)),
        ("Device", r["device"].as_str().map(String::from)),
        ("Hardware", r["hardware"].as_str().map(String::from)),
        ("Luch", r["app"].as_str().map(String::from)),
        ("Android", r["android"].as_str().map(String::from)),
        ("Signature", r["signature"].as_str().map(String::from)),
        (
            "Session",
            (!r["details"].is_null()).then(|| r["details"].to_string()),
        ),
        ("Id", r["id"].as_str().map(String::from)),
    ] {
        if let Some(v) = v {
            t += &format!("{k}: {v}\n");
        }
    }
    if let Some(s) = r["stack"].as_str() {
        t += &format!("\n{s}\n");
    }
    t += &format!(
        "\nTo report it (nothing is sent by itself; the report holds no addresses or names):\n{}\n",
        issue_url(r)
    );
    t.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// Seconds since 1970 as `YYYY-MM-DD HH:MM` (UTC), without a time library.
fn utc(secs: i64) -> String {
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's days-to-civil
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rest / 3600,
        rest % 3600 / 60
    )
}

/// Writes the text of report `id` next to its JSON; its path.
pub fn write_text(dir: &Path, r: &Value) -> io::Result<PathBuf> {
    let id = r["id"]
        .as_str()
        .filter(|id| valid_id(id))
        .ok_or_else(|| io::Error::other("a report without an id"))?;
    let path = dir.join(format!("{id}.txt"));
    std::fs::write(&path, text(r))?;
    Ok(path)
}

/// Asks one receiver for its reports (a connection wanting nothing but them: nothing shows on the TV), keeps them in
/// `dir`, says which it has; how many were new. Only for a receiver paired with: `connect` without pairing.
pub fn fetch(
    dir: &Path,
    target: &crate::control::Target,
    me: (&str, &str),
    ui: &mut dyn crate::control::PairUi,
) -> Result<usize, String> {
    let mut ch =
        crate::control::Channel::connect(target, None, me.0, me.1, &["reports"], false, ui)
            .map_err(|e| e.to_string())?;
    let model = ch.welcome["model"]
        .as_str()
        .or(ch.welcome["name"].as_str())
        .unwrap_or("receiver")
        .to_string();
    let until = std::time::Instant::now() + WAIT;
    let mut new = 0;
    loop {
        let left = until.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            break;
        }
        match ch.recv(left) {
            Ok(Some(v)) if v["t"] == "reports" => {
                let items = v["items"].as_array().cloned().unwrap_or_default();
                let (ids, n) = store(dir, &model, &items);
                new += n;
                if !ids.is_empty() {
                    let _ = ch.send(&json!({"t": "reports_taken", "ids": ids}));
                }
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(e) if e.kind() == io::ErrorKind::TimedOut => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    let _ = ch.send(&json!({"t": "bye"}));
    Ok(new)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0b6f1c2a-0000-4000-8000-000000000001";

    fn report() -> Value {
        json!({"id": ID, "kind": "crash", "time": 1_795_910_000_000i64, "count": 2,
            "what": "java.lang.IllegalStateException: codec", "thread": "luch-video", "stack": "at a.b(C.java:1)",
            "details": {"codec": "video/hevc"}, "app": "0.2", "android": "14", "sdk": 34, "device": "Google Pixel"})
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("luch-reports-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn kept_once_and_listed() {
        let d = dir("keep");
        let bad = json!({"id": "../../etc/passwd"});
        assert_eq!(
            store(&d, "Pixel", &[report(), bad.clone()]),
            (vec![ID.to_string()], 1)
        );
        assert_eq!(
            store(&d, "Pixel", &[report()]),
            (vec![ID.to_string()], 0),
            "taken again, not new"
        );
        let all = list(&d);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0]["receiver_model"], "Pixel");
        assert!(summary(&all[0]).starts_with("Pixel crashed: java.lang.IllegalStateException"));
        assert!(summary(&all[0]).contains("2 times"));
        let t = write_text(&d, &all[0]).unwrap();
        let text = std::fs::read_to_string(t).unwrap();
        assert!(text.contains("First: 2026-11-28 "), "{text}");
        assert!(text.contains("\r\nat a.b(C.java:1)\r\n"));
        assert!(text.contains(ISSUES));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_issue_link_stays_short() {
        let mut r = report();
        r["stack"] = json!("at x.y(Z.java:1)\n".repeat(2000));
        let url = issue_url(&r);
        assert!(url.len() <= MAX_URL, "{}", url.len());
        assert!(url.starts_with(ISSUES));
        assert!(url.contains("title=Crash%3A%20java.lang.IllegalStateException"));
        assert_eq!(encode("a b/ü"), "a%20b%2F%C3%BC");
    }

    #[test]
    fn dates() {
        assert_eq!(utc(0), "1970-01-01 00:00");
        assert_eq!(utc(1_795_910_000), "2026-11-28 23:53");
        assert_eq!(utc(951_782_400), "2000-02-29 00:00");
    }

    struct Nobody;
    impl crate::control::PairUi for Nobody {
        fn asking_on_tv(&mut self, _: &str) {}
        fn code(&mut self, _: &str) -> Option<String> {
            None
        }
    }

    #[test]
    fn fetched_kept_and_taken() {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let to = match l.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            _ => unreachable!(),
        };
        let tv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut rd = BufReader::new(s.try_clone().unwrap());
            let mut wr = s;
            let (mut got, mut line) = (Vec::new(), String::new());
            while rd.read_line(&mut line).unwrap_or(0) > 0 {
                let v: Value = serde_json::from_str(&line).unwrap();
                line.clear();
                if v["t"] == "hello" {
                    for m in [
                        json!({"t": "welcome", "v": 0, "id": "tv", "name": "Den", "model": "Google Pixel"}),
                        json!({"t": "reports", "items": [report()]}),
                    ] {
                        wr.write_all(luch_proto::control::line(&m).as_bytes())
                            .unwrap();
                    }
                }
                let bye = v["t"] == "bye";
                got.push(v);
                if bye {
                    break;
                }
            }
            got
        });
        let d = dir("fetch");
        let t = crate::control::Target {
            to,
            tls_port: 0,
            id: "tv".into(),
            name: "Den".into(),
        };
        assert_eq!(fetch(&d, &t, ("pc", "PC"), &mut Nobody).unwrap(), 1);
        let got = tv.join().unwrap();
        assert_eq!(got[0]["want"], json!(["reports"]));
        assert_eq!(got[1], json!({"t": "reports_taken", "ids": [ID]}));
        assert_eq!(list(&d)[0]["receiver_model"], "Google Pixel");
        let _ = std::fs::remove_dir_all(&d);
    }
}
