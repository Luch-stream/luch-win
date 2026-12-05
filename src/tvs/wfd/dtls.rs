//! DTLS 1.2 (RFC 6347) for MS-MICE's security handshake: the datagrams travel in SECURITY_HANDSHAKE messages on the
//! 7250 connection, not over UDP, so there is no loss to recover from and no retransmission here. Sans I/O: each
//! call takes the datagram that came and gives the ones to send.
//!
//! MS-MICE names DTLS but no cipher suite; we offer ECDHE with ECDSA or RSA and AES-128-GCM (RFC 5289), what any
//! DTLS 1.2 stack has. Nobody's certificate is trusted: both are self-signed, and the person's PIN is what proves
//! the sink (MS-MICE 3.1.5.6).
//!
//! The record layer and key schedule follow RFC 5246 and RFC 5288; the shape (a client in luchd, a server for the
//! tests) follows miracast-mice's dtls.py (Apache-2.0, docs/miracast.md), rewritten here.

use ring::{
    aead, agreement, digest, hmac,
    rand::{SecureRandom, SystemRandom},
    signature,
};

pub const VERSION: [u8; 2] = [0xfe, 0xfd];

const CT_CCS: u8 = 20;
const CT_ALERT: u8 = 21;
const CT_HANDSHAKE: u8 = 22;
const CT_APP: u8 = 23;

const HT_CLIENT_HELLO: u8 = 1;
const HT_SERVER_HELLO: u8 = 2;
const HT_HELLO_VERIFY: u8 = 3;
const HT_CERTIFICATE: u8 = 11;
const HT_SERVER_KEY_EXCHANGE: u8 = 12;
const HT_CERTIFICATE_REQUEST: u8 = 13;
const HT_SERVER_HELLO_DONE: u8 = 14;
const HT_CERTIFICATE_VERIFY: u8 = 15;
const HT_CLIENT_KEY_EXCHANGE: u8 = 16;
const HT_FINISHED: u8 = 20;

/// TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256 and TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256.
pub const ECDHE_ECDSA_AES128_GCM: u16 = 0xc02b;
pub const ECDHE_RSA_AES128_GCM: u16 = 0xc02f;
const SECP256R1: u16 = 23;
const ECDSA_SHA256: u16 = 0x0403;
const RSA_PKCS1_SHA256: u16 = 0x0401;
const RSA_PSS_SHA256: u16 = 0x0804;

/// TLS 1.2's PRF with SHA-256 (RFC 5246 5).
pub fn prf(secret: &[u8], label: &[u8], seed: &[u8], len: usize) -> Vec<u8> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret);
    let mut ls = label.to_vec();
    ls.extend_from_slice(seed);
    let mut a = hmac::sign(&key, &ls).as_ref().to_vec();
    let mut out = Vec::with_capacity(len + 32);
    while out.len() < len {
        let mut m = a.clone();
        m.extend_from_slice(&ls);
        out.extend_from_slice(hmac::sign(&key, &m).as_ref());
        a = hmac::sign(&key, &a).as_ref().to_vec();
    }
    out.truncate(len);
    out
}

fn u16_at(b: &[u8], at: usize) -> Result<u16, String> {
    b.get(at..at + 2)
        .map(|s| u16::from_be_bytes([s[0], s[1]]))
        .ok_or_else(|| "DTLS: cut short".to_string())
}

fn u24_at(b: &[u8], at: usize) -> Result<usize, String> {
    b.get(at..at + 3)
        .map(|s| (s[0] as usize) << 16 | (s[1] as usize) << 8 | s[2] as usize)
        .ok_or_else(|| "DTLS: cut short".to_string())
}

fn u24(n: usize) -> [u8; 3] {
    [(n >> 16) as u8, (n >> 8) as u8, n as u8]
}

/// A length-prefixed vector: `w` bytes of length, then the bytes.
fn vec_at(b: &[u8], at: usize, w: usize) -> Result<(&[u8], usize), String> {
    let n = match w {
        1 => *b.get(at).ok_or("DTLS: cut short")? as usize,
        2 => u16_at(b, at)? as usize,
        _ => u24_at(b, at)?,
    };
    let v = b
        .get(at + w..at + w + n)
        .ok_or("DTLS: a vector past its message")?;
    Ok((v, at + w + n))
}

fn put_vec(out: &mut Vec<u8>, w: usize, v: &[u8]) {
    match w {
        1 => out.push(v.len() as u8),
        2 => out.extend_from_slice(&(v.len() as u16).to_be_bytes()),
        _ => out.extend_from_slice(&u24(v.len())),
    }
    out.extend_from_slice(v);
}

/// One direction's record protection: AES-128-GCM with the explicit nonce as epoch and sequence (RFC 5288 3).
struct Cipher {
    key: aead::LessSafeKey,
    salt: [u8; 4],
}

