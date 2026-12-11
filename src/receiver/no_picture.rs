//! A mirror whose picture does not come (PROTOCOL.md 4, "When sound comes and no picture"): from what reached the
//! receiver since the session's start, whether to say so and why. Sound or the sender's stats arrive, and for
//! [`AFTER_MS`] not one video datagram: the sender's stats tell a picture it does not make (0 fps, a shared app
//! hidden, its screen off) from one it sends that never arrives. Times in ms from the caller, any clock; luch-parity's
//! spec/no_picture.json is its test (a copy in no_picture_cases.json), as Android's NoPicture.

/// The file in the receiver's directory with what its last session said, for a problem report.
pub const LAST_SESSION: &str = "receiver-last-session.txt";

/// Nothing is said before this long after the start.
pub const AFTER_MS: u64 = 5000;

/// Why no picture came.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    AppHidden,
    ScreenOff,
    NotMade,
    NotArriving,
    Unknown,
}

impl Why {
    /// The name in the parity spec and the log.
    pub fn wire(self) -> &'static str {
        match self {
            Why::AppHidden => "app_hidden",
            Why::ScreenOff => "screen_off",
            Why::NotMade => "not_made",
            Why::NotArriving => "not_arriving",
            Why::Unknown => "unknown",
        }
    }
}

/// One session's judge: each `start` makes a new one.
#[derive(Debug)]
pub struct NoPicture {
    start: u64,
    heard: bool,
    video: bool,
    said: bool,
    clear: bool,
    /// The sender's latest fps, None before any stats said one.
    fps: Option<f64>,
    /// Its latest capture (app_hidden or screen_off), None when it says none or one not known here.
    capture: Option<&'static str>,
    stats: bool,
    told: Option<Why>,
}

impl NoPicture {
    pub fn new(start_ms: u64) -> Self {
        NoPicture {
            start: start_ms,
            heard: false,
            video: false,
            said: false,
            clear: false,
            fps: None,
            capture: None,
            stats: false,
            told: None,
        }
    }

    /// A sound packet arrived.
    pub fn audio(&mut self, _now_ms: u64) {
        self.heard = true;
    }

    /// A video datagram arrived. The first after the receiver said the picture was missing gives its delay, ms from
    /// the start, for the log; otherwise None.
    pub fn video(&mut self, now_ms: u64) -> Option<u64> {
        if std::mem::replace(&mut self.video, true) || !self.said {
            return None;
        }
        self.clear = true;
        Some(now_ms.saturating_sub(self.start))
    }

    /// A sender_stats: its `fps` (None: it gave none, the last one stays) and `capture` (None or one not known here:
    /// the screen; protocol/README.md: lenient field by field).
    pub fn sender_stats(&mut self, fps: Option<f64>, capture: Option<&str>) {
        self.stats = true;
        if let Some(f) = fps.filter(|f| *f >= 0.0) {
            self.fps = Some(f);
        }
        self.capture = match capture {
            Some("app_hidden") => Some("app_hidden"),
            Some("screen_off") => Some("screen_off"),
            _ => None,
        };
    }

    /// What to say now, None for nothing: too early, nothing heard, or the picture came.
    pub fn check(&mut self, now_ms: u64) -> Option<Why> {
        if self.video
            || now_ms.saturating_sub(self.start) < AFTER_MS
            || (!self.heard && !self.stats)
        {
            return None;
        }
        let w = match (self.capture, self.fps) {
            (Some("app_hidden"), _) => Why::AppHidden,
            (Some(_), _) => Why::ScreenOff,
            (None, Some(0.0)) => Why::NotMade,
            (None, Some(_)) => Why::NotArriving,
            (None, None) => Why::Unknown,
        };
        self.said = true;
        Some(w)
    }

    /// As `check`, but only a verdict other than the last one returned here: what is new to say.
    pub fn changed(&mut self, now_ms: u64) -> Option<Why> {
        let w = self.check(now_ms)?;
        if self.told == Some(w) {
            return None;
        }
        self.told = Some(w);
        Some(w)
    }

    /// True once after the picture came following something said: the words can go.
    pub fn cleared(&mut self) -> bool {
        std::mem::replace(&mut self.clear, false)
    }

    /// Whether a video datagram arrived.
    pub fn got_video(&self) -> bool {
        self.video
    }

    /// The verdict last returned by `changed`, None for none: for a problem report.
    pub fn told(&self) -> Option<Why> {
        self.told
    }
}

