//! An AirPlay receiver: it listens for senders (RTSP), announces itself in the network, and has at
//! most one audio session, the one of the last sender which started to play.

use crate::airplay1::crypto::{
    AirportKey, AudioKey, DigestResult, base64_decode, base64_encode, check_digest,
};
use crate::airplay1::session::{Ap1Params, Ap1Session, StreamFormat};
use crate::airplay2::crypto::{Ed25519Key, random_bytes};
use crate::airplay2::handler::{
    Ap2Connection, Ap2Host, Ap2Service, RemoteCommand, TxtRecords, create_uuid, hex,
};
use crate::airplay2::home::Controller;
use crate::airplay2::secure_channel::{SecureChannel, Side};
use crate::airplay2::session::Ap2Session;
use crate::dmap::TrackInfo;
use crate::dnssd::{Announcement, resolve_port, since_goodbye};
use crate::net::{peer_address, remember_scope, wake_and_join};
use crate::rtsp::{ReadError, Request, Response, RtspStream};
use crate::session::{AudioHost, AudioSession};
use crate::video::VideoConfig;
use crate::video::app::{Answer, Reverse};
use crate::video::requests::{VideoConnection, VideoReceiver};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

/// A build with another name (see `edition.rs` of tapline-ipc) has others: a simulated sender of a test mustn't
/// reach the Tapline that is installed on the same PC, nor the other way round.
const PORTS: std::ops::RangeInclusive<u16> =
    if option_env!("TAPLINE_TEST_PRODUCT").is_some() { 17000..=17100 } else { 5000..=6000 };
const MAX_CONNECTIONS: usize = 16;
const MAX_CONNECTIONS_PER_ADDRESS: usize = 6;
/// An app with a video has several at the same time.
const MAX_VIDEO_CONNECTIONS_PER_ADDRESS: usize = 12;
const MUTE_DB: f64 = -144.;

/// Who the receiver is for the senders. It has to stay the same.
#[derive(Clone)]
pub struct Identity {
    pub hw_address: [u8; 6],
    /// Ed25519, private
    pub key: [u8; 32],
    pub pi: String,
    pub psi: String,
}

impl Identity {
    pub fn generate() -> Self {
        let mut hw_address = random_bytes();
        hw_address[0] = 0;
        Self { hw_address, key: random_bytes(), pi: create_uuid(), psi: create_uuid() }
    }

    pub fn device_id(&self) -> String {
        hex(&self.hw_address, ":")
    }

    pub fn signing_key(&self) -> Ed25519Key {
        Ed25519Key::from_private(&self.key)
    }

    pub fn public_key_hex(&self) -> String {
        hex(&self.signing_key().public_key(), "").to_ascii_lowercase()
    }
}

#[derive(Clone)]
pub struct ReceiverConfig {
    pub name: String,
    pub identity: Identity,
    /// Empty: none is announced.
    pub manufacturer: String,
    /// e.g. "AudioAccessory5,1"
    pub model: String,
    pub airplay1: bool,
    pub airplay2: bool,
    /// empty: none
    pub password: String,
    /// The devices of the Apple Home it's in; None: it can't be added to one.
    pub home: Option<Vec<Controller>>,
    /// Other Apple devices see and control what an AirPlay 2 sender plays here.
    pub relay: bool,
    /// For the video experiment. None: a receiver for music.
    pub video: Option<VideoConfig>,
}

/// The sender which can be controlled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Remote {
    /// AirPlay 1: a service of the sender
    Dacp { id: String, active_remote: String, client: IpAddr },
    /// AirPlay 2: the event channel
    EventChannel { client: IpAddr },
}

pub struct Cover {
    /// "image/jpeg" or "image/png"
    pub mime: &'static str,
    pub data: Vec<u8>,
}

/// What the receiver tells its owner. The calls come from its threads, which wait meanwhile.
pub trait ReceiverEvents: AudioHost {
    /// The receiver can be found in the network, or not.
    fn published(&self, result: io::Result<()>);
    fn track_changed(&self, track: TrackInfo);
    fn cover_changed(&self, cover: Option<Cover>);
    /// The sender which can be controlled now; none: not any more.
    fn remote_changed(&self, remote: Option<&Remote>);
    /// The sender has set its volume, in 1/1000 dB.
    fn volume_changed(&self, milli_db: i64);
    /// The Apple Home has changed: for the configuration of the next start.
    fn home_changed(&self, controllers: Vec<Controller>);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    /// seconds; 0: unknown
    pub duration: u32,
    pub position: u32,
}

struct Current {
    session: Arc<dyn AudioSession>,
    owner: u64,
}

#[derive(Default)]
struct State {
    current: Option<Current>,
    duration: u32,
    /// at the last progress message
    position: u32,
    remote: Option<Remote>,
    /// the port of the DACP service
    dacp_port: Option<u16>,
    /// the sender of the last session, and its connection
    last_client: Option<IpAddr>,
    last_owner: u64,
    sender_details: String,
}

struct Timeouts {
    first_request: Duration,
    idle: Duration,
    /// a paired AirPlay 2 sender posts /feedback every 2 s
    idle_airplay2: Duration,
}

