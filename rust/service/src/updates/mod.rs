//! Updates of Tapline: looks for releases, downloads them with their signature, checks that, and has them
//! installed while nothing plays.
//!
//! The service's own account may not install anything: that's for the service "TaplineUpdate" (see
//! [`installer`]), which runs only for that and checks everything again. Test builds have no updates
//! (see [`tapline_ipc::edition`]): then this only answers the app.

pub mod installer;
mod signature;

use crate::{network, paths};
use serde_json::{Map, Value, json};
use signature::{RELEASE_KEY, SIGNATURE, SUMS, installer_name, verify_release};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;
use tapline_ipc::edition::{UPDATES, VERSION};
use tapline_ipc::{FAILED, RpcError, RpcServer};

// (up to 0.4.1 it was git.szehner.com/claude/tapline: those copies find their way here from there)
const SERVER: &str = "https://github.com/";
const RELEASES: &str = "https://github.com/bakedleo/Tapline/releases";
const RELEASES_API: &str = "https://api.github.com/repos/bakedleo/Tapline/releases?per_page=20";
const NOT_SUPPORTED: &str =
    "This test version doesn't update itself. To go back, uninstall Tapline (the settings stay) and run the old installer";

const MAX_DOWNLOAD: u64 = 512 << 20;
const DAY: i64 = 86_400;
/// Between two checks; the first one is at the start.
const CHECK_EVERY: i64 = 6 * 3600;
const RETRY_AFTER_ERROR: i64 = 3600;
const INSTALL_TIMEOUT: i64 = 15 * 60;

// What the user reads when something goes wrong; the log has the technical message.
const UNREACHABLE: &str = "GitHub can't be reached. Tapline tries again later.";
const REJECTED: &str = "The download failed its checks and was thrown away.";
const NOT_INSTALLED: &str = "The update could not be installed. The logs say why (About, Logs).";
const NONE_KEPT: &str = "No earlier version is kept.";

pub fn defaults() -> Value {
    // check: never, or anything else for on ("daily", and "weekly" of older versions); mode: install (when nothing
    // plays), or anything else to ask first ("ask", and "notify" of older versions); channel: prerelease, stable (stable
    // only takes releases without the mark "prerelease"; every copy has saved "prerelease", chosen or not); betas:
    // also versions to try out, as "1.2.0-beta.1"
    json!({ "check": "daily", "mode": "install", "channel": "prerelease", "betas": false })
}

/// In the order of releases: the last number is that of the beta, and the final version comes after all of them.
type Version = ([u32; 4], u32);
const FINAL: u32 = u32::MAX;

/// "1.2.0" or "1.2.0-beta.3", and None for anything else: it becomes part of file names.
fn parse_version(text: &str) -> Option<Version> {
    let number = |part: &str| part.parse::<u32>().ok().filter(|_| part.bytes().all(|b| b.is_ascii_digit()));
    let (numbers, beta) = match text.split_once("-beta.") {
        Some((numbers, beta)) => (numbers, number(beta).filter(|beta| *beta < FINAL)?),
        None => (text, FINAL),
    };
    let mut version = [0; 4];
    let parts: Vec<_> = numbers.split('.').collect();
    if parts.len() > version.len() {
        return None;
    }
    for (part, place) in parts.into_iter().zip(&mut version) {
        *place = number(part)?;
    }
    Some((version, beta))
}

fn is_beta(version: &str) -> bool {
    parse_version(version).is_some_and(|(_, beta)| beta != FINAL)
}

fn is_newer(version: &str, than: &str) -> bool {
    // (a test version with another name, as "1.2.0-test": 1.2.0 is newer)
    let other = || Some((parse_version(than.split_once('-')?.0)?.0, 0));
    parse_version(version).is_some_and(|version| Some(version) > parse_version(than).or_else(other))
}

/// The version of the installer in a folder.
fn version_in(folder: &Path) -> Option<String> {
    std::fs::read_dir(folder).ok()?.flatten().find_map(|entry| {
        let name = entry.file_name().into_string().ok()?;
        let version = name.strip_prefix("Tapline-")?.strip_suffix("-x64-setup.exe")?;
        parse_version(version).map(|_| version.to_owned())
    })
}

fn read_json(file: &Path) -> Value {
    std::fs::read(file).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default()
}

fn write_json(file: &Path, value: &Value) -> io::Result<()> {
    let new = file.with_extension("tmp");
    std::fs::write(&new, format!("{value:#}"))?;
    std::fs::rename(new, file)
}

