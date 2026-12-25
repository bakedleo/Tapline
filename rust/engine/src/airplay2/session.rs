//! An AirPlay 2 audio stream: receives (buffered: TCP, realtime: RTP/UDP), decrypts and queues the
//! encoded audio; the player thread (player.rs) decodes it and plays every frame at the time the
//! anchor asks for.
//!
//! Every audio frame carries an RTP timestamp; the anchor (SETRATEANCHORTIME for buffered streams,
//! the sync packets of the control port for realtime streams) says at which network time a given
//! timestamp is to be heard. The PTP clock converts that to local time with the offset it tracks
//! continuously, so the drift of the sender's clock is followed.

use super::crypto::chacha_decrypt;
use super::decoder::{AudioCodec, AudioFormat};
use super::playback::*;
use super::player::Player;
use super::ptp_clock::PtpClock;
use crate::clock::{NS_PER_SECOND, local_time_ns};
use crate::net::{BoundPort, UdpEndpoint, UdpSender, any_address, is_same_peer};
use crate::output::format::SampleType;
use crate::session::{AudioHost, AudioSession};
use std::collections::VecDeque;
use std::io::{self, Read};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// Announced to the sender: iOS sends buffered audio up to this far ahead (minutes of AAC), which
/// covers Wi-Fi drops.
pub const AUDIO_BUFFER_SIZE: usize = 8 * 1024 * 1024;
/// Upper limit of the encoded audio held in the queue and the history: a sender which respects the
/// announced size never gets close, a malicious one is throttled (buffered) or its oldest frames
/// are dropped (realtime).
pub const MAX_BUFFERED_BYTES: usize = 3 * AUDIO_BUFFER_SIZE;
/// The frame count is limited as well (each frame has some overhead): more than 4 minutes of ALAC.
pub const MAX_QUEUED_FRAMES: usize = 32768;
const MAX_HISTORY_FRAMES: usize = 1024;
/// A new anchor which moves the playback by less than this is a refinement (no restart).
pub(crate) const ANCHOR_TOLERANCE_NS: i64 = 20_000_000;
/// Realtime sync packets: the anchor is shifted by this many frames (found by shairport-sync).
pub const REALTIME_LATENCY_FUDGE: u32 = 11025;
/// The playback waits at most this long for the clock of its anchor.
const CLOCK_WAIT_NS: i64 = NS_PER_SECOND;
/// [`Shared::lead_ns`] before the output is known.
const FIRST_LEAD_NS: i64 = 100_000_000;
/// And goes on at most this long with the anchor before.
const NEXT_ANCHOR_WAIT_NS: i64 = 5 * NS_PER_SECOND;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamType {
    Realtime,
    Buffered,
}

pub struct SessionParams {
    pub kind: StreamType,
    /// the announced format (realtime: the format)
    pub format: AudioFormat,
    pub key: [u8; 32],
    pub client: IpAddr,
    /// the sender's control port (realtime resend requests), 0: unknown
    pub remote_control_port: u16,
}

/// Converts the sender's network time.
pub trait NetworkClock: Send + Sync {
    fn is_listening(&self) -> bool;
    fn network_to_local(&self, clock_id: u64, network_ns: i64) -> Option<i64>;
    /// False: the clock is asleep or not known yet, the conversion may be far off.
    fn is_current(&self, _clock_id: u64) -> bool {
        true
    }
}

impl NetworkClock for PtpClock {
    fn is_listening(&self) -> bool {
        self.is_listening()
    }
    fn network_to_local(&self, clock_id: u64, network_ns: i64) -> Option<i64> {
        self.network_to_local(clock_id, network_ns)
    }
    fn is_current(&self, clock_id: u64) -> bool {
        self.is_current(clock_id)
    }
}

/// Maps the RTP timestamps of the stream to the time the audio is due to be heard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub rtp: u32,
    /// time and id of a PTP clock, converted with the current offset when used
    pub network: Option<(i64, u64)>,
    /// without PTP: local time (or the last conversion of the network time)
    pub local_ns: Option<i64>,
    /// false: made up here, the sender gave no usable timing
    pub from_sender: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FlushRequest {
    /// None: an immediate flush
    pub from_seq: Option<u32>,
    pub until_seq: Option<u32>,
}

/// A decrypted, still encoded audio packet.
#[derive(Clone, Debug)]
pub(super) struct AudioFrame {
    pub seq: u32,
    pub timestamp: u32,
    pub ssrc: u32,
    pub format: AudioFormat,
    pub payload: Vec<u8>,
}

