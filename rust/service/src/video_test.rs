//! The video experiment (`--video-test`): one receiver for music, the screen of a phone and the videos of apps, and a
//! log of what a sender does. The sound plays on the default device, the pictures are shown in one window (with
//! the feature "screen-window"). It uses none of the files of the installed Tapline: everything is in the
//! folder it is given.

use crate::receiver::{identity_from_text, identity_to_text, maker_and_model};
use serde_json::Value;
use std::fs::File;
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering::*};
use std::sync::mpsc::{RecvTimeoutError, channel};
use std::thread::JoinHandle;
use std::time::Duration;
use tapline_engine::airplay2::home::Controller;
use tapline_engine::airplay2::playback::volume_to_gain;
use tapline_engine::dmap::TrackInfo;
use tapline_engine::output::pipe::AudioPipe;
use tapline_engine::output::wasapi::{OutputContext, OutputSettings, RefusedDevices, play};
use tapline_engine::receiver::{Cover, Identity, Receiver, ReceiverConfig, ReceiverEvents, Remote};
use tapline_engine::session::AudioHost;
use tapline_engine::video::describe::safe_text;
use tapline_engine::video::log::TestLog;
use tapline_engine::video::screen::ScreenHost;
use tapline_engine::video::stream::VideoHost;
use tapline_engine::video::{PROFILES, VideoConfig};
use windows::Win32::System::SystemInformation::GetLocalTime;

const IDENTITIES: &str = "identities.json";
/// as the service at the first start
const START_VOLUME: i64 = -20_000;

/// Plays, and writes down what happens.
struct Player {
    name: &'static str,
    log: Arc<TestLog>,
    volume: AtomicI64,
    refused: Arc<RefusedDevices>,
}

impl AudioHost for Player {
    fn speaker_gain(&self) -> f32 {
        volume_to_gain(self.volume.load(Relaxed))
    }

    fn on_pcm(&self, _: &[f32], _: u32, _: i64) {}

    fn on_flush(&self) {}

    fn play(&self, pipe: Arc<AudioPipe>) -> io::Result<JoinHandle<()>> {
        self.log.line(self.name, "MUSIC: the playback begins");
        play(
            pipe,
            OutputContext { settings: Arc::new(OutputSettings::default), refused: self.refused.clone() },
        )
    }
}

impl ReceiverEvents for Player {
    fn published(&self, result: io::Result<()>) {
        let text = match result {
            Ok(()) => "announced in the network".into(),
            Err(e) => format!("CAN'T BE ANNOUNCED in the network: {e}"),
        };
        self.log.line(self.name, &text);
    }

    // (what is played stays private)
    fn track_changed(&self, _: TrackInfo) {}
    fn cover_changed(&self, _: Option<Cover>) {}
    fn remote_changed(&self, _: Option<&Remote>) {}
    fn home_changed(&self, _: Vec<Controller>) {
        self.log.line(self.name, "the Apple Home has changed (only for this run)");
    }

    fn volume_changed(&self, milli_db: i64) {
        self.volume.store(milli_db, Relaxed);
    }
}

/// The messages of the engine: those about the playback, and the problems.
struct EngineMessages(Arc<TestLog>);

/// None: it stays out of the log. Names of devices and senders come in quotes.
fn engine_message(level: log::Level, text: &str) -> Option<String> {
    let is_open = text.starts_with("AirPlay2: ") || text.starts_with("Audio: ");
    if level > log::Level::Warn && !(level == log::Level::Info && is_open) {
        return None;
    }
    // (not the apostrophe in "can't")
    let letters: Vec<char> = text.chars().collect();
    let is_letter = |at: Option<usize>| at.and_then(|at| letters.get(at)).is_some_and(|c| c.is_alphabetic());
    let marked = letters.iter().enumerate().map(|(i, c)| match c {
        '\'' if is_letter(i.checked_sub(1)) && is_letter(Some(i + 1)) => '\'',
        '\'' => '\0',
        c => *c,
    });
    let text: String = marked.collect();
    let parts = text.split('\0').enumerate().map(|(i, part)| if i % 2 == 0 { part } else { "(name)" });
    let mark = if level <= log::Level::Warn { "PROBLEM: " } else { "" };
    Some(format!("{mark}{}", safe_text(&parts.collect::<String>(), 600)))
}

impl log::Log for EngineMessages {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Info
    }

    fn log(&self, record: &log::Record) {
        if let Some(text) = engine_message(record.level(), &record.args().to_string()) {
            self.0.line("engine", &text);
        }
    }

    fn flush(&self) {}
}

/// Into the file and the console.
struct Both(File);

impl Write for Both {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // (the test goes on without a console)
        let _ = io::stdout().write_all(data);
        self.0.write_all(data)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// The window for the screen of a phone and the videos of apps.
#[cfg(feature = "screen-window")]
mod shown {
    use std::sync::Arc;
    use std::time::Instant;
    use tapline_engine::video::log::Reporter;
    use tapline_engine::video::log::TestLog;
    use tapline_engine::video::screen::{ScreenHost, ScreenSink};
    use tapline_engine::video::stream::{self, Stream, VideoHost, VideoPlayer};
    use tapline_screen::player::{self, Player, Source};
    use tapline_screen::stage::Stage;
    use tapline_screen::{Log, Screen};

