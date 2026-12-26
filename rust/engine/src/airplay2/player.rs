//! The player thread of an AirPlay 2 session.
//!
//! It keeps a short stretch of decoded audio in the pipe to the audio output. The next sample
//! written to the pipe will be heard at
//!
//!   now + (audio in the pipe) + (latency reported by the output),
//!
//! and is due at the anchor's time for its timestamp. The playback starts with silence of exactly
//! the right length (or skips what's due already); afterwards the difference is measured
//! continuously and corrected with single-frame slips (inaudible). This keeps the playback within
//! about a millisecond of the sender's schedule, whatever the drift of the PTP, local and device
//! clocks, which is what keeps several speakers of a group in sync.
//!
//! The output takes the pipe in chunks of a render period, so a single measurement is off by up to
//! half a period: before the start, the time at which the stream written so far will have been heard
//! is filtered the same way as the drift measurements, and the start is computed from it.
//!
//! The end-to-end latency is decided by the sender. Pause, skip and stop take effect immediately
//! (the pipe and the device buffer are discarded).

use super::decoder::{AudioCodec, AudioFormat, Decoder, OUTPUT_CHANNELS};
use super::playback::*;
use super::session::{Anchor, AudioFrame, Guard, REALTIME_SYNC_WAIT_NS, Shared, State, StreamType, ms};
use crate::clock::{NS_PER_SECOND, TimerResolution, local_time_ns};
use crate::output::format::PcmFormat;
use crate::output::pipe::AudioPipe;
use crate::power::{KeepAwake, never_wait_for_other_programs};
use std::sync::Arc;
use std::sync::atomic::Ordering::*;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MS: i64 = 1_000_000;
/// Decoded audio kept in the pipe (more if the device takes larger chunks).
const PIPE_TARGET_NS: i64 = 40 * MS;
/// Without a latency report of the output the playback starts after this time anyway.
const TIMING_TIMEOUT_NS: i64 = 500 * MS;
/// The output's latency report is trusted this long after the output started reading.
const OUTPUT_SETTLE_NS: i64 = 100 * MS;
/// After a discard the output refills its device buffer.
const DISCARD_SETTLE_NS: i64 = 30 * MS;
/// Assumed if the output doesn't report its latency (about that of the shared mode).
const DEFAULT_OUTPUT_LATENCY_NS: i64 = 40 * MS;
/// An anchor further ahead than this is wrong (clock problems): play without synchronization.
const MAX_ANCHOR_LEAD_NS: i64 = 10 * NS_PER_SECOND;
/// A resume continues from the pause position if the anchor is at most this much before it.
const MAX_RESUME_LEAD_NS: i64 = 5 * NS_PER_SECOND;
/// Without timing from the sender: a larger jump of the timestamps is a new timeline.
const TIMELINE_JUMP_NS: i64 = 2 * NS_PER_SECOND;
/// After a restart without the sender's timing: frames up to this far before the heard position
/// count as heard (further back is another timeline, e.g. the next track).
const HEARD_WINDOW_NS: i64 = 30 * NS_PER_SECOND;
/// Without audio the output stays open this long (silence), so the playback resumes at once.
const LINGER_NS: i64 = 30 * NS_PER_SECOND;
const VOLUME_CHECK_NS: i64 = 20 * MS;
const INACTIVE_NS: i64 = NS_PER_SECOND;
/// about 3 ms: after starts and gaps
const FADE_IN_FRAMES: usize = 128;
/// about 6 ms: missing audio fades out
const CONCEAL_FADE_FRAMES: usize = 256;
/// audio kept for the concealment
const CONCEAL_TAIL_FRAMES: usize = 512;

/// The state of the audio output at a moment.
#[derive(Clone, Copy)]
struct Timing {
    /// audio in the pipe, not yet taken by the output
    pipe_ns: i64,
    latency_ns: i64,
    latency_reported: bool,
    /// when the next sample written to the pipe will be heard
    next_heard_ns: i64,
}

