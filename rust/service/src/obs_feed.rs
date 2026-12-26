//! The audio of a receiver on its way to OBS: gain, mute, limiter.

use crate::shared_memory::{AudioRing, FLAG_FEED_ENABLED, FLAG_LOW_LATENCY};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::*};
use std::sync::{Arc, Mutex, PoisonError};
use tapline_engine::clock::local_time_ns;

/// -1 dBFS
const LIMITER_THRESHOLD: f32 = 0.891251;
/// AirPlay's volume for mute, in 1/1000 dB
pub const MUTE: i64 = -144_000;

#[derive(Clone, Debug, PartialEq)]
pub struct FeedOptions {
    pub enabled: bool,
    pub paused: bool,
    pub gain_db: f32,
    /// silent while the sender is muted
    pub follow_mute: bool,
    pub limiter: bool,
    /// OBS gets the audio at once, not when the speakers play it
    pub low_latency: bool,
}

impl Default for FeedOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            paused: false,
            gain_db: -6.,
            follow_mute: true,
            limiter: true,
            low_latency: false,
        }
    }
}

/// The highest level since it was last asked for.
#[derive(Default)]
pub struct PeakMeter(AtomicU32);

impl PeakMeter {
    pub fn add(&self, peak: f32) {
        // (the bits of positive floats are in the order of their values)
        self.0.fetch_max(peak.max(0.).to_bits(), Relaxed);
    }

    pub fn take(&self) -> f32 {
        f32::from_bits(self.0.swap(0, Relaxed))
    }
}

/// The linear gain of an AirPlay volume in 1/1000 dB.
pub fn volume_to_gain(milli_db: i64) -> f32 {
    if milli_db <= MUTE { 0. } else { 10f64.powf(milli_db as f64 * 0.00005) as f32 }
}

/// What went to OBS, for the log.
#[derive(Default)]
struct Sent {
    /// of sound: in the ring, silent by "pause" or the sender's mute, left out as the feed is off
    ms: f64,
    paused_ms: f64,
    muted_ms: f64,
    off_ms: f64,
    peak: f32,
    /// the time until it's due, when it comes here
    ahead_ns: Option<(i64, i64)>,
    last_ns: i64,
    is_told: bool,
}

impl Sent {
    fn text(&self, readers: i32) -> String {
        let peak =
            if self.peak > 0. { format!("{:.1} dBFS", 20. * self.peak.log10()) } else { "none".into() };
        let (least, most) = self.ahead_ns.unwrap_or_default();
        format!(
            "{:.1} s of sound (peak {peak}), here {} to {} ms before it's due, {readers} sources read it; {:.1} s of it silent by a pause, {:.1} s as the sender is muted; {:.1} s not sent, as the feed is off",
            self.ms / 1000.,
            least / 1_000_000,
            most / 1_000_000,
            self.paused_ms / 1000.,
            self.muted_ms / 1000.,
            self.off_ms / 1000.
        )
    }
}

struct State {
    options: FeedOptions,
    sent: Sent,
    limiter_gain: f32,
    scratch: Vec<f32>,
}

pub struct ObsFeed {
    ring: Arc<AudioRing>,
    state: Mutex<State>,
    sender_volume: AtomicI64,
    peak: PeakMeter,
    /// "at once" isn't possible: what comes has to fit to a picture
    is_timed: AtomicBool,
}

impl ObsFeed {
    pub fn new(ring: Arc<AudioRing>, options: FeedOptions) -> Self {
        let state =
            State { options: options.clone(), sent: Sent::default(), limiter_gain: 1., scratch: Vec::new() };
        let this = Self {
            ring,
            state: Mutex::new(state),
            sender_volume: AtomicI64::new(0),
            peak: Default::default(),
            is_timed: AtomicBool::new(false),
        };
        this.set_options(options);
        this
    }

    pub fn set_options(&self, options: FeedOptions) {
        self.ring.set_flag(FLAG_FEED_ENABLED, options.enabled && !options.paused);
        self.ring.set_flag(FLAG_LOW_LATENCY, options.low_latency && !self.is_timed.load(Relaxed));
        self.state.lock().unwrap_or_else(PoisonError::into_inner).options = options;
    }

    /// The sound of a video comes before it's due, and is part of a picture: "low latency" isn't for it.
    pub fn set_timed(&self, is_timed: bool) {
        if self.is_timed.swap(is_timed, Relaxed) != is_timed {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            self.ring.set_flag(FLAG_LOW_LATENCY, state.options.low_latency && !is_timed);
        }
    }

