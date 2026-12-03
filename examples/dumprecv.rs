//! A receiver without a screen, for checking a sender against this crate's receiver on any system: Allow is
//! answered yes, the pairing code is printed, the video is written to a file as it came (Annex-B, playable with
//! ffmpeg; an AV1 stream as OBUs, `ffmpeg -f obu`), each access unit's size and IDR flag to OUT.idx (for
//! `replay`), and the sound is counted.
//!
//!     cargo run --example dumprecv -- [PORT] [OUT.h264]
//!
//! The TLS port is PORT + 2; the receiver's identity and paired senders go to a folder of their own in the
//! temporary directory.

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use luch_win::receiver::{
    Answer, AudioOut, Config, Event, Host, Prompt, Receiver, Start, VideoOut,
};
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

struct Dump {
    out: String,
    audio: Arc<AtomicU64>,
}

struct File(Mutex<std::fs::File>, u64, u64, std::fs::File);

impl VideoOut for File {
    fn frame(&mut self, au: &[u8], idr: bool) -> Result<bool, String> {
        self.0
            .lock()
            .unwrap()
            .write_all(au)
            .map_err(|e| e.to_string())?;
        writeln!(self.3, "{} {}", au.len(), idr as u8).map_err(|e| e.to_string())?;
        self.1 += 1;
        self.2 += idr as u64;
        if self.1 % 60 == 1 {
            eprintln!("[dumprecv] {} access units, {} IDR", self.1, self.2);
        }
        Ok(true)
    }
    fn idle(&mut self) -> Option<&'static str> {
        None
    }
    fn decoder(&self) -> String {
        "dump".into()
    }
}

struct Count(Arc<AtomicU64>);

impl AudioOut for Count {
    fn config(&mut self, _seq: u32, head: &[u8]) {
        eprintln!(
            "[dumprecv] audio config: {:?}",
            String::from_utf8_lossy(&head[..head.len().min(8)])
        );
    }
    fn packet(&mut self, _seq: u32, _pts: u32, _p: &[u8]) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
    fn stats(&mut self) -> luch_win::receiver::playout::Stats {
        Default::default()
    }
}

impl Host for Dump {
    fn caps(&self) -> Value {
        json!({"decoders": ["video/avc", "video/hevc", "video/av01"], "max": "1920x1080",
            "hw": {"video": {"video/avc": {"max": "1920x1080", "1080p60": true},
                             "video/hevc": {"max": "1920x1080", "1080p60": true},
                             "video/av01": {"max": "1920x1080", "1080p60": true}},
                   "audio": ["audio/opus"],
                   "display": {"current": "1920x1080@60", "modes": ["1920x1080@60"], "type": "desktop"}}})
    }
    fn ask_allow(&self, who: &str) -> Box<dyn Prompt> {
        eprintln!("[dumprecv] {who} asks; allowed");
        Box::new(Yes)
    }
    fn show_code(&self, who: &str, code: &str) -> Box<dyn Prompt> {
        eprintln!("[dumprecv] {who} pairs: the code is {code}");
        Box::new(Shown)
    }
    fn video(&self, s: &Start) -> Result<Box<dyn VideoOut>, String> {
        eprintln!("[dumprecv] start {s:?} -> {}", self.out);
        let f = std::fs::File::create(&self.out).map_err(|e| e.to_string())?;
        let idx = std::fs::File::create(format!("{}.idx", self.out)).map_err(|e| e.to_string())?;
        Ok(Box::new(File(Mutex::new(f), 0, 0, idx)))
    }
    fn audio(&self, _s: &Start) -> Result<Box<dyn AudioOut>, String> {
        Ok(Box::new(Count(self.audio.clone())))
    }
    fn now_playing(&self, v: &Value) {
        eprintln!("[dumprecv] now playing: {v}");
    }
    fn event(&self, e: Event) {
        eprintln!(
            "[dumprecv] {e:?} (sound packets so far: {})",
            self.audio.load(Ordering::Relaxed)
        );
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let port: u16 = args.next().and_then(|p| p.parse().ok()).unwrap_or(47900);
    let out = args.next().unwrap_or_else(|| "dumprecv.h264".into());
    let dir = std::env::temp_dir().join("luch-dumprecv");
    std::fs::create_dir_all(&dir).unwrap();
    let r = Receiver::start(
        Config {
            id: "00000000-0000-4000-8000-00000000d0d0".into(),
            name: "Dump Receiver".into(),
            model: "dumprecv".into(),
            port,
            tls_port: port + 2,
            media_port: 0,
            dir,
        },
        Arc::new(Dump {
            out,
            audio: Arc::default(),
        }),
    )
    .expect("listen");
    eprintln!(
        "[dumprecv] listening on {} and {} (TLS)",
        r.port(),
        r.tls_port()
    );
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}
