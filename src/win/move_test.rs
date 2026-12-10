//! A screen moved to another TV on a real Windows desktop (PROTOCOL.md 4p): two sessions of this PC's screen, each
//! with its own Desktop Duplication and encoder, to Luch receivers of this crate run here over loopback, with no
//! window and no question on the screen. Ignored: it needs the logged-in desktop (`cargo test -- --ignored`).

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use luch_proto::msg::Welcome;

use crate::handover::{mirror, End};
use crate::pipeline::Signals;
use crate::receiver::media::{AudioOut, VideoOut};
use crate::receiver::{caps, Answer, Config, Host, Prompt, Receiver, Start};

/// A receiver whose person answers the Allow after `after`, and whose screen counts the pictures.
struct Tv {
    name: String,
    answer: Answer,
    after: Duration,
    pictures: Pictures,
}

/// When each picture came.
type Pictures = Arc<Mutex<Vec<Instant>>>;

struct Answered(Answer, Instant);

impl Prompt for Answered {
    fn answer(&self) -> Option<Answer> {
        (Instant::now() >= self.1).then_some(self.0)
    }
}

struct Counted(Pictures);

impl VideoOut for Counted {
    fn frame(&mut self, _au: &[u8], _idr: bool) -> Result<bool, String> {
        self.0.lock().unwrap().push(Instant::now());
        Ok(true)
    }
    fn idle(&mut self) -> Option<&'static str> {
        None
    }
    fn decoder(&self) -> String {
        "counted".into()
    }
}

impl Host for Tv {
    fn caps(&self) -> Welcome {
        caps::of(&[], &[crate::codec::Codec::Avc], (1920, 1080, 60), false)
    }
    fn ask_allow(&self, _who: &str) -> Box<dyn Prompt> {
        Box::new(Answered(self.answer, Instant::now() + self.after))
    }
    fn show_code(&self, _who: &str, _code: &str) -> Box<dyn Prompt> {
        Box::new(Answered(Answer::Deny, Instant::now()))
    }
    fn video(&self, _s: &Start) -> Result<Box<dyn VideoOut>, String> {
        Ok(Box::new(Counted(self.pictures.clone())))
    }
    fn audio(&self, _s: &Start) -> Result<Box<dyn AudioOut>, String> {
        Err("no sound here".into())
    }
    fn event(&self, e: crate::receiver::Event) {
        println!("[{:>6} ms] {}: {e:?}", since(), self.name);
    }
}

/// Milliseconds since the first call, for lining up the receivers' events with the sessions'.
fn since() -> u128 {
    static T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    T0.get_or_init(Instant::now).elapsed().as_millis()
}

fn tv(name: &str, answer: Answer, after: Duration) -> (Receiver, Pictures) {
    let pictures = Pictures::default();
    let dir = std::env::temp_dir().join(format!("luch-move-test-{name}-{}", std::process::id()));
    let r = Receiver::start(
        Config {
            id: format!("00000000-0000-4000-8000-00000000000{}", name.len() % 10),
            name: name.into(),
            model: "Test".into(),
            port: 0,
            tls_port: 0,
            media_port: 0,
            dir,
        },
        Arc::new(Tv {
            name: name.into(),
            answer,
            after,
            pictures: pictures.clone(),
        }),
    )
    .unwrap();
    (r, pictures)
}

