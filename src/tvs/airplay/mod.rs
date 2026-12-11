//! AirPlay (docs/other-tvs.md): this PC's screen and sound on an Apple TV or an AirPlay 2 TV (screen.rs), and its
//! sound alone on an AirPlay speaker, HomePod or Mac (session.rs). Found over mDNS (`_airplay._tcp`, `_raop._tcp`)
//! into the same list as the other TVs (tvs/).
//!
//! AirPlay 2 where the device pairs the HomeKit way (transient pairing, or a kept pairing after a code or a password);
//! the old way, keyed by FairPlay (fairplay.rs), where it pairs only the old way and announces FairPlay SAP (an Apple
//! TV 3, a projector's AirPlay receiver, UxPlay-like receivers): screen and sound; else AirPlay 1 (RAOP, sound only).
//!
//! luchd's `airplay/` (luch-linux docs/airplay.md has the protocol and its sources), without its GStreamer capture:
//! the picture and the sound come from this PC's capture here (tvs/show.rs), a still's picture from WIC and Media
//! Foundation (win/still.rs).

mod fairplay;
pub mod group;
mod hap;
mod md5;
pub mod play;
mod plist;
mod rtp;
mod rtsp;
pub mod screen;
pub mod session;
mod srp;
pub mod still;
mod tlv;

#[cfg(test)]
pub(crate) mod fake;
#[cfg(test)]
mod tests;

use std::{collections::HashMap, net::IpAddr};

use serde_json::{json, Value};

pub use hap::Pairing;
use session::Proto;

pub const AIRPLAY_TYPE: &str = "_airplay._tcp";
pub const RAOP_TYPE: &str = "_raop._tcp";

/// Feature bits (TXT `features`/`ft`, two 32-bit words), as OwnTone's `features_map`, pyatv's `AirPlayFlags` and
/// tvpipe's mirroring spec (§2.3) name them.
pub(crate) const F_VIDEO_V1: u32 = 0;
pub(crate) const F_PHOTO: u32 = 1;
pub(crate) const F_SCREEN: u32 = 7;
pub(crate) const F_AUDIO: u32 = 9;
pub(crate) const F_FAIRPLAY: u32 = 14;
pub(crate) const F_THIRD_PARTY: u32 = 26;
pub(crate) const F_LEGACY_PAIRING: u32 = 27;
pub(crate) const F_COREUTILS_PAIRING: u32 = 38;
pub(crate) const F_SYSTEM_PAIRING: u32 = 43;
pub(crate) const F_HK_PAIRING: u32 = 46;
pub(crate) const F_TRANSIENT_PAIRING: u32 = 48;
pub(crate) const F_VIDEO_V2: u32 = 49;
pub(crate) const F_THIRD_PARTY_TV: u32 = 51;

/// How many digits the code an AirPlay TV shows after `/pair-pin-start` may have: as many as the TV makes it (4 on an
/// Apple TV and on LG, Samsung and Roku TVs; GlitchTip 196 was an LG webOS TV), so a few more are let through and the
/// TV judges them (a wrong code is its "the code or password is wrong").
pub const CODE_DIGITS: std::ops::RangeInclusive<usize> = 4..=8;

/// The code an AirPlay TV shows, as typed: its digits alone (spaces and dashes between them dropped), or why not, in
/// words that name no number of digits. Its password is no code: as typed.
pub fn clean_code(typed: &str) -> Result<String, String> {
    let d: String = typed
        .chars()
        .filter(|c| !matches!(c, ' ' | '-' | '\t' | '\n' | '\r'))
        .collect();
    if !CODE_DIGITS.contains(&d.len()) || !d.bytes().all(|b| b.is_ascii_digit()) {
        return Err("type the code shown on the TV, its digits alone".into());
    }
    Ok(d)
}

/// How many digits the code is likely to have, for the window's hint only (never a limit: nothing in the protocol says
/// it, the code is SRP's password): 4 for an Apple TV (`model` AppleTV...) and for the AirPlay 2 TVs of other makers
/// (their SDK's feature bits, or a `manufacturer` of LG, Samsung, Sony, Vizio, Roku); None when not known.
pub fn code_hint(model: &str, manufacturer: &str, third_party_tv: bool) -> Option<usize> {
    let maker = manufacturer.trim().to_ascii_lowercase();
    let tv_maker = ["lg", "samsung", "sony", "vizio", "roku"].iter().any(|m| {
        maker == *m || maker.starts_with(&format!("{m} ")) || maker.starts_with(&format!("{m},"))
    });
    (model.starts_with("AppleTV") || third_party_tv || tv_maker).then_some(4)
}

