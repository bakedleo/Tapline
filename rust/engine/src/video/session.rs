//! The screen and its sound on one connection: the keys, the clock and the ports.

use super::fairplay::{KEY_MESSAGE_LEN, unwrap_key};
use super::log::Reporter;
use super::ntp::NtpClient;
use super::ports::{CountingPort, TcpPort};
use super::screen::{self, Cipher, ScreenHost, session_key};
use crate::airplay2::plist::Plist;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;

pub const SCREEN_STREAM: i64 = 110;
pub const AUDIO_STREAM: i64 = 96;
/// A sender has one of each kind.
const MAX_STREAMS: usize = 4;

enum Ports {
    Screen { _data: TcpPort },
    Audio { _data: CountingPort, _control: CountingPort },
}

pub struct ScreenSession {
    reporter: Reporter,
    host: Option<Arc<dyn ScreenHost>>,
    key_message: Option<[u8; KEY_MESSAGE_LEN]>,
    /// from "ekey"
    aes_key: Option<[u8; 16]>,
    clock: Option<NtpClient>,
    streams: Vec<(i64, Ports)>,
    /// the sender has said that it's about its screen
    is_mirroring: bool,
}

fn failed(reporter: &Reporter, e: &io::Error) -> u16 {
    reporter.say(format!("can't open a port: {e}"));
    500
}

impl ScreenSession {
    /// `host`: shows the screen; None: it's only checked.
    pub fn new(reporter: Reporter, host: Option<Arc<dyn ScreenHost>>) -> Self {
        Self {
            reporter,
            host,
            key_message: None,
            aes_key: None,
            clock: None,
            streams: Vec::new(),
            is_mirroring: false,
        }
    }

    pub fn reporter(&self) -> &Reporter {
        &self.reporter
    }

    /// A request to /fp-setup.
    pub fn read_fairplay(&mut self, body: &[u8]) {
        if let Ok(message) = body.try_into() {
            self.key_message = Some(message);
        }
    }

    /// The first SETUP. Gives the port of our side of the clock, 0 if there is none.
    pub fn begin(&mut self, setup: &Plist, client: IpAddr) -> u16 {
        self.is_mirroring = setup.get("isScreenMirroringSession").as_bool() == Some(true);
        if setup.has("ekey") {
            let ekey = <[u8; 72]>::try_from(setup.get("ekey").as_data()).ok();
            self.aes_key =
                self.key_message.as_ref().zip(ekey).and_then(|(message, ekey)| unwrap_key(message, &ekey));
            let result = match (&self.aes_key, &self.key_message) {
                (Some(_), _) => "unwrapped",
                (None, None) => "not usable: there was no FairPlay handshake",
                (None, _) => "not usable: it doesn't have 72 bytes, or an unknown mode",
            };
            self.reporter.say(format!("FairPlay key (ekey): {result}"));
        }
        self.clock = None;
        if setup.get("timingProtocol").as_str() != "NTP" {
            return 0;
        }
        let port = setup.get("timingPort").as_uint().and_then(|port| u16::try_from(port).ok()).unwrap_or(0);
        if port == 0 {
            self.reporter.say("the sender wants NTP, but tells no port for it");
            return 0;
        }
        match NtpClient::start(client, port, self.reporter.clone()) {
            Ok(clock) => self.clock.insert(clock).port(),
            Err(e) => {
                failed(&self.reporter, &e);
                0
            }
        }
    }

    /// The screen is there, or announced: the sound is that of the screen, too.
    pub fn is_active(&self) -> bool {
        self.is_mirroring || self.streams.iter().any(|(kind, _)| *kind == SCREEN_STREAM)
    }

    fn add(&mut self, kind: i64, ports: Ports) {
        self.streams.retain(|(other, _)| *other != kind);
        self.streams.truncate(MAX_STREAMS - 1);
        self.streams.push((kind, ports));
    }

