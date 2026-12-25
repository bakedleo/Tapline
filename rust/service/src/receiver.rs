//! One AirPlay receiver: the engine, its speakers, its feed for OBS and what the sender tells.

use crate::obs_feed::{FeedOptions, MUTE, ObsFeed, PeakMeter, volume_to_gain};
use crate::settings::conform;
use crate::shared_memory::{AudioRing, FLAG_SESSION, ID_CHARS, NowPlaying, Scope};
use crate::video::{ReceiverVideo, Shows, VideoProgram};
use base64::Engine as _;
use serde_json::{Value, json};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tapline_engine::airplay2::handler::RemoteCommand;
use tapline_engine::airplay2::home::Controller;
use tapline_engine::clock::local_time_ns;
use tapline_engine::dmap::TrackInfo;
use tapline_engine::output::pipe::AudioPipe;
use tapline_engine::output::wasapi::{OutputContext, OutputSettings, RefusedDevices, play};
use tapline_engine::receiver::{Cover, Identity, Receiver as Engine, ReceiverConfig, ReceiverEvents, Remote};
use tapline_engine::session::AudioHost;
use tapline_engine::video::log::TestLog;
use tapline_engine::video::{VIDEO_FEATURES, VideoConfig};

/// Audio within this time: it's playing.
const PLAYING: Duration = Duration::from_millis(1500);
/// ... there is a session (a short pause doesn't end it).
const SESSION: Duration = Duration::from_secs(5);
/// ... the receiver is in use (a pause between songs).
const IN_USE: Duration = Duration::from_secs(30);
/// Steps of the volume keys: 16 over the 30 dB of the slider.
const VOLUME_STEP: i64 = 1875;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// --- the settings of a receiver ---

pub fn default_name() -> String {
    let name = crate::network::computer_name();
    let lower = name.to_lowercase();
    // (names which Windows has made up)
    let made_up = ["desktop-", "laptop-", "win-"].iter().any(|prefix| lower.starts_with(prefix));
    if name.is_empty() || made_up { "Tapline".into() } else { name }
}

fn defaults() -> Value {
    json!({
        "name": default_name(),
        "appearAs": "speaker",
        "airplay2": true,
        "airplay1": true,
        "password": "",
        // it can be added to an Apple Home
        "appleHome": true,
        // (0.2.0 to 0.2.3 had it off, without anyone's choice: it's switched on once)
        "appleHomeDefault": true,
        // other Apple devices see and control what plays
        "relay": true,
        "speakers": {
            "device": "default",
            // what the app calls it while it's unplugged
            "deviceName": "",
            "followVolume": true,
            "offsetMs": 0,
            "exclusive": false,
            "latency": "balanced",
        },
        "obs": {
            "enabled": true,
            "gainDb": -6.0,
            "followMute": true,
            "limiter": true,
            "timing": "speakers",
            "paused": false,
            "faderToSender": false,
        },
    })
}

pub fn is_valid_id(id: &str) -> bool {
    let valid = |b: u8| b.is_ascii_digit() || b.is_ascii_lowercase();
    !id.is_empty() && id.len() < ID_CHARS && id.bytes().all(valid)
}

pub fn new_id() -> String {
    let mut random = [0u8; 8];
    // (without random numbers Windows doesn't run)
    let _ = getrandom::fill(&mut random);
    random.iter().map(|b| char::from(b"0123456789abcdefghijklmnopqrstuvwxyz"[usize::from(b % 36)])).collect()
}

/// The settings of a receiver with all fields, "id" and "identity" included.
pub fn conform_entry(value: &Value, id: &str) -> Value {
    let mut entry = conform(&defaults(), value);
    entry["id"] = id.into();
    entry["identity"] = value["identity"].as_str().unwrap_or("").into();
    if value["appleHomeDefault"].is_null() {
        entry["appleHome"] = true.into();
    }
    let in_use = is_true(&entry["appleHome"]);
    entry["homeControllers"] = value["homeControllers"].as_str().filter(|_| in_use).unwrap_or("").into();
    let name = entry["name"].as_str().unwrap_or("").trim().to_owned();
    entry["name"] = if name.is_empty() { default_name() } else { name }.into();
    // iOS has an icon for these only (tested on an iPhone: a Mac or an AirPort Express is a speaker)
    if !matches!(entry["appearAs"].as_str(), Some("homepod" | "homepodmini")) {
        entry["appearAs"] = "speaker".into();
    }
    entry
}

