//! A small passive PTP (IEEE 1588v2) follower: it listens for the Sync and Follow_Up messages of
//! the sender's clock on the UDP ports 319 and 320 and estimates the offset between the network
//! clock and the local one.
//!
//! Without delay requests the estimate is the offset minus the smallest one-way delay of the
//! network (some 100 us on Wi-Fi). Delays only make a sample smaller, so the estimate follows
//! larger samples at once and smaller ones slowly (at most [`MAX_SLEW_PPM`], which covers the
//! drift of any real clock): a Wi-Fi delay spike of several ms moves it by a few us only.
//!
//! A clock may follow another one, its grandmaster (in a group of speakers), and that one may change
//! while something is playing. The times of a clock belong to the timeline of its grandmaster, and so do
//! the anchors of the senders: the offset of the timeline before is kept for the anchors made in it.

use crate::clock::local_time_ns;
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::Duration;

use super::crypto::random_bytes;

/// The estimate decreases by at most this rate.
pub const MAX_SLEW_PPM: i64 = 200;
/// A clock which steps back by more than this (all samples below for a while) is taken over at once.
pub const STEP_THRESHOLD_NS: i64 = 5_000_000;
pub const STEP_SAMPLES: u32 = 16;
/// The same for a step forward, once the clock is known well: it may be another timeline whose
/// announcement is still to come.
pub const STEP_FORWARD_NS: i64 = 50_000_000;
/// After so many samples the offset is a good one.
const SETTLED_SAMPLES: u32 = 16;
/// A known clock which went silent keeps its last offset this long, rather than switching to
/// another clock with a different timeline.
pub const HOLD_NS: i64 = 600_000_000_000;

const STALE_CLOCK_NS: i64 = 30_000_000_000;
/// A clock which steps back after such a silence was asleep (that of an iPhone during a pause).
const SLEEP_NS: i64 = 2_000_000_000;
const SLEPT_THRESHOLD_NS: i64 = 100_000_000;
/// After a shorter silence it takes a few samples which agree: others may just be late.
const NAP_NS: i64 = 300_000_000;
const NAP_SAMPLES: u32 = 3;
/// Clocks tell their time at least once per second.
const CURRENT_NS: i64 = 1_500_000_000;
/// Anyone on the network can send PTP messages with arbitrary clock identities.
const MAX_CLOCKS: usize = 16;
const MAX_OLD_TIMELINES: usize = 8;
/// A clock which only announces itself, or whose time stands still, is asleep.
const ANNOUNCEMENTS_OF_SLEEPER: u32 = 3;
const STILL_SAMPLES_OF_SLEEPER: u32 = 8;
const WAKE_INTERVAL_NS: i64 = 10_000_000_000;
const HEADER_SIZE: usize = 34;

pub const SYNC: u8 = 0x0;
pub const FOLLOW_UP: u8 = 0x8;
pub const ANNOUNCE: u8 = 0xB;

/// The fields of a PTP message which we need.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PtpMessage {
    pub kind: u8,
    pub two_step: bool,
    pub clock_id: u64,
    pub sequence_id: u16,
    pub correction_ns: i64,
    /// (precise) origin timestamp
    pub origin_ns: i64,
    /// only for Announce
    pub grandmaster_id: u64,
    pub priorities: (u8, u8),
}

fn read_be(data: &[u8]) -> u64 {
    data.iter().fold(0, |v, &b| (v << 8) | u64::from(b))
}

impl PtpMessage {
    pub fn parse(data: &[u8]) -> Option<Self> {
        // PTP version 2 only
        if data.len() < HEADER_SIZE || data[1] & 0x0f != 2 {
            return None;
        }
        let mut msg = Self {
            kind: data[0] & 0x0f,
            two_step: data[6] & 0x02 != 0,
            correction_ns: read_be(&data[8..16]) as i64 / 65536,
            clock_id: read_be(&data[20..28]),
            sequence_id: read_be(&data[30..32]) as u16,
            ..Self::default()
        };
        if matches!(msg.kind, SYNC | FOLLOW_UP | ANNOUNCE) {
            let seconds = read_be(data.get(34..40)?);
            let nanos = read_be(data.get(40..44)?);
            // larger timestamps would overflow the signed nanosecond arithmetic
            if seconds >= 1 << 32 || nanos >= 1_000_000_000 {
                return None;
            }
            msg.origin_ns = (seconds * 1_000_000_000 + nanos) as i64;
        }
        if msg.kind == ANNOUNCE {
            msg.grandmaster_id = read_be(data.get(53..61)?);
            msg.priorities = (data[47], data[52]);
        }
        Some(msg)
    }
}