impl AudioFrame {
    pub fn end(&self) -> u32 {
        self.timestamp.wrapping_add(self.format.frames_per_packet)
    }
}

pub(crate) struct Packet {
    seq: u32,
    pub(crate) timestamp: u32,
    ssrc: u32,
    pub(crate) payload: Vec<u8>,
}

/// [4 seq/flags][4 timestamp][4 ssrc][ciphertext][16 tag][8 nonce]; timestamp and ssrc are
/// authenticated.
pub(crate) fn decrypt_packet(packet: &[u8], key: &[u8; 32]) -> Option<Packet> {
    let (header, rest) = packet.split_first_chunk::<12>()?;
    let (rest, nonce) = rest.split_last_chunk::<8>()?;
    let (cipher, tag) = rest.split_last_chunk::<16>()?;
    let be32 = |at: usize| u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]]);

    let mut full_nonce = [0; 12];
    full_nonce[4..].copy_from_slice(nonce);
    let mut payload = cipher.to_vec();
    chacha_decrypt(key, &full_nonce, &header[4..], &mut payload, tag).then(|| Packet {
        seq: be32(0) & 0x7fffff,
        timestamp: be32(4),
        ssrc: be32(8),
        payload,
    })
}

/// The state shared by the receiver, the player and the RTSP connection.
#[derive(Default)]
pub(super) struct State {
    pub queue: VecDeque<AudioFrame>,
    /// frames which went to the output but maybe weren't heard
    history: VecDeque<AudioFrame>,
    /// payload bytes in the queue, the history and the frame being played
    buffered_bytes: usize,
    pub rate: f64,
    pub anchor: Option<Anchor>,
    /// buffered: when the sender has set it
    anchor_set_ns: i64,
    /// Set while playing, in the time of a clock which isn't known yet (another speaker joins the
    /// group), and since when: until it is known, the playback goes on with the one before.
    next_anchor: Option<(Anchor, i64)>,
    /// what's in the output is to be dropped
    pub restart_pending: bool,
    flush: FlushTracker,
    last_received_seq: Option<u32>,
    /// for the log: how many frames have come, and when the last one
    received_frames: u64,
    last_received_ns: i64,
    gaps: SequenceGapDetector,
    sync_logged: bool,
    /// after a pause: the first frame which hasn't been heard
    pub resume_rtp: Option<u32>,
    /// after a restart: what has been heard (the start without the sender's timing doesn't play it
    /// again)
    pub played_rtp: Option<u32>,
    /// counts the flushes: a frame being played meanwhile is dropped
    pub flush_generation: u64,
    /// the format being decoded
    pub active_format: Option<AudioFormat>,
}

pub(super) struct Shared {
    pub params: SessionParams,
    pub clock: Option<Arc<dyn NetworkClock>>,
    pub host: Arc<dyn AudioHost>,
    state: Mutex<State>,
    /// something to do for the player
    pub wake: Condvar,
    /// room in the queue
    pub space: Condvar,
    pub stop: AtomicBool,
    /// rate of the RTP timestamps
    pub rtp_rate: AtomicU32,
    pub output_active: AtomicBool,
    pub progress_frames: AtomicI64,
    /// timing error of the playback, i64::MIN: not playing in sync
    pub sync_error_ns: AtomicI64,
    /// how long before its time a frame has to be there
    pub lead_ns: AtomicI64,
    /// so much earlier than at the speakers the host has the audio (see `on_pcm`)
    pub latency_ns: AtomicI64,
    bitrate_kbps: AtomicU32,
}

pub(super) type Guard<'a> = MutexGuard<'a, State>;

impl State {
    /// Whether the sender goes on sending, for the log.
    fn describe_received(&self) -> String {
        match self.received_frames {
            0 => "nothing received yet".into(),
            n => format!(
                "{n} received, the last one {:.0} ms ago",
                ms(local_time_ns() - self.last_received_ns)
            ),
        }
    }

    pub fn is_flushed(&self, frame: &AudioFrame, kind: StreamType) -> bool {
        kind == StreamType::Buffered && self.flush.is_flushed(frame.seq)
    }

    pub fn pop_front(&mut self) -> Option<AudioFrame> {
        let frame = self.queue.pop_front()?;
        self.buffered_bytes = self.buffered_bytes.saturating_sub(frame.payload.len());
        Some(frame)
    }

