//! Tests of a whole session with a simulated audio output: it takes the audio from the pipe in
//! real time, like a device, and notes when each frame is heard.

use super::super::crypto::{chacha_encrypt, random_bytes};
use super::*;
use crate::test_fuzz::fuzz;
use crate::test_output::*;
use std::net::{Ipv4Addr, UdpSocket};
use std::time::Instant;

const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const ALAC: u64 = 0x40000;

fn packet(key: &[u8; 32], first_word: u32, timestamp: u32, ssrc: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in [first_word, timestamp, ssrc] {
        out.extend(v.to_be_bytes());
    }
    let mut nonce = [0; 12];
    nonce[4..8].copy_from_slice(&first_word.to_le_bytes());
    let mut cipher = payload.to_vec();
    let tag = chacha_encrypt(key, &nonce, &out[4..12], &mut cipher);
    out.extend(cipher);
    out.extend(tag);
    out.extend(&nonce[4..]);
    out
}

/// The sender's network time is ahead of the local one by a fixed offset.
struct FixedClock(i64);
const CLOCK_ID: u64 = 0x42;

impl NetworkClock for FixedClock {
    fn is_listening(&self) -> bool {
        true
    }
    fn network_to_local(&self, clock_id: u64, network_ns: i64) -> Option<i64> {
        (clock_id == CLOCK_ID).then_some(network_ns - self.0)
    }
}

struct Stream {
    session: Ap2Session,
    sim: Arc<Sim>,
    receiver: Receiver,
    key: [u8; 32],
    seq: u32,
}

impl Stream {
    fn new(kind: StreamType, format: u64, clock: Option<i64>, control_port: u16) -> Self {
        let clock = clock.map(|offset| Arc::new(FixedClock(offset)) as Arc<dyn NetworkClock>);
        Self::with_clock(kind, format, clock, control_port)
    }

    fn with_clock(
        kind: StreamType,
        format: u64,
        clock: Option<Arc<dyn NetworkClock>>,
        control_port: u16,
    ) -> Self {
        let sim = Arc::new(Sim::default());
        let key = random_bytes();
        let params = SessionParams {
            kind,
            format: AudioFormat::from_airplay(format).unwrap(),
            key,
            client: CLIENT,
            remote_control_port: control_port,
        };
        let session = Ap2Session::start(params, Arc::new(SimHost(sim.clone())), clock).unwrap();
        let receiver = Receiver::new(session.shared.clone(), None);
        Self { session, sim, receiver, key, seq: 1000 }
    }

    fn buffered() -> Self {
        Self::new(StreamType::Buffered, ALAC, None, 0)
    }

    fn send(&mut self, start: u32, frames: u32) {
        for i in 0..frames / PACKET {
            let timestamp = start.wrapping_add(i * PACKET);
            let data = packet(&self.key, 0x8000_0000 | self.seq, timestamp, 0xFACE, &alac_frame(timestamp));
            assert!(self.receiver.on_audio_packet(&data, false));
            self.seq += 1;
        }
    }

    /// The playback has started without the sender's timing.
    fn wait_for_local_start(&self) -> Anchor {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(anchor) = self.session.anchor()
                && !anchor.from_sender
                && self.session.is_playing()
            {
                return anchor;
            }
            assert!(Instant::now() < deadline, "the playback didn't start");
            sleep(5);
        }
    }

    fn heard(&self) -> Vec<(i64, u32, u32)> {
        self.sim.heard()
    }
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn frames(ms: u32) -> u32 {
    (u64::from(ms) * u64::from(RATE) / 1000) as u32
}

/// The timestamp heard now by the schedule of a local anchor.
fn heard_now(anchor: &Anchor) -> u32 {
    let elapsed = local_time_ns() - anchor.local_ns.unwrap();
    anchor.rtp.wrapping_add(ns_to_frames(elapsed, RATE) as u32)
}

#[test]
fn decrypts_audio_packets() {
    let key = random_bytes();
    let mut data = packet(&key, 0x8000_0005, 0x0001_0203, 0x1600_0000, &[7; 100]);
    let p = decrypt_packet(&data, &key).unwrap();
    assert_eq!((p.seq, p.timestamp, p.ssrc), (5, 0x0001_0203, 0x1600_0000));
    assert_eq!(p.payload, [7; 100]);
    data[20] ^= 1;
    assert!(decrypt_packet(&data, &key).is_none());
    assert!(decrypt_packet(&data[..35], &key).is_none());
}

