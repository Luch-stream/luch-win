//! What this PC plays, for the receiver's `now_playing` (PROTOCOL.md 4d), as the Mac app tells it: title, artist,
//! album, the player app, playing or paused, the position and length, the cover as a link on this PC. Sent when it
//! changes; the receiver moves the position on by itself while it plays. Windows reads it from the system media
//! controls (win/media.rs); this part is plain data, tested anywhere.

use std::path::PathBuf;

use serde_json::{json, Value};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Info {
    /// A player has a session at all; without one the receiver is told "stopped".
    pub present: bool,
    pub playing: bool,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub app: Option<String>,
    /// Seconds.
    pub dur: Option<f64>,
    /// Seconds, as of `at_us` on a monotonic clock.
    pub pos: Option<f64>,
    pub at_us: u64,
    /// The cover, saved on this PC, and its media type.
    pub art: Option<(PathBuf, &'static str)>,
    /// The player can seek to a point (the remote's skip keys then move the position).
    pub can_seek: bool,
}

/// A position read again that is off by more than this from where playing would have taken it: a seek.
const JUMP_S: f64 = 2.0;

fn tenths(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

impl Info {
    /// The position at `now_us`: the last one read, moved on by the time since while it plays, within the length.
    pub fn position(&self, now_us: u64) -> Option<f64> {
        let mut pos = self.pos?;
        if self.playing {
            pos += now_us.saturating_sub(self.at_us) as f64 / 1e6;
        }
        if let Some(d) = self.dur.filter(|d| *d > 0.0) {
            pos = pos.min(d);
        }
        Some(tenths(pos.max(0.0)))
    }

    /// The protocol message; `art` is the cover's link on this PC when there is one.
    pub fn message(&self, now_us: u64, art: Option<&str>) -> Value {
        let state = if !self.present {
            "stopped"
        } else if self.playing {
            "playing"
        } else {
            "paused"
        };
        let mut m = json!({"t": "now_playing", "state": state});
        if !self.present {
            return m;
        }
        let o = m.as_object_mut().unwrap();
        for (k, v) in [
            ("title", &self.title),
            ("artist", &self.artist),
            ("album", &self.album),
            ("app", &self.app),
        ] {
            if let Some(v) = v.as_ref().filter(|v| !v.is_empty()) {
                o.insert(k.into(), json!(v));
            }
        }
        if let Some(d) = self.dur.filter(|d| *d > 0.0) {
            o.insert("dur".into(), json!(tenths(d)));
        }
        if let Some(p) = self.position(now_us) {
            o.insert("pos".into(), json!(p));
        }
        if let Some(a) = art {
            o.insert("art".into(), json!(a));
        }
        let mut can = vec!["play_pause", "next", "previous"];
        if self.can_seek {
            can.push("seek");
        }
        o.insert("can".into(), json!(can));
        m
    }

    /// Whether the receiver should hear about `now` after this: something it shows changed, or the position jumped.
    pub fn told_differs(&self, now: &Info) -> bool {
        let shown = |i: &Info| {
            (
                i.present,
                i.playing,
                i.title.clone(),
                i.artist.clone(),
                i.album.clone(),
                i.app.clone(),
                i.dur.map(tenths),
                i.art.as_ref().map(|a| a.0.clone()),
                i.can_seek,
            )
        };
        if shown(self) != shown(now) {
            return true;
        }
        match (self.position(now.at_us), now.position(now.at_us)) {
            (Some(a), Some(b)) => (a - b).abs() > JUMP_S,
            (a, b) => a.is_some() != b.is_some(),
        }
    }
}

/// What the remote's key does to the player (PROTOCOL.md 4d `media_key`), for players that take actions by name.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Key {
    PlayPause,
    Play,
    Pause,
    Next,
    Previous,
    Stop,
    /// Seconds, forward or back.
    Seek(f64),
}

impl Key {
    /// The remote's skip keys move 10 s back and 30 s forward, as the receiver's own player does.
    pub fn parse(key: &str) -> Option<Key> {
        Some(match key {
            "play_pause" => Key::PlayPause,
            "play" => Key::Play,
            "pause" => Key::Pause,
            "next" => Key::Next,
            "previous" => Key::Previous,
            "stop" => Key::Stop,
            "seek_forward" => Key::Seek(30.0),
            "seek_back" => Key::Seek(-10.0),
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song() -> Info {
        Info {
            present: true,
            playing: true,
            title: Some("Song".into()),
            artist: Some("Band".into()),
            album: Some("Album".into()),
            app: Some("Spotify".into()),
            dur: Some(215.04),
            pos: Some(12.0),
            at_us: 1_000_000,
            art: None,
            can_seek: true,
        }
    }

    #[test]
    fn the_message_is_the_macs() {
        let m = song().message(3_500_000, Some("http://192.168.1.2:4000/x/cover.jpg"));
        assert_eq!(m["t"], "now_playing");
        assert_eq!(m["state"], "playing");
        assert_eq!(
            (
                m["title"].as_str(),
                m["artist"].as_str(),
                m["album"].as_str()
            ),
            (Some("Song"), Some("Band"), Some("Album"))
        );
        assert_eq!(m["app"], "Spotify");
        assert_eq!(m["dur"], 215.0);
        assert_eq!(m["pos"], 14.5, "moved on by 2.5 s of playing");
        assert_eq!(m["art"], "http://192.168.1.2:4000/x/cover.jpg");
        assert_eq!(m["can"], json!(["play_pause", "next", "previous", "seek"]));
    }

    #[test]
    fn paused_stays_put_and_nothing_is_stopped() {
        let mut s = song();
        s.playing = false;
        assert_eq!(s.message(9_000_000, None)["pos"], 12.0);
        assert_eq!(s.message(9_000_000, None)["state"], "paused");
        let none = Info::default().message(0, None);
        assert_eq!(none, json!({"t": "now_playing", "state": "stopped"}));
    }

    #[test]
    fn a_change_or_a_seek_is_told_and_time_passing_is_not() {
        let a = song();
        let mut later = song();
        later.at_us = 6_000_000;
        later.pos = Some(17.0); // 5 s of playing
        assert!(!a.told_differs(&later));
        let mut seeked = later.clone();
        seeked.pos = Some(90.0);
        assert!(a.told_differs(&seeked));
        let mut paused = later.clone();
        paused.playing = false;
        assert!(a.told_differs(&paused));
        let mut next = later;
        next.title = Some("Next song".into());
        assert!(a.told_differs(&next));
    }

    #[test]
    fn remote_keys() {
        assert_eq!(Key::parse("play_pause"), Some(Key::PlayPause));
        assert_eq!(Key::parse("seek_forward"), Some(Key::Seek(30.0)));
        assert_eq!(Key::parse("seek_back"), Some(Key::Seek(-10.0)));
        assert_eq!(Key::parse("eject"), None);
    }
}
