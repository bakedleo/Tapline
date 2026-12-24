//! The device and network independent parts of the AirPlay 2 player: output format selection,
//! sample conversion, timing arithmetic, drift correction, concealment of lost packets, flushes
//! and the control packets of realtime streams.

use super::decoder::{AudioCodec, AudioFormat, OUTPUT_CHANNELS};
use crate::clock::NS_PER_SECOND;
use std::collections::VecDeque;
use std::f64::consts::PI;

/// PCM written to the audio output (interleaved, little endian; 24 bit samples are packed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcmFormat {
    pub sample_rate: u32,
    pub channels: usize,
    pub bits_per_sample: u16,
    pub is_float: bool,
}

impl PcmFormat {
    pub fn bytes_per_frame(&self) -> usize {
        self.channels * usize::from(self.bits_per_sample) / 8
    }

    /// The output keeps the rate of the stream and its sample format: ALAC as integer PCM (which
    /// the audio output passes unchanged in exclusive mode with a gain of 1), AAC as float.
    pub fn for_stream(format: &AudioFormat) -> Self {
        let (bits_per_sample, is_float) = match format.codec {
            AudioCodec::Alac if format.bit_depth > 16 => (24, false),
            AudioCodec::Alac => (16, false),
            AudioCodec::Aac => (32, true),
        };
        let sample_rate = if format.sample_rate > 0 { format.sample_rate } else { 44100 };
        Self { sample_rate, channels: OUTPUT_CHANNELS, bits_per_sample, is_float }
    }

    pub fn describe(&self) -> &'static str {
        match (self.is_float, self.bits_per_sample) {
            (true, _) => "32-bit float",
            (_, 24) => "24-bit",
            (_, 32) => "32-bit",
            _ => "16-bit",
        }
    }

    /// Appends float samples in this format. Values which came from 16 or 24 bit integers are
    /// converted back exactly; others are rounded and clipped.
    pub fn convert(&self, samples: &[f32], out: &mut Vec<u8>) {
        if self.is_float {
            out.reserve(samples.len() * 4);
            out.extend(samples.iter().flat_map(|s| s.to_le_bytes()));
            return;
        }
        let bytes = usize::from(self.bits_per_sample / 8);
        let scale = (1i64 << (self.bits_per_sample - 1)) as f64;
        out.reserve(samples.len() * bytes);

        for &sample in samples {
            // (a NaN becomes 0 with the conversion)
            let v = (f64::from(sample) * scale).clamp(-scale, scale - 1.).round() as i32;
            out.extend_from_slice(&v.to_le_bytes()[..bytes]);
        }
    }
}

/// AirPlay volume in 1/1000 dB (-144 dB and below is mute) to a linear gain.
pub fn volume_to_gain(milli_db: i64) -> f32 {
    match milli_db {
        ..=-144_000 => 0.,
        0.. => 1.,
        _ => 10f64.powf(milli_db as f64 * 0.00005) as f32,
    }
}

pub fn frames_to_ns(frames: i64, sample_rate: u32) -> i64 {
    if sample_rate == 0 {
        return 0;
    }
    // split into seconds and the rest: no overflow
    let rate = i64::from(sample_rate);
    frames / rate * NS_PER_SECOND + frames % rate * NS_PER_SECOND / rate
}

/// Rounded to the nearest frame.
pub fn ns_to_frames(ns: i64, sample_rate: u32) -> i64 {
    let rate = i64::from(sample_rate);
    let rest = (ns % NS_PER_SECOND) as f64 * f64::from(sample_rate) / NS_PER_SECOND as f64;
    ns / NS_PER_SECOND * rate + rest.round() as i64
}