impl Cipher {
    fn new(key: &[u8], salt: &[u8]) -> Cipher {
        Cipher {
            key: aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, key).unwrap()),
            salt: salt.try_into().unwrap(),
        }
    }

    fn aad(es: [u8; 8], ct: u8, len: usize) -> aead::Aad<[u8; 13]> {
        let mut a = [0u8; 13];
        a[..8].copy_from_slice(&es);
        a[8] = ct;
        a[9..11].copy_from_slice(&VERSION);
        a[11..].copy_from_slice(&(len as u16).to_be_bytes());
        aead::Aad::from(a)
    }

    fn nonce(&self, es: [u8; 8]) -> aead::Nonce {
        let mut n = [0u8; 12];
        n[..4].copy_from_slice(&self.salt);
        n[4..].copy_from_slice(&es);
        aead::Nonce::assume_unique_for_key(n)
    }

    fn seal(&self, es: [u8; 8], ct: u8, plain: &[u8]) -> Vec<u8> {
        let mut body = plain.to_vec();
        self.key
            .seal_in_place_append_tag(self.nonce(es), Self::aad(es, ct, plain.len()), &mut body)
            .unwrap();
        let mut out = es.to_vec();
        out.extend_from_slice(&body);
        out
    }

    fn open(&self, es: [u8; 8], ct: u8, body: &[u8]) -> Result<Vec<u8>, String> {
        if body.len() < 8 + 16 {
            return Err("DTLS: a sealed record too short".into());
        }
        let explicit: [u8; 8] = body[..8].try_into().unwrap();
        let mut sealed = body[8..].to_vec();
        let n = sealed.len() - 16;
        let plain = self
            .key
            .open_in_place(self.nonce(explicit), Self::aad(es, ct, n), &mut sealed)
            .map_err(|_| "DTLS: a record that does not decrypt".to_string())?;
        Ok(plain.to_vec())
    }
}

/// A record as it came: type, epoch and sequence (8 bytes), body.
struct Record<'a> {
    ct: u8,
    es: [u8; 8],
    body: &'a [u8],
}

fn records(d: &[u8]) -> Result<Vec<Record<'_>>, String> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < d.len() {
        if d.len() < at + 13 {
            return Err("DTLS: a record header cut short".into());
        }
        let len = u16_at(d, at + 11)? as usize;
        let body = d
            .get(at + 13..at + 13 + len)
            .ok_or("DTLS: a record past its datagram")?;
        out.push(Record {
            ct: d[at],
            es: d[at + 3..at + 11].try_into().unwrap(),
            body,
        });
        at += 13 + len;
    }
    Ok(out)
}

/// Each record of a datagram, whole: a key exchange must be taken before the sealed record after it is read.
fn split(d: &[u8]) -> Result<Vec<&[u8]>, String> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < d.len() {
        let len = u16_at(d, at + 11)? as usize;
        let end = at + 13 + len;
        out.push(d.get(at..end).ok_or("DTLS: a record past its datagram")?);
        at = end;
    }
    Ok(out)
}

/// The largest handshake message taken: a certificate chain is a few kilobytes; the length is 24 bits off the wire.
const MAX_MESSAGE: usize = 64 * 1024;
/// How far past the next message a fragment may be and still be kept.
const WINDOW: u16 = 8;

/// Both sides' common state: sequence numbers, the transcript, reassembly, and the keys once agreed.
struct Layer {
    write_epoch: u16,
    write_seq: [u64; 2],
    read_epoch: u16,
    send_msg_seq: u16,
    next_msg_seq: u16,
    /// message_seq -> (type, length, bytes, which bytes are in).
    partial: std::collections::BTreeMap<u16, (u8, usize, Vec<u8>, Vec<bool>)>,
    transcript: Vec<u8>,
    write: Option<Cipher>,
    read: Option<Cipher>,
    out: Vec<u8>,
}

impl Layer {
    fn new() -> Layer {
        Layer {
            write_epoch: 0,
            write_seq: [0, 0],
            read_epoch: 0,
            send_msg_seq: 0,
            next_msg_seq: 0,
            partial: Default::default(),
            transcript: Vec::new(),
            write: None,
            read: None,
            out: Vec::new(),
        }
    }

    fn es(&mut self) -> [u8; 8] {
        let e = self.write_epoch as usize;
        let s = self.write_seq[e];
        self.write_seq[e] += 1;
        let mut es = [0u8; 8];
        es[..2].copy_from_slice(&self.write_epoch.to_be_bytes());
        es[2..].copy_from_slice(&s.to_be_bytes()[2..]);
        es
    }

    /// A record onto the datagram being built, sealed once the epoch is 1.
    fn record(&mut self, ct: u8, plain: &[u8]) {
        let es = self.es();
        let body = match (&self.write, self.write_epoch) {
            (Some(c), 1) => c.seal(es, ct, plain),
            _ => plain.to_vec(),
        };
        self.out.push(ct);
        self.out.extend_from_slice(&VERSION);
        self.out.extend_from_slice(&es);
        self.out
            .extend_from_slice(&(body.len() as u16).to_be_bytes());
        self.out.extend_from_slice(&body);
    }

    /// A handshake message, whole in one record, and into the transcript (`keep`).
    fn handshake(&mut self, ht: u8, body: &[u8], keep: bool) {
        let mut m = vec![ht];
        m.extend_from_slice(&u24(body.len()));
        m.extend_from_slice(&self.send_msg_seq.to_be_bytes());
        m.extend_from_slice(&[0, 0, 0]);
        m.extend_from_slice(&u24(body.len()));
        m.extend_from_slice(body);
        self.send_msg_seq += 1;
        if keep {
            self.transcript.extend_from_slice(&m);
        }
        self.record(CT_HANDSHAKE, &m);
    }

    fn change_cipher(&mut self) {
        self.record(CT_CCS, &[1]);
        self.write_epoch = 1;
    }

    fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    fn hash(&self) -> Vec<u8> {
        digest::digest(&digest::SHA256, &self.transcript)
            .as_ref()
            .to_vec()
    }

