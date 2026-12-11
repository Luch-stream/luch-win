//! The receiver drives this PC (PROTOCOL.md 4i): the datagrams (`wire`, from luchd), the states turned into events
//! (`state`, from luchd), and here the events turned into what Windows' SendInput takes, as the Mac app's
//! InputInjector does it: a PC has no touch screen of its own, so the first finger (or a stylus on the glass) is the
//! pointer with its left button; a keyboard is a keyboard; the wheel and a touchpad's smooth scrolling are the wheel.
//! No gamepad: Windows makes one only with a driver (ViGEm), so none is accepted. A stylus is a real pen where
//! Windows can make one (InjectSyntheticPointerInput, 1809 and later): its pressure, tilt, rotation, barrel button,
//! eraser and hovering reach drawing programs as from a tablet. `win::input` sends the result.

pub mod map;
pub mod state;
pub mod wire;

use serde_json::{json, Value};

use crate::lang::Lang;
use map::WinKey;
use state::{Event, Pen, PX_PER_NOTCH};

/// The grant's `accept`: what can be injected here.
pub const ACCEPT: [&str; 3] = ["touch", "pointer", "keyboard"];

/// The grant (PROTOCOL.md 4i): "always", as the person allowed it in the menu, with the token every datagram must
/// carry and the size of the shown area in its pixels. `pen`: a real pen can be injected; `sealed`: input is taken
/// sealed only (version 1), asked for when the receiver can seal it and the session has a media key.
pub fn grant(token: u64, area: (u32, u32), pen: bool, sealed: bool) -> Value {
    let mut accept: Vec<&str> = ACCEPT.to_vec();
    if pen {
        accept.push("pen");
    }
    let mut g = json!({"t": "input", "grant": "always", "token": format!("{token:016x}"),
        "accept": accept, "area": [area.0, area.1]});
    if sealed {
        g["sealed"] = json!(true);
    }
    g
}

/// Whether to ask for sealed input: the receiver's welcome says it can seal it, and the session has a media key.
pub fn wants_sealed(welcome: &Value, media_key: Option<&[u8]>) -> bool {
    welcome["input_sealed"] == true && media_key.is_some_and(|k| k.len() == 16)
}

pub fn refuse() -> Value {
    json!({"t": "input", "grant": "no"})
}

/// Control taken back during the session.
pub fn off() -> Value {
    json!({"t": "input", "grant": "off"})
}

/// The receiver captures some input at all (its welcome's `input`).
pub fn offered(welcome: &Value) -> bool {
    welcome["input"].as_array().is_some_and(|a| !a.is_empty())
}

/// One datagram off the video socket, as the input thread takes it: another kind on the flow or one before the grant
/// is no input (no events); the rest is opened (sealed only, under `key`, when sealed input was granted: one in the
/// clear is then refused) and tracked, where another session's token is dropped. luch-parity's driver runs
/// spec/input.json through it.
pub fn take(
    pkt: &[u8],
    granted: bool,
    key: Option<&ring::aead::LessSafeKey>,
    tracker: &mut state::Tracker,
    now: std::time::Instant,
) -> Result<Vec<Event>, &'static str> {
    if pkt.first() != Some(&wire::KIND_INPUT) || !granted {
        return Ok(Vec::new());
    }
    Ok(tracker.apply(&wire::open(pkt, key)?, now))
}

/// Why the TV's input does not reach what it aims at though control is granted: Windows refuses it, and SendInput
/// says nothing (User Interface Privilege Isolation drops the events without an error). The person is told once a
/// show for each, instead of the TV's keys and mouse silently doing nothing (as luchd's and the Mac's `Cannot`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Cannot {
    /// The window in front or under the pointer runs as administrator while Luch does not (a higher integrity
    /// level), or its process refuses Luch altogether (SYSTEM, another account's): UIPI drops the input. The
    /// program's name, as its file is called, when it is known (an elevated one of this account).
    Elevated(Option<String>),
    /// The secure desktop is up (a UAC prompt, the lock screen, Ctrl+Alt+Del): only SYSTEM reaches it.
    SecureDesktop,
}

