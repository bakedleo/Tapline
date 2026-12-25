//! The receivers: 1 to 10, each with its own name, speakers, identity and OBS feed. The settings
//! section "receivers" is { "list": [ entry, ... ] }, see [`crate::receiver::conform_entry`].

use crate::links::{LinkResolver, Lookup};
use crate::receiver::{Receiver, conform_entry, default_name, is_valid_id, new_id, public_entry};
use crate::settings::{Settings, merge_patch};
use crate::shared_memory::{FeedDirectory, MAX_RECEIVERS, Scope};
use crate::song::{format_song, share_defaults};
use crate::song_server::{SongServer, Songs, announce};
use crate::video::VideoProgram;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tapline_engine::airplay2::handler::RemoteCommand;
use tapline_engine::dmap::TrackInfo;
use tapline_engine::output::wasapi::{RefusedDevices, list_devices};
use tapline_engine::receiver::Cover;
use tapline_ipc::server::RpcResult;
use tapline_ipc::{RpcError, RpcServer};

const TICK: Duration = Duration::from_millis(50);
const STATUS_INTERVAL: Duration = Duration::from_secs(1);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What was announced to Streamer.bot for a receiver.
struct Announced {
    track: TrackInfo,
    since: Instant,
    sent: bool,
}

pub struct Receivers {
    settings: Arc<Settings>,
    rpc: Arc<RpcServer>,
    directory: Option<Arc<FeedDirectory>>,
    scope: Scope,
    refused: Arc<RefusedDevices>,
    list: Mutex<Vec<Arc<Receiver>>>,
    /// one change of the list at a time
    changing: Mutex<()>,
    video: Arc<VideoProgram>,
    links: OnceLock<LinkResolver>,
    songs: OnceLock<SongServer>,
    stop: Mutex<bool>,
    wake: Condvar,
    worker: Mutex<Option<JoinHandle<()>>>,
}

/// "name", or "name 2", ... if it's taken. (On the network the names must differ.)
fn unique_name(base: &str, is_taken: impl Fn(&str) -> bool) -> String {
    let numbered = (2..).map(|n| format!("{base} {n}"));
    std::iter::once(base.to_owned()).chain(numbered).find(|name| !is_taken(name)).unwrap_or_default()
}

/// The entries of the settings, all of them usable; at least one.
fn load_entries(stored: &Value) -> Vec<Value> {
    let mut entries: Vec<Value> = Vec::new();
    let list = stored["list"].as_array().cloned().unwrap_or_default();
    for item in list.iter().filter(|item| item.is_object()).take(MAX_RECEIVERS) {
        let id = item["id"].as_str().filter(|id| is_valid_id(id) && entries.iter().all(|e| e["id"] != **id));
        let mut entry = conform_entry(item, &id.map_or_else(new_id, str::to_owned));
        let name = unique_name(entry["name"].as_str().unwrap_or(""), |name| {
            entries.iter().any(|entry| entry["name"] == name)
        });
        entry["name"] = name.into();
        entries.push(entry);
    }
    if entries.is_empty() {
        entries.push(conform_entry(&json!({}), &new_id()));
    }
    entries
}

fn text<'a>(params: &'a Value, key: &str) -> &'a str {
    params[key].as_str().unwrap_or("")
}

impl Receivers {
    /// Registers the settings and the methods. Before the settings are loaded.
    pub fn new(
        settings: Arc<Settings>,
        rpc: Arc<RpcServer>,
        directory: Option<Arc<FeedDirectory>>,
        scope: Scope,
        console: bool,
    ) -> Arc<Self> {
        settings.register_defaults("share", share_defaults());
        // screens and the videos of apps; without it a receiver is for music only
        settings.register_defaults("video", json!({ "enabled": true }));
        let video = VideoProgram::new(&rpc);
        let this = Arc::new(Self {
            settings: settings.clone(),
            rpc,
            directory,
            scope,
            refused: Arc::default(),
            list: Mutex::default(),
            changing: Mutex::default(),
            video,
            links: OnceLock::new(),
            songs: OnceLock::new(),
            stop: Mutex::new(false),
            wake: Condvar::new(),
            worker: Mutex::default(),
        });
        let weak = Arc::downgrade(&this);
        settings.subscribe(move |section, value| {
            let Some(this) = weak.upgrade() else { return };
            match section {
                "share" => this.apply_share(value),
                "video" => {
                    for receiver in this.receivers() {
                        receiver.set_video(value["enabled"] == true);
                    }
                }
                _ => {}
            }
        });
        this.register_methods(console);
        this
    }