    /// The datagram's records: handshake messages whole and in order (type, the message with its header).
    fn take_in(&mut self, d: &[u8], app: &mut Vec<Vec<u8>>) -> Result<Vec<(u8, Vec<u8>)>, String> {
        let mut done = Vec::new();
        for r in records(d)? {
            let epoch = u16::from_be_bytes([r.es[0], r.es[1]]);
            let plain = if epoch == 0 {
                r.body.to_vec()
            } else if epoch == 1 && self.read_epoch == 1 {
                self.read
                    .as_ref()
                    .ok_or("DTLS: sealed before keys")?
                    .open(r.es, r.ct, r.body)?
            } else {
                return Err(format!("DTLS: a record of epoch {epoch} out of turn"));
            };
            match r.ct {
                CT_CCS => {
                    self.read_epoch = 1;
                }
                CT_ALERT => {
                    return Err(format!("DTLS: the other side's alert {:?}", plain));
                }
                CT_APP => app.push(plain),
                CT_HANDSHAKE => {
                    let mut at = 0;
                    while at + 12 <= plain.len() {
                        let ht = plain[at];
                        let len = u24_at(&plain, at + 1)?;
                        let seq = u16_at(&plain, at + 4)?;
                        let off = u24_at(&plain, at + 6)?;
                        let flen = u24_at(&plain, at + 9)?;
                        let frag = plain
                            .get(at + 12..at + 12 + flen)
                            .ok_or("DTLS: a fragment past its record")?;
                        if off + flen > len {
                            return Err("DTLS: a fragment past its message".into());
                        }
                        if len > MAX_MESSAGE {
                            return Err(format!("DTLS: a handshake message of {len} bytes"));
                        }
                        // Retransmits of what we have are behind the window; a sender does not run further
                        // ahead than a flight.
                        let ahead = seq.wrapping_sub(self.next_msg_seq);
                        if seq >= self.next_msg_seq && ahead < WINDOW {
                            let e = self
                                .partial
                                .entry(seq)
                                .or_insert_with(|| (ht, len, vec![0; len], vec![false; len]));
                            if e.0 != ht || e.1 != len {
                                return Err(format!(
                                    "DTLS: message {seq} told as {} of {} bytes, then {ht} of {len}",
                                    e.0, e.1
                                ));
                            }
                            e.2[off..off + flen].copy_from_slice(frag);
                            e.3[off..off + flen].iter_mut().for_each(|b| *b = true);
                        }
                        at += 12 + flen;
                    }
                    while let Some((ht, _, _, have)) = self.partial.get(&self.next_msg_seq) {
                        if !have.iter().all(|b| *b) {
                            break;
                        }
                        let ht = *ht;
                        let (_, len, body, _) = self.partial.remove(&self.next_msg_seq).unwrap();
                        let seq = self.next_msg_seq;
                        self.next_msg_seq += 1;
                        let mut m = vec![ht];
                        m.extend_from_slice(&u24(len));
                        m.extend_from_slice(&seq.to_be_bytes());
                        m.extend_from_slice(&[0, 0, 0]);
                        m.extend_from_slice(&u24(len));
                        m.extend_from_slice(&body);
                        done.push((ht, m));
                    }
                }
                other => return Err(format!("DTLS: record type {other}")),
            }
        }
        Ok(done)
    }
}

fn random32(rng: &SystemRandom) -> [u8; 32] {
    let mut r = [0u8; 32];
    rng.fill(&mut r).unwrap();
    r
}

/// The keys of both directions from the master secret (RFC 5246 6.3; 16-byte keys, 4-byte salts).
fn keys(master: &[u8], client_random: &[u8], server_random: &[u8]) -> (Cipher, Cipher) {
    let mut seed = server_random.to_vec();
    seed.extend_from_slice(client_random);
    let kb = prf(master, b"key expansion", &seed, 40);
    (
        Cipher::new(&kb[0..16], &kb[32..36]),
        Cipher::new(&kb[16..32], &kb[36..40]),
    )
}

fn master_secret(pms: &[u8], client_random: &[u8], server_random: &[u8]) -> Vec<u8> {
    let mut seed = client_random.to_vec();
    seed.extend_from_slice(server_random);
    prf(pms, b"master secret", &seed, 48)
}

/// The SubjectPublicKeyInfo's algorithm OID and key bits of a DER certificate, read just far enough.
fn cert_key(der: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
    fn tlv(b: &[u8], at: usize) -> Result<(u8, usize, usize), String> {
        let tag = *b.get(at).ok_or("certificate cut short")?;
        let l0 = *b.get(at + 1).ok_or("certificate cut short")? as usize;
        let (len, hdr) = if l0 < 0x80 {
            (l0, 2)
        } else {
            let n = l0 & 0x7f;
            if n == 0 || n > 4 {
                return Err(format!("certificate: a length of {n} bytes"));
            }
            let mut len = 0usize;
            for i in 0..n {
                len = len << 8 | *b.get(at + 2 + i).ok_or("certificate cut short")? as usize;
            }
            (len, 2 + n)
        };
        let start = at.checked_add(hdr).ok_or("certificate cut short")?;
        if start.checked_add(len).is_none_or(|end| end > b.len()) {
            return Err("certificate cut short".into());
        }
        Ok((tag, start, len))
    }
    let (_, cert, _) = tlv(der, 0)?;
    let (_, tbs, _) = tlv(der, cert)?;
    let mut at = tbs;
    let (tag, s, l) = tlv(der, at)?;
    if tag == 0xa0 {
        at = s + l;
    }
    // serial, signature, issuer, validity, subject
    for _ in 0..5 {
        let (_, s, l) = tlv(der, at)?;
        at = s + l;
    }
    let (_, spki, _) = tlv(der, at)?;
    let (_, alg, alg_len) = tlv(der, spki)?;
    let (_, oid, oid_len) = tlv(der, alg)?;
    let (_, bits, bits_len) = tlv(der, alg + alg_len)?;
    if bits_len < 1 {
        return Err("certificate key empty".into());
    }
    let short = || "certificate cut short".to_string();
    Ok((
        der.get(oid..oid + oid_len).ok_or_else(short)?.to_vec(),
        der.get(bits + 1..bits + bits_len)
            .ok_or_else(short)?
            .to_vec(),
    ))
}