struct Shared {
    config: Arc<ReceiverConfig>,
    events: Arc<dyn ReceiverEvents>,
    rsa: AirportKey,
    airplay2: Ap2Service,
    video: Option<VideoReceiver>,
    timeouts: Timeouts,
    state: Mutex<State>,
    /// one request at a time
    requests: Mutex<()>,
    volume: AtomicI64,
    stop: Arc<AtomicBool>,
    /// the connections: id, address of the sender
    peers: Mutex<Vec<(u64, IpAddr)>>,
    last_connection: AtomicU64,
    /// the thread which announces the receiver
    publisher: OnceLock<Thread>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Short and printable, for the log and the bug reports.
fn printable(text: &str, max: usize) -> String {
    text.chars().take(max).map(|c| if c == ' ' || c.is_ascii_graphic() { c } else { ' ' }).collect()
}

/// The number after a key like "seq=".
fn number_after(text: &str, key: &str) -> Option<u32> {
    let rest = &text[text.find(key)? + key.len()..];
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// The value of a "key: value" line.
fn line_value<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    body.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim().eq_ignore_ascii_case(key).then(|| value.trim())
    })
}

/// "start/current/end" in RTP time: the duration and the position in seconds.
fn parse_progress(text: &str, sample_rate: u32) -> Option<(u32, u32)> {
    let values: Vec<u64> = text.split('/').map(|v| v.trim().parse().ok()).collect::<Option<_>>()?;
    let [start, current, end] = values[..] else { return None };
    // (some apps send them the wrong way round, e.g. SoundCloud)
    let (start, current) = if end >= start && start > current { (current, start) } else { (start, current) };
    let seconds = |frames: u64| u32::try_from(frames / u64::from(sample_rate)).unwrap_or(u32::MAX);
    (start <= current && current <= end && sample_rate > 0)
        .then(|| (seconds(end - start), seconds(current - start)))
}

struct Announce {
    format: Option<StreamFormat>,
    key: Option<AudioKey>,
}

/// One connection of a sender.
struct Connection {
    id: u64,
    client: IpAddr,
    local: IpAddr,
    airplay2: Option<Ap2Connection>,
    nonce: String,
    announce: Option<Announce>,
    session: Option<Arc<Ap1Session>>,
    video: Option<VideoConnection>,
    /// after the response we are the one who sends requests
    reverse: Option<Reverse>,
    close: bool,
}

