//! The windows, and what happens in them. All of it runs on the thread of the user interface.

use crate::app_settings::{AppSettings, format_color, parse_color};
use crate::appearance::{Appearance, ICONS};
use crate::client::{Client, Event};
use crate::keys::{Key, Keys};
use crate::mini::{Event as MiniEvent, Mini, begins_in_stack};
use crate::now_playing::{
    MUTE, NowPlaying, format_db, format_time, level, limit_volume, percent, step_volume,
};
use crate::obs::Plugin;
use crate::{appearance, data_dir, desktop, shortcuts, toast, tray, ui, video, views};
use base64::Engine;
use serde_json::{Map, Value, json};
use slint::winit_030::{EventResult, WinitWindowAccessor, winit};
use slint::{ComponentHandle, Image, ModelRc, PhysicalPosition, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::error::Error;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tapline_ipc::edition::{IS_TEST, PRODUCT, VERSION};
use ui::{Do, State, Theme};
use winit::platform::windows::WindowAttributesExtWindows;

#[cfg(debug_assertions)]
#[path = "pictures.rs"]
mod pictures;

const MAX_RECEIVERS: usize = 10;
/// The controls show what was set for this long, not the older value which is still on its way back.
const HOLD: Duration = Duration::from_secs(2);

struct Listed {
    id: String,
    name: String,
    /// it plays, or shows something
    is_busy: bool,
}

struct Cover {
    data: Vec<u8>,
    image: Image,
}

/// Changes of settings on their way to the service: those of a slider are sent when it rests.
#[derive(Default)]
struct Pending {
    receiver: String,
    values: Value,
}

struct App {
    client: Client,
    main: ui::MainWindow,
    flyout: ui::Flyout,
    mini: ui::MiniPlayer,
    /// where the mini player is
    mini_place: Mini,
    popup: ui::SongPopup,
    tray: ui::Tray,
    keys: Option<Keys>,
    settings: RefCell<AppSettings>,

    connected: Cell<bool>,
    /// The appearance the windows have, and Windows' theme at that time.
    shown_theme: Cell<Option<(Appearance, bool)>>,
    receivers: RefCell<Vec<Listed>>,
    selected: RefCell<Option<String>>,
    /// Settings by receiver, as far as they are known.
    entries: RefCell<HashMap<String, Value>>,
    devices: RefCell<Value>,
    share: RefCell<Value>,
    /// the settings of the service for videos
    video: RefCell<Value>,
    /// as the page shows them
    screens: RefCell<video::Screens>,
    last_screens: Cell<Option<Instant>>,
    update_status: RefCell<Value>,
    update_settings: RefCell<Value>,
    service_version: RefCell<String>,
    /// The last status of the selected receiver.
    status: RefCell<Value>,
    readers: RefCell<HashMap<String, i64>>,
    hidden_by_windows: Cell<bool>,
    playing: RefCell<NowPlaying>,
    /// By receiver and version; none while a cover is on its way.
    covers: RefCell<HashMap<String, Option<Rc<Cover>>>>,

    pending: RefCell<Pending>,
    volume: Cell<Option<f64>>,
    volume_held: Cell<Option<Instant>>,
    before_mute: Cell<f64>,
    starting: Cell<bool>,
    changing_plugin: Cell<bool>,
    start_error: RefCell<String>,
    flyout_closed: Cell<Option<Instant>>,
    popup_shows_song: Cell<bool>,
    announced: Cell<u32>,

    settings_timer: Timer,
    volume_timer: Timer,
    save_timer: Timer,
    tick: Timer,
    refresh: Timer,
    health: Timer,
    flyout_timer: Timer,
    popup_timer: Timer,
}

thread_local! {
    static APP: Cell<Option<&'static App>> = const { Cell::new(None) };
}

/// Nothing happens before the app is complete.
fn with(f: impl FnOnce(&'static App)) {
    if let Some(app) = APP.get() {
        f(app);
    }
}

thread_local! {
    /// No window takes the focus.
    static IS_QUIET: Cell<bool> = const { Cell::new(false) };
}

/// `{"a": {"b": value}}` for "a.b"
fn nested(path: &str, value: Value) -> Value {
    path.rsplit('.').fold(value, |value, key| Value::Object(Map::from_iter([(key.to_owned(), value)])))
}

fn merge(into: &mut Value, patch: Value) {
    match patch {
        Value::Object(patch) => {
            if !into.is_object() {
                *into = json!({});
            }
            for (key, value) in patch {
                merge(&mut into[key], value);
            }
        }
        value => *into = value,
    }
}

/// The licences of everything, which the installer puts next to the app. Without them (a build that isn't installed)
/// it's the page with the source code.
fn licenses() -> String {
    let file = std::env::current_exe().ok().map(|app| app.with_file_name("LICENSE.txt"));
    let file = file.filter(|file| file.is_file());
    file.map_or("https://github.com/bakedleo/Tapline".into(), |file| file.to_string_lossy().into_owned())
}

fn unix_time() -> i64 {
    std::time::UNIX_EPOCH.elapsed().map_or(0, |time| time.as_secs() as i64)
}

fn is_visible(window: &slint::Window) -> bool {
    window.is_visible()
}

/// "" is the default.
fn icon_id(index: Option<f64>) -> &'static str {
    let index = index.filter(|index| *index >= 0.0).map(|index| index as usize);
    index.and_then(|index| ICONS.get(index)).map_or("", |icon| icon.id)
}

fn show(window: &impl ComponentHandle) {
    if let Err(e) = window.show() {
        log::error!("can't show a window: {e}");
    }
}

impl App {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = |product| data_dir(product).join("app.json");
        let settings = AppSettings::load(dir(PRODUCT));
        let app = Self {
            client: Client::start(|event| with(|app| app.on_event(event))),
            main: ui::MainWindow::new()?,
            flyout: ui::Flyout::new()?,
            mini: ui::MiniPlayer::new()?,
            mini_place: Mini::new(|event| with(|app| app.on_mini(event))),
            popup: ui::SongPopup::new()?,
            tray: ui::Tray::new()?,
            keys: Keys::new(|key| with(|app| app.on_key(key)))
                .inspect_err(|e| log::warn!("no keys: {e}"))
                .ok(),
            settings: RefCell::new(settings),
            connected: Cell::default(),
            shown_theme: Cell::default(),
            receivers: RefCell::default(),
            selected: RefCell::default(),
            entries: RefCell::default(),
            devices: RefCell::default(),
            share: RefCell::default(),
            video: RefCell::default(),
            screens: RefCell::default(),
            last_screens: Cell::default(),
            update_status: RefCell::default(),
            update_settings: RefCell::default(),
            service_version: RefCell::default(),
            status: RefCell::default(),
            readers: RefCell::default(),
            hidden_by_windows: Cell::default(),
            playing: RefCell::default(),
            covers: RefCell::default(),
            pending: RefCell::default(),
            volume: Cell::default(),
            volume_held: Cell::default(),
            before_mute: Cell::new(-15.0),
            starting: Cell::default(),
            changing_plugin: Cell::default(),
            start_error: RefCell::default(),
            flyout_closed: Cell::default(),
            popup_shows_song: Cell::default(),
            announced: Cell::default(),
            settings_timer: Timer::default(),
            volume_timer: Timer::default(),
            save_timer: Timer::default(),
            tick: Timer::default(),
            refresh: Timer::default(),
            health: Timer::default(),
            flyout_timer: Timer::default(),
            popup_timer: Timer::default(),
        };
        Ok(app)
    }

    fn connect_windows(&self) {
        let font = desktop::icon_font();
        self.main.global::<Theme>().set_icon_font(font.into());
        self.flyout.global::<Theme>().set_icon_font(font.into());
        self.mini.global::<Theme>().set_icon_font(font.into());
        self.popup.global::<Theme>().set_icon_font(font.into());

        self.show_theme(desktop::is_dark());
        let state = self.main.global::<State>();
        state.set_icons(ModelRc::new(VecModel::from(views::icons())));
        state.set_schemes(ModelRc::new(VecModel::from(views::schemes())));
        state.set_starts_with_windows(desktop::starts_with_windows());
        state.set_version(VERSION.into());
        self.show_updates();
        let act = self.main.global::<Do>();
        act.on_set_bool(|path, value| with(|app| app.set(&path, value.into(), false)));
        act.on_set_number(|path, value| with(|app| app.set(&path, f64::from(value).into(), true)));
        act.on_set_text(|path, value| with(|app| app.set(&path, value.as_str().into(), false)));
        act.on_set_color(|path, color| {
            let color = format_color([color.red(), color.green(), color.blue()]);
            with(|app| app.set(&path, color.into(), true));
        });
        act.on_select_receiver(|index| with(|app| app.select(index)));
        act.on_run(|command, argument| {
            // (some of them close the window the click came from)
            Timer::single_shot(Duration::ZERO, move || with(|app| app.run(&command, &argument)));
        });
        // closing the window only hides it: the tray icon stays
        self.main.window().on_close_requested(|| slint::CloseRequestResponse::HideWindow);

        let run = |command: slint::SharedString| {
            Timer::single_shot(Duration::ZERO, move || with(|app| app.run_player(&command)));
        };
        self.flyout.on_run(run);
        self.flyout.on_set_speakers(|db| with(|app| app.set_volume(db.into(), true)));
        self.flyout.on_set_stream(|db| with(|app| app.set_playing("gainDb", f64::from(db).into(), true)));
        self.flyout.on_set_paused(|on| with(|app| app.set_playing("paused", on.into(), false)));
        self.flyout.window().on_winit_window_event(|_, event| {
            if matches!(event, winit::event::WindowEvent::Focused(false)) {
                Timer::single_shot(Duration::ZERO, || with(Self::hide_flyout));
            }
            EventResult::Propagate
        });

        self.mini.on_run(run);
        self.mini.on_time(|seconds| format_time((f64::from(seconds) * 1000.0) as i64).into());
        self.mini.on_seek_to(|seconds| with(|app| app.seek((f64::from(seconds) * 1000.0) as i64)));
        self.mini.on_set_volume(|percent| {
            let db = if percent <= 0.0 { MUTE } else { -30.0 + f64::from(percent) * 0.3 };
            with(|app| app.set_volume(db, true));
        });
        self.mini.window().on_close_requested(|| {
            with(|app| app.set_app("miniPlayer", false));
            slint::CloseRequestResponse::KeepWindowShown
        });
        self.mini.window().on_winit_window_event(|_, event| {
            if matches!(event, winit::event::WindowEvent::ThemeChanged(_)) {
                Timer::single_shot(Duration::ZERO, || with(Self::show_look));
            }
            EventResult::Propagate
        });

        self.popup.on_clicked(|| {
            Timer::single_shot(Duration::ZERO, || {
                with(|app| {
                    app.hide_popup();
                    app.set_app("miniPlayer", true);
                });
            });
        });
        self.popup.on_hovered(|over| {
            with(|app| if over { app.popup_timer.stop() } else { app.hide_popup_in(2.0) });
        });
        self.tray.on_run(run);
        self.flyout.window().set_position(PhysicalPosition::new(-10_000, 0));
    }

    fn start(&'static self) {
        self.connect_windows();
        self.show_tray_icon();
        // it has been stopped with the app
        std::thread::spawn(|| {
            desktop::start_stopped_service();
            Plugin::new().update_portable();
        });
        self.show_app_settings();
        self.show_status();
        self.show_players();
        let every = |timer: &Timer, ms, f: fn(&'static App)| {
            timer.start(TimerMode::Repeated, Duration::from_millis(ms), move || with(f));
        };
        every(&self.tick, 500, Self::on_tick);
        every(&self.refresh, 2000, Self::refresh_playing);
        every(&self.health, 10_000, |app| {
            app.show_tray_icon();
            if is_visible(app.main.window()) {
                app.load_health();
            }
        });
    }

    fn log_dir() -> String {
        let data = std::env::var("ProgramData").unwrap_or_else(|_| r"C:\ProgramData".into());
        format!(r"{data}\{PRODUCT}\logs")
    }

    // --- the service ---

    /// Calls the service. `done` gets the answer; an error is shown if the user `asked` for it.
    fn call(
        &self,
        method: &str,
        params: Value,
        asked: bool,
        done: impl FnOnce(&'static App, Value) + 'static,
    ) {
        let name = method.to_owned();
        self.client.call(method, params, move |answer| {
            with(|app| match answer {
                Ok(value) => done(app, value),
                Err(error) => {
                    log::warn!("{name}: {error}");
                    if asked && is_visible(app.main.window()) {
                        app.show_message(&error);
                    }
                    if asked {
                        app.load(); // what is really set
                    }
                }
            });
        });
    }

    fn on_event(&'static self, event: Event) {
        match event {
            Event::Connected(connected) => {
                self.connected.set(connected);
                self.starting.set(false);
                self.start_error.take();
                self.main.global::<State>().set_connected(connected);
                if connected {
                    // from now on it can ask for the video program
                    let version = json!({ "protocol": tapline_ipc::video::PROTOCOL });
                    self.call("video.register", version, false, |_, _| {});
                    self.load();
                    self.refresh_playing();
                } else {
                    self.playing.borrow_mut().clear();
                    self.status.take();
                    self.readers.take();
                    self.entries.take();
                    self.covers.take();
                    self.service_version.take();
                    self.update_status.take();
                    self.show_updates();
                    let state = self.main.global::<State>();
                    state.set_speaker_level(0.0);
                    state.set_obs_level(0.0);
                    self.show_health(&Value::Null);
                    self.show_status();
                    self.show_players();
                }
            }
            Event::Notification(method, params) => match method.as_str() {
                "meters" => self.on_meters(&params),
                "airplay.status" => self.on_status(params, false),
                "receivers.changed" => self.on_receivers(&params["receivers"]),
                "settings.changed" if params["section"] == "share" => {
                    self.share.replace(params["values"].clone());
                    self.show_share();
                }
                "settings.changed" if params["section"] == "updates" => {
                    self.update_settings.replace(params["values"].clone());
                    self.show_updates();
                }
                "settings.changed" if params["section"] == "video" => {
                    self.video.replace(params["values"].clone());
                    self.show_video();
                }
                "update.status" => self.on_update_status(params),
                "video.start" => {
                    if let Err(e) = video::start(&params) {
                        log::error!("can't start the video program: {e}");
                    }
                }
                _ => {}
            },
        }
    }

    fn on_meters(&self, meters: &Value) {
        let Some(receiver) = meters["receiver"].as_str() else { return };
        let readers = meters["obsReaders"].as_i64().unwrap_or(0);
        let before = self.readers.borrow_mut().insert(receiver.into(), readers);
        if !is_visible(self.main.window()) {
            return;
        }
        if self.is_selected(receiver) {
            let state = self.main.global::<State>();
            state.set_speaker_level(level(meters["speakers"].as_f64().unwrap_or(0.0)));
            state.set_obs_level(level(meters["obs"].as_f64().unwrap_or(0.0)));
        }
        if before != Some(readers) {
            self.show_status();
        }
    }

    fn on_receivers(&'static self, list: &Value) {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let list: Vec<_> = list
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| Listed {
                id: text(&r["id"]),
                name: text(&r["name"]),
                is_busy: r["receiving"] == true || !text(&r["video"]).is_empty(),
            })
            .collect();
        let selected = self.selected.borrow().clone().filter(|id| list.iter().any(|r| r.id == *id));
        let selected = selected.or_else(|| Some(list.first()?.id.clone()));
        let is_other = selected != self.selected.replace(selected.clone());
        let names = |list: &[Listed]| list.iter().map(|r| (r.id.clone(), r.name.clone())).collect::<Vec<_>>();
        let is_changed = names(&list) != names(&self.receivers.borrow());
        self.receivers.replace(list);
        if is_changed || is_other {
            self.show_receivers();
            self.load();
        }
    }

    fn on_status(&'static self, status: Value, is_picked: bool) {
        let selected = self.selected.borrow().clone();
        let news =
            self.playing.borrow_mut().on_status(&status, is_picked, selected.as_deref(), Instant::now());
        if let Some(news) = news {
            if news.art {
                let key = self.playing.borrow().art.clone();
                self.need_cover(&key);
            }
            if news.song {
                // the artist and the cover often come a moment later
                let song = self.announced.get() + 1;
                self.announced.set(song);
                Timer::single_shot(Duration::from_millis(400), move || {
                    with(|app| {
                        if app.announced.get() == song && app.playing.borrow().receiving {
                            app.announce();
                        }
                    });
                });
            }
            self.show_players();
        }
        if status["receiver"].as_str().is_some_and(|id| self.is_selected(id)) {
            if status["hasArtwork"] == true {
                self.need_cover(&Self::cover_key(&status));
            }
            self.status.replace(status);
            self.show_status();
        }
    }

    fn is_selected(&self, receiver: &str) -> bool {
        self.selected.borrow().as_deref() == Some(receiver)
    }

    /// Reads what the settings window shows.
    fn load(&'static self) {
        if !self.connected.get() {
            return;
        }
        let Some(receiver) = self.selected.borrow().clone() else {
            return self.call("receivers.list", json!({}), false, |app, list| app.on_receivers(&list));
        };
        self.call("audio.devices", json!({}), false, |app, devices| {
            app.devices.replace(devices);
        });
        self.load_entry(receiver.clone());
        self.call("airplay.status", json!({ "receiver": receiver }), false, |app, status| {
            app.on_status(status, false);
        });
        self.call("settings.get", json!({ "section": "share" }), false, |app, share| {
            app.share.replace(share);
            app.show_share();
        });
        self.call("settings.get", json!({ "section": "updates" }), false, |app, settings| {
            app.update_settings.replace(settings);
            app.show_updates();
            app.tell_updates();
        });
        self.call("settings.get", json!({ "section": "video" }), false, |app, settings| {
            app.video.replace(settings);
            app.show_video();
        });
        self.call("update.status", json!({}), false, Self::on_update_status);
        self.call("service.info", json!({}), false, |app, info| {
            app.service_version.replace(info["version"].as_str().unwrap_or("?").into());
            app.load_health();
        });
    }

    fn on_update_status(&'static self, status: Value) {
        self.update_status.replace(status);
        self.show_updates();
        self.tell_updates();
    }

    /// Notifications of Windows: each only once, also after a restart.
    fn tell_updates(&'static self) {
        if IS_QUIET.get() || self.update_status.borrow()["supported"] != true || self.update_settings.borrow().is_null() {
            return;
        }
        let tell = |title: &str, text: &str| {
            if let Err(e) = toast::show("update", title, text, "") {
                log::warn!("the notification: {e}");
            }
        };
        let status = self.update_status.borrow().clone();
        let time = status["lastResult"]["time"].as_i64().unwrap_or(0);
        if let Some((title, text)) = views::update_result(&status, unix_time())
            && self.settings.borrow().number("updateToldAt") as i64 != time
        {
            self.set_app("updateToldAt", time);
            tell(title, &text);
        }
        let asks_first = views::updates(&status, &self.update_settings.borrow(), unix_time()).when == 1;
        let latest = status["latest"].as_str().unwrap_or_default();
        if asks_first && status["state"] == "ready" && self.settings.borrow().text("updateTold") != latest {
            self.set_app("updateTold", latest);
            // (else somebody sees it there)
            if !is_visible(self.main.window()) {
                tell("Tapline Update", &format!("Version {latest} is available. Open Settings > Updates to install it."));
            }
        }
    }

    fn show_start_with_windows(&self) {
        self.main.global::<State>().set_starts_with_windows(desktop::starts_with_windows());
    }

    fn load_entry(&self, receiver: String) {
        self.call("receivers.get", json!({ "receiver": receiver }), false, move |app, entry| {
            // (newer changes, which the service doesn't have yet)
            let mut entry = entry;
            let pending = app.pending.borrow();
            if pending.receiver == receiver {
                merge(&mut entry, pending.values.clone());
            }
            drop(pending);
            app.entries.borrow_mut().insert(receiver, entry);
            app.name_device();
            app.show_entry();
            app.show_status();
            app.show_players();
        });
    }

    /// Keeps the name of the chosen speaker, to show it while it is unplugged.
    fn name_device(&self) {
        let Some(id) = self.selected.borrow().clone() else { return };
        let entry = self.entries.borrow().get(&id).cloned().unwrap_or_default();
        let speakers = &entry["speakers"];
        let device = speakers["device"].as_str().unwrap_or("default");
        if matches!(device, "default" | "off") {
            return;
        }
        let devices = self.devices.borrow().clone();
        let found = devices.as_array().into_iter().flatten().find(|d| d["id"] == device);
        if let Some(name) = found.map(|d| d["name"].clone()).filter(|name| *name != speakers["deviceName"]) {
            self.change(id, json!({ "speakers": { "deviceName": name } }), false);
        }
    }

    fn load_health(&self) {
        if self.connected.get() {
            self.call("service.health", json!({}), false, |app, health| app.show_health(&health));
        }
    }

    fn refresh_playing(&'static self) {
        if !self.connected.get() {
            return;
        }
        self.call("receivers.list", json!({}), false, |app, list| {
            app.on_receivers(&list);
            let list: Vec<_> = app.receivers.borrow().iter().map(|r| (r.id.clone(), r.is_busy)).collect();
            let receiver = app.playing.borrow().pick(&list, app.selected.borrow().as_deref());
            if let Some(receiver) = receiver {
                app.call("airplay.status", json!({ "receiver": receiver }), false, |app, status| {
                    app.on_status(status, true);
                });
            }
        });
    }

    // --- covers ---

    fn cover_key(status: &Value) -> String {
        format!("{}:{}", status["receiver"].as_str().unwrap_or_default(), status["artworkVersion"])
    }

    fn cover(&self, key: &str) -> Option<Rc<Cover>> {
        self.covers.borrow().get(key).cloned().flatten()
    }

    fn need_cover(&self, key: &str) {
        let Some((receiver, _)) = key.rsplit_once(':') else { return };
        if self.covers.borrow().contains_key(key) {
            return;
        }
        {
            // one per receiver is enough
            let mut covers = self.covers.borrow_mut();
            covers.retain(|other, _| other.rsplit_once(':').is_none_or(|(other, _)| other != receiver));
            covers.insert(key.into(), None);
        }
        let key = key.to_owned();
        self.call("airplay.artwork", json!({ "receiver": receiver }), false, move |app, art| {
            let data = base64::prelude::BASE64_STANDARD.decode(art["data"].as_str().unwrap_or_default());
            let data = data.unwrap_or_default();
            let Ok(image) = Image::load_from_data(&data, None) else {
                return log::warn!("the cover can't be shown ({} bytes)", data.len());
            };
            if let Some(cover) = app.covers.borrow_mut().get_mut(&key) {
                *cover = Some(Rc::new(Cover { data, image }));
            }
            app.show_status();
            app.show_players();
        });
    }

    // --- changes ---

    /// `is_moving`: more of them may come at once (a slider, a colour).
    fn set(&'static self, path: &str, value: Value, is_moving: bool) {
        let Some((place, key)) = path.split_once('/') else { return };
        match place {
            "app" => {
                let is_color = key == "miniBackground"
                    || key == "miniText"
                    || key == "miniAccent"
                    || key.ends_with("_color");
                let value = match value.as_str() {
                    // a colour that was typed
                    Some(text) if is_color => match (parse_color(text), text.trim()) {
                        (Some(color), _) => format_color(color).into(),
                        (None, "") => "".into(),
                        (None, _) => return self.show_app_settings(),
                    },
                    // (from lists; the first scheme is the default)
                    _ if key == "videoScreen" => {
                        // (as somebody has seen them, not as they are now)
                        let index = value.as_f64().unwrap_or(0.0) as usize;
                        let Some(screen) = self.screens.borrow().get(index).cloned() else { return };
                        self.settings.borrow_mut().set("videoScreenName", screen.name);
                        screen.id.into()
                    }
                    _ if key == "videoCorner" => {
                        video::corner(value.as_f64().unwrap_or(0.0) as usize).unwrap_or_default().into()
                    }
                    _ if key == "icon" => icon_id(value.as_f64()).into(),
                    _ if key == "scheme" => icon_id(value.as_f64().map(|index| index - 1.0)).into(),
                    _ => value,
                };
                self.set_app(key, value);
            }
            "share" => self.set_share(key, value),
            "video" => {
                merge(&mut self.video.borrow_mut(), nested(key, value.clone()));
                self.show_video();
                let params = json!({ "section": "video", "values": nested(key, value) });
                self.call("settings.set", params, true, |_, _| {});
            }
            "updates" => {
                let patch = match key {
                    "when" => views::update_choice(value.as_f64().unwrap_or(0.0) as usize),
                    _ => nested(key, value),
                };
                merge(&mut self.update_settings.borrow_mut(), patch.clone());
                self.show_updates();
                let params = json!({ "section": "updates", "values": patch });
                self.call("settings.set", params, true, |_, _| {});
            }
            "receiver" => {
                let Some(receiver) = self.selected.borrow().clone() else { return };
                let patch = match key {
                    "device" => {
                        let entry = self.entries.borrow().get(&receiver).cloned().unwrap_or_default();
                        let outputs = views::outputs(&self.devices.borrow(), &entry["speakers"]);
                        let Some((id, name)) = outputs.list.get(value.as_f64().unwrap_or(0.0) as usize)
                        else {
                            return;
                        };
                        let name = if matches!(id.as_str(), "default" | "off") { "" } else { name };
                        json!({ "speakers": { "device": id, "deviceName": name } })
                    }
                    "name" => {
                        let name = value.as_str().unwrap_or_default().trim();
                        if name.is_empty() {
                            return self.show_entry();
                        }
                        json!({ "name": name })
                    }
                    _ => nested(key, value),
                };
                self.change(receiver, patch, is_moving && key != "device");
            }
            _ => log::error!("no such setting: {path}"),
        }
    }

    /// Shows a change of a receiver's settings, and sends it.
    fn change(&self, receiver: String, patch: Value, is_moving: bool) {
        let mut shown = patch.clone();
        if let Some(password) = shown.as_object_mut().and_then(|patch| patch.remove("password")) {
            shown = json!({ "hasPassword": password != "" });
        }
        merge(self.entries.borrow_mut().entry(receiver.clone()).or_default(), shown);
        if self.pending.borrow().receiver != receiver {
            self.send_changes();
        }
        {
            let mut pending = self.pending.borrow_mut();
            pending.receiver = receiver;
            merge(&mut pending.values, patch);
        }
        if is_moving {
            let wait = Duration::from_millis(100);
            self.settings_timer.start(TimerMode::SingleShot, wait, || with(Self::send_changes));
        } else {
            self.send_changes();
        }
        self.show_entry();
        self.show_status();
        self.show_players();
    }

    fn send_changes(&self) {
        self.settings_timer.stop();
        let Pending { receiver, values } = self.pending.take();
        if !values.is_null() {
            let params = json!({ "receiver": receiver, "values": values });
            self.call("receivers.set", params, true, |_, _| {});
        }
    }

    /// The OBS feed of the receiver the players show.
    fn set_playing(&self, key: &str, value: Value, is_moving: bool) {
        let receiver = self.playing.borrow().receiver.clone();
        if let Some(receiver) = receiver {
            self.change(receiver, json!({ "obs": { key: value } }), is_moving);
        }
    }

    fn set_share(&'static self, key: &str, value: Value) {
        let text = value.as_str().map(str::trim);
        let value = match (key, text) {
            (key, Some(text)) if key.ends_with(".port") => match text.parse::<u16>() {
                Ok(port) if port >= if key.starts_with("announce") { 1 } else { 1024 } => port.into(),
                _ => {
                    self.show_message("A port is a number up to 65535 (from 1024 on for Tapline's own).");
                    return self.load();
                }
            },
            ("country", Some(text)) => text.to_uppercase().into(),
            ("announce.action" | "announce.host", Some(text)) => text.into(),
            _ => value,
        };
        let patch = nested(key, value);
        merge(&mut self.share.borrow_mut(), patch.clone());
        self.show_share();
        let params = json!({ "section": "share", "values": patch });
        self.call("settings.set", params, true, |app, share| {
            app.share.replace(share);
            app.show_share();
        });
    }

    fn set_app(&'static self, key: &str, value: impl Into<Value>) {
        if self.settings.borrow_mut().set(key, value) {
            self.show_app_settings();
            self.save_soon();
        }
    }

    fn save_soon(&self) {
        let wait = Duration::from_millis(300);
        self.save_timer.start(TimerMode::SingleShot, wait, || with(|app| app.settings.borrow_mut().save()));
    }

    fn select(&'static self, index: i32) {
        let id = self.receivers.borrow().get(index as usize).map(|r| r.id.clone());
        if id.is_some() && id != self.selected.replace(id.clone()) {
            self.status.take();
            self.show_receivers();
            self.show_entry();
            self.show_status();
            self.load();
        }
    }

    // --- commands ---

    fn run(&'static self, command: &str, argument: &str) {
        let receiver = json!({ "receiver": *self.selected.borrow() });
        match command {
            "page" => {
                self.show_start_with_windows();
                self.load();
                self.show_obs();
            }
            "obs-install" | "obs-remove" => {
                let is_install = command == "obs-install";
                self.change_plugin(move || {
                    let outcome = Plugin::run_elevated(if is_install { "install" } else { "remove" });
                    views::plugin_outcome(is_install, outcome, desktop::is_running("obs64.exe"))
                });
            }
            "obs-add-portable" => {
                let owner = desktop::handle(self.main.window()).map(|hwnd| hwnd.0 as isize);
                self.change_plugin(move || {
                    let Some(folder) = desktop::pick_folder(owner) else { return Default::default() };
                    views::portable_outcome(true, Plugin::new().add_portable(&folder).map(|()| folder))
                });
            }
            "obs-remove-portable" => {
                let folder = argument.to_owned();
                self.change_plugin(move || {
                    views::portable_outcome(false, Plugin::new().remove_portable(&folder).map(|()| folder))
                });
            }
            "update-check" => self.call("update.check", json!({}), true, Self::on_update_status),
            "update-install" => self.call("update.install", json!({}), true, Self::on_update_status),
            "update-go-back" => self.call("update.rollback", json!({}), true, Self::on_update_status),
            "copy" => desktop::copy_text(argument),
            "open" if argument.starts_with("https://") => desktop::open(argument),
            "logs" => desktop::open(&Self::log_dir()),
            "licenses" => desktop::open(&licenses()),
            "start-with-windows" => {
                let is_on = argument == "on";
                std::thread::spawn(move || {
                    let is_done = desktop::ask_start_with_windows(is_on);
                    let _ = slint::invoke_from_event_loop(move || {
                        with(|app| {
                            app.show_start_with_windows();
                            if !is_done {
                                app.show_message("Windows did not allow the change.");
                            }
                        });
                    });
                });
            }
            "restart" => self.call("airplay.restart", receiver, true, |_, _| {}),
            "chime" => self.call("obs.testChime", receiver, true, |_, _| {}),
            "test-announce" => self.call("share.testAnnounce", receiver, true, |_, _| {}),
            "add-receiver" => {
                self.call("receivers.add", json!({ "name": argument.trim() }), true, |app, added| {
                    app.selected.replace(added["id"].as_str().map(str::to_owned));
                    app.call("receivers.list", json!({}), true, |app, list| {
                        app.on_receivers(&list);
                        app.show_receivers();
                        app.load();
                    });
                });
            }
            "remove-receiver" => self.call("receivers.remove", receiver, true, |app, _| {
                app.selected.take();
                app.load();
            }),
            "reset-look" => {
                self.settings.borrow_mut().reset_look();
                self.show_app_settings();
                self.save_soon();
            }
            "make-private" => {
                std::thread::spawn(|| {
                    desktop::make_network_private();
                    let _ = slint::invoke_from_event_loop(|| with(Self::load_health));
                });
            }
            "start-service" => self.start_service(),
            _ => log::error!("no such command: {command}"),
        }
    }

    /// Changes the OBS plugin on another thread, one change at a time, and shows what came of it.
    fn change_plugin(&'static self, change: impl FnOnce() -> ui::Outcome + Send + 'static) {
        if self.changing_plugin.replace(true) {
            return;
        }
        std::thread::spawn(move || {
            let outcome = change();
            let _ = slint::invoke_from_event_loop(move || {
                with(|app| {
                    app.changing_plugin.set(false);
                    app.main.global::<State>().set_obs_result(outcome);
                    app.show_obs();
                    app.load_health();
                });
            });
        });
    }

    fn run_player(&'static self, command: &str) {
        match command {
            "settings" => {
                let page = if is_visible(self.mini.window()) && !is_visible(self.flyout.window()) {
                    "player"
                } else {
                    ""
                };
                self.hide_flyout();
                self.open_settings(page);
            }
            "mini-player" => {
                self.hide_flyout();
                let is_shown = self.settings.borrow().is_on("miniPlayer");
                self.set_app("miniPlayer", !is_shown);
            }
            "pin" => {
                let is_on = self.settings.borrow().is_on("miniPlayerOnTop");
                self.set_app("miniPlayerOnTop", !is_on);
            }
            // (the button of the mini player, or Escape in the flyout)
            "hide" if is_visible(self.flyout.window()) => self.hide_flyout(),
            "hide" => self.set_app("miniPlayer", false),
            "flyout" => self.toggle_flyout(),
            "mute" => self.toggle_mute(),
            "start-service" => self.start_service(),
            "disconnect" => {
                let receiver = json!({ "receiver": self.playing.borrow().receiver });
                self.call("airplay.disconnect", receiver, false, |_, _| {});
            }
            "show-video" | "stop-video" => {
                let receiver = json!({ "receiver": self.playing.borrow().receiver });
                let method = if command == "show-video" { "video.show" } else { "video.stop" };
                self.call(method, receiver, false, |_, _| {});
            }
            "quit" => {
                self.mini_place.leave(desktop::handle(self.mini.window()));
                self.settings.borrow_mut().save();
                let _ = self.tray.hide();
                let _ = slint::quit_event_loop();
            }
            "quit-all" => self.stop_service_and_quit(),
            "playpause" | "previtem" | "nextitem" => self.remote(command),
            _ => log::error!("no such command: {command}"),
        }
    }

    fn on_key(&'static self, key: Key) {
        match key {
            Key::MiniPlayer => self.run_player("mini-player"),
            Key::Command(command) => self.remote(command),
            Key::Seek(ms) => self.seek(ms),
            Key::Mute => {
                self.toggle_mute();
                self.show_volume();
            }
            Key::VolumeUp | Key::VolumeDown => {
                if self.playing.borrow().is_connected() {
                    let db = self.playing.borrow().volume_db;
                    self.set_volume(step_volume(db, matches!(key, Key::VolumeUp)), false);
                    self.show_volume();
                }
            }
        }
    }

    fn remote(&self, command: &str) {
        let params = json!({ "receiver": self.playing.borrow().receiver, "command": command });
        self.call("airplay.remote", params, false, |_, _| {});
    }

    fn seek(&self, ms: i64) {
        self.playing.borrow_mut().set_position(ms, Instant::now());
        self.show_position();
        let receiver = self.playing.borrow().receiver.clone();
        let params = json!({ "receiver": receiver, "command": "seek", "positionMs": ms });
        self.call("airplay.remote", params, false, |_, _| {});
    }

    fn set_volume(&self, db: f64, is_moving: bool) {
        let db = limit_volume(db);
        self.playing.borrow_mut().volume_db = db;
        self.volume.set(Some(db));
        self.volume_held.set(Some(Instant::now()));
        let wait = Duration::from_millis(if is_moving { 100 } else { 0 });
        self.volume_timer.start(TimerMode::SingleShot, wait, || {
            with(|app| {
                let params = json!({ "receiver": app.playing.borrow().receiver, "db": app.volume.get(), "sync": true });
                app.call("airplay.setVolume", params, false, |_, _| {});
            });
        });
        self.show_players();
    }

    fn toggle_mute(&self) {
        let db = self.playing.borrow().volume_db;
        if db > MUTE {
            self.before_mute.set(db);
        }
        self.set_volume(if db <= MUTE { self.before_mute.get() } else { MUTE }, false);
    }

    /// "Quit and stop AirPlay": opening Tapline starts the service again.
    fn stop_service_and_quit(&'static self) {
        self.flyout.set_stopping(true);
        std::thread::spawn(|| {
            let result = desktop::stop_service();
            let _ = slint::invoke_from_event_loop(move || {
                with(|app| {
                    app.flyout.set_stopping(false);
                    match result {
                        Ok(()) => app.run_player("quit"),
                        // (it goes on, so the app stays, too)
                        Err(e) => {
                            log::warn!("the service goes on: {e}");
                            app.start_error.replace(e);
                            app.show_players();
                        }
                    }
                });
            });
        });
    }

    fn start_service(&'static self) {
        if self.starting.replace(true) {
            return;
        }
        self.start_error.take();
        self.show_players();
        self.main.global::<State>().set_service_note("Starting the service…".into());
        std::thread::spawn(|| {
            let result = desktop::start_service();
            let _ = slint::invoke_from_event_loop(move || {
                with(|app| {
                    let error = result.err().unwrap_or_default();
                    app.main.global::<State>().set_service_note(error.as_str().into());
                    if !error.is_empty() {
                        app.starting.set(false);
                    }
                    app.start_error.replace(error);
                    app.show_players();
                });
                // still not there: offer it again
                Timer::single_shot(Duration::from_secs(30), || {
                    with(|app| {
                        app.starting.set(false);
                        app.show_players();
                    });
                });
            });
        });
    }

    // --- the settings window ---

    fn open_settings(&'static self, page: &str) {
        let state = self.main.global::<State>();
        if !page.is_empty() {
            state.set_page(page.into());
        }
        show(&self.main);
        self.show_title_bar();
        // (a new window exists only after a moment)
        Timer::single_shot(Duration::from_millis(50), || with(Self::show_title_bar));
        self.main.window().set_minimized(false);
        self.load();
        self.show_obs();
        if let Some(hwnd) = desktop::handle(self.main.window()) {
            desktop::bring_to_front(hwnd);
        }
    }

    fn show_message(&self, text: &str) {
        let state = self.main.global::<State>();
        let mut characters = text.chars();
        let first = characters.next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
        state.set_dialog_text((first + characters.as_str()).into());
        state.set_dialog("message".into());
    }

    fn show_receivers(&self) {
        let list = self.receivers.borrow();
        let state = self.main.global::<State>();
        state.set_receivers(views::strings(list.iter().map(|r| r.name.clone())));
        let selected = list.iter().position(|r| self.is_selected(&r.id));
        state.set_selected(selected.unwrap_or(0) as i32);
        state.set_can_add(list.len() < MAX_RECEIVERS);
        state.set_can_remove(list.len() > 1);
    }

    fn show_entry(&self) {
        let selected = self.selected.borrow();
        let entries = self.entries.borrow();
        if let Some(entry) = selected.as_ref().and_then(|id| entries.get(id)) {
            self.main.global::<State>().set_receiver(views::receiver(entry, &self.devices.borrow()));
        }
    }

    fn show_share(&self) {
        let list = self.receivers.borrow();
        let name = list.iter().find(|r| self.is_selected(&r.id)).map(|r| r.name.as_str());
        let name = name.filter(|_| list.len() > 1);
        self.main.global::<State>().set_share(views::share(&self.share.borrow(), name));
    }

    fn show_updates(&self) {
        let updates = views::updates(&self.update_status.borrow(), &self.update_settings.borrow(), unix_time());
        self.main.global::<State>().set_updates(updates);
    }

    /// While somebody looks at the page, screens may come and go.
    fn update_screens(&self) {
        let is_seen =
            is_visible(self.main.window()) && self.main.global::<State>().get_page().as_str() == "video";
        let is_new = self.last_screens.get().is_none_or(|last| last.elapsed() >= Duration::from_secs(1));
        if is_seen && is_new {
            self.last_screens.set(Some(Instant::now()));
            let screens = video::Screens::now(&self.settings.borrow());
            if *self.screens.borrow() != screens {
                self.show_video();
            }
        }
    }

    fn show_video(&self) {
        self.screens.replace(video::Screens::now(&self.settings.borrow()));
        let settings = video::view(&self.settings.borrow(), &self.screens.borrow(), &self.video.borrow());
        self.main.global::<State>().set_video(settings);
    }

    fn show_obs(&self) {
        self.main.global::<State>().set_obs(views::obs());
    }

    fn show_status(&self) {
        let status = self.status.borrow();
        let selected = self.selected.borrow().clone().unwrap_or_default();
        let entries = self.entries.borrow();
        let readers = self.readers.borrow();
        let cover = self.cover(&Self::cover_key(&status)).filter(|_| status["hasArtwork"] == true);
        let around = views::Around {
            is_connected: self.connected.get(),
            is_hidden: self.hidden_by_windows.get() && self.connected.get(),
            devices: &self.devices.borrow(),
            speakers: entries.get(&selected).map_or(&Value::Null, |entry| &entry["speakers"]),
            readers: readers.get(&selected).copied().unwrap_or(0),
            all_readers: self.receivers.borrow().iter().filter_map(|r| readers.get(&r.id)).sum(),
            cover: cover.map(|cover| cover.image.clone()).unwrap_or_default(),
        };
        let state = self.main.global::<State>();
        let new = views::status(&status, around);
        if new != state.get_status() {
            state.set_status(new);
        }
    }

    fn show_health(&self, health: &Value) {
        let list = health.as_array().map(Vec::as_slice).unwrap_or_default();
        let is_bad_network = |item: &Value| item["id"] == "network" && item["ok"] == false;
        let is_public = |item: &Value| item["detail"].as_str().is_some_and(|text| text.contains("Public"));
        self.hidden_by_windows.set(list.iter().any(|item| is_bad_network(item) && is_public(item)));
        let mut rows: Vec<_> = list
            .iter()
            .map(|item| ui::Health {
                label: views::string(&item["label"]),
                ok: item["ok"] == true,
                detail: views::string(&item["detail"]),
                can_make_private: is_bad_network(item),
            })
            .collect();
        if !rows.is_empty() {
            let version = self.service_version.borrow();
            rows.extend((!version.is_empty()).then(|| views::version_health(&version)));
            rows.push(views::obs_health());
        }
        self.main.global::<State>().set_health(ModelRc::new(VecModel::from(rows)));
        self.show_status();
    }

    // --- the app's own settings ---

    /// Gives the windows their colours and their icon.
    fn show_theme(&self, is_windows_dark: bool) {
        let look = Appearance::new(&self.settings.borrow());
        let colors = look.colors(is_windows_dark);
        let icon = tray::picture(look.icon, 64, None);
        let (main, flyout) = (self.main.global::<Theme>(), self.flyout.global::<Theme>());
        let (mini, popup) = (self.mini.global::<Theme>(), self.popup.global::<Theme>());
        for theme in [&main, &flyout, &mini, &popup] {
            theme.set_colors(colors.clone());
            theme.set_app_icon(icon.clone());
        }
        // (the mini player has a theme of its own, see show_look)
        for theme in [&main, &flyout, &popup] {
            theme.invoke_use_dark(colors.dark);
        }
        self.main.global::<State>().set_appearance(views::appearance(&self.settings.borrow()));
        let earlier = self.shown_theme.replace(Some((look, is_windows_dark)));
        // (also at every start: a shortcut may be new)
        if earlier.is_none_or(|(earlier, _)| earlier.icon != look.icon) && !IS_QUIET.get() && !IS_TEST {
            shortcuts::use_icon(look.icon, data_dir(PRODUCT).join("icons"));
        }
        self.show_title_bar();
    }

    /// Windows draws it.
    fn show_title_bar(&self) {
        if let Some(hwnd) = desktop::handle(self.main.window()) {
            let colors = self.main.global::<Theme>().get_colors();
            desktop::set_dark(hwnd, colors.dark);
            desktop::color_title_bar(hwnd, colors.pane, colors.text);
        }
    }

    /// After a change here or in Windows.
    fn update_theme(&self) {
        let wanted = (Appearance::new(&self.settings.borrow()), desktop::is_dark());
        if self.shown_theme.get() != Some(wanted) {
            self.show_theme(wanted.1);
            self.show_look();
            self.show_tray_state();
        }
    }

    fn show_app_settings(&'static self) {
        self.update_theme();
        {
            let settings = self.settings.borrow();
            let state = self.main.global::<State>();
            state.set_player(views::player_settings(&settings));
            // (new rows would end the drag of a slider in them)
            let rows = views::outlines(&settings);
            let model = state.get_outlines();
            if slint::Model::row_count(&model) == rows.len() {
                for (index, row) in rows.into_iter().enumerate() {
                    if slint::Model::row_data(&model, index).as_ref() != Some(&row) {
                        slint::Model::set_row_data(&model, index, row);
                    }
                }
            } else {
                state.set_outlines(ModelRc::new(VecModel::from(rows)));
            }
            let is_shown = settings.is_on("miniPlayer");
            self.flyout.set_mini_player(is_shown);
            self.mini.set_on_top(settings.is_on("miniPlayerOnTop"));
            if let Some(keys) = &self.keys {
                keys.configure(settings.is_on("hotkeys"), settings.is_on("volumeKeys"));
            }
            if is_shown && !is_visible(self.mini.window()) {
                self.place_mini(&settings);
                show(&self.mini);
            } else if !is_shown && is_visible(self.mini.window()) {
                self.mini_place.leave(desktop::handle(self.mini.window()));
                let _ = self.mini.hide();
            }
        }
        self.show_video();
        self.show_look();
        self.keep_on_top();
        self.show_players();
        // the window exists only after a moment
        Timer::single_shot(Duration::from_millis(50), || {
            with(|app| {
                app.show_look();
                app.join_stack();
            });
        });
    }

    fn show_look(&self) {
        let settings = self.settings.borrow();
        let (look, has_blur) = views::look(&settings, &self.main.global::<Theme>().get_colors());
        let hwnd = desktop::handle(self.mini.window());
        let home = video::look(&settings, desktop::is_dark());
        self.mini_place.set_look(hwnd, home, settings.is_on("miniPlayerOnTop"));
        if let Some(hwnd) = hwnd {
            desktop::set_dark(hwnd, look.dark);
            let (corners, opacity) = (settings.number("miniCorners"), settings.number("miniOpacity"));
            desktop::style_mini_player(hwnd, has_blur, corners, opacity);
        }
        if look != self.mini.get_look() {
            self.mini.set_look(look);
        }
    }

    fn show_tray_icon(&self) {
        self.show_tray_state();
        // (the icon comes with the event loop)
        Timer::single_shot(Duration::from_millis(100), || {
            if !desktop::join_tray_buttons() {
                log::warn!("no tray icon yet");
            }
        });
    }

    fn show_tray_state(&self) {
        type Shown = (&'static str, u32, tray::State);
        thread_local!(static SHOWN: Cell<Option<Shown>> = const { Cell::new(None) });
        let icon = Appearance::new(&self.settings.borrow()).icon;
        let state = views::tray_state(&self.playing.borrow(), self.connected.get(), self.starting.get());
        let wanted = Some((icon.id, desktop::tray_icon_size(), state));
        if SHOWN.replace(wanted) != wanted {
            self.tray.set_picture(tray::picture(icon, desktop::tray_icon_size(), Some(state)));
        }
        let shown = self.main.global::<State>();
        let text = views::app_state(state, self.connected.get());
        shown.set_app_state(text.into());
        self.tray.set_state(text.into());
        shown.set_app_state_color(appearance::color(state.color()));
    }

    // --- the players ---

    fn show_players(&self) {
        let playing = self.playing.borrow();
        let cover = self.cover(&playing.art);
        if let Some(keys) = &self.keys {
            let is_wanted = self.settings.borrow().is_on("mediaKeys");
            keys.show(&playing, is_wanted, cover.as_ref().map(|cover| cover.data.as_slice()));
        }
        let song = views::song(&playing, cover.map(|cover| cover.image.clone()).unwrap_or_default());
        let is_held = self.volume_held.get().is_some_and(|at| at.elapsed() < HOLD);
        let volume = self.volume.get().filter(|_| is_held).unwrap_or(playing.volume_db);

        let mini = &self.mini;
        if is_visible(mini.window()) {
            let mut song = song.clone();
            let artist: Vec<_> = [&playing.artist, &playing.album]
                .into_iter()
                .filter(|text| !text.is_empty())
                .cloned()
                .collect();
            song.artist = artist.join(" · ").into();
            mini.set_song(song);
            mini.set_volume(percent(volume) as f32);
            mini.set_has_volume(playing.can_control || playing.receiving);
            mini.set_length_text(format_time(playing.duration_ms).into());
            mini.set_show_hint(
                playing.receiving && playing.can_control && playing.airplay2 && playing.seek == "no",
            );
        }

        let flyout = &self.flyout;
        if is_visible(flyout.window()) {
            let connected = self.connected.get();
            let several = self.receivers.borrow().len() > 1;
            let (state, kind) = views::flyout_state(&playing, connected, self.starting.get(), several);
            flyout.set_state(state.into());
            flyout.set_state_kind(kind.into());
            let start_error = self.start_error.borrow();
            let hint = match (connected, playing.is_connected(), start_error.as_str()) {
                (true, _, error) if !error.is_empty() => error.into(),
                (true, true, _) => String::new(),
                (true, false, _) => match playing.receiver_name.as_str() {
                    "" => "Pick Tapline in the AirPlay list of an iPhone or Mac".into(),
                    name => format!("Pick \"{name}\" in the AirPlay list of an iPhone or Mac"),
                },
                (false, _, "") => "Start the service to receive AirPlay".into(),
                (false, _, error) => error.into(),
            };
            flyout.set_hint(hint.into());
            flyout.set_song(song);
            flyout.set_running(connected);
            flyout.set_video(playing.video.as_str().into());
            flyout.set_video_hidden(playing.is_video_hidden);
            flyout.set_has_song(!playing.title.is_empty());
            flyout.set_starting(self.starting.get());
            flyout.set_length_text(format_time(playing.duration_ms).into());
            flyout.set_speakers(if volume <= MUTE { -31.0 } else { volume.clamp(-30.0, 0.0) as f32 });
            flyout.set_speakers_text(if volume <= MUTE { "Mute".into() } else { format_db(volume).into() });
            let entries = self.entries.borrow();
            let obs = playing.receiver.as_ref().and_then(|id| entries.get(id)).map(|entry| &entry["obs"]);
            let gain = obs.and_then(|obs| obs["gainDb"].as_f64()).unwrap_or(-6.0);
            flyout.set_stream(gain as f32);
            flyout.set_stream_text(format_db(gain).into());
            flyout.set_paused(obs.is_some_and(|obs| obs["paused"] == true));
            if let Some(receiver) =
                playing.receiver.clone().filter(|id| connected && !entries.contains_key(id))
            {
                drop(entries);
                self.load_entry(receiver);
            }
        }
        drop(playing);
        if self.popup_shows_song.get() && is_visible(self.popup.window()) {
            self.fill_popup();
        }
        self.show_position();
    }

    fn show_position(&self) {
        let playing = self.playing.borrow();
        let ms = playing.position_ms(Instant::now()).unwrap_or(0);
        let seconds = ms.max(0) as f32 / 1000.0;
        if is_visible(self.mini.window()) && !self.mini.get_seeking() {
            self.mini.set_position(seconds);
        }
        if is_visible(self.flyout.window()) {
            self.flyout.set_position(seconds);
            self.flyout.set_position_text(format_time(ms).into());
        }
    }

    fn on_tick(&'static self) {
        self.show_tray_state();
        self.show_position();
        self.update_theme();
        self.update_screens();
        if !is_visible(self.mini.window()) {
            return;
        }
        self.keep_on_top();
        self.join_stack();
        // (its place in the stack is nobody's choice)
        if self.mini_place.is_out() {
            self.save_place();
        }
    }

    fn save_place(&self) {
        let at = self.mini.window().position();
        let mut settings = self.settings.borrow_mut();
        let has_place =
            desktop::handle(self.mini.window()).is_some() && desktop::screen_at(at.x, at.y).is_some();
        if has_place && settings.position() != Some((at.x, at.y)) {
            settings.set("miniPlayerX", at.x);
            settings.set("miniPlayerY", at.y);
            drop(settings);
            self.save_soon();
        }
    }

    /// The mini player is shown. (Not for the pictures: there it's beside the screen, and nothing ticks.)
    fn join_stack(&'static self) {
        if is_visible(self.mini.window())
            && self.tick.running()
            && let Some(hwnd) = desktop::handle(self.mini.window())
        {
            self.mini_place.join(hwnd);
        }
    }

    fn on_mini(&'static self, event: MiniEvent) {
        match event {
            MiniEvent::Run(command) => self.run_player(command),
            MiniEvent::Moved => {
                let is_out = self.mini_place.is_out();
                self.settings.borrow_mut().set("miniPlayerInStack", !is_out);
                if is_out {
                    self.save_place();
                }
                self.save_soon();
            }
        }
    }

    /// Over everything but a full-screen app or game.
    fn keep_on_top(&self) {
        use winit::window::WindowLevel;
        let on_top =
            self.settings.borrow().is_on("miniPlayerOnTop") && !desktop::is_full_screen_app_in_front();
        let level = if on_top { WindowLevel::AlwaysOnTop } else { WindowLevel::Normal };
        self.mini.window().with_winit_window(|window| window.set_window_level(level));
        // (what is set while the window is made gets lost, and winit doesn't notice)
        if let Some(hwnd) = desktop::handle(self.mini.window()) {
            desktop::set_on_top(hwnd, on_top);
        }
    }

    fn place_mini(&self, settings: &AppSettings) {
        // at the bottom right, above the tray: there it began before it had a stack
        let screen = desktop::main_screen();
        let px = |dip: f32| (dip * screen.scale) as i32;
        let untouched = (screen.right - px(396.0), screen.bottom - px(166.0));
        let place = settings.position();
        let is_reachable = place.is_some_and(|(x, y)| desktop::screen_at(x, y).is_some());
        let is_in = begins_in_stack(settings.is_mini_in_stack(), place, untouched, is_reachable);
        self.mini_place.set_look(None, video::look(settings, desktop::is_dark()), true);
        self.mini_place.set_out(!is_in);
        let place =
            if is_in { self.mini_place.first_place(desktop::handle(self.mini.window())) } else { place };
        let (x, y) = place.unwrap_or(untouched);
        self.mini.window().set_position(PhysicalPosition::new(x, y));
    }

    fn toggle_flyout(&'static self) {
        if is_visible(self.flyout.window()) {
            return self.hide_flyout();
        }
        // the press on the tray icon has just closed it: this click means "close"
        if self.flyout_closed.get().is_some_and(|at| at.elapsed() < Duration::from_millis(400)) {
            return;
        }
        if self.connected.get() {
            self.start_error.take();
        }
        self.place_flyout();
        show(&self.flyout);
        self.show_players();
        self.refresh_playing();
        self.flyout_timer.start(TimerMode::Repeated, Duration::from_millis(50), || {
            with(|app| {
                app.place_flyout();
                // Windows can leave the focus with the tray: then no loss of it closes the flyout
                if desktop::handle(app.flyout.window()).is_some_and(desktop::was_pressed_outside) {
                    app.hide_flyout();
                }
            });
        });
        Timer::single_shot(Duration::from_millis(30), || {
            with(|app| {
                if let Some(hwnd) = desktop::handle(app.flyout.window()) {
                    desktop::was_pressed_outside(hwnd); // forget the click that opened it
                    desktop::round_corners(hwnd);
                    desktop::bring_to_front(hwnd);
                }
            });
        });
    }

    /// At the bottom right of the screen, as high as its content.
    fn place_flyout(&self) {
        let screen = desktop::main_screen();
        let px = |dip: f32| (dip * screen.scale).round() as i32;
        let height = self.flyout.get_wanted_height();
        let at = PhysicalPosition::new(screen.right - px(372.0), screen.bottom - px(height + 12.0));
        if self.flyout.window().position() != at {
            self.flyout.window().set_position(at);
        }
    }

    fn hide_flyout(&'static self) {
        self.flyout_timer.stop();
        if is_visible(self.flyout.window()) {
            self.flyout_closed.set(Some(Instant::now()));
            let _ = self.flyout.hide();
        }
    }

    // --- the popup ---

    fn announce(&self) {
        let playing = self.playing.borrow().clone();
        {
            let settings = self.settings.borrow();
            if playing.title.is_empty()
                || settings.text("popup") == "off"
                || settings.is_on("popupHideFullScreen") && desktop::is_full_screen_app_in_front()
                || settings.is_on("popupHideWithPlayer") && settings.is_on("miniPlayer")
            {
                return;
            }
            if settings.text("popup") == "windows" {
                let cover = self.cover(&playing.art);
                let picture = cover.as_ref().map(|cover| cover.data.as_slice());
                if let Err(e) = toast::show_song(&playing.title, &playing.artist, picture) {
                    log::warn!("the notification: {e}");
                }
                return;
            }
        }
        self.popup_shows_song.set(true);
        self.fill_popup();
        self.show_popup(self.settings.borrow().number("popupSeconds"));
    }

    fn fill_popup(&self) {
        let playing = self.playing.borrow();
        if playing.title.is_empty() {
            return;
        }
        self.popup.set_caption("Now Playing via AirPlay".into());
        self.popup.set_text(playing.title.as_str().into());
        self.popup.set_detail(playing.artist.as_str().into());
        self.popup.set_has_cover(true);
        self.popup.set_cover(self.cover(&playing.art).map(|cover| cover.image.clone()).unwrap_or_default());
    }

    /// After a key changed it.
    fn show_volume(&self) {
        {
            let playing = self.playing.borrow();
            self.popup_shows_song.set(false);
            let is_mute = playing.volume_db <= MUTE;
            let text = if is_mute { "Muted".into() } else { format!("{}%", percent(playing.volume_db)) };
            self.popup.set_caption("AirPlay Volume".into());
            self.popup.set_text(text.into());
            self.popup.set_detail(playing.receiver_name.as_str().into());
            self.popup.set_has_cover(false);
        }
        self.show_popup(1.5);
    }

    fn show_popup(&self, seconds: f64) {
        self.place_popup();
        if !is_visible(self.popup.window()) {
            show(&self.popup);
        }
        Timer::single_shot(Duration::from_millis(1), || {
            with(|app| {
                if let Some(hwnd) = desktop::handle(app.popup.window()) {
                    desktop::never_activate(hwnd);
                    desktop::round_corners(hwnd);
                }
            });
        });
        self.hide_popup_in(seconds);
    }

    fn hide_popup_in(&self, seconds: f64) {
        let wait = Duration::from_secs_f64(seconds.max(0.1));
        self.popup_timer.start(TimerMode::SingleShot, wait, || with(Self::hide_popup));
    }

    fn hide_popup(&self) {
        self.popup_timer.stop();
        let _ = self.popup.hide();
    }

    fn place_popup(&self) {
        let settings = self.settings.borrow();
        let screen = desktop::main_screen();
        let px = |dip: f32| (dip * screen.scale) as i32;
        let (width, height, margin) = (px(330.0), px(80.0), px(12.0));
        let (mut x, mut y) = (screen.right - width - margin, screen.bottom - height - margin);
        let position = settings.text("popupPosition");
        let mini = self.mini.window();
        let player = is_visible(mini).then(|| (mini.position(), mini.size()));
        let is_over = player.is_some_and(|(at, size)| {
            let (right, bottom) = (at.x + size.width as i32, at.y + size.height as i32);
            x < right && at.x < x + width && y < bottom && at.y < y + height
        });
        if position == "topright" {
            y = screen.top + margin;
        } else if let Some((at, size)) = player.filter(|_| is_over || position == "player") {
            x = at.x + (size.width as i32 - width) / 2;
            y = at.y - height - margin;
            if y < screen.top {
                y = at.y + size.height as i32 + margin;
            }
        }
        self.popup.window().set_position(PhysicalPosition::new(x, y));
    }
}

pub fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    let has = |name: &str| args.iter().any(|arg| arg == name);
    let in_tray = has("--tray");
    let show_again = |is_video: bool| {
        let page = if is_video { "video" } else { "" };
        let _ = slint::invoke_from_event_loop(move || with(|app| app.open_settings(page)));
    };
    let is_video = args.windows(2).any(|pair| pair == ["--page", "video"]);
    if !desktop::is_first_copy(!in_tray, is_video, show_again)? {
        return Ok(());
    }
    #[cfg(debug_assertions)]
    IS_QUIET.set(has("--pictures"));
    slint::BackendSelector::new()
        .backend_name("winit".into())
        // the players come up without taking the focus, and aren't in the taskbar
        .with_winit_window_attributes_hook(|attributes| match attributes.title.as_str() {
            title if title.starts_with("Tapline") && IS_QUIET.get() => attributes.with_active(false),
            "Tapline mini player" | "Tapline popup" => attributes.with_active(false).with_skip_taskbar(true),
            "Tapline flyout" => attributes.with_skip_taskbar(true),
            _ => attributes,
        })
        .select()?;
    let app = App::new()?;
    APP.set(Some(Box::leak(Box::new(app)))); // there is one, until the end of the process
    with(App::start);
    #[cfg(debug_assertions)]
    if let Some(at) = args.iter().position(|arg| arg == "--pictures") {
        let folder = args.get(at + 1).ok_or("--pictures needs a folder")?.into();
        with(|app| app.take_pictures(folder));
        slint::run_event_loop_until_quit()?;
        return Ok(());
    }
    let page = args.iter().position(|arg| arg == "--page").and_then(|at| args.get(at + 1).cloned());
    let (flyout, mini) = (has("--flyout"), has("--mini-player"));
    Timer::single_shot(Duration::ZERO, move || {
        with(|app| {
            if mini {
                app.set_app("miniPlayer", true);
            }
            if flyout {
                app.toggle_flyout();
            } else if !in_tray {
                app.open_settings(page.as_deref().unwrap_or("overview"));
            }
        });
    });
    slint::run_event_loop_until_quit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches() {
        assert_eq!(nested("obs.gainDb", 3.into()), json!({ "obs": { "gainDb": 3 } }));
        assert_eq!(nested("name", "x".into()), json!({ "name": "x" }));
        let mut value = json!({ "obs": { "gainDb": 1, "paused": true }, "name": "x" });
        merge(&mut value, json!({ "obs": { "gainDb": 2 } }));
        assert_eq!(value, json!({ "obs": { "gainDb": 2, "paused": true }, "name": "x" }));
        let mut nothing = Value::Null;
        merge(&mut nothing, json!({ "a": { "b": 1 } }));
        assert_eq!(nothing, json!({ "a": { "b": 1 } }));
    }
}
