//! SRP-6a as HomeKit and AirPlay 2 pair with it (RFC 5054's way): the 3072-bit group of RFC 5054 appendix A,
//! g = 5, SHA-512, user "Pair-Setup", `k = H(N | PAD(g))`, `u = H(PAD(A) | PAD(B))`, `x = H(s | H(I ":" P))`,
//! `K = H(S)`, `M1 = H(H(N) xor H(g) | H(I) | s | A | B | K)`, `M2 = H(A | M1 | K)` (A, B, S unpadded there). That is
//! what OwnTone's pair_ap (pair_homekit.c, `srp_user_process_challenge`, `calculate_M`: csrp with `H_nn_pad` for k and
//! u) and pyatv (srptools, `SRPAuthHandler.step2`) do with real devices. The password is the code a device shows, the
//! AirPlay password, or 3939 for a transient pairing.
//!
//! The device's side is here too, for the fake receiver of the tests.

use num_bigint::BigUint;
use ring::digest;

pub struct Group {
    pub n: BigUint,
    pub g: BigUint,
    pub hash: &'static digest::Algorithm,
}

/// RFC 5054 appendix A, 3072 bits.
const N_3072: &str = "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74020BBEA63B139B22514A08798E3404DD\
EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7EDEE386BFB5A899FA5AE9F\
24117C4B1FE649286651ECE45B3DC2007CB8A163BF0598DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB9ED52907\
7096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3BE39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF69558\
17183995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7D\
B3970F85A6E1E4C7ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864D87602733EC86A64521F2B18177B200CBBE1\
17577A615D6C770988C0BAD946E208E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF";

pub fn group_3072() -> Group {
    Group {
        n: BigUint::parse_bytes(N_3072.as_bytes(), 16).unwrap(),
        g: BigUint::from(5u8),
        hash: &digest::SHA512,
    }
}

impl Group {
    fn len(&self) -> usize {
        self.n.to_bytes_be().len()
    }

    fn pad(&self, x: &BigUint) -> Vec<u8> {
        let b = x.to_bytes_be();
        let mut out = vec![0; self.len().saturating_sub(b.len())];
        out.extend_from_slice(&b);
        out
    }

    fn h(&self, parts: &[&[u8]]) -> Vec<u8> {
        let mut c = digest::Context::new(self.hash);
        for p in parts {
            c.update(p);
        }
        c.finish().as_ref().to_vec()
    }

    fn hn(&self, parts: &[&[u8]]) -> BigUint {
        BigUint::from_bytes_be(&self.h(parts))
    }

    pub fn k(&self) -> BigUint {
        self.hn(&[&self.n.to_bytes_be(), &self.pad(&self.g)])
    }

    pub fn u(&self, a: &BigUint, b: &BigUint) -> BigUint {
        self.hn(&[&self.pad(a), &self.pad(b)])
    }

    pub fn x(&self, salt: &[u8], user: &str, password: &[u8]) -> BigUint {
        let inner = self.h(&[user.as_bytes(), b":", password]);
        self.hn(&[salt, &inner])
    }

    fn m1(&self, user: &str, salt: &[u8], a: &BigUint, b: &BigUint, key: &[u8]) -> Vec<u8> {
        let hn = self.h(&[&self.n.to_bytes_be()]);
        let hg = self.h(&[&self.g.to_bytes_be()]);
        let xor: Vec<u8> = hn.iter().zip(&hg).map(|(x, y)| x ^ y).collect();
        let hi = self.h(&[user.as_bytes()]);
        self.h(&[&xor, &hi, salt, &a.to_bytes_be(), &b.to_bytes_be(), key])
    }

    fn m2(&self, a: &BigUint, m1: &[u8], key: &[u8]) -> Vec<u8> {
        self.h(&[&a.to_bytes_be(), m1, key])
    }
}

/// The pairing's outcome on our side: what we send in M3, what the device must prove in M4, and the shared key.
pub struct Client {
    pub a_pub: Vec<u8>,
    pub m1: Vec<u8>,
    m2: Vec<u8>,
    pub key: Vec<u8>,
}