type Status = Result<(), u16>;

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    fn owns_session(&self, connection: u64) -> bool {
        self.state().current.as_ref().is_some_and(|current| current.owner == connection)
    }

    /// Nobody plays, and the connection is that of the last sender.
    fn is_paused_player(&self, connection: u64) -> bool {
        self.state().current.is_none() && self.airplay2.player().is_some_and(|(owner, _)| owner == connection)
    }

    /// The connection of a sender in a pause: it may be silent for a long time.
    fn is_paused(&self, connection: u64) -> bool {
        let session = {
            let state = self.state();
            state.current.as_ref().filter(|c| c.owner == connection).map(|c| c.session.clone())
        };
        session.map_or_else(|| self.is_paused_player(connection), |session| session.is_paused())
    }

    fn set_remote(&self, remote: Remote) {
        {
            let mut state = self.state();
            if state.remote.as_ref() == Some(&remote) {
                return;
            }
            state.remote = Some(remote.clone());
            state.dacp_port = None;
        }
        self.events.remote_changed(Some(&remote));
    }

    /// The session of another sender: the track info of the one before doesn't belong to it (it may
    /// send none).
    fn begin_session(&self, client: IpAddr) {
        let previous = self.state().last_client.replace(client);
        if previous.is_some_and(|previous| previous != client) {
            self.events.track_changed(TrackInfo::default());
            self.events.cover_changed(None);
        }
    }

    fn replace_session(&self, new: Option<Current>) {
        let previous = {
            let mut state = self.state();
            if let Some(new) = &new
                && std::mem::replace(&mut state.last_owner, new.owner) != new.owner
            {
                // its own progress comes with its metadata
                (state.duration, state.position) = (0, 0);
            }
            std::mem::replace(&mut state.current, new)
        };
        if let Some(previous) = previous {
            previous.session.flush();
            previous.session.stop();
        }
    }

    // --- requests ---

    fn handle(&self, connection: &mut Connection, request: &Request) -> Response {
        let _one_at_a_time = lock(&self.requests);
        let Some(video) = &self.video else { return self.handle_music(connection, request) };
        let id = connection.id;
        let mut log = connection.video.take().unwrap_or_else(|| video.connection(id));
        log.request(request);
        let mut refused = Response::default();
        let answer = if VideoReceiver::is_for_videos(request)
            && let Err(status) = self.check_password(connection, request, &mut refused)
        {
            refused.status = status;
            refused.headers.set("CSeq", request.headers.get("CSeq"));
            Some(Answer { response: refused, reverse: None })
        } else {
            video.handle(&mut log, request, connection.client)
        };
        let response = match answer {
            Some(answer) if answer.response.status == 401 => answer.response,
            Some(answer) => {
                connection.reverse = answer.reverse;
                if let Some(airplay2) = &mut connection.airplay2 {
                    if request.path() == "/action" {
                        airplay2.offer_action(&request.body);
                    } else if let Some(url) = video.without_reverse(request) {
                        airplay2.play_old(url);
                    }
                }
                answer.response
            }
            None => self.handle_music(connection, request),
        };
        log.response(request, &response);
        connection.video = Some(log);
        response
    }

    fn handle_music(&self, connection: &mut Connection, request: &Request) -> Response {
        let mut response = Response::default();
        response.headers.set("CSeq", request.headers.get("CSeq"));
        response.headers.set("Audio-Jack-Status", "connected; type=analog");
        response.headers.set("Server", "AirTunes/105.1");

        if self.config.airplay2 {
            let id = connection.id;
            let airplay2 = connection.airplay2.get_or_insert_with(|| self.airplay2.connection(id));
            if self.airplay2.accepts(airplay2, request) {
                let volume_db = self.volume.load(Relaxed) as f64 / 1000.;
                let addresses = (connection.client, connection.local);
                self.airplay2.handle(airplay2, request, addresses, volume_db, &mut response);
                return response;
            }
        }
        self.answer_challenge(connection, request, &mut response);
        if let Err(status) = self.handle_airplay1(connection, request, &mut response) {
            response.status = status;
        }
        response
    }

    /// Proves to have the key of an AirPort Express.
    fn answer_challenge(&self, connection: &Connection, request: &Request, response: &mut Response) {
        let challenge = base64_decode(request.headers.get("Apple-Challenge")).unwrap_or_default();
        // (it has 16 bytes)
        if challenge.is_empty() || challenge.len() > 32 {
            return;
        }
        let mut answer = challenge;
        match connection.local {
            IpAddr::V4(ip) => answer.extend(ip.octets()),
            IpAddr::V6(ip) => answer.extend(ip.octets()),
        }
        answer.extend(self.config.identity.hw_address);
        answer.resize(answer.len().max(32), 0);
        if let Some(signature) = self.rsa.sign(&answer) {
            response.headers.set("Apple-Response", base64_encode(&signature));
        }
    }

    fn check_password(
        &self,
        connection: &mut Connection,
        request: &Request,
        response: &mut Response,
    ) -> Status {
        let ReceiverConfig { password, name: realm, .. } = &*self.config;
        let is_paired = connection.airplay2.as_ref().is_some_and(Ap2Connection::is_paired);
        // (AirPlay 2 senders may ask for the options before they pair)
        let is_open = self.config.airplay2 && request.method == "OPTIONS";
        if password.is_empty() || is_paired || is_open {
            return Ok(());
        }
        // The nonce belongs to the connection: a captured answer can't be used on another one.
        let result = check_digest(
            request.headers.get("Authorization"),
            &request.method,
            &request.target,
            password,
            realm,
            &connection.nonce,
        );
        if result == DigestResult::Ok {
            return Ok(());
        }
        if connection.nonce.is_empty() {
            connection.nonce = hex(&random_bytes::<16>(), "");
        }
        let stale = if result == DigestResult::Stale { ", stale=true" } else { "" };
        let challenge = format!("Digest realm=\"{realm}\", nonce=\"{}\"{stale}", connection.nonce);
        response.headers.set("WWW-Authenticate", challenge);
        Err(401)
    }

    /// What a sender asks for, in which order: for bug reports. Without the track info and covers.
    fn log_request(connection: &Connection, request: &Request) {
        let content_type = request.content_type();
        let detail = match &*request.method {
            "OPTIONS" | "GET_PARAMETER" | "POST" | "GET" => return,
            "SET_PARAMETER" if content_type != "text/parameters" => return,
            "SET_PARAMETER" => {
                String::from_utf8_lossy(&request.body[..request.body.len().min(80)]).into_owned()
            }
            _ => request.headers.get("RTP-Info").to_owned(),
        };
        let (method, detail) = (printable(&request.method, 80), printable(&detail, 80));
        log::info!("RTSP: {method} on connection {} {detail}", connection.id);
    }

    fn handle_airplay1(
        &self,
        connection: &mut Connection,
        request: &Request,
        response: &mut Response,
    ) -> Status {
        self.check_password(connection, request, response)?;
        Self::log_request(connection, request);
        match &*request.method {
            "OPTIONS" => {
                let methods = if self.config.airplay2 {
                    "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, FLUSHBUFFERED, TEARDOWN, OPTIONS, POST, GET, PUT, GET_PARAMETER, SET_PARAMETER, SETPEERS, SETPEERSX, SETRATEANCHORTIME"
                } else {
                    "ANNOUNCE, SETUP, RECORD, PAUSE, FLUSH, TEARDOWN, OPTIONS, GET_PARAMETER, SET_PARAMETER, POST, GET"
                };
                response.headers.set("Public", methods);
            }
            "GET_PARAMETER" => {
                if String::from_utf8_lossy(&request.body).contains("olume") {
                    let db = self.volume.load(Relaxed) as f64 / 1000.;
                    response.set_body("text/parameters", format!("volume: {db:.6}\r\n").into_bytes());
                }
            }
            "SET_PARAMETER" => return self.set_parameter(connection, request),
            "ANNOUNCE" => return self.announce(connection, request),
            "SETUP" => return self.setup(connection, request, response),
            "RECORD" => response.headers.set("Audio-Latency", "6174"),
            "FLUSH" => {
                response.headers.set("RTP-Info", "rtptime=0");
                let session = connection.session.as_ref().filter(|_| self.owns_session(connection.id));
                // (0: everything)
                let seq = number_after(request.headers.get("RTP-Info"), "seq=").filter(|&seq| seq != 0);
                session.ok_or(455u16)?.flush_until(seq.map(|seq| seq as u16));
            }
            "TEARDOWN" => {
                response.headers.set("Connection", "close");
                connection.close = true;
                self.end_airplay1(connection);
            }
            _ => {}
        }
        Ok(())
    }

    fn announce(&self, connection: &mut Connection, request: &Request) -> Status {
        if !self.config.airplay1 {
            // (AirPlay 2 senders look for the _raop service, too: it's announced nevertheless)
            log::info!("AirPlay 1 is switched off: refused a session from {}", connection.client);
            return Err(403);
        }
        let sdp = String::from_utf8_lossy(&request.body);
        let attribute = |key: &str| {
            sdp.lines().find_map(|line| {
                let (name, value) = line.trim().strip_prefix("a=")?.split_once(':')?;
                name.eq_ignore_ascii_case(key).then(|| value.trim())
            })
        };
        // a key which can't be decrypted must not result in an unencrypted session
        let key = match attribute("rsaaeskey").filter(|key| !key.is_empty()) {
            None => None,
            Some(sealed) => {
                let key = base64_decode(sealed).and_then(|sealed| self.rsa.decrypt(&sealed));
                let iv = attribute("aesiv").and_then(base64_decode);
                let (Some(Ok(key)), Some(Ok(iv))) = (key.map(TryInto::try_into), iv.map(TryInto::try_into))
                else {
                    log::error!("ANNOUNCE of {} with invalid encryption parameters", connection.client);
                    return Err(400);
                };
                Some(AudioKey { key, iv })
            }
        };
        let format = attribute("fmtp").and_then(StreamFormat::parse);
        connection.announce = Some(Announce { format, key });
        Ok(())
    }

    fn setup(&self, connection: &mut Connection, request: &Request, response: &mut Response) -> Status {
        let announce = connection.announce.as_ref().ok_or(455u16)?;
        let header = |name| request.headers.get(name);
        let agent = header("User-Agent");
        if !agent.is_empty() {
            self.sender_details(format!("AirPlay 1, {agent}"));
        }
        let port =
            number_after(header("Transport"), "control_port=").and_then(|port| u16::try_from(port).ok());
        let (Some(format), Some(remote_control_port)) = (announce.format, port) else {
            log::error!("SETUP of {} with unsupported parameters", connection.client);
            return Err(503);
        };
        // (without it the remote control of the sender before stays)
        let id = header("DACP-ID");
        if !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()) {
            let active_remote = header("Active-Remote").to_owned();
            self.set_remote(Remote::Dacp { id: id.to_owned(), active_remote, client: connection.client });
        }
        self.begin_session(connection.client);
        self.airplay2.forget_player();
        self.replace_session(None);

        let params = Ap1Params { client: connection.client, format, key: announce.key, remote_control_port };
        let audio: Arc<dyn AudioHost> = self.events.clone();
        let session = Arc::new(Ap1Session::start(params, audio).map_err(|e| {
            log::error!("can't start the audio session: {e}");
            503u16
        })?);
        let transport = format!(
            "RTP/AVP/UDP;unicast;mode=record;server_port={};control_port={};timing_port={}",
            session.server_port, session.control_port, session.timing_port
        );
        response.headers.set("Transport", transport);
        response.headers.set("Session", "DEADBEEF");
        connection.session = Some(session.clone());
        self.replace_session(Some(Current { session, owner: connection.id }));
        Ok(())
    }

    /// Only the connection which has set up the session ends it.
    fn end_airplay1(&self, connection: &mut Connection) {
        connection.announce = None;
        if connection.session.take().is_some() && self.owns_session(connection.id) {
            self.replace_session(None);
        }
    }

    fn set_parameter(&self, connection: &Connection, request: &Request) -> Status {
        // (also a sender whose stream has ended in a pause)
        let owner = self.owns_session(connection.id) || self.is_paused_player(connection.id);
        let need_session = || if owner { Ok(()) } else { Err(455u16) };
        let content_type = request.content_type();
        match &*content_type {
            "application/x-dmap-tagged" => {
                need_session()?;
                match TrackInfo::parse(&request.body) {
                    Some(track) if !request.body.is_empty() => self.events.track_changed(track),
                    _ => log::debug!("damaged track info"),
                }
            }
            "text/parameters" => {
                let body = String::from_utf8_lossy(&request.body);
                if let Some(volume) = line_value(&body, "volume") {
                    // (also accepted if nothing is played at all)
                    if !owner && self.state().current.is_some() {
                        return Err(455);
                    }
                    let db = volume.parse::<f64>().ok().filter(|db| db.is_finite()).ok_or(400u16)?;
                    let volume = (db.clamp(MUTE_DB, 0.) * 1000.).round() as i64;
                    self.volume.store(volume, Relaxed);
                    self.events.volume_changed(volume);
                } else if let Some(progress) = line_value(&body, "progress") {
                    need_session()?;
                    let mut state = self.state();
                    if let Some(current) = &state.current
                        && let Some(progress) = parse_progress(progress, current.session.sample_rate())
                    {
                        current.session.reset_progress();
                        (state.duration, state.position) = progress;
                    }
                }
            }
            "image/none" => {
                need_session()?;
                self.events.cover_changed(None);
            }
            "image/jpeg" | "image/png" => {
                need_session()?;
                if !request.body.is_empty() {
                    let mime = if content_type == "image/png" { "image/png" } else { "image/jpeg" };
                    self.events.cover_changed(Some(Cover { mime, data: request.body.clone() }));
                }
            }
            _ => log::debug!("unknown content type {}", printable(&content_type, 80)),
        }
        Ok(())
    }

    // --- connections ---

    fn serve(&self, stream: TcpStream, id: u64, client: IpAddr) {
        let Ok(local) = stream.local_addr() else { return };
        let Ok(mut stream) = RtspStream::new(stream, self.stop.clone()) else { return };
        let mut connection = Connection {
            id,
            client,
            local: local.ip(),
            airplay2: None,
            nonce: String::new(),
            announce: None,
            session: None,
            video: None,
            reverse: None,
            close: false,
        };
        let mut idle = self.timeouts.first_request;
        while !connection.close {
            match stream.wait(idle) {
                Ok(true) => {}
                // iTunes sends nothing for a long time while it plays (or is paused)
                Ok(false) if connection.session.is_some() && self.owns_session(id) => continue,
                Ok(false) if self.is_paused(id) => continue,
                Ok(false) => {
                    log::debug!("connection {id} is idle: closed");
                    break;
                }
                Err(_) => break,
            }
            let request = match stream.read_request() {
                Ok(request) => request,
                Err(ReadError::Closed) => break,
                Err(ReadError::Invalid(status)) => {
                    let mut response = Response::with_status(status);
                    response.headers.set("Connection", "close");
                    let _ = stream.write_response(&response, "");
                    break;
                }
            };
            let mut response = self.handle(&mut connection, &request);
            if request.headers.get("Connection").eq_ignore_ascii_case("close") {
                response.headers.set("Connection", "close");
                connection.close = true;
            }
            if stream.write_response(&response, &request.version).is_err() {
                break;
            }
            if let Some((video, reverse)) = self.video.as_ref().zip(connection.reverse.take()) {
                video.serve_reverse(&mut stream, &reverse, connection.video.as_ref());
                break;
            }
            if let Some(secret) = connection.airplay2.as_mut().and_then(Ap2Connection::take_encryption_secret)
            {
                // the answer to the pairing was the last thing in plain text
                if let Some(airplay2) = &connection.airplay2 {
                    stream.close_with(airplay2.closing());
                }
                stream.encrypt(SecureChannel::for_control(&secret, Side::Accessory));
                idle = self.timeouts.idle_airplay2;
            } else if idle == self.timeouts.first_request {
                idle = self.timeouts.idle;
            }
        }
        {
            let _one_at_a_time = lock(&self.requests);
            if let Some(airplay2) = &mut connection.airplay2 {
                self.airplay2.connection_closed(airplay2);
            }
            self.end_airplay1(&mut connection);
        }
        // (the receiver is free already)
        if connection.airplay2.is_some_and(|airplay2| airplay2.is_ended_here()) {
            stream.finish();
        }
    }

    fn accept(self: &Arc<Self>, stream: TcpStream, from: SocketAddr, id: u64) -> io::Result<()> {
        remember_scope(from);
        let address = from.ip();
        let mut peers = lock(&self.peers);
        let from_address = peers.iter().filter(|peer| peer.1 == address).count();
        let per_address = if self.video.is_some() {
            MAX_VIDEO_CONNECTIONS_PER_ADDRESS
        } else {
            MAX_CONNECTIONS_PER_ADDRESS
        };
        if peers.len() >= MAX_CONNECTIONS || from_address >= per_address {
            log::warn!("too many connections: refused one from {address}");
            return Ok(());
        }
        stream.set_nodelay(true)?;
        peers.push((id, address));
        drop(peers);

        let shared = self.clone();
        let thread = std::thread::Builder::new().name(format!("rtsp {id}")).spawn(move || {
            /// The connection is over, even if its thread panics.
            struct Leave<'a>(&'a Shared, u64);
            impl Drop for Leave<'_> {
                fn drop(&mut self) {
                    lock(&self.0.peers).retain(|peer| peer.0 != self.1);
                }
            }
            let _leave = Leave(&shared, id);
            shared.serve(stream, id, address);
        });
        match thread {
            Ok(thread) => {
                let mut threads = lock(&self.threads);
                threads.retain(|thread| !thread.is_finished());
                threads.push(thread);
                Ok(())
            }
            Err(e) => {
                lock(&self.peers).retain(|peer| peer.0 != id);
                Err(e)
            }
        }
    }

    // --- network announcement ---

    fn raop_records(&self) -> TxtRecords {
        let password = !self.config.password.is_empty();
        let mut records: TxtRecords = vec![
            ("txtvers", "1".into()),
            ("ch", "2".into()),
            ("cn", "0,1".into()),
            ("et", "0,1".into()),
            ("sv", "false".into()),
        ];
        if !password {
            records.push(("da", "true".into()));
        }
        records.extend([
            ("sr", "44100".into()),
            ("ss", "16".into()),
            ("pw", password.to_string()),
            ("vn", "3".into()),
            ("tp", "UDP".into()),
            ("md", "0,1,2".into()),
        ]);
        if !password {
            records.push(("vs", "130.14".into()));
        }
        records.extend([("sm", "false".into()), ("ek", "1".into())]);
        if self.config.airplay2 {
            for (key, value) in self.airplay2.raop_records() {
                match records.iter_mut().find(|(k, _)| *k == key) {
                    Some(record) => record.1 = value,
                    None => records.push((key, value)),
                }
            }
        }
        records
    }

    /// The services: names and records.
    fn services(&self) -> Vec<(String, TxtRecords)> {
        let ReceiverConfig { name, identity, .. } = &*self.config;
        if let Some(records) = self.video.as_ref().and_then(VideoReceiver::legacy_services) {
            return records;
        }
        let raop = format!("{}@{name}._raop._tcp.local", hex(&identity.hw_address, ""));
        let mut services = vec![(raop, self.raop_records())];
        if self.config.airplay2 {
            services.push((format!("{name}._airplay._tcp.local"), self.airplay2.announced_records()));
        }
        services
    }

    /// Sleeps in the thread of the announcement. False: the receiver stops.
    fn sleep(&self, time: Duration) -> bool {
        let end = Instant::now() + time;
        while !self.stop.load(Acquire) && Instant::now() < end {
            std::thread::park_timeout(end - Instant::now());
        }
        !self.stop.load(Acquire)
    }

    /// Announces a service with its own name. Right after a goodbye others in the network (a router which
    /// repeats the announcements for its other networks, for example) still answer for the name. Windows takes
    /// that for another device and adds a "(1)".
    fn announce_service(&self, name: &str, port: u16, records: &TxtRecords) -> io::Result<Announcement> {
        const QUIET: Duration = Duration::from_secs(3);
        const RETRIES: [Duration; 3] =
            [Duration::from_secs(5), Duration::from_secs(10), Duration::from_secs(20)];
        if let Some(rest) = since_goodbye(name).and_then(|since| QUIET.checked_sub(since)) {
            self.sleep(rest);
        }
        let mut retries = RETRIES.into_iter();
        loop {
            if self.stop.load(Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let service = Announcement::register(name, port, records)?;
            let Some(given) = service.renamed_from(name) else { return Ok(service) };
            let Some(wait) = retries.next() else {
                log::warn!("the name {name} is taken in the network, announced as {given}");
                return Ok(service);
            };
            log::info!("the name {name} isn't free yet, trying again in {} s", wait.as_secs());
            drop(service);
            self.sleep(wait);
        }
    }

    fn publish(&self, port: u16) -> io::Result<Vec<Published>> {
        let register = |(name, records): (String, TxtRecords)| {
            let service = self.announce_service(&name, port, &records)?;
            Ok(Published { name, records, service: Some(service) })
        };
        self.services().into_iter().map(register).collect()
    }

    /// Announces what has changed since.
    fn publish_changes(&self, port: u16, published: &mut [Published]) {
        for (published, (_, records)) in published.iter_mut().zip(self.services()) {
            if published.service.is_some() && published.records == records {
                continue;
            }
            // (Windows can't change a service: it has to say goodbye and to be announced again)
            drop(published.service.take());
            match self.announce_service(&published.name, port, &records) {
                Ok(service) => {
                    log::info!("announced again: {}", published.name);
                    published.service = Some(service);
                    published.records = records;
                }
                Err(_) if self.stop.load(Acquire) => return,
                Err(e) => log::warn!("can't announce \"{}\" again: {e}", self.config.name),
            }
        }
    }

    /// Announces the receiver until it's stopped.
    fn run_publisher(&self, port: u16) {
        /// The Home app asks several things in a row, and must not lose the receiver from its list meanwhile.
        const SETTLE_TIME: Duration = Duration::from_secs(10);
        const INTERVAL: Duration = Duration::from_secs(5);
        let _ = self.publisher.set(std::thread::current());
        let mut result = self.publish(port);
        for _ in 0..10 {
            if result.is_ok() || self.stop.load(Acquire) {
                break;
            }
            // the DNS service of Windows may not be up yet
            self.sleep(Duration::from_millis(500));
            result = self.publish(port);
        }
        if self.stop.load(Acquire) {
            return;
        }
        match &result {
            Ok(_) => log::info!("announced \"{}\" on port {port}", self.config.name),
            Err(e) => log::error!("can't announce \"{}\": {e}", self.config.name),
        }
        let (mut services, result) = match result {
            Ok(services) => (services, Ok(())),
            Err(e) => (Vec::new(), Err(e)),
        };
        self.events.published(result);
        while !self.stop.load(Acquire) {
            if services.iter().all(|published| published.service.is_some()) {
                std::thread::park();
            }
            if self.sleep(SETTLE_TIME) {
                self.publish_changes(port, &mut services);
                // (what has changed meanwhile, whose wake-ups are gone)
                if self.sleep(INTERVAL) {
                    self.publish_changes(port, &mut services);
                }
            }
        }
    }
}