    pub struct Windows(Stage);

    impl Windows {
        pub fn new(title: &str, log: Arc<TestLog>) -> std::io::Result<Self> {
            Stage::new(title.into(), Arc::new(move |text| log.line("window", &text))).map(Self)
        }
    }

    fn log_to(reporter: &Reporter, kind: &'static str) -> Log {
        let reporter = reporter.clone();
        Arc::new(move |text: String| reporter.say(format!("{kind}: {text}")))
    }

    struct Parts(Arc<Stream>);

    impl Source for Parts {
        fn first(&self) -> Result<(String, Vec<u8>), String> {
            self.0.first()
        }

        fn get(&self, address: &str) -> Option<Vec<u8>> {
            self.0.get(address)
        }

        fn at(&self, seconds: f64) {
            self.0.at(seconds);
        }

        fn end(&self) {
            self.0.end();
        }
    }

    struct Played(Player);

    impl VideoPlayer for Played {
        fn set_rate(&self, rate: f64) {
            self.0.set_rate(rate);
        }

        fn seek(&self, seconds: f64) {
            self.0.seek(seconds);
        }

        fn set_volume(&self, volume: f64) {
            self.0.set_volume(volume);
        }

        fn status(&self) -> stream::Status {
            let status = self.0.status();
            stream::Status {
                phase: match status.phase {
                    player::Phase::Opening => stream::Phase::Opening,
                    player::Phase::Ready => stream::Phase::Ready,
                    player::Phase::Ended => stream::Phase::Ended,
                    player::Phase::Failed(_) => stream::Phase::Failed,
                    player::Phase::Closed => stream::Phase::Closed,
                },
                position: status.position,
                duration: status.duration,
                is_waiting: status.is_waiting,
            }
        }
    }

    impl VideoHost for Windows {
        fn open(
            &self,
            reporter: &Reporter,
            stream: Arc<Stream>,
            start: stream::Start,
        ) -> Option<Box<dyn VideoPlayer>> {
            let start = player::Start { position: start.position, rate: start.rate, volume: start.volume };
            match Player::open(&self.0, Arc::new(Parts(stream)), &start, log_to(reporter, "VIDEO")) {
                Ok(player) => Some(Box::new(Played(player))),
                Err(e) => {
                    reporter.say(format!("PROBLEM: no thread for the video: {e}"));
                    None
                }
            }
        }
    }

    struct Shown(Screen, Reporter);

    impl ScreenHost for Windows {
        fn open(&self, reporter: &Reporter) -> Option<Box<dyn ScreenSink>> {
            match Screen::open(&self.0, log_to(reporter, "PICTURE")) {
                Ok(screen) => Some(Box::new(Shown(screen, reporter.clone()))),
                Err(e) => {
                    reporter.say(format!("PROBLEM: no thread for the picture: {e}"));
                    None
                }
            }
        }
    }

    impl ScreenSink for Shown {
        fn format(&mut self, data: &[u8]) {
            if !self.0.set_format(data) {
                self.1.say("PICTURE: a format that can't be shown");
            }
        }