/// What others may see: not the keys, and of the password only whether there is one.
pub fn public_entry(mut entry: Value) -> Value {
    if let Value::Object(fields) = &mut entry {
        fields.remove("identity");
        fields.remove("appleHomeDefault");
        let controllers = fields.remove("homeControllers");
        fields.insert("inHome".into(), controllers.is_some_and(|list| list != "").into());
        let has_password = fields.get("password").and_then(Value::as_str).is_some_and(|p| !p.is_empty());
        fields.insert("hasPassword".into(), has_password.into());
        fields.insert("password".into(), "".into());
    }
    entry
}

/// The identity as the settings have it: JSON as text, in the format of the C++ version.
pub fn identity_to_text(identity: &Identity) -> String {
    json!({
        "HWaddress": identity.hw_address,
        "AirPlay2Key": identity.key,
        "AirPlay2Pi": identity.pi,
        "AirPlay2Psi": identity.psi,
    })
    .to_string()
}

pub fn identity_from_text(text: &str) -> Option<Identity> {
    fn bytes<const N: usize>(value: &Value) -> Option<[u8; N]> {
        let bytes = value.as_array()?.iter().map(|b| u8::try_from(b.as_u64()?).ok());
        bytes.collect::<Option<Vec<u8>>>()?.try_into().ok()
    }
    let value: Value = serde_json::from_str(text).ok()?;
    let uuid = |key: &str| Some(value[key].as_str()?.to_owned()).filter(|uuid| uuid.len() == 36);
    Some(Identity {
        hw_address: bytes(&value["HWaddress"])?,
        key: bytes(&value["AirPlay2Key"])?,
        pi: uuid("AirPlay2Pi")?,
        psi: uuid("AirPlay2Psi")?,
    })
}

/// The devices of the Apple Home, as text as well. Empty: it isn't in one.
fn controllers_to_text(controllers: &[Controller]) -> String {
    if controllers.is_empty() {
        return String::new();
    }
    let entry = |c: &Controller| json!({ "id": c.id, "key": c.key, "admin": c.admin });
    controllers.iter().map(entry).collect::<Value>().to_string()
}

fn controllers_from_text(text: &str) -> Vec<Controller> {
    let controller = |value: &Value| {
        let key = value["key"].as_array()?.iter().map(|b| u8::try_from(b.as_u64()?).ok());
        Some(Controller {
            id: value["id"].as_str()?.to_owned(),
            key: key.collect::<Option<Vec<u8>>>()?.try_into().ok()?,
            admin: is_true(&value["admin"]),
        })
    };
    let list: Value = serde_json::from_str(text).unwrap_or_default();
    list.as_array().into_iter().flatten().filter_map(controller).collect()
}

/// Maker and model. As other makers do it, Tapline announces its own name (iOS shows a speaker for every
/// model it doesn't know); the HomePods have no maker in their announcement.
pub fn maker_and_model(appear_as: &Value) -> (&'static str, &'static str) {
    match appear_as.as_str() {
        Some("homepod") => ("", "AudioAccessory1,1"),
        Some("homepodmini") => ("", "AudioAccessory5,1"),
        _ => ("Zehner Software", "Tapline"),
    }
}

fn is_true(value: &Value) -> bool {
    value.as_bool().unwrap_or(false)
}

#[derive(Clone)]
struct Speakers {
    off: bool,
    follow_volume: bool,
    output: OutputSettings,
    start_fill_ns: i64,
    resend_queue_packets: usize,
}

impl Speakers {
    fn new(settings: &Value) -> Self {
        let device = settings["device"].as_str().unwrap_or("default");
        let off = device == "off";
        let (start_fill_ms, resend_queue_packets, buffer_ms) = match settings["latency"].as_str() {
            Some("minimal") => (100, 16, 10),
            Some("stable") => (700, 64, 40),
            _ => (250, 24, 20),
        };
        Self {
            off,
            follow_volume: is_true(&settings["followVolume"]),
            output: OutputSettings {
                // (switched off it still plays, silence: OBS and the timing go on as before)
                device: if off { "default" } else { device }.into(),
                exclusive: is_true(&settings["exclusive"]) && !off,
                buffer_ms,
            },
            start_fill_ns: start_fill_ms * 1_000_000,
            resend_queue_packets,
        }
    }
}

