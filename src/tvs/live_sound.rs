//! This PC's sound as a live HTTP stream, for a speaker that plays only what it fetches: a Google Cast speaker group
//! (and a Cast speaker without the audio mirroring app) through the Default Media Receiver, a DLNA/UPnP renderer
//! through SetAVTransportURI. luchd's `tv/live.rs` does the same, with the same choices:
//!
//! - the form: LPCM (`audio/L16`, DLNA's mandatory audio format, no encoding), WAV, or AAC in ADTS frames (Media
//!   Foundation's encoder, cast_stream/aac.rs), as the renderer lists them (`for_dlna`); AAC for Cast, WAV where this
//!   PC has no AAC encoder (`for_cast`);
//! - every fetch gets the sound from the moment it connects; one that falls behind loses what it missed rather than
//!   fall further behind;
//! - no length, no byte ranges (a later first byte is answered 416), DLNA's streaming transfer.
//!
//! What it costs: these renderers buffer before they play, seconds rather than Luch's milliseconds (`CAST_HTTP_MS`,
//! `DLNA_MS`), which the tray says next to the item. A Cast speaker with the audio mirroring app plays through Cast
//! Streaming instead (`CAST_STREAM_MS`).

use std::{
    io::{self, BufRead, BufReader, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use serde_json::Value;

/// About how long a Cast speaker playing through Cast Streaming (its audio mirroring app) is behind (ms).
pub const CAST_STREAM_MS: u32 = 300;
/// About how long a Cast speaker group's Default Media Receiver is behind a live HTTP stream (ms).
pub const CAST_HTTP_MS: u32 = 3000;
/// About how long a DLNA renderer is behind (ms): between one second and several, by renderer.
pub const DLNA_MS: u32 = 3000;
/// The model a Cast speaker group announces in its TXT record (`md`).
pub const CAST_GROUP_MODEL: &str = "Google Cast Group";

const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// Pieces a connection may have waiting (10 ms of PCM, or an AAC frame, each): about 2.5 s.
const QUEUE: usize = 256;

/// The form the sound goes out in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Raw big-endian 16-bit PCM (`audio/L16;rate=48000;channels=2`).
    L16,
    /// A WAV header with no end, then little-endian PCM.
    Wav,
    /// AAC-LC in ADTS frames.
    Adts,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    pub kind: Kind,
    /// The MIME type as the renderer spells it (`audio/x-wav`, `audio/vnd.dlna.adts`...).
    pub mime: String,
}

impl Format {
    pub fn of(kind: Kind) -> Format {
        let mime = match kind {
            Kind::L16 => "audio/L16;rate=48000;channels=2",
            Kind::Wav => "audio/wav",
            Kind::Adts => super::cast_stream::aac::MIME,
        };
        Format {
            kind,
            mime: mime.into(),
        }
    }

    /// The file name in the link: some renderers look at its extension.
    pub fn file(&self) -> &'static str {
        match self.kind {
            Kind::L16 => "sound.pcm",
            Kind::Wav => "sound.wav",
            Kind::Adts => "sound.aac",
        }
    }

    /// The DLNA profile name of the format, where DLNA has one.
    pub fn dlna_pn(&self) -> Option<&'static str> {
        match self.kind {
            Kind::L16 => Some("LPCM"),
            Kind::Adts => Some("AAC_ADTS"),
            Kind::Wav => None,
        }
    }

    /// `contentFeatures.dlna.org` of a live stream: its profile, no seeking (OP=00), streaming transfer.
    pub fn dlna_features(&self) -> String {
        let pn = self
            .dlna_pn()
            .map(|p| format!("DLNA.ORG_PN={p};"))
            .unwrap_or_default();
        format!("{pn}DLNA.ORG_OP=00;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000")
    }
}

/// What a Cast receiver gets: AAC where this PC encodes it, else WAV. Both are in the Default Media Receiver's list.
pub fn for_cast(aac_ok: bool) -> Format {
    Format::of(if aac_ok { Kind::Adts } else { Kind::Wav })
}

