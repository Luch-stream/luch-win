//! Apple's binary property lists (`bplist00`), the bodies of AirPlay 2's RTSP: what `SETUP` sends and what `/info` and
//! `SETUP` answer. Only what AirPlay uses: booleans, integers, reals, strings, data, arrays and dictionaries (a date
//! or a UID in an answer reads as an integer).
//!
//! The format: the header, the objects one after another, a table of their offsets, and a 32-byte trailer saying how
//! wide an offset and an object reference are, how many objects there are, which one is the top and where the table
//! starts. Each object starts with a marker byte: its type in the high nibble and its size in the low one (15: the
//! size follows as an integer object).

/// One value of a property list. A dictionary keeps its keys in the order given.
#[derive(Clone, Debug, PartialEq)]
pub enum Plist {
    Bool(bool),
    Int(i128),
    Real(f64),
    Str(String),
    Data(Vec<u8>),
    Array(Vec<Plist>),
    Dict(Vec<(String, Plist)>),
}

impl Plist {
    /// A dictionary from pairs.
    pub fn dict<const N: usize>(items: [(&str, Plist); N]) -> Plist {
        Plist::Dict(items.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    }

    pub fn get(&self, key: &str) -> Option<&Plist> {
        match self {
            Plist::Dict(d) => d.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Plist::Int(i) => u64::try_from(*i).ok(),
            _ => None,
        }
    }

    /// An unsigned 64-bit quantity (a bit set, a clock id) that may come as a negative integer: its bits as they are.
    pub fn as_bits(&self) -> Option<u64> {
        match self {
            Plist::Int(i) => Some(*i as u64),
            _ => None,
        }
    }

    /// A number, integer or real.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Plist::Int(i) => Some(*i as f64),
            Plist::Real(r) => Some(*r),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Plist::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_data(&self) -> Option<&[u8]> {
        match self {
            Plist::Data(d) => Some(d),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Plist::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Plist]> {
        match self {
            Plist::Array(a) => Some(a),
            _ => None,
        }
    }
}

impl From<&str> for Plist {
    fn from(s: &str) -> Plist {
        Plist::Str(s.to_string())
    }
}

impl From<u64> for Plist {
    fn from(i: u64) -> Plist {
        Plist::Int(i as i128)
    }
}

impl From<f64> for Plist {
    fn from(r: f64) -> Plist {
        Plist::Real(r)
    }
}

impl From<bool> for Plist {
    fn from(b: bool) -> Plist {
        Plist::Bool(b)
    }
}

// ---------- writing ----------

/// The binary form of `top`.
pub fn encode(top: &Plist) -> Vec<u8> {
    // Every value is its own object (no sharing of equal ones): objects numbered depth first, parents before
    // children, as a reader expects nothing about the order anyway.
    let mut objects: Vec<Vec<u8>> = Vec::new();
    let count = count_objects(top);
    let ref_size = int_width(count as u64 - 1);
    add(top, &mut objects, ref_size);
    let mut out = b"bplist00".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for o in &objects {
        offsets.push(out.len() as u64);
        out.extend_from_slice(o);
    }
    let table_at = out.len() as u64;
    let offset_size = int_width(table_at);
    for off in offsets {
        out.extend_from_slice(&off.to_be_bytes()[8 - offset_size..]);
    }
    out.extend_from_slice(&[0; 6]);
    out.push(offset_size as u8);
    out.push(ref_size as u8);
    out.extend_from_slice(&(objects.len() as u64).to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&table_at.to_be_bytes());
    out
}

fn count_objects(p: &Plist) -> usize {
    match p {
        Plist::Array(a) => 1 + a.iter().map(count_objects).sum::<usize>(),
        Plist::Dict(d) => 1 + d.iter().map(|(_, v)| 1 + count_objects(v)).sum::<usize>(),
        _ => 1,
    }
}

/// Bytes needed for `n`: 1, 2, 4 or 8.
fn int_width(n: u64) -> usize {
    match n {
        0..=0xff => 1,
        0x100..=0xffff => 2,
        0x1_0000..=0xffff_ffff => 4,
        _ => 8,
    }
}

fn marker(kind: u8, len: usize, o: &mut Vec<u8>) {
    if len < 15 {
        o.push(kind << 4 | len as u8);
    } else {
        o.push(kind << 4 | 0xf);
        int_object(len as i128, o);
    }
}

fn int_object(i: i128, o: &mut Vec<u8>) {
    if (0..=0xffff_ffff).contains(&i) {
        let w = int_width(i as u64);
        o.push(0x10 | w.trailing_zeros() as u8);
        o.extend_from_slice(&(i as u64).to_be_bytes()[8 - w..]);
    } else if i64::try_from(i).is_ok() {
        o.push(0x13);
        o.extend_from_slice(&(i as i64).to_be_bytes());
    } else {
        o.push(0x14);
        o.extend_from_slice(&i.to_be_bytes());
    }
}

/// Appends `p` (and what it holds) to `objects`; returns its number.
fn add(p: &Plist, objects: &mut Vec<Vec<u8>>, ref_size: usize) -> usize {
    let me = objects.len();
    objects.push(Vec::new());
    let mut o = Vec::new();
    let refs = |ids: &[usize], o: &mut Vec<u8>| {
        for id in ids {
            o.extend_from_slice(&(*id as u64).to_be_bytes()[8 - ref_size..]);
        }
    };
    match p {
        Plist::Bool(b) => o.push(if *b { 0x09 } else { 0x08 }),
        Plist::Int(i) => int_object(*i, &mut o),
        Plist::Real(r) => {
            o.push(0x23);
            o.extend_from_slice(&r.to_be_bytes());
        }
        Plist::Str(s) if s.is_ascii() => {
            marker(5, s.len(), &mut o);
            o.extend_from_slice(s.as_bytes());
        }
        Plist::Str(s) => {
            let units: Vec<u16> = s.encode_utf16().collect();
            marker(6, units.len(), &mut o);
            for u in units {
                o.extend_from_slice(&u.to_be_bytes());
            }
        }
        Plist::Data(d) => {
            marker(4, d.len(), &mut o);
            o.extend_from_slice(d);
        }
        Plist::Array(a) => {
            let ids: Vec<usize> = a.iter().map(|v| add(v, objects, ref_size)).collect();
            marker(0xa, a.len(), &mut o);
            refs(&ids, &mut o);
        }
        Plist::Dict(d) => {
            let keys: Vec<usize> = d
                .iter()
                .map(|(k, _)| add(&Plist::Str(k.clone()), objects, ref_size))
                .collect();
            let values: Vec<usize> = d.iter().map(|(_, v)| add(v, objects, ref_size)).collect();
            marker(0xd, d.len(), &mut o);
            refs(&keys, &mut o);
            refs(&values, &mut o);
        }
    }
    objects[me] = o;
    me
}

// ---------- reading ----------

/// The value in a binary property list.
pub fn decode(b: &[u8]) -> Result<Plist, String> {
    if b.len() < 8 + 32 || !b.starts_with(b"bplist0") {
        return Err("not a binary property list".into());
    }
    let t = &b[b.len() - 32..];
    let offset_size = t[6] as usize;
    let ref_size = t[7] as usize;
    let count = be(&t[8..16]) as usize;
    let top = be(&t[16..24]) as usize;
    let table = be(&t[24..32]) as usize;
    if offset_size == 0 || ref_size == 0 || offset_size > 8 || ref_size > 8 {
        return Err("property list: bad trailer".into());
    }
    let r = Reader {
        b,
        offset_size,
        ref_size,
        count,
        table,
        // Each object is reached by a reference of at least one byte, unless one is shared: shared ones could
        // stand for 2^32 objects in 200 bytes (and /info is read before any pairing).
        budget: std::cell::Cell::new(b.len().saturating_mul(2).saturating_add(16).min(NODES_MAX)),
        // So too a shared string or data many times over: what is copied out is held to a few times the input.
        bytes: std::cell::Cell::new(b.len().saturating_mul(4).min(BYTES_MAX)),
    };
    r.object(top, 0)
}

fn be(b: &[u8]) -> u64 {
    b.iter().fold(0u64, |a, x| a << 8 | *x as u64)
}

/// The most objects a property list read is taken apart into.
const NODES_MAX: usize = 100_000;
/// The most bytes of strings and data copied out of one.
const BYTES_MAX: usize = 32 << 20;

struct Reader<'a> {
    b: &'a [u8],
    offset_size: usize,
    ref_size: usize,
    count: usize,
    table: usize,
    /// The objects that may still be read.
    budget: std::cell::Cell<usize>,
    /// The bytes of strings and data that may still be copied.
    bytes: std::cell::Cell<usize>,
}

impl Reader<'_> {
    fn slice(&self, at: usize, len: usize) -> Result<&[u8], String> {
        self.b
            .get(at..at.checked_add(len).ok_or("property list: too long")?)
            .ok_or_else(|| "property list: cut short".to_string())
    }

