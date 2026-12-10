//! Present on a TV (present/mod.rs): the PDF (PROTOCOL.md 4g) or the photos (4a) shown there as slides, served from
//! this PC, and the presenter view in the browser here, which turns the slides and sends the pointer, the ink and a
//! black screen (4h). Until the TV ends it (Back), or `stop`.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use super::{host_name, open_path, pdf::Pdf, sender_id};
use crate::cast::{self, FileServer, Step};
use crate::control::{Channel, PairUi, Target};
use crate::present::{self, Show};

/// Shows `files` on `target` with the presenter view open here.
pub fn run(
    target: &Target,
    from: Option<Ipv4Addr>,
    files: &[PathBuf],
    ui: &mut dyn PairUi,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    for f in files {
        if !f.is_file() {
            return Err(format!("{}: not a file", f.display()));
        }
    }
    let pdf_path = files
        .iter()
        .find(|f| cast::mime(f) == "application/pdf")
        .cloned();
    let photos: Vec<PathBuf> = files
        .iter()
        .filter(|f| cast::mime(f).starts_with("image/"))
        .cloned()
        .collect();
    if pdf_path.is_none() && photos.is_empty() {
        return Err("Present shows a PDF or photos".into());
    }
    // The pages are drawn here too, for the view: the PDF opened before the TV is asked anything.
    let pdf = pdf_path
        .as_deref()
        .map(Pdf::open)
        .transpose()?
        .map(Arc::new);
    let (id, host) = (sender_id(), host_name());
    let mut ch = Channel::connect(
        target,
        from,
        &id,
        &host,
        &["doc", "photo", "ink"],
        crate::control::Unpaired::Pair,
        ui,
    )
    .map_err(|e| format!("{}: {e}", target.to))?;
    let tv = ch.welcome["name"]
        .as_str()
        .unwrap_or(&target.name)
        .to_string();
    let ink = ch.welcome["modes"]
        .as_array()
        .is_some_and(|m| m.iter().any(|x| x == "ink"));
    let me = ch.local_ip().map_err(|e| e.to_string())?;
    let server = FileServer::start(me, *target.to.ip()).map_err(|e| format!("file server: {e}"))?;
    let only: Vec<PathBuf> = match &pdf_path {
        Some(p) => vec![p.clone()],
        None => photos.clone(),
    };
    let msg = cast::message(&only, |p, m| server.share(p, m))?;
    let photo_count = msg["items"].as_array().map_or(0, |i| i.len()) as u64;
    // A TV that holds the show for its person to open Luch: the note until it opens late; Stop here ends the wait.
    let mut held = false;
    cast::shown_until(
        &mut ch,
        &msg,
        &mut |s| match s {
            Step::WaitingForAllow => ui.asking_on_tv(&tv),
            Step::NotShown(_) => {
                held = true;
                ui.not_shown(&tv)
            }
            Step::Showing(_) if held => ui.shown_late(&tv),
            Step::Showing(_) => ui.answered(&tv),
        },
        &stop,
    )?;
    let (name, pages, notes) = match (&pdf, &pdf_path) {
        (Some(d), Some(p)) => (file_name(p), d.pages(), present::notes_of(p)),
        _ => (
            photos.first().map(|p| file_name(p)).unwrap_or_default(),
            photo_count,
            Vec::new(),
        ),
    };
    let writer = ch.writer();
    let slide: present::Slide = match pdf {
        Some(d) => Box::new(move |n, w| d.png(n, w).map(|b| (b, "image/png"))),
        None => Box::new(move |n, _| {
            let p = photos.get(n as usize)?;
            Some((std::fs::read(p).ok()?, cast::mime(p)))
        }),
    };
    let show = Arc::new(Show::new(
        name,
        tv.clone(),
        pages,
        notes,
        ink,
        pdf_path.is_none(),
        Box::new(move |v: &Value| {
            let _ = writer.write_line(v);
        }),
        slide,
    ));
    let view = present::serve(show.clone()).map_err(|e| format!("presenter view: {e}"))?;
    eprintln!(
        "[luch-win] presenting on {tv}: {} ({pages} slides)",
        view.url
    );
    open_path(Path::new(&view.url));
    loop {
        match ch.recv(Duration::from_millis(500)) {
            Ok(Some(v)) => {
                if !show.heard(&v) {
                    break;
                }
            }
            Ok(None) => {
                show.end();
                break;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if stop.load(Ordering::Relaxed) {
                    let _ = ch.send(&serde_json::json!({"t": "stop"}));
                    show.end();
                    break;
                }
            }
            Err(e) => {
                show.end();
                return Err(e.to_string());
            }
        }
    }
    // A moment for the view to hear the end.
    std::thread::sleep(Duration::from_millis(300));
    drop(view);
    // Stopped from another device (PROTOCOL.md 4o): the person is told who, as after a cast.
    show.result()
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}
