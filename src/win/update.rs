//! Updating itself on Windows (crate::update says what is checked): GitHub asked through WinHTTP (the system's proxy
//! and certificates), the installer downloaded to %TEMP%\Luch-update and checked against the release's size and
//! SHA-256, its Authenticode signature checked when it has one, and started silently (`/S /restart`): it replaces the
//! installed copy and starts the tray again. Windows asks the person once whether the installer may make changes
//! (it writes to Program Files); that is the only question.
//!
//! A copy that is not the installed one (the portable zip) is not replaced: its person is sent to the release's page.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_CANCELLED, HANDLE, HWND};
use windows::Win32::Security::WinTrust::{
    WinVerifyTrust, WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_FILE_INFO, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE,
    WTD_STATEACTION_VERIFY, WTD_UI_NONE,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

use crate::relay::Fetch;
use crate::update::{self, Check, Release, Version};

const UNINST: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Luch";
/// The release's JSON and its SHA256SUMS are small; more is not read.
const MAX_JSON: u64 = 1 << 20;

/// The latest release, when it is newer than this luch-win.
pub fn check() -> Result<Option<Release>, String> {
    let (url, real) = update::latest_url();
    let http = super::http::WinHttp::new()?;
    let text = get_text(&http, &url, MAX_JSON)?;
    let v: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("the release: {e}"))?;
    let r = update::parse_release(&v, real)?;
    Ok(update::newer(r, Version::current()))
}

/// A GET through `http`, whose session must outlive the body's reading.
fn get(http: &super::http::WinHttp, url: &str) -> Result<crate::relay::Response, String> {
    let headers = [(
        "Accept".to_string(),
        "application/vnd.github+json".to_string(),
    )];
    let r = http.get(url, &headers).map_err(|e| format!("{url}: {e}"))?;
    if r.status != 200 {
        return Err(format!("{url}: HTTP {}", r.status));
    }
    Ok(r)
}

fn get_text(http: &super::http::WinHttp, url: &str, max: u64) -> Result<String, String> {
    let mut body = Vec::new();
    get(http, url)?
        .body
        .take(max)
        .read_to_end(&mut body)
        .map_err(|e| format!("{url}: {e}"))?;
    String::from_utf8(body).map_err(|_| format!("{url}: not text"))
}

/// This luch-win is the one the installer put in place (Program Files), so the installer may replace it.
pub fn installed() -> bool {
    let (Some(dir), Ok(me)) = (install_location(), std::env::current_exe()) else {
        return false;
    };
    let same = me.parent().is_some_and(|p| {
        p.to_string_lossy()
            .trim_end_matches('\\')
            .eq_ignore_ascii_case(dir.trim_end_matches('\\'))
    });
    same && Path::new(&dir).join("uninstall.exe").exists()
}

fn install_location() -> Option<String> {
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: a REG_SZ read into `buf`, `size` its length in bytes.
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(UNINST),
            w!("InstallLocation"),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    }
    .ok()
    .ok()?;
    let n = (size as usize / 2).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..n])
        .trim_end_matches('\0')
        .to_string();
    (!s.is_empty()).then_some(s)
}

fn folder() -> PathBuf {
    std::env::temp_dir().join("Luch-update")
}

/// The release's installer in %TEMP%\Luch-update, downloaded unless it is there already, checked against the
/// release's size and SHA-256 and, when signed (or when this luch-win is), its signature.
pub fn download(r: &Release) -> Result<PathBuf, String> {
    let setup = r.setup.as_ref().ok_or("the release has no installer")?;
    let sums = r.sums.as_ref().ok_or("the release has no SHA256SUMS")?;
    if setup.size == 0 || setup.size > update::MAX_SETUP {
        return Err(format!("an installer of {} bytes", setup.size));
    }
    if setup.name.contains(['\\', '/', ':']) {
        return Err("a strange installer name".into());
    }
    let http = super::http::WinHttp::new()?;
    let sum = update::sum_of(&get_text(&http, &sums.url, MAX_JSON)?, &setup.name)
        .ok_or_else(|| format!("SHA256SUMS does not list {}", setup.name))?;
    let dir = folder();
    let file = dir.join(&setup.name);
    if verify_file(&file, setup.size, &sum).is_err() {
        // Older downloads go; one installer is kept at most.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let part = dir.join(format!("{}.part", setup.name));
        let mut out =
            std::fs::File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
        let mut body = get(&http, &setup.url)?.body;
        let mut check = Check::default();
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let n = body.read(&mut buf).map_err(|e| format!("download: {e}"))?;
            if n == 0 {
                break;
            }
            check.add(&buf[..n], setup.size)?;
            out.write_all(&buf[..n])
                .map_err(|e| format!("{}: {e}", part.display()))?;
        }
        out.sync_all().map_err(|e| e.to_string())?;
        drop(out);
        if let Err(e) = check.finish(setup.size, &sum) {
            let _ = std::fs::remove_file(&part);
            return Err(format!("{}: {e}", setup.name));
        }
        std::fs::rename(&part, &file).map_err(|e| format!("{}: {e}", file.display()))?;
    }
    // Read again as it lies on the disk: what is started is what was checked.
    verify_file(&file, setup.size, &sum).map_err(|e| format!("{}: {e}", setup.name))?;
    signature_allowed(&file)?;
    Ok(file)
}