struct Output {
    pipe: Arc<AudioPipe>,
    thread: JoinHandle<()>,
    format: PcmFormat,
    /// since when the output has been reading
    reading_since_ns: Option<i64>,
    discarded_ns: Option<i64>,
    /// opened or discarded
    timing_reset_ns: i64,
    written_frames: i64,
    /// filters when the stream written so far will be heard
    delay: DriftController,
    gain: f32,
    gain_checked_ns: i64,
    bytes: Vec<u8>,
    _timer: TimerResolution,
}

impl Output {
    fn open(shared: &Shared, format: PcmFormat) -> std::io::Result<Self> {
        let now = local_time_ns();
        let pipe = Arc::new(AudioPipe::new(format));
        let gain = shared.host.speaker_gain();
        pipe.set_gain(gain);
        // the output starts with silence right away: the audio starts when it's due
        let silence = ns_to_frames(PIPE_TARGET_NS, format.sample_rate) as usize;
        let written_frames = pipe.write(&vec![0; silence * format.frame_bytes()]) as i64;
        Ok(Self {
            thread: shared.host.play(pipe.clone())?,
            pipe,
            format,
            reading_since_ns: None,
            discarded_ns: None,
            timing_reset_ns: now,
            written_frames,
            delay: DriftController::new(format.sample_rate),
            gain,
            gain_checked_ns: now,
            bytes: Vec::new(),
            // the player waits a few ms at a time: the default resolution (15.6 ms) is too coarse
            _timer: TimerResolution::one_ms(),
        })
    }

    fn ns(&self, frames: i64) -> i64 {
        frames_to_ns(frames, self.format.sample_rate)
    }

    /// Audio to keep in the pipe: the device takes a period at once.
    fn target_ns(&self) -> i64 {
        PIPE_TARGET_NS.max(self.ns(self.pipe.wanted_frames() as i64) + 10 * MS)
    }

    fn measure(&self, now: i64) -> Timing {
        let pipe_ns = self.ns(self.pipe.queued_frames() as i64);
        let reported = self.pipe.output_latency_ns();
        let latency_ns = if reported > 0 { reported } else { DEFAULT_OUTPUT_LATENCY_NS };
        Timing {
            pipe_ns,
            latency_ns,
            latency_reported: reported > 0,
            next_heard_ns: now + latency_ns + pipe_ns,
        }
    }

    /// How long before its time a frame has to be there, with a little for the threads.
    fn lead_ns(&self, timing: &Timing) -> i64 {
        self.target_ns() + timing.latency_ns + 10 * MS
    }

    /// Feeds the filter of [`Self::next_heard_ns`].
    fn track_delay(&mut self, timing: &Timing, now: i64) {
        if !self.pipe.is_being_read() {
            return;
        }
        let since = *self.reading_since_ns.get_or_insert(now);
        if now - since >= OUTPUT_SETTLE_NS && self.discarded_ns.is_none_or(|t| now - t >= DISCARD_SETTLE_NS) {
            // relative to the stream written so far: constant for a running output (apart from the
            // drift of the device's clock), whatever is written
            self.delay.add_measurement(now, timing.next_heard_ns - self.ns(self.written_frames));
        }
    }

    /// When the next sample written will be heard: filtered, if there is an estimate.
    fn next_heard_ns(&self, timing: &Timing) -> i64 {
        self.delay.error_ns().map_or(timing.next_heard_ns, |delay| self.ns(self.written_frames) + delay)
    }

    fn update_gain(&mut self, shared: &Shared) {
        let now = local_time_ns();
        if now - self.gain_checked_ns >= VOLUME_CHECK_NS {
            self.gain_checked_ns = now;
            let gain = shared.host.speaker_gain();
            if gain != self.gain {
                self.gain = gain;
                self.pipe.set_gain(gain);
            }
        }
    }