#[derive(Clone)]
struct Places {
    /// The service's own: what it found and downloaded, and what it asks the installer for.
    folder: PathBuf,
    /// The installer's own, which only administrators can change: the kept installers and the result.
    secure: PathBuf,
}

impl Places {
    fn new() -> Self {
        Self {
            folder: paths::data_dir().join("updates"),
            secure: paths::program_data().join("TaplineUpdate"),
        }
    }

    fn pending(&self) -> PathBuf {
        self.folder.join("pending")
    }

    fn state(&self) -> PathBuf {
        self.folder.join("state.json")
    }

    fn request(&self) -> PathBuf {
        self.folder.join("request.json")
    }

    /// Where the kept installers are: of the installed version, and of the one before.
    fn current(&self) -> PathBuf {
        self.secure.join("current")
    }

    fn previous(&self) -> PathBuf {
        self.secure.join("previous")
    }

    fn result(&self) -> PathBuf {
        self.secure.join("result.json")
    }

    /// What came of the last installation (0.1.x has it among the service's files).
    fn last_result(&self) -> Value {
        let results = [read_json(&self.result()), read_json(&self.folder.join("result.json"))];
        let time = |result: &Value| result["time"].as_i64().unwrap_or(-1);
        let [new, old] = results;
        if time(&new) >= time(&old) { new } else { old }
    }
}

/// Writes what is at an address into the other one.
type Get = Box<dyn Fn(&str, &mut dyn Write) -> io::Result<()> + Send + Sync>;

/// What the updater needs from outside.
struct World {
    places: Places,
    version: String,
    key: String,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
    settings: Box<dyn Fn() -> Value + Send + Sync>,
    /// Something plays, or OBS is live.
    is_busy: Box<dyn Fn() -> bool + Send + Sync>,
    get: Get,
    start_installer: Box<dyn Fn() -> io::Result<()> + Send + Sync>,
    notify: Box<dyn Fn(&Value) + Send + Sync>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
enum Phase {
    #[default]
    Idle,
    Checking,
    Available,
    Downloading,
    /// Downloaded and verified.
    Ready,
    /// Is installed when nothing plays.
    Waiting,
    Installing,
    /// Not what was signed.
    Failed,
    Error,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Checking => "checking",
            Self::Available => "available",
            Self::Downloading => "downloading",
            Self::Ready => "ready",
            Self::Waiting => "waiting",
            Self::Installing => "installing",
            Self::Failed => "failed",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Default, PartialEq, Debug)]
struct Release {
    version: String,
    notes: String,
    page: String,
    /// addresses by name
    assets: Map<String, Value>,
}

#[derive(Default)]
struct State {
    is_woken: bool,
    /// Since the start.
    has_checked: bool,
    phase: Phase,
    error: String,
    latest: Option<Release>,
    last_check: i64,
    /// Was left for the one before: isn't offered again.
    skip: String,
    /// An installer that never came to its end: version and time.
    unfinished: Option<(String, i64)>,
    installing_since: i64,
    retry_at: i64,
    check_asked: bool,
    /// Somebody has looked for the update themselves ("Check Now"), and decides when it's installed. Until the
    /// next check that is due by itself.
    is_held: bool,
    install_asked: bool,
    rollback_asked: bool,
    /// The setting, when it was last looked at.
    betas: Option<bool>,
}

struct Shared {
    world: World,
    state: Mutex<State>,
    wake: Condvar,
    stop: AtomicBool,
    /// Seconds: not all receivers ask at the same moment.
    jitter: i64,
}

/// The settings that say which releases are meant for this copy.
#[derive(Clone, Copy)]
struct Wanted {
    prereleases: bool,
    betas: bool,
}

