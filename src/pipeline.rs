//! The sender's loop and the two traits it runs on, as in luch-kms: wait for the newest picture, encode it, send the
//! access unit at once. One thread, nothing queued between the stages: a picture is either encoded now or dropped.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::hang::watched;
use crate::pace::{repeat_after, Pacer};

/// A picture from the screen. On Windows `frame` is a D3D11 texture that stays on the GPU.
pub struct Captured<F> {
    pub frame: F,
    /// When the picture was on the screen (the flip, not our read), in the clock of `Clock`.
    pub captured_us: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CaptureError {
    /// No new picture within the timeout: the screen is still.
    Timeout,
    /// The capture must be opened again: a mode change, a switch to the secure desktop (UAC, lock screen), a
    /// full-screen game taking the output (DXGI_ERROR_ACCESS_LOST and friends).
    Reinit(String),
    /// What was shown is gone by the person's doing (the window shown alone was closed): the session ends as if
    /// stopped, no failure.
    Ended(String),
    Fatal(String),
}

pub trait Capture {
    /// Cheap to clone (a reference-counted texture), so a still screen can be encoded again.
    type Frame: Clone;
    fn size(&self) -> (u32, u32);
    fn next(&mut self, timeout: Duration) -> Result<Captured<Self::Frame>, CaptureError>;
    /// Whether what it shows is on the screen now (the screen on, the shared window not minimized): only then does a
    /// show without its first picture count against its encoder (ladder::FirstPicture).
    fn shown(&self) -> bool {
        true
    }
}

/// One encoded access unit, Annex-B, parameter sets inside every IDR (PROTOCOL.md section 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub data: Vec<u8>,
    pub idr: bool,
}

pub trait Encoder {
    type Frame;
    fn name(&self) -> &str;
    /// Encodes one picture and returns its access unit. `idr` forces a keyframe. Hardware encoders set up with one
    /// frame in flight (async depth 1) return the picture's own packet, never an older one.
    fn encode(&mut self, frame: &Self::Frame, idr: bool) -> Result<Packet, String>;
    /// The pictures come from a capture opened again, at `size` from now on (the screen's mode may have changed):
    /// they are scaled into the session's unchanged frame, as the first ones were. The receiver sees the same stream
    /// and size.
    fn new_input(&mut self, size: (u32, u32)) -> Result<(), String>;
    /// Whether an access unit it gave holds a picture (parameter sets alone do not: ladder::has_picture).
    fn picture(&self, _p: &Packet) -> bool {
        true
    }
}

/// Microseconds on one monotonic clock: QueryPerformanceCounter on Windows, the same clock DXGI stamps flips with.
pub trait Clock {
    fn now_us(&self) -> u64;
}

/// What the receiver asks for, set by the control channel's thread.
#[derive(Default)]
pub struct Signals {
    pub want_idr: AtomicBool,
    pub stop: AtomicBool,
    /// The person lets the TV control this PC (PROTOCOL.md 4i); changed during a session by the tray.
    pub allow_input: AtomicBool,
    /// The latency lab is wanted (PROTOCOL.md 4j): its page here and the receiver's pattern there.
    pub latency: AtomicBool,
    /// A group's sound calibration with the microphone is wanted (PROTOCOL.md 4k); taken when it begins.
    pub calibrate: AtomicBool,
    /// Why the picture or the sound broke off mid-session (a capture or encoder error): set with `stop`, so that the
    /// session ends with the reason (tvs/show.rs), as luchd's MirrorFailed says it.
    pub failed: std::sync::Mutex<Option<String>>,
    /// The reason of the TV's `stop` that ended the session, for the end to be told in (cast::ended_words).
    pub stop_reason: std::sync::Mutex<Option<String>>,
    /// Who stopped the show from another device (`stopped_elsewhere`, PROTOCOL.md 4o): their name as one short plain
    /// line, empty when the TV did not say.
    pub stopped_by: std::sync::Mutex<Option<String>>,
    /// The TV took the session's start (its ready, another way's first showing): a show moved here ends the old
    /// session only then (PROTOCOL.md 4p, handover.rs).
    pub started: AtomicBool,
    /// Ended by a move (PROTOCOL.md 4p): the old session once the new TV took the show, or a new one that did not
    /// start in time. The move's words are said, not this session's own end.
    pub moved: AtomicBool,
    /// Started for a move (PROTOCOL.md 4p): it may start while the old session still captures the monitor, and
    /// capture it once that one lets go (win: Picture::with_capture_or_later).
    pub handover: AtomicBool,
    /// A move's new session has its picture: its capture opened (win: Picture::open_within). Its "Moved to" waits
    /// for it, so a session that fails before says only its failure.
    pub captured: AtomicBool,
    /// A picture goes with the sound: a sound that cannot be captured is then silence, not the show's end
    /// (sound_again.rs).
    pub pictured: AtomicBool,
}

impl Signals {
    /// Ends the session because something broke: `why` is what the person is told.
    pub fn fail(&self, why: String) {
        self.failed.lock().unwrap().get_or_insert(why);
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub encoded: u64,
    pub repeated: u64,
    pub skipped: u64,
    pub reopened: u64,
    /// Times the screen went out of reach mid-show and was waited for (monitor::away).
    pub away: u64,
}

/// The pictures of a show that took the encoder long, said in the log when it ends: a problem report has the log, and
/// a show that stuttered without failing says so nowhere else.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Slow {
    all: u64,
    slow: u64,
    worst_ms: u64,
}

/// Several pictures' time at any frame rate: the eye sees it.
pub const SLOW_MS: u64 = 100;

impl Slow {
    pub fn took(&mut self, ms: u64) {
        self.all += 1;
        self.slow += u64::from(ms >= SLOW_MS);
        self.worst_ms = self.worst_ms.max(ms);
    }

    /// None when every picture was in time.
    pub fn words(&self) -> Option<String> {
        (self.slow > 0).then(|| {
            format!(
                "{} of {} pictures took the encoder {SLOW_MS} ms or more, the longest {} ms",
                self.slow, self.all, self.worst_ms
            )
        })
    }
}

impl Drop for Slow {
    fn drop(&mut self) {
        if let Some(w) = self.words() {
            eprintln!("[luch-win] {w}");
        }
    }
}

/// How often a still picture goes while the monitor is another session's (`while_held`).
pub const STILL_EVERY: Duration = Duration::from_millis(100);