#[test]
fn flushes_by_sequence_number() {
    let mut s = Stream::new(StreamType::Buffered, 0x800000, None, 0);
    s.send(1_616_863_876, 100 * PACKET);
    assert_eq!(s.session.queued_frames(), 100);
    s.session.flush_buffered(&FlushRequest { from_seq: None, until_seq: Some(1100) });
    assert_eq!((s.session.queued_frames(), s.session.buffered_bytes()), (0, 0));
    // the next track has completely different timestamps
    s.send(4_129_416_191, 50 * PACKET);
    assert_eq!(s.session.queued_frames(), 50);
    s.session.flush_buffered(&FlushRequest { from_seq: Some(1120), until_seq: Some(1130) });
    assert_eq!(s.session.queued_frames(), 40);
}

#[test]
fn takes_audio_that_goes_back_after_a_flush() {
    let mut s = Stream::new(StreamType::Buffered, 0x800000, None, 0);
    s.send(1_000_000, 100 * PACKET);
    let first = s.seq - 100;
    // the end of the flush is beyond everything sent so far
    s.session.flush_buffered(&FlushRequest { from_seq: None, until_seq: Some(s.seq + 50) });
    // what was on its way is dropped
    s.send(1_000_000 + 100 * PACKET, 10 * PACKET);
    assert_eq!(s.session.queued_frames(), 0);
    // the sender begins again with lower numbers instead of going on after the flush
    s.seq = first;
    s.send(1_050_000, 20 * PACKET);
    assert_eq!(s.session.queued_frames(), 20);
}

#[test]
fn describes_the_connection() {
    let s = Stream::buffered();
    let info = s.session.connection_info();
    assert_eq!(
        info,
        "AirPlay 2 | buffered (TCP) | ALAC 44100 Hz, 16-bit, 2 ch (announced) | ChaCha20-Poly1305 | no anchor yet"
    );
    s.session.set_rate_anchor(0., Some(1000), None);
    assert!(s.session.connection_info().ends_with("| local timing (no PTP lock)"));
}

#[test]
fn limits_the_memory_of_buffered_audio() {
    const PAYLOAD: usize = 60000;
    let mut s = Stream::new(StreamType::Buffered, 0x400000, None, 0);
    let session = &s.session;
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| {
            for seq in 0..1000 {
                let data = packet(&s.key, seq, seq * 1024, 0x1600_0000, &[0; PAYLOAD]);
                s.receiver.on_audio_packet(&data, false);
                if session.shared.stopped() {
                    return seq;
                }
            }
            1000
        });
        while session.buffered_bytes() + PAYLOAD <= MAX_BUFFERED_BYTES {
            sleep(10);
        }
        sleep(100);
        let buffered = session.buffered_bytes();
        assert!(buffered <= MAX_BUFFERED_BYTES && buffered + PAYLOAD > MAX_BUFFERED_BYTES);
        assert_eq!(session.queued_frames() * PAYLOAD, buffered);
        // stopping the session releases the sender
        session.stop();
        assert!(sender.join().unwrap() < 1000);
    });
}

#[test]
fn keeps_and_drops_anchors() {
    let mut s = Stream::buffered();
    assert_eq!((s.session.anchor(), s.session.sample_rate(), s.session.sync_error_ns()), (None, RATE, None));
    s.session.set_rate_anchor(0., Some(12345), Some((7_000_000_000, 0x42)));
    let expected =
        Anchor { rtp: 12345, network: Some((7_000_000_000, 0x42)), local_ns: None, from_sender: true };
    assert_eq!(s.session.anchor(), Some(expected));
    // a rate change without a new anchor keeps it
    s.session.set_rate_anchor(0., None, None);
    assert_eq!(s.session.anchor(), Some(expected));
    // the control port of a buffered stream has no timing packets
    s.receiver.on_control_packet(&sync_packet(1000, 1_000_000_000, 0x42));
    assert_eq!(s.session.anchor(), Some(expected));
    // an immediate flush waits for the next anchor
    s.session.flush_buffered(&FlushRequest { from_seq: None, until_seq: Some(10) });
    assert_eq!(s.session.anchor(), None);
}

