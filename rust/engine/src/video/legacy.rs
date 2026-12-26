//! Test 4: a receiver as UxPlay is one, an old Apple TV without AirPlay 2 music. It shows whether the old
//! way works with a sender when the new one doesn't.
//!
//! The records, answers and the pairing follow UxPlay (https://github.com/FDH2/UxPlay) and RustPlay
//! (https://github.com/alvarilloo/rustplay, crates/rx and crates/core/src/crypto/hap.rs), both GPL-3.0.

use super::describe::describe;
use super::displays;
use super::log::Reporter;
use super::ports::TcpPort;
use super::screen::AesCtr;
use super::session::{AUDIO_STREAM, SCREEN_STREAM, ScreenSession, stream_kinds};
use crate::airplay2::crypto::{Ed25519Key, sha512, x25519_generate, x25519_shared};
use crate::airplay2::fairplay_setup::handle_fairplay_setup;
use crate::airplay2::handler::{TxtRecords, hex};
use crate::airplay2::plist::Plist;
use crate::receiver::ReceiverConfig;
use crate::rtsp::{Request, Response};
use std::net::IpAddr;

pub const SOURCE_VERSION: &str = "220.68";
const PLIST_TYPE: &str = "application/x-apple-binary-plist";
const AUDIO_FORMATS: u64 = 0x3FF_FFFC;

fn features_text(config: &ReceiverConfig) -> String {
    let features = config.video.as_ref().map_or(0, |video| video.features);
    format!("0x{:X},0x{:X}", features as u32, features >> 32)
}

pub fn airplay_records(config: &ReceiverConfig) -> TxtRecords {
    vec![
        ("deviceid", config.identity.device_id()),
        ("features", features_text(config)),
        ("pw", "false".into()),
        ("flags", "0x4".into()),
        ("model", config.model.clone()),
        ("pk", config.identity.public_key_hex()),
        ("pi", config.identity.pi.clone()),
        ("srcvers", SOURCE_VERSION.into()),
        ("vv", "2".into()),
    ]
}

pub fn raop_records(config: &ReceiverConfig) -> TxtRecords {
    let mut records: TxtRecords = [
        ("ch", "2"),
        ("cn", "0,1,2,3"),
        ("da", "true"),
        ("et", "0,3,5"),
        ("vv", "2"),
        ("md", "0,1,2"),
        ("rhd", "5.6.0.0"),
        ("pw", "false"),
        ("sf", "0x4"),
        ("sr", "44100"),
        ("ss", "16"),
        ("sv", "false"),
        ("tp", "UDP"),
        ("txtvers", "1"),
        ("vs", SOURCE_VERSION),
        ("vn", "65537"),
    ]
    .map(|(key, value)| (key, value.to_owned()))
    .to_vec();
    records.extend([
        ("ft", features_text(config)),
        ("am", config.model.clone()),
        ("pk", config.identity.public_key_hex()),
    ]);
    records
}

fn encoded(records: &TxtRecords) -> Vec<u8> {
    let entry = |(key, value): &(&str, String)| {
        let entry = format!("{key}={value}");
        let entry = &entry.as_bytes()[..entry.len().min(255)];
        [&[entry.len() as u8], entry].concat()
    };
    records.iter().flat_map(entry).collect()
}

fn info(config: &ReceiverConfig, request: &Request) -> Plist {
    let query = Plist::from_binary(&request.body).unwrap_or_default();
    match query.get("qualifier").as_array().first().map(Plist::as_str) {
        Some("txtAirPlay") => return Plist::dict([("txtAirPlay", encoded(&airplay_records(config)).into())]),
        Some("txtRAOP") => return Plist::dict([("txtRAOP", encoded(&raop_records(config)).into())]),
        _ => {}
    }
    let of_types = |items: fn(i32) -> Plist| Plist::from([100, 101].map(items).to_vec());
    Plist::dict([
        ("deviceID", config.identity.device_id().into()),
        ("macAddress", config.identity.device_id().into()),
        ("pk", config.identity.signing_key().public_key().to_vec().into()),
        ("features", config.video.as_ref().map_or(0, |video| video.features).into()),
        ("name", config.name.as_str().into()),
        ("pi", config.identity.pi.as_str().into()),
        ("vv", 2.into()),
        ("statusFlags", 0x44.into()),
        ("keepAliveLowPower", true.into()),
        ("keepAliveSendStatsAsBody", true.into()),
        ("sourceVersion", SOURCE_VERSION.into()),
        ("model", config.model.as_str().into()),
        ("initialVolume", (-30.).into()),
        (
            "audioLatencies",
            of_types(|kind| {
                Plist::dict([
                    ("type", kind.into()),
                    ("audioType", "default".into()),
                    ("inputLatencyMicros", 0.into()),
                    ("outputLatencyMicros", 0.into()),
                ])
            }),
        ),
        (
            "audioFormats",
            of_types(|kind| {
                Plist::dict([
                    ("type", kind.into()),
                    ("audioInputFormats", AUDIO_FORMATS.into()),
                    ("audioOutputFormats", AUDIO_FORMATS.into()),
                ])
            }),
        ),
        ("displays", displays(&config.identity.psi)),
    ])
}

