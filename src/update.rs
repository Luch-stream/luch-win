//! Updating itself: which release GitHub calls the latest, whether it is newer than this luch-win, which of its files
//! is the installer and what that file's SHA-256 is (`SHA256SUMS`, made with the release), and checking a downloaded
//! installer against its size and that sum. Asking GitHub, the signature check and starting the installer are
//! Windows' (win/update.rs); the tray asks once a day and when it starts.
//!
//! Nothing about this PC goes with the question: one GET of the release's JSON, the same for everyone, with no
//! cookie, no id and `Luch` for the User-Agent (GitHub's API wants one).

use std::time::Duration;

use serde_json::Value;

/// The latest release (not a draft or a pre-release): GitHub's own choice.
pub const LATEST: &str = "https://api.github.com/repos/Luch-stream/luch-win/releases/latest";
/// A different address for that JSON, for a test against a release served from this PC. Its files may then be on
/// plain http too.
pub const URL_VAR: &str = "LUCH_UPDATE_URL";
/// The release's file of checksums, as `sha256sum` writes them.
pub const SUMS: &str = "SHA256SUMS";
/// Asked again after this long.
pub const EVERY: Duration = Duration::from_secs(24 * 3600);
/// Larger than any installer should be: a release saying more is not taken.
pub const MAX_SETUP: u64 = 256 << 20;

/// Where the latest release is asked for, and whether that is the real one (its files then only over https).
pub fn latest_url() -> (String, bool) {
    match std::env::var(URL_VAR) {
        Ok(u) if !u.trim().is_empty() => (u.trim().to_string(), false),
        _ => (LATEST.to_string(), true),
    }
}

/// `major.minor.patch`; a version with anything after it (`-rc1`) is a pre-release, never offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32);

impl Version {
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.trim();
        let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
        let mut parts = s.split('.').map(|p| p.parse::<u32>().ok());
        let v = Version(parts.next()??, parts.next()??, parts.next()??);
        parts.next().is_none().then_some(v)
    }

    /// This luch-win's own.
    pub fn current() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Version(0, 0, 0))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Asset {
    pub name: String,
    pub size: u64,
    pub url: String,
}

/// A release as the tray needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub version: Version,
    /// Its page on GitHub, for the portable copy (it is downloaded by hand) and for its notes.
    pub page: String,
    /// `luch-win-vX.Y.Z-setup.exe`, when the release has one.
    pub setup: Option<Asset>,
    /// `SHA256SUMS`, when the release has one.
    pub sums: Option<Asset>,
}

/// GitHub's JSON of a release (`GET /repos/{owner}/{repo}/releases/latest`). `real`: the files must be on https.
pub fn parse_release(v: &Value, real: bool) -> Result<Release, String> {
    if v["draft"].as_bool() == Some(true) || v["prerelease"].as_bool() == Some(true) {
        return Err("not a release".into());
    }
    let tag = v["tag_name"].as_str().ok_or("no tag_name")?;
    let version = Version::parse(tag).ok_or_else(|| format!("not a version: {tag}"))?;
    let assets: Vec<Asset> = v["assets"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|a| {
            Some(Asset {
                name: a["name"].as_str()?.to_string(),
                size: a["size"].as_u64()?,
                url: a["browser_download_url"].as_str()?.to_string(),
            })
        })
        .filter(|a| a.url.starts_with("https://") || (!real && a.url.starts_with("http://")))
        .collect();
    let setup = format!("luch-win-v{version}-setup.exe");
    let pick = |name: &str| assets.iter().find(|a| a.name == name).cloned();
    Ok(Release {
        version,
        page: v["html_url"]
            .as_str()
            .filter(|p| p.starts_with("https://") || !real)
            .unwrap_or("https://github.com/Luch-stream/luch-win/releases/latest")
            .to_string(),
        setup: pick(&setup),
        sums: pick(SUMS),
    })
}

/// The release, when it is newer than `current`.
pub fn newer(r: Release, current: Version) -> Option<Release> {
    (r.version > current).then_some(r)
}

/// The SHA-256 a `sha256sum` listing gives `name` (`<hex>  name` or `<hex> *name`).
pub fn sum_of(sums: &str, name: &str) -> Option<[u8; 32]> {
    sums.lines().find_map(|l| {
        let (hex, file) = l.trim_end().split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*');
        (file == name).then(|| from_hex(hex))?
    })
}

fn from_hex(s: &str) -> Option<[u8; 32]> {
    let s = s.as_bytes();
    if s.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        let d = |c: u8| (c as char).to_digit(16);
        *b = (d(s[2 * i])? * 16 + d(s[2 * i + 1])?) as u8;
    }
    Some(out)
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// A download being checked as it comes: its length and its SHA-256.
pub struct Check {
    digest: ring::digest::Context,
    got: u64,
}

impl Default for Check {
    fn default() -> Self {
        Check {
            digest: ring::digest::Context::new(&ring::digest::SHA256),
            got: 0,
        }
    }
}

impl Check {
    /// More bytes; an error once there are more than `size`.
    pub fn add(&mut self, bytes: &[u8], size: u64) -> Result<(), String> {
        self.got += bytes.len() as u64;
        if self.got > size {
            return Err(format!("more than the {size} bytes the release says"));
        }
        self.digest.update(bytes);
        Ok(())
    }