        fn frame(&mut self, data: Vec<u8>, arrived: Instant) {
            self.0.frame(data, arrived);
        }
    }
}

type Hosts = (Option<Arc<dyn ScreenHost>>, Option<Arc<dyn VideoHost>>);

fn hosts(title: &str, log: &Arc<TestLog>) -> io::Result<Hosts> {
    #[cfg(feature = "screen-window")]
    {
        let windows = Arc::new(shown::Windows::new(title, log.clone())?);
        Ok((Some(windows.clone()), Some(windows)))
    }
    #[cfg(not(feature = "screen-window"))]
    {
        let _ = (title, log);
        Ok((None, None))
    }
}

/// The same receivers at each run: a phone knows them again.
fn identities(folder: &Path) -> io::Result<Vec<Identity>> {
    let path = folder.join(IDENTITIES);
    let known: Vec<Value> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let identity = |i: usize| known.get(i).and_then(|value| identity_from_text(value.as_str()?));
    let identities: Vec<Identity> =
        (0..PROFILES.len()).map(|i| identity(i).unwrap_or_else(Identity::generate)).collect();
    let texts: Vec<Value> = identities.iter().map(|identity| identity_to_text(identity).into()).collect();
    std::fs::write(path, Value::from(texts).to_string())?;
    Ok(identities)
}

fn set_bits(mask: u64) -> String {
    (0..64).filter(|bit| mask >> bit & 1 != 0).map(|bit| bit.to_string()).collect::<Vec<_>>().join(",")
}

/// Runs until Enter, Ctrl+C or the end of the time.
/// `test_server`: see [`VideoConfig`].
pub fn run(folder: &Path, for_time: Option<Duration>, test_server: Option<String>) -> io::Result<()> {
    // (the identities have keys: not next to the log, which is for others)
    let logs = folder.join("log");
    std::fs::create_dir_all(&logs)?;
    // SAFETY: no requirements
    let now = unsafe { GetLocalTime() };
    let name = format!(
        "Tapline video test {}-{:02}-{:02} {:02}-{:02}-{:02}.log",
        now.wYear, now.wMonth, now.wDay, now.wHour, now.wMinute, now.wSecond
    );
    let log = TestLog::new(Box::new(Both(File::create(logs.join(&name))?)));
    if log::set_boxed_logger(Box::new(EngineMessages(log.clone()))).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    let (stop, stopped) = channel();
    ctrlc::set_handler({
        let stop = stop.clone();
        move || {
            let _ = stop.send("Ctrl+C");
        }
    })
    .map_err(io::Error::other)?;

    let commit = option_env!("TAPLINE_COMMIT").unwrap_or("not told");
    log.line("test", &format!("Tapline {} video test, commit {commit}", env!("CARGO_PKG_VERSION")));
    log.line("test", "The times are seconds since the start. Names, addresses, ids and keys are left out.");
    let (manufacturer, model) = maker_and_model(&Value::Null);
    let mut receivers = Vec::new();
    for (profile, identity) in PROFILES.iter().zip(identities(folder)?) {
        let player = Arc::new(Player {
            name: profile.name,
            log: log.clone(),
            volume: AtomicI64::new(START_VOLUME),
            refused: Arc::default(),
        });
        let (screen, video_player) = hosts(profile.name, &log)?;
        let config = ReceiverConfig {
            name: profile.name.into(),
            identity,
            manufacturer: manufacturer.into(),
            // (the comparison has to be what is known to work, so also UxPlay's model; the others are Tapline's)
            model: if profile.legacy { "AppleTV3,2" } else { model }.into(),
            airplay1: true,
            airplay2: true,
            password: String::new(),
            home: profile.home.then(Vec::new),
            relay: false,
            video: Some(VideoConfig {
                features: profile.features,
                legacy: profile.legacy,
                log: log.clone(),
                screen,
                player: video_player,
                test_server: test_server.clone(),
            }),
        };
        let receiver = Receiver::start(config, player, START_VOLUME)?;
        // (as Receiver::start announces it: with a home there is one more)
        let features = profile.features | if profile.home { 1 << 46 } else { 0 };
        let kind = if profile.legacy { "the old way, " } else { "" };
        let text = format!("{kind}port {}, features {features:#x}: {}", receiver.port(), set_bits(features));
        log.line(profile.name, &text);
        receivers.push(receiver);
    }
    println!("\r\nThe receiver \"Tapline Video\" is running. PRESS ENTER HERE to end the test.\r\n");
    std::thread::spawn(move || {
        // (0: there is no console to type in)
        if matches!(io::stdin().lock().read_line(&mut String::new()), Ok(1..)) {
            let _ = stop.send("Enter");
        }
        // keeps the channel open
        std::thread::park();
    });
    let reason = match for_time {
        None => stopped.recv().unwrap_or("?"),
        Some(time) => match stopped.recv_timeout(time) {
            Err(RecvTimeoutError::Timeout) => "the time is over",
            other => other.unwrap_or("?"),
        },
    };
    log.line("test", &format!("the test ends ({reason})"));
    drop(receivers);
    log.line("test", "ended");
    println!("\r\nThe log: {}", logs.join(name).display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use log::Level;

    #[test]
    fn messages_without_names() {
        let text = engine_message(
            Level::Info,
            "AirPlay2: Buffered stream set up (ALAC, 44100 Hz) for 192.168.1.20 follows 0011223344556677",
        );
        assert_eq!(
            text.unwrap(),
            "AirPlay2: Buffered stream set up (ALAC, 44100 Hz) for (address) follows (id)"
        );
        let text = engine_message(Level::Warn, "Audio: 'Kitchen (USB)' failed (x), reopening");
        assert_eq!(text.unwrap(), "PROBLEM: Audio: (name) failed (x), reopening");
        let text = engine_message(Level::Warn, "Audio: can't open 'Anna's speaker'");
        assert_eq!(text.unwrap(), "PROBLEM: Audio: can't open (name)");
        assert_eq!(engine_message(Level::Info, "RTSP: SETUP on connection 1"), None);
        assert_eq!(engine_message(Level::Debug, "AirPlay2: x"), None);
        assert_eq!(set_bits(0x81), "0,7");
    }

    #[test]
    fn identities_stay() {
        let folder = std::env::temp_dir().join(format!("tapline-video-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let ids = |list: Vec<Identity>| list.iter().map(Identity::device_id).collect::<Vec<_>>();
        let first = ids(identities(&folder).unwrap());
        assert_eq!(ids(identities(&folder).unwrap()), first);
        std::fs::write(folder.join(IDENTITIES), "damaged").unwrap();
        let other = ids(identities(&folder).unwrap());
        assert!(other.len() == PROFILES.len() && other != first);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