impl Client {
    /// From the device's salt and B (M2), our private `a` (random) and the password.
    pub fn new(
        g: &Group,
        user: &str,
        password: &[u8],
        salt: &[u8],
        b_pub: &[u8],
        a_priv: &[u8],
    ) -> Result<Client, String> {
        let b = BigUint::from_bytes_be(b_pub);
        if (&b % &g.n) == BigUint::ZERO {
            return Err("the device sent a bad key".into());
        }
        let a = BigUint::from_bytes_be(a_priv);
        let big_a = g.g.modpow(&a, &g.n);
        let u = g.u(&big_a, &b);
        if u == BigUint::ZERO {
            return Err("the device sent a bad key".into());
        }
        let x = g.x(salt, user, password);
        let kgx = (g.k() * g.g.modpow(&x, &g.n)) % &g.n;
        let base = (&b + &g.n - kgx) % &g.n;
        let s = base.modpow(&(a + u * x), &g.n);
        let key = g.h(&[&s.to_bytes_be()]);
        let m1 = g.m1(user, salt, &big_a, &b, &key);
        let m2 = g.m2(&big_a, &m1, &key);
        Ok(Client {
            a_pub: big_a.to_bytes_be(),
            m1,
            m2,
            key,
        })
    }

    /// Whether the device's proof (M4) shows it knew the password.
    pub fn check(&self, m2: &[u8]) -> bool {
        self.m2.len() == m2.len() && self.m2.iter().zip(m2).fold(0u8, |d, (a, b)| d | (a ^ b)) == 0
    }
}

/// The device's side: its B for a verifier, then the check of the sender's proof.
#[cfg(test)]
pub struct Server {
    pub b_pub: Vec<u8>,
    b: BigUint,
    v: BigUint,
    salt: Vec<u8>,
}

#[cfg(test)]
impl Server {
    pub fn new(g: &Group, user: &str, password: &[u8], salt: &[u8], b_priv: &[u8]) -> Server {
        let v = g.g.modpow(&g.x(salt, user, password), &g.n);
        let b = BigUint::from_bytes_be(b_priv);
        let big_b = (g.k() * &v + g.g.modpow(&b, &g.n)) % &g.n;
        Server {
            b_pub: big_b.to_bytes_be(),
            b,
            v,
            salt: salt.to_vec(),
        }
    }