fn sync_packet(rtp: u32, network_ns: u64, clock_id: u64) -> Vec<u8> {
    let mut data = vec![0x80, 0xD7, 0, 4];
    data.extend(rtp.to_be_bytes());
    data.extend(network_ns.to_be_bytes());
    data.extend(rtp.wrapping_add(77175).to_be_bytes());
    data.extend(clock_id.to_be_bytes());
    data
}

#[test]
fn realtime_sync_packets_set_the_anchor() {
    let mut s = Stream::new(StreamType::Realtime, ALAC, None, 0);
    assert!(s.session.data_port() != 0 && s.session.control_port() != 0);
    for (rtp, ns) in [(100_000u32, 5_000_000_000), (5000, 6_000_000_000)] {
        s.receiver.on_control_packet(&sync_packet(rtp, ns, 0x77));
        let anchor = s.session.anchor().unwrap();
        assert_eq!(anchor.rtp, rtp.wrapping_sub(11025));
        assert_eq!((anchor.network, anchor.from_sender), (Some((ns as i64, 0x77)), true));
    }
    s.receiver.on_control_packet(&[0x80, 0xD7, 0]);
    assert_eq!(s.session.anchor().unwrap().network, Some((6_000_000_000, 0x77)));
    let info = s.session.connection_info();
    assert!(info.starts_with("AirPlay 2 | realtime (RTP/UDP) | ALAC 44100 Hz, 16-bit, 2 ch"), "{info}");
    assert!(info.contains("local timing"), "{info}");
}

/// The buffered stream over a real TCP connection, on the sender's schedule.
#[test]
fn plays_on_the_senders_schedule() {
    const OFFSET: i64 = 123_456_789_000;
    let mut s = Stream::new(StreamType::Buffered, ALAC, Some(OFFSET), 0);
    let start = 352 * 500;
    let mut wire = Vec::new();
    for i in 0..frames(3000) / PACKET {
        let timestamp = start + i * PACKET;
        let data = packet(&s.key, 0x8000_0000 | i, timestamp, 0xFACE, &alac_frame(timestamp));
        wire.extend((data.len() as u16 + 2).to_be_bytes());
        wire.extend(data);
    }
    let mut stream = TcpStream::connect(("127.0.0.1", s.session.data_port())).unwrap();
    io::Write::write_all(&mut stream, &wire).unwrap();

    // the first packets are before the anchor: they aren't played
    let anchor_rtp = start + 10 * PACKET + 100;
    let due = local_time_ns() + 500_000_000;
    s.session.set_rate_anchor(1., Some(anchor_rtp), Some((due + OFFSET, CLOCK_ID)));
    sleep(1800);

    let errors: Vec<i64> = s
        .heard()
        .iter()
        .map(|&(at, packet, pos)| at - rtp_to_local_ns(due, anchor_rtp, packet * PACKET + pos, RATE))
        .collect();
    assert!(errors.len() > frames(800) as usize, "{}", errors.len());
    let worst = errors.iter().map(|e| e.abs()).max().unwrap();
    println!("plays within {:.2} ms of the schedule", ms(worst));
    assert!(worst < 3_000_000, "{worst}");
    assert!(s.heard()[0].1 >= 510);
    assert!(s.session.sync_error_ns().is_some());
    assert!(s.session.connection_info().contains("PTP timing (in sync"));
    assert!(s.session.connection_info().contains("-> 44100 Hz 16-bit"));
    assert!(s.sim.tapped.load(Relaxed) > i64::from(frames(1000)));
    s.session.stop();
    assert!(s.sim.flushes.load(Relaxed) > 0);
    s.seq = 0;
}

