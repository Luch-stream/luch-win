//! This PC's speakers in step (win/speakers.rs), measured without a TV: a child process plays 1 kHz bursts at
//! −80 dBFS (inaudible here, and on any TV the screen is mirrored to) while the in-step capture and player run at a
//! fixed D; the default output's loopback hears what reaches the device, the child's own process loopback what it
//! played. Then a calibration probe, played here, its `played` times against where the loopback heard its sweeps.
//!
//!     insteptest run OUT.txt [D_MS] [SECONDS]     in the person's desktop session
//!     insteptest kill-test OUT.txt                 the same, then ends itself without putting anything back
//!
//! Each run prints the child's session volume before, during and after, and whether the journal is empty after.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(not(windows))]
fn main() {
    eprintln!("Windows only");
}

#[cfg(windows)]
fn main() {
    imp::main()
}

#[cfg(windows)]
mod imp {
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use luch_win::pipeline::Clock;
    use luch_win::speakers::{frame_of, RATE};
    use luch_win::win::speakers;
    use luch_win::win::sys::Qpc;
    use windows::core::Interface;
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::*;
    use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
    use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    /// The bursts at −100 dBFS, the probe's sweeps at −80.
    const AMP: f32 = 1e-5;
    const SWEEP: f64 = 1e-4;

