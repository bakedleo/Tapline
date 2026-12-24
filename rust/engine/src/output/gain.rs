//! Smooth gain changes and click-free starts and stops.

/// A linear ramp from the current to the target gain. At exactly 1 the samples are left untouched.
pub struct GainRamp {
    current: f32,
    start: f32,
    target: f32,
    /// frames into the ramp
    pos: u32,
    remaining: u32,
    ramp_frames: u32,
}

impl GainRamp {
    pub fn new(sample_rate: u32, ramp_ms: f64, gain: f32) -> Self {
        let gain = Self::checked(gain);
        Self {
            current: gain,
            start: gain,
            target: gain,
            pos: 0,
            remaining: 0,
            ramp_frames: ((f64::from(sample_rate) * ramp_ms / 1000.) as u32).max(1),
        }
    }

    fn checked(gain: f32) -> f32 {
        if gain.is_nan() { 0. } else { gain.clamp(0., 16.) }
    }

    pub fn set_target(&mut self, gain: f32) {
        let gain = Self::checked(gain);
        if gain != self.target {
            self.start = self.current;
            self.target = gain;
            self.pos = 0;
            self.remaining = self.ramp_frames;
        }
    }

    pub fn current(&self) -> f32 {
        self.current
    }

    pub fn is_unity(&self) -> bool {
        self.remaining == 0 && self.current == 1.
    }

    pub fn apply(&mut self, samples: &mut [f32], channels: usize) {
        let mut frames = samples.chunks_exact_mut(channels);
        while self.remaining > 0 {
            let Some(frame) = frames.next() else {
                return;
            };
            self.pos += 1;
            self.remaining -= 1;
            self.current = if self.remaining == 0 {
                self.target
            } else {
                // from the position, not by adding up steps: no rounding drift
                self.start + (self.target - self.start) * (self.pos as f32 / self.ramp_frames as f32)
            };
            frame.iter_mut().for_each(|s| *s *= self.current);
        }
        if self.current != 1. {
            frames.flatten().for_each(|s| *s *= self.current);
        }
    }
}