/// A realtime stream over UDP with a lost packet, which is requested again.
#[test]
fn realtime_audio_is_repaired() {
    let control = UdpSocket::bind("127.0.0.1:0").unwrap();
    control.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let s = Stream::new(StreamType::Realtime, ALAC, Some(0), control.local_addr().unwrap().port());
    let audio = UdpSocket::bind("127.0.0.1:0").unwrap();
    let make = |i: u32| {
        let timestamp = PACKET * (1000 + i);
        packet(&s.key, 0x8060_0000 | (65530 + i) & 0xffff, timestamp, 0xdead_beef, &alac_frame(timestamp))
    };
    let sync = sync_packet(PACKET * 1000 + 11025, (local_time_ns() + 700_000_000) as u64, CLOCK_ID);
    control.send_to(&sync, ("127.0.0.1", s.session.control_port())).unwrap();
    for i in (0..150).filter(|i| *i != 40) {
        audio.send_to(&make(i), ("127.0.0.1", s.session.data_port())).unwrap();
        if i % 20 == 0 {
            sleep(1);
        }
    }
    let mut request = [0; 16];
    let (n, from) = control.recv_from(&mut request).unwrap();
    assert_eq!(request[..n], resend_request(Gap { first: (65530u32 + 40) as u16, count: 1 }));
    let mut resent = vec![0x80, 0xD6, 0, 1];
    resent.extend(make(40));
    control.send_to(&resent, from).unwrap();

    sleep(1900);
    let packets: Vec<u32> = s.heard().iter().map(|h| h.1).collect();
    for i in 1000..1150 {
        assert!(packets.iter().filter(|&&p| p == i).count() > 200, "packet {i}");
    }
    assert!(packets.is_sorted(), "{packets:?}");
}

#[test]
fn resumes_where_the_pause_stopped() {
    let mut s = Stream::buffered();
    let start = 1_000_000;
    s.send(start, frames(12_000));
    // (there is no clock for the sender's time)
    s.session.set_rate_anchor(1., Some(start), Some((7_000_000_000, CLOCK_ID)));
    let anchor = s.wait_for_local_start();
    assert_eq!(anchor.rtp, start);
    sleep(1500);
    assert_eq!(s.session.anchor(), Some(anchor), "restarted while playing");
    assert!(s.session.progress_seconds() >= 1);

    let paused_at = heard_now(&anchor);
    s.session.set_rate_anchor(0., None, None);
    sleep(200);
    assert!(!s.session.is_playing());
    let progress = s.session.progress_seconds();
    sleep(1100);
    assert_eq!(s.session.progress_seconds(), progress);

    // anchored 0.6 s before the pause position (as iOS does)
    s.session.set_rate_anchor(1., Some(paused_at - frames(600)), Some((11_000_000_000, CLOCK_ID)));
    let resumed = s.wait_for_local_start();
    let from_pause = rtp_diff(resumed.rtp, paused_at);
    assert!(from_pause.unsigned_abs() < frames(60), "{from_pause} frames away from the pause position");
    sleep(1300);
    assert_eq!(s.session.anchor(), Some(resumed));
    assert!(s.session.progress_seconds() > progress);
    assert_eq!(s.sim.outputs.load(Relaxed), 1);
}

#[test]
fn a_flush_while_paused_starts_at_the_new_position() {
    // the next track on another timeline, and a seek 1 s back
    for back in [false, true] {
        let mut s = Stream::buffered();
        let start = 4_000_000;
        s.send(start, frames(10_000));
        s.session.set_rate_anchor(1., Some(start), None);
        let anchor = s.wait_for_local_start();
        sleep(1500);
        let next = if back { heard_now(&anchor) - frames(1000) } else { start + frames(120_000) };
        s.session.set_rate_anchor(0., None, None);
        sleep(200);
        s.session.flush_buffered(&FlushRequest { from_seq: None, until_seq: Some(s.seq) });
        assert_eq!(s.session.queued_frames(), 0);
        s.send(next, frames(4000));
        let queued = s.session.queued_frames();
        assert_eq!(queued, (frames(4000) / PACKET) as usize);
        s.session.set_rate_anchor(1., Some(next), None);
        let resumed = s.wait_for_local_start();
        assert_eq!(resumed.rtp, next);
        sleep(700);
        assert_eq!(s.session.anchor(), Some(resumed));
        assert!(s.session.is_playing() && s.session.queued_frames() < queued);
    }
}

#[test]
fn a_timestamp_jump_without_timing_does_not_restart() {
    let mut s = Stream::buffered();
    let (start, jumped) = (3_000_000, 900_000_000);
    let packets = frames(800) / PACKET;
    s.send(start, packets * PACKET);
    s.send(jumped, frames(5000));
    s.session.set_rate_anchor(1., Some(start), None);
    let anchor = s.wait_for_local_start();
    sleep(1500);
    let after = s.session.anchor().unwrap();
    assert_eq!((after.local_ns, after.from_sender), (anchor.local_ns, false));
    // the first frame of the new timeline follows the last one of the old timeline
    assert_eq!(after.rtp, jumped - packets * PACKET);
    sleep(700);
    assert_eq!(s.session.anchor(), Some(after));
    assert!(s.session.is_playing());
}