/// The newest release that this version can be updated to.
fn pick_release(releases: &Value, current: &str, skip: &str, wanted: Wanted) -> Option<Release> {
    let mut best: Option<Release> = None;
    for release in releases.as_array().into_iter().flatten() {
        let version = release["tag_name"].as_str().unwrap_or_default().trim_start_matches(['v', 'V']);
        // (the number makes it a beta: the mark alone was on every release before 0.4.0)
        let is_wanted =
            if is_beta(version) { wanted.betas } else { wanted.prereleases || release["prerelease"] != true };
        if release["draft"] == true || !is_wanted {
            continue;
        }
        let text = |key: &str| release[key].as_str().unwrap_or_default().to_owned();
        let assets: Map<_, _> = release["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|asset| Some((asset["name"].as_str()?.into(), asset["browser_download_url"].clone())))
            .collect();
        // only signed ones
        let is_complete =
            [&installer_name(version), SUMS, SIGNATURE].iter().all(|name| assets.contains_key(*name));
        let than = best.as_ref().map_or(current, |best| &best.version);
        if is_complete
            && is_newer(version, than)
            && (parse_version(skip).is_none() || is_newer(version, skip))
        {
            best = Some(Release {
                version: version.into(),
                notes: text("body"),
                page: text("html_url"),
                assets,
            });
        }
    }
    best
}

/// Less than a day ago, installing this version went wrong. It isn't tried again by itself: a broken update would
/// restart the service over and over.
fn has_failed_lately(result: &Value, version: &str, now: i64) -> bool {
    let time = result["time"].as_i64().unwrap_or(0);
    result["ok"] == false && result["failedVersion"] == version && (0..DAY).contains(&(now - time))
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn status(&self) -> Value {
        let state = self.state();
        let latest = state.latest.clone().unwrap_or_default();
        let (version, current) = (&latest.version, &self.world.version);
        let text = match state.phase {
            Phase::Idle if state.last_check == 0 => "Not checked yet.".into(),
            Phase::Idle => "Up to date.".into(),
            Phase::Checking => "Checking…".into(),
            Phase::Downloading if state.install_asked => {
                "Downloading the update. Tapline restarts when it is done.".into()
            }
            Phase::Downloading => "Downloading the update.".into(),
            Phase::Ready => format!("Version {version} is downloaded and checked. You have {current}."),
            Phase::Available => format!("Version {version} is available. You have {current}."),
            Phase::Waiting if version.is_empty() => {
                "The previous version is ready. It installs when nothing is playing.".into()
            }
            Phase::Waiting => format!("Version {version} is ready. It installs when nothing is playing."),
            Phase::Installing if version.is_empty() => {
                "Installing the previous version. Tapline restarts when it is done.".into()
            }
            Phase::Installing => format!("Installing version {version}. Tapline restarts when it is done."),
            Phase::Failed | Phase::Error => state.error.clone(),
        };
        json!({
            "supported": true,
            "state": state.phase.name(),
            "text": text,
            "current": current,
            "latest": version,
            "notes": latest.notes,
            "page": if latest.page.starts_with(SERVER) { &latest.page } else { RELEASES },
            "error": state.error,
            "lastCheck": state.last_check,
            "verified": matches!(state.phase, Phase::Ready | Phase::Waiting | Phase::Installing),
            "previousVersion": version_in(&self.world.places.previous()).unwrap_or_default(),
            "lastResult": self.world.places.last_result(),
        })
    }

    fn save(&self) {
        let text = {
            let state = self.state();
            let latest = state.latest.clone().unwrap_or_default();
            let (failed, time) = state.unfinished.clone().unwrap_or_default();
            json!({
                "lastCheck": state.last_check, "latest": latest.version, "notes": latest.notes, "page": latest.page,
                "assets": latest.assets, "held": state.is_held, "skip": state.skip, "unfinished": failed, "unfinishedTime": time,
            })
        };
        if let Err(e) = write_json(&self.world.places.state(), &text) {
            log::warn!("updates: can't save the state: {e}");
        }
    }

    fn load(&self) {
        let saved = read_json(&self.world.places.state());
        let text = |key: &str| saved[key].as_str().unwrap_or_default().to_owned();
        let latest = Release {
            version: text("latest"),
            notes: text("notes"),
            page: text("page"),
            assets: saved["assets"].as_object().cloned().unwrap_or_default(),
        };
        // (else it has been installed meanwhile)
        let latest = Some(latest).filter(|latest| is_newer(&latest.version, &self.world.version));
        let phase = latest.as_ref().map_or(Phase::Idle, |latest| self.downloaded(&latest.version));
        let mut state = self.state();
        state.last_check = saved["lastCheck"].as_i64().unwrap_or(0);
        state.skip = text("skip");
        state.is_held = saved["held"] == true;
        state.unfinished = Some((text("unfinished"), saved["unfinishedTime"].as_i64().unwrap_or(0)))
            .filter(|(v, _)| !v.is_empty());
        state.latest = latest;
        state.phase = phase;
    }

    /// Ready, if this version was downloaded before.
    fn downloaded(&self, version: &str) -> Phase {
        match verify_release(&self.world.key, &self.world.places.pending(), version) {
            Ok(()) => Phase::Ready,
            Err(_) => Phase::Available,
        }
    }

    fn set(&self, phase: Phase, error: &str) {
        {
            let mut state = self.state();
            state.phase = phase;
            state.error = error.into();
        }
        self.save();
        (self.world.notify)(&self.status());
    }

    /// What the user has asked for is over then; the check is tried again later. `error` is for the user, `details` for the log.
    fn fail(&self, phase: Phase, error: &str, details: &str) {
        log::error!("updates: {details}");
        {
            let mut state = self.state();
            state.install_asked = false;
            state.retry_at = (self.world.now)() + RETRY_AFTER_ERROR;
        }
        self.set(phase, error);
    }

    fn run(&self) {
        // (after the start, which is more urgent)
        let mut wait = Duration::from_secs(2);
        while !self.stop.load(Relaxed) {
            let state = self.state();
            let (mut state, _) = self
                .wake
                .wait_timeout_while(state, wait, |state| !state.is_woken && !self.stop.load(Relaxed))
                .unwrap_or_else(PoisonError::into_inner);
            state.is_woken = false;
            drop(state);
            if !self.stop.load(Relaxed) {
                self.step();
            }
            wait = Duration::from_secs(30);
        }
    }

    fn step(&self) {
        let settings = (self.world.settings)();
        let (check, mode) = (settings["check"].as_str(), settings["mode"].as_str());
        let now = (self.world.now)();
        let (phase, installing_since, rollback) = {
            let state = self.state();
            (state.phase, state.installing_since, state.rollback_asked)
        };
        if phase == Phase::Installing {
            // (it ends this service when it does something)
            if now - installing_since > INSTALL_TIMEOUT {
                let mut state = self.state();
                state.unfinished = state.latest.as_ref().map(|latest| (latest.version.clone(), now));
                drop(state);
                self.fail(Phase::Error, NOT_INSTALLED, "the installer did not finish");
            }
            return;
        }
        if rollback {
            if (self.world.is_busy)() {
                if phase != Phase::Waiting {
                    self.set(Phase::Waiting, "");
                }
            } else {
                self.state().rollback_asked = false;
                match version_in(&self.world.places.previous()) {
                    Some(version) => self.install("rollback", &version),
                    None => self.fail(Phase::Error, NONE_KEPT, "no earlier version is kept"),
                }
            }
            return;
        }
        let betas = settings["betas"] == true;
        let (is_changed, is_unwanted) = {
            let mut state = self.state();
            let is_unwanted = !betas && state.latest.as_ref().is_some_and(|latest| is_beta(&latest.version));
            if is_unwanted {
                state.latest = None;
                state.install_asked = false;
            }
            (state.betas.replace(betas).is_some_and(|before| before != betas), is_unwanted)
        };
        if is_unwanted {
            self.set(Phase::Idle, "");
        }
        let is_due = {
            let mut state = self.state();
            // (a time in the future: the clock was wrong)
            let is_old = !(0..=CHECK_EVERY + self.jitter).contains(&(now - state.last_check));
            let is_retry = state.phase == Phase::Error && now >= state.retry_at;
            let is_asked = std::mem::take(&mut state.check_asked);
            let is_first = !state.has_checked;
            let is_due = check != Some("never") && (is_first || is_old || is_retry || is_changed);
            // (trying again what somebody has asked for doesn't make it ours)
            if is_asked {
                state.is_held = true;
            } else if is_due && is_old {
                state.is_held = false;
            }
            state.has_checked |= is_asked || is_due;
            is_asked || is_due
        };
        if is_due {
            self.check(Wanted { prereleases: settings["channel"] != "stable", betas });
        }
        let (phase, latest, asked) = {
            let state = self.state();
            (state.phase, state.latest.clone(), state.install_asked)
        };
        let Some(latest) = latest else {
            self.state().install_asked = false;
            return;
        };
        let version = latest.version.as_str();
        let phase = match phase {
            // "Install now" after a download that failed: once more
            Phase::Error | Phase::Failed if asked => self.downloaded(version),
            phase => phase,
        };
        match phase {
            Phase::Available => {
                if !self.download(&latest) {
                    return;
                }
            }
            Phase::Ready | Phase::Waiting => {}
            _ => return,
        }
        let has_failed = has_failed_lately(&self.world.places.last_result(), version, now)
            || self
                .state()
                .unfinished
                .as_ref()
                .is_some_and(|(failed, time)| failed == version && (0..DAY).contains(&(now - time)));
        let is_held = {
            let state = self.state();
            // (or "Check Now" just now, during the check or the download)
            state.is_held || state.check_asked
        };
        if !asked && (mode != Some("install") || has_failed || is_held) {
            // (it may have been waiting for a setting that was changed)
            if self.state().phase == Phase::Waiting {
                self.set(Phase::Ready, "");
            }
            return;
        }
        if !(self.world.is_busy)() {
            self.state().install_asked = false;
            self.install("install", version);
        } else if self.state().phase != Phase::Waiting {
            self.set(Phase::Waiting, "");
        }
    }

    fn check(&self, wanted: Wanted) {
        self.set(Phase::Checking, "");
        let mut body = Vec::new();
        let found = (self.world.get)(RELEASES_API, &mut body)
            .and_then(|()| serde_json::from_slice::<Value>(&body).map_err(io::Error::from));
        self.state().last_check = (self.world.now)();
        let releases = match found {
            Ok(releases) if releases.as_array().is_some_and(|list| !list.is_empty()) => releases,
            Ok(releases) if releases.is_array() => {
                return self.fail(Phase::Error, UNREACHABLE, "there are no releases on the release page");
            }
            Ok(_) => {
                return self.fail(Phase::Error, UNREACHABLE, "the release page gave no list of releases");
            }
            Err(e) => {
                return self.fail(Phase::Error, UNREACHABLE, &format!("the release page can't be read: {e}"));
            }
        };
        let skip = self.state().skip.clone();
        let latest = pick_release(&releases, &self.world.version, &skip, wanted);
        let version = latest.as_ref().map(|latest| latest.version.clone());
        self.state().latest = latest;
        match version {
            None => {
                log::info!("updates: up to date");
                self.state().is_held = false;
                self.set(Phase::Idle, "");
            }
            Some(version) => {
                log::info!("updates: version {version} is available");
                self.set(self.downloaded(&version), "");
            }
        }
    }

    /// False if it hasn't worked.
    fn download(&self, release: &Release) -> bool {
        self.set(Phase::Downloading, "");
        let version = &release.version;
        let pending = self.world.places.pending();
        let _ = std::fs::remove_dir_all(&pending);
        if let Err(e) = std::fs::create_dir_all(&pending) {
            self.fail(Phase::Error, NOT_INSTALLED, &format!("there is no place for the download: {e}"));
            return false;
        }
        for name in [&installer_name(version), SUMS, SIGNATURE] {
            let address = release.assets[name].as_str().unwrap_or_default();
            let result = if address.starts_with(SERVER) {
                std::fs::File::create(pending.join(name)).map_err(|e| (NOT_INSTALLED, e)).and_then(|file| {
                    (self.world.get)(address, &mut Download { file, stop: &self.stop })
                        .map_err(|e| (UNREACHABLE, e))
                })
            } else {
                Err((REJECTED, io::Error::other("it isn't on the release server")))
            };
            if self.stop.load(Relaxed) {
                return false;
            }
            if let Err((error, e)) = result {
                self.fail(Phase::Error, error, &format!("the download of {name} failed: {e}"));
                return false;
            }
        }
        if let Err(e) = verify_release(&self.world.key, &pending, version) {
            let _ = std::fs::remove_dir_all(&pending);
            self.fail(Phase::Failed, REJECTED, &e);
            return false;
        }
        log::info!("updates: {version} is downloaded and verified");
        self.set(Phase::Ready, "");
        true
    }

    fn install(&self, action: &str, version: &str) {
        let request = self.world.places.request();
        let started = write_json(&request, &json!({ "action": action, "version": version }))
            .and_then(|()| (self.world.start_installer)());
        if let Err(e) = started {
            let _ = std::fs::remove_file(request);
            let details = format!("the Tapline updater service could not be started: {e}");
            return self.fail(Phase::Error, NOT_INSTALLED, &details);
        }
        log::info!("updates: {action} of {version} begins");
        self.state().installing_since = (self.world.now)();
        self.set(Phase::Installing, "");
    }

    /// Changes what is asked for, and does it now.
    fn ask(&self, change: impl FnOnce(&mut State)) -> Value {
        {
            let mut state = self.state();
            change(&mut state);
            state.is_woken = true;
        }
        self.wake.notify_all();
        self.status()
    }
}

/// A file which gets no more data when the service stops.
struct Download<'a> {
    file: std::fs::File,
    stop: &'a AtomicBool,
}

