//! A small passive PTP (IEEE 1588v2) follower: it listens for the Sync and Follow_Up messages of
//! the sender's clock on the UDP ports 319 and 320 and estimates the offset between the network
//! clock and the local one.
//!
//! Without delay requests the estimate is the offset minus the smallest one-way delay of the
//! network (some 100 us on Wi-Fi). Delays only make a sample smaller, so the estimate follows
//! larger samples at once and smaller ones slowly (at most [`MAX_SLEW_PPM`], which covers the
//! drift of any real clock): a Wi-Fi delay spike of several ms moves it by a few us only.

use crate::clock::local_time_ns;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

/// The estimate decreases by at most this rate.
pub const MAX_SLEW_PPM: i64 = 200;
/// A clock which steps back by more than this (all samples below for a while) is taken over at once.
pub const STEP_THRESHOLD_NS: i64 = 5_000_000;
pub const STEP_SAMPLES: u32 = 16;
/// A known clock which went silent keeps its last offset this long, rather than switching to
/// another clock with a different timeline.
pub const HOLD_NS: i64 = 600_000_000_000;

const STALE_CLOCK_NS: i64 = 30_000_000_000;
/// Anyone on the network can send PTP messages with arbitrary clock identities.
const MAX_CLOCKS: usize = 16;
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
        }
        Some(msg)
    }
}

#[derive(Default)]
struct ClockState {
    sync_seq: u16,
    sync_local_ns: i64,
    sync_pending: bool,
    offset_ns: Option<i64>,
    last_update_ns: i64,
    /// consecutive samples more than [`STEP_THRESHOLD_NS`] below, and the largest of them
    samples_far_below: u32,
    far_below_max_ns: i64,
}

impl ClockState {
    fn apply(&mut self, network_ns: i64, local_ns: i64) {
        let sample = network_ns - local_ns;
        let fresh = local_ns - self.last_update_ns <= STALE_CLOCK_NS;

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
                    self.far_below_max_ns =
                        if self.samples_far_below == 0 { sample } else { self.far_below_max_ns.max(sample) };
                    self.samples_far_below += 1;

                    if self.samples_far_below >= STEP_SAMPLES {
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
}

impl ClockTable {
    pub fn on_message(&mut self, msg: &PtpMessage, received_ns: i64) {
        // only a Sync creates a clock
        match msg.kind {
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
        let network_ns = msg.origin_ns.saturating_add(msg.correction_ns);

        if msg.kind == SYNC {
            if msg.two_step {
                state.sync_seq = msg.sequence_id;
                state.sync_local_ns = received_ns;
                state.sync_pending = true;
            } else {
                state.apply(network_ns, received_ns);
            }
        } else if state.sync_pending && state.sync_seq == msg.sequence_id {
            state.sync_pending = false;
            let sync_ns = state.sync_local_ns;
            state.apply(network_ns, sync_ns);
        }
    }

    /// Network time minus local time of the given clock (0 = any recent clock).
    pub fn offset(&self, clock_id: u64, now_ns: i64) -> Option<i64> {
        // a clock which went silent (e.g. during a Wi-Fi drop) keeps its last offset for a while:
        // another clock has a different timeline, switching to it would jump
        if clock_id != 0
            && let Some(clock) = self.clocks.get(&clock_id)
            && let Some(offset) = clock.offset_ns
            && now_ns - clock.last_update_ns < HOLD_NS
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
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

fn lock(table: &Mutex<ClockTable>) -> MutexGuard<'_, ClockTable> {
    table.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PtpClock {
    pub fn listen() -> Self {
        Self::listen_on(319, 320)
    }

    pub fn listen_on(event_port: u16, general_port: u16) -> Self {
        let mut clock = Self { table: Arc::default(), stop: Arc::default(), threads: Vec::new() };
        let bind = |port| -> std::io::Result<UdpSocket> {
            let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port))?;
            socket.set_read_timeout(Some(Duration::from_millis(500)))?;
            Ok(socket)
        };
        match (bind(event_port), bind(general_port)) {
            (Ok(event), Ok(general)) => {
                clock.spawn(event, true);
                clock.spawn(general, false);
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
        let stop = Arc::clone(&self.stop);

        let thread = std::thread::Builder::new().name("ptp".into()).spawn(move || {
            let mut buf = [0u8; 512];
            while !stop.load(Ordering::Relaxed) {
                // (also ends with an error for a timeout or an ICMP "port unreachable")
                let Ok((n, _)) = socket.recv_from(&mut buf) else {
                    continue;
                };
                let now = local_time_ns();
                // Sync is sent to the event port, Follow_Up and Announce to the general port
                if let Some(msg) = PtpMessage::parse(&buf[..n])
                    && (msg.kind == SYNC) == is_event_port
                {
                    lock(&table).on_message(&msg, now);
                }
            }
        });
        match thread {
            Ok(thread) => self.threads.push(thread),
            Err(e) => log::warn!("AirPlay2: PTP listener failed: {e}"),
        }
    }

    pub fn is_listening(&self) -> bool {
        !self.threads.is_empty()
    }

    pub fn offset(&self, clock_id: u64) -> Option<i64> {
        lock(&self.table).offset(clock_id, local_time_ns())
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
