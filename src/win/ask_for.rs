//! `luch-win ask [NAME]`: another device asked for its screen from a console (ask_for.rs; the tray's half is
//! tray.rs's).

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::AtomicBool;

use crate::ask_for::{self, State};
use crate::lang::Lang;
use crate::pair;

pub fn command(who: Option<&str>) -> Result<(), String> {
    let dir = pair::config_dir().map_err(|e| e.to_string())?;
    let list = super::sys::find_senders();
    let Some(who) = who else {
        if list.is_empty() {
            eprintln!("no devices to ask found");
        }
        for f in &list {
            let can = if pair::sender_fp(&dir, &f.id).is_some() {
                "can be asked"
            } else {
                "show something from that device here once first"
            };
            println!("{}\t{can}", f.name);
        }
        return Ok(());
    };
    let device = ask_for::pick(&list, who)?;
    let not_paired = State::No {
        reason: "not_paired".into(),
        retry_s: None,
        detail: String::new(),
    };
    if pair::sender_fp(&dir, &device.id).is_none() {
        return Err(not_paired.words(&device.name, Lang::En));
    }
    super::sys::dpi_aware();
    // The receiver must listen before the request goes out: the tray's or a `receive`'s when one runs, else one here.
    let (id, name) = (super::receive::receiver_id(), super::host_name());
    let here = SocketAddr::from((Ipv4Addr::LOCALHOST, luch_proto::CONTROL_PORT));
    let runs = crate::find::probe(here, (&super::sender_id(), &name)).is_some_and(|f| f.id == id);
    let own = if runs {
        None
    } else {
        Some(super::receive::start(
            &super::receive::Options {
                announce: true,
                ..Default::default()
            },
            Box::new(|who, what| eprintln!("[luch-win] {who}: {what}")),
        )?)
    };
    let came = || match &own {
        Some(r) => r.receiver.shows(&device.id),
        None => crate::receiver::session_on(&dir),
    };
    let mut last = State::Connecting;
    // Ctrl-C ends the process, and with it the request.
    let stop = AtomicBool::new(false);
    ask_for::ask(&dir, device, (&id, &name), &came, &stop, &mut |s| {
        if let State::Failed(e) = &s {
            eprintln!("{e}");
        }
        if !s.last() {
            eprintln!("{}", s.words(&device.name, Lang::En));
        }
        last = s;
    });
    let words = last.words(&device.name, Lang::En);
    if last != State::Shown {
        if let Some(r) = own {
            r.stop();
        }
        return Err(words);
    }
    println!("{words}");
    if own.is_some() {
        eprintln!("[luch-win] receiving; Ctrl-C ends it");
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }
    Ok(())
}