    /// The front frame, which stays accounted for while it's being played.
    pub fn take_front(&mut self) -> Option<AudioFrame> {
        self.queue.pop_front()
    }

    pub fn push_history(&mut self, frame: AudioFrame) {
        self.history.push_back(frame);
        while self.history.len() > MAX_HISTORY_FRAMES {
            if let Some(old) = self.history.pop_front() {
                self.buffered_bytes = self.buffered_bytes.saturating_sub(old.payload.len());
            }
        }
    }

    /// The frames of the history are played again if the next anchor asks for them, e.g. after a
    /// pause; the others are dropped when they're too late.
    pub fn requeue_history(&mut self) {
        self.history.append(&mut self.queue);
        std::mem::swap(&mut self.history, &mut self.queue);
    }

    pub fn clear_history(&mut self) {
        self.history.clear();
        self.recount();
    }

    fn recount(&mut self) {
        self.buffered_bytes = self.queue.iter().chain(&self.history).map(|f| f.payload.len()).sum();
    }

    /// A skip or a seek: the position before it doesn't matter any more, and a frame being played
    /// right now is dropped.
    fn forget_position(&mut self) {
        self.restart_pending = true;
        self.resume_rtp = None;
        self.played_rtp = None;
        self.flush_generation += 1;
    }
}