impl Write for Download<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.stop.load(Relaxed) {
            return Err(io::Error::other("Tapline stops"));
        }
        self.file.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub struct Updater {
    /// None in a build without updates.
    running: Option<(Arc<Shared>, JoinHandle<()>)>,
}

impl Updater {
    pub fn start(
        rpc: &Arc<RpcServer>,
        settings: impl Fn() -> Value + Send + Sync + 'static,
        is_busy: impl Fn() -> bool + Send + Sync + 'static,
    ) -> io::Result<Self> {
        if !UPDATES {
            register_nothing(rpc);
            return Ok(Self { running: None });
        }
        let server = Arc::downgrade(rpc);
        let places = Places::new();
        std::fs::create_dir_all(&places.folder)?;
        let world = World {
            places,
            version: VERSION.into(),
            key: RELEASE_KEY.into(),
            now: Box::new(unix_time),
            settings: Box::new(settings),
            is_busy: Box::new(is_busy),
            get: Box::new(|url, sink| match network::https_get(url, MAX_DOWNLOAD, sink)? {
                200 => Ok(()),
                status => Err(io::Error::other(format!("HTTP {status}"))),
            }),
            start_installer: Box::new(installer::start),
            notify: Box::new(move |status| {
                if let Some(rpc) = server.upgrade() {
                    rpc.broadcast("update.status", status);
                }
            }),
        };
        let shared = Arc::new(Shared::new(world));
        shared.load();
        register(rpc, &shared);
        let thread = std::thread::Builder::new().name("updates".into()).spawn({
            let shared = shared.clone();
            move || shared.run()
        })?;
        Ok(Self { running: Some((shared, thread)) })
    }