const OID_EC: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

/// Checks a signature made with the certificate's key.
fn verify(cert: &[u8], alg: u16, msg: &[u8], sig: &[u8]) -> Result<(), String> {
    let (oid, key) = cert_key(cert)?;
    let scheme: &dyn signature::VerificationAlgorithm = match (alg, oid.as_slice()) {
        (ECDSA_SHA256, OID_EC) => &signature::ECDSA_P256_SHA256_ASN1,
        (RSA_PKCS1_SHA256, OID_RSA) => &signature::RSA_PKCS1_2048_8192_SHA256,
        (RSA_PSS_SHA256, OID_RSA) => &signature::RSA_PSS_2048_8192_SHA256,
        _ => return Err(format!("DTLS: signature scheme {alg:#06x} with that key")),
    };
    signature::UnparsedPublicKey::new(scheme, key)
        .verify(msg, sig)
        .map_err(|_| "DTLS: the key exchange's signature is wrong".to_string())
}

/// A self-signed P-256 certificate and its key, made for one session.
struct Identity {
    cert: Vec<u8>,
    key: signature::EcdsaKeyPair,
}

impl Identity {
    fn new(name: &str, rng: &SystemRandom) -> Identity {
        let kp = rcgen::KeyPair::generate().unwrap();
        let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        params
            .distinguished_name
            .push(rcgen::DnType::CommonName, name);
        let cert = params.self_signed(&kp).unwrap().der().to_vec();
        let key = signature::EcdsaKeyPair::from_pkcs8(
            &signature::ECDSA_P256_SHA256_ASN1_SIGNING,
            &kp.serialize_der(),
            rng,
        )
        .unwrap();
        Identity { cert, key }
    }

    fn sign(&self, msg: &[u8], rng: &SystemRandom) -> Vec<u8> {
        self.key.sign(rng, msg).unwrap().as_ref().to_vec()
    }

    fn certificate_msg(&self) -> Vec<u8> {
        let mut one = Vec::new();
        put_vec(&mut one, 3, &self.cert);
        let mut m = Vec::new();
        put_vec(&mut m, 3, &one);
        m
    }
}

#[cfg(test)]
fn ecdh_params(public: &[u8]) -> Vec<u8> {
    let mut p = vec![3];
    p.extend_from_slice(&SECP256R1.to_be_bytes());
    put_vec(&mut p, 1, public);
    p
}

/// What a finished handshake leaves: the protection of later messages, and keying material for the stream.
pub struct Session {
    layer: Layer,
    // Kept for `export`: the stream's key, once it is known how MS-MICE wants RTP protected.
    #[allow(dead_code)]
    master: Vec<u8>,
    #[allow(dead_code)]
    client_random: [u8; 32],
    #[allow(dead_code)]
    server_random: [u8; 32],
}

impl Session {
    /// `plain` as one application-data record.
    pub fn seal(&mut self, plain: &[u8]) -> Vec<u8> {
        self.layer.record(CT_APP, plain);
        self.layer.take()
    }

    /// The application data in a datagram of the other side's.
    pub fn open(&mut self, d: &[u8]) -> Result<Vec<u8>, String> {
        let mut app = Vec::new();
        self.layer.take_in(d, &mut app)?;
        if app.is_empty() {
            return Err("DTLS: no application data where it was expected".into());
        }
        Ok(app.concat())
    }

    /// Keying material from the master secret (RFC 5705), for whatever protects the stream.
    #[allow(dead_code)]
    pub fn export(&self, label: &[u8], len: usize) -> Vec<u8> {
        let mut seed = self.client_random.to_vec();
        seed.extend_from_slice(&self.server_random);
        prf(&self.master, label, &seed, len)
    }
}

enum ClientStep {
    Hello,
    Flight,
    Finished,
}

/// Our side: the source is the DTLS client (MS-MICE 3.2.5.4: it sends the first handshake message).
pub struct Client {
    rng: SystemRandom,
    layer: Layer,
    step: ClientStep,
    random: [u8; 32],
    server_random: [u8; 32],
    suite: u16,
    server_cert: Vec<u8>,
    server_point: Vec<u8>,
    cert_requested: bool,
    master: Vec<u8>,
    name: String,
}