    /// `len` bytes more copied out, if the budget has them.
    fn spend(&self, len: usize) -> Result<(), String> {
        let left = self.bytes.get();
        if len > left {
            return Err("property list: too much to copy out".into());
        }
        self.bytes.set(left - len);
        Ok(())
    }

    fn offset(&self, id: usize) -> Result<usize, String> {
        if id >= self.count {
            return Err("property list: no such object".into());
        }
        let at = id
            .checked_mul(self.offset_size)
            .and_then(|o| o.checked_add(self.table))
            .ok_or("property list: no such object")?;
        Ok(be(self.slice(at, self.offset_size)?) as usize)
    }

    /// The `i`th reference of a list of them at `from`.
    fn reference(&self, from: usize, i: usize) -> Result<usize, String> {
        let at = i
            .checked_mul(self.ref_size)
            .and_then(|o| o.checked_add(from))
            .ok_or("property list: too long")?;
        Ok(be(self.slice(at, self.ref_size)?) as usize)
    }

    /// The size in a marker's low nibble, or the integer after it; and where the content starts.
    fn size(&self, at: usize) -> Result<(usize, usize), String> {
        let low = (self.slice(at, 1)?[0] & 0xf) as usize;
        if low < 15 {
            return Ok((low, at + 1));
        }
        let m = self.slice(at + 1, 1)?[0];
        if m >> 4 != 1 {
            return Err("property list: bad size".into());
        }
        let w = 1usize << (m & 0xf);
        Ok((be(self.slice(at + 2, w)?) as usize, at + 2 + w))
    }

