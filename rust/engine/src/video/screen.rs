//! The stream of a screen (type 110): packets with a header of 128 bytes over TCP. They are decrypted and
//! checked. A [`ScreenHost`] gets the frames, if there is one; nothing is decoded here.
//!
//! The format, the keys and the nonces are those in doubletake (https://github.com/omarroth/doubletake,
//! internal/airplay/mirror.go and receiver_server.go, LGPL-3.0-or-later) and in UxPlay
//! (https://github.com/FDH2/UxPlay, lib/raop_rtp_mirror.c and mirror_buffer.c, GPL-3.0).

use super::ending::Ending;
use super::log::Reporter;
use super::ports::{TcpPort, read_exactly};
use super::sound::Timeline;
use crate::airplay2::crypto::{TAG_LEN, chacha_decrypt, counter_nonce, hkdf_sha512, sha512};
use aes::Aes128;
use aes::cipher::{BlockCipherEncrypt, KeyInit};
use std::io;
use std::net::{IpAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};

pub const HEADER_LEN: usize = 128;
/// A 4K key frame has 1 to 2 MB.
pub const MAX_PAYLOAD: usize = 16 * 1024 * 1024;
const MAX_NALS: usize = 1024;

/// Who shows the screen. It gets what the sender wrote, checked for nothing but the encryption.
/// What somebody at the PC has made of the sound of a screen, 0 to 1.
pub struct Gain(AtomicU32);

impl Default for Gain {
    fn default() -> Self {
        Self(AtomicU32::new(1f32.to_bits()))
    }
}

impl Gain {
    pub fn set(&self, gain: f32) {
        self.0.store(gain.clamp(0., 1.).to_bits(), Relaxed);
    }

    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Relaxed))
    }
}

/// Whose screen it is.
#[derive(Clone, Default)]
pub struct ScreenInfo {
    /// for people, not for the log; empty: not known
    pub name: String,
    pub gain: Arc<Gain>,
    /// for the case that somebody at the PC has had enough of it
    pub ending: Arc<Ending>,
}

pub trait ScreenHost: Send + Sync {
    /// Somebody may show a screen soon.
    fn prepare(&self) {}

    /// False: there is nobody who could show it. The sender is told so.
    fn is_there(&self) -> bool {
        true
    }

    /// A stream begins. The end is when the sink is dropped.
    fn open(&self, reporter: &Reporter, info: &ScreenInfo) -> Option<Box<dyn ScreenSink>>;
}

pub trait ScreenSink: Send {
    /// The parameter sets, as an avcC (or what the sender has for another codec). `part`: left, top, width and
    /// height of the picture in it, as far as the sender says so; zeros else.
    fn format(&mut self, data: &[u8], part: [u32; 4]);

    /// A decrypted frame: units with their length in front. False: nobody looks at it any more, the stream can end.
    /// `due`: the time the host is told for the sound that belongs to it; None: there is no sound.
    fn frame(&mut self, data: Vec<u8>, arrived: Instant, due: Option<i64>) -> bool;
}

/// AES-128 in counter mode, one key stream over all packets.
#[derive(Clone)]
pub struct AesCtr {
    cipher: Aes128,
    counter: u128,
    block: [u8; 16],
    used: usize,
}

impl AesCtr {
    pub fn new(key: &[u8; 16], iv: &[u8; 16]) -> Self {
        Self {
            cipher: Aes128::new(&(*key).into()),
            counter: u128::from_be_bytes(*iv),
            block: [0; 16],
            used: 16,
        }
    }

    pub fn apply(&mut self, data: &mut [u8]) {
        for byte in data {
            if self.used == self.block.len() {
                let mut block = self.counter.to_be_bytes().into();
                self.cipher.encrypt_block(&mut block);
                self.block = block.into();
                self.counter = self.counter.wrapping_add(1);
                self.used = 0;
            }
            *byte ^= self.block[self.used];
            self.used += 1;
        }
    }
}

fn first_16(hash: [u8; 64]) -> [u8; 16] {
    std::array::from_fn(|i| hash[i])
}

/// The key of a session from the one in "ekey" and the secret of the pairing.
pub fn session_key(aes_key: &[u8; 16], secret: &[u8]) -> [u8; 16] {
    first_16(sha512(&[aes_key, secret]))
}

