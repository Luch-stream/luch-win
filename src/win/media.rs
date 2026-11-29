//! The player on this PC through Windows' system media controls (GlobalSystemMediaTransportControlsSessionManager:
//! what the volume flyout shows, Spotify, browsers, the Media Player): what plays, read for `now_playing`, and the
//! TV remote's keys done to it. A player that is not there is given the keyboard's media keys instead.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Storage::Streams::{DataReader, IRandomAccessStreamWithContentType};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use crate::nowplaying::{Info, Key};
use crate::pipeline::Clock;

/// Now in Windows' DateTime units (100 ns since 1601), for the timeline's "last updated".
fn now_filetime() -> i64 {
    // SAFETY: plain out-value.
    let ft = unsafe { windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime() };
    ((ft.dwHighDateTime as i64) << 32) | ft.dwLowDateTime as i64
}

fn manager() -> Option<Manager> {
    Manager::RequestAsync().ok()?.join().ok()
}

fn session() -> Option<Session> {
    manager()?.GetCurrentSession().ok()
}

/// The cover, saved under %TEMP%\luch-art by a name from its bytes (so the same cover is the same file).
fn save_cover(s: &IRandomAccessStreamWithContentType) -> Option<(PathBuf, &'static str)> {
    let size = s.Size().ok()? as u32;
    if size == 0 || size > 8 << 20 {
        return None;
    }
    let reader = DataReader::CreateDataReader(&s.GetInputStreamAt(0).ok()?).ok()?;
    reader.LoadAsync(size).ok()?.join().ok()?;
    let mut bytes = vec![0u8; size as usize];
    reader.ReadBytes(&mut bytes).ok()?;
    let mime = match s
        .ContentType()
        .map(|c| c.to_string())
        .unwrap_or_default()
        .as_str()
    {
        "image/png" => "image/png",
        _ if bytes.starts_with(&[0x89, b'P', b'N', b'G']) => "image/png",
        _ => "image/jpeg",
    };
    let mut h: u64 = 0xcbf29ce484222325; // FNV-1a
    for b in &bytes {
        h = (h ^ *b as u64).wrapping_mul(0x100000001b3);
    }
    let dir = std::env::temp_dir().join("luch-art");
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join(format!(
        "{h:016x}.{}",
        if mime == "image/png" { "png" } else { "jpg" }
    ));
    if !path.exists() {
        std::fs::write(&path, &bytes).ok()?;
    }
    Some((path, mime))
}

/// What plays now, with the position as of `now_us` on `clock`.
pub fn read(clock: &dyn Clock) -> Info {
    let now_us = clock.now_us();
    let Some(s) = session() else {
        return Info {
            at_us: now_us,
            ..Default::default()
        };
    };
    let mut i = Info {
        present: true,
        at_us: now_us,
        ..Default::default()
    };
    if let Ok(p) = s.TryGetMediaPropertiesAsync().and_then(|a| a.join()) {
        let text = |r: windows::core::Result<windows::core::HSTRING>| {
            r.ok()
                .map(|h| h.to_string())
                .filter(|t| !t.trim().is_empty())
        };
        i.title = text(p.Title());
        i.artist = text(p.Artist());
        i.album = text(p.AlbumTitle());
        if let Ok(t) = p.Thumbnail() {
            i.art = t
                .OpenReadAsync()
                .and_then(|a| a.join())
                .ok()
                .and_then(|s| save_cover(&s));
        }
    }
    if let Ok(pb) = s.GetPlaybackInfo() {
        i.playing = pb.PlaybackStatus().is_ok_and(|st| st == Status::Playing);
        i.can_seek = pb
            .Controls()
            .and_then(|c| c.IsPlaybackPositionEnabled())
            .unwrap_or(false);
    }
    if let Ok(t) = s.GetTimelineProperties() {
        let end = t.EndTime().map(|d| d.Duration).unwrap_or(0)
            - t.StartTime().map(|d| d.Duration).unwrap_or(0);
        if end > 0 {
            i.dur = Some(end as f64 / 1e7);
            let mut pos = t.Position().map(|d| d.Duration).unwrap_or(0) as f64 / 1e7;
            // The position is as of the player's last update: moved on to now while it plays.
            if i.playing {
                if let Ok(at) = t.LastUpdatedTime() {
                    pos += (now_filetime() - at.UniversalTime).max(0) as f64 / 1e7;
                }
            }
            i.pos = Some(pos.min(end as f64 / 1e7));
        }
    }
    // "Spotify.exe", "Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic", "Chrome": the app's own part, readable.
    i.app = s.SourceAppUserModelId().ok().map(|a| {
        let a = a.to_string();
        let a = a.rsplit('!').next().unwrap_or(&a).to_string();
        let a = a.trim_end_matches(".exe").trim_end_matches(".EXE");
        a.rsplit('.').next().unwrap_or(a).to_string()
    });
    i
}