/// An Announce of a clock of ours, which is only there to be better or worse than another one.
fn announce_message(clock_id: u64, sequence_id: u16, (priority1, priority2): (u8, u8)) -> [u8; 64] {
    let mut data = [0; 64];
    data[0] = 0x10 | ANNOUNCE;
    data[1] = 2;
    data[3] = 64;
    // two-step, PTP timescale
    data[6..8].copy_from_slice(&[0x04, 0x08]);
    data[20..28].copy_from_slice(&clock_id.to_be_bytes());
    data[29] = 1; // the port
    data[30..32].copy_from_slice(&sequence_id.to_be_bytes());
    data[32..34].copy_from_slice(&[5, 0xfe]);
    data[45] = 37; // UTC offset
    data[47] = priority1;
    // (class, accuracy and variance of a clock which isn't synchronized)
    data[48..52].copy_from_slice(&[0xf8, 0xfe, 0xff, 0xff]);
    data[52] = priority2;
    data[53..61].copy_from_slice(&clock_id.to_be_bytes());
    data[63] = 0xa0; // an internal oscillator
    data
}

#[derive(Default)]
struct ClockState {
    /// from its last Announce
    grandmaster_id: Option<u64>,
    priorities: (u8, u8),
    /// since the offset was started anew
    samples: u32,
    samples_far_above: u32,
    /// the last time of the clock, and how often it came again
    last_origin_ns: Option<i64>,
    still_samples: u32,
    announcements_without_sync: u32,
    woken_ns: Option<i64>,
    /// the timeline before the last change and its offset, until the new offset is settled
    previous: Option<(u64, i64)>,
    sync_seq: u16,
    sync_local_ns: i64,
    sync_pending: bool,
    offset_ns: Option<i64>,
    last_update_ns: i64,
    /// consecutive samples more than [`STEP_THRESHOLD_NS`] below, and the largest of them
    samples_far_below: u32,
    far_below_max_ns: i64,
    far_below_min_ns: i64,
    /// how long the clock was silent before the first of them
    silence_ns: i64,
}

impl ClockState {
    /// It lost time during a short silence: not more than that took, and all samples since agree.
    fn has_napped(&self, offset: i64) -> bool {
        let lost = offset - self.far_below_max_ns;
        self.silence_ns > NAP_NS
            && self.samples_far_below >= NAP_SAMPLES
            && self.far_below_max_ns - self.far_below_min_ns < STEP_THRESHOLD_NS
            && lost > SLEPT_THRESHOLD_NS
            && lost < self.silence_ns + STEP_THRESHOLD_NS
    }

    /// `origin_ns`: without the corrections
    fn apply(&mut self, origin_ns: i64, network_ns: i64, local_ns: i64) {
        let is_still = self.last_origin_ns.replace(origin_ns) == Some(origin_ns);
        if is_still {
            // it sleeps: the offset is still that of the time before
            self.still_samples += 1;
            return;
        }
        if std::mem::take(&mut self.still_samples) > 0 {
            self.offset_ns = None;
        }
        let sample = network_ns - local_ns;
        if local_ns - self.last_update_ns > SLEEP_NS
            && self.offset_ns.is_some_and(|o| o - sample > SLEPT_THRESHOLD_NS)
        {
            log::info!("AirPlay2: the PTP clock is awake again");
            self.offset_ns = None;
        }
        let fresh = local_ns - self.last_update_ns <= STALE_CLOCK_NS;

        if fresh
            && self.samples >= SETTLED_SAMPLES
            && self.offset_ns.is_some_and(|o| sample - o > STEP_FORWARD_NS)
        {
            self.samples_far_above += 1;
            if self.samples_far_above < STEP_SAMPLES {
                return;
            }
            log::info!("AirPlay2: PTP clock stepped forward");
        }
        self.samples_far_above = 0;
        if self.offset_ns.is_none() || !fresh {
            self.samples = 0;
        }
        self.samples = self.samples.saturating_add(1);

        match self.offset_ns {
            Some(offset) if fresh && sample < offset => {
                let diff = sample - offset;
                let elapsed = (local_ns - self.last_update_ns).max(0);
                // a delayed sample, or the local clock is faster than the network clock: follow
                // slowly, at most at the rate a real clock drifts (ms * ppm = ns)
                let max_step = elapsed / 1_000_000 * MAX_SLEW_PPM + 1;
                let mut new = offset + (diff / 16).max(-max_step);

                // the network clock has been stepped back: every sample is far below the estimate
                if diff < -STEP_THRESHOLD_NS {
                    if self.samples_far_below == 0 {
                        (self.far_below_min_ns, self.far_below_max_ns) = (sample, sample);
                        self.silence_ns = elapsed;
                    }
                    self.far_below_min_ns = self.far_below_min_ns.min(sample);
                    self.far_below_max_ns = self.far_below_max_ns.max(sample);
                    self.samples_far_below += 1;

                    if self.samples_far_below >= STEP_SAMPLES || self.has_napped(offset) {
                        log::info!(
                            "AirPlay2: PTP clock stepped by {} ms",
                            (self.far_below_max_ns - new) / 1_000_000
                        );
                        new = self.far_below_max_ns;
                        self.samples_far_below = 0;
                    }
                } else {
                    self.samples_far_below = 0;
                }
                self.offset_ns = Some(new);
            }
            // the first or a larger sample
            _ => {
                self.offset_ns = Some(sample);
                self.samples_far_below = 0;
            }
        }
        self.last_update_ns = local_ns;
    }