struct Published {
    name: String,
    records: TxtRecords,
    /// None: it couldn't be announced again
    service: Option<Announcement>,
}

impl Ap2Host for Shared {
    fn announcement_changed(&self) {
        if let Some(publisher) = self.publisher.get() {
            publisher.unpark();
        }
    }

    fn session_started(&self, connection: u64, session: Arc<Ap2Session>) {
        self.begin_session(session.client());
        self.replace_session(Some(Current { session, owner: connection }));
    }

    fn session_ended(&self, session: &Arc<Ap2Session>) {
        let ended = {
            let mut state = self.state();
            let session: Arc<dyn AudioSession> = session.clone();
            let ended = state.current.take_if(|current| Arc::ptr_eq(&current.session, &session));
            if ended.is_some() {
                // (it may go on from here)
                state.position = state.position.saturating_add(session.progress_seconds());
            }
            ended
        };
        if let Some(ended) = ended {
            ended.session.flush();
        }
    }

    fn remote_control(&self, client: IpAddr, available: bool) {
        let remote = Remote::EventChannel { client };
        if available {
            self.set_remote(remote);
        } else if self.state().remote.take_if(|current| *current == remote).is_some() {
            // (else another sender has taken over in the meantime)
            self.events.remote_changed(None);
        }
    }