impl Cannot {
    /// What stops the input now: `input_desktop` whether this process could open the desktop that takes input (it
    /// cannot open the secure desktop), and the program aimed at when it runs above Luch (`Some(None)`: unnamed).
    pub fn of(input_desktop: bool, elevated: Option<Option<&str>>) -> Option<Cannot> {
        if !input_desktop {
            return Some(Cannot::SecureDesktop);
        }
        elevated.map(|app| Cannot::Elevated(app.map(str::to_string)))
    }

    /// The notification: its title and text, in `lang`.
    pub fn words(&self, tv: &str, lang: Lang) -> (String, String) {
        match (self, lang) {
            (Cannot::Elevated(None), Lang::En) => (
                format!("{tv} cannot control a program here"),
                "A program with higher rights than Luch (run as administrator, for example) is in front or under \
                 the pointer, and Windows does not let Luch control it. Use this PC's own keyboard and mouse there; \
                 for a program run as administrator, starting Luch as administrator helps too."
                    .to_string(),
            ),
            (Cannot::Elevated(None), Lang::Ru) => (
                format!("{tv} не может управлять программой"),
                "Впереди или под указателем программа с более высокими правами, чем у Луча (например, запущенная от \
                 имени администратора), и Windows не даёт Лучу ею управлять. Воспользуйтесь там клавиатурой и мышью \
                 этого ПК; для программы, запущенной от имени администратора, поможет и запуск Луча от имени \
                 администратора."
                    .to_string(),
            ),
            (Cannot::Elevated(None), Lang::Uk) => (
                format!("{tv} не може керувати програмою"),
                "Попереду або під вказівником програма з вищими правами, ніж у Luch (наприклад, запущена від імені \
                 адміністратора), і Windows не дає Luch нею керувати. Скористайтеся там клавіатурою та мишею цього \
                 комп’ютера; для програми, запущеної від імені адміністратора, допоможе й запуск Luch від імені \
                 адміністратора."
                    .to_string(),
            ),
            (Cannot::Elevated(Some(app)), Lang::En) => (
                format!("{tv} cannot control {app}"),
                format!(
                    "{app} runs as administrator, and Windows lets only a program that runs as administrator too \
                     control it. Use this PC's own keyboard and mouse there, or start Luch as administrator."
                ),
            ),
            (Cannot::Elevated(Some(app)), Lang::Ru) => (
                format!("{tv} не может управлять {app}"),
                format!(
                    "{app} запущена от имени администратора, а Windows даёт управлять ею только программе, которая \
                     тоже запущена от имени администратора. Воспользуйтесь там клавиатурой и мышью этого ПК или \
                     запустите Луч от имени администратора."
                ),
            ),
            (Cannot::Elevated(Some(app)), Lang::Uk) => (
                format!("{tv} не може керувати {app}"),
                format!(
                    "{app} працює від імені адміністратора, а Windows дозволяє керувати нею лише програмі, яку теж \
                     запущено від імені адміністратора. Скористайтеся там клавіатурою та мишею цього комп’ютера або \
                     запустіть Luch від імені адміністратора."
                ),
            ),
            (Cannot::SecureDesktop, Lang::En) => (
                format!("{tv} cannot control this PC now"),
                "Windows shows a UAC prompt or the lock screen (the secure desktop), which only this PC's own \
                 keyboard and mouse can answer. Answer it at the PC: control from the TV comes back after."
                    .to_string(),
            ),
            (Cannot::SecureDesktop, Lang::Ru) => (
                format!("{tv} сейчас не может управлять этим ПК"),
                "Windows показывает запрос UAC или экран блокировки (защищённый рабочий стол), на который отвечают \
                 только клавиатура и мышь самого ПК. Ответьте за ПК: управление с ТВ вернётся после этого."
                    .to_string(),
            ),
            (Cannot::SecureDesktop, Lang::Uk) => (
                format!("{tv} зараз не може керувати цим комп’ютером"),
                "Windows показує запит UAC або екран блокування (захищений робочий стіл), на які можна відповісти лише \
                 клавіатурою та мишею самого комп’ютера. Дайте відповідь на комп’ютері: після цього керування з ТБ \
                 повернеться."
                    .to_string(),
            ),
        }
    }
}