    fn last_heard(&self) -> i64 {
        self.last_update_ns.max(self.sync_local_ns)
    }
}

/// The estimated offsets of the clocks heard of (independent of the network).
#[derive(Default)]
pub struct ClockTable {
    clocks: BTreeMap<u64, ClockState>,
    old_timelines: Vec<OldTimeline>,
}

struct OldTimeline {
    id: u64,
    /// the clock which has left it, and how much larger its offset is since
    clock_id: u64,
    difference_ns: i64,
}

impl ClockTable {
    /// An Announce: the clock may have got another grandmaster.
    fn on_announce(&mut self, msg: &PtpMessage) {
        let Some(state) = self.clocks.get_mut(&msg.clock_id) else { return };
        state.priorities = msg.priorities;
        state.announcements_without_sync = state.announcements_without_sync.saturating_add(1);
        let before = state.grandmaster_id.replace(msg.grandmaster_id).unwrap_or(msg.clock_id);
        if before == msg.grandmaster_id {
            return;
        }
        log::info!("AirPlay2: the PTP clock {:016x} follows {:016x} now", msg.clock_id, msg.grandmaster_id);
        if let Some(offset) = state.offset_ns.take() {
            // (a second change right after the first: the timeline before it is the one of the anchor)
            state.previous.get_or_insert((before, offset));
        }
        state.samples = 0;
        state.sync_pending = false;
    }

    /// The offset of a clock is good: now it tells the one of the timeline it had before, too.
    fn settle(&mut self, clock_id: u64) {
        let Some(state) = self.clocks.get_mut(&clock_id).filter(|s| s.samples >= SETTLED_SAMPLES) else {
            return;
        };
        let Some(((id, before), now)) = state.previous.take().zip(state.offset_ns) else { return };
        self.old_timelines.retain(|old| old.id != id);
        if self.old_timelines.len() >= MAX_OLD_TIMELINES {
            self.old_timelines.remove(0);
        }
        self.old_timelines.push(OldTimeline { id, clock_id, difference_ns: now.saturating_sub(before) });
    }

    /// Whether the clock is asleep and is to be woken now; the priorities it announces. Only one which has
    /// never told its time: another one would leave its timeline for a moment, also while it's playing.
    pub fn sleeper(&mut self, clock_id: u64, now_ns: i64) -> Option<(u8, u8)> {
        let state = self.clocks.get_mut(&clock_id)?;
        let is_own_master = state.grandmaster_id == Some(clock_id);
        let has_told_time = state.offset_ns.is_some() || state.last_update_ns != 0;
        let sleeps = state.announcements_without_sync >= ANNOUNCEMENTS_OF_SLEEPER
            || state.still_samples >= STILL_SAMPLES_OF_SLEEPER;
        let is_time = state.woken_ns.is_none_or(|at| now_ns - at >= WAKE_INTERVAL_NS);
        (is_own_master && !has_told_time && sleeps && is_time).then(|| {
            state.woken_ns = Some(now_ns);
            state.priorities
        })
    }

    pub fn on_message(&mut self, msg: &PtpMessage, received_ns: i64) {
        // only a Sync or an Announce creates a clock
        match msg.kind {
            ANNOUNCE => {}
            SYNC => {}
            FOLLOW_UP if self.clocks.contains_key(&msg.clock_id) => {}
            _ => return,
        }
        if !self.clocks.contains_key(&msg.clock_id) && self.clocks.len() >= MAX_CLOCKS {
            // make room: drop the clock which hasn't been heard of for the longest time
            let oldest = self.clocks.iter().min_by_key(|(_, c)| c.last_heard()).map(|(&id, _)| id);
            if let Some(id) = oldest {
                self.clocks.remove(&id);
            }
        }
        let state = self.clocks.entry(msg.clock_id).or_default();
        if msg.kind == ANNOUNCE {
            // (an announcement counts as a sign of life)
            state.sync_local_ns = state.sync_local_ns.max(if state.sync_pending { 0 } else { received_ns });
            return self.on_announce(msg);
        }
        state.announcements_without_sync = 0;
        let network_ns = msg.origin_ns.saturating_add(msg.correction_ns);

        if msg.kind == SYNC {
            if msg.two_step {
                state.sync_seq = msg.sequence_id;
                state.sync_local_ns = received_ns;
                state.sync_pending = true;
            } else {
                state.apply(msg.origin_ns, network_ns, received_ns);
            }
        } else if state.sync_pending && state.sync_seq == msg.sequence_id {
            state.sync_pending = false;
            let sync_ns = state.sync_local_ns;
            state.apply(msg.origin_ns, network_ns, sync_ns);
        }
        self.settle(msg.clock_id);
    }

