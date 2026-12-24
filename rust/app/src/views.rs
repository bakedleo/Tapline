//! From the service's answers to what the windows show.

use crate::app_settings::{AppSettings, OUTLINES, parse_color};
use crate::desktop;
use crate::now_playing::{MUTE, NowPlaying, format_db};
use crate::ui;
use serde_json::Value;
use slint::{Color, Image, ModelRc, SharedString, VecModel};
use std::path::PathBuf;

pub fn string(value: &Value) -> SharedString {
    value.as_str().unwrap_or_default().into()
}

pub fn strings(list: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from_iter(list.into_iter().map(SharedString::from)))
}

fn is_on(value: &Value) -> bool {
    *value == true
}

/// Where sound can go, as the list shows it: the choice may be of a speaker that isn't there now.
pub struct Outputs {
    pub list: Vec<(String, String)>,
    pub chosen: usize,
    pub note: &'static str,
}

pub fn outputs(devices: &Value, speakers: &Value) -> Outputs {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let mut list: Vec<_> =
        devices.as_array().into_iter().flatten().map(|d| (text(&d["id"]), text(&d["name"]))).collect();
    let id = speakers["device"].as_str().unwrap_or("default");
    let found = list.iter().position(|(other, _)| other == id);
    let note = match (id, found) {
        ("default" | "off", _) => "Follows Windows when you change your default",
        (_, Some(_)) => "While it isn't connected, the Windows default plays",
        (_, None) => "Not connected now: the Windows default plays until it is back",
    };
    let chosen = found.unwrap_or_else(|| {
        let name = speakers["deviceName"].as_str().filter(|name| !name.is_empty());
        let at = list.len().min(1);
        list.insert(at, (id.into(), format!("{} (not connected)", name.unwrap_or("Your chosen speaker"))));
        at
    });
    Outputs { list, chosen, note }
}

fn describe_speakers(devices: &Value, speakers: &Value) -> String {
    match speakers["device"].as_str().unwrap_or("default") {
        "default" => return "Windows default output".into(),
        "off" => return "Off".into(),
        _ => {}
    }
    let Outputs { list, chosen, note } = outputs(devices, speakers);
    let name = list.get(chosen).map_or("", |(_, name)| name.as_str());
    match name.strip_suffix(" (not connected)") {
        Some(name) if note.starts_with("Not") => {
            format!("{name} isn't connected: playing on the Windows default")
        }
        _ => name.into(),
    }
}

pub fn receiver(entry: &Value, devices: &Value) -> ui::ReceiverSettings {
    let (speakers, obs) = (&entry["speakers"], &entry["obs"]);
    let outputs = outputs(devices, speakers);
    ui::ReceiverSettings {
        name: string(&entry["name"]),
        appear_as: string(&entry["appearAs"]),
        airplay1: is_on(&entry["airplay1"]),
        airplay2: is_on(&entry["airplay2"]),
        has_password: is_on(&entry["hasPassword"]),
        apple_home: is_on(&entry["appleHome"]),
        relay: is_on(&entry["relay"]),
        in_home: is_on(&entry["inHome"]),
        home_open: is_on(&entry["homeOpen"]),
        device: outputs.chosen as i32,
        device_note: outputs.note.into(),
        devices: strings(outputs.list.into_iter().map(|(_, name)| name)),
        follow_volume: is_on(&speakers["followVolume"]),
        latency: string(&speakers["latency"]),
        exclusive: is_on(&speakers["exclusive"]),
        obs_enabled: is_on(&obs["enabled"]),
        obs_gain: obs["gainDb"].as_f64().unwrap_or(-6.0) as f32,
        obs_fader: is_on(&obs["faderToSender"]),
        obs_mute: is_on(&obs["followMute"]),
        obs_limiter: is_on(&obs["limiter"]),
        obs_timing: string(&obs["timing"]),
    }
}

fn percent_encode(text: &str) -> String {
    let keep = |b: u8| b.is_ascii_alphanumeric() || b"-_.~".contains(&b);
    text.bytes().map(|b| if keep(b) { char::from(b).into() } else { format!("%{b:02X}") }).collect()
}