impl Client {
    /// The client and its first datagram (the ClientHello).
    pub fn start(name: &str) -> (Client, Vec<u8>) {
        let rng = SystemRandom::new();
        let random = random32(&rng);
        let mut c = Client {
            rng,
            layer: Layer::new(),
            step: ClientStep::Hello,
            random,
            server_random: [0; 32],
            suite: 0,
            server_cert: Vec::new(),
            server_point: Vec::new(),
            cert_requested: false,
            master: Vec::new(),
            name: name.to_string(),
        };
        let hello = c.hello(&[]);
        c.layer.handshake(HT_CLIENT_HELLO, &hello, true);
        let d = c.layer.take();
        (c, d)
    }

    fn hello(&self, cookie: &[u8]) -> Vec<u8> {
        let mut h = VERSION.to_vec();
        h.extend_from_slice(&self.random);
        h.push(0); // no session to resume
        put_vec(&mut h, 1, cookie);
        let mut suites = Vec::new();
        for s in [ECDHE_ECDSA_AES128_GCM, ECDHE_RSA_AES128_GCM] {
            suites.extend_from_slice(&s.to_be_bytes());
        }
        put_vec(&mut h, 2, &suites);
        put_vec(&mut h, 1, &[0]);
        let mut ext = Vec::new();
        let mut add = |t: u16, v: &[u8]| {
            ext.extend_from_slice(&t.to_be_bytes());
            put_vec(&mut ext, 2, v);
        };
        let mut groups = Vec::new();
        put_vec(&mut groups, 2, &SECP256R1.to_be_bytes());
        add(10, &groups);
        add(11, &[1, 0]); // uncompressed points
        let mut algs = Vec::new();
        let mut list = Vec::new();
        for a in [ECDSA_SHA256, RSA_PSS_SHA256, RSA_PKCS1_SHA256] {
            list.extend_from_slice(&a.to_be_bytes());
        }
        put_vec(&mut algs, 2, &list);
        add(13, &algs);
        add(0xff01, &[0]); // renegotiation_info: a first handshake
        put_vec(&mut h, 2, &ext);
        h
    }

    /// Takes the server's datagram; the datagrams to answer with, and the session once it is done.
    pub fn handle(&mut self, d: &[u8]) -> Result<(Vec<Vec<u8>>, Option<Session>), String> {
        let mut send = Vec::new();
        for rec in split(d)? {
            let msgs = self.layer.take_in(rec, &mut Vec::new())?;
            for (ht, m) in msgs {
                let body = &m[12..];
                match (&self.step, ht) {
                    (ClientStep::Hello, HT_HELLO_VERIFY) => {
                        // The cookie round: neither hello nor this goes into the transcript (RFC 6347 4.2.1).
                        let (cookie, _) = vec_at(body, 2, 1)?;
                        let cookie = cookie.to_vec();
                        self.layer.transcript.clear();
                        let hello = self.hello(&cookie);
                        self.layer.handshake(HT_CLIENT_HELLO, &hello, true);
                        send.push(self.layer.take());
                    }
                    (ClientStep::Hello, HT_SERVER_HELLO) => {
                        self.layer.transcript.extend_from_slice(&m);
                        self.server_random = body
                            .get(2..34)
                            .ok_or("DTLS: hello cut short")?
                            .try_into()
                            .unwrap();
                        let (_, at) = vec_at(body, 34, 1)?;
                        self.suite = u16_at(body, at)?;
                        if ![ECDHE_ECDSA_AES128_GCM, ECDHE_RSA_AES128_GCM].contains(&self.suite) {
                            return Err(format!("DTLS: the sink chose suite {:#06x}", self.suite));
                        }
                        self.step = ClientStep::Flight;
                    }
                    (ClientStep::Flight, HT_CERTIFICATE) => {
                        self.layer.transcript.extend_from_slice(&m);
                        let (list, _) = vec_at(body, 0, 3)?;
                        let (first, _) = vec_at(list, 0, 3)?;
                        self.server_cert = first.to_vec();
                    }
                    (ClientStep::Flight, HT_SERVER_KEY_EXCHANGE) => {
                        self.layer.transcript.extend_from_slice(&m);
                        if body.first() != Some(&3) || u16_at(body, 1)? != SECP256R1 {
                            return Err("DTLS: the sink's key exchange is not on P-256".into());
                        }
                        let (point, at) = vec_at(body, 3, 1)?;
                        let alg = u16_at(body, at)?;
                        let (sig, _) = vec_at(body, at + 2, 2)?;
                        let mut signed = self.random.to_vec();
                        signed.extend_from_slice(&self.server_random);
                        signed.extend_from_slice(&body[..at]);
                        verify(&self.server_cert, alg, &signed, sig)?;
                        self.server_point = point.to_vec();
                    }
                    (ClientStep::Flight, HT_CERTIFICATE_REQUEST) => {
                        self.layer.transcript.extend_from_slice(&m);
                        self.cert_requested = true;
                    }
                    (ClientStep::Flight, HT_SERVER_HELLO_DONE) => {
                        self.layer.transcript.extend_from_slice(&m);
                        send.push(self.flight()?);
                        self.step = ClientStep::Finished;
                    }
                    (ClientStep::Finished, HT_FINISHED) => {
                        let want = prf(&self.master, b"server finished", &self.layer.hash(), 12);
                        if body != want.as_slice() {
                            return Err("DTLS: the sink's Finished does not match".into());
                        }
                        let layer = std::mem::replace(&mut self.layer, Layer::new());
                        return Ok((
                            send,
                            Some(Session {
                                layer,
                                master: self.master.clone(),
                                client_random: self.random,
                                server_random: self.server_random,
                            }),
                        ));
                    }
                    (_, ht) => return Err(format!("DTLS: handshake message {ht} out of turn")),
                }
            }
        }
        Ok((send, None))
    }