/// Signed distance a - b of two wrapping RTP timestamps.
pub fn rtp_diff(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

/// Signed distance a - b of two wrapping 23 bit sequence numbers of buffered streams.
pub fn seq_diff(a: u32, b: u32) -> i32 {
    (a.wrapping_sub(b) << 9) as i32 >> 9
}

/// Local time at which the sample `rtp` is due, given that `anchor_rtp` is due at `anchor_ns`.
pub fn rtp_to_local_ns(anchor_ns: i64, anchor_rtp: u32, rtp: u32, sample_rate: u32) -> i64 {
    anchor_ns.saturating_add(frames_to_ns(rtp_diff(rtp, anchor_rtp).into(), sample_rate))
}

/// Keeps the playback on the anchor's schedule.
///
/// It is fed with measurements of the timing error (when the next sample written will be heard
/// minus when it is due; positive = late) and decides how many frames to drop (late) or to insert
/// (early) per block. This corrects the drift of the sender's clock against the local one and that
/// of the audio device's clock.
///
/// The output takes the audio in chunks of a render period and its latency report is accurate to
/// about half a period, so the measurements scatter in a sawtooth: the middle of their range over
/// a short window is the error, which is smoothed then. Small errors are corrected slowly by single
/// frames (the tempo changes by at most 0.1 %, inaudible), larger ones faster; an error too large
/// to be corrected inaudibly asks for a resynchronization.
#[derive(Clone, Debug)]
pub struct DriftController {
    sample_rate: u32,
    window: Option<Window>,
    error_ns: Option<f64>,
    correcting: bool,
    credit: f64,
    large_error_windows: u32,
}

#[derive(Clone, Debug)]
struct Window {
    start_ns: i64,
    min_ns: i64,
    max_ns: i64,
}

impl DriftController {
    pub const WINDOW_NS: i64 = 100_000_000;
    pub const SMOOTHING: f64 = 0.3;
    pub const START_BAND_NS: f64 = 400_000.;
    pub const DEAD_BAND_NS: f64 = 150_000.;
    pub const TIME_CONSTANT_S: f64 = 2.;
    pub const MAX_PPM: f64 = 1000.;
    pub const FAST_BAND_NS: f64 = 5_000_000.;
    pub const MAX_FAST_PPM: f64 = 4000.;
    pub const MIN_FRAMES_PER_CORRECTION: usize = 128;
    pub const RESYNC_THRESHOLD_NS: i64 = 30_000_000;
    pub const RESYNC_WINDOWS: u32 = 3;

    pub fn new(sample_rate: u32) -> Self {
        Self {
            sample_rate: if sample_rate > 0 { sample_rate } else { 44100 },
            window: None,
            error_ns: None,
            correcting: false,
            credit: 0.,
            large_error_windows: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.sample_rate);
    }

    pub fn set_sample_rate(&mut self, sample_rate: u32) {
        if sample_rate > 0 {
            self.sample_rate = sample_rate;
        }
    }

    pub fn add_measurement(&mut self, now_ns: i64, error_ns: i64) {
        let Some(window) = &mut self.window else {
            self.window = Some(Window { start_ns: now_ns, min_ns: error_ns, max_ns: error_ns });
            return;
        };
        window.min_ns = window.min_ns.min(error_ns);
        window.max_ns = window.max_ns.max(error_ns);

        if now_ns - window.start_ns >= Self::WINDOW_NS {
            let middle = window.min_ns + (window.max_ns - window.min_ns) / 2;
            self.window = None;
            self.close_window(middle);
        }
    }

    fn close_window(&mut self, middle_ns: i64) {
        let middle = middle_ns as f64;
        self.error_ns = Some(match self.error_ns {
            None => middle,
            Some(error) => error + (middle - error) * Self::SMOOTHING,
        });
        if middle_ns.abs() > Self::RESYNC_THRESHOLD_NS {
            self.large_error_windows += 1;
        } else {
            self.large_error_windows = 0;
        }
    }

    /// Smoothed timing error, positive = late.
    pub fn error_ns(&self) -> Option<i64> {
        self.error_ns.map(|e| e.round() as i64)
    }

    /// Current correction rate, positive = dropping frames.
    pub fn correction_ppm(&self) -> f64 {
        match self.error_ns {
            Some(error) if self.correcting => {
                let ppm = error / NS_PER_SECOND as f64 / Self::TIME_CONSTANT_S * 1e6;
                let fast = error.abs() > Self::FAST_BAND_NS;
                let max = if fast { Self::MAX_FAST_PPM } else { Self::MAX_PPM };
                ppm.clamp(-max, max)
            }
            _ => 0.,
        }
    }

    pub fn needs_resync(&self) -> bool {
        self.large_error_windows >= Self::RESYNC_WINDOWS
    }

    /// Frames to drop (> 0) or to insert (< 0) in the next block; the correction is accounted for
    /// in the estimate at once.
    pub fn take_correction(&mut self, block_frames: usize) -> i32 {
        let Some(error) = self.error_ns else {
            return 0;
        };
        if block_frames == 0 {
            return 0;
        }
        if !self.correcting && error.abs() > Self::START_BAND_NS {
            self.correcting = true;
        } else if self.correcting && error.abs() < Self::DEAD_BAND_NS {
            self.correcting = false;
            self.credit = 0.;
        }
        if !self.correcting {
            return 0;
        }
        self.credit += self.correction_ppm() * 1e-6 * block_frames as f64;

        let max = (block_frames / Self::MIN_FRAMES_PER_CORRECTION).max(1) as f64;
        let frames = self.credit.trunc().clamp(-max, max) as i32;
        self.credit -= f64::from(frames);

        if frames != 0 {
            // dropping frames makes the next sample play earlier: the measurements change at once
            let shift = frames_to_ns(frames.into(), self.sample_rate);
            self.error_ns = Some(error - shift as f64);
            if let Some(window) = &mut self.window {
                window.min_ns -= shift;
                window.max_ns -= shift;
            }
        }
        frames
    }
}

/// Drops (> 0) or inserts (< 0) frames of interleaved audio, spread evenly over the block. Each one
/// is a smooth slip by one sample: over a short window the signal is interpolated from its position
/// to the neighbouring one, so there is no discontinuity. Returns the number of frames actually
/// dropped or inserted (the block may be too short).
pub fn apply_drift_correction(block: &mut Vec<f32>, channels: usize, correction: i32) -> i32 {
    const MAX_FADE: usize = 64;
    if channels == 0 {
        return 0;
    }
    let frames = block.len() / channels;
    let count = (correction.unsigned_abs() as usize).min(frames / 4);
    if count == 0 {
        return 0;
    }
    let drop = correction > 0;
    // each slip needs a window of fade + 2 frames of its own
    let segment = frames / count;
    let fade = segment.saturating_sub(3).clamp(1, MAX_FADE);

    let mut out = Vec::with_capacity((frames + count) * channels);
    let mut src = 0;
    // interpolates between the frames a and b
    let mix = |out: &mut Vec<f32>, a: usize, b: usize, t: f32| {
        for c in 0..channels {
            out.push((1. - t) * block[a * channels + c] + t * block[b * channels + c]);
        }
    };
    for k in 0..count {
        // in the middle of its segment, at least one frame from the start
        let p = (k * segment + (segment - fade - 1) / 2).max(1);
        if p > src {
            out.extend_from_slice(&block[src * channels..p * channels]);
        }
        if drop {
            // fade frames out of fade + 1 input frames: position p .. p + 1
            for i in 0..fade {
                mix(&mut out, p + i, p + i + 1, (i as f32 + 0.5) / fade as f32);
            }
            src = p + fade + 1;
        } else {
            // fade + 1 frames out of fade input frames: position p .. p - 1
            for i in 0..=fade {
                mix(&mut out, p + i, p + i - 1, (i as f32 + 0.5) / (fade + 1) as f32);
            }
            src = p + fade;
        }
    }
    out.extend_from_slice(&block[src * channels..frames * channels]);
    *block = out;
    if drop { count as i32 } else { -(count as i32) }
}

/// Raised cosine fade-in of the first `fade_frames` frames.
pub fn fade_in(samples: &mut [f32], channels: usize, fade_frames: usize) {
    if channels == 0 {
        return;
    }
    for (i, frame) in samples.chunks_exact_mut(channels).take(fade_frames).enumerate() {
        let gain = (0.5 - 0.5 * (PI * (i as f64 + 0.5) / fade_frames as f64).cos()) as f32;
        frame.iter_mut().for_each(|s| *s *= gain);
    }
}

/// Appends `frames` frames in place of missing audio: the previous audio continues backwards in
/// time (mirrored at its end, so there is no jump) and fades out within `fade_frames`, then there
/// is silence. The audio after the gap should be faded in.
pub fn conceal_gap(previous: &[f32], channels: usize, frames: usize, fade_frames: usize, out: &mut Vec<f32>) {
    if channels == 0 {
        return;
    }
    let start = out.len();
    out.resize(start + frames * channels, 0.);

    let mirrored = previous.chunks_exact(channels).rev().take(fade_frames);
    for (i, (dst, src)) in out[start..].chunks_exact_mut(channels).zip(mirrored).enumerate() {
        // fades out over `fade_frames` even if the gap is shorter
        let gain = (0.5 + 0.5 * (PI * (i as f64 + 0.5) / fade_frames as f64).cos()) as f32;
        for (d, s) in dst.iter_mut().zip(src) {
            *d = s * gain;
        }
    }
}

/// Detects gaps in the 16 bit sequence numbers of a realtime stream.
#[derive(Default)]
pub struct SequenceGapDetector {
    highest: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Gap {
    pub first: u16,
    pub count: u16,
}

impl SequenceGapDetector {
    /// Larger jumps are a new stream position, not lost packets.
    pub const MAX_GAP: i16 = 128;

    /// Returns the missing packets before `seq`, if any.
    pub fn on_packet(&mut self, seq: u16) -> Option<Gap> {
        let Some(highest) = self.highest else {
            self.highest = Some(seq);
            return None;
        };
        let distance = seq.wrapping_sub(highest) as i16;
        if distance <= 0 {
            // late, resent or duplicate packet
            return None;
        }
        self.highest = Some(seq);
        (2..=Self::MAX_GAP)
            .contains(&distance)
            .then(|| Gap { first: highest.wrapping_add(1), count: distance as u16 - 1 })
    }

    pub fn reset(&mut self) {
        self.highest = None;
    }
}

/// The pending flushes of a buffered stream.
#[derive(Default)]
pub struct FlushTracker {
    immediate_until: Option<u32>,
    deferred: VecDeque<(u32, u32)>,
}

impl FlushTracker {
    /// At most this many deferred flushes are pending (the oldest are dropped).
    pub const MAX_DEFERRED: usize = 64;
    const SEQ_MASK: u32 = 0x7fffff;

    /// Everything before `until` is dropped; pending deferred flushes are obsolete.
    pub fn immediate(&mut self, until: u32) {
        self.immediate_until = Some(until & Self::SEQ_MASK);
        self.deferred.clear();
    }

    /// `from..until` is dropped.
    pub fn deferred(&mut self, from: u32, until: u32) {
        let (from, until) = (from & Self::SEQ_MASK, until & Self::SEQ_MASK);
        if seq_diff(until, from) > 0 {
            // the list is checked for every frame: keep it short
            while self.deferred.len() >= Self::MAX_DEFERRED {
                self.deferred.pop_front();
            }
            self.deferred.push_back((from, until));
        }
    }

    pub fn is_flushed(&self, seq: u32) -> bool {
        self.immediate_until.is_some_and(|until| seq_diff(seq, until) < 0)
            || self.deferred.iter().any(|&(from, until)| seq_diff(seq, from) >= 0 && seq_diff(seq, until) < 0)
    }

    /// The stream reached `seq` (in receive order): finished flushes are removed.
    pub fn on_frame(&mut self, seq: u32) {
        if self.immediate_until.is_some_and(|until| seq_diff(seq, until) >= 0) {
            self.immediate_until = None;
        }
        self.deferred.retain(|&(_, until)| seq_diff(seq, until) < 0);
    }

    pub fn is_empty(&self) -> bool {
        self.immediate_until.is_none() && self.deferred.is_empty()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Realtime streams: asks the sender's control port for packets again (not a standard RTCP NACK).
pub fn resend_request(gap: Gap) -> [u8; 8] {
    let [f0, f1] = gap.first.to_be_bytes();
    let [c0, c1] = gap.count.to_be_bytes();
    [0x80, 0xD5, 0x00, 0x01, f0, f1, c0, c1]
}

/// Realtime streams: timing announcement on the control port (type 0xD7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RealtimeSync {
    /// the frame due at `network_ns` (still including the latency of the stream)
    pub rtp_time: u32,
    /// the frame being sent at `network_ns`
    pub current_rtp: u32,
    /// PTP time
    pub network_ns: i64,
    /// PTP clock (timeline)
    pub clock_id: u64,
}

impl RealtimeSync {
    pub fn parse(data: &[u8]) -> Option<Self> {
        // [0x80 or 0x90][0xD7][2][4 rtp time][8 network time][4 current rtp][8 clock id]
        if data.len() < 28 || data[1] & 0x7f != 0x57 {
            return None;
        }
        let be32 = |at: usize| u32::from_be_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]);
        let be64 = |at: usize| u64::from(be32(at)) << 32 | u64::from(be32(at + 4));

        // PTP times are < 2^32 s (larger values would overflow the signed arithmetic)
        let network_ns = be64(8);
        if network_ns >= (1 << 32) * 1_000_000_000 {
            return None;
        }
        Some(Self {
            rtp_time: be32(4),
            current_rtp: be32(16),
            network_ns: network_ns as i64,
            clock_id: be64(20),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(bit: u64) -> PcmFormat {
        PcmFormat::for_stream(&AudioFormat::from_airplay(bit).unwrap())
    }

    #[test]
    fn output_format_follows_the_stream() {
        let check = |bit, rate, bytes, name| {
            let pcm = stream(bit);
            assert_eq!((pcm.sample_rate, pcm.bytes_per_frame(), pcm.describe()), (rate, bytes, name));
        };
        check(0x40000, 44100, 4, "16-bit");
        check(0x200000, 48000, 6, "24-bit");
        check(0x400000, 44100, 8, "32-bit float");
        check(0x800000, 48000, 8, "32-bit float");
    }

    #[test]
    fn converts_to_the_output_format() {
        let s16: Vec<f32> = [0, 1, -32768, 32767, -12345].iter().map(|&v| v as f32 / 32768.).collect();
        let mut out = vec![0xAA]; // appended
        stream(0x40000).convert(&s16, &mut out);
        assert_eq!(out[0], 0xAA);
        let values: Vec<i16> = out[1..].chunks(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(values, [0, 1, -32768, 32767, -12345]);

        out.clear();
        stream(0x40000).convert(&[1.5, -1.5, f32::NAN], &mut out);
        assert_eq!(out, [0xff, 0x7f, 0x00, 0x80, 0, 0]);

        out.clear();
        stream(0x200000).convert(&[0x123456 as f32 / 8388608., -1. / 8388608., -1.], &mut out);
        assert_eq!(out, [0x56, 0x34, 0x12, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x80]);

        out.clear();
        stream(0x400000).convert(&s16, &mut out);
        assert_eq!(out[4..8], s16[1].to_le_bytes());
        assert_eq!(out.len(), s16.len() * 4);
    }

    #[test]
    fn volume() {
        assert_eq!(volume_to_gain(0), 1.);
        assert_eq!(volume_to_gain(1000), 1.);
        assert_eq!(volume_to_gain(-144_000), 0.);
        assert_eq!(volume_to_gain(-200_000), 0.);
        assert!((volume_to_gain(-20_000) - 0.1).abs() < 1e-6);
        assert!((volume_to_gain(-6_000) - 0.501187).abs() < 1e-5);
        assert!(volume_to_gain(-143_999) > 0.);
    }

    #[test]
    fn timing_arithmetic() {
        assert_eq!(frames_to_ns(44100, 44100), NS_PER_SECOND);
        assert_eq!(frames_to_ns(441, 44100), 10_000_000);
        assert_eq!(frames_to_ns(-48000, 48000), -NS_PER_SECOND);
        let year = 3600 * 24 * 365;
        assert_eq!(frames_to_ns(48000 * year, 48000), NS_PER_SECOND * year);
        assert_eq!(frames_to_ns(100, 0), 0);

        assert_eq!(ns_to_frames(NS_PER_SECOND, 48000), 48000);
        assert_eq!(ns_to_frames(10_000_000, 44100), 441);
        assert_eq!(ns_to_frames(11_000, 44100), 0);
        assert_eq!(ns_to_frames(12_000, 44100), 1);
        assert_eq!(ns_to_frames(-NS_PER_SECOND, 44100), -44100);

        assert_eq!(rtp_diff(0x100, 0xFFFFFF00), 512);
        assert_eq!(rtp_diff(0xFFFFFF00, 0x100), -512);
        let anchor = 1_000_000_000;
        assert_eq!(rtp_to_local_ns(anchor, 0xFFFFFF00, 0x100, 48000), anchor + frames_to_ns(512, 48000));
        assert_eq!(rtp_to_local_ns(anchor, 100, 0, 44100), anchor - frames_to_ns(100, 44100));

        assert_eq!(seq_diff(5, 3), 2);
        assert_eq!(seq_diff(1, 0x7fffff), 2);
        assert_eq!(seq_diff(0x7fffff, 1), -2);
    }

    #[test]
    fn drift_correction_slips_single_frames() {
        let mut block = vec![0.25; 352 * 2];
        assert_eq!(apply_drift_correction(&mut block, 2, 1), 1);
        assert_eq!(block.len(), 351 * 2);
        assert!(block.iter().all(|v| (v - 0.25).abs() < 1e-6));
        block = vec![0.25; 352 * 2];
        assert_eq!(apply_drift_correction(&mut block, 2, -2), -2);
        assert_eq!(block.len(), 354 * 2);
        assert!(block.iter().all(|v| (v - 0.25).abs() < 1e-6));

        // a ramp stays monotonic: no jumps
        for correction in [3, -3, 1, -1] {
            let mut ramp: Vec<f32> = (0..1024).map(|i| i as f32).collect();
            assert_eq!(apply_drift_correction(&mut ramp, 1, correction), correction);
            assert_eq!(ramp.len() as i32, 1024 - correction);
            assert_eq!((ramp[0], *ramp.last().unwrap()), (0., 1023.));
            assert!(ramp.windows(2).all(|w| w[1] > w[0] && w[1] - w[0] <= 2.));
        }
        // short blocks: at most one slip per 4 frames
        let mut tiny = vec![0.; 4 * 2];
        assert_eq!(apply_drift_correction(&mut tiny, 2, 5), 1);
        assert_eq!(tiny.len(), 3 * 2);
        assert_eq!(apply_drift_correction(&mut tiny, 2, 1), 0);
        assert_eq!(apply_drift_correction(&mut tiny, 2, 0), 0);
        // every size works
        for frames in 0..300 {
            for correction in -9..=9 {
                let mut block = vec![0.5; frames * 2];
                let done = apply_drift_correction(&mut block, 2, correction);
                assert_eq!(block.len() as i32, (frames as i32 - done) * 2);
            }
        }
    }

    #[test]
    fn drift_controller() {
        let mut drift = DriftController::new(48000);
        assert_eq!(drift.error_ns(), None);
        assert_eq!(drift.take_correction(1024), 0);

        // the measurements scatter by a -4 .. +4 ms sawtooth: the middle is the real error
        let mut now = 0;
        let mut feed = |drift: &mut DriftController, error: i64, duration: i64| {
            for i in 0..duration / 2_000_000 {
                drift.add_measurement(now, error + (i % 5 - 2) * 2_000_000);
                now += 2_000_000;
            }
        };
        let near = |drift: &DriftController, expected: i64, tolerance: i64| {
            let error = drift.error_ns().unwrap();
            assert!((error - expected).abs() <= tolerance, "{error}, expected {expected}");
        };
        // 0.1 ms: nothing to correct
        feed(&mut drift, 100_000, 1_000_000_000);
        near(&drift, 100_000, 1_000);
        assert_eq!(drift.take_correction(1024), 0);
        assert_eq!(drift.correction_ppm(), 0.);

        // 0.3 ms is within the hysteresis: still nothing
        feed(&mut drift, 300_000, 2_000_000_000);
        near(&drift, 300_000, 10_000);
        assert_eq!(drift.take_correction(1024), 0);

        // 2 ms late: frames are dropped, at most 0.1 % (and accounted for at once)
        drift.reset();
        feed(&mut drift, 2_000_000, 200_000_000);
        near(&drift, 2_000_000, 1_000);
        let mut dropped = 0;
        for _ in 0..100 {
            let frames = drift.take_correction(1024);
            assert!((0..=2).contains(&frames));
            dropped += frames;
        }
        assert!(dropped > 30 && dropped <= 103, "{dropped}");
        near(&drift, 2_000_000 - (f64::from(dropped) * 1e9 / 48000.) as i64, 1_000);
        assert!(drift.correction_ppm() > 0.);

        // 3 ms early: frames are inserted
        drift.reset();
        feed(&mut drift, -3_000_000, 200_000_000);
        assert_eq!(drift.take_correction(1024), -1);
        assert!(drift.correction_ppm() < 0.);

        // far off: resynchronize
        drift.reset();
        feed(&mut drift, 50_000_000, 200_000_000);
        assert!(!drift.needs_resync());
        feed(&mut drift, 50_000_000, 300_000_000);
        assert!(drift.needs_resync());
        feed(&mut drift, 0, 300_000_000);
        assert!(!drift.needs_resync());
    }

    #[test]
    fn fade_in_and_concealment() {
        let mut block = vec![1.; 256 * 2];
        fade_in(&mut block, 2, 128);
        assert!(block[0] < 0.001);
        assert_eq!(block[0], block[1]);
        assert!((1..128).all(|i| block[i * 2] > block[(i - 1) * 2]));
        assert!(block[128 * 2..].iter().all(|&v| v == 1.));

        let previous = [0.1, -0.1, 0.2, -0.2, 0.3, -0.3];
        let mut out = vec![9., 9.];
        conceal_gap(&previous, 2, 10, 4, &mut out);
        assert_eq!(out.len(), 2 + 20);
        assert_eq!(out[0], 9.);
        assert!((out[2] - 0.3).abs() < 0.05 && (out[3] + 0.3).abs() < 0.05);
        assert!(out[2].abs() > out[4].abs() && out[4].abs() > out[6].abs());
        assert!(out[2 + 3 * 2..].iter().all(|&v| v == 0.));

        let mut silence = Vec::new();
        conceal_gap(&[], 2, 5, 4, &mut silence);
        assert_eq!(silence, vec![0.; 10]);
    }

    #[test]
    fn sequence_gaps() {
        let mut detector = SequenceGapDetector::default();
        assert_eq!(detector.on_packet(100), None);
        assert_eq!(detector.on_packet(101), None);
        assert_eq!(detector.on_packet(105), Some(Gap { first: 102, count: 3 }));
        // late and resent packets
        assert_eq!(detector.on_packet(103), None);
        assert_eq!(detector.on_packet(105), None);

        detector.reset();
        assert_eq!(detector.on_packet(65534), None);
        assert_eq!(detector.on_packet(1), Some(Gap { first: 65535, count: 2 }));
        // a jump is a new position, not a loss
        assert_eq!(detector.on_packet(1000), None);
        assert_eq!(detector.on_packet(1002), Some(Gap { first: 1001, count: 1 }));
    }

    #[test]
    fn flushes() {
        let mut flush = FlushTracker::default();
        flush.immediate(100);
        assert!(flush.is_flushed(99) && !flush.is_flushed(100));
        assert!(flush.is_flushed(0x7fffff)); // before the wrap-around
        flush.on_frame(100);
        assert!(flush.is_empty());

        flush.deferred(200, 210);
        flush.deferred(300, 300); // empty
        assert!(!flush.is_flushed(199) && flush.is_flushed(200) && flush.is_flushed(209));
        assert!(!flush.is_flushed(210));
        flush.on_frame(205);
        assert!(!flush.is_empty());
        flush.on_frame(210);
        assert!(flush.is_empty());

        let count = 100;
        for i in 0..count {
            flush.deferred(1000 + i * 10, 1000 + i * 10 + 5);
        }
        let first_kept = count - FlushTracker::MAX_DEFERRED as u32;
        assert!(!flush.is_flushed(1000));
        assert!(!flush.is_flushed(1000 + (first_kept - 1) * 10));
        assert!(flush.is_flushed(1000 + first_kept * 10));
        assert!(flush.is_flushed(1000 + (count - 1) * 10));
    }

    #[test]
    fn realtime_control_packets() {
        let gap = Gap { first: 0x1234, count: 3 };
        assert_eq!(resend_request(gap), [0x80, 0xD5, 0x00, 0x01, 0x12, 0x34, 0x00, 0x03]);

        let mut packet = vec![0x90, 0xD7, 0, 4];
        packet.extend(100_000u32.to_be_bytes());
        packet.extend(5_000_000_123u64.to_be_bytes());
        packet.extend(177_175u32.to_be_bytes());
        packet.extend(0x0102030405060708u64.to_be_bytes());
        let sync = RealtimeSync::parse(&packet).unwrap();
        assert_eq!(
            sync,
            RealtimeSync {
                rtp_time: 100_000,
                current_rtp: 177_175,
                network_ns: 5_000_000_123,
                clock_id: 0x0102030405060708
            }
        );
        assert_eq!(RealtimeSync::parse(&packet[..27]), None);
        packet[1] = 0xD6;
        assert_eq!(RealtimeSync::parse(&packet), None);
        packet[1] = 0xD7;
        packet[8] = 0x80; // would overflow
        assert_eq!(RealtimeSync::parse(&packet), None);
    }
}