    /// The clock which tells the time of a timeline, and the offset.
    fn find(&self, clock_id: u64, now_ns: i64) -> Option<(&ClockState, i64)> {
        // a clock which went silent (e.g. during a Wi-Fi drop) keeps its last offset for a while:
        // another clock has a different timeline, switching to it would jump
        let known =
            |clock: &&ClockState| clock.offset_ns.is_some() && now_ns - clock.last_update_ns < HOLD_NS;
        let in_timeline = self
            .clocks
            .iter()
            .filter(|(id, clock)| clock.grandmaster_id.unwrap_or(**id) == clock_id)
            .map(|(_, clock)| clock)
            .filter(known)
            .max_by_key(|clock| clock.last_update_ns);
        // the timeline a clock has left, just now or before
        let just_left = || {
            let mut left = self.clocks.values().filter(|c| now_ns - c.last_update_ns < HOLD_NS);
            left.find_map(|clock| {
                clock.previous.filter(|(id, _)| *id == clock_id).map(|(_, offset)| (clock, offset))
            })
        };
        let left = || {
            let old = self.old_timelines.iter().find(|old| old.id == clock_id)?;
            let clock = self.clocks.get(&old.clock_id).filter(known)?;
            Some((clock, clock.offset_ns?.saturating_sub(old.difference_ns)))
        };
        let with_offset = |clock: &'_ ClockState| clock.offset_ns;
        in_timeline
            .and_then(|clock| Some((clock, with_offset(clock)?)))
            .or_else(just_left)
            .or_else(left)
            .or_else(|| self.clocks.get(&clock_id).filter(known).and_then(|c| Some((c, with_offset(c)?))))
    }

    /// Whether the time of the clock is known right now: it isn't asleep, and not a new one.
    pub fn is_current(&self, clock_id: u64, now_ns: i64) -> bool {
        clock_id == 0
            || self.find(clock_id, now_ns).is_some_and(|(clock, _)| {
                clock.still_samples == 0 && now_ns - clock.last_update_ns < CURRENT_NS
            })
    }

    /// Network time minus local time in the timeline of the given clock (0 = any recent clock).
    pub fn offset(&self, clock_id: u64, now_ns: i64) -> Option<i64> {
        if clock_id != 0
            && let Some((_, offset)) = self.find(clock_id, now_ns)
        {
            return Some(offset);
        }
        // unknown clock: fall back to the most recently updated one
        self.clocks
            .values()
            .filter(|c| c.offset_ns.is_some() && now_ns - c.last_update_ns < STALE_CLOCK_NS)
            .max_by_key(|c| c.last_update_ns)
            .and_then(|c| c.offset_ns)
    }
}

/// Listens on the PTP ports. Binding them may fail (another PTP service is running): then no clock
/// is ever available and callers fall back to local timing.
pub struct PtpClock {
    table: Arc<Mutex<ClockTable>>,
    peers: Arc<Mutex<Vec<Weak<TimingPeers>>>>,
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

/// The devices a sender synchronizes with, as long as it's connected: only these are woken.
#[derive(Default)]
pub struct TimingPeers(Mutex<Vec<IpAddr>>);

impl TimingPeers {
    const MAX: usize = 64;

    pub fn set(&self, addresses: impl IntoIterator<Item = IpAddr>) {
        let addresses = addresses.into_iter().take(Self::MAX).collect();
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = addresses;
    }

    pub fn contains(&self, address: IpAddr) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).contains(&address)
    }
}

fn lock(table: &Mutex<ClockTable>) -> MutexGuard<'_, ClockTable> {
    table.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Makes a sleeping clock look for its place among the others (as nqptp found out): a better clock
/// announces itself, and is a worse one right after.
fn wake(socket: &UdpSocket, clock: SocketAddr, (priority1, priority2): (u8, u8)) {
    let id = u64::from_be_bytes(random_bytes());
    for (sequence_id, priority) in [(0, priority1.saturating_sub(1)), (1, priority1.saturating_add(1))] {
        if sequence_id > 0 {
            std::thread::sleep(Duration::from_millis(150));
        }
        let message = announce_message(id, sequence_id, (priority, priority2));
        if let Err(e) = socket.send_to(&message, clock) {
            log::debug!("AirPlay2: can't reach the PTP clock: {e}");
        }
    }
}