    fn sender_details(&self, details: String) {
        self.state().sender_details = printable(&details, 120);
    }

    fn home_changed(&self, controllers: Vec<Controller>) {
        self.events.home_changed(controllers);
    }

    fn has_session(&self) -> bool {
        self.state().current.is_some()
    }

    fn video_started(&self, is_mine: &dyn Fn() -> bool) {
        // (music raises the number before it's put in here)
        let previous = { self.state().current.take_if(|_| is_mine()) };
        if let Some(previous) = previous {
            previous.session.flush();
            previous.session.stop();
        }
    }
}

/// A running receiver; it stops when it's dropped.
pub struct Receiver {
    shared: Arc<Shared>,
    port: u16,
    listeners: Vec<(IpAddr, JoinHandle<()>)>,
    publisher: Option<JoinHandle<()>>,
}

impl Receiver {
    /// `volume`: in 1/1000 dB, 0 (loudest) to -144000 (mute)
    pub fn start(config: ReceiverConfig, events: Arc<dyn ReceiverEvents>, volume: i64) -> io::Result<Self> {
        let timeouts = Timeouts {
            first_request: Duration::from_secs(10),
            idle: Duration::from_secs(300),
            idle_airplay2: Duration::from_secs(60),
        };
        Self::start_with(config, events, volume, timeouts, true)
    }

