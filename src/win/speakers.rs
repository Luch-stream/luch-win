//! This PC's speakers in step with a group (speakers.rs; docs/design.md, section 6a), on Windows 10 2004 and later
//! with nothing installed.
//!
//! - `capture` takes the place of the loopback for a group's sound: every app's session on the default output is
//!   turned down to −140 dB (`ISimpleAudioVolume`), each app is captured by process loopback (its process tree), and
//!   the captures, multiplied back, are mixed onto one timeline for the TVs and for the player here. An app's
//!   capture is opened before it is turned down, so the moment of the turn is heard as it played.
//! - `Here` plays that at the group's pts + D + this output's offset, on the default output, from the stream's own
//!   clock (`IAudioClock`), as a receiver does; it plays the calibration's sweeps like one too.
//! - What was turned down is written down first (%APPDATA%\Luch\speakers-turned-down) and put back on stop. A crash
//!   or a kill is put back by the guard (`luch-win speakers-guard PID`, started with the capture, waiting for this
//!   process to end); an app that ended while turned down keeps that volume (Windows keeps it per app), so its next
//!   session is put back as soon as it shows (`watch_left`, from the next start of Luch on).

use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::core::{implement, IUnknown, Interface, HRESULT, PWSTR};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, S_OK, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcessId, GetProcessTimes, OpenProcess, SetEvent,
    WaitForMultipleObjects, WaitForSingleObject, INFINITE, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE,
};

use super::audio;
use super::sys::{Mmcss, Qpc};
use crate::pipeline::Clock;
use crate::speakers::{self as sp, Entry};

// ---------- process loopback ----------

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(HANDLE);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _op: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        // SAFETY: the event lives until the activation's wait is over.
        unsafe { SetEvent(self.0) }
    }
}

/// A PROPVARIANT holding a VT_BLOB: the activation's parameters.
#[repr(C)]
struct Blob {
    vt: u16,
    reserved: [u16; 3],
    size: u32,
    data: *const u8,
}

/// An audio client of process loopback: what `pid` and its children play, after their sessions' volume.
pub fn process_loopback(pid: u32) -> windows::core::Result<IAudioClient> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let blob = Blob {
        vt: 65, // VT_BLOB
        reserved: [0; 3],
        size: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        data: &params as *const _ as *const u8,
    };
    // SAFETY: `blob` and `params` outlive the activation, which is waited for here; the handler only sets the
    // event, closed after the wait.
    unsafe {
        let event = CreateEventW(None, false, false, None)?;
        let done: IActivateAudioInterfaceCompletionHandler = Activated(event).into();
        let op = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&blob as *const Blob as *const PROPVARIANT),
            &done,
        );
        let op = match op {
            Ok(op) => op,
            Err(e) => {
                let _ = CloseHandle(event);
                return Err(e);
            }
        };
        let waited = WaitForSingleObject(event, 3000);
        let _ = CloseHandle(event);
        if waited != WAIT_OBJECT_0 {
            return Err(windows::core::Error::from(HRESULT(0x800705B4u32 as i32)));
            // ERROR_TIMEOUT
        }
        let mut hr = HRESULT(0);
        let mut unk: Option<IUnknown> = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok()?;
        unk.ok_or_else(|| windows::core::Error::from(HRESULT(0x80004003u32 as i32)))?
            .cast()
    }
}

/// Whether this Windows has process loopback (10 2004, build 19041, and later): asked once.
pub fn available() -> bool {
    static A: OnceLock<bool> = OnceLock::new();
    *A.get_or_init(|| {
        // SAFETY: COM on this thread for the activation (S_FALSE when it is on already).
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // SAFETY: a plain call.
        process_loopback(unsafe { GetCurrentProcessId() }).is_ok()
    })
}

/// One app's capture.
struct Cap {
    pid: u32,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: HANDLE,
}