fn verify_file(file: &Path, size: u64, sum: &[u8; 32]) -> Result<(), String> {
    let mut f = std::fs::File::open(file).map_err(|e| e.to_string())?;
    let mut check = Check::default();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        check.add(&buf[..n], size)?;
    }
    check.finish(size, sum)
}

#[derive(Debug, PartialEq)]
pub enum Signature {
    /// Signed, and Windows trusts the signature.
    Valid,
    /// No signature at all.
    None,
    /// A signature Windows does not trust (the code says why).
    Bad(i32),
}

/// What WinVerifyTrust says of `file`'s Authenticode signature (no UI, no revocation lookups).
pub fn signature(file: &Path) -> Signature {
    let path = HSTRING::from(file.as_os_str());
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(path.as_ptr()),
        hFile: HANDLE::default(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut info },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and `info` (and the path they point to) live through both calls; the second frees the state
    // the first made.
    let r = unsafe {
        let r = WinVerifyTrust(
            HWND(-1isize as *mut _),
            &mut action,
            &mut data as *mut _ as *mut _,
        );
        data.dwStateAction = WTD_STATEACTION_CLOSE;
        WinVerifyTrust(
            HWND(-1isize as *mut _),
            &mut action,
            &mut data as *mut _ as *mut _,
        );
        r
    };
    const TRUST_E_NOSIGNATURE: i32 = 0x800B_0100_u32 as i32;
    const TRUST_E_SUBJECT_FORM_UNKNOWN: i32 = 0x800B_0003_u32 as i32;
    const TRUST_E_PROVIDER_UNKNOWN: i32 = 0x800B_0001_u32 as i32;
    match r {
        0 => Signature::Valid,
        TRUST_E_NOSIGNATURE | TRUST_E_SUBJECT_FORM_UNKNOWN | TRUST_E_PROVIDER_UNKNOWN => {
            Signature::None
        }
        e => Signature::Bad(e),
    }
}

/// A signed installer must be signed well; an unsigned one is taken only while this luch-win is unsigned too (a
/// signed luch-win is never replaced by an unsigned one).
fn signature_allowed(file: &Path) -> Result<(), String> {
    let me = std::env::current_exe().map(|p| signature(&p));
    match (signature(file), me) {
        (Signature::Valid, _) => Ok(()),
        (Signature::Bad(e), _) => Err(format!("the installer's signature is not valid ({e:#x})")),
        (Signature::None, Ok(Signature::Valid)) => {
            Err("the installer is not signed, this Luch is".into())
        }
        (Signature::None, _) => Ok(()),
    }
}

/// `luch-win update [--check]`: what the newest release is; without `--check` it is installed as the tray does it.
pub fn command(only_check: bool) -> Result<(), String> {
    let Some(r) = check()? else {
        println!("this Luch ({}) is the latest", Version::current());
        return Ok(());
    };
    println!("Luch {} is out: {}", r.version, r.page);
    if only_check {
        return Ok(());
    }
    if !installed() || r.setup.is_none() {
        return Err(
            "this Luch was not installed by the installer: download the new one from that page"
                .into(),
        );
    }
    let file = download(&r)?;
    println!("checked: {}", file.display());
    match run_installer(&file, HWND::default()) {
        Ok(()) => {
            println!("the installer runs: Luch starts again when it is done");
            Ok(())
        }
        Err(Refused::Cancelled) => Err("not installed: Windows was told No".into()),
        Err(Refused::Failed(e)) => Err(e),
    }
}

/// Why the installer did not start.
pub enum Refused {
    /// The person said No to Windows' question.
    Cancelled,
    Failed(String),
}

/// Starts the checked installer silently; it closes every Luch from Program Files, replaces it and starts the tray
/// again. Returns once the installer runs (the person said Yes to Windows' question, which `owner` holds in front).
pub fn run_installer(file: &Path, owner: HWND) -> Result<(), Refused> {
    let path = HSTRING::from(file.as_os_str());
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        hwnd: owner,
        lpVerb: w!("open"),
        lpFile: PCWSTR(path.as_ptr()),
        lpParameters: w!("/S /restart"),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: `info` and the strings it points to live through the call.
    match unsafe { ShellExecuteExW(&mut info) } {
        Ok(()) => Ok(()),
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Err(Refused::Cancelled),
        Err(e) => Err(Refused::Failed(e.message())),
    }
}