impl PtpClock {
    pub fn listen() -> Self {
        Self::listen_on(319, 320)
    }

    pub fn listen_on(event_port: u16, general_port: u16) -> Self {
        let mut clock =
            Self { table: Arc::default(), peers: Arc::default(), stop: Arc::default(), threads: Vec::new() };
        let bind = |address: IpAddr, port| -> std::io::Result<UdpSocket> {
            let socket = UdpSocket::bind((address, port))?;
            socket.set_read_timeout(Some(Duration::from_millis(500)))?;
            Ok(socket)
        };
        let [v4, v6]: [IpAddr; 2] = [Ipv4Addr::UNSPECIFIED.into(), Ipv6Addr::UNSPECIFIED.into()];
        match (bind(v4, event_port), bind(v4, general_port)) {
            (Ok(event), Ok(general)) => {
                clock.spawn(event, true);
                clock.spawn(general, false);
                // (the sockets for IPv6 don't get IPv4, and the PC may have none)
                match (bind(v6, event_port), bind(v6, general_port)) {
                    (Ok(event), Ok(general)) => {
                        clock.spawn(event, true);
                        clock.spawn(general, false);
                    }
                    (event, general) => {
                        let error = event.err().or(general.err()).map(|e| e.to_string());
                        log::info!("AirPlay2: no PTP over IPv6: {}", error.unwrap_or_default());
                    }
                }
                log::info!("AirPlay2: listening for PTP on ports {event_port}/{general_port}");
            }
            (event, general) => {
                let error = event.err().or(general.err());
                log::warn!(
                    "AirPlay2: can't bind the PTP ports {event_port}/{general_port}, falling back to local timing: {}",
                    error.map(|e| e.to_string()).unwrap_or_default()
                );
            }
        }
        clock
    }

    fn spawn(&mut self, socket: UdpSocket, is_event_port: bool) {
        let table = Arc::clone(&self.table);
        let peers = Arc::clone(&self.peers);
        let stop = Arc::clone(&self.stop);

        let thread = std::thread::Builder::new().name("ptp".into()).spawn(move || {
            // (a message read late looks like a slow network)
            crate::power::never_wait_for_other_programs();
            let mut buf = [0u8; 512];
            while !stop.load(Ordering::Relaxed) {
                // (also ends with an error for a timeout or an ICMP "port unreachable")
                let Ok((n, from)) = socket.recv_from(&mut buf) else {
                    continue;
                };
                let now = local_time_ns();
                // Sync is sent to the event port, Follow_Up and Announce to the general port
                if let Some(msg) = PtpMessage::parse(&buf[..n])
                    && (msg.kind == SYNC) == is_event_port
                {
                    let mut table = lock(&table);
                    table.on_message(&msg, now);
                    let is_peer = || {
                        let mut peers = peers.lock().unwrap_or_else(PoisonError::into_inner);
                        peers.retain(|peers| peers.strong_count() > 0);
                        peers.iter().filter_map(Weak::upgrade).any(|peers| peers.contains(from.ip()))
                    };
                    if !is_event_port
                        && is_peer()
                        && let Some(priorities) = table.sleeper(msg.clock_id, now)
                    {
                        drop(table);
                        log::info!("AirPlay2: waking the PTP clock {:016x}", msg.clock_id);
                        wake(&socket, from, priorities);
                    }
                }
            }
        });
        match thread {
            Ok(thread) => self.threads.push(thread),
            Err(e) => log::warn!("AirPlay2: PTP listener failed: {e}"),
        }
    }

    /// The devices of another sender.
    pub fn new_peers(&self) -> Arc<TimingPeers> {
        let new = Arc::default();
        self.peers.lock().unwrap_or_else(PoisonError::into_inner).push(Arc::downgrade(&new));
        new
    }

    pub fn is_listening(&self) -> bool {
        !self.threads.is_empty()
    }

    pub fn offset(&self, clock_id: u64) -> Option<i64> {
        lock(&self.table).offset(clock_id, local_time_ns())
    }

    pub fn is_current(&self, clock_id: u64) -> bool {
        lock(&self.table).is_current(clock_id, local_time_ns())
    }

    /// Converts a network time of the given clock to local time.
    pub fn network_to_local(&self, clock_id: u64, network_ns: i64) -> Option<i64> {
        Some(network_ns - self.offset(clock_id)?)
    }
}

