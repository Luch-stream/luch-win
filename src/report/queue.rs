//! Reports the developers' server did not take because of the network or because it was busy or failing
//! (`NotTaken::later`), kept in %APPDATA%\Luch\reports\queue to go by themselves: one folder per report with what
//! its event needs (report.json) and copies of its files, since the person's own may change or go. The tray sends
//! them again at its start and every few minutes (`flush`), each after a growing pause; one that is delivered is
//! said in a notification, one refused or older than a week is given up. At most `MAX` reports wait, the oldest
//! going first, each with at most `MAX_BYTES` of files.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use super::{attach, number, still, try_send, Attached, Http, Made, Sent};
use crate::crash::Dsn;

/// Reports waiting at most.
pub const MAX: usize = 10;
/// The person's files kept with one report at most; a file past it does not go (said in the report).
pub const MAX_BYTES: u64 = 200 * 1024 * 1024;
/// A report waiting longer is given up.
pub const GIVE_UP: u64 = 7 * 86_400;
/// The pause before the first retry, doubled after each, up to `LONGEST`.
const FIRST: u64 = 60;
const LONGEST: u64 = 6 * 3600;

/// What came of a waiting report.
#[derive(Debug)]
pub enum Outcome {
    Delivered(Sent),
    /// Refused, or waited too long: its number and why.
    GaveUp(String, String),
}

/// The folder in `reports` (%APPDATA%\Luch\reports) where they wait.
pub fn dir_of(reports: &Path) -> PathBuf {
    reports.join("queue")
}

/// The pause after `tries` failed tries.
fn pause_after(tries: u64) -> u64 {
    (FIRST << tries.min(16)).min(LONGEST)
}

/// Keeps `m` in `queue` to go later as event `event_id` (first in `FIRST` seconds; `now`: when the person reported
/// it); the oldest beyond `MAX` go. The folder is made as `<id>.tmp` and named `<id>` once whole, so a flush never
/// sees one half written.
pub fn keep(queue: &Path, m: &Made, event_id: &str, now: u64) -> io::Result<()> {
    if !super::rules::is_report_id(&m.report) {
        return Err(io::Error::other("not a report id"));
    }
    let tmp = queue.join(format!("{}.tmp", m.report));
    let _ = std::fs::remove_dir_all(&tmp);
    let files = tmp.join("files");
    std::fs::create_dir_all(&files)?;
    std::fs::copy(&m.zip, tmp.join("report.zip"))?;
    let mut rows = Vec::new();
    let mut total = 0u64;
    for (i, a) in m.attached.iter().enumerate() {
        // Changed or gone since it was attached: said as send says it.
        let problem = match still(a) {
            Err(why) => Some(why),
            Ok(bytes) if total + bytes > MAX_BYTES => Some("too big to keep for later".to_string()),
            Ok(_) => match std::fs::copy(&a.path, files.join(i.to_string())) {
                Ok(n) if total + n <= MAX_BYTES => {
                    total += n;
                    None
                }
                Ok(_) => {
                    let _ = std::fs::remove_file(files.join(i.to_string()));
                    Some("too big to keep for later".to_string())
                }
                Err(e) => Some(format!("cannot read it: {e}")),
            },
        };
        rows.push(json!({"name": a.name, "problem": problem}));
    }
    let r = json!({
        "event_id": event_id,
        "what": m.what,
        "texts": m.texts,
        "app": m.app,
        "os": m.os,
        "kernel": m.kernel,
        "arch": m.arch,
        "models": m.models,
        "zip_name": m.zip_name,
        "files": rows,
        "first": now,
        "next": now + FIRST,
        "tries": 0,
    });
    write(&tmp, &r)?;
    let d = queue.join(&m.report);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::rename(&tmp, &d)?;
    let mut all = list(queue);
    while all.len() > MAX {
        let (old, _) = all.remove(0);
        let _ = std::fs::remove_dir_all(old);
    }
    Ok(())
}

/// report.json, written whole under another name, synced and renamed.
fn write(d: &Path, r: &Value) -> io::Result<()> {
    use std::io::Write;
    let tmp = d.join("report.json.tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(r.to_string().as_bytes())?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(tmp, d.join("report.json"))
}

/// The reports waiting, oldest first: each whole folder (named as a report id) and its report.json.
fn list(queue: &Path) -> Vec<(PathBuf, Value)> {
    let mut all: Vec<(PathBuf, Value)> = std::fs::read_dir(queue)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| super::rules::is_report_id(&e.file_name().to_string_lossy()))
        .map(|e| {
            let d = e.path();
            let r = std::fs::read_to_string(d.join("report.json"))
                .ok()
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(Value::Null);
            (d, r)
        })
        .collect();
    all.sort_by_key(|(_, r)| r["first"].as_u64().unwrap_or(0));
    all
}