impl Shared {
    pub fn lock(&self) -> Guard<'_> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn wait(&self, state: Guard<'_>, ms: u64) {
        let _ = self.wake.wait_timeout(state, Duration::from_millis(ms));
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Acquire)
    }

    fn anchor_base(&self, anchor: &Anchor) -> Option<i64> {
        self.network_base(anchor).or(anchor.local_ns)
    }

    fn network_base(&self, anchor: &Anchor) -> Option<i64> {
        let (ns, clock_id) = anchor.network?;
        self.clock.as_ref()?.network_to_local(clock_id, ns)
    }

    /// The clock of an iPhone sleeps during a pause and loses that time: before its first message after
    /// the pause the anchor seems to be long ago, and all that audio would be skipped.
    pub fn waits_for_clock(&self, state: &State, now: i64) -> bool {
        now - state.anchor_set_ns < CLOCK_WAIT_NS
            && state.anchor.is_some_and(|anchor| self.lacks_clock(&anchor))
    }

    fn lacks_clock(&self, anchor: &Anchor) -> bool {
        let clock = self.clock.as_ref().filter(|clock| clock.is_listening());
        anchor.network.zip(clock).is_some_and(|((_, clock_id), clock)| !clock.is_current(clock_id))
    }

    /// While playing: the anchor whose clock was missing is used as soon as the clock is there.
    pub fn take_next_anchor(&self, state: &mut State, now: i64) {
        let is_due = |(anchor, since): &mut (Anchor, i64)| {
            now - *since > NEXT_ANCHOR_WAIT_NS || !self.lacks_clock(anchor)
        };
        if let Some((anchor, _)) = state.next_anchor.take_if(is_due) {
            self.set_anchor(state, anchor, true);
        }
    }

    /// The local time at which the sample is to be heard.
    pub fn due_time(&self, state: &mut State, rtp: u32) -> Option<i64> {
        let anchor = state.anchor.as_mut()?;
        let base = self.anchor_base(anchor)?;
        // kept in case the clock gets lost
        anchor.local_ns = Some(base);
        Some(rtp_to_local_ns(base, anchor.rtp, rtp, self.rtp_rate.load(Relaxed)))
    }

    /// The sender anchors a stream once, at its start. The distance to the anchor only has room for
    /// 2^31 frames (13.5 hours at 44.1 kHz): the anchor follows the playback in exact steps.
    pub fn move_anchor(&self, state: &mut State, cursor: u32) {
        const STEP_SECONDS: u32 = 600;
        let step = self.rtp_rate.load(Relaxed).saturating_mul(STEP_SECONDS);
        let step_ns = i64::from(STEP_SECONDS) * NS_PER_SECOND;
        let Some(anchor) = state.anchor.as_mut().filter(|_| step > 0) else { return };
        // (what's played again after a pause is still behind it)
        while i64::from(rtp_diff(cursor, anchor.rtp)) >= 2 * i64::from(step) {
            anchor.rtp = anchor.rtp.wrapping_add(step);
            anchor.network = anchor.network.map(|(ns, clock)| (ns.saturating_add(step_ns), clock));
            anchor.local_ns = anchor.local_ns.map(|ns| ns.saturating_add(step_ns));
        }
    }

    fn set_anchor(&self, state: &mut State, mut anchor: Anchor, playing: bool) {
        anchor.local_ns = self.network_base(&anchor).or(anchor.local_ns);

        if let Some(old) = state.anchor.as_ref().filter(|_| playing) {
            // The sender anchors again while playing: a refinement of the same timeline is followed
            // smoothly (drift correction), a jump (seeking) restarts at the new position.
            let agree = match (self.anchor_base(old), self.anchor_base(&anchor)) {
                // the new anchor can't be placed (no PTP lock for its clock): the playback goes on
                // as it is (e.g. unsynchronized realtime audio, which gets a sync every second)
                (Some(_), None) => return,
                (Some(old_ns), Some(new_ns)) => {
                    let rate = self.rtp_rate.load(Relaxed);
                    let move_ns = new_ns - rtp_to_local_ns(old_ns, old.rtp, anchor.rtp, rate);
                    let agree = move_ns.abs() <= ANCHOR_TOLERANCE_NS;
                    if !agree {
                        log::debug!(
                            "AirPlay2: the new anchor moves the playback by {:.1} ms: restarting",
                            ms(move_ns)
                        );
                    }
                    agree
                }
                (None, _) => false,
            };
            if !agree {
                state.restart_pending = true;
            }
        }
        state.anchor = Some(anchor);
    }

    fn enqueue(&self, frame: AudioFrame, resent: bool) -> Option<Gap> {
        let size = frame.payload.len();
        // (an empty queue always takes a frame: the player can't make room otherwise)
        let has_space = |s: &State| {
            s.queue.is_empty()
                || (s.queue.len() < MAX_QUEUED_FRAMES && s.buffered_bytes + size <= MAX_BUFFERED_BYTES)
        };
        let mut guard = self.lock();
        let kind = self.params.kind;
        if kind == StreamType::Buffered {
            // backpressure: TCP throttles the sender
            guard = self
                .space
                .wait_while(guard, |s| !self.stopped() && !has_space(s))
                .unwrap_or_else(PoisonError::into_inner);
        }
        let state = &mut *guard;
        while !has_space(state) {
            state.pop_front();
        }
        if self.stopped() {
            return None;
        }
        let mut gap = None;
        if kind == StreamType::Buffered {
            // What was on its way at a flush goes on in sequence, and is dropped up to the end of the flush. A
            // jump back is new audio, e.g. of a group of speakers after a pause.
            let before = state.last_received_seq.replace(frame.seq);
            state.received_frames += 1;
            state.last_received_ns = local_time_ns();
            let goes_back = before.is_some_and(|before| seq_diff(frame.seq, before) <= 0);
            if goes_back && !state.flush.is_empty() && state.flush.is_flushed(frame.seq) {
                log::info!("AirPlay2: the sender goes back to packet {} after a flush", frame.seq);
                state.flush.clear();
            }
            state.flush.on_frame(frame.seq);
        } else if !resent {
            // lost packets are requested again (they arrive in time: the latency is about 2 s)
            gap = state.gaps.on_packet(frame.seq as u16);
        }
        if state.is_flushed(&frame, kind) {
            return gap;
        }
        let mut at = state.queue.len();
        if kind == StreamType::Realtime {
            // UDP packets may be out of order, or sent again
            while at > 0 && rtp_diff(frame.timestamp, state.queue[at - 1].timestamp) < 0 {
                at -= 1;
            }
        }
        state.queue.insert(at, frame);
        state.buffered_bytes += size;
        self.wake.notify_all();
        gap
    }
}

pub(super) fn ms(ns: i64) -> f64 {
    ns as f64 / 1e6
}

/// Decrypts the packets of the stream and queues them.
struct Receiver {
    shared: Arc<Shared>,
    /// realtime: for resend requests
    control: Option<UdpSender>,
    unknown_ssrc_logged: bool,
    rate_bytes: u64,
    rate_frames: u64,
}

impl Receiver {
    fn new(shared: Arc<Shared>, control: Option<UdpSender>) -> Self {
        Self { shared, control, unknown_ssrc_logged: false, rate_bytes: 0, rate_frames: 0 }
    }