/// A move's new picture while the old session still captures the monitor (PROTOCOL.md 4p): `still` sends a still
/// keyframe every `STILL_EVERY`, so a TV that probes its stream before it plays (DLNA) finds a picture in it, until
/// `open` gives the capture. None at `signals.stop`; `open`'s or `still`'s error, or an error once the monitor stays
/// held `wait` after the new TV took the show (`signals.started`: the old session is stopped then).
pub fn while_held<C>(
    signals: &Signals,
    wait: Duration,
    mut open: impl FnMut() -> Result<Option<C>, String>,
    mut still: impl FnMut() -> Result<(), String>,
) -> Result<Option<C>, String> {
    let mut taken: Option<std::time::Instant> = None;
    let mut next = std::time::Instant::now();
    loop {
        if signals.stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if let Some(c) = open()? {
            return Ok(Some(c));
        }
        if signals.started.load(Ordering::Relaxed)
            && taken.get_or_insert_with(std::time::Instant::now).elapsed() >= wait
        {
            return Err("the monitor stayed with the session the move ended".into());
        }
        if std::time::Instant::now() >= next {
            still()?;
            next = std::time::Instant::now() + STILL_EVERY;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// How long to wait before opening the capture again after a reinit, so a mode change can settle.
const REOPEN_PAUSE: Duration = Duration::from_millis(200);

/// Runs until `signals.stop`, a fatal error, or what is shown going away (`CaptureError::Ended`). A capture that
/// comes back at another size (the resolution changed) goes on in the same stream, from an IDR.
/// `send` gets each access unit with its capture time and its host latency (capture to encoded) in 0.1 ms.
pub fn pump<C, E>(
    mut open: impl FnMut() -> Result<C, String>,
    enc: &mut E,
    clock: &impl Clock,
    fps: u32,
    signals: &Signals,
    mut send: impl FnMut(&Packet, u64, u16),
) -> Result<Counts, String>
where
    C: Capture,
    E: Encoder<Frame = C::Frame>,
{
    let mut cap = open()?;
    let mut size = cap.size();
    let mut pacer = Pacer::new(fps);
    let repeat = repeat_after(fps);
    let mut last: Option<C::Frame> = None;
    let mut counts = Counts::default();
    let mut idr = true;
    let ms = || clock.now_us() / 1000;
    // The encoder's first picture, waited for from the first picture it is given, while what is shared is on the
    // screen (PROTOCOL.md 4, LUCH-3). Before a picture is captured nothing is the encoder's to answer for.
    let mut first: Option<crate::ladder::FirstPicture> = None;
    let mut slow = Slow::default();
    while !signals.stop.load(Ordering::Relaxed) {
        let next = cap.next(repeat);
        // The control thread may have stopped the session while we waited.
        if signals.stop.load(Ordering::Relaxed) {
            break;
        }
        if let Some(f) = first.as_mut().filter(|f| !f.seen()) {
            match f.quiet(ms(), cap.shown()) {
                crate::ladder::Verdict::Fine => {}
                crate::ladder::Verdict::Broken => return Err(crate::ladder::no_first_picture()),
                crate::ladder::Verdict::Nudge => {
                    idr = true;
                    eprintln!(
                        "[luch-win] no first picture out of {} yet: a keyframe asked for",
                        enc.name()
                    );
                }
            }
        }
        let (frame, captured_us) = match next {
            Ok(c) => {
                if !pacer.admit(c.captured_us) {
                    counts.skipped += 1;
                    last = Some(c.frame);
                    continue;
                }
                last = Some(c.frame.clone());
                (c.frame, c.captured_us)
            }
            Err(CaptureError::Timeout) => match &last {
                Some(f) => {
                    counts.repeated += 1;
                    (f.clone(), clock.now_us())
                }
                None => continue,
            },
            Err(CaptureError::Reinit(why)) => {
                eprintln!("[luch-win] capture reopens: {why}");
                drop(cap);
                std::thread::sleep(REOPEN_PAUSE);
                // The screen may be out of this session's reach for a while (a UAC prompt, the lock screen, a mode
                // change still going: monitor::away, LUCH-75): the show goes on with its last picture, sent again
                // so the receiver keeps it and its keyframe requests are answered, until the capture opens.
                let mut away = false;
                cap = loop {
                    match open() {
                        Err(e) if crate::monitor::away(&e) => {
                            if !away {
                                eprintln!(
                                    "[luch-win] the screen is out of reach ({e}): the last picture goes on until it is back"
                                );
                                away = true;
                                counts.away += 1;
                            }
                            if signals.stop.load(Ordering::Relaxed) {
                                return Ok(counts);
                            }
                            if let Some(f) = &last {
                                idr |= signals.want_idr.swap(false, Ordering::Relaxed);
                                let pkt = watched("encoding", || enc.encode(f, idr))?;
                                idr = false;
                                counts.repeated += 1;
                                send(&pkt, clock.now_us(), 0);
                            }
                            std::thread::sleep(REOPEN_PAUSE);
                        }
                        r => break r?,
                    }
                };
                if away {
                    eprintln!("[luch-win] the screen is back");
                }
                if cap.size() != size {
                    eprintln!(
                        "[luch-win] the screen is now {}x{}, was {}x{}: fitted into the same stream",
                        cap.size().0,
                        cap.size().1,
                        size.0,
                        size.1
                    );
                    size = cap.size();
                }
                // A new capture has new textures: the encoder lets go of what it kept of the old ones.
                enc.new_input(size)?;
                counts.reopened += 1;
                last = None;
                idr = true;
                continue;
            }
            Err(CaptureError::Ended(why)) => {
                eprintln!("[luch-win] the session ends: {why}");
                break;
            }
            Err(CaptureError::Fatal(e)) => return Err(e),
        };
        // The capture's pictures came in another size than it said when opened (a turned monitor, LUCH-EE).
        if cap.size() != size {
            size = cap.size();
            enc.new_input(size)?;
        }
        idr |= signals.want_idr.swap(false, Ordering::Relaxed);
        let given = ms();
        let pkt = watched("encoding", || enc.encode(&frame, idr))?;
        slow.took(ms().saturating_sub(given));
        idr = false;
        let f = first.get_or_insert_with(|| crate::ladder::FirstPicture::new(given));
        if !f.seen() && enc.picture(&pkt) {
            f.picture();
        }
        let host = (clock.now_us().saturating_sub(captured_us) / 100).min(u16::MAX as u64) as u16;
        counts.encoded += 1;
        send(&pkt, captured_us, host);
    }
    Ok(counts)
}

/// What a show sends on, made for one `start` (its ports and key): kept while `climb` hands the show to a rung that
/// goes on in the same stream, so its numbers go on (a sealed stream never takes one twice under its key, and the
/// receiver sees none go back: PROTOCOL.md 4); made anew after a new start (`renew`).
pub struct PerStart<T>(std::cell::RefCell<Option<T>>);

impl<T> Default for PerStart<T> {
    fn default() -> Self {
        PerStart(std::cell::RefCell::new(None))
    }
}

impl<T> PerStart<T> {
    /// The one made for this start, or one made now by `make`.
    pub fn get(
        &self,
        make: impl FnOnce() -> Result<T, String>,
    ) -> Result<std::cell::RefMut<'_, T>, String> {
        let mut now = self.0.borrow_mut();
        if now.is_none() {
            *now = Some(make()?);
        }
        Ok(std::cell::RefMut::map(now, |n| {
            n.as_mut().expect("made just now")
        }))
    }

    /// A new start: what was made for the last one goes (its Drop ends it).
    pub fn renew(&self) {
        let old = self.0.borrow_mut().take();
        drop(old);
    }
}

/// The picture's device `pic` made again (`remake`) when a mid-show failure says the GPU went away
/// (ladder::device_lost: a driver reset, DXGI_ERROR_DEVICE_REMOVED, an eGPU unplugged): nothing made on the old one
/// works again, and what the start read off it (the GPU's maker, where the screen is) is the new one's from now on,
/// for every part of the show that reads it from `pic`. Whether it was made again; an error when it could not be.
pub fn renew_lost<P>(
    failed: &crate::ladder::Failed,
    pic: &std::cell::RefCell<P>,
    remake: impl FnOnce() -> Result<P, String>,
) -> Result<bool, String> {
    match failed {
        crate::ladder::Failed::MidShow(why) if crate::ladder::device_lost(why) => {
            *pic.borrow_mut() = remake()?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// How many times a picture is made again when the GPU went away while it was made, and the pause before each.
pub const REMAKE_TRIES: u32 = 4;
pub const REMAKE_PAUSE: Duration = Duration::from_millis(500);

/// `make` (a picture's device and its first capture), made again after `pause` while it fails because the GPU went
/// away (ladder::device_lost: a driver reset or update in progress, LUCH-43's "DuplicateOutput: … (0x887A0005)" at a
/// show's start), at most `tries` times in all; any other failure at once.
pub fn remake_while_lost<T>(
    tries: u32,
    pause: Duration,
    mut make: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let mut n = 1;
    loop {
        match make() {
            Err(e) if n < tries && crate::ladder::device_lost(&e) => {
                eprintln!("[luch-win] the GPU went away ({e}): the picture is made again");
                std::thread::sleep(pause);
                n += 1;
            }
            r => return r,
        }
    }
}

/// A show that keeps its codec (a group's picture, a web page's, another make of TV's) down its ladder (`climb`), at
/// one `size` for every rung: `pump` from the capture `first` on, then from `open` on the picture's device `pic`;
/// an encoder that refuses or breaks hands over to the next of the codec (`encoder`, made on `pic` for a capture's
/// size, leaving out the broken rungs) from a keyframe. A GPU that went away (LUCH-43) makes `pic` again with its
/// first capture (`remake`, pipeline::renew_lost) before that. Another codec would need a new start that these
/// receivers do not take: the show ends when none of its codec is left.
#[allow(clippy::too_many_arguments)]
pub fn climb_one_codec<P, C, E>(
    pic: P,
    first: C,
    enc: &mut E,
    size: (u32, u32),
    gpu: &dyn Fn(&P) -> String,
    remake: impl Fn() -> Result<(P, C), String>,
    open: impl Fn(&P) -> Result<C, String>,
    encoder: impl Fn(&P, (u32, u32), &[crate::ladder::Rung]) -> Result<E, String>,
    clock: &impl Clock,
    fps: u32,
    signals: &Signals,
    mut send: impl FnMut(&Packet, u64, u16),
) -> Result<Counts, String>
where
    C: Capture,
    E: OnRung + Encoder<Frame = C::Frame>,
{
    let codec = enc.rung().codec;
    let pic = std::cell::RefCell::new(pic);
    let first = std::cell::RefCell::new(Some(first));
    climb(
        enc,
        &|_| size,
        &|| gpu(&pic.borrow()),
        &|| signals.stop.load(Ordering::Relaxed),
        |enc| {
            let now = || match first.borrow_mut().take() {
                Some(c) => Ok(c),
                None => open(&pic.borrow()),
            };
            pump(now, enc, clock, fps, signals, &mut send)
        },
        |failed, broken| {
            let renewed = renew_lost(failed, &pic, || {
                *first.borrow_mut() = None;
                let (p, c) = remake()?;
                *first.borrow_mut() = Some(c);
                Ok(p)
            })?;
            if renewed {
                eprintln!(
                    "[luch-win] the GPU went away: the picture starts again on a new device ({})",
                    gpu(&pic.borrow())
                );
            }
            let capture = match first.borrow_mut().take() {
                Some(c) => c,
                None => open(&pic.borrow())?,
            };
            let at = capture.size();
            *first.borrow_mut() = Some(capture);
            encoder(&pic.borrow(), at, broken)
        },
        |_, _| Err(format!("no other {} encoder is left", codec.label())),
    )
}

/// How many times in a show a lost GPU leaves the encoder's rung in the ladder (climb).
pub const KEPT_ON_LOST: u32 = 3;

/// An encoder on a rung of the ladder (ladder.rs), as `climb` needs it.
pub trait OnRung: Encoder {
    fn rung(&self) -> crate::ladder::Rung;
    /// Whether a picture of the show has come out of it.
    fn started(&self) -> bool;
    /// Its last failure, as its `encode` returned it.
    fn failure(&self) -> Option<&str>;
}

/// A show down its ladder: `run` (the pump, on the session's current `ready`) until it ends; when its encoder refused
/// its first picture or broke mid-show, the next rung (`next`, given the rungs broken in this session to leave out,
/// and what failed) goes on. The same codec goes on in the same stream from a keyframe; another codec only after a
/// new `start` (`restart`, given the log's words for it). A refusal at the start is kept for the process
/// (ladder::refusals), a break for the session; each is said in the log and reported (`gpu`: the screen's GPU).
/// Anything else, or a stop, ends the show as before. `size`: each rung's picture; another size also needs a new start.
/// `gpu` is asked when a report is made, after the next rung started: a GPU that went away is said as the new one.
/// A GPU that went away (ladder::device_lost) is no fault of the encoder: its rung goes on (on the new device `next`
/// makes) up to `KEPT_ON_LOST` times in a show, before it counts as broken as any failure does.
pub fn climb<E: OnRung>(
    enc: &mut E,
    size: &dyn Fn(&crate::ladder::Rung) -> (u32, u32),
    gpu: &dyn Fn() -> String,
    stopped: &dyn Fn() -> bool,
    mut run: impl FnMut(&mut E) -> Result<Counts, String>,
    mut next: impl FnMut(&crate::ladder::Failed, &[crate::ladder::Rung]) -> Result<E, String>,
    mut restart: impl FnMut(&E, &str) -> Result<(), String>,
) -> Result<Counts, String> {
    use crate::ladder::{self, Failed, Next};
    let mut broken = ladder::Broken::default();
    let mut lost = 0;
    loop {
        let r = run(enc);
        let Err(e) = &r else { return r };
        if stopped() {
            return r;
        }
        let Some(failed) = ladder::failed(e, enc.failure(), enc.started()) else {
            return r;
        };
        let rung = enc.rung();
        // The size the receiver was told, taken before `next` (which may find the screen another size since).
        let was = size(&rung);
        let new = match &failed {
            Failed::AtStart(why) => {
                let refusal = ladder::Refusal {
                    rung: rung.clone(),
                    why: why.clone(),
                };
                let first_time = ladder::refusals()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .add(&rung, why);
                let n = next(&failed, &broken.rungs());
                let took = n.as_ref().ok().map(OnRung::rung);
                eprintln!(
                    "[luch-win] {}",
                    ladder::refused_line(&refusal, took.as_ref())
                );
                if first_time {
                    crate::crash::warning(
                        "encoder",
                        &ladder::told(&refusal, &gpu(), took.as_ref()),
                    );
                }
                n.map_err(|e| format!("encoder: {e}"))?
            }
            // The GPU went away (LUCH-43): no fault of the encoder, which goes on on the new device (`next` makes
            // it), up to `KEPT_ON_LOST` times in a show; after that the device keeps going away, and the rung counts
            // as broken as any other.
            Failed::MidShow(why) if ladder::device_lost(why) && lost < KEPT_ON_LOST => {
                lost += 1;
                // Before the new device: the class goes back to normal with the old one's trouble.
                let state = crate::gpu_class::trouble();
                eprintln!("[luch-win] the GPU went away: {state}");
                let n = next(&failed, &broken.rungs());
                let said = match &n {
                    Ok(e) => format!(
                        "the GPU went away ({why}): {} {} goes on on a new device",
                        e.rung().codec.mime(),
                        e.rung().name
                    ),
                    Err(e) => format!("the GPU went away ({why}) and no encoder starts again: {e}"),
                };
                eprintln!("[luch-win] {said}");
                crate::crash::warning("encoder", &format!("{said} (the {} GPU; {state})", gpu()));
                n?
            }
            Failed::MidShow(why) => {
                let same = |n: &ladder::Rung| n.codec == rung.codec && size(n) == was;
                let stepped = ladder::broke(&mut broken, &rung, why, same, |skip| {
                    next(&failed, skip).map(|e| {
                        let r = e.rung();
                        (e, r)
                    })
                });
                for line in &stepped.said {
                    eprintln!("[luch-win] {line}");
                }
                crate::crash::warning(
                    "encoder",
                    &format!("{} (the screen from the {} GPU)", stepped.said[0], gpu()),
                );
                match stepped.next {
                    Next::Same(e) | Next::NewStart(e) => e,
                    Next::End(words) => return Err(words),
                }
            }
        };
        // Another codec, or a picture of another size (each rung is sized for its own codec's decoder, the software
        // encoder smaller): the receiver starts again.
        let again = new.rung().codec != rung.codec || size(&new.rung()) != was;
        // The one that failed lets go of its GPU session before the receiver is asked to start again.
        let old = std::mem::replace(enc, new);
        watched("ending the encoder", || drop(old));
        if again {
            let cause = ladder::cause(&rung, matches!(failed, Failed::MidShow(_)));
            let said = ladder::again_line(&enc.rung(), size(&enc.rung()), &cause);
            eprintln!("[luch-win] {said}");
            restart(enc, &said)?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn slow_pictures_are_said_and_only_they() {
        let mut s = Slow::default();
        s.took(3);
        s.took(99);
        assert_eq!(s.words(), None);
        s.took(340);
        assert_eq!(
            s.words().unwrap(),
            "1 of 3 pictures took the encoder 100 ms or more, the longest 340 ms"
        );
    }

    /// LUCH-43: a GPU that goes away is no fault of the encoder: its rung goes on on the new device (`next` is asked
    /// with nothing left out, no new start) up to KEPT_ON_LOST times in a show, before its first picture too; a
    /// device that keeps going away after that breaks the rung as any failure does.
    #[test]
    fn a_lost_gpu_keeps_the_encoder_on_its_rung() {
        use crate::codec::Codec;
        use crate::ladder::Rung;
        let make = |name: &str| RungEncoder {
            rung: Rung {
                codec: Codec::Avc,
                name: name.into(),
                software: false,
            },
            fail_after: None,
            shown: 0,
            failure: None,
        };
        let lost = "DuplicateOutput: The GPU device instance has been suspended. (0x887A0005)";
        let climb_with = |losses: u32| {
            let runs = Cell::new(0);
            let mut skips: Vec<Vec<String>> = Vec::new();
            let mut starts = 0;
            let mut enc = make("NVIDIA H.264");
            let r = climb(
                &mut enc,
                &|_| (1920, 1080),
                &|| "Nvidia".into(),
                &|| false,
                |_| {
                    runs.set(runs.get() + 1);
                    if runs.get() <= losses {
                        Err(lost.to_string())
                    } else {
                        Ok(Counts::default())
                    }
                },
                |_, skip| {
                    skips.push(skip.iter().map(|r| r.name.clone()).collect());
                    Ok(make(if skip.is_empty() {
                        "NVIDIA H.264"
                    } else {
                        "Software H.264"
                    }))
                },
                |_, _| {
                    starts += 1;
                    Ok(())
                },
            );
            (r, skips, starts, enc.rung.name.clone())
        };
        let (r, skips, starts, last) = climb_with(KEPT_ON_LOST);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(skips, vec![Vec::<String>::new(); KEPT_ON_LOST as usize]);
        assert_eq!((starts, last.as_str()), (0, "NVIDIA H.264"));
        // Once more: the rung counts as broken, the next one takes over.
        let (r, skips, _, last) = climb_with(KEPT_ON_LOST + 1);
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(skips.last().unwrap(), &vec!["NVIDIA H.264".to_string()]);
        assert_eq!(last, "Software H.264");
    }

    /// LUCH-43 on a show that keeps its codec (a group's, a web page's, another make of TV's): the GPU goes away
    /// mid-show, the capture cannot be opened again on its device, so the picture is made again on a new one and the
    /// same encoder's rung goes on there from a keyframe, in the same stream.
    #[test]
    fn a_one_codec_show_goes_on_on_a_new_device_when_the_gpu_went_away() {
        use crate::codec::Codec;
        use crate::ladder::Rung;
        type Steps = Rc<std::cell::RefCell<VecDeque<Result<u32, CaptureError>>>>;
        /// Pictures from `steps`, each 16.7 ms after the last; the show stops when there are none left.
        struct Cap {
            steps: Steps,
            clock: FakeClock,
            signals: Rc<Signals>,
        }
        impl Capture for Cap {
            type Frame = u32;
            fn size(&self) -> (u32, u32) {
                (1920, 1080)
            }
            fn next(&mut self, _: Duration) -> Result<Captured<u32>, CaptureError> {
                match self.steps.borrow_mut().pop_front() {
                    Some(Ok(id)) => {
                        let at = id as u64 * 16_667;
                        self.clock.0.set(at + 3000);
                        Ok(Captured {
                            frame: id,
                            captured_us: at,
                        })
                    }
                    Some(Err(e)) => Err(e),
                    None => {
                        self.signals.stop.store(true, Ordering::Relaxed);
                        Err(CaptureError::Timeout)
                    }
                }
            }
        }
        let signals = Rc::new(Signals::default());
        let clock = FakeClock(Rc::new(Cell::new(0)));
        // Picture 1 on device 1, then the GPU goes away: its capture fails, and so does an open on it; device 2 works.
        let steps: Steps = Rc::new(std::cell::RefCell::new(VecDeque::from([
            Ok(1u32),
            Err(CaptureError::Reinit(
                "AcquireNextFrame: (0x887A0005)".into(),
            )),
        ])));
        let capture = || Cap {
            steps: steps.clone(),
            clock: FakeClock(clock.0.clone()),
            signals: signals.clone(),
        };
        let encoder = || RungEncoder {
            rung: Rung {
                codec: Codec::Avc,
                name: "NVIDIA H.264".into(),
                software: false,
            },
            fail_after: None,
            shown: 0,
            failure: None,
        };
        let remakes = Cell::new(0);
        let made_on = std::cell::RefCell::new(Vec::new());
        let mut sent = Vec::new();
        let mut enc = encoder();
        let r = climb_one_codec(
            1u32,
            capture(),
            &mut enc,
            (1920, 1080),
            &|d: &u32| format!("device {d}"),
            || {
                remakes.set(remakes.get() + 1);
                // The new device's pictures.
                steps.borrow_mut().extend([Ok(2), Ok(3)]);
                Ok((2u32, capture()))
            },
            |d: &u32| {
                if *d == 1 {
                    Err("DuplicateOutput: (0x887A0005)".to_string())
                } else {
                    Ok(capture())
                }
            },
            |d: &u32, _, broken: &[Rung]| {
                assert!(broken.is_empty(), "the rung is not broken by a lost GPU");
                made_on.borrow_mut().push(*d);
                Ok(encoder())
            },
            &clock,
            60,
            &signals,
            |p, _, _| sent.push((p.data[3], p.idr)),
        );
        assert!(r.is_ok(), "{r:?}");
        assert_eq!(remakes.get(), 1);
        assert_eq!(*made_on.borrow(), vec![2]);
        // Picture 1 before, 2 and 3 after on the new device, from a keyframe.
        assert_eq!(sent, vec![(1, true), (2, true), (3, false)]);
    }

    /// LUCH-43: a device removed while the picture is made (DuplicateOutput on it answers 0x887A0005) is made again
    /// a few times; any other failure, and the last try's, ends it.
    #[test]
    fn a_picture_made_on_a_lost_gpu_is_made_again() {
        let lost = "DuplicateOutput: The GPU device instance has been suspended. (0x887A0005)";
        let n = Cell::new(0);
        let r = remake_while_lost(4, Duration::ZERO, || {
            n.set(n.get() + 1);
            if n.get() < 3 {
                Err(lost.to_string())
            } else {
                Ok(n.get())
            }
        });
        assert_eq!(r, Ok(3));
        n.set(0);
        let r: Result<(), String> = remake_while_lost(4, Duration::ZERO, || {
            n.set(n.get() + 1);
            Err(lost.to_string())
        });
        assert_eq!((r.unwrap_err().as_str(), n.get()), (lost, 4));
        n.set(0);
        let r: Result<(), String> = remake_while_lost(4, Duration::ZERO, || {
            n.set(n.get() + 1);
            Err("monitor 1: not attached".to_string())
        });
        assert_eq!(
            (r.unwrap_err().as_str(), n.get()),
            ("monitor 1: not attached", 1)
        );
    }

    /// The GPU went away mid-show (a driver reset, DXGI_ERROR_DEVICE_REMOVED, an eGPU unplugged): the picture's device
    /// is made again, and what the start read off it (the GPU's maker, where the screen is) is read again with it, so
    /// the next rung, the reports and the TV's input go by the new one. Any other failure keeps the device as it is.
    #[test]
    fn a_lost_gpu_is_read_again_with_its_new_device() {
        #[derive(Debug, PartialEq)]
        struct Pic {
            vendor: &'static str,
            geo: (i32, i32, i32, i32),
        }
        let pic = std::cell::RefCell::new(Pic {
            vendor: "Nvidia",
            geo: (0, 0, 3840, 2160),
        });
        let unplugged = || {
            Ok(Pic {
                vendor: "Intel",
                geo: (-1920, 0, 1920, 1080),
            })
        };
        let broke = |why: &str| crate::ladder::Failed::MidShow(why.to_string());
        let never = || -> Result<Pic, String> { panic!("not made again") };
        assert_eq!(
            renew_lost(&broke("encode: 0x80004005 unspecified"), &pic, never),
            Ok(false)
        );
        assert_eq!(
            renew_lost(
                &crate::ladder::Failed::AtStart("0x887A0005".into()),
                &pic,
                never
            ),
            Ok(false)
        );
        assert_eq!(pic.borrow().vendor, "Nvidia");
        assert_eq!(
            renew_lost(&broke("ProcessInput: 0x887A0005 removed"), &pic, unplugged),
            Ok(true)
        );
        assert_eq!(
            *pic.borrow(),
            Pic {
                vendor: "Intel",
                geo: (-1920, 0, 1920, 1080)
            }
        );
        // No device to be had: the show ends with why, the old one is not kept as if it worked.
        assert_eq!(
            renew_lost(
                &broke("0x887A0007 reset"),
                &pic,
                || Err("no monitor".into())
            ),
            Err("no monitor".to_string())
        );
    }
    use std::collections::VecDeque;
    use std::rc::Rc;

    /// A clock the fake capture moves forward.
    #[derive(Clone, Default)]
    struct FakeClock(Rc<Cell<u64>>);
    impl Clock for FakeClock {
        fn now_us(&self) -> u64 {
            self.0.get()
        }
    }

    enum Step {
        Frame(u32, u64),
        Timeout,
        Reinit,
        Resize,
        /// A picture of another size than the capture said when it opened.
        Turned(u32, u64),
        Closed,
        Fatal,
    }

    struct FakeCapture {
        steps: Rc<std::cell::RefCell<VecDeque<Step>>>,
        clock: FakeClock,
        signals: Rc<Signals>,
        size: (u32, u32),
        /// The mode the next open sees.
        mode: Rc<Cell<(u32, u32)>>,
        hidden: bool,
    }

    impl Capture for FakeCapture {
        type Frame = u32;
        fn size(&self) -> (u32, u32) {
            self.size
        }
        fn shown(&self) -> bool {
            !self.hidden
        }
        fn next(&mut self, timeout: Duration) -> Result<Captured<u32>, CaptureError> {
            let step = self.steps.borrow_mut().pop_front();
            match step {
                Some(Step::Turned(id, at)) => {
                    self.size = (self.size.1, self.size.0);
                    self.clock.0.set(at + 3000);
                    Ok(Captured {
                        frame: id,
                        captured_us: at,
                    })
                }
                Some(Step::Frame(id, at)) => {
                    self.clock.0.set(at + 3000); // 3 ms to encode
                    Ok(Captured {
                        frame: id,
                        captured_us: at,
                    })
                }
                Some(Step::Timeout) => {
                    self.clock
                        .0
                        .set(self.clock.0.get() + timeout.as_micros() as u64);
                    Err(CaptureError::Timeout)
                }
                Some(Step::Reinit) => Err(CaptureError::Reinit("ACCESS_LOST".into())),
                Some(Step::Resize) => {
                    self.mode.set((1280, 720));
                    Err(CaptureError::Reinit("mode change".into()))
                }
                Some(Step::Closed) => Err(CaptureError::Ended("the window was closed".into())),
                Some(Step::Fatal) => Err(CaptureError::Fatal("device removed".into())),
                None => {
                    self.signals.stop.store(true, Ordering::Relaxed);
                    Err(CaptureError::Timeout)
                }
            }
        }
    }

    /// The sizes its pictures were said to come at, in order.
    #[derive(Default)]
    struct FakeEncoder(Vec<(u32, u32)>);
    impl Encoder for FakeEncoder {
        type Frame = u32;
        fn name(&self) -> &str {
            "fake"
        }
        fn encode(&mut self, frame: &u32, idr: bool) -> Result<Packet, String> {
            Ok(Packet {
                data: frame.to_be_bytes().to_vec(),
                idr,
            })
        }
        fn new_input(&mut self, size: (u32, u32)) -> Result<(), String> {
            self.0.push(size);
            Ok(())
        }
        /// Frame 0 stands for an access unit of parameter sets alone.
        fn picture(&self, p: &Packet) -> bool {
            p.data != [0, 0, 0, 0]
        }
    }

    /// The capture sizes the encoder was told of, in order.
    type Sizes = Vec<(u32, u32)>;
    /// Frame id, idr, capture time, host latency.
    type Sent = (u32, bool, u64, u16);
    /// After how many packets to do what to the signals.
    type Midway<'a> = Option<(usize, &'a dyn Fn(&Signals))>;

    /// What was sent, and how often the capture was opened.
    fn run(steps: Vec<Step>, mid: Midway) -> (Result<Counts, String>, Vec<Sent>, usize) {
        let (r, sent, opened, _) = run_sized(steps, mid);
        (r, sent, opened)
    }

    /// `run`, with the sizes the encoder was told of.
    fn run_sized(
        steps: Vec<Step>,
        mid: Midway,
    ) -> (Result<Counts, String>, Vec<Sent>, usize, Sizes) {
        run_with(steps, mid, false)
    }

    /// `run_sized`, with what is shared `hidden` (the window minimized, the screen off) all along.
    fn run_with(
        steps: Vec<Step>,
        mid: Midway,
        hidden: bool,
    ) -> (Result<Counts, String>, Vec<Sent>, usize, Sizes) {
        let clock = FakeClock::default();
        let signals = Rc::new(Signals::default());
        let steps = Rc::new(std::cell::RefCell::new(VecDeque::from(steps)));
        let opened = Rc::new(Cell::new(0usize));
        let (c, s, st, o) = (
            clock.clone(),
            signals.clone(),
            steps.clone(),
            opened.clone(),
        );
        let mode = Rc::new(Cell::new((1920, 1080)));
        let open = move || {
            o.set(o.get() + 1);
            Ok(FakeCapture {
                steps: st.clone(),
                clock: c.clone(),
                signals: s.clone(),
                size: mode.get(),
                mode: mode.clone(),
                hidden,
            })
        };
        let mut sent = Vec::new();
        let mut enc = FakeEncoder::default();
        let r = pump(open, &mut enc, &clock, 60, &signals, |p, at, host| {
            sent.push((
                u32::from_be_bytes(p.data[..4].try_into().unwrap()),
                p.idr,
                at,
                host,
            ));
            if let Some((n, f)) = mid {
                if sent.len() == n {
                    f(&signals);
                }
            }
        });
        (r, sent, opened.get(), enc.0)
    }

    /// `pump` over `steps`, the capture's opens after the first failing with each of `opens` in turn.
    fn run_reopening(
        steps: Vec<Step>,
        opens: Vec<&'static str>,
    ) -> (Result<Counts, String>, Vec<(u32, bool)>, usize) {
        let clock = FakeClock::default();
        let signals = Rc::new(Signals::default());
        let steps = Rc::new(std::cell::RefCell::new(VecDeque::from(steps)));
        let opened = Rc::new(Cell::new(0usize));
        let (c, s, o) = (clock.clone(), signals.clone(), opened.clone());
        let mode = Rc::new(Cell::new((1920, 1080)));
        let mut opens = VecDeque::from(opens);
        let open = move || {
            o.set(o.get() + 1);
            if o.get() > 1 {
                if let Some(e) = opens.pop_front() {
                    return Err(e.to_string());
                }
            }
            Ok(FakeCapture {
                steps: steps.clone(),
                clock: c.clone(),
                signals: s.clone(),
                size: mode.get(),
                mode: mode.clone(),
                hidden: false,
            })
        };
        let mut sent = Vec::new();
        let mut enc = FakeEncoder::default();
        let r = pump(open, &mut enc, &clock, 60, &signals, |p, _, _| {
            sent.push((u32::from_be_bytes(p.data[..4].try_into().unwrap()), p.idr));
        });
        (r, sent, opened.get())
    }

    /// LUCH-75: a UAC prompt or the lock screen takes the screen mid-show ("DuplicateOutput: Access is denied"). The
    /// show does not end: its last picture goes on until the capture opens again, then the new one from an IDR.
    #[test]
    fn a_screen_out_of_reach_mid_show_is_waited_for_with_the_last_picture() {
        let denied = "DuplicateOutput: Access is denied. (0x80070005)";
        let (r, sent, opened) = run_reopening(
            vec![Step::Frame(1, 0), Step::Reinit, Step::Frame(2, 900_000)],
            vec![denied, denied],
        );
        let counts = r.unwrap();
        assert_eq!(
            sent,
            vec![(1, true), (1, false), (1, false), (2, true)],
            "the last picture while away, the new capture's from an IDR"
        );
        assert_eq!(opened, 4, "the start, two refused, the one that opened");
        assert_eq!((counts.away, counts.reopened, counts.repeated), (1, 1, 2));
    }

    /// Any other failure to open the capture again still ends the show with its error.
    #[test]
    fn a_capture_that_cannot_be_opened_again_for_another_reason_ends_the_show() {
        let (r, sent, opened) = run_reopening(
            vec![Step::Frame(1, 0), Step::Reinit, Step::Frame(2, 900_000)],
            vec!["DuplicateOutput: … (0x887A0005)"],
        );
        assert_eq!(r.unwrap_err(), "DuplicateOutput: … (0x887A0005)");
        assert_eq!((sent, opened), (vec![(1, true)], 2));
    }

    #[test]
    fn the_first_frame_is_an_idr_and_latency_is_capture_to_encoded() {
        let (r, sent, _) = run(vec![Step::Frame(1, 0), Step::Frame(2, 16_667)], None);
        assert_eq!(r.unwrap().encoded, 2);
        assert_eq!(sent, vec![(1, true, 0, 30), (2, false, 16_667, 30)]);
    }

    #[test]
    fn a_keyframe_request_makes_the_next_frame_an_idr() {
        let steps = (0..4).map(|i| Step::Frame(i, i as u64 * 16_667)).collect();
        let ask = |s: &Signals| s.want_idr.store(true, Ordering::Relaxed);
        let (_, sent, _) = run(steps, Some((2, &ask)));
        let idr: Vec<bool> = sent.iter().map(|s| s.1).collect();
        assert_eq!(idr, vec![true, false, true, false]);
    }

    #[test]
    fn a_still_screen_sends_the_last_picture_again() {
        let (r, sent, _) = run(vec![Step::Frame(7, 0), Step::Timeout, Step::Timeout], None);
        assert_eq!(r.unwrap().repeated, 2);
        assert_eq!(sent.iter().map(|s| s.0).collect::<Vec<_>>(), vec![7, 7, 7]);
        assert!(sent[2].2 > sent[1].2, "a repeat is stamped when it is sent");
    }

    #[test]
    fn nothing_is_sent_before_the_first_picture() {
        let (r, sent, _) = run(vec![Step::Timeout, Step::Timeout], None);
        assert_eq!(r.unwrap().encoded, 0);
        assert!(sent.is_empty());
    }

    /// LUCH-3: a show that gets no first picture with the screen on is nudged (the capture opened again, a keyframe
    /// asked for) after 3 s, then every 2 s, and after 3 nudges it breaks so the ladder's next rung goes on.
    #[test]
    fn no_captured_picture_is_waited_for_not_held_against_the_encoder() {
        // The encoder was never given a picture: nothing of it is the encoder's to break for (no refusal kept, no
        // encoder warning, no software rung tried every 9 s).
        let steps = (0..400).map(|_| Step::Timeout).collect();
        let (r, sent, opened) = run(steps, None);
        assert_eq!(r.unwrap().encoded, 0);
        assert!(sent.is_empty());
        assert_eq!(opened, 1);
    }

    /// The deadline counts from the first picture the encoder was given, not from the show's start.
    #[test]
    fn the_first_picture_is_waited_for_from_the_first_picture_given() {
        let mut steps: Vec<Step> = (0..200).map(|_| Step::Timeout).collect();
        // 6.6 s with nothing captured, then pictures of parameter sets alone every 33 ms, for 2.5 s.
        steps.extend((0..75).map(|i| Step::Frame(0, 7_000_000 + i * 33_333)));
        let (r, sent, _, _) = run_with(steps, None, false);
        assert_eq!(
            r.unwrap().encoded,
            75,
            "not broken: 2.5 s since the first picture given"
        );
        assert_eq!(sent.iter().filter(|s| s.1).count(), 1, "no nudge yet");
    }

    /// The time the screen is off or the shared window hidden counts for nothing: nothing new is drawn then.
    #[test]
    fn no_first_picture_while_hidden_is_waited_for() {
        let steps = (0..400).map(|_| Step::Timeout).collect();
        let (r, _, opened, _) = run_with(steps, None, true);
        assert_eq!(r.unwrap().encoded, 0);
        assert_eq!(opened, 1);
    }

    /// Packets of parameter sets alone are no first picture: the encoder is asked for keyframes, then broken.
    #[test]
    fn parameter_sets_alone_are_no_first_picture() {
        let steps = (0..400).map(|i| Step::Frame(0, i * 33_333)).collect();
        let (r, sent, _, _) = run_with(steps, None, false);
        assert_eq!(r.unwrap_err(), crate::ladder::no_first_picture());
        // The fake's frame 0 has no picture in it; three more keyframes were asked for after the first.
        assert_eq!(sent.iter().filter(|s| s.1).count(), 4, "{:?}", &sent[..4]);
    }

    #[test]
    fn pictures_above_the_session_rate_are_skipped() {
        // 240 Hz for a quarter second.
        let steps = (0..60).map(|i| Step::Frame(i, i as u64 * 4_167)).collect();
        let (r, sent, _) = run(steps, None);
        let c = r.unwrap();
        assert!((14..=16).contains(&sent.len()), "{}", sent.len());
        assert_eq!(c.skipped as usize + sent.len(), 60);
    }

    #[test]
    fn a_lost_capture_is_opened_again_and_restarts_with_an_idr() {
        let steps = vec![
            Step::Frame(1, 0),
            Step::Frame(2, 16_667),
            Step::Reinit,
            Step::Timeout, // nothing to repeat: the old picture is from the old capture
            Step::Frame(3, 600_000),
        ];
        let (r, sent, opened, sizes) = run_sized(steps, None);
        assert_eq!(opened, 2);
        assert_eq!(r.unwrap().reopened, 1);
        assert_eq!(
            sizes,
            [(1920, 1080)],
            "the encoder starts again from the new capture"
        );
        assert_eq!(
            sent.iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(),
            vec![(1, true), (2, false), (3, true)]
        );
    }

    /// LUCH-EE: a turned monitor's mode says 1080x1920, its pictures are 1920x1080, and the video processor made for
    /// the mode refuses them. The encoder is told the pictures' size before it gets the first one, once.
    #[test]
    fn pictures_of_another_size_than_the_mode_says_reach_the_encoder_at_their_own() {
        let steps = vec![
            Step::Turned(1, 0),
            Step::Frame(2, 16_667),
            Step::Timeout,
            Step::Frame(3, 600_000),
        ];
        let (r, sent, opened, sizes) = run_sized(steps, None);
        r.unwrap();
        assert_eq!(opened, 1, "the capture stays open");
        assert_eq!(sizes, [(1080, 1920)]);
        assert_eq!(
            sent.iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(),
            vec![(1, true), (2, false), (2, false), (3, false)]
        );
    }

    /// A picture the pace leaves out may be the one of a new size: repeated later, it is the encoder's at that size.
    #[test]
    fn a_left_out_picture_of_a_new_size_is_repeated_at_it() {
        let steps = vec![Step::Frame(1, 0), Step::Turned(2, 1_000), Step::Timeout];
        let (r, sent, _, sizes) = run_sized(steps, None);
        assert_eq!(r.unwrap().skipped, 1);
        assert_eq!(sizes, [(1080, 1920)]);
        assert_eq!(sent.iter().map(|s| s.0).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn a_new_screen_size_goes_on_in_the_same_stream_from_an_idr() {
        let steps = vec![
            Step::Frame(1, 0),
            Step::Frame(2, 16_667),
            Step::Resize,
            Step::Frame(3, 600_000),
            Step::Frame(4, 616_667),
        ];
        let (r, sent, opened, sizes) = run_sized(steps, None);
        assert_eq!(r.unwrap().reopened, 1);
        assert_eq!(opened, 2);
        assert_eq!(sizes, [(1280, 720)], "the encoder takes the new size");
        assert_eq!(
            sent.iter().map(|s| (s.0, s.1)).collect::<Vec<_>>(),
            vec![(1, true), (2, false), (3, true), (4, false)]
        );
    }

    #[test]
    fn a_closed_window_ends_the_session_as_a_stop() {
        let (r, sent, _) = run(vec![Step::Frame(1, 0), Step::Closed], None);
        assert_eq!(r.unwrap().encoded, 1);
        assert_eq!(sent.len(), 1);
    }

    #[test]
    fn a_fatal_error_ends_the_session() {
        let (r, sent, _) = run(vec![Step::Frame(1, 0), Step::Fatal], None);
        assert_eq!(r.unwrap_err(), "device removed");
        assert_eq!(sent.len(), 1);
    }

    /// An encoder of a ladder for `climb`: it names its rung, and fails (or refuses its first picture) as told.
    struct RungEncoder {
        rung: crate::ladder::Rung,
        /// Fails on the picture after this many (0: refuses the first).
        fail_after: Option<u64>,
        shown: u64,
        failure: Option<String>,
    }

    impl Encoder for RungEncoder {
        type Frame = u32;
        fn name(&self) -> &str {
            &self.rung.name
        }
        fn encode(&mut self, frame: &u32, idr: bool) -> Result<Packet, String> {
            if self.fail_after == Some(self.shown) {
                let e = format!("ProcessInput: {} gave up (0x8000FFFF)", self.rung.name);
                self.failure = Some(e.clone());
                return Err(e);
            }
            self.shown += 1;
            let mut data = frame.to_be_bytes().to_vec();
            data.extend(self.rung.name.bytes());
            Ok(Packet { data, idr })
        }
        fn new_input(&mut self, _: (u32, u32)) -> Result<(), String> {
            Ok(())
        }
    }

    impl OnRung for RungEncoder {
        fn rung(&self) -> crate::ladder::Rung {
            self.rung.clone()
        }
        fn started(&self) -> bool {
            self.shown > 0
        }
        fn failure(&self) -> Option<&str> {
            self.failure.as_deref()
        }
    }

    /// Datagrams as their numbers on the wire.
    struct Wire(Rc<std::cell::RefCell<Vec<(u32, u32)>>>);
    impl crate::tx::Datagram for Wire {
        fn send(&self, b: &[u8]) -> std::io::Result<usize> {
            let (h, _) = luch_proto::wire::Header::parse(b).unwrap();
            self.0.borrow_mut().push((h.seq, h.pts_us));
            Ok(b.len())
        }
    }

    /// What a climbing show did: each picture sent (id, keyframe, encoder), and each new start's words.
    struct Climbed {
        result: Result<Counts, String>,
        /// Each picture's number on the wire, and the encoder it came from.
        seqs: Vec<(u32, String)>,
        /// Each picture's time on the wire.
        pts: Vec<u32>,
        sent: Vec<(u32, bool, String)>,
        starts: Vec<String>,
        tried: Vec<Vec<String>>,
    }

    /// A show of `frames` pictures down a ladder of (codec, name, fails after) rungs, the first one already started
    /// as a session's is.
    fn climbing(rungs: &[(crate::codec::Codec, &str, Option<u64>)], frames: u32) -> Climbed {
        climbing_sized(rungs, frames, &|_| (1920, 1080))
    }

    /// The same, each rung's picture `size`d by it.
    fn climbing_sized(
        rungs: &[(crate::codec::Codec, &str, Option<u64>)],
        frames: u32,
        size: &dyn Fn(&crate::ladder::Rung) -> (u32, u32),
    ) -> Climbed {
        use crate::ladder::Rung;
        let make = |k: usize| RungEncoder {
            rung: Rung {
                codec: rungs[k].0,
                name: rungs[k].1.to_string(),
                software: false,
            },
            fail_after: rungs[k].2,
            shown: 0,
            failure: None,
        };
        let signals = Rc::new(Signals::default());
        let clock = FakeClock::default();
        let steps = Rc::new(std::cell::RefCell::new(
            (1..=frames)
                .map(|i| Step::Frame(i, i as u64 * 16_667))
                .collect::<VecDeque<_>>(),
        ));
        let mut sent: Vec<(u32, bool, String)> = Vec::new();
        let mut starts = Vec::new();
        let mut tried = Vec::new();
        let mut enc = make(0);
        // The stream the pictures go out on: one per start, as a session's is.
        let wire_seqs = Rc::new(std::cell::RefCell::new(Vec::new()));
        let stream = PerStart::default();
        let result = climb(
            &mut enc,
            size,
            &|| "Nvidia".into(),
            &|| false,
            |enc| {
                let (c, s, st) = (clock.clone(), signals.clone(), steps.clone());
                let open = move || {
                    Ok(FakeCapture {
                        steps: st.clone(),
                        clock: c.clone(),
                        signals: s.clone(),
                        size: (1920, 1080),
                        mode: Rc::new(Cell::new((1920, 1080))),
                        hidden: false,
                    })
                };
                let mut tx = stream.get(|| {
                    Ok(crate::tx::Tx::new(
                        Wire(wire_seqs.clone()),
                        luch_proto::wire::KIND_VIDEO,
                    ))
                })?;
                pump(open, enc, &clock, 60, &signals, |p, at, _| {
                    let id = u32::from_be_bytes(p.data[..4].try_into().unwrap());
                    tx.send_frame(&p.data, 0, at, 0);
                    sent.push((id, p.idr, String::from_utf8_lossy(&p.data[4..]).into()));
                })
            },
            |_, skip| {
                NEXTS.with(|n| n.set(n.get() + 1));
                tried.push(skip.iter().map(|r| r.name.clone()).collect());
                (1..rungs.len())
                    .map(make)
                    .find(|e| !skip.contains(&e.rung) && e.rung != make(0).rung)
                    .ok_or_else(|| "no encoder started: none left".to_string())
            },
            |enc, said| {
                starts.push(format!("{} / {said}", enc.rung.name));
                stream.renew();
                Ok(())
            },
        );
        let seqs = wire_seqs
            .borrow()
            .iter()
            .zip(&sent)
            .map(|((n, _), s)| (*n, s.2.clone()))
            .collect();
        let pts = wire_seqs.borrow().iter().map(|(_, p)| *p).collect();
        Climbed {
            result,
            seqs,
            pts,
            sent,
            starts,
            tried,
        }
    }

    #[test]
    fn an_encoder_that_breaks_mid_show_hands_over_to_the_next_rung() {
        use crate::codec::Codec::{Avc, Hevc};
        let c = climbing(
            &[
                (Hevc, "A HEVC", Some(3)),
                (Hevc, "B HEVC", Some(2)),
                (Avc, "C H.264", None),
            ],
            10,
        );
        assert!(c.result.is_ok(), "{:?}", c.result);
        let by: Vec<(u32, bool, &str)> = c
            .sent
            .iter()
            .map(|(i, k, e)| (*i, *k, e.as_str()))
            .collect();
        assert_eq!(
            by,
            [
                (1, true, "A HEVC"),
                (2, false, "A HEVC"),
                (3, false, "A HEVC"),
                // Picture 4 broke A: B, the same codec, goes on in the same stream from a keyframe.
                (5, true, "B HEVC"),
                (6, false, "B HEVC"),
                // Picture 7 broke B: H.264 after a new start.
                (8, true, "C H.264"),
                (9, false, "C H.264"),
                (10, false, "C H.264"),
            ]
        );
        assert_eq!(
            c.starts,
            ["C H.264 / start again with video/avc 1920x1080: B HEVC broke mid-show"],
            "a new start for a new codec only"
        );
        // What broke is left out of the rest of the session.
        assert_eq!(c.tried, [vec!["A HEVC"], vec!["A HEVC", "B HEVC"]]);
    }

    /// A rung that goes on in the same stream carries on its numbers: a sealed stream never takes one twice under
    /// its key (PROTOCOL.md 4), and the receiver sees no number go back. After a new start they begin anew.
    /// `climbing` holds its stream as win/mod.rs's mirroring does (PerStart, renewed by the new start): that wiring
    /// is Windows only, so this covers a copy of it.
    #[test]
    fn a_handover_in_the_same_stream_keeps_its_numbers() {
        use crate::codec::Codec::{Avc, Hevc};
        let c = climbing(
            &[
                (Hevc, "A HEVC", Some(3)),
                (Hevc, "B HEVC", Some(2)),
                (Avc, "C H.264", None),
            ],
            10,
        );
        assert!(c.result.is_ok(), "{:?}", c.result);
        let seqs: Vec<(u32, &str)> = c.seqs.iter().map(|(n, e)| (*n, e.as_str())).collect();
        assert_eq!(
            seqs,
            [
                (0, "A HEVC"),
                (1, "A HEVC"),
                (2, "A HEVC"),
                (3, "B HEVC"),
                (4, "B HEVC"),
                (0, "C H.264"),
                (1, "C H.264"),
                (2, "C H.264"),
            ]
        );
        // The pictures' times go on across every handover: one clock for the session, never back to 0.
        assert!(c.pts.windows(2).all(|p| p[0] < p[1]), "{:?}", c.pts);
    }

    thread_local! {
        /// How many times the ladder asked for its next rung, in this test's thread.
        static NEXTS: Cell<u32> = const { Cell::new(0) };
    }

    /// The next rung on a screen of another size (the picture on a new device after the GPU went away, onto another
    /// monitor): sized by the screen as it is then, every rung is, the one that broke too. The receiver was told the
    /// old size, so the next rung starts again at the new one, even of the same codec.
    #[test]
    fn a_screen_of_another_size_after_the_next_rung_starts_again() {
        use crate::codec::Codec::Avc;
        NEXTS.with(|n| n.set(0));
        let c = climbing_sized(
            &[(Avc, "A H.264", Some(2)), (Avc, "B H.264", None)],
            5,
            &|_| {
                if NEXTS.with(|n| n.get()) == 0 {
                    (1920, 1080)
                } else {
                    (1280, 720)
                }
            },
        );
        assert!(c.result.is_ok(), "{:?}", c.result);
        assert_eq!(
            c.starts,
            ["B H.264 / start again with video/avc 1280x720: A H.264 broke mid-show"]
        );
    }

    /// The next rung of the same codec at another size (the software encoder's smaller picture): the receiver starts
    /// again, at that size, as for another codec.
    #[test]
    fn the_next_rung_of_another_size_starts_again() {
        use crate::codec::Codec::Avc;
        let c = climbing_sized(
            &[(Avc, "A H.264", Some(2)), (Avc, "S H.264 (software)", None)],
            5,
            &|r| {
                if r.name.contains("software") {
                    (1280, 720)
                } else {
                    (1920, 1080)
                }
            },
        );
        assert!(c.result.is_ok(), "{:?}", c.result);
        assert_eq!(
            c.starts,
            ["S H.264 (software) / start again with video/avc 1280x720: A H.264 broke mid-show"]
        );
    }

    #[test]
    fn a_show_whose_every_encoder_broke_ends_naming_each() {
        use crate::codec::Codec::Avc;
        let c = climbing(&[(Avc, "A H.264", Some(2)), (Avc, "B H.264", Some(1))], 10);
        let e = c.result.unwrap_err();
        assert!(
            e.contains("H.264 with A H.264: ProcessInput: A H.264 gave up"),
            "{e}"
        );
        assert!(
            e.contains("H.264 with B H.264: ProcessInput: B H.264 gave up"),
            "{e}"
        );
        assert_eq!(c.sent.len(), 3);
        assert!(c.starts.is_empty());
    }

    #[test]
    fn an_encoder_that_refuses_its_first_picture_still_hands_over_at_the_start() {
        use crate::codec::Codec::{Av1, Avc};
        let c = climbing(
            &[
                (Av1, "Refusing AV1 (test)", Some(0)),
                (Avc, "D H.264", None),
            ],
            3,
        );
        assert!(c.result.is_ok(), "{:?}", c.result);
        assert_eq!(
            c.starts,
            ["D H.264 / start again with video/avc 1920x1080: Refusing AV1 (test) refused at start"]
        );
        assert_eq!(c.sent.iter().map(|s| s.0).collect::<Vec<_>>(), [2, 3]);
        assert!(c.sent[0].1, "from a keyframe");
    }

    /// No rung takes over from one that refused at the start: the show's error says it was the encoder.
    #[test]
    fn a_refusal_with_nothing_after_it_is_the_encoders_error() {
        use crate::codec::Codec::Av1;
        let c = climbing(&[(Av1, "Refusing AV1 (test)", Some(0))], 3);
        let e = c.result.unwrap_err();
        assert!(e.starts_with("encoder: no encoder started"), "{e}");
    }

    #[test]
    fn a_failure_of_the_capture_ends_the_show_as_before() {
        let signals = Signals::default();
        let mut enc = RungEncoder {
            rung: crate::ladder::Rung {
                codec: crate::codec::Codec::Avc,
                name: "E H.264".into(),
                software: false,
            },
            fail_after: None,
            shown: 1,
            failure: None,
        };
        let mut stepped = false;
        let r = climb(
            &mut enc,
            &|_| (1920, 1080),
            &|| "Nvidia".into(),
            &|| signals.stop.load(Ordering::Relaxed),
            |_| Err("AcquireNextFrame: (0x887A0026)".to_string()),
            |_, _| {
                stepped = true;
                Err("none".to_string())
            },
            |_, _| Ok(()),
        );
        assert_eq!(r.unwrap_err(), "AcquireNextFrame: (0x887A0026)");
        assert!(!stepped);
    }
}