impl Cap {
    fn open(pid: u32) -> windows::core::Result<Cap> {
        let client = process_loopback(pid)?;
        let fmt = audio::format();
        // SAFETY: COM calls on a client of ours, with a format that lives through the call.
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK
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
            let capture: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Cap {
                pid,
                client,
                capture,
                event,
            })
        }
    }

    /// Everything it has, into the mixer.
    fn drain(
        &self,
        mixer: &mut sp::Mixer,
        now: u64,
        pcm: &mut Vec<f32>,
    ) -> windows::core::Result<()> {
        // SAFETY: the buffer from GetBuffer is copied before ReleaseBuffer.
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags, mut qpc) = (0u32, 0u32, 0u64);
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let n = frames as usize * sp::CHANNELS;
                pcm.clear();
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    pcm.resize(n, 0.0);
                } else {
                    pcm.extend_from_slice(std::slice::from_raw_parts(data as *const f32, n));
                }
                self.capture.ReleaseBuffer(frames)?;
                let at = if flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                    now.saturating_sub(frames as u64)
                } else {
                    sp::frame_of(qpc)
                };
                mixer.push(self.pid, at, pcm, now);
            }
        }
        Ok(())
    }
}

impl Drop for Cap {
    fn drop(&mut self) {
        // SAFETY: our client and event.
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

// ---------- which processes ----------

/// Each process's parent.
fn parents() -> HashMap<u32, u32> {
    let mut m = HashMap::new();
    // SAFETY: a snapshot of ours, walked with a correctly sized entry and closed.
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return m;
        };
        let mut e = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut e).is_ok();
        while ok {
            m.insert(e.th32ProcessID, e.th32ParentProcessID);
            ok = Process32NextW(snap, &mut e).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    m
}

fn started(pid: u32) -> Option<u64> {
    // SAFETY: a handle of ours, closed; valid out-pointers.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let (mut c, mut x, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let r = GetProcessTimes(h, &mut c, &mut x, &mut k, &mut u);
        let _ = CloseHandle(h);
        r.ok()?;
        Some(((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64)
    }
}

/// The processes to capture: those whose sound is not in an ancestor's capture already (process loopback takes a
/// process with its children). A parent counts only when it started before its child (a reused id is not one).
fn roots(pids: &HashSet<u32>, up: &HashMap<u32, u32>) -> HashSet<u32> {
    pids.iter()
        .copied()
        .filter(|&pid| ancestors(pid, up).iter().all(|a| !pids.contains(a)))
        .collect()
}

/// A process's ancestors, nearest first, as far as each started before the one below it.
fn ancestors(pid: u32, up: &HashMap<u32, u32>) -> Vec<u32> {
    let mut out = Vec::new();
    let mut child = pid;
    for _ in 0..32 {
        let Some(&parent) = up.get(&child) else { break };
        if parent == 0 || parent == child || out.contains(&parent) {
            break;
        }
        match (started(parent), started(child)) {
            (Some(a), Some(b)) if a <= b => {}
            _ => break,
        }
        out.push(parent);
        child = parent;
    }
    out
}

/// Whether `pid`'s sound is in one of the captures of `open` (its own or an ancestor's).
fn in_tree(pid: u32, open: &HashSet<u32>, up: &HashMap<u32, u32>) -> bool {
    open.contains(&pid) || ancestors(pid, up).iter().any(|a| open.contains(a))
}

// ---------- the journal ----------

fn journal_file() -> Option<PathBuf> {
    crate::crash::config_dir().map(|d| d.join("speakers-turned-down"))
}

fn journal_lock() -> &'static Mutex<()> {
    static L: OnceLock<Mutex<()>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(()))
}

fn journal() -> Vec<Entry> {
    journal_file()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .map(|t| sp::parse_journal(&t))
        .unwrap_or_default()
}

fn write_journal(e: &[Entry]) {
    let Some(f) = journal_file() else { return };
    if e.is_empty() {
        let _ = std::fs::remove_file(f);
        return;
    }
    if let Some(d) = f.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let tmp = f.with_extension("tmp");
    if std::fs::write(&tmp, sp::journal_text(e)).is_ok() {
        let _ = std::fs::rename(&tmp, &f);
    }
}

/// Changes the journal on disk: `f` gets its entries.
fn edit_journal(f: impl FnOnce(&mut Vec<Entry>)) {
    let _held = journal_lock().lock().unwrap();
    let mut e = journal();
    f(&mut e);
    write_journal(&e);
}