fn feed_options(settings: &Value) -> FeedOptions {
    FeedOptions {
        enabled: is_true(&settings["enabled"]),
        paused: is_true(&settings["paused"]),
        gain_db: settings["gainDb"].as_f64().unwrap_or(-6.).clamp(-30., 6.) as f32,
        follow_mute: is_true(&settings["followMute"]),
        limiter: is_true(&settings["limiter"]),
        low_latency: settings["timing"] == "low-latency",
    }
}

// --- what happens in the engine ---

#[derive(Default)]
struct Song {
    track: TrackInfo,
    cover: Option<Cover>,
    cover_version: u32,
    /// when and for which album the cover came
    cover_at: Option<Instant>,
    cover_album: String,
    /// the cover is that of the song before: it goes then
    cover_drop_at: Option<Instant>,
}

/// The side of the engine's threads.
struct Live {
    name: String,
    ring: Arc<AudioRing>,
    feed: ObsFeed,
    now_playing: NowPlaying,
    speakers: Arc<Mutex<Speakers>>,
    refused: Arc<RefusedDevices>,
    /// of the sender, in 1/1000 dB
    volume: AtomicI64,
    speaker_peak: PeakMeter,
    /// when audio was last heard; 0: not in this session
    last_audio_ns: AtomicI64,
    song: Mutex<Song>,
    remote: Mutex<Option<Remote>>,
    /// the changed list of the Apple Home, to be saved
    home: Mutex<Option<Vec<Controller>>>,
    /// is it announced in the network, and if not, why
    published: Mutex<Result<(), String>>,
    status_changed: AtomicBool,
    /// it takes screens and the videos of apps, too
    has_video: AtomicBool,
}

impl Live {
    fn heard_within(&self, time: Duration) -> bool {
        let last = self.last_audio_ns.load(Relaxed);
        last != 0 && local_time_ns() - last < time.as_nanos() as i64
    }

    fn status_changed(&self) {
        self.status_changed.store(true, Relaxed);
    }

    fn set_cover(&self, song: &mut Song, cover: Option<Cover>) {
        self.now_playing.set_art(
            cover.as_ref().map_or(&[], |cover| &cover.data),
            cover.as_ref().map_or("", |cover| cover.mime),
        );
        song.cover = cover;
        song.cover_version += 1;
        song.cover_drop_at = None;
        self.status_changed();
    }

    /// Some apps send no cover with a new song. That of the song before goes, except within an album:
    /// a sender may not send the same picture again.
    fn drop_old_cover(&self, now: Instant) {
        let mut song = lock(&self.song);
        if song.cover_drop_at.is_none_or(|at| now < at) {
            return;
        }
        song.cover_drop_at = None;
        let same_album = !song.track.album.is_empty() && song.track.album == song.cover_album;
        if song.cover.is_some() && !same_album {
            self.set_cover(&mut song, None);
        }
    }

    fn set_track(&self, song: &mut Song, track: TrackInfo) {
        self.now_playing.set_track(&track.title, &track.artist, &track.album);
        song.track = track;
        self.status_changed();
    }

    /// The sender has gone, with its song and its controls.
    fn clear_sender(&self) {
        log::info!("{}: the sender has gone", self.name);
        let mut song = lock(&self.song);
        self.set_track(&mut song, TrackInfo::default());
        self.set_cover(&mut song, None);
        *lock(&self.remote) = None;
        self.last_audio_ns.store(0, Relaxed);
    }
}

impl Live {
    fn take_pcm(&self, samples: &[f32], sample_rate: u32, due_ns: i64) {
        self.feed.set_sender_volume(self.volume.load(Relaxed));
        self.feed.process(samples, sample_rate, 2, due_ns);
        let peak = samples.iter().fold(0f32, |peak, sample| peak.max(sample.abs()));
        // the meter shows what the speakers play
        self.speaker_peak.add(peak * self.speaker_gain());
        if peak > 0. {
            self.last_audio_ns.store(local_time_ns(), Relaxed);
        }
    }
}

impl AudioHost for Live {
    fn speaker_gain(&self) -> f32 {
        let speakers = lock(&self.speakers);
        if speakers.off {
            0.
        } else if speakers.follow_volume {
            volume_to_gain(self.volume.load(Relaxed))
        } else {
            1.
        }
    }

    fn on_pcm(&self, samples: &[f32], sample_rate: u32, due_ns: i64) {
        self.feed.set_timed(false);
        self.take_pcm(samples, sample_rate, due_ns);
    }

    fn on_flush(&self) {
        self.feed.flush();
    }

