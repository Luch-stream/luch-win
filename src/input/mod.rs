//! The receiver drives this PC (PROTOCOL.md 4i): the datagrams (`wire`, from luchd), the states turned into events
//! (`state`, from luchd), and here the events turned into what Windows' SendInput takes, as the Mac app's
//! InputInjector does it: a PC has no touch screen of its own, so the first finger (or a stylus on the glass) is the
//! pointer with its left button; a keyboard is a keyboard; the wheel and a touchpad's smooth scrolling are the wheel.
//! No gamepad: Windows makes one only with a driver (ViGEm), so none is accepted. `win::input` sends the result.

pub mod map;
pub mod state;
pub mod wire;

use serde_json::{json, Value};

use map::WinKey;
use state::{Event, PX_PER_NOTCH};

/// The grant's `accept`: what can be injected here.
pub const ACCEPT: [&str; 3] = ["touch", "pointer", "keyboard"];

/// The grant (PROTOCOL.md 4i): "always", as the person allowed it in the menu, with the token every datagram must
/// carry and the size of the shown area in its pixels.
pub fn grant(token: u64, area: (u32, u32)) -> Value {
    json!({"t": "input", "grant": "always", "token": format!("{token:016x}"),
        "accept": ACCEPT, "area": [area.0, area.1]})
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
}

/// The stylus's touch slot, where it can only be the pointer.
const PEN_SLOT: u32 = 15;

#[derive(Default)]
pub struct Injector {
    pub geometry: Option<Geometry>,
    pointer_finger: Option<u32>,
    pen_as_touch: bool,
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

    fn point(&self, x: f64, y: f64) -> Option<(i32, i32)> {
        self.geometry.map(|g| g.point(x, y))
    }

    pub fn apply(&mut self, e: &Event) -> Vec<Out> {
        let mut out = Vec::new();
        match e {
            Event::TouchDown { slot, x, y } => self.touch(*slot, Some((*x, *y)), true, &mut out),
            Event::TouchMotion { slot, x, y } => self.touch(*slot, Some((*x, *y)), false, &mut out),
            Event::TouchUp { slot } => self.touch(*slot, None, false, &mut out),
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
    use state::Pen;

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
        let g = grant(0x0123_4567_89ab_cdef, (2560, 1440));
        assert_eq!(g["token"], "0123456789abcdef");
        assert_eq!(g["grant"], "always");
        assert_eq!(g["area"], json!([2560, 1440]));
        assert_eq!(g["accept"], json!(["touch", "pointer", "keyboard"]));
        assert_eq!(refuse()["grant"], "no");
        assert_eq!(off()["grant"], "off");
        assert!(offered(&json!({"input": ["touch"]})));
        assert!(!offered(&json!({"input": []})));
        assert!(!offered(&json!({})));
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
