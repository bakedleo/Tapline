//! Stream formats and the decoder from compressed packets to interleaved float stereo.

use symphonia_codec_aac::AacDecoder;
use symphonia_codec_alac::AlacDecoder;
use symphonia_core::audio::layouts::CHANNEL_LAYOUT_STEREO;
use symphonia_core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_ALAC};
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::packet::PacketRef;
use symphonia_core::units::{Duration, Timestamp};

pub const OUTPUT_CHANNELS: usize = 2;
const MAX_PACKET_SIZE: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioCodec {
    Alac,
    Aac,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u8,
    pub bit_depth: u8,
    pub frames_per_packet: u32,
}

impl AudioFormat {
    const fn alac(sample_rate: u32, bit_depth: u8) -> Self {
        Self { codec: AudioCodec::Alac, sample_rate, channels: 2, bit_depth, frames_per_packet: 352 }
    }

    const fn aac(sample_rate: u32) -> Self {
        Self { codec: AudioCodec::Aac, sample_rate, channels: 2, bit_depth: 16, frames_per_packet: 1024 }
    }

    /// The "audioFormat" bit of a SETUP request.
    pub fn from_airplay(bit: u64) -> Option<Self> {
        match bit {
            0x40000 => Some(Self::alac(44100, 16)),
            0x200000 => Some(Self::alac(48000, 24)),
            0x400000 => Some(Self::aac(44100)),
            0x800000 => Some(Self::aac(48000)),
            _ => None,
        }
    }

    /// Buffered audio packets are tagged with an SSRC which identifies the format.
    pub fn from_ssrc(ssrc: u32) -> Option<Self> {
        match ssrc {
            0x0000FACE => Some(Self::alac(44100, 16)),
            0x15000000 => Some(Self::alac(48000, 24)),
            0x16000000 => Some(Self::aac(44100)),
            0x17000000 => Some(Self::aac(48000)),
            _ => None,
        }
    }
}

/// The parameters of an ALAC stream ("magic cookie").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AlacConfig {
    pub frames_per_packet: u32,
    pub bit_depth: u8,
    pub pb: u8,
    pub mb: u8,
    pub kb: u8,
    pub channels: u8,
    pub max_run: u16,
    pub sample_rate: u32,
}

impl AlacConfig {
    fn cookie(&self) -> Vec<u8> {
        let mut x = Vec::with_capacity(24);
        x.extend(self.frames_per_packet.to_be_bytes());
        x.extend([0, self.bit_depth, self.pb, self.mb, self.kb, self.channels]);
        x.extend(self.max_run.to_be_bytes());
        x.extend([0; 8]); // max frame bytes, average bit rate: unknown
        x.extend(self.sample_rate.to_be_bytes());
        x
    }
}

impl From<&AudioFormat> for AlacConfig {
    fn from(f: &AudioFormat) -> Self {
        Self {
            frames_per_packet: f.frames_per_packet,
            bit_depth: f.bit_depth,
            pb: 40,
            mb: 10,
            kb: 14,
            channels: f.channels,
            max_run: 255,
            sample_rate: f.sample_rate,
        }
    }
}

enum Config {
    Alac(AlacConfig),
    Aac { sample_rate: u32 },
}

/// Decodes packets into interleaved float stereo in [-1, 1] at the rate of the stream. ALAC
/// samples of 16 and 24 bits are represented exactly.
pub struct Decoder {
    config: Config,
    inner: Option<Box<dyn AudioDecoder>>,
}

impl Decoder {
    pub fn new(format: &AudioFormat) -> Option<Self> {
        match format.codec {
            AudioCodec::Alac => Self::alac(format.into()),
            AudioCodec::Aac => Self::open(Config::Aac { sample_rate: format.sample_rate }),
        }
    }

    pub fn alac(config: AlacConfig) -> Option<Self> {
        if config.channels != 2 || !(1..=16384).contains(&config.frames_per_packet) {
            return None;
        }
        Self::open(Config::Alac(config))
    }

    fn open(config: Config) -> Option<Self> {
        let inner = Self::create(&config)?;
        Some(Self { config, inner: Some(inner) })
    }