/// What the person was told in this show: each cause once, the secure desktop again after it went.
#[derive(Default)]
pub struct Told {
    said: std::collections::HashSet<Cannot>,
}

impl Told {
    /// Whether `now` (what stops the input at this moment, if anything) is news to tell.
    pub fn news(&mut self, now: Option<&Cannot>) -> bool {
        if now != Some(&Cannot::SecureDesktop) {
            // The secure desktop went (to the desktop, or to an administrator's window): its next coming is news.
            self.said.remove(&Cannot::SecureDesktop);
        }
        now.is_some_and(|c| self.said.insert(c.clone()))
    }
}

/// The monitor being shown, in pixels of Windows' virtual desktop: the picture is all of it, stretched to the
/// session's size, so a position on the picture is the same fraction of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl Geometry {
    /// A position 0..1 on the picture as a pixel of the monitor.
    pub fn point(&self, x: f64, y: f64) -> (i32, i32) {
        let px = |v: f64, n: i32| (v.clamp(0.0, 1.0) * (n - 1).max(0) as f64).round() as i32;
        (self.left + px(x, self.width), self.top + px(y, self.height))
    }

    pub fn clamp(&self, p: (i32, i32)) -> (i32, i32) {
        (
            p.0.clamp(self.left, self.left + self.width - 1),
            p.1.clamp(self.top, self.top + self.height - 1),
        )
    }
}

/// What goes into SendInput.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Out {
    /// The pointer to a pixel of the virtual desktop.
    MoveTo(i32, i32),
    /// The pointer moved by whole pixels from where it is (clamped to the monitor by the sender).
    MoveBy(i32, i32),
    /// 0 left, 1 right, 2 middle, 3 back (X1), 4 forward (X2).
    Button(u8, bool),
    /// Wheel delta as Windows counts it: 120 a notch, positive away from the person (up) or to the right.
    Wheel {
        delta: i32,
        horizontal: bool,
    },
    Key(WinKey, bool),
    /// The pen, as InjectSyntheticPointerInput takes it.
    Pen(PenOut),
}

/// POINTER_FLAG_* and PEN_FLAG_* / PEN_MASK_* values (winuser.h), so that the pen's states are worked out and tested
/// here and the Windows side only copies them.
pub mod pointer {
    pub const INRANGE: u32 = 0x2;
    pub const INCONTACT: u32 = 0x4;
    pub const DOWN: u32 = 0x1_0000;
    pub const UPDATE: u32 = 0x2_0000;
    pub const UP: u32 = 0x4_0000;
    pub const PEN_BARREL: u32 = 0x1;
    pub const PEN_INVERTED: u32 = 0x2;
    pub const PEN_ERASER: u32 = 0x4;
    pub const MASK_PRESSURE: u32 = 0x1;
    pub const MASK_ROTATION: u32 = 0x2;
    pub const MASK_TILT_X: u32 = 0x4;
    pub const MASK_TILT_Y: u32 = 0x8;
}

/// One state of the synthetic pen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PenOut {
    /// A pixel of the virtual desktop.
    pub x: i32,
    pub y: i32,
    /// POINTER_FLAG_*: in range (hovering or touching), in contact, and what changed (down, up, update).
    pub flags: u32,
    /// PEN_FLAG_*: barrel button, eraser end, erasing.
    pub pen_flags: u32,
    /// PEN_MASK_*: which of the values below the receiver knew.
    pub mask: u32,
    /// 0..1024.
    pub pressure: u32,
    /// 0..359 degrees.
    pub rotation: u32,
    /// -90..90 degrees.
    pub tilt: (i32, i32),
}

