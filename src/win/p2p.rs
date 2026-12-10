//! The Wi-Fi Direct watcher (tvs/p2p.rs says what is done with what it hears): Windows' association endpoints of
//! kind Wi-Fi Direct (`WiFiDirectDevice.GetDeviceSelector(AssociationEndpoint)`), each with the vendor IEs it sent
//! (`System.Devices.WiFiDirect.InformationElements`, read with `WiFiDirectInformationElement.CreateFromDeviceInformation`).
//!
//! A thread of its own runs luchd's schedule (tvs::p2p::Bursts): the tray says when its menu opens and closes and when
//! the person asks for a search; a watcher is made for each burst and stopped at its end. Windows has no "social
//! channels only" and no listen channel to choose: the WLAN service decides how the radio searches. Where Windows
//! has no Wi-Fi Direct (no such adapter, an old build, the class missing), the first start fails, that is said once
//! (`cannot`), and nothing is tried again.

use std::{
    collections::HashMap,
    sync::{mpsc, Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use windows::core::{Ref, HSTRING};
use windows::Devices::Enumeration::{DeviceInformation, DeviceInformationUpdate, DeviceWatcher};
use windows::Devices::WiFiDirect::{
    WiFiDirectDevice, WiFiDirectDeviceSelectorType, WiFiDirectInformationElement,
};
use windows::Foundation::TypedEventHandler;
use windows::Storage::Streams::{DataReader, IBuffer};
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows_collections::IIterable;

use crate::tvs::p2p::{self, Bursts, Element, Radio, Seen, Sighting};

/// The property that holds a peer's vendor IEs.
const IES: &str = "System.Devices.WiFiDirect.InformationElements";

enum Ev {
    Menu(bool),
    Asked,
}

/// What the tray hands over at the start: the setting and whether something is shown. Peers coming and going need no
/// hook: the menu is built anew from `seen` when it next opens.
pub struct Hooks {
    pub enabled: fn() -> bool,
    pub busy: fn() -> bool,
}

struct State {
    tx: mpsc::Sender<Ev>,
    seen: Arc<Mutex<Seen>>,
    cannot: Arc<Mutex<Option<String>>>,
}

fn state() -> &'static OnceLock<State> {
    static S: OnceLock<State> = OnceLock::new();
    &S
}

/// Starts the thread (once).
pub fn start(hooks: Hooks) {
    let (tx, rx) = mpsc::channel();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let cannot = Arc::new(Mutex::new(None));
    if state()
        .set(State {
            tx,
            seen: seen.clone(),
            cannot: cannot.clone(),
        })
        .is_err()
    {
        return;
    }
    std::thread::spawn(move || run(rx, hooks, seen, cannot));
}

fn send(e: Ev) {
    if let Some(s) = state().get() {
        let _ = s.tx.send(e);
    }
}

/// The tray's menu opened or closed.
pub fn menu(open: bool) {
    send(Ev::Menu(open));
}

/// The person asked for a search: a burst now, even after the menu has closed.
pub fn asked() {
    send(Ev::Asked);
}

/// The peers heard lately that are rows (a sink, or a possible screen).
pub fn seen() -> Vec<Sighting> {
    state()
        .get()
        .map(|s| s.seen.lock().unwrap().fresh(Instant::now()))
        .unwrap_or_default()
}

/// Why this PC does not search over Wi-Fi Direct (Windows' words), once it was found out.
pub fn cannot() -> Option<String> {
    state().get().and_then(|s| s.cannot.lock().unwrap().clone())
}

/// A tick when nothing is due: the setting and the show are looked at again this often.
const IDLE_TICK: Duration = Duration::from_secs(5);

fn run(
    rx: mpsc::Receiver<Ev>,
    hooks: Hooks,
    seen: Arc<Mutex<Seen>>,
    cannot: Arc<Mutex<Option<String>>>,
) {
    // SAFETY: once for this thread; WinRT's watcher and its callbacks are free-threaded.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mut bursts = Bursts::new(Instant::now());
    let mut radio = Watcher {
        watcher: None,
        seen,
        infos: Arc::default(),
    };
    let mut wait = IDLE_TICK;
    loop {
        match rx.recv_timeout(wait) {
            Ok(Ev::Menu(true)) => bursts.open(Instant::now()),
            Ok(Ev::Menu(false)) => bursts.close(&mut radio),
            Ok(Ev::Asked) => bursts.asked(Instant::now()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
        wait = bursts
            .tick(
                Instant::now(),
                (hooks.enabled)(),
                (hooks.busy)(),
                &mut radio,
            )
            .unwrap_or(IDLE_TICK)
            .min(IDLE_TICK)
            .max(Duration::from_millis(50));
        if let Some(why) = &bursts.cannot {
            let mut c = cannot.lock().unwrap();
            if c.is_none() {
                eprintln!("[luch-win] wi-fi direct: {why}");
                *c = Some(why.clone());
            }
        }
    }
}

struct Watcher {
    watcher: Option<DeviceWatcher>,
    seen: Arc<Mutex<Seen>>,
    /// The peers as Windows describes them, kept to apply its updates to.
    infos: Arc<Mutex<HashMap<String, DeviceInformation>>>,
}

impl Radio for Watcher {
    fn start(&mut self) -> Result<(), String> {
        let no = |e: windows::core::Error| e.to_string();
        let selector =
            WiFiDirectDevice::GetDeviceSelector2(WiFiDirectDeviceSelectorType::AssociationEndpoint)
                .map_err(no)?;
        let props = IIterable::<HSTRING>::from(vec![HSTRING::from(IES)]);
        let w = DeviceInformation::CreateWatcherAqsFilterAndAdditionalProperties(&selector, &props)
            .map_err(no)?;
        let (seen, infos) = (self.seen.clone(), self.infos.clone());
        w.Added(&TypedEventHandler::new(
            move |_: Ref<DeviceWatcher>, info: Ref<DeviceInformation>| {
                if let Some(info) = info.as_ref() {
                    heard(info, &seen);
                    if let Ok(id) = info.Id() {
                        infos.lock().unwrap().insert(id.to_string(), info.clone());
                    }
                }
                Ok(())
            },
        ))
        .map_err(no)?;
        let (seen, infos) = (self.seen.clone(), self.infos.clone());
        w.Updated(&TypedEventHandler::new(
            move |_: Ref<DeviceWatcher>, u: Ref<DeviceInformationUpdate>| {
                if let Some(u) = u.as_ref() {
                    let id = u.Id().map(|i| i.to_string()).unwrap_or_default();
                    let info = infos.lock().unwrap().get(&id).cloned();
                    if let Some(info) = info {
                        if info.Update(u).is_ok() {
                            heard(&info, &seen);
                        }
                    }
                }
                Ok(())
            },
        ))
        .map_err(no)?;
        let (seen, infos) = (self.seen.clone(), self.infos.clone());
        w.Removed(&TypedEventHandler::new(
            move |_: Ref<DeviceWatcher>, u: Ref<DeviceInformationUpdate>| {
                if let Some(id) = u.as_ref().and_then(|u| u.Id().ok()) {
                    let id = id.to_string();
                    infos.lock().unwrap().remove(&id);
                    seen.lock().unwrap().forget(&id);
                }
                Ok(())
            },
        ))
        .map_err(no)?;
        w.Start().map_err(no)?;
        self.watcher = Some(w);
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(w) = self.watcher.take() {
            // A watcher stopped is let go; the next burst makes a new one (a stopped one starts again only once its
            // Stopped has come).
            let _ = w.Stop();
        }
    }
}

/// A peer heard or heard again: a row when it is one, forgotten when it no longer is.
fn heard(info: &DeviceInformation, seen: &Mutex<Seen>) {
    let (Ok(id), Ok(name)) = (info.Id(), info.Name()) else {
        return;
    };
    let id = id.to_string();
    let elements = elements(info).unwrap_or_default();
    match p2p::sighting(&id, &name.to_string(), &elements) {
        Some(s) => seen.lock().unwrap().note(s, Instant::now()),
        None => seen.lock().unwrap().forget(&id),
    }
}

/// A peer's vendor IEs, as Windows gives them.
fn elements(info: &DeviceInformation) -> windows::core::Result<Vec<Element>> {
    let mut out = Vec::new();
    for e in WiFiDirectInformationElement::CreateFromDeviceInformation(info)? {
        let oui = bytes(&e.Oui()?)?;
        let Ok(oui) = <[u8; 3]>::try_from(oui.as_slice()) else {
            continue;
        };
        out.push(Element {
            oui,
            kind: e.OuiType()?,
            value: bytes(&e.Value()?)?,
        });
    }
    Ok(out)
}

fn bytes(b: &IBuffer) -> windows::core::Result<Vec<u8>> {
    let mut v = vec![0u8; b.Length()? as usize];
    if !v.is_empty() {
        DataReader::FromBuffer(b)?.ReadBytes(&mut v)?;
    }
    Ok(v)
}
