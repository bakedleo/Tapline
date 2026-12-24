//! Turns the PCM of a pipe into what the device wants, independent of Windows:
//! stream format -> float -> channel mixer -> resampler -> gain ramp -> fades -> device format.
//! Integer streams on an integer device at the same rate skip all of that while the gain is 1: the
//! samples are copied bit-perfect.

use super::format::{PcmFormat, TpdfDither, copy_integer, from_float, to_float};
use super::gain::{EnvelopeState, GainRamp, OutputEnvelope};
use super::mixer::ChannelMixer;
use super::pipe::AudioPipe;
use super::resampler::Resampler;
use std::sync::Arc;

const FADE_OUT_MS: f64 = 5.;
const FADE_IN_MS: f64 = 10.;
const GAIN_RAMP_MS: f64 = 15.;
/// processing block in stream frames
const CHUNK_FRAMES: usize = 1024;

/// What the device tells about its buffer.
#[derive(Clone, Copy, Debug)]
pub struct DeviceBuffer {
    pub format: PcmFormat,
    /// each event takes one whole buffer
    pub exclusive: bool,
    pub buffer_frames: usize,
    pub period_frames: usize,
    pub stream_latency_ns: i64,
}

pub struct Renderer {
    pipe: Arc<AudioPipe>,
    stream: PcmFormat,
    device: DeviceBuffer,
    mixer: ChannelMixer,
    resampler: Option<Resampler>,
    resampler_flushed: bool,
    gain: GainRamp,
    envelope: OutputEnvelope,
    dither: Option<TpdfDither>,
    pass_through: bool,
    raw: Vec<u8>,
    float: Vec<f32>,
    mapped: Vec<f32>,
    out: Vec<f32>,
    /// silence written after the end of the stream
    drained_frames: usize,
    pub interruptions: u64,
    trace: LevelTrace,
}

impl Renderer {
    pub fn new(pipe: Arc<AudioPipe>, device: DeviceBuffer) -> Self {
        let stream = *pipe.format();
        let format = device.format;
        let channels = usize::from(format.channels);
        let mixer = ChannelMixer::new(&stream, &format);
        let pass_through = format.is_integer()
            && stream.is_integer()
            && format.sample_rate == stream.sample_rate
            && mixer.selection().is_some()
            && format.bits() >= stream.bits();

        // the pipe has to hold one and a half device periods of input
        let ratio = f64::from(stream.sample_rate) / f64::from(format.sample_rate);
        let period = (device.period_frames as f64 * ratio).ceil() as usize + 2;
        pipe.set_wanted_frames(period + (period / 2).max(64));

        Self {
            stream,
            mixer,
            resampler: Resampler::new(stream.sample_rate, format.sample_rate, channels, CHUNK_FRAMES),
            resampler_flushed: false,
            gain: GainRamp::new(format.sample_rate, GAIN_RAMP_MS, pipe.gain()),
            envelope: OutputEnvelope::new(format.sample_rate, channels, FADE_OUT_MS, FADE_IN_MS),
            // rounding processed audio to 16 or 24 bits (float and 32 bit devices don't need it)
            dither: (format.is_integer() && format.bits() <= 24).then(TpdfDither::default),
            pass_through,
            raw: vec![0; CHUNK_FRAMES * stream.frame_bytes()],
            float: vec![0.; CHUNK_FRAMES * usize::from(stream.channels)],
            mapped: vec![0.; CHUNK_FRAMES * channels],
            out: vec![0.; device.buffer_frames * channels],
            drained_frames: 0,
            interruptions: 0,
            trace: LevelTrace::default(),
            device,
            pipe,
        }
    }

    pub fn device(&self) -> &DeviceBuffer {
        &self.device
    }

    pub fn is_resampling(&self) -> bool {
        self.resampler.is_some()
    }

    /// Bit-perfect while the gain is 1.
    pub fn can_pass_through(&self) -> bool {
        self.pass_through
    }

    /// The end of the stream has been played, down to the last sample in the device.
    pub fn is_finished(&self) -> bool {
        let d = &self.device;
        let latency = d.stream_latency_ns as f64 * f64::from(d.format.sample_rate) / 1e9;
        let target = d.buffer_frames * if d.exclusive { 2 } else { 1 } + latency as usize;
        self.pipe.is_finished()
            && self.envelope.state() == EnvelopeState::Silent
            && self.drained_frames >= target
    }

    /// The pipe has discarded audio: forget what was taken from it before. What the device still
    /// holds is faded out, or already gone.
    pub fn on_discard(&mut self, device_buffer_dropped: bool) {
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
        self.resampler_flushed = false;
        if device_buffer_dropped {
            self.envelope.close();
        } else {
            self.envelope.begin_fade_out();
        }
    }