    fn create(config: &Config) -> Option<Box<dyn AudioDecoder>> {
        let mut params = AudioCodecParameters::new();
        let options = AudioDecoderOptions::default();
        let result: Result<Box<dyn AudioDecoder>, _> = match config {
            Config::Alac(alac) => {
                params.for_codec(CODEC_ID_ALAC).with_extra_data(alac.cookie().into());
                AlacDecoder::try_new(&params, &options).map(|d| Box::new(d) as _)
            }
            Config::Aac { sample_rate } => {
                params
                    .for_codec(CODEC_ID_AAC)
                    .with_sample_rate(*sample_rate)
                    .with_channels(CHANNEL_LAYOUT_STEREO);
                AacDecoder::try_new(&params, &options).map(|d| Box::new(d) as _)
            }
        };
        result.inspect_err(|e| log::error!("failed to open the audio decoder: {e}")).ok()
    }

    /// Forgets the previous audio (after a jump in the stream).
    pub fn reset(&mut self) {
        self.inner = Self::create(&self.config);
    }

    /// Appends the decoded samples to `pcm`; false (and nothing appended) if the packet is broken.
    pub fn decode(&mut self, data: &[u8], pcm: &mut Vec<f32>) -> bool {
        if data.is_empty() || data.len() > MAX_PACKET_SIZE {
            return false;
        }
        let Some(inner) = self.inner.as_mut() else {
            return false;
        };
        let packet = PacketRef::new(0, Timestamp::new(0), Duration::new(0), data);

        // The data comes from the network: a panic of the decoder (e.g. an index out of range)
        // counts as a broken packet.
        let start = pcm.len();
        let decoded =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match inner.decode_ref(&packet) {
                Ok(audio) if audio.spec().channels().count() == OUTPUT_CHANNELS => {
                    pcm.resize(start + audio.samples_interleaved(), 0.);
                    audio.copy_to_slice_interleaved(&mut pcm[start..]);
                    true
                }
                _ => false,
            }));
        match decoded {
            Ok(true) => {
                for sample in &mut pcm[start..] {
                    if !sample.is_finite() {
                        *sample = 0.;
                    }
                }
                true
            }
            Ok(false) => {
                pcm.truncate(start);
                false
            }
            Err(_) => {
                pcm.truncate(start);
                self.reset();
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Frames of FFmpeg's encoders and the output of its decoders, see tools/codec-fixtures.
    struct Fixture {
        rate: u32,
        bits: u8,
        frames: u32,
        packets: Vec<Vec<u8>>,
        pcm: Vec<u32>,
    }

    fn load(data: &[u8]) -> Fixture {
        let mut pos = 0;
        let mut next = || {
            pos += 4;
            u32::from_le_bytes(data[pos - 4..pos].try_into().unwrap())
        };
        let (rate, bits, frames, count) = (next(), next() as u8, next(), next());
        let mut packets = Vec::new();
        let mut at = 16;
        for _ in 0..count {
            let len = u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            packets.push(data[at + 4..at + 4 + len].to_vec());
            at += 4 + len;
        }
        let pcm = data[at + 4..].as_chunks().0.iter().map(|&c| u32::from_le_bytes(c)).collect();
        Fixture { rate, bits, frames, packets, pcm }
    }

    fn alac_fixtures() -> [Fixture; 2] {
        [
            load(include_bytes!("../../tests/data/alac16.bin")),
            load(include_bytes!("../../tests/data/alac24.bin")),
        ]
    }

    fn aac_fixtures() -> [Fixture; 2] {
        [
            load(include_bytes!("../../tests/data/aac44.bin")),
            load(include_bytes!("../../tests/data/aac48.bin")),
        ]
    }

    fn format(f: &Fixture, codec: AudioCodec) -> AudioFormat {
        AudioFormat {
            codec,
            sample_rate: f.rate,
            channels: 2,
            bit_depth: f.bits,
            frames_per_packet: f.frames,
        }
    }

    #[test]
    fn alac_is_bit_exact() {
        for f in alac_fixtures() {
            let mut decoder = Decoder::new(&format(&f, AudioCodec::Alac)).unwrap();
            let mut pcm = Vec::new();
            for p in &f.packets {
                assert!(decoder.decode(p, &mut pcm));
            }
            let scale = f64::from(1u32 << (f.bits - 1));
            assert_eq!(pcm.len(), f.pcm.len());
            for (i, (&got, &want)) in pcm.iter().zip(&f.pcm).enumerate() {
                assert_eq!(f64::from(got) * scale, f64::from(want as i32), "{} bit, sample {i}", f.bits);
            }
        }
    }

    #[test]
    fn aac_matches_ffmpeg() {
        for f in aac_fixtures() {
            let mut decoder = Decoder::new(&format(&f, AudioCodec::Aac)).unwrap();
            let mut pcm = Vec::new();
            for p in &f.packets {
                assert!(decoder.decode(p, &mut pcm));
            }
            assert_eq!(pcm.len(), f.pcm.len());
            let want: Vec<f32> = f.pcm.iter().map(|&v| f32::from_bits(v)).collect();
            let signal: f64 = want.iter().map(|&v| f64::from(v).powi(2)).sum();
            let error: f64 = pcm.iter().zip(&want).map(|(&a, &b)| f64::from(a - b).powi(2)).sum();
            let snr = 10. * (signal / error.max(1e-30)).log10();
            println!("AAC {} Hz: {snr:.1} dB against FFmpeg", f.rate);
            assert!(snr > 90., "{} Hz: only {snr:.1} dB", f.rate);
        }
    }

    /// Frames come from the network: whatever is in them, decoding must neither crash nor produce
    /// more than a frame.
    #[test]
    fn survives_broken_packets() {
        let mut seed = 12345u64;
        let mut rng = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize
        };
        let cases = alac_fixtures()
            .into_iter()
            .map(|f| (f, AudioCodec::Alac))
            .chain(aac_fixtures().into_iter().map(|f| (f, AudioCodec::Aac)));

        for (f, codec) in cases {
            let mut decoder = Decoder::new(&format(&f, codec)).unwrap();
            for i in 0..1500 {
                let mut packet = f.packets[i % f.packets.len()].clone();
                if i % 3 == 0 {
                    // garbage behind the element header
                    packet.truncate(1 + rng() % 1500);
                    packet.iter_mut().skip(3).for_each(|b| *b = rng() as u8);
                } else {
                    for _ in 0..1 + rng() % 8 {
                        let at = rng() % packet.len();
                        packet[at] ^= 1 << (rng() % 8);
                    }
                    if i % 4 == 0 {
                        packet.truncate(1 + rng() % packet.len());
                    }
                }
                let mut pcm = vec![0.5; 2];
                let ok = decoder.decode(&packet, &mut pcm);
                assert!(pcm.len() <= 2 + f.frames as usize * 2);
                assert!(ok || pcm.len() == 2);
                assert!(pcm.iter().all(|v| v.is_finite()));
            }
            // and works again afterwards
            decoder.reset();
            assert!(decoder.decode(&f.packets[0], &mut Vec::new()));
        }
    }

    #[test]
    fn rejects_unsupported_formats() {
        let good = AudioFormat::from_airplay(0x40000).unwrap();
        assert!(Decoder::new(&good).is_some());
        assert!(Decoder::new(&AudioFormat { frames_per_packet: 0, ..good }).is_none());
        assert!(Decoder::new(&AudioFormat { frames_per_packet: 100_000, ..good }).is_none());
        assert!(Decoder::new(&AudioFormat { channels: 1, ..good }).is_none());
        assert_eq!(AudioFormat::from_airplay(0x40), None);
        assert_eq!(AudioFormat::from_ssrc(1), None);

        let mut decoder = Decoder::new(&good).unwrap();
        assert!(!decoder.decode(&[], &mut Vec::new()));
    }

    #[test]
    fn formats_agree() {
        for (bit, ssrc) in
            [(0x40000, 0xFACE), (0x200000, 0x15000000), (0x400000, 0x16000000), (0x800000, 0x17000000)]
        {
            let format = AudioFormat::from_airplay(bit);
            assert!(format.is_some());
            assert_eq!(format, AudioFormat::from_ssrc(ssrc));
        }
    }
}
