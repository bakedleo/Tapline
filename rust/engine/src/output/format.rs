//! Sample formats, conversion between them and dither.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleType {
    Int16,
    /// packed, 3 bytes per sample
    Int24,
    /// 32 bit container; the valid bits say how many (upper) bits are significant
    Int32,
    Float32,
}

impl SampleType {
    pub fn bytes(self) -> usize {
        match self {
            Self::Int16 => 2,
            Self::Int24 => 3,
            Self::Int32 | Self::Float32 => 4,
        }
    }
}

/// Speaker positions: the bits of the Windows channel mask.
pub mod speaker {
    pub const FRONT_LEFT: u32 = 0x1;
    pub const FRONT_RIGHT: u32 = 0x2;
    pub const FRONT_CENTER: u32 = 0x4;
    pub const LOW_FREQUENCY: u32 = 0x8;
    pub const BACK_LEFT: u32 = 0x10;
    pub const BACK_RIGHT: u32 = 0x20;
    pub const FRONT_LEFT_OF_CENTER: u32 = 0x40;
    pub const FRONT_RIGHT_OF_CENTER: u32 = 0x80;
    pub const BACK_CENTER: u32 = 0x100;
    pub const SIDE_LEFT: u32 = 0x200;
    pub const SIDE_RIGHT: u32 = 0x400;
}

/// The layout of a stream without a channel mask.
pub fn default_channel_mask(channels: u16) -> u32 {
    use speaker::*;
    const FRONT: u32 = FRONT_LEFT | FRONT_RIGHT;
    const BACK: u32 = BACK_LEFT | BACK_RIGHT;
    const SIDE: u32 = SIDE_LEFT | SIDE_RIGHT;
    match channels {
        1 => FRONT_CENTER,
        2 => FRONT,
        3 => FRONT | FRONT_CENTER,
        4 => FRONT | BACK,
        5 => FRONT | FRONT_CENTER | BACK,
        6 => FRONT | FRONT_CENTER | LOW_FREQUENCY | BACK,
        7 => FRONT | FRONT_CENTER | LOW_FREQUENCY | BACK_CENTER | SIDE,
        8 => FRONT | FRONT_CENTER | LOW_FREQUENCY | BACK | SIDE,
        _ => 0,
    }
}

/// Interleaved, little endian PCM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample: SampleType,
    pub valid_bits: u16,
    /// 0: the default layout of the channel count
    pub channel_mask: u32,
}

impl PcmFormat {
    pub const fn stereo(sample_rate: u32, sample: SampleType) -> Self {
        let valid_bits = match sample {
            SampleType::Int16 => 16,
            SampleType::Int24 => 24,
            SampleType::Int32 | SampleType::Float32 => 32,
        };
        Self { sample_rate, channels: 2, sample, valid_bits, channel_mask: 0 }
    }

    pub fn frame_bytes(&self) -> usize {
        self.sample.bytes() * usize::from(self.channels)
    }

    pub fn is_integer(&self) -> bool {
        self.sample != SampleType::Float32
    }

    /// Significant bits (24 for float).
    pub fn bits(&self) -> u16 {
        let container = self.sample.bytes() as u16 * 8;
        match self.sample {
            SampleType::Float32 => 24,
            _ if (1..container).contains(&self.valid_bits) => self.valid_bits,
            _ => container,
        }
    }

    pub fn mask(&self) -> u32 {
        if self.channel_mask != 0 { self.channel_mask } else { default_channel_mask(self.channels) }
    }

    pub fn frames_to_ns(&self, frames: f64) -> f64 {
        frames * 1e9 / f64::from(self.sample_rate)
    }
}

impl std::fmt::Display for PcmFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} Hz, ", self.sample_rate)?;
        let container = self.sample.bytes() as u16 * 8;
        if !self.is_integer() {
            f.write_str("float")?;
        } else if container != self.bits() {
            write!(f, "{}-bit (in {container})", self.bits())?;
        } else {
            write!(f, "{container}-bit")?;
        }
        write!(f, ", {} ch", self.channels)
    }
}

/// TPDF dither: the difference of two uniform random values, triangular in (-1, 1) LSB.
pub struct TpdfDither(u32);

impl TpdfDither {
    pub fn new(seed: u32) -> Self {
        Self(seed.max(1))
    }

    fn uniform(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 >> 8) as f32 * (1. / 16_777_216.)
    }

    pub fn next_value(&mut self) -> f32 {
        self.uniform() - self.uniform()
    }
}

impl Default for TpdfDither {
    fn default() -> Self {
        Self::new(0x9e37_79b9)
    }
}