impl PenOut {
    /// The pen at `p`, coming from `before` (None: out of range).
    fn from(p: &Pen, at: (i32, i32), before: Option<&PenOut>) -> PenOut {
        use pointer::*;
        let was_touching = before.is_some_and(|b| b.flags & INCONTACT != 0);
        let change = match (was_touching, p.touching) {
            (false, true) => DOWN,
            (true, false) => UP,
            _ => UPDATE,
        };
        let mut pen_flags = 0;
        if p.button {
            pen_flags |= PEN_BARREL;
        }
        if p.eraser {
            pen_flags |= PEN_INVERTED;
            if p.touching {
                pen_flags |= PEN_ERASER;
            }
        }
        let mut mask = MASK_PRESSURE;
        if p.rotation.is_some() {
            mask |= MASK_ROTATION;
        }
        if p.tilt.is_some() {
            mask |= MASK_TILT_X | MASK_TILT_Y;
        }
        let (tx, ty) = p.tilt.unwrap_or_default();
        PenOut {
            x: at.0,
            y: at.1,
            flags: INRANGE | if p.touching { INCONTACT } else { 0 } | change,
            pen_flags,
            mask,
            pressure: if p.touching {
                (p.pressure.clamp(0.0, 1.0) * 1024.0).round() as u32
            } else {
                0
            },
            rotation: p.rotation.map_or(0, |r| r.round() as u32 % 360),
            tilt: (
                tx.round().clamp(-90.0, 90.0) as i32,
                ty.round().clamp(-90.0, 90.0) as i32,
            ),
        }
    }

    /// The pen leaving: lifted if it touched, then out of range.
    fn gone(before: &PenOut) -> PenOut {
        use pointer::*;
        PenOut {
            flags: if before.flags & INCONTACT != 0 {
                UP
            } else {
                UPDATE
            },
            pen_flags: before.pen_flags & PEN_INVERTED,
            pressure: 0,
            ..*before
        }
    }
}

/// The stylus's touch slot, where it can only be the pointer.
const PEN_SLOT: u32 = 15;

#[derive(Default)]
pub struct Injector {
    pub geometry: Option<Geometry>,
    pointer_finger: Option<u32>,
    pen_as_touch: bool,
    /// A real pen is injected (else the stylus is the pointer).
    real_pen: bool,
    /// Where the real pen is, while it is in range.
    pen: Option<PenOut>,
    rel_rest: (f64, f64),
    scroll_rest: (f64, f64),
}

impl Injector {
    pub fn new(geometry: Geometry) -> Self {
        Injector {
            geometry: Some(geometry),
            ..Default::default()
        }
    }

    /// The stylus as a real pen (Windows can make one).
    pub fn with_pen(mut self) -> Self {
        self.real_pen = true;
        self
    }

    fn point(&self, x: f64, y: f64) -> Option<(i32, i32)> {
        self.geometry.map(|g| g.point(x, y))
    }

