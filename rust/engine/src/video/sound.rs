//! The sound of a mirrored screen: RTP packets with AAC, each of them sent several times. They are decrypted,
//! the copies are left out, and a session of AirPlay 2 plays them, in step with the picture.
//!
//! The control packets are those of the old AirPlay (see UxPlay's lib/raop_rtp.c, GPL-3.0): the timestamp of a
//! sample and when it's due, in the NTP time of the sender.

use super::log::Reporter;
use super::ntp::SenderTime;
use crate::airplay2::decoder::AudioFormat;
use crate::airplay2::playback::rtp_to_local_ns;
use crate::airplay2::session::{Ap2Session, Packet, decrypt_packet};
use crate::clock::{NS_PER_SECOND, local_time_ns};
use crate::net::{BoundPort, UdpEndpoint};
use std::collections::VecDeque;
use std::io;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::*};
use std::sync::{Arc, Mutex, PoisonError};

const MS: i64 = 1_000_000;
/// From the arrival of a picture until it's seen.
const PICTURE_TIME: i64 = 30 * MS;
/// More than the sender wants (170 ms), less than anybody would wait.
const MAX_DELAY: i64 = 600 * MS;
/// A delay that is longer than needed by this much gets shorter.
const TOO_LONG: i64 = 60 * MS;
const WINDOW: i64 = 5 * NS_PER_SECOND;
/// Copies come within a few packets.
const KNOWN_PACKETS: usize = 256;
/// Encoded silence has 6 bytes or so, sound a few hundred.
const SILENT_SIZE: usize = 16;
const REPORT_INTERVAL: i64 = 60 * NS_PER_SECOND;

/// What the picture and the sound have in common.
#[derive(Default)]
pub struct Timeline {
    pub time: Arc<SenderTime>,
    /// How long after the sender's time for them the pictures arrive, on average. `i64::MIN`: not known.
    picture_ns: AtomicI64,
    /// How long after the sender's time for it the host has the sound (see `AudioHost::on_pcm`), which is
    /// before it's heard: the output takes its time. `i64::MIN`: there is none.
    sound_ns: AtomicI64,
    has_stream: AtomicBool,
}

impl Timeline {
    pub fn new(time: Arc<SenderTime>) -> Self {
        Self {
            time,
            picture_ns: AtomicI64::new(i64::MIN),
            sound_ns: AtomicI64::new(i64::MIN),
            has_stream: AtomicBool::new(false),
        }
    }

    /// `time`: that of the picture, in the header of its packet.
    pub fn picture_arrived(&self, time: u64) {
        let Some(due) = self.time.to_local(time) else { return };
        let late = local_time_ns() - due;
        let before = self.picture_ns.load(Relaxed);
        let now = if before == i64::MIN { late } else { before + (late - before) / 16 };
        self.picture_ns.store(now, Relaxed);
    }

    /// The time the host is told for the sound that belongs to a picture of this time.
    pub fn due(&self, time: u64) -> Option<i64> {
        let delay = Some(self.sound_ns.load(Relaxed)).filter(|ns| *ns != i64::MIN)?;
        Some(self.time.to_local(time)?.saturating_add(delay))
    }

    /// The sender has set up a stream for the sound.
    pub fn has_stream(&self) -> bool {
        self.has_stream.load(Relaxed)
    }

    pub fn picture_ns(&self) -> Option<i64> {
        Some(self.picture_ns.load(Relaxed)).filter(|ns| *ns != i64::MIN)
    }
}

/// The timestamp of a sample, and the sender's time when it's due.
pub fn parse_sync(data: &[u8]) -> Option<(u32, u64)> {
    let data = data.first_chunk::<20>()?;
    if data[1] & 0x7F != 0x54 {
        return None;
    }
    let time = u64::from_be_bytes(std::array::from_fn(|i| data[8 + i]));
    Some((u32::from_be_bytes([data[4], data[5], data[6], data[7]]), time))
}

/// Which local time belongs to a timestamp, before any delay.
#[derive(Default)]
struct Schedule {
    /// from the sender
    sync: Option<(u32, u64)>,
    /// without it: the packet which came the earliest
    earliest: Option<(u32, i64)>,
}

impl Schedule {
    fn anchor(&self, time: &SenderTime) -> Option<(u32, i64)> {
        self.sync.and_then(|(rtp, at)| Some((rtp, time.to_local(at)?))).or(self.earliest)
    }

    fn on_packet(&mut self, rtp: u32, arrived: i64, rate: u32) {
        let is_earlier =
            self.earliest.is_none_or(|(known, at)| arrived < rtp_to_local_ns(at, known, rtp, rate));
        if is_earlier {
            self.earliest = Some((rtp, arrived));
        }
    }
}

