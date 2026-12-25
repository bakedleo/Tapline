//! The requests of AirPlay 2 senders: pairing, SETUP of the streams, anchors and flushes; and what
//! the receiver announces about itself.

use super::crypto::random_bytes;
use super::decoder::{AudioCodec, AudioFormat};
use super::events::{CurrentChannel, EventChannel, EventPort, current};
use super::fairplay_setup::handle_fairplay_setup;
use super::home::{self, Controller, Home};
use super::pairing::Pairing;
use super::plist::Plist;
use super::ptp_clock::{PtpClock, TimingPeers};
use super::relay::{self, Relay};
use super::session::{AUDIO_BUFFER_SIZE, Ap2Session, FlushRequest, NetworkClock, SessionParams, StreamType};
use super::tlv8::Tlv8;
use crate::airplay1::crypto::base64_encode;
use crate::net::addresses_with;
use crate::receiver::ReceiverConfig;
use crate::rtsp::{Request, Response};
use crate::session::{AudioHost, AudioSession};
use crate::video::describe::safe_text;
use crate::video::ending::{Ending, Mirrors};
use crate::video::log::Reporter;
use crate::video::queue::{Playing, VIDEO_CONTROL, VideoQueue};
use crate::video::session::{AUDIO_STREAM, Current, SCREEN_STREAM, ScreenSession, stream_kinds};
use crate::video::{SCREEN_AUDIO_FORMATS, displays};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

/// As shairport-sync announces for buffered audio, with the metadata the AirPlay 1 way (DMAP,
/// artwork, progress: bits 15, 16, 17). iOS hangs up after the pairing without bit 14 (FairPlay).
pub const FEATURES: u64 = 0x0001_8340_405C_4A00 | 1 << 15 | 1 << 16 | 1 << 17;

/// SupportsHKPairingAndAccessControl: the Home app can add it.
const FEATURE_HOME: u64 = 1 << 46;

const STATUS_AUDIO_CABLE_ATTACHED: u32 = 1 << 2;
const STATUS_PASSWORD_REQUIRED: u32 = 1 << 7;
/// It belongs to an Apple Home.
const STATUS_IN_HOME: u32 = 1 << 10;
/// Other devices can see and control what plays.
const STATUS_SUPPORTS_RELAY: u32 = 1 << 11;
const STATUS_SESSION_IS_ACTIVE: u32 = 1 << 17;
/// The type of a remote control stream.
const REMOTE_CONTROL_STREAM: i64 = 130;
/// So many wrong passwords of an address, then it has to wait.
const MAX_WRONG_PASSWORDS: u32 = 10;
const WRONG_PASSWORD_WAIT: Duration = Duration::from_secs(60);
pub const SOURCE_VERSION: &str = "366.0";
/// Ours without what is behind the numbers ("-beta.1"): phones expect only those.
macro_rules! version {
    () => {
        concat!(
            env!("CARGO_PKG_VERSION_MAJOR"),
            ".",
            env!("CARGO_PKG_VERSION_MINOR"),
            ".",
            env!("CARGO_PKG_VERSION_PATCH")
        )
    };
}
/// The certified receivers announce "p20." and the version of their maker.
const FIRMWARE_VERSION: &str = concat!("p20.", version!());
const PLIST_TYPE: &str = "application/x-apple-binary-plist";

/// ALAC/44.1k/16, AAC-LC/44.1k
const REALTIME_FORMATS: u64 = 0x40000 | 0x400000;
/// The same, although we could play 48k (ALAC 0x200000, AAC-LC 0x800000), too: an iPhone would use it, and
/// begin a new stream with 44.1k, with a gap, as soon as a speaker which can't joins the group.
const BUFFERED_FORMATS: u64 = REALTIME_FORMATS;

pub type TxtRecords = Vec<(&'static str, String)>;

pub fn hex(data: &[u8], separator: &str) -> String {
    data.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(separator)
}

/// What the RTSP server does for the sessions and senders.
pub trait Ap2Host: Send + Sync {
    /// A new audio session replaces the current one.
    fn session_started(&self, connection: u64, session: Arc<Ap2Session>);
    fn session_ended(&self, session: &Arc<Ap2Session>);
    /// The event channel (remote control) of the sender became available or unavailable.
    fn remote_control(&self, client: IpAddr, available: bool);
    /// What the sender is, e.g. "iPhone14,2, iPhone OS 18.2, AirPlay 770.8.1" (never its name or
    /// ids).
    fn sender_details(&self, details: String);
    /// The records of the services aren't the same any more.
    fn announcement_changed(&self);
    /// The devices of the Apple Home, to be saved.
    fn home_changed(&self, controllers: Vec<Controller>);
    /// Somebody is playing, with AirPlay 1 or 2.
    fn has_session(&self) -> bool;
    /// The video of an app begins: the audio session ends.
    /// `is_mine`: it's still this video that plays, and not something newer.
    fn video_started(&self, _is_mine: &dyn Fn() -> bool) {}
}

/// Commands to the sender (MediaRemote).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RemoteCommand {
    Play,
    Pause,
    PlayPause,
    Stop,
    Next,
    Previous,
    /// 15 seconds
    SkipBackward,
    SkipForward,
    /// to a position in milliseconds
    Seek(u64),
}

impl RemoteCommand {
    /// MRMediaRemoteCommand
    fn id(self) -> u32 {
        match self {
            Self::Play => 0,
            Self::Pause => 1,
            Self::PlayPause => 2,
            Self::Stop => 3,
            Self::Next => 4,
            Self::Previous => 5,
            Self::SkipBackward => 12,
            Self::SkipForward => 13,
            Self::Seek(_) => 24,
        }
    }