    /// The shared key and M2 when the sender's M1 is right, else None.
    pub fn verify(
        &self,
        g: &Group,
        user: &str,
        a_pub: &[u8],
        m1: &[u8],
    ) -> Option<(Vec<u8>, Vec<u8>)> {
        let a = BigUint::from_bytes_be(a_pub);
        let big_b = BigUint::from_bytes_be(&self.b_pub);
        let u = g.u(&a, &big_b);
        let s = (a.clone() * self.v.modpow(&u, &g.n)).modpow(&self.b, &g.n);
        let key = g.h(&[&s.to_bytes_be()]);
        (g.m1(user, &self.salt, &a, &big_b, &key) == m1).then(|| {
            let m2 = g.m2(&a, m1, &key);
            (key, m2)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(s: &str) -> BigUint {
        BigUint::parse_bytes(s.replace(char::is_whitespace, "").as_bytes(), 16).unwrap()
    }

    /// RFC 5054 appendix B: the 1024-bit group with SHA-1, I = "alice", P = "password123".
    #[test]
    fn rfc5054_test_vector() {
        let g = Group {
            n: n("EEAF0AB9 ADB38DD6 9C33F80A FA8FC5E8 60726187 75FF3C0B 9EA2314C 9C256576 D674DF74 96EA81D3 383B4813
                  D692C6E0 E0D5D8E2 50B98BE4 8E495C1D 6089DAD1 5DC7D7B4 6154D6B6 CE8EF4AD 69B15D49 82559B29 7BCF1885
                  C529F566 660E57EC 68EDBC3C 05726CC0 2FD4CBF4 976EAA9A FD5138FE 8376435B 9FC61D2F C0EB06E3"),
            g: BigUint::from(2u8),
            hash: &digest::SHA1_FOR_LEGACY_USE_ONLY,
        };
        let salt = n("BEB25379 D1A8581E B5A72767 3A2441EE").to_bytes_be();
        assert_eq!(g.k(), n("7556AA04 5AEF2CDD 07ABAF0F 665C3E81 8913186F"));
        assert_eq!(
            g.x(&salt, "alice", b"password123"),
            n("94B7555A ABE9127C C58CCF49 93DB6CF8 4D16C124")
        );
        let a = n("60975527 035CF2AD 1989806F 0407210B C81EDC04 E2762A56 AFD529DD DA2D4393");
        let b = n("E487CB59 D31AC550 471E81F0 0F6928E0 1DDA08E9 74A004F4 9E61F5D1 05284D20");
        let big_a = n("61D5E490 F6F1B795 47B0704C 436F523D D0E560F0 C64115BB 72557EC4 4352E890 3211C046 92272D8B 2D1A5358
            A2CF1B6E 0BFCF99F 921530EC 8E393561 79EAE45E 42BA92AE ACED8251 71E1E8B9 AF6D9C03 E1327F44 BE087EF0 6530E69F
            66615261 EEF54073 CA11CF58 58F0EDFD FE15EFEA B349EF5D 76988A36 72FAC47B 0769447B");
        let big_b = n("BD0C6151 2C692C0C B6D041FA 01BB152D 4916A1E7 7AF46AE1 05393011 BAF38964 DC46A067 0DD125B9 5A981652
            236F99D9 B681CBF8 7837EC99 6C6DA044 53728610 D0C6DDB5 8B318885 D7D82C7F 8DEB75CE 7BD4FBAA 37089E6F 9C6059F3
            88838E7A 00030B33 1EB76840 910440B1 B27AAEAE EB4012B7 D7665238 A8E3FB00 4B117B58");
        let s = n("B0DC82BA BCF30674 AE450C02 87745E79 90A3381F 63B387AA F271A10D 233861E3 59B48220 F7C4693C 9AE12B0A
            6F67809F 0876E2D0 13800D6C 41BB59B6 D5979B5C 00A172B4 A2A5903A 0BDCAF8A 709585EB 2AFAFA8F 3499B200 210DCC1F
            10EB3394 3CD67FC8 8A2F39A4 BE5BEC4E C0A3212D C346D7E4 74B29EDE 8A469FFE CA686E5A");
        assert_eq!(g.g.modpow(&a, &g.n), big_a);
        assert_eq!(
            g.u(&big_a, &big_b),
            n("CE38B959 3487DA98 554ED47D 70A7AE5F 462EF019")
        );
        let server = Server::new(&g, "alice", b"password123", &salt, &b.to_bytes_be());
        assert_eq!(server.b_pub, big_b.to_bytes_be());
        let c = Client::new(
            &g,
            "alice",
            b"password123",
            &salt,
            &big_b.to_bytes_be(),
            &a.to_bytes_be(),
        )
        .unwrap();
        assert_eq!(c.key, g.h(&[&s.to_bytes_be()]));
        let (key, m2) = server.verify(&g, "alice", &c.a_pub, &c.m1).unwrap();
        assert_eq!(key, c.key);
        assert!(c.check(&m2));
    }

    #[test]
    fn a_wrong_code_is_found_out_on_both_sides() {
        let g = group_3072();
        let salt = [3u8; 16];
        let server = Server::new(&g, "Pair-Setup", b"3939", &salt, &[0x42; 32]);
        let ok = Client::new(&g, "Pair-Setup", b"3939", &salt, &server.b_pub, &[0x17; 32]).unwrap();
        let (key, m2) = server.verify(&g, "Pair-Setup", &ok.a_pub, &ok.m1).unwrap();
        assert_eq!(key.len(), 64);
        assert!(ok.check(&m2));
        let wrong =
            Client::new(&g, "Pair-Setup", b"1234", &salt, &server.b_pub, &[0x17; 32]).unwrap();
        assert!(server
            .verify(&g, "Pair-Setup", &wrong.a_pub, &wrong.m1)
            .is_none());
        assert!(!wrong.check(&m2));
        assert!(Client::new(
            &g,
            "Pair-Setup",
            b"3939",
            &salt,
            &g.n.to_bytes_be(),
            &[1; 32]
        )
        .is_err());
    }
}