    /// Fills the device buffer; `padding` is what the device still holds in front of it. Returns
    /// the frames written, which may be less if the device has enough for its next period.
    pub fn produce(&mut self, data: &mut [u8], padding: usize) -> usize {
        let frame_bytes = self.device.format.frame_bytes();
        let frames = (data.len() / frame_bytes).min(self.device.buffer_frames);
        let mut done = 0;
        self.gain.set_target(self.pipe.gain());

        if self.envelope.state() == EnvelopeState::FadingOut {
            done += self.fade_out(&mut data[..frames * frame_bytes]);
        }
        if done < frames && self.envelope.state() != EnvelopeState::FadingOut {
            let target = &mut data[done * frame_bytes..frames * frame_bytes];
            let open = self.envelope.state() == EnvelopeState::Open;
            let n = if self.pass_through && open && self.gain.is_unity() {
                self.copy(target)
            } else {
                self.process(target)
            };
            if n > 0 {
                self.drained_frames = 0;
            }
            done += n;
        }
        // Not enough input: as long as the device holds a period (what it takes until the next
        // event) wait for more, otherwise fade out to silence.
        let ended = self.pipe.is_finished();
        if done < frames && (self.device.exclusive || ended || padding + done < self.device.period_frames) {
            if matches!(self.envelope.state(), EnvelopeState::Open | EnvelopeState::FadingIn) {
                self.envelope.begin_fade_out();
                self.interruptions += u64::from(!ended);
            }
            done += self.fade_out(&mut data[done * frame_bytes..frames * frame_bytes]);
            data[done * frame_bytes..frames * frame_bytes].fill(0);
            if ended && self.envelope.state() == EnvelopeState::Silent {
                self.drained_frames += frames - done;
            }
            done = frames;
        }
        self.trace.add(&data[..done * frame_bytes], &self.device.format, &mut self.float);
        done
    }

    /// Reports how long a frame which leaves the pipe now takes until it is heard: the device queue
    /// in front of it, averaged over the coming period (it drains by a period until the next
    /// event), the device's own latency and the resampler.
    pub fn publish_latency(&self, padding: usize, written: usize) {
        let d = &self.device;
        let queued = if d.exclusive {
            1.5 * d.buffer_frames as f64
        } else {
            ((padding + written) as f64 - 0.5 * d.period_frames as f64).max(0.)
        };
        let resampler = self.resampler.as_ref().map_or(0., Resampler::buffered_input_frames);
        let ns = d.format.frames_to_ns(queued) + self.stream.frames_to_ns(resampler);
        self.pipe.set_output_latency_ns(d.stream_latency_ns + ns.round() as i64);
    }

    fn fade_out(&mut self, data: &mut [u8]) -> usize {
        let samples = data.len() / self.device.format.sample.bytes();
        let n = self.envelope.render_fade_out(&mut self.out[..samples]);
        self.write(data, n);
        n
    }

    /// The first frames of `out` to the device, in its format.
    fn write(&mut self, data: &mut [u8], frames: usize) {
        let samples = frames * usize::from(self.device.format.channels);
        from_float(&self.out[..samples], data, &self.device.format, self.dither.as_mut());
    }

    fn copy(&mut self, data: &mut [u8]) -> usize {
        let format = self.device.format;
        let Some(map) = self.mixer.selection() else {
            return 0;
        };
        let mut done = 0;
        for target in data.chunks_mut(CHUNK_FRAMES * format.frame_bytes()) {
            let want = target.len() / format.frame_bytes() * self.stream.frame_bytes();
            let n = self.pipe.read(&mut self.raw[..want]);
            if n == 0 {
                break;
            }
            let raw = &self.raw[..n * self.stream.frame_bytes()];
            copy_integer(raw, &self.stream, target, &format, map);

            // the last frames, for a fade-out if the audio stops
            let keep = n.min(self.envelope.fade_out_frames());
            let float = &mut self.float[..keep * usize::from(self.stream.channels)];
            let mapped = &mut self.mapped[..keep * usize::from(format.channels)];
            to_float(&raw[(n - keep) * self.stream.frame_bytes()..], self.stream.sample, float);
            self.mixer.process(float, mapped);
            self.envelope.remember(mapped);
            done += n;
        }
        done
    }