    fn start_with(
        config: ReceiverConfig,
        events: Arc<dyn ReceiverEvents>,
        volume: i64,
        timeouts: Timeouts,
        announce: bool,
    ) -> io::Result<Self> {
        let config = Arc::new(config);
        let rsa = AirportKey::new()?;
        let shared = Arc::new_cyclic(|shared: &Weak<Shared>| Shared {
            airplay2: Ap2Service::new(config.clone(), shared.clone(), events.clone()),
            video: config.video.clone().map(|video| VideoReceiver::new(config.clone(), video)),
            config,
            events,
            rsa,
            timeouts,
            state: Mutex::default(),
            requests: Mutex::default(),
            volume: AtomicI64::new(volume),
            stop: Arc::default(),
            peers: Mutex::default(),
            last_connection: AtomicU64::new(0),
            publisher: OnceLock::new(),
            threads: Mutex::default(),
        });
        let listener = PORTS
            .into_iter()
            .find_map(|port| TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).ok())
            .ok_or(io::ErrorKind::AddrInUse)?;
        let port = listener.local_addr()?.port();
        let mut this = Self { shared: shared.clone(), port, listeners: Vec::new(), publisher: None };
        this.listen(listener, Ipv4Addr::LOCALHOST.into())?;
        // Windows announces the IPv6 addresses of the PC, too: senders try them first. (This socket
        // doesn't get IPv4, and a PC may have no IPv6.)
        match TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)) {
            Ok(listener) => this.listen(listener, Ipv6Addr::LOCALHOST.into())?,
            Err(e) => log::info!("no IPv6: {e}"),
        }
        if announce {
            let thread = std::thread::Builder::new().name("announcement".into());
            this.publisher = Some(thread.spawn(move || shared.run_publisher(port))?);
        }
        Ok(this)
    }

    fn listen(&mut self, listener: TcpListener, loopback: IpAddr) -> io::Result<()> {
        let shared = self.shared.clone();
        let thread = std::thread::Builder::new().name("rtsp listener".into()).spawn(move || {
            loop {
                let connection = listener.accept();
                if shared.stop.load(Acquire) {
                    return;
                }
                let id = shared.last_connection.fetch_add(1, Relaxed) + 1;
                if let Err(e) = connection.and_then(|(stream, from)| shared.accept(stream, from, id)) {
                    log::warn!("can't accept a connection: {e}");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        })?;
        self.listeners.push((loopback, thread));
        Ok(())
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// The sender whose session is the current one, or was the last one and which is still connected.
    pub fn client(&self) -> Option<IpAddr> {
        let session = self.session().map(|session| session.client());
        session.or_else(|| self.shared.airplay2.player().map(|(_, client)| client))
    }

    /// The sender is there, and has stopped playing (AirPlay 2).
    pub fn is_paused(&self) -> bool {
        match self.session() {
            Some(session) => session.is_paused(),
            None => self.shared.airplay2.player().is_some(),
        }
    }

    fn session(&self) -> Option<Arc<dyn AudioSession>> {
        self.shared.state().current.as_ref().map(|current| current.session.clone())
    }

    pub fn is_playing(&self) -> bool {
        self.session().is_some_and(|session| session.is_playing())
    }

    /// None without a sender.
    pub fn progress(&self) -> Option<Progress> {
        let is_paused = self.shared.airplay2.player().is_some();
        let state = self.shared.state();
        let played = match &state.current {
            Some(current) => current.session.progress_seconds(),
            None if is_paused => 0,
            None => return None,
        };
        Some(Progress { duration: state.duration, position: state.position.saturating_add(played) })
    }

    /// What's being played, for people; empty without a session.
    pub fn connection_info(&self) -> String {
        self.session().map(|session| session.connection_info()).unwrap_or_default()
    }

    /// What the last sender is (model, system, version: no name, no address), for bug reports.
    pub fn sender_details(&self) -> String {
        self.shared.state().sender_details.clone()
    }

    /// The volume of the sender in 1/1000 dB, 0 (loudest) to -144000 (mute).
    pub fn volume(&self) -> i64 {
        self.shared.volume.load(Relaxed)
    }

    pub fn set_volume(&self, milli_db: i64) {
        self.shared.volume.store(milli_db.clamp(-144_000, 0), Relaxed);
    }

    // --- remote control ---

    pub fn remote(&self) -> Option<Remote> {
        self.shared.state().remote.clone()
    }

    /// The sender has gone: it can't be controlled any more.
    pub fn forget_remote(&self) {
        self.shared.state().remote = None;
    }

    /// Waits for the sender's answer.
    pub fn send(&self, command: RemoteCommand) -> bool {
        match self.remote() {
            Some(Remote::EventChannel { .. }) => self.shared.airplay2.send(command),
            Some(Remote::Dacp { .. }) => {
                let command = match command {
                    RemoteCommand::Play => "play",
                    RemoteCommand::Pause => "pause",
                    RemoteCommand::PlayPause => "playpause",
                    RemoteCommand::Stop => "stop",
                    RemoteCommand::Next => "nextitem",
                    RemoteCommand::Previous => "previtem",
                    // (there is none)
                    RemoteCommand::SkipBackward | RemoteCommand::SkipForward => return false,
                    RemoteCommand::Seek(ms) => &format!("setproperty?dacp.playingtime={ms}"),
                };
                self.send_dacp(command)
            }
            None => false,
        }
    }

    /// One step of an AirPlay 1 sender's volume. Waits for its answer.
    pub fn step_dacp_volume(&self, up: bool) -> bool {
        self.send_dacp(if up { "volumeup" } else { "volumedown" })
    }

    /// Moves the volume slider of an AirPlay 1 sender, in AirPlay dB. Waits for its answer.
    pub fn send_dacp_volume(&self, db: f64) -> bool {
        self.send_dacp(&format!("setproperty?dmcp.device-volume={db:.6}"))
    }

    /// Moves the volume slider of an AirPlay 2 sender, in AirPlay dB (-30 to 0, lower: mute). `from`
    /// is what the slider shows now: senders don't follow big jumps, it goes there in steps.
    pub fn send_volume(&self, db: f64, from: Option<f64>) -> bool {
        let unit = |db: f64| if db < -30. { 0. } else { (db / 30. + 1.).clamp(0., 1.) };
        let mut present = unit(from.unwrap_or(self.volume() as f64 / 1000.));
        let target = unit(db);
        if !matches!(self.remote(), Some(Remote::EventChannel { .. }))
            || !target.is_finite()
            || !present.is_finite()
        {
            return false;
        }
        loop {
            let distance = target - present;
            present = if distance.abs() < 0.1 { target } else { present + 0.09 * distance.signum() };
            if !self.shared.airplay2.send_volume(present) {
                return false;
            }
            if present == target {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn send_dacp(&self, command: &str) -> bool {
        let (remote, port) = {
            let state = self.shared.state();
            (state.remote.clone(), state.dacp_port)
        };
        let Some(Remote::Dacp { id, active_remote, client }) = &remote else { return false };
        let service = format!("iTunes_Ctrl_{id}._dacp._tcp.local");
        let port = port.map_or_else(|| resolve_port(&service, Duration::from_secs(2)), Ok);
        let result = port.and_then(|port| dacp_request(*client, port, active_remote, command).map(|()| port));
        let mut state = self.shared.state();
        if state.remote == remote {
            // (after a failure it's looked up again)
            state.dacp_port = result.as_ref().ok().copied();
        }
        result.inspect_err(|e| log::warn!("the sender didn't take {command}: {e}")).is_ok()
    }
}

fn dacp_request(client: IpAddr, port: u16, active_remote: &str, command: &str) -> io::Result<()> {
    const TIMEOUT: Duration = Duration::from_secs(2);
    let mut stream = TcpStream::connect_timeout(&peer_address(client, port), TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let active_remote = printable(active_remote, 80);
    let request = format!(
        "GET /ctrl-int/1/{command} HTTP/1.1\r\nHost: {client}:{port}\r\nActive-Remote: {active_remote}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes())?;
    // "HTTP/1.1 204 No Content"
    let mut status = [0; 12];
    stream.read_exact(&mut status)?;
    match &status {
        [b'H', b'T', b'T', b'P', b'/', b'1', b'.', _, b' ', b'2', _, _] => Ok(()),
        _ => Err(io::Error::other(String::from_utf8_lossy(&status).into_owned())),
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.shared.stop.store(true, Release);
        if let Some(publisher) = &self.publisher {
            publisher.thread().unpark();
        }
        for (loopback, listener) in self.listeners.drain(..) {
            // (accept() returns)
            wake_and_join(listener, || {
                let _ = TcpStream::connect_timeout(&(loopback, self.port).into(), Duration::from_secs(1));
            });
        }
        let threads = std::mem::take(&mut *lock(&self.shared.threads));
        for thread in threads.into_iter().chain(self.publisher.take()) {
            let _ = thread.join();
        }
        self.shared.replace_session(None);
    }
}

#[cfg(test)]
#[path = "receiver_tests.rs"]
mod tests;