/// How long after its time a sound is played: as short as the arrival of the packets and the output allow, but
/// not before the picture.
#[derive(Default)]
struct Delay {
    current: Option<i64>,
    window_start: i64,
    window_peak: Option<i64>,
}

impl Delay {
    /// `late`: how long after its time the packet came; `lead`: what the output needs; `picture`: when the
    /// picture is seen. True: there is a new delay.
    fn on_packet(&mut self, now: i64, late: i64, lead: i64, picture: Option<i64>) -> bool {
        let needed = |late: i64| (late + lead).max(picture.unwrap_or(i64::MIN)).min(MAX_DELAY);
        let wanted = needed(late);
        let peak = self.window_peak.map_or(wanted, |peak| peak.max(wanted));
        self.window_peak = Some(peak);
        let Some(current) = self.current else {
            (self.current, self.window_start) = (Some(wanted + 10 * MS), now);
            return true;
        };
        if wanted > current {
            self.current = Some(wanted + 10 * MS);
            return true;
        }
        if now - self.window_start < WINDOW {
            return false;
        }
        (self.window_start, self.window_peak) = (now, None);
        let is_too_long = current - peak > TOO_LONG;
        if is_too_long {
            self.current = Some(peak + 10 * MS);
        }
        is_too_long
    }
}

#[derive(Default)]
struct Counts {
    packets: u64,
    copies: u64,
    failed: u64,
    good: u64,
    silent: u64,
    smallest: usize,
    largest: usize,
}

struct Feed {
    keys: Vec<(&'static str, [u8; 32])>,
    is_settled: bool,
    known: VecDeque<u16>,
    schedule: Arc<Mutex<Schedule>>,
    timeline: Arc<Timeline>,
    delay: Delay,
    /// None: it can't be played, only counted
    session: Option<Arc<Ap2Session>>,
    rate: u32,
    counts: Counts,
    has_sound: bool,
    next_report: i64,
    reporter: Reporter,
}

impl Feed {
    fn is_copy(&mut self, sequence: u16) -> bool {
        if self.known.contains(&sequence) {
            return true;
        }
        if self.known.len() >= KNOWN_PACKETS {
            self.known.pop_front();
        }
        self.known.push_back(sequence);
        false
    }

    fn decrypt(&mut self, data: &[u8]) -> Option<Packet> {
        let opened = |(i, (_, key)): (usize, &(_, [u8; 32]))| Some((i, decrypt_packet(data, key)?));
        let (right, packet) = self.keys.iter().enumerate().find_map(opened)?;
        if !std::mem::replace(&mut self.is_settled, true) {
            self.keys.swap(0, right);
            self.keys.truncate(1);
            self.reporter.say(format!("SOUND: DECRYPTED with {}", self.keys[0].0));
        }
        Some(packet)
    }

    fn packet(&mut self, data: &[u8], now: i64) {
        // (the byte which wakes the thread at the end isn't one)
        let Some(&[_, _, a, b]) = data.first_chunk::<4>() else { return };
        self.counts.packets += 1;
        if self.is_copy(u16::from_be_bytes([a, b])) {
            self.counts.copies += 1;
            return;
        }
        let Some(packet) = self.decrypt(data) else {
            self.counts.failed += 1;
            if self.counts.failed == 1 {
                let tried = self.keys.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
                self.reporter.say(format!("SOUND: a packet of {} bytes fits no key ({tried})", data.len()));
            }
            return;
        };
        let size = packet.payload.len();
        let counts = &mut self.counts;
        counts.smallest = if counts.good == 0 { size } else { counts.smallest.min(size) };
        counts.largest = counts.largest.max(size);
        counts.good += 1;
        counts.silent += u64::from(size <= SILENT_SIZE);
        if size > SILENT_SIZE && !std::mem::replace(&mut self.has_sound, true) {
            self.reporter.say(format!("SOUND: the first packet that isn't silence, {size} bytes"));
        }
        self.play(packet, now);
        if now >= self.next_report {
            self.next_report = now + REPORT_INTERVAL;
            self.reporter.say(format!("SOUND so far: {}", self.text()));
        }
    }

