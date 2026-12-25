//! The sound of a mirrored screen: RTP packets with AAC, each of them sent several times. They are decrypted,
//! the copies are left out, and a session of AirPlay 2 plays them, in step with the picture.
//!
//! The control packets are those of the old AirPlay (see UxPlay's lib/raop_rtp.c, GPL-3.0): the timestamp of a
//! sample and when it's due, in the NTP time of the sender.

use super::log::Reporter;
use super::ntp::SenderTime;
use crate::airplay2::decoder::AudioFormat;
use crate::airplay2::playback::{rtp_diff, rtp_to_local_ns};
use crate::airplay2::session::{ANCHOR_TOLERANCE_NS, Ap2Session, Packet, decrypt_packet};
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
/// A time signal of the sender fits the ones before if it's off by less: its clock drifts by 0.1 ms in a second.
const FITS: i64 = 10 * MS;
/// So many in a row that don't fit, but fit each other: the sender means it. (There is one every second.)
const AGREEING: usize = 3;
/// So many that fit nothing: the one in the middle is closer to the truth than what was before.
const MAX_MISFITS: usize = 7;
/// No packet comes so long before or after its time: the timestamps have begun again somewhere else.
const FAR_OFF: i64 = 2 * NS_PER_SECOND;
/// The first restarts of the sound are in the log, then now and then how many there were.
const TOLD_RESTARTS: u64 = 5;
const RESTARTS_INTERVAL: i64 = 600 * NS_PER_SECOND;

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

/// Why the schedule isn't the same any more.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    /// the sender tells its time now, until then the arrival of the packets counted
    FirstSignal,
    Jump,
    NewStream,
}

impl Change {
    fn text(self) -> &'static str {
        match self {
            Self::FirstSignal => "the phone tells its time now",
            Self::Jump => "the phone's time for the sound has changed",
            Self::NewStream => "the phone has begun a new stream",
        }
    }
}

/// Which local time belongs to a timestamp, before any delay.
///
/// The sender tells it again every second. A single signal that doesn't fit the others isn't followed (it was
/// stamped too late, say): each change is a gap in the sound.
#[derive(Default)]
struct Schedule {
    /// a signal from before the sender's clock was known
    unplaced: Option<(u32, u64)>,
    /// the last signal which fitted
    sync: Option<(u32, i64)>,
    /// those since then which didn't
    misfits: Vec<(u32, i64)>,
    /// how many of them were wrong, as the next one fitted again
    ignored: u64,
    /// without signals: the packet which came the earliest
    earliest: Option<(u32, i64)>,
    last_packet: Option<(u32, i64)>,
    /// with how much later the same sound is due by it
    change: Option<(Change, i64)>,
}

/// How much later than on this line a timestamp is.
fn off_by(line: (u32, i64), (rtp, at): (u32, i64), rate: u32) -> i64 {
    at.saturating_sub(rtp_to_local_ns(line.1, line.0, rtp, rate))
}

impl Schedule {
    fn anchor(&self) -> Option<(u32, i64)> {
        self.sync.or(self.earliest)
    }

    fn follow(&mut self, signal: (u32, i64), change: Change, rate: u32) {
        let moved = match self.anchor() {
            Some(line) if change != Change::NewStream => off_by(line, signal, rate),
            _ => 0,
        };
        let before = self.change.map_or(0, |(_, moved)| moved);
        self.misfits.clear();
        (self.sync, self.change) = (Some(signal), Some((change, moved.saturating_add(before))));
    }

    /// Whether the packets have left the line, and are where the signal says.
    fn is_new_stream(&self, line: (u32, i64), signal: (u32, i64), rate: u32) -> bool {
        let is_far = |line| {
            self.last_packet.is_some_and(|packet| off_by(line, packet, rate).unsigned_abs() > FAR_OFF as u64)
        };
        is_far(line) && !is_far(signal)
    }