fn remove_one(e: &mut Vec<Entry>, x: &Entry) {
    if let Some(i) = e.iter().position(|y| y == x) {
        e.remove(i);
    }
}

// ---------- the apps' sessions ----------

/// What Windows takes a COM string out of and wants freed.
fn take(p: PWSTR) -> String {
    // SAFETY: a string the session gave, freed once read.
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

struct Found {
    /// This run of the app's session, and the identifier Windows keeps its volume under.
    instance: String,
    id: String,
    pid: u32,
    volume: ISimpleAudioVolume,
    control: IAudioSessionControl2,
}

/// The default output's app sessions, but this process's and the system sounds' (no process to capture).
fn sessions(mgr: &IAudioSessionManager2, me: u32) -> Vec<Found> {
    let mut out = Vec::new();
    // SAFETY: COM calls on the session manager and the controls it gives.
    unsafe {
        let Ok(list) = mgr.GetSessionEnumerator() else {
            return out;
        };
        for i in 0..list.GetCount().unwrap_or(0) {
            let Ok(c) = list.GetSession(i) else { continue };
            let Ok(c2) = c.cast::<IAudioSessionControl2>() else {
                continue;
            };
            if c2
                .GetState()
                .map(|s| s == AudioSessionStateExpired)
                .unwrap_or(true)
                || c2.IsSystemSoundsSession() == S_OK
            {
                continue;
            }
            let pid = c2.GetProcessId().unwrap_or(0);
            if pid == 0 || pid == me {
                continue;
            }
            let (Ok(inst), Ok(id), Ok(volume)) = (
                c2.GetSessionInstanceIdentifier(),
                c2.GetSessionIdentifier(),
                c2.cast::<ISimpleAudioVolume>(),
            ) else {
                continue;
            };
            out.push(Found {
                instance: take(inst),
                id: take(id),
                pid,
                volume,
                control: c2,
            });
        }
    }
    out
}

/// A session turned down, with what it had.
struct Turned {
    pid: u32,
    instance: String,
    volume: ISimpleAudioVolume,
    control: IAudioSessionControl2,
    entry: Entry,
}

/// Every app session on one output, turned down while it lives; put back on drop.
struct Down {
    turned: Vec<Turned>,
}

impl Down {
    /// Turns down what is in `found` and not yet, and again what the person or the app turned up meanwhile (its new
    /// level is the one put back). A session still `present` but no longer in `found` (its capture ended) is put
    /// back; sessions gone are forgotten, their journal lines kept for their app's next run.
    fn turn(&mut self, found: &[Found], present: &HashSet<String>) {
        let wanted: HashSet<&str> = found.iter().map(|f| f.instance.as_str()).collect();
        let (keep, out): (Vec<Turned>, Vec<Turned>) = self
            .turned
            .drain(..)
            .partition(|t| wanted.contains(t.instance.as_str()));
        self.turned = keep;
        for t in out.into_iter().filter(|t| present.contains(&t.instance)) {
            put_back(t);
        }
        for f in found {
            // SAFETY: COM calls on the session's volume.
            let cur = unsafe { f.volume.GetMasterVolume() };
            let Ok(cur) = cur else { continue };
            if let Some(t) = self.turned.iter_mut().find(|t| t.instance == f.instance) {
                if sp::still_ours(cur, t.entry.set) {
                    continue;
                }
                let new = Entry {
                    id: f.id.clone(),
                    original: cur,
                    set: sp::turned_down(cur),
                };
                let old = std::mem::replace(&mut t.entry, new.clone());
                edit_journal(|e| {
                    remove_one(e, &old);
                    e.push(new.clone());
                });
                // SAFETY: as above.
                let _ = unsafe { t.volume.SetMasterVolume(new.set, std::ptr::null()) };
                continue;
            }
            // An app that ended while turned down comes back at that level (Windows keeps it): its line says what it
            // had.
            let mut entry = None;
            edit_journal(|e| {
                let known = e
                    .iter()
                    .find(|x| x.id == f.id && sp::still_ours(cur, x.set))
                    .cloned();
                entry = Some(known.unwrap_or_else(|| {
                    let x = Entry {
                        id: f.id.clone(),
                        original: cur,
                        set: sp::turned_down(cur),
                    };
                    e.push(x.clone());
                    x
                }));
            });
            let entry = entry.expect("set in the edit");
            // SAFETY: as above.
            let _ = unsafe { f.volume.SetMasterVolume(entry.set, std::ptr::null()) };
            eprintln!(
                "[luch-win] speakers: process {} turned down from {}",
                f.pid, entry.original
            );
            self.turned.push(Turned {
                pid: f.pid,
                instance: f.instance.clone(),
                volume: f.volume.clone(),
                control: f.control.clone(),
                entry,
            });
        }
    }
}

/// One session as it was, unless the person or the app moved it since; its journal line goes either way. A session
/// whose app has ended keeps its line: what Windows kept for the app is put back when it comes again (`watch_left`).
fn put_back(t: Turned) {
    // SAFETY: COM calls on the session's control and volume.
    let ended = unsafe { t.control.GetState() }.map_or(true, |s| s == AudioSessionStateExpired);
    if ended {
        return;
    }
    // SAFETY: as above; a session gone fails and keeps its line.
    let cur = unsafe { t.volume.GetMasterVolume() };
    let Ok(cur) = cur else { return };
    if sp::still_ours(cur, t.entry.set) {
        // SAFETY: as above.
        if unsafe { t.volume.SetMasterVolume(t.entry.original, std::ptr::null()) }.is_err() {
            return;
        }
        eprintln!(
            "[luch-win] speakers: process {} put back to {}",
            t.pid, t.entry.original
        );
    }
    edit_journal(|e| remove_one(e, &t.entry));
}

impl Drop for Down {
    fn drop(&mut self) {
        for t in self.turned.drain(..) {
            put_back(t);
        }
    }
}

#[implement(IAudioSessionNotification)]
struct Created(HANDLE);

impl IAudioSessionNotification_Impl for Created_Impl {
    fn OnSessionCreated(
        &self,
        _s: windows::core::Ref<IAudioSessionControl>,
    ) -> windows::core::Result<()> {
        // SAFETY: the capture's own event, alive while it is registered.
        unsafe { SetEvent(self.0) }
    }
}

// ---------- after a crash ----------

/// Whether this process has sessions turned down now (the journal is the capture's then).
static TURNED_DOWN: AtomicBool = AtomicBool::new(false);

/// Puts back what the journal says was turned down and is still at that level, on every output; forgets what the
/// person moved since. Returns how many apps are still to come back (not running now).
pub fn put_back_left() -> usize {
    if TURNED_DOWN.load(Ordering::Relaxed) {
        return 0;
    }
    let _held = journal_lock().lock().unwrap();
    let mut left = journal();
    if left.is_empty() {
        return 0;
    }
    // SAFETY: COM on this thread (S_FALSE when it is on already); calls on the enumerator and what it gives.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(devices) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return left.len();
        };
        let Ok(all) = devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return left.len();
        };
        for i in 0..all.GetCount().unwrap_or(0) {
            let Ok(dev) = all.Item(i) else { continue };
            let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            for f in sessions(&mgr, GetCurrentProcessId()) {
                let Ok(cur) = f.volume.GetMasterVolume() else {
                    continue;
                };
                let Some(e) = left.iter().find(|e| e.id == f.id).cloned() else {
                    continue;
                };
                if sp::still_ours(cur, e.set) {
                    if f.volume
                        .SetMasterVolume(e.original, std::ptr::null())
                        .is_err()
                    {
                        continue;
                    }
                    eprintln!(
                        "[luch-win] speakers: an app's volume put back ({})",
                        e.original
                    );
                }
                remove_one(&mut left, &e);
            }
        }
    }
    write_journal(&left);
    left.len()
}