    /// As shairport-sync sends it: the number as a string, and options with a new command id and the
    /// destination, which is an NSKeyedArchiver array holding the group's id.
    fn plist(self, group: &str) -> Plist {
        let uid = |n: u64| Plist::dict([("CF$UID", n.into())]);
        let classes = ["NSMutableArray", "NSArray", "NSObject"].map(Plist::from).to_vec();
        let archive = Plist::dict([
            ("$version", 100_000.into()),
            ("$archiver", "NSKeyedArchiver".into()),
            ("$top", Plist::dict([("root", uid(1))])),
            (
                "$objects",
                vec![
                    "$null".into(),
                    Plist::dict([("NS.objects", vec![uid(2)].into()), ("$class", uid(3))]),
                    group.into(),
                    Plist::dict([("$classname", "NSMutableArray".into()), ("$classes", classes.into())]),
                ]
                .into(),
            ),
        ]);
        let mut params = Plist::dict([
            ("kMRMediaRemoteOptionSendOptionsNumber", 0.into()),
            ("kMRMediaRemoteOptionCommandID", create_uuid().into()),
            ("kMRMediaRemoteOptionIsRedirectingCommand", true.into()),
            ("kMRMediaRemoteOptionDestinationDeviceUIDs", archive.to_binary().into()),
        ]);
        if let Self::Seek(ms) = self {
            params.set("kMRMediaRemoteOptionPlaybackPosition", ms as f64 / 1000.);
        }
        Plist::dict([
            ("type", "sendMediaRemoteCommand".into()),
            ("modernMediaRemoteCommand", self.id().to_string().into()),
            ("params", params),
        ])
    }
}

/// A random (version 4) UUID.
pub fn create_uuid() -> String {
    let mut b = random_bytes::<16>();
    b[6] = b[6] & 0x0f | 0x40;
    b[8] = b[8] & 0x3f | 0x80;
    [&b[..4], &b[4..6], &b[6..8], &b[8..10], &b[10..]].map(|part| hex(part, "")).join("-")
}

#[derive(Clone, Default)]
struct Group {
    id: String,
    contains_leader: bool,
}

/// The sender which can be controlled and whose group is announced.
///
/// Other Apple devices open connections just to have a look, also while somebody is playing (an Apple
/// TV which is asleep does it every hour). So the first connection has the control as long as it
/// exists, and only a sender which sets up a stream takes it over.
#[derive(Default)]
struct Control {
    /// the connection, 0: none
    owner: u64,
    client: Option<IpAddr>,
    group: Group,
    channel: CurrentChannel,
    /// It has set up a stream. An iPhone ends it after half a minute of pause, but stays connected.
    has_played: bool,
}

/// The AirPlay 2 state of one RTSP connection.
pub struct Ap2Connection {
    id: u64,
    pairing: Pairing,
    /// the sender has used an AirPlay 2 request
    in_use: bool,
    session: Option<Arc<Ap2Session>>,
    events: Option<EventPort>,
    channel: CurrentChannel,
    group: Group,
    details: String,
    timing_peers: Option<Arc<TimingPeers>>,
    /// other devices may see and control what this sender plays
    supports_relay: bool,
    /// the connection is there for remote control only
    controller: Option<relay::Controller>,
    /// for the video experiment only
    screen: Option<ScreenSession>,
    queue: Option<VideoQueue>,
    playing: Option<Playing>,
    ending: Arc<Ending>,
}

impl Ap2Connection {
    /// Set when the connection should end.
    pub fn closing(&self) -> Arc<AtomicBool> {
        self.ending.closing()
    }

    /// Somebody at the PC has ended it.
    pub fn is_ended_here(&self) -> bool {
        self.ending.by().is_some()
    }

    /// Once, after the pairing: everything after the current response is encrypted.
    /// An answer to a question for a playlist, for the videos of apps.
    pub fn offer_action(&self, body: &[u8]) {
        if let Some(queue) = &self.queue {
            queue.take(body);
        }
    }

    /// A /play of the old way without a reverse connection: its playlist is asked for on the event channel.
    pub fn play_old(&mut self, url: String) {
        let Some(screen) = self.screen.as_ref().filter(|_| self.events.is_some()) else { return };
        if self.queue.is_none() {
            self.queue =
                VideoQueue::start(0, self.channel.clone(), screen.reporter().clone(), self.playing.clone())
                    .ok();
        }
        if let Some(queue) = &self.queue {
            queue.play_old(url);
        }
    }

    pub fn take_encryption_secret(&mut self) -> Option<Vec<u8>> {
        self.pairing.take_encryption_secret()
    }

    /// The sender has the password, if there is one, and the connection is encrypted.
    pub fn is_paired(&self) -> bool {
        self.pairing.shared_secret().is_some()
    }
}

pub struct Ap2Service {
    config: Arc<ReceiverConfig>,
    host: Weak<dyn Ap2Host>,
    audio: Arc<dyn AudioHost>,
    clock: Mutex<Option<Arc<PtpClock>>>,
    /// for the videos of apps
    playing: Option<Playing>,
    /// who plays something: the screen of another sender ends
    current: Current,
    mirrors: Arc<Mirrors>,
    control: Arc<Mutex<Control>>,
    active_sessions: AtomicI32,
    wrong_passwords: Mutex<Vec<(IpAddr, u32, Instant)>>,
    /// None: it can't be added to one
    home: Option<Arc<Home>>,
    relay: Relay,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One PTP clock for every receiver of the process: only one can listen on the ports 319 and 320.
fn shared_clock() -> Arc<PtpClock> {
    static SHARED: Mutex<Weak<PtpClock>> = Mutex::new(Weak::new());
    let mut shared = lock(&SHARED);
    shared.upgrade().unwrap_or_else(|| {
        let clock = Arc::new(PtpClock::listen());
        *shared = Arc::downgrade(&clock);
        clock
    })
}

fn read_dict(request: &Request) -> Option<Plist> {
    Plist::from_binary(&request.body).filter(Plist::is_dict)
}

fn set_plist(response: &mut Response, plist: &Plist) {
    response.set_body(PLIST_TYPE, plist.to_binary());
}

/// The network time of an anchor: seconds and a 64 bit fraction. None if it can't be right (PTP
/// times are below 2^32 s, larger ones would overflow the nanoseconds).
fn network_time_ns(anchor: &Plist) -> Option<i64> {
    let secs = anchor.get("networkTimeSecs").as_uint()?;
    let fraction = anchor.get("networkTimeFrac").as_uint().unwrap_or(0) >> 32;
    if secs >= 1 << 32 {
        log::warn!("AirPlay2: SETRATEANCHORTIME with an invalid network time ({secs} s)");
        return None;
    }
    Some((secs * 1_000_000_000 + ((fraction * 1_000_000_000) >> 32)) as i64)
}

/// The format of a stream in SETUP; None if it isn't supported.
fn stream_format(stream: &Plist) -> Option<AudioFormat> {
    let int = |key| stream.get(key).as_int();
    let bits = stream.get("audioFormat").as_uint().unwrap_or(0);
    let mut format = if let Some(format) = AudioFormat::from_airplay(bits) {
        format
    } else {
        // only the compression type tells the format
        let codec = match int("ct") {
            Some(2) => AudioCodec::Alac,
            Some(4) => AudioCodec::Aac,
            _ => return None,
        };
        AudioFormat {
            codec,
            sample_rate: u32::try_from(int("sr").unwrap_or(44100)).ok()?,
            channels: 2,
            bit_depth: 16,
            frames_per_packet: if codec == AudioCodec::Alac { 352 } else { 1024 },
        }
    };
    if let Some(frames) = int("spf") {
        format.frames_per_packet = u32::try_from(frames).ok()?;
    }
    (matches!(format.sample_rate, 44100 | 48000) && (1..=8192).contains(&format.frames_per_packet))
        .then_some(format)
}

/// The stream for the videos of apps.
fn is_video_control(stream: &Plist) -> bool {
    stream.get("type").as_int() == Some(REMOTE_CONTROL_STREAM)
        && stream.get("controlType").as_int() == Some(VIDEO_CONTROL)
}

impl Ap2Service {
    pub fn new(config: Arc<ReceiverConfig>, host: Weak<dyn Ap2Host>, audio: Arc<dyn AudioHost>) -> Self {
        let home = config.home.clone().map(|controllers| Arc::new(Home::new(controllers)));
        let playing = config.video.as_ref().and_then(|video| {
            let audio = audio.clone();
            let turn = Arc::<AtomicU64>::default();
            Some(Playing {
                host: video.player.clone()?,
                volume: Arc::new(move || f64::from(audio.speaker_gain())),
                turn: turn.clone(),
                take_over: {
                    let host = host.clone();
                    Arc::new(move |mine| {
                        if let Some(host) = host.upgrade() {
                            host.video_started(&|| turn.load(Acquire) == mine);
                        }
                    })
                },
                ending: Arc::default(),
            })
        });
        // (a queue for videos is number 1)
        let relay = Relay::after(u32::from(config.video.is_some()));
        Self {
            playing,
            current: Current::default(),
            mirrors: Arc::default(),
            home,
            config,
            host,
            audio,
            clock: Mutex::default(),
            control: Arc::default(),
            active_sessions: AtomicI32::new(0),
            wrong_passwords: Mutex::default(),
            relay,
        }
    }

