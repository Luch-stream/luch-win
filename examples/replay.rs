//! A sender without a screen: plays a recorded stream (dumprecv's OUT and OUT.idx) to a receiver at 60 frames a
//! second, over and over, for checking a receiver's decoder and timing its decode with the same pictures for each
//! codec. It pairs the first time (the code the receiver shows is typed here) and keeps its identity in APPDATA.
//!
//!     cargo run --example replay -- IP[:PORT] FILE avc|hevc|av1 [SECONDS] [WxH]

use std::io::BufRead;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

use luch_win::codec::Codec;
use luch_win::control::{Channel, PairUi, Target};
use luch_win::tx::{open_udp, Tx};

struct Console;

impl PairUi for Console {
    fn asking_on_tv(&mut self, tv: &str) {
        eprintln!("[replay] {tv} asks its person");
    }
    fn code(&mut self, tv: &str, _: &dyn Fn() -> bool) -> Option<String> {
        eprintln!("[replay] {tv} shows a code: type it and Enter");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).ok()?;
        Some(line)
    }
}

fn main() -> Result<(), String> {
    let a: Vec<String> = std::env::args().skip(1).collect();
    if a.len() < 3 {
        return Err("replay IP[:PORT] FILE avc|hevc|av1 [SECONDS] [WxH]".into());
    }
    let to: SocketAddrV4 = if a[0].contains(':') {
        a[0].parse().map_err(|e| format!("{e}"))?
    } else {
        SocketAddrV4::new(a[0].parse().map_err(|e| format!("{e}"))?, 47800)
    };
    let data = std::fs::read(&a[1]).map_err(|e| format!("{}: {e}", a[1]))?;
    let idx = std::fs::File::open(format!("{}.idx", a[1])).map_err(|e| e.to_string())?;
    let mut aus: Vec<(&[u8], bool)> = Vec::new();
    let mut at = 0;
    for line in std::io::BufReader::new(idx).lines() {
        let line = line.map_err(|e| e.to_string())?;
        let mut f = line.split(' ');
        let n: usize = f.next().and_then(|n| n.parse().ok()).ok_or("bad index")?;
        let idr = f.next() == Some("1");
        aus.push((&data[at..at + n], idr));
        at += n;
    }
    let codec = Codec::from_name(&a[2]).ok_or("codec: avc, hevc or av1")?;
    let secs: u64 = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(20);
    let (w, h) = a
        .get(4)
        .and_then(|s| s.split_once('x'))
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .unwrap_or((1920, 1080));
    let target = Target {
        to,
        tls_port: 0,
        id: String::new(),
        name: String::new(),
    };
    let id = "00000000-0000-4000-8000-0000000e0e0e";
    let mut ch = Channel::connect(
        &target,
        None,
        id,
        "Replay",
        &["mirror"],
        luch_win::control::Unpaired::Pair,
        &mut Console,
    )
    .map_err(|e| format!("connect: {e}"))?;
    let video = luch_proto::control::Video {
        codec: codec.mime(),
        width: w,
        height: h,
        fps: 60,
    };
    let ready = ch
        .start(Some(&video), None, false, &mut || {
            eprintln!("[replay] waiting for Allow")
        })
        .map_err(|e| format!("start: {e}"))?;
    let sock = open_udp(
        ch.local_ip().ok().or(Some(Ipv4Addr::UNSPECIFIED)),
        SocketAddrV4::new(*to.ip(), ready.video_port),
    )
    .map_err(|e| format!("udp: {e}"))?;
    let mut tx = Tx::new(sock, luch_proto::wire::KIND_VIDEO).sealed(ready.key.as_deref());
    eprintln!(
        "[replay] {} access units of {} to {to}",
        aus.len(),
        codec.label()
    );
    let start = Instant::now();
    let mut n: u64 = 0;
    while start.elapsed() < Duration::from_secs(secs) {
        let (au, idr) = aus[(n as usize) % aus.len()];
        let due = start + Duration::from_micros(n * 1_000_000 / 60);
        if let Some(wait) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        let flags = if idr { luch_proto::wire::F_IDR } else { 0 };
        tx.send_frame(au, flags, n * 1_000_000 / 60, 0);
        n += 1;
        if n.is_multiple_of(60) {
            // The receiver ends a session whose sender says nothing for a while.
            let _ = ch.send(&serde_json::json!({"t": "ping"}));
        }
        while let Ok(Some(v)) = ch.recv(Duration::from_millis(0)) {
            if v["t"] == "stats" {
                eprintln!("[replay] {v}");
            }
        }
    }
    let _ = ch.send(&serde_json::json!({"t": "stop"}));
    std::thread::sleep(Duration::from_millis(300));
    Ok(())
}
