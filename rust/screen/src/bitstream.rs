//! H.264 as AirPlay sends it (units with their length in front, the parameter sets in an avcC) made into what
//! a decoder takes: units after start codes. Everything here comes from the network.

const START_CODE: [u8; 4] = [0, 0, 0, 1];
/// Real ones have less than 100 bytes.
const MAX_PARAMETERS: usize = 16 * 1024;

/// What an SPS says about pictures which are shown in another order than they come in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// so many may have to wait
    Told(u32),
    Untold,
    /// it can't be read
    Unknown,
}

/// The parameter sets of an avcC with start codes, and what they said about the order: now they say that
/// nothing has to wait. None: it can't be used.
pub fn parameters(avcc: &[u8]) -> Option<(Vec<u8>, Order)> {
    if avcc.len() > MAX_PARAMETERS || avcc.first() != Some(&1) {
        return None;
    }
    let mut order = Order::Unknown;
    let mut out = Vec::with_capacity(avcc.len() + 64);
    let mut rest = avcc.get(5..)?;
    // the SPS, then the PPS
    for (mask, kind) in [(0x1F, 7), (0xFF, 8)] {
        let (count, mut after) = rest.split_first()?;
        let mut found = false;
        for _ in 0..count & mask {
            let (length, data) = after.split_first_chunk::<2>()?;
            let (unit, next) = data.split_at_checked(usize::from(u16::from_be_bytes(*length)))?;
            if unit.first()? & 0x1F == kind {
                out.extend(START_CODE);
                if let Some((changed, before)) = without_reordering(unit).filter(|_| kind == 7) {
                    order = before;
                    out.extend(changed);
                } else {
                    out.extend(unit);
                }
                found = true;
            }
            after = next;
        }
        if !found {
            return None;
        }
        rest = after;
    }
    Some((out, order))
}

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn bit(&mut self) -> Option<bool> {
        let byte = self.data.get(self.at / 8)?;
        let bit = byte >> (7 - self.at % 8) & 1 != 0;
        self.at += 1;
        Some(bit)
    }

    fn skip(&mut self, count: usize) -> Option<()> {
        self.at += count;
        (self.at <= self.data.len() * 8).then_some(())
    }

    /// Exp-Golomb.
    fn number(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.bit()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        let mut value = 1u32;
        for _ in 0..zeros {
            value = value << 1 | u32::from(self.bit()?);
        }
        Some(value - 1)
    }

    /// The same number with a sign.
    fn signed(&mut self) -> Option<i64> {
        let value = i64::from(self.number()?);
        Some(if value % 2 == 0 { -(value / 2) } else { value / 2 + 1 })
    }

    /// The timing of a buffer that nobody has.
    fn skip_buffer_model(&mut self) -> Option<()> {
        let count = self.number()?;
        self.skip(8)?;
        for _ in 0..=count.min(31) {
            self.number()?;
            self.number()?;
            self.skip(1)?;
        }
        self.skip(20)
    }
}

#[derive(Default)]
struct Writer {
    out: Vec<u8>,
    count: usize,
}

impl Writer {
    fn bit(&mut self, bit: bool) {
        if self.count.is_multiple_of(8) {
            self.out.push(0);
        }
        if let Some(last) = self.out.last_mut().filter(|_| bit) {
            *last |= 0x80 >> (self.count % 8);
        }
        self.count += 1;
    }

    fn number(&mut self, value: u32) {
        let value = u64::from(value) + 1;
        let length = 64 - value.leading_zeros();
        for _ in 1..length {
            self.bit(false);
        }
        for i in (0..length).rev() {
            self.bit(value >> i & 1 != 0);
        }
    }
}