    /// Tells how it goes, for the health checks of the app.
    pub fn health(&self) -> impl Fn() -> Value + Send + Sync + 'static {
        let shared = self.running.as_ref().map(|(shared, _)| shared.clone());
        move || {
            let status = shared.as_ref().map(|shared| shared.status()).unwrap_or_default();
            let is_bad = matches!(status["state"].as_str(), Some("failed" | "error"));
            let detail = status["text"].as_str().unwrap_or(NOT_SUPPORTED);
            json!({ "id": "updates", "label": "Updates", "ok": !is_bad, "detail": detail })
        }
    }
}

impl Drop for Updater {
    fn drop(&mut self) {
        if let Some((shared, thread)) = self.running.take() {
            shared.stop.store(true, Relaxed);
            // (the lock: it is either waiting or looks at `stop` again)
            drop(shared.state());
            shared.wake.notify_all();
            let _ = thread.join();
        }
    }
}

impl Shared {
    fn new(world: World) -> Self {
        let jitter = i64::from(getrandom::u32().unwrap_or(0) % 3600);
        Self { world, state: Mutex::default(), wake: Condvar::new(), stop: AtomicBool::new(false), jitter }
    }
}

fn unix_time() -> i64 {
    std::time::UNIX_EPOCH.elapsed().map_or(0, |time| time.as_secs() as i64)
}