/// The MIME types of a renderer's `GetProtocolInfo` Sink, each lowercased with its parameters.
fn sink_mimes(sink: &[String]) -> Vec<String> {
    sink.iter()
        .filter_map(|p| {
            let mut parts = p.trim().splitn(4, ':');
            let proto = parts.next()?;
            let _net = parts.next()?;
            let mime = parts.next()?;
            proto
                .eq_ignore_ascii_case("http-get")
                .then(|| mime.trim().to_ascii_lowercase())
        })
        .collect()
}

/// Whether an L16 entry takes 48 kHz stereo: no rate named, or 48000; no channels named, or 2.
fn l16_takes(mime: &str) -> bool {
    let (mut rate_ok, mut channels_ok) = (true, true);
    for p in mime.split(';').skip(1) {
        match p.trim().split_once('=') {
            Some(("rate", r)) => rate_ok = r.trim() == "48000",
            Some(("channels", c)) => channels_ok = c.trim() == "2",
            _ => {}
        }
    }
    rate_ok && channels_ok
}

/// What a renderer that takes none of the forms is told.
pub const NO_FORMAT: &str =
    "it takes none of the live sound formats this PC sends (LPCM, WAV or AAC)";

/// The format for a DLNA renderer from what it says it plays (`sink`): LPCM first, then WAV, then AAC in ADTS. A
/// renderer that said nothing gets LPCM; one that takes none of them (MP3 only) is told so.
pub fn for_dlna(sink: &[String], aac_ok: bool) -> Result<Format, String> {
    let mimes = sink_mimes(sink);
    // Nothing said, or anything at all ("*", "audio/*"): LPCM, which every DLNA audio renderer must take.
    if mimes.is_empty() || mimes.iter().any(|m| m == "*" || m == "audio/*") {
        return Ok(Format::of(Kind::L16));
    }
    let base = |m: &str| m.split(';').next().unwrap_or("").trim().to_string();
    if mimes.iter().any(|m| base(m) == "audio/l16" && l16_takes(m)) {
        return Ok(Format::of(Kind::L16));
    }
    for wav in ["audio/wav", "audio/x-wav", "audio/wave"] {
        if mimes.iter().any(|m| base(m) == wav) {
            return Ok(Format {
                kind: Kind::Wav,
                mime: wav.into(),
            });
        }
    }
    if aac_ok {
        for adts in [
            "audio/aac",
            "audio/vnd.dlna.adts",
            "audio/x-aac",
            "audio/aacp",
        ] {
            if mimes.iter().any(|m| base(m) == adts) {
                return Ok(Format {
                    kind: Kind::Adts,
                    mime: adts.into(),
                });
            }
        }
    }
    Err(NO_FORMAT.into())
}

/// The Cast speakers that had no Cast Streaming and took the live stream instead, by device id: they play seconds
/// behind from then on (`tvs::sound_ms`), and go that way at once next time.
static FELL_BACK: Mutex<Vec<String>> = Mutex::new(Vec::new());

pub fn fell_back(id: &str) -> bool {
    FELL_BACK.lock().unwrap().iter().any(|i| i == id)
}

pub fn falls_back(id: &str) {
    let mut f = FELL_BACK.lock().unwrap();
    if !f.iter().any(|i| i == id) {
        f.push(id.to_string());
    }
}

/// Whether Cast Streaming's failure means the speaker has no way for it (its app missing, no stream it takes): then
/// the live stream is tried. Any other failure (unreachable, refused) is told as it is.
pub fn worth_the_stream(e: &str) -> bool {
    e.contains("NOT_FOUND") || e.contains("no supported streams")
}

/// Whether a renderer plays sound and nothing to look at: a speaker.
pub fn sink_is_speaker(sink: &[String]) -> bool {
    let mimes = sink_mimes(sink);
    mimes.iter().any(|m| m.starts_with("audio/"))
        && !mimes
            .iter()
            .any(|m| m.starts_with("video/") || m.starts_with("image/"))
}

/// The size a WAV header with no end gives (RIFF and data both): 0xFFFFFFFF, "unknown", which FFmpeg and the others
/// take as endless; any real size ends after about 6 hours.
const ENDLESS: u32 = u32::MAX;