    fn new_receiver(&self, entry: Value) -> io::Result<Receiver> {
        let has_video = self.settings.get("video")["enabled"] == true;
        Receiver::new(entry, self.scope, self.refused.clone(), self.video.clone(), has_video)
    }

    pub fn start(self: &Arc<Self>) -> io::Result<()> {
        for entry in load_entries(&self.settings.get("receivers")) {
            let receiver = self.new_receiver(entry)?;
            lock(&self.list).push(Arc::new(receiver));
        }
        self.save();

        struct Provider(Weak<Receivers>);
        impl Songs for Provider {
            fn song(&self, receiver: &str) -> Option<Value> {
                self.0.upgrade()?.song_for(receiver)
            }
            fn receivers(&self) -> Value {
                let Some(this) = self.0.upgrade() else { return json!([]) };
                let entry =
                    |r: &Arc<Receiver>| json!({ "id": r.id(), "name": r.name(), "playing": r.is_playing() });
                this.receivers().iter().map(entry).collect()
            }
        }
        let weak = Arc::downgrade(self);
        let links = LinkResolver::new(move || {
            for receiver in weak.upgrade().iter().flat_map(|this| this.receivers()) {
                receiver.status_changed();
            }
        })?;
        let _ = self.links.set(links);
        let _ = self.songs.set(SongServer::new(Arc::new(Provider(Arc::downgrade(self)))));
        self.apply_share(&self.settings.get("share"));

        let this = self.clone();
        let worker = std::thread::Builder::new().name("receivers".into()).spawn(move || this.run())?;
        *lock(&self.worker) = Some(worker);
        Ok(())
    }

    pub fn stop(&self) {
        *lock(&self.stop) = true;
        self.wake.notify_all();
        if let Some(worker) = lock(&self.worker).take() {
            let _ = worker.join();
        }
        if let Some(songs) = self.songs.get() {
            songs.close();
        }
        for receiver in std::mem::take(&mut *lock(&self.list)) {
            receiver.stop();
        }
        self.video.stop();
    }

    fn run(&self) {
        let mut last_status = Instant::now();
        let mut announced = HashMap::new();
        loop {
            let wait = self.wake.wait_timeout_while(lock(&self.stop), TICK, |stop| !*stop);
            if *wait.unwrap_or_else(PoisonError::into_inner).0 {
                return;
            }
            let is_status_time = last_status.elapsed() >= STATUS_INTERVAL;
            if is_status_time {
                last_status = Instant::now();
            }
            if let Some(directory) = &self.directory {
                directory.heartbeat();
            }
            let has_subscribers = self.rpc.has_subscribers();
            let mut entry_changed = false;
            for receiver in self.receivers() {
                entry_changed |= receiver.tick();
                if !has_subscribers {
                    continue;
                }
                self.rpc.broadcast("meters", &receiver.meters());
                if receiver.take_status_changed() || is_status_time {
                    self.rpc.broadcast("airplay.status", &self.status_of(&receiver));
                }
            }
            if entry_changed {
                self.list_changed();
            }
            if is_status_time {
                self.announce_tracks(&mut announced);
                self.video.tick();
            }
        }
    }

    /// Something plays, or an OBS is live.
    pub fn is_busy(&self) -> bool {
        self.receivers().iter().any(|receiver| receiver.is_in_use())
    }

    pub fn status(&self) -> Value {
        let list: Vec<_> = self.receivers().iter().map(|receiver| self.status_of(receiver)).collect();
        json!({ "receivers": list })
    }

