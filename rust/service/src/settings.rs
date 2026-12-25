//! The settings: a JSON file with a section per feature. What a section may have is told by its
//! defaults: values which are missing or have another type are the default, unknown ones are dropped.

use serde_json::{Map, Value, json};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

type Listener = Box<dyn Fn(&str, &Value) + Send + Sync>;

#[derive(Default)]
struct State {
    defaults: Map<String, Value>,
    values: Map<String, Value>,
}

pub struct Settings {
    path: PathBuf,
    state: Mutex<State>,
    /// one save at a time, each with the newest values
    saving: Mutex<()>,
    listeners: Mutex<Vec<Listener>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn same_type(a: &Value, b: &Value) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

/// The value in the shape of the defaults.
pub fn conform(defaults: &Value, value: &Value) -> Value {
    match defaults {
        Value::Object(fields) => fields
            .iter()
            .map(|(key, default)| (key.clone(), conform(default, value.get(key).unwrap_or(&Value::Null))))
            .collect(),
        default if same_type(default, value) => value.clone(),
        default => default.clone(),
    }
}

/// JSON Merge Patch (RFC 7396).
pub fn merge_patch(target: &mut Value, patch: &Value) {
    let Value::Object(patch) = patch else {
        *target = patch.clone();
        return;
    };
    if !target.is_object() {
        *target = json!({});
    }
    if let Value::Object(target) = target {
        for (key, value) in patch {
            if value.is_null() {
                target.remove(key);
            } else {
                merge_patch(target.entry(key).or_insert(Value::Null), value);
            }
        }
    }
}

fn read(path: &Path) -> io::Result<Map<String, Value>> {
    match serde_json::from_slice(&std::fs::read(path)?)? {
        Value::Object(sections) => Ok(sections),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "not a JSON object")),
    }
}

/// The file is either the old or the new one, also after a power failure.
fn replace_file(path: &Path, text: &str) -> io::Result<()> {
    let mut new = path.as_os_str().to_owned();
    new.push(".tmp");
    let mut file = std::fs::File::create(&new)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&new, path)
}

impl Settings {
    pub fn new(path: PathBuf) -> Self {
        Self { path, state: Mutex::default(), saving: Mutex::default(), listeners: Mutex::default() }
    }

    pub fn register_defaults(&self, section: &str, defaults: Value) {
        let mut state = lock(&self.state);
        let value = conform(&defaults, state.values.get(section).unwrap_or(&Value::Null));
        state.values.insert(section.into(), value);
        state.defaults.insert(section.into(), defaults);
    }