    pub fn connection(&self, id: u64) -> Ap2Connection {
        let identity = &self.config.identity;
        // (a home knows the receiver by the id of /configure)
        let our_id = if self.home.is_some() { identity.pi.clone() } else { identity.device_id() };
        let password = &self.config.password;
        let ending = Ending::new(self.mirrors.clone());
        Ap2Connection {
            id,
            pairing: Pairing::new(identity.signing_key(), our_id, password, self.home.clone()),
            in_use: false,
            session: None,
            events: None,
            channel: CurrentChannel::default(),
            group: Group::default(),
            details: String::new(),
            timing_peers: None,
            supports_relay: false,
            controller: None,
            screen: self.config.video.as_ref().map(|video| {
                let reporter = Reporter::new(video.log.clone(), &video.who, id);
                ScreenSession::new(reporter, video.screen.clone(), self.current.clone(), ending.clone())
            }),
            queue: None,
            playing: self.playing.clone().map(|playing| Playing { ending: ending.clone(), ..playing }),
            ending,
        }
    }

    // --- what the receiver announces ---

    fn features(&self) -> u64 {
        self.config.video.as_ref().map_or(FEATURES, |video| video.features)
            | if self.home.is_some() { FEATURE_HOME } else { 0 }
    }

    fn features_text(&self) -> String {
        format!("0x{:X},0x{:X}", self.features() as u32, self.features() >> 32)
    }

    pub fn home(&self) -> Option<&Home> {
        self.home.as_deref()
    }

    fn is_in_home(&self) -> bool {
        self.home.as_ref().is_some_and(|home| !home.is_empty())
    }

    fn serial_number(&self) -> String {
        hex(&self.config.identity.hw_address, "")
    }

    fn status_flags(&self) -> u32 {
        let active = self.active_sessions.load(Relaxed) > 0;
        STATUS_AUDIO_CABLE_ATTACHED
            | if active { STATUS_SESSION_IS_ACTIVE } else { 0 }
            | if self.is_in_home() { STATUS_IN_HOME } else { 0 }
            | if self.relay.has_sender() { STATUS_SUPPORTS_RELAY } else { 0 }
            | if self.config.password.is_empty() { 0 } else { STATUS_PASSWORD_REQUIRED }
    }

    /// The TXT records of the _airplay._tcp service: those of other makers' speakers. (Apple's own devices
    /// also tell the version of their system, for example.)
    pub fn airplay_records(&self) -> TxtRecords {
        self.airplay_records_with(self.status_flags(), lock(&self.control).group.clone())
    }

    /// The records which are announced: those of a receiver nobody plays to. Windows can only change a
    /// service by announcing it anew, and a clash with what the network still remembers of it gives it
    /// another name, "Office (2)". The senders get the current state from /info.
    pub fn announced_records(&self) -> TxtRecords {
        self.airplay_records_with(self.idle_status_flags(), Group::default())
    }

    fn idle_status_flags(&self) -> u32 {
        self.status_flags() & !(STATUS_SESSION_IS_ACTIVE | STATUS_SUPPORTS_RELAY)
    }

    fn airplay_records_with(&self, flags: u32, group: Group) -> TxtRecords {
        let identity = &self.config.identity;
        // multi-room: a receiver which plays with a group announces the group's id, else its own
        let (group_id, leader) =
            if group.id.is_empty() { (&identity.pi, false) } else { (&group.id, group.contains_leader) };
        let serial = if self.home.is_some() { self.serial_number() } else { String::new() };
        vec![
            ("acl", "0".into()),
            ("deviceid", identity.device_id()),
            ("features", self.features_text()),
            ("rsf", "0x0".into()),
            ("flags", format!("0x{flags:X}")),
            ("gid", group_id.clone()),
            ("gcgl", u8::from(leader).to_string()),
            ("model", self.config.model.clone()),
            ("manufacturer", self.config.manufacturer.clone()),
            ("serialNumber", serial),
            ("protovers", "1.1".into()),
            ("pi", identity.pi.clone()),
            ("psi", identity.psi.clone()),
            ("pk", identity.public_key_hex()),
            ("srcvers", SOURCE_VERSION.into()),
            ("fv", FIRMWARE_VERSION.into()),
        ]
        .into_iter()
        // (Apple's own devices announce no manufacturer)
        .filter(|(_, value)| !value.is_empty())
        .collect()
    }