    pub fn health(&self) -> Vec<Value> {
        let networks = crate::network::networks();
        let public = networks.iter().find(|network| network.is_public);
        let detail = match public {
            _ if networks.is_empty() => "Not connected".into(),
            Some(network) => format!("\"{}\" is Public: AirPlay is hidden", network.name),
            None => "Private network".into(),
        };
        let ok = public.is_none() && !networks.is_empty();
        let mut list = vec![json!({ "id": "network", "label": "Network", "ok": ok, "detail": detail })];
        list.extend(self.receivers().iter().map(|receiver| receiver.health()));
        list.extend(self.songs.get().map(SongServer::health).unwrap_or_default());
        list
    }

    fn receivers(&self) -> Vec<Arc<Receiver>> {
        lock(&self.list).clone()
    }

    // --- song sharing ---

    fn apply_share(&self, share: &Value) {
        if let Some(links) = self.links.get() {
            links.configure(share["lookup"].as_bool().unwrap_or(true), text(share, "country"));
        }
        if let Some(songs) = self.songs.get() {
            songs.configure(share);
        }
        for receiver in self.receivers() {
            receiver.status_changed();
        }
    }

    fn lookup(&self, track: &TrackInfo) -> Lookup {
        self.links.get().map_or(Lookup::Off, |links| links.get(&track.title, &track.artist, &track.album))
    }

    /// The song as the API tells it. The keys are flat, for Streamer.bot's "Parse result as JSON".
    fn song(&self, receiver: &Receiver) -> Value {
        let track = receiver.track();
        let lookup = self.lookup(&track);
        let mut song = json!({
            "receiver": receiver.name(),
            "receiverId": receiver.id(),
            "playing": receiver.is_playing(),
            "title": track.title,
            "artist": track.artist,
            "album": track.album,
            "lookup": lookup.name(),
            "link": lookup.link(),
        });
        let share = self.settings.get("share");
        song["text"] = if track.title.is_empty() {
            share["notPlayingText"].clone()
        } else {
            let format = if lookup.link().is_empty() { "chatTextNoLink" } else { "chatText" };
            format_song(text(&share, format), &song).into()
        };
        song
    }

    /// For the song API: by id or name; empty: the one that plays, or has a song (paused), or the
    /// first.
    fn song_for(&self, receiver: &str) -> Option<Value> {
        let all = self.receivers();
        let found = if receiver.is_empty() {
            let playing = all.iter().find(|r| r.is_playing());
            playing.or_else(|| all.iter().find(|r| !r.track().title.is_empty())).or(all.first())
        } else {
            let name = receiver.to_lowercase();
            all.iter().find(|r| r.id() == receiver || r.name().to_lowercase() == name)
        };
        let found = found?;
        // (overlays may show themselves when somebody asks)
        found.request_show();
        Some(self.song(found))
    }

    /// Streamer.bot gets each new song once, when its link is found or 5 s have passed.
    fn announce_tracks(&self, announced: &mut HashMap<String, Announced>) {
        let settings = &self.settings.get("share")["announce"];
        if settings["enabled"] != true {
            return;
        }
        for receiver in self.receivers() {
            let track = receiver.track();
            if track.title.is_empty() || !receiver.is_playing() {
                continue;
            }
            let last = announced.get_mut(receiver.id());
            let is_same =
                |last: &&mut Announced| last.track.title == track.title && last.track.artist == track.artist;
            if let Some(last) = last.filter(is_same) {
                if last.sent {
                    continue;
                }
                let song = self.song(&receiver);
                if song["lookup"] == "pending" && last.since.elapsed() < Duration::from_secs(5) {
                    continue;
                }
                last.sent = true;
                self.announce(settings, &song);
            } else {
                let song = self.song(&receiver);
                let sent = song["lookup"] != "pending";
                if sent {
                    self.announce(settings, &song);
                }
                announced.insert(receiver.id().into(), Announced { track, since: Instant::now(), sent });
            }
        }
    }

    fn announce(&self, settings: &Value, song: &Value) {
        if let Err(e) = announce(settings, song) {
            log::warn!("song API: can't announce the song: {e}");
        }
    }

    // --- the list ---