    fn object(&self, id: usize, depth: usize) -> Result<Plist, String> {
        if depth > 32 {
            return Err("property list: nested too deep".into());
        }
        let left = self.budget.get();
        if left == 0 {
            return Err("property list: too many objects".into());
        }
        self.budget.set(left - 1);
        let at = self.offset(id)?;
        let m = self.slice(at, 1)?[0];
        Ok(match m >> 4 {
            0 => match m {
                0x08 => Plist::Bool(false),
                0x09 => Plist::Bool(true),
                _ => return Err(format!("property list: marker {m:#x}")),
            },
            1 | 3 | 8 => {
                // An integer, a date (seconds as a real, read as an integer) or a UID.
                let w = if m >> 4 == 8 {
                    (m & 0xf) as usize + 1
                } else {
                    1 << (m & 0xf)
                };
                if m >> 4 == 3 {
                    let d = self.slice(at + 1, 8)?;
                    Plist::Int(f64::from_be_bytes(d.try_into().unwrap()) as i128)
                } else {
                    let d = self.slice(at + 1, w)?;
                    match w {
                        8 => Plist::Int(i64::from_be_bytes(d.try_into().unwrap()) as i128),
                        16 => Plist::Int(i128::from_be_bytes(d.try_into().unwrap())),
                        _ => Plist::Int(be(d) as i128),
                    }
                }
            }
            2 => {
                let w = 1 << (m & 0xf);
                let d = self.slice(at + 1, w)?;
                Plist::Real(match w {
                    4 => f32::from_be_bytes(d.try_into().unwrap()) as f64,
                    8 => f64::from_be_bytes(d.try_into().unwrap()),
                    _ => return Err("property list: bad real".into()),
                })
            }
            4 => {
                let (n, from) = self.size(at)?;
                let d = self.slice(from, n)?;
                self.spend(n)?;
                Plist::Data(d.to_vec())
            }
            5 => {
                let (n, from) = self.size(at)?;
                let d = self.slice(from, n)?;
                self.spend(n)?;
                Plist::Str(String::from_utf8_lossy(d).into_owned())
            }
            6 => {
                let (n, from) = self.size(at)?;
                let d = self.slice(from, n.checked_mul(2).ok_or("property list: too long")?)?;
                self.spend(d.len())?;
                let units: Vec<u16> = d
                    .chunks(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                Plist::Str(String::from_utf16_lossy(&units))
            }
            0xa | 0xc => {
                let (n, from) = self.size(at)?;
                let mut a = Vec::with_capacity(n.min(1024));
                for i in 0..n {
                    a.push(self.object(self.reference(from, i)?, depth + 1)?);
                }
                Plist::Array(a)
            }
            0xd => {
                let (n, from) = self.size(at)?;
                let mut d = Vec::with_capacity(n.min(1024));
                for i in 0..n {
                    let k = self.reference(from, i)?;
                    let v =
                        self.reference(from, n.checked_add(i).ok_or("property list: too long")?)?;
                    let key = match self.object(k, depth + 1)? {
                        Plist::Str(s) => s,
                        _ => return Err("property list: a key that is no string".into()),
                    };
                    d.push((key, self.object(v, depth + 1)?));
                }
                Plist::Dict(d)
            }
            _ => return Err(format!("property list: marker {m:#x}")),
        })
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

    /// Python's plistlib (FMT_BINARY) wrote this for {"a": 1, "b": [True, False, 2.5], "c": b"\x01\x02",
    /// "d": "héllo", "e": 70000, "f": -1, "g": "x" * 20}.
    const PYTHON: &str = "62706c6973743030d70102030405060708090d0e0f101151615162516351645165516651671001a30a0b0c09082340040000000000004201\
        0265006800e9006c006c006f120001117013ffffffffffffffff5f101478787878787878787878787878787878787878780817191b1d1f21\
        2325272b2c2d36394449520000000000000101000000000000001200000000000000000000000000000069";

    #[test]
    fn reads_what_python_writes() {
        let p = decode(&hex(&PYTHON.replace(char::is_whitespace, ""))).unwrap();
        assert_eq!(p.get("a"), Some(&Plist::Int(1)));
        assert_eq!(
            p.get("b"),
            Some(&Plist::Array(vec![
                Plist::Bool(true),
                Plist::Bool(false),
                Plist::Real(2.5)
            ]))
        );
        assert_eq!(p.get("c"), Some(&Plist::Data(vec![1, 2])));
        assert_eq!(p.get("d"), Some(&Plist::Str("héllo".into())));
        assert_eq!(p.get("e").and_then(Plist::as_u64), Some(70000));
        assert_eq!(p.get("f"), Some(&Plist::Int(-1)));
        assert_eq!(p.get("g").and_then(Plist::as_str), Some(&*"x".repeat(20)));
    }

    #[test]
    fn writes_what_it_reads_back() {
        let streams = Plist::Array(vec![Plist::dict([
            ("audioFormat", 0x800u64.into()),
            ("ct", 1u64.into()),
            ("shk", Plist::Data(vec![7; 32])),
            ("isMedia", true.into()),
            ("name", "Ступенька".into()),
            ("big", Plist::Int(0xf842_885f_7175_0008)),
            ("neg", Plist::Int(-557_733_460_333_756_408)),
            ("r", Plist::Real(-0.25)),
        ])]);
        let mut many = Vec::new();
        for i in 0..300u64 {
            many.push((format!("k{i}"), Plist::from(i * 1000)));
        }
        for p in [
            Plist::dict([("streams", streams.clone())]),
            Plist::Dict(many),
            Plist::Data(vec![0xab; 70000]),
        ] {
            assert_eq!(decode(&encode(&p)).unwrap(), p);
        }
        // The layout plistlib writes for a small dict: header, markers, one-byte offsets and references.
        let b = encode(&Plist::dict([("a", 1u64.into())]));
        assert_eq!(&b[..8], b"bplist00");
        assert_eq!(&b[8..13], &[0xd1, 1, 2, 0x51, b'a']);
        assert_eq!(&b[13..15], &[0x10, 1]);
    }

    /// 31 arrays each holding the next one twice, then `true`: 2^31 objects when taken apart, in 140 bytes.
    fn doubling() -> Vec<u8> {
        let mut b = b"bplist00".to_vec();
        let mut offsets = Vec::new();
        for i in 0..31u8 {
            offsets.push(b.len() as u8);
            b.extend_from_slice(&[0xa2, i + 1, i + 1]);
        }
        offsets.push(b.len() as u8);
        b.push(0x09);
        let table = b.len();
        b.extend_from_slice(&offsets);
        let mut t = [0u8; 32];
        t[6] = 1;
        t[7] = 1;
        t[8..16].copy_from_slice(&32u64.to_be_bytes());
        t[24..32].copy_from_slice(&(table as u64).to_be_bytes());
        b.extend_from_slice(&t);
        b
    }

    #[test]
    fn shared_objects_do_not_multiply_without_end() {
        let b = doubling();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(decode(&b).is_err());
        });
        let refused = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("still reading after 5 s");
        assert!(refused);
        // Shared strings, as plistlib writes them, are still read.
        let list: Vec<Plist> = (0..2000).map(|_| "same".into()).collect();
        let p = Plist::Array(list.clone());
        assert_eq!(decode(&encode(&p)).unwrap(), p);
    }

