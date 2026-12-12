//! HomeKit-style pairing, as AirPlay 2 devices ask for it (the HAP specification's pair-setup and pair-verify over
//! `/pair-setup` and `/pair-verify`), and the encrypted RTSP channel that follows.
//!
//! - **Transient** pair-setup (M1-M4 with flag 0x10 and the code 3939): the SRP key is the session's secret, nothing
//!   is kept. What iPhones do with a speaker or TV that lets anyone on the network play (pyatv
//!   `AirPlayHapTransientPairVerifyProcedure`, OwnTone `PAIR_CLIENT_HOMEKIT_TRANSIENT`).
//! - **Normal** pair-setup (M1-M6) with the code an Apple TV shows after `/pair-pin-start`, or with the device's AirPlay
//!   password: both sides exchange long-term Ed25519 keys, kept by luchd; each later session runs pair-verify (an X25519
//!   exchange signed with those keys) and needs no code (pyatv `SRPAuthHandler.step3/step4/verify1`).
//!
//! Then every RTSP message is sealed: blocks of at most 1024 bytes, each `len (2 bytes LE) | ChaCha20-Poly1305(block)
//! | tag`, the length as the AAD, a counter per direction as the nonce, the keys from HKDF-SHA512 of the secret with
//! "Control-Salt" and "Control-Write-Encryption-Key" / "Control-Read-Encryption-Key" (pyatv `HAPSession`).

use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305},
    agreement, hkdf,
    rand::{SecureRandom, SystemRandom},
    signature::{self, Ed25519KeyPair, KeyPair},
};

use super::{
    srp,
    tlv::{
        self, ENCRYPTED_DATA, ERROR, IDENTIFIER, METHOD, PROOF, PUBLIC_KEY, SALT, SIGNATURE, STATE,
    },
};

pub const USER: &str = "Pair-Setup";
pub const TRANSIENT_CODE: &[u8] = b"3939";

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

/// HKDF-SHA512 of `ikm` to 32 bytes.
pub fn derive(salt: &str, info: &str, ikm: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    hkdf::Salt::new(hkdf::HKDF_SHA512, salt.as_bytes())
        .extract(ikm)
        .expand(&[info.as_bytes()], Len(32))
        .and_then(|okm| okm.fill(&mut out))
        .expect("32 bytes of HKDF-SHA512");
    out
}

pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    SystemRandom::new().fill(&mut b).expect("system random");
    b
}

fn key(k: &[u8; 32]) -> LessSafeKey {
    LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, k).expect("a 32-byte key"))
}

/// The 12-byte nonce: four zero bytes, then 8 bytes (a counter in little endian, or a label such as "PV-Msg02").
pub fn nonce8(n: [u8; 8]) -> Nonce {
    let mut b = [0u8; 12];
    b[4..].copy_from_slice(&n);
    Nonce::assume_unique_for_key(b)
}

pub fn seal(k: &[u8; 32], n: [u8; 8], aad: &[u8], data: &[u8]) -> Vec<u8> {
    let mut buf = data.to_vec();
    let tag = key(k)
        .seal_in_place_separate_tag(nonce8(n), Aad::from(aad), &mut buf)
        .expect("sealing");
    buf.extend_from_slice(tag.as_ref());
    buf
}

pub fn open(k: &[u8; 32], n: [u8; 8], aad: &[u8], data: &[u8]) -> Result<Vec<u8>, String> {
    let mut buf = data.to_vec();
    let len = key(k)
        .open_in_place(nonce8(n), Aad::from(aad), &mut buf)
        .map_err(|_| "a message that does not open (wrong key)".to_string())?
        .len();
    buf.truncate(len);
    Ok(buf)
}

fn label(s: &str) -> [u8; 8] {
    s.as_bytes().try_into().expect("an 8-byte label")
}

// ---------- the sealed channel ----------

/// Seals what goes out and opens what comes in, block by block.
pub struct Channel {
    out_key: [u8; 32],
    in_key: [u8; 32],
    out_n: u64,
    in_n: u64,
    pending: Vec<u8>,
}

pub const BLOCK: usize = 1024;
const TAG: usize = 16;

impl Channel {
    /// From the shared secret: `write` and `read` as the sender sees them (a device swaps them).
    pub fn new(secret: &[u8], we_are_the_device: bool) -> Channel {
        Channel::named(secret, "Control", we_are_the_device)
    }

    /// The events connection: the same with "Events-Salt" and its keys, which the sender uses the other way round
    /// (it reads what the device writes; pyatv `setup_channel(EventChannel, ..., EVENTS_READ_INFO, EVENTS_WRITE_INFO)`).
    pub fn events(secret: &[u8], we_are_the_device: bool) -> Channel {
        Channel::named(secret, "Events", !we_are_the_device)
    }

    fn named(secret: &[u8], what: &str, swap: bool) -> Channel {
        let salt = format!("{what}-Salt");
        let w = derive(&salt, &format!("{what}-Write-Encryption-Key"), secret);
        let r = derive(&salt, &format!("{what}-Read-Encryption-Key"), secret);
        let (out_key, in_key) = if swap { (r, w) } else { (w, r) };
        Channel {
            out_key,
            in_key,
            out_n: 0,
            in_n: 0,
            pending: Vec::new(),
        }
    }

    pub fn seal(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(data.len() + (data.len() / BLOCK + 1) * (2 + TAG));
        for block in data.chunks(BLOCK) {
            let len = (block.len() as u16).to_le_bytes();
            out.extend_from_slice(&len);
            out.extend_from_slice(&seal(&self.out_key, self.out_n.to_le_bytes(), &len, block));
            self.out_n += 1;
        }
        out
    }

