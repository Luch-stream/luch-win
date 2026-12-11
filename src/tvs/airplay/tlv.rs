//! TLV8, the format of HomeKit's pairing messages (and AirPlay 2's `/pair-setup` and `/pair-verify` bodies): a type
//! byte, a length byte and up to 255 bytes; a longer value is split into items of the same type one after another,
//! joined again when read.

pub const METHOD: u8 = 0x00;
pub const IDENTIFIER: u8 = 0x01;
pub const SALT: u8 = 0x02;
pub const PUBLIC_KEY: u8 = 0x03;
pub const PROOF: u8 = 0x04;
pub const ENCRYPTED_DATA: u8 = 0x05;
pub const STATE: u8 = 0x06;
pub const ERROR: u8 = 0x07;
/// With `ERR_BACKOFF`: how many seconds the device refuses new tries (an integer, little endian).
pub const RETRY_DELAY: u8 = 0x08;
pub const SIGNATURE: u8 = 0x0a;
pub const FLAGS: u8 = 0x13;

/// `FLAGS`: pair for this session only, with the fixed code 3939 (no code shown, nothing stored).
pub const TRANSIENT: u8 = 0x10;

/// Error codes a device answers with (`ERROR`).
pub const ERR_AUTHENTICATION: u8 = 0x02;
pub const ERR_BACKOFF: u8 = 0x03;
pub const ERR_MAX_PEERS: u8 = 0x04;
pub const ERR_MAX_TRIES: u8 = 0x05;
pub const ERR_UNAVAILABLE: u8 = 0x06;
pub const ERR_BUSY: u8 = 0x07;

pub fn write(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (t, v) in items {
        if v.is_empty() {
            out.extend_from_slice(&[*t, 0]);
        }
        for chunk in v.chunks(255) {
            out.push(*t);
            out.push(chunk.len() as u8);
            out.extend_from_slice(chunk);
        }
    }
    out
}

/// The items of a message, in order, the parts of a long value joined.
pub fn read(b: &[u8]) -> Result<Vec<(u8, Vec<u8>)>, String> {
    let mut out: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut i = 0;
    let mut last_full = false;
    while i < b.len() {
        let (t, n) = (
            b[i],
            *b.get(i + 1).ok_or("pairing message cut short")? as usize,
        );
        let v = b.get(i + 2..i + 2 + n).ok_or("pairing message cut short")?;
        match out.last_mut() {
            Some((lt, lv)) if *lt == t && last_full => lv.extend_from_slice(v),
            _ => out.push((t, v.to_vec())),
        }
        last_full = n == 255;
        i += 2 + n;
    }
    Ok(out)
}

/// The value of type `t`, if there is one.
pub fn get(items: &[(u8, Vec<u8>)], t: u8) -> Option<&[u8]> {
    items
        .iter()
        .find(|(k, _)| *k == t)
        .map(|(_, v)| v.as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_values_are_split_and_joined() {
        let key = vec![0x5a; 384];
        let b = write(&[(STATE, &[1]), (PUBLIC_KEY, &key), (PROOF, &[9; 64])]);
        // As pyatv's write_tlv: 06 01 01, then 03 ff (255 bytes), 03 81 (129 bytes), then 04 40.
        assert_eq!(&b[..5], &[6, 1, 1, 3, 255]);
        assert_eq!(&b[5 + 255..5 + 257], &[3, 129]);
        assert_eq!(b.len(), 3 + 2 + 255 + 2 + 129 + 2 + 64);
        let items = read(&b).unwrap();
        assert_eq!(get(&items, STATE), Some(&[1u8][..]));
        assert_eq!(get(&items, PUBLIC_KEY), Some(&key[..]));
        assert_eq!(get(&items, PROOF).map(<[u8]>::len), Some(64));
        assert!(read(&[6, 2, 1]).is_err());
        // Two short values of one type stay two.
        assert_eq!(read(&[1, 1, 7, 1, 1, 8]).unwrap().len(), 2);
    }
}