    /// An array of `refs` references to one data of 1 MB.
    fn shared_data(refs: usize) -> Vec<u8> {
        let mut b = b"bplist00".to_vec();
        let array = b.len();
        b.push(0xaf);
        b.push(0x12);
        b.extend_from_slice(&(refs as u32).to_be_bytes());
        b.extend(std::iter::repeat_n(1u8, refs));
        let data = b.len();
        b.push(0x4f);
        b.push(0x12);
        b.extend_from_slice(&(1u32 << 20).to_be_bytes());
        b.extend(std::iter::repeat_n(0x55u8, 1 << 20));
        let table = b.len();
        b.extend_from_slice(&(array as u32).to_be_bytes());
        b.extend_from_slice(&(data as u32).to_be_bytes());
        let mut t = [0u8; 32];
        t[6] = 4;
        t[7] = 1;
        t[8..16].copy_from_slice(&2u64.to_be_bytes());
        t[24..32].copy_from_slice(&(table as u64).to_be_bytes());
        b.extend_from_slice(&t);
        b
    }

    #[test]
    fn one_shared_data_many_times_over_is_not_copied_without_end() {
        // 100 000 copies of 1 MB, and 50 000 (within the budget of objects: only the bytes stop it).
        for refs in [100_000, 50_000] {
            assert!(decode(&shared_data(refs)).is_err(), "{refs}");
        }
        // A few copies are read.
        match decode(&shared_data(3)).unwrap() {
            Plist::Array(a) => {
                assert_eq!(a.len(), 3);
                assert_eq!(a[2].as_data().map(<[u8]>::len), Some(1 << 20));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn offsets_past_the_end_of_memory_do_not_wrap() {
        let r = Reader {
            b: b"bplist00\x09",
            offset_size: 1,
            ref_size: 1,
            count: 4,
            table: usize::MAX,
            budget: std::cell::Cell::new(10),
            bytes: std::cell::Cell::new(10),
        };
        assert!(r.offset(1).is_err());
        assert!(r.reference(usize::MAX, 1).is_err());
    }

    #[test]
    fn rejects_what_is_not_one() {
        assert!(decode(b"<?xml version").is_err());
        let mut b = encode(&Plist::dict([("a", 1u64.into())]));
        let n = b.len();
        b[n - 9] = 0xff; // the table's offset points outside
        assert!(decode(&b).is_err());
    }
}
