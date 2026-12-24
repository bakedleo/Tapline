//! Minimal Apple binary property list ("bplist00") value with encoder and decoder.

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Plist {
    #[default]
    Null,
    Bool(bool),
    Integer(i64),
    /// Written as a 128-bit integer from 2^63 on, as Apple does.
    UInteger(u64),
    Real(f64),
    String(String),
    Data(Vec<u8>),
    Array(Vec<Plist>),
    /// In insertion order; of duplicate keys the first one counts.
    Dict(Vec<(String, Plist)>),
}

macro_rules! from {
    ($($source:ty => $variant:ident),* $(,)?) => {
        $(impl From<$source> for Plist {
            fn from(value: $source) -> Self {
                Self::$variant(value.into())
            }
        })*
    };
}

from!(bool => Bool, i32 => Integer, i64 => Integer, u16 => UInteger, u32 => UInteger, u64 => UInteger, f64 => Real,
    &str => String, String => String, Vec<u8> => Data, Vec<Plist> => Array);

static NULL: Plist = Plist::Null;

impl Plist {
    pub fn dict<const N: usize>(items: [(&str, Plist); N]) -> Self {
        Self::Dict(items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    }

    pub fn is_dict(&self) -> bool {
        matches!(self, Self::Dict(_))
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(v) => Some(*v),
            Self::Integer(v) => Some(*v != 0),
            Self::UInteger(v) => Some(*v != 0),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Bool(v) => Some(i64::from(*v)),
            Self::Integer(v) => Some(*v),
            Self::UInteger(v) => Some(*v as i64),
            Self::Real(v) => Some(*v as i64),
            _ => None,
        }
    }

    /// Negative integers wrap: clock ids are sent as signed or unsigned numbers.
    pub fn as_uint(&self) -> Option<u64> {
        match self {
            Self::Bool(v) => Some(u64::from(*v)),
            Self::Integer(v) => Some(*v as u64),
            Self::UInteger(v) => Some(*v),
            Self::Real(v) if *v >= 0.0 => Some(*v as u64),
            _ => None,
        }
    }

    pub fn as_real(&self) -> Option<f64> {
        match self {
            Self::Real(v) => Some(*v),
            Self::Integer(v) => Some(*v as f64),
            Self::UInteger(v) => Some(*v as f64),
            _ => None,
        }
    }

    /// The text, empty if it isn't one.
    pub fn as_str(&self) -> &str {
        if let Self::String(v) = self { v } else { "" }
    }

    /// The data, empty if it isn't any.
    pub fn as_data(&self) -> &[u8] {
        if let Self::Data(v) = self { v } else { &[] }
    }

    /// The array's items, empty if it isn't one.
    pub fn as_array(&self) -> &[Plist] {
        if let Self::Array(v) = self { v } else { &[] }
    }

    pub fn has(&self, key: &str) -> bool {
        self.find(key).is_some()
    }

    /// The dictionary's value, `Null` if there is none.
    pub fn get(&self, key: &str) -> &Plist {
        self.find(key).unwrap_or(&NULL)
    }

    fn find(&self, key: &str) -> Option<&Plist> {
        let Self::Dict(items) = self else { return None };
        items.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Sets a dictionary's value. Does nothing on other types.
    pub fn set(&mut self, key: &str, value: impl Into<Plist>) {
        if let Self::Dict(items) = self {
            match items.iter_mut().find(|(k, _)| k == key) {
                Some((_, old)) => *old = value.into(),
                None => items.push((key.to_owned(), value.into())),
            }
        }
    }

    pub fn to_binary(&self) -> Vec<u8> {
        Writer::write(self)
    }

    pub fn from_binary(data: &[u8]) -> Option<Self> {
        Reader::new(data)?.read_root()
    }
}

enum Node<'a> {
    Value(&'a Plist),
    Key(&'a str),
    /// The marker's type, the number of items and the references.
    Container(u8, usize, Vec<usize>),
}

struct Writer<'a> {
    nodes: Vec<Node<'a>>,
}

impl<'a> Writer<'a> {
    fn write(root: &'a Plist) -> Vec<u8> {
        let mut writer = Writer { nodes: Vec::new() };
        writer.collect(root);
        let count = writer.nodes.len();
        let ref_size = match count {
            ..0x100 => 1,
            0x100..0x1_0000 => 2,
            _ => 4,
        };
        let mut out = b"bplist00".to_vec();
        let mut offsets = Vec::with_capacity(count);
        for node in &writer.nodes {
            offsets.push(out.len() as u64);
            match node {
                Node::Value(value) => write_value(&mut out, value),
                Node::Key(key) => write_string(&mut out, key),
                Node::Container(kind, len, refs) => {
                    write_marker(&mut out, *kind, *len);
                    for r in refs {
                        append_be(&mut out, *r as u64, ref_size);
                    }
                }
            }
        }
        let offset_table = out.len() as u64;
        let offset_size = match offset_table {
            ..0x100 => 1,
            0x100..0x1_0000 => 2,
            0x1_0000..0x1_0000_0000 => 4,
            _ => 8,
        };
        for offset in offsets {
            append_be(&mut out, offset, offset_size);
        }
        out.extend_from_slice(&[0; 6]);
        out.extend_from_slice(&[offset_size as u8, ref_size as u8]);
        append_be(&mut out, count as u64, 8);
        append_be(&mut out, 0, 8);
        append_be(&mut out, offset_table, 8);
        out
    }