/// The receiver's log line of a verdict (PROTOCOL.md 4): `after_ms` from the start, the sound packets and video
/// datagrams counted, the sender's latest sender_stats (None: it sent none).
pub fn said_line(
    after_ms: u64,
    why: Why,
    sound: u64,
    datagrams: u64,
    stats: Option<&serde_json::Value>,
) -> String {
    let plain = |v: &serde_json::Value| match v.as_str() {
        Some(s) => s.to_string(),
        None => v.to_string(),
    };
    let sender = match stats {
        None => ", no sender_stats".to_string(),
        Some(st) => format!(
            ", sender says fps {}{}",
            plain(&st["fps"]),
            st.get("capture")
                .map(|c| format!(", capture {}", plain(c)))
                .unwrap_or_default()
        ),
    };
    format!(
        "no picture {} s after the start: {}; sound packets {sound}, video datagrams {datagrams}{sender}",
        after_ms / 1000,
        why.wire()
    )
}

/// The log line of a session's first video datagram: from where, how long after the start, and whether the receiver
/// had said by then that it had none (`late`).
pub fn video_line(from: std::net::SocketAddr, after_ms: u64, late: bool) -> String {
    format!(
        "video from {from}, {after_ms} ms after the start{}",
        if late {
            ": the picture came late, after the TV said it had none"
        } else {
            ""
        }
    )
}

