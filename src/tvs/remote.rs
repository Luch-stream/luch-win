//! A running `luch-win play` told what to do from another console (luchctl's `pause`, `seek`, `stop`, `volume` on a
//! row): the playing process answers on 127.0.0.1, its port and a token in a file of this user's (`dir`, one per
//! TV), so only this user's programs can tell it anything.

use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

/// What the playing process does with an ask: a `media_cmd` (`{"do":...}`) or a `volume` message.
pub type On = Arc<dyn Fn(Value) -> Result<Value, String> + Send + Sync>;

/// Where the plays' files are: `playing` in this user's Luch folder.
pub fn dir() -> Result<PathBuf, String> {
    crate::pair::config_dir()
        .map(|d| d.join("playing"))
        .map_err(|e| e.to_string())
}

/// The file of a TV's play: its id made a file name.
pub fn file_name(id: &str) -> String {
    let safe: String = id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{safe}.json")
}

/// Answering while it lives; its file goes when dropped.
pub struct Served {
    path: PathBuf,
    stop: Arc<AtomicBool>,
    port: u16,
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        self.stop.store(true, Ordering::Relaxed);
        // Wakes the listener so that it sees the stop.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
    }
}

/// Answers asks for the play of `id` (named `name`) in `dir` with `on`.
pub fn serve(dir: &Path, id: &str, name: &str, on: On) -> std::io::Result<Served> {
    std::fs::create_dir_all(dir)?;
    let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let port = l.local_addr()?.port();
    let token = crate::cast::token();
    let path = dir.join(file_name(id));
    let tmp = path.with_extension("part");
    std::fs::write(
        &tmp,
        json!({"id": id, "name": name, "port": port, "token": token, "pid": std::process::id()})
            .to_string(),
    )?;
    std::fs::rename(&tmp, &path)?;
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    std::thread::spawn(move || {
        for c in l.incoming() {
            if s.load(Ordering::Relaxed) {
                break;
            }
            let Ok(c) = c else { continue };
            let (on, token) = (on.clone(), token.clone());
            std::thread::spawn(move || {
                let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
                let mut line = String::new();
                if BufReader::new(&c).read_line(&mut line).is_err() {
                    return;
                }
                let answer = match serde_json::from_str::<Value>(&line) {
                    Ok(v) if v["token"].as_str() == Some(token.as_str()) => {
                        match on(v["ask"].clone()) {
                            Ok(r) => json!({"ok": r}),
                            Err(e) => json!({"error": e}),
                        }
                    }
                    _ => json!({"error": "not this play's token"}),
                };
                let _ = writeln!(&c, "{answer}");
            });
        }
    });
    Ok(Served { path, stop, port })
}

/// The plays in `dir`: each file's id, name, port and token.
fn plays(dir: &Path) -> Vec<Value> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
        .collect()
}

/// Tells the play on `tv` (its name without regard to case, or its id; None: the only one) `ask`; its answer.
pub fn tell(dir: &Path, tv: Option<&str>, ask: &Value) -> Result<Value, String> {
    let all = plays(dir);
    let names = || {
        all.iter()
            .filter_map(|p| p["name"].as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let chosen: Vec<&Value> = all
        .iter()
        .filter(|p| match tv {
            Some(t) => {
                p["id"] == t
                    || p["name"]
                        .as_str()
                        .is_some_and(|n| n.eq_ignore_ascii_case(t))
            }
            None => true,
        })
        .collect();
    let p = match chosen.as_slice() {
        [p] => *p,
        [] if all.is_empty() => return Err("nothing plays from `luch-win play` now".into()),
        [] => {
            return Err(format!(
                "nothing plays on {} now; playing: {}",
                tv.unwrap_or("?"),
                names()
            ))
        }
        _ => return Err(format!("which TV? playing: {}", names())),
    };
    let port = p["port"].as_u64().unwrap_or(0) as u16;
    let mut c = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .map_err(|e| format!("the play on {} does not answer: {e}", p["name"]))?;
    c.set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(|e| e.to_string())?;
    writeln!(c, "{}", json!({"token": p["token"], "ask": ask})).map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(&c)
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    let v: Value = serde_json::from_str(&line).map_err(|_| "no answer".to_string())?;
    match v["error"].as_str() {
        Some(e) => Err(e.to_string()),
        None => Ok(v["ok"].clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// What the playing side does with what it is told: here, written down.
    struct Heard(Mutex<Vec<serde_json::Value>>);

    #[test]
    fn a_play_is_told_by_its_tvs_name_through_a_file_of_this_user() {
        let dir = std::env::temp_dir().join(format!("luch-remote-{}", crate::cast::token()));
        let heard = Arc::new(Heard(Mutex::new(Vec::new())));
        let h = heard.clone();
        let on = Arc::new(move |v: serde_json::Value| {
            h.0.lock().unwrap().push(v.clone());
            if v["do"] == "state" {
                Ok(json!({"state": "playing", "pos": 12.0}))
            } else if v["do"] == "dance" {
                Err("no dancing".to_string())
            } else {
                Ok(json!({}))
            }
        });
        let served = serve(&dir, "dlna:1234", "Den", on).unwrap();
        // By its name (any case), its id, or alone.
        assert_eq!(
            tell(&dir, Some("den"), &json!({"do": "state"})).unwrap()["pos"],
            12.0
        );
        tell(&dir, Some("dlna:1234"), &json!({"do": "pause"})).unwrap();
        tell(&dir, None, &json!({"t": "volume", "level": 3})).unwrap();
        assert_eq!(
            tell(&dir, None, &json!({"do": "dance"})).unwrap_err(),
            "no dancing"
        );
        assert!(tell(&dir, Some("Kitchen"), &json!({"do": "pause"}))
            .unwrap_err()
            .contains("Den"));
        assert_eq!(heard.0.lock().unwrap().len(), 4);
        // A second play: one has to be named.
        let other = serve(&dir, "cast:9", "Hall", Arc::new(|_| Ok(json!({})))).unwrap();
        assert!(tell(&dir, None, &json!({"do": "pause"}))
            .unwrap_err()
            .contains("Hall"));
        drop(other);
        // A token not this file's is refused.
        let f: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.join(file_name("dlna:1234"))).unwrap())
                .unwrap();
        let mut c = std::net::TcpStream::connect(("127.0.0.1", f["port"].as_u64().unwrap() as u16))
            .unwrap();
        use std::io::{BufRead, Write};
        writeln!(c, "{}", json!({"token": "wrong", "ask": {"do": "pause"}})).unwrap();
        let mut line = String::new();
        std::io::BufReader::new(&c).read_line(&mut line).unwrap();
        assert!(line.contains("error"), "{line}");
        assert_eq!(heard.0.lock().unwrap().len(), 4);
        // Ended: its file goes, and nothing plays.
        drop(served);
        assert!(tell(&dir, None, &json!({"do": "pause"}))
            .unwrap_err()
            .contains("nothing"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