    pub fn apply(&mut self, e: &Event) -> Vec<Out> {
        let mut out = Vec::new();
        match e {
            Event::TouchDown { slot, x, y } => self.touch(*slot, Some((*x, *y)), true, &mut out),
            Event::TouchMotion { slot, x, y } => self.touch(*slot, Some((*x, *y)), false, &mut out),
            Event::TouchUp { slot } => self.touch(*slot, None, false, &mut out),
            Event::Pen(p) if self.real_pen => {
                if let Some(at) = self.point(p.x, p.y) {
                    let o = PenOut::from(p, at, self.pen.as_ref());
                    self.pen = Some(o);
                    out.push(Out::Pen(o));
                }
            }
            Event::PenOut if self.real_pen => {
                if let Some(b) = self.pen.take() {
                    out.push(Out::Pen(PenOut::gone(&b)));
                }
            }
            Event::Pen(p) if p.touching => {
                let down = !self.pen_as_touch;
                self.pen_as_touch = true;
                self.touch(PEN_SLOT, Some((p.x, p.y)), down, &mut out);
            }
            Event::Pen(p) => {
                self.pen_up(&mut out);
                out.extend(self.point(p.x, p.y).map(|(x, y)| Out::MoveTo(x, y)));
            }
            Event::PenOut => self.pen_up(&mut out),
            Event::PointerAbs { x, y } => {
                out.extend(self.point(*x, *y).map(|(x, y)| Out::MoveTo(x, y)))
            }
            Event::PointerRel { dx, dy } => {
                let (x, y) = (self.rel_rest.0 + dx, self.rel_rest.1 + dy);
                let (ix, iy) = (x.trunc(), y.trunc());
                self.rel_rest = (x - ix, y - iy);
                if ix != 0.0 || iy != 0.0 {
                    out.push(Out::MoveBy(ix as i32, iy as i32));
                }
            }
            Event::Button { code, down } => {
                if let Some(b) = button(*code) {
                    out.push(Out::Button(b, *down));
                }
            }
            Event::Notches {
                vertical,
                horizontal,
            } => {
                if *vertical != 0 {
                    out.push(Out::Wheel {
                        delta: -vertical * 120,
                        horizontal: false,
                    });
                }
                if *horizontal != 0 {
                    out.push(Out::Wheel {
                        delta: horizontal * 120,
                        horizontal: true,
                    });
                }
            }
            Event::Scroll { dx, dy, finish } => {
                if *finish {
                    self.scroll_rest = (0.0, 0.0);
                } else {
                    // Pixels to wheel units (120 a notch of PX_PER_NOTCH pixels); the parts wait for the next move.
                    let units = 120.0 / PX_PER_NOTCH;
                    let (x, y) = (
                        self.scroll_rest.0 + dx * units,
                        self.scroll_rest.1 + dy * units,
                    );
                    let (ix, iy) = (x.trunc(), y.trunc());
                    self.scroll_rest = (x - ix, y - iy);
                    if iy != 0.0 {
                        out.push(Out::Wheel {
                            delta: -iy as i32,
                            horizontal: false,
                        });
                    }
                    if ix != 0.0 {
                        out.push(Out::Wheel {
                            delta: ix as i32,
                            horizontal: true,
                        });
                    }
                }
            }
            Event::Key { code, down } => {
                if let Some(k) = map::key(*code) {
                    out.push(Out::Key(k, *down));
                } else if let Some(b) = button(*code) {
                    out.push(Out::Button(b, *down));
                }
            }
            Event::Pad(_) | Event::PadGone(_) => {}
        }
        out
    }

    /// The first finger is the pointer with its left button; the others are left out.
    fn touch(&mut self, slot: u32, at: Option<(f64, f64)>, down: bool, out: &mut Vec<Out>) {
        if self.pointer_finger.is_none() && down {
            self.pointer_finger = Some(slot);
        }
        if self.pointer_finger != Some(slot) {
            return;
        }
        match at {
            Some((x, y)) => {
                out.extend(self.point(x, y).map(|(x, y)| Out::MoveTo(x, y)));
                if down {
                    out.push(Out::Button(0, true));
                }
            }
            None => {
                self.pointer_finger = None;
                out.push(Out::Button(0, false));
            }
        }
    }

    fn pen_up(&mut self, out: &mut Vec<Out>) {
        if self.pen_as_touch {
            self.pen_as_touch = false;
            self.touch(PEN_SLOT, None, false, out);
        }
    }
}