/// The words on the receiver's screen, in its person's language (`lang`: en, ru, uk or it; others read English);
/// `who` the sender's name. As Android's no_picture_* strings.
pub fn words(why: Why, who: &str, lang: &str) -> String {
    match (lang, why) {
        ("ru", Why::AppHidden) => format!("{who} показывает одно приложение, а его нет на экране. Откройте его там, чтобы увидеть здесь."),
        ("ru", Why::ScreenOff) => format!("Экран {who} выключен. Включите его, чтобы увидеть здесь."),
        ("ru", Why::NotMade) => format!("Звук от {who} идёт, но изображение там не создаётся. Остановите показ там и начните снова."),
        ("ru", Why::NotArriving) => format!("Звук от {who} идёт, а изображение до этого ПК не доходит: его теряет сеть. Попробуйте другую Wi-Fi или поставьте их ближе."),
        ("ru", Why::Unknown) => format!("Звук от {who} идёт, изображения пока нет. Если оно не появится, остановите показ там и начните снова."),
        ("uk", Why::AppHidden) => format!("{who} показує один застосунок, а його немає на екрані. Відкрийте його там, щоб побачити тут."),
        ("uk", Why::ScreenOff) => format!("Екран {who} вимкнено. Увімкніть його, щоб побачити тут."),
        ("uk", Why::NotMade) => format!("Звук від {who} іде, але зображення там не створюється. Зупиніть показ там і почніть знову."),
        ("uk", Why::NotArriving) => format!("Звук від {who} іде, а зображення до цього комп’ютера не доходить: його губить мережа. Спробуйте іншу Wi-Fi або поставте їх ближче."),
        ("uk", Why::Unknown) => format!("Звук від {who} іде, зображення поки немає. Якщо воно не з’явиться, зупиніть показ там і почніть знову."),
        ("it", Why::AppHidden) => format!("{who} condivide una sola app, e quell'app non è sul suo schermo. Aprila lì per vederla qui."),
        ("it", Why::ScreenOff) => format!("Lo schermo di {who} è spento. Accendilo per vederlo qui."),
        ("it", Why::NotMade) => format!("Arriva l'audio da {who}, ma l'immagine non viene creata. Ferma la trasmissione lì e riavviala."),
        ("it", Why::NotArriving) => format!("Arriva l'audio da {who}, ma la sua immagine non raggiunge questo PC: la rete la perde. Prova un'altra Wi-Fi o avvicina i due dispositivi."),
        ("it", Why::Unknown) => format!("Arriva l'audio da {who}, ma ancora nessuna immagine. Se non arriva, ferma la trasmissione lì e riavviala."),
        (_, Why::AppHidden) => format!("{who} shares one app, and that app is not on its screen. Open it there to see it here."),
        (_, Why::ScreenOff) => format!("The screen of {who} is off. Turn it on to see it here."),
        (_, Why::NotMade) => format!("Sound comes from {who}, but it makes no picture. Stop the show there and start it again."),
        (_, Why::NotArriving) => format!("Sound comes from {who}, but its picture does not reach this PC. The network drops it: try another Wi-Fi, or bring the two closer."),
        (_, Why::Unknown) => format!("Sound comes from {who}, but no picture yet. If it does not come, stop the show there and start it again."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    /// Every case of luch-parity's spec/no_picture.json through the judge, as the parity driver runs them.
    #[test]
    fn every_parity_case() {
        let spec: Value = serde_json::from_str(include_str!("no_picture_cases.json")).unwrap();
        assert_eq!(spec["after_ms"].as_u64(), Some(AFTER_MS));
        let cases = spec["cases"].as_array().unwrap();
        assert_eq!(
            cases.len(),
            14,
            "luch-parity spec/no_picture.json has 14 cases"
        );
        for c in cases {
            let id = c["id"].as_str().unwrap();
            let start = 1_000_000u64;
            let mut judge = NoPicture::new(start);
            let events = c["events"].as_array().unwrap();
            let mut e = 0;
            let mut late = None;
            for check in c["checks"].as_array().unwrap() {
                let at = check["at_ms"].as_u64().unwrap();
                while e < events.len() && events[e]["at_ms"].as_u64().unwrap() <= at {
                    let ev = &events[e];
                    e += 1;
                    let t = start + ev["at_ms"].as_u64().unwrap();
                    if ev["audio"] == true {
                        judge.audio(t);
                    }
                    if ev["video"] == true {
                        if let Some(l) = judge.video(t) {
                            late = Some(l);
                        }
                    }
                    if let Some(s) = ev.get("stats").filter(|s| s.is_object()) {
                        judge.sender_stats(s["fps"].as_f64(), s["capture"].as_str());
                    }
                }
                let got = judge.check(start + at).map(Why::wire);
                assert_eq!(got, check["want"].as_str(), "{id} at {at}");
            }
            assert_eq!(
                late,
                c["late_ms"].as_u64(),
                "{id}: the picture's delay logged"
            );
        }
    }

    /// The lines PROTOCOL.md 4 gives, word for word.
    #[test]
    fn the_log_lines_are_the_protocols() {
        let st = serde_json::json!({"t": "sender_stats", "fps": 0, "capture": "app_hidden"});
        assert_eq!(
            said_line(5400, Why::AppHidden, 250, 0, Some(&st)),
            "no picture 5 s after the start: app_hidden; sound packets 250, video datagrams 0, sender says fps 0, \
             capture app_hidden"
        );
        assert_eq!(
            said_line(5000, Why::Unknown, 3, 0, None),
            "no picture 5 s after the start: unknown; sound packets 3, video datagrams 0, no sender_stats"
        );
        let st = serde_json::json!({"t": "sender_stats", "fps": 29.5});
        assert!(
            said_line(6000, Why::NotArriving, 1, 0, Some(&st)).ends_with("sender says fps 29.5")
        );
        let from: std::net::SocketAddr = "192.168.1.5:50000".parse().unwrap();
        assert_eq!(
            video_line(from, 30, false),
            "video from 192.168.1.5:50000, 30 ms after the start"
        );
        assert_eq!(
            video_line(from, 7210, true),
            "video from 192.168.1.5:50000, 7210 ms after the start: the picture came late, after the TV said it had none"
        );
    }

    /// Every reason has its words in each language, with the sender's name in them; another language reads English.
    #[test]
    fn every_reason_has_words_in_four_languages() {
        let all = [
            Why::AppHidden,
            Why::ScreenOff,
            Why::NotMade,
            Why::NotArriving,
            Why::Unknown,
        ];
        for lang in ["en", "ru", "uk", "it"] {
            let said: Vec<String> = all.iter().map(|w| words(*w, "Pixel", lang)).collect();
            for s in &said {
                assert!(s.contains("Pixel"), "{lang}: {s}");
            }
            let mut unique = said.clone();
            unique.dedup();
            assert_eq!(unique.len(), all.len(), "{lang}");
        }
        assert_eq!(
            words(Why::NotMade, "X", "de"),
            words(Why::NotMade, "X", "en")
        );
        assert_ne!(
            words(Why::NotMade, "X", "ru"),
            words(Why::NotMade, "X", "uk")
        );
    }

    #[test]
    fn say_once_a_why_then_quiet() {
        let mut j = NoPicture::new(0);
        j.audio(100);
        assert_eq!(j.changed(5000), Some(Why::Unknown));
        assert_eq!(
            j.changed(6000),
            None,
            "the same verdict again is not said again"
        );
        j.sender_stats(Some(0.0), None);
        assert_eq!(j.changed(7000), Some(Why::NotMade));
        assert_eq!(j.told(), Some(Why::NotMade));
        assert_eq!(j.video(8000), Some(8000));
        assert!(j.got_video());
        assert_eq!(j.changed(9000), None);
        assert!(j.cleared(), "the picture came: what was said goes");
        assert!(!j.cleared(), "once");
    }
}
