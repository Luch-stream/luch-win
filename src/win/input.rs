//! The receiver's input injected here (PROTOCOL.md 4i): datagrams read off the session's video socket on a thread of
//! their own, turned into events (`crate::input::state`) and SendInput calls (`crate::input`). Nothing is injected
//! before the grant, nor from anything but the TV's video port (the socket is connected to it), nor with another
//! token; the watchdog lets everything go when the TV falls silent with something held.

use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

use crate::control::Stream;
use crate::input::map::WinKey;
use crate::input::{self, state::Tracker, wire, Geometry, Injector, Out};

/// A random token for the grant: it keeps out a blind injection from elsewhere on the LAN.
pub fn token() -> u64 {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 8];
    let _ = ring::rand::SystemRandom::new().fill(&mut b);
    u64::from_be_bytes(b).max(1)
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// One action as SendInput's INPUT; `geo` clamps relative motion to the monitor shown.
fn to_input(o: Out, geo: &Geometry) -> INPUT {
    // SAFETY: GetSystemMetrics and GetCursorPos take no pointers but the POINT here.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
        )
    };
    let absolute = |(x, y): (i32, i32)| {
        // 0..65535 over the whole virtual desktop
        let nx = ((x - vx) as i64 * 65535 / (vw - 1) as i64) as i32;
        let ny = ((y - vy) as i64 * 65535 / (vh - 1) as i64) as i32;
        mouse(
            nx,
            ny,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )
    };
    match o {
        Out::MoveTo(x, y) => absolute((x, y)),
        Out::MoveBy(dx, dy) => {
            let mut p = POINT::default();
            // SAFETY: a POINT of ours.
            let _ = unsafe { GetCursorPos(&mut p) };
            absolute(geo.clamp((p.x + dx, p.y + dy)))
        }
        Out::Button(b, down) => {
            let (flags, data) = match (b, down) {
                (0, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (0, false) => (MOUSEEVENTF_LEFTUP, 0),
                (1, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (1, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (2, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (2, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (x, true) => (MOUSEEVENTF_XDOWN, if x == 3 { 1 } else { 2 }),
                (x, false) => (MOUSEEVENTF_XUP, if x == 3 { 1 } else { 2 }),
            };
            mouse(0, 0, data, flags)
        }
        Out::Wheel { delta, horizontal } => mouse(
            0,
            0,
            delta,
            if horizontal {
                MOUSEEVENTF_HWHEEL
            } else {
                MOUSEEVENTF_WHEEL
            },
        ),
        Out::Key(WinKey::Scan(scan, extended), down) => {
            let mut f = KEYEVENTF_SCANCODE;
            if extended {
                f |= KEYEVENTF_EXTENDEDKEY;
            }
            if !down {
                f |= KEYEVENTF_KEYUP;
            }
            keyboard(0, scan, f)
        }
        Out::Key(WinKey::Vk(vk), down) => keyboard(
            vk,
            0,
            if down {
                KEYBD_EVENT_FLAGS(0)
            } else {
                KEYEVENTF_KEYUP
            },
        ),
    }
}

fn send(outs: &[Out], geo: &Geometry) {
    if outs.is_empty() {
        return;
    }
    let inputs: Vec<INPUT> = outs.iter().map(|o| to_input(*o, geo)).collect();
    // SAFETY: a slice of complete INPUTs and their size.
    unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) };
}

/// One session's input: the thread reading the video socket, and whether control is granted now.
pub struct Link {
    pub token: u64,
    pub granted: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Link {
    /// Reads input off (a clone of) the video socket. Every 100 ms it follows `signals.allow_input` (the person's
    /// switch in the menu): granted when it is on, taken back (`grant: off`) when it goes off, told to the TV over
    /// `ctl`. `granted` is shared with the control channel's thread, which answers `input_request` (`answer`).
    pub fn start(
        sock: UdpSocket,
        geo: Geometry,
        signals: Arc<crate::pipeline::Signals>,
        ctl: Stream,
        token: u64,
        granted: Arc<AtomicBool>,
    ) -> std::io::Result<Link> {
        sock.set_read_timeout(Some(Duration::from_millis(100)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let area = (geo.width.max(0) as u32, geo.height.max(0) as u32);
        let (g, s) = (granted.clone(), stop.clone());
        let thread = std::thread::Builder::new()
            .name("luch-input".into())
            .spawn(move || {
                // Injected into the desktop the person sees (a UAC prompt or the lock screen otherwise refuse it).
                super::sys::follow_input_desktop();
                let mut tracker = Tracker::new(token);
                let mut inj = Injector::new(geo);
                let mut buf = [0u8; 2048];
                let mut tick = Instant::now();
                let (mut said, mut said_err) = (false, false);
                while !s.load(Ordering::Relaxed) {
                    match sock.recv(&mut buf) {
                        Ok(n) => {
                            let pkt = &buf[..n];
                            if pkt.first() == Some(&wire::KIND_INPUT) && g.load(Ordering::Relaxed) {
                                if let Ok(p) = wire::parse(pkt) {
                                    let outs: Vec<Out> = tracker
                                        .apply(&p, Instant::now())
                                        .iter()
                                        .flat_map(|e| inj.apply(e))
                                        .collect();
                                    if !said {
                                        said = true;
                                        eprintln!("[luch-win] the TV's input arrives");
                                    }
                                    send(&outs, &geo);
                                }
                            }
                        }
                        Err(e)
                            if !said_err
                                && !matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) =>
                        {
                            said_err = true;
                            eprintln!("[luch-win] input socket: {e}");
                        }
                        Err(_) => {}
                    }
                    if tick.elapsed() >= Duration::from_millis(100) {
                        tick = Instant::now();
                        let (want, have) = (
                            signals.allow_input.load(Ordering::Relaxed),
                            g.load(Ordering::Relaxed),
                        );
                        if want && !have {
                            g.store(true, Ordering::Relaxed);
                            let r = ctl.write_line(&input::grant(token, area));
                            eprintln!("[luch-win] the TV may control this PC ({area:?}): {r:?}");
                        } else if !want && have {
                            g.store(false, Ordering::Relaxed);
                            let _ = ctl.write_line(&input::off());
                            eprintln!("[luch-win] control taken back from the TV");
                        }
                        let outs: Vec<Out> = if g.load(Ordering::Relaxed) {
                            tracker.watchdog(Instant::now())
                        } else {
                            tracker.release_all()
                        }
                        .iter()
                        .flat_map(|e| inj.apply(e))
                        .collect();
                        send(&outs, &geo);
                    }
                }
                let outs: Vec<Out> = tracker
                    .release_all()
                    .iter()
                    .flat_map(|e| inj.apply(e))
                    .collect();
                send(&outs, &geo);
            })?;
        Ok(Link {
            token,
            granted,
            stop,
            thread: Some(thread),
        })
    }
}

/// The receiver's `input_request`: granted when the person allows it, else refused for the session.
pub fn answer(
    ctl: &Stream,
    signals: &crate::pipeline::Signals,
    token: u64,
    area: (u32, u32),
    granted: &AtomicBool,
) {
    if signals.allow_input.load(Ordering::Relaxed) {
        granted.store(true, Ordering::Relaxed);
        let _ = ctl.write_line(&input::grant(token, area));
    } else {
        let _ = ctl.write_line(&input::refuse());
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}