/// It pairs the HomeKit way (TLV8, a sealed RTSP connection), the only way luchd pairs.
fn homekit(f: u64) -> bool {
    [
        F_COREUTILS_PAIRING,
        F_SYSTEM_PAIRING,
        F_HK_PAIRING,
        F_TRANSIENT_PAIRING,
    ]
    .iter()
    .any(|b| bit(f, *b))
}

/// A device of the old way: no HomeKit pairing, screen mirroring with FairPlay SAP (feature 14). Its sound goes the
/// same way (session.rs `Proto::FairPlay`).
fn old_way(f: u64) -> bool {
    !homekit(f) && bit(f, F_FAIRPLAY) && bit(f, F_SCREEN)
}

/// A device of another maker than Apple (a TV's AirPlay SDK): it pairs with `X-Apple-HKP: 3` only.
pub fn third_party(f: u64) -> bool {
    bit(f, F_THIRD_PARTY) || bit(f, F_THIRD_PARTY_TV)
}

/// "0x4A7FCFD5,0x38174FDE": the low word, then the high one.
pub fn features(s: &str) -> u64 {
    let word = |w: &str| {
        u32::from_str_radix(
            w.trim().trim_start_matches("0x").trim_start_matches("0X"),
            16,
        )
        .ok()
    };
    let mut parts = s.split(',');
    let lo = parts.next().and_then(word).unwrap_or(0) as u64;
    let hi = parts.next().and_then(word).unwrap_or(0) as u64;
    hi << 32 | lo
}

fn hex_u64(s: &str) -> u64 {
    u64::from_str_radix(s.trim().trim_start_matches("0x"), 16).unwrap_or(0)
}

fn bit(f: u64, b: u32) -> bool {
    f >> b & 1 == 1
}

/// One of a device's announcements.
#[derive(Clone, Debug, PartialEq)]
pub struct Announce {
    pub port: u16,
    pub features: u64,
    pub flags: u64,
    pub password: bool,
    /// RAOP: the encryption types it takes (`et`: 0 none, 1 RSA, 3 FairPlay, 4 MFi-SAP, 5 FairPlay SAPv2.5).
    pub et: Vec<u8>,
    /// `acl` 1: "Allow Speaker & TV Access" is "Only People Sharing This Home" (pyatv, tvpipe §2.1).
    pub home_only: bool,
}

/// What is known of an AirPlay device: its two announcements.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    pub ap2: Option<Announce>,
    pub raop: Option<Announce>,
}

impl Info {
    /// How to play to it, and on which port: AirPlay 2 when it pairs the HomeKit way; the old way (FairPlay) when it
    /// mirrors only so, on its `_raop._tcp` port (a projector's `_airplay._tcp` port is AirPlay 1's HTTP server, the
    /// RTSP is on the other; an Apple TV 3 has one port for both); else RAOP; None when it plays no sound we can send
    /// (only encrypted RAOP).
    pub fn way(&self) -> Option<(Proto, u16, &Announce)> {
        if let Some(a) = &self.ap2 {
            let f = a.features;
            if bit(f, F_AUDIO)
                && (bit(f, F_COREUTILS_PAIRING)
                    || bit(f, F_SYSTEM_PAIRING)
                    || bit(f, F_TRANSIENT_PAIRING))
            {
                return Some((Proto::AirPlay2, a.port, a));
            }
        }
        if self.old_way() {
            let a = self.raop.as_ref().or(self.ap2.as_ref())?;
            return Some((Proto::FairPlay, a.port, a));
        }
        let r = self.raop.as_ref()?;
        // Unencrypted, or the "no encryption" auth-setup of an AirPort; an empty list says nothing: try.
        let plain = r.et.is_empty() || r.et.contains(&0) || r.et.contains(&4);
        plain.then_some((Proto::Raop, r.port, r))
    }