/// A WAV header for a stream with no end: the sizes at their largest, as live WAV streams have them.
pub fn wav_header() -> Vec<u8> {
    let mut h = Vec::with_capacity(44);
    let block = CHANNELS * 2;
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&ENDLESS.to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&CHANNELS.to_le_bytes());
    h.extend_from_slice(&RATE.to_le_bytes());
    h.extend_from_slice(&(RATE * block as u32).to_le_bytes());
    h.extend_from_slice(&block.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&ENDLESS.to_le_bytes());
    h
}

/// 16-bit little-endian interleaved PCM in the stream's form: as it is (WAV), big-endian (L16). AAC is encoded by the
/// caller (its frames go to `Live::push` as they are).
pub fn pcm_out(kind: Kind, le: &[u8]) -> Vec<u8> {
    let mut b = le.to_vec();
    if kind == Kind::L16 {
        for s in b.as_chunks_mut::<2>().0 {
            s.swap(0, 1);
        }
    }
    b
}

/// One live stream: every connection gets what is pushed from when it joined.
pub struct Live {
    pub format: Format,
    clients: Mutex<Vec<SyncSender<Arc<Vec<u8>>>>>,
    ended: AtomicBool,
    pub bytes: AtomicU64,
}

impl Live {
    pub fn new(format: Format) -> Live {
        Live {
            format,
            clients: Mutex::new(Vec::new()),
            ended: AtomicBool::new(false),
            bytes: AtomicU64::new(0),
        }
    }

    /// A new connection: its first bytes (WAV's header), then everything pushed from now on; after the end, nothing
    /// (the receiver is ended at once).
    pub fn join(&self) -> (Vec<u8>, Receiver<Arc<Vec<u8>>>) {
        let (tx, rx) = mpsc::sync_channel(QUEUE);
        let mut clients = self.clients.lock().unwrap();
        if !self.ended.load(Ordering::Relaxed) {
            clients.push(tx);
        }
        let head = match self.format.kind {
            Kind::Wav => wav_header(),
            _ => Vec::new(),
        };
        (head, rx)
    }

    pub fn is_ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }

    /// Connections open now.
    pub fn clients(&self) -> usize {
        self.clients.lock().unwrap().len()
    }

    /// The end: every connection is let go (its fetch ends), and none is taken after it.
    pub fn end(&self) {
        let mut clients = self.clients.lock().unwrap();
        self.ended.store(true, Ordering::Relaxed);
        clients.clear();
    }

    /// A piece of the stream, to every connection; one that is too far behind skips it, one that is gone is dropped.
    pub fn push(&self, b: Vec<u8>) {
        let b = Arc::new(b);
        self.clients
            .lock()
            .unwrap()
            .retain(|c| match c.try_send(b.clone()) {
                Ok(()) => {
                    self.bytes.fetch_add(b.len() as u64, Ordering::Relaxed);
                    true
                }
                Err(TrySendError::Full(_)) => true,
                Err(TrySendError::Disconnected(_)) => false,
            });
    }
}

/// The HTTP side: one link, `http://<this PC on the speaker's network>:<port>/<token>/<file>`, answered only to the
/// speaker's address. Every GET is a connection to the stream from now on; HEAD gets the headers alone.
pub struct Server {
    url: String,
    stop: Arc<AtomicBool>,
    /// GETs answered with the stream so far.
    pub fetches: Arc<AtomicU64>,
}

impl Server {
    pub fn start(local: IpAddr, speaker: IpAddr, live: Arc<Live>) -> io::Result<Server> {
        let l = TcpListener::bind(SocketAddr::new(local, 0))?;
        l.set_nonblocking(true)?;
        let token = crate::cast::token();
        let url = format!("http://{}/{token}/{}", l.local_addr()?, live.format.file());
        let stop = Arc::new(AtomicBool::new(false));
        let fetches = Arc::new(AtomicU64::new(0));
        let (stop2, fetches2) = (stop.clone(), fetches.clone());
        std::thread::Builder::new()
            .name("luch-live-sound".into())
            .spawn(move || {
                while !stop2.load(Ordering::Relaxed) {
                    match l.accept() {
                        Ok((s, from)) if from.ip() == speaker => {
                            let (live, stop, fetches, token) =
                                (live.clone(), stop2.clone(), fetches2.clone(), token.clone());
                            let _ = std::thread::Builder::new()
                                .name("luch-live-sound-conn".into())
                                .spawn(move || {
                                    let _ = serve(s, &token, &live, &stop, &fetches);
                                });
                        }
                        Ok(_) => {}
                        Err(_) => std::thread::sleep(Duration::from_millis(20)),
                    }
                }
            })?;
        Ok(Server { url, stop, fetches })
    }

