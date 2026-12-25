//! The screen and its sound on one connection: the keys, the clock and the ports.

use super::describe::name_for_people;
use super::ending::Ending;
use super::fairplay::{KEY_MESSAGE_LEN, unwrap_key};
use super::log::Reporter;
use super::ntp::NtpClient;
use super::ports::TcpPort;
use super::screen::{self, Cipher, Gain, ScreenHost, ScreenInfo, session_key, stream_key};
use super::sound::{ScreenSound, Timeline};
use crate::airplay2::decoder::AudioFormat;
use crate::airplay2::plist::Plist;
use crate::airplay2::session::Ap2Session;
use crate::output::pipe::AudioPipe;
use crate::session::AudioHost;
use std::io;
use std::net::IpAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

pub const SCREEN_STREAM: i64 = 110;
pub const AUDIO_STREAM: i64 = 96;
/// A sender has one of each kind.
const MAX_STREAMS: usize = 4;

enum Ports {
    Screen { _data: TcpPort },
    Audio { _sound: ScreenSound, session: Option<Arc<Ap2Session>> },
}

/// Plays the sound of a screen as music is played, but its window has a volume of its own. (Only the
/// speakers follow it, as with the volume of the sender.)
struct ScreenAudio {
    audio: Arc<dyn AudioHost>,
    gain: Arc<Gain>,
}

impl AudioHost for ScreenAudio {
    fn speaker_gain(&self) -> f32 {
        self.audio.speaker_gain() * self.gain.get()
    }

    fn on_pcm(&self, samples: &[f32], sample_rate: u32, due_ns: i64) {
        self.audio.on_pcm(samples, sample_rate, due_ns);
    }

    fn on_flush(&self) {
        self.audio.on_flush();
    }

    fn play(&self, pipe: Arc<AudioPipe>) -> io::Result<JoinHandle<()>> {
        self.audio.play(pipe)
    }

    fn start_fill_ns(&self) -> i64 {
        self.audio.start_fill_ns()
    }

    fn resend_queue_packets(&self) -> usize {
        self.audio.resend_queue_packets()
    }
}

pub struct ScreenSession {
    reporter: Reporter,
    host: Option<Arc<dyn ScreenHost>>,
    key_message: Option<[u8; KEY_MESSAGE_LEN]>,
    /// from "ekey"
    aes_key: Option<[u8; 16]>,
    clock: Option<NtpClient>,
    timeline: Arc<Timeline>,
    /// that of the last picture, for the key of its sound
    screen_id: Option<u64>,
    streams: Vec<(i64, Ports)>,
    /// It knows whether the sender has said that it's about its screen.
    ending: Arc<Ending>,
    info: ScreenInfo,
    /// Whose screen or music is there: the last one's.
    current: Current,
}

/// The sender who plays something, for all connections of a receiver.
pub type Current = Arc<Mutex<Option<IpAddr>>>;

fn failed(reporter: &Reporter, e: &io::Error) -> u16 {
    reporter.say(format!("can't open a port: {e}"));
    500
}

impl ScreenSession {
    /// `host`: shows the screen; None: it's only checked.
    pub fn new(
        reporter: Reporter,
        host: Option<Arc<dyn ScreenHost>>,
        current: Current,
        ending: Arc<Ending>,
    ) -> Self {
        Self {
            reporter,
            host,
            key_message: None,
            aes_key: None,
            clock: None,
            timeline: Arc::default(),
            screen_id: None,
            streams: Vec::new(),
            info: ScreenInfo { ending: ending.clone(), ..ScreenInfo::default() },
            ending,
            current,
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
        let is_mirroring = setup.get("isScreenMirroringSession").as_bool() == Some(true);
        self.ending.begin(client, is_mirroring, &self.reporter);
        self.info.name = name_for_people(setup.get("name").as_str());
        if let Some(host) = self.host.as_ref().filter(|_| is_mirroring) {
            host.prepare();
        }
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
            Ok(clock) => {
                self.timeline = Arc::new(Timeline::new(clock.time()));
                self.clock.insert(clock).port()
            }
            Err(e) => {
                failed(&self.reporter, &e);
                0
            }
        }
    }