    /// What the _raop._tcp service announces in addition.
    pub fn raop_records(&self) -> TxtRecords {
        vec![
            ("ft", self.features_text()),
            ("sf", format!("0x{:X}", self.idle_status_flags())),
            ("am", self.config.model.clone()),
            ("pk", self.config.identity.public_key_hex()),
            ("vn", "65537".into()),
            ("vs", SOURCE_VERSION.into()),
            ("fv", FIRMWARE_VERSION.into()),
        ]
    }

    fn info(&self, client: IpAddr, volume_db: f64) -> Plist {
        let identity = &self.config.identity;
        let mut txt = Vec::new();
        for (key, value) in self.airplay_records() {
            let entry = format!("{key}={value}");
            let entry = &entry.as_bytes()[..entry.len().min(255)];
            txt.push(entry.len() as u8);
            txt.extend_from_slice(entry);
        }
        let mut info = Plist::dict([
            ("vv", 2.into()),
            ("protocolVersion", "1.1".into()),
            ("volumeControlType", 3.into()),
            ("canRecordScreenStream", false.into()),
            ("keepAliveSendStatsAsBody", false.into()),
            ("screenDemoMode", false.into()),
            ("receiverHDRCapability", "4k60".into()),
            (
                "playbackCapabilities",
                Plist::dict([
                    ("supportsInterstitials", false.into()),
                    ("supportsFPSSecureStop", false.into()),
                    ("supportsUIForAudioOnlyContent", false.into()),
                ]),
            ),
            ("features", self.features().into()),
            ("featuresEx", base64_encode(&self.features().to_le_bytes()).into()),
            ("statusFlags", self.status_flags().into()),
            ("deviceID", identity.device_id().into()),
            ("pi", identity.pi.as_str().into()),
            ("psi", identity.psi.as_str().into()),
            ("name", self.config.name.as_str().into()),
            ("model", self.config.model.as_str().into()),
            ("manufacturer", self.config.manufacturer.as_str().into()),
            ("pk", identity.signing_key().public_key().to_vec().into()),
            ("sourceVersion", SOURCE_VERSION.into()),
            ("initialVolume", volume_db.clamp(-30., 0.).into()),
            ("senderAddress", client.to_string().into()),
            (
                "supportedFormats",
                Plist::dict([
                    ("audioStream", REALTIME_FORMATS.into()),
                    ("bufferStream", BUFFERED_FORMATS.into()),
                ]),
            ),
            ("txtAirPlay", txt.into()),
        ]);
        if self.home.is_some() {
            // the Home app shows them
            info.set("serialNumber", self.serial_number());
            info.set("firmwareRevision", version!());
        }
        if self.config.video.is_some() {
            info.set("displays", displays(&identity.psi));
            let mut formats = info.get("supportedFormats").clone();
            formats.set("screenStream", SCREEN_AUDIO_FORMATS);
            info.set("supportedFormats", formats);
        }
        info
    }

    /// The answer to /configure, which the Home app uses to see and change what a home may do. Everything
    /// stays as it is: the name is a setting of Tapline, and everybody can play, with the password if there
    /// is one.
    fn configuration(&self) -> Plist {
        let identity = &self.config.identity;
        Plist::dict([
            ("Identifier", identity.pi.as_str().into()),
            ("PublicKey", identity.signing_key().public_key().to_vec().into()),
            ("Device_Name", self.config.name.as_str().into()),
            ("Enable_HK_Access_Control", self.is_in_home().into()),
            ("Access_Control_Level", 0.into()),
        ])
    }

    fn configure(&self, connection: &Ap2Connection, body: &[u8], response: &mut Response) -> Result<(), u16> {
        // (without a home there is nothing to configure)
        let Some(home) = &self.home else { return Ok(()) };
        if !connection.is_paired() {
            return Err(470);
        }
        let request = Plist::from_binary(body).unwrap_or(Plist::Null);
        let wanted = request.get("ConfigurationDictionary");
        let access = wanted.get("Enable_HK_Access_Control").as_bool();
        let level = wanted.get("Access_Control_Level").as_int();
        log::info!("AirPlay2: Apple Home: /configure, access control {access:?}, level {level:?}");
        let is_leaving = access == Some(false) && !connection.pairing.has_joined();
        if is_leaving && home.is_admin(connection.pairing.requester()) {
            // the last thing a home does when it removes the receiver
            home.clear();
        }
        set_plist(response, &self.configuration());
        Ok(())
    }

    // --- remote control ---

    pub fn send(&self, command: RemoteCommand) -> bool {
        let Some(channel) = self.channel() else {
            log::info!("AirPlay2: no event channel to send {command:?}");
            return false;
        };
        let group = Some(lock(&self.control).group.id.clone()).filter(|id| !id.is_empty());
        channel.post(&command.plist(group.as_ref().unwrap_or(&self.config.identity.pi)))
    }

    /// The event channel of the sender which can be controlled.
    fn channel(&self) -> Option<Arc<EventChannel>> {
        current(&lock(&self.control).channel)
    }

    /// Asks the sender to move its volume slider (0 to 1), as a HomePod does; the sender doesn't
    /// send the volume back.
    pub fn send_volume(&self, volume: f64) -> bool {
        let volume = volume.clamp(0., 1.);
        self.channel().is_some_and(|channel| {
            channel.post(&Plist::dict([
                ("type", "sendMediaRemoteCommand".into()),
                ("value", "dvlc".into()),
                ("volume", volume.into()),
                ("params", Plist::dict([("volume", volume.into())])),
            ]))
        })
    }

    // --- requests ---

    /// Whether the request is for this service (others are handled the AirPlay 1 way).
    pub fn accepts(&self, connection: &Ap2Connection, request: &Request) -> bool {
        match &*request.method {
            "SETRATEANCHORTIME" | "FLUSHBUFFERED" | "SETPEERS" | "SETPEERSX" | "SETRATE" => true,
            "GET" | "POST" => matches!(
                request.path(),
                "/info"
                    | "/pair-setup"
                    | "/pair-verify"
                    | "/pair-pin-start"
                    | "/fp-setup"
                    | "/feedback"
                    | "/command"
                    | "/audioMode"
                    | "/configure"
                    | "/pair-add"
                    | "/pair-remove"
                    | "/pair-list"
            ),
            "SETUP" => request.content_type().contains(PLIST_TYPE),
            "RECORD" | "TEARDOWN" => connection.in_use,
            // (that of the old AirPlay, for the sound of a screen)
            "FLUSH" => connection.screen.as_ref().is_some_and(|screen| screen.is_active()),
            _ => false,
        }
    }