    pub fn url(&self) -> &str {
        &self.url
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The answer's head: the format, no length, no ranges, nothing cached; DLNA's transfer mode always, its content
/// features when asked, CORS for a Cast receiver's page.
pub fn head(f: &Format, features: bool, origin: bool) -> String {
    let mut h = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nCache-Control: no-cache, no-store\r\nPragma: no-cache\r\n\
         Accept-Ranges: none\r\ntransferMode.dlna.org: Streaming\r\n",
        f.mime
    );
    if features {
        h.push_str(&format!(
            "contentFeatures.dlna.org: {}\r\n",
            f.dlna_features()
        ));
    }
    if origin {
        h.push_str("Access-Control-Allow-Origin: *\r\n");
    }
    h.push_str("Connection: close\r\n\r\n");
    h
}

/// Whether a Range header asks for the stream from its start (`bytes=0-`): nothing before now is kept.
fn from_start(range: &str) -> bool {
    range
        .trim()
        .strip_prefix("bytes=")
        .is_some_and(|r| r.trim().starts_with("0-"))
}

fn serve(
    s: TcpStream,
    token: &str,
    live: &Arc<Live>,
    stop: &Arc<AtomicBool>,
    fetches: &AtomicU64,
) -> io::Result<()> {
    s.set_nonblocking(false)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.set_nodelay(true)?;
    let mut rd = BufReader::new(s.try_clone()?);
    let mut wr = s;
    let mut request = String::new();
    rd.read_line(&mut request)?;
    let (mut features, mut origin, mut range_ok) = (false, false, true);
    loop {
        let mut line = String::new();
        if rd.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            if k.eq_ignore_ascii_case("getcontentFeatures.dlna.org") && v.trim() == "1" {
                features = true;
            } else if k.eq_ignore_ascii_case("Origin") {
                origin = true;
            } else if k.eq_ignore_ascii_case("Range") {
                range_ok = from_start(v);
            }
        }
    }
    let mut parts = request.split_whitespace();
    let (method, path) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let ours = path.trim_start_matches('/').split('/').next() == Some(token);
    if !ours || !matches!(method, "GET" | "HEAD") {
        return wr.write_all(
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    }
    if !range_ok {
        return wr.write_all(
            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */*\r\nContent-Length: 0\r\n\
              Connection: close\r\n\r\n",
        );
    }
    wr.write_all(head(&live.format, features, origin).as_bytes())?;
    if method == "HEAD" {
        return Ok(());
    }
    fetches.fetch_add(1, Ordering::Relaxed);
    let (first, rx) = live.join();
    // From here on writes never block: a speaker that takes nothing (paused, or gone) is waited for by `send`, which
    // looks at the stream's end and the stop between tries, so this thread always returns by itself.
    wr.set_nonblocking(true)?;
    if !first.is_empty() {
        send(&mut wr, &first, live, stop, &rx)?;
    }
    while !stop.load(Ordering::Relaxed) {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(b) => send(&mut wr, &b, live, stop, &rx)?,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

/// How long one piece may wait for a speaker that takes nothing before its connection is let go: a paused one (a
/// tap on a Nest, Pause on a renderer) comes back within it and finds the stream still there.
const GIVE_UP: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(60)
};
/// A piece that took longer than this was a stall: what queued meanwhile is dropped so the speaker plays from now.
const STALL: Duration = Duration::from_secs(1);
/// How long a write that would block waits before it tries again.
const RETRY: Duration = Duration::from_millis(10);

/// Writes the piece `b` whole on a non-blocking socket. A send that would block sent nothing and one that sent part
/// says how much (on Windows too, unlike a send that timed out), so no byte goes twice and none is lost: a piece is
/// finished or the connection ended, never cut. Between tries it looks whether the stream ended, a stop was asked,
/// or this piece has waited `GIVE_UP` since it first could not go. After a stall, what came meanwhile is dropped so
/// the speaker plays from now; the queue drops what does not fit meanwhile.
fn send(
    wr: &mut TcpStream,
    b: &[u8],
    live: &Live,
    stop: &AtomicBool,
    rx: &Receiver<Arc<Vec<u8>>>,
) -> io::Result<()> {
    let (mut at, mut blocked) = (0, None::<Instant>);
    while at < b.len() {
        match wr.write(&b[at..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => at += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let since = *blocked.get_or_insert_with(Instant::now);
                std::thread::sleep(RETRY);
                if live.is_ended() || stop.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                if since.elapsed() >= GIVE_UP {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
            Err(e) => return Err(e),
        }
    }
    if blocked.is_some_and(|t| t.elapsed() >= STALL) {
        while rx.try_recv().is_ok() {}
    }
    Ok(())
}

/// The speakers playing this PC's sound now, by device id, and their sessions: the tray's volume goes to them.
static PLAYING: Mutex<Vec<(String, super::Session)>> = Mutex::new(Vec::new());

pub(super) fn playing(id: &str, s: Option<super::Session>) {
    let mut p = PLAYING.lock().unwrap();
    p.retain(|(i, _)| i != id);
    if let Some(s) = s {
        p.push((id.to_string(), s));
    }
}

fn session_of(id: &str) -> Option<super::Session> {
    PLAYING
        .lock()
        .unwrap()
        .iter()
        .find(|(i, s)| i == id && !s.ended())
        .map(|(_, s)| s.clone())
}

/// Whether `id` is a speaker playing this PC's sound as a live stream now.
pub fn is_playing(id: &str) -> bool {
    session_of(id).is_some()
}

/// A volume message (`{"t":"volume","step":1}`...) to the speaker `id` playing this PC's sound; its volume after
/// it. None when it plays nothing for us. Blocks: called from the tray's threads.
pub fn volume(id: &str, v: Value) -> Option<Result<Value, String>> {
    let s = session_of(id)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    Some(rt.block_on(s.ask(super::Ask::Volume(v))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_renderer_gets_lpcm_then_wav_then_aac_as_it_takes_them() {
        assert_eq!(for_dlna(&[], true).unwrap().kind, Kind::L16, "said nothing");
        let tv = s(&[
            "http-get:*:video/mp4:*",
            "http-get:*:audio/mpeg:DLNA.ORG_PN=MP3",
            "http-get:*:audio/L16;rate=48000;channels=2:DLNA.ORG_PN=LPCM",
            "http-get:*:audio/x-wav:*",
        ]);
        assert_eq!(for_dlna(&tv, true).unwrap().kind, Kind::L16);
        let wav = s(&[
            "http-get:*:audio/L16;rate=44100;channels=2:DLNA.ORG_PN=LPCM",
            "http-get:*:audio/x-wav:*",
        ]);
        assert_eq!(
            for_dlna(&wav, true).unwrap(),
            Format {
                kind: Kind::Wav,
                mime: "audio/x-wav".into()
            }
        );
        let adts = s(&["http-get:*:audio/vnd.dlna.adts:DLNA.ORG_PN=AAC_ADTS"]);
        assert_eq!(for_dlna(&adts, true).unwrap().mime, "audio/vnd.dlna.adts");
        assert!(for_dlna(&adts, false).is_err(), "no AAC encoder here");
        let any = s(&["http-get:*:audio/*:*", "http-get:*:audio/mpeg:*"]);
        assert_eq!(
            for_dlna(&any, true).unwrap().kind,
            Kind::L16,
            "anything: LPCM"
        );
        assert!(worth_the_stream("could not start its player: NOT_FOUND"));
        assert!(!worth_the_stream("connection refused"));
        let e = for_dlna(&s(&["http-get:*:audio/mpeg:*"]), true).unwrap_err();
        assert!(e.contains("LPCM, WAV or AAC"), "{e}");
    }

    #[test]
    fn a_renderer_with_sound_and_no_pictures_is_a_speaker() {
        assert!(sink_is_speaker(&s(&[
            "http-get:*:audio/mpeg:*",
            "http-get:*:audio/L16:*"
        ])));
        assert!(!sink_is_speaker(&s(&[
            "http-get:*:audio/mpeg:*",
            "http-get:*:image/jpeg:*"
        ])));
        assert!(!sink_is_speaker(&[]), "said nothing: a TV as before");
    }

    #[test]
    fn the_forms_their_headers_and_bytes() {
        assert_eq!(for_cast(true).mime, "audio/aac");
        assert_eq!(for_cast(false).mime, "audio/wav");
        let h = wav_header();
        assert_eq!(h.len(), 44);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes([h[24], h[25], h[26], h[27]]), 48_000);
        assert_eq!(&h[36..40], b"data");
        // Endless: both sizes 0xFFFFFFFF.
        assert_eq!(u32::from_le_bytes([h[4], h[5], h[6], h[7]]), u32::MAX);
        assert_eq!(u32::from_le_bytes([h[40], h[41], h[42], h[43]]), u32::MAX);
        assert_eq!(pcm_out(Kind::L16, &[1, 2, 3, 4]), [2, 1, 4, 3]);
        assert_eq!(pcm_out(Kind::Wav, &[1, 2, 3, 4]), [1, 2, 3, 4]);
        let f = Format::of(Kind::L16).dlna_features();
        assert!(f.starts_with("DLNA.ORG_PN=LPCM;DLNA.ORG_OP=00;"), "{f}");
        assert!(from_start("bytes=0-") && !from_start("bytes=100-"));
    }

    /// One request to `url` from loopback: the head of its answer, and whether the body ended within 3 s.
    fn ask(url: &str, extra: &str) -> (String, bool) {
        use std::io::Read;
        let (_, host, port, path) = crate::relay::split_url(url).unwrap();
        let mut s = TcpStream::connect((host.as_str(), port)).unwrap();
        s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n").as_bytes())
            .unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (mut all, mut buf) = (Vec::new(), [0u8; 4096]);
        let ended = loop {
            match s.read(&mut buf) {
                Ok(0) => break true,
                Ok(n) => all.extend_from_slice(&buf[..n]),
                // Closed without reading what was asked: the end too.
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => break true,
                Err(_) => break false,
            }
        };
        let text = String::from_utf8_lossy(&all);
        (
            text.split("\r\n\r\n").next().unwrap_or("").to_string(),
            ended,
        )
    }

    #[test]
    fn the_link_answers_the_speaker_alone_from_the_start_and_ends_with_the_stream() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let live = Arc::new(Live::new(Format::of(Kind::L16)));
        let srv = Server::start(lo, lo, live.clone()).unwrap();
        let (head, ended) = ask(srv.url(), "Range: bytes=100-\r\n");
        assert!(head.starts_with("HTTP/1.1 416"), "{head}");
        assert!(ended);
        let (head, _) = ask(&srv.url().replace("/sound", "x/sound"), "");
        assert!(head.starts_with("HTTP/1.1 404"), "{head}");
        let (head, ended) = ask(srv.url(), "getcontentFeatures.dlna.org: 1\r\n");
        assert!(head.contains("audio/L16;rate=48000;channels=2"), "{head}");
        assert!(head.contains("DLNA.ORG_PN=LPCM"), "{head}");
        assert!(!ended, "the stream goes on");
        live.end();
        let (_, ended) = ask(srv.url(), "");
        assert!(ended, "after the end a fetch ends at once");
        // Another address than the speaker's is not answered.
        let other = Server::start(lo, "192.0.2.7".parse().unwrap(), live).unwrap();
        let (head, ended) = ask(other.url(), "");
        assert!(head.is_empty() && ended, "{head}");
    }

    /// A speaker paused for a while (less than `GIVE_UP`) still gets the stream when it reads again; one that stops
    /// reading for longer is let go.
    #[test]
    fn a_paused_speaker_keeps_its_stream_and_a_gone_one_is_let_go() {
        use std::io::Read;
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let live = Arc::new(Live::new(Format::of(Kind::L16)));
        let srv = Server::start(lo, lo, live.clone()).unwrap();
        // Pieces faster than anyone reads: the socket's buffers fill at once and the writer blocks.
        let feeding = Arc::new(AtomicBool::new(true));
        let feeder = {
            let (live, feeding) = (live.clone(), feeding.clone());
            std::thread::spawn(move || {
                while feeding.load(Ordering::Relaxed) {
                    live.push(vec![7u8; 64 * 1024]);
                    std::thread::sleep(Duration::from_millis(5));
                }
            })
        };
        let open = || {
            let (_, host, port, path) = crate::relay::split_url(srv.url()).unwrap();
            let mut s = TcpStream::connect((host.as_str(), port)).unwrap();
            s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
                .unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s
        };
        // Reads all there is now (what the buffers held), then says whether more comes: bytes, the end, or neither.
        let drain = |s: &mut TcpStream| -> (usize, bool) {
            let (mut n, mut buf) = (0, vec![0u8; 256 * 1024]);
            loop {
                match s.read(&mut buf) {
                    Ok(0) => return (n, true),
                    Ok(k) => n += k,
                    Err(e) if e.kind() == io::ErrorKind::ConnectionReset => return (n, true),
                    Err(_) => return (n, false),
                }
                if n > 64 << 20 {
                    return (n, false);
                }
            }
        };
        let mut paused = open();
        let pause = GIVE_UP / 2;
        std::thread::sleep(pause);
        let (got, ended) = drain(&mut paused);
        assert!(
            got > 0 && !ended,
            "paused for {pause:?}: {got} bytes, ended {ended}"
        );
        // Each wait below polls the stream's connections every 50 ms, up to `limit`.
        let wait_for = |what: &str, ok: &dyn Fn(usize) -> bool, limit: Duration| -> Duration {
            let mut waited = Duration::ZERO;
            while !ok(live.clients()) {
                assert!(
                    waited < limit,
                    "never: {what} ({} connections)",
                    live.clients()
                );
                std::thread::sleep(Duration::from_millis(50));
                waited += Duration::from_millis(50);
            }
            waited
        };
        drop(paused);
        wait_for("the paused one closed", &|n| n == 0, GIVE_UP * 3);
        let mut gone = open();
        wait_for("the new one joined", &|n| n == 1, Duration::from_secs(3));
        // The writer lets go by itself while this one still reads nothing: its receiver is dropped, and the next
        // piece pushed drops it from the stream.
        let waited = wait_for("the writer let go of it", &|n| n == 0, GIVE_UP * 3);
        assert!(
            waited >= GIVE_UP / 2,
            "let go after {waited:?}, before GIVE_UP"
        );
        let (_, ended) = drain(&mut gone);

        assert!(
            ended,
            "a speaker that took nothing for {GIVE_UP:?} is let go"
        );
        feeding.store(false, Ordering::Relaxed);
        feeder.join().unwrap();
    }

    #[test]
    fn each_connection_gets_the_stream_from_when_it_joined() {
        let live = Live::new(Format::of(Kind::Wav));
        live.push(vec![9]);
        let (head, a) = live.join();
        assert_eq!(head, wav_header());
        live.push(vec![1]);
        let (_, b) = live.join();
        live.push(vec![2]);
        assert_eq!(*a.recv().unwrap(), vec![1]);
        assert_eq!(*a.recv().unwrap(), vec![2]);
        assert_eq!(*b.recv().unwrap(), vec![2]);
        drop(a);
        live.push(vec![3]);
        assert_eq!(live.clients(), 1);
        live.end();
        assert!(
            b.recv().is_ok(),
            "what was sent before the end is still read"
        );
        assert!(b.recv().is_err(), "then it ends");
        let (_, c) = live.join();
        assert!(c.recv().is_err(), "joined after the end: ended at once");
    }
}
