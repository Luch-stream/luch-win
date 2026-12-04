//! Cast Streaming's frame encryption: AES-128 in counter mode, the key and the IV mask from the OFFER. Every frame
//! starts its own counter at the mask with the frame id XORed into bytes 8..12, big-endian (Open Screen's
//! `FrameCrypto::Crypt`); the 128-bit counter then counts up one per block. Counter mode is its own inverse, so the
//! fake receiver decrypts with the same call.
//!
//! The block cipher is RustCrypto's `aes` (luchd uses libavutil's, which this program does not link off Windows).

use aes::cipher::{BlockEncrypt, KeyInit};

/// One stream's cipher.
pub struct FrameCipher {
    aes: aes::Aes128,
    mask: [u8; 16],
}

impl FrameCipher {
    pub fn new(key: [u8; 16], mask: [u8; 16]) -> Self {
        FrameCipher {
            aes: aes::Aes128::new(&key.into()),
            mask,
        }
    }

    /// Encrypts (or decrypts) `data` in place as frame `frame_id`.
    pub fn apply(&mut self, frame_id: u32, data: &mut [u8]) {
        let mut start = self.mask;
        for (b, id) in start[8..12].iter_mut().zip(frame_id.to_be_bytes()) {
            *b ^= id;
        }
        let first = u128::from_be_bytes(start);
        let blocks = data.len().div_ceil(16);
        let mut stream = Vec::with_capacity(blocks * 16);
        for i in 0..blocks {
            stream.extend_from_slice(&first.wrapping_add(i as u128).to_be_bytes());
        }
        for block in stream.as_chunks_mut::<16>().0 {
            self.aes.encrypt_block(block.into());
        }
        for (d, k) in data.iter_mut().zip(stream) {
            *d ^= k;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex<const N: usize>(s: &str) -> [u8; N] {
        let mut out = [0; N];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    }

    /// NIST SP 800-38A, F.5.1 CTR-AES128.Encrypt: frame 0 leaves the mask as the initial counter block.
    #[test]
    fn frame_zero_is_the_nist_counter_mode_vector() {
        let mut c = FrameCipher::new(
            hex("2b7e151628aed2a6abf7158809cf4f3c"),
            hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff"),
        );
        let plain: [u8; 64] = hex(concat!(
            "6bc1bee22e409f96e93d7e117393172a",
            "ae2d8a571e03ac9c9eb76fac45af8e51",
            "30c81c46a35ce411e5fbc1191a0a52ef",
            "f69f2445df4f9b17ad2b417be66c3710"
        ));
        let mut data = plain;
        c.apply(0, &mut data);
        let want: [u8; 64] = hex(concat!(
            "874d6191b620e3261bef6864990db6ce",
            "9806f66b7970fdff8617187bb9fffdff",
            "5ae4df3edbd5d35e5b4f09020db03eab",
            "1e031dda2fbe03d1792170a0f3009cee"
        ));
        assert_eq!(data, want);
        // Block 2's counter (..fdff00) carried from the last byte into the one before: a 128-bit count.
        c.apply(0, &mut data);
        assert_eq!(data, plain);
        // A part of a block (the last of a frame) uses the start of its key stream.
        let mut short = plain[..20].to_vec();
        c.apply(0, &mut short);
        assert_eq!(short, want[..20]);
    }

    /// The frame id is XORed into bytes 8..12 of the mask: frame 0x01020304 with a mask is frame 0 with the mask
    /// changed there.
    #[test]
    fn the_frame_id_moves_the_counter() {
        let key = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let mask: [u8; 16] = hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff");
        let mut moved = mask;
        moved[8..12]
            .iter_mut()
            .zip([1u8, 2, 3, 4])
            .for_each(|(b, x)| *b ^= x);
        let (mut a, mut b) = ([0u8; 40], [0u8; 40]);
        FrameCipher::new(key, mask).apply(0x0102_0304, &mut a);
        FrameCipher::new(key, moved).apply(0, &mut b);
        assert_eq!(a, b);
        let mut c = [0u8; 40];
        FrameCipher::new(key, mask).apply(1, &mut c);
        assert_ne!(a, c);
    }
}