/// A decoder keeps a picture until it knows that none has to go before it, and a picture that isn't followed by
/// another one stays there: the screen would lag behind by one. A live screen comes in order. This says so
/// (max_num_reorder_frames 0), whatever was said before. None: the SPS can't be read. (The syntax: ITU-T H.264,
/// 7.3.2.1.1 and E.1.1.)
fn without_reordering(sps: &[u8]) -> Option<(Vec<u8>, Order)> {
    let mut plain = Vec::with_capacity(sps.len());
    let mut zeros = 0;
    for byte in sps {
        // (the 3 which keeps start codes out of the data)
        if zeros >= 2 && *byte == 3 {
            zeros = 0;
            continue;
        }
        zeros = if *byte == 0 { zeros + 1 } else { 0 };
        plain.push(*byte);
    }
    let mut bits = Bits { data: &plain, at: 8 };
    let profile = *plain.get(1)?;
    bits.skip(24)?;
    bits.number()?;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        let chroma = bits.number()?;
        if chroma == 3 {
            bits.skip(1)?;
        }
        bits.number()?;
        bits.number()?;
        bits.skip(1)?;
        if bits.bit()? {
            for list in 0..if chroma == 3 { 12 } else { 8 } {
                if !bits.bit()? {
                    continue;
                }
                let (mut last, mut next) = (8i64, 8i64);
                for _ in 0..if list < 6 { 16 } else { 64 } {
                    if next != 0 {
                        next = (last + bits.signed()?).rem_euclid(256);
                    }
                    last = if next == 0 { last } else { next };
                }
            }
        }
    }
    bits.number()?;
    match bits.number()? {
        0 => {
            bits.number()?;
        }
        1 => {
            bits.skip(1)?;
            bits.signed()?;
            bits.signed()?;
            for _ in 0..bits.number()?.min(255) {
                bits.signed()?;
            }
        }
        _ => {}
    }
    let mut order = Order::Untold;
    let references = bits.number()?;
    bits.skip(1)?;
    bits.number()?;
    bits.number()?;
    if !bits.bit()? {
        bits.skip(1)?;
    }
    bits.skip(1)?;
    if bits.bit()? {
        for _ in 0..4 {
            bits.number()?;
        }
    }
    let before = bits.at;
    let mut out = Writer::default();
    let copy = |out: &mut Writer, from: usize, to: usize| {
        let mut source = Bits { data: &plain, at: from };
        (from..to).try_for_each(|_| source.bit().map(|bit| out.bit(bit)))
    };
    copy(&mut out, 0, before)?;
    out.bit(true);
    if bits.bit()? {
        let from = bits.at;
        // the shape of the dots
        if bits.bit()? {
            let is_told = (0..8).try_fold(0, |v, _| bits.bit().map(|bit| v << 1 | u32::from(bit)))? == 255;
            bits.skip(if is_told { 32 } else { 0 })?;
        }
        if bits.bit()? {
            bits.skip(1)?;
        }
        if bits.bit()? {
            bits.skip(4)?;
            if bits.bit()? {
                bits.skip(24)?;
            }
        }
        if bits.bit()? {
            bits.number()?;
            bits.number()?;
        }
        if bits.bit()? {
            bits.skip(65)?;
        }
        let first = bits.bit()?;
        if first {
            bits.skip_buffer_model()?;
        }
        let second = bits.bit()?;
        if second {
            bits.skip_buffer_model()?;
        }
        if first || second {
            bits.skip(1)?;
        }
        bits.skip(1)?;
        copy(&mut out, from, bits.at)?;
        if bits.bit()? {
            bits.skip(1)?;
            for _ in 0..4 {
                bits.number()?;
            }
            order = Order::Told(bits.number()?);
        }
    } else {
        (0..8).for_each(|_| out.bit(false));
    }
    // the restriction, with what holds without it; then no reordering
    out.bit(true);
    out.bit(true);
    for value in [2, 1, 15, 15, 0, references.clamp(1, 16)] {
        out.number(value);
    }
    out.bit(true);

    let mut escaped = Vec::with_capacity(out.out.len() + 4);
    let mut zeros = 0;
    for byte in out.out {
        if zeros >= 2 && byte <= 3 {
            escaped.push(3);
            zeros = 0;
        }
        zeros = if byte == 0 { zeros + 1 } else { 0 };
        escaped.push(byte);
    }
    Some((escaped, order))
}