fn register(rpc: &RpcServer, shared: &Arc<Shared>) {
    let this = shared.clone();
    rpc.register("update.status", move |_| Ok(this.status()));
    let this = shared.clone();
    rpc.register("update.check", move |_| Ok(this.ask(|state| state.check_asked = true)));
    let this = shared.clone();
    rpc.register("update.install", move |_| {
        if this.state().latest.is_none() {
            return Err(RpcError::new(FAILED, "No update is available."));
        }
        Ok(this.ask(|state| state.install_asked = true))
    });
    let this = shared.clone();
    rpc.register("update.rollback", move |_| {
        if version_in(&this.world.places.previous()).is_none() {
            return Err(RpcError::new(FAILED, NONE_KEPT));
        }
        // the version that is left isn't offered again (a newer one is)
        let skip = this.world.version.clone();
        let status = this.ask(|state| {
            state.skip = skip;
            state.latest = None;
            state.rollback_asked = true;
        });
        this.save();
        Ok(status)
    });
}

fn register_nothing(rpc: &RpcServer) {
    rpc.register("update.status", |_| {
        Ok(json!({
            "supported": false, "state": "idle", "text": NOT_SUPPORTED, "current": VERSION, "latest": "", "notes": "",
            "page": RELEASES, "error": "", "lastCheck": 0, "verified": false, "previousVersion": "", "lastResult": {},
        }))
    });
    for method in ["update.check", "update.install", "update.rollback"] {
        rpc.register(method, |_| Err(RpcError::new(FAILED, NOT_SUPPORTED)));
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