    fn play(&mut self, packet: Packet, now: i64) {
        let Some(session) = &self.session else { return };
        let anchor = {
            let mut schedule = self.schedule.lock().unwrap_or_else(PoisonError::into_inner);
            schedule.on_packet(packet.timestamp, now, self.rate);
            schedule.anchor(&self.timeline.time)
        };
        if let Some((rtp, at)) = anchor {
            let late = now - rtp_to_local_ns(at, rtp, packet.timestamp, self.rate);
            let picture = self.timeline.picture_ns().map(|late| late + PICTURE_TIME);
            let is_new = self.delay.on_packet(now, late, session.lead_ns(), picture);
            // (the clocks drift: now and then it's told again)
            if let Some(delay) = self.delay.current.filter(|_| is_new || self.counts.good.is_multiple_of(50))
            {
                session.anchor_at(rtp, at.saturating_add(delay));
            }
            let has_sync = self.timeline.time.is_known();
            if let Some(delay) = self.delay.current.filter(|_| has_sync) {
                self.timeline.sound_ns.store(delay - session.latency_ns(), Relaxed);
            }
        }
        session.feed(packet);
    }

    fn text(&self) -> String {
        let Counts { packets, copies, failed, good, silent, smallest, largest } = self.counts;
        let mut text = format!(
            "{packets} packets, {copies} of them copies, {failed} not decrypted, {good} played ({smallest} to {largest} bytes, {silent} silent)"
        );
        let has_sync = self.schedule.lock().unwrap_or_else(PoisonError::into_inner).sync.is_some();
        if let Some(delay) = self.delay.current {
            let from =
                if has_sync && self.timeline.time.is_known() { "the phone's time" } else { "its arrival" };
            text += &format!("; heard {:.0} ms after {from}", delay as f64 / 1e6);
            if let Some(picture) = self.timeline.picture_ns().filter(|_| has_sync) {
                text += &format!(", the pictures arrive {:.0} ms after it", picture as f64 / 1e6);
            }
        }
        text
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.timeline.has_stream.store(false, Relaxed);
        self.timeline.sound_ns.store(i64::MIN, Relaxed);
        self.reporter.tell(format!("SOUND: the stream is over. In all: {}", self.text()));
    }
}

/// The two ports of the stream.
pub struct ScreenSound {
    data: UdpEndpoint,
    control: UdpEndpoint,
}

impl ScreenSound {
    /// `keys`: those to try, with names for the log. `session`: made by [`Ap2Session::fed`].
    pub fn open(
        client: IpAddr,
        keys: Vec<(&'static str, [u8; 32])>,
        format: Option<AudioFormat>,
        session: Option<Arc<Ap2Session>>,
        timeline: Arc<Timeline>,
        reporter: Reporter,
    ) -> io::Result<Self> {
        let schedule = Arc::new(Mutex::new(Schedule::default()));
        timeline.has_stream.store(true, Relaxed);
        let control = BoundPort::new(client)?.receive("video test sound control", {
            let (schedule, reporter) = (schedule.clone(), reporter.clone());
            let mut others = 0;
            move |data| {
                if let Some(sync) = parse_sync(data) {
                    let mut schedule = schedule.lock().unwrap_or_else(PoisonError::into_inner);
                    if schedule.sync.replace(sync).is_none() {
                        reporter.say("SOUND: the sender tells the time of the sound");
                    }
                } else if data.len() >= 4 && others < 3 {
                    others += 1;
                    let kind = data[1] & 0x7F;
                    reporter
                        .say(format!("SOUND: a control packet of the kind {kind:#x}, {} bytes", data.len()));
                }
            }
        })?;
        let mut feed = Feed {
            keys,
            is_settled: false,
            known: VecDeque::new(),
            schedule,
            timeline,
            delay: Delay::default(),
            session,
            rate: format.map_or(44100, |format| format.sample_rate),
            counts: Counts::default(),
            has_sound: false,
            next_report: local_time_ns() + 10 * NS_PER_SECOND,
            reporter,
        };
        let data = BoundPort::new(client)?
            .receive("video test sound", move |data| feed.packet(data, local_time_ns()))?;
        Ok(Self { data, control })
    }

    pub fn data_port(&self) -> u16 {
        self.data.port()
    }

    pub fn control_port(&self) -> u16 {
        self.control.port()
    }
}

#[cfg(test)]
mod tests {
    use super::super::log::TestLog;
    use super::super::log::tests::Written;
    use super::*;
    use crate::airplay2::crypto::chacha_encrypt;
    use crate::test_fuzz::fuzz;

    fn packet(key: &[u8; 32], sequence: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut data = vec![0x80, 0x60];
        data.extend(sequence.to_be_bytes());
        data.extend(timestamp.to_be_bytes());
        data.extend([1, 2, 3, 4]);
        let mut nonce = [0; 12];
        nonce[4..6].copy_from_slice(&sequence.to_be_bytes());
        let mut sealed = payload.to_vec();
        let tag = chacha_encrypt(key, &nonce, &data[4..12], &mut sealed);
        data.extend(sealed);
        data.extend(tag);
        data.extend(&nonce[4..]);
        data
    }

