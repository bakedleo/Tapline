//! Band-limited sample rate converter for interleaved float audio.
//!
//! A polyphase FIR from a Kaiser-windowed sinc: flat to 0.907 x the lower Nyquist frequency (20 kHz
//! for 44.1 kHz), at least 120 dB stopband from the lower Nyquist frequency, so there is no
//! aliasing and no imaging. Rational ratios with up to 1024 phases (every common pair of rates) use
//! the exact phases; other ratios interpolate the coefficients between 512 phases.
//!
//! Usage: `push()` input as long as `input_frames_for()` asks for it, then `pull()` the output.
//! Only `new()` allocates.

use std::f64::consts::PI;

const STOPBAND_DB: f64 = 120.;
/// of the lower sample rate: 20 kHz at 44.1 kHz
const PASSBAND_FRACTION: f64 = 0.4535;
const MAX_EXACT_PHASES: u64 = 1024;
const INTERPOLATED_PHASES: u64 = 512;
const MAX_HALF_TAPS: usize = 512;
/// SIMD width of the dot product; the coefficient rows are padded to it
const LANES: usize = 8;

pub struct Resampler {
    channels: usize,
    /// the position advances by m/l input frames per output frame
    l: u64,
    m: u64,
    phases: u64,
    /// taps on each side
    half: usize,
    taps: usize,
    stride: usize,
    /// (phases + 1) rows of `stride` coefficients
    table: Vec<f32>,
    /// planar: channel c at c * (capacity + LANES)
    history: Vec<f32>,
    capacity: usize,
    count: usize,
    /// first history frame of the window of the next output frame
    pos: usize,
    /// fractional position in 1/l input frames
    rem: u64,
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Modified Bessel function of the first kind, order 0.
fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term) = (1., 1.);
    for k in 1..500 {
        let f = x / (2. * f64::from(k));
        term *= f * f;
        sum += term;
        if term < 1e-17 * sum {
            break;
        }
    }
    sum
}

/// The lanes are summed up separately, which lets the compiler use SIMD instructions.
fn dot(a: &[f32], b: &[f32]) -> f32 {
    let mut lanes = [0f32; LANES];
    for (a, b) in a.as_chunks::<LANES>().0.iter().zip(b.as_chunks::<LANES>().0) {
        for i in 0..LANES {
            lanes[i] += a[i] * b[i];
        }
    }
    let half = |l: &[f32]| (l[0] + l[1]) + (l[2] + l[3]);
    half(&lanes[..4]) + half(&lanes[4..])
}

impl Resampler {
    /// None if the rates are the same (nothing to convert) or invalid.
    /// `max_push`: the largest `push()` the caller makes at once.
    pub fn new(in_rate: u32, out_rate: u32, channels: usize, max_push: usize) -> Option<Self> {
        if in_rate == out_rate || in_rate == 0 || out_rate == 0 || channels == 0 {
            return None;
        }
        let g = gcd(in_rate.into(), out_rate.into());
        let l = u64::from(out_rate) / g;
        let m = u64::from(in_rate) / g;
        let phases = if l <= MAX_EXACT_PHASES { l } else { INTERPOLATED_PHASES };

        // Kaiser design: transition band from the passband edge to the lower Nyquist frequency
        let rate = f64::from(in_rate);
        let min_rate = f64::from(in_rate.min(out_rate));
        let (pass, stop) = (PASSBAND_FRACTION * min_rate, 0.5 * min_rate);
        let transition = (stop - pass) / rate;
        let cutoff = 0.5 * (pass + stop) / rate;
        let length = (STOPBAND_DB - 7.95) / (14.357 * transition);
        let beta = 0.1102 * (STOPBAND_DB - 8.7);

        let half = ((length / 2.).ceil() as usize).clamp(8, MAX_HALF_TAPS);
        let taps = 2 * half;
        let stride = taps.next_multiple_of(LANES);

        let mut table = vec![0f32; (phases as usize + 1) * stride];
        let i0_beta = bessel_i0(beta);
        for (p, row) in table.chunks_exact_mut(stride).enumerate() {
            let phase = p as f64 / phases as f64;
            for (j, coefficient) in row[..taps].iter_mut().enumerate() {
                // distance of tap j from the output position, in input frames
                let u = j as f64 - (half as f64 - 1.) - phase;
                let x = 2. * cutoff * u;
                let sinc = if x.abs() < 1e-12 { 1. } else { (PI * x).sin() / (PI * x) };
                let r = u / half as f64;
                let window =
                    if r.abs() <= 1. { bessel_i0(beta * (1. - r * r).max(0.).sqrt()) / i0_beta } else { 0. };
                *coefficient = (2. * cutoff * sinc * window) as f32;
            }
        }
        let capacity = taps + max_push + 64;
        let mut this = Self {
            channels,
            l,
            m,
            phases,
            half,
            taps,
            stride,
            table,
            history: vec![0.; channels * (capacity + LANES)],
            capacity,
            count: 0,
            pos: 0,
            rem: 0,
        };
        this.reset();
        Some(this)
    }