    /// Takes bytes as they come; returns what whole blocks opened to (maybe nothing yet).
    pub fn open(&mut self, incoming: &[u8]) -> Result<Vec<u8>, String> {
        self.pending.extend_from_slice(incoming);
        let mut out = Vec::new();
        loop {
            if self.pending.len() < 2 {
                break;
            }
            let n = u16::from_le_bytes([self.pending[0], self.pending[1]]) as usize;
            if n > BLOCK {
                return Err("a sealed block longer than 1024 bytes".into());
            }
            if self.pending.len() < 2 + n + TAG {
                break;
            }
            let block = open(
                &self.in_key,
                self.in_n.to_le_bytes(),
                &self.pending[..2],
                &self.pending[2..2 + n + TAG],
            )?;
            self.in_n += 1;
            out.extend_from_slice(&block);
            self.pending.drain(..2 + n + TAG);
        }
        Ok(out)
    }
}

// ---------- what a pairing leaves behind ----------

/// A long-term pairing with one device: our identity for it and its key.
#[derive(Clone, Debug, PartialEq)]
pub struct Pairing {
    /// Our pairing id (a UUID) and Ed25519 seed.
    pub our_id: String,
    pub our_seed: [u8; 32],
    /// The device's pairing id and Ed25519 public key.
    pub their_id: Vec<u8>,
    pub their_key: [u8; 32],
}

/// Why a device said no, in words, from its `ERROR` item.
pub fn device_error(items: &[(u8, Vec<u8>)]) -> Option<String> {
    let e = tlv::get(items, ERROR)?.first().copied()?;
    Some(
        match e {
            tlv::ERR_AUTHENTICATION => "the code or password is wrong",
            tlv::ERR_BACKOFF | tlv::ERR_MAX_TRIES => {
                "it refuses new tries for a while after wrong codes"
            }
            tlv::ERR_MAX_PEERS => "it cannot take more paired devices",
            tlv::ERR_UNAVAILABLE => "it does not pair now",
            tlv::ERR_BUSY => "it is busy pairing with another device",
            _ => "it refused to pair",
        }
        .to_string(),
    )
}

/// How long a device that locked pair-setup out after wrong codes (its `ERROR` 3 or 5) says it refuses new tries:
/// its `RETRY_DELAY` (seconds), else `LOCKED_FOR`. None when it did not lock out.
pub fn locked_out(items: &[(u8, Vec<u8>)]) -> Option<std::time::Duration> {
    let e = tlv::get(items, ERROR)?.first().copied()?;
    if e != tlv::ERR_BACKOFF && e != tlv::ERR_MAX_TRIES {
        return None;
    }
    let secs = tlv::get(items, tlv::RETRY_DELAY)
        .filter(|v| !v.is_empty() && v.len() <= 8)
        .map(|v| v.iter().rev().fold(0u64, |n, b| n << 8 | *b as u64))
        .filter(|s| *s > 0);
    Some(
        secs.map_or(LOCKED_FOR, std::time::Duration::from_secs)
            .min(LOCKED_AT_MOST),
    )
}

/// The longest lockout taken as said: a TV saying more (a broken retry delay) is tried again after an hour.
pub const LOCKED_AT_MOST: std::time::Duration = std::time::Duration::from_secs(3600);

/// How long a device that locked out without saying for how long is left alone: HomeKit's backoff starts at seconds
/// and doubles with each wrong code; a minute covers the first few, and the TV's own answer after it says more.
pub const LOCKED_FOR: std::time::Duration = std::time::Duration::from_secs(60);

fn expect_state(items: &[(u8, Vec<u8>)], state: u8) -> Result<(), String> {
    if let Some(e) = device_error(items) {
        return Err(e);
    }
    match tlv::get(items, STATE) {
        Some([s]) if *s == state => Ok(()),
        _ => Err(format!("the TV answered out of turn (not M{state})")),
    }
}

// ---------- pair-setup, our side ----------

/// M1: method 0 (pair setup); transient asks for no code and keeps nothing.
pub fn setup_m1(transient: bool) -> Vec<u8> {
    if transient {
        tlv::write(&[
            (METHOD, &[0]),
            (STATE, &[1]),
            (tlv::FLAGS, &[tlv::TRANSIENT]),
        ])
    } else {
        tlv::write(&[(METHOD, &[0]), (STATE, &[1])])
    }
}

/// After M2: the SRP exchange with the device's salt and key, and our M3.
pub struct Setup {
    srp: srp::Client,
}

impl Setup {
    pub fn m3(m2: &[u8], code: &[u8]) -> Result<(Setup, Vec<u8>), String> {
        let items = tlv::read(m2)?;
        expect_state(&items, 2)?;
        let salt =
            tlv::get(&items, SALT).ok_or("the TV did not start the pairing: it sent no salt")?;
        let b = tlv::get(&items, PUBLIC_KEY)
            .ok_or("the TV did not start the pairing: it sent no key")?;
        let c = srp::Client::new(&srp::group_3072(), USER, code, salt, b, &random::<32>())?;
        let m3 = tlv::write(&[(STATE, &[3]), (PUBLIC_KEY, &c.a_pub), (PROOF, &c.m1)]);
        Ok((Setup { srp: c }, m3))
    }

    /// M4: the device proves it knew the code too. Returns the session's secret (what a transient pairing uses).
    pub fn m4(&self, m4: &[u8]) -> Result<Vec<u8>, String> {
        let items = tlv::read(m4)?;
        expect_state(&items, 4)?;
        let proof = tlv::get(&items, PROOF).ok_or("the TV could not prove it knows the code")?;
        if !self.srp.check(proof) {
            return Err("the TV could not prove it knows the code".into());
        }
        Ok(self.srp.key.clone())
    }