    pub fn handle(
        &self,
        connection: &mut Ap2Connection,
        request: &Request,
        (client, local): (IpAddr, IpAddr),
        volume_db: f64,
        response: &mut Response,
    ) {
        let path = request.path();
        log::debug!("AirPlay2: {} {path}", request.method);
        response.headers.set("Server", format!("AirTunes/{SOURCE_VERSION}"));

        if request.method == "GET" && path == "/info" {
            set_plist(response, &self.info(client, volume_db));
            return;
        }
        // what is needed to get paired; everything else has to wait for the password
        let is_pairing = matches!(path, "/pair-setup" | "/pair-verify" | "/pair-pin-start" | "/fp-setup");
        if !self.config.password.is_empty() && !connection.is_paired() && !is_pairing {
            log::info!("AirPlay2: {} without the password refused", request.method);
            response.status = 470;
            return;
        }
        connection.in_use = true;
        let status = match &*request.method {
            "POST" if path == "/command" => {
                self.command(connection, request, response);
                Ok(())
            }
            "POST" => {
                let result = self.post(connection, path, &request.body, client, response);
                if let Some(home) = self.home.as_ref().filter(|home| home.take_changed())
                    && let Some(host) = self.host.upgrade()
                {
                    host.home_changed(home.controllers());
                    host.announcement_changed();
                }
                result
            }
            "SETUP" => self.setup(connection, request, (client, local), volume_db, response),
            "RECORD" => {
                response.headers.set("Audio-Latency", "0");
                Ok(())
            }
            "TEARDOWN" if connection.controller.is_some() => {
                let streams = read_dict(request).map(|t| t.get("streams").clone());
                let stream = streams.as_ref().and_then(|s| s.as_array().first());
                let id = stream.and_then(|s| s.get("streamID").as_uint()).and_then(|id| id.try_into().ok());
                self.relay.end_stream(connection.id, id);
                connection.queue.take_if(|queue| id.is_none_or(|id| id == queue.stream()));
                Ok(())
            }
            "TEARDOWN" if self.end_screen(connection, request) => Ok(()),
            "TEARDOWN" => {
                self.end_session(connection);
                // (with "streams" only the stream is removed, the connection stays in place)
                if !read_dict(request).is_some_and(|teardown| teardown.has("streams")) {
                    self.release_control(connection.id);
                    connection.events = None;
                }
                Ok(())
            }
            "SETRATEANCHORTIME" => Self::set_rate_anchor(connection, request),
            "FLUSHBUFFERED" => Self::flush_buffered(connection, request),
            "FLUSH" => {
                // (its streams stay; if there is no sound yet, there is nothing to forget)
                if let Some(sound) = connection.screen.as_ref().and_then(|screen| screen.sound()) {
                    sound.flush();
                }
                Ok(())
            }
            "SETPEERS" | "SETPEERSX" => {
                if let Some(peers) = Plist::from_binary(&request.body) {
                    self.set_timing_peers(connection, client, &peers);
                }
                Ok(())
            }
            _ => Err(501),
        };
        if let Err(status) = status {
            response.status = status;
        }
    }

    pub fn connection_closed(&self, connection: &mut Ap2Connection) {
        let mut parts = connection.screen.as_ref().map(ScreenSession::parts).unwrap_or_default();
        parts.extend(connection.queue.as_ref().map(|_| "video of an app"));
        parts.extend(connection.events.as_ref().map(|_| "event channel"));
        parts.push("control connection");
        self.end_session(connection);
        self.release_control(connection.id);
        self.relay.end_stream(connection.id, None);
        connection.queue = None;
        connection.events = None;
        if let Some(screen) = connection.screen.take() {
            let reporter = screen.reporter().clone();
            drop(screen);
            connection.ending.tell(&parts, &reporter);
        }
    }

    /// Messages between the sender that plays and other devices that control it.
    fn command(&self, connection: &Ap2Connection, request: &Request, response: &mut Response) {
        let stream = request.headers.get("X-Apple-StreamID").parse().ok().filter(|&stream| stream > 0);
        let is_for = |queue: &&VideoQueue| stream.is_none_or(|stream| stream == queue.stream());
        if let Some(queue) = connection.queue.as_ref().filter(is_for) {
            queue.take(&request.body);
        } else if let Some(controller) = &connection.controller {
            self.relay.from_controller(connection.id, controller, stream.unwrap_or(1), &request.body);
        } else if let Some(stream) = stream.filter(|_| self.relay.is_sender(connection.id)) {
            self.relay.from_sender(stream, &request.body);
            // (as an AirPort Express answers)
            set_plist(response, &Plist::dict([]));
        }
    }

    fn post(
        &self,
        connection: &mut Ap2Connection,
        path: &str,
        body: &[u8],
        client: IpAddr,
        response: &mut Response,
    ) -> Result<(), u16> {
        if let Some(screen) = connection.screen.as_mut().filter(|_| path == "/fp-setup") {
            screen.read_fairplay(body);
        }
        let answer = match path {
            "/pair-setup" => self.pair_setup(connection, body, client),
            "/pair-verify" => connection.pairing.handle_pair_verify(body).ok(),
            "/fp-setup" => handle_fairplay_setup(body),
            "/configure" => return self.configure(connection, body, response),
            "/pair-add" | "/pair-remove" | "/pair-list" => {
                let home = self.home.as_ref().ok_or(501u16)?;
                let request = match path {
                    "/pair-add" => home::Request::Add,
                    "/pair-remove" => home::Request::Remove,
                    _ => home::Request::List,
                };
                Tlv8::decode(body).map(|body| {
                    let (answer, joined) = home.handle(request, &body, connection.pairing.requester());
                    if let Some(id) = joined {
                        connection.pairing.set_joined(id);
                    }
                    answer
                })
            }
            // feedback, audioMode: nothing to do; pair-pin-start: the sender asks for the
            // password then
            _ => return Ok(()),
        };
        let answer = answer.ok_or_else(|| {
            log::warn!("AirPlay2: malformed {path} request");
            400u16
        })?;
        response.set_body("application/octet-stream", answer);
        Ok(())
    }