/// Puts back what a crash left turned down, now and then every 2 s for the apps that come back later, on a thread
/// of its own, until nothing is left.
pub fn watch_left() {
    static ON: AtomicBool = AtomicBool::new(false);
    if journal().is_empty() || ON.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        while put_back_left() > 0 || TURNED_DOWN.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(2));
        }
        ON.store(false, Ordering::Relaxed);
    });
}

/// `luch-win speakers-guard PID`: waits for that Luch to end, then puts back what it left turned down.
pub fn guard(pid: u32) -> Result<(), String> {
    // SAFETY: a handle of ours, waited on and closed.
    unsafe {
        let h = OpenProcess(PROCESS_SYNCHRONIZE, false, pid).map_err(|e| format!("{pid}: {e}"))?;
        WaitForSingleObject(h, INFINITE);
        let _ = CloseHandle(h);
    }
    put_back_left();
    Ok(())
}

/// The guard for this process, killed again when all is put back in order.
struct Guard(Option<std::process::Child>);

impl Guard {
    fn start() -> Guard {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let child = std::env::current_exe().ok().and_then(|exe| {
            std::process::Command::new(exe)
                .arg("speakers-guard")
                // SAFETY: a plain call.
                .arg(unsafe { GetCurrentProcessId() }.to_string())
                .creation_flags(CREATE_NO_WINDOW)
                .spawn()
                .ok()
        });
        Guard(child)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Some(c) = &mut self.0 {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

struct Flag;

impl Drop for Flag {
    fn drop(&mut self) {
        TURNED_DOWN.store(false, Ordering::Relaxed);
        // What ended while turned down is put back when it comes back.
        watch_left();
    }
}

// ---------- the capture ----------

fn default_id(devices: &IMMDeviceEnumerator) -> Option<String> {
    // SAFETY: COM calls; the id is freed once read.
    unsafe {
        Some(take(
            devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .ok()?
                .GetId()
                .ok()?,
        ))
    }
}

/// A group's sound with this PC's speakers in step: `f` gets the sound as the apps played it (interleaved float
/// stereo at 48 kHz, with the QPC time in 100 ns of its first frame), what `here` plays goes to it. Until `stop`;
/// every app is put back as it was on return, and when the default output changes.
pub fn capture(
    here: &Here,
    stop: &AtomicBool,
    mut f: impl FnMut(&[f32], u64),
) -> Result<(), String> {
    let _mmcss = Mmcss::pro_audio();
    let _guard = Guard::start();
    TURNED_DOWN.store(true, Ordering::Relaxed);
    let _flag = Flag;
    let clock = Qpc::new();
    let now = || sp::frame_of(clock.now_us() * 10);
    // SAFETY: COM on this thread; the calls below are on objects it gives, the events ours.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("audio devices: {e}"))?;
        let wake = CreateEventW(None, false, false, None).map_err(|e| e.to_string())?;
        let me = GetCurrentProcessId();
        let mut mixer = sp::Mixer::new(now());
        let mut pcm = Vec::new();
        'output: while !stop.load(Ordering::Relaxed) {
            let device = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| format!("no output: {e}"))?;
            let id = default_id(&devices).unwrap_or_default();
            let mgr: IAudioSessionManager2 = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("sessions: {e}"))?;
            // New sessions are turned down at once (the list must have been asked for once first).
            let _ = mgr.GetSessionEnumerator();
            let created: IAudioSessionNotification = Created(wake).into();
            let _ = mgr.RegisterSessionNotification(&created);
            let mut caps: Vec<Cap> = Vec::new();
            // Dropped before the captures: put back while they still hear the turn.
            let mut down = Down { turned: Vec::new() };
            let mut pids: HashSet<u32> = HashSet::new();
            let mut failed: HashSet<u32> = HashSet::new();
            // The captures open at the last look, and the processes whose sound they take.
            let mut open = 0usize;
            let mut covered: HashSet<u32> = HashSet::new();
            let (mut next_scan, mut next_device) = (Instant::now(), Instant::now());
            eprintln!("[luch-win] speakers: the apps' sound plays here in step");
            loop {
                if stop.load(Ordering::Relaxed) {
                    drop(down);
                    let _ = mgr.UnregisterSessionNotification(&created);
                    break 'output;
                }
                let mut handles: Vec<HANDLE> = caps.iter().map(|c| c.event).collect();
                handles.push(wake);
                let woke = WaitForMultipleObjects(&handles, false, 5);
                let t = now();
                caps.retain(|c| {
                    let ok = c.drain(&mut mixer, t, &mut pcm).is_ok();
                    if !ok {
                        mixer.remove(c.pid);
                    }
                    ok
                });
                let created_now = woke.0 == WAIT_OBJECT_0.0 + handles.len() as u32 - 1;
                if created_now || Instant::now() >= next_scan {
                    next_scan = Instant::now() + Duration::from_millis(50);
                    if Instant::now() >= next_device {
                        next_device = Instant::now() + Duration::from_millis(500);
                        if default_id(&devices).is_some_and(|d| d != id) {
                            eprintln!(
                                "[luch-win] speakers: another output, the apps go over to it"
                            );
                            drop(down);
                            let _ = mgr.UnregisterSessionNotification(&created);
                            continue 'output;
                        }
                    }
                    let found = sessions(&mgr, me);
                    let now_pids: HashSet<u32> = found.iter().map(|s| s.pid).collect();
                    if now_pids != pids || caps.len() != open {
                        pids = now_pids;
                        let up = parents();
                        let want = roots(&pids, &up);
                        caps.retain(|c| {
                            let keep = want.contains(&c.pid);
                            if !keep {
                                mixer.remove(c.pid);
                            }
                            keep
                        });
                        failed.retain(|p| pids.contains(p));
                        for &pid in &want {
                            if caps.iter().any(|c| c.pid == pid) || failed.contains(&pid) {
                                continue;
                            }
                            match Cap::open(pid) {
                                Ok(c) => caps.push(c),
                                Err(e) => {
                                    eprintln!(
                                        "[luch-win] speakers: process {pid} not captured: {e}"
                                    );
                                    failed.insert(pid);
                                }
                            }
                        }
                        open = caps.len();
                        let with: HashSet<u32> = caps.iter().map(|c| c.pid).collect();
                        covered = pids
                            .iter()
                            .copied()
                            .filter(|&p| in_tree(p, &with, &up))
                            .collect();
                    }
                    // Only an app whose sound is captured is turned down (else it would be lost).
                    let present: HashSet<String> =
                        found.iter().map(|s| s.instance.clone()).collect();
                    let take: Vec<Found> = found
                        .into_iter()
                        .filter(|s| covered.contains(&s.pid))
                        .collect();
                    down.turn(&take, &present);
                }
                if let Some((at, tv, mine)) = mixer.pull(now()) {
                    here.push(at, &mine);
                    f(&tv, sp::time_of(at));
                }
            }
        }
        let _ = CloseHandle(wake);
    }
    Ok(())
}