    fn play(&self, pipe: Arc<AudioPipe>) -> io::Result<JoinHandle<()>> {
        let speakers = self.speakers.clone();
        let settings = Arc::new(move || lock(&speakers).output.clone());
        play(pipe, OutputContext { settings, refused: self.refused.clone() })
    }

    fn start_fill_ns(&self) -> i64 {
        lock(&self.speakers).start_fill_ns
    }

    fn resend_queue_packets(&self) -> usize {
        lock(&self.speakers).resend_queue_packets
    }
}

impl ReceiverEvents for Live {
    fn published(&self, result: io::Result<()>) {
        match &result {
            Ok(()) => log::info!("{}: announced in the network", self.name),
            Err(e) => log::error!("{}: can't be announced in the network: {e}", self.name),
        }
        *lock(&self.published) = result.map_err(|e| e.to_string());
        self.status_changed();
    }

    fn track_changed(&self, track: TrackInfo) {
        let mut song = lock(&self.song);
        let old = &song.track;
        let is_new = !old.title.is_empty() && (old.title != track.title || old.artist != track.artist);
        if is_new && song.cover.is_some() {
            let now = Instant::now();
            // a cover just before the title belongs to it
            if song.cover_at.is_some_and(|at| now - at < Duration::from_secs(3)) {
                song.cover_album = track.album.clone();
            } else {
                song.cover_drop_at = Some(now + Duration::from_secs(1));
            }
        }
        self.set_track(&mut song, track);
    }

    fn cover_changed(&self, cover: Option<Cover>) {
        let mut song = lock(&self.song);
        song.cover_at = Some(Instant::now());
        song.cover_album = song.track.album.clone();
        self.set_cover(&mut song, cover);
    }

    fn remote_changed(&self, remote: Option<&Remote>) {
        *lock(&self.remote) = remote.cloned();
        self.status_changed();
    }

    fn home_changed(&self, controllers: Vec<Controller>) {
        *lock(&self.home) = Some(controllers);
    }

    fn volume_changed(&self, milli_db: i64) {
        self.volume.store(milli_db, Relaxed);
        self.status_changed();
    }
}

// --- the receiver ---

struct SeekCheck {
    target_ms: i64,
    from_ms: i64,
    sent: Instant,
}

/// Not every AirPlay 2 sender takes a "seek to position". One which doesn't gets 15 s skips.
#[derive(Default)]
struct Seeking {
    sender: Option<Remote>,
    works: Option<bool>,
    check: Option<SeekCheck>,
}

/// "The fader in OBS sets the AirPlay volume"
#[derive(Default)]
struct Fader {
    /// what was sent last
    db: f64,
    milli_db: i64,
    /// until then the volume messages of the sender are late echoes
    hold_until: Option<Instant>,
}

#[derive(Default)]
struct Running {
    engine: Option<Arc<Engine>>,
    /// why there is none
    error: String,
}

#[derive(Default)]
struct TickState {
    is_playing: bool,
    /// what is shown, and whether its window is hidden
    video: (Option<Shows>, bool),
    last_session: Option<Instant>,
    sender: String,
    fader: Fader,
}

pub struct Receiver {
    id: String,
    video: Arc<ReceiverVideo>,
    entry: Mutex<Value>,
    live: Arc<Live>,
    running: Mutex<Running>,
    restart: AtomicBool,
    seeking: Mutex<Seeking>,
    tick: Mutex<TickState>,
}