    fn on_signal(&mut self, (rtp, time): (u32, u64), clock: &SenderTime, rate: u32) {
        let Some(at) = clock.to_local(time) else {
            if !clock.is_known() {
                self.unplaced = Some((rtp, time));
            }
            return;
        };
        self.unplaced = None;
        let signal = (rtp, at);
        let Some(line) = self.sync else {
            return self.follow(signal, Change::FirstSignal, rate);
        };
        let fits = |a, b| off_by(a, b, rate).unsigned_abs() <= FITS as u64;
        if fits(line, signal) {
            self.ignored += self.misfits.len() as u64;
            self.misfits.clear();
            self.sync = Some(signal);
            return;
        }
        if self.is_new_stream(line, signal, rate) {
            return self.follow(signal, Change::NewStream, rate);
        }
        self.misfits.push(signal);
        let last = &self.misfits[self.misfits.len().saturating_sub(AGREEING)..];
        if last.len() == AGREEING && last.iter().all(|other| fits(*other, signal)) {
            self.follow(signal, Change::Jump, rate);
        } else if self.misfits.len() >= MAX_MISFITS {
            self.misfits.sort_by_key(|misfit| off_by(line, *misfit, rate));
            self.follow(self.misfits[MAX_MISFITS / 2], Change::Jump, rate);
        }
    }

    fn on_packet(&mut self, rtp: u32, arrived: i64, clock: &SenderTime, rate: u32) {
        if clock.is_known()
            && let Some(signal) = self.unplaced.take()
        {
            self.on_signal(signal, clock, rate);
        }
        let before = self.last_packet.replace((rtp, arrived));
        let far = FAR_OFF / NS_PER_SECOND * i64::from(rate);
        let has_jumped = before.is_some_and(|(before, _)| i64::from(rtp_diff(rtp, before)).abs() > far);
        // (what has jumped back would be later than the earliest one for good)
        if has_jumped || self.earliest.is_none_or(|earliest| off_by(earliest, (rtp, arrived), rate) < 0) {
            self.earliest = Some((rtp, arrived));
        }
        // the signal for a new stream may come before its first packet
        if let Some((line, signal)) = self.sync.zip(self.misfits.last().copied())
            && self.is_new_stream(line, signal, rate)
        {
            self.follow(signal, Change::NewStream, rate);
        }
    }
}

/// The restarts of the sound, for the log.
#[derive(Default)]
struct Restarts {
    /// the last anchor the session was told
    told: Option<(u32, i64)>,
    count: u64,
    next_line: i64,
}

impl Restarts {
    /// The session is told this anchor now. Some: a line for the log.
    fn on_anchor(&mut self, anchor: (u32, i64), reason: &str, now: i64, rate: u32) -> Option<String> {
        let moved = off_by(self.told.replace(anchor)?, anchor, rate);
        if moved.unsigned_abs() <= ANCHOR_TOLERANCE_NS as u64 {
            return None;
        }
        self.count += 1;
        if self.count > TOLD_RESTARTS && now < self.next_line {
            return None;
        }
        self.next_line = now.saturating_add(RESTARTS_INTERVAL);
        Some(format!(
            "SOUND: it begins again, {:.0} ms {}: {reason} (number {})",
            moved.unsigned_abs() as f64 / 1e6,
            if moved > 0 { "later" } else { "earlier" },
            self.count
        ))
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
    /// The times it's added to are now later by this much, for the same sound.
    fn on_other_times(&mut self, later: i64) {
        self.current = self.current.map(|delay| delay.saturating_sub(later));
        self.window_peak = None;
    }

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
    restarts: Restarts,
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
        if let Some(session) = self.session.clone() {
            if let Some((rtp, due)) = self.due(packet.timestamp, now, session.lead_ns()) {
                session.anchor_at(rtp, due);
            }
            let has_sync = self.timeline.time.is_known();
            if let Some(delay) = self.delay.current.filter(|_| has_sync) {
                self.timeline.sound_ns.store(delay - session.latency_ns(), Relaxed);
            }
            session.feed(packet);
        }
    }