/// The sender anchors a long session only once: after 2^31 frames the distance to the anchor no longer
/// fits into 32 bits.
#[test]
fn plays_longer_than_13_hours() {
    const OFFSET: i64 = 1_000_000_000_000_000;
    let mut s = Stream::new(StreamType::Buffered, ALAC, Some(OFFSET), 0);
    // the anchor of a session which began an hour ago, then the playback goes on across the border
    let border = 1i64 << 31;
    let begin = border - i64::from(frames(1000));
    let start = local_time_ns() + 500_000_000;
    let anchor_ns = start - frames_to_ns(begin, RATE) + OFFSET;
    s.session.set_rate_anchor(1., Some(0), Some((anchor_ns, CLOCK_ID)));
    let first = begin as u32 / PACKET * PACKET;
    s.send(first, frames(3000));
    sleep(3700);
    let heard = s.heard();
    assert!(heard.len() as u32 > frames(2800), "{}", heard.len());
    // still in sync: the anchor has moved along exactly
    let anchor = s.session.anchor().unwrap();
    let expected = anchor_ns + frames_to_ns(i64::from(anchor.rtp), RATE);
    assert!(anchor.rtp > 0 && (anchor.network.unwrap().0 - expected).abs() <= 1);
    assert!((0..=2 * 600 * i64::from(RATE)).contains(&(border - i64::from(anchor.rtp))));
}

/// The clock of the sender: the time it sleeps is missing afterwards.
struct SleepingClock {
    offset: AtomicI64,
    awake: AtomicBool,
}

impl NetworkClock for SleepingClock {
    fn is_listening(&self) -> bool {
        true
    }
    fn network_to_local(&self, _: u64, network_ns: i64) -> Option<i64> {
        Some(network_ns - self.offset.load(Relaxed))
    }
    fn is_current(&self, _: u64) -> bool {
        self.awake.load(Relaxed)
    }
}

/// An iPhone's clock sleeps in a pause. Its first anchor afterwards comes before its first time.
#[test]
fn resumes_after_the_clock_has_slept() {
    const OFFSET: i64 = 50_000_000_000;
    const SLEPT: i64 = 10_000_000_000;
    let clock = Arc::new(SleepingClock { offset: AtomicI64::new(OFFSET), awake: AtomicBool::new(true) });
    let mut s = Stream::with_clock(StreamType::Buffered, ALAC, Some(clock.clone()), 0);
    s.send(0, frames(15_000));
    let due = local_time_ns() + 300_000_000;
    s.session.set_rate_anchor(1., Some(0), Some((due + OFFSET, CLOCK_ID)));
    assert!(!s.session.is_paused());
    sleep(1000);
    s.session.set_rate_anchor(0., None, None);
    assert!(s.session.is_paused());
    clock.awake.store(false, Relaxed);
    sleep(300);
    let before = s.heard();
    let paused_at = before.last().map(|&(_, packet, _)| packet).unwrap();

    let due = local_time_ns() + 400_000_000;
    let anchor = paused_at.saturating_sub(20) * PACKET;
    s.session.set_rate_anchor(1., Some(anchor), Some((due + OFFSET - SLEPT, CLOCK_ID)));
    sleep(250);
    assert_eq!(s.heard().len(), before.len(), "it has to wait for the clock");
    clock.offset.store(OFFSET - SLEPT, Relaxed);
    clock.awake.store(true, Relaxed);
    sleep(1000);
    let heard = s.heard();
    let (at, packet, position) = heard[before.len()];
    // (on a busy PC the simulated output is late by some packets; without the clock it would be 10 s)
    assert!(packet.abs_diff(paused_at) <= 6, "resumed at {packet} instead of {paused_at}");
    let error = at - rtp_to_local_ns(due, anchor, packet * PACKET + position, RATE);
    assert!(error.abs() < 50_000_000, "{error}");
}