    fn feed(written: &Written) -> Feed {
        Feed {
            keys: vec![("one", [1; 32]), ("two", [2; 32]), ("three", [3; 32])],
            is_settled: false,
            known: VecDeque::new(),
            schedule: Arc::default(),
            timeline: Arc::new(Timeline::new(Arc::default())),
            delay: Delay::default(),
            session: None,
            rate: 44100,
            counts: Counts::default(),
            has_sound: false,
            next_report: i64::MAX,
            reporter: Reporter::new(TestLog::new(Box::new(written.clone())), "test", 1),
        }
    }

    #[test]
    fn finds_the_key_and_leaves_copies_out() {
        let written = Written::default();
        let mut feed = feed(&written);
        for sequence in 65530..65600u32 {
            let size = if sequence < 65540 { 6 } else { 300 };
            let data = packet(&[2; 32], sequence as u16, sequence * 1024, &vec![7; size]);
            for _ in 0..3 {
                feed.packet(&data, 0);
            }
        }
        let Counts { packets, copies, failed, good, silent, smallest, largest } = feed.counts;
        assert_eq!((packets, copies, failed, good), (210, 140, 0, 70));
        assert_eq!((silent, smallest, largest), (10, 6, 300));
        drop(feed);
        let log = written.text();
        assert!(log.contains("DECRYPTED with two") && log.contains("isn't silence, 300 bytes"), "{log}");
        let mut feed = self::feed(&written);
        feed.packet(&packet(&[9; 32], 1, 1, &[1; 6]), 0);
        assert!(written.text().contains("42 bytes fits no key (one, two, three)"));
    }

    #[test]
    fn the_delay_follows_what_is_needed() {
        let mut delay = Delay::default();
        // the packets come 160 ms before their time, the output needs 90
        assert!(delay.on_packet(0, -160 * MS, 90 * MS, None));
        assert_eq!(delay.current, Some(-60 * MS));
        assert!(!delay.on_packet(1, -155 * MS, 90 * MS, None));
        // not before the picture
        assert!(delay.on_packet(2, -160 * MS, 90 * MS, Some(20 * MS)));
        assert_eq!(delay.current, Some(30 * MS));
        // one very late packet: for a while only
        assert!(delay.on_packet(3, 200 * MS, 90 * MS, None));
        assert_eq!(delay.current, Some(300 * MS));
        assert!(!delay.on_packet(4 * NS_PER_SECOND, -160 * MS, 90 * MS, None));
        assert!(!delay.on_packet(6 * NS_PER_SECOND, -160 * MS, 90 * MS, None));
        assert!(!delay.on_packet(7 * NS_PER_SECOND, -160 * MS, 90 * MS, None));
        assert!(delay.on_packet(12 * NS_PER_SECOND, -160 * MS, 90 * MS, None));
        assert_eq!(delay.current, Some(-60 * MS));
        assert!(delay.on_packet(13 * NS_PER_SECOND, i64::MAX / 4, 90 * MS, None));
        assert!(delay.current.unwrap() <= MAX_DELAY + 10 * MS);
    }

    #[test]
    fn without_the_senders_time_the_earliest_packet_counts() {
        let (mut schedule, time) = (Schedule::default(), SenderTime::default());
        assert_eq!(schedule.anchor(&time), None);
        schedule.on_packet(44100, 5 * NS_PER_SECOND, 44100);
        schedule.on_packet(2 * 44100, 6 * NS_PER_SECOND + 5, 44100);
        assert_eq!(schedule.anchor(&time), Some((44100, 5 * NS_PER_SECOND)));
        schedule.on_packet(3 * 44100, 7 * NS_PER_SECOND - 5, 44100);
        assert_eq!(schedule.anchor(&time), Some((3 * 44100, 7 * NS_PER_SECOND - 5)));
    }

    #[test]
    fn damaged_packets() {
        let mut sync = vec![0x90, 0xD4, 0, 4];
        sync.extend(77u32.to_be_bytes());
        sync.extend((5u64 << 32).to_be_bytes());
        sync.extend(99u32.to_be_bytes());
        assert_eq!(parse_sync(&sync), Some((77, 5 << 32)));
        let written = Written::default();
        fuzz(1500, |random| {
            let mut feed = feed(&written);
            for _ in 0..random.below(6) {
                let good = packet(&[2; 32], random.next() as u16, random.next() as u32, &random.bytes(40));
                feed.packet(&random.damaged(&good), random.next() as i64 >> 8);
                parse_sync(&random.damaged(&sync));
            }
            assert!(feed.known.len() <= KNOWN_PACKETS);
        });
    }
}