    /// False if the packet can't be decrypted.
    fn on_audio_packet(&mut self, data: &[u8], resent: bool) -> bool {
        let params = &self.shared.params;
        let Some(packet) = decrypt_packet(data, &params.key) else {
            log::debug!("AirPlay2: failed to decrypt an audio packet ({} bytes)", data.len());
            return false;
        };
        let mut frame = AudioFrame {
            seq: packet.seq,
            timestamp: packet.timestamp,
            ssrc: packet.ssrc,
            format: params.format,
            payload: packet.payload,
        };
        if params.kind == StreamType::Realtime {
            // realtime packets have a random SSRC (SETUP defines the format) and 16 bit sequence
            // numbers
            frame.ssrc = u32::MAX;
            frame.seq &= 0xffff;
        } else if let Some(format) = AudioFormat::from_ssrc(frame.ssrc) {
            frame.format = format;
        } else if frame.ssrc != 0 && !self.unknown_ssrc_logged {
            self.unknown_ssrc_logged = true;
            log::warn!("AirPlay2: unknown audio SSRC 0x{:08x}, using the SETUP format", frame.ssrc);
        }
        if !resent {
            self.measure_bitrate(&frame);
        }
        if let Some(gap) = self.shared.enqueue(frame, resent) {
            self.request_resend(gap);
        }
        true
    }

    /// From the payload sizes (the codec's own bytes, no headers), over about 2 s of audio.
    fn measure_bitrate(&mut self, frame: &AudioFrame) {
        self.rate_bytes += frame.payload.len() as u64;
        self.rate_frames += u64::from(frame.format.frames_per_packet.max(1));
        let rate = u64::from(frame.format.sample_rate);
        if rate > 0 && self.rate_frames >= rate * 2 {
            let kbps = (self.rate_bytes * 8 * rate + self.rate_frames * 500) / (self.rate_frames * 1000);
            self.shared.bitrate_kbps.store(kbps as u32, Relaxed);
            (self.rate_bytes, self.rate_frames) = (0, 0);
        }
    }

    fn request_resend(&self, gap: Gap) {
        let port = self.shared.params.remote_control_port;
        if let Some(control) = self.control.as_ref().filter(|_| port != 0) {
            let sent = control.send(&resend_request(gap), port);
            log::debug!(
                "AirPlay2: requested {} lost packets from seq {} (sent: {sent})",
                gap.count,
                gap.first
            );
        }
    }

    fn on_control_packet(&mut self, data: &[u8]) {
        // (buffered streams: nothing of interest on the control port)
        if self.shared.params.kind != StreamType::Realtime || data.len() < 4 {
            return;
        }
        match data[1] & 0x7f {
            0x57 => {
                if let Some(sync) = RealtimeSync::parse(data) {
                    self.on_sync(&sync);
                }
            }
            // a resent audio packet after a 4 byte header
            0x56 => {
                self.on_audio_packet(&data[4..], true);
            }
            _ => {}
        }
    }

    fn on_sync(&self, sync: &RealtimeSync) {
        let mut state = self.shared.lock();
        if !std::mem::replace(&mut state.sync_logged, true) {
            log::info!(
                "AirPlay2: realtime timing from the sender, stream latency {} frames, PTP clock {:016x}",
                rtp_diff(sync.current_rtp, sync.rtp_time),
                sync.clock_id
            );
        }
        let anchor = Anchor {
            rtp: sync.rtp_time.wrapping_sub(REALTIME_LATENCY_FUDGE),
            network: Some((sync.network_ns, sync.clock_id)),
            local_ns: None,
            from_sender: true,
        };
        self.shared.set_anchor(&mut state, anchor, true);
        self.shared.wake.notify_all();
    }

    /// Accepts the sender's connection for buffered audio (again, if it breaks).
    fn run_buffered(&mut self, listener: &TcpListener) {
        while !self.shared.stopped() {
            let Ok((stream, from)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(20));
                continue;
            };
            let client = self.shared.params.client;
            if !is_same_peer(client, from.ip()) {
                // only the sender of the session may connect: anyone else could block the port
                log::warn!("AirPlay2: rejected a buffered audio connection from another host than {client}");
                continue;
            }
            log::debug!("AirPlay2: buffered audio connection established");
            if let Err(e) = self.read_buffered(stream) {
                log::debug!("AirPlay2: buffered audio connection failed: {e}");
            }
            log::debug!("AirPlay2: buffered audio connection closed");
        }
    }

    /// Packets of [2 length, including these 2 bytes][packet].
    fn read_buffered(&mut self, mut stream: TcpStream) -> io::Result<()> {
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_millis(200)))?;
        let mut buffer = vec![0; 128 * 1024];
        let mut filled = 0;

        while !self.shared.stopped() {
            // (a packet has at most 64 KB: there is always room)
            let n = match stream.read(&mut buffer[filled..]) {
                Ok(0) => return Ok(()),
                Ok(n) => n,
                Err(e) if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => continue,
                Err(e) => return Err(e),
            };
            filled += n;
            let mut pos = 0;
            while let Some(&[a, b]) = buffer[pos..filled].first_chunk() {
                let length = usize::from(u16::from_be_bytes([a, b]));
                if length < 2 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid packet length"));
                }
                if filled - pos < length {
                    break;
                }
                self.on_audio_packet(&buffer[pos + 2..pos + length], false);
                pos += length;
                if self.shared.stopped() {
                    return Ok(());
                }
            }
            buffer.copy_within(pos..filled, 0);
            filled -= pos;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Workers {
    endpoints: Vec<UdpEndpoint>,
    threads: Vec<JoinHandle<()>>,
}