/// A session of the whole screen, no sound, to `r` as a guest (its plain port's Allow), on its own thread; its end
/// kept as the tray keeps it.
fn session(
    r: &Receiver,
    name: &str,
    handover: bool,
) -> (Arc<Signals>, Arc<End>, std::thread::JoinHandle<()>) {
    let o = crate::cli::Options {
        to: SocketAddr::from((Ipv4Addr::LOCALHOST, r.port())),
        // loopback alone, here and on the receivers: no firewall question on the screen
        from: Some(Ipv4Addr::LOCALHOST.into()),
        output: 0,
        codec: String::new(),
        size: None,
        quality: None,
        kbps: 0,
        watch_device: false,
        receiver_id: String::new(),
        receiver_name: name.into(),
        tls_port: 0,
        guest: true,
        sound: false,
        sound_format: crate::sound_format::Choice::Auto,
        input: false,
        window: None,
        latency: false,
    };
    let (signals, end) = (Arc::new(Signals::default()), Arc::new(End::default()));
    // A move's new session, as the tray starts it (moving_from): it may start while the old one holds the monitor.
    signals.handover.store(handover, Ordering::Relaxed);
    let (s, e) = (signals.clone(), end.clone());
    let run = std::thread::spawn(move || {
        println!("[{:>6} ms] {}: session starts", since(), o.receiver_name);
        let r = super::run_with(&o, s, &mut crate::control::Nobody);
        println!(
            "[{:>6} ms] {}: session ended: {r:?}",
            since(),
            o.receiver_name
        );
        *e.lock().unwrap() = Some(r.err());
    });
    (signals, end, run)
}

fn count(p: &Pictures) -> usize {
    p.lock().unwrap().len()
}