    fn write(&mut self, shared: &Shared, pcm: &[f32]) {
        let now = local_time_ns();
        let timing = self.measure(now);
        shared.latency_ns.store(timing.latency_ns, Relaxed);
        shared.host.on_pcm(pcm, self.format.sample_rate, now + timing.pipe_ns);
        self.bytes.clear();
        convert_to_output(pcm, &self.format, &mut self.bytes);
        self.written_frames += self.pipe.write(&self.bytes) as i64;
    }

    fn write_silence(&mut self, shared: &Shared, frames: i64) {
        // at most one second at a time
        let frames = frames.clamp(0, self.format.sample_rate.into()) as usize;
        if frames > 0 {
            self.write(shared, &vec![0.; frames * OUTPUT_CHANNELS]);
        }
    }

    /// Keeps the device busy until the audio is due.
    fn top_up_silence(&mut self, shared: &Shared, timing: &Timing) {
        self.write_silence(shared, ns_to_frames(self.target_ns() - timing.pipe_ns, self.format.sample_rate));
    }

    fn close(self, shared: &Shared) {
        self.pipe.discard();
        self.pipe.close();
        shared.host.on_flush();
        // (the thread ends by itself if the device takes longer)
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.thread.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Which frames aren't to be played any more when the playback starts.
struct Past {
    /// the sender's anchor (buffered streams)
    anchor_rtp: Option<u32>,
    /// heard before a pause
    resume_rtp: Option<u32>,
    /// heard before a restart without the sender's timing (a resynchronization, a new device):
    /// position and how far back it matters
    played: Option<(u32, i64)>,
}

impl Past {
    fn contains(&self, f: &AudioFrame) -> bool {
        self.anchor_rtp.is_some_and(|rtp| rtp_diff(f.timestamp, rtp) < 0)
            || self.resume_rtp.is_some_and(|rtp| rtp_diff(f.end(), rtp) <= 0)
            || self.played.is_some_and(|(rtp, window)| {
                let end = i64::from(rtp_diff(f.end(), rtp));
                end <= 0 && end > -window
            })
    }
}

pub(super) struct Player {
    shared: Arc<Shared>,
    output: Option<Output>,
    last_audio_ns: i64,
    /// between the start of the audio and a pause, flush or restart
    started: bool,
    /// the flush generation when the playback started
    start_generation: u64,
    /// timestamp of the next sample to write
    cursor: u32,
    drift: DriftController,
    /// written, but not heard yet
    pending_frames: i64,

    decoder: Option<(AudioFormat, Decoder)>,
    /// the next frame doesn't follow the previous one
    decoder_needs_reset: bool,
    skip_next_block: bool,
    /// the frame before the start (AAC needs it to decode the first one cleanly)
    primer: Option<AudioFrame>,
    fade_in: bool,
    concealing: bool,
    /// the end of the last audio written, for the concealment
    last_block: Vec<f32>,
    pcm: Vec<f32>,
}

impl Player {
    pub fn new(shared: Arc<Shared>) -> Self {
        Self {
            shared,
            output: None,
            last_audio_ns: 0,
            started: false,
            start_generation: 0,
            cursor: 0,
            drift: DriftController::new(44100),
            pending_frames: 0,
            decoder: None,
            decoder_needs_reset: false,
            skip_next_block: false,
            primer: None,
            fade_in: false,
            concealing: false,
            last_block: Vec::new(),
            pcm: Vec::new(),
        }
    }

    pub fn run(&mut self) {
        let shared = self.shared.clone();
        never_wait_for_other_programs();
        // (belongs to this thread, not to the output)
        let mut awake = None;
        while !shared.stopped() {
            self.step(&shared);
            if self.output.is_none() {
                awake = None;
            } else if awake.is_none() {
                awake = Some(KeepAwake::new());
            }
        }
        self.close_output(&shared);
    }

    fn step(&mut self, shared: &Shared) {
        let mut state = shared.lock();
        if shared.stopped() {
            return;
        }
        if std::mem::take(&mut state.restart_pending) {
            // pause, flush, seek, resynchronization: what's in the output is dropped at once
            // (not after a flush: that's a new position)
            if self.started && self.start_generation == state.flush_generation {
                state.played_rtp = self.heard_position();
            }
            state.requeue_history();
            drop(state);
            self.discard_output(shared);
            return;
        }
        if self.output.as_ref().is_some_and(|output| output.thread.is_finished()) {
            // the output failed: reopen it after a while
            log::warn!("AirPlay2: the audio output has stopped");
            if self.started && self.start_generation == state.flush_generation {
                // (what was in the output is lost: close enough)
                state.played_rtp = Some(self.cursor);
            }
            state.requeue_history();
            drop(state);
            self.close_output(shared);
            shared.wait(shared.lock(), 1000);
            return;
        }
        if let Some(output) = &mut self.output {
            output.update_gain(shared);
        }
        let realtime = shared.params.kind == StreamType::Realtime;
        if !realtime && (state.rate <= 0. || state.anchor.is_none()) {
            self.idle_paused(shared, state);
        } else if self.output.is_none() {
            self.open_output(shared, state);
        } else if self.started {
            self.play(shared, state);
        } else {
            self.start(shared, state);
        }
    }

    // --- the output ---

    fn open_output(&mut self, shared: &Shared, mut state: Guard) {
        while state.queue.front().is_some_and(|f| f.ssrc == 0 || state.is_flushed(f, shared.params.kind)) {
            state.pop_front();
            shared.space.notify_all();
        }
        let Some(front) = state.queue.front() else {
            shared.wait(state, 100);
            return;
        };
        // the stream's own rate and sample format: nothing is lost
        let format = output_format(&front.format);
        drop(state);

        shared.rtp_rate.store(format.sample_rate, Relaxed);
        self.drift = DriftController::new(format.sample_rate);
        self.last_audio_ns = local_time_ns();
        match Output::open(shared, format) {
            Ok(output) => {
                self.output = Some(output);
                log::info!("AirPlay2: audio output opened: {format}");
            }
            Err(e) => {
                log::error!("AirPlay2: can't open the audio output: {e}");
                shared.wait(shared.lock(), 1000);
            }
        }
    }

    fn close_output(&mut self, shared: &Shared) {
        if let Some(output) = self.output.take() {
            output.close(shared);
        }
        self.reset_playback(shared);
    }

    /// The output stops at once and stays open.
    fn discard_output(&mut self, shared: &Shared) {
        if let Some(output) = &mut self.output {
            output.pipe.discard();
            shared.host.on_flush();
            if self.started {
                // audio which will never be heard doesn't count as progress
                let pending = self.pending_frames;
                let _ = shared.progress_frames.try_update(Relaxed, Relaxed, |f| Some((f - pending).max(0)));
            }
            let now = local_time_ns();
            output.top_up_silence(shared, &output.measure(now));
            // the timing is measured again after a moment
            output.discarded_ns = Some(now);
            output.timing_reset_ns = now;
            output.delay.reset();
        }
        self.reset_playback(shared);
    }

    fn reset_playback(&mut self, shared: &Shared) {
        self.started = false;
        self.pending_frames = 0;
        self.decoder_needs_reset = true;
        self.concealing = false;
        self.last_block.clear();
        self.primer = None;
        self.drift.reset();
        shared.output_active.store(false, Relaxed);
        shared.sync_error_ns.store(i64::MIN, Relaxed);
    }

    /// The timestamp being heard right now.
    fn heard_position(&self) -> Option<u32> {
        let output = self.output.as_ref().filter(|_| self.started)?;
        let now = local_time_ns();
        let unheard_ns = output.next_heard_ns(&output.measure(now)) - now;
        let unheard = ns_to_frames(unheard_ns, output.format.sample_rate).max(0);
        Some(self.cursor.wrapping_sub(unheard as u32))
    }

    // --- paused ---

    fn idle_paused(&mut self, shared: &Shared, mut state: Guard) {
        if self.started {
            // Stop at once. The sender anchors the resume a little (about 0.6 s) before the pause
            // position, to give the receiver time to start, and expects the playback to continue
            // with the first frame that hasn't been heard.
            state.resume_rtp = self.heard_position();
            state.restart_pending = true;
            return;
        }
        let Some(output) = &mut self.output else {
            shared.wait(state, 200);
            return;
        };
        drop(state);
        // the device keeps running with silence for a while, so the playback resumes at once
        let now = local_time_ns();
        if now - self.last_audio_ns > LINGER_NS {
            log::debug!("AirPlay2: closing the idle output");
            self.close_output(shared);
        } else {
            let timing = output.measure(now);
            output.track_delay(&timing, now);
            output.top_up_silence(shared, &timing);
        }
        let state = shared.lock();
        // (nothing has changed meanwhile: otherwise the wake-up is already over)
        if state.rate <= 0. || state.anchor.is_none() {
            shared.wait(state, 5);
        }
    }

    // --- starting ---

    fn start(&mut self, shared: &Shared, mut guard: Guard) {
        let Some(output) = &mut self.output else {
            return;
        };
        let state = &mut *guard;
        let kind = shared.params.kind;
        let now = local_time_ns();
        let timing = output.measure(now);
        let rate = output.format.sample_rate;

        // the output has to run and its delay has to be known, otherwise the start can't be in sync
        // (without a usable latency report it starts after a while anyway)
        output.track_delay(&timing, now);
        shared.lead_ns.store(output.lead_ns(&timing), Relaxed);
        let timing_known = output.delay.error_ns().is_some()
            || (output.pipe.is_being_read() && now - output.timing_reset_ns > TIMING_TIMEOUT_NS);

        let last_skipped = Self::skip_past_frames(shared, state, rate);
        let front = state.queue.front().filter(|_| timing_known);

        let Some(front) = front else {
            drop(guard);
            output.top_up_silence(shared, &timing);
            shared.wait(shared.lock(), 2);
            return;
        };
        let (front_rtp, front_format) = (front.timestamp, front.format);
        if output_format(&front.format) != output.format {
            // the output follows the stream
            drop(guard);
            self.close_output(shared);
            return;
        }
        // the first sample to play: within the front frame after a pause
        let start_rtp = state.resume_rtp.filter(|&rtp| rtp_diff(rtp, front_rtp) > 0).unwrap_or(front_rtp);

        // an anchor made up for the previous start is meaningless now
        state.anchor = state.anchor.filter(|a| a.from_sender);

        let mut idle = shared.waits_for_clock(state, now);
        if state.anchor.is_none() && kind == StreamType::Realtime {
            // wait for the sender's timing (sync packets), without a clock for the start fill
            let queued = state.queue.len() as i64 * i64::from(shared.params.format.frames_per_packet);
            let start_fill = shared.host.start_fill_ns().max(100 * MS);
            let has_clock = shared.clock.as_ref().is_some_and(|c| c.is_listening());
            let wait_ns = if has_clock { start_fill.max(REALTIME_SYNC_WAIT_NS) } else { start_fill };
            idle |= frames_to_ns(queued, rate) < wait_ns;
        }
        let next_heard_ns = output.next_heard_ns(&timing);
        let mut due = None;
        if !idle {
            due = shared.due_time(state, start_rtp);
            if let Some(ns) = due.filter(|ns| ns - next_heard_ns > MAX_ANCHOR_LEAD_NS) {
                log::warn!("AirPlay2: the anchor is {:.0} ms ahead, ignoring it", ms(ns - next_heard_ns));
                due = None;
            }
        }
        let gap_ns = due.map_or(0, |due| due - next_heard_ns);
        if idle || gap_ns > output.target_ns() {
            // not yet
            drop(guard);
            output.top_up_silence(shared, &timing);
            shared.wait(shared.lock(), 2);
            return;
        }
        if due.is_none() {
            let reason = if state.anchor.is_none() { "no timing from the sender" } else { "no PTP lock" };
            log::info!("AirPlay2: {reason}: playing without synchronization");
            state.anchor = Some(Anchor {
                rtp: start_rtp,
                network: None,
                local_ns: Some(next_heard_ns),
                from_sender: false,
            });
        }
        // the first sample is heard when it's due (or what's due already is skipped)
        self.started = true;
        self.start_generation = state.flush_generation;
        self.cursor = start_rtp.wrapping_add(ns_to_frames((-gap_ns).max(0), rate) as u32);
        state.resume_rtp = None;
        state.played_rtp = None;
        self.primer = last_skipped.filter(|skipped| {
            let distance = rtp_diff(front_rtp, skipped.timestamp);
            distance > 0 && distance <= 2 * front_format.frames_per_packet as i32
        });
        self.fade_in = true;
        self.concealing = false;
        self.drift.reset();
        log::info!(
            "AirPlay2: playback starts at rtp {start_rtp} ({}): {} {:.1} ms, output delay {:.1} ms (latency {:.1} ms{}), {} frames queued",
            if due.is_some() { "sender's timing" } else { "local timing" },
            if gap_ns >= 0 { "silence" } else { "skipping" },
            ms(gap_ns.abs()),
            ms(next_heard_ns - now),
            ms(timing.latency_ns),
            if timing.latency_reported { "" } else { ", assumed" },
            state.queue.len()
        );
        drop(guard);
        output.write_silence(shared, ns_to_frames(gap_ns, rate));
    }

    /// Drops the frames which won't be played: flushed, without audio, before the anchor, or heard
    /// already. Returns the last one before the start.
    fn skip_past_frames(shared: &Shared, state: &mut State, rate: u32) -> Option<AudioFrame> {
        let kind = shared.params.kind;
        let anchor_rtp =
            state.anchor.filter(|a| kind == StreamType::Buffered && a.from_sender).map(|anchor| anchor.rtp);

        // after a pause: the resume continues where the pause stopped, if the anchor is a little
        // before it; otherwise the anchor decides
        let max_lead = ns_to_frames(MAX_RESUME_LEAD_NS, rate);
        state.resume_rtp = state.resume_rtp.filter(|&resume| {
            anchor_rtp.is_some_and(|rtp| (1..=max_lead).contains(&i64::from(rtp_diff(resume, rtp))))
        });
        let past = Past {
            anchor_rtp,
            resume_rtp: state.resume_rtp,
            played: state
                .played_rtp
                .filter(|_| anchor_rtp.is_none())
                .map(|rtp| (rtp, ns_to_frames(HEARD_WINDOW_NS, rate))),
        };
        let mut last = None;
        let mut skipped = 0;
        while let Some(front) = state.queue.front() {
            let flushed = state.is_flushed(front, kind);
            let is_past = past.contains(front);
            if !flushed && front.ssrc != 0 && !is_past {
                break;
            }
            let frame = state.pop_front();
            if is_past && !flushed {
                last = frame;
            }
            skipped += 1;
        }
        if skipped > 0 {
            log::debug!("AirPlay2: skipped {skipped} frames before the start");
            shared.space.notify_all();
        }
        last.filter(|_| !state.queue.is_empty())
    }

    // --- playing ---

    fn play(&mut self, shared: &Shared, mut guard: Guard) {
        let Some(output) = &mut self.output else {
            return;
        };
        let state = &mut *guard;
        let now = local_time_ns();
        let timing = output.measure(now);
        let rate = output.format.sample_rate;
        shared.take_next_anchor(state, now);
        let sender_timing = state.anchor.is_some_and(|a| a.from_sender);

        shared.move_anchor(state, self.cursor);
        if let Some(due) = shared.due_time(state, self.cursor) {
            self.drift.add_measurement(now, timing.next_heard_ns - due);
            output.track_delay(&timing, now);
            let error = self.drift.error_ns();
            shared.sync_error_ns.store(error.filter(|_| sender_timing).unwrap_or(i64::MIN), Relaxed);
            if self.drift.needs_resync() {
                log::warn!(
                    "AirPlay2: playback is {:.1} ms off the schedule: resynchronizing",
                    ms(error.unwrap_or(0))
                );
                state.restart_pending = true;
                return;
            }
        }
        self.pending_frames = ns_to_frames(timing.pipe_ns + timing.latency_ns, rate);

        let current_format = output.format;
        let missing_ns = output.target_ns() - timing.pipe_ns;
        if missing_ns <= 0 {
            shared.wait(guard, 2);
            return;
        }
        self.drop_unplayable(shared, state, sender_timing, rate);

        let max_gap = ns_to_frames(missing_ns, rate).max(1) as usize;
        let Some(front) = state.queue.front() else {
            // No audio from the sender (Wi-Fi drop, end of the stream): the timeline goes on, so
            // the audio continues at the right position as soon as it's there again.
            drop(guard);
            self.write_gap(shared, max_gap);
            self.cursor = self.cursor.wrapping_add(max_gap as u32);
            if now - self.last_audio_ns > INACTIVE_NS {
                shared.output_active.store(false, Relaxed);
            }
            if now - self.last_audio_ns > LINGER_NS {
                log::info!("AirPlay2: no audio for {} s: closing the output", LINGER_NS / NS_PER_SECOND);
                self.close_output(shared);
            }
            shared.wait(shared.lock(), 2);
            return;
        };
        if output_format(&front.format) != current_format {
            // the output is reopened, and the playback restarts in sync
            log::info!("AirPlay2: the stream changes its format: reopening the output");
            drop(guard);
            self.close_output(shared);
            return;
        }
        let distance = rtp_diff(front.timestamp, self.cursor);
        if distance > 0 {
            // lost packets before this frame: conceal them until the frame is due
            let frames = max_gap.min(distance as usize);
            drop(guard);
            self.write_gap(shared, frames);
            self.cursor = self.cursor.wrapping_add(frames as u32);
            return;
        }
        let Some(frame) = state.take_front() else {
            return;
        };
        shared.space.notify_all();
        let generation = state.flush_generation;
        drop(guard);
        self.play_frame(shared, &frame, distance.unsigned_abs() as usize);

        let mut state = shared.lock();
        if generation == state.flush_generation {
            // (flushed meanwhile: it belongs to the old position and mustn't come back)
            state.push_history(frame);
        }
    }

    /// Drops the frames at the front which can't be played any more.
    fn drop_unplayable(&mut self, shared: &Shared, state: &mut State, sender_timing: bool, rate: u32) {
        let jump = ns_to_frames(TIMELINE_JUMP_NS, rate) as i32;
        while let Some(front) = state.queue.front() {
            let distance = rtp_diff(front.timestamp, self.cursor);
            let playable = front.ssrc != 0 && !state.is_flushed(front, shared.params.kind);
            if playable && !sender_timing && !(-jump..=jump).contains(&distance) {
                // The timestamps jumped (e.g. the next track on a new timeline) and there's no timing
                // from the sender to place them: the playback goes on seamlessly with the new
                // timeline. (A restart would play the output's audio again, and meet the same jump.)
                log::info!(
                    "AirPlay2: the timestamps jumped by {distance} frames: continuing on the new timeline"
                );
                self.cursor = front.timestamp;
                if let Some(anchor) = &mut state.anchor {
                    // (the local anchor moves along: the schedule stays the same)
                    anchor.rtp = anchor.rtp.wrapping_add_signed(distance);
                }
                // the frames of the old timeline are never needed again
                state.clear_history();
                continue;
            }
            // (too late e.g. after a Wi-Fi drop longer than the buffer)
            if playable && rtp_diff(front.end(), self.cursor) > 0 {
                break;
            }
            state.pop_front();
            shared.space.notify_all();
        }
    }

    fn write_gap(&mut self, shared: &Shared, frames: usize) {
        self.pcm.clear();
        if self.concealing {
            self.pcm.resize(frames * OUTPUT_CHANNELS, 0.);
        } else {
            // the audio before the gap fades out (no click), then silence until there is audio again
            conceal_gap(&self.last_block, OUTPUT_CHANNELS, frames, CONCEAL_FADE_FRAMES, &mut self.pcm);
            self.concealing = true;
        }
        if let Some(output) = self.output.as_mut().filter(|_| frames > 0) {
            output.write(shared, &self.pcm);
        }
    }

    /// Never backwards (a frame which was mostly due already).
    fn advance_cursor(&mut self, rtp: u32) {
        if rtp_diff(rtp, self.cursor) > 0 {
            self.cursor = rtp;
        }
    }

    fn prepare_decoder(&mut self, shared: &Shared, format: &AudioFormat) {
        let is_aac = format.codec == AudioCodec::Aac;
        if let Some((current, decoder)) = &mut self.decoder
            && current == format
        {
            if std::mem::take(&mut self.decoder_needs_reset) {
                decoder.reset();
                self.skip_next_block = is_aac;
            }
            return;
        }
        self.decoder = Decoder::new(format).map(|decoder| (*format, decoder));
        self.decoder_needs_reset = false;
        self.skip_next_block = is_aac;
        if self.decoder.is_some() {
            log::info!("AirPlay2: decoding {format:?}");
            shared.lock().active_format = Some(*format);
        }
    }

    /// Decodes and writes a frame without its first `skip` samples (due already).
    fn play_frame(&mut self, shared: &Shared, frame: &AudioFrame, skip: usize) {
        let format = &frame.format;
        self.prepare_decoder(shared, format);
        let primer = self.primer.take();
        self.pcm.clear();

        let decoded = self.decoder.as_mut().is_some_and(|(_, decoder)| {
            if let Some(primer) = primer.filter(|p| format.codec == AudioCodec::Aac && p.format == *format) {
                if decoder.decode(&primer.payload, &mut self.pcm) {
                    self.skip_next_block = false;
                }
                self.pcm.clear();
            }
            decoder.decode(&frame.payload, &mut self.pcm) && !self.pcm.is_empty()
        });
        if !decoded {
            // a damaged frame: its time is concealed
            log::debug!(
                "AirPlay2: failed to decode audio frame {} ({} bytes)",
                frame.seq,
                frame.payload.len()
            );
            self.write_gap(shared, (format.frames_per_packet as usize).saturating_sub(skip));
            self.advance_cursor(frame.end());
            return;
        }
        if std::mem::take(&mut self.skip_next_block) {
            // the first AAC block without its predecessor contains a glitch
            self.pcm.fill(0.);
        }
        let frames = self.pcm.len() / OUTPUT_CHANNELS;
        self.advance_cursor(frame.timestamp.wrapping_add(frames as u32));
        if skip >= frames {
            return;
        }
        self.pcm.drain(..skip * OUTPUT_CHANNELS);

        if std::mem::take(&mut self.fade_in) | std::mem::take(&mut self.concealing) {
            fade_in(&mut self.pcm, OUTPUT_CHANNELS, FADE_IN_FRAMES);
        }
        // keep in sync: slip single frames now and then
        let correction = self.drift.take_correction(frames - skip);
        apply_drift_correction(&mut self.pcm, OUTPUT_CHANNELS, correction);

        let tail = self.pcm.len().min(CONCEAL_TAIL_FRAMES * OUTPUT_CHANNELS);
        self.last_block.clear();
        self.last_block.extend_from_slice(&self.pcm[self.pcm.len() - tail..]);

        if let Some(output) = &mut self.output {
            output.write(shared, &self.pcm);
        }
        shared.progress_frames.fetch_add((self.pcm.len() / OUTPUT_CHANNELS) as i64, Relaxed);
        shared.output_active.store(true, Relaxed);
        self.last_audio_ns = local_time_ns();
    }
}