    fn collect(&mut self, value: &'a Plist) -> usize {
        let index = self.nodes.len();
        self.nodes.push(Node::Value(value));
        match value {
            Plist::Array(items) => {
                let refs = items.iter().map(|item| self.collect(item)).collect();
                self.nodes[index] = Node::Container(0xA0, items.len(), refs);
            }
            Plist::Dict(items) => {
                let first = self.nodes.len();
                self.nodes.extend(items.iter().map(|(key, _)| Node::Key(key)));
                let mut refs: Vec<usize> = (first..self.nodes.len()).collect();
                refs.extend(items.iter().map(|(_, item)| self.collect(item)).collect::<Vec<_>>());
                self.nodes[index] = Node::Container(0xD0, items.len(), refs);
            }
            _ => {}
        }
        index
    }
}

fn append_be(out: &mut Vec<u8>, value: u64, bytes: usize) {
    out.extend_from_slice(&value.to_be_bytes()[8 - bytes..]);
}

fn write_marker(out: &mut Vec<u8>, kind: u8, count: usize) {
    if count < 15 {
        out.push(kind | count as u8);
    } else {
        out.push(kind | 0x0F);
        write_uint(out, count as u64);
    }
}

fn write_uint(out: &mut Vec<u8>, value: u64) {
    let (marker, bytes) = match value {
        ..0x100 => (0x10, 1),
        0x100..0x1_0000 => (0x11, 2),
        0x1_0000..0x1_0000_0000 => (0x12, 4),
        0x1_0000_0000..0x8000_0000_0000_0000 => (0x13, 8),
        _ => {
            // 128 bits: a 64-bit number would be negative
            out.push(0x14);
            append_be(out, 0, 8);
            append_be(out, value, 8);
            return;
        }
    };
    out.push(marker);
    append_be(out, value, bytes);
}

fn write_string(out: &mut Vec<u8>, text: &str) {
    if text.is_ascii() {
        write_marker(out, 0x50, text.len());
        out.extend_from_slice(text.as_bytes());
    } else {
        write_marker(out, 0x60, text.encode_utf16().count());
        out.extend(text.encode_utf16().flat_map(u16::to_be_bytes));
    }
}

fn write_value(out: &mut Vec<u8>, value: &Plist) {
    match value {
        Plist::Bool(v) => out.push(if *v { 0x09 } else { 0x08 }),
        Plist::Integer(v) if *v < 0 => {
            out.push(0x13);
            append_be(out, *v as u64, 8);
        }
        Plist::Integer(v) => write_uint(out, *v as u64),
        Plist::UInteger(v) => write_uint(out, *v),
        Plist::Real(v) => {
            out.push(0x23);
            append_be(out, v.to_bits(), 8);
        }
        Plist::String(v) => write_string(out, v),
        Plist::Data(v) => {
            write_marker(out, 0x40, v.len());
            out.extend_from_slice(v);
        }
        // (containers have their own nodes)
        Plist::Null | Plist::Array(_) | Plist::Dict(_) => out.push(0x00),
    }
}

/// Upper limit of decoded values (real plists have a few hundred at most).
const MAX_NODES: u64 = 64 * 1024;
const MAX_DEPTH: u32 = 32;

struct Reader<'a> {
    /// The objects: everything before the offset table.
    objects: &'a [u8],
    offsets: &'a [u8],
    offset_size: usize,
    ref_size: usize,
    top: u64,
    /// Objects may be referenced several times: the total work is limited, so that a small malicious plist
    /// can't expand exponentially.
    node_budget: u64,
    byte_budget: u64,
}

