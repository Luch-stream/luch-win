//! Vulkan games: the loader takes Luch's DLL in as a layer when the game starts (vulkan.h), for Vulkan has no other
//! way in. Which games is said by the loader's settings (vk_loader_settings.json, "app_keys"): only the ones listed
//! by their whole path get it, so no game with an anti-cheat ever has the DLL near it, as an ordinary implicit layer
//! would. A game is listed when a show first meets it, and its picture is its own from its next start. The key is the
//! person's own (HKCU); no administrator.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegEnumValueW, RegOpenKeyExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE,
};

const KEY: PCWSTR = w!(r"Software\Khronos\Vulkan\LoaderSettings");
const LAYER: &str = "VK_LAYER_LUCH_game";
const SETTINGS: &str = "vk_loader_settings.json";
const MANIFEST: &str = "luch-vulkan.json";

/// The settings that put the layer into `apps`; every other layer stays where the loader has it.
fn settings(apps: &[String], manifest: &str) -> Value {
    json!({
        "file_format_version": "1.0.0",
        "settings_array": [{
            "app_keys": apps,
            "layers": [
                { "name": LAYER, "path": manifest, "control": "on" },
                { "control": "unordered_layer_location" }
            ]
        }]
    })
}

fn manifest(dll: &str) -> Value {
    json!({
        "file_format_version": "1.2.0",
        "layer": {
            "name": LAYER,
            "type": "GLOBAL",
            "library_path": dll,
            "api_version": "1.4.0",
            "implementation_version": "1",
            "description": "Luch: the game's picture for the TV"
        }
    })
}

fn apps(settings: &Value) -> Vec<String> {
    settings["settings_array"][0]["app_keys"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| a.as_str().map(str::to_string))
        .collect()
}

fn read(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join(SETTINGS))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .map(|v| apps(&v))
        .unwrap_or_default()
}

/// The game at `path` gets the layer from its next start. Whether it was news.
pub fn list(path: &str) -> Result<bool, String> {
    let dll = super::direct::dll()?;
    let dir = dll.parent().ok_or("no folder")?.to_path_buf();
    let mut all = read(&dir);
    let news = !all.iter().any(|a| a == path);
    if news {
        all.push(path.to_string());
    }
    write(&dir, &dll, &all)?;
    Ok(news)
}

/// The layer of the games listed is this version's DLL; nothing where none is.
pub fn refresh() {
    let r = super::direct::dll().and_then(|dll| {
        let dir = dll.parent().ok_or("no folder")?.to_path_buf();
        let all = read(&dir);
        if all.is_empty() {
            return Ok(());
        }
        write(&dir, &dll, &all)
    });
    if let Err(e) = r {
        eprintln!("[luch-win] the Vulkan games' layer: {e}");
    }
}

fn write(dir: &Path, dll: &Path, apps: &[String]) -> Result<(), String> {
    let (m, s) = (dir.join(MANIFEST), dir.join(SETTINGS));
    for (at, v) in [
        (&m, manifest(&dll.to_string_lossy())),
        (&s, settings(apps, &m.to_string_lossy())),
    ] {
        let text = format!("{v:#}");
        if std::fs::read_to_string(at).is_ok_and(|t| t == text) {
            continue;
        }
        std::fs::write(at, text).map_err(|e| format!("{}: {e}", at.display()))?;
    }
    register(&s)
}

/// The loader takes the first file named under the key: somebody else's (the Vulkan Configurator's) is left alone.
fn register(file: &Path) -> Result<(), String> {
    let ours = file.to_string_lossy().into_owned();
    if let Some(other) = named().into_iter().find(|n| *n != ours) {
        if Path::new(&other).exists() {
            return Err(format!(
                "the loader's settings are another program's: {other}"
            ));
        }
    }
    // SAFETY: a key of the current user's opened, written and closed; the value is a DWORD of 0 ("in use").
    unsafe {
        let mut k = HKEY::default();
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            KEY,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut k,
            None,
        )
        .ok()
        .map_err(|e| format!("the loader's key: {e}"))?;
        let r = RegSetValueExW(
            k,
            &HSTRING::from(&ours),
            None,
            REG_DWORD,
            Some(&0u32.to_ne_bytes()),
        );
        let _ = RegCloseKey(k);
        r.ok().map_err(|e| format!("the loader's key: {e}"))
    }
}

/// The files named under the key.
fn named() -> Vec<String> {
    let mut out = Vec::new();
    // SAFETY: names read into a buffer of the size given; the key is closed.
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, KEY, None, KEY_READ, &mut k).is_err() {
            return out;
        }
        let mut name = [0u16; 1024];
        for i in 0.. {
            let mut n = name.len() as u32;
            let p = PWSTR(name.as_mut_ptr());
            if RegEnumValueW(k, i, Some(p), &mut n, None, None, None, None).is_err() {
                break;
            }
            out.push(String::from_utf16_lossy(&name[..n as usize]));
        }
        let _ = RegCloseKey(k);
    }
    out
}

/// No game gets the layer any more: turned off in the tray, or Luch uninstalled.
pub fn remove() {
    let Some(dir) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) else {
        return;
    };
    let file = dir.join("Luch").join("game").join(SETTINGS);
    // SAFETY: as in `register`.
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, KEY, None, KEY_WRITE, &mut k).is_ok() {
            let _ = RegDeleteValueW(k, &HSTRING::from(file.as_os_str()));
            let _ = RegCloseKey(k);
        }
    }
    let _ = std::fs::remove_file(file);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_name_the_games_and_nothing_goes_to_the_rest() {
        let games = vec![r"D:\Games\DOOM\DOOMEternalx64vk.exe".to_string()];
        let v = settings(&games, r"C:\x\luch-vulkan.json");
        assert_eq!(apps(&v), games);
        // An entry without app_keys would be every program's (the loader's "global" settings).
        assert!(v.get("settings").is_none());
        assert_eq!(v["settings_array"].as_array().map(Vec::len), Some(1));
        // The person's other layers (overlays) stay.
        assert_eq!(
            v["settings_array"][0]["layers"][1]["control"],
            "unordered_layer_location"
        );
    }
}