    /// What it takes, as `Devices` lists it: the screen and links where it has them by the HomeKit way, sound where
    /// it plays any we can send.
    pub fn can(&self) -> Vec<&'static str> {
        let mut can = Vec::new();
        let f = self.ap2.as_ref().map_or(0, |a| a.features);
        let ap2 = self.ap2.is_some() && homekit(f);
        if (ap2 && bit(f, F_SCREEN)) || self.old_way() {
            can.push("mirror");
        }
        if self.old_way() {
            // Its pictures are mirrored as stills (still.rs): its own photo way is AirPlay 1's web server.
            can.push("photo");
        }
        if ap2 && (bit(f, F_VIDEO_V2) || bit(f, F_VIDEO_V1)) {
            can.extend(["media", "photo"]);
        } else if self.old_way() && self.ap2.is_some() && bit(f, F_VIDEO_V1) {
            // AirPlay 1's `/play` on its `_airplay._tcp` port (play.rs), unpaired.
            can.push("media");
        }
        if self.way().is_some() {
            can.extend(["audio", "volume"]);
        }
        can
    }

    /// Why its screen cannot be shown from here, in words; None when it can.
    pub fn no_screen(&self) -> Option<String> {
        // Without its `_airplay._tcp` announcement, `_raop._tcp`'s `ft` tells the same bits.
        if self.old_way() {
            return None;
        }
        let Some(a) = self.ap2.as_ref().or(self.raop.as_ref()) else {
            return Some(AIRPLAY1_WORDS.into());
        };
        let f = a.features;
        if self.ap2.is_none() && !bit(f, F_SCREEN) {
            return Some(AIRPLAY1_WORDS.into());
        }
        if self.ap2.is_none() && homekit(f) {
            return Some(
                "its AirPlay 2 announcement has not been heard yet: try again in a moment".into(),
            );
        }
        if !bit(f, F_SCREEN) {
            return Some(NO_MIRRORING_WORDS.into());
        }
        if !homekit(f) {
            return Some(FAIRPLAY_WORDS.into());
        }
        None
    }

    /// A device without a screen (a HomePod, an AirPort, an AirPlay speaker): its model says so, or it announces
    /// neither video (bits 0, 49), photos (1) nor screen mirroring (7), in `_airplay._tcp` or else in `_raop._tcp`'s
    /// `ft` (a TV seen by its RAOP announcement alone has a screen still). It plays sound only.
    pub fn speaker(&self, model: &str) -> bool {
        if model.starts_with("AudioAccessory") || model.starts_with("AirPort") {
            return true;
        }
        let f = self
            .ap2
            .as_ref()
            .or(self.raop.as_ref())
            .map_or(0, |a| a.features);
        ![F_VIDEO_V1, F_PHOTO, F_SCREEN, F_VIDEO_V2]
            .iter()
            .any(|b| bit(f, *b))
    }

    /// The feature bits of its AirPlay 2 announcement.
    pub fn features(&self) -> u64 {
        self.ap2.as_ref().map_or(0, |a| a.features)
    }

    /// Those of both announcements: a projector says some only in `_raop._tcp`'s `ft` (27, its raw pairing).
    pub fn all_features(&self) -> u64 {
        self.ap2.as_ref().map_or(0, |a| a.features) | self.raop.as_ref().map_or(0, |a| a.features)
    }

    /// It mirrors (and plays) only the old way, keyed by FairPlay: no links or photos then (they need HomeKit).
    /// Where its RAOP announcement says what it takes, FairPlay is among it (`et` 3: an AirPort's 0,1 is not), and no
    /// password guards it (the old way's password is not done yet: such a device keeps RAOP for its sound).
    pub fn old_way(&self) -> bool {
        old_way(self.all_features())
            && self
                .raop
                .as_ref()
                .is_none_or(|r| r.et.contains(&3) && !r.password)
            && self.ap2.as_ref().is_none_or(|a| !a.password)
    }

    pub fn merge(&mut self, other: &Info) {
        if other.ap2.is_some() {
            self.ap2 = other.ap2.clone();
        }
        if other.raop.is_some() {
            self.raop = other.raop.clone();
        }
    }
}

/// What a device that mirrors only the old way, but not the way Luch does it (no FairPlay SAP, a password), is told.
pub const FAIRPLAY_WORDS: &str =
    "it mirrors only the old way (no HomeKit pairing), and Luch mirrors that way only \
to a device that announces FairPlay SAP and asks for no password: its sound can still play here";

