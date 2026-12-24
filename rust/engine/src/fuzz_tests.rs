//! Damaged data for the parsers, see [`crate::test_fuzz`].

use crate::airplay1::crypto::{AirportKey, base64_decode};
use crate::airplay1::session::StreamFormat;
use crate::airplay2::decoder::{AlacConfig, AudioFormat, Decoder};
use crate::airplay2::fairplay_setup::handle_fairplay_setup;
use crate::airplay2::pairing::Pairing;
use crate::airplay2::playback::RealtimeSync;
use crate::airplay2::plist::Plist;
use crate::airplay2::ptp_clock::{ANNOUNCE, ClockTable, FOLLOW_UP, PtpMessage, SYNC};
use crate::airplay2::secure_channel::{SecureChannel, Side};
use crate::airplay2::tlv8::{Tlv8, TlvType};
use crate::dmap::TrackInfo as Dmap;
use crate::rtsp::RtspStream;
use crate::test_fuzz::{Fuzzer, fuzz, spare_ports};
use crate::test_output::alac_frame;
use std::io::Write;
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;

/// Any value, with other ones in it.
pub fn random_plist(random: &mut Fuzzer, depth: usize) -> Plist {
    match random.below(if depth == 0 { 6 } else { 8 }) {
        0 => Plist::Bool(random.chance(2)),
        1 => Plist::Integer(random.number() as i64),
        2 => Plist::UInteger(random.number()),
        3 => Plist::Real(*random.pick(&[
            0.,
            1.,
            -1.,
            0.5,
            f64::NAN,
            f64::INFINITY,
            f64::MIN,
            f64::MAX,
            1e-300,
        ])),
        4 => Plist::Data(random.bytes(40)),
        5 => Plist::String(String::from_utf8_lossy(&random.bytes(12)).into()),
        6 => Plist::Array((0..random.below(4)).map(|_| random_plist(random, depth - 1)).collect()),
        _ => Plist::Dict(
            (0..random.below(4)).map(|i| (format!("k{i}"), random_plist(random, depth - 1))).collect(),
        ),
    }
}

#[test]
fn plists() {
    fuzz(4000, |random| {
        let data = random_plist(random, 4).to_binary();
        assert!(Plist::from_binary(&data).is_some());
        let data = random.damaged(&data);
        if let Some(plist) = Plist::from_binary(&data) {
            assert!(Plist::from_binary(&plist.to_binary()).is_some());
        }
    });
}

#[test]
fn small_messages() {
    let tlv = Tlv8::default().with(TlvType::State, [1]).with(TlvType::PublicKey, vec![7; 384]).encode();
    let mut fairplay = b"FPLY\x03\x01\x01\x00\x00\x00\x00\x04\x02\x00\x00\xbb".to_vec();
    fairplay.resize(164, 1);
    let track = [b"mlit\0\0\0\x16minm\0\0\0\x03abcasar\0\0\0\x03def".as_slice(), &[0; 4]].concat();
    let fmtp = "96 352 0 16 40 10 14 2 255 0 0 44100";
    let rsa = AirportKey::new().unwrap();
    fuzz(4000, |random| {
        let _ = Tlv8::decode(&random.damaged(&tlv)).map(|tlv| tlv.encode());
        let _ = handle_fairplay_setup(&random.damaged(&fairplay));
        let _ = Dmap::parse(&random.damaged(&track));
        let text = random.damaged(fmtp.as_bytes());
        let _ = StreamFormat::parse(&String::from_utf8_lossy(&text));
        let _ = base64_decode(&String::from_utf8_lossy(&text));
        let _ = RealtimeSync::parse(&random.damaged(&[0x90, 0xD7].repeat(14)));
        if random.chance(100) {
            let mut data = random.bytes(20);
            data.resize(256, 9);
            let _ = rsa.decrypt(&data);
        }
    });
}

#[test]
fn clocks() {
    let mut table = ClockTable::default();
    let mut now = 0i64;
    fuzz(30_000, |random| {
        let mut data = vec![0; 64];
        data[0] = *random.pick(&[SYNC, FOLLOW_UP, ANNOUNCE]);
        data[1] = 2;
        data[6] = random.below(4) as u8;
        data[27] = random.below(20) as u8;
        data[31] = random.below(3) as u8;
        data[39] = random.below(5) as u8;
        data[60] = random.below(20) as u8;
        if random.chance(3) {
            random.damage(&mut data);
        }
        now += random.below(3_000_000_000) as i64;
        let Some(message) = PtpMessage::parse(&data) else { return };
        table.on_message(&message, now);
        table.offset(message.clock_id, now);
        table.is_current(message.clock_id, now);
        table.sleeper(message.clock_id, now);
    });
}