    /// Certificate (when asked), ClientKeyExchange, CertificateVerify, ChangeCipherSpec, Finished.
    fn flight(&mut self) -> Result<Vec<u8>, String> {
        if self.server_point.is_empty() {
            return Err("DTLS: the sink sent no key exchange".into());
        }
        let me = Identity::new(&self.name, &self.rng);
        if self.cert_requested {
            self.layer
                .handshake(HT_CERTIFICATE, &me.certificate_msg(), true);
        }
        let private = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &self.rng)
            .map_err(|_| "DTLS: no key")?;
        let public = private.compute_public_key().map_err(|_| "DTLS: no key")?;
        let mut cke = Vec::new();
        put_vec(&mut cke, 1, public.as_ref());
        let peer =
            agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, self.server_point.clone());
        let pms = agreement::agree_ephemeral(private, &peer, |s| s.to_vec())
            .map_err(|_| "DTLS: the sink's key is not on the curve")?;
        self.layer.handshake(HT_CLIENT_KEY_EXCHANGE, &cke, true);
        if self.cert_requested {
            let mut cv = ECDSA_SHA256.to_be_bytes().to_vec();
            put_vec(&mut cv, 2, &me.sign(&self.layer.transcript, &self.rng));
            self.layer.handshake(HT_CERTIFICATE_VERIFY, &cv, true);
        }
        self.master = master_secret(&pms, &self.random, &self.server_random);
        let (cw, sw) = keys(&self.master, &self.random, &self.server_random);
        self.layer.write = Some(cw);
        self.layer.read = Some(sw);
        self.layer.change_cipher();
        let fin = prf(&self.master, b"client finished", &self.layer.hash(), 12);
        self.layer.handshake(HT_FINISHED, &fin, true);
        Ok(self.layer.take())
    }
}

/// The sink's side, for the fake sink: a cookie round first, a certificate request when `ask_cert`.
#[cfg(test)]
pub struct Server {
    rng: SystemRandom,
    layer: Layer,
    me: Identity,
    cookie: [u8; 16],
    ask_cert: bool,
    random: [u8; 32],
    client_random: [u8; 32],
    private: Option<agreement::EphemeralPrivateKey>,
    master: Vec<u8>,
    client_cert: Vec<u8>,
}

#[cfg(test)]
impl Server {
    pub fn new(ask_cert: bool) -> Server {
        let rng = SystemRandom::new();
        let mut cookie = [0u8; 16];
        rng.fill(&mut cookie).unwrap();
        Server {
            me: Identity::new("Living room TV", &rng),
            random: random32(&rng),
            rng,
            layer: Layer::new(),
            cookie,
            ask_cert,
            client_random: [0; 32],
            private: None,
            master: Vec::new(),
            client_cert: Vec::new(),
        }
    }