    /// All of it: exactly `size` bytes whose SHA-256 is `sum`.
    pub fn finish(self, size: u64, sum: &[u8; 32]) -> Result<(), String> {
        if self.got != size {
            return Err(format!("{} bytes, the release says {size}", self.got));
        }
        let d = self.digest.finish();
        if d.as_ref() != sum {
            return Err(format!(
                "its SHA-256 is {}, the release says {}",
                hex(d.as_ref()),
                hex(sum)
            ));
        }
        Ok(())
    }
}

/// Whether a check is due: never asked, asked longer than `EVERY` ago, or the clock went back.
pub fn due(last: u64, now: u64) -> bool {
    last == 0 || now < last || now - last >= EVERY.as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release(tag: &str) -> Value {
        json!({
            "tag_name": tag,
            "html_url": format!("https://github.com/Luch-stream/luch-win/releases/tag/{tag}"),
            "draft": false,
            "prerelease": false,
            "assets": [
                {"name": format!("luch-win-{tag}-x86_64.zip"), "size": 10,
                 "browser_download_url": format!("https://github.com/x/{tag}.zip")},
                {"name": format!("luch-win-{tag}-setup.exe"), "size": 1234,
                 "browser_download_url": format!("https://github.com/x/{tag}-setup.exe")},
                {"name": "SHA256SUMS", "size": 200,
                 "browser_download_url": "https://github.com/x/SHA256SUMS"},
            ]
        })
    }

    #[test]
    fn versions_compare_by_number() {
        assert_eq!(Version::parse("v0.5.1"), Some(Version(0, 5, 1)));
        assert_eq!(Version::parse("0.10.0"), Some(Version(0, 10, 0)));
        assert!(Version::parse("v0.10.0") > Version::parse("v0.9.9"));
        assert_eq!(Version::parse("v0.6.0-rc1"), None);
        assert_eq!(Version::parse("v0.6"), None);
        assert_eq!(Version::parse("v0.6.0.1"), None);
        assert_eq!(Version::parse("main"), None);
        assert_eq!(Version::current().to_string(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn a_release_gives_its_installer_and_sums() {
        let r = parse_release(&release("v0.5.1"), true).unwrap();
        assert_eq!(r.version, Version(0, 5, 1));
        let s = r.setup.as_ref().unwrap();
        assert_eq!(s.name, "luch-win-v0.5.1-setup.exe");
        assert_eq!(s.size, 1234);
        assert_eq!(r.sums.as_ref().unwrap().name, "SHA256SUMS");
        assert!(r.page.ends_with("/tag/v0.5.1"));
        assert_eq!(newer(r.clone(), Version(0, 5, 0)), Some(r.clone()));
        assert_eq!(newer(r.clone(), Version(0, 5, 1)), None);
        assert_eq!(newer(r, Version(0, 6, 0)), None);
    }

    #[test]
    fn drafts_prereleases_and_plain_http_are_not_taken() {
        let mut v = release("v0.5.1");
        v["prerelease"] = json!(true);
        assert!(parse_release(&v, true).is_err());
        let mut v = release("v0.5.1");
        v["assets"][1]["browser_download_url"] = json!("http://example.com/setup.exe");
        assert_eq!(parse_release(&v, true).unwrap().setup, None);
        // A test release served from this PC may be on http.
        assert!(parse_release(&v, false).unwrap().setup.is_some());
        // A release without an installer: only its page is offered.
        let mut v = release("v0.5.1");
        v["assets"] = json!([]);
        let r = parse_release(&v, true).unwrap();
        assert_eq!((r.setup, r.sums), (None, None));
    }

    #[test]
    fn sums_are_read_as_sha256sum_writes_them() {
        let a = "ab".repeat(32);
        let b = "0F".repeat(32);
        let sums = format!(
            "{a}  luch-win-v0.5.1-x86_64.zip\n{b} *luch-win-v0.5.1-setup.exe\r\nnot a line\n"
        );
        assert_eq!(sum_of(&sums, "luch-win-v0.5.1-setup.exe"), Some([0x0f; 32]));
        assert_eq!(
            sum_of(&sums, "luch-win-v0.5.1-x86_64.zip"),
            Some([0xab; 32])
        );
        assert_eq!(sum_of(&sums, "luch-win-v0.5.1-setup"), None);
        assert_eq!(
            sum_of(
                "abc  luch-win-v0.5.1-setup.exe",
                "luch-win-v0.5.1-setup.exe"
            ),
            None
        );
    }

    #[test]
    fn a_download_is_checked_by_length_and_sum() {
        let body = b"the installer";
        let sum: [u8; 32] = ring::digest::digest(&ring::digest::SHA256, body)
            .as_ref()
            .try_into()
            .unwrap();
        let n = body.len() as u64;
        let mut c = Check::default();
        c.add(&body[..4], n).unwrap();
        c.add(&body[4..], n).unwrap();
        c.finish(n, &sum).unwrap();

        let mut c = Check::default();
        c.add(body, n).unwrap();
        assert!(c.finish(n, &[0; 32]).unwrap_err().contains("SHA-256"));
        let mut c = Check::default();
        c.add(&body[..4], n).unwrap();
        assert!(c.finish(n, &sum).unwrap_err().contains("bytes"));
        let mut c = Check::default();
        assert!(c.add(body, n - 1).is_err());
    }

    #[test]
    fn asked_once_a_day() {
        let day = EVERY.as_secs();
        assert!(due(0, 1000));
        assert!(!due(1000, 1000 + day - 1));
        assert!(due(1000, 1000 + day));
        assert!(due(1000, 999));
    }
}
