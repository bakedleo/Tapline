//! An AirPlay 1 (RAOP) audio stream: ALAC packets over RTP/UDP.
//!
//! The packets wait in a queue which gives lost ones the time to be sent again. The playback starts
//! once enough audio has been decoded (AirPlay 1 has no usable timing without NTP); from then on
//! the amount of buffered audio is kept steady although the clocks of the sender and of the sound
//! card differ.

use super::crypto::AudioKey;
use crate::airplay2::decoder::{AlacConfig, Decoder, OUTPUT_CHANNELS};
use crate::airplay2::playback::{
    Gap, apply_drift_correction, conceal_gap, convert_to_output, fade_in, frames_to_ns, resend_request,
};
use crate::clock::{TimerResolution, local_time_ns};
use crate::net::{BoundPort, UdpEndpoint, UdpSender};
use crate::output::format::{PcmFormat, SampleType};
use crate::output::pipe::AudioPipe;
use crate::power::{KeepAwake, never_wait_for_other_programs};
use crate::session::{AudioHost, AudioSession};
use std::collections::VecDeque;
use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const HEADER: usize = 12;
const STREAM_DATA: u8 = 0x60;
const RESEND_RESPONSE: u8 = 0x56;

/// A larger gap (about 1 s) isn't worth a resend request: the sender doesn't keep that much.
const MAX_RESEND: u16 = 128;
/// This many stale packets in a row (about 0.5 s): the sender has restarted its sequence numbers
/// without a FLUSH.
const MAX_STALE: u32 = 64;
const MAX_RESEND_WAIT: Duration = Duration::from_millis(1500);
const RESEND_INTERVAL: Duration = Duration::from_millis(100);
/// The waiting for a packet ends before the sound card runs out of audio.
const MIN_OUTPUT_RESERVE_NS: i64 = 40_000_000;
/// Longer gaps (about 250 ms) are skipped instead of concealed.
const MAX_CONCEALED: usize = 32;
/// If nothing takes the audio (about 30 s) the oldest packets are dropped.
const MAX_QUEUED: usize = 4096;

/// The parameters of the stream (the fmtp attribute of ANNOUNCE).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamFormat(AlacConfig);

impl StreamFormat {
    /// "96 352 0 16 40 10 14 2 255 0 0 44100": payload type, frames per packet, version, bits, pb,
    /// mb, kb, channels, max. run, max. frame bytes, average bit rate, sample rate.
    pub fn parse(fmtp: &str) -> Option<Self> {
        let values: Vec<u32> = fmtp.split_whitespace().map(|v| v.parse().ok()).collect::<Option<_>>()?;
        let [_, frames, _, 16, pb, mb, kb, 2, max_run, _, _, sample_rate] = values[..] else {
            return None;
        };
        let valid =
            (1..=1024).contains(&frames) && (1..=24).contains(&kb) && (8000..=192_000).contains(&sample_rate);
        valid.then_some(Self(AlacConfig {
            frames_per_packet: frames,
            bit_depth: 16,
            pb: pb.try_into().ok()?,
            mb: mb.try_into().ok()?,
            kb: kb as u8,
            channels: 2,
            max_run: u16::from(u8::try_from(max_run).ok()?),
            sample_rate,
        }))
    }
}

pub struct Ap1Params {
    pub client: IpAddr,
    pub format: StreamFormat,
    pub key: Option<AudioKey>,
    /// the sender's control port: lost packets are requested there
    pub remote_control_port: u16,
}

/// Keeps the amount of buffered audio steady although the sender's clock and the sound card's clock
/// run at slightly different speeds (up to 100 ppm: 0.4 s per hour).
#[derive(Default)]
struct DriftCorrector {
    elapsed_ms: f64,
    average: f64,
    baseline: Option<f64>,
    correcting: bool,
    frames_since: f64,
}

