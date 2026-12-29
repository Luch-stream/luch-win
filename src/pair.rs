//! Pairing with receivers (PROTOCOL.md 3a), as luchd's pair.rs does it, blocking: this PC's own certificate, the
//! receivers' certificates pinned once paired, TLS that trusts a receiver by its pinned fingerprint rather than a CA,
//! and the sender's half of the code check. Once paired, the TV lets this PC in with nothing on its screen; media
//! is sealed (section 4).

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ring::digest;
use ring::rand::SecureRandom;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{DigitallySignedStruct, DistinguishedName, SignatureScheme};
use serde_json::{json, Value};

pub const DIGITS: usize = 6;
const NONCE: usize = 16;
const LABEL: &[u8] = b"luch-pair-1";
const SENDER: u8 = b'S';
const RECEIVER: u8 = b'R';

pub type Fingerprint = [u8; 32];

pub fn fingerprint(der: &[u8]) -> Fingerprint {
    let mut fp = [0u8; 32];
    fp.copy_from_slice(digest::digest(&digest::SHA256, der).as_ref());
    fp
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Where this PC keeps its identity and pins: %APPDATA%\Luch on Windows, ~/.config/luch elsewhere (tests).
pub fn config_dir() -> io::Result<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or_else(|| io::Error::other("no APPDATA"))?;
    let dir = base.join(if cfg!(windows) { "Luch" } else { "luch" });
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

// ---------- this PC's identity ----------

/// The certificate this PC shows every receiver: made once and kept. Its fingerprint is what a receiver pins.
pub struct Identity {
    cert: CertificateDer<'static>,
    key_pem: String,
    pub fp: Fingerprint,
}

impl Identity {
    pub fn load(dir: &Path) -> io::Result<Self> {
        Self::load_as(dir, "sender", "Luch sender", Vec::new())
    }

    /// This PC as a receiver (receiver/): a certificate of its own, so a sender that paired with the PC as a TV pins
    /// a key the PC never shows as a sender. Senders do not check the name; `luch-receiver` is what they ask for.
    pub fn load_receiver(dir: &Path) -> io::Result<Self> {
        Self::load_as(
            dir,
            "receiver",
            "Luch receiver",
            vec!["luch-receiver".to_string()],
        )
    }

    fn load_as(dir: &Path, role: &str, cn: &str, names: Vec<String>) -> io::Result<Self> {
        let (cert_path, key_path) = (
            dir.join(format!("{role}-cert.pem")),
            dir.join(format!("{role}-key.pem")),
        );
        if !cert_path.exists() || !key_path.exists() {
            let key = rcgen::KeyPair::generate().map_err(io::Error::other)?;
            let mut params = rcgen::CertificateParams::new(names).map_err(io::Error::other)?;
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, cn);
            // Pinned, never checked for dates; far ahead so that no TLS library minds.
            params.not_after = rcgen::date_time_ymd(2055, 1, 1);
            let cert = params.self_signed(&key).map_err(io::Error::other)?;
            let _ = std::fs::remove_file(&key_path);
            write_private(&key_path, key.serialize_pem().as_bytes())?;
            std::fs::write(&cert_path, cert.pem())?;
        }
        let cert = CertificateDer::from_pem_file(&cert_path).map_err(io::Error::other)?;
        Ok(Identity {
            fp: fingerprint(&cert),
            key_pem: std::fs::read_to_string(key_path)?,
            cert,
        })
    }

    /// TLS to a receiver: this identity as the client certificate, the receiver's certificate taken only if it is
    /// `expected` (when there is one); its fingerprint is in the verifier afterwards.
    pub fn config(
        &self,
        expected: Option<Fingerprint>,
    ) -> io::Result<(Arc<rustls::ClientConfig>, Arc<Pin>)> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let pin = Arc::new(Pin {
            expected,
            seen: Mutex::new(None),
            provider: provider.clone(),
        });
        let key =
            PrivateKeyDer::from_pem_slice(self.key_pem.as_bytes()).map_err(io::Error::other)?;
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .dangerous()
            .with_custom_certificate_verifier(pin.clone())
            .with_client_auth_cert(vec![self.cert.clone()], key)
            .map_err(io::Error::other)?;
        Ok((Arc::new(config), pin))
    }
}