/// What an AirPlay 1 speaker (no AirPlay 2 at all) is told.
pub const AIRPLAY1_WORDS: &str = "it is an AirPlay 1 speaker: it plays sound only";
/// What an AirPlay 2 device without screen mirroring is told.
pub const NO_MIRRORING_WORDS: &str = "it takes no screen mirroring, only sound";

/// Whether it has feature `b`.
pub fn has(f: u64, b: u32) -> bool {
    bit(f, b)
}

/// "airplay:<its MAC-like id, lowercase, no colons>".
pub fn id_of(device_id: &str) -> Option<String> {
    let hex: String = device_id
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect::<String>()
        .to_ascii_lowercase();
    (hex.len() == 12).then(|| format!("airplay:{hex}"))
}

/// The id of a device known by its address only (an `_airplay._tcp` announcement without `deviceid`).
pub const AT: &str = "airplay:at-";

/// The address of a device known by it only.
pub fn at(id: &str) -> Option<IpAddr> {
    id.strip_prefix(AT)?.parse().ok()
}

/// A device from its `_airplay._tcp` announcement: instance name, address, port and TXT.
pub fn from_airplay(
    name: &str,
    address: &str,
    port: u16,
    txt: &HashMap<String, String>,
) -> Option<crate::tvs::Device> {
    // Some AirPlay 1 receivers (an app on an Android TV or a projector) announce no `deviceid`: such a device goes by
    // its address until its `_raop._tcp` announcement, named by its MAC, says who it is (tvs/mdns.rs `devices`).
    let id = match txt.get("deviceid") {
        Some(d) => id_of(d)?,
        None => format!("{AT}{}", address.parse::<IpAddr>().ok()?),
    };
    let a = Announce {
        port,
        features: features(txt.get("features").map(String::as_str).unwrap_or("0")),
        flags: hex_u64(txt.get("flags").map(String::as_str).unwrap_or("0")),
        password: txt.get("pw").is_some_and(|p| p == "true" || p == "1"),
        et: Vec::new(),
        home_only: txt.get("acl").is_some_and(|a| a.trim() == "1"),
    };
    let info = Info {
        ap2: Some(a),
        raop: None,
    };
    device(
        id,
        name,
        txt.get("model").cloned().unwrap_or_default(),
        address,
        info,
    )
}

/// A device from its `_raop._tcp` announcement, named "<MAC>@<name>".
pub fn from_raop(
    instance: &str,
    address: &str,
    port: u16,
    txt: &HashMap<String, String>,
) -> Option<crate::tvs::Device> {
    let (mac, name) = instance.split_once('@')?;
    let id = id_of(mac)?;
    let a = Announce {
        port,
        features: features(txt.get("ft").map(String::as_str).unwrap_or("0")),
        flags: hex_u64(txt.get("sf").map(String::as_str).unwrap_or("0")),
        password: txt.get("pw").is_some_and(|p| p == "true" || p == "1"),
        et: txt
            .get("et")
            .map(|e| e.split(',').filter_map(|x| x.trim().parse().ok()).collect())
            .unwrap_or_default(),
        home_only: false,
    };
    let info = Info {
        ap2: None,
        raop: Some(a),
    };
    device(
        id,
        name,
        txt.get("am").cloned().unwrap_or_default(),
        address,
        info,
    )
}

fn device(
    id: String,
    name: &str,
    model: String,
    address: &str,
    info: Info,
) -> Option<crate::tvs::Device> {
    let address: IpAddr = address.parse().ok()?;
    let port = info.ap2.as_ref().or(info.raop.as_ref())?.port;
    Some(crate::tvs::Device {
        id,
        kind: crate::tvs::Kind::AirPlay,
        name: name.to_string(),
        model,
        address,
        port,
        // Our address on its network: tvs::mdns fills it in.
        local: None,
        control: crate::tvs::Control::AirPlay(info),
    })
}

/// AirPlay TVs that showed a code in this run: a later try goes straight to its code (`target`), no transient pairing
/// first, which such a TV refuses anyway and may count as a wrong code (LUCH-6K; luchd's `airplay_pin`).
static SHOWED_CODE: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// TV `id` showed a code (true), or asks for its password now (false): what its next try asks for first.
pub fn showed_code(id: &str, yes: bool) {
    let mut l = SHOWED_CODE.lock().unwrap_or_else(|e| e.into_inner());
    l.retain(|x| x != id);
    if yes {
        l.push(id.to_string());
    }
}