pub struct Ap2Session {
    shared: Arc<Shared>,
    data_port: u16,
    control_port: u16,
    workers: Mutex<Workers>,
}

impl Shared {
    fn new(params: SessionParams, host: Arc<dyn AudioHost>, clock: Option<Arc<dyn NetworkClock>>) -> Self {
        Self {
            state: Mutex::new(State {
                // realtime audio doesn't wait for SETRATEANCHORTIME
                rate: if params.kind == StreamType::Realtime { 1. } else { 0. },
                ..Default::default()
            }),
            rtp_rate: AtomicU32::new(output_format(&params.format).sample_rate),
            params,
            clock,
            host,
            wake: Condvar::new(),
            space: Condvar::new(),
            stop: AtomicBool::new(false),
            output_active: AtomicBool::new(false),
            progress_frames: AtomicI64::new(0),
            sync_error_ns: AtomicI64::new(i64::MIN),
            lead_ns: AtomicI64::new(FIRST_LEAD_NS),
            latency_ns: AtomicI64::new(0),
            bitrate_kbps: AtomicU32::new(0),
        }
    }
}

impl Ap2Session {
    /// Without ports: somebody else receives and decrypts, see [`Self::feed`] and [`Self::anchor_at`].
    pub(crate) fn fed(format: AudioFormat, client: IpAddr, host: Arc<dyn AudioHost>) -> io::Result<Self> {
        let kind = StreamType::Realtime;
        let params = SessionParams { kind, format, key: [0; 32], client, remote_control_port: 0 };
        let shared = Arc::new(Shared::new(params, host, None));
        let this = Self { shared: shared.clone(), data_port: 0, control_port: 0, workers: Mutex::default() };
        this.start_player(shared)?;
        Ok(this)
    }

    pub(crate) fn feed(&self, packet: Packet) {
        let Packet { seq, timestamp, payload, .. } = packet;
        let format = self.shared.params.format;
        let frame = AudioFrame { seq: seq & 0xffff, timestamp, ssrc: u32::MAX, format, payload };
        self.shared.enqueue(frame, false);
    }

    /// The frame with this timestamp is to be heard at this local time.
    pub(crate) fn anchor_at(&self, rtp: u32, local_ns: i64) {
        let anchor = Anchor { rtp, network: None, local_ns: Some(local_ns), from_sender: true };
        self.shared.set_anchor(&mut self.shared.lock(), anchor, true);
        self.shared.wake.notify_all();
    }

    /// So long before its time a frame has to be there, with the output as it is.
    pub(crate) fn lead_ns(&self) -> i64 {
        self.shared.lead_ns.load(Relaxed)
    }

    /// How long the output takes. The host is told the times without it.
    pub(crate) fn latency_ns(&self) -> i64 {
        self.shared.latency_ns.load(Relaxed)
    }

    fn start_player(&self, shared: Arc<Shared>) -> io::Result<()> {
        let mut player = Player::new(shared);
        let thread =
            std::thread::Builder::new().name("airplay2 player".into()).spawn(move || player.run())?;
        self.workers().threads.push(thread);
        Ok(())
    }