    /// Filter length in input frames.
    pub fn taps(&self) -> usize {
        self.taps
    }

    /// Forgets the input: the next output starts from silence.
    pub fn reset(&mut self) {
        self.history.fill(0.);
        // the first output frame is centered on the first input frame: silence before it
        self.count = self.half - 1;
        self.pos = 0;
        self.rem = 0;
    }

    /// Input frames still needed to pull this many output frames.
    pub fn input_frames_for(&self, out_frames: usize) -> usize {
        if out_frames == 0 {
            return 0;
        }
        let rem = self.rem + (out_frames as u64 - 1) * self.m;
        let needed = self.pos + (rem / self.l) as usize + self.taps;
        needed.saturating_sub(self.count)
    }

    /// Input frames `push()` accepts now.
    pub fn free_input_frames(&self) -> usize {
        self.capacity - (self.count - self.pos)
    }

    /// Appends input frames; returns how many it took.
    pub fn push(&mut self, input: &[f32]) -> usize {
        let frames = input.len() / self.channels;
        let stride = self.capacity + LANES;

        if self.capacity - self.count < frames && self.pos > 0 {
            for channel in self.history.chunks_exact_mut(stride) {
                channel.copy_within(self.pos..self.count, 0);
            }
            self.count -= self.pos;
            self.pos = 0;
        }
        let n = frames.min(self.capacity - self.count);
        for (c, channel) in self.history.chunks_exact_mut(stride).enumerate() {
            let samples = input[c..].iter().step_by(self.channels);
            for (dst, src) in channel[self.count..self.count + n].iter_mut().zip(samples) {
                *dst = *src;
            }
        }
        self.count += n;
        n
    }

    /// Fills as much of `out` as the input allows; returns the number of frames.
    pub fn pull(&mut self, out: &mut [f32]) -> usize {
        let stride = self.capacity + LANES;
        let mut produced = 0;

        for frame in out.chunks_exact_mut(self.channels) {
            if self.pos + self.taps > self.count {
                break;
            }
            let scaled = self.rem * self.phases;
            let row = (scaled / self.l) as usize * self.stride;
            let fraction = scaled % self.l;
            let first = &self.table[row..row + self.stride];

            for (out, channel) in frame.iter_mut().zip(self.history.chunks_exact(stride)) {
                let window = &channel[self.pos..self.pos + self.stride];
                *out = dot(first, window);
                if fraction != 0 {
                    // between two phases of the table
                    let second = &self.table[row + self.stride..row + 2 * self.stride];
                    let weight = (fraction as f64 / self.l as f64) as f32;
                    *out += weight * (dot(second, window) - *out);
                }
            }
            produced += 1;
            self.rem += self.m;
            self.pos += (self.rem / self.l) as usize;
            self.rem %= self.l;
        }
        produced
    }

    /// Input which was pushed but hasn't reached the output yet (filter delay included).
    pub fn buffered_input_frames(&self) -> f64 {
        // the next output frame is centered here
        let center = (self.pos + self.half) as f64 - 1. + self.rem as f64 / self.l as f64;
        (self.count as f64 - center).max(0.)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(frames: usize, freqs: &[f64], rate: f64, amplitude: f64) -> Vec<f32> {
        (0..frames)
            .flat_map(|n| {
                freqs.iter().map(move |f| (amplitude * (2. * PI * f * n as f64 / rate).sin()) as f32)
            })
            .collect()
    }

    /// Pushes and pulls in uneven pieces, like the render thread.
    fn resample(r: &mut Resampler, input: &[f32], mut seed: u32) -> Vec<f32> {
        let mut size = move |max: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            ((seed >> 8) % max + 1) as usize
        };
        let mut out = Vec::new();
        let mut buf = vec![0.; 1024 * r.channels];
        let mut input = input;
        loop {
            let n = r.pull(&mut buf[..size(700) * r.channels]);
            out.extend_from_slice(&buf[..n * r.channels]);
            if n == 0 {
                if input.is_empty() {
                    return out;
                }
                let k = size(1024).min(input.len() / r.channels).min(r.free_input_frames());
                assert_eq!(r.push(&input[..k * r.channels]), k);
                input = &input[k * r.channels..];
            }
        }
    }