#[test]
fn pairing() {
    let key = crate::receiver::Identity::generate();
    let start = Tlv8::default().with(TlvType::State, [1]).with(TlvType::Method, [0]);
    let start = [start.encode(), start.with(TlvType::Flags, [0x10]).encode()];
    let mut proof = Tlv8::default().with(TlvType::State, [3]).with(TlvType::PublicKey, vec![7; 384]);
    proof = proof.with(TlvType::Proof, vec![1; 64]);
    let exchange = Tlv8::default().with(TlvType::State, [5]).with(TlvType::EncryptedData, vec![7; 120]);
    let verify = Tlv8::default().with(TlvType::State, [1]).with(TlvType::PublicKey, vec![9; 32]);
    let finish = Tlv8::default().with(TlvType::State, [3]).with(TlvType::EncryptedData, vec![7; 120]);
    // (SRP is slow)
    fuzz(60, |random| {
        let mut pairing = Pairing::new(key.signing_key(), "id".into(), "1234", None);
        for _ in 0..random.below(6) {
            let data = [&start[0], &start[1], &proof.encode(), &exchange.encode()][random.below(4)].clone();
            let data = if random.chance(2) { random.damaged(&data) } else { data };
            let _ = pairing.handle_pair_setup(&data);
            let data = [&verify, &finish][random.below(2)].encode();
            let data = if random.chance(2) { random.damaged(&data) } else { data };
            let _ = pairing.handle_pair_verify(&data);
            assert!(pairing.shared_secret().is_none());
        }
    });
}

#[test]
fn encrypted_channel() {
    fuzz(1000, |random| {
        let mut sender = SecureChannel::for_control(&[5; 32], Side::Controller);
        let mut receiver = SecureChannel::for_control(&[5; 32], Side::Accessory);
        let (mut data, sent) = (Vec::new(), random.bytes(3000));
        sender.encrypt(&sent, &mut data);
        let is_damaged = random.chance(2);
        if is_damaged {
            random.damage(&mut data);
        }
        let mut plain = Vec::new();
        for part in data.chunks(1 + random.below(1500)) {
            if receiver.decrypt(part, &mut plain).is_err() {
                break;
            }
        }
        // never anything else than what was sent
        assert!(sent.starts_with(&plain) && (is_damaged || plain.len() == sent.len()));
    });
}

#[test]
fn requests() {
    let good = b"SETUP rtsp://127.0.0.1/1 RTSP/1.0\r\nCSeq: 3\r\nContent-Length: 5\r\nX: y\r\n\r\nhelloOPTIONS * RTSP/1.0\r\n\r\n";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    fuzz(400, |random| {
        spare_ports();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut server = RtspStream::new(listener.accept().unwrap().0, Arc::default()).unwrap();
        client.write_all(&random.damaged(good)).unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        while let Ok(request) = server.read_request() {
            request.path();
            request.content_type();
        }
    });
}

/// Broken audio packets for all decoders. What they give is never too much, and only numbers.
#[test]
fn audio_packets() {
    let packet = alac_frame(0);
    let alac = AlacConfig {
        frames_per_packet: 352,
        bit_depth: 16,
        pb: 40,
        mb: 10,
        kb: 14,
        channels: 2,
        max_run: 255,
        sample_rate: 44100,
    };
    let mut decoders: Vec<Decoder> = [0x40000u64, 0x200000, 0x400000, 0x800000]
        .iter()
        .filter_map(|bit| Decoder::new(&AudioFormat::from_airplay(*bit)?))
        .chain(Decoder::alac(alac))
        .collect();
    assert_eq!(decoders.len(), 5);
    // (a panic in a decoder is caught there, but each one is written out)
    fuzz(3000, |random| {
        let data = if random.chance(4) { random.bytes(1500) } else { random.damaged(&packet) };
        for decoder in &mut decoders {
            let mut pcm = Vec::new();
            decoder.decode(&data, &mut pcm);
            assert!(pcm.len() <= 2 * 16384 && pcm.iter().all(|v| v.is_finite()));
        }
    });
}