// ---------- the player ----------

fn offsets_file() -> Option<PathBuf> {
    crate::crash::config_dir().map(|d| d.join("speakers.json"))
}

/// The offset kept for an output (its endpoint id), ms: what the calibration set for it.
fn saved_offset(endpoint: &str) -> f64 {
    offsets_file()
        .and_then(|f| std::fs::read_to_string(f).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["offset_ms"][endpoint].as_f64())
        .unwrap_or(0.0)
}

fn save_offset(endpoint: &str, ms: f64) {
    let Some(f) = offsets_file() else { return };
    let mut v: Value = std::fs::read_to_string(&f)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    if !v["offset_ms"].is_object() {
        v["offset_ms"] = json!({});
    }
    v["offset_ms"][endpoint] = json!(ms);
    let _ = std::fs::write(f, v.to_string());
}

/// A probe being played here, and where its answer goes.
type Probe = (sp::Sweeps, Box<dyn Fn(&Value) + Send>);

/// This PC's speakers as a member of the group: what `capture` gives is played at pts + D + offset.
pub struct Here {
    /// The group's D for the sound, 0.1 ms, as its packets carry it.
    d: Arc<AtomicU16>,
    /// The group's pts clock starts here, QPC µs.
    base_us: u64,
    line: Mutex<sp::DelayLine>,
    offset_ms: Mutex<f64>,
    need_ms: Mutex<Option<f64>>,
    endpoint: Mutex<String>,
    /// The frame of capture time the player reads now.
    reading: AtomicU64,
    probe: Mutex<Option<Probe>>,
    stop: AtomicBool,
}