    /// The screen is there, or announced: the sound is that of the screen, too.
    pub fn is_active(&self) -> bool {
        self.ending.is_mirroring() || self.streams.iter().any(|(kind, _)| *kind == SCREEN_STREAM)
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
        // (the connection is about to end)
        if self.ending.by().is_some() {
            return Err(503);
        }
        if self.host.as_ref().is_some_and(|host| !host.is_there()) {
            self.reporter.say("PROBLEM: the screen can't be shown: the Tapline app doesn't run");
            return Err(503);
        }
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
        let current = self.current.clone();
        *current.lock().unwrap_or_else(PoisonError::into_inner) = Some(client);
        let is_replaced = move || {
            current.lock().unwrap_or_else(PoisonError::into_inner).is_some_and(|other| other != client)
        };
        let (reporter, host, timeline) = (self.reporter.clone(), self.host.clone(), self.timeline.clone());
        let port = screen::open(client, ciphers, reporter, host, self.info.clone(), timeline, is_replaced)
            .map_err(|e| failed(&self.reporter, &e))?;
        let answer = Plist::dict([("type", SCREEN_STREAM.into()), ("dataPort", port.port().into())]);
        self.screen_id = Some(id);
        self.add(SCREEN_STREAM, Ports::Screen { _data: port });
        Ok(answer)
    }

    /// The sound of the screen. `play`: None if there is no decoder for it, then it's only counted. The
    /// session which plays it is that of the receiver from now on; it has to be stopped with the stream.
    pub fn add_audio(
        &mut self,
        stream: &Plist,
        client: IpAddr,
        secret: Option<&[u8]>,
        play: Option<(AudioFormat, &Arc<dyn AudioHost>)>,
    ) -> Result<(Plist, Option<Arc<Ap2Session>>), u16> {
        let shared_key = <[u8; 32]>::try_from(stream.get("shk").as_data()).ok();
        let number = |name| stream.get(name).as_uint().map_or("?".into(), |value| value.to_string());
        let mut keys = Vec::new();
        keys.extend(shared_key.map(|key| ("the key of its SETUP", key)));
        if let Some(secret) = secret {
            let id = stream.get("streamConnectionID").as_uint();
            keys.extend(id.map(|id| ("the key of its stream", stream_key(secret, id))));
            keys.extend(self.screen_id.map(|id| ("the key of the picture", stream_key(secret, id))));
            keys.extend(secret.first_chunk().map(|key| ("the secret of the pairing", *key)));
        }
        self.reporter.say(format!(
            "the sound of the screen: {} (ct {}, audioFormat {}), {} Hz, {} frames per packet, {}; keys to try: {}",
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
            if play.is_some() { "it will be played" } else { "it can't be played" },
            keys.len()
        ));
        let format = play.map(|(format, _)| format);
        let session = play
            .map(|(format, audio)| {
                let audio = ScreenAudio { audio: audio.clone(), gain: self.info.gain.clone() };
                Ap2Session::fed(format, client, Arc::new(audio)).map(Arc::new)
            })
            .transpose()
            .map_err(|e| failed(&self.reporter, &e))?;
        let (timeline, reporter) = (self.timeline.clone(), self.reporter.clone());
        let sound = ScreenSound::open(client, keys, format, session.clone(), timeline, reporter)
            .map_err(|e| failed(&self.reporter, &e))?;
        let (data, control) = (sound.data_port(), sound.control_port());
        let mut answer = Plist::dict([("type", AUDIO_STREAM.into())]);
        if stream.has("streamConnections") {
            let port = |port: u16| Plist::dict([("streamConnectionKeyPort", port.into())]);
            answer.set("arrivalToRenderLatencyMs", 0);
            answer.set(
                "streamConnections",
                Plist::dict([
                    ("streamConnectionTypeRTP", port(data)),
                    ("streamConnectionTypeRTCP", port(control)),
                ]),
            );
        } else {
            answer.set("dataPort", data);
            answer.set("controlPort", control);
        }
        self.add(AUDIO_STREAM, Ports::Audio { _sound: sound, session: session.clone() });
        Ok((answer, session))
    }

    /// What there is, for the log.
    pub fn parts(&self) -> Vec<&'static str> {
        let of = |kind, name| self.streams.iter().any(|(known, _)| *known == kind).then_some(name);
        [of(SCREEN_STREAM, "picture"), of(AUDIO_STREAM, "sound")].into_iter().flatten().collect()
    }

    /// Who plays the sound.
    pub fn sound(&self) -> Option<Arc<Ap2Session>> {
        self.streams.iter().find_map(|(_, ports)| match ports {
            Ports::Audio { session, .. } => session.clone(),
            Ports::Screen { .. } => None,
        })
    }

    /// Ends the streams of a TEARDOWN; no kinds: all of them. True: it was only about streams of the screen.
    pub fn end(&mut self, kinds: &[i64]) -> bool {
        if kinds.is_empty() {
            self.streams.clear();
            self.clock = None;
            self.ending.mirroring_is_over();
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