/// Big-endian number of up to 8 bytes.
fn read_be(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |value, b| (value << 8) | u64::from(*b))
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        let (body, trailer) = data.split_last_chunk::<32>()?;
        if !body.starts_with(b"bplist00") {
            return None;
        }
        let (offset_size, ref_size) = (usize::from(trailer[6]), usize::from(trailer[7]));
        let count = usize::try_from(read_be(&trailer[8..16])).ok()?;
        let top = read_be(&trailer[16..24]);
        let table = usize::try_from(read_be(&trailer[24..32])).ok()?;
        if !(1..=8).contains(&offset_size) || !(1..=8).contains(&ref_size) || top >= count as u64 {
            return None;
        }
        let (objects, offsets) = body.split_at_checked(table)?;
        let len = data.len() as u64;
        Some(Self {
            objects,
            offsets: offsets.get(..count.checked_mul(offset_size)?)?,
            offset_size,
            ref_size,
            top,
            node_budget: (4 * len + 64).min(MAX_NODES),
            byte_budget: 4 * len + 64 * 1024,
        })
    }

    fn read_root(mut self) -> Option<Plist> {
        self.read_object(self.top, 0)
    }

    /// What follows the object's marker, and the marker.
    fn object(&self, index: u64) -> Option<(u8, &'a [u8])> {
        let start = usize::try_from(index).ok()?.checked_mul(self.offset_size)?;
        let offset = read_be(self.offsets.get(start..start.checked_add(self.offset_size)?)?);
        // (not within the header)
        let offset = usize::try_from(offset).ok().filter(|o| *o >= 8)?;
        let (marker, rest) = self.objects.get(offset..)?.split_first()?;
        Some((*marker, rest))
    }

    fn take_bytes(&mut self, count: usize) -> Option<()> {
        self.byte_budget = self.byte_budget.checked_sub(count as u64)?;
        Some(())
    }

    fn read_object(&mut self, index: u64, depth: u32) -> Option<Plist> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.node_budget = self.node_budget.checked_sub(1)?;
        let (marker, rest) = self.object(index)?;
        let low = usize::from(marker & 0x0F);
        Some(match marker & 0xF0 {
            0x00 => match marker {
                0x08 => Plist::Bool(false),
                0x09 => Plist::Bool(true),
                _ => Plist::Null,
            },
            0x10 => match rest.get(..1 << low)? {
                b if b.len() == 16 => Plist::UInteger(read_be(&b[8..])),
                b if b.len() <= 8 => Plist::Integer(read_be(b) as i64),
                _ => return None,
            },
            // a date (seconds since 2001) is treated as a real
            0x20 | 0x30 => match rest.get(..1 << low)? {
                b if b.len() == 4 => Plist::Real(f64::from(f32::from_bits(read_be(b) as u32))),
                b if b.len() == 8 => Plist::Real(f64::from_bits(read_be(b))),
                _ => return None,
            },
            0x40 => {
                let (count, rest) = read_count(low, rest)?;
                let bytes = rest.get(..count)?;
                self.take_bytes(count)?;
                Plist::Data(bytes.to_vec())
            }
            0x50 => {
                let (count, rest) = read_count(low, rest)?;
                let bytes = rest.get(..count)?;
                self.take_bytes(count)?;
                Plist::String(String::from_utf8_lossy(bytes).into_owned())
            }
            0x60 => {
                let (count, rest) = read_count(low, rest)?;
                let bytes = rest.get(..count.checked_mul(2)?)?;
                self.take_bytes(count * 3)?;
                let units = bytes.as_chunks::<2>().0.iter().map(|b| u16::from_be_bytes(*b));
                Plist::String(
                    char::decode_utf16(units).map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)).collect(),
                )
            }
            0x80 => Plist::UInteger(read_be(rest.get(..low + 1).filter(|b| b.len() <= 8)?)),
            0xA0 | 0xC0 => {
                let (count, rest) = read_count(low, rest)?;
                let refs = rest.get(..count.checked_mul(self.ref_size)?)?;
                let mut items = Vec::new();
                for r in refs.chunks_exact(self.ref_size) {
                    items.push(self.read_object(read_be(r), depth + 1)?);
                }
                Plist::Array(items)
            }
            0xD0 => {
                let (count, rest) = read_count(low, rest)?;
                let size = count.checked_mul(self.ref_size)?;
                let (keys, rest) = rest.split_at_checked(size)?;
                let values = rest.get(..size)?;
                let mut items = Vec::new();
                for (k, v) in keys.chunks_exact(self.ref_size).zip(values.chunks_exact(self.ref_size)) {
                    let Plist::String(key) = self.read_object(read_be(k), depth + 1)? else { return None };
                    items.push((key, self.read_object(read_be(v), depth + 1)?));
                }
                Plist::Dict(items)
            }
            _ => return None,
        })
    }
}