impl Here {
    pub fn new(d: Arc<AtomicU16>, base_us: u64) -> Arc<Here> {
        Arc::new(Here {
            d,
            base_us,
            line: Mutex::new(sp::DelayLine::new(8)),
            offset_ms: Mutex::new(0.0),
            need_ms: Mutex::new(None),
            endpoint: Mutex::new(String::new()),
            reading: AtomicU64::new(0),
            probe: Mutex::new(None),
            stop: AtomicBool::new(false),
        })
    }

    fn push(&self, at: u64, pcm: &[f32]) {
        self.line.lock().unwrap().push(at, pcm);
    }

    /// What D must at least be for it (PROTOCOL.md 4k `need_ms`): the mixer's wait, the stream's buffer and
    /// latency, and 3 ms; None until it plays.
    pub fn need_ms(&self) -> Option<f64> {
        *self.need_ms.lock().unwrap()
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }

    /// The player, on a thread of its own until `stop`.
    pub fn start(self: &Arc<Self>) -> JoinHandle<()> {
        let me = self.clone();
        std::thread::spawn(move || {
            // SAFETY: once on this thread, before WASAPI.
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let _mmcss = Mmcss::pro_audio();
            while !me.stop.load(Ordering::Relaxed) {
                if let Err(e) = me.play() {
                    eprintln!("[luch-win] speakers: {e}");
                    *me.need_ms.lock().unwrap() = None;
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
        })
    }

    /// Plays on the default output until it changes or `stop`.
    fn play(&self) -> windows::core::Result<()> {
        // SAFETY: COM calls on a client of ours; the render buffer is written within its size before release.
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let id = take(device.GetId()?);
            let offset = saved_offset(&id);
            *self.offset_ms.lock().unwrap() = offset;
            *self.endpoint.lock().unwrap() = id.clone();
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
            let fmt = audio::format();
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                0,
                0,
                &fmt.Format,
                None,
            )?;
            let event = CreateEventW(None, false, false, None)?;
            client.SetEventHandle(event)?;
            let render: IAudioRenderClient = client.GetService()?;
            let clock: IAudioClock = client.GetService()?;
            let freq = clock.GetFrequency()?.max(1);
            let size = client.GetBufferSize()?;
            let latency = client.GetStreamLatency()?;
            let need = sp::MAX_WAIT as f64 * 1000.0 / sp::RATE as f64
                + size as f64 * 1000.0 / sp::RATE as f64
                + latency as f64 / 10_000.0
                + 3.0;
            *self.need_ms.lock().unwrap() = Some((need * 10.0).round() / 10.0);
            eprintln!(
                "[luch-win] speakers: playing here, buffer {:.1} ms, latency {:.1} ms, offset {offset:+.1} ms",
                size as f64 * 1000.0 / sp::RATE as f64,
                latency as f64 / 10_000.0
            );
            client.Start()?;
            let mut written = 0u64;
            let mut cursor = sp::Cursor::default();
            let mut checked = Instant::now();
            let r = (|| -> windows::core::Result<()> {
                while !self.stop.load(Ordering::Relaxed) {
                    WaitForSingleObject(event, 20);
                    if checked.elapsed() > Duration::from_millis(500) {
                        checked = Instant::now();
                        if default_id(&devices).is_some_and(|d| d != id) {
                            return Ok(());
                        }
                    }
                    let free = size - client.GetCurrentPadding()?;
                    if free == 0 {
                        continue;
                    }
                    let (mut pos, mut qpc) = (0u64, 0u64);
                    clock.GetPosition(&mut pos, Some(&mut qpc))?;
                    let played = (pos as u128 * sp::RATE as u128 / freq as u128) as u64;
                    // When the frame written next is played, QPC 100 ns.
                    let next = qpc + sp::time_of(written.saturating_sub(played));
                    let d = self.d.load(Ordering::Relaxed) as f64 / 10.0;
                    let offset = *self.offset_ms.lock().unwrap();
                    let line = self.line.lock().unwrap();
                    let want = sp::wanted(next, d, offset, line.end(), 480);
                    let buf = render.GetBuffer(free)?;
                    let out = std::slice::from_raw_parts_mut(buf as *mut f32, free as usize * 2);
                    let mut probe = self.probe.lock().unwrap();
                    let base = self.base_us as i64;
                    cursor.read(&line, want, free as usize, out, |k, src, frame| {
                        if let Some((s, _)) = probe.as_mut() {
                            let at = (next + sp::time_of(k as u64)) as i64 / 10 - base;
                            s.apply(src, at, frame);
                        }
                    });
                    drop(line);
                    render.ReleaseBuffer(free, 0)?;
                    written += free as u64;
                    self.reading.store(cursor.pos, Ordering::Relaxed);
                    // A probe is answered once its last sweep has been played out.
                    let finished = probe.as_ref().is_some_and(|(s, _)| {
                        s.done()
                            && s.played.iter().flatten().max().is_some_and(|&last| {
                                let now_pts = (qpc / 10) as i64 - base;
                                now_pts > last + (s.frames() * 1_000_000 / sp::RATE as u64) as i64
                            })
                    });
                    if finished {
                        if let Some((s, reply)) = probe.take() {
                            reply(&json!({"t": "probe_done", "id": s.id,
                                          "played": s.played.iter().flatten().collect::<Vec<_>>(),
                                          "src": "timestamp"}));
                        }
                    }
                }
                Ok(())
            })();
            let _ = client.Stop();
            let _ = CloseHandle(event);
            r
        }
    }