    fn status_of(&self, receiver: &Receiver) -> Value {
        let mut status = receiver.status();
        let song = self.song(receiver);
        status["share"] = json!({ "lookup": song["lookup"], "link": song["link"], "text": song["text"] });
        status
    }

    fn public_list(&self) -> Value {
        let entry = |receiver: &Arc<Receiver>| {
            let mut entry = public_entry(receiver.entry());
            let mut status = receiver.status();
            for key in ["running", "receiving", "sender", "video"] {
                entry[key] = status[key].take();
            }
            entry
        };
        self.receivers().iter().map(entry).collect()
    }

    /// Saves the list and tells OBS.
    fn save(&self) {
        let receivers = self.receivers();
        let entries: Vec<_> = receivers.iter().map(|receiver| receiver.entry()).collect();
        self.settings.set("receivers", json!({ "list": entries }));
        if let Some(directory) = &self.directory {
            let names: Vec<_> = receivers.iter().map(|r| (r.id().to_owned(), r.name())).collect();
            directory.set(&names);
        }
    }

    fn list_changed(&self) {
        self.save();
        self.rpc.broadcast("receivers.changed", &json!({ "receivers": self.public_list() }));
    }

    /// The receiver which the parameters name, or the first one.
    fn find(&self, params: &Value) -> Result<Arc<Receiver>, RpcError> {
        let id = text(params, "receiver");
        let list = lock(&self.list);
        let found = if id.is_empty() { list.first() } else { list.iter().find(|r| r.id() == id) };
        found.cloned().ok_or_else(|| RpcError::invalid(format!("unknown receiver: {id}")))
    }

    fn set(&self, params: &Value) -> RpcResult {
        let _changing = lock(&self.changing);
        let receiver = self.find(params)?;
        let Some(mut values) = params["values"].as_object().cloned() else {
            return Err(RpcError::invalid("receivers.set needs values"));
        };
        let entry = receiver.entry();
        if values.contains_key("keepPassword") {
            values.remove("password");
        }
        for key in ["id", "identity", "homeControllers", "appleHomeDefault"] {
            values.insert(key.into(), entry[key].clone());
        }
        let mut merged = entry;
        merge_patch(&mut merged, &Value::Object(values));
        let entry = conform_entry(&merged, receiver.id());
        let name = text(&entry, "name");
        if self.receivers().iter().any(|other| !Arc::ptr_eq(other, &receiver) && other.name() == name) {
            return Err(RpcError::invalid(format!("Another receiver is already called \"{name}\"")));
        }
        receiver.apply(entry);
        self.list_changed();
        Ok(public_entry(receiver.entry()))
    }

    fn add(&self, params: &Value) -> RpcResult {
        let _changing = lock(&self.changing);
        let receivers = self.receivers();
        if receivers.len() >= MAX_RECEIVERS {
            return Err(RpcError::invalid(format!("Tapline has {MAX_RECEIVERS} receivers already")));
        }
        let base = match text(params, "name").trim() {
            "" => default_name(),
            name => name.to_owned(),
        };
        let name = unique_name(&base, |name| receivers.iter().any(|r| r.name() == name));
        let entry = conform_entry(&json!({ "name": name }), &new_id());
        let receiver = Arc::new(self.new_receiver(entry)?);
        lock(&self.list).push(receiver.clone());
        log::info!("receiver \"{name}\" added");
        self.list_changed();
        Ok(public_entry(receiver.entry()))
    }

    fn remove(&self, params: &Value) -> RpcResult {
        let _changing = lock(&self.changing);
        let receiver = self.find(params)?;
        if self.receivers().len() <= 1 {
            return Err(RpcError::invalid("Tapline needs at least one receiver"));
        }
        lock(&self.list).retain(|other| !Arc::ptr_eq(other, &receiver));
        receiver.stop();
        log::info!("receiver \"{}\" removed", receiver.name());
        self.list_changed();
        Ok(json!({ "ok": true }))
    }

