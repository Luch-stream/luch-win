//! A soak test in one process: this crate's receiver (no screen, a null decoder) and a sender (synthetic access
//! units, sealed, at 60 fps, sound packets every 20 ms) over loopback, for watching memory, threads and handles
//! with an outside sampler.
//!
//!     cargo run --release --example soak -- SECONDS_PER_SESSION SESSIONS [KBPS]
//!
//! Pairs once (the code is passed inside the process); APPDATA/HOME should point at a scratch folder.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use luch_proto::msg::Message;
use luch_win::control::{Channel, PairUi, Target};
use luch_win::receiver::{
    Answer, AudioOut, Config, Event, Host, Prompt, Receiver, Start, VideoOut,
};
use luch_win::tx::{open_udp, Tx};
use serde_json::{json, Value};

struct Yes;
impl Prompt for Yes {
    fn answer(&self) -> Option<Answer> {
        Some(Answer::Allow)
    }
}
struct Shown;
impl Prompt for Shown {
    fn answer(&self) -> Option<Answer> {
        None
    }
}

struct Null(Arc<AtomicU64>);
impl VideoOut for Null {
    fn frame(&mut self, au: &[u8], _idr: bool) -> Result<bool, String> {
        self.0.fetch_add(au.len() as u64, Ordering::Relaxed);
        Ok(true)
    }
    fn idle(&mut self) -> Option<&'static str> {
        None
    }
    fn decoder(&self) -> String {
        "null".into()
    }
}
struct Count(Arc<AtomicU64>);
impl AudioOut for Count {
    fn config(&mut self, _: u32, _: &[u8]) {}
    fn packet(&mut self, _: u32, _: u32, _: &[u8]) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    fn stats(&mut self) -> luch_win::receiver::playout::Stats {
        Default::default()
    }
}

struct H {
    code: Arc<Mutex<Option<String>>>,
    bytes: Arc<AtomicU64>,
    audio: Arc<AtomicU64>,
}
impl Host for H {
    fn caps(&self) -> luch_proto::msg::Welcome {
        luch_proto::msg::Welcome::read(&json!({"decoders": ["video/avc"], "max": "1920x1080",
            "hw": {"video": {"video/avc": {"max": "1920x1080", "1080p60": true}}, "audio": ["audio/opus"],
                   "display": {"current": "1920x1080@60", "modes": ["1920x1080@60"], "type": "desktop"}}}))
    }
    fn ask_allow(&self, _: &str) -> Box<dyn Prompt> {
        Box::new(Yes)
    }
    fn show_code(&self, _: &str, code: &str) -> Box<dyn Prompt> {
        *self.code.lock().unwrap() = Some(code.to_string());
        Box::new(Shown)
    }
    fn video(&self, _: &Start) -> Result<Box<dyn VideoOut>, String> {
        Ok(Box::new(Null(self.bytes.clone())))
    }
    fn audio(&self, _: &Start) -> Result<Box<dyn AudioOut>, String> {
        Ok(Box::new(Count(self.audio.clone())))
    }
    fn now_playing(&self, _: &Value) {}
    fn event(&self, _: Event) {}
}