/// `receiver`: its name, if there are several.
pub fn share(section: &Value, receiver: Option<&str>) -> ui::ShareSettings {
    let port = |value: &Value| value["port"].as_i64().unwrap_or(0) as i32;
    let query = receiver.map(|name| format!("?receiver={}", percent_encode(name))).unwrap_or_default();
    let base = format!("http://127.0.0.1:{}", port(&section["http"]));
    ui::ShareSettings {
        lookup: is_on(&section["lookup"]),
        country: string(&section["country"]),
        text: string(&section["chatText"]),
        text_no_link: string(&section["chatTextNoLink"]),
        not_playing: string(&section["notPlayingText"]),
        http: is_on(&section["http"]["enabled"]),
        http_port: port(&section["http"]),
        udp: is_on(&section["udp"]["enabled"]),
        udp_port: port(&section["udp"]),
        lan: is_on(&section["lan"]),
        announce: is_on(&section["announce"]["enabled"]),
        announce_action: string(&section["announce"]["action"]),
        announce_host: string(&section["announce"]["host"]),
        announce_port: port(&section["announce"]),
        text_url: format!("{base}/song.txt{query}").into(),
        json_url: format!("{base}/song{query}").into(),
    }
}

/// What [`status`] needs besides the receiver's own status.
pub struct Around<'a> {
    pub is_connected: bool,
    /// Windows keeps AirPlay away from this network.
    pub is_hidden: bool,
    pub devices: &'a Value,
    pub speakers: &'a Value,
    /// Tapline sources in OBS: of this receiver, and all.
    pub readers: i64,
    pub all_readers: i64,
    pub cover: Image,
}

pub fn status(a: &Value, around: Around) -> ui::Status {
    let link_place = "Appears here while a track with a title plays";
    let sources = match around.all_readers {
        0 => "none open".into(),
        1 => "1 source".into(),
        n => format!("{n} sources"),
    };
    if !around.is_connected {
        return ui::Status {
            state: "Service stopped".into(),
            state_kind: "caution".into(),
            track: "Nothing playing".into(),
            sender_volume: "–".into(),
            service: "Not running".into(),
            link_note: link_place.into(),
            obs_sources: sources.into(),
            ..Default::default()
        };
    }
    let text = |key: &str| a[key].as_str().unwrap_or_default();
    let (receiving, connection, sender) = (is_on(&a["receiving"]), text("connection"), text("senderAddress"));
    let (state, kind) = match (receiving, connection, sender) {
        (true, ..) => ("Receiving", "good"),
        (false, "", "") => ("Waiting", "neutral"),
        _ => ("Connected", "good"),
    };
    let from = if sender.is_empty() { String::new() } else { format!("from {sender}") };
    let artist: Vec<&str> = [text("artist"), &from].into_iter().filter(|text| !text.is_empty()).collect();
    let volume = a["senderVolumeDb"].as_f64().unwrap_or(0.0);
    let name = text("name");
    let share = &a["share"];
    ui::Status {
        state: state.into(),
        state_kind: kind.into(),
        track: match (text("track"), receiving) {
            ("", true) => "Playing",
            ("", false) => "Nothing playing",
            (track, _) => track,
        }
        .into(),
        artist: artist.join(" · ").into(),
        // one detail per line (protocol, transport, format, encryption, timing)
        connection: connection.replace(" | ", "\n").into(),
        cover: around.cover,
        speakers: describe_speakers(around.devices, around.speakers).into(),
        obs: match around.readers {
            0 => "No Tapline AirPlay source open in OBS".into(),
            n => format!("Tapline AirPlay source active in OBS ({n})").into(),
        },
        obs_sources: sources.into(),
        sender_volume: match (receiving || !connection.is_empty() || !sender.is_empty(), volume <= MUTE) {
            (false, _) => "–".into(),
            (true, true) => "mute".into(),
            (true, false) => format_db(volume).into(),
        },
        service: match (is_on(&a["running"]), around.is_hidden, text("error")) {
            (true, true, _) => format!("Running as \"{name}\", hidden by Windows on this network").into(),
            (true, false, _) => format!("Running · visible as \"{name}\"").into(),
            (false, _, "") => "Running · receiver off".into(),
            (false, _, error) => format!("Running · receiver off: {error}").into(),
        },
        link: string(&share["link"]),
        link_note: match (text("track"), share["lookup"].as_str().unwrap_or("off")) {
            ("", _) => link_place,
            (_, "pending") => "Looking up…",
            (_, "notFound") => "This track wasn't found in Apple's catalogue",
            (_, "error") => "The lookup failed (offline?); it is tried again in a few minutes",
            _ => "The lookup is off",
        }
        .into(),
        chat: string(&share["text"]),
        hidden: around.is_hidden,
    }
}