    /// M5: our long-term identity, signed and sealed.
    pub fn m5(&self, our_id: &str, seed: &[u8; 32]) -> Vec<u8> {
        let k = &self.srp.key;
        let x = derive(
            "Pair-Setup-Controller-Sign-Salt",
            "Pair-Setup-Controller-Sign-Info",
            k,
        );
        let kp = Ed25519KeyPair::from_seed_unchecked(seed).expect("an Ed25519 seed");
        let ltpk = kp.public_key().as_ref().to_vec();
        let sig = kp.sign(&[&x[..], our_id.as_bytes(), &ltpk].concat());
        let inner = tlv::write(&[
            (IDENTIFIER, our_id.as_bytes()),
            (PUBLIC_KEY, &ltpk),
            (SIGNATURE, sig.as_ref()),
        ]);
        let sk = derive("Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info", k);
        let sealed = seal(&sk, label("PS-Msg05"), &[], &inner);
        tlv::write(&[(STATE, &[5]), (ENCRYPTED_DATA, &sealed)])
    }

    /// M6: the device's long-term identity. Returns the pairing and, when the device's signature over it does not
    /// check out, why (for a warning in the log): the pairing is kept all the same.
    ///
    /// Interop with LG's AirPlay SDK ("AirPlay;2.3.1-f.1", statusFlags 0x244): a TV built on it took the code (M4
    /// proved it) and then sent an M6 whose Ed25519 signature did not verify against the key it sent with it. pyatv,
    /// which pairs with those TVs, does not verify M6 at all (`hap_srp.py` step4: "TODO: verify signature here").
    /// Nothing is lost by going on: M6 is sealed with the key of the SRP exchange the code just proved, so it can only
    /// come from the device that knows the code; and every later session's pair-verify checks the device's signature
    /// with the key kept here (strict, as pyatv's `verify1`), so a wrong key fails there, at V2, and is paired again.
    /// What M6 must have: a seal that opens, the device's identifier and its key.
    pub fn m6(
        &self,
        m6: &[u8],
        our_id: &str,
        seed: &[u8; 32],
    ) -> Result<(Pairing, Option<String>), String> {
        let items = tlv::read(m6)?;
        expect_state(&items, 6)?;
        let k = &self.srp.key;
        let sk = derive("Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info", k);
        let sealed = tlv::get(&items, ENCRYPTED_DATA)
            .ok_or("the TV did not confirm itself at the last step: it sent nothing sealed")?;
        let opened = open(&sk, label("PS-Msg06"), &[], sealed).map_err(|_| {
            "the TV did not confirm itself at the last step: its answer did not open"
        })?;
        let inner = tlv::read(&opened)?;
        let id = tlv::get(&inner, IDENTIFIER)
            .filter(|id| !id.is_empty())
            .ok_or("the TV did not confirm itself at the last step: it sent no identifier")?;
        let ltpk: [u8; 32] = tlv::get(&inner, PUBLIC_KEY)
            .and_then(|k| k.try_into().ok())
            .ok_or("the TV did not confirm itself at the last step: it sent no key")?;
        let x = derive(
            "Pair-Setup-Accessory-Sign-Salt",
            "Pair-Setup-Accessory-Sign-Info",
            k,
        );
        let warning = match tlv::get(&inner, SIGNATURE) {
            None => Some("the TV sent no signature"),
            Some(sig) => signature::UnparsedPublicKey::new(&signature::ED25519, ltpk)
                .verify(&[&x[..], id, &ltpk].concat(), sig)
                .err()
                .map(|_| "the TV's signature does not match its key"),
        };
        Ok((
            Pairing {
                our_id: our_id.to_string(),
                our_seed: *seed,
                their_id: id.to_vec(),
                their_key: ltpk,
            },
            warning.map(String::from),
        ))
    }
}

// ---------- pair-verify, our side ----------

pub struct Verify {
    ours: agreement::EphemeralPrivateKey,
    pub m1: Vec<u8>,
    public: Vec<u8>,
}

impl Verify {
    pub fn start() -> Verify {
        let ours =
            agreement::EphemeralPrivateKey::generate(&agreement::X25519, &SystemRandom::new())
                .expect("an X25519 key");
        let public = ours
            .compute_public_key()
            .expect("its public key")
            .as_ref()
            .to_vec();
        let m1 = tlv::write(&[(STATE, &[1]), (PUBLIC_KEY, &public)]);
        Verify { ours, m1, public }
    }

