//! What plays on the receiver the players control: the one which receives, else the one the settings
//! window shows.

use serde_json::Value;
use std::time::{Duration, Instant};

pub const MUTE: f64 = -144.0;

#[derive(Clone, Debug, Default)]
pub struct NowPlaying {
    pub receiver: Option<String>,
    pub receiver_name: String,
    pub receiving: bool,
    pub can_control: bool,
    pub airplay2: bool,
    /// AirPlay 2: "unknown", "yes" or "no" (skips of 15 seconds instead)
    pub seek: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub sender: String,
    /// Its server is up: iPhones can see it (`error` says why not).
    pub running: bool,
    pub error: String,
    /// What the video window has of it: "screen", "app" or nothing.
    pub video: String,
    pub is_video_hidden: bool,
    pub volume_db: f64,
    pub duration_ms: i64,
    /// The cover to show ("" without one).
    pub art: String,
    position: Option<(i64, Instant)>,
    last_title: String,
    last_artist: String,
}

/// What to do after a status.
#[derive(Debug, Default, PartialEq)]
pub struct News {
    /// Another cover (or none).
    pub art: bool,
    /// Another song plays.
    pub song: bool,
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().into()
}

impl NowPlaying {
    /// A sender is there, playing or paused.
    pub fn is_connected(&self) -> bool {
        self.receiving || !self.sender.is_empty() || !self.title.is_empty()
    }

    /// In milliseconds. The service tells it now and then, in between it goes on by itself.
    pub fn position_ms(&self, now: Instant) -> Option<i64> {
        let (position, at) = self.position?;
        let since = if self.receiving { now.saturating_duration_since(at) } else { Duration::ZERO };
        let position = position + since.as_millis() as i64;
        Some(if self.duration_ms > 0 { position.min(self.duration_ms) } else { position })
    }

    pub fn set_position(&mut self, ms: i64, now: Instant) {
        self.position = Some((ms, now));
    }

    /// The receiver to ask for: the one shown while it plays; else one that plays; else the one shown
    /// while its sender is there; else the selected one. `list` has the ids, and which of them play.
    pub fn pick(&self, list: &[(String, bool)], selected: Option<&str>) -> Option<String> {
        let current = list.iter().find(|(id, _)| Some(id) == self.receiver.as_ref());
        let playing = current.filter(|(_, plays)| *plays).or_else(|| list.iter().find(|(_, plays)| *plays));
        let paused = current.filter(|_| self.is_connected());
        playing.or(paused).map(|(id, _)| id.clone()).or_else(|| selected.map(str::to_owned))
    }

    /// `is_picked`: the answer about the receiver [`Self::pick`] named, not news of any of them.
    /// None if it doesn't matter here.
    pub fn on_status(
        &mut self,
        status: &Value,
        is_picked: bool,
        selected: Option<&str>,
        now: Instant,
    ) -> Option<News> {
        let id = status["receiver"].as_str().map(str::to_owned);
        let receiving = status["receiving"] == true;
        let old_art = self.art.clone();
        if id != self.receiver {
            let wanted =
                !self.receiving && (receiving || (self.receiver.is_none() && id.as_deref() == selected));
            if !is_picked && !wanted {
                return None;
            }
            self.position = None;
            self.receiver.clone_from(&id);
        }
        self.receiver_name = text(&status["name"]);
        self.running = status["running"] == true;
        self.error = text(&status["error"]);
        // (before the position, which goes on from here if it plays)
        if self.receiving != receiving {
            self.position = self.position_ms(now).map(|position| (position, now));
        }
        self.receiving = receiving;
        self.can_control = status["canControl"] == true;
        self.airplay2 = status["airplay2"] == true;
        self.seek = text(&status["seek"]);
        self.title = text(&status["track"]);
        self.artist = text(&status["artist"]);
        self.album = text(&status["album"]);
        self.sender = text(&status["senderAddress"]);
        self.video = text(&status["video"]);
        self.is_video_hidden = status["videoHidden"] == true;
        self.volume_db = status["senderVolumeDb"].as_f64().unwrap_or(0.0);
        self.duration_ms = status["durationMs"].as_i64().unwrap_or(0);
        let position = status["positionMs"].as_i64().filter(|ms| *ms >= 0);
        let shown = self.position_ms(now);
        // small differences are the way of the message: only a seek or a skip moves it
        if position.zip(shown).is_none_or(|(new, shown)| (new - shown).abs() > 1500) {
            self.position = position.map(|position| (position, now));
        }
        self.art = match status["hasArtwork"] == true {
            true => format!("{}:{}", id.unwrap_or_default(), status["artworkVersion"]),
            false => String::new(),
        };

        let mut news = News { art: self.art != old_art, song: false };
        if !self.title.is_empty() {
            // the artist who comes after the title is still of the same song
            let same_artist = self.artist == self.last_artist || self.last_artist.is_empty();
            if self.title == self.last_title && same_artist {
                self.last_artist.clone_from(&self.artist);
            } else if receiving {
                news.song = true;
                self.last_title.clone_from(&self.title);
                self.last_artist.clone_from(&self.artist);
            }
        }
        Some(news)
    }

    /// The service is gone.
    pub fn clear(&mut self) {
        *self = Self {
            receiver: self.receiver.take(),
            receiver_name: std::mem::take(&mut self.receiver_name),
            last_title: std::mem::take(&mut self.last_title),
            last_artist: std::mem::take(&mut self.last_artist),
            ..Self::default()
        };
    }
}

/// AirPlay's volume: -30 to 0, below it is mute.
pub fn limit_volume(db: f64) -> f64 {
    if db < -30.0 { MUTE } else { db.min(0.0) }
}

/// One step of the sender's own buttons: 16 over the whole range.
pub fn step_volume(db: f64, up: bool) -> f64 {
    match (up, db <= MUTE) {
        (true, true) => -30.0,
        (true, false) => (db + 1.875).min(0.0),
        (false, _) => limit_volume(db - 1.875),
    }
}

pub fn percent(db: f64) -> f64 {
    if db <= -30.0 { 0.0 } else { ((db + 30.0) / 30.0 * 100.0).round() }
}

pub fn format_db(db: f64) -> String {
    match db.round() as i64 {
        0 => "0 dB".into(),
        db @ 1.. => format!("+{db} dB"),
        db => format!("−{} dB", -db),
    }
}

/// A peak (0 to 1) as a part of a meter of 60 dB.
pub fn level(peak: f64) -> f32 {
    if peak <= 0.001 { 0.0 } else { (1.0 + peak.log10() / 3.0).clamp(0.0, 1.0) as f32 }
}

pub fn format_time(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(test)]
#[path = "now_playing_tests.rs"]
mod tests;