    /// Reads the file.
    pub fn load(&self) {
        let sections = match read(&self.path) {
            Ok(sections) => sections,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                log::info!("settings: no file yet: the defaults");
                return;
            }
            Err(e) => {
                log::error!("settings: can't read {} ({e}): the defaults", self.path.display());
                let mut bad = self.path.as_os_str().to_owned();
                bad.push(".bad");
                let _ = std::fs::copy(&self.path, bad);
                return;
            }
        };
        let mut state = lock(&self.state);
        for (section, value) in sections {
            let value = match state.defaults.get(&section) {
                Some(defaults) => conform(defaults, &value),
                None => value,
            };
            state.values.insert(section, value);
        }
    }

    pub fn save(&self) {
        let _saving = lock(&self.saving);
        let text = {
            let state = lock(&self.state);
            serde_json::to_string_pretty(&state.values)
        };
        let result = text.map_err(io::Error::from).and_then(|text| replace_file(&self.path, &text));
        if let Err(e) = result {
            log::error!("settings: can't save {}: {e}", self.path.display());
        }
    }

    /// Null if there is no such section.
    pub fn get(&self, section: &str) -> Value {
        lock(&self.state).values.get(section).cloned().unwrap_or_default()
    }

    pub fn get_all(&self) -> Map<String, Value> {
        lock(&self.state).values.clone()
    }

    /// Changes values of a section, saves it and tells the listeners. None: no such section.
    pub fn patch(&self, section: &str, patch: &Value) -> Option<Value> {
        let (value, changed) = {
            let mut state = lock(&self.state);
            let mut merged = state.values.get(section).cloned().unwrap_or_default();
            merge_patch(&mut merged, patch);
            let value = conform(state.defaults.get(section)?, &merged);
            let previous = state.values.insert(section.into(), value.clone());
            (value.clone(), previous != Some(value))
        };
        if changed {
            self.save();
            for listener in lock(&self.listeners).iter() {
                listener(section, &value);
            }
        }
        Some(value)
    }

    /// For sections without defaults.
    pub fn set(&self, section: &str, value: Value) {
        if lock(&self.state).values.insert(section.into(), value.clone()) != Some(value) {
            self.save();
        }
    }

    /// The listener is called after each change by [`Self::patch`]. It must not change settings.
    pub fn subscribe(&self, listener: impl Fn(&str, &Value) + Send + Sync + 'static) {
        lock(&self.listeners).push(Box::new(listener));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering::*};
    use tapline_ipc::edition::back_up;

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("tapline-{name}-{}.json", std::process::id()))
    }

    fn obs() -> Value {
        json!({ "gainDb": -6.0, "limiter": true, "enabled": true })
    }

    #[test]
    fn defaults_fill_missing_and_wrong_types() {
        let path = temp("settings");
        let text = r#"{ "obs": { "gainDb": "loud", "limiter": false, "extra": 1 }, "other": [1,2] }"#;
        std::fs::write(&path, text).unwrap();
        let settings = Settings::new(path.clone());
        settings.register_defaults("obs", obs());
        settings.load();
        assert_eq!(settings.get("obs"), json!({ "gainDb": -6.0, "limiter": false, "enabled": true }));
        assert_eq!(settings.get("other"), json!([1, 2]));

        let notified = Arc::new(AtomicU32::new(0));
        settings.subscribe({
            let notified = notified.clone();
            move |section, _| {
                assert_eq!(section, "obs");
                notified.fetch_add(1, Relaxed);
            }
        });
        for _ in 0..2 {
            let value = settings.patch("obs", &json!({ "gainDb": 3, "bogus": true })).unwrap();
            assert_eq!(value, json!({ "gainDb": 3, "limiter": false, "enabled": true }));
        }
        assert_eq!(notified.load(Relaxed), 1);
        assert_eq!(settings.patch("nothing", &json!({})), None);

        let again = Settings::new(path.clone());
        again.register_defaults("obs", obs());
        again.load();
        assert_eq!(again.get("obs")["gainDb"], 3);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn keeps_the_settings_of_the_earlier_version() {
        let path = temp("earlier");
        let backup = path.with_extension("json.before-rust");
        let _ = std::fs::remove_file(&backup);
        assert!(!back_up(&path).unwrap());
        let text = r#"{ "obs": { "gainDb": 1 }, "updates": { "auto": true } }"#;
        std::fs::write(&path, text).unwrap();
        assert!(back_up(&path).unwrap());
        let settings = Settings::new(path.clone());
        settings.register_defaults("obs", obs());
        settings.load();
        settings.patch("obs", &json!({ "gainDb": 2 }));
        // (only the first time)
        assert!(!back_up(&path).unwrap());
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), text);
        // what only the earlier version knows stays for it
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!((&saved["obs"]["gainDb"], &saved["updates"]["auto"]), (&json!(2), &json!(true)));

        // a damaged file is kept aside
        std::fs::write(&path, "{ nonsense").unwrap();
        let settings = Settings::new(path.clone());
        settings.register_defaults("obs", obs());
        settings.load();
        assert_eq!(settings.get("obs")["gainDb"], -6.0);
        let bad = path.with_extension("json.bad");
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), "{ nonsense");
        for file in [path, backup, bad] {
            std::fs::remove_file(file).unwrap();
        }
    }

    /// The test version which could send had sections of its own.
    #[test]
    fn ignores_what_the_sending_left() {
        let path = temp("sending");
        let text = json!({
            "receivers": [{ "id": "abc", "name": "PC", "homeControllers": "x" }],
            "video": { "enabled": false },
            "sending": { "latencyMs": 2000, "mutePc": true },
            "speakers": { "paired": { "a": { "id": "a", "key": [1, 2] } }, "muted": { "device": null } },
        });
        std::fs::write(&path, text.to_string()).unwrap();
        let settings = Settings::new(path.clone());
        settings.register_defaults("video", json!({ "enabled": true }));
        settings.load();
        assert_eq!(
            (&settings.get("video")["enabled"], &settings.get("receivers")),
            (&json!(false), &text["receivers"])
        );
        settings.patch("video", &json!({ "enabled": true }));
        let saved: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!((&saved["receivers"], &saved["speakers"]), (&text["receivers"], &text["speakers"]));
        assert_eq!(saved["video"]["enabled"], true);
    }

    #[test]
    fn patches() {
        let mut value = json!({ "a": 1, "b": { "c": 2, "d": 3 } });
        merge_patch(&mut value, &json!({ "a": null, "b": { "c": 4 }, "e": { "f": null, "g": 5 } }));
        assert_eq!(value, json!({ "b": { "c": 4, "d": 3 }, "e": { "g": 5 } }));
    }
}