    /// A `probe` of the calibration (PROTOCOL.md 4k), its answer to `reply`.
    fn probe(&self, v: &Value, reply: Box<dyn Fn(&Value) + Send>) {
        let id = v["id"].as_str().unwrap_or("").to_string();
        let refuse = |code: &str| {
            reply(&json!({"t": "error", "for": "probe", "id": id, "code": code}));
        };
        let (Some(at), Some(n), Some(ms), Some(gap)) = (
            v["at"].as_i64(),
            v["n"].as_u64(),
            v["ms"].as_u64(),
            v["gap_ms"].as_u64(),
        ) else {
            return refuse("bad_request");
        };
        if self.need_ms().is_none() {
            return refuse("not_playing");
        }
        if !(1..=16).contains(&n) || !(10..=2000).contains(&ms) {
            return refuse("bad_request");
        }
        let gain = v["gain"].as_f64().unwrap_or(0.3).clamp(0.0, 0.5);
        let (f0, f1) = (
            v["f0"].as_f64().unwrap_or(crate::calibrate::F0),
            v["f1"].as_f64().unwrap_or(crate::calibrate::F1),
        );
        let starts: Vec<u64> = (0..n)
            .map(|i| {
                let pts = at + (i * (ms + gap) * 1000) as i64;
                sp::frame_of((self.base_us as i64 + pts).max(0) as u64 * 10)
            })
            .collect();
        if starts[0] <= self.reading.load(Ordering::Relaxed) + 480 {
            return refuse("late");
        }
        let s = sp::Sweeps::new(&id, starts, f0, f1, ms as f64, gain);
        *self.probe.lock().unwrap() = Some((s, reply));
    }

    /// The calibration's member for this PC's speakers: it plays probes, takes its offset, and answers in `inbox`.
    pub fn member(
        self: &Arc<Self>,
        name: &str,
        inbox: Arc<crate::calibrate::Inbox>,
    ) -> crate::calibrate::Member {
        let here = self.clone();
        crate::calibrate::Member {
            id: HERE_ID.into(),
            name: name.into(),
            send: Box::new(move |v: &Value| {
                match v["t"].as_str() {
                    Some("probe") => {
                        let inbox = inbox.clone();
                        here.probe(v, Box::new(move |m: &Value| inbox.put(HERE_ID, m)));
                    }
                    Some("offset") => here.set_offset(v["ms"].as_f64().unwrap_or(0.0)),
                    _ => {}
                }
                true
            }),
        }
    }

    /// This output's own correction (positive: later), kept for it.
    pub fn set_offset(&self, ms: f64) {
        *self.offset_ms.lock().unwrap() = ms;
        let id = self.endpoint.lock().unwrap().clone();
        if !id.is_empty() {
            save_offset(&id, ms);
        }
    }
}

/// The member id of this PC's speakers in a calibration.
pub const HERE_ID: &str = "this-pc";