impl Identity {
    /// TLS for senders coming to this PC as a receiver: this identity as the server certificate, and every sender
    /// asked for its own (PROTOCOL.md 3a), taken whatever it is: who it is decides the pairing, not a CA.
    pub fn server_config(&self) -> io::Result<Arc<rustls::ServerConfig>> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let key =
            PrivateKeyDer::from_pem_slice(self.key_pem.as_bytes()).map_err(io::Error::other)?;
        let config = rustls::ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_client_cert_verifier(Arc::new(AnySender(provider)))
            .with_single_cert(vec![self.cert.clone()], key)
            .map_err(io::Error::other)?;
        Ok(Arc::new(config))
    }
}

/// A sender's certificate is whatever it made for itself; the handshake still proves it holds the key, and its
/// fingerprint is what the receiver pairs with.
#[derive(Debug)]
struct AnySender(Arc<CryptoProvider>);

impl ClientCertVerifier for AnySender {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// The private key: only its owner may read it. On Windows %APPDATA% is the user's own already.
pub(crate) fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)?.write_all(data)
}

/// A receiver's certificate is trusted for being the paired one, not for a CA's signature (there is none on a LAN).
/// The handshake signature is still checked: the receiver must hold that certificate's key.
#[derive(Debug)]
pub struct Pin {
    expected: Option<Fingerprint>,
    pub seen: Mutex<Option<Fingerprint>>,
    provider: Arc<CryptoProvider>,
}