    /// What the session has to be told, if there is something: a timestamp and when it's to be heard.
    fn due(&mut self, timestamp: u32, now: i64, lead: i64) -> Option<(u32, i64)> {
        let ((rtp, at), change) = {
            let mut schedule = self.schedule.lock().unwrap_or_else(PoisonError::into_inner);
            schedule.on_packet(timestamp, now, &self.timeline.time, self.rate);
            let change = schedule.change.take();
            (schedule.anchor()?, change)
        };
        // What is heard goes on as it was: whether it has to be earlier or later for the packets or the picture,
        // the delay finds out by itself.
        let change = change.map(|(change, moved)| {
            self.delay.on_other_times(moved);
            if change != Change::FirstSignal {
                self.reporter.say(format!("SOUND: {}, by {:.0} ms", change.text(), moved as f64 / 1e6));
            }
            change
        });
        let late = now.saturating_sub(rtp_to_local_ns(at, rtp, timestamp, self.rate));
        let picture = self.timeline.picture_ns().map(|late| late + PICTURE_TIME);
        let before = self.delay.current;
        let is_new = self.delay.on_packet(now, late, lead, picture);
        let delay = self.delay.current?;
        // (the clocks drift: now and then it's told again)
        if !is_new && change.is_none() && !self.counts.good.is_multiple_of(50) {
            return None;
        }
        let anchor = (rtp, at.saturating_add(delay));
        let reason = match change {
            Some(change) => change.text(),
            None if before.is_some_and(|before| delay > before) => {
                "the packets come too late for the delay so far"
            }
            None if is_new => "so much delay isn't needed any more",
            None => "the clocks of the phone and the PC have moved",
        };
        if let Some(line) = self.restarts.on_anchor(anchor, reason, now, self.rate) {
            self.reporter.tell(line);
        }
        Some(anchor)
    }