/// A `<id>.tmp` older than this is one a process left when it ended mid-keep.
const LEFT_TMP: Duration = Duration::from_secs(3600);

/// Folders a keep left half made, an hour on.
fn tidy(queue: &Path) {
    for e in std::fs::read_dir(queue).into_iter().flatten().flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > LEFT_TMP);
        if old && e.file_name().to_string_lossy().ends_with(".tmp") {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// How many reports wait.
pub fn waiting(queue: &Path) -> usize {
    list(queue).len()
}

/// The report kept in `d` as `send` takes it.
fn made(d: &Path, r: &Value) -> Option<Made> {
    let report = d.file_name()?.to_string_lossy().into_owned();
    let strings = |k: &str| -> Vec<String> {
        r[k].as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(String::from))
            .collect()
    };
    let s = |k: &str| r[k].as_str().unwrap_or("").to_string();
    let texts = r["texts"]
        .as_array()?
        .iter()
        .filter_map(|t| Some((t[0].as_str()?.to_string(), t[1].as_str()?.to_string())))
        .collect();
    let attached = r["files"]
        .as_array()?
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let name = f["name"].as_str().unwrap_or("file").to_string();
            let path = d.join("files").join(i.to_string());
            let problem = f["problem"].as_str().map(String::from);
            match problem.map_or_else(|| attach(&path), Err) {
                Ok(a) => Attached { name, ..a },
                Err(why) => Attached {
                    path,
                    name,
                    bytes: 0,
                    mtime: None,
                    problem: Some(why),
                },
            }
        })
        .collect();
    Some(Made {
        what: s("what"),
        texts,
        app: s("app"),
        os: s("os"),
        kernel: s("kernel"),
        arch: s("arch"),
        models: strings("models"),
        report,
        zip: d.join("report.zip"),
        zip_name: s("zip_name"),
        attached,
    })
}

/// One flush at a time: the tray's start and its timer may meet.
static FLUSHING: Mutex<()> = Mutex::new(());

/// Sends the reports whose pause is over; returns what came of those that are done with (delivered or given up).
/// One the server still cannot take waits again, for longer. Without a DSN (sending turned off) none is sent, but
/// those a week old are still given up.
pub fn flush(
    queue: &Path,
    http: &dyn Http,
    dsn: Option<&Dsn>,
    now: u64,
    pause: &dyn Fn(u64),
) -> Vec<Outcome> {
    let Ok(_one) = FLUSHING.lock() else {
        return Vec::new();
    };
    tidy(queue);
    let mut out = Vec::new();
    for (d, mut r) in list(queue) {
        let first = r["first"].as_u64().unwrap_or(0);
        let made = made(&d, &r);
        let id = r["event_id"].as_str().unwrap_or("").to_string();
        let (Some(m), true) = (made, super::rules::is_report_id(&id)) else {
            let _ = std::fs::remove_dir_all(&d); // whole but not readable: not ours, or from another version
            continue;
        };
        if now.saturating_sub(first) > GIVE_UP {
            let _ = std::fs::remove_dir_all(&d);
            out.push(Outcome::GaveUp(
                number(&m.report),
                "it could not be sent for a week".into(),
            ));
            continue;
        }
        let Some(dsn) = dsn else { continue };
        if now < r["next"].as_u64().unwrap_or(0) {
            continue;
        }
        match try_send(http, dsn, &m, &id, first, pause) {
            Ok(sent) => {
                let _ = std::fs::remove_dir_all(&d);
                out.push(Outcome::Delivered(sent));
            }
            Err(e) if e.later => {
                let tries = r["tries"].as_u64().unwrap_or(0) + 1;
                r["tries"] = json!(tries);
                r["next"] = json!(now + pause_after(tries));
                eprintln!("[luch] report {} still waits: {}", number(&m.report), e.why);
                let _ = write(&d, &r);
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&d);
                out.push(Outcome::GaveUp(number(&m.report), e.why));
            }
        }
    }
    out
}