/// The remote's key, done to the player; with no player, the keyboard's media key goes to whoever takes it.
pub fn press(key: &str) {
    let Some(k) = Key::parse(key) else { return };
    let done = session().and_then(|s| {
        macro_rules! ok {
            ($e:expr) => {
                $e.and_then(|a| a.join()).ok()
            };
        }
        match k {
            Key::PlayPause => ok!(s.TryTogglePlayPauseAsync()),
            Key::Play => ok!(s.TryPlayAsync()),
            Key::Pause => ok!(s.TryPauseAsync()),
            Key::Next => ok!(s.TrySkipNextAsync()),
            Key::Previous => ok!(s.TrySkipPreviousAsync()),
            Key::Stop => ok!(s.TryStopAsync()),
            Key::Seek(by) => {
                let t = s.GetTimelineProperties().ok()?;
                let now = t.Position().ok()?.Duration + (by * 1e7) as i64;
                ok!(s.TryChangePlaybackPositionAsync(now.max(0)))
            }
        }
    });
    if done != Some(true) {
        keyboard(k);
    }
}

fn keyboard(k: Key) {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    let vk = match k {
        Key::PlayPause | Key::Play | Key::Pause => VK_MEDIA_PLAY_PAUSE,
        Key::Next => VK_MEDIA_NEXT_TRACK,
        Key::Previous => VK_MEDIA_PREV_TRACK,
        Key::Stop => VK_MEDIA_STOP,
        Key::Seek(_) => return,
    };
    let input = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: flags,
                ..Default::default()
            },
        },
    };
    // SAFETY: two plain inputs, key down and up.
    unsafe {
        SendInput(
            &[input(KEYBD_EVENT_FLAGS(0)), input(KEYEVENTF_KEYUP)],
            std::mem::size_of::<INPUT>() as i32,
        )
    };
}

/// Tells `send` what plays now and at every change, every second, until `stop`; `share` gives the cover a link the
/// TV can fetch. On a thread of its own.
pub fn watch(
    stop: Arc<AtomicBool>,
    mut send: impl FnMut(serde_json::Value) + Send + 'static,
    share: impl Fn(&std::path::Path, &'static str) -> Option<String> + Send + 'static,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        // SAFETY: once on this thread, before WinRT.
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let clock = super::sys::Qpc::new();
        let mut told: Option<Info> = None;
        let mut link: Option<(PathBuf, Option<String>)> = None;
        while !stop.load(Ordering::Relaxed) {
            let now = read(&clock);
            if told.as_ref().is_none_or(|t| t.told_differs(&now)) {
                let art = now.art.as_ref().and_then(|(path, mime)| {
                    if link.as_ref().map(|l| &l.0) != Some(path) {
                        link = Some((path.clone(), share(path, mime)));
                    }
                    link.as_ref().and_then(|l| l.1.clone())
                });
                send(now.message(now.at_us, art.as_deref()));
                told = Some(now);
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    })
}
