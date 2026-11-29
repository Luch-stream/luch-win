//! Which captures still hear an app whose sound is muted on this PC's speakers (docs/design.md, "Local speakers").
//!
//! `loopmute probe OUT.txt` plays a 1 kHz tone from a child process (`loopmute tone`) at the speakers' volume of at
//! most 4%, and listens to it four ways at once: the endpoint's loopback, process loopback of the child's tree,
//! process loopback of everything but this process's tree, and the microphone (the ground truth: is it heard in the
//! room). Between phases it mutes the child's session, sets its session volume to 0, mutes the endpoint and sets
//! the endpoint's volume to 0, and writes the tone's level in each capture for each phase. Everything is put back.
//!
//! Windows 10 2004 or later (process loopback). Run it in the person's desktop session, not over SSH. The tone is
//! at −10 dBFS before the speakers' volume: a TV this PC's sound is being sent to hears it at its own volume
//! (`examples/insteptest.rs` measures at −100 dBFS instead).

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
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use windows::core::{implement, IUnknown, Interface, HRESULT};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
    use windows::Win32::Media::Audio::*;
    use windows::Win32::Media::KernelStreaming::WAVE_FORMAT_EXTENSIBLE;
    use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentProcessId, SetEvent, WaitForSingleObject,
    };

    const RATE: u32 = 48_000;
    const FREQ: f64 = 1000.0;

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

    fn qpc_100ns() -> u64 {
        let (mut t, mut f) = (0i64, 0i64);
        unsafe {
            let _ = QueryPerformanceCounter(&mut t);
            let _ = QueryPerformanceFrequency(&mut f);
        }
        (t as u128 * 10_000_000 / f.max(1) as u128) as u64
    }

    pub fn main() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap() };
        let args: Vec<String> = std::env::args().collect();
        match args.get(1).map(String::as_str) {
            Some("tone") => tone(
                args.get(2).and_then(|s| s.parse().ok()).unwrap_or(60),
                args.get(3).is_some(),
            ),
            Some("other") => {
                let out = args.get(2).cloned().unwrap_or_else(|| "other.txt".into());
                let log = Arc::new(Mutex::new(std::fs::File::create(out).unwrap()));
                let l = log.clone();
                if let Err(e) = std::panic::catch_unwind(move || other(&l)) {
                    let _ = writeln!(
                        log.lock().unwrap(),
                        "PANIC {:?}",
                        e.downcast_ref::<String>()
                    );
                }
            }
            Some("levels") => {
                let out = args.get(2).cloned().unwrap_or_else(|| "levels.txt".into());
                let log = Arc::new(Mutex::new(std::fs::File::create(out).unwrap()));
                let l = log.clone();
                let r = std::panic::catch_unwind(move || levels(&l));
                if let Err(e) = r {
                    let _ = writeln!(
                        log.lock().unwrap(),
                        "PANIC {:?}",
                        e.downcast_ref::<String>()
                    );
                }
            }
            Some("persist") => {
                let out = args.get(2).cloned().unwrap_or_else(|| "persist.txt".into());
                let mut f = std::fs::File::create(out).unwrap();
                persist(&mut f);
            }
            Some("probe") => {
                let out = args
                    .get(2)
                    .cloned()
                    .unwrap_or_else(|| "loopmute.txt".into());
                let log = Arc::new(Mutex::new(std::fs::File::create(out).unwrap()));
                let l = log.clone();
                let r = std::panic::catch_unwind(move || probe(&l));
                if let Err(e) = r {
                    let _ = writeln!(
                        log.lock().unwrap(),
                        "PANIC {:?}",
                        e.downcast_ref::<String>()
                    );
                }
            }
            _ => {}
        }
    }

    /// A 1 kHz sine at -10 dBFS on the default output, for `secs`.
    fn tone(secs: u64, other: bool) {
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let device = if other {
                other_device(&devices).unwrap()
            } else {
                devices.GetDefaultAudioEndpoint(eRender, eConsole).unwrap()
            };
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
                let pad = client.GetCurrentPadding().unwrap();
                let free = size - pad;
                if free == 0 {
                    continue;
                }
                let p = render.GetBuffer(free).unwrap() as *mut f32;
                let s = std::slice::from_raw_parts_mut(p, free as usize * 2);
                for i in 0..free as usize {
                    let v = (0.316
                        * (2.0 * std::f64::consts::PI * FREQ * n as f64 / RATE as f64).sin())
                        as f32;
                    s[2 * i] = v;
                    s[2 * i + 1] = v;
                    n += 1;
                }
                render.ReleaseBuffer(free, 0).unwrap();
            }
            let _ = client.Stop();
        }
    }

    /// Per capture: the tone's power (Goertzel at 1 kHz over 10 ms blocks) and the whole signal's, per phase.
    #[derive(Default, Clone)]
    struct Acc {
        tone: f64,
        all: f64,
        blocks: u64,
        packets: u64,
        silent_flag: u64,
        ts_error: u64,
        /// Capture time stamp's age when the packet was read, summed, in 100 ns.
        age: f64,
    }

    struct Meter {
        name: &'static str,
        phases: Mutex<Vec<Acc>>,
        buf: Mutex<Vec<f32>>,
        error: Mutex<Option<String>>,
    }

    impl Meter {
        fn new(name: &'static str, n: usize) -> Arc<Self> {
            Arc::new(Meter {
                name,
                phases: Mutex::new(vec![Acc::default(); n]),
                buf: Mutex::new(Vec::new()),
                error: Mutex::new(None),
            })
        }
        fn feed(&self, phase: usize, pcm: &[f32], flags: u32, qpc: u64) {
            if phase == usize::MAX {
                return;
            }
            let mut ph = self.phases.lock().unwrap();
            let a = &mut ph[phase];
            a.packets += 1;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                a.silent_flag += 1;
            }
            if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                a.ts_error += 1;
            }
            a.age += qpc_100ns().saturating_sub(qpc) as f64;
            let mut buf = self.buf.lock().unwrap();
            buf.extend(pcm.chunks(2).map(|c| c[0]));
            while buf.len() >= 480 {
                let block: Vec<f32> = buf.drain(..480).collect();
                let w = 2.0 * std::f64::consts::PI * FREQ / RATE as f64;
                let c = 2.0 * w.cos();
                let (mut s1, mut s2) = (0f64, 0f64);
                let mut e = 0f64;
                for &x in &block {
                    let s = x as f64 + c * s1 - s2;
                    s2 = s1;
                    s1 = s;
                    e += (x as f64) * (x as f64);
                }
                let p = s1 * s1 + s2 * s2 - c * s1 * s2;
                // Amplitude of the 1 kHz component: 2|X|/N; power of a sine is A^2/2.
                let amp = 2.0 * p.sqrt() / 480.0;
                a.tone += amp * amp / 2.0;
                a.all += e / 480.0;
                a.blocks += 1;
            }
        }
    }

    fn db(p: f64) -> String {
        if p <= 0.0 {
            "-inf".into()
        } else {
            format!("{:.1}", 10.0 * p.log10())
        }
    }

    #[implement(IActivateAudioInterfaceCompletionHandler)]
    struct Done(HANDLE);

    impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
        fn ActivateCompleted(
            &self,
            _op: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>,
        ) -> windows::core::Result<()> {
            unsafe { SetEvent(self.0) }
        }
    }

    #[repr(C)]
    struct PropBlob {
        vt: u16,
        r: [u16; 3],
        cb: u32,
        data: *const u8,
    }

    /// An IAudioClient for process loopback of `pid`'s tree (include) or everything but it (exclude).
    pub fn process_loopback(pid: u32, include: bool) -> windows::core::Result<IAudioClient> {
        unsafe {
            let params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: pid,
                        ProcessLoopbackMode: if include {
                            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                        } else {
                            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                        },
                    },
                },
            };
            let pv = PropBlob {
                vt: 65, // VT_BLOB
                r: [0; 3],
                cb: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                data: &params as *const _ as *const u8,
            };
            let event = CreateEventW(None, false, false, None)?;
            let done: IActivateAudioInterfaceCompletionHandler = Done(event).into();
            let op = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&pv as *const PropBlob as *const PROPVARIANT),
                &done,
            )?;
            WaitForSingleObject(event, 5000);
            let _ = CloseHandle(event);
            let mut hr = HRESULT(0);
            let mut unk: Option<IUnknown> = None;
            op.GetActivateResult(&mut hr, &mut unk)?;
            hr.ok()?;
            unk.unwrap().cast()
        }
    }

    /// The tone's session when it was started by someone else (not in this process's tree): the other loopmute.exe.
    fn other_tone(devices: &IMMDeviceEnumerator) -> Option<(u32, ISimpleAudioVolume)> {
        use windows::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION,
        };
        unsafe {
            let me = GetCurrentProcessId();
            let dev = devices.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
            let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None).ok()?;
            let list = mgr.GetSessionEnumerator().ok()?;
            for i in 0..list.GetCount().ok()? {
                let c2: IAudioSessionControl2 = list.GetSession(i).ok()?.cast().ok()?;
                let pid = c2.GetProcessId().unwrap_or(0);
                if pid == 0 || pid == me {
                    continue;
                }
                let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
                    continue;
                };
                let mut buf = [0u16; 512];
                let mut n = buf.len() as u32;
                let ok = QueryFullProcessImageNameW(
                    h,
                    PROCESS_NAME_WIN32,
                    windows::core::PWSTR(buf.as_mut_ptr()),
                    &mut n,
                )
                .is_ok();
                let _ = CloseHandle(h);
                if ok
                    && String::from_utf16_lossy(&buf[..n as usize])
                        .to_lowercase()
                        .ends_with("loopmute.exe")
                {
                    return Some((pid, c2.cast().ok()?));
                }
            }
            None
        }
    }

    /// Plays what `ring` holds (interleaved stereo) on the default output, until `stop`.
    fn replay(ring: Arc<Mutex<std::collections::VecDeque<f32>>>, stop: Arc<AtomicBool>) {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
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
            while !stop.load(Ordering::Relaxed) {
                WaitForSingleObject(event, 100);
                let free = size - client.GetCurrentPadding().unwrap();
                if free == 0 {
                    continue;
                }
                let p = render.GetBuffer(free).unwrap() as *mut f32;
                let s = std::slice::from_raw_parts_mut(p, free as usize * 2);
                let mut r = ring.lock().unwrap();
                for x in s.iter_mut() {
                    *x = r.pop_front().unwrap_or(0.0);
                }
                render.ReleaseBuffer(free, 0).unwrap();
            }
            let _ = client.Stop();
        }
    }

    /// The tone's session volume stepped down to 1e-7: how far the loopbacks follow it, and whether the sound
    /// comes back whole when multiplied back up. Then the whole idea: the tone at 1e-5, process loopback of all
    /// but this process multiplied by 1e5 and played here.
    fn levels(log: &Mutex<std::fs::File>) {
        macro_rules! say { ($($t:tt)*) => {{ let s = format!($($t)*); let _ = writeln!(log.lock().unwrap(), "{s}"); }} }
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let dev = devices.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).unwrap();
            let vol0 = ep.GetMasterVolumeLevelScalar().unwrap();
            let mute0 = ep.GetMute().unwrap().as_bool();
            say!("endpoint volume {vol0:.3} mute {mute0}");
            let low = vol0.min(0.04);
            ep.SetMasterVolumeLevelScalar(low, std::ptr::null())
                .unwrap();
            ep.SetMute(false, std::ptr::null()).unwrap();
            let mut found = None;
            for _ in 0..30 {
                found = other_tone(&devices);
                if found.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let Some((tpid, sv)) = found else {
                say!("no tone session");
                ep.SetMasterVolumeLevelScalar(vol0, std::ptr::null())
                    .unwrap();
                ep.SetMute(mute0, std::ptr::null()).unwrap();
                return;
            };
            let svol0 = sv.GetMasterVolume().unwrap();
            say!(
                "tone pid {tpid} session volume {svol0:.3}; self {}",
                GetCurrentProcessId()
            );
            let vols: [f32; 8] = [1.0, 1e-2, 1e-3, 1e-4, 1e-5, 1e-6, 1e-7, 1e-5];
            let names: Vec<String> = vols
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    if i == 7 {
                        format!("{v:e} + replay x1e5")
                    } else {
                        format!("session volume {v:e}")
                    }
                })
                .collect();
            let phase = Arc::new(AtomicUsize::new(usize::MAX));
            let stop = Arc::new(AtomicBool::new(false));
            let me = GetCurrentProcessId();
            let n = names.len();
            let meters = [
                (Meter::new("endpoint loopback", n), 0),
                (Meter::new("process loopback include tone", n), 1),
                (Meter::new("process loopback exclude self", n), 2),
                (Meter::new("microphone", n), 3),
            ];
            let ring = Arc::new(Mutex::new(std::collections::VecDeque::<f32>::new()));
            let gain = Arc::new(AtomicBool::new(false));
            let mut threads = Vec::new();
            for (m, k) in &meters {
                let (m, p, s) = (m.clone(), phase.clone(), stop.clone());
                let src = match k {
                    0 => Src::Endpoint,
                    1 => Src::Process(tpid, true),
                    2 => Src::Process(me, false),
                    _ => Src::Mic,
                };
                if *k == 2 {
                    let (ring, gain) = (ring.clone(), gain.clone());
                    threads.push(std::thread::spawn(move || {
                        capture_with(src, m, p, s, move |pcm| {
                            if gain.load(Ordering::Relaxed) {
                                let mut r = ring.lock().unwrap();
                                r.extend(pcm.iter().map(|x| x * 1e5));
                                // Keep about 50 ms queued at most.
                                while r.len() > 4800 {
                                    r.pop_front();
                                }
                            }
                        })
                    }));
                } else {
                    threads.push(std::thread::spawn(move || {
                        capture_with(src, m, p, s, |_| {})
                    }));
                }
            }
            {
                let (ring, s) = (ring.clone(), stop.clone());
                threads.push(std::thread::spawn(move || replay(ring, s)));
            }
            std::thread::sleep(Duration::from_millis(500));
            for (i, name) in names.iter().enumerate() {
                sv.SetMasterVolume(vols[i], std::ptr::null()).unwrap();
                gain.store(i == 7, Ordering::Relaxed);
                say!(
                    "phase {i}: {name}, read back {:e}",
                    sv.GetMasterVolume().unwrap()
                );
                phase.store(usize::MAX, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(600));
                phase.store(i, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(2000));
            }
            phase.store(usize::MAX, Ordering::Relaxed);
            gain.store(false, Ordering::Relaxed);
            sv.SetMasterVolume(svol0, std::ptr::null()).unwrap();
            stop.store(true, Ordering::Relaxed);
            for t in threads {
                let _ = t.join();
            }
            ep.SetMasterVolumeLevelScalar(vol0, std::ptr::null())
                .unwrap();
            ep.SetMute(mute0, std::ptr::null()).unwrap();
            say!(
                "restored: tone session {:.3}, endpoint volume {:.3} mute {}",
                sv.GetMasterVolume().unwrap(),
                ep.GetMasterVolumeLevelScalar().unwrap(),
                ep.GetMute().unwrap().as_bool()
            );
            say!("\n1 kHz level dBFS / whole signal dBFS / rest (not 1 kHz) dBFS / packets / silent-flagged");
            for (m, _) in &meters {
                say!(
                    "== {}{}",
                    m.name,
                    m.error
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|e| format!(" ERROR {e}"))
                        .unwrap_or_default()
                );
                for (i, a) in m.phases.lock().unwrap().iter().enumerate() {
                    let nb = a.blocks.max(1) as f64;
                    say!(
                        "  {:<32} tone {:>7}  all {:>7}  rest {:>7}  pk {:>4}  silent {:>4}",
                        names[i],
                        db(a.tone / nb),
                        db(a.all / nb),
                        db(((a.all - a.tone) / nb).max(0.0)),
                        a.packets,
                        a.silent_flag
                    );
                }
            }
        }
    }

    /// Does a session's volume outlive its process (Windows keeps it per app), and does setting it on the session
    /// left behind by an ended process put it back for the next one?
    fn persist(f: &mut std::fs::File) {
        macro_rules! say { ($($t:tt)*) => {{ let _ = writeln!(f, $($t)*); }} }
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let dev = devices.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).unwrap();
            let vol0 = ep.GetMasterVolumeLevelScalar().unwrap();
            ep.SetMasterVolumeLevelScalar(vol0.min(0.04), std::ptr::null())
                .unwrap();
            let exe = std::env::current_exe().unwrap();
            let start = || {
                let c = std::process::Command::new(&exe)
                    .arg("tone")
                    .arg("10")
                    .spawn()
                    .unwrap();
                let mut s = None;
                for _ in 0..30 {
                    std::thread::sleep(Duration::from_millis(100));
                    s = session_of(&devices, c.id());
                    if s.is_some() {
                        break;
                    }
                }
                (c, s.unwrap())
            };
            let state = |c: &IAudioSessionControl2| c.GetState().map(|s| s.0).unwrap_or(-1);
            let (mut c1, (v1, s1)) = start();
            say!(
                "tone 1: volume {} state {}",
                v1.GetMasterVolume().unwrap(),
                state(&s1)
            );
            v1.SetMasterVolume(0.25, std::ptr::null()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            let _ = c1.kill();
            let _ = c1.wait();
            std::thread::sleep(Duration::from_millis(1000));
            say!(
                "tone 1 set to 0.25 and ended: the old session's state {} volume {:?}",
                state(&s1),
                v1.GetMasterVolume()
            );
            let (mut c2, (v2, s2)) = start();
            say!(
                "tone 2 (nothing done in between): volume {}",
                v2.GetMasterVolume().unwrap()
            );
            v2.SetMasterVolume(0.25, std::ptr::null()).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            let _ = c2.kill();
            let _ = c2.wait();
            std::thread::sleep(Duration::from_millis(1000));
            let r = v2.SetMasterVolume(1.0, std::ptr::null());
            say!(
                "tone 2 set to 0.25 and ended; the old session (state {}) set to 1.0: {:?}",
                state(&s2),
                r
            );
            let (mut c3, (v3, _)) = start();
            say!("tone 3: volume {}", v3.GetMasterVolume().unwrap());
            v3.SetMasterVolume(1.0, std::ptr::null()).unwrap();
            let _ = c3.kill();
            let _ = c3.wait();
            // Sessions by state now, the ended ones included?
            let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None).unwrap();
            let list = mgr.GetSessionEnumerator().unwrap();
            for i in 0..list.GetCount().unwrap() {
                let c2: IAudioSessionControl2 = list.GetSession(i).unwrap().cast().unwrap();
                let sv: ISimpleAudioVolume = c2.cast().unwrap();
                let id = c2
                    .GetSessionIdentifier()
                    .map(|p| p.to_string().unwrap_or_default())
                    .unwrap_or_default();
                let sys = c2.IsSystemSoundsSession() == windows::Win32::Foundation::S_OK;
                say!(
                    "session pid {} state {} vol {:.3} system {} id {}",
                    c2.GetProcessId().unwrap_or(0),
                    state(&c2),
                    sv.GetMasterVolume().unwrap_or(-1.0),
                    sys,
                    id
                );
            }
            ep.SetMasterVolumeLevelScalar(vol0, std::ptr::null())
                .unwrap();
            say!(
                "endpoint volume back to {:.3}",
                ep.GetMasterVolumeLevelScalar().unwrap()
            );
        }
    }

    /// An active output that is not the default one.
    fn other_device(devices: &IMMDeviceEnumerator) -> Option<IMMDevice> {
        unsafe {
            let def = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .ok()?
                .GetId()
                .ok()?
                .to_string()
                .ok()?;
            let all = devices
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                .ok()?;
            for i in 0..all.GetCount().ok()? {
                let d = all.Item(i).ok()?;
                if d.GetId().ok()?.to_string().ok()? != def {
                    return Some(d);
                }
            }
            None
        }
    }

    /// Does process loopback hear a process that plays to another output than the default?
    fn other(log: &Mutex<std::fs::File>) {
        macro_rules! say { ($($t:tt)*) => {{ let s = format!($($t)*); let _ = writeln!(log.lock().unwrap(), "{s}"); }} }
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let all = devices
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
                .unwrap();
            say!("{} active outputs", all.GetCount().unwrap());
            let Some(dev) = other_device(&devices) else {
                say!("no other output");
                return;
            };
            say!("other output {}", dev.GetId().unwrap().to_string().unwrap());
            let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).unwrap();
            let v0 = ep.GetMasterVolumeLevelScalar().unwrap();
            ep.SetMasterVolumeLevelScalar(v0.min(0.04), std::ptr::null())
                .unwrap();
            say!("its volume {v0:.3}, set to {:.3}", v0.min(0.04));
            // The tone was started by the task right after this one, on the other output.
            let exe_pid = {
                let mut found = None;
                for _ in 0..40 {
                    std::thread::sleep(Duration::from_millis(100));
                    let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None).unwrap();
                    let list = mgr.GetSessionEnumerator().unwrap();
                    for i in 0..list.GetCount().unwrap() {
                        let c2: IAudioSessionControl2 = list.GetSession(i).unwrap().cast().unwrap();
                        let pid = c2.GetProcessId().unwrap_or(0);
                        if pid != 0
                            && pid != GetCurrentProcessId()
                            && c2.GetState().map(|s| s.0) == Ok(1)
                        {
                            found = Some(pid);
                        }
                    }
                    if found.is_some() {
                        break;
                    }
                }
                found
            };
            let Some(tpid) = exe_pid else {
                say!("no tone on the other output");
                ep.SetMasterVolumeLevelScalar(v0, std::ptr::null()).unwrap();
                return;
            };
            say!("tone pid {tpid}");
            let phase = Arc::new(AtomicUsize::new(usize::MAX));
            let stop = Arc::new(AtomicBool::new(false));
            let meters = [
                (Meter::new("default endpoint loopback", 1), 0),
                (Meter::new("process loopback include tone", 1), 1),
                (Meter::new("process loopback exclude self", 1), 2),
            ];
            let mut threads = Vec::new();
            for (m, k) in &meters {
                let src = match k {
                    0 => Src::Endpoint,
                    1 => Src::Process(tpid, true),
                    _ => Src::Process(GetCurrentProcessId(), false),
                };
                let (m, p, s) = (m.clone(), phase.clone(), stop.clone());
                threads.push(std::thread::spawn(move || capture(src, m, p, s)));
            }
            std::thread::sleep(Duration::from_millis(600));
            phase.store(0, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(2000));
            phase.store(usize::MAX, Ordering::Relaxed);
            stop.store(true, Ordering::Relaxed);
            for t in threads {
                let _ = t.join();
            }
            ep.SetMasterVolumeLevelScalar(v0, std::ptr::null()).unwrap();
            say!(
                "its volume back to {:.3}",
                ep.GetMasterVolumeLevelScalar().unwrap()
            );
            for (m, _) in &meters {
                let a = m.phases.lock().unwrap()[0].clone();
                let nb = a.blocks.max(1) as f64;
                say!(
                    "== {}{}: tone {} all {} pk {}",
                    m.name,
                    m.error
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|e| format!(" ERROR {e}"))
                        .unwrap_or_default(),
                    db(a.tone / nb),
                    db(a.all / nb),
                    a.packets
                );
            }
        }
    }

    enum Src {
        Endpoint,
        Process(u32, bool),
        Mic,
    }

    fn capture(src: Src, meter: Arc<Meter>, phase: Arc<AtomicUsize>, stop: Arc<AtomicBool>) {
        capture_with(src, meter, phase, stop, |_| {})
    }

    fn capture_with(
        src: Src,
        meter: Arc<Meter>,
        phase: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        mut tap: impl FnMut(&[f32]),
    ) {
        let r = (|| -> windows::core::Result<()> {
            unsafe {
                CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
                let devices: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let (client, flags): (IAudioClient, u32) = match src {
                    Src::Endpoint => (
                        devices
                            .GetDefaultAudioEndpoint(eRender, eConsole)?
                            .Activate(CLSCTX_ALL, None)?,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                    ),
                    Src::Mic => (
                        devices
                            .GetDefaultAudioEndpoint(eCapture, eConsole)?
                            .Activate(CLSCTX_ALL, None)?,
                        0,
                    ),
                    Src::Process(pid, inc) => {
                        (process_loopback(pid, inc)?, AUDCLNT_STREAMFLAGS_LOOPBACK)
                    }
                };
                let fmt = format();
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags
                        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    200_000,
                    0,
                    &fmt.Format,
                    None,
                )?;
                let event = CreateEventW(None, false, false, None)?;
                client.SetEventHandle(event)?;
                let cap: IAudioCaptureClient = client.GetService()?;
                client.Start()?;
                let mut pcm = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    if WaitForSingleObject(event, 50) != WAIT_OBJECT_0 {
                        continue;
                    }
                    while cap.GetNextPacketSize()? > 0 {
                        let mut data = std::ptr::null_mut();
                        let (mut frames, mut fl, mut qpc) = (0u32, 0u32, 0u64);
                        cap.GetBuffer(&mut data, &mut frames, &mut fl, None, Some(&mut qpc))?;
                        pcm.clear();
                        if fl & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                            pcm.resize(frames as usize * 2, 0.0);
                        } else {
                            pcm.extend_from_slice(std::slice::from_raw_parts(
                                data as *const f32,
                                frames as usize * 2,
                            ));
                        }
                        cap.ReleaseBuffer(frames)?;
                        tap(&pcm);
                        meter.feed(phase.load(Ordering::Relaxed), &pcm, fl, qpc);
                    }
                }
                let _ = client.Stop();
            }
            Ok(())
        })();
        if let Err(e) = r {
            *meter.error.lock().unwrap() = Some(format!("{e:?}"));
        }
    }

    fn session_of(
        devices: &IMMDeviceEnumerator,
        pid: u32,
    ) -> Option<(ISimpleAudioVolume, IAudioSessionControl2)> {
        unsafe {
            let dev = devices.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
            let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None).ok()?;
            let list = mgr.GetSessionEnumerator().ok()?;
            for i in 0..list.GetCount().ok()? {
                let c2: IAudioSessionControl2 = list.GetSession(i).ok()?.cast().ok()?;
                if c2.GetProcessId().ok()? == pid {
                    return Some((c2.cast().ok()?, c2));
                }
            }
            None
        }
    }

    fn probe(log: &Mutex<std::fs::File>) {
        macro_rules! say { ($($t:tt)*) => {{ let s = format!($($t)*); let _ = writeln!(log.lock().unwrap(), "{s}"); }} }
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).unwrap();
            let dev = devices.GetDefaultAudioEndpoint(eRender, eConsole).unwrap();
            let ep: IAudioEndpointVolume = dev.Activate(CLSCTX_ALL, None).unwrap();
            let vol0 = ep.GetMasterVolumeLevelScalar().unwrap();
            let mute0 = ep.GetMute().unwrap().as_bool();
            let hw = ep.QueryHardwareSupport().unwrap_or(0);
            say!("endpoint volume {vol0:.3} mute {mute0} hardware-support 0x{hw:x}");
            let low = vol0.min(0.04);
            ep.SetMasterVolumeLevelScalar(low, std::ptr::null())
                .unwrap();
            if mute0 {
                ep.SetMute(false, std::ptr::null()).unwrap();
            }
            say!("set endpoint volume {low:.3}, unmuted");

            let exe = std::env::current_exe().unwrap();
            let mut child = std::process::Command::new(&exe)
                .arg("tone")
                .arg("40")
                .spawn()
                .unwrap();
            let cpid = child.id();
            say!("tone child pid {cpid}, self pid {}", GetCurrentProcessId());
            std::thread::sleep(Duration::from_millis(800));
            let Some((sv, _c2)) = session_of(&devices, cpid) else {
                say!("no session for the child");
                let _ = child.kill();
                let _ = child.wait();
                ep.SetMasterVolumeLevelScalar(vol0, std::ptr::null())
                    .unwrap();
                ep.SetMute(mute0, std::ptr::null()).unwrap();
                return;
            };
            let svol0 = sv.GetMasterVolume().unwrap();
            say!(
                "child session volume {svol0:.3} mute {}",
                sv.GetMute().unwrap().as_bool()
            );

            let names = [
                "baseline",
                "session SetMute(true)",
                "session SetMasterVolume(0)",
                "endpoint SetMute(true)",
                "endpoint volume 0",
                "baseline again",
            ];
            let phase = Arc::new(AtomicUsize::new(usize::MAX));
            let stop = Arc::new(AtomicBool::new(false));
            let me = GetCurrentProcessId();
            let meters = [
                (Meter::new("endpoint loopback", names.len()), 0),
                (Meter::new("process loopback include child", names.len()), 1),
                (Meter::new("process loopback exclude self", names.len()), 2),
                (Meter::new("microphone", names.len()), 3),
            ];
            let mut threads = Vec::new();
            for (m, k) in &meters {
                let src = match k {
                    0 => Src::Endpoint,
                    1 => Src::Process(cpid, true),
                    2 => Src::Process(me, false),
                    _ => Src::Mic,
                };
                let (m, p, s) = (m.clone(), phase.clone(), stop.clone());
                threads.push(std::thread::spawn(move || capture(src, m, p, s)));
            }
            std::thread::sleep(Duration::from_millis(500));
            for (i, name) in names.iter().enumerate() {
                match i {
                    1 => sv.SetMute(true, std::ptr::null()).unwrap(),
                    2 => {
                        sv.SetMute(false, std::ptr::null()).unwrap();
                        sv.SetMasterVolume(0.0, std::ptr::null()).unwrap();
                    }
                    3 => {
                        sv.SetMasterVolume(svol0, std::ptr::null()).unwrap();
                        ep.SetMute(true, std::ptr::null()).unwrap();
                    }
                    4 => {
                        ep.SetMute(false, std::ptr::null()).unwrap();
                        ep.SetMasterVolumeLevelScalar(0.0, std::ptr::null())
                            .unwrap();
                    }
                    5 => ep
                        .SetMasterVolumeLevelScalar(low, std::ptr::null())
                        .unwrap(),
                    _ => {}
                }
                say!("phase {i}: {name}");
                // Let the change and the buffers settle, then measure 2 s.
                phase.store(usize::MAX, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(600));
                phase.store(i, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(2000));
            }
            phase.store(usize::MAX, Ordering::Relaxed);
            stop.store(true, Ordering::Relaxed);
            for t in threads {
                let _ = t.join();
            }
            let _ = child.kill();
            let _ = child.wait();
            ep.SetMasterVolumeLevelScalar(vol0, std::ptr::null())
                .unwrap();
            ep.SetMute(mute0, std::ptr::null()).unwrap();
            say!(
                "restored endpoint volume {:.3} mute {}",
                ep.GetMasterVolumeLevelScalar().unwrap(),
                ep.GetMute().unwrap().as_bool()
            );
            say!("\n1 kHz level dBFS / whole signal dBFS / packets / silent-flagged / mean timestamp age ms");
            for (m, _) in &meters {
                say!(
                    "== {}{}",
                    m.name,
                    m.error
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|e| format!(" ERROR {e}"))
                        .unwrap_or_default()
                );
                for (i, a) in m.phases.lock().unwrap().iter().enumerate() {
                    let n = a.blocks.max(1) as f64;
                    say!(
                        "  {:<28} tone {:>7}  all {:>7}  pk {:>4}  silent {:>4}  tserr {:>3}  age {:.1}",
                        names[i],
                        db(a.tone / n),
                        db(a.all / n),
                        a.packets,
                        a.silent_flag,
                        a.ts_error,
                        a.age / a.packets.max(1) as f64 / 10_000.0
                    );
                }
            }
        }
    }
}
