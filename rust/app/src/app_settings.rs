//! The app's own settings, per user (`%LOCALAPPDATA%\Tapline\app.json`): mini player, song popup,
//! keys. Those of the receivers are the service's.

use serde_json::{Map, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const OUTLINES: [&str; 4] = ["text", "icons", "lines", "art"];

pub struct AppSettings {
    file: PathBuf,
    values: Map<String, Value>,
    is_saved: bool,
}

fn read(file: &Path) -> Option<Map<String, Value>> {
    parse(&fs::read(file).ok()?)
}

fn parse(data: &[u8]) -> Option<Map<String, Value>> {
    match serde_json::from_slice(data) {
        Ok(Value::Object(values)) => Some(values),
        _ => None,
    }
}

impl AppSettings {
    /// Only to look at them.
    pub fn read(file: PathBuf) -> Self {
        Self { values: read(&file).unwrap_or_default(), file, is_saved: true }
    }

    /// None: the file is there, but can't be read now (somebody else has it open, say).
    pub fn read_all(file: PathBuf) -> Option<Self> {
        match fs::read(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => None,
            data => Some(Self {
                values: data.ok().and_then(|data| parse(&data)).unwrap_or_default(),
                file,
                is_saved: true,
            }),
        }
    }

    pub fn load(file: PathBuf) -> Self {
        if let Err(e) = tapline_ipc::edition::back_up(&file) {
            log::warn!("can't make a copy of the app's settings: {e}");
        }
        Self::read(file)
    }

    pub fn is_on(&self, key: &str) -> bool {
        let default = matches!(
            key,
            "miniPlayerOnTop" | "popupHideFullScreen" | "mediaKeys" | "hotkeys" | "videoOnTop"
        );
        self.values.get(key).and_then(Value::as_bool).unwrap_or(default)
    }

    pub fn number(&self, key: &str) -> f64 {
        self.values.get(key).and_then(Value::as_f64).unwrap_or(match key {
            "miniBackgroundOpacity" | "miniOpacity" => 100.0,
            "miniCorners" => 8.0,
            "popupSeconds" => 5.0,
            "videoSize" => 33.0,
            _ => 0.0,
        })
    }

    pub fn text(&self, key: &str) -> &str {
        self.values.get(key).and_then(Value::as_str).unwrap_or(match key {
            "miniTheme" => "system",
            "theme" => "windows",
            "popup" => "off",
            "popupPosition" => "tray",
            "videoCorner" => "bottom-right",
            _ => "",
        })
    }

    /// Of the mini player, in pixels of the screen; none before it was moved.
    pub fn position(&self) -> Option<(i32, i32)> {
        let get = |key| self.values.get(key).and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok());
        get("miniPlayerX").zip(get("miniPlayerY")).filter(|(x, _)| *x != i32::MIN)
    }

    /// What somebody has decided about the mini player; none before that.
    pub fn is_mini_in_stack(&self) -> Option<bool> {
        self.values.get("miniPlayerInStack").and_then(Value::as_bool)
    }

    /// True if it is another value.
    pub fn set(&mut self, key: &str, value: impl Into<Value>) -> bool {
        let value = value.into();
        if self.values.get(key) == Some(&value) {
            return false;
        }
        self.values.insert(key.into(), value);
        self.is_saved = false;
        true
    }

    pub fn reset_look(&mut self) {
        self.values.retain(|key, _| {
            !(key.starts_with("outline_")
                || matches!(
                    key.as_str(),
                    "miniTheme"
                        | "miniBackground"
                        | "miniBackgroundOpacity"
                        | "miniText"
                        | "miniAccent"
                        | "miniOpacity"
                        | "miniCorners"
                ))
        });
        self.is_saved = false;
    }

    pub fn save(&mut self) {
        if self.is_saved {
            return;
        }
        let write = || {
            fs::create_dir_all(self.file.parent().unwrap_or(Path::new(".")))?;
            let new = self.file.with_extension("json.new");
            fs::write(&new, serde_json::to_string_pretty(&self.values)?)?;
            fs::rename(new, &self.file) // never half a file
        };
        match write() {
            Ok(()) => self.is_saved = true,
            Err(e) => log::error!("can't save the app's settings: {e}"),
        }
    }
}

/// "#RRGGBB", with or without the "#".
pub fn parse_color(text: &str) -> Option<[u8; 3]> {
    let digits = text.trim().trim_start_matches('#');
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let [_, r, g, b] = u32::from_str_radix(digits, 16).ok()?.to_be_bytes();
    Some([r, g, b])
}

pub fn format_color([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02X}{g:02X}{b:02X}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors() {
        assert_eq!(parse_color("#0F7b5f"), Some([15, 123, 95]));
        assert_eq!(parse_color(" 0f7b5f "), Some([15, 123, 95]));
        assert_eq!(parse_color("#fff"), None);
        assert_eq!(parse_color("+12345"), None);
        assert_eq!(format_color([15, 123, 95]), "#0F7B5F");
    }

    #[test]
    fn keeps_values_and_a_copy_of_the_earlier_file() {
        let dir = std::env::temp_dir().join(format!("tapline-app-{}", std::process::id()));
        let (file, earlier) = (dir.join("app.json"), dir.join("app.json.before-rust"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(&file, r#"{"miniPlayer":true,"outline_text_width":1.5,"miniPlayerX":-20,"miniPlayerY":7}"#)
            .unwrap();
        let mut settings = AppSettings::load(file.clone());
        assert!(settings.is_on("miniPlayer") && settings.is_on("hotkeys") && !settings.is_on("volumeKeys"));
        assert_eq!(settings.number("outline_text_width"), 1.5);
        assert_eq!(settings.position(), Some((-20, 7)));
        assert!(settings.set("popup", "tapline") && !settings.set("popup", "tapline"));
        settings.reset_look();
        settings.save();
        let again = AppSettings::load(file);
        assert_eq!(again.text("popup"), "tapline");
        assert_eq!(again.number("outline_text_width"), 0.0);
        assert!(fs::read_to_string(&earlier).unwrap().contains("outline_text_width"));
        fs::remove_dir_all(dir).unwrap();
    }
}
