use super::*;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

const RATE: u32 = 48_000;

/// A little pseudo-random noise, the same each run.
fn noise(seed: &mut u64) -> f32 {
    *seed ^= *seed << 13;
    *seed ^= *seed >> 7;
    *seed ^= *seed << 17;
    ((*seed % 2001) as f32 / 1000.0 - 1.0) * 0.01
}

fn add(rec: &mut [f32], sig: &[f32], at: f64, gain: f32) {
    let start = at.round() as usize;
    for (i, v) in sig.iter().enumerate() {
        if let Some(x) = rec.get_mut(start + i) {
            *x += v * gain;
        }
    }
}

#[test]
fn the_fft_round_trips_and_finds_a_tone() {
    let f = Fft::new(64);
    let mut re: Vec<f64> = (0..64)
        .map(|i| (2.0 * std::f64::consts::PI * 5.0 * i as f64 / 64.0).cos())
        .collect();
    let orig = re.clone();
    let mut im = vec![0.0; 64];
    f.transform(&mut re, &mut im, false);
    assert!((re[5] - 32.0).abs() < 1e-9 && (re[59] - 32.0).abs() < 1e-9);
    f.transform(&mut re, &mut im, true);
    assert!(re.iter().zip(&orig).all(|(a, b)| (a - b).abs() < 1e-9));
}

#[test]
fn a_sweep_is_found_where_it_starts_before_its_echo() {
    let mut rec = vec![0f32; RATE as usize];
    let mut seed = 7u64;
    for x in rec.iter_mut() {
        *x = noise(&mut seed);
    }
    let s = sweep(RATE, F0, F1, 200.0, 0.3);
    add(&mut rec, &s, 12_345.4, 1.0);
    // A reflection, louder than the direct sound, 4 ms later.
    add(&mut rec, &s, 12_345.4 + 192.0, 1.4);
    let mut p = Probe::new(RATE);
    let a = p.find(&rec, 9_000, 30_000);
    assert!(a.trusted, "{a:?}");
    assert!((a.at - 12_345.4).abs() < 0.6, "{a:?}");
    let m = p.measure(&rec, &[12_300.0], BEFORE_MS, AFTER_MS);
    assert!(m.accepted && (m.delay_samples - 45.4).abs() < 0.6, "{m:?}");
    // Nothing there: not trusted.
    let quiet = vec![0.001f32; RATE as usize];
    assert!(!p.find(&quiet, 9_000, 30_000).trusted);
}

#[test]
fn the_recordings_clock_is_fitted_over_its_buffers() {
    let rec = Recording {
        samples: vec![0.0; 48_000],
        rate: 48_000.0,
        // A microphone 50 ppm fast, its buffers' times jittering by ±0.2 ms.
        anchors: (0..100)
            .map(|i| {
                (
                    i * 480,
                    1_000_000.0
                        + i as f64 * 10_000.0 / 1.000_05
                        + if i % 2 == 0 { 200.0 } else { -200.0 },
                )
            })
            .collect(),
    };
    let p = rec.position(1_500_000.0).unwrap();
    assert!((p - 24_001.2).abs() < 2.0, "{p}");
    let t = rec.time(p).unwrap();
    assert!((t - 1_500_000.0).abs() < 1.0, "{t}");
}

