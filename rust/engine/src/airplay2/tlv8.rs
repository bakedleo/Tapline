//! HomeKit style TLV8 container (values longer than 255 bytes are split into fragments).

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TlvType {
    Method = 0,
    Identifier = 1,
    Salt = 2,
    PublicKey = 3,
    Proof = 4,
    EncryptedData = 5,
    State = 6,
    Error = 7,
    Signature = 10,
    Permissions = 11,
    Flags = 19,
    Separator = 255,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum TlvError {
    Unknown = 1,
    Authentication = 2,
    Backoff = 3,
    MaxPeers = 4,
    Busy = 7,
}

#[derive(Default, Debug)]
pub struct Tlv8 {
    items: Vec<(u8, Vec<u8>)>,
}

impl Tlv8 {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, kind: TlvType, value: impl Into<Vec<u8>>) -> Self {
        self.items.push((kind as u8, value.into()));
        self
    }

    pub fn with_byte(self, kind: TlvType, value: u8) -> Self {
        self.with(kind, [value])
    }

    pub fn get(&self, kind: TlvType) -> Option<&[u8]> {
        self.items.iter().find(|(k, _)| *k == kind as u8).map(|(_, v)| v.as_slice())
    }

    /// The value of an item that is exactly one byte long.
    pub fn byte(&self, kind: TlvType) -> Option<u8> {
        match self.get(kind) {
            Some([value]) => Some(*value),
            _ => None,
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (kind, value) in &self.items {
            if value.is_empty() {
                out.extend_from_slice(&[*kind, 0]);
            }
            for chunk in value.chunks(255) {
                out.extend_from_slice(&[*kind, chunk.len() as u8]);
                out.extend_from_slice(chunk);
            }
        }
        out
    }

    pub fn decode(mut data: &[u8]) -> Option<Self> {
        let mut items: Vec<(u8, Vec<u8>)> = Vec::new();
        let mut last_chunk = 0;
        while !data.is_empty() {
            let (&[kind, len], rest) = data.split_first_chunk::<2>()?;
            let (chunk, rest) = rest.split_at_checked(usize::from(len))?;
            match items.last_mut() {
                // a fragment continues the previous item if the type repeats after a full chunk
                Some((last_kind, value)) if *last_kind == kind && last_chunk == 255 => {
                    value.extend_from_slice(chunk)
                }
                _ => items.push((kind, chunk.to_vec())),
            }
            last_chunk = len;
            data = rest;
        }
        Some(Self { items })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmentation() {
        let large: Vec<u8> = (0..700).map(|i| i as u8).collect();
        let encoded = Tlv8::new()
            .with_byte(TlvType::State, 3)
            .with(TlvType::PublicKey, large.clone())
            .with(TlvType::Proof, [1, 2, 3])
            .encode();
        // 700 bytes need 3 fragments
        assert_eq!(encoded.len(), 3 + (2 * 3 + 700) + 5);

        let decoded = Tlv8::decode(&encoded).unwrap();
        assert_eq!(decoded.byte(TlvType::State), Some(3));
        assert_eq!(decoded.get(TlvType::PublicKey), Some(large.as_slice()));
        assert_eq!(decoded.get(TlvType::Proof), Some(&[1, 2, 3][..]));
        assert_eq!(decoded.get(TlvType::Salt), None);

        // truncated data
        assert!(Tlv8::decode(&encoded[..10]).is_none());
    }
}