impl Drop for PtpClock {
    fn drop(&mut self) {
        // the receiving threads notice it within their timeout and close the sockets
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sync(clock_id: u64, origin_ns: i64) -> PtpMessage {
        PtpMessage { clock_id, origin_ns, ..Default::default() }
    }

    #[test]
    fn parses_messages() {
        let mut data = [0u8; 64];
        data[0] = 0x18; // Follow_Up
        data[1] = 0x02;
        data[6] = 0x02;
        data[8..16].copy_from_slice(&(-3i64 * 65536).to_be_bytes());
        data[20..28].copy_from_slice(&0x0102030405060708u64.to_be_bytes());
        data[30..32].copy_from_slice(&77u16.to_be_bytes());
        data[39] = 2;
        data[43] = 9;
        let msg = PtpMessage::parse(&data[..44]).unwrap();
        assert_eq!(msg.kind, FOLLOW_UP);
        assert!(msg.two_step);
        assert_eq!(msg.clock_id, 0x0102030405060708);
        assert_eq!(msg.sequence_id, 77);
        assert_eq!(msg.correction_ns, -3);
        assert_eq!(msg.origin_ns, 2_000_000_009);

        data[0] = 0x1b;
        data[53..61].copy_from_slice(&42u64.to_be_bytes());
        assert_eq!(PtpMessage::parse(&data).unwrap().grandmaster_id, 42);
        assert_eq!(PtpMessage::parse(&data[..60]), None);
        assert_eq!(PtpMessage::parse(&data[..33]), None);
        data[1] = 1;
        assert_eq!(PtpMessage::parse(&data), None);
    }

    #[test]
    fn rejects_overflowing_timestamps() {
        let mut data = [0u8; 44];
        data[1] = 0x02;
        data[34] = 0xff; // seconds >= 2^32
        assert!(PtpMessage::parse(&data).is_none());
        data[34] = 0;
        data[40] = 0xff; // nanoseconds >= 10^9
        assert!(PtpMessage::parse(&data).is_none());
        data[40] = 0;
        assert!(PtpMessage::parse(&data).is_some());
    }

    #[test]
    fn two_step_sync_uses_the_arrival_of_the_sync() {
        let mut table = ClockTable::default();
        let mut msg = PtpMessage { two_step: true, sequence_id: 5, ..sync(9, 0) };
        table.on_message(&msg, 1_000);
        assert_eq!(table.offset(9, 1_000), None);

        msg.kind = FOLLOW_UP;
        msg.origin_ns = 50_000;
        msg.correction_ns = 7;
        msg.sequence_id = 6; // of another Sync
        table.on_message(&msg, 2_000);
        assert_eq!(table.offset(9, 2_000), None);
        msg.sequence_id = 5;
        table.on_message(&msg, 3_000);
        assert_eq!(table.offset(9, 3_000), Some(50_007 - 1_000));
    }

    #[test]
    fn spoofed_clocks_do_not_grow_the_table() {
        let mut table = ClockTable::default();
        let local = 1_000_000_000_000;
        const CLOCKS: i64 = 1000;
        for id in 1..=CLOCKS {
            table.on_message(&sync(id as u64, id * 1000), local + id);
        }
        let expected = |id: i64| Some(id * 1000 - (local + id));
        let now = local + CLOCKS;
        assert_eq!(table.clocks.len(), MAX_CLOCKS);
        assert_eq!(table.offset(CLOCKS as u64 - 5, now), expected(CLOCKS - 5));
        // clock 1 is gone: the most recently updated clock is used instead
        assert_eq!(table.offset(1, now), expected(CLOCKS));

        // a Follow_Up doesn't create a clock
        let follow_up = PtpMessage { kind: FOLLOW_UP, ..sync(0x123456789, 5) };
        table.on_message(&follow_up, now + CLOCKS);
        assert_eq!(table.offset(0x123456789, now), expected(CLOCKS));
    }

    #[test]
    fn filters_network_delays() {
        const ID: u64 = 0xABCDEF0123456789;
        let mut table = ClockTable::default();
        let mut local = 1_000_000_000_000i64;
        let mut true_offset = 5_000_000_000i64;
        let send = |table: &mut ClockTable, local: &mut i64, offset: i64, delay: i64| {
            table.on_message(&sync(ID, *local + offset), *local + delay);
            *local += 125_000_000;
            table.offset(ID, *local).unwrap()
        };
        assert_eq!(send(&mut table, &mut local, true_offset, 0), true_offset);

        // delay spikes hardly move the estimate
        let mut offset = 0;
        for _ in 0..5 {
            offset = send(&mut table, &mut local, true_offset, 20_000_000);
        }
        assert!(offset < true_offset && offset >= true_offset - 200_000);

        // a sample without delay is taken at once
        assert_eq!(send(&mut table, &mut local, true_offset, 0), true_offset);

        // the sender's clock is slower by 10 ppm: followed closely
        for _ in 0..200 {
            true_offset -= 1_250;
            offset = send(&mut table, &mut local, true_offset, 0);
        }
        assert!((offset - true_offset).abs() < 50_000);

        // the sender's clock is set back by a second: taken over after a few samples
        true_offset -= 1_000_000_000;
        for _ in 0..STEP_SAMPLES - 1 {
            offset = send(&mut table, &mut local, true_offset, 0);
        }
        assert!(offset > true_offset + 900_000_000);
        assert_eq!(send(&mut table, &mut local, true_offset, 0), true_offset);
    }

    #[test]
    fn keeps_a_silent_clock() {
        let mut table = ClockTable::default();
        let now = 1_000_000_000_000i64;
        table.on_message(&sync(0x1111, 1_000_000_000), now - 60_000_000_000);
        table.on_message(&sync(0x2222, 9_000_000_000), now);
        // the anchors of clock 1 keep their timeline (no jump to clock 2)
        assert_eq!(table.offset(0x1111, now), Some(1_000_000_000 - (now - 60_000_000_000)));
        // without a clock id: the active clock
        assert_eq!(table.offset(0, now), Some(9_000_000_000 - now));
        // ... until it has been silent for too long
        assert_eq!(table.offset(0x1111, now + HOLD_NS), None);
    }

    fn announce(clock_id: u64, grandmaster_id: u64) -> PtpMessage {
        PtpMessage { kind: ANNOUNCE, clock_id, grandmaster_id, priorities: (248, 247), ..Default::default() }
    }

    /// The sender follows a HomePod, then another one takes over while something is playing.
    #[test]
    fn follows_the_grandmaster_and_keeps_the_timeline_before() {
        const PHONE: u64 = 1;
        const FIRST: u64 = 0xAA;
        const SECOND: u64 = 0xBB;
        let mut table = ClockTable::default();
        let mut local = 1_000_000_000_000i64;
        let mut run = |table: &mut ClockTable, offset: i64, samples: usize| {
            for _ in 0..samples {
                local += 125_000_000;
                table.on_message(&sync(PHONE, local + offset), local);
            }
            local
        };
        let now = run(&mut table, 5_000_000_000, 1);
        assert_eq!(table.offset(PHONE, now), Some(5_000_000_000));
        table.on_message(&announce(PHONE, FIRST), now);
        let now = run(&mut table, 7_000_000_000, 20);
        assert_eq!(table.offset(FIRST, now), Some(7_000_000_000));

        // the times of the new one come before its announcement: the anchors don't jump
        let now = run(&mut table, 90_000_000_000, 5);
        assert_eq!(table.offset(FIRST, now), Some(7_000_000_000));
        table.on_message(&announce(PHONE, SECOND), now);
        assert_eq!(table.offset(FIRST, now), Some(7_000_000_000));
        let now = run(&mut table, 90_000_000_000, 5);
        assert_eq!(table.offset(SECOND, now), Some(90_000_000_000));
        assert_eq!(table.offset(FIRST, now), Some(7_000_000_000));
        // later the timeline before follows the drift of the clock
        run(&mut table, 90_000_000_000, 20);
        let now = run(&mut table, 90_000_100_000, 5);
        assert_eq!(table.offset(FIRST, now), Some(7_000_100_000));

        // a real step of the same clock is taken over after a while
        run(&mut table, 95_000_000_000, STEP_SAMPLES as usize - 1);
        let now = run(&mut table, 95_000_000_000, 1);
        assert_eq!(table.offset(SECOND, now), Some(95_000_000_000));
    }

    #[test]
    fn finds_sleeping_clocks() {
        let mut table = ClockTable::default();
        let mut now = 1_000_000_000_000i64;
        for n in 1..=ANNOUNCEMENTS_OF_SLEEPER {
            assert_eq!(table.sleeper(5, now), None, "{n}");
            table.on_message(&announce(5, 5), now);
        }
        assert_eq!(table.sleeper(5, now), Some((248, 247)));
        assert_eq!(table.sleeper(5, now + 1), None);
        // awake
        table.on_message(&sync(5, 50_000), now);
        now += WAKE_INTERVAL_NS;
        assert_eq!(table.sleeper(5, now), None);
        let offset = table.offset(5, now);
        // its time stands still, the offset stays
        for _ in 0..STILL_SAMPLES_OF_SLEEPER {
            now += 125_000_000;
            table.on_message(&sync(5, 50_000), now);
        }
        assert_eq!(table.offset(5, now), offset);
        // (it has told its time already: it isn't disturbed)
        assert_eq!(table.sleeper(5, now), None);
        // and goes on
        table.on_message(&sync(5, 60_000), now);
        assert_eq!(table.offset(5, now), Some(60_000 - now));
        // one which follows another clock isn't ours to wake
        for _ in 0..5 {
            table.on_message(&announce(6, 5), now);
        }
        assert_eq!(table.sleeper(6, now), None);
    }

    #[test]
    fn takes_over_the_time_after_a_sleep() {
        let mut table = ClockTable::default();
        let mut now = 1_000_000_000_000i64;
        assert!(table.is_current(0, now) && !table.is_current(5, now));
        for _ in 0..20 {
            now += 125_000_000;
            table.on_message(&sync(5, now), now);
        }
        assert!(table.is_current(5, now) && !table.is_current(6, now));
        // silent for ten seconds, which it has lost
        now += 10_000_000_000;
        assert!(!table.is_current(5, now));
        assert_eq!(table.offset(5, now), Some(0));
        table.on_message(&sync(5, now - 9_999_000_000), now);
        assert!(table.is_current(5, now));
        assert_eq!(table.offset(5, now), Some(-9_999_000_000));
        // a message which is late after a Wi-Fi drop doesn't matter much
        now += 5_000_000_000;
        table.on_message(&sync(5, now - 10_050_000_000), now);
        assert!(table.offset(5, now).unwrap() > -10_001_000_000);
        // its time stands still
        table.on_message(&sync(5, now - 10_050_000_000), now);
        assert!(!table.is_current(5, now));
    }

    #[test]
    fn notices_a_short_sleep_soon() {
        const MS: i64 = 1_000_000;
        let started = |now: &mut i64| {
            let mut table = ClockTable::default();
            for _ in 0..20 {
                *now += 125 * MS;
                table.on_message(&sync(5, *now), *now);
            }
            table
        };
        let mut now = 1_000_000_000_000i64;
        let mut table = started(&mut now);
        // silent for 1.1 s, 1 s of which it has lost
        now += 975 * MS;
        for late in [0, MS, 2 * MS] {
            now += 125 * MS;
            table.on_message(&sync(5, now - 1000 * MS - late), now);
        }
        assert_eq!(table.offset(5, now), Some(-1000 * MS));

        // the Wi-Fi was away as long: what comes at once afterwards is late, more or less
        let mut table = started(&mut now);
        now += 1100 * MS;
        for late in (0..=8).rev() {
            table.on_message(&sync(5, now - late * 125 * MS), now + MS);
        }
        assert!(table.offset(5, now).unwrap() > -2 * MS);
    }

    #[test]
    fn wakes_only_the_peers_of_a_sender() {
        let port = || UdpSocket::bind("[::1]:0").unwrap().local_addr().unwrap().port();
        let general = port();
        let clock = PtpClock::listen_on(port(), general);
        let sleeper = UdpSocket::bind("[::1]:0").unwrap();
        sleeper.set_read_timeout(Some(Duration::from_millis(700))).unwrap();
        let mut buffer = [0; 100];
        let mut heard = |peers: Option<&TimingPeers>| {
            if let Some(peers) = peers {
                peers.set(["::1".parse().unwrap()]);
            }
            for n in 0..ANNOUNCEMENTS_OF_SLEEPER as u16 {
                sleeper.send_to(&announce_message(9, n, (100, 101)), ("::1", general)).unwrap();
            }
            std::iter::from_fn(|| {
                let n = sleeper.recv(&mut buffer).ok()?;
                PtpMessage::parse(&buffer[..n]).map(|msg| (msg.kind, msg.priorities))
            })
            .collect::<Vec<_>>()
        };
        assert!(heard(None).is_empty());
        let peers = clock.new_peers();
        assert_eq!(heard(Some(&peers)), [(ANNOUNCE, (99, 101)), (ANNOUNCE, (101, 101))]);
    }

    #[test]
    fn listens_on_the_network() {
        // free ports instead of 319/320, which another service may use
        let (a, b) = {
            let a = UdpSocket::bind("127.0.0.1:0").unwrap();
            let b = UdpSocket::bind("127.0.0.1:0").unwrap();
            (a.local_addr().unwrap().port(), b.local_addr().unwrap().port())
        };
        let clock = PtpClock::listen_on(a, b);
        assert!(clock.is_listening());

        let mut data = [0u8; 44];
        data[1] = 0x02;
        data[27] = 7; // clock id
        data[39] = 100; // seconds
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(&data, ("127.0.0.1", b)).unwrap(); // the wrong port
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(clock.offset(7), None);
        sender.send_to(&data, ("127.0.0.1", a)).unwrap();

        let offset = (0..100).find_map(|_| {
            std::thread::sleep(Duration::from_millis(20));
            clock.offset(7)
        });
        let offset = offset.expect("the Sync arrives");
        let expected = 100_000_000_000 - local_time_ns();
        assert!((offset - expected).abs() < 3_000_000_000);
        assert_eq!(clock.network_to_local(7, 100_000_000_000), Some(100_000_000_000 - offset));

        // the ports are free again afterwards
        drop(clock);
        assert!(PtpClock::listen_on(a, b).is_listening());
    }
}