    fn pair_setup(&self, connection: &mut Ap2Connection, body: &[u8], client: IpAddr) -> Option<Vec<u8>> {
        let mut wrong = lock(&self.wrong_passwords);
        wrong.retain(|(_, _, last)| last.elapsed() < WRONG_PASSWORD_WAIT);
        let known = wrong.iter().position(|(address, ..)| *address == client);
        if known.is_some_and(|i| wrong[i].1 >= MAX_WRONG_PASSWORDS) {
            log::warn!("AirPlay2: too many wrong passwords from {client}");
            return connection.pairing.refuse_pair_setup(body).ok();
        }
        let answer = connection.pairing.handle_pair_setup(body).ok();
        // (without a password there is nothing to guess)
        if connection.pairing.take_failure() && !self.config.password.is_empty() {
            match known {
                Some(i) => wrong[i] = (client, wrong[i].1 + 1, Instant::now()),
                None => wrong.push((client, 1, Instant::now())),
            }
        } else if let Some(i) = known.filter(|_| connection.is_paired()) {
            wrong.remove(i);
        }
        answer
    }

    fn setup(
        &self,
        connection: &mut Ap2Connection,
        request: &Request,
        (client, local): (IpAddr, IpAddr),
        volume_db: f64,
        response: &mut Response,
    ) -> Result<(), u16> {
        let setup = read_dict(request).ok_or_else(|| {
            log::error!("AirPlay2: SETUP without a valid plist");
            400u16
        })?;
        let has_video = || setup.get("streams").as_array().iter().any(is_video_control);
        if connection.screen.is_some()
            && !setup.get("streams").as_array().is_empty()
            && (connection.controller.is_none() || has_video())
        {
            return self.setup_streams(connection, client, &setup, response);
        }
        if let Some(stream) = setup.get("streams").as_array().first() {
            return match &mut connection.controller {
                Some(controller) => Self::setup_control_stream(controller, stream, response),
                None => {
                    let answer = self.setup_stream(connection, client, stream)?;
                    set_plist(response, &Plist::dict([("streams", vec![answer].into())]));
                    Ok(())
                }
            };
        }
        if setup.get("isRemoteControlOnly").as_bool() == Some(true) {
            return self.setup_controller(connection, client, response);
        }
        connection.supports_relay =
            self.config.relay && setup.get("senderSupportsRelay").as_bool() == Some(true);
        // phase 1: timing and event channel
        // (for bug reports; the sender's name, device id and MAC address stay out)
        let text = |key| setup.get(key).as_str().to_owned();
        let os = format!("{} {}", text("osName"), text("osVersion")).trim().to_owned();
        let version = Some(text("sourceVersion")).filter(|v| !v.is_empty()).map(|v| format!("AirPlay {v}"));
        let parts = [text("model"), os, version.unwrap_or_default()];
        connection.details =
            parts.iter().filter(|part| !part.is_empty()).cloned().collect::<Vec<_>>().join(", ");
        let timing = setup.get("timingProtocol").as_str();
        // (a mirrored screen has NTP)
        if !matches!(timing, "" | "PTP") && !(timing == "NTP" && self.config.video.is_some()) {
            log::warn!(
                "AirPlay2: unsupported timing protocol {:?}",
                timing.chars().take(32).collect::<String>()
            );
        }
        if let Some(group) = read_group(&setup) {
            connection.group = group;
        }
        if !self.clock().is_listening() {
            log::warn!("AirPlay2: the PTP ports 319/320 aren't available: playing without synchronization");
        }
        connection.events = None;
        let (host, control, id) = (self.host.clone(), self.control.clone(), connection.id);
        let on_change = move |available| {
            let has_control = lock(&control).owner == id;
            if let Some(host) = host.upgrade().filter(|_| has_control) {
                host.remote_control(client, available);
            }
        };
        let secret = connection.pairing.shared_secret().map(<[u8]>::to_vec);
        let events = EventPort::open(client, secret, connection.channel.clone(), Box::new(on_change))
            .map_err(|e| {
                log::error!("AirPlay2: can't open the event port: {e}");
                500u16
            })?;
        let mut peers = setup.get("timingPeerList").as_array().to_vec();
        peers.push(setup.get("timingPeerInfo").clone());
        self.set_timing_peers(connection, client, &peers.into());
        let addresses = addresses_with(local.to_canonical()).iter().map(|a| a.to_string().into()).collect();
        let timing_port = connection.screen.as_mut().map_or(0, |screen| screen.begin(&setup, client));
        let mut answer = Plist::dict([
            ("eventPort", events.port().into()),
            ("timingPort", timing_port.into()),
            (
                "timingPeerInfo",
                Plist::dict([
                    ("Addresses", Plist::Array(addresses)),
                    ("ID", local.to_canonical().to_string().into()),
                ]),
            ),
        ]);
        if connection.screen.is_some() && setup.get("combinedGetInfoWithControlSetup").as_bool() == Some(true)
        {
            answer.set("info", self.info(client, volume_db));
        }
        connection.events = Some(events);
        let owner = lock(&self.control).owner;
        let is_free = owner == 0 && !self.host.upgrade().is_some_and(|host| host.has_session());
        if owner == connection.id || is_free {
            self.take_control(connection, client);
        } else {
            log::info!("AirPlay2: {client} checks in while another sender has the control");
        }
        set_plist(response, &answer);
        Ok(())
    }

    /// The connection of a device that only wants to see and control what another one plays.
    fn setup_controller(
        &self,
        connection: &mut Ap2Connection,
        client: IpAddr,
        response: &mut Response,
    ) -> Result<(), u16> {
        if connection.session.is_some() {
            return Err(400);
        }
        log::debug!("AirPlay2: {client} connects for remote control only");
        let failed = |e| {
            log::error!("AirPlay2: can't set up a remote control connection: {e}");
            500u16
        };
        let secret = connection.pairing.shared_secret().map(<[u8]>::to_vec);
        let channel = connection.channel.clone();
        // (one from before ends first)
        connection.events = None;
        let events = EventPort::open(client, secret, channel.clone(), Box::new(|_| {})).map_err(failed)?;
        let controller = relay::Controller::new(channel, connection.ending.closing()).map_err(failed)?;
        set_plist(response, &Plist::dict([("eventPort", events.port().into())]));
        connection.events = Some(events);
        connection.controller = Some(controller);
        Ok(())
    }

