//! This PC as a receiver drives the sender (PROTOCOL.md 4i): what its person does in the picture's window (keys,
//! the mouse, gamepads) kept as state and sent to the sender as input datagrams, sealed with the session's key when
//! the sender asks for that. Nothing goes before the sender's grant, and what was done meanwhile is dropped; the
//! first use of a kind of device asks for it (`input_request`). The platform's window and gamepads feed `Change`s
//! in; `due` says when a datagram goes (at once on a change, every 50 ms while anything is held, three more after
//! everything is let go).

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::time::{Duration, Instant};

use ring::aead::LessSafeKey;
use serde_json::{json, Value};

use crate::input::wire::{self, Keys, Packet, Pad, Pointer, Record};

/// The state is sent again this often while anything is held or moving.
pub const AGAIN: Duration = Duration::from_millis(50);
/// Datagrams sent after everything was let go.
const TRAILING: u8 = 3;
/// A key event is repeated in every datagram for this long, at most `MAX_EVENTS` of them.
const KEEP_EVENT: Duration = Duration::from_millis(300);
const MAX_EVENTS: usize = 32;
/// How many datagrams say a gamepad is gone before it is left out.
const GONE_SENDS: u8 = 4;

/// The kinds of device the welcome offers and `input_request` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Keyboard,
    Mouse,
    Gamepad,
}

impl Kind {
    /// Its name in `input_request` (PROTOCOL.md 4i).
    pub fn name(self) -> &'static str {
        match self {
            Kind::Keyboard => "keyboard",
            Kind::Mouse => "mouse",
            Kind::Gamepad => "gamepad",
        }
    }

    /// What the grant's `accept` must list for it to be sent.
    fn accepted_as(self) -> &'static str {
        match self {
            Kind::Keyboard => "keyboard",
            Kind::Mouse => "pointer",
            Kind::Gamepad => "gamepad",
        }
    }
}

/// The welcome's fields for what this PC captures: a keyboard, a mouse and XInput gamepads, sealed when asked.
pub fn offer(w: &mut luch_proto::msg::Welcome) {
    w.input = Some(["keyboard", "mouse", "gamepad"].map(String::from).to_vec());
    w.input_sealed = Some(true);
}

/// One thing the person did in the picture's window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// An evdev key code (`input::map::evdev`) down or up; key repeat is the sender's own.
    Key { code: u16, down: bool },
    /// The pointer over the picture, 0..65535 from its left/top edge to its right/bottom one.
    PointerAt { x: u16, y: u16 },
    /// bit 0 left, 1 right, 2 middle, 3 back, 4 forward.
    Button { bit: u8, down: bool },
    /// Wheel movement, 120 a notch, positive down / right.
    Wheel { dy: i32, dx: i32 },
    /// A gamepad's state (`connected` false: unplugged).
    Pad(Pad),
    /// The window lost the focus, or the person took control back here: everything let go.
    ReleaseAll,
}

impl Change {
    fn kind(&self) -> Option<Kind> {
        match self {
            Change::Key { .. } => Some(Kind::Keyboard),
            Change::PointerAt { .. } | Change::Button { .. } | Change::Wheel { .. } => {
                Some(Kind::Mouse)
            }
            Change::Pad(_) => Some(Kind::Gamepad),
            Change::ReleaseAll => None,
        }
    }
}

/// Where the sender's answer stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    /// Nothing asked yet, or asked and not answered.
    Waiting,
    /// "no": nothing more is asked in this session.
    No,
    /// Granted, then taken back during the session ("off").
    Off,
    Yes {
        token: u64,
        accept: Vec<String>,
        sealed: bool,
    },
}

/// The input of one session, as it goes to the sender.
pub struct Outgoing {
    grant: Grant,
    /// The session's media key: input is sealed with it when the grant asks for that.
    key: Option<LessSafeKey>,
    began: Instant,
    seq: u32,
    requested: BTreeSet<Kind>,
    used: BTreeSet<Kind>,
    pointer: Pointer,
    /// Key events: their number, code, up or down, and when.
    events: VecDeque<(u16, u16, bool, Instant)>,
    next_event: u16,
    held: BTreeSet<u16>,
    /// Gamepads by index, and how many more datagrams carry one that is gone.
    pads: BTreeMap<u8, (Pad, u8)>,
    dirty: bool,
    next: Option<Instant>,
    trailing: u8,
}