    /// Least-squares fit of a sine of a known frequency: its amplitude and the rest relative to it
    /// in dB (THD+N).
    fn fit(y: &[f32], first: usize, step: usize, freq: f64, rate: f64) -> (f64, f64) {
        let points: Vec<(f64, f64, f64)> = y
            .iter()
            .step_by(step)
            .enumerate()
            .map(|(n, &v)| {
                let (s, c) = (2. * PI * freq * (n + first) as f64 / rate).sin_cos();
                (s, c, f64::from(v))
            })
            .collect();
        let sum = |f: &dyn Fn(&(f64, f64, f64)) -> f64| points.iter().map(f).sum::<f64>();
        let (ss, cc, sc) = (sum(&|p| p.0 * p.0), sum(&|p| p.1 * p.1), sum(&|p| p.0 * p.1));
        let (vs, vc) = (sum(&|p| p.2 * p.0), sum(&|p| p.2 * p.1));
        let det = ss * cc - sc * sc;
        let (a, b) = ((vs * cc - vc * sc) / det, (vc * ss - vs * sc) / det);
        let residual = (sum(&|p| (p.2 - a * p.0 - b * p.1).powi(2)) / points.len() as f64).sqrt();
        let amplitude = a.hypot(b);
        (amplitude, 20. * (residual / (amplitude / 2f64.sqrt()) + 1e-300).log10())
    }

    #[test]
    fn keeps_the_frequency_with_low_distortion() {
        for (from, to, freq) in [
            (44100, 48000, 1000.),
            (48000, 44100, 1000.),
            (44100, 48000, 19000.),
            (44100, 96000, 1000.),
            (96000, 48000, 1000.),
            (22050, 48000, 1000.),
            (44100, 47999, 1000.), // not a small ratio: interpolated phases
        ] {
            let mut r = Resampler::new(from, to, 2, 1024).unwrap();
            let frames = from as usize / 4;
            let out = resample(&mut r, &sine(frames, &[freq, freq / 2.], from.into(), 0.5), 1);
            let out_frames = out.len() / 2;
            let ratio = f64::from(to) / f64::from(from);
            // all output except what is still in the filter
            let expected = (frames as f64 - r.buffered_input_frames()) * ratio;
            assert!((expected - out_frames as f64).abs() < 2., "{from} -> {to}");

            let skip = r.taps() * 2;
            assert!(out_frames > 4 * skip);
            for (channel, f) in [freq, freq / 2.].into_iter().enumerate() {
                let part = &out[skip * 2 + channel..(out_frames - skip) * 2];
                let (amplitude, residual) = fit(part, skip, 2, f, to.into());
                assert!((amplitude - 0.5).abs() < 0.0005, "{from} -> {to}: {amplitude}");
                assert!(residual < -100., "{from} -> {to}: {residual} dB");
            }
        }
    }

    #[test]
    fn suppresses_aliasing() {
        // 23 kHz doesn't exist at 44.1 kHz: it must vanish instead of folding back to 21.1 kHz
        let mut r = Resampler::new(48000, 44100, 1, 1024).unwrap();
        let out = resample(&mut r, &sine(24000, &[23000.], 48000., 0.5), 1);
        let part = &out[r.taps() * 2..out.len() - r.taps() * 2];
        let rms = (part.iter().map(|&v| f64::from(v).powi(2)).sum::<f64>() / part.len() as f64).sqrt();
        assert!(20. * (rms / (0.5 / 2f64.sqrt())).log10() < -100.);
    }

    #[test]
    fn is_independent_of_the_block_sizes() {
        let input = sine(20000, &[997., 3001.], 44100., 0.7);
        let mut a = Resampler::new(44100, 48000, 2, 1024).unwrap();
        let mut b = Resampler::new(44100, 48000, 2, 1024).unwrap();
        assert!(resample(&mut a, &input, 1) == resample(&mut b, &input, 2));
        // the latency report: about half the filter
        assert!((a.buffered_input_frames() - a.taps() as f64 / 2.).abs() < 2.);
        a.reset();
        assert_eq!(a.input_frames_for(1) + a.taps() / 2 - 1, a.taps());
    }

    #[test]
    fn same_rate_needs_no_conversion() {
        assert!(Resampler::new(48000, 48000, 2, 1024).is_none());
        assert!(Resampler::new(0, 48000, 2, 1024).is_none());
    }
}
