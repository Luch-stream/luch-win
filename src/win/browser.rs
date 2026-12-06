//! `luch-win browser install`: the extension's host manifests in %APPDATA%\Luch\browser and the keys under HKCU each
//! browser reads them by (no administrator needed); `--all-users` (the installer's) the manifests beside luch-win.exe
//! and the keys under HKLM, for every user and every browser. A user's own keys come first in each browser. And the
//! host itself, started by a browser (`crate::browser`).

use std::path::PathBuf;
use std::sync::Arc;

use windows::core::HSTRING;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteKeyW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    KEY_READ,
};

use crate::browser::{self, REGISTRY};
use crate::shell::Key;

fn dir() -> Result<PathBuf, String> {
    std::env::var_os("APPDATA")
        .map(|d| PathBuf::from(d).join("Luch").join("browser"))
        .ok_or_else(|| "no %APPDATA%".into())
}

/// Both manifests (Chromium's and Firefox's) for this luch-win.exe, written into `d`.
fn write_manifests(d: &std::path::Path) -> Result<[PathBuf; 2], String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe = exe.to_string_lossy().into_owned();
    std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    let mut files = [PathBuf::new(), PathBuf::new()];
    for (i, firefox) in [false, true].into_iter().enumerate() {
        let f = d.join(if firefox {
            "dev.luch.host.firefox.json"
        } else {
            "dev.luch.host.json"
        });
        let text =
            serde_json::to_string_pretty(&browser::manifest(&exe, firefox)).unwrap_or_default();
        // The tray does this at every start: a file the same as before is left alone.
        if std::fs::read_to_string(&f).ok().as_deref() != Some(text.as_str()) {
            std::fs::write(&f, text).map_err(|e| format!("{}: {e}", f.display()))?;
        }
        files[i] = f;
    }
    Ok(files)
}

/// Writes both manifests for this luch-win.exe and points every browser's key at them.
pub fn install() -> Result<Vec<String>, String> {
    let d = dir()?;
    let files = write_manifests(&d)?;
    let mut done = Vec::new();
    for (key, firefox) in REGISTRY {
        // Only a browser that has been on this PC (its own key there): no keys for the others.
        if !exists(browser::vendor_key(key)) {
            continue;
        }
        let f = &files[firefox as usize];
        super::shell::set_key(&Key {
            path: key.into(),
            values: vec![("", f.to_string_lossy().into_owned())],
        })?;
        done.push(format!(r"HKCU\{key}"));
    }
    if done.is_empty() {
        let _ = std::fs::remove_dir_all(&d);
        return Err(
            "no Chrome, Edge, Brave, Vivaldi, Chromium or Firefox has been used here yet".into(),
        );
    }
    Ok(done)
}

fn exists(key: &str) -> bool {
    let mut h = HKEY::default();
    // SAFETY: opens a key under HKCU to read, closed at once.
    unsafe {
        let ok = RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(key),
            None,
            KEY_READ,
            &mut h,
        )
        .is_ok();
        if ok {
            let _ = RegCloseKey(h);
        }
        ok
    }
}

/// For every user (as an administrator, from the installer): the manifests beside luch-win.exe, and every browser's
/// key under HKLM, a browser installed later included.
pub fn install_for_all() -> Result<Vec<String>, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let d = exe.parent().ok_or("luch-win.exe is in no folder")?;
    let files = write_manifests(d)?;
    let mut done = Vec::new();
    for (key, firefox) in REGISTRY {
        let f = &files[firefox as usize];
        super::shell::set_machine_key(&Key {
            path: key.into(),
            values: vec![("", f.to_string_lossy().into_owned())],
        })?;
        done.push(format!(r"HKLM\{key}"));
    }
    Ok(done)
}

/// The keys `install_for_all` wrote (the installer deletes the manifests with the program).
pub fn uninstall_for_all() -> Result<(), String> {
    for (key, _) in REGISTRY {
        // SAFETY: deletes a key of our own, without subkeys, under HKLM.
        let _ = unsafe { RegDeleteKeyW(HKEY_LOCAL_MACHINE, &HSTRING::from(key)) };
    }
    Ok(())
}

/// Every key and manifest gone.
pub fn uninstall() -> Result<(), String> {
    for (key, _) in REGISTRY {
        // SAFETY: deletes a key of our own, without subkeys, under HKCU.
        let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(key)) };
        // Its NativeMessagingHosts too when nothing else is in it (deleting a key with subkeys fails).
        if let Some((parent, _)) = key.rsplit_once('\\') {
            // SAFETY: as above.
            let _ = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(parent)) };
        }
    }
    if let Ok(d) = dir() {
        let _ = std::fs::remove_dir_all(d);
    }
    Ok(())
}

/// The host, until the browser lets go: stdin and stdout are the browser's pipes. A link passed on through this PC is
/// fetched with WinHTTP (http.rs): the system's proxy and certificates, as the browser has them.
pub fn host() -> Result<(), String> {
    // TVs without Luch: what their ways need of Windows (the stills' decoder and encoder among them).
    super::tvs::init();
    let me = (super::sender_id(), super::host_name());
    let find = || {
        super::sys::find_receivers(false)
            .into_iter()
            .map(|(f, _)| crate::control::Target {
                to: f.to,
                tls_port: f.tls_port,
                id: f.id,
                name: f.name,
            })
            .collect()
    };
    let fetch = Arc::new(super::http::WinHttp::new()?);
    let h = Arc::new(
        browser::Host::new(std::io::stdout(), me, find, fetch)
            .with_pairing(|| Box::new(super::code::WindowUi::default()))
            .with_others(|| {
                let lans: Vec<std::net::Ipv4Addr> = super::sys::lan_addresses()
                    .into_iter()
                    .map(|l| l.0)
                    .collect();
                crate::tvs::find(&lans, std::time::Duration::from_millis(2000))
            }),
    );
    h.run(&mut std::io::stdin().lock());
    Ok(())
}