    fn process(&mut self, data: &mut [u8]) -> usize {
        let channels = usize::from(self.device.format.channels);
        let frames = data.len() / self.device.format.frame_bytes();
        let mut out = std::mem::take(&mut self.out);
        let mut done = 0;

        while done < frames {
            let rest = &mut out[done * channels..frames * channels];
            let Some(resampler) = &mut self.resampler else {
                let n = self.read_mapped(rest.len() / channels);
                rest[..n * channels].copy_from_slice(&self.mapped[..n * channels]);
                if n == 0 {
                    break;
                }
                done += n;
                continue;
            };
            done += resampler.pull(rest);
            if done == frames {
                break;
            }
            let need = resampler.input_frames_for(frames - done).min(resampler.free_input_frames());
            let (taps, got) = (resampler.taps(), self.read_mapped(need));
            let input = if got > 0 {
                got
            } else if self.pipe.is_finished() && !self.resampler_flushed {
                // the end of the stream: push the last input through the filter
                self.resampler_flushed = true;
                let silence = taps.min(CHUNK_FRAMES);
                self.mapped[..silence * channels].fill(0.);
                silence
            } else {
                break;
            };
            if let Some(resampler) = &mut self.resampler {
                resampler.push(&self.mapped[..input * channels]);
            }
        }
        let audio = &mut out[..done * channels];
        self.gain.apply(audio, channels);
        self.envelope.process(audio);
        self.out = out;
        self.write(data, done);
        done
    }

    /// Reads up to a chunk from the pipe into `mapped`, in the device's channels.
    fn read_mapped(&mut self, frames: usize) -> usize {
        let bytes = frames.min(CHUNK_FRAMES) * self.stream.frame_bytes();
        let n = self.pipe.read(&mut self.raw[..bytes]);
        let float = &mut self.float[..n * usize::from(self.stream.channels)];
        to_float(&self.raw[..n * self.stream.frame_bytes()], self.stream.sample, float);
        self.mixer.process(float, &mut self.mapped[..n * usize::from(self.device.format.channels)]);
        n
    }
}

/// The log tells what goes to the device whenever it changes (checked every 2 s): sound, or digital
/// silence. A noise which is heard while the log says "silence" isn't in the stream: it comes from
/// what follows (sound effects of Windows or another app, the amplifier, the headphones).
#[derive(Default)]
struct LevelTrace {
    peak: f32,
    frames: usize,
    state: Option<u8>,
}