/// Between the two steps of pair-verify: our key, theirs, their long-term key, the cipher after our signature.
type Verifying = ([u8; 32], [u8; 32], [u8; 32], AesCtr);

/// The pairing before HomeKit: raw keys, without a PIN.
struct OldPairing {
    key: Ed25519Key,
    verifying: Option<Verifying>,
    offered: Option<[u8; 32]>,
    secret: Option<[u8; 32]>,
}

impl OldPairing {
    fn new(key: Ed25519Key) -> Self {
        Self { key, verifying: None, offered: None, secret: None }
    }

    fn setup(&self, body: &[u8]) -> Option<Vec<u8>> {
        (body.len() == 32).then(|| self.key.public_key().to_vec())
    }

    fn verify(&mut self, body: &[u8]) -> Option<Vec<u8>> {
        match (body.first()?, body.len()) {
            (1, 68) => {
                let theirs: [u8; 32] = body[4..36].try_into().ok()?;
                let long_term: [u8; 32] = body[36..].try_into().ok()?;
                let (private, ours) = x25519_generate();
                let shared = x25519_shared(&private, &theirs)?;
                let part = |label: &[u8]| {
                    let hash = sha512(&[label, &shared]);
                    std::array::from_fn(|i| hash[i])
                };
                let mut cipher = AesCtr::new(&part(b"Pair-Verify-AES-Key"), &part(b"Pair-Verify-AES-IV"));
                let mut signature = self.key.sign(&[ours, theirs].concat());
                cipher.apply(&mut signature);
                self.verifying = Some((ours, theirs, long_term, cipher));
                (self.offered, self.secret) = (Some(shared), None);
                Some([&ours[..], &signature].concat())
            }
            (0, 68) => {
                let (ours, theirs, long_term, mut cipher) = self.verifying.take()?;
                let mut signature: [u8; 64] = body[4..].try_into().ok()?;
                cipher.apply(&mut signature);
                if !Ed25519Key::verify(&long_term, &[theirs, ours].concat(), &signature) {
                    return None;
                }
                self.secret = self.offered.take();
                Some(Vec::new())
            }
            _ => None,
        }
    }
}

/// One connection to the old receiver.
pub struct LegacyConnection {
    pairing: OldPairing,
    screen: ScreenSession,
    events: Option<TcpPort>,
}

impl LegacyConnection {
    pub fn new(config: &ReceiverConfig, reporter: Reporter) -> Self {
        Self {
            pairing: OldPairing::new(config.identity.signing_key()),
            screen: ScreenSession::new(
                reporter,
                config.video.as_ref().and_then(|video| video.screen.clone()),
                Default::default(),
                Default::default(),
            ),
            events: None,
        }
    }

    pub fn handle(&mut self, config: &ReceiverConfig, request: &Request, client: IpAddr) -> Response {
        let mut response = Response::default();
        response.headers.set("Server", format!("AirTunes/{SOURCE_VERSION}"));
        let cseq = request.headers.get("CSeq");
        if !cseq.is_empty() {
            response.headers.set("CSeq", cseq);
            response.headers.set("Audio-Jack-Status", "connected; type=digital");
        }
        if let Err(status) = self.answer(config, request, client, &mut response) {
            response.status = status;
        }
        response
    }