impl DriftCorrector {
    /// smoothing of the measured level
    const AVERAGE_MS: f64 = 5000.;
    /// the baseline is taken when the buffer has settled
    const SETTLE_MS: f64 = 5000.;
    const START_MS: f64 = 15.;
    const STOP_MS: f64 = 3.;
    /// bigger jumps aren't drift
    const RESET_MS: f64 = 120.;
    /// at most one frame per this many (244 ppm)
    const MIN_FRAMES: f64 = 4096.;

    /// Once per packet, with the audio buffered from the arrival to the output. Returns how many
    /// frames to drop (1) or to insert (-1).
    fn update(&mut self, buffered_ms: f64, frames: usize, sample_rate: u32) -> i32 {
        let packet_ms = frames as f64 * 1000. / f64::from(sample_rate);
        if self.elapsed_ms == 0. {
            self.average = buffered_ms;
        } else {
            self.average += packet_ms / (Self::AVERAGE_MS + packet_ms) * (buffered_ms - self.average);
        }
        self.elapsed_ms += packet_ms;
        self.frames_since += frames as f64;

        let Some(baseline) = self.baseline else {
            self.baseline = (self.elapsed_ms >= Self::SETTLE_MS).then_some(self.average);
            return 0;
        };
        let deviation = self.average - baseline;
        if deviation.abs() > Self::RESET_MS || (buffered_ms - self.average).abs() > Self::RESET_MS {
            // a network outage, a flush: start over
            *self = Self::default();
            return 0;
        }
        self.correcting = deviation.abs() > if self.correcting { Self::STOP_MS } else { Self::START_MS };
        if !self.correcting || self.frames_since < Self::MIN_FRAMES {
            return 0;
        }
        self.frames_since = 0.;
        // more buffered than at the start: the sender is faster
        if deviation > 0. { 1 } else { -1 }
    }
}

struct Packet {
    seq: u16,
    payload: Vec<u8>,
}

/// Packets which the player waits for.
struct Missing {
    seq: u16,
    since: Instant,
    requested: Instant,
}

/// What has happened to the packets in the last seconds, for the log of a bug report.
#[derive(Default)]
struct Statistics {
    since: Option<Instant>,
    received: u32,
    stale: u32,
    sound: u32,
    silent: u32,
    broken: u32,
    last: &'static str,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Packet>,
    /// played, or given up
    last_played: Option<u16>,
    stale_in_a_row: u32,
    missing: Option<Missing>,
    /// counts the flushes: a packet being played meanwhile is dropped
    flushes: u64,
    /// the playback starts again from silence
    fade_in: bool,
    pipe: Option<Arc<AudioPipe>>,
    statistics: Statistics,
}

struct Shared {
    params: Ap1Params,
    host: Arc<dyn AudioHost>,
    control: UdpSender,
    state: Mutex<State>,
    wake: Condvar,
    stop: AtomicBool,
    playing: AtomicBool,
    /// frames with sound, played or buffered
    progress_frames: AtomicI64,
}