    fn format() -> WAVEFORMATEXTENSIBLE {
        WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
                nChannels: 2,
                nSamplesPerSec: RATE,
                nAvgBytesPerSec: RATE * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: 3,
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        }
    }

    pub fn main() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap() };
        let a: Vec<String> = std::env::args().skip(1).collect();
        match a.first().map(String::as_str) {
            Some("speakers-guard") => {
                let _ = speakers::guard(a[1].parse().unwrap());
            }
            Some("bursts") => bursts(a.get(1).and_then(|s| s.parse().ok()).unwrap_or(20)),
            Some("check") => {
                let mut f = std::fs::File::create(&a[1]).unwrap();
                for pid in a[2..].iter().filter_map(|p| p.parse().ok()) {
                    let _ = writeln!(f, "pid {pid}: session volume {:?}", child_volume(pid));
                }
                let _ = writeln!(f, "journal: {}", journal_text());
            }
            Some("volume") => unsafe {
                // The default output's volume, read, and set when a value is given.
                let mut f = std::fs::File::create(&a[1]).unwrap();
                let devices: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
                let ep: IAudioEndpointVolume = devices
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .unwrap()
                    .Activate(CLSCTX_ALL, None)
                    .unwrap();
                let _ = writeln!(
                    f,
                    "volume {:.3} mute {}",
                    ep.GetMasterVolumeLevelScalar().unwrap(),
                    ep.GetMute().unwrap().as_bool()
                );
                if let Some(v) = a.get(2).and_then(|s| s.parse::<f32>().ok()) {
                    ep.SetMasterVolumeLevelScalar(v, std::ptr::null()).unwrap();
                    let _ = writeln!(f, "set to {:.3}", ep.GetMasterVolumeLevelScalar().unwrap());
                }
            },
            Some("persist") => {
                // Which volumes Windows keeps for an app's next run.
                let mut f = std::fs::File::create(&a[1]).unwrap();
                let exe = std::env::current_exe().unwrap();
                // With CAP=1, a process loopback capture of the app is open while it ends.
                let with_cap = a.get(2).is_some_and(|x| x == "cap");
                if let Some(g) = a.get(2).filter(|x| x.starts_with("gap")) {
                    std::env::set_var("GAP", &g[3..]);
                }
                for v in [1e-7f32, 1e-3, 0.25, 1.0] {
                    let mut c = std::process::Command::new(&exe)
                        .arg("bursts")
                        .arg("5")
                        .spawn()
                        .unwrap();
                    std::thread::sleep(Duration::from_millis(800));
                    let before = child_volume(c.id());
                    let _cap = with_cap.then(|| unsafe {
                        let client = speakers::process_loopback(c.id()).unwrap();
                        let fmt = format();
                        client
                            .Initialize(
                                AUDCLNT_SHAREMODE_SHARED,
                                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                                200_000,
                                0,
                                &fmt.Format,
                                None,
                            )
                            .unwrap();
                        client.Start().unwrap();
                        client
                    });
                    let held = session_of(c.id());
                    if let Some(s) = &held {
                        unsafe { s.SetMasterVolume(v, std::ptr::null()).unwrap() };
                    }
                    std::thread::sleep(Duration::from_millis(1500));
                    let _ = c.kill();
                    let _ = c.wait();
                    // With `hold`, the session's volume interface is kept until a second after the app ended.
                    if a.get(2).is_some_and(|x| x == "hold") {
                        std::thread::sleep(Duration::from_millis(1000));
                    }
                    drop(held);
                    let _ = writeln!(f, "started at {before:?}, set to {v:e} and ended");
                    let gap: u64 = std::env::var("GAP")
                        .ok()
                        .and_then(|g| g.parse().ok())
                        .unwrap_or(1000);
                    std::thread::sleep(Duration::from_millis(gap));
                }
            }
            Some("stuck-test") => {
                // An app Windows keeps at −140 dB from a run that ended turned down, and the journal's line for it:
                // the watcher puts it back when it starts again.
                let mut f = std::fs::File::create(&a[1]).unwrap();
                let exe = std::env::current_exe().unwrap();
                let mut c = std::process::Command::new(&exe)
                    .arg("bursts")
                    .arg("5")
                    .spawn()
                    .unwrap();
                std::thread::sleep(Duration::from_millis(800));
                let id = unsafe {
                    let s = session_of(c.id()).unwrap();
                    s.SetMasterVolume(1e-7, std::ptr::null()).unwrap();
                    let c2: IAudioSessionControl2 = s.cast().unwrap();
                    let p = c2.GetSessionIdentifier().unwrap();
                    let id = p.to_string().unwrap();
                    windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
                    id
                };
                std::thread::sleep(Duration::from_millis(1000));
                let _ = c.kill();
                let _ = c.wait();
                std::thread::sleep(Duration::from_millis(1000));
                let dir = std::path::PathBuf::from(std::env::var("APPDATA").unwrap()).join("Luch");
                std::fs::write(
                    dir.join("speakers-turned-down"),
                    format!("1e0\t1e-7\t{id}\n"),
                )
                .unwrap();
                speakers::watch_left();
                std::thread::sleep(Duration::from_millis(500));
                let mut b = std::process::Command::new(&exe)
                    .arg("bursts")
                    .arg("6")
                    .spawn()
                    .unwrap();
                std::thread::sleep(Duration::from_millis(300));
                let _ = writeln!(f, "the app starts again at {:?}", child_volume(b.id()));
                std::thread::sleep(Duration::from_millis(2500));
                let _ = writeln!(
                    f,
                    "after the watcher: {:?}; journal: {}",
                    child_volume(b.id()),
                    journal_text().trim()
                );
                if let Some(v) = session_of(b.id()) {
                    let _ = unsafe { v.SetMasterVolume(1.0, std::ptr::null()) };
                }
                let _ = b.kill();
                let _ = b.wait();
            }
            Some("relaunch-test") => {
                let err = std::fs::File::create(format!("{}.err", a[1])).unwrap();
                unsafe {
                    use std::os::windows::io::IntoRawHandle;
                    let h = windows::Win32::Foundation::HANDLE(err.into_raw_handle());
                    let _ = windows::Win32::System::Console::SetStdHandle(
                        windows::Win32::System::Console::STD_ERROR_HANDLE,
                        h,
                    );
                }
                let mut f = std::fs::File::create(&a[1]).unwrap();
                relaunch(&mut f);
            }
            Some(m @ ("run" | "kill-test")) => {
                // What luch-win says on stderr goes beside OUT (no console here).
                let err = std::fs::File::create(format!("{}.err", a[1])).unwrap();
                unsafe {
                    use std::os::windows::io::IntoRawHandle;
                    let h = windows::Win32::Foundation::HANDLE(err.into_raw_handle());
                    let _ = windows::Win32::System::Console::SetStdHandle(
                        windows::Win32::System::Console::STD_ERROR_HANDLE,
                        h,
                    );
                }
                let out = Arc::new(Mutex::new(std::fs::File::create(&a[1]).unwrap()));
                let d: f64 = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(150.0);
                let secs: u64 = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(12);
                let o = out.clone();
                let kill = m == "kill-test";
                if let Err(e) = std::panic::catch_unwind(move || run(&o, d, secs, kill)) {
                    let _ = writeln!(
                        out.lock().unwrap(),
                        "PANIC {:?}",
                        e.downcast_ref::<String>()
                    );
                }
            }
            _ => {}
        }
    }

    /// 40 ms of 1 kHz every 500 ms at AMP, for `secs`.
    fn bursts(secs: u64) {
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let device = devices.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).unwrap();
            let fmt = format();
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                    200_000,
                    0,
                    &fmt.Format,
                    None,
                )
                .unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            client.SetEventHandle(event).unwrap();
            let render: IAudioRenderClient = client.GetService().unwrap();
            let size = client.GetBufferSize().unwrap();
            client.Start().unwrap();
            let mut n = 0u64;
            let end = Instant::now() + Duration::from_secs(secs);
            while Instant::now() < end {
                WaitForSingleObject(event, 100);
                let free = size - client.GetCurrentPadding().unwrap();
                if free == 0 {
                    continue;
                }
                let s = std::slice::from_raw_parts_mut(
                    render.GetBuffer(free).unwrap() as *mut f32,
                    free as usize * 2,
                );
                for i in 0..free as usize {
                    let k = n % 24_000;
                    let v = if k < 1920 {
                        AMP * (2.0 * std::f32::consts::PI * 1000.0 * k as f32 / RATE as f32).sin()
                    } else {
                        0.0
                    };
                    s[2 * i] = v;
                    s[2 * i + 1] = v;
                    n += 1;
                }
                render.ReleaseBuffer(free, 0).unwrap();
            }
        }
    }

    /// A capture's frames by frame of capture time (the first channel).
    #[derive(Default)]
    struct Rec {
        first: Option<u64>,
        x: Vec<f32>,
    }

    impl Rec {
        fn add(&mut self, at: u64, pcm: &[f32]) {
            let first = *self.first.get_or_insert(at);
            let i = at.saturating_sub(first) as usize;
            if self.x.len() < i {
                self.x.resize(i, 0.0);
            }
            self.x.truncate(i);
            self.x.extend(pcm.chunks(2).map(|c| c[0]));
        }

        /// Where bursts (or sweeps) start: the first 1 ms block above `share` of the loudest one's level, 300 ms
        /// apart at least, as frames of capture time; and the loudest block's RMS.
        fn onsets(&self, share: f32) -> (Vec<u64>, f32) {
            let blocks: Vec<f32> = self
                .x
                .chunks(48)
                .map(|b| (b.iter().map(|v| v * v).sum::<f32>() / 48.0).sqrt())
                .collect();
            let top = blocks.iter().copied().fold(0.0, f32::max);
            let mut out = Vec::new();
            let mut last: Option<usize> = None;
            for (i, &b) in blocks.iter().enumerate() {
                if top > 0.0 && b > top * share && last.is_none_or(|l| i - l > 300) {
                    out.push(self.first.unwrap_or(0) + i as u64 * 48);
                    last = Some(i);
                }
            }
            (out, top)
        }
    }

    fn record(src: Option<u32>, rec: Arc<Mutex<Rec>>, stop: Arc<AtomicBool>) {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let client: IAudioClient = match src {
                None => devices
                    .GetDefaultAudioEndpoint(eRender, eConsole)
                    .unwrap()
                    .Activate(CLSCTX_ALL, None)
                    .unwrap(),
                Some(pid) => speakers::process_loopback(pid).unwrap(),
            };
            let fmt = format();
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                    200_000,
                    0,
                    &fmt.Format,
                    None,
                )
                .unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            client.SetEventHandle(event).unwrap();
            let cap: IAudioCaptureClient = client.GetService().unwrap();
            client.Start().unwrap();
            while !stop.load(Ordering::Relaxed) {
                if WaitForSingleObject(event, 50) != WAIT_OBJECT_0 {
                    continue;
                }
                while cap.GetNextPacketSize().unwrap() > 0 {
                    let mut data = std::ptr::null_mut();
                    let (mut frames, mut fl, mut qpc) = (0u32, 0u32, 0u64);
                    cap.GetBuffer(&mut data, &mut frames, &mut fl, None, Some(&mut qpc))
                        .unwrap();
                    let pcm = if fl & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                        vec![0.0; frames as usize * 2]
                    } else {
                        std::slice::from_raw_parts(data as *const f32, frames as usize * 2).to_vec()
                    };
                    cap.ReleaseBuffer(frames).unwrap();
                    rec.lock().unwrap().add(frame_of(qpc), &pcm);
                }
            }
        }
    }

    fn journal_text() -> String {
        let journal = std::path::PathBuf::from(std::env::var("APPDATA").unwrap())
            .join("Luch")
            .join("speakers-turned-down");
        if journal.exists() {
            std::fs::read_to_string(&journal).unwrap()
        } else {
            "none".into()
        }
    }

    fn state_of(pid: u32) -> String {
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let mgr: IAudioSessionManager2 = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .unwrap()
                .Activate(CLSCTX_ALL, None)
                .unwrap();
            let list = mgr.GetSessionEnumerator().unwrap();
            let mut out = Vec::new();
            for i in 0..list.GetCount().unwrap() {
                let c2: IAudioSessionControl2 = list.GetSession(i).unwrap().cast().unwrap();
                if c2.GetProcessId().unwrap_or(0) == pid {
                    let v = c2
                        .cast::<ISimpleAudioVolume>()
                        .unwrap()
                        .GetMasterVolume()
                        .unwrap_or(-1.0);
                    out.push(format!(
                        "state {} volume {v:e}",
                        c2.GetState().map(|s| s.0).unwrap_or(-1)
                    ));
                }
            }
            out.join(", ")
        }
    }

    fn session_of(pid: u32) -> Option<ISimpleAudioVolume> {
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let mgr: IAudioSessionManager2 = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .ok()?
                .Activate(CLSCTX_ALL, None)
                .ok()?;
            let list = mgr.GetSessionEnumerator().ok()?;
            for i in 0..list.GetCount().ok()? {
                let c2: IAudioSessionControl2 = list.GetSession(i).ok()?.cast().ok()?;
                if c2.GetProcessId().ok()? == pid && c2.GetState().ok()? != AudioSessionStateExpired
                {
                    return c2.cast().ok();
                }
            }
            None
        }
    }

    /// An app that ends while turned down comes back at that level (Windows keeps it): put back when it shows.
    fn relaunch(f: &mut std::fs::File) {
        let exe = std::env::current_exe().unwrap();
        let start = || {
            let c = std::process::Command::new(&exe)
                .arg("bursts")
                .arg("8")
                .spawn()
                .unwrap();
            std::thread::sleep(Duration::from_millis(300));
            c
        };
        let mut a = start();
        let _ = writeln!(f, "app A {}: volume {:?}", a.id(), child_volume(a.id()));
        let here = speakers::Here::new(Arc::new(AtomicU16::new(1500)), 0);
        let player = here.start();
        let stop = Arc::new(AtomicBool::new(false));
        let capture = {
            let (here, s) = (here.clone(), stop.clone());
            std::thread::spawn(move || {
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                speakers::capture(&here, &s, |_, _| {})
            })
        };
        std::thread::sleep(Duration::from_millis(1500));
        let _ = writeln!(f, "turned down: {:?}", child_volume(a.id()));
        let _ = a.kill();
        let _ = a.wait();
        // Long enough for its session to have expired.
        std::thread::sleep(Duration::from_millis(3000));
        let _ = writeln!(f, "A's session after 3 s: {}", state_of(a.id()));
        stop.store(true, Ordering::Relaxed);
        let _ = capture.join();
        here.stop();
        let _ = player.join();
        let _ = writeln!(
            f,
            "A ended while turned down, the group stopped; journal: {}",
            journal_text().trim()
        );
        let mut b = start();
        let _ = writeln!(
            f,
            "app B {} (the same program) starts at {:?}",
            b.id(),
            child_volume(b.id())
        );
        std::thread::sleep(Duration::from_millis(3000));
        let _ = writeln!(
            f,
            "B after the watcher: {:?}; journal: {}",
            child_volume(b.id()),
            journal_text().trim()
        );
        if let Some(v) = session_of(b.id()) {
            let _ = unsafe { v.SetMasterVolume(1.0, std::ptr::null()) };
        }
        let _ = b.kill();
        let _ = b.wait();
    }

    fn child_volume(pid: u32) -> Option<f32> {
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let mgr: IAudioSessionManager2 = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .ok()?
                .Activate(CLSCTX_ALL, None)
                .ok()?;
            let list = mgr.GetSessionEnumerator().ok()?;
            for i in 0..list.GetCount().ok()? {
                let c2: IAudioSessionControl2 = list.GetSession(i).ok()?.cast().ok()?;
                if c2.GetProcessId().ok()? == pid && c2.GetState().ok()? != AudioSessionStateExpired
                {
                    return c2.cast::<ISimpleAudioVolume>().ok()?.GetMasterVolume().ok();
                }
            }
            None
        }
    }

    fn ms(frames: i64) -> f64 {
        frames as f64 * 1000.0 / RATE as f64
    }

    fn run(log: &Mutex<std::fs::File>, d_ms: f64, secs: u64, kill: bool) {
        macro_rules! say { ($($t:tt)*) => {{ let s = format!($($t)*); let _ = writeln!(log.lock().unwrap(), "{s}"); }} }
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let ep: IAudioEndpointVolume = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .unwrap()
                .Activate(CLSCTX_ALL, None)
                .unwrap();
            let vol0 = ep.GetMasterVolumeLevelScalar().unwrap();
            ep.SetMasterVolumeLevelScalar(vol0.min(0.04), std::ptr::null())
                .unwrap();
            say!(
                "process loopback available: {}; endpoint volume {vol0:.3} -> {:.3}",
                speakers::available(),
                vol0.min(0.04)
            );
            let exe = std::env::current_exe().unwrap();
            let mut child = std::process::Command::new(&exe)
                .arg("bursts")
                .arg((secs + 6).to_string())
                .spawn()
                .unwrap();
            let cpid = child.id();
            std::thread::sleep(Duration::from_millis(1000));
            say!(
                "bursts pid {cpid}, its session volume before: {:?}",
                child_volume(cpid)
            );

            let stop = Arc::new(AtomicBool::new(false));
            let (ep_rec, pl_rec, tv_rec) = (
                Arc::new(Mutex::new(Rec::default())),
                Arc::new(Mutex::new(Rec::default())),
                Arc::new(Mutex::new(Rec::default())),
            );
            let mut threads = Vec::new();
            // The app's own process loopback as a reference only with REF=1 (a second capture of the same process
            // may be refused).
            let reference = std::env::var("REF").is_ok();
            for (src, rec) in [(None, ep_rec.clone()), (Some(cpid), pl_rec.clone())] {
                if src.is_some() && !reference {
                    continue;
                }
                let s = stop.clone();
                threads.push(std::thread::spawn(move || record(src, rec, s)));
            }
            let clock = Qpc::new();
            let base = clock.now_us();
            let d = Arc::new(AtomicU16::new((d_ms * 10.0) as u16));
            let here = speakers::Here::new(d.clone(), base);
            let player = here.start();
            let cap_stop = Arc::new(AtomicBool::new(false));
            let capture = {
                let (here, s, tv) = (here.clone(), cap_stop.clone(), tv_rec.clone());
                std::thread::spawn(move || {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    speakers::capture(&here, &s, |pcm, t| tv.lock().unwrap().add(frame_of(t), pcm))
                })
            };
            std::thread::sleep(Duration::from_secs(2));
            say!(
                "during: session volume {:?}, need {:?} ms",
                child_volume(cpid),
                here.need_ms()
            );
            // A probe at −80 dBFS, its answer through the inbox.
            let inbox = Arc::new(luch_win::calibrate::Inbox::default());
            let member = here.member("this PC", inbox.clone());
            let now_pts = clock.now_us() - base;
            let at = now_pts as i64 + (d_ms as i64 + 1000) * 1000;
            let probe = serde_json::json!({"t": "probe", "id": "p1", "at": at, "signal": "sweep", "f0": 2000, "f1": 6000, "ms": 200, "n": 4, "gap_ms": 500, "gain": SWEEP});
            (member.send)(&probe);
            if kill {
                std::thread::sleep(Duration::from_secs(1));
                say!("journal now: {}", journal_text());
                say!("ending this process without putting anything back (the guard should)");
                let _ = log.lock().unwrap().flush();
                windows::Win32::System::Threading::TerminateProcess(
                    windows::Win32::System::Threading::GetCurrentProcess(),
                    9,
                )
                .unwrap();
            }
            std::thread::sleep(Duration::from_secs(2));
            // The person moves the app's slider (or the app sets its own volume): that is its level from now on.
            if let Some(v) = session_of(cpid) {
                v.SetMasterVolume(0.5, std::ptr::null()).unwrap();
            }
            std::thread::sleep(Duration::from_millis(300));
            say!(
                "the app's slider moved to 0.5: its volume now {:?}",
                child_volume(cpid)
            );
            std::thread::sleep(Duration::from_secs(secs.saturating_sub(4)));
            let answer = inbox_answer(&inbox);
            cap_stop.store(true, Ordering::Relaxed);
            let r = capture.join().unwrap();
            here.stop();
            let _ = player.join();
            std::thread::sleep(Duration::from_millis(300));
            say!(
                "capture ended: {r:?}; after: session volume {:?}",
                child_volume(cpid)
            );
            say!("journal after: {}", journal_text());
            std::thread::sleep(Duration::from_millis(500));
            stop.store(true, Ordering::Relaxed);
            for t in threads {
                let _ = t.join();
            }
            // Windows keeps this program's volume for its next run: back to full.
            if let Some(v) = session_of(cpid) {
                let _ = v.SetMasterVolume(1.0, std::ptr::null());
            }
            let _ = child.kill();
            let _ = child.wait();
            ep.SetMasterVolumeLevelScalar(vol0, std::ptr::null())
                .unwrap();
            say!(
                "endpoint volume back to {:.3}",
                ep.GetMasterVolumeLevelScalar().unwrap()
            );

            let (played, pl_top) = if reference {
                pl_rec.lock().unwrap().onsets(0.5)
            } else {
                tv_rec.lock().unwrap().onsets(0.5)
            };
            // The sweeps are ten times the bursts: those first, then the bursts away from them.
            let (sweeps, ep_top) = ep_rec.lock().unwrap().onsets(0.5);
            let (all, _) = ep_rec.lock().unwrap().onsets(0.03);
            let heard: Vec<u64> = all
                .iter()
                .copied()
                .filter(|h| !sweeps.iter().any(|s| *h + 2400 >= *s && *h < s + 14_400))
                .collect();
            let (sent, tv_top) = tv_rec.lock().unwrap().onsets(0.5);
            say!("loudest 1 ms: the app as it played (after its session volume) {pl_top:e}, the output {ep_top:e}, the TVs' stream {tv_top:e}");
            say!("D {d_ms} ms; each burst: as played (capture time) -> on the output's loopback, -> in the TVs' stream");
            for p in &played {
                let e = heard.iter().find(|&&h| h >= *p && h < p + RATE as u64);
                let t = sent.iter().find(|&&h| h + 480 >= *p && h < p + 4800);
                say!(
                    "  {p}: output {:?}  tvs {:?}",
                    e.map(|e| format!("+{:.1} ms", ms(*e as i64 - *p as i64))),
                    t.map(|t| format!("{:+.1} ms", ms(*t as i64 - *p as i64)))
                );
            }
            say!("probe answer: {answer}");
            if let Some(pl) = answer["played"].as_array() {
                say!(
                    "each sweep: played (by the player's clock) vs heard on the output's loopback"
                );
                for v in pl {
                    let p = v.as_i64().unwrap_or(0);
                    let f = frame_of(((p + base as i64) * 10) as u64);
                    let h = sweeps.iter().find(|&&h| h + 9600 >= f && h < f + 9600);
                    say!(
                        "  {p} µs: loopback {:?}",
                        h.map(|h| format!("{:+.1} ms", ms(*h as i64 - f as i64)))
                    );
                }
            }
        }
    }

    fn inbox_answer(inbox: &luch_win::calibrate::Inbox) -> serde_json::Value {
        // The inbox keeps the answer for the calibration; a test takes it the same way.
        inbox
            .take(speakers::HERE_ID)
            .unwrap_or(serde_json::Value::Null)
    }
}