    pub fn is_low_latency(&self) -> bool {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).options.low_latency
    }

    pub fn set_sender_volume(&self, milli_db: i64) {
        self.sender_volume.store(milli_db, Relaxed);
    }

    pub fn process(&self, samples: &[f32], sample_rate: u32, channels: u16, due_ns: i64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let State { options, sent, limiter_gain, scratch } = &mut *state;
        if channels == 0 || sample_rate == 0 || samples.is_empty() {
            return;
        }
        let ms = samples.len() as f64 * 1000. / f64::from(channels) / f64::from(sample_rate);
        let now = local_time_ns();
        sent.last_ns = now;
        if !options.enabled {
            sent.off_ms += ms;
            return;
        }
        let muted = options.follow_mute && self.sender_volume.load(Relaxed) <= MUTE;
        sent.ms += ms;
        if options.paused {
            sent.paused_ms += ms;
        } else if muted {
            sent.muted_ms += ms;
        }
        let ahead = due_ns.saturating_sub(now);
        let (least, most) = sent.ahead_ns.unwrap_or((ahead, ahead));
        sent.ahead_ns = Some((least.min(ahead), most.max(ahead)));
        let gain = if options.paused || muted { 0. } else { 10f32.powf(options.gain_db / 20.) };
        // the limiter acts at once, and lets go within about 100 ms
        let release = 1. - (-1. / (0.1 * sample_rate as f32)).exp();
        scratch.clear();
        scratch.extend(samples.iter().map(|sample| sample * gain));
        let mut peak = 0f32;
        for frame in scratch.chunks_mut(channels.into()) {
            let mut frame_peak = frame.iter().fold(0f32, |peak, sample| peak.max(sample.abs()));
            if options.limiter {
                let allowed =
                    if frame_peak > LIMITER_THRESHOLD { LIMITER_THRESHOLD / frame_peak } else { 1. };
                *limiter_gain = allowed.min(*limiter_gain + (1. - *limiter_gain) * release);
                if *limiter_gain < 0.9999 {
                    frame.iter_mut().for_each(|sample| *sample *= *limiter_gain);
                    frame_peak *= *limiter_gain;
                }
            } else {
                frame.iter_mut().for_each(|sample| *sample = sample.clamp(-1., 1.));
                frame_peak = frame_peak.min(1.);
            }
            peak = peak.max(frame_peak);
        }
        self.peak.add(peak);
        sent.peak = sent.peak.max(peak);
        let is_timed = self.is_timed.load(Relaxed);
        let due_ns = if options.low_latency && !is_timed { local_time_ns() } else { due_ns };
        self.ring.write(scratch, sample_rate, channels, due_ns, peak == 0.);
    }

    pub fn flush(&self) {
        self.ring.flush();
    }

    /// Now and then: a line for the log after the first seconds of a session, and one at its end.
    pub fn report(&self) -> Option<String> {
        const FIRST_MS: f64 = 10_000.;
        /// (a short pause isn't the end)
        const END_NS: i64 = 30_000_000_000;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let sent = &mut state.sent;
        let all = sent.ms + sent.off_ms;
        if all > 0. && local_time_ns() - sent.last_ns > END_NS {
            return Some(format!("for OBS, in all: {}", std::mem::take(sent).text(self.ring.readers())));
        }
        if all < FIRST_MS || std::mem::replace(&mut sent.is_told, true) {
            return None;
        }
        Some(format!("for OBS so far: {}", sent.text(self.ring.readers())))
    }

    /// Two notes to test the way to OBS, at their own level.
    pub fn play_chime(&self) {
        const RATE: usize = 48000;
        const NOTE: usize = RATE / 4;
        let samples: Vec<f32> = (0..3 * NOTE)
            .flat_map(|i| {
                let t = i as f32 / RATE as f32;
                let (frequency, start) = if i < NOTE { (880., 0.) } else { (1318.5, 0.25) };
                let envelope = (-6. * (t - start)).exp() * ((i % NOTE) as f32 / 240.).min(1.);
                [0.35 * envelope * (std::f32::consts::TAU * frequency * t).sin(); 2]
            })
            .collect();
        self.ring.write(&samples, RATE as u32, 2, local_time_ns() + 50_000_000, false);
    }

    /// The highest level since the last call.
    pub fn take_peak(&self) -> f32 {
        self.peak.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_memory::Scope;
    use crate::shared_memory::tests::{flags, last_block, written};

    fn feed(id: &str, options: FeedOptions) -> (Arc<AudioRing>, ObsFeed) {
        let ring = Arc::new(AudioRing::create(Scope::Local, id).unwrap());
        (ring.clone(), ObsFeed::new(ring, options))
    }

    #[test]
    fn ignores_the_volume_of_the_sender() {
        let (ring, feed) =
            feed("feedtest1", FeedOptions { gain_db: 0., limiter: false, ..Default::default() });
        feed.set_sender_volume(-20_000);
        feed.process(&[0.5; 200], 44100, 2, 0);
        assert_eq!(last_block(&ring).0, [0.5; 200]);
        feed.process(&[3.; 200], 44100, 2, 0);
        assert_eq!(last_block(&ring).0, [1.; 200]);
    }

    #[test]
    fn mute_gain_and_limiter() {
        let (ring, feed) = feed("feedtest2", FeedOptions::default());
        feed.set_sender_volume(MUTE);
        feed.process(&[0.9; 200], 48000, 2, 0);
        assert_eq!(last_block(&ring), (vec![0.; 200], true));
        feed.set_sender_volume(0);
        feed.process(&[0.9; 200], 48000, 2, 0);
        assert!((last_block(&ring).0[0] - 0.9 * 0.501187).abs() < 1e-4);
        feed.take_peak();

        // 0.9 * 2: held at -1 dBFS
        feed.set_options(FeedOptions { gain_db: 6., ..Default::default() });
        feed.process(&[0.9; 9600], 48000, 2, 0);
        let (samples, silent) = last_block(&ring);
        assert!(!silent && samples.iter().all(|s| *s <= 0.8913 && *s > 0.85));
        assert!(feed.take_peak() > 0.85);
        assert_eq!(feed.take_peak(), 0.);

        feed.set_options(FeedOptions { enabled: false, ..Default::default() });
        let before = written(&ring);
        feed.process(&[0.9; 200], 48000, 2, 0);
        assert_eq!(written(&ring), before);
        assert_eq!(flags(&ring) & FLAG_FEED_ENABLED, 0);
        feed.play_chime();
        assert_eq!(written(&ring), before + 75);
    }

    #[test]
    fn tells_what_was_sent() {
        let (_ring, feed) = feed("feedtest4", FeedOptions::default());
        let second = [0.5; 2 * 48000];
        assert_eq!(feed.report(), None);
        for _ in 0..9 {
            feed.process(&second, 48000, 2, local_time_ns() + 80_000_000);
        }
        assert_eq!(feed.report(), None);
        feed.set_sender_volume(MUTE);
        feed.process(&second, 48000, 2, local_time_ns() + 20_000_000);
        let text = feed.report().unwrap();
        assert!(text.contains("so far: 10.0 s of sound (peak -12.0 dBFS)"), "{text}");
        assert!(text.contains(" 1.0 s as the sender is muted") && text.contains(" 0 sources"), "{text}");
        assert_eq!(feed.report(), None);
        feed.set_options(FeedOptions { enabled: false, ..Default::default() });
        feed.process(&second, 48000, 2, 0);
        feed.state.lock().unwrap().sent.last_ns -= 31_000_000_000;
        let text = feed.report().unwrap();
        assert!(text.contains("in all: 10.0 s") && text.contains(" 1.0 s not sent"), "{text}");
        assert_eq!(feed.report(), None);
    }

    #[test]
    fn low_latency_isnt_for_videos() {
        let (ring, feed) = feed("feedtest3", FeedOptions { low_latency: true, ..Default::default() });
        assert_ne!(flags(&ring) & FLAG_LOW_LATENCY, 0);
        feed.set_timed(true);
        assert_eq!(flags(&ring) & FLAG_LOW_LATENCY, 0);
        feed.set_options(FeedOptions { low_latency: true, ..Default::default() });
        assert_eq!(flags(&ring) & FLAG_LOW_LATENCY, 0);
        feed.set_timed(false);
        assert_ne!(flags(&ring) & FLAG_LOW_LATENCY, 0);
    }

    #[test]
    fn volumes() {
        assert_eq!(volume_to_gain(0), 1.);
        assert!((volume_to_gain(-20_000) - 0.1).abs() < 1e-6);
        assert_eq!(volume_to_gain(MUTE), 0.);
    }
}