/// How far the sequence number a is after b (they wrap).
fn seq_after(a: u16, b: u16) -> i16 {
    a.wrapping_sub(b) as i16
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopped(&self) -> bool {
        self.stop.load(Acquire)
    }

    fn sample_rate(&self) -> u32 {
        self.params.format.0.sample_rate
    }

    /// False if it's too much to be recovered in time.
    fn request(&self, first: u16, count: u16) -> bool {
        if count == 0 || count > MAX_RESEND {
            return false;
        }
        let sent = self.control.send(&resend_request(Gap { first, count }), self.params.remote_control_port);
        log::debug!("requested {count} lost packets from seq {first} (sent: {sent})");
        true
    }

    fn on_packet(&self, data: &[u8]) {
        match data.get(1).map(|kind| kind & 0x7f) {
            Some(STREAM_DATA) => self.queue_packet(data, false),
            // the packet after a header of 4 bytes
            Some(RESEND_RESPONSE) => self.queue_packet(data.get(4..).unwrap_or(&[]), true),
            _ => {}
        }
    }

    fn queue_packet(&self, data: &[u8], resent: bool) {
        if data.len() < HEADER + 16 {
            return;
        }
        let seq = u16::from_be_bytes([data[2], data[3]]);
        let mut guard = self.lock();
        let state = &mut *guard;
        state.statistics.received += 1;
        self.log_statistics(state);

        if state.last_played.is_some_and(|last| seq_after(seq, last) <= 0) {
            // Played (or skipped) already. With a weak Wi-Fi link the queue runs empty: a late resend
            // response would restart the playback in the past, ask for the next gap, and the last
            // second would loop forever.
            state.stale_in_a_row += u32::from(!resent);
            if resent || state.stale_in_a_row < MAX_STALE {
                state.statistics.stale += 1;
                return;
            }
            log::info!("the sender restarted its sequence numbers at {seq}");
            state.last_played = None;
            state.queue.clear();
        }
        if !resent {
            state.stale_in_a_row = 0;
        }
        let after_last = state.queue.back().map(|last| (last.seq, seq_after(seq, last.seq)));
        let at = match after_last {
            // (a resent packet can't be the newest one: it's too late then)
            Some((_, 1..)) if resent => return,
            Some((last, distance @ 1..)) => {
                self.request(last.wrapping_add(1), distance as u16 - 1);
                state.queue.len()
            }
            None => state.queue.len(),
            Some(_) => {
                let at = state.queue.partition_point(|p| seq_after(p.seq, seq) < 0);
                if state.queue.get(at).is_some_and(|p| p.seq == seq) {
                    return;
                }
                at
            }
        };
        state.queue.insert(at, Packet { seq, payload: data[HEADER..].to_vec() });
        if state.queue.len() > MAX_QUEUED {
            state.queue.pop_front();
        }
        drop(guard);
        self.wake.notify_all();
    }

    /// Every 2 s, if it's something else than before: why there is (no) sound.
    fn log_statistics(&self, state: &mut State) {
        let statistics = &mut state.statistics;
        let now = Instant::now();
        if now - *statistics.since.get_or_insert(now) < Duration::from_secs(2) {
            return;
        }
        let Statistics { received, stale, sound, silent, broken, last, .. } = *statistics;
        let what = if stale * 2 > received {
            "the packets are dropped as already played"
        } else if sound + silent + broken == 0 {
            "nothing is played"
        } else if broken > sound + silent {
            "the packets can't be decoded"
        } else if sound == 0 {
            "the sender sends silence"
        } else {
            "sound"
        };
        if what != last {
            log::info!(
                "AirPlay 1 audio: {what} (in 2 s: {received} received, {sound} with sound, {silent} silent, {broken} not decodable, {stale} dropped; {} queued)",
                state.queue.len()
            );
        }
        *statistics = Statistics { since: Some(now), last: what, ..Default::default() };
    }
}

/// Decodes the packets and writes them to the output.
struct Player {
    shared: Arc<Shared>,
    pipe: Arc<AudioPipe>,
    output: Option<JoinHandle<()>>,
    decoder: Decoder,
    drift: DriftCorrector,
    pcm: Vec<f32>,
    /// the last packet played, for the concealment of a lost one
    last_packet: Vec<f32>,
    fade_in: bool,
    bytes: Vec<u8>,
    gain: f32,
}

/// What to do with the front of the queue.
enum Next {
    Play {
        packet: Packet,
        /// missing after this packet, given up
        lost: usize,
        queued_packets: usize,
        flushes: u64,
    },
    Wait,
}

impl Player {
    fn frames_per_packet(&self) -> usize {
        self.shared.params.format.0.frames_per_packet as usize
    }

    fn pipe_ns(&self) -> i64 {
        frames_to_ns(self.pipe.queued_frames() as i64, self.shared.sample_rate())
    }