fn color(text: &str) -> Option<Color> {
    parse_color(text).map(|[r, g, b]| Color::from_rgb_u8(r, g, b))
}

/// A colour and its name on the button ("" is the default).
fn choice(settings: &AppSettings, key: &str, default: &str) -> (Color, SharedString) {
    match color(settings.text(key)) {
        Some(color) => {
            (color, format!("#{}", settings.text(key).trim_start_matches('#').to_uppercase()).into())
        }
        None => (Color::default(), default.into()),
    }
}

pub fn player_settings(settings: &AppSettings) -> ui::PlayerSettings {
    let (background, background_text) = choice(settings, "miniBackground", "Blurred (default)");
    let (text, text_text) = choice(settings, "miniText", "Theme (default)");
    let (accent, accent_text) = choice(settings, "miniAccent", "Green (default)");
    let number = |key| settings.number(key) as f32;
    ui::PlayerSettings {
        shown: settings.is_on("miniPlayer"),
        on_top: settings.is_on("miniPlayerOnTop"),
        theme: settings.text("miniTheme").into(),
        background,
        background_text,
        background_opacity: number("miniBackgroundOpacity"),
        text,
        text_text,
        accent,
        accent_text,
        corners: number("miniCorners"),
        opacity: number("miniOpacity"),
        popup: settings.text("popup").into(),
        popup_position: settings.text("popupPosition").into(),
        popup_seconds: settings.number("popupSeconds") as i32,
        popup_hide_full_screen: settings.is_on("popupHideFullScreen"),
        popup_hide_with_player: settings.is_on("popupHideWithPlayer"),
        media_keys: settings.is_on("mediaKeys"),
        hotkeys: settings.is_on("hotkeys"),
        volume_keys: settings.is_on("volumeKeys"),
    }
}

pub fn outlines(settings: &AppSettings) -> Vec<ui::Outline> {
    let texts = [
        ("\u{E8D2}", "Text outline", "Like subtitles: the title, artist and times"),
        ("\u{E735}", "Icon outline", "The buttons and the volume icon"),
        ("\u{E9E9}", "Line outline", "The seek and volume bars"),
        ("\u{EB9F}", "Album art outline", "A frame around the cover"),
    ];
    let row = |(kind, (glyph, title, description)): (&str, (&str, &str, &str))| {
        let (color, color_text) = choice(settings, &format!("outline_{kind}_color"), "Black (default)");
        ui::Outline {
            kind: kind.into(),
            glyph: glyph.into(),
            title: title.into(),
            description: description.into(),
            width: settings.number(&format!("outline_{kind}_width")) as f32,
            color,
            color_text,
        }
    };
    OUTLINES.into_iter().zip(texts).map(row).collect()
}

/// How the mini player looks, and if Windows' blur is its background.
pub fn look(settings: &AppSettings, is_windows_dark: bool) -> (ui::Look, bool) {
    let dark = match settings.text("miniTheme") {
        "light" => false,
        "dark" => true,
        _ => is_windows_dark,
    };
    let rgb = Color::from_rgb_u8;
    let opacity = settings.number("miniBackgroundOpacity").clamp(0.0, 100.0);
    // without a colour of its own, a clearer background has the theme's
    let theme = if dark { rgb(32, 32, 32) } else { rgb(243, 243, 243) };
    let background = color(settings.text("miniBackground")).or((opacity < 100.0).then_some(theme));
    let width = |kind| settings.number(&format!("outline_{kind}_width")).clamp(0.0, 8.0) as f32;
    let outline_color = |kind| color(settings.text(&format!("outline_{kind}_color"))).unwrap_or(rgb(0, 0, 0));
    let look = ui::Look {
        dark,
        text: color(settings.text("miniText")).unwrap_or(if dark {
            rgb(255, 255, 255)
        } else {
            rgb(26, 26, 26)
        }),
        accent: color(settings.text("miniAccent")).unwrap_or(if dark {
            rgb(0x3E, 0xCF, 0x97)
        } else {
            rgb(0x00, 0x87, 0x5A)
        }),
        background: background.map_or(Color::default(), |color| color.with_alpha(opacity as f32 / 100.0)),
        corners: if background.is_some() {
            settings.number("miniCorners").clamp(0.0, 30.0) as f32
        } else {
            0.0
        },
        text_outline: width("text"),
        text_outline_color: outline_color("text"),
        icons_outline: width("icons"),
        icons_outline_color: outline_color("icons"),
        lines_outline: width("lines"),
        lines_outline_color: outline_color("lines"),
        art_outline: width("art"),
        art_outline_color: outline_color("art"),
    };
    (look, background.is_none())
}