    /// `secret`: of the pairing.
    pub fn add_screen(
        &mut self,
        stream: &Plist,
        client: IpAddr,
        secret: Option<&[u8]>,
    ) -> Result<Plist, u16> {
        let Some(id) = stream.get("streamConnectionID").as_uint() else {
            self.reporter.say("the screen stream has no streamConnectionID: it can't be decrypted");
            return Err(400);
        };
        let mut ciphers = Vec::new();
        if let Some(secret) = secret {
            ciphers.push(("ChaCha20-Poly1305 (AirPlay 2)", Cipher::chacha(secret, id, true)));
            ciphers.push(("ChaCha20-Poly1305, header not signed", Cipher::chacha(secret, id, false)));
        }
        if let Some(key) = &self.aes_key {
            if let Some(secret) = secret {
                ciphers.push(("AES-CTR (FairPlay and pairing)", Cipher::aes(&session_key(key, secret), id)));
            }
            ciphers.push(("AES-CTR (FairPlay)", Cipher::aes(key, id)));
        }
        let names = ciphers.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ");
        self.reporter
            .say(format!("a screen stream; keys to try: {}", if names.is_empty() { "none" } else { &names }));
        let port = screen::open(client, ciphers, self.reporter.clone(), self.host.clone())
            .map_err(|e| failed(&self.reporter, &e))?;
        let answer = Plist::dict([("type", SCREEN_STREAM.into()), ("dataPort", port.port().into())]);
        self.add(SCREEN_STREAM, Ports::Screen { _data: port });
        Ok(answer)
    }

    /// The sound of the screen: it's decrypted and counted, not played.
    pub fn add_audio(&mut self, stream: &Plist, client: IpAddr) -> Result<Plist, u16> {
        let key = <[u8; 32]>::try_from(stream.get("shk").as_data()).ok();
        let number = |name| stream.get(name).as_uint().map_or("?".into(), |value| value.to_string());
        self.reporter.say(format!(
            "the sound of the screen: {} (ct {}, audioFormat {}), {} Hz, {} frames per packet, {}",
            match stream.get("ct").as_int() {
                Some(1) => "PCM",
                Some(2) => "ALAC",
                Some(4) => "AAC",
                Some(8) => "AAC-ELD",
                _ => "an unknown format",
            },
            number("ct"),
            number("audioFormat"),
            number("sr"),
            number("spf"),
            if key.is_some() { "with a key" } else { "without a key" }
        ));
        let open = |name, key| CountingPort::open(client, self.reporter.clone(), name, key);
        let ports =
            open("sound of the screen", key).and_then(|data| Ok((data, open("control of the sound", None)?)));
        let (data, control) = ports.map_err(|e| failed(&self.reporter, &e))?;
        let mut answer = Plist::dict([("type", AUDIO_STREAM.into())]);
        if stream.has("streamConnections") {
            let port = |port: u16| Plist::dict([("streamConnectionKeyPort", port.into())]);
            answer.set("arrivalToRenderLatencyMs", 0);
            answer.set(
                "streamConnections",
                Plist::dict([
                    ("streamConnectionTypeRTP", port(data.port())),
                    ("streamConnectionTypeRTCP", port(control.port())),
                ]),
            );
        } else {
            answer.set("dataPort", data.port());
            answer.set("controlPort", control.port());
        }
        self.add(AUDIO_STREAM, Ports::Audio { _data: data, _control: control });
        Ok(answer)
    }

    /// Ends the streams of a TEARDOWN; no kinds: all of them. True: it was only about streams of the screen.
    pub fn end(&mut self, kinds: &[i64]) -> bool {
        if kinds.is_empty() {
            self.streams.clear();
            self.clock = None;
            self.is_mirroring = false;
            return false;
        }
        let is_ours = kinds.iter().all(|kind| self.streams.iter().any(|(known, _)| known == kind));
        self.streams.retain(|(kind, _)| !kinds.contains(kind));
        is_ours
    }
}

/// The kinds of the streams in a SETUP or TEARDOWN.
pub fn stream_kinds(plist: &Plist) -> Vec<i64> {
    plist.get("streams").as_array().iter().take(16).filter_map(|s| s.get("type").as_int()).collect()
}