    fn run(&mut self) {
        never_wait_for_other_programs();
        let _awake = KeepAwake::new();
        let _timer = TimerResolution::one_ms();
        let shared = self.shared.clone();
        while !shared.stopped() {
            let mut state = shared.lock();
            match self.next(&mut state) {
                Next::Play { packet, lost, queued_packets, flushes } => {
                    drop(state);
                    self.play(packet, lost, queued_packets, flushes);
                }
                Next::Wait => {
                    if !shared.stopped() {
                        let _ = shared.wake.wait_timeout(state, Duration::from_millis(20));
                    }
                }
            }
            self.update_gain();
        }
        self.pipe.discard();
        self.pipe.close();
        if let Some(output) = self.output.take() {
            // (the thread ends by itself if the device takes longer)
            let deadline = Instant::now() + Duration::from_secs(2);
            while !output.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn next(&mut self, state: &mut State) -> Next {
        if std::mem::take(&mut state.fade_in) {
            // after a FLUSH
            self.fade_in = true;
            self.last_packet.clear();
            self.drift = DriftCorrector::default();
        }
        if state.queue.len() <= self.shared.host.resend_queue_packets() {
            return Next::Wait;
        }
        let mut lost = 0;
        if let (Some(front), Some(second)) = (state.queue.front(), state.queue.get(1)) {
            let missing = seq_after(second.seq, front.seq).max(1) as u16 - 1;
            let first = front.seq.wrapping_add(1);
            if missing == 0 {
                state.missing = None;
            } else if self.wait_for_resend(&mut state.missing, first, missing) {
                return Next::Wait;
            }
            lost = missing;
        }
        let Some(packet) = state.queue.pop_front() else {
            return Next::Wait;
        };
        // lost packets count as played: a late one is dropped, not played out of order
        state.last_played = Some(packet.seq.wrapping_add(lost));
        Next::Play { packet, lost: lost.into(), queued_packets: state.queue.len(), flushes: state.flushes }
    }

    fn wait_for_resend(&self, missing: &mut Option<Missing>, first: u16, count: u16) -> bool {
        let now = Instant::now();
        match missing.as_mut().filter(|missing| missing.seq == first) {
            None => {
                let wait = self.shared.request(first, count);
                *missing = wait.then_some(Missing { seq: first, since: now, requested: now });
                wait
            }
            // as long as the sound card has enough audio to bridge the time
            Some(gap)
                if now - gap.since < MAX_RESEND_WAIT
                    && (self.output.is_none() || self.pipe_ns() > MIN_OUTPUT_RESERVE_NS) =>
            {
                if now - gap.requested >= RESEND_INTERVAL {
                    // the request or the packet itself may have been lost
                    gap.requested = now;
                    self.shared.request(first, count);
                }
                true
            }
            Some(_) => {
                log::debug!("{count} packets from seq {first} are lost");
                *missing = None;
                false
            }
        }
    }

    fn update_gain(&mut self) {
        let gain = self.shared.host.speaker_gain();
        if gain != self.gain {
            self.gain = gain;
            self.pipe.set_gain(gain);
        }
    }

    fn play(&mut self, mut packet: Packet, mut lost: usize, queued_packets: usize, flushes: u64) {
        if let Some(key) = &self.shared.params.key {
            key.decrypt(&mut packet.payload);
        }
        self.pcm.clear();
        let decoded = self.decoder.decode(&packet.payload, &mut self.pcm) && !self.pcm.is_empty();
        let sound = self.pcm.iter().any(|&s| s != 0.);
        {
            let mut state = self.shared.lock();
            if state.flushes != flushes {
                return;
            }
            let statistics = &mut state.statistics;
            *match (decoded, sound) {
                (false, _) => &mut statistics.broken,
                (_, true) => &mut statistics.sound,
                (_, false) => &mut statistics.silent,
            } += 1;
        }
        if decoded {
            self.shared.playing.store(sound, Relaxed);
            // (silence before the first sound isn't played)
            if sound || self.output.is_some() {
                if sound {
                    let frames = self.pcm.len() / OUTPUT_CHANNELS;
                    self.shared.progress_frames.fetch_add(frames as i64, Relaxed);
                }
                self.write_packet(queued_packets, flushes);
            }
        } else {
            log::debug!("dropping undecodable packet {}", packet.seq);
            lost += 1;
        }
        self.conceal(lost, flushes);

        if self.output.is_none() && self.pipe_ns() > self.shared.host.start_fill_ns() {
            match self.shared.host.play(self.pipe.clone()) {
                Ok(thread) => self.output = Some(thread),
                Err(e) => log::error!("can't open the audio output: {e}"),
            }
        }
    }

    /// Writes the decoded packet.
    fn write_packet(&mut self, queued_packets: usize, flushes: u64) {
        let rate = self.shared.sample_rate();
        if std::mem::take(&mut self.fade_in) {
            fade_in(&mut self.pcm, OUTPUT_CHANNELS, rate as usize / 500);
        }
        if self.output.is_some() {
            let queued_frames = self.pipe.queued_frames() + queued_packets * self.frames_per_packet();
            let buffered_ms = queued_frames as f64 * 1000. / f64::from(rate);
            let correction = self.drift.update(buffered_ms, self.pcm.len() / OUTPUT_CHANNELS, rate);
            apply_drift_correction(&mut self.pcm, OUTPUT_CHANNELS, correction);
        } else {
            self.drift = DriftCorrector::default();
        }
        self.last_packet.clone_from(&self.pcm);
        self.write(flushes);
    }

    /// Replaces lost packets by the last audio fading out, then silence: the timing stays.
    fn conceal(&mut self, lost: usize, flushes: u64) {
        if lost == 0 || self.output.is_none() {
            return;
        }
        self.fade_in = true;
        if lost > MAX_CONCEALED {
            // too long to fill in: skipped
            self.drift = DriftCorrector::default();
            return;
        }
        let frames = self.frames_per_packet();
        self.pcm.clear();
        conceal_gap(&self.last_packet, OUTPUT_CHANNELS, lost * frames, frames, &mut self.pcm);
        self.last_packet.clear();
        self.write(flushes);
    }

    fn write(&mut self, flushes: u64) {
        let rate = self.shared.sample_rate();
        self.shared.host.on_pcm(&self.pcm, rate, local_time_ns() + self.pipe_ns());
        self.bytes.clear();
        convert_to_output(&self.pcm, self.pipe.format(), &mut self.bytes);

        let mut rest = &self.bytes[..];
        loop {
            {
                // (with the lock: a flush doesn't miss it)
                let state = self.shared.lock();
                if state.flushes != flushes || self.shared.stopped() {
                    return;
                }
                rest = &rest[self.pipe.write(rest) * self.pipe.format().frame_bytes()..];
            }
            if rest.is_empty() {
                return;
            }
            // the pipe holds a second of audio
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

struct Workers {
    endpoints: Vec<UdpEndpoint>,
    player: Option<JoinHandle<()>>,
}

pub struct Ap1Session {
    shared: Arc<Shared>,
    pub server_port: u16,
    pub control_port: u16,
    pub timing_port: u16,
    workers: Mutex<Workers>,
}

impl Ap1Session {
    pub fn start(params: Ap1Params, host: Arc<dyn AudioHost>) -> io::Result<Self> {
        let alac = params.format.0;
        let decoder = Decoder::alac(alac).ok_or(io::ErrorKind::Unsupported)?;
        let [control, data, timing] = [(); 3].map(|()| BoundPort::new(params.client));
        let (control, data, timing) = (control?, data?, timing?);
        let pipe = Arc::new(AudioPipe::new(PcmFormat::stereo(alac.sample_rate, SampleType::Int16)));
        let gain = host.speaker_gain();
        pipe.set_gain(gain);

        let shared = Arc::new(Shared {
            params,
            host,
            control: control.sender(),
            state: Mutex::new(State { pipe: Some(pipe.clone()), ..Default::default() }),
            wake: Condvar::new(),
            stop: AtomicBool::new(false),
            playing: AtomicBool::new(false),
            progress_frames: AtomicI64::new(0),
        });
        let this = Self {
            shared: shared.clone(),
            server_port: data.port(),
            control_port: control.port(),
            timing_port: timing.port(),
            workers: Mutex::new(Workers { endpoints: Vec::new(), player: None }),
        };
        // (if something fails from here on, the drop of `this` stops what's already running)
        for (name, port) in
            [("airplay1 audio", data), ("airplay1 control", control), ("airplay1 timing", timing)]
        {
            let shared = shared.clone();
            let endpoint = port.receive(name, move |data| shared.on_packet(data))?;
            this.workers().endpoints.push(endpoint);
        }
        let mut player = Player {
            shared,
            pipe,
            output: None,
            decoder,
            drift: DriftCorrector::default(),
            pcm: Vec::new(),
            last_packet: Vec::new(),
            fade_in: false,
            bytes: Vec::new(),
            gain,
        };
        let thread =
            std::thread::Builder::new().name("airplay1 player".into()).spawn(move || player.run())?;
        this.workers().player = Some(thread);
        Ok(this)
    }

    fn workers(&self) -> MutexGuard<'_, Workers> {
        self.workers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops the audio before the sequence number (None: all of it) and what's in the output.
    pub fn flush_until(&self, seq: Option<u16>) {
        let mut guard = self.shared.lock();
        let state = &mut *guard;
        if let Some(pipe) = &state.pipe {
            pipe.discard();
        }
        self.shared.host.on_flush();
        state.flushes += 1;
        state.fade_in = true;
        state.missing = None;
        let before = state.queue.len();
        while state.queue.front().is_some_and(|p| seq.is_none_or(|seq| seq_after(p.seq, seq) < 0)) {
            state.last_played = state.queue.pop_front().map(|p| p.seq);
        }
        log::info!("flushed {} of {before} packets", before - state.queue.len());
        if state.queue.is_empty() {
            self.shared.playing.store(false, Relaxed);
        }
    }
}

impl AudioSession for Ap1Session {
    fn client(&self) -> IpAddr {
        self.shared.params.client
    }

    fn stop(&self) {
        {
            // (with the lock: the player isn't between checking the flag and waiting)
            let _state = self.shared.lock();
            self.shared.stop.store(true, Release);
            self.shared.wake.notify_all();
        }
        let mut workers = self.workers();
        workers.endpoints.clear();
        if let Some(player) = workers.player.take() {
            let _ = player.join();
        }
    }

    fn flush(&self) {
        self.flush_until(None);
    }

    fn reset_progress(&self) {
        self.shared.progress_frames.store(0, Relaxed);
    }

    fn progress_seconds(&self) -> u32 {
        // what's in the pipe hasn't been heard yet
        let pending = self.shared.lock().pipe.as_ref().map_or(0, |pipe| pipe.queued_frames());
        let heard = self.shared.progress_frames.load(Relaxed) - pending as i64;
        (heard.max(0) / i64::from(self.sample_rate())) as u32
    }

    fn is_playing(&self) -> bool {
        self.shared.playing.load(Relaxed)
    }

    fn sample_rate(&self) -> u32 {
        self.shared.sample_rate()
    }

    fn connection_info(&self) -> String {
        format!(
            "AirPlay 1 (RAOP) | ALAC {} Hz, 16-bit, 2 ch | RTP/UDP | {}",
            self.sample_rate(),
            if self.shared.params.key.is_some() { "RSA + AES-128 encrypted" } else { "unencrypted" }
        )
    }
}

impl Drop for Ap1Session {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