    pub fn handle(&mut self, d: &[u8]) -> Result<(Vec<Vec<u8>>, Option<Session>), String> {
        let mut send = Vec::new();
        for rec in split(d)? {
            let msgs = self.layer.take_in(rec, &mut Vec::new())?;
            for (ht, m) in msgs {
                let body = &m[12..];
                match ht {
                    HT_CLIENT_HELLO => {
                        self.client_random = body
                            .get(2..34)
                            .ok_or("hello cut short")?
                            .try_into()
                            .unwrap();
                        let (_, at) = vec_at(body, 34, 1)?;
                        let (cookie, at) = vec_at(body, at, 1)?;
                        let (suites, _) = vec_at(body, at, 2)?;
                        if cookie != self.cookie {
                            let mut hv = VERSION.to_vec();
                            put_vec(&mut hv, 1, &self.cookie);
                            self.layer.handshake(HT_HELLO_VERIFY, &hv, false);
                            send.push(self.layer.take());
                            continue;
                        }
                        if !suites
                            .chunks(2)
                            .any(|s| s == ECDHE_ECDSA_AES128_GCM.to_be_bytes())
                        {
                            return Err("the client offers no ECDHE-ECDSA-AES128-GCM".into());
                        }
                        self.layer.transcript = m.clone();
                        let mut sh = VERSION.to_vec();
                        sh.extend_from_slice(&self.random);
                        sh.push(0);
                        sh.extend_from_slice(&ECDHE_ECDSA_AES128_GCM.to_be_bytes());
                        sh.push(0);
                        let mut ext = 0xff01u16.to_be_bytes().to_vec();
                        put_vec(&mut ext, 2, &[0]);
                        put_vec(&mut sh, 2, &ext);
                        self.layer.handshake(HT_SERVER_HELLO, &sh, true);
                        self.layer
                            .handshake(HT_CERTIFICATE, &self.me.certificate_msg(), true);
                        let private = agreement::EphemeralPrivateKey::generate(
                            &agreement::ECDH_P256,
                            &self.rng,
                        )
                        .unwrap();
                        let params = ecdh_params(private.compute_public_key().unwrap().as_ref());
                        self.private = Some(private);
                        let mut signed = self.client_random.to_vec();
                        signed.extend_from_slice(&self.random);
                        signed.extend_from_slice(&params);
                        let mut ske = params;
                        ske.extend_from_slice(&ECDSA_SHA256.to_be_bytes());
                        put_vec(&mut ske, 2, &self.me.sign(&signed, &self.rng));
                        self.layer.handshake(HT_SERVER_KEY_EXCHANGE, &ske, true);
                        if self.ask_cert {
                            let mut cr = vec![1, 64]; // rsa_sign, ecdsa_sign
                            put_vec(&mut cr, 2, &ECDSA_SHA256.to_be_bytes());
                            put_vec(&mut cr, 2, &[]);
                            // A long request split in two fragments, as a stack with a small MTU sends it.
                            let mut m = vec![HT_CERTIFICATE_REQUEST];
                            m.extend_from_slice(&u24(cr.len()));
                            m.extend_from_slice(&self.layer.send_msg_seq.to_be_bytes());
                            let whole = {
                                let mut w = m.clone();
                                w.extend_from_slice(&[0, 0, 0]);
                                w.extend_from_slice(&u24(cr.len()));
                                w.extend_from_slice(&cr);
                                w
                            };
                            self.layer.transcript.extend_from_slice(&whole);
                            self.layer.send_msg_seq += 1;
                            for (off, part) in [(0, &cr[..3]), (3, &cr[3..])] {
                                let mut f = m.clone();
                                f.extend_from_slice(&u24(off));
                                f.extend_from_slice(&u24(part.len()));
                                f.extend_from_slice(part);
                                self.layer.record(CT_HANDSHAKE, &f);
                            }
                        }
                        self.layer.handshake(HT_SERVER_HELLO_DONE, &[], true);
                        send.push(self.layer.take());
                    }
                    HT_CERTIFICATE => {
                        self.layer.transcript.extend_from_slice(&m);
                        let (list, _) = vec_at(body, 0, 3)?;
                        let (first, _) = vec_at(list, 0, 3)?;
                        self.client_cert = first.to_vec();
                    }
                    HT_CLIENT_KEY_EXCHANGE => {
                        self.layer.transcript.extend_from_slice(&m);
                        let (point, _) = vec_at(body, 0, 1)?;
                        let peer = agreement::UnparsedPublicKey::new(
                            &agreement::ECDH_P256,
                            point.to_vec(),
                        );
                        let pms =
                            agreement::agree_ephemeral(self.private.take().unwrap(), &peer, |s| {
                                s.to_vec()
                            })
                            .map_err(|_| "a point off the curve")?;
                        self.master = master_secret(&pms, &self.client_random, &self.random);
                        let (cw, sw) = keys(&self.master, &self.client_random, &self.random);
                        self.layer.read = Some(cw);
                        self.layer.write = Some(sw);
                    }
                    HT_CERTIFICATE_VERIFY => {
                        let alg = u16_at(body, 0)?;
                        let (sig, _) = vec_at(body, 2, 2)?;
                        verify(&self.client_cert, alg, &self.layer.transcript, sig)?;
                        self.layer.transcript.extend_from_slice(&m);
                    }
                    HT_FINISHED => {
                        if self.ask_cert && self.client_cert.is_empty() {
                            return Err("the client sent no certificate".into());
                        }
                        let want = prf(&self.master, b"client finished", &self.layer.hash(), 12);
                        if body != want.as_slice() {
                            return Err("the client's Finished does not match".into());
                        }
                        self.layer.transcript.extend_from_slice(&m);
                        self.layer.change_cipher();
                        let fin = prf(&self.master, b"server finished", &self.layer.hash(), 12);
                        self.layer.handshake(HT_FINISHED, &fin, true);
                        send.push(self.layer.take());
                        let layer = std::mem::replace(&mut self.layer, Layer::new());
                        return Ok((
                            send,
                            Some(Session {
                                layer,
                                master: self.master.clone(),
                                client_random: self.client_random,
                                server_random: self.random,
                            }),
                        ));
                    }
                    ht => return Err(format!("handshake message {ht} out of turn")),
                }
            }
        }
        Ok((send, None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 5246's PRF with SHA-256, against the test vector circulated on the TLS list (and used by Go's tests).
    #[test]
    fn the_prf_matches_its_test_vector() {
        let secret = [
            0x9b, 0xbe, 0x43, 0x6b, 0xa9, 0x40, 0xf0, 0x17, 0xb1, 0x76, 0x52, 0x84, 0x9a, 0x71,
            0xdb, 0x35,
        ];
        let seed = [
            0xa0, 0xba, 0x9f, 0x93, 0x6c, 0xda, 0x31, 0x18, 0x27, 0xa6, 0xf7, 0x96, 0xff, 0xd5,
            0x19, 0x8c,
        ];
        let out = prf(&secret, b"test label", &seed, 100);
        assert_eq!(
            &out[..16],
            &[
                0xe3, 0xf2, 0x29, 0xba, 0x72, 0x7b, 0xe1, 0x7b, 0x8d, 0x12, 0x26, 0x20, 0x55, 0x7c,
                0xd4, 0x53
            ]
        );
        assert_eq!(out.len(), 100);
    }

    fn run(ask_cert: bool) -> (Session, Session) {
        let (mut c, mut to_server) = Client::start("Linux Laptop");
        let mut s = Server::new(ask_cert);
        let mut server_done = None;
        for _ in 0..6 {
            let (back, sd) = s.handle(&to_server).unwrap();
            server_done = server_done.or(sd);
            let mut next = Vec::new();
            for d in back {
                let (out, cd) = c.handle(&d).unwrap();
                if let Some(cs) = cd {
                    return (cs, server_done.unwrap());
                }
                next.extend(out);
            }
            to_server = next.concat();
        }
        panic!("the handshake did not end");
    }

    #[test]
    fn a_handshake_with_a_cookie_agrees_on_keys_both_ways() {
        for ask_cert in [false, true] {
            let (mut c, mut s) = run(ask_cert);
            assert_eq!(
                c.export(b"EXPORTER-test", 32),
                s.export(b"EXPORTER-test", 32)
            );
            let sealed = c.seal(b"source ready");
            assert!(!sealed.windows(12).any(|w| w == b"source ready"));
            assert_eq!(s.open(&sealed).unwrap(), b"source ready");
            let back = s.seal(b"pin response");
            assert_eq!(c.open(&back).unwrap(), b"pin response");
            let mut broken = back.clone();
            *broken.last_mut().unwrap() ^= 1;
            assert!(c.open(&broken).is_err());
        }
    }

    #[test]
    fn a_sink_with_a_wrong_signature_is_refused() {
        let (mut c, hello) = Client::start("Linux Laptop");
        let mut s = Server::new(false);
        let (hv, _) = s.handle(&hello).unwrap();
        let (again, _) = c.handle(&hv[0]).unwrap();
        let (mut flight, _) = s.handle(&again[0]).unwrap();
        // The last byte of the ServerKeyExchange's signature sits just before ServerHelloDone's record.
        let d = &mut flight[0];
        let done_record = d.len() - 13 - 12;
        d[done_record - 1] ^= 0x55;
        assert!(c.handle(d).is_err());
    }

    #[test]
    fn a_certificate_key_is_found() {
        let rng = SystemRandom::new();
        let id = Identity::new("Linux Laptop", &rng);
        let (oid, key) = cert_key(&id.cert).unwrap();
        assert_eq!(oid, OID_EC);
        assert_eq!(key.len(), 65);
        let sig = id.sign(b"hello", &rng);
        verify(&id.cert, ECDSA_SHA256, b"hello", &sig).unwrap();
        assert!(verify(&id.cert, ECDSA_SHA256, b"hellp", &sig).is_err());
    }

    #[test]
    fn a_certificate_length_of_many_bytes_is_refused_not_wrapped() {
        let rng = SystemRandom::new();
        let id = Identity::new("Linux Laptop", &rng);
        // The key's BIT STRING (03 42 00 04 ...) told as 2^64 - 1 bytes long: past the end only by wrapping.
        let at = id
            .cert
            .windows(4)
            .position(|w| w == [0x03, 0x42, 0x00, 0x04])
            .unwrap();
        let mut der = id.cert[..at + 1].to_vec();
        der.push(0x88);
        der.extend_from_slice(&[0xff; 8]);
        der.extend_from_slice(&id.cert[at + 2..]);
        assert!(cert_key(&der).is_err());
        // Four length bytes are still read.
        let mut der = id.cert[..at + 1].to_vec();
        der.extend_from_slice(&[0x84, 0, 0, 0, 0x42]);
        der.extend_from_slice(&id.cert[at + 2..]);
        assert_eq!(cert_key(&der).unwrap().1.len(), 65);
    }

    /// A handshake record of epoch 0 holding one fragment.
    fn fragment(ht: u8, len: usize, seq: u16, off: usize, frag: &[u8]) -> Vec<u8> {
        let mut body = vec![ht];
        body.extend_from_slice(&u24(len));
        body.extend_from_slice(&seq.to_be_bytes());
        body.extend_from_slice(&u24(off));
        body.extend_from_slice(&u24(frag.len()));
        body.extend_from_slice(frag);
        let mut d = vec![CT_HANDSHAKE, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0];
        d.extend_from_slice(&(body.len() as u16).to_be_bytes());
        d.extend_from_slice(&body);
        d
    }

    #[test]
    fn handshake_fragments_are_bounded() {
        let mut app = Vec::new();
        // A second fragment of the same message telling a larger length: refused, not written past the first's.
        let mut l = Layer::new();
        assert!(l
            .take_in(&fragment(1, 10, 0, 0, &[1, 2]), &mut app)
            .unwrap()
            .is_empty());
        assert!(l
            .take_in(&fragment(1, 1000, 0, 900, &[3, 4]), &mut app)
            .is_err());
        assert!(l
            .take_in(&fragment(2, 10, 0, 2, &[3, 4]), &mut app)
            .is_err());
        // A message of 16 MB is not made room for.
        let mut l = Layer::new();
        assert!(l
            .take_in(&fragment(1, 0xff_ffff, 0, 0, &[1]), &mut app)
            .is_err());
        assert!(l.partial.is_empty());
        // Messages far ahead are not kept.
        let mut l = Layer::new();
        for seq in 0..1000u16 {
            l.take_in(&fragment(1, 1000, seq + 1, 0, &[1]), &mut app)
                .unwrap();
        }
        assert!(l.partial.len() <= WINDOW as usize);
        // A message in two fragments still comes out whole.
        let mut l = Layer::new();
        assert!(l
            .take_in(&fragment(1, 4, 0, 2, &[3, 4]), &mut app)
            .unwrap()
            .is_empty());
        let done = l.take_in(&fragment(1, 4, 0, 0, &[1, 2]), &mut app).unwrap();
        assert_eq!(done.len(), 1);
        assert_eq!(&done[0].1[12..], &[1, 2, 3, 4]);
    }
}