    pub fn start(
        params: SessionParams,
        host: Arc<dyn AudioHost>,
        clock: Option<Arc<dyn NetworkClock>>,
    ) -> io::Result<Self> {
        let (kind, client) = (params.kind, params.client);
        let shared = Arc::new(Shared::new(params, host, clock));
        let control = BoundPort::new(client)?;
        let mut this = Self {
            shared: shared.clone(),
            data_port: 0,
            control_port: control.port(),
            workers: Mutex::default(),
        };
        // (if something fails from here on, the drop of `this` stops what's already running)
        let sender = control.sender();
        let mut on_control = Receiver::new(shared.clone(), None);
        let endpoint = control.receive("airplay2 control", move |data| on_control.on_control_packet(data))?;
        this.workers().endpoints.push(endpoint);

        if kind == StreamType::Realtime {
            let data = BoundPort::new(client)?;
            this.data_port = data.port();
            let mut receiver = Receiver::new(shared.clone(), Some(sender));
            let endpoint = data.receive("airplay2 audio", move |data| {
                receiver.on_audio_packet(data, false);
            })?;
            // (dropped first)
            this.workers().endpoints.insert(0, endpoint);
        } else {
            let listener = TcpListener::bind((any_address(client), 0))?;
            listener.set_nonblocking(true)?;
            this.data_port = listener.local_addr()?.port();
            let mut receiver = Receiver::new(shared.clone(), None);
            let thread = std::thread::Builder::new()
                .name("airplay2 audio".into())
                .spawn(move || receiver.run_buffered(&listener))?;
            this.workers().threads.push(thread);
        }
        this.start_player(shared)?;

        log::info!("AirPlay2: {kind:?} audio session for {client} on data port {}", this.data_port);
        Ok(this)
    }

    fn workers(&self) -> MutexGuard<'_, Workers> {
        self.workers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn data_port(&self) -> u16 {
        self.data_port
    }

    pub fn control_port(&self) -> u16 {
        self.control_port
    }

    /// SETRATEANCHORTIME: rate 0 pauses; the anchor stays if none is given.
    pub fn set_rate_anchor(&self, rate: f64, rtp: Option<u32>, network: Option<(i64, u64)>) {
        let mut state = self.shared.lock();
        if let Some(rtp) = rtp {
            let anchor = Anchor { rtp, network, local_ns: None, from_sender: true };
            let playing = state.rate > 0. && rate > 0.;
            let now = local_time_ns();
            let has_timing = state.anchor.is_some_and(|old| old.from_sender);
            if playing && has_timing && self.shared.lacks_clock(&anchor) {
                log::info!("AirPlay2: a new anchor whose clock isn't known yet");
                state.next_anchor = Some((anchor, now));
            } else {
                state.next_anchor = None;
                self.shared.set_anchor(&mut state, anchor, playing);
                state.anchor_set_ns = now;
            }
        }
        if rate <= 0.
            && let Some((anchor, _)) = state.next_anchor.take()
        {
            state.anchor = Some(anchor);
        }
        state.rate = rate;

        let due_in =
            state.anchor.as_ref().and_then(|a| self.shared.anchor_base(a)).map(|ns| ms(ns - local_time_ns()));
        log::info!(
            "AirPlay2: rate {rate}, anchor rtp {:?} (due in {:.0} ms, clock {:016x}), {} frames queued, {}",
            state.anchor.map(|anchor| anchor.rtp),
            due_in.unwrap_or(0.),
            state.anchor.and_then(|anchor| anchor.network).map_or(0, |(_, clock)| clock),
            state.queue.len(),
            state.describe_received()
        );
        self.shared.wake.notify_all();
    }

    /// FLUSHBUFFERED. The requests are based on sequence numbers: timestamps may jump arbitrarily
    /// (e.g. at the next track), the sequence numbers of the stream are continuous.
    pub fn flush_buffered(&self, request: &FlushRequest) {
        let mut guard = self.shared.lock();
        let state = &mut *guard;
        let before = state.queue.len();

        match (request.from_seq, request.until_seq) {
            (None, until) => {
                if let Some(until) = until.filter(|&seq| seq != 0) {
                    state.flush.immediate(until);
                } else {
                    // nothing to compare with: drop everything we have
                    state.flush.clear();
                    state.queue.clear();
                }
                // stop the output at once, wait for a new anchor
                state.history.clear();
                state.anchor = None;
                state.next_anchor = None;
                state.forget_position();
            }
            (Some(from), Some(until)) => state.flush.deferred(from, until),
            (Some(_), None) => {}
        }
        if self.shared.params.kind == StreamType::Buffered {
            let State { queue, history, flush, .. } = state;
            queue.retain(|f| !flush.is_flushed(f.seq));
            history.retain(|f| !flush.is_flushed(f.seq));
        }
        state.recount();

        // the sender may already have sent the end of the flushed range
        if let Some(seq) = state.last_received_seq {
            state.flush.on_frame(seq);
        }
        log::info!(
            "AirPlay2: flush from {:?} until {:?} (last packet {:?}): {} of {before} queued frames dropped, {}",
            request.from_seq,
            request.until_seq,
            state.last_received_seq,
            before - state.queue.len(),
            state.describe_received()
        );
        self.shared.space.notify_all();
        self.shared.wake.notify_all();
    }