impl LevelTrace {
    fn add(&mut self, data: &[u8], format: &PcmFormat, buffer: &mut [f32]) {
        for chunk in data.chunks(buffer.len() / usize::from(format.channels) * format.frame_bytes()) {
            let samples = &mut buffer[..chunk.len() / format.sample.bytes()];
            to_float(chunk, format.sample, samples);
            self.peak = samples.iter().fold(self.peak, |peak, s| peak.max(s.abs()));
        }
        self.frames += data.len() / format.frame_bytes();
        if self.frames < 2 * format.sample_rate as usize {
            return;
        }
        // (below -80 dBFS: the dither of a 16 bit device, or the tail of a fade)
        let state = if self.peak == 0. {
            0
        } else if self.peak < 1e-4 {
            1
        } else {
            2
        };
        if self.state.replace(state) != Some(state) {
            let db = 20. * self.peak.log10();
            match state {
                0 => log::info!("Audio: the output is digital silence"),
                1 => log::info!("Audio: the output is next to silent (peak {db:.1} dBFS)"),
                _ => log::info!("Audio: the output has sound (peak {db:.1} dBFS)"),
            }
        }
        self.peak = 0.;
        self.frames = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::super::format::SampleType;
    use super::*;

    fn device(format: PcmFormat, exclusive: bool) -> DeviceBuffer {
        DeviceBuffer { format, exclusive, buffer_frames: 960, period_frames: 480, stream_latency_ns: 0 }
    }

    fn i16_pcm(frames: std::ops::Range<i32>) -> Vec<u8> {
        frames.flat_map(|i| [(i % 20000) as i16, -(i % 20000) as i16]).flat_map(i16::to_le_bytes).collect()
    }

    fn i16s(data: &[u8]) -> Vec<i16> {
        data.as_chunks().0.iter().map(|&c| i16::from_le_bytes(c)).collect()
    }

    const CD: PcmFormat = PcmFormat::stereo(44100, SampleType::Int16);

    #[test]
    fn exclusive_mode_is_bit_perfect_after_the_fade_in() {
        let pipe = Arc::new(AudioPipe::new(CD));
        let mut r = Renderer::new(pipe.clone(), device(CD, true));
        assert!(r.can_pass_through() && !r.is_resampling());
        assert!(pipe.wanted_frames() >= 720);
        let input = i16_pcm(1..960 * 4 + 1);
        pipe.write(&input);

        let mut out = vec![0xcc; 960 * 4];
        assert_eq!(r.produce(&mut out, 0), 960);
        assert!(i16s(&out)[0].abs() <= 1); // fading in (dithered)
        for k in 1..4 {
            assert_eq!(r.produce(&mut out, 0), 960);
            assert_eq!(out, input[k * 960 * 4..(k + 1) * 960 * 4], "buffer {k}");
        }
        // a gain switches to processing, and back
        pipe.set_gain(0.5);
        pipe.write(&input);
        r.produce(&mut out, 0);
        assert!((i32::from(i16s(&out)[1900]) - 951 / 2).abs() <= 2);
        pipe.set_gain(1.);
        r.produce(&mut out, 0);
        r.produce(&mut out, 0);
        assert_eq!(out, input[2 * 960 * 4..3 * 960 * 4]);
    }

    #[test]
    fn an_interruption_fades_out_and_in_again() {
        let pipe = Arc::new(AudioPipe::new(CD));
        let mut r = Renderer::new(pipe.clone(), device(CD, false));
        let loud: Vec<u8> = std::iter::repeat_n(20000i16.to_le_bytes(), 1000 * 2).flatten().collect();
        pipe.write(&loud);
        let mut out = vec![0; 960 * 4];
        assert_eq!(r.produce(&mut out, 0), 960);
        // 40 frames are left, but the device still has more than a period: wait
        assert_eq!(r.produce(&mut out, 500), 40);
        assert_eq!(r.interruptions, 0);
        assert_eq!(r.produce(&mut out, 500), 0);
        // now it would run dry
        assert_eq!(r.produce(&mut out, 100), 960);
        assert_eq!(r.interruptions, 1);
        let samples = i16s(&out);
        assert!(samples[0] > 19900 && samples[220] < 15000 && samples[220] > 5000);
        assert!(samples.windows(3).all(|w| (i32::from(w[2]) - i32::from(w[0])).abs() < 300));
        assert!(samples[500..].iter().all(|&s| s == 0));

        pipe.write(&loud);
        r.produce(&mut out, 0);
        let samples = i16s(&out);
        assert!(samples[0].abs() < 100 && samples[1500] > 19990);
        assert_eq!(r.interruptions, 1);
    }

    #[test]
    fn a_discard_drops_the_old_audio() {
        let pipe = Arc::new(AudioPipe::new(CD));
        let mut r = Renderer::new(pipe.clone(), device(CD, true));
        pipe.write(&std::iter::repeat_n(20000i16.to_le_bytes(), 3000 * 2).flatten().collect::<Vec<_>>());
        let mut out = vec![0; 960 * 4];
        r.produce(&mut out, 0);
        pipe.discard();
        pipe.write(&std::iter::repeat_n((-9000i16).to_le_bytes(), 3000 * 2).flatten().collect::<Vec<_>>());
        pipe.skip_discarded();
        r.on_discard(false);
        r.produce(&mut out, 0);
        let samples = i16s(&out);
        assert!(samples[0] > 19900);
        // after the fade-out (220 frames) only the new audio
        assert!(samples[221 * 2..].iter().all(|&s| s <= 1));
        assert!(samples[1900] < -8900);
        assert_eq!(r.interruptions, 0);
    }

    #[test]
    fn resamples_to_a_float_device_and_ends() {
        let pipe = Arc::new(AudioPipe::new(CD));
        let float = PcmFormat { channels: 6, ..PcmFormat::stereo(48000, SampleType::Float32) };
        let mut r = Renderer::new(pipe.clone(), device(float, false));
        assert!(r.is_resampling() && !r.can_pass_through());

        // half a second of a tone, written as the output consumes it
        let tone: Vec<u8> = (0..22050)
            .map(|i| (16000. * (f64::from(i) * 0.05).sin()) as i16)
            .flat_map(|s| [s, s])
            .flat_map(i16::to_le_bytes)
            .collect();
        assert_eq!(pipe.write(&tone), 22050);
        pipe.close();
        let mut out = vec![0xcc; 480 * 24];
        let mut left = Vec::new();
        let mut turns = 0;
        while !r.is_finished() {
            assert_eq!(r.produce(&mut out, 480), 480);
            r.publish_latency(480, 480);
            let mut samples = vec![0.; 480 * 6];
            to_float(&out, SampleType::Float32, &mut samples);
            for frame in samples.chunks(6) {
                assert_eq!(frame[0], frame[1]);
                assert!(frame[2..].iter().all(|&s| s == 0.));
                left.push(frame[0]);
            }
            turns += 1;
            assert!(turns < 100);
        }
        assert_eq!(r.interruptions, 0);
        let last = left.iter().rposition(|&s| s != 0.).unwrap();
        assert!((23950..24600).contains(&last), "{last}");
        assert!(left[1000..23000].iter().fold(0f32, |m, s| m.max(s.abs())) > 0.48);
        assert!(pipe.output_latency_ns() > 0);
    }
}