pub const PIN_MISMATCH: &str = "not the certificate this receiver was paired with";

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = fingerprint(end_entity);
        *self.seen.lock().unwrap() = Some(fp);
        match self.expected {
            Some(e) if e != fp => Err(rustls::Error::General(PIN_MISMATCH.into())),
            _ => Ok(ServerCertVerified::assertion()),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

// ---------- receivers this PC paired with ----------

/// paired.json: receiver id -> {"fp", "name", "paired" (unix time)}.
pub fn pinned(dir: &Path) -> HashMap<String, Value> {
    std::fs::read(dir.join("paired.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

pub fn pinned_fp(dir: &Path, id: &str) -> Option<Fingerprint> {
    unhex(pinned(dir).get(id)?["fp"].as_str()?)?.try_into().ok()
}

pub fn pin(dir: &Path, id: &str, fp: &Fingerprint, name: &str) -> io::Result<()> {
    let mut all = pinned(dir);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    all.insert(
        id.to_string(),
        json!({"fp": hex(fp), "name": name, "paired": now}),
    );
    std::fs::write(dir.join("paired.json"), serde_json::to_vec_pretty(&all)?)
}

pub fn forget(dir: &Path, id: &str) -> io::Result<bool> {
    let mut all = pinned(dir);
    let was = all.remove(id).is_some();
    std::fs::write(dir.join("paired.json"), serde_json::to_vec_pretty(&all)?)?;
    // What this PC answers when that TV asks for the screen goes with the pairing (PROTOCOL.md 4n).
    let _ = crate::ask::forget(dir, id);
    Ok(was)
}

// ---------- senders paired with this PC as a receiver ----------

/// At most this many senders are paired; the least recently used one goes (PROTOCOL.md 3a).
pub const MAX_SENDERS: usize = 20;

/// senders.json: sender certificate fingerprint (hex) -> {"id", "name", "paired", "used"} (unix times).
pub fn senders(dir: &Path) -> HashMap<String, Value> {
    std::fs::read(dir.join("senders.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Whether the sender with this certificate is paired; its last use is noted.
pub fn sender_paired(dir: &Path, fp: &Fingerprint) -> bool {
    let mut all = senders(dir);
    let Some(s) = all.get_mut(&hex(fp)) else {
        return false;
    };
    s["used"] = json!(unix_now());
    let _ = std::fs::write(
        dir.join("senders.json"),
        serde_json::to_vec_pretty(&all).unwrap_or_default(),
    );
    true
}

/// The certificate pinned for the sender `id` (one at most: `pin_sender` replaces it).
pub fn sender_fp(dir: &Path, id: &str) -> Option<Fingerprint> {
    let all = senders(dir);
    let (fp, _) = all.iter().find(|(_, v)| v["id"].as_str() == Some(id))?;
    unhex(fp)?.try_into().ok()
}

/// Pins a sender after the code check. The same `id` with a new key replaces its old key; past MAX_SENDERS the least
/// recently used goes.
pub fn pin_sender(dir: &Path, fp: &Fingerprint, id: &str, name: &str) -> io::Result<()> {
    let mut all = senders(dir);
    all.retain(|_, v| v["id"].as_str() != Some(id));
    let now = unix_now();
    all.insert(
        hex(fp),
        json!({"id": id, "name": name, "paired": now, "used": now}),
    );
    while all.len() > MAX_SENDERS {
        let oldest = all
            .iter()
            .min_by_key(|(_, v)| v["used"].as_u64().unwrap_or(0))
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => all.remove(&k),
            None => break,
        };
    }
    std::fs::write(dir.join("senders.json"), serde_json::to_vec_pretty(&all)?)
}

/// Forgets every sender paired with this PC as a receiver: each asks for a code again.
pub fn forget_senders(dir: &Path) -> io::Result<()> {
    match std::fs::remove_file(dir.join("senders.json")) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// ---------- the code check ----------

/// SHA-256 of "luch-pair-1" | role | round | digit (ASCII) | nonce (16) | sender fp (32) | receiver fp (32): the same
/// bytes as the receiver's Pairing.hash.
fn commitment(
    role: u8,
    round: usize,
    digit: u8,
    nonce: &[u8],
    sender: &Fingerprint,
    receiver: &Fingerprint,
) -> [u8; 32] {
    let mut d = digest::Context::new(&digest::SHA256);
    d.update(LABEL);
    d.update(&[role, round as u8, digit]);
    d.update(nonce);
    d.update(sender);
    d.update(receiver);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.finish().as_ref());
    out
}

/// The code as typed: six digits; spaces and dashes are let through ("123 456").
pub fn clean_code(typed: &str) -> Result<Vec<u8>, String> {
    let digits: Vec<u8> = typed
        .trim()
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'-'))
        .collect();
    if digits.len() != DIGITS || !digits.iter().all(u8::is_ascii_digit) {
        return Err(format!("the code is {DIGITS} digits, as shown on the TV"));
    }
    Ok(digits)
}

/// Why pairing did not end with both sides pinned.
#[derive(Debug, PartialEq)]
pub enum Failed {
    /// The receiver said no: `pair_refused` with its reason and wait.
    Refused(String, u64),
    /// The receiver's opening did not match: a wrong digit on its side, or someone in between.
    BadReceiver,
    /// This PC as the receiver: the sender's opening did not match (a wrong code typed there, or someone in between).
    BadSender,
    /// Nobody typed the code here.
    NoCode,
    Io(String),
}

/// One line each way: the control channel during pairing.
pub trait Lines {
    fn send(&mut self, v: &Value) -> io::Result<()>;
    fn next(&mut self) -> io::Result<Option<Value>>;
}

/// The sender's half of the code check: one round per digit, the sender committing and opening first (PROTOCOL.md
/// 3a). Ends after the receiver's `paired`.
pub fn code_check(
    ch: &mut dyn Lines,
    code: &[u8],
    me: &Fingerprint,
    receiver: &Fingerprint,
) -> Result<(), Failed> {
    let rng = ring::rand::SystemRandom::new();
    let io = |e: io::Error| Failed::Io(e.to_string());
    for (round, &digit) in code.iter().enumerate() {
        let mut nonce = [0u8; NONCE];
        rng.fill(&mut nonce)
            .map_err(|_| Failed::Io("no randomness".into()))?;
        let c = commitment(SENDER, round, digit, &nonce, me, receiver);
        ch.send(&json!({"t": "pair_commit", "round": round, "c": hex(&c)}))
            .map_err(io)?;
        let theirs = expect(ch, "pair_commit", round)?;
        ch.send(&json!({"t": "pair_open", "round": round, "n": hex(&nonce)}))
            .map_err(io)?;
        let open = expect(ch, "pair_open", round)?;
        let (Some(tc), Some(tn)) = (
            theirs["c"].as_str().and_then(unhex),
            open["n"].as_str().and_then(unhex),
        ) else {
            return Err(Failed::BadReceiver);
        };
        if tn.len() != NONCE || commitment(RECEIVER, round, digit, &tn, me, receiver)[..] != tc[..]
        {
            return Err(Failed::BadReceiver);
        }
    }
    expect(ch, "paired", 0).map(|_| ())
}

/// A fresh code for this PC to show while a sender pairs with it.
pub fn new_code() -> Vec<u8> {
    let rng = ring::rand::SystemRandom::new();
    let mut out = Vec::with_capacity(DIGITS);
    while out.len() < DIGITS {
        let mut b = [0u8; 1];
        if rng.fill(&mut b).is_err() {
            continue;
        }
        // 250 = 25 * 10: anything above it would make low digits likelier.
        if b[0] < 250 {
            out.push(b'0' + b[0] % 10);
        }
    }
    out
}

/// The receiver's half of the code check, as the TV runs it: each round the sender commits, the receiver commits,
/// the sender opens and the receiver checks it before it opens its own. `Err(Failed::BadSender)`: a wrong code (the
/// caller answers `wrong_code`). The caller sends `paired` itself, once it has pinned the sender.
pub fn receiver_check(
    ch: &mut dyn Lines,
    code: &[u8],
    sender: &Fingerprint,
    me: &Fingerprint,
) -> Result<(), Failed> {
    let rng = ring::rand::SystemRandom::new();
    let io = |e: io::Error| Failed::Io(e.to_string());
    for (round, &digit) in code.iter().enumerate() {
        let theirs = expect(ch, "pair_commit", round)?;
        let mut nonce = [0u8; NONCE];
        rng.fill(&mut nonce)
            .map_err(|_| Failed::Io("no randomness".into()))?;
        let c = commitment(RECEIVER, round, digit, &nonce, sender, me);
        ch.send(&json!({"t": "pair_commit", "round": round, "c": hex(&c)}))
            .map_err(io)?;
        let open = expect(ch, "pair_open", round)?;
        let (Some(tc), Some(tn)) = (
            theirs["c"].as_str().and_then(unhex),
            open["n"].as_str().and_then(unhex),
        ) else {
            return Err(Failed::BadSender);
        };
        if tn.len() != NONCE || commitment(SENDER, round, digit, &tn, sender, me)[..] != tc[..] {
            return Err(Failed::BadSender);
        }
        ch.send(&json!({"t": "pair_open", "round": round, "n": hex(&nonce)}))
            .map_err(io)?;
    }
    Ok(())
}

/// The next message, which must be `t` (for `round`); `pair_refused` ends it with the receiver's reason.
fn expect(ch: &mut dyn Lines, t: &str, round: usize) -> Result<Value, Failed> {
    loop {
        let v = ch
            .next()
            .map_err(|e| Failed::Io(e.to_string()))?
            .ok_or_else(|| Failed::Io("the receiver closed the connection".into()))?;
        match v["t"].as_str().unwrap_or("") {
            "ping" | "pong" => continue,
            "pair_refused" => return Err(refused(&v)),
            x if x == t && (t == "paired" || v["round"].as_u64() == Some(round as u64)) => {
                return Ok(v)
            }
            other => return Err(Failed::Io(format!("expected {t}, got {other}"))),
        }
    }
}

pub fn refused(v: &Value) -> Failed {
    Failed::Refused(
        v["reason"].as_str().unwrap_or("refused").to_string(),
        v["retry_s"].as_u64().unwrap_or(0),
    )
}

/// Nobody pressed Allow on the TV within the minute a sender waits (PROTOCOL.md 3a, an older or a plain connection).
pub const NOBODY_ALLOWED: &str = "nobody pressed Allow on the TV";
/// The TV's person said no to a cast (Deny, Back) on a plain connection.
pub const REFUSED_ON_TV: &str = "refused on the TV";
/// Another computer's show is on the TV and its person did not let this one take its place (PROTOCOL.md 4).
pub const TV_BUSY: &str = "the TV is showing something else and did not let this in";

/// Nothing listens on the TV's port: it is off, or Luch is not open on it (control.rs words a refused connection so).
pub const NOT_ANSWERING: &str = "the TV does not answer: it is off, or Luch is not open on it";

/// Whether a failure's text is what a person decided, here or at the TV, or a normal outcome of asking them: Deny,
/// Back, Cancel in the code window, no answer in time, a TV busy with another question or another show, a ban after
/// refusals. Or what the person's things are, not Luch's doing: an AirPlay device that cannot mirror a screen from
/// here, a window closed before its show started (as one closed during it ends the show quietly), a TV that does
/// not answer, a Windows session whose screen another user has. Those are told to the person and are not errors of
/// the program: never sent as error reports.
pub fn persons_answer(message: &str) -> bool {
    const ANSWERS: [&str; 36] = [
        " refused the connection",
        " was refused too often from here",
        " is already asking about another device",
        "wrong code: try again",
        "nobody answered on ",
        "the request was closed on ",
        "no code was typed",
        // An AirPlay TV's code or password window closed without one (LUCH-4A).
        crate::tvs::show::NO_CODE_ENTERED,
        crate::tvs::show::NO_PASSWORD_ENTERED,
        "digits, as shown on the TV",
        NOBODY_ALLOWED,
        REFUSED_ON_TV,
        TV_BUSY,
        crate::cast::NOBODY_OPENED,
        crate::cast::STOPPED_HERE,
        // Another paired device stopped the show (PROTOCOL.md 4o).
        crate::cast::STOPPED_ELSEWHERE,
        crate::tvs::airplay::FAIRPLAY_WORDS,
        crate::tvs::airplay::NO_MIRRORING_WORDS,
        crate::tvs::airplay::AIRPLAY1_WORDS,
        crate::tvs::airplay::session::REFUSED_WORDS,
        crate::tvs::airplay::session::HOME_ONLY_WORDS,
        "it is busy playing for another device",
        // DLNA's screen: a TV whose player will not take it, or never fetched it.
        crate::tvs::dlna::LIVE_REFUSED,
        crate::tvs::dlna::LIVE_UNFETCHED,
        crate::tvs::dlna::LIVE_FAILED,
        // A file in a format the DLNA TV does not play (LUCH-41).
        crate::tvs::dlna::FORMAT_REFUSED,
        crate::tvs::dlna::NO_SOUND_ALONE,
        crate::tvs::dlna::NOT_ON_LAN,
        "no window ",
        NOT_ANSWERING,
        crate::monitor::NOT_SHOWN,
        // A connection the TV did not take, not worded by control.rs: Windows says it in the PC's language (by its
        // code then: WSAECONNREFUSED, WSAETIMEDOUT, WSAEHOSTUNREACH, WSAENETUNREACH), Linux and macOS in English.
        "(os error 10061)",
        "(os error 10060)",
        "(os error 10065)",
        "(os error 10051)",
        "Connection refused",
    ];
    ANSWERS.iter().any(|a| message.contains(a))
}

/// A refusal in words, for the person at this PC.
pub fn explain(f: &Failed, tv: &str) -> String {
    let wait = |s: &u64| {
        if *s >= 120 {
            format!("{} min", s.div_ceil(60))
        } else {
            format!("{s} s")
        }
    };
    match f {
        Failed::Refused(r, s) => match r.as_str() {
            "denied" => format!("{tv} refused the connection"),
            "banned" => format!("{tv} was refused too often from here and ignores this PC for {}", wait(s)),
            "busy" => format!("{tv} is already asking about another device; try again in {}", wait(s)),
            "wrong_code" => format!("wrong code: try again, {tv} shows a new one"),
            "timeout" => format!("nobody answered on {tv} in time"),
            "dismissed" => format!("the request was closed on {tv}"),
            other => format!("{tv} refused: {other}"),
        },
        Failed::BadReceiver => format!(
            "{tv} failed the code check: the code was mistyped, or another device is in between; nothing was paired"
        ),
        Failed::BadSender => format!("{tv} typed a wrong code: nothing was paired"),
        Failed::NoCode => "no code was typed: nothing was paired".into(),
        Failed::Io(e) => format!("pairing with {tv} broke off: {e}"),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What the person decided is never an error report; a pairing that broke or failed its check is.
    #[test]
    fn a_persons_answer_is_not_a_failure() {
        for reason in [
            "denied",
            "banned",
            "busy",
            "wrong_code",
            "timeout",
            "dismissed",
        ] {
            let said = explain(&Failed::Refused(reason.into(), 30), "Living Room");
            assert!(
                persons_answer(&format!("control channel: {said}")),
                "{said}"
            );
        }
        assert!(persons_answer(&explain(&Failed::NoCode, "TV")));
        assert!(persons_answer(&clean_code("12345").unwrap_err()));
        for s in [NOBODY_ALLOWED, REFUSED_ON_TV, TV_BUSY] {
            assert!(persons_answer(&format!("cast: {s}")));
        }
        for broken in [
            explain(&Failed::BadReceiver, "TV"),
            explain(&Failed::Io("reset".into()), "TV"),
            explain(&Failed::Refused("strange".into(), 0), "TV"),
            "no answer from the receiver".into(),
            "encoder: no hardware encoder".into(),
        ] {
            assert!(!persons_answer(&broken), "{broken}");
        }
    }

    /// Outcomes that are not failures of the program, as GlitchTip got them: told to the person, never reported.
    #[test]
    fn what_is_no_failure_of_luch_is_not_reported() {
        for said in [
            // LUCH-3G: an AirPlay device whose screen cannot be mirrored from here.
            format!("tv: Living Room: {}", crate::tvs::airplay::FAIRPLAY_WORDS),
            "tv: Living Room: it takes no screen mirroring, only sound".into(),
            "tv: Kitchen: it is an AirPlay 1 speaker: it plays sound only".into(),
            // LUCH-I: the window picked was closed before the show started.
            "session: no window 5637598".into(),
            // LUCH-G: nothing listens on the TV's port (Luch not open on it, or the TV off).
            "session: control channel: No connection could be made because the target machine actively refused it. \
             (os error 10061)"
                .into(),
            "control channel: Connection refused (os error 111)".into(),
            // LUCH-4A: the window asking for an AirPlay TV's code (or password) closed without one.
            "tv: no code was entered for Living Room".into(),
            "tv: no password was entered for Living Room".into(),
        ] {
            assert!(persons_answer(&said), "{said}");
        }
    }

    /// An AirPlay receiver set to let only its own user or home in (a Mac's AirPlay Receiver at "Current User", a
    /// TV or speaker limited to its Home), or busy playing for another device: its owner's setting, told with how to
    /// change it, not Luch's failure. Seen live from Windows to a Mac's AirPlay Receiver.
    #[test]
    fn an_airplay_receiver_that_lets_only_its_own_in_is_not_reported() {
        use crate::tvs::airplay::session::{HOME_ONLY_WORDS, REFUSED_WORDS};
        for said in [
            format!("tv: Anton's MacBook Pro: {REFUSED_WORDS}"),
            format!("tv: Living Room: {HOME_ONLY_WORDS}"),
            "tv: Living Room: it is busy playing for another device".to_string(),
        ] {
            assert!(persons_answer(&said), "{said}");
        }
    }

    /// The same bytes as the receiver's PairingTest.commitmentIsTheSameOnEveryImplementation (luch-android) and
    /// luchd's pair.rs.
    #[test]
    fn commitment_matches_the_receiver() {
        let nonce: Vec<u8> = (0..16).collect();
        let c = commitment(SENDER, 0, b'4', &nonce, &[0x11; 32], &[0x22; 32]);
        assert_eq!(
            hex(&c),
            "48826a53f4d157eb5596913e25946f39730c10aeafabc935e98c7ac732544373"
        );
    }

    #[test]
    fn codes_are_six_digits_spaces_allowed() {
        assert_eq!(clean_code("123 456").unwrap(), b"123456");
        assert_eq!(clean_code(" 123-456\n").unwrap(), b"123456");
        assert!(clean_code("12345").is_err());
        assert!(clean_code("12345a").is_err());
    }

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "luch-win-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn identity_is_made_once_and_kept() {
        let dir = temp("id");
        let a = Identity::load(&dir).unwrap();
        let b = Identity::load(&dir).unwrap();
        assert_eq!(a.fp, b.fp);
        assert!(a.config(None).is_ok());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn pins_are_kept_per_receiver_and_forgotten() {
        let dir = temp("pin");
        assert_eq!(pinned_fp(&dir, "tv"), None);
        pin(&dir, "tv", &[7; 32], "Living room TV").unwrap();
        assert_eq!(pinned_fp(&dir, "tv"), Some([7; 32]));
        assert_eq!(pinned(&dir)["tv"]["name"], "Living room TV");
        assert!(forget(&dir, "tv").unwrap());
        assert!(!forget(&dir, "tv").unwrap());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The receiver's half, as ControlServer runs it, over an in-memory pair of queues.
    struct FakeTv {
        code: Vec<u8>,
        sender: Fingerprint,
        me: Fingerprint,
        out: std::collections::VecDeque<Value>,
        round: usize,
        last_commit: Option<Vec<u8>>,
    }

    impl Lines for FakeTv {
        fn send(&mut self, v: &Value) -> io::Result<()> {
            match v["t"].as_str().unwrap() {
                "pair_commit" => {
                    self.last_commit = unhex(v["c"].as_str().unwrap());
                    let nonce = [self.round as u8 + 1; NONCE];
                    let mine = commitment(
                        RECEIVER,
                        self.round,
                        self.code[self.round],
                        &nonce,
                        &self.sender,
                        &self.me,
                    );
                    self.out.push_back(
                        json!({"t": "pair_commit", "round": self.round, "c": hex(&mine)}),
                    );
                }
                "pair_open" => {
                    let n = unhex(v["n"].as_str().unwrap()).unwrap();
                    let digit = self.code[self.round];
                    if commitment(SENDER, self.round, digit, &n, &self.sender, &self.me)[..]
                        != self.last_commit.clone().unwrap()[..]
                    {
                        self.out
                            .push_back(json!({"t": "pair_refused", "reason": "wrong_code"}));
                        return Ok(());
                    }
                    let nonce = [self.round as u8 + 1; NONCE];
                    self.out.push_back(
                        json!({"t": "pair_open", "round": self.round, "n": hex(&nonce)}),
                    );
                    self.round += 1;
                    if self.round == DIGITS {
                        self.out.push_back(json!({"t": "paired"}));
                    }
                }
                _ => {}
            }
            Ok(())
        }
        fn next(&mut self) -> io::Result<Option<Value>> {
            Ok(self.out.pop_front())
        }
    }

    fn tv(code: &[u8]) -> FakeTv {
        FakeTv {
            code: code.to_vec(),
            sender: [1; 32],
            me: [2; 32],
            out: Default::default(),
            round: 0,
            last_commit: None,
        }
    }

    #[test]
    fn the_right_code_pairs() {
        let mut t = tv(b"482913");
        assert_eq!(code_check(&mut t, b"482913", &[1; 32], &[2; 32]), Ok(()));
    }

    #[test]
    fn a_wrong_code_is_refused_by_the_tv() {
        let mut t = tv(b"482913");
        let r = code_check(&mut t, b"482914", &[1; 32], &[2; 32]);
        assert_eq!(r, Err(Failed::Refused("wrong_code".into(), 0)));
    }

    #[test]
    fn someone_in_between_is_caught() {
        // The TV saw another sender certificate than this PC's: its openings do not match here.
        let mut t = tv(b"482913");
        t.sender = [9; 32];
        assert!(code_check(&mut t, b"482913", &[1; 32], &[2; 32]).is_err());
    }

    #[test]
    fn refusals_read_well() {
        let tv = "Living room TV";
        assert!(explain(&Failed::Refused("banned".into(), 3500), tv).ends_with("59 min"));
        assert!(explain(&Failed::BadReceiver, tv).contains("in between"));
    }
}