/// An integer sample, left-aligned in 32 bits.
fn load(p: &[u8], sample: SampleType) -> i32 {
    match sample {
        SampleType::Int16 => i32::from_le_bytes([0, 0, p[0], p[1]]),
        SampleType::Int24 => i32::from_le_bytes([0, p[0], p[1], p[2]]),
        SampleType::Int32 | SampleType::Float32 => i32::from_le_bytes([p[0], p[1], p[2], p[3]]),
    }
}

fn store(p: &mut [u8], sample: SampleType, value: i32) {
    let b = value.to_le_bytes();
    p.copy_from_slice(&b[4 - sample.bytes()..]);
}

/// Exact for 16 and 24 bit integers; 32 bit integers are rounded to float precision; float input
/// which isn't finite becomes 0 (it would poison the filters). Converts as many samples as both
/// slices hold.
pub fn to_float(src: &[u8], sample: SampleType, dst: &mut [f32]) {
    let input = src.chunks_exact(sample.bytes());
    match sample {
        SampleType::Float32 => {
            for (d, s) in dst.iter_mut().zip(input) {
                let v = f32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                *d = if v.abs() <= 1.0e6 { v } else { 0. };
            }
        }
        _ => {
            for (d, s) in dst.iter_mut().zip(input) {
                *d = load(s, sample) as f32 * (1. / 2_147_483_648.);
            }
        }
    }
}

/// Integers are rounded to the valid bits, with TPDF dither if given, and clipped to their range;
/// float output is clipped to -1 .. 1.
pub fn from_float(src: &[f32], dst: &mut [u8], format: &PcmFormat, mut dither: Option<&mut TpdfDither>) {
    let output = dst.chunks_exact_mut(format.sample.bytes());
    if format.sample == SampleType::Float32 {
        for (d, &v) in output.zip(src) {
            let v = if v.is_nan() { 0. } else { v.clamp(-1., 1.) };
            d.copy_from_slice(&v.to_le_bytes());
        }
        return;
    }
    let bits = u32::from(format.bits());
    let scale = (1u64 << (bits - 1)) as f64;

    for (d, &v) in output.zip(src) {
        let mut v = if v.is_nan() { 0. } else { f64::from(v) * scale };
        if let Some(dither) = dither.as_deref_mut() {
            v += f64::from(dither.next_value());
        }
        let v = (v + 0.5).floor().clamp(-scale, scale - 1.) as i32;
        store(d, format.sample, v << (32 - bits));
    }
}

