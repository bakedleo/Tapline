use super::super::crypto::AudioKey;
use super::*;
use crate::airplay2::crypto::random_bytes;
use crate::test_output::*;
use aes::cipher::{BlockModeEncrypt, KeyIvInit, block_padding::NoPadding};
use std::net::{Ipv4Addr, UdpSocket};

const CLIENT: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const FMTP: &str = "96 352 0 16 40 10 14 2 255 0 0 44100";

struct Sender {
    session: Ap1Session,
    sim: Arc<Sim>,
    socket: UdpSocket,
    control: UdpSocket,
    key: Option<AudioKey>,
}

impl Sender {
    fn new(encrypted: bool) -> Self {
        let sim = Arc::new(Sim::default());
        let control = UdpSocket::bind((CLIENT, 0)).unwrap();
        control.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let key = encrypted.then(|| AudioKey { key: random_bytes(), iv: random_bytes() });
        let params = Ap1Params {
            client: CLIENT,
            format: StreamFormat::parse(FMTP).unwrap(),
            key,
            remote_control_port: control.local_addr().unwrap().port(),
        };
        let session = Ap1Session::start(params, Arc::new(SimHost(sim.clone()))).unwrap();
        let socket = UdpSocket::bind((CLIENT, 0)).unwrap();
        Self { session, sim, socket, control, key }
    }

    /// The packet number n + 1 (as the simulated output tells it) in the packet with this seq.
    fn packet(&self, seq: u16, n: u32) -> Vec<u8> {
        let mut payload = alac_frame(n * PACKET);
        if let Some(AudioKey { key, iv }) = &self.key {
            let whole = payload.len() / 16 * 16;
            cbc::Encryptor::<aes::Aes128>::new(&(*key).into(), &(*iv).into())
                .encrypt_padded::<NoPadding>(&mut payload[..whole], whole)
                .unwrap();
        }
        let mut data = vec![0x80, 0x60];
        data.extend(seq.to_be_bytes());
        data.extend((n * PACKET).to_be_bytes());
        data.extend([1, 2, 3, 4]);
        data.extend(payload);
        data
    }