    fn remote(&self, params: &Value) -> RpcResult {
        let receiver = self.find(params)?;
        let ok = match text(params, "command") {
            "seek" => receiver.seek(params["positionMs"].as_f64().unwrap_or(0.) as i64),
            "skipforward" => receiver.skip(true),
            "skipbackward" => receiver.skip(false),
            "volumeup" => receiver.step_volume(true),
            "volumedown" => receiver.step_volume(false),
            command => receiver.send(match command {
                "playpause" => RemoteCommand::PlayPause,
                "play" => RemoteCommand::Play,
                "pause" => RemoteCommand::Pause,
                "stop" => RemoteCommand::Stop,
                "nextitem" => RemoteCommand::Next,
                "previtem" => RemoteCommand::Previous,
                _ => return Err(RpcError::invalid("unknown command")),
            }),
        };
        Ok(json!({ "ok": ok }))
    }

    fn register_methods(self: &Arc<Self>, console: bool) {
        // (the server lives as long as the service: no cycle through it)
        let register = |method: &str, handler: fn(&Self, &Value) -> RpcResult| {
            let this = Arc::downgrade(self);
            self.rpc.register(method, move |params| match this.upgrade() {
                Some(this) => handler(&this, params),
                None => Err(RpcError::new(tapline_ipc::FAILED, "the service is stopping")),
            });
        };
        register("receivers.list", |this, _| Ok(this.public_list()));
        register("receivers.get", |this, p| Ok(public_entry(this.find(p)?.entry())));
        register("receivers.set", Self::set);
        register("receivers.add", Self::add);
        register("receivers.remove", Self::remove);

        register("airplay.status", |this, p| Ok(this.status_of(&*this.find(p)?)));
        register("airplay.artwork", |this, p| Ok(this.find(p)?.artwork()));
        register("airplay.remote", Self::remote);
        // "sync": the slider of the sender follows (the mini player), or only the level here (tray)
        register("airplay.setVolume", |this, p| {
            let receiver = this.find(p)?;
            let db = p["db"].as_f64().unwrap_or(0.);
            let volume =
                if p["sync"] == true { receiver.set_sender_volume(db) } else { receiver.set_volume(db) };
            Ok(json!({ "volumeDb": volume as f64 / 1000. }))
        });
        for method in ["airplay.disconnect", "airplay.restart"] {
            register(method, |this, p| {
                this.find(p)?.request_restart();
                Ok(json!({ "ok": true }))
            });
        }
        register("obs.testChime", |this, p| {
            this.find(p)?.play_chime();
            Ok(json!({ "ok": true }))
        });

        register("share.song", |this, p| Ok(this.song(&*this.find(p)?)));
        // any song, to test the search: "pending" at first
        register("share.lookup", |this, p| {
            let track = |key| text(p, key).to_owned();
            let lookup = this.lookup(&TrackInfo {
                title: track("title"),
                artist: track("artist"),
                album: track("album"),
            });
            Ok(json!({ "lookup": lookup.name(), "link": lookup.link() }))
        });
        register("share.testAnnounce", |this, p| {
            let song = this.song(&*this.find(p)?);
            announce(&this.settings.get("share")["announce"], &song)?;
            Ok(json!({ "ok": true }))
        });
        if console {
            // tests without a sender: as if one had sent this
            register("airplay.testTrack", |this, p| {
                let receiver = this.find(p)?;
                let track = |key| text(p, key).to_owned();
                let cover = Cover { mime: "image/jpeg", data: b"test".to_vec() };
                receiver.pretend(
                    TrackInfo { title: track("title"), artist: track("artist"), album: track("album") },
                    (p["cover"] == true).then_some(cover),
                );
                Ok(this.song(&receiver))
            });
        }

        register("audio.devices", |_, _| {
            let mut list = vec![json!({ "id": "default", "name": "Windows default" })];
            list.extend(list_devices().into_iter().map(|(id, name)| json!({ "id": id, "name": name })));
            list.push(json!({ "id": "off", "name": "Off" }));
            Ok(list.into())
        });
        register("network.adapters", |_, _| {
            let adapters = crate::network::adapters().into_iter();
            Ok(adapters.map(|a| json!({ "index": a.index, "name": a.name, "ipv4": a.ipv4 })).collect())
        });
    }
}

#[cfg(test)]
#[path = "receivers_tests.rs"]
mod tests;