impl Outgoing {
    /// `media_key`: the `key` of this session's `ready` (over TLS), which sealed input uses too.
    pub fn new(media_key: Option<&[u8]>, now: Instant) -> Outgoing {
        Outgoing {
            grant: Grant::Waiting,
            key: media_key.and_then(wire::key),
            began: now,
            seq: 0,
            requested: BTreeSet::new(),
            used: BTreeSet::new(),
            pointer: Pointer::default(),
            events: VecDeque::new(),
            next_event: 0,
            held: BTreeSet::new(),
            pads: BTreeMap::new(),
            dirty: false,
            next: None,
            trailing: 0,
        }
    }

    pub fn grant(&self) -> &Grant {
        &self.grant
    }

    /// Whether the sender takes what this PC sends now.
    pub fn granted(&self) -> bool {
        matches!(self.grant, Grant::Yes { .. })
    }

    /// The sender's `{"t":"input",...}`. A new grant starts clean: nothing done before it goes (no event is
    /// repeated, no key or button held then is pressed there).
    pub fn answer(&mut self, v: &Value) {
        match v["grant"].as_str().unwrap_or("") {
            "once" | "always" => {
                let Some(token) = v["token"]
                    .as_str()
                    .and_then(|t| u64::from_str_radix(t, 16).ok())
                else {
                    return;
                };
                let accept = v["accept"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let sealed = v["sealed"] == true && self.key.is_some();
                self.grant = Grant::Yes {
                    token,
                    accept,
                    sealed,
                };
                self.events.clear();
                self.held.clear();
                self.pointer.buttons = 0;
                self.dirty = true;
            }
            "no" => self.grant = Grant::No,
            "off" => self.grant = Grant::Off,
            _ => {}
        }
    }

    fn accepts(&self, k: Kind) -> bool {
        match &self.grant {
            Grant::Yes { accept, .. } => accept.iter().any(|a| a == k.accepted_as()),
            _ => false,
        }
    }

    /// Takes one change; an `input_request` to send when it is the first of its kind not asked for yet.
    pub fn apply(&mut self, c: Change, now: Instant) -> Option<Value> {
        let kind = c.kind();
        match c {
            Change::Key { code, down } => {
                let changed = if down {
                    self.held.insert(code)
                } else {
                    self.held.remove(&code)
                };
                if changed {
                    self.events.push_back((self.next_event, code, down, now));
                    self.next_event = self.next_event.wrapping_add(1);
                }
            }
            Change::PointerAt { x, y } => self.pointer.abs = Some((x, y)),
            Change::Button { bit, down } if bit < 5 => {
                if down {
                    self.pointer.buttons |= 1 << bit;
                } else {
                    self.pointer.buttons &= !(1 << bit);
                }
            }
            Change::Button { .. } => {}
            Change::Wheel { dy, dx } => {
                self.pointer.wheel.0 = self.pointer.wheel.0.wrapping_add(dy);
                self.pointer.wheel.1 = self.pointer.wheel.1.wrapping_add(dx);
            }
            Change::Pad(p) => {
                if p.connected {
                    self.pads.insert(p.index, (p, GONE_SENDS));
                } else if let Some(e) = self.pads.get_mut(&p.index) {
                    e.0.connected = false;
                }
            }
            Change::ReleaseAll => {
                for code in std::mem::take(&mut self.held) {
                    self.events.push_back((self.next_event, code, false, now));
                    self.next_event = self.next_event.wrapping_add(1);
                }
                self.pointer.buttons = 0;
                for (p, _) in self.pads.values_mut() {
                    *p = Pad {
                        index: p.index,
                        connected: p.connected,
                        ..Default::default()
                    };
                }
            }
        }
        if let Some(k) = kind {
            self.used.insert(k);
        }
        self.dirty = true;
        let k = kind?;
        let ask = matches!(self.grant, Grant::Waiting | Grant::Yes { .. })
            && !self.accepts(k)
            && self.requested.insert(k);
        ask.then(|| json!({"t": "input_request", "devices": [k.name()]}))
    }

    /// Anything held: a key, a button, a gamepad off centre, a key event still being repeated.
    fn busy(&self, now: Instant) -> bool {
        !self.held.is_empty()
            || self.pointer.buttons != 0
            || self.pads.values().any(|(p, _)| {
                p.connected
                    && *p
                        != Pad {
                            index: p.index,
                            connected: true,
                            ..Default::default()
                        }
            })
            || self
                .events
                .back()
                .is_some_and(|e| now.duration_since(e.3) < KEEP_EVENT)
    }

    /// The datagram to send now, if one is due.
    pub fn due(&mut self, now: Instant) -> Option<Vec<u8>> {
        let Grant::Yes { token, sealed, .. } = self.grant.clone() else {
            self.dirty = false;
            return None;
        };
        let go = if self.dirty {
            self.dirty = false;
            self.trailing = TRAILING;
            true
        } else if self.next.is_some_and(|t| now >= t) {
            if self.busy(now) {
                true
            } else if self.trailing > 0 {
                self.trailing -= 1;
                true
            } else {
                self.next = None;
                false
            }
        } else {
            false
        };
        if !go {
            return None;
        }
        self.next = Some(now + AGAIN);
        let p = self.packet(token, now);
        Some(wire::seal(
            &p,
            if sealed { self.key.as_ref() } else { None },
        ))
    }

    fn packet(&mut self, token: u64, now: Instant) -> Packet {
        while self
            .events
            .front()
            .is_some_and(|e| now.duration_since(e.3) >= KEEP_EVENT)
            || self.events.len() > MAX_EVENTS
        {
            self.events.pop_front();
        }
        let mut records = Vec::new();
        if self.used.contains(&Kind::Mouse) && self.accepts(Kind::Mouse) {
            records.push(Record::Pointer(self.pointer));
        }
        if self.used.contains(&Kind::Keyboard) && self.accepts(Kind::Keyboard) {
            records.push(Record::Keys(Keys {
                first: self.events.front().map_or(self.next_event, |e| e.0),
                events: self.events.iter().map(|e| (e.1, e.2)).collect(),
                held: self.held.iter().copied().collect(),
            }));
        }
        if self.accepts(Kind::Gamepad) {
            for (p, _) in self.pads.values() {
                records.push(Record::Gamepad(*p));
            }
            // One that is gone is said so a few times, then left out.
            for e in self.pads.values_mut().filter(|e| !e.0.connected) {
                e.1 = e.1.saturating_sub(1);
            }
            self.pads.retain(|_, e| e.0.connected || e.1 > 0);
        }
        self.seq = self.seq.wrapping_add(1);
        Packet {
            seq: self.seq,
            time_us: now.duration_since(self.began).as_micros() as u32,
            token,
            records,
        }
    }
}

/// An XInput gamepad's state as the protocol's record (SDL's button order, y positive down, triggers 0..65535).
#[allow(clippy::too_many_arguments)]
pub fn xinput_pad(
    index: u8,
    buttons: u16,
    left_trigger: u8,
    right_trigger: u8,
    lx: i16,
    ly: i16,
    rx: i16,
    ry: i16,
) -> Pad {
    // XINPUT_GAMEPAD_* bit, then its place in the record (PROTOCOL.md 4i).
    const MAP: [(u16, u32); 14] = [
        (0x1000, 0),  // A
        (0x2000, 1),  // B
        (0x4000, 2),  // X
        (0x8000, 3),  // Y
        (0x0020, 4),  // BACK
        (0x0010, 6),  // START
        (0x0040, 7),  // LEFT_THUMB
        (0x0080, 8),  // RIGHT_THUMB
        (0x0100, 9),  // LEFT_SHOULDER
        (0x0200, 10), // RIGHT_SHOULDER
        (0x0001, 11), // DPAD_UP
        (0x0002, 12), // DPAD_DOWN
        (0x0004, 13), // DPAD_LEFT
        (0x0008, 14), // DPAD_RIGHT
    ];
    let mut b = 0u32;
    for (x, bit) in MAP {
        if buttons & x != 0 {
            b |= 1 << bit;
        }
    }
    // XInput's y is up; the record's is down. -(-32768) does not fit: it is the far end down.
    let down = |v: i16| v.checked_neg().unwrap_or(i16::MAX);
    Pad {
        index,
        connected: true,
        buttons: b,
        left: (lx, down(ly)),
        right: (rx, down(ry)),
        triggers: (left_trigger as u16 * 257, right_trigger as u16 * 257),
    }
}

/// A point of the window's client area on the picture drawn in `rect` (left, top, width, height): 0..65535 each
/// way, clamped to its edges (the bars around it count as its edge).
pub fn on_picture(x: i32, y: i32, rect: (i32, i32, i32, i32)) -> (u16, u16) {
    let f = |v: i32, at: i32, n: i32| {
        let n = (n - 1).max(1) as i64;
        ((v - at).clamp(0, n as i32) as i64 * 65535 / n) as u16
    };
    (f(x, rect.0, rect.2), f(y, rect.1, rect.3))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::state::{Event, Tracker};

    fn grant(sealed: bool, accept: &[&str]) -> Value {
        json!({"t": "input", "grant": "once", "token": "00000000000000aa", "accept": accept, "sealed": sealed})
    }

    const ALL: [&str; 4] = ["touch", "pointer", "keyboard", "gamepad"];

    #[test]
    fn nothing_goes_before_the_grant_and_the_first_use_asks() {
        let t0 = Instant::now();
        let mut o = Outgoing::new(None, t0);
        let ask = o.apply(
            Change::Key {
                code: 30,
                down: true,
            },
            t0,
        );
        assert_eq!(
            ask,
            Some(json!({"t": "input_request", "devices": ["keyboard"]}))
        );
        assert_eq!(
            o.apply(
                Change::Key {
                    code: 30,
                    down: false
                },
                t0
            ),
            None,
            "asked once"
        );
        assert!(o.due(t0).is_none());
        assert_eq!(
            o.apply(Change::PointerAt { x: 1, y: 2 }, t0),
            Some(json!({"t": "input_request", "devices": ["mouse"]}))
        );
        o.answer(&json!({"t": "input", "grant": "no"}));
        assert_eq!(
            o.apply(Change::Pad(xinput_pad(0, 0, 0, 0, 0, 0, 0, 0)), t0),
            None
        );
        assert!(o.due(t0).is_none());
    }

    /// What this PC sends goes, through luch-win's own sender side, to the same keys and pointer.
    #[test]
    fn what_is_sent_is_what_the_sender_injects() {
        let t0 = Instant::now();
        let mut o = Outgoing::new(None, t0);
        o.apply(
            Change::Key {
                code: 42,
                down: true,
            },
            t0,
        ); // held before the grant: dropped
        o.answer(&grant(false, &ALL));
        let mut tracker = Tracker::new(0xaa);
        let mut got = Vec::new();
        let mut pump = |o: &mut Outgoing, at: Instant| {
            if let Some(d) = o.due(at) {
                got.extend(tracker.apply(&wire::parse(&d).unwrap(), at));
            }
        };
        pump(&mut o, t0);
        o.apply(
            Change::Key {
                code: 30,
                down: true,
            },
            t0,
        );
        o.apply(Change::PointerAt { x: 65535, y: 0 }, t0);
        o.apply(Change::Button { bit: 0, down: true }, t0);
        pump(&mut o, t0);
        o.apply(
            Change::Key {
                code: 30,
                down: false,
            },
            t0,
        );
        o.apply(
            Change::Button {
                bit: 0,
                down: false,
            },
            t0,
        );
        o.apply(Change::Wheel { dy: 120, dx: 0 }, t0);
        pump(&mut o, t0 + Duration::from_millis(5));
        assert_eq!(
            got,
            [
                Event::PointerAbs { x: 1.0, y: 0.0 },
                Event::Button {
                    code: 0x110,
                    down: true
                },
                Event::Key {
                    code: 30,
                    down: true
                },
                Event::Notches {
                    vertical: 1,
                    horizontal: 0
                },
                Event::Button {
                    code: 0x110,
                    down: false
                },
                Event::Key {
                    code: 30,
                    down: false
                },
            ]
        );
    }

    #[test]
    fn it_goes_again_while_held_then_three_more_times() {
        let t0 = Instant::now();
        let mut o = Outgoing::new(None, t0);
        o.answer(&grant(false, &ALL));
        assert!(o.due(t0).is_some(), "the grant's own state");
        o.apply(Change::Button { bit: 1, down: true }, t0);
        assert!(o.due(t0).is_some(), "a change goes at once");
        assert!(o.due(t0 + Duration::from_millis(10)).is_none());
        let ms = |n| t0 + Duration::from_millis(n);
        assert!(o.due(ms(50)).is_some(), "held: again after 50 ms");
        assert!(o.due(ms(100)).is_some());
        o.apply(Change::ReleaseAll, ms(120));
        assert!(o.due(ms(120)).is_some());
        // The key events of the release are repeated for 300 ms; then three more, then quiet.
        let sent = (1..=12)
            .filter(|i| o.due(ms(120 + 50 * i)).is_some())
            .count();
        assert_eq!(sent, 3);
    }

    #[test]
    fn sealed_when_the_sender_asks_and_there_is_a_key() {
        let t0 = Instant::now();
        let key = [5u8; 16];
        let mut o = Outgoing::new(Some(&key), t0);
        o.answer(&grant(true, &ALL));
        o.apply(
            Change::Key {
                code: 2,
                down: true,
            },
            t0,
        );
        let d = o.due(t0).unwrap();
        assert_eq!(d[1], wire::VERSION_SEALED);
        let p = wire::open(&d, Some(&wire::key(&key).unwrap())).unwrap();
        assert!(matches!(&p.records[..], [Record::Keys(k)] if k.held == [2]));
        // No key (a plain session): the sender's wish cannot be met, it goes in the clear.
        let mut plain = Outgoing::new(None, t0);
        plain.answer(&grant(true, &ALL));
        assert_eq!(plain.due(t0).unwrap()[1], wire::VERSION);
    }

    #[test]
    fn only_what_the_sender_accepts_goes() {
        let t0 = Instant::now();
        let mut o = Outgoing::new(None, t0);
        o.answer(&grant(false, &["pointer", "keyboard"]));
        let ask = o.apply(Change::Pad(xinput_pad(1, 0x1000, 0, 0, 0, 0, 0, 0)), t0);
        assert_eq!(
            ask,
            Some(json!({"t": "input_request", "devices": ["gamepad"]})),
            "asked anew"
        );
        o.apply(
            Change::Key {
                code: 30,
                down: true,
            },
            t0,
        );
        let p = wire::parse(&o.due(t0).unwrap()).unwrap();
        assert!(
            p.records.iter().all(|r| matches!(r, Record::Keys(_))),
            "{p:?}"
        );
        o.answer(&json!({"t": "input", "grant": "off"}));
        o.apply(
            Change::Key {
                code: 31,
                down: true,
            },
            t0,
        );
        assert!(o.due(t0).is_none(), "taken back");
    }

    #[test]
    fn gamepads_in_sdl_order_and_unplugged_ones_said_then_left_out() {
        let p = xinput_pad(
            2,
            0x1000 | 0x0010 | 0x0008,
            255,
            0,
            -32768,
            -32768,
            100,
            32767,
        );
        assert_eq!(p.buttons, 1 | 1 << 6 | 1 << 14);
        assert_eq!(p.left, (-32768, 32767), "up is negative in the record");
        assert_eq!(p.right, (100, -32767));
        assert_eq!(p.triggers, (65535, 0));
        let t0 = Instant::now();
        let mut o = Outgoing::new(None, t0);
        o.answer(&grant(false, &ALL));
        o.apply(Change::Pad(p), t0);
        o.apply(
            Change::Pad(Pad {
                index: 2,
                connected: false,
                ..Default::default()
            }),
            t0,
        );
        let pads = |d: Vec<u8>| {
            wire::parse(&d)
                .unwrap()
                .records
                .into_iter()
                .filter(|r| matches!(r, Record::Gamepad(_)))
                .count()
        };
        let ms = |n| t0 + Duration::from_millis(n);
        let mut seen = vec![pads(o.due(t0).unwrap())];
        for i in 1..=3 {
            seen.push(o.due(ms(50 * i)).map_or(0, pads));
        }
        assert_eq!(seen, [1, 1, 1, 1]);
        o.apply(
            Change::Key {
                code: 1,
                down: true,
            },
            ms(200),
        );
        assert_eq!(pads(o.due(ms(200)).unwrap()), 0, "left out after four");
    }

    #[test]
    fn a_point_on_the_picture() {
        let rect = (100, 0, 1601, 900);
        assert_eq!(on_picture(100, 0, rect), (0, 0));
        assert_eq!(on_picture(1700, 899, rect), (65535, 65535));
        assert_eq!(on_picture(900, 450, rect), (32767, 32803));
        assert_eq!(on_picture(0, -5, rect), (0, 0), "the bars are the edge");
        assert_eq!(on_picture(5000, 5000, rect), (65535, 65535));
    }
}