pub fn song(playing: &NowPlaying, cover: Image) -> ui::Song {
    ui::Song {
        title: match (playing.title.as_str(), playing.receiving) {
            ("", true) => "Playing",
            ("", false) => "Nothing playing",
            (title, _) => title,
        }
        .into(),
        artist: playing.artist.as_str().into(),
        album: playing.album.as_str().into(),
        cover,
        playing: playing.receiving,
        can_control: playing.can_control,
        connected: playing.is_connected(),
        has_length: playing.duration_ms > 0,
        length: playing.duration_ms as f32 / 1000.0,
        muted: playing.volume_db <= MUTE,
    }
}

/// The dot and the line at the top of the flyout.
pub fn flyout_state(
    playing: &NowPlaying,
    is_connected: bool,
    is_starting: bool,
    several: bool,
) -> (String, &'static str) {
    let on = match playing.receiver_name.as_str() {
        name if several && !name.is_empty() => format!(" on {name}"),
        _ => String::new(),
    };
    match () {
        () if is_starting && !is_connected => ("Starting the service…".into(), "off"),
        () if !is_connected => ("Service is not running".into(), "off"),
        () if playing.receiving && !playing.sender.is_empty() => {
            (format!("Playing from {}{on}", playing.sender), "on")
        }
        () if playing.receiving => (format!("Playing{on}"), "on"),
        () if playing.is_connected() => (format!("Paused{on}"), "on"),
        () if playing.receiver.is_some() && !playing.running => match playing.error.as_str() {
            "" => ("Starting the receiver…".into(), "off"),
            error => (error.into(), "off"),
        },
        () => ("Ready for AirPlay".into(), "idle"),
    }
}

fn plugin_dll() -> PathBuf {
    let data = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
    PathBuf::from(data).join(r"obs-studio\plugins\tapline-airplay\tapline-airplay.dll")
}

pub fn plugin_version() -> Option<String> {
    desktop::file_version(&plugin_dll())
}

/// OBS Studio and the plugin, which the installer puts there.
pub fn obs() -> ui::ObsState {
    let dir = desktop::find_obs();
    let version = dir.as_ref().and_then(|dir| desktop::file_version(&dir.join(r"bin\64bit\obs64.exe")));
    let major = version.as_ref().and_then(|v| v.split('.').next()?.parse::<u32>().ok());
    let (pill, pill_kind) = match (&dir, major) {
        (None, _) => ("Not installed", "neutral"),
        (_, Some(..30 | 34..)) => ("Untested version", "caution"),
        _ => ("Detected", "good"),
    };
    let running = if desktop::is_running("obs64.exe") { "running" } else { "not running" };
    let plugin = plugin_version();
    ui::ObsState {
        title: format!("OBS Studio {}", version.unwrap_or_default()).trim_end().into(),
        description: match dir {
            Some(dir) => format!("Installed in {} · {running}", dir.display()).into(),
            None => "Not found".into(),
        },
        pill: pill.into(),
        pill_kind: pill_kind.into(),
        plugin: format!("Tapline AirPlay plugin {}", plugin.as_deref().unwrap_or_default()).trim_end().into(),
        plugin_note: match plugin {
            Some(_) => "Installed. OBS finds it by itself",
            None => "Not installed. The Tapline installer can add it",
        }
        .into(),
    }
}

#[cfg(test)]
#[path = "views_tests.rs"]
mod tests;