/// The number of items: in the marker's low bits, or as an integer after it.
fn read_count(low: usize, rest: &[u8]) -> Option<(usize, &[u8])> {
    if low != 0x0F {
        return Some((low, rest));
    }
    let (marker, rest) = rest.split_first()?;
    if marker & 0xF0 != 0x10 {
        return None;
    }
    let (bytes, rest) = rest.split_at_checked(1 << (marker & 0x0F))?;
    (bytes.len() <= 8).then_some(())?;
    Some((usize::try_from(read_be(bytes)).ok()?, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trailer(count: u8, table: u8) -> [u8; 32] {
        let mut t = [0; 32];
        (t[6], t[7], t[15], t[31]) = (1, 1, count, table);
        t
    }

    #[test]
    fn round_trip() {
        let dict = Plist::dict([
            ("bool", true.into()),
            ("small", Plist::Integer(42)),
            ("negative", Plist::Integer(-5)),
            ("big", Plist::UInteger(0x18340405C4A00)),
            ("huge", Plist::UInteger(0xF7FE018E00E00000)),
            ("real", (-18.5).into()),
            ("string", "hello".into()),
            ("unicode", "Кухня 🎵".into()),
            ("long", "x".repeat(300).into()),
            ("data", vec![0u8, 1, 2, 255].into()),
            ("streams", vec![Plist::dict([("type", 103.into())]), "x".into()].into()),
        ]);
        let binary = dict.to_binary();
        assert!(binary.starts_with(b"bplist00"));
        let parsed = Plist::from_binary(&binary).unwrap();
        assert_eq!(parsed.get("bool").as_bool(), Some(true));
        assert_eq!(parsed.get("small").as_int(), Some(42));
        assert_eq!(parsed.get("negative").as_int(), Some(-5));
        assert_eq!(parsed.get("big").as_uint(), Some(0x18340405C4A00));
        assert_eq!(parsed.get("huge").as_uint(), Some(0xF7FE018E00E00000));
        assert_eq!(parsed.get("real").as_real(), Some(-18.5));
        assert_eq!(parsed.get("string").as_str(), "hello");
        assert_eq!(parsed.get("unicode").as_str(), "Кухня 🎵");
        assert_eq!(parsed.get("long").as_str().len(), 300);
        assert_eq!(parsed.get("data").as_data(), [0, 1, 2, 255]);
        assert_eq!(parsed.get("streams").as_array().len(), 2);
        assert_eq!(parsed.get("streams").as_array()[0].get("type").as_int(), Some(103));
        assert_eq!(parsed.get("streams").as_array()[1].as_str(), "x");
        assert_eq!(*parsed.get("missing"), Plist::Null);

        // damaged data must never do more than fail
        for i in 0..binary.len() {
            let mut damaged = binary.clone();
            damaged[i] ^= 0xFF;
            let _ = Plist::from_binary(&damaged);
            let _ = Plist::from_binary(&binary[..i]);
        }
        assert_eq!(Plist::from_binary(b"bplist00garbage"), None);
    }

    #[test]
    fn rejects_exponential_expansion() {
        // arrays referencing the next object twice: 2^31 values if they were expanded without limit
        let mut data = b"bplist00".to_vec();
        let mut offsets = Vec::new();
        for i in 1..32 {
            offsets.push(data.len() as u8);
            data.extend_from_slice(&[0xA2, i, i]);
        }
        offsets.push(data.len() as u8);
        data.extend_from_slice(&[0x10, 0x01]);
        let table = data.len() as u8;
        data.extend_from_slice(&offsets);
        data.extend_from_slice(&trailer(32, table));
        assert_eq!(Plist::from_binary(&data), None);
    }

    #[test]
    fn dictionaries() {
        let mut dict = Plist::dict([]);
        for i in 0..3000 {
            dict.set(&format!("key{i}"), i);
        }
        let parsed = Plist::from_binary(&dict.to_binary()).unwrap();
        assert!(matches!(&parsed, Plist::Dict(items) if items.len() == 3000));
        assert_eq!(parsed.get("key0").as_int(), Some(0));
        assert_eq!(parsed.get("key2999").as_int(), Some(2999));

        // duplicate keys: the first one wins
        let mut data = b"bplist00".to_vec();
        data.extend_from_slice(&[0xD2, 1, 1, 2, 3, 0x51, b'a', 0x10, 1, 0x10, 2, 8, 13, 15, 17]);
        data.extend_from_slice(&trailer(4, 19));
        assert_eq!(Plist::from_binary(&data).unwrap().get("a").as_int(), Some(1));
        // a key which isn't a string
        data[9] = 2;
        assert_eq!(Plist::from_binary(&data), None);
    }
}