/// A room of two receivers: a phone heard 12 ms after its DAC, a TV with a soundbar 72 ms; and one too quiet to hear.
#[test]
fn a_room_is_calibrated_and_each_member_gets_its_correction() {
    struct Room {
        rec: Arc<Mutex<Recording>>,
        started: bool,
    }
    impl Mic for Room {
        fn start(&mut self) -> Result<(), String> {
            self.started = true;
            Ok(())
        }
        fn recording(&self) -> Recording {
            self.rec.lock().unwrap().clone()
        }
        fn stop(&mut self) {}
    }
    let secs = 30;
    let mut seed = 99u64;
    let samples: Vec<f32> = (0..RATE as usize * secs)
        .map(|_| noise(&mut seed))
        .collect();
    let rec = Arc::new(Mutex::new(Recording {
        samples,
        rate: RATE as f64,
        anchors: (0..secs * 100)
            .map(|i| (i * 480, i as f64 * 10_000.0))
            .collect(),
    }));
    let clock = Arc::new(AtomicI64::new(2_000_000));
    let inbox = Arc::new(Inbox::default());
    let d_ms = 150.0;
    // Each receiver plays its sweeps at pts + D (its offset 0), heard `air_us` later, at `gain` in the room.
    let member = |id: &str, air_us: i64, loud: f32| {
        let (rec, inbox, id_s) = (rec.clone(), inbox.clone(), id.to_string());
        Member {
            id: id.into(),
            name: id.into(),
            send: Box::new(move |m: &Value| {
                if m["t"] != "probe" {
                    return true;
                }
                let s = Signal {
                    n: m["n"].as_u64().unwrap() as usize,
                    ms: 200,
                    gap_ms: m["gap_ms"].as_u64().unwrap() as u32,
                    gain: 0.3,
                };
                let played: Vec<i64> = s
                    .sweep_starts(m["at"].as_i64().unwrap())
                    .iter()
                    .map(|t| t + (d_ms * 1000.0) as i64)
                    .collect();
                let g = m["gain"].as_f64().unwrap() as f32 * loud;
                let sw = sweep(RATE, F0, F1, 200.0, 1.0);
                let mut r = rec.lock().unwrap();
                for p in &played {
                    let at = (p + air_us) as f64 * RATE as f64 / 1e6;
                    add(&mut r.samples, &sw, at, g);
                    add(&mut r.samples, &sw, at + 300.0, g * 0.6);
                }
                drop(r);
                inbox.put(&id_s, &json!({"t": "probe_done", "id": m["id"], "played": played, "src": "timestamp"}));
                true
            }),
        }
    };
    let members = vec![
        member("phone", 12_000, 1.0),
        member("tv", 72_000, 1.0),
        member("far", 30_000, 0.002),
    ];
    let now = {
        let c = clock.clone();
        move || c.load(Ordering::Relaxed)
    };
    let sleep = {
        let c = clock.clone();
        move |us: i64| {
            c.fetch_add(us, Ordering::Relaxed);
        }
    };
    let g = Group {
        members: &members,
        inbox: &inbox,
        now_us: &now,
        d_ms: &|| d_ms,
        sleep_us: &sleep,
    };
    let mut mic = Room {
        rec: rec.clone(),
        started: false,
    };
    let out = run(&g, &mut mic, &STANDARD).unwrap();
    assert!(mic.started);
    let by = |id: &str| out.iter().find(|o| o.id == id).unwrap().clone();
    let (phone, tv, far) = (by("phone"), by("tv"), by("far"));
    assert!((phone.offset_ms.unwrap() - 60.0).abs() <= 0.1, "{phone:?}");
    assert_eq!(tv.offset_ms, Some(0.0), "{tv:?}");
    assert!((tv.delay_ms.unwrap() - 72.0).abs() < 0.1, "{tv:?}");
    assert!(far.offset_ms.is_none() && far.retried, "{far:?}");
    assert!(far.line().contains("not measured"), "{}", far.line());
    assert!(
        phone
            .line()
            .starts_with("phone: heard 12.0 ms after it played, now +60.0 ms"),
        "{}",
        phone.line()
    );
}

#[test]
fn answers_say_why_not() {
    assert_eq!(
        answer(&json!({"t": "probe_done", "id": "x", "played": [1, 2], "src": "head"})),
        Answer::Played(vec![1, 2], Some("head".into()))
    );
    assert!(
        matches!(answer(&json!({"t": "error", "for": "probe", "code": "not_synced"})), Answer::Refused(w) if w.contains("in step"))
    );
    let s = STANDARD;
    assert_eq!(s.slot_us(), 4 * 700_000 + 500_000);
    assert_eq!(s.sweep_starts(10), vec![10, 700_010, 1_400_010, 2_100_010]);
    assert_eq!(first_at(1_000_000, 150.0), 2_150_000);
    assert_eq!(member_starts(0, 2, &s), vec![0, 3_300_000]);
    let m = s.message("p", 5, 0.3);
    assert_eq!(
        (m["f0"].as_u64(), m["n"].as_u64(), m["gap_ms"].as_u64()),
        (Some(2000), Some(4), Some(500))
    );
}