    fn setup_control_stream(
        controller: &mut relay::Controller,
        stream: &Plist,
        response: &mut Response,
    ) -> Result<(), u16> {
        let stream_type = stream.get("type").as_int().unwrap_or(0);
        if stream_type != REMOTE_CONTROL_STREAM {
            log::warn!("AirPlay2: stream type {stream_type} on a remote control connection");
            return Err(501);
        }
        if stream.has("seed") {
            // (its messages come on the control connection nevertheless)
            log::info!("AirPlay2: a controller asks for a data channel, which we don't have");
        }
        let id = u64::from(controller.add_stream());
        let answer = Plist::dict([("streamID", id.into()), ("type", stream_type.into())]);
        set_plist(response, &Plist::dict([("streams", vec![answer].into())]));
        Ok(())
    }

    /// The devices of the group, whose clocks matter: addresses, or dictionaries with "Addresses".
    fn set_timing_peers(&self, connection: &mut Ap2Connection, client: IpAddr, peers: &Plist) {
        let of_device = |peer: &Plist| match peer {
            Plist::String(address) => vec![address.clone()],
            peer => peer.get("Addresses").as_array().iter().map(|a| a.as_str().to_owned()).collect(),
        };
        let addresses = peers.as_array().iter().flat_map(of_device).filter_map(|text| text.parse().ok());
        let known = connection.timing_peers.get_or_insert_with(|| self.clock().new_peers());
        known.set([client].into_iter().chain(addresses));
    }

    fn setup_stream(
        &self,
        connection: &mut Ap2Connection,
        client: IpAddr,
        stream: &Plist,
    ) -> Result<Plist, u16> {
        let stream_type = stream.get("type").as_int().unwrap_or(0);
        let kind = match stream_type {
            96 => StreamType::Realtime,
            103 => StreamType::Buffered,
            _ => {
                log::error!("AirPlay2: unsupported stream type {stream_type}");
                return Err(501);
            }
        };
        let key = stream.get("shk").as_data().try_into().map_err(|_| {
            log::error!("AirPlay2: SETUP without a valid shared key");
            400u16
        })?;
        let format = stream_format(stream).ok_or_else(|| {
            let get = |key| stream.get(key).as_int();
            log::error!(
                "AirPlay2: unsupported audio format (audioFormat {:?}, ct {:?}, sr {:?}, spf {:?})",
                get("audioFormat"),
                get("ct"),
                get("sr"),
                get("spf")
            );
            501u16
        })?;
        // lost packets are requested from the sender's control port
        let control_port =
            stream.get("controlPort").as_uint().and_then(|port| port.try_into().ok()).unwrap_or(0);

        self.end_session(connection);
        self.end_videos();
        let params = SessionParams { kind, format, key, client, remote_control_port: control_port };
        let clock: Arc<dyn NetworkClock> = self.clock();
        let session = Ap2Session::start(params, self.audio.clone(), Some(clock)).map_err(|e| {
            log::error!("AirPlay2: can't start the audio session: {e}");
            500u16
        })?;
        let session = Arc::new(session);
        self.begin_session(connection, client, &session);
        let mut answer = Plist::dict([
            ("type", stream_type.into()),
            ("dataPort", session.data_port().into()),
            ("controlPort", session.control_port().into()),
        ]);
        if kind == StreamType::Buffered {
            answer.set("audioBufferSize", AUDIO_BUFFER_SIZE as u64);
        }
        log::info!(
            "AirPlay2: {kind:?} stream set up ({:?}, {} Hz) for {client}",
            format.codec,
            format.sample_rate
        );
        Ok(answer)
    }

    fn begin_session(&self, connection: &mut Ap2Connection, client: IpAddr, session: &Arc<Ap2Session>) {
        connection.session = Some(session.clone());
        *lock(&self.current) = Some(client);
        self.take_control(connection, client);
        self.active_sessions.fetch_add(1, Relaxed);
        if let Some(host) = self.host.upgrade() {
            host.session_started(connection.id, session.clone());
            host.announcement_changed();
        }
    }

    /// With video: the streams of a screen, and music as usual. Those we don't know are left out.
    fn setup_streams(
        &self,
        connection: &mut Ap2Connection,
        client: IpAddr,
        setup: &Plist,
        response: &mut Response,
    ) -> Result<(), u16> {
        let mut answers = Vec::new();
        let mut failure = 400;
        for stream in setup.get("streams").as_array().iter().take(4) {
            let kind = stream.get("type").as_int().unwrap_or(0);
            if is_video_control(stream) {
                match Self::setup_queue(connection, stream) {
                    Ok(answer) => answers.push(answer),
                    Err(status) => failure = status,
                }
                continue;
            }
            let secret = connection.pairing.shared_secret();
            let answer = match &mut connection.screen {
                Some(screen) if kind == SCREEN_STREAM => screen.add_screen(stream, client, secret),
                Some(screen)
                    if kind == AUDIO_STREAM && (screen.is_active() || stream_format(stream).is_none()) =>
                {
                    let play = stream_format(stream).map(|format| (format, &self.audio));
                    let added = screen.add_audio(stream, client, secret, play);
                    added.map(|(answer, session)| {
                        if let Some(session) = session {
                            self.end_session(connection);
                            self.end_videos();
                            self.begin_session(connection, client, &session);
                        }
                        answer
                    })
                }
                _ => self.setup_stream(connection, client, stream),
            };
            match answer {
                Ok(answer) => answers.push(answer),
                Err(status) => failure = status,
            }
        }
        if answers.is_empty() {
            return Err(failure);
        }
        set_plist(response, &Plist::dict([("streams", answers.into())]));
        Ok(())
    }