impl Receiver {
    /// `entry`: see [`conform_entry`]. The first tick starts it.
    pub fn new(
        entry: Value,
        scope: Scope,
        refused: Arc<RefusedDevices>,
        program: Arc<VideoProgram>,
        has_video: bool,
    ) -> io::Result<Self> {
        let id = entry["id"].as_str().unwrap_or("").to_owned();
        let ring = Arc::new(AudioRing::create(scope, &id)?);
        let live = Live {
            name: format!("receiver {id}"),
            feed: ObsFeed::new(ring.clone(), feed_options(&entry["obs"])),
            ring,
            now_playing: NowPlaying::create(scope, &id)?,
            speakers: Arc::new(Mutex::new(Speakers::new(&entry["speakers"]))),
            refused,
            volume: AtomicI64::new(0),
            speaker_peak: PeakMeter::default(),
            last_audio_ns: AtomicI64::new(0),
            song: Mutex::default(),
            remote: Mutex::default(),
            home: Mutex::default(),
            published: Mutex::new(Err(String::new())),
            status_changed: AtomicBool::new(true),
            has_video: AtomicBool::new(has_video),
        };
        let speakers = live.speakers.clone();
        let live = Arc::new(live);
        let video = ReceiverVideo {
            program,
            receiver: id.clone(),
            device: Box::new(move || match &*lock(&speakers).output.device {
                "default" => String::new(),
                device => device.into(),
            }),
            copy: Arc::new({
                let live = Arc::downgrade(&live);
                move |sound| match (live.upgrade(), sound) {
                    (Some(live), Some((samples, rate, due_ns))) => {
                        live.feed.set_timed(true);
                        live.take_pcm(samples, rate, due_ns);
                    }
                    (Some(live), None) => live.feed.flush(),
                    _ => {}
                }
            }),
            is_low_latency: Box::new({
                let live = Arc::downgrade(&live);
                move || live.upgrade().is_some_and(|live| live.feed.is_low_latency())
            }),
        };
        Ok(Self {
            id,
            video: Arc::new(video),
            entry: Mutex::new(entry),
            live,
            running: Mutex::default(),
            restart: AtomicBool::new(true),
            seeking: Mutex::default(),
            tick: Mutex::default(),
        })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn entry(&self) -> Value {
        lock(&self.entry).clone()
    }

    pub fn name(&self) -> String {
        lock(&self.entry)["name"].as_str().unwrap_or("").into()
    }

    /// New settings. Those of the speakers and of the OBS feed reach a running session, the others
    /// restart the receiver.
    pub fn apply(&self, mut entry: Value) {
        *lock(&self.live.speakers) = Speakers::new(&entry["speakers"]);
        self.live.feed.set_options(feed_options(&entry["obs"]));
        let old = {
            let mut current = lock(&self.entry);
            // (the home may have changed since the new settings were made)
            entry["homeControllers"] =
                if is_true(&entry["appleHome"]) { current["homeControllers"].clone() } else { "".into() };
            std::mem::replace(&mut *current, entry.clone())
        };
        if ["name", "appearAs", "airplay1", "airplay2", "password", "appleHome", "relay"]
            .iter()
            .any(|&key| old[key] != entry[key])
        {
            self.request_restart();
        }
    }

    /// Takes screens and videos from now on, or not.
    pub fn set_video(&self, on: bool) {
        if self.live.has_video.swap(on, Relaxed) != on {
            self.request_restart();
        }
    }

    /// Also ends the session. It happens in the next tick.
    pub fn request_restart(&self) {
        self.restart.store(true, Relaxed);
    }

    pub fn stop(&self) {
        let engine = lock(&self.running).engine.take();
        drop(engine);
    }

    fn engine(&self) -> Option<Arc<Engine>> {
        lock(&self.running).engine.clone()
    }

    /// Creates the identity if there is none yet: true.
    fn start_engine(&self) -> bool {
        self.stop();
        *lock(&self.live.published) = Err(String::new());
        self.live.status_changed();
        let entry = self.entry();
        let (airplay1, airplay2) = (is_true(&entry["airplay1"]), is_true(&entry["airplay2"]));
        let password = entry["password"].as_str().unwrap_or("").to_owned();
        if !airplay1 && !airplay2 {
            let error = "AirPlay 1 and 2 are both switched off";
            log::info!("{}: off: {error}", self.live.name);
            lock(&self.running).error = error.into();
            return false;
        }
        let known = identity_from_text(entry["identity"].as_str().unwrap_or(""));
        let is_new = known.is_none();
        let identity = known.unwrap_or_else(Identity::generate);
        if is_new {
            log::info!("{}: a new identity", self.live.name);
            lock(&self.entry)["identity"] = identity_to_text(&identity).into();
        }
        let home = is_true(&entry["appleHome"])
            .then(|| controllers_from_text(entry["homeControllers"].as_str().unwrap_or("")));
        let (manufacturer, model) = maker_and_model(&entry["appearAs"]);
        let config = ReceiverConfig {
            name: entry["name"].as_str().unwrap_or("").into(),
            identity,
            manufacturer: manufacturer.into(),
            model: model.into(),
            airplay1,
            airplay2,
            password,
            home,
            relay: is_true(&entry["relay"]),
            video: self.live.has_video.load(Relaxed).then(|| VideoConfig {
                features: VIDEO_FEATURES,
                legacy: false,
                log: TestLog::with_others(),
                who: self.live.name.clone(),
                screen: Some(self.video.clone()),
                player: Some(self.video.clone()),
            }),
        };
        let volume = self.live.volume.load(Relaxed);
        let result = Engine::start(config, self.live.clone(), volume);
        let mut running = lock(&self.running);
        *running = match result {
            Ok(engine) => Running { engine: Some(Arc::new(engine)), error: String::new() },
            Err(e) => {
                log::error!("{}: can't start: {e}", self.live.name);
                Running { engine: None, error: e.to_string() }
            }
        };
        is_new
    }

    /// The Apple Home has changed.
    fn take_home(&self) -> bool {
        let Some(controllers) = lock(&self.live.home).take() else { return false };
        let mut entry = lock(&self.entry);
        let in_use = is_true(&entry["appleHome"]);
        if in_use {
            entry["homeControllers"] = controllers_to_text(&controllers).into();
        }
        in_use
    }

    /// Every 50 ms. True: the entry has changed (to be saved).
    pub fn tick(self: &Arc<Self>) -> bool {
        let home_changed = self.take_home();
        let entry_changed = self.restart.swap(false, Relaxed) && self.start_engine() || home_changed;
        let live = &self.live;
        let now = Instant::now();
        let mut tick = lock(&self.tick);
        let engine = self.engine();

        live.ring.heartbeat();
        live.ring.set_sender_gain(volume_to_gain(live.volume.load(Relaxed)));
        live.ring.set_flag(FLAG_SESSION, live.heard_within(SESSION));
        live.now_playing.heartbeat();
        live.drop_old_cover(now);
        if let Some(text) = live.feed.report() {
            log::info!("{}: {text}", live.name);
        }

        let client = engine.as_ref().and_then(|engine| engine.client());
        if client.is_some() {
            tick.last_session = Some(now);
        } else if tick.last_session.is_some_and(|last| now - last > Duration::from_secs(2)) {
            tick.last_session = None;
            if let Some(engine) = &engine {
                engine.forget_remote();
            }
            live.clear_sender();
        }
        if client.is_some() || tick.last_session.is_none() {
            let sender = client.map(|client| client.to_string()).unwrap_or_default();
            if sender != tick.sender {
                live.ring.set_sender(&sender);
                tick.sender = sender;
            }
        }
        let progress = engine.as_ref().and_then(|engine| progress_ms(engine));
        let is_playing = self.is_playing();
        let video = (self.video.program.shows(&self.id), self.video.program.is_hidden());
        let is_other_video = std::mem::replace(&mut tick.video, video) != video;
        if std::mem::replace(&mut tick.is_playing, is_playing) != is_playing || is_other_video {
            live.status_changed();
        }
        live.now_playing.set_progress(is_playing, progress);
        self.check_seek(progress.map(|(position, _)| position));
        if let Some(engine) = &engine {
            self.follow_fader(&mut tick.fader, engine, now);
        }
        entry_changed
    }

    fn follow_fader(&self, fader: &mut Fader, engine: &Engine, now: Instant) {
        let moved = self.live.ring.take_fader();
        let holding = fader.hold_until.is_some_and(|until| now < until);
        let enabled = is_true(&lock(&self.entry)["obs"]["faderToSender"]);
        if let Some(gain) = moved.filter(|_| enabled && self.live.heard_within(SESSION)) {
            let db = if gain <= 0. { -144. } else { 20. * f64::from(gain).log10() };
            let db = if db < -30. { -144. } else { db.min(0.) };
            // While it's dragged the steps start from what was sent last, so the slider of the phone
            // only moves the same way as the fader.
            if engine.send_volume(db, holding.then_some(fader.db)) {
                // The sender doesn't send the volume back: as with a HomePod the receiver applies it.
                *fader = Fader {
                    db,
                    milli_db: self.set_volume(db),
                    hold_until: Some(now + Duration::from_millis(1500)),
                };
            }
        } else if holding && self.live.volume.load(Relaxed) != fader.milli_db {
            self.store_volume(fader.milli_db);
        }
    }

    // --- control ---

    fn store_volume(&self, milli_db: i64) {
        self.live.volume.store(milli_db, Relaxed);
        if let Some(engine) = self.engine() {
            engine.set_volume(milli_db);
        }
        self.live.status_changed();
    }

    /// The level here, as if the sender had set it: -30 to 0 dB, lower is mute.
    pub fn set_volume(&self, db: f64) -> i64 {
        let milli_db = if db > -30. { (db.min(0.) * 1000.).round() as i64 } else { MUTE };
        self.store_volume(milli_db);
        milli_db
    }

    /// The same, and the slider of the sender follows.
    pub fn set_sender_volume(&self, db: f64) -> i64 {
        let before = self.live.volume.load(Relaxed) as f64 / 1000.;
        let milli_db = self.set_volume(db);
        let db = milli_db as f64 / 1000.;
        if let Some(engine) = self.engine() {
            match engine.remote() {
                Some(Remote::EventChannel { .. }) => engine.send_volume(db, Some(before)),
                Some(Remote::Dacp { .. }) => engine.send_dacp_volume(db),
                None => false,
            };
        }
        milli_db
    }

    pub fn step_volume(&self, up: bool) -> bool {
        let Some(engine) = self.engine() else { return false };
        if let Some(Remote::Dacp { .. }) = engine.remote() {
            return engine.step_dacp_volume(up);
        }
        // (there is no such command)
        let volume = self.live.volume.load(Relaxed);
        self.store_volume(match (up, volume) {
            (true, ..-30_000) => -30_000,
            (true, volume) => (volume + VOLUME_STEP).min(0),
            (false, volume) if volume - VOLUME_STEP < -30_000 => MUTE,
            (false, volume) => volume - VOLUME_STEP,
        });
        true
    }

    pub fn send(&self, command: RemoteCommand) -> bool {
        self.engine().is_some_and(|engine| engine.send(command))
    }

    pub fn seek(self: &Arc<Self>, position_ms: i64) -> bool {
        let Some(engine) = self.engine() else { return false };
        let Some((position, duration)) = progress_ms(&engine) else { return false };
        let target = position_ms.clamp(0, duration);
        let remote = engine.remote();
        let mut seeking = lock(&self.seeking);
        if seeking.sender != remote {
            *seeking = Seeking { sender: remote.clone(), ..Default::default() };
        }
        if let Some(Remote::EventChannel { .. }) = remote {
            if seeking.works == Some(false) {
                self.skip_by(target - position);
                return true;
            }
            if seeking.works.is_none() {
                let check = SeekCheck { target_ms: target, from_ms: position, sent: Instant::now() };
                seeking.check = Some(check);
            }
        }
        drop(seeking);
        engine.send(RemoteCommand::Seek(target as u64))
    }

    /// 15 seconds
    pub fn skip(self: &Arc<Self>, forward: bool) -> bool {
        let Some(engine) = self.engine() else { return false };
        match engine.remote() {
            Some(Remote::EventChannel { .. }) => {
                engine.send(if forward { RemoteCommand::SkipForward } else { RemoteCommand::SkipBackward })
            }
            Some(Remote::Dacp { .. }) => progress_ms(&engine)
                .is_some_and(|(position, _)| self.seek(position + if forward { 15_000 } else { -15_000 })),
            None => false,
        }
    }

    /// As many skips as come closest, in the background: they need some time in between.
    fn skip_by(self: &Arc<Self>, delta_ms: i64) {
        let steps = ((delta_ms.abs() + 7500) / 15_000).min(20);
        let this = self.clone();
        let result = std::thread::Builder::new().name("skips".into()).spawn(move || {
            for _ in 0..steps {
                if !this.skip(delta_ms > 0) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
        });
        if let Err(e) = result {
            log::warn!("{}: can't skip: {e}", self.live.name);
        }
    }

    /// Has the sender gone where it should?
    fn check_seek(self: &Arc<Self>, position_ms: Option<i64>) {
        let remote = lock(&self.live.remote).clone();
        let mut seeking = lock(&self.seeking);
        if seeking.sender != remote {
            *seeking = Seeking { sender: remote, ..Default::default() };
        }
        let (Some(check), Some(position)) = (&seeking.check, position_ms) else { return };
        // (a small move can't be told apart from none)
        let is_far = (check.target_ms - check.from_ms).abs() >= 4000;
        let missing = check.target_ms - position;
        let has_arrived = is_far && missing.abs() < 4000;
        if is_far && !has_arrived && check.sent.elapsed() < Duration::from_secs(3) {
            return;
        }
        seeking.check = None;
        if is_far {
            seeking.works = Some(has_arrived);
            let result = if has_arrived { "takes" } else { "ignores" };
            log::info!("{}: the sender {result} seeking", self.live.name);
            self.live.status_changed();
            if !has_arrived {
                self.skip_by(missing);
            }
        }
    }

    pub fn play_chime(&self) {
        self.live.feed.play_chime();
    }

    /// A chat bot asks for the song.
    pub fn request_show(&self) {
        self.live.now_playing.request_show();
    }

    // --- state ---

    pub fn track(&self) -> TrackInfo {
        lock(&self.live.song).track.clone()
    }

    pub fn is_playing(&self) -> bool {
        // (a sender which pauses says so)
        self.live.heard_within(PLAYING) && !self.engine().is_some_and(|engine| engine.is_paused())
    }

    /// Playing, or an OBS which uses it is live: not a good time for an update.
    pub fn is_in_use(&self) -> bool {
        self.live.heard_within(IN_USE)
            || self.live.ring.is_obs_live()
            || self.video.program.shows(&self.id).is_some()
    }

    pub fn take_status_changed(&self) -> bool {
        self.live.status_changed.swap(false, Relaxed)
    }

    pub fn status_changed(&self) {
        self.live.status_changed();
    }

    /// None: it's running.
    fn error(&self) -> Option<String> {
        let error = lock(&self.running).error.clone();
        if !error.is_empty() {
            return Some(error);
        }
        lock(&self.live.published).clone().err()
    }

    pub fn meters(&self) -> Value {
        json!({
            "receiver": self.id,
            "speakers": self.live.speaker_peak.take(),
            "obs": self.live.feed.take_peak(),
            "obsReaders": self.live.ring.readers(),
        })
    }

    pub fn status(&self) -> Value {
        let engine = self.engine();
        let is_playing = self.is_playing();
        let progress = engine.as_ref().and_then(|engine| progress_ms(engine));
        let (position, duration) = progress.unwrap_or((-1, 0));
        let remote = lock(&self.live.remote).clone();
        let client = match &remote {
            Some(Remote::Dacp { client, .. } | Remote::EventChannel { client }) => Some(*client),
            None => engine.as_ref().and_then(|engine| engine.client()),
        };
        let seek = match lock(&self.seeking).works {
            None => "unknown",
            Some(true) => "yes",
            Some(false) => "no",
        };
        let error = self.error();
        let song = lock(&self.live.song);
        json!({
            "receiver": self.id,
            "name": self.name(),
            "running": error.is_none(),
            "receiving": is_playing,
            // what the window shows for it
            "video": match self.video.program.shows(&self.id) {
                None => "",
                Some(Shows::Screen) => "screen",
                Some(Shows::Video) => "app",
            },
            "videoHidden": self.video.program.shows(&self.id).is_some() && self.video.program.is_hidden(),
            "connection": engine.as_ref().map(|engine| engine.connection_info()).unwrap_or_default(),
            "sender": engine.as_ref().map(|engine| engine.sender_details()).unwrap_or_default(),
            "senderAddress": client.map(|client| client.to_string()).unwrap_or_default(),
            "track": song.track.title,
            "artist": song.track.artist,
            "album": song.track.album,
            "hasArtwork": song.cover.is_some(),
            "artworkVersion": song.cover_version,
            "airplay2": matches!(remote, Some(Remote::EventChannel { .. })),
            "canControl": remote.is_some(),
            "seek": seek,
            "positionMs": position,
            "durationMs": duration,
            "senderVolumeDb": self.live.volume.load(Relaxed) as f64 / 1000.,
            "port": engine.as_ref().map_or(0, |engine| engine.port()),
            "error": error.unwrap_or_default(),
        })
    }

    pub fn health(&self) -> Value {
        let error = self.error();
        json!({
            "id": format!("receiver:{}", self.id),
            "label": format!("AirPlay receiver \"{}\"", self.name()),
            "ok": error.is_none(),
            "detail": error.unwrap_or_else(|| "Advertised".into()),
        })
    }

    pub fn artwork(&self) -> Value {
        let song = lock(&self.live.song);
        let data = song.cover.as_ref().map_or(&[][..], |cover| &cover.data);
        json!({
            "version": song.cover_version,
            "type": song.cover.as_ref().map_or("", |cover| cover.mime),
            "data": base64::engine::general_purpose::STANDARD.encode(data),
        })
    }

    /// For tests without a sender: as if one had sent this.
    pub fn pretend(&self, track: TrackInfo, cover: Option<Cover>) {
        if cover.is_some() {
            self.live.cover_changed(cover);
        }
        self.live.track_changed(track);
    }
}

/// Position and duration, if the sender tells them.
fn progress_ms(engine: &Engine) -> Option<(i64, i64)> {
    let progress = engine.progress().filter(|progress| progress.duration > 0)?;
    Some((i64::from(progress.position) * 1000, i64::from(progress.duration) * 1000))
}