struct Ui(Arc<Mutex<Option<String>>>);
impl PairUi for Ui {
    fn asking_on_tv(&mut self, _: &str) {}
    fn code(&mut self, _: &str, _: &dyn Fn() -> bool) -> Option<String> {
        for _ in 0..100 {
            if let Some(c) = self.0.lock().unwrap().take() {
                return Some(c);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }
}

fn main() -> Result<(), String> {
    let a: Vec<u64> = std::env::args()
        .skip(1)
        .filter_map(|s| s.parse().ok())
        .collect();
    let secs = *a.first().unwrap_or(&60);
    let sessions = *a.get(1).unwrap_or(&1);
    let kbps = *a.get(2).unwrap_or(&20_000);
    let code = Arc::new(Mutex::new(None));
    let host = Arc::new(H {
        code: code.clone(),
        bytes: Arc::default(),
        audio: Arc::default(),
    });
    let dir = std::env::temp_dir().join("luch-soak-recv");
    std::fs::create_dir_all(&dir).unwrap();
    let r = Receiver::start(
        Config {
            id: "00000000-0000-4000-8000-00000000d0d1".into(),
            name: "Soak Receiver".into(),
            model: "soak".into(),
            port: 47910,
            tls_port: 47912,
            media_port: 0,
            dir,
        },
        host.clone(),
    )
    .map_err(|e| e.to_string())?;
    let to = SocketAddrV4::new(Ipv4Addr::LOCALHOST, r.port());
    eprintln!("[soak] pid {} receiver on {to}", std::process::id());
    // Access units sized as a 60 fps stream of `kbps`, a key frame every 2 s at 8 times the size.
    let per = (kbps * 1000 / 8 / 60) as usize;
    let p_frame: Vec<u8> = (0..per).map(|i| (i * 31 + 7) as u8).collect();
    let i_frame: Vec<u8> = (0..per * 8).map(|i| (i * 17 + 3) as u8).collect();
    let opus = vec![0x55u8; 160];
    let mut ui = Ui(code.clone());
    for s in 0..sessions {
        let target = Target {
            to,
            tls_port: 0,
            id: String::new(),
            name: String::new(),
        };
        let mut ch = Channel::connect(
            &target,
            None,
            "00000000-0000-4000-8000-0000000e0e0f",
            "Soak",
            &["mirror"],
            luch_win::control::Unpaired::Pair,
            &mut ui,
        )
        .map_err(|e| format!("connect: {e}"))?;
        let video = luch_proto::control::Video {
            codec: "video/avc",
            width: 1920,
            height: 1080,
            fps: 60,
        };
        let audio = json!({"codec": "audio/opus", "rate": 48000, "channels": 2});
        let ready = ch
            .start(Some(&video), Some(&audio), false, &mut || {})
            .map_err(|e| format!("start: {e}"))?;
        let local = Some(Ipv4Addr::LOCALHOST);
        let vs = open_udp(local, SocketAddrV4::new(*to.ip(), ready.video_port))
            .map_err(|e| e.to_string())?;
        let mut vtx = Tx::new(vs, luch_proto::wire::KIND_VIDEO).sealed(ready.key.as_deref());
        let mut atx = if ready.audio_port != 0 {
            let s = open_udp(local, SocketAddrV4::new(*to.ip(), ready.audio_port))
                .map_err(|e| e.to_string())?;
            Some(
                Tx::new(s, luch_proto::wire::KIND_AUDIO)
                    .sealed(ready.key.as_deref())
                    .redundant(true, 20),
            )
        } else {
            None
        };
        let start = Instant::now();
        let mut n: u64 = 0;
        let mut an: u64 = 0;
        while start.elapsed() < Duration::from_secs(secs) {
            let due = start + Duration::from_micros(n * 1_000_000 / 60);
            if let Some(w) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(w);
            }
            let idr = n.is_multiple_of(120);
            let au = if idr { &i_frame } else { &p_frame };
            vtx.send_frame(
                au,
                if idr { luch_proto::wire::F_IDR } else { 0 },
                n * 1_000_000 / 60,
                0,
            );
            n += 1;
            if let Some(atx) = atx.as_mut() {
                while an * 20_000 <= n * 1_000_000 / 60 {
                    atx.send_frame(&opus, 0, an * 20_000, 0);
                    an += 1;
                }
            }
            if n.is_multiple_of(60) {
                let _ = ch.send(&json!({"t": "ping"}));
            }
            while let Ok(Some(_)) = ch.recv(Duration::from_millis(0)) {}
        }
        let _ = ch.send(&json!({"t": "stop"}));
        std::thread::sleep(Duration::from_millis(300));
        drop(ch);
        eprintln!(
            "[soak] session {} done: {} frames sent, {} MB received, {} sound packets",
            s + 1,
            n,
            host.bytes.load(Ordering::Relaxed) / 1_000_000,
            host.audio.load(Ordering::Relaxed)
        );
    }
    std::thread::sleep(Duration::from_secs(3));
    eprintln!("[soak] all sessions done; idle 20 s for the last sample");
    std::thread::sleep(Duration::from_secs(20));
    r.stop();
    Ok(())
}