fn shows_codes(id: &str) -> bool {
    SHOWED_CODE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .any(|x| x == id)
}

/// The session's target for a device found: who we are to it comes from this computer's id and name; a TV that showed
/// a code is asked for one straight away (`showed_code`).
pub fn target(
    d: &crate::tvs::Device,
    info: &Info,
    sender_id: &str,
    host: &str,
) -> Option<session::Target> {
    let (proto, port, a) = info.way()?;
    Some(session::Target {
        name: d.name.clone(),
        addr: std::net::SocketAddr::new(d.address, port),
        local: crate::tvs::local_of(d),
        proto,
        // Only AirPlay 2's pairing asks for a code this way; the old ways keep their own flags.
        flags: a.flags
            | if proto == Proto::AirPlay2 && shows_codes(&d.id) {
                session::SF_PIN
            } else {
                0
            },
        features: if proto == Proto::FairPlay {
            info.all_features()
        } else {
            info.features()
        },
        home_only: info.ap2.as_ref().is_some_and(|a| a.home_only),
        password: a.password,
        auth_setup: proto == Proto::Raop && a.et.contains(&4) && d.model.starts_with("AirPort"),
        our_id: mac_like(sender_id),
        our_name: host.to_string(),
    })
}

/// A MAC-like id from this computer's sender id (the first six bytes of its SHA-256, a locally administered unicast
/// address): stable, and nothing of the hardware.
pub fn mac_like(sender_id: &str) -> String {
    let h = ring::digest::digest(&ring::digest::SHA256, sender_id.as_bytes());
    let mut b: [u8; 6] = h.as_ref()[..6].try_into().unwrap();
    b[0] = (b[0] | 0x02) & 0xfe;
    b.iter()
        .map(|x| format!("{x:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

// ---------- what is kept: pairings and passwords ----------

/// `%APPDATA%\\Luch\\airplay.json`: per device id, a kept pairing (AirPlay 2) or a password (AirPlay 1), with its name
/// and when. Readable by its owner only.
const FILE: &str = "airplay.json";

fn load(dir: &std::path::Path) -> serde_json::Map<String, Value> {
    std::fs::read_to_string(dir.join(FILE))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

fn store(dir: &std::path::Path, all: &serde_json::Map<String, Value>) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{FILE}.tmp"));
    {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create(true).truncate(true);
        // %APPDATA% is the user's own; elsewhere (the tests) the file is made readable by its owner only.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(&tmp)?;
        f.write_all(serde_json::to_string_pretty(all)?.as_bytes())?;
    }
    std::fs::rename(tmp, dir.join(FILE))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn save_pairing(
    dir: &std::path::Path,
    id: &str,
    name: &str,
    p: &Pairing,
) -> std::io::Result<()> {
    let mut all = load(dir);
    all.insert(
        id.to_string(),
        json!({"name": name, "paired": now(), "our_id": p.our_id, "our_seed": hex(&p.our_seed),
               "their_id": hex(&p.their_id), "their_key": hex(&p.their_key)}),
    );
    store(dir, &all)
}

pub fn save_password(
    dir: &std::path::Path,
    id: &str,
    name: &str,
    password: &str,
) -> std::io::Result<()> {
    let mut all = load(dir);
    all.insert(
        id.to_string(),
        json!({"name": name, "paired": now(), "password": password}),
    );
    store(dir, &all)
}

/// What lets this computer into device `id`, as kept.
pub fn auth(dir: &std::path::Path, id: &str) -> session::Auth {
    let all = load(dir);
    let Some(v) = all.get(id) else {
        return session::Auth::None;
    };
    if let Some(pw) = v["password"].as_str() {
        return session::Auth::Password(pw.to_string());
    }
    let b = |k: &str| v[k].as_str().and_then(unhex);
    match (
        v["our_id"].as_str(),
        b("our_seed"),
        b("their_id"),
        b("their_key"),
    ) {
        (Some(our_id), Some(seed), Some(their_id), Some(key))
            if seed.len() == 32 && key.len() == 32 =>
        {
            session::Auth::Paired(Pairing {
                our_id: our_id.to_string(),
                our_seed: seed.try_into().unwrap(),
                their_id,
                their_key: key.try_into().unwrap(),
            })
        }
        _ => session::Auth::None,
    }
}

pub fn forget(dir: &std::path::Path, id: &str) -> std::io::Result<bool> {
    let mut all = load(dir);
    let had = all.remove(id).is_some();
    if had {
        store(dir, &all)?;
    }
    Ok(had)
}

/// For `Paired`: each kept device as {id, name, fp, paired}; `fp` the SHA-256 of its key (a password: of nothing).
pub fn paired(dir: &std::path::Path) -> Vec<Value> {
    load(dir)
        .into_iter()
        .map(|(id, v)| {
            let key = v["their_key"].as_str().and_then(unhex).unwrap_or_default();
            let fp = hex(ring::digest::digest(&ring::digest::SHA256, &key).as_ref());
            json!({"id": id, "name": v["name"], "fp": fp, "paired": v["paired"],
                   "how": if v["password"].is_string() { "password" } else { "pairing" }})
        })
        .collect()
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    /// The code an AirPlay TV shows is as long as the TV makes it: 4 digits on an LG (GlitchTip 196) or an Apple TV,
    /// 6 or 8 on others; spaces and dashes typed between them go; letters, fewer than 4 or more than 8 do not.
    #[test]
    fn an_airplay_code_is_four_to_eight_digits() {
        assert_eq!(clean_code("1234").unwrap(), "1234");
        assert_eq!(clean_code(" 12 34\n").unwrap(), "1234");
        assert_eq!(clean_code("123-456").unwrap(), "123456");
        assert_eq!(clean_code("1234 5678").unwrap(), "12345678");
        for bad in ["", " ", "123", "123456789", "12a4", "12.34"] {
            let e = clean_code(bad).unwrap_err();
            assert!(!e.chars().any(|c| c.is_ascii_digit()), "{bad:?}: {e}");
        }
    }

    /// The hint says 4 digits where the TV is known to show 4, and nothing else.
    #[test]
    fn the_code_hint_is_four_digits_on_tvs_known_to_show_four() {
        assert_eq!(code_hint("AppleTV11,1", "Apple Inc.", false), Some(4));
        assert_eq!(code_hint("OLED55C1", "", true), Some(4));
        assert_eq!(code_hint("", "LG Electronics", false), Some(4));
        assert_eq!(code_hint("", "Roku", false), Some(4));
        assert_eq!(code_hint("Mac16,10", "Apple Inc.", false), None);
        assert_eq!(code_hint("", "Lgx", false), None);
        assert_eq!(code_hint("", "", false), None);
    }

    fn txt(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    /// A Mac's announcements as `dns-sd -L` shows them (macOS 26, "AirPlay Receiver" on).
    #[test]
    fn a_mac_is_one_airplay_2_device_from_its_two_announcements() {
        let ap = txt(&[
            ("act", "2"),
            ("acl", "0"),
            ("deviceid", "A2:8C:C9:00:40:60"),
            ("features", "0x4A7FCFD5,0x38174FDE"),
            ("flags", "0x204"),
            ("model", "Mac17,9"),
            ("protovers", "1.1"),
            ("srcvers", "980.77.5"),
        ]);
        let raop = txt(&[
            ("cn", "0,1,2,3"),
            ("et", "0,3,5"),
            ("ft", "0x4A7FCFD5,0x38174FDE"),
            ("sf", "0x204"),
            ("am", "Mac17,9"),
            ("tp", "UDP"),
        ]);
        let a = from_airplay("Office Mac", "192.0.2.7", 7000, &ap).unwrap();
        let r = from_raop("A28CC9004060@Office Mac", "192.0.2.7", 7000, &raop).unwrap();
        assert_eq!(a.id, "airplay:a28cc9004060");
        assert_eq!(r.id, a.id);
        assert_eq!(
            (a.name.as_str(), a.model.as_str()),
            ("Office Mac", "Mac17,9")
        );
        let (crate::tvs::Control::AirPlay(mut info), crate::tvs::Control::AirPlay(ri)) =
            (a.control, r.control)
        else {
            panic!("not AirPlay");
        };
        info.merge(&ri);
        assert!(info.ap2.is_some() && info.raop.is_some());
        let (proto, port, ann) = info.way().unwrap();
        assert_eq!((proto, port), (Proto::AirPlay2, 7000));
        assert_eq!(ann.flags, 0x204);
        assert_eq!(features("0x4A7FCFD5,0x38174FDE"), 0x38174FDE_4A7FCFD5);
    }

    #[test]
    fn an_airplay_1_speaker_plays_by_raop_and_a_fairplay_only_one_not_at_all() {
        let old = txt(&[
            ("et", "0,1"),
            ("am", "AirPort10,115"),
            ("pw", "true"),
            ("ft", "0x5A7FFFF7"),
        ]);
        let d = from_raop("0011223344AA@Kitchen", "192.0.2.9", 5000, &old).unwrap();
        let crate::tvs::Control::AirPlay(info) = &d.control else {
            panic!()
        };
        let (proto, port, a) = info.way().unwrap();
        assert_eq!((proto, port, a.password), (Proto::Raop, 5000, true));
        let fp = txt(&[("et", "3,5")]);
        let d = from_raop("0011223344AB@Locked", "192.0.2.10", 5000, &fp).unwrap();
        let crate::tvs::Control::AirPlay(info) = &d.control else {
            panic!()
        };
        assert!(info.way().is_none());
        assert!(from_raop("no-at-sign", "192.0.2.10", 5000, &fp).is_none());
    }

    /// A projector with a third-party AirPlay 1 receiver beside its Luch receiver, as `dns-sd -L` shows it (the
    /// address, MAC and key changed): `_airplay._tcp` without a `deviceid`, `_raop._tcp` named "<MAC>@name" on
    /// another port, FairPlay-only mirroring, plain RAOP sound (luchd cdb3e5f3).
    fn projector() -> (HashMap<String, String>, HashMap<String, String>) {
        let ap = txt(&[
            ("model", "AppleTV3,2"),
            ("srcvers", "220.68"),
            ("features", "0x527FFFF7,0x1E"),
            ("flags", "0x4"),
            ("vv", "2"),
        ]);
        let raop = txt(&[
            ("vv", "2"),
            ("ss", "16"),
            ("ch", "2"),
            ("pw", "false"),
            ("cn", "0,1,2,3"),
            ("am", "AppleTV3,2"),
            ("ft", "0x5A7FFFF7,0x1E"),
            ("et", "0,3,5"),
            ("sf", "0x4"),
            ("tp", "TCP,UDP"),
            ("sr", "44100"),
        ]);
        (ap, raop)
    }

    const PROJECTOR_RAOP: &str = "02:00:00:5E:10:22@Projector";

    #[test]
    fn a_projectors_airplay_announcement_without_deviceid_joins_its_raop_one() {
        use crate::tvs::{Control, Entry};
        let (ap, raop) = projector();
        let a = from_airplay("Projector", "192.0.2.82", 7000, &ap)
            .expect("an _airplay._tcp announcement without deviceid is still a device");
        assert_eq!(a.id, "airplay:at-192.0.2.82");
        let service = |kind: &str, instance: &str, port: u16, txt: &HashMap<String, String>| {
            crate::mdns::Service {
                instance: instance.into(),
                kind: kind.into(),
                port,
                txt: txt.clone(),
                address: "192.0.2.82".parse().unwrap(),
                addresses: vec![("192.0.2.82".parse().unwrap(), String::new())],
            }
        };
        let (sa, sr) = (
            service(AIRPLAY_TYPE, "Projector", 7000, &ap),
            service(RAOP_TYPE, PROJECTOR_RAOP, 7001, &raop),
        );
        // Either may come first: one device, named by its MAC, both announcements in it.
        for order in [[sa.clone(), sr.clone()], [sr.clone(), sa.clone()]] {
            let all = crate::tvs::mdns::devices(&order, |_| None);
            assert_eq!(all.len(), 1, "{all:?}");
            let d = &all[0];
            assert_eq!(
                (d.id.as_str(), d.name.as_str()),
                ("airplay:0200005e1022", "Projector")
            );
            let Control::AirPlay(info) = &d.control else {
                panic!("not AirPlay")
            };
            assert!(info.ap2.is_some() && info.raop.is_some());
            // Its screen and sound go the old way (FairPlay) to the RTSP of its `_raop._tcp` port (7000 is AirPlay
            // 1's web server); its photos are mirrored as stills, links go to 7000's `/play`.
            assert_eq!(
                info.way().map(|w| (w.0, w.1)),
                Some((Proto::FairPlay, 7001))
            );
            assert_eq!(d.port, 7001);
            assert_eq!(info.can(), ["mirror", "photo", "media", "audio", "volume"]);
            assert_eq!(info.no_screen(), None);
            assert!(Entry::from(d).screen, "a projector, not a speaker");
        }
    }

    /// A TV heard by its RAOP announcement alone keeps its screen (luchd 3e72fbc9).
    #[test]
    fn a_tv_heard_by_raop_alone_still_has_a_screen() {
        let (_, raop) = projector();
        let d = from_raop(PROJECTOR_RAOP, "192.0.2.82", 7001, &raop).unwrap();
        let crate::tvs::Control::AirPlay(info) = &d.control else {
            panic!()
        };
        assert!(!info.speaker(&d.model));
        assert_eq!(info.no_screen(), None);
        // An AirPort Express says nothing of video: a speaker.
        let old = txt(&[("et", "0,1"), ("am", "AirPort10,115")]);
        let d = from_raop("0011223344AA@Kitchen", "192.0.2.9", 5000, &old).unwrap();
        let crate::tvs::Control::AirPlay(info) = &d.control else {
            panic!()
        };
        assert!(info.speaker(""));
    }

    /// A projector with a third-party AirPlay 1 receiver beside its Luch receiver, as `dns-sd -L` shows it (the
    /// address, MAC and key changed): `_airplay._tcp` without a `deviceid`, `_raop._tcp` named "<MAC with colons>@name"
    /// on another port, mirroring only the old way (FairPlay SAP).
    #[test]
    fn a_projectors_airplay_receiver_mirrors_and_plays_the_old_way_on_its_raop_port() {
        let (_, raop) = projector();
        let d = from_raop(PROJECTOR_RAOP, "192.0.2.82", 7001, &raop).unwrap();
        assert_eq!(d.id, "airplay:0200005e1022");
        assert_eq!((d.name.as_str(), d.port), ("Projector", 7001));
        let crate::tvs::Control::AirPlay(info) = &d.control else {
            panic!("not AirPlay")
        };
        let (proto, port, a) = info.way().unwrap();
        assert_eq!((proto, port, a.password), (Proto::FairPlay, 7001, false));
        assert_eq!(info.can(), ["mirror", "photo", "audio", "volume"]);
        assert_eq!(info.no_screen(), None);
        // A password, or no FairPlay in its `et`: not the old way Luch does; its sound by RAOP.
        let mut locked = raop.clone();
        locked.insert("pw".into(), "true".into());
        let d = from_raop(PROJECTOR_RAOP, "192.0.2.82", 7001, &locked).unwrap();
        let crate::tvs::Control::AirPlay(info) = &d.control else {
            panic!("not AirPlay")
        };
        assert!(!info.old_way());
        assert_eq!(info.no_screen().as_deref(), Some(FAIRPLAY_WORDS));
    }

    #[test]
    fn pairings_and_passwords_are_kept_for_the_owner_only() {
        let dir = std::env::temp_dir().join(format!("luch-airplay-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = Pairing {
            our_id: "ID".into(),
            our_seed: [1; 32],
            their_id: b"AA:BB".to_vec(),
            their_key: [2; 32],
        };
        save_pairing(&dir, "airplay:aa", "TV", &p).unwrap();
        save_password(&dir, "airplay:bb", "Old speaker", "pw").unwrap();
        assert!(matches!(auth(&dir, "airplay:aa"), session::Auth::Paired(q) if q == p));
        assert!(matches!(auth(&dir, "airplay:bb"), session::Auth::Password(s) if s == "pw"));
        assert!(matches!(auth(&dir, "airplay:cc"), session::Auth::None));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join(FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(paired(&dir).len(), 2);
        assert!(forget(&dir, "airplay:aa").unwrap());
        assert!(!forget(&dir, "airplay:aa").unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn our_id_is_a_local_mac_like_one() {
        let m = mac_like("8c3f1a2b-0000-4000-8000-000000000000");
        assert_eq!(m.len(), 17);
        let first = u8::from_str_radix(&m[..2], 16).unwrap();
        assert_eq!(first & 0x03, 0x02);
        assert_eq!(m, mac_like("8c3f1a2b-0000-4000-8000-000000000000"));
    }
}