    fn send_to_session(&self, seq: u16, n: u32) {
        self.socket.send_to(&self.packet(seq, n), (CLIENT, self.session.server_port)).unwrap();
        // (so many at once would overflow the socket's buffer)
        if n.is_multiple_of(16) {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// The packets heard, each once, in this order.
    fn heard(&self) -> Vec<u32> {
        let mut heard: Vec<u32> = self.sim.heard().iter().map(|h| h.1).collect();
        heard.dedup();
        heard
    }

    fn wait_until_heard(&self, n: u32) {
        let deadline = Instant::now() + Duration::from_secs(8);
        while !self.sim.heard().iter().any(|h| h.1 == n) {
            assert!(Instant::now() < deadline, "packet {n} isn't heard: {:?}", self.heard());
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn resend_request(&self) -> (u16, u16) {
        let mut data = [0; 100];
        let (n, _) = self.control.recv_from(&mut data).unwrap();
        assert_eq!((n, &data[..4]), (8, &[0x80, 0xD5, 0, 1][..]));
        (u16::from_be_bytes([data[4], data[5]]), u16::from_be_bytes([data[6], data[7]]))
    }
}

#[test]
fn checks_the_format() {
    assert!(StreamFormat::parse(FMTP).is_some());
    for bad in [
        "",
        "96 352 0 16 40 10 14 2 255 0 0",
        "96 352 0 24 40 10 14 2 255 0 0 44100",
        "96 352 0 16 40 10 14 1 255 0 0 44100",
        "96 0 0 16 40 10 14 2 255 0 0 44100",
        "96 1025 0 16 40 10 14 2 255 0 0 44100",
        "96 352 0 16 256 10 14 2 255 0 0 44100",
        "96 352 0 16 40 10 25 2 255 0 0 44100",
        "96 352 0 16 40 10 14 2 255 0 0 0",
        "96 352 0 16 40 10 14 2 255 0 0 -1",
    ] {
        assert!(StreamFormat::parse(bad).is_none(), "{bad}");
    }
}

#[test]
fn plays_every_packet_once_in_order() {
    for encrypted in [false, true] {
        let s = Sender::new(encrypted);
        // the sequence numbers wrap, and two packets overtake others
        let mut order: Vec<u32> = (0..200).collect();
        order.swap(50, 51);
        for n in order {
            s.send_to_session(65500u16.wrapping_add(n as u16), n);
        }
        s.wait_until_heard(170);
        assert_eq!(s.heard()[..170], (0..170).collect::<Vec<_>>()[..]);
        assert!(s.session.is_playing());
        assert!((1..=2).contains(&s.session.progress_seconds()));
        assert_eq!(s.sim.outputs.load(Relaxed), 1);
        let info = s.session.connection_info();
        assert!(info.contains(if encrypted { "AES-128" } else { "unencrypted" }), "{info}");
    }
}

#[test]
fn lost_packets_are_requested_and_inserted() {
    let s = Sender::new(false);
    for n in (0..150).filter(|n| !(60..63).contains(n)) {
        s.send_to_session(n as u16, n);
    }
    assert_eq!(s.resend_request(), (60, 3));
    for n in 60..63 {
        let data = [&[0x80, 0xD6, 0, 1][..], &s.packet(n as u16, n)].concat();
        s.socket.send_to(&data, (CLIENT, s.session.control_port)).unwrap();
    }
    s.wait_until_heard(120);
    assert_eq!(s.heard()[..120], (0..120).collect::<Vec<_>>()[..]);
}

#[test]
fn lost_packets_keep_the_timing() {
    let s = Sender::new(false);
    for n in (0..250).filter(|n| !(100..103).contains(n)) {
        s.send_to_session(n as u16, n);
    }
    s.wait_until_heard(150);
    let heard = s.sim.heard();
    let at = |n: u32| heard.iter().find(|h| h.1 == n && h.2 == 200).unwrap().0;
    let expected = frames_to_ns(i64::from(PACKET) * 6, RATE);
    // (one device period of tolerance)
    let distance = at(105) - at(99);
    assert!((distance - expected).abs() < 10_000_000, "{distance} instead of {expected} ns");
    assert!(!heard.iter().any(|h| (100..103).contains(&h.1)));
}

#[test]
fn a_flush_drops_the_audio() {
    let s = Sender::new(false);
    for n in 0..150 {
        s.send_to_session(n as u16, n);
    }
    s.wait_until_heard(20);
    s.session.flush_until(Some(149));
    // (nothing but the last packet is left)
    std::thread::sleep(Duration::from_millis(50));
    let heard = s.heard();
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(s.heard(), heard);
    // late packets from before the flush
    s.send_to_session(148, 148);
    for n in 150..250 {
        s.send_to_session(n as u16, n + 1000);
    }
    s.wait_until_heard(1180);
    let new: Vec<u32> = s.heard().into_iter().filter(|&n| n > 140).collect();
    // (the start is faded in: the first packet may be recognized or not)
    assert!(new.iter().zip(new.iter().skip(1)).all(|(a, b)| a < b), "{new:?}");
    assert!(!new.contains(&148) && new.contains(&1150), "{new:?}");
    s.session.flush();
    assert!(!s.session.is_playing());
}

#[test]
fn a_restarted_sequence_is_recognized() {
    let s = Sender::new(false);
    for n in 0..100 {
        s.send_to_session(5000 + n as u16, n);
    }
    s.wait_until_heard(60);
    // without a FLUSH
    for n in 0..200 {
        s.send_to_session(4000 + n as u16, 2000 + n);
    }
    s.wait_until_heard(2150);
}

#[test]
fn stops_without_audio_and_with_garbage() {
    let s = Sender::new(true);
    for data in [
        &[][..],
        &[0x80],
        &[0x80, 0x60, 0, 1],
        &[0x80, 0xD6, 0, 1, 0],
        &[0x80, 0x60, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3],
    ] {
        s.socket.send_to(data, (CLIENT, s.session.server_port)).unwrap();
    }
    for seq in 0..60u8 {
        let mut data = vec![0x80, 0x60, 0, seq];
        data.extend(random_bytes::<200>());
        s.socket.send_to(&data, (CLIENT, s.session.server_port)).unwrap();
    }
    std::thread::sleep(Duration::from_millis(50));
    let start = Instant::now();
    s.session.stop();
    s.session.stop();
    assert!(start.elapsed() < Duration::from_secs(1));
}

/// A sender whose clock is faster or slower: the level stays near where it was.
#[test]
fn corrects_drift() {
    for ppm in [-100., 0., 100.] {
        let mut drift = DriftCorrector::default();
        let mut level = 300.;
        let packet_ms = 352. * 1000. / 44100.;
        // an hour
        for _ in 0..450_000 {
            level += packet_ms * ppm / 1e6;
            level -= f64::from(drift.update(level, 352, 44100)) * 1000. / 44100.;
        }
        assert!((level - 300.).abs() < 20., "{ppm} ppm: {level} ms");
    }
    // a jump (an outage) starts over instead of being corrected
    let mut drift = DriftCorrector::default();
    for _ in 0..2000 {
        assert_eq!(drift.update(300., 352, 44100), 0);
    }
    for _ in 0..20000 {
        assert_eq!(drift.update(100., 352, 44100), 0);
    }
}