    fn answer(
        &mut self,
        config: &ReceiverConfig,
        request: &Request,
        client: IpAddr,
        response: &mut Response,
    ) -> Result<(), u16> {
        let bytes = |body: Option<Vec<u8>>| body.ok_or(470u16);
        let path = request.path();
        match &*request.method {
            "GET" if path == "/info" => response.set_body(PLIST_TYPE, info(config, request).to_binary()),
            "POST" => {
                let body = match path {
                    "/pair-setup" => bytes(self.pairing.setup(&request.body))?,
                    "/pair-verify" => bytes(self.pairing.verify(&request.body))?,
                    "/fp-setup" => {
                        self.screen.read_fairplay(&request.body);
                        handle_fairplay_setup(&request.body).ok_or(400u16)?
                    }
                    // feedback, audioMode, ...
                    _ => return Ok(()),
                };
                response.set_body("application/octet-stream", body);
            }
            "OPTIONS" => response
                .headers
                .set("Public", "SETUP, RECORD, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER"),
            "SETUP" => {
                let answer = self.setup(request, client)?;
                response.set_body(PLIST_TYPE, answer.to_binary());
            }
            "RECORD" => response.headers.set("Audio-Latency", "11025"),
            "GET_PARAMETER" => {
                if String::from_utf8_lossy(&request.body).contains("volume") {
                    response.set_body("text/parameters", b"volume: -20.000000\r\n".to_vec());
                }
            }
            "SET_PARAMETER" | "FLUSH" | "PUT" => {}
            "TEARDOWN" => {
                let kinds = Plist::from_binary(&request.body).map(|t| stream_kinds(&t)).unwrap_or_default();
                self.screen.end(&kinds);
                if kinds.is_empty() {
                    self.events = None;
                    response.headers.set("Connection", "close");
                }
            }
            _ => return Err(501),
        }
        Ok(())
    }

    fn setup(&mut self, request: &Request, client: IpAddr) -> Result<Plist, u16> {
        let setup = Plist::from_binary(&request.body).filter(Plist::is_dict).ok_or(400u16)?;
        let mut answer = Plist::dict([]);
        // (the first one has the keys)
        if setup.has("ekey") || !setup.has("streams") {
            let timing_port = self.screen.begin(&setup, client);
            let events = TcpPort::sink(client, self.screen.reporter().clone()).map_err(|_| 500u16)?;
            answer.set("timingPort", timing_port);
            answer.set("eventPort", events.port());
            self.events = Some(events);
        }
        let mut streams = Vec::new();
        for stream in setup.get("streams").as_array().iter().take(4) {
            streams.push(match stream.get("type").as_int() {
                Some(SCREEN_STREAM) => {
                    let secret = self.pairing.secret;
                    self.screen.add_screen(stream, client, secret.as_ref().map(<[u8; 32]>::as_slice))?
                }
                Some(AUDIO_STREAM) => self.screen.add_audio(stream, client, None, None)?.0,
                _ => {
                    self.screen.reporter().say(format!("an unknown kind of stream: {}", describe(stream)));
                    return Err(501);
                }
            });
        }
        if setup.has("streams") {
            answer.set("streams", streams);
        }
        Ok(answer)
    }
}

/// The name of the _raop service.
pub fn raop_name(config: &ReceiverConfig) -> String {
    format!("{}@{}", hex(&config.identity.hw_address, ""), config.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fuzz::fuzz;

    /// The sender's side.
    fn verify_as_sender(pairing: &mut OldPairing, damage: bool) -> Option<[u8; 32]> {
        let long_term = Ed25519Key::generate();
        let (private, public) = x25519_generate();
        let answer = pairing.verify(&[&[1, 0, 0, 0], &public[..], &long_term.public_key()].concat()).unwrap();
        let theirs: [u8; 32] = answer[..32].try_into().unwrap();
        let shared = x25519_shared(&private, &theirs).unwrap();
        let part = |label: &[u8]| std::array::from_fn(|i| sha512(&[label, &shared])[i]);
        let mut cipher = AesCtr::new(&part(b"Pair-Verify-AES-Key"), &part(b"Pair-Verify-AES-IV"));
        let mut signature: [u8; 64] = answer[32..].try_into().unwrap();
        cipher.apply(&mut signature);
        assert!(Ed25519Key::verify(&pairing.key.public_key(), &[theirs, public].concat(), &signature));
        let mut proof = long_term.sign(&[public, theirs].concat());
        cipher.apply(&mut proof);
        proof[0] ^= u8::from(damage);
        let done = pairing.verify(&[&[0, 0, 0, 0], &proof[..]].concat());
        assert_eq!(done, (!damage).then(Vec::new));
        assert_eq!(pairing.secret, (!damage).then_some(shared));
        pairing.secret
    }

    #[test]
    fn old_pairing() {
        let mut pairing = OldPairing::new(Ed25519Key::generate());
        assert_eq!(pairing.setup(&[1; 32]).unwrap(), pairing.key.public_key());
        assert_eq!(pairing.setup(&[1; 31]), None);
        // the second step without the first
        assert_eq!(pairing.verify(&[0; 68]), None);
        assert!(verify_as_sender(&mut pairing, false).is_some());
        assert!(verify_as_sender(&mut pairing, true).is_none());
        fuzz(200, |random| {
            let body = random.damaged(&[&[1, 0, 0, 0], &[9u8; 64][..]].concat());
            pairing.setup(&body);
            pairing.verify(&body);
            pairing.verify(&random.damaged(&[0; 68]));
            assert_eq!(pairing.secret, None);
        });
    }
}