/// A way the stream may be encrypted. Which one it is turns out with the first packets.
#[derive(Clone)]
pub enum Cipher {
    /// AirPlay 2: ChaCha20-Poly1305, with the header as additional data or without
    ChaCha { key: [u8; 32], counter: u64, with_header: bool },
    /// before: AES-CTR
    Aes(Box<AesCtr>),
}

impl Cipher {
    pub fn chacha(secret: &[u8], stream_id: u64, with_header: bool) -> Self {
        Self::ChaCha { key: stream_key(secret, stream_id), counter: 0, with_header }
    }

    pub fn aes(session_key: &[u8; 16], stream_id: u64) -> Self {
        let part = |label: &str| first_16(sha512(&[format!("{label}{stream_id}").as_bytes(), session_key]));
        Self::Aes(Box::new(AesCtr::new(&part("AirPlayStreamKey"), &part("AirPlayStreamIV"))))
    }

    /// Decrypts the next packet. False: it's certainly wrong. (AES-CTR has no check: see the content.)
    fn decrypt(&mut self, header: &[u8; HEADER_LEN], payload: &mut Vec<u8>) -> bool {
        match self {
            Self::ChaCha { key, counter, with_header } => {
                let nonce = counter_nonce(*counter);
                *counter += 1;
                let Some((data, tag)) = payload.split_last_chunk_mut::<TAG_LEN>() else { return false };
                let additional: &[u8] = if *with_header { header } else { &[] };
                let is_right = chacha_decrypt(key, &nonce, additional, data, tag);
                payload.truncate(payload.len() - TAG_LEN);
                is_right
            }
            Self::Aes(cipher) => {
                cipher.apply(payload);
                true
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
}

/// The types of the NAL units of a frame, each with its length before it. None: that isn't a frame.
pub fn frame_types(data: &[u8], codec: Codec) -> Option<Vec<u8>> {
    let mut types = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let (length, after) = rest.split_first_chunk::<4>()?;
        let length = usize::try_from(u32::from_be_bytes(*length)).ok()?;
        let (unit, after) = after.split_at_checked(length)?;
        let first = *unit.first()?;
        if first & 0x80 != 0 || types.len() >= MAX_NALS {
            return None;
        }
        types.push(match codec {
            Codec::H264 => first & 0x1F,
            Codec::H265 => first >> 1 & 0x3F,
        });
        rest = after;
    }
    (!types.is_empty()).then_some(types)
}

/// What the unencrypted packet before a key frame tells.
#[derive(Debug, PartialEq, Eq)]
pub struct CodecInfo {
    pub codec: Codec,
    pub text: String,
    /// it has the parameter sets a decoder needs
    pub complete: bool,
}

fn sized(data: &[u8]) -> Option<(&[u8], &[u8])> {
    let (length, rest) = data.split_first_chunk::<2>()?;
    rest.split_at_checked(usize::from(u16::from_be_bytes(*length)))
}

pub fn parse_codec(data: &[u8]) -> Option<CodecInfo> {
    if data.get(4..8) == Some(b"hvc1") || data.get(4..8) == Some(b"hev1") {
        // a sample description: VPS, SPS and PPS are arrays of one unit each (see raop_rtp_mirror.c)
        let mut rest = data.get(0x75..).unwrap_or(&[]);
        let mut found = Vec::new();
        for kind in [0xA0, 0xA1, 0xA2] {
            let Some((unit, after)) =
                rest.strip_prefix(&[kind, 0, 1]).and_then(sized).filter(|(unit, _)| !unit.is_empty())
            else {
                break;
            };
            found.push(format!("{} bytes", unit.len()));
            rest = after;
        }
        let complete = found.len() == 3;
        let text = format!(
            "H.265, VPS, SPS and PPS: {}",
            if complete { found.join(", ") } else { "not all found".into() }
        );
        return Some(CodecInfo { codec: Codec::H265, text, complete });
    }
    // avcC
    let [1, profile, _, level, _, count, rest @ ..] = data else { return None };
    let (mut rest, mut sets) = (rest, Vec::new());
    for _ in 0..count & 0x1F {
        let (unit, after) = sized(rest)?;
        sets.push(unit);
        rest = after;
    }
    let pictures = rest.split_first().map_or(0, |(count, after)| {
        rest = after;
        *count
    });
    let has_sps = sets.iter().any(|unit| unit.first().is_some_and(|b| b & 0x9F == 7));
    let mut has_pps = false;
    for _ in 0..pictures {
        let (unit, after) = sized(rest)?;
        has_pps |= unit.first().is_some_and(|b| b & 0x9F == 8);
        rest = after;
    }
    let text = format!(
        "H.264, profile {profile}, level {}.{}, SPS {}, PPS {}",
        level / 10,
        level % 10,
        if has_sps { "valid" } else { "missing" },
        if has_pps { "valid" } else { "missing" }
    );
    Some(CodecInfo { codec: Codec::H264, text, complete: has_sps && has_pps })
}

#[derive(Default, Debug)]
pub struct Counts {
    pub packets: u64,
    pub bytes: u64,
    /// encrypted ones
    pub video: u64,
    pub key_frames: u64,
    pub decrypted: u64,
    pub frames: u64,
    pub heartbeats: u64,
    pub reports: u64,
    pub others: u64,
}

/// Looks at the packets of one stream.
pub struct Analyzer {
    ciphers: Vec<(&'static str, Cipher)>,
    is_settled: bool,
    codec: Option<Codec>,
    is_paused: bool,
    pub counts: Counts,
    /// for the log
    lines: Vec<String>,
    sink: Option<Box<dyn ScreenSink>>,
    /// the sink has had enough
    is_unwatched: bool,
    /// for the sound
    timeline: Option<Arc<Timeline>>,
}

fn payload_len(header: &[u8; HEADER_LEN]) -> Option<usize> {
    let length = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    usize::try_from(length).ok().filter(|length| *length <= MAX_PAYLOAD)
}

impl Analyzer {
    /// `ciphers`: the ways to try, with a name for the log.
    pub fn new(ciphers: Vec<(&'static str, Cipher)>) -> Self {
        Self {
            ciphers,
            is_settled: false,
            codec: None,
            is_paused: false,
            counts: Counts::default(),
            lines: Vec::new(),
            sink: None,
            is_unwatched: false,
            timeline: None,
        }
    }

    pub fn set_timeline(&mut self, timeline: Arc<Timeline>) {
        self.timeline = Some(timeline);
    }

    pub fn set_sink(&mut self, sink: Option<Box<dyn ScreenSink>>) {
        self.sink = sink;
    }

    pub fn take_lines(&mut self) -> Vec<String> {
        std::mem::take(&mut self.lines)
    }

    fn codec_packet(&mut self, header: &[u8; HEADER_LEN], payload: &[u8]) {
        let size = |at: usize| {
            let value = f32::from_le_bytes(std::array::from_fn(|i| header[at + i]));
            if (0. ..65536.).contains(&value) { value as u32 } else { 0 }
        };
        let info = parse_codec(payload);
        if let Some(sink) = &mut self.sink {
            sink.format(payload, [size(48), size(52), size(56), size(60)]);
        }
        let is_paused = matches!(header[6], 0x56 | 0x5E);
        let is_new = self.codec != info.as_ref().map(|info| info.codec) || self.is_paused != is_paused;
        self.codec = info.as_ref().map(|info| info.codec);
        self.is_paused = is_paused;
        // (one comes with each change of the picture's size, or of the orientation)
        if is_new || self.counts.packets < 200 {
            let text = info.map_or_else(|| "a format we don't know".into(), |info| info.text);
            let (wide, high) = (size(16), size(20));
            // (what these mean is known only in part: the log is to tell)
            let others = [40, 44, 48, 52, 56, 60].map(|at| size(at).to_string()).join(" ");
            let paused = if is_paused { ", the picture stops here (the sender's screen is off)" } else { "" };
            self.lines.push(format!("format packet: {text}, {wide} x {high} (then {others}){paused}"));
        }
    }

    fn video_packet(&mut self, header: &[u8; HEADER_LEN], payload: Vec<u8>) {
        let arrived = Instant::now();
        self.counts.video += 1;
        self.counts.key_frames += u64::from(header[5] & 0x10 != 0);
        let codecs = match self.codec {
            Some(codec) => vec![codec],
            None => vec![Codec::H264, Codec::H265],
        };
        let types = |data: &[u8]| codecs.iter().find_map(|codec| frame_types(data, *codec));
        // (the cipher, its name, types of the units, the frame)
        let mut results = Vec::new();
        let is_only = self.ciphers.len() == 1;
        let mut payload = Some(payload);
        for (i, (name, cipher)) in self.ciphers.iter_mut().enumerate() {
            let mut data = if is_only { payload.take() } else { payload.clone() }.unwrap_or_default();
            let is_right = cipher.decrypt(header, &mut data);
            let units = if is_right { types(&data) } else { None };
            // without a check of its own, only a frame tells
            let is_right = is_right && (units.is_some() || matches!(cipher, Cipher::ChaCha { .. }));
            if is_right {
                results.push((i, *name, units, data));
            }
        }
        let Some((right, name, units, data)) = results.into_iter().next() else {
            if self.counts.video <= 3 {
                self.lines.push(format!("video packet {}: can't be decrypted", self.counts.video));
            }
            return;
        };
        self.counts.decrypted += 1;
        self.counts.frames += u64::from(units.is_some());
        let time = u64::from_le_bytes(std::array::from_fn(|i| header[8 + i]));
        let due = self.timeline.as_ref().and_then(|timeline| {
            timeline.picture_arrived(time);
            timeline.due(time)
        });
        if let Some(sink) = self.sink.as_mut().filter(|_| units.is_some()) {
            self.is_unwatched = !sink.frame(data, arrived, due);
        }
        if !self.is_settled {
            self.is_settled = true;
            self.ciphers.swap(0, right);
            self.ciphers.truncate(1);
            let units = units.map_or_else(
                || "but the content isn't a frame".into(),
                |units| format!("a valid frame, NAL types {:?}", &units[..units.len().min(12)]),
            );
            self.lines.push(format!("DECRYPTED with {name}, packet {}: {units}", self.counts.video));
        }
    }

    pub fn packet(&mut self, header: &[u8; HEADER_LEN], payload: Vec<u8>) {
        self.counts.packets += 1;
        self.counts.bytes += (HEADER_LEN + payload.len()) as u64;
        if self.counts.packets == 1 {
            let head = header[4..8].iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ");
            self.lines.push(format!("the screen stream begins (kind {head}, {} bytes)", payload.len()));
        }
        match header[4] {
            0 => self.video_packet(header, payload),
            1 => self.codec_packet(header, &payload),
            2 => self.counts.heartbeats += 1,
            5 => self.counts.reports += 1,
            kind => {
                self.counts.others += 1;
                if self.counts.others <= 5 {
                    self.lines.push(format!("a packet of the unknown kind {kind}, {} bytes", payload.len()));
                }
            }
        }
    }

    pub fn summary(&self) -> String {
        let Counts { packets, bytes, video, key_frames, decrypted, frames, heartbeats, reports, others } =
            &self.counts;
        let codec = match self.codec {
            Some(Codec::H264) => "H.264",
            Some(Codec::H265) => "H.265",
            None => "no format",
        };
        format!(
            "{codec}, {packets} packets, {bytes} bytes: {video} of video ({key_frames} key frames), {decrypted} decrypted, {frames} valid frames; {heartbeats} heartbeats, {reports} reports, {others} others"
        )
    }
}

/// Reads one packet. None: the stream is over.
fn read_packet(stream: &mut TcpStream, stop: &AtomicBool) -> io::Result<([u8; HEADER_LEN], Vec<u8>)> {
    let mut head = Vec::with_capacity(HEADER_LEN);
    read_exactly(stream, &mut head, HEADER_LEN, stop)?;
    let header: [u8; HEADER_LEN] = head.try_into().map_err(|_| io::ErrorKind::InvalidData)?;
    let length = payload_len(&header)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "a packet that is too large"))?;
    let mut payload = Vec::new();
    read_exactly(stream, &mut payload, length, stop)?;
    Ok((header, payload))
}

/// The key of a stream from the secret of the pairing. Picture and sound have one of their own each.
pub fn stream_key(secret: &[u8], stream_id: u64) -> [u8; 32] {
    hkdf_sha512(secret, &format!("DataStream-Salt{stream_id}"), "DataStream-Output-Encryption-Key")
}

/// The port for the stream.
pub fn open(
    client: IpAddr,
    ciphers: Vec<(&'static str, Cipher)>,
    reporter: Reporter,
    host: Option<Arc<dyn ScreenHost>>,
    info: ScreenInfo,
    timeline: Arc<Timeline>,
    is_replaced: impl Fn() -> bool + Send + 'static,
) -> io::Result<TcpPort> {
    const FIRST_REPORT: Duration = Duration::from_secs(10);
    const NEXT_REPORTS: Duration = Duration::from_secs(60);
    // (a sender which connects again doesn't open a window again that somebody has closed)
    let mut is_refused = false;
    TcpPort::open(client, "screen stream", move |mut stream, stop| {
        if is_refused {
            return;
        }
        reporter.say("the sender has connected to the screen port");
        let mut analyzer = Analyzer::new(ciphers.clone());
        analyzer.set_timeline(timeline.clone());
        analyzer.set_sink(host.as_ref().and_then(|host| host.open(&reporter, &info)));
        let mut next_report = Instant::now() + FIRST_REPORT;
        let mut is_checked = false;
        let end = loop {
            match read_packet(&mut stream, stop) {
                Ok((header, payload)) => analyzer.packet(&header, payload),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break "it was closed".into(),
                Err(e) => break e.to_string(),
            }
            analyzer.take_lines().iter().for_each(|line| reporter.say(format!("screen: {line}")));
            is_refused = analyzer.is_unwatched || is_replaced();
            if is_refused {
                break if analyzer.is_unwatched { "nobody shows it" } else { "another sender plays" }.into();
            }
            if Instant::now() >= next_report {
                next_report = Instant::now() + NEXT_REPORTS;
                reporter.say(format!("screen so far: {}", analyzer.summary()));
                if !std::mem::replace(&mut is_checked, true) && !timeline.has_stream() {
                    reporter.say("SOUND: the phone has set up no sound for this screen yet");
                }
            }
        };
        reporter.tell(format!("screen: the stream is over ({end}). In all: {}", analyzer.summary()));
    })
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::airplay2::crypto::chacha_encrypt;
    use crate::test_fuzz::fuzz;

    /// H.264, High 4.0
    pub const AVCC: &[u8] =
        &[1, 100, 0, 40, 0xFF, 0xE1, 0, 5, 0x67, 100, 0, 40, 0xAC, 1, 0, 4, 0x68, 0xEE, 0x3C, 0x80];

    pub fn header(kind: u8, flags: u8, option: u8, length: usize) -> [u8; HEADER_LEN] {
        let mut header = [0; HEADER_LEN];
        header[..4].copy_from_slice(&(length as u32).to_le_bytes());
        (header[4], header[5], header[6]) = (kind, flags, option);
        header[16..20].copy_from_slice(&1920f32.to_le_bytes());
        header[20..24].copy_from_slice(&1080f32.to_le_bytes());
        header
    }

    pub fn frame(kind: u8, size: usize) -> Vec<u8> {
        let mut frame = (size as u32).to_be_bytes().to_vec();
        frame.push(kind);
        frame.resize(4 + size, 0x5A);
        frame
    }

    /// Encrypts as an AirPlay 2 sender does.
    pub fn sealed(secret: &[u8], stream_id: u64, counter: u64, frame: &[u8]) -> ([u8; HEADER_LEN], Vec<u8>) {
        let Cipher::ChaCha { key, .. } = Cipher::chacha(secret, stream_id, true) else { unreachable!() };
        let header = header(0, 0x10, 0, frame.len() + TAG_LEN);
        let mut data = frame.to_vec();
        let tag = chacha_encrypt(&key, &counter_nonce(counter), &header, &mut data);
        data.extend(tag);
        (header, data)
    }

    fn all_ciphers(secret: &[u8], stream_id: u64) -> Vec<(&'static str, Cipher)> {
        vec![
            ("AES", Cipher::aes(&[3; 16], stream_id)),
            ("ChaCha without the header", Cipher::chacha(secret, stream_id, false)),
            ("ChaCha", Cipher::chacha(secret, stream_id, true)),
        ]
    }

    #[test]
    fn aes_ctr_known_answer() {
        // NIST SP 800-38A, F.5.1
        let hex =
            |s: &str| (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..][..2], 16).unwrap()).collect();
        let key: Vec<u8> = hex("2b7e151628aed2a6abf7158809cf4f3c");
        let iv: Vec<u8> = hex("f0f1f2f3f4f5f6f7f8f9fafbfcfdfeff");
        let mut data: Vec<u8> = hex("6bc1bee22e409f96e93d7e117393172aae2d8a571e03ac9c9eb76fac45af8e51");
        let mut cipher = AesCtr::new(&key.try_into().unwrap(), &iv.try_into().unwrap());
        // (in parts of any size)
        let (first, rest) = data.split_at_mut(5);
        cipher.apply(first);
        cipher.apply(rest);
        let known: Vec<u8> = hex("874d6191b620e3261bef6864990db6ce9806f66b7970fdff8617187bb9fffdff");
        assert_eq!(data, known);
    }

    #[test]
    fn finds_the_encryption_of_airplay_2() {
        let mut analyzer = Analyzer::new(all_ciphers(&[9; 64], u64::MAX - 5));
        analyzer.packet(&header(1, 0, 0x16, AVCC.len()), AVCC.to_vec());
        for counter in 0..5 {
            let (header, data) = sealed(&[9; 64], u64::MAX - 5, counter, &frame(0x65, 300));
            analyzer.packet(&header, data);
            analyzer.packet(&super::tests::header(2, 0, 0, 0), Vec::new());
        }
        let lines = analyzer.take_lines().join("\n");
        assert!(
            lines.contains("H.264, profile 100, level 4.0, SPS valid, PPS valid, 1920 x 1080"),
            "{lines}"
        );
        assert!(lines.contains("DECRYPTED with ChaCha, packet 1: a valid frame, NAL types [5]"), "{lines}");
        let counts = &analyzer.counts;
        assert_eq!((counts.video, counts.key_frames, counts.decrypted, counts.frames), (5, 5, 5, 5));
        assert_eq!(counts.heartbeats, 5);
    }

    #[test]
    fn finds_the_old_encryption() {
        let ciphers = || {
            let mut ciphers = all_ciphers(&[9; 32], 77);
            ciphers.rotate_left(1);
            ciphers
        };
        let mut sender = Cipher::aes(&[3; 16], 77);
        let mut analyzer = Analyzer::new(ciphers());
        for size in [300, 7, 1000] {
            let mut data = frame(0x41, size);
            assert!(sender.decrypt(&[0; HEADER_LEN], &mut data));
            analyzer.packet(&header(0, 0, 0, data.len()), data);
        }
        assert_eq!((analyzer.counts.decrypted, analyzer.counts.frames), (3, 3));
        // with another key there is nothing
        let mut analyzer = Analyzer::new(vec![("AES", Cipher::aes(&[4; 16], 77))]);
        let mut data = frame(0x41, 300);
        Cipher::aes(&[3; 16], 77).decrypt(&[0; HEADER_LEN], &mut data);
        analyzer.packet(&header(0, 0, 0, data.len()), data);
        assert_eq!(analyzer.counts.decrypted, 0);
        assert!(analyzer.take_lines().join("").contains("can't be decrypted"));
    }

    #[test]
    fn h265() {
        let mut data = vec![0; 0x75];
        data[4..8].copy_from_slice(b"hvc1");
        for kind in [0xA0, 0xA1, 0xA2] {
            data.extend([kind, 0, 1, 0, 2, 0x40, 1]);
        }
        let info = parse_codec(&data).unwrap();
        assert_eq!((info.codec, info.complete), (Codec::H265, true), "{}", info.text);
        assert!(!parse_codec(&data[..0x78]).unwrap().complete);
        assert_eq!(frame_types(&[0, 0, 0, 2, 0x26, 1], Codec::H265), Some(vec![19]));
    }

    #[test]
    fn damaged_streams() {
        let (secret, id) = ([9; 64], 5);
        fuzz(1500, |random| {
            let mut analyzer = Analyzer::new(all_ciphers(&secret, id));
            for counter in 0..random.below(5) as u64 {
                let (head, data) = match random.below(3) {
                    0 => (header(1, 0, *random.pick(&[0x16, 0x1E, 0x56]), 9), random.damaged(AVCC)),
                    1 => sealed(&secret, id, counter, &random.damaged(&frame(0x65, 60))),
                    _ => (header(0, 0, 0, 9), random.bytes(200)),
                };
                let mut head = head.to_vec();
                if random.chance(3) {
                    random.damage(&mut head);
                }
                head.resize(HEADER_LEN, 0);
                let head: [u8; HEADER_LEN] = head.try_into().unwrap();
                assert!(payload_len(&head).is_none_or(|length| length <= MAX_PAYLOAD));
                analyzer.packet(&head, data);
            }
            assert!(analyzer.counts.frames <= analyzer.counts.video);
            assert!(analyzer.take_lines().len() < 20);
            let mut hevc = vec![0; 0x75];
            hevc[4..8].copy_from_slice(b"hvc1");
            hevc.extend([0xA0, 0, 1, 0, 2, 0x40, 1]);
            parse_codec(&random.damaged(&hevc));
            frame_types(&random.damaged(&frame(0x65, 20)), *random.pick(&[Codec::H264, Codec::H265]));
        });
    }
}