    pub fn anchor(&self) -> Option<Anchor> {
        self.shared.lock().anchor
    }

    pub fn queued_frames(&self) -> usize {
        self.shared.lock().queue.len()
    }

    /// Encoded audio held by the session.
    pub fn buffered_bytes(&self) -> usize {
        self.shared.lock().buffered_bytes
    }

    /// Smoothed timing error of the playback, positive = late. None if not playing in sync.
    pub fn sync_error_ns(&self) -> Option<i64> {
        Some(self.shared.sync_error_ns.load(Relaxed)).filter(|&e| e != i64::MIN)
    }
}

impl AudioSession for Ap2Session {
    fn client(&self) -> IpAddr {
        self.shared.params.client
    }

    fn stop(&self) {
        {
            // (with the lock: nobody is between checking the flag and waiting)
            let _state = self.shared.lock();
            self.shared.stop.store(true, Release);
            self.shared.wake.notify_all();
            self.shared.space.notify_all();
        }
        let Workers { endpoints, threads } = std::mem::take(&mut *self.workers());
        drop(endpoints);
        for thread in threads {
            let _ = thread.join();
        }
    }

    fn flush(&self) {
        let mut state = self.shared.lock();
        state.queue.clear();
        state.clear_history();
        state.forget_position();
        self.shared.space.notify_all();
        self.shared.wake.notify_all();
    }

    fn reset_progress(&self) {
        self.shared.progress_frames.store(0, Relaxed);
    }

    fn progress_seconds(&self) -> u32 {
        let frames = self.shared.progress_frames.load(Relaxed).max(0);
        (frames / i64::from(self.sample_rate())) as u32
    }

    fn is_playing(&self) -> bool {
        self.shared.output_active.load(Relaxed)
    }

    fn is_paused(&self) -> bool {
        self.shared.params.kind == StreamType::Buffered && self.shared.lock().rate <= 0.
    }

    fn sample_rate(&self) -> u32 {
        self.shared.rtp_rate.load(Relaxed)
    }

    fn connection_info(&self) -> String {
        let params = &self.shared.params;
        let (active, anchor) = {
            let state = self.shared.lock();
            (state.active_format, state.anchor)
        };
        let format = active.unwrap_or(params.format);
        let buffered = params.kind == StreamType::Buffered;

        let mut info = format!(
            "AirPlay 2 | {} | {} {} Hz, {}-bit, {} ch",
            if buffered { "buffered (TCP)" } else { "realtime (RTP/UDP)" },
            if format.codec == AudioCodec::Aac { "AAC" } else { "ALAC" },
            format.sample_rate,
            format.bit_depth,
            format.channels
        );
        if active.is_some() {
            let sample = match output_format(&format).sample {
                SampleType::Int16 => "16-bit",
                SampleType::Int24 => "24-bit",
                SampleType::Int32 => "32-bit",
                SampleType::Float32 => "32-bit float",
            };
            info += &format!(" -> {} Hz {sample}", format.sample_rate);
        } else {
            info += " (announced)";
        }
        let kbps = self.shared.bitrate_kbps.load(Relaxed);
        if kbps > 0 {
            info += &format!(" | {kbps} kbps");
        }
        info += " | ChaCha20-Poly1305";

        let Some(anchor) = anchor else {
            return info + if buffered { " | no anchor yet" } else { " | no timing yet" };
        };
        if !anchor.from_sender || self.shared.network_base(&anchor).is_none() {
            return info + " | local timing (no PTP lock)";
        }
        info += " | PTP timing";
        if let Some(error) = self.sync_error_ns() {
            info += &format!(" (in sync: {:+.2} ms)", ms(error));
        }
        info
    }
}

impl Drop for Ap2Session {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Realtime streams wait this long (queued audio) for the sender's timing before playing without it.
pub(super) const REALTIME_SYNC_WAIT_NS: i64 = 2 * NS_PER_SECOND;

#[cfg(test)]
#[path = "session_tests.rs"]
mod tests;