    /// The videos of apps: there is no port, the commands come on this connection.
    fn setup_queue(connection: &mut Ap2Connection, stream: &Plist) -> Result<Plist, u16> {
        let Some(screen) = &connection.screen else { return Err(501) };
        if let Some(playing) = &connection.playing {
            playing.host.prepare();
        }
        let id = connection.controller.as_mut().map_or(1, relay::Controller::add_stream);
        // (the kind of client is a constant of Apple's, the others are ids)
        let kind = Some(stream.get("clientTypeUUID").as_str());
        let kind =
            kind.filter(|kind| kind.len() <= 36 && kind.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'));
        let channel = stream.get("channelID").as_str();
        let ending = channel.find("-RCS-").and_then(|at| channel.get(at..)).unwrap_or("");
        screen.reporter().say(format!(
            "VIDEO QUEUE: the sender opens a stream for videos (number {id}), clientTypeUUID {}, channelID with {} characters{}",
            kind.unwrap_or("(odd)"),
            channel.chars().count(),
            if ending.is_empty() { String::new() } else { format!(", ends with {}", safe_text(ending, 12)) }
        ));
        let queue = VideoQueue::start(
            id,
            connection.channel.clone(),
            screen.reporter().clone(),
            connection.playing.clone(),
        );
        connection.queue = Some(queue.map_err(|_| 500u16)?);
        Ok(Plist::dict([("type", REMOTE_CONTROL_STREAM.into()), ("streamID", id.into())]))
    }

    /// True: the TEARDOWN was only about the streams of a screen, or of videos.
    fn end_screen(&self, connection: &mut Ap2Connection, request: &Request) -> bool {
        let Some(screen) = &mut connection.screen else { return false };
        let mut kinds = read_dict(request).map(|teardown| stream_kinds(&teardown)).unwrap_or_default();
        let is_all = kinds.is_empty();
        let had_queue =
            (is_all || kinds.contains(&REMOTE_CONTROL_STREAM)) && connection.queue.take().is_some();
        if had_queue {
            kinds.retain(|kind| *kind != REMOTE_CONTROL_STREAM);
        }
        let sound = screen.sound();
        let is_ours = (had_queue && !is_all && kinds.is_empty()) || screen.end(&kinds);
        // (meanwhile the connection may have music again)
        let is_playing = sound
            .zip(connection.session.as_ref())
            .is_some_and(|(sound, session)| Arc::ptr_eq(&sound, session));
        if is_ours && is_playing && kinds.contains(&AUDIO_STREAM) {
            self.end_session(connection);
        }
        is_ours
    }

    fn set_rate_anchor(connection: &Ap2Connection, request: &Request) -> Result<(), u16> {
        let anchor = read_dict(request).ok_or(400u16)?;
        let session = connection.session.as_ref().ok_or(455u16)?;
        let rtp = anchor.get("rtpTime").as_uint().map(|rtp| rtp as u32);
        let clock_id = anchor.get("networkTimeTimelineID").as_uint().unwrap_or(0);
        let network = network_time_ns(&anchor).map(|ns| (ns, clock_id));
        session.set_rate_anchor(anchor.get("rate").as_real().unwrap_or(0.), rtp, network);
        Ok(())
    }

    fn flush_buffered(connection: &Ap2Connection, request: &Request) -> Result<(), u16> {
        let flush = read_dict(request).ok_or(400u16)?;
        if let Some(session) = &connection.session {
            let seq = |key| flush.get(key).as_uint().map(|seq| seq as u32);
            session.flush_buffered(&FlushRequest {
                from_seq: seq("flushFromSeq"),
                until_seq: seq("flushUntilSeq"),
            });
        }
        Ok(())
    }

    fn end_session(&self, connection: &mut Ap2Connection) {
        if let Some(session) = connection.session.take() {
            self.active_sessions.fetch_sub(1, Relaxed);
            session.stop();
            if let Some(host) = self.host.upgrade() {
                host.session_ended(&session);
                host.announcement_changed();
            }
        }
    }

    /// The video of an app ends when something else is played.
    fn end_videos(&self) {
        if let Some(playing) = &self.playing {
            playing.turn.fetch_add(1, AcqRel);
        }
    }

    fn clock(&self) -> Arc<PtpClock> {
        lock(&self.clock).get_or_insert_with(shared_clock).clone()
    }

    // --- the sender in control ---

    /// The sender of the connection can be controlled from now on, and the receiver is in its group (as
    /// shairport-sync does it).
    fn take_control(&self, connection: &Ap2Connection, client: IpAddr) {
        let group = connection.group.clone();
        if !group.id.is_empty() {
            let leader = if group.contains_leader { " (with a leader)" } else { "" };
            log::info!("AirPlay2: in the group {}{leader}", group.id);
        }
        let control = Control {
            owner: connection.id,
            client: Some(client),
            group,
            channel: connection.channel.clone(),
            has_played: connection.session.is_some(),
        };
        let before = {
            let mut current = lock(&self.control);
            let has_played = current.has_played && current.owner == connection.id;
            std::mem::replace(
                &mut *current,
                Control { has_played: control.has_played || has_played, ..control },
            )
        };
        let has_played = lock(&self.control).has_played;
        let relayed = has_played && connection.supports_relay;
        self.relay.set_sender(relayed.then(|| (connection.id, connection.channel.clone())));
        let Some(host) = self.host.upgrade() else { return };
        host.announcement_changed();
        if !connection.details.is_empty() {
            host.sender_details(connection.details.clone());
        }
        // (otherwise it's reported when the event channel is there)
        if current(&connection.channel).is_some() {
            host.remote_control(client, true);
        } else if let Some(old) = before.client.filter(|_| before.owner != connection.id) {
            host.remote_control(old, false);
        }
    }

    /// The connection and address of the sender which has played last and is still connected.
    pub fn player(&self) -> Option<(u64, IpAddr)> {
        let control = lock(&self.control);
        let client = control.client.filter(|_| control.has_played)?;
        Some((control.owner, client))
    }

    /// Another sender plays with AirPlay 1.
    pub fn forget_player(&self) {
        lock(&self.control).has_played = false;
        self.relay.set_sender(None);
    }

    fn release_control(&self, connection: u64) {
        let released = {
            let mut control = lock(&self.control);
            if control.owner != connection {
                return;
            }
            std::mem::take(&mut *control)
        };
        self.relay.set_sender(None);
        if let Some((host, client)) = self.host.upgrade().zip(released.client) {
            host.remote_control(client, false);
            host.announcement_changed();
        }
    }
}

/// The sender's group, for multi-room.
fn read_group(setup: &Plist) -> Option<Group> {
    if !setup.has("groupUUID") {
        return None;
    }
    let id = setup.get("groupUUID").as_str();
    // (it's announced: only the characters of a UUID)
    if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-') {
        log::warn!("AirPlay2: SETUP with an invalid groupUUID");
        return None;
    }
    let contains_leader = setup.get("groupContainsGroupLeader").as_bool().unwrap_or(false);
    Some(Group { id: id.into(), contains_leader })
}

#[cfg(test)]
#[path = "handler_tests.rs"]
mod tests;