/// Bit-perfect copy of integer samples into an integer format with at least as many significant
/// bits. `map[c]` is the source channel of output channel c, or None for silence.
pub fn copy_integer(src: &[u8], from: &PcmFormat, dst: &mut [u8], to: &PcmFormat, map: &[Option<usize>]) {
    let (from_bytes, to_bytes) = (from.sample.bytes(), to.sample.bytes());
    for (input, output) in src.chunks_exact(from.frame_bytes()).zip(dst.chunks_exact_mut(to.frame_bytes())) {
        for (out, source) in output.chunks_exact_mut(to_bytes).zip(map) {
            let value = source.map_or(0, |s| load(&input[s * from_bytes..][..from_bytes], from.sample));
            store(out, to.sample, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const I16: PcmFormat = PcmFormat::stereo(48000, SampleType::Int16);
    const I24: PcmFormat = PcmFormat::stereo(48000, SampleType::Int24);
    const I32: PcmFormat = PcmFormat::stereo(48000, SampleType::Int32);
    const F32: PcmFormat = PcmFormat::stereo(48000, SampleType::Float32);

    fn i32s(data: &[u8]) -> Vec<i32> {
        data.as_chunks().0.iter().map(|&c| i32::from_le_bytes(c)).collect()
    }

    fn i16s(data: &[u8]) -> Vec<i16> {
        data.as_chunks().0.iter().map(|&c| i16::from_le_bytes(c)).collect()
    }

    fn convert(src: &[f32], format: &PcmFormat) -> Vec<u8> {
        let mut out = vec![0xcc; src.len() * format.sample.bytes()];
        from_float(src, &mut out, format, None);
        out
    }

    #[test]
    fn integer_round_trips_are_exact() {
        let all: Vec<u8> = (i16::MIN..=i16::MAX).flat_map(i16::to_le_bytes).collect();
        let mut float = vec![0.; all.len() / 2];
        to_float(&all, SampleType::Int16, &mut float);
        assert_eq!(float[0], -1.);
        assert_eq!(convert(&float, &I16), all);

        let mut values: Vec<i32> = (-8_388_608..8_388_607).step_by(4099).collect();
        values.extend([-8_388_607, -1, 0, 1, 8_388_606, 8_388_607]);
        let packed: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()[..3].to_vec()).collect();
        let mut float = vec![0.; values.len()];
        to_float(&packed, SampleType::Int24, &mut float);
        assert!(values.iter().zip(&float).all(|(&v, &f)| f64::from(v) / 8_388_608. == f64::from(f)));
        assert_eq!(convert(&float, &I24), packed);
        // 24 bits in a 32 bit container
        let container = convert(&float, &PcmFormat { valid_bits: 24, ..I32 });
        assert_eq!(i32s(&container), values.iter().map(|v| v << 8).collect::<Vec<_>>());
    }

    #[test]
    fn conversion_clips() {
        let input = [1.5, -1.5, 1., -1., f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.5];
        let s16 = i16s(&convert(&input, &I16));
        assert_eq!(s16, [32767, -32768, 32767, -32768, 0, 32767, -32768, 16384]);
        let s32 = i32s(&convert(&input, &I32));
        assert_eq!(s32, [i32::MAX, i32::MIN, i32::MAX, i32::MIN, 0, i32::MAX, i32::MIN, 1 << 30]);

        let floats = convert(&input, &F32);
        let mut back = [9.; 8];
        to_float(&floats, SampleType::Float32, &mut back);
        assert_eq!(back, [1., -1., 1., -1., 0., 1., -1., 0.5]);

        // float input which isn't finite is silenced
        let bad: Vec<u8> = [f32::NAN, f32::INFINITY, 0.25].iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut clean = [9.; 3];
        to_float(&bad, SampleType::Float32, &mut clean);
        assert_eq!(clean, [0., 0., 0.25]);
    }

    #[test]
    fn integer_copy_is_bit_perfect() {
        let input: Vec<u8> =
            [-32768i16, 32767, -1, 1, 12345, -12345].iter().flat_map(|v| v.to_le_bytes()).collect();
        let same = [Some(0), Some(1)];
        let mut wide = vec![0; 24];
        copy_integer(&input, &I16, &mut wide, &I32, &same);
        assert_eq!(i32s(&wide), i16s(&input).iter().map(|&v| i32::from(v) << 16).collect::<Vec<_>>());
        let mut back = vec![0; 12];
        copy_integer(&wide, &I32, &mut back, &I16, &same);
        assert_eq!(back, input);
        let mut packed = vec![0; 18];
        copy_integer(&input, &I16, &mut packed, &I24, &same);
        assert_eq!(packed[..3], [0, 0, 0x80]);

        // stereo on a 4 channel device
        let quad = PcmFormat { channels: 4, ..I16 };
        let mut out = vec![0xcc; 24];
        copy_integer(&input, &I16, &mut out, &quad, &[Some(0), Some(1), None, None]);
        assert_eq!(i16s(&out)[..8], [-32768, 32767, 0, 0, -1, 1, 0, 0]);
    }

    #[test]
    fn dither_is_triangular_within_one_lsb() {
        let mut dither = TpdfDither::new(1234);
        let values: Vec<f64> = (0..200_000).map(|_| f64::from(dither.next_value())).collect();
        let n = values.len() as f64;
        let max = values.iter().fold(0f64, |m, v| m.max(v.abs()));
        assert!(max > 0.95 && max < 1.);
        assert!((values.iter().sum::<f64>() / n).abs() < 0.01);
        // variance of the difference of two uniform values: 1/6 LSB^2
        assert!((values.iter().map(|v| v * v).sum::<f64>() / n - 1. / 6.).abs() < 0.01);

        // dithered output stays within one LSB and averages to the true value
        let input = vec![(1000.3 / 32768.) as f32; 100_000];
        let mut out = vec![0; input.len() * 2];
        from_float(&input, &mut out, &I16, Some(&mut dither));
        let out = i16s(&out);
        assert!(out.iter().all(|v| (999..=1001).contains(v)));
        let mean = out.iter().map(|&v| f64::from(v)).sum::<f64>() / out.len() as f64;
        assert!((mean - 1000.3).abs() < 0.02);
    }

    #[test]
    fn descriptions() {
        assert_eq!(I16.to_string(), "48000 Hz, 16-bit, 2 ch");
        assert_eq!(PcmFormat { valid_bits: 24, ..I32 }.to_string(), "48000 Hz, 24-bit (in 32), 2 ch");
        assert_eq!(F32.to_string(), "48000 Hz, float, 2 ch");
    }
}