fn smooth_step(t: f32) -> f32 {
    let t = t.clamp(0., 1.);
    t * t * (3. - 2. * t)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeState {
    Silent,
    FadingIn,
    Open,
    FadingOut,
}

/// Fades in after silence, and when the audio stops unexpectedly (underrun, discard, end of the
/// stream) continues with the last frames played, mirrored in time and faded out, so the waveform
/// doesn't jump.
pub struct OutputEnvelope {
    state: EnvelopeState,
    channels: usize,
    fade_out_frames: usize,
    fade_in_frames: usize,
    pos: usize,
    /// ring of the last frames played
    history: Vec<f32>,
    history_pos: usize,
    tail: Vec<f32>,
}

impl OutputEnvelope {
    pub fn new(sample_rate: u32, channels: usize, fade_out_ms: f64, fade_in_ms: f64) -> Self {
        let frames = |ms: f64| ((f64::from(sample_rate) * ms / 1000.) as usize).max(1);
        let channels = channels.max(1);
        let fade_out_frames = frames(fade_out_ms);
        Self {
            state: EnvelopeState::Silent,
            channels,
            fade_out_frames,
            fade_in_frames: frames(fade_in_ms),
            pos: 0,
            history: vec![0.; fade_out_frames * channels],
            history_pos: 0,
            tail: vec![0.; fade_out_frames * channels],
        }
    }

    pub fn state(&self) -> EnvelopeState {
        self.state
    }

    pub fn fade_out_frames(&self) -> usize {
        self.fade_out_frames
    }

    /// Silence from now on, without a fade-out (e.g. after the device buffer was dropped).
    pub fn close(&mut self) {
        self.state = EnvelopeState::Silent;
        self.pos = 0;
        self.history.fill(0.);
    }

    /// Real audio is about to be played: fades in after silence and records the frames.
    pub fn process(&mut self, samples: &mut [f32]) {
        if samples.is_empty() {
            return;
        }
        if matches!(self.state, EnvelopeState::Silent | EnvelopeState::FadingOut) {
            self.state = EnvelopeState::FadingIn;
            self.pos = 0;
        }
        if self.state == EnvelopeState::FadingIn {
            let left = self.fade_in_frames - self.pos;
            for frame in samples.chunks_exact_mut(self.channels).take(left) {
                self.pos += 1;
                let gain = smooth_step(self.pos as f32 / self.fade_in_frames as f32);
                frame.iter_mut().for_each(|s| *s *= gain);
            }
            if self.pos >= self.fade_in_frames {
                self.state = EnvelopeState::Open;
            }
        }
        self.remember(samples);
    }

    /// Records frames which were played without [`Self::process`] (the bit-perfect path).
    pub fn remember(&mut self, samples: &[f32]) {
        let size = self.history.len();
        let recent = &samples[samples.len().saturating_sub(size)..];
        let at = self.history_pos * self.channels;
        let first = recent.len().min(size - at);
        self.history[at..at + first].copy_from_slice(&recent[..first]);
        self.history[..recent.len() - first].copy_from_slice(&recent[first..]);
        self.history_pos = (self.history_pos + recent.len() / self.channels) % self.fade_out_frames;
    }

    /// Nothing happens when silent or already fading out.
    pub fn begin_fade_out(&mut self) {
        if matches!(self.state, EnvelopeState::Silent | EnvelopeState::FadingOut) {
            return;
        }
        // the last frames played, newest first
        let n = self.fade_out_frames;
        for (k, frame) in self.tail.chunks_exact_mut(self.channels).enumerate() {
            let src = (self.history_pos + n - 1 - k) % n * self.channels;
            let gain = 1. - smooth_step((k + 1) as f32 / n as f32);
            for (d, s) in frame.iter_mut().zip(&self.history[src..]) {
                *d = s * gain;
            }
        }
        self.state = EnvelopeState::FadingOut;
        self.pos = 0;
    }

    /// Writes the next frames of the fade-out; returns fewer frames than asked for when it is
    /// complete (then: silent).
    pub fn render_fade_out(&mut self, out: &mut [f32]) -> usize {
        if self.state != EnvelopeState::FadingOut {
            return 0;
        }
        let n = (out.len() / self.channels).min(self.fade_out_frames - self.pos);
        let at = self.pos * self.channels;
        out[..n * self.channels].copy_from_slice(&self.tail[at..at + n * self.channels]);
        self.pos += n;
        if self.pos >= self.fade_out_frames {
            self.close();
        }
        n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unity_leaves_samples_untouched() {
        let mut gain = GainRamp::new(48000, 15., 1.);
        assert!(gain.is_unity());
        let original = [0.1, -0.7, 1e-30, 0.999_999, -1., 0.333_333];
        let mut samples = original;
        gain.apply(&mut samples, 2);
        assert_eq!(samples, original);
    }

    #[test]
    fn ramps_smoothly_to_the_target() {
        let ramp = 720;
        let mut gain = GainRamp::new(48000, 15., 1.);
        gain.set_target(0.25);
        assert!(!gain.is_unity());
        let mut samples = vec![1.; ramp * 2 * 2];
        // in uneven pieces
        let (a, b) = samples.split_at_mut(101 * 2);
        gain.apply(a, 2);
        gain.apply(b, 2);
        assert!(samples[0] > 0.99);
        let step = 0.75 / ramp as f32;
        for w in samples.chunks(2).collect::<Vec<_>>().windows(2) {
            assert!(w[1][0] <= w[0][0] && w[0][0] - w[1][0] <= step * 1.01);
            assert_eq!(w[0][0], w[0][1]);
        }
        assert_eq!(samples[(ramp - 1) * 2], 0.25);
        assert_eq!(samples.last(), Some(&0.25));

        gain.set_target(1.);
        let mut more = vec![0.5; ramp * 2];
        gain.apply(&mut more, 2);
        assert!(gain.is_unity());

        for (wanted, expected) in [(-1., 0.), (f32::NAN, 0.), (100., 16.)] {
            gain.set_target(wanted);
            assert_eq!(gain.target, expected);
        }
    }

    #[test]
    fn envelope_fades_in_and_mirrors_the_fade_out() {
        let mut envelope = OutputEnvelope::new(48000, 2, 5., 10.);
        assert_eq!(envelope.state(), EnvelopeState::Silent);
        let mut a = vec![0.5; 960 * 2];
        envelope.process(&mut a);
        assert!(a[0] < 0.001);
        assert_eq!(a[960 * 2 - 1], 0.5);

        let mut b: Vec<f32> = (0..960 * 2)
            .map(|i| (0.8 * (std::f64::consts::TAU * 440. * f64::from(i / 2) / 48000.).sin()) as f32)
            .collect();
        // uneven pieces, so the ring wraps
        let (b1, b2) = b.split_at_mut(777 * 2);
        envelope.process(b1);
        envelope.process(b2);
        assert_eq!(envelope.state(), EnvelopeState::Open);

        envelope.begin_fade_out();
        let n = envelope.fade_out_frames();
        let mut tail = vec![9.; n * 2];
        assert_eq!(envelope.render_fade_out(&mut tail[..(n - 10) * 2]), n - 10);
        let mut rest = vec![9.; 200];
        assert_eq!(envelope.render_fade_out(&mut rest), 10);
        assert_eq!(envelope.state(), EnvelopeState::Silent);
        assert!((tail[0] - b[959 * 2]).abs() < 0.01);
        assert!((tail[100] - b[(959 - 50) * 2]).abs() < 0.15);
        assert!(rest[9 * 2].abs() < 1e-6);

        envelope.begin_fade_out();
        assert_eq!(envelope.state(), EnvelopeState::Silent);
    }
}