/// Another speaker joins: the anchor comes again in the time of a clock which hasn't been heard yet.
#[test]
fn plays_on_until_the_new_clock_is_known() {
    struct TwoClocks(AtomicBool);
    const NEW: u64 = 0x43;
    const NEW_OFFSET: i64 = 70_000_000_000;
    impl NetworkClock for TwoClocks {
        fn is_listening(&self) -> bool {
            true
        }
        fn network_to_local(&self, clock_id: u64, network_ns: i64) -> Option<i64> {
            // (the only clock is the best guess for another one)
            Some(network_ns - if clock_id == NEW && self.is_current(NEW) { NEW_OFFSET } else { 0 })
        }
        fn is_current(&self, clock_id: u64) -> bool {
            clock_id != NEW || self.0.load(Relaxed)
        }
    }
    let clock = Arc::new(TwoClocks(AtomicBool::new(false)));
    let mut s = Stream::with_clock(StreamType::Buffered, ALAC, Some(clock.clone()), 0);
    s.send(0, frames(5000));
    let due = local_time_ns() + 300_000_000;
    s.session.set_rate_anchor(1., Some(0), Some((due, CLOCK_ID)));
    sleep(900);
    s.session.set_rate_anchor(1., Some(0), Some((due + NEW_OFFSET, NEW)));
    sleep(500);
    clock.0.store(true, Relaxed);
    sleep(700);
    assert_eq!(s.session.anchor().unwrap().network, Some((due + NEW_OFFSET, NEW)));
    let heard = s.heard();
    let packets: Vec<u32> = heard.iter().map(|h| h.1).collect();
    assert!(packets.is_sorted(), "played again");
    let gap = heard.windows(2).map(|w| w[1].0 - w[0].0).max().unwrap();
    assert!(gap < 5_000_000, "{gap}");
    assert!(heard.len() > frames(1400) as usize, "{}", heard.len());
}

/// A sender with the right key which sends anything, at any time, and asks for anything: the session
/// still ends at once.
#[test]
fn any_audio_from_the_sender() {
    fuzz(6, |random| {
        let kind = *random.pick(&[StreamType::Buffered, StreamType::Realtime]);
        let clock = random.chance(2).then_some(1_000_000_000);
        let mut s = Stream::new(kind, *random.pick(&[ALAC, 0x200000, 0x400000, 0x800000]), clock, 9);
        for _ in 0..400 {
            let near = local_time_ns() + 1_000_000_000 + random.below(400_000_000) as i64;
            let time = if random.chance(3) { random.number() as i64 >> 1 } else { near };
            let time = time.clamp(0, (1 << 32) * 1_000_000_000 - 1);
            match random.below(40) {
                0 => {
                    let rate = *random.pick(&[0., 1., 1., 1., f64::NAN, -1., f64::INFINITY]);
                    let rtp = random.chance(3).then_some(random.number() as u32).or(Some(s.seq * PACKET));
                    let network = random.chance(2).then_some((time, *random.pick(&[CLOCK_ID, 0, 7])));
                    s.session.set_rate_anchor(rate, rtp, network);
                }
                1 => {
                    let mut seq = || random.chance(2).then_some(random.number() as u32);
                    s.session.flush_buffered(&FlushRequest { from_seq: seq(), until_seq: seq() });
                }
                2 => {
                    s.receiver.on_control_packet(&sync_packet(random.number() as u32, time as u64, CLOCK_ID))
                }
                3 => {
                    let data = random.damaged(&sync_packet(5, 6, 7));
                    s.receiver.on_control_packet(&data);
                }
                4 => sleep(2),
                5 => s.session.flush(),
                _ => {
                    s.seq = if random.chance(50) { random.number() as u32 & 0x7fffff } else { s.seq + 1 };
                    let rtp =
                        if random.chance(50) { random.number() as u32 } else { s.seq.wrapping_mul(PACKET) };
                    let ssrc = *random.pick(&[0, 0xFACE, 0x1500_0000, 0x1600_0000, 0x1700_0000, 0x1800_0000]);
                    let audio = if random.chance(3) { random.bytes(900) } else { alac_frame(rtp) };
                    let data = packet(&s.key, 0x8000_0000 | s.seq, rtp, ssrc, &audio);
                    s.receiver.on_audio_packet(&data, random.chance(9));
                }
            }
            s.session.connection_info();
            s.session.progress_seconds();
        }
        s.session.set_rate_anchor(1., None, None);
        sleep(30);
        assert!(s.session.workers().threads.iter().all(|t| !t.is_finished()), "a thread has ended");
        let start = Instant::now();
        s.session.stop();
        // (much less, but a virtual PC may pause)
        assert!(start.elapsed() < Duration::from_secs(4), "{:?}", start.elapsed());
    });
}