/// Puts start codes in the place of the lengths. False: they don't fit the data.
pub fn to_start_codes(frame: &mut [u8]) -> bool {
    let mut rest = frame;
    while !rest.is_empty() {
        let Some((length, data)) = rest.split_first_chunk_mut::<4>() else { return false };
        let size = u32::from_be_bytes(*length) as usize;
        *length = START_CODE;
        if size == 0 {
            return false;
        }
        let Some((_, next)) = data.split_at_mut_checked(size) else { return false };
        rest = next;
    }
    true
}

/// Whether a decoder can begin with this frame (with start codes): it has a unit of the type 5.
pub fn is_key_frame(frame: &[u8]) -> bool {
    // (the first units are short: the slices are the last ones)
    frame.windows(5).take(4096).any(|part| part[..4] == START_CODE && part[4] & 0x1F == 5)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AVCC: &[u8] = &[1, 100, 0, 40, 0xFF, 0xE1, 0, 3, 0x67, 1, 2, 1, 0, 2, 0x68, 9];

    #[test]
    fn makes_start_codes() {
        assert_eq!(parameters(AVCC).unwrap().0, [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 0, 1, 0x68, 9]);
        let mut frame = vec![0, 0, 0, 2, 6, 7, 0, 0, 0, 3, 0x65, 1, 2];
        assert!(to_start_codes(&mut frame));
        assert_eq!(frame, [0, 0, 0, 1, 6, 7, 0, 0, 0, 1, 0x65, 1, 2]);
        assert!(is_key_frame(&frame));
        assert!(!is_key_frame(&[0, 0, 0, 1, 0x41, 1]));
    }

    #[test]
    fn says_that_nothing_is_reordered() {
        // of encoders: main with timing, high without anything after the size
        let known: [&[u8]; 2] = [
            &[
                0x67, 0x4D, 0x40, 0x0D, 0x96, 0x56, 0x0A, 0x0C, 0xFC, 0xF8, 8, 0x80, 0, 0, 3, 0, 0x80, 0, 0,
                0x19, 6, 0xD0, 0x44, 0x22, 0x9C,
            ],
            &[0x67, 0x64, 0, 0x28, 0xAC, 0x2B, 0x40, 0x3C, 1, 0x13, 0xF2, 0xA0],
        ];
        for (sps, order) in known.into_iter().zip([Order::Told(1), Order::Untold]) {
            let (changed, before) = without_reordering(sps).unwrap();
            assert_eq!(before, order);
            assert!(changed.len() >= sps.len() && changed[..8] == sps[..8]);
            assert!(!changed.windows(3).any(|part| part[0] == 0 && part[1] == 0 && part[2] < 3));
            assert_eq!(without_reordering(&changed), Some((changed, Order::Told(0))));
            for end in 0..sps.len() {
                without_reordering(&sps[..end]);
            }
            for i in 0..sps.len() * 8 {
                let mut damaged = sps.to_vec();
                damaged[i / 8] ^= 1 << (i % 8);
                without_reordering(&damaged);
            }
        }
    }

    #[test]
    fn refuses_what_does_not_fit() {
        for end in 0..AVCC.len() {
            assert_eq!(parameters(&AVCC[..end]), None);
        }
        assert_eq!(parameters(&[1; MAX_PARAMETERS + 1]), None);
        // the lengths of the sets, and the kinds
        for (at, value) in [(6, 0xFF), (7, 200), (8, 0x68), (12, 0xFF), (13, 3), (14, 0x67)] {
            let mut avcc = AVCC.to_vec();
            avcc[at] = value;
            assert_eq!(parameters(&avcc), None, "byte {at}");
        }
        for frame in [&[0, 0, 0][..], &[0, 0, 0, 0], &[0, 0, 0, 5, 1, 2], &[0xFF; 9], &[0, 0, 0, 1, 1, 0]] {
            assert!(!to_start_codes(&mut frame.to_vec()), "{frame:?}");
        }
    }
}