    fn text(&self) -> String {
        let Counts { packets, copies, failed, good, silent, smallest, largest } = self.counts;
        let mut text = format!(
            "{packets} packets, {copies} of them copies, {failed} not decrypted, {good} played ({smallest} to {largest} bytes, {silent} silent)"
        );
        let (has_sync, ignored) = {
            let schedule = self.schedule.lock().unwrap_or_else(PoisonError::into_inner);
            (schedule.sync.is_some(), schedule.ignored)
        };
        if let Some(delay) = self.delay.current {
            let from =
                if has_sync && self.timeline.time.is_known() { "the phone's time" } else { "its arrival" };
            text += &format!("; heard {:.0} ms after {from}", delay as f64 / 1e6);
            if let Some(picture) = self.timeline.picture_ns().filter(|_| has_sync) {
                text += &format!(", the pictures arrive {:.0} ms after it", picture as f64 / 1e6);
            }
        }
        if self.restarts.count > 0 || ignored > 0 {
            text += &format!("; begun again {} times, {ignored} time signals ignored", self.restarts.count);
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
        let rate = format.map_or(44100, |format| format.sample_rate);
        timeline.has_stream.store(true, Relaxed);
        let control = BoundPort::new(client)?.receive("video test sound control", {
            let (schedule, reporter) = (schedule.clone(), reporter.clone());
            let clock = timeline.time.clone();
            let (mut others, mut is_first) = (0, true);
            move |data| {
                if let Some(sync) = parse_sync(data) {
                    schedule.lock().unwrap_or_else(PoisonError::into_inner).on_signal(sync, &clock, rate);
                    if std::mem::replace(&mut is_first, false) {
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
            restarts: Restarts::default(),
            session,
            rate,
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
            restarts: Restarts::default(),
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

    const RATE: u32 = 44100;
    /// Where the timestamps of the made-up streams begin: they pass 0 on the way.
    const BEGIN: u32 = u32::MAX - 100 * RATE;

    /// A stream whose timestamp BEGIN is due at `start`: what comes in a second, first the signal, which is off
    /// by `error`, then a packet 170 ms before its time.
    struct Stream {
        schedule: Schedule,
        clock: SenderTime,
        start: i64,
        begin: u32,
    }

    impl Stream {
        fn new() -> Self {
            let (schedule, clock) = (Schedule::default(), SenderTime::of_this_pc());
            Self { schedule, clock, start: local_time_ns(), begin: BEGIN }
        }

        fn signal(&mut self, second: u32, error: i64) {
            let at = self.start + i64::from(second) * NS_PER_SECOND + error;
            let signal = (self.begin.wrapping_add(second * RATE), SenderTime::name_of(at));
            self.schedule.on_signal(signal, &self.clock, RATE);
        }

        fn packet(&mut self, second: u32) {
            let arrived = self.start + i64::from(second) * NS_PER_SECOND - 170 * MS;
            self.schedule.on_packet(self.begin.wrapping_add(second * RATE), arrived, &self.clock, RATE);
        }

        fn change(&self) -> Option<Change> {
            self.schedule.change.map(|(change, _)| change)
        }

        /// How far the schedule is from the truth, in ms.
        fn off(&self) -> i64 {
            let (rtp, at) = self.schedule.anchor().unwrap();
            let truth = rtp_to_local_ns(self.start, self.begin, rtp, RATE);
            ((at - truth) as f64 / 1e6).round() as i64
        }

        /// Seconds with these errors (ms), one after the other: how far the schedule is off after each.
        fn run(&mut self, from: u32, errors: &[i64]) -> Vec<i64> {
            let mut seconds = from..;
            let mut each = |error: &i64| {
                let second = seconds.next().unwrap();
                self.signal(second, error * MS);
                self.packet(second);
                self.off()
            };
            errors.iter().map(&mut each).collect()
        }
    }

    #[test]
    fn a_wrong_signal_isnt_followed() {
        for wrong in [-3000, -40, 11, 40, 700, 100_000] {
            let mut stream = Stream::new();
            assert_eq!(stream.run(0, &[0, 0, 0, wrong, 0, 0, wrong, wrong, 0]), [0; 9], "{wrong}");
            assert_eq!(stream.schedule.ignored, 3);
            assert_eq!(stream.change(), Some(Change::FirstSignal));
        }
        // each of them wrong in another way
        let mut stream = Stream::new();
        assert_eq!(stream.run(0, &[0, 50, 90, 20, 70, 0]), [0; 6]);
    }

    /// The signals of a simulated phone on a busy PC, which were stamped too late (25 December 2026): second and
    /// ms. Each of them was a gap in the sound, and the return to the right time another one.
    #[test]
    fn a_recorded_series() {
        const LATE: [(u32, i64); 17] = [
            (46, 28),
            (54, 75),
            (58, 52),
            (98, 22),
            (117, 24),
            (189, 27),
            (199, 28),
            (211, 22),
            (220, 56),
            (222, 21),
            (234, 73),
            (238, 29),
            (239, 29),
            (266, 33),
            (271, 106),
            (283, 43),
            (317, 23),
        ];
        let error = |second| LATE.iter().find(|(late, _)| *late == second).map_or(0, |(_, ms)| *ms);
        let errors: Vec<i64> = (0..330).map(error).collect();
        let mut stream = Stream::new();
        assert!(stream.run(0, &errors).iter().all(|off| *off == 0));
        assert_eq!(stream.schedule.ignored, LATE.len() as u64);
    }

    #[test]
    fn a_drift_is_followed() {
        let mut stream = Stream::new();
        // 2 ms in a second, far more than any clock does, and a signal which jitters
        let errors: Vec<i64> = (0..300).map(|second| 2 * second + second % 3).collect();
        assert_eq!(stream.run(0, &errors), errors);
        assert_eq!(stream.schedule.ignored, 0);
        // also after a minute without any
        let mut stream = Stream::new();
        stream.run(0, &[0, 0]);
        assert_eq!(stream.run(62, &[6, 6]), [6, 6]);
    }

    #[test]
    fn a_real_change_is_followed() {
        for jump in [-1500, -30, 30, 1500, 60_000] {
            let mut stream = Stream::new();
            assert_eq!(stream.run(0, &[0, 0, jump, jump + 3, jump + 1, jump]), [0, 0, 0, 0, jump + 1, jump]);
            assert_eq!((stream.change(), stream.schedule.ignored), (Some(Change::Jump), 0));
        }
        // nothing fits any more: the middle of them, not for ever what was before
        let mut stream = Stream::new();
        let off = stream.run(0, &[0, 100, 200, 130, 260, 160, 90, 230, 160]);
        assert_eq!(off, [0, 0, 0, 0, 0, 0, 0, 160, 160]);
    }

    #[test]
    fn a_late_start() {
        // the packets are there first, then a signal, then the clock of the sender
        let (mut schedule, time) = (Schedule::default(), SenderTime::default());
        assert_eq!(schedule.anchor(), None);
        let start = local_time_ns();
        schedule.on_packet(44100, start, &time, RATE);
        schedule.on_packet(2 * 44100, start + NS_PER_SECOND + 5, &time, RATE);
        assert_eq!(schedule.anchor(), Some((44100, start)));
        schedule.on_packet(3 * 44100, start + 2 * NS_PER_SECOND - 5, &time, RATE);
        assert_eq!(schedule.anchor(), Some((3 * 44100, start + 2 * NS_PER_SECOND - 5)));
        let due = start + 2 * NS_PER_SECOND + 170 * MS;
        schedule.on_signal((3 * 44100, SenderTime::name_of(due)), &time, RATE);
        assert_eq!((schedule.sync, schedule.change), (None, None));
        schedule.on_packet(4 * 44100, start + 3 * NS_PER_SECOND, &SenderTime::of_this_pc(), RATE);
        let (rtp, at) = schedule.anchor().unwrap();
        assert!(rtp == 3 * 44100 && (at - due).abs() < MS, "{}", at - due);
        assert_eq!(schedule.change.unwrap().0, Change::FirstSignal);
        // a time that can't be: nothing changes
        schedule.on_signal((5 * 44100, 1 << 60), &SenderTime::of_this_pc(), RATE);
        assert_eq!(schedule.anchor(), Some((rtp, at)));
    }

    #[test]
    fn a_new_stream() {
        for is_signal_first in [true, false] {
            for begin in [5, 0x8000_0000, BEGIN - 3600 * RATE, BEGIN + 60 * RATE] {
                let mut stream = Stream::new();
                stream.run(0, &[0, 0, 0]);
                (stream.start, stream.begin) = (stream.start + 3 * NS_PER_SECOND, begin);
                if !is_signal_first {
                    stream.packet(0);
                }
                stream.signal(0, 0);
                stream.packet(0);
                assert_eq!((stream.off(), stream.change()), (0, Some(Change::NewStream)), "{begin}");
            }
        }
        // without signals: from the first packet, also if the timestamps go back
        let (mut schedule, time) = (Schedule::default(), SenderTime::default());
        schedule.on_packet(900 * RATE, 0, &time, RATE);
        schedule.on_packet(7, NS_PER_SECOND, &time, RATE);
        assert_eq!(schedule.anchor(), Some((7, NS_PER_SECOND)));
        // packets that were held up are no new stream
        schedule.on_packet(7 + RATE, 9 * NS_PER_SECOND, &time, RATE);
        assert_eq!(schedule.anchor(), Some((7, NS_PER_SECOND)));
    }

    #[test]
    fn restarts_are_in_the_log() {
        let written = Written::default();
        let mut feed = feed(&written);
        feed.timeline = Arc::new(Timeline::new(Arc::new(SenderTime::of_this_pc())));
        let start = local_time_ns();
        // 170 ms before its time, the output needs 90
        let second = |feed: &mut Feed, second: u32, error: i64, late: i64| {
            let at = start + i64::from(second) * NS_PER_SECOND;
            let signal = (second * RATE, SenderTime::name_of(at + error * MS));
            let clock = feed.timeline.time.clone();
            feed.schedule.lock().unwrap().on_signal(signal, &clock, RATE);
            feed.counts.good = 50;
            let (rtp, due) = feed.due(second * RATE, at - (170 - late) * MS, 90 * MS).unwrap();
            ((due - rtp_to_local_ns(start, 0, rtp, RATE)) as f64 / 1e6).round() as i64
        };
        assert_eq!((0..20).map(|n| second(&mut feed, n, 0, 0)).collect::<Vec<_>>(), [-70; 20]);
        // alone it changes nothing
        assert_eq!((second(&mut feed, 20, 60, 0), second(&mut feed, 21, 0, 0)), (-70, -70));
        assert_eq!(written.text(), "");
        assert_eq!(second(&mut feed, 22, 0, 100), 30);
        assert!(
            written
                .text()
                .contains("100 ms later: the packets come too late for the delay so far (number 1)")
        );
        let after: Vec<_> = (23..36).map(|n| second(&mut feed, n, 0, 0)).collect();
        assert_eq!((after[0], after[12]), (30, -70));
        assert!(written.text().contains("100 ms earlier: so much delay isn't needed any more (number 2)"));
        // The sound and its packets are 500 ms later from now on, then only what the phone says about it.
        let after: Vec<_> = (36..50).map(|n| second(&mut feed, n, 500, 500)).collect();
        assert_eq!(after, [430; 14]);
        assert_eq!(written.text().matches("it begins again").count(), 3);
        assert!(written.text().contains("the phone's time for the sound has changed, by 500 ms"));
        let after: Vec<_> = (50..64).map(|n| second(&mut feed, n, 0, 500)).collect();
        assert_eq!(after, [430; 14]);
        for n in 64..764 {
            second(&mut feed, n, 0, 500 + if n % 20 == 0 { 100 } else { 0 });
        }
        assert!(feed.restarts.count > 50);
        assert_eq!(written.text().matches("it begins again").count(), 6, "{}", written.text());
        drop(feed);
        assert!(written.text().contains(" times, 1 time signals ignored"));
    }

    #[test]
    fn the_first_signal_moves_nothing() {
        let written = Written::default();
        let mut feed = feed(&written);
        let start = local_time_ns();
        let mut dues = Vec::new();
        for n in 0..4u32 {
            let at = start + i64::from(n) * NS_PER_SECOND;
            if n == 2 {
                feed.timeline = Arc::new(Timeline::new(Arc::new(SenderTime::of_this_pc())));
                let signal = (n * RATE, SenderTime::name_of(at));
                feed.schedule.lock().unwrap().on_signal(signal, &feed.timeline.time, RATE);
            }
            feed.counts.good = 50;
            let (rtp, due) = feed.due(n * RATE, at - 170 * MS, 90 * MS).unwrap();
            dues.push(((due - rtp_to_local_ns(start, 0, rtp, RATE)) as f64 / 1e6).round() as i64);
        }
        assert_eq!((dues, written.text().as_str()), (vec![-70; 4], ""));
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
                if let Some(sync) = parse_sync(&random.damaged(&sync)) {
                    feed.schedule.lock().unwrap().on_signal(sync, &SenderTime::of_this_pc(), RATE);
                }
                let mut schedule = feed.schedule.lock().unwrap();
                let signal = (random.next() as u32, random.next());
                schedule.on_signal(signal, &SenderTime::of_this_pc(), random.below(3) as u32 * 48000);
                assert!(schedule.misfits.len() <= MAX_MISFITS);
                drop(schedule);
                feed.due(random.next() as u32, random.next() as i64 >> 8, random.next() as i64 >> 8);
            }
            assert!(feed.known.len() <= KNOWN_PACKETS);
        });
    }
}