fn until(what: &str, within: Duration, ok: impl Fn() -> bool) {
    let t = Instant::now();
    while !ok() {
        assert!(t.elapsed() < within, "never: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn log(_t: Instant, what: &str) {
    println!("[{:>6} ms] {what}", since());
}

#[test]
#[ignore = "needs the logged-in Windows desktop"]
fn a_moved_screen_runs_alongside_the_old_one_until_the_new_tv_takes_it() {
    let t = Instant::now();
    let (a, a_pics) = tv("Living room TV", Answer::Allow, Duration::ZERO);
    // The new TV's person allows it after 3 s: both sessions capture this screen meanwhile.
    let (b, b_pics) = tv("Den", Answer::Allow, Duration::from_secs(3));
    let (c, c_pics) = tv("Kitchen TV", Answer::Deny, Duration::from_secs(1));

    let (old, old_end, old_run) = session(&a, "Living room TV", false);
    until("pictures on the old TV", Duration::from_secs(20), || {
        count(&a_pics) >= 30
    });
    log(
        t,
        &format!("old session on Living room TV: {} pictures", count(&a_pics)),
    );

    // Moved to Den: the old session goes on while Den asks its person.
    let (new, new_end, new_run) = session(&b, "Den", true);
    let watch = {
        let (new, new_end, old) = (new.clone(), new_end.clone(), old.clone());
        std::thread::spawn(move || {
            mirror(
                "Living room TV",
                "Den",
                &new,
                &new_end,
                &old,
                crate::handover::TIMEOUT,
            )
        })
    };
    let mut seen = Vec::new();
    while !new.started.load(Ordering::Relaxed) && !watch.is_finished() {
        seen.push((count(&a_pics), old.stop.load(Ordering::Relaxed)));
        log(
            t,
            &format!(
                "starting on Den; Living room TV at {} pictures",
                count(&a_pics)
            ),
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            old_end.lock().unwrap().is_none() || new.started.load(Ordering::Relaxed),
            "the old session ended before the new TV took it"
        );
    }
    assert!(seen.len() >= 4, "the new TV took it too soon: {seen:?}");
    assert!(seen.iter().all(|(_, stopped)| !stopped), "{seen:?}");
    assert!(
        seen.windows(2).all(|w| w[1].0 > w[0].0),
        "the old TV kept getting pictures while the new one started: {seen:?}"
    );
    let m = watch.join().unwrap();
    log(t, &format!("{} (ok: {})", m.words, m.ok));
    log(
        t,
        &format!(
            "the new session's end so far: {:?}",
            new_end.lock().unwrap()
        ),
    );
    assert_eq!((m.ok, m.words.as_str()), (true, "Moved to Den"));
    old_run.join().unwrap();
    log(
        t,
        &format!("old session ended: {:?}", old_end.lock().unwrap()),
    );
    assert!(old.moved.load(Ordering::Relaxed));
    let a_after = count(&a_pics);
    until("pictures on Den", Duration::from_secs(20), || {
        count(&b_pics) >= 30
    });
    // The screen on neither TV: from the old one's last picture to the new one's first.
    let blank = b_pics.lock().unwrap()[0]
        .saturating_duration_since(*a_pics.lock().unwrap().last().unwrap());
    log(
        t,
        &format!("blank between the TVs: {} ms", blank.as_millis()),
    );
    assert!(blank < Duration::from_secs(1), "{blank:?}");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(count(&a_pics), a_after, "nothing more to the old TV");
    log(
        t,
        &format!(
            "Den at {} pictures, Living room TV stays at {a_after}",
            count(&b_pics)
        ),
    );

    // Then moved to the Kitchen TV, whose person denies it: Den goes on as it was.
    let (k, k_end, k_run) = session(&c, "Kitchen TV", true);
    let asked = Instant::now();
    let m = mirror(
        "Den",
        "Kitchen TV",
        &k,
        &k_end,
        &new,
        crate::handover::TIMEOUT,
    );
    log(t, &format!("{} (ok: {})", m.words, m.ok));
    assert!(!m.ok);
    // The refusal is said as it comes (the person answers after 1 s), not when the move's time runs out.
    assert!(
        asked.elapsed() < Duration::from_secs(6),
        "{:?}",
        asked.elapsed()
    );
    assert!(m.words.contains("not allowed"), "{}", m.words);
    assert!(
        m.words.starts_with("Could not move to Kitchen TV: "),
        "{}",
        m.words
    );
    assert!(m.words.ends_with(". Still on Den."), "{}", m.words);
    k_run.join().unwrap();
    assert_eq!(count(&c_pics), 0);
    let before = count(&b_pics);
    std::thread::sleep(Duration::from_secs(1));
    assert!(count(&b_pics) > before + 10, "Den still gets pictures");
    assert!(!new.stop.load(Ordering::Relaxed));
    log(
        t,
        &format!("Den still on: {before} -> {} pictures", count(&b_pics)),
    );

    new.stop.store(true, Ordering::Relaxed);
    new_run.join().unwrap();
    log(t, &format!("ended: {:?}", new_end.lock().unwrap()));
    for r in [a, b, c] {
        r.stop();
    }
}

/// The whole monitor moved from a Luch receiver to a DLNA TV (a fake one of this crate, on loopback) that probes its
/// stream before Play and takes it only with a picture in it: the new session sends still black pictures while the
/// old one still captures the monitor, and the move lands.
#[test]
#[ignore = "needs the logged-in Windows desktop"]
fn a_monitor_moved_to_a_dlna_tv_that_probes_first_lands() {
    let t = Instant::now();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let fake = rt.block_on(crate::tvs::fake_dlna::FakeRenderer::start_quiet(36_000.0));
    fake.av.lock().unwrap().wants_picture = true;
    let d = rt
        .block_on(crate::tvs::ssdp::describe(&fake.location, None))
        .unwrap()
        .unwrap();
    let (a, a_pics) = tv("Living room TV", Answer::Allow, Duration::ZERO);
    let (old, _old_end, old_run) = session(&a, "Living room TV", false);
    until("pictures on the old TV", Duration::from_secs(20), || {
        count(&a_pics) >= 30
    });
    log(t, "old session on Living room TV");

    let new = Arc::new(Signals::default());
    new.handover.store(true, Ordering::Relaxed);
    let end = Arc::new(End::default());
    let run = {
        let (new, end, d) = (new.clone(), end.clone(), d.clone());
        std::thread::spawn(move || {
            let o = crate::cli::Options {
                to: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                from: Some(Ipv4Addr::LOCALHOST.into()),
                output: 0,
                codec: String::new(),
                size: None,
                quality: None,
                kbps: 0,
                watch_device: false,
                receiver_id: String::new(),
                receiver_name: d.name.clone(),
                tls_port: 0,
                guest: false,
                sound: false,
                sound_format: crate::sound_format::Choice::Auto,
                input: false,
                window: None,
                latency: false,
            };
            let r = (|| {
                let src = Arc::new(super::tvs::WinSource::new_as(&o, true)?);
                let opts = crate::tvs::show::Options {
                    sound: false,
                    sound_only: false,
                    kbps: 0,
                    sender_id: "0b6f6a3e-test".into(),
                    host: "Office PC".into(),
                    dir: std::env::temp_dir(),
                    cast_way: None,
                };
                crate::tvs::show::run(&d, &opts, src, Arc::new(Steps), new.clone())
            })();
            *end.lock().unwrap() = Some(r.err());
        })
    };
    let m = mirror(
        "Living room TV",
        &d.name,
        &new,
        &end,
        &old,
        crate::handover::TIMEOUT,
    );
    log(
        t,
        &format!(
            "{} (ok: {}); the DLNA TV did {:?}",
            m.words,
            m.ok,
            fake.actions()
        ),
    );
    assert!(m.ok, "{}: {:?}", m.words, end.lock().unwrap());
    old_run.join().unwrap();
    // The monitor's own capture took over from the stills: the session still runs past HELD_WAIT.
    log(t, "the DLNA TV plays");
    std::thread::sleep(super::dda::HELD_WAIT + Duration::from_secs(1));
    assert!(end.lock().unwrap().is_none(), "{:?}", end.lock().unwrap());
    assert!(!new.stop.load(Ordering::Relaxed));
    log(t, "the new session still runs on the monitor's capture");
    new.stop.store(true, Ordering::Relaxed);
    run.join().unwrap();
    log(t, &format!("ended: {:?}", end.lock().unwrap()));
    assert_eq!(*end.lock().unwrap(), Some(None));
    a.stop();
}

/// The steps of a session to a TV without Luch, logged.
struct Steps;

impl crate::tvs::show::Ui for Steps {
    fn step(&self, s: crate::tvs::show::Step) {
        eprintln!("[luch-win] {s:?}");
    }
    fn code(&self, _c: crate::tvs::show::Code) -> Option<String> {
        None
    }
}

/// A move called off once the new TV took it but before the old session let go of the monitor (Stop, another
/// start): the new session ends at once instead of waiting for the monitor, and the next start gets it.
#[test]
#[ignore = "needs the logged-in Windows desktop"]
fn a_move_called_off_as_it_lands_leaves_the_monitor_to_the_next_start() {
    let t = Instant::now();
    let (a, a_pics) = tv("Living room TV", Answer::Allow, Duration::ZERO);
    let (b, _b_pics) = tv("Den", Answer::Allow, Duration::ZERO);
    let (c, c_pics) = tv("Kitchen TV", Answer::Allow, Duration::ZERO);
    let (old, _old_end, old_run) = session(&a, "Living room TV", false);
    until("pictures on the old TV", Duration::from_secs(20), || {
        count(&a_pics) >= 30
    });
    let (new, new_end, new_run) = session(&b, "Den", true);
    until("Den took it", Duration::from_secs(20), || {
        new.started.load(Ordering::Relaxed)
    });
    // Called off as the tray does (stop_session): before the old one is stopped.
    new.moved.store(true, Ordering::Relaxed);
    new.stop.store(true, Ordering::Relaxed);
    let at = Instant::now();
    new_run.join().unwrap();
    log(
        t,
        &format!(
            "the called-off session ended in {} ms: {:?}",
            at.elapsed().as_millis(),
            new_end.lock().unwrap()
        ),
    );
    assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());
    assert!(!new.captured.load(Ordering::Relaxed));
    old.stop.store(true, Ordering::Relaxed);
    old_run.join().unwrap();
    let (next, _next_end, next_run) = session(&c, "Kitchen TV", false);
    until("pictures on the next TV", Duration::from_secs(20), || {
        count(&c_pics) >= 30
    });
    log(t, "the next start has the monitor");
    next.stop.store(true, Ordering::Relaxed);
    next_run.join().unwrap();
    for r in [a, b, c] {
        r.stop();
    }
}