/// An evdev BTN_* code as a mouse button: left, right, middle, back (side), forward (extra).
fn button(code: u16) -> Option<u8> {
    Some(match code {
        0x110 => 0,
        0x111 => 1,
        0x112 => 2,
        0x113 | 0x116 => 3,
        0x114 | 0x115 => 4,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Geometry = Geometry {
        left: -1920,
        top: 0,
        width: 1920,
        height: 1080,
    };

    #[test]
    fn a_position_on_the_picture_is_the_same_place_on_the_monitor() {
        assert_eq!(SCREEN.point(0.0, 0.0), (-1920, 0));
        assert_eq!(SCREEN.point(1.0, 1.0), (-1, 1079));
        assert_eq!(SCREEN.point(0.5, 0.5), (-960, 540));
        assert_eq!(SCREEN.point(2.0, -1.0), (-1, 0), "clamped");
        assert_eq!(SCREEN.clamp((5000, -5)), (-1, 0));
    }

    #[test]
    fn the_first_finger_is_the_pointer() {
        let mut i = Injector::new(SCREEN);
        assert_eq!(
            i.apply(&Event::TouchDown {
                slot: 2,
                x: 0.5,
                y: 0.5
            }),
            [Out::MoveTo(-960, 540), Out::Button(0, true)]
        );
        assert!(
            i.apply(&Event::TouchDown {
                slot: 3,
                x: 0.0,
                y: 0.0
            })
            .is_empty(),
            "a second finger is left out"
        );
        assert_eq!(
            i.apply(&Event::TouchMotion {
                slot: 2,
                x: 0.0,
                y: 0.0
            }),
            [Out::MoveTo(-1920, 0)]
        );
        assert!(i.apply(&Event::TouchUp { slot: 3 }).is_empty());
        assert_eq!(
            i.apply(&Event::TouchUp { slot: 2 }),
            [Out::Button(0, false)]
        );
    }

    #[test]
    fn a_stylus_on_the_glass_is_a_finger_and_hovering_moves() {
        let mut i = Injector::new(SCREEN);
        let pen = |touching| {
            Event::Pen(Pen {
                x: 1.0,
                y: 0.0,
                pressure: 0.5,
                touching,
                eraser: false,
                button: false,
                ..Default::default()
            })
        };
        assert_eq!(i.apply(&pen(false)), [Out::MoveTo(-1, 0)]);
        assert_eq!(
            i.apply(&pen(true)),
            [Out::MoveTo(-1, 0), Out::Button(0, true)]
        );
        assert_eq!(i.apply(&pen(true)), [Out::MoveTo(-1, 0)]);
        assert_eq!(i.apply(&Event::PenOut), [Out::Button(0, false)]);
    }

    /// A real pen: hovering is in range without contact, the tip down and up, the eraser end, tilt, rotation and
    /// the barrel button as Windows takes them, then out of range.
    #[test]
    fn a_stylus_is_a_real_pen_where_windows_makes_one() {
        use pointer::*;
        let mut i = Injector::new(SCREEN).with_pen();
        let at = |touching, pressure| {
            Event::Pen(Pen {
                x: 0.5,
                y: 0.5,
                pressure,
                touching,
                tilt: Some((-30.4, 45.0)),
                rotation: Some(359.6),
                button: true,
                ..Default::default()
            })
        };
        let pen = |e: &[Out]| match e {
            [Out::Pen(p)] => *p,
            other => panic!("{other:?}"),
        };
        let hover = pen(&i.apply(&at(false, 0.0)));
        assert_eq!((hover.x, hover.y), (-960, 540));
        assert_eq!(hover.flags, INRANGE | UPDATE);
        assert_eq!(hover.pressure, 0);
        let down = pen(&i.apply(&at(true, 0.5)));
        assert_eq!(down.flags, INRANGE | INCONTACT | DOWN);
        assert_eq!(down.pressure, 512);
        assert_eq!(down.tilt, (-30, 45));
        assert_eq!(down.rotation, 0, "359.6 rounds to a whole turn");
        assert_eq!(down.pen_flags, PEN_BARREL);
        assert_eq!(
            down.mask,
            MASK_PRESSURE | MASK_ROTATION | MASK_TILT_X | MASK_TILT_Y
        );
        assert_eq!(
            pen(&i.apply(&at(true, 1.0))).flags,
            INRANGE | INCONTACT | UPDATE
        );
        assert_eq!(pen(&i.apply(&at(false, 0.0))).flags, INRANGE | UP);
        assert_eq!(pen(&i.apply(&Event::PenOut)).flags, UPDATE, "out of range");
        assert!(i.apply(&Event::PenOut).is_empty());
        // The eraser end: inverted near the screen, erasing on it; lifted when it leaves while touching.
        let eraser = |touching| {
            Event::Pen(Pen {
                x: 0.0,
                y: 0.0,
                pressure: 0.25,
                touching,
                eraser: true,
                ..Default::default()
            })
        };
        assert_eq!(pen(&i.apply(&eraser(false))).pen_flags, PEN_INVERTED);
        let e = pen(&i.apply(&eraser(true)));
        assert_eq!(e.pen_flags, PEN_INVERTED | PEN_ERASER);
        assert_eq!(e.mask, MASK_PRESSURE);
        let gone = pen(&i.apply(&Event::PenOut));
        assert_eq!((gone.flags, gone.pressure), (UP, 0));
    }

    #[test]
    fn relative_motion_keeps_its_parts() {
        let mut i = Injector::new(SCREEN);
        assert!(i.apply(&Event::PointerRel { dx: 0.5, dy: -0.5 }).is_empty());
        assert_eq!(
            i.apply(&Event::PointerRel {
                dx: 0.75,
                dy: -0.75
            }),
            [Out::MoveBy(1, -1)]
        );
    }

    #[test]
    fn wheels_and_buttons() {
        let mut i = Injector::new(SCREEN);
        assert_eq!(
            i.apply(&Event::Notches {
                vertical: 2,
                horizontal: -1
            }),
            [
                Out::Wheel {
                    delta: -240,
                    horizontal: false
                },
                Out::Wheel {
                    delta: -120,
                    horizontal: true
                }
            ]
        );
        // a touchpad: one notch's pixels down is one notch down
        assert_eq!(
            i.apply(&Event::Scroll {
                dx: 0.0,
                dy: PX_PER_NOTCH,
                finish: false
            }),
            [Out::Wheel {
                delta: -120,
                horizontal: false
            }]
        );
        assert!(i
            .apply(&Event::Scroll {
                dx: 0.0,
                dy: 0.0,
                finish: true
            })
            .is_empty());
        assert_eq!(
            i.apply(&Event::Button {
                code: 0x111,
                down: true
            }),
            [Out::Button(1, true)]
        );
        assert_eq!(
            i.apply(&Event::Button {
                code: 0x116,
                down: false
            }),
            [Out::Button(3, false)]
        );
        assert_eq!(
            i.apply(&Event::Key {
                code: 30,
                down: true
            }),
            [Out::Key(WinKey::Scan(0x1e, false), true)]
        );
        assert!(i
            .apply(&Event::Key {
                code: 999,
                down: true
            })
            .is_empty());
    }

    #[test]
    fn the_messages() {
        let g = grant(0x0123_4567_89ab_cdef, (2560, 1440), false, false);
        assert_eq!(g["token"], "0123456789abcdef");
        assert_eq!(g["grant"], "always");
        assert_eq!(g["area"], json!([2560, 1440]));
        assert_eq!(g["accept"], json!(["touch", "pointer", "keyboard"]));
        assert!(g.get("sealed").is_none(), "an older receiver never sees it");
        let g = grant(1, (1, 1), true, true);
        assert_eq!(g["accept"], json!(["touch", "pointer", "keyboard", "pen"]));
        assert_eq!(g["sealed"], true);
        let key = [0u8; 16];
        assert!(wants_sealed(&json!({"input_sealed": true}), Some(&key)));
        assert!(
            !wants_sealed(&json!({"input_sealed": true}), None),
            "plain session: no key"
        );
        assert!(
            !wants_sealed(&json!({}), Some(&key)),
            "an older receiver sends v0 only"
        );
        assert_eq!(refuse()["grant"], "no");
        assert_eq!(off()["grant"], "off");
        assert!(offered(&json!({"input": ["touch"]})));
        assert!(!offered(&json!({"input": []})));
        assert!(!offered(&json!({})));
    }

    /// The input thread's step: only granted input of this flow's kind; one in the clear where sealed input was
    /// granted is refused; the rest is tracked (another token dropped there).
    #[test]
    fn the_input_threads_step_takes_only_granted_input_of_its_session() {
        let keys = wire::Packet {
            seq: 1,
            time_us: 0,
            token: 0xaa,
            records: vec![wire::Record::Keys(wire::Keys {
                first: 0,
                events: vec![(30, true)],
                held: vec![30],
            })],
        };
        let now = std::time::Instant::now();
        let k = wire::key(&[3u8; 16]).unwrap();
        let mut t = state::Tracker::new(0xaa);
        assert_eq!(
            take(&wire::encode(&keys), false, None, &mut t, now),
            Ok(vec![]),
            "before the grant"
        );
        let mut video = wire::encode(&keys);
        video[0] = 1;
        assert_eq!(
            take(&video, true, None, &mut t, now),
            Ok(vec![]),
            "another kind on the flow"
        );
        assert_eq!(
            take(&wire::encode(&keys), true, Some(&k), &mut t, now),
            Err("in the clear in a sealed session")
        );
        let mut other = state::Tracker::new(0xbb);
        assert_eq!(
            take(&wire::encode(&keys), true, None, &mut other, now),
            Ok(vec![]),
            "another session's"
        );
        assert_eq!(
            take(&wire::seal(&keys, Some(&k)), true, Some(&k), &mut t, now),
            Ok(vec![Event::Key {
                code: 30,
                down: true
            }])
        );
    }

    /// No silent drop: an elevated window in front and the secure desktop are named, each told once a show, the
    /// secure desktop again when it comes back.
    #[test]
    fn what_windows_refuses_is_told_once() {
        assert_eq!(Cannot::of(true, None), None);
        assert_eq!(
            Cannot::of(false, Some(Some("regedit.exe"))),
            Some(Cannot::SecureDesktop)
        );
        let admin = Cannot::of(true, Some(Some("regedit.exe"))).unwrap();
        assert_eq!(
            admin.words("Living room TV", Lang::En),
            (
                "Living room TV cannot control regedit.exe".to_string(),
                "regedit.exe runs as administrator, and Windows lets only a program that runs as administrator too \
                 control it. Use this PC's own keyboard and mouse there, or start Luch as administrator."
                    .to_string()
            )
        );
        assert_eq!(
            Cannot::SecureDesktop.words("TV", Lang::En).0,
            "TV cannot control this PC now"
        );
        assert!(Cannot::SecureDesktop
            .words("ТВ", Lang::Ru)
            .1
            .contains("защищённый рабочий стол"));
        assert!(Cannot::SecureDesktop
            .words("ТБ", Lang::Uk)
            .1
            .contains("захищений робочий стіл"));
        let (title, text) = admin.words("Living room TV", Lang::Uk);
        assert_eq!(title, "Living room TV не може керувати regedit.exe");
        assert!(text.starts_with("regedit.exe працює від імені адміністратора"));
        // A program Luch may not even look at: unnamed, in the person's language.
        let closed = Cannot::of(true, Some(None)).unwrap();
        assert_eq!(
            closed.words("TV", Lang::En).0,
            "TV cannot control a program here"
        );
        assert_eq!(
            closed.words("ТВ", Lang::Ru).0,
            "ТВ не может управлять программой"
        );
        assert_eq!(
            closed.words("ТБ", Lang::Uk).0,
            "ТБ не може керувати програмою"
        );
        let mut told = Told::default();
        assert!(told.news(Some(&admin)));
        assert!(!told.news(Some(&admin)), "once a show");
        assert!(told.news(Some(&Cannot::SecureDesktop)));
        assert!(!told.news(Some(&Cannot::SecureDesktop)));
        assert!(!told.news(None));
        assert!(told.news(Some(&Cannot::SecureDesktop)), "it came back");
        // The administrator's program the UAC prompt opened, then the lock screen: told again.
        assert!(!told.news(Some(&admin)));
        assert!(
            told.news(Some(&Cannot::SecureDesktop)),
            "after an administrator's window"
        );
    }

    #[test]
    fn datagrams_to_actions() {
        // the whole way: a datagram of luchd's format, the tracker, the injector
        let p = wire::Packet {
            seq: 1,
            time_us: 0,
            token: 9,
            records: vec![wire::Record::Touch(vec![wire::Contact {
                id: 0,
                tool: wire::Tool::Finger,
                button: false,
                hover: false,
                x: 65535,
                y: 65535,
                pressure: 0,
            }])],
        };
        let parsed = wire::parse(&wire::encode(&p)).unwrap();
        let mut t = state::Tracker::new(9);
        let mut i = Injector::new(SCREEN);
        let out: Vec<Out> = t
            .apply(&parsed, std::time::Instant::now())
            .iter()
            .flat_map(|e| i.apply(e))
            .collect();
        assert_eq!(out, [Out::MoveTo(-1, 1079), Out::Button(0, true)]);
    }
}
