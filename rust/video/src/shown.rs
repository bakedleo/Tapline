//! The window for the screens and the videos, as a host for the engine.

use std::sync::Arc;
use std::time::Instant;
use tapline_engine::video::fetch::Fetcher;
use tapline_engine::video::log::{Reporter, TestLog};
use tapline_engine::video::screen::{ScreenHost, ScreenInfo, ScreenSink};
use tapline_engine::video::stream::{self, Stream, Video, VideoHost, VideoPlayer, new_session};
use tapline_screen::player::{self, Player, Source};
use tapline_screen::sound::Sink;
use tapline_screen::stage::Stage;
use tapline_screen::window::{Desk, Remote};
use tapline_screen::{Log, Screen};

fn or(name: &str, usual: &str) -> String {
    if name.is_empty() { usual } else { name }.into()
}

pub struct Windows {
    stage: Stage,
    fetcher: Arc<Fetcher>,
}

fn log_to(reporter: &Reporter, kind: &'static str) -> Log {
    let reporter = reporter.clone();
    Arc::new(move |text: String| {
        // (what they say at the end)
        let is_end = text.starts_with("video: ") || text.starts_with("picture: ");
        let text = format!("{kind}: {text}");
        if is_end { reporter.tell(text) } else { reporter.say(text) }
    })
}

struct Parts(Arc<Stream>);

impl Source for Parts {
    fn first(&self) -> Result<(String, Vec<u8>), String> {
        self.0.first()
    }

    fn get(&self, address: &str) -> Option<Vec<u8>> {
        self.0.get(address)
    }

    fn sound_list(&self, address: &str) -> Option<usize> {
        self.0.sound_list(address)
    }

    fn at(&self, seconds: f64) {
        self.0.at(seconds);
    }

    fn bandwidth(&self) -> Option<u32> {
        self.0.bandwidth()
    }

    fn seen(&self, dropped: u32, stalls: u32) {
        self.0.seen(dropped, stalls);
    }

    fn end(&self) {
        self.0.end();
    }
}

pub struct Played(Player, Arc<Stream>);

impl Played {
    /// Somebody at the PC has ended it.
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }
}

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

    fn played(&self) -> Vec<stream::Played> {
        self.1.played()
    }
}

impl Windows {
    /// `test_server`: only for tests, a place without https in this PC which counts as the internet,
    /// "http://127.0.0.1:1234".
    pub fn new(
        title: &str,
        desk: Arc<dyn Desk>,
        log: Arc<TestLog>,
        test_server: Option<String>,
    ) -> std::io::Result<Self> {
        let fetcher = Arc::new(Fetcher::new(test_server)?);
        let stage = Stage::new(
            title.into(),
            desk,
            Arc::new(move |text| log.line(log::Level::Info, "window", &text)),
        )?;
        Ok(Self { stage, fetcher })
    }

    /// `device`: the output for the sound, see [`player::Start`].
    pub fn play(
        &self,
        reporter: &Reporter,
        video: Video,
        start: stream::Start,
        device: String,
        receiver: String,
        sink: Option<Sink>,
    ) -> Option<Played> {
        let name = or(&video.name, "Video");
        let session = video.session;
        let stream = Arc::new(Stream::new(video, self.fetcher.clone(), reporter.clone()));
        let stream::Start { position, rate, volume } = start;
        let start = player::Start { position, rate, volume, name, device, receiver, session, sink };
        Player::open(&self.stage, Arc::new(Parts(stream.clone())), &start, log_to(reporter, "VIDEO"))
            .inspect_err(|e| reporter.say(format!("PROBLEM: no thread for the video: {e}")))
            .ok()
            .map(|player| Played(player, stream))
    }

    /// The window, once there is one.
    pub fn window(&self) -> Option<Remote> {
        self.stage.window()
    }

    /// For another thread: see [`Stage::failure`].
    pub fn failure(&self) -> impl Fn() -> bool + Send + use<> {
        self.stage.failure()
    }

    /// For another thread: see [`Stage::is_left`].
    pub fn is_left(&self) -> impl Fn() -> bool + Send + use<> {
        self.stage.is_left()
    }

    /// The same for another thread.
    pub fn remote(&self) -> impl Fn() -> Option<Remote> + Send + use<> {
        self.stage.remote()
    }

    pub fn show(&self, reporter: &Reporter, name: &str, receiver: &str, session: u32) -> Option<Shown> {
        Screen::open(
            &self.stage,
            &or(name, "Screen Mirroring"),
            receiver,
            session,
            log_to(reporter, "PICTURE"),
        )
        .inspect_err(|e| reporter.say(format!("PROBLEM: no thread for the picture: {e}")))
        .ok()
        .map(|screen| Shown(screen, reporter.clone()))
    }
}

impl VideoHost for Windows {
    fn open(&self, reporter: &Reporter, video: Video, start: stream::Start) -> Option<Box<dyn VideoPlayer>> {
        Some(Box::new(self.play(reporter, video, start, String::new(), String::new(), None)?))
    }
}

impl ScreenHost for Windows {
    fn open(&self, reporter: &Reporter, info: &ScreenInfo) -> Option<Box<dyn ScreenSink>> {
        Some(Box::new(self.show(reporter, &info.name, "", new_session())?))
    }
}

pub struct Shown(Screen, Reporter);

impl Shown {
    /// What somebody at the window has made of the sound.
    pub fn gain(&self) -> f64 {
        self.0.gain()
    }

    /// Somebody at the PC has ended it.
    pub fn is_closed(&self) -> bool {
        self.0.is_closed()
    }

    /// The window was closed, or shows something else.
    pub fn is_over(&self) -> bool {
        self.0.is_over()
    }
}

impl ScreenSink for Shown {
    fn format(&mut self, data: &[u8], part: [u32; 4]) {
        if !self.0.set_format(data, part) {
            self.1.say("PICTURE: a format that can't be shown");
        }
    }

    fn frame(&mut self, data: Vec<u8>, arrived: Instant, due: Option<i64>) -> bool {
        self.0.frame(data, arrived, due.unwrap_or(0));
        !self.0.is_over()
    }
}