    /// From M2 (the device's key and its signed identity): our M3 and the session's secret.
    pub fn m3(self, m2: &[u8], p: &Pairing) -> Result<(Vec<u8>, Vec<u8>), String> {
        let items = tlv::read(m2)?;
        expect_state(&items, 2)?;
        let theirs = tlv::get(&items, PUBLIC_KEY)
            .ok_or("the TV sent no key")?
            .to_vec();
        let sealed = tlv::get(&items, ENCRYPTED_DATA).ok_or("the TV sent nothing sealed")?;
        let shared = agreement::agree_ephemeral(
            self.ours,
            &agreement::UnparsedPublicKey::new(&agreement::X25519, &theirs),
            |s| s.to_vec(),
        )
        .map_err(|_| "the TV sent a bad key")?;
        let sk = derive(
            "Pair-Verify-Encrypt-Salt",
            "Pair-Verify-Encrypt-Info",
            &shared,
        );
        let inner = tlv::read(
            &open(&sk, label("PV-Msg02"), &[], sealed)
                .map_err(|_| "the TV's answer did not open")?,
        )?;
        let id = tlv::get(&inner, IDENTIFIER).ok_or("the TV sent no identifier")?;
        let sig = tlv::get(&inner, SIGNATURE).ok_or("the TV sent no signature")?;
        if id != p.their_id.as_slice() {
            return Err("another device answers at this address".into());
        }
        // Strict, unlike M6 (Setup::m6): this is the check that the TV is the one paired with, and pyatv makes it too
        // (`verify1`: "signature error").
        signature::UnparsedPublicKey::new(&signature::ED25519, p.their_key)
            .verify(&[&theirs[..], id, &self.public].concat(), sig)
            .map_err(|_| "the TV is not the one paired with")?;
        let kp = Ed25519KeyPair::from_seed_unchecked(&p.our_seed).expect("an Ed25519 seed");
        let our_sig = kp.sign(&[&self.public[..], p.our_id.as_bytes(), &theirs].concat());
        let inner = tlv::write(&[
            (IDENTIFIER, p.our_id.as_bytes()),
            (SIGNATURE, our_sig.as_ref()),
        ]);
        let m3 = tlv::write(&[
            (STATE, &[3]),
            (ENCRYPTED_DATA, &seal(&sk, label("PV-Msg03"), &[], &inner)),
        ]);
        Ok((m3, shared))
    }

    /// M4: the TV took our proof; an error here is a TV that forgot our key (reset, or paired with too many).
    pub fn m4(m4: &[u8]) -> Result<(), String> {
        let items = tlv::read(m4)?;
        if tlv::get(&items, ERROR).is_some() {
            return Err("the TV refused this computer's key".into());
        }
        expect_state(&items, 4)
    }
}

/// A new identity for a pairing: a UUID-like id and an Ed25519 seed.
pub fn new_identity() -> (String, [u8; 32]) {
    let r = random::<16>();
    let h: String = r.iter().map(|b| format!("{b:02X}")).collect();
    let id = format!(
        "{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    );
    (id, random::<32>())
}

pub fn seed_public(seed: &[u8; 32]) -> [u8; 32] {
    Ed25519KeyPair::from_seed_unchecked(seed)
        .expect("an Ed25519 seed")
        .public_key()
        .as_ref()
        .try_into()
        .expect("32 bytes")
}

// ---------- the raw pairing of Apple's older AirPlay ----------

/// The pairing of Apple's older AirPlay (an Apple TV 3, a projector's receiver; feature 27), without HomeKit's TLV8 or
/// a sealed connection after it (doubletake `pairing.go`, UxPlay `pairing.c`): pair-setup sends our Ed25519 key and
/// gets the device's; pair-verify is an X25519 exchange whose signatures go under AES-128-CTR, its key and IV
/// SHA-512("Pair-Verify-AES-Key" || secret) and SHA-512("Pair-Verify-AES-IV" || secret), first 16 bytes. The RTSP
/// stays plain; the X25519 secret only keys the stream (fairplay.rs `stream_key`).
pub mod raw {
    use super::*;
    use crate::tvs::airplay::fairplay::{sha512_16, Ctr};

    fn cipher(shared: &[u8]) -> Ctr {
        Ctr::new(
            &sha512_16(&[b"Pair-Verify-AES-Key", shared]),
            &sha512_16(&[b"Pair-Verify-AES-IV", shared]),
        )
    }

    /// Our side of pair-verify: an X25519 key for this session, our Ed25519 seed.
    pub struct Verify {
        ours: agreement::EphemeralPrivateKey,
        public: [u8; 32],
        seed: [u8; 32],
    }

    impl Verify {
        pub fn start(seed: [u8; 32]) -> Verify {
            let ours =
                agreement::EphemeralPrivateKey::generate(&agreement::X25519, &SystemRandom::new())
                    .expect("an X25519 key");
            let public = ours
                .compute_public_key()
                .expect("its public key")
                .as_ref()
                .try_into()
                .expect("32 bytes");
            Verify { ours, public, seed }
        }

        /// The first message (68 bytes): flags 1, our X25519 key, our Ed25519 key.
        pub fn m1(&self) -> Vec<u8> {
            [&[1, 0, 0, 0][..], &self.public, &seed_public(&self.seed)].concat()
        }

        /// From the device's answer (its X25519 key, its signature encrypted), checked against `their_key` (the
        /// Ed25519 key its pair-setup gave): our proof (68 bytes) and the X25519 secret.
        pub fn m3(self, m2: &[u8], their_key: &[u8; 32]) -> Result<(Vec<u8>, Vec<u8>), String> {
            if m2.len() != 96 {
                return Err(format!(
                    "its pair-verify answer is {} bytes, not 96",
                    m2.len()
                ));
            }
            let theirs: [u8; 32] = m2[..32].try_into().unwrap();
            let shared = agreement::agree_ephemeral(
                self.ours,
                &agreement::UnparsedPublicKey::new(&agreement::X25519, &theirs),
                |s| s.to_vec(),
            )
            .map_err(|_| "the device sent a bad key")?;
            let mut c = cipher(&shared);
            let mut sig = m2[32..].to_vec();
            c.apply(&mut sig);
            signature::UnparsedPublicKey::new(&signature::ED25519, their_key)
                .verify(&[&theirs[..], &self.public].concat(), &sig)
                .map_err(|_| "the device's pair-verify signature does not match its key")?;
            let kp = Ed25519KeyPair::from_seed_unchecked(&self.seed).expect("an Ed25519 seed");
            let mut ours = kp
                .sign(&[&self.public[..], &theirs].concat())
                .as_ref()
                .to_vec();
            // The keystream goes on after the device's 64 bytes.
            c.apply(&mut ours);
            Ok(([&[0, 0, 0, 0][..], &ours].concat(), shared))
        }
    }

    /// The device's side, for the fake receiver.
    #[cfg(test)]
    pub struct Server {
        pub seed: [u8; 32],
        /// The sender's Ed25519 key from pair-setup.
        pub theirs: Option<[u8; 32]>,
        state: Option<([u8; 32], [u8; 32], Vec<u8>)>, // (their X25519, ours, shared)
        pub secret: Option<Vec<u8>>,
    }

    #[cfg(test)]
    impl Server {
        pub fn new(seed: [u8; 32]) -> Server {
            Server {
                seed,
                theirs: None,
                state: None,
                secret: None,
            }
        }

        /// pair-setup: their key in, ours out.
        pub fn setup(&mut self, body: &[u8]) -> Result<Vec<u8>, String> {
            self.theirs = Some(
                body.try_into()
                    .map_err(|_| format!("a raw pair-setup of {} bytes", body.len()))?,
            );
            Ok(seed_public(&self.seed).to_vec())
        }

        /// pair-verify, both steps.
        pub fn verify(&mut self, body: &[u8]) -> Result<Vec<u8>, String> {
            if body.len() != 68 {
                return Err(format!("a raw pair-verify of {} bytes", body.len()));
            }
            match body[0] {
                1 => {
                    if body[36..] != self.theirs.ok_or("pair-verify before pair-setup")? {
                        return Err("pair-verify with another key than pair-setup's".into());
                    }
                    let theirs: [u8; 32] = body[4..36].try_into().unwrap();
                    let ours = agreement::EphemeralPrivateKey::generate(
                        &agreement::X25519,
                        &SystemRandom::new(),
                    )
                    .unwrap();
                    let public: [u8; 32] = ours
                        .compute_public_key()
                        .unwrap()
                        .as_ref()
                        .try_into()
                        .unwrap();
                    let shared = agreement::agree_ephemeral(
                        ours,
                        &agreement::UnparsedPublicKey::new(&agreement::X25519, &theirs),
                        |s| s.to_vec(),
                    )
                    .unwrap();
                    let kp = Ed25519KeyPair::from_seed_unchecked(&self.seed).unwrap();
                    let mut sig = kp.sign(&[&public[..], &theirs].concat()).as_ref().to_vec();
                    cipher(&shared).apply(&mut sig);
                    self.state = Some((theirs, public, shared));
                    Ok([&public[..], &sig].concat())
                }
                0 => {
                    let (theirs, public, shared) =
                        self.state.take().ok_or("no pair-verify going on")?;
                    let mut c = cipher(&shared);
                    c.apply(&mut [0u8; 64]);
                    let mut sig = body[4..].to_vec();
                    c.apply(&mut sig);
                    signature::UnparsedPublicKey::new(&signature::ED25519, self.theirs.unwrap())
                        .verify(&[&theirs[..], &public].concat(), &sig)
                        .map_err(|_| "the sender's signature is wrong")?;
                    self.secret = Some(shared);
                    Ok(Vec::new())
                }
                f => Err(format!("pair-verify flags {f}")),
            }
        }
    }
}

// ---------- the device's side, for the fake receiver ----------

#[cfg(test)]
pub mod device {
    use super::*;

    /// A controller that paired: its id and its long-term public key.
    pub type Controller = (Vec<u8>, [u8; 32]);

    /// A step a fake device gets wrong, for the tests of what each failure says (luch-parity pair_codes.json, its
    /// `pair_step` rows).
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Fault {
        /// `/pair-pin-start` answered 500.
        PinStart,
        /// M2 with error 7 (busy pairing with another controller).
        M2Busy,
        /// M2 with error 6 (it does not pair now).
        M2Unavailable,
        /// M4 with a proof that is not SRP's.
        M4BadProof,
        /// M6 with a signature that does not match its key (what a local LG test receiver on LG's AirPlay SDK sent).
        M6BadSignature,
        /// M6 without its identifier.
        M6NoIdentifier,
        /// M6 sealed with another key.
        M6Undecryptable,
        /// pair-verify M2 signed with another key than the one paired.
        V2BadSignature,
        /// pair-verify M4 with error 2 (it forgot us).
        V4Refused,
    }

    impl Fault {
        /// Its name in luch-parity's rows (its driver parity_pair_gates.rs).
        #[allow(dead_code)]
        pub fn parse(s: &str) -> Option<Fault> {
            Some(match s {
                "pin_start" => Fault::PinStart,
                "m2_busy" => Fault::M2Busy,
                "m2_unavailable" => Fault::M2Unavailable,
                "m4_bad_proof" => Fault::M4BadProof,
                "m6_bad_signature" => Fault::M6BadSignature,
                "m6_no_identifier" => Fault::M6NoIdentifier,
                "m6_undecryptable" => Fault::M6Undecryptable,
                "v2_bad_signature" => Fault::V2BadSignature,
                "v4_refused" => Fault::V4Refused,
                _ => return None,
            })
        }
    }

    /// What a device answers to pair-setup: with `code` (3939 for transient) and its own identity.
    pub struct SetupServer {
        pub code: Vec<u8>,
        pub id: Vec<u8>,
        pub seed: [u8; 32],
        srp: Option<(srp::Server, [u8; 16])>,
        pub key: Option<Vec<u8>>,
        pub transient: bool,
        pub fault: Option<Fault>,
    }

    impl SetupServer {
        pub fn new(code: &[u8], id: &[u8], seed: [u8; 32]) -> Self {
            SetupServer {
                code: code.to_vec(),
                id: id.to_vec(),
                seed,
                srp: None,
                key: None,
                transient: false,
                fault: None,
            }
        }

        /// One message in, the answer out; a paired controller (id, key) after M5.
        pub fn step(&mut self, body: &[u8]) -> (Vec<u8>, Option<Controller>) {
            let items = tlv::read(body).unwrap();
            let g = srp::group_3072();
            match tlv::get(&items, STATE) {
                Some([1]) if matches!(self.fault, Some(Fault::M2Busy | Fault::M2Unavailable)) => {
                    let e = if self.fault == Some(Fault::M2Busy) {
                        tlv::ERR_BUSY
                    } else {
                        tlv::ERR_UNAVAILABLE
                    };
                    (tlv::write(&[(STATE, &[2]), (ERROR, &[e])]), None)
                }
                Some([1]) => {
                    self.transient = tlv::get(&items, tlv::FLAGS) == Some(&[tlv::TRANSIENT][..]);
                    let code = if self.transient {
                        TRANSIENT_CODE.to_vec()
                    } else {
                        self.code.clone()
                    };
                    let salt = random::<16>();
                    let s = srp::Server::new(&g, USER, &code, &salt, &random::<32>());
                    let out = tlv::write(&[(STATE, &[2]), (SALT, &salt), (PUBLIC_KEY, &s.b_pub)]);
                    self.srp = Some((s, salt));
                    (out, None)
                }
                Some([3]) => {
                    let (s, _) = self.srp.as_ref().unwrap();
                    let a = tlv::get(&items, PUBLIC_KEY).unwrap();
                    let m1 = tlv::get(&items, PROOF).unwrap();
                    match s.verify(&g, USER, a, m1) {
                        Some((key, m2)) => {
                            self.key = Some(key);
                            let m2 = if self.fault == Some(Fault::M4BadProof) {
                                random::<64>().to_vec()
                            } else {
                                m2
                            };
                            (tlv::write(&[(STATE, &[4]), (PROOF, &m2)]), None)
                        }
                        None => (
                            tlv::write(&[(STATE, &[4]), (ERROR, &[tlv::ERR_AUTHENTICATION])]),
                            None,
                        ),
                    }
                }
                Some([5]) => {
                    let k = self.key.clone().unwrap();
                    let sk = derive("Pair-Setup-Encrypt-Salt", "Pair-Setup-Encrypt-Info", &k);
                    let inner = tlv::read(
                        &open(
                            &sk,
                            label("PS-Msg05"),
                            &[],
                            tlv::get(&items, ENCRYPTED_DATA).unwrap(),
                        )
                        .unwrap(),
                    )
                    .unwrap();
                    let cid = tlv::get(&inner, IDENTIFIER).unwrap().to_vec();
                    let cpk: [u8; 32] = tlv::get(&inner, PUBLIC_KEY).unwrap().try_into().unwrap();
                    let x = derive(
                        "Pair-Setup-Controller-Sign-Salt",
                        "Pair-Setup-Controller-Sign-Info",
                        &k,
                    );
                    signature::UnparsedPublicKey::new(&signature::ED25519, cpk)
                        .verify(
                            &[&x[..], &cid, &cpk].concat(),
                            tlv::get(&inner, SIGNATURE).unwrap(),
                        )
                        .expect("the controller's signature");
                    let ax = derive(
                        "Pair-Setup-Accessory-Sign-Salt",
                        "Pair-Setup-Accessory-Sign-Info",
                        &k,
                    );
                    let kp = Ed25519KeyPair::from_seed_unchecked(&self.seed).unwrap();
                    let pk = kp.public_key().as_ref().to_vec();
                    let sig = kp.sign(&[&ax[..], &self.id, &pk].concat());
                    // A signature over other bytes: the key and identifier are right, the signature is not.
                    let sig = if self.fault == Some(Fault::M6BadSignature) {
                        kp.sign(b"not what M6 signs").as_ref().to_vec()
                    } else {
                        sig.as_ref().to_vec()
                    };
                    let inner = if self.fault == Some(Fault::M6NoIdentifier) {
                        tlv::write(&[(PUBLIC_KEY, &pk), (SIGNATURE, &sig)])
                    } else {
                        tlv::write(&[(IDENTIFIER, &self.id), (PUBLIC_KEY, &pk), (SIGNATURE, &sig)])
                    };
                    let seal_key = if self.fault == Some(Fault::M6Undecryptable) {
                        random::<32>()
                    } else {
                        sk
                    };
                    let out = tlv::write(&[
                        (STATE, &[6]),
                        (
                            ENCRYPTED_DATA,
                            &seal(&seal_key, label("PS-Msg06"), &[], &inner),
                        ),
                    ]);
                    (out, Some((cid, cpk)))
                }
                _ => (tlv::write(&[(STATE, &[2]), (ERROR, &[1])]), None),
            }
        }
    }

    /// What a device answers to pair-verify, knowing its paired controllers.
    pub struct VerifyServer {
        pub id: Vec<u8>,
        pub seed: [u8; 32],
        state: Option<(Vec<u8>, Vec<u8>, Vec<u8>)>, // (their public, our public, shared)
        pub secret: Option<Vec<u8>>,
        pub fault: Option<Fault>,
    }

    impl VerifyServer {
        pub fn new(id: &[u8], seed: [u8; 32]) -> Self {
            VerifyServer {
                id: id.to_vec(),
                seed,
                state: None,
                secret: None,
                fault: None,
            }
        }

        pub fn step(&mut self, body: &[u8], known: &[(Vec<u8>, [u8; 32])]) -> Vec<u8> {
            let items = tlv::read(body).unwrap();
            match tlv::get(&items, STATE) {
                Some([1]) => {
                    let theirs = tlv::get(&items, PUBLIC_KEY).unwrap().to_vec();
                    let ours = agreement::EphemeralPrivateKey::generate(
                        &agreement::X25519,
                        &SystemRandom::new(),
                    )
                    .unwrap();
                    let public = ours.compute_public_key().unwrap().as_ref().to_vec();
                    let shared = agreement::agree_ephemeral(
                        ours,
                        &agreement::UnparsedPublicKey::new(&agreement::X25519, &theirs),
                        |s| s.to_vec(),
                    )
                    .unwrap();
                    let sk = derive(
                        "Pair-Verify-Encrypt-Salt",
                        "Pair-Verify-Encrypt-Info",
                        &shared,
                    );
                    let seed = if self.fault == Some(Fault::V2BadSignature) {
                        random::<32>()
                    } else {
                        self.seed
                    };
                    let kp = Ed25519KeyPair::from_seed_unchecked(&seed).unwrap();
                    let sig = kp.sign(&[&public[..], &self.id, &theirs].concat());
                    let inner = tlv::write(&[(IDENTIFIER, &self.id), (SIGNATURE, sig.as_ref())]);
                    let out = tlv::write(&[
                        (STATE, &[2]),
                        (PUBLIC_KEY, &public),
                        (ENCRYPTED_DATA, &seal(&sk, label("PV-Msg02"), &[], &inner)),
                    ]);
                    self.state = Some((theirs, public, shared));
                    out
                }
                Some([3]) => {
                    let (theirs, public, shared) = self.state.take().unwrap();
                    let sk = derive(
                        "Pair-Verify-Encrypt-Salt",
                        "Pair-Verify-Encrypt-Info",
                        &shared,
                    );
                    let inner = tlv::read(
                        &open(
                            &sk,
                            label("PV-Msg03"),
                            &[],
                            tlv::get(&items, ENCRYPTED_DATA).unwrap(),
                        )
                        .unwrap(),
                    )
                    .unwrap();
                    let cid = tlv::get(&inner, IDENTIFIER).unwrap();
                    let ok = known.iter().any(|(id, pk)| {
                        id == cid
                            && signature::UnparsedPublicKey::new(&signature::ED25519, pk)
                                .verify(
                                    &[&theirs[..], cid, &public].concat(),
                                    tlv::get(&inner, SIGNATURE).unwrap(),
                                )
                                .is_ok()
                    });
                    if ok && self.fault != Some(Fault::V4Refused) {
                        self.secret = Some(shared);
                        tlv::write(&[(STATE, &[4])])
                    } else {
                        tlv::write(&[(STATE, &[4]), (ERROR, &[tlv::ERR_AUTHENTICATION])])
                    }
                }
                _ => tlv::write(&[(STATE, &[2]), (ERROR, &[1])]),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// RFC 8439 2.8.2: ChaCha20-Poly1305 with its key, nonce (07000000 then 4041424344454647: the 4+8 layout here)
    /// and AAD.
    #[test]
    fn chacha20_poly1305_is_rfc8439s() {
        let k: [u8; 32] = hex("808182838485868788898a8b8c8d8e8f909192939495969798999a9b9c9d9e9f")
            .try_into()
            .unwrap();
        let text = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, \
sunscreen would be it.";
        let aad = hex("50515253c0c1c2c3c4c5c6c7");
        // Our nonces start with four zero bytes; RFC 8439's starts with 07000000, so the cipher is checked through
        // ring directly and our layout separately.
        let mut buf = text.to_vec();
        let mut nonce = [0u8; 12];
        nonce[..4].copy_from_slice(&[7, 0, 0, 0]);
        nonce[4..].copy_from_slice(&hex("4041424344454647"));
        let tag = key(&k)
            .seal_in_place_separate_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(&aad[..]),
                &mut buf,
            )
            .unwrap();
        assert_eq!(&buf[..16], &hex("d31a8d34648e60db7b86afbc53ef7ec2")[..]);
        assert_eq!(tag.as_ref(), &hex("1ae10b594f09e26a7e902ecbd0600691")[..]);
        let sealed = seal(&k, *b"PV-Msg02", b"", b"hi");
        assert_eq!(open(&k, *b"PV-Msg02", b"", &sealed).unwrap(), b"hi");
        assert!(open(&k, *b"PV-Msg03", b"", &sealed).is_err());
    }

    /// RFC 5869 has no SHA-512 vector: HKDF-SHA512 of its test case 1 inputs, worked out with Python's hmac and
    /// hashlib (extract, then one block of expand).
    #[test]
    fn hkdf_sha512() {
        let mut out = [0u8; 32];
        hkdf::Salt::new(hkdf::HKDF_SHA512, &hex("000102030405060708090a0b0c"))
            .extract(&[0x0b; 22])
            .expand(&[&hex("f0f1f2f3f4f5f6f7f8f9")], Len(32))
            .unwrap()
            .fill(&mut out)
            .unwrap();
        assert_eq!(
            out.to_vec(),
            hex("832390086cda71fb47625bb5ceb168e4c8e26a1a16ed34d9fc7fe92c14815793")
        );
    }

    #[test]
    fn the_channel_seals_in_blocks_and_opens_in_any_pieces() {
        let secret = [9u8; 64];
        let mut us = Channel::new(&secret, false);
        let mut dev = Channel::new(&secret, true);
        let msg: Vec<u8> = (0..3000u32).map(|i| i as u8).collect();
        let sealed = us.seal(&msg);
        assert_eq!(sealed.len(), 3000 + 3 * (2 + 16));
        assert_eq!(&sealed[..2], &[0, 4]); // 1024, little endian
        let mut got = Vec::new();
        for piece in sealed.chunks(7) {
            got.extend(dev.open(piece).unwrap());
        }
        assert_eq!(got, msg);
        // Back the other way, and a second message keeps counting.
        let back = dev.seal(b"RTSP/1.0 200 OK\r\n\r\n");
        assert_eq!(us.open(&back).unwrap(), b"RTSP/1.0 200 OK\r\n\r\n");
        let again = us.seal(b"x");
        assert_eq!(dev.open(&again).unwrap(), b"x");
        let mut tampered = us.seal(b"y");
        tampered[3] ^= 1;
        assert!(dev.open(&tampered).is_err());
    }

    #[test]
    fn transient_and_code_pairings_end_to_end() {
        let (dev_id, dev_seed) = (b"A2:8C:C9:00:40:60".to_vec(), random::<32>());
        // Transient: M1-M4, both sides with the same secret.
        let mut server = device::SetupServer::new(b"1234", &dev_id, dev_seed);
        let (m2, _) = server.step(&setup_m1(true));
        let (setup, m3) = Setup::m3(&m2, TRANSIENT_CODE).unwrap();
        let (m4, _) = server.step(&m3);
        let secret = setup.m4(&m4).unwrap();
        assert_eq!(Some(secret), server.key);

        // With a code: M1-M6 and a pairing, then pair-verify with it.
        let mut server = device::SetupServer::new(b"1234", &dev_id, dev_seed);
        let (m2, _) = server.step(&setup_m1(false));
        let (setup, m3) = Setup::m3(&m2, b"1234").unwrap();
        let (m4, _) = server.step(&m3);
        setup.m4(&m4).unwrap();
        let (our_id, our_seed) = new_identity();
        let (m6, controller) = server.step(&setup.m5(&our_id, &our_seed));
        let (pairing, warning) = setup.m6(&m6, &our_id, &our_seed).unwrap();
        assert_eq!(warning, None);
        assert_eq!(pairing.their_key, seed_public(&dev_seed));
        let known = vec![controller.unwrap()];
        assert_eq!(
            known[0],
            (our_id.as_bytes().to_vec(), seed_public(&our_seed))
        );

        let mut vs = device::VerifyServer::new(&dev_id, dev_seed);
        let v = Verify::start();
        let m2 = vs.step(&v.m1.clone(), &known);
        let (m3, shared) = v.m3(&m2, &pairing).unwrap();
        Verify::m4(&vs.step(&m3, &known)).unwrap();
        assert_eq!(vs.secret, Some(shared));

        // A wrong code: the device says so at M4, in words.
        let mut server = device::SetupServer::new(b"1234", &dev_id, dev_seed);
        let (m2, _) = server.step(&setup_m1(false));
        let (setup, m3) = Setup::m3(&m2, b"9999").unwrap();
        let (m4, _) = server.step(&m3);
        assert_eq!(setup.m4(&m4).unwrap_err(), "the code or password is wrong");

        // A device that forgot us refuses pair-verify; another device under the same address is found out.
        let mut vs = device::VerifyServer::new(&dev_id, dev_seed);
        let v = Verify::start();
        let m2 = vs.step(&v.m1.clone(), &known);
        let (m3, _) = v.m3(&m2, &pairing).unwrap();
        assert!(Verify::m4(&vs.step(&m3, &[])).is_err());
        let mut other = device::VerifyServer::new(&dev_id, random::<32>());
        let v = Verify::start();
        let m2 = other.step(&v.m1.clone(), &known);
        assert_eq!(
            v.m3(&m2, &pairing).unwrap_err(),
            "the TV is not the one paired with"
        );
    }

    /// M6 the way each fault makes it: a signature that does not match is a warning and the pairing is kept (LG's
    /// AirPlay SDK; pyatv does not check it); no identifier, or a seal that does not open, is no pairing.
    #[test]
    fn m6_keeps_a_pairing_with_a_wrong_signature_and_nothing_else_wrong() {
        let (dev_id, dev_seed) = (b"A2:8C:C9:00:40:60".to_vec(), random::<32>());
        let m6_with = |fault| {
            let mut server = device::SetupServer::new(b"1234", &dev_id, dev_seed);
            server.fault = Some(fault);
            let (m2, _) = server.step(&setup_m1(false));
            let (setup, m3) = Setup::m3(&m2, b"1234").unwrap();
            let (m4, _) = server.step(&m3);
            setup.m4(&m4).unwrap();
            let (our_id, our_seed) = new_identity();
            let (m6, _) = server.step(&setup.m5(&our_id, &our_seed));
            setup.m6(&m6, &our_id, &our_seed)
        };
        let (p, warning) = m6_with(device::Fault::M6BadSignature).unwrap();
        assert_eq!(
            warning.as_deref(),
            Some("the TV's signature does not match its key")
        );
        assert_eq!(
            (p.their_id.as_slice(), p.their_key),
            (&dev_id[..], seed_public(&dev_seed))
        );
        assert_eq!(
            m6_with(device::Fault::M6NoIdentifier).unwrap_err(),
            "the TV did not confirm itself at the last step: it sent no identifier"
        );
        assert_eq!(
            m6_with(device::Fault::M6Undecryptable).unwrap_err(),
            "the TV did not confirm itself at the last step: its answer did not open"
        );
    }
}
