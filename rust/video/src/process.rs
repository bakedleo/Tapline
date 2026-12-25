//! The program by itself: `Tapline.exe --video`. The tray app starts it when the service asks for it, and it
//! ends with its pipe. What it does is told by the messages of [`tapline_ipc::video`].

use crate::shown::{Played, Shown, Windows};
use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tapline_engine::clock::local_time_ns;
use tapline_engine::video::log::{Reporter, TestLog};
use tapline_engine::video::screen::ScreenSink;
use tapline_engine::video::stream::{self, Asker, Languages, Start, Video, VideoPlayer};
use tapline_ipc::pipe::Pipe;
use tapline_ipc::video::{Broken, FromVideo, MAX_ADDRESS, Message, Messages, PROTOCOL, Phase, ToVideo};
use tapline_screen::sound::{Sink, Sound};
use tapline_screen::window::{Desk, Remote};

const CONNECT_TIME: Duration = Duration::from_secs(5);
const STATUS_INTERVAL: Duration = Duration::from_millis(100);
/// What was played is told once in so many of them.
const PLAYED_ROUNDS: u32 = 10;
/// Screens and videos at the same time: there is one window, but the last one may not have ended yet.
const MAX_PARTS: usize = 16;
/// Messages which wait for the service. It reads all the time.
const MAX_WAITING: usize = 1000;
/// The service gives up earlier.
const ANSWER_TIME: Duration = Duration::from_secs(25);
/// A picture that seems to be older than this has a wrong time.
const MAX_AGE: Duration = Duration::from_secs(10);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The questions about playlists which have no answer yet.
type Questions = Arc<Mutex<HashMap<u32, SyncSender<Option<Vec<u8>>>>>>;

enum Part {
    Screen {
        shown: Shown,
        is_told: bool,
        gain: f64,
    },
    Video {
        player: Played,
        languages: Languages,
        questions: Questions,
        told: Vec<stream::Played>,
        is_told: bool,
    },
}

type Parts = Arc<Mutex<HashMap<u32, Part>>>;

/// Asks the phone, by way of the service.
fn asker(id: u32, questions: Questions, out: SyncSender<FromVideo>) -> Asker {
    let last = AtomicU32::new(0);
    Box::new(move |url: &str, is_over: &AtomicBool| {
        let question = last.fetch_add(1, Relaxed) + 1;
        // (the service would take a longer one for nonsense, and end everything)
        if url.len() > MAX_ADDRESS {
            return None;
        }
        let (sender, answer) = sync_channel(1);
        lock(&questions).insert(question, sender);
        let end = Instant::now() + ANSWER_TIME;
        let is_asked = out.try_send(FromVideo::Want { id, question, location: url.into() }).is_ok();
        let mut data = None;
        while is_asked && Instant::now() < end && !is_over.load(Acquire) {
            match answer.recv_timeout(Duration::from_millis(50)) {
                Err(RecvTimeoutError::Timeout) => {}
                result => {
                    data = result.ok().flatten();
                    break;
                }
            }
        }
        lock(&questions).remove(&question);
        data
    })
}

/// A copy of the sound for OBS.
fn sink(id: u32, out: SyncSender<FromVideo>) -> Sink {
    Arc::new(move |sound| {
        let _ = out.try_send(match sound {
            Sound::Samples { due, rate, samples } => {
                let now = Instant::now();
                let (ahead, late) = (due.saturating_duration_since(now), now.saturating_duration_since(due));
                let due = local_time_ns() + ahead.as_nanos() as i64 - late.as_nanos() as i64;
                FromVideo::Sound { id, due, rate, samples: samples.to_vec() }
            }
            Sound::Flush => FromVideo::Flush { id },
        });
    })
}

struct Program {
    windows: Windows,
    log: Arc<TestLog>,
    parts: Parts,
    /// the number of the last part
    last: Arc<AtomicU32>,
    out: SyncSender<FromVideo>,
}

impl Program {
    fn reporter(&self, id: u32) -> Reporter {
        Reporter::new(self.log.clone(), "video", id.into())
    }

    fn add(&self, id: u32, part: Option<Part>) -> Result<(), Broken> {
        self.last.store(id, Release);
        let mut parts = lock(&self.parts);
        if parts.len() >= MAX_PARTS || parts.contains_key(&id) {
            return Err(Broken);
        }
        // (the service hears nothing more of one that can't be opened)
        if let Some(part) = part {
            parts.insert(id, part);
        } else {
            let failed = stream::Status {
                phase: stream::Phase::Failed,
                position: 0.,
                duration: None,
                is_waiting: false,
            };
            let _ = self.out.try_send(status_of(id, &failed));
        }
        Ok(())
    }

    fn with_player(&self, id: u32, act: impl FnOnce(&Played)) {
        if let Some(Part::Video { player, .. }) = lock(&self.parts).get(&id) {
            act(player);
        }
    }

    fn take(&self, message: ToVideo) -> Result<(), Broken> {
        match message {
            ToVideo::Screen { id, session, receiver, name } => {
                let shown = self.windows.show(&self.reporter(id), &name, &receiver, session);
                self.add(id, shown.map(|shown| Part::Screen { shown, is_told: false, gain: 1. }))?;
            }
            ToVideo::Format { id, part, data } => {
                if let Some(Part::Screen { shown, .. }) = lock(&self.parts).get_mut(&id) {
                    shown.format(&data, part);
                }
            }
            ToVideo::Frame { id, arrived, due, data } => {
                let age = Duration::from_nanos(local_time_ns().saturating_sub(arrived).max(0) as u64);
                let now = Instant::now();
                let arrived = now.checked_sub(age).filter(|_| age < MAX_AGE).unwrap_or(now);
                if let Some(Part::Screen { shown, .. }) = lock(&self.parts).get_mut(&id) {
                    shown.frame(data, arrived, Some(due));
                }
            }
            ToVideo::Open { id, session, location, position, rate, volume, device, receiver, name } => {
                let (languages, questions) = (Languages::default(), Questions::default());
                let ask = asker(id, questions.clone(), self.out.clone());
                let video = Video {
                    name,
                    location,
                    languages: languages.clone(),
                    session,
                    ask,
                    ending: Arc::default(),
                };
                let start = Start { position, rate, volume };
                let sink = sink(id, self.out.clone());
                let player =
                    self.windows.play(&self.reporter(id), video, start, device, receiver, Some(sink));
                self.add(
                    id,
                    player.map(|player| Part::Video {
                        player,
                        languages,
                        questions,
                        told: Vec::new(),
                        is_told: false,
                    }),
                )?;
            }
            ToVideo::Rate { id, rate } => self.with_player(id, |player| player.set_rate(rate)),
            ToVideo::Seek { id, position } => self.with_player(id, |player| player.seek(position)),
            ToVideo::Volume { id, volume } => self.with_player(id, |player| player.set_volume(volume)),
            ToVideo::Playlist { id, question, languages: new, data } => {
                if let Some(Part::Video { languages, questions, .. }) = lock(&self.parts).get(&id) {
                    *lock(languages) = new;
                    if let Some(asker) = lock(questions).remove(&question) {
                        let _ = asker.try_send(data);
                    }
                }
            }
            ToVideo::Show => {
                if let Some(window) = self.windows.window() {
                    window.show();
                }
            }
            ToVideo::Close { id } => {
                let part = lock(&self.parts).remove(&id);
                // (a player takes its time; without a thread it goes here)
                let _ = std::thread::Builder::new().name("video end".into()).spawn(move || drop(part));
            }
        }
        Ok(())
    }
}

fn status_of(id: u32, status: &stream::Status) -> FromVideo {
    let limit = |seconds: f64| {
        if seconds.is_finite() { seconds.clamp(0., tapline_ipc::video::MAX_TIME) } else { 0. }
    };
    FromVideo::Status {
        id,
        phase: match status.phase {
            stream::Phase::Opening => Phase::Opening,
            stream::Phase::Ready => Phase::Ready,
            stream::Phase::Ended => Phase::Ended,
            stream::Phase::Failed => Phase::Failed,
            stream::Phase::Closed => Phase::Closed,
        },
        position: limit(status.position),
        duration: status.duration.map(limit),
        is_waiting: status.is_waiting,
    }
}

/// Something has gone; `is_closed`: somebody at the PC has ended it, and the service has to know that first (see
/// the messages). False: not all of it could be told, so once more.
fn tell_end(id: u32, is_closed: bool, out: &SyncSender<FromVideo>) -> bool {
    let phase = stream::Phase::Closed;
    let closed = stream::Status { phase, position: 0., duration: None, is_waiting: false };
    (!is_closed || out.try_send(status_of(id, &closed)).is_ok())
        && out.try_send(FromVideo::Gone { id }).is_ok()
}

/// What was played, where it's something else than what the service knows.
fn news_of(id: u32, played: Vec<stream::Played>, told: &mut Vec<stream::Played>) -> Vec<FromVideo> {
    // (the first ones are forgotten at some time: then all have other numbers)
    let news = played.iter().enumerate().filter(|(i, one)| told.get(*i) != Some(*one));
    let number = |value: f64, max: f64| if value.is_finite() { value.clamp(0., max) } else { 0. };
    let time = |value| number(value, tapline_ipc::video::MAX_TIME);
    let news = news.map(|(i, one)| FromVideo::Played {
        id,
        number: i as u32,
        played: tapline_ipc::video::Played {
            // (one that is too long isn't worth it)
            location: Some(&one.location).filter(|url| url.len() <= MAX_ADDRESS).cloned().unwrap_or_default(),
            size: one.size,
            bandwidth: one.bandwidth,
            bytes: one.bytes,
            parts: one.parts,
            late: one.late,
            loaded: time(one.loaded),
            watched: time(one.watched),
            start: time(one.start),
            startup: time(one.startup),
            speed: number(one.speed, 1e12),
            stalls: one.stalls,
            dropped: one.dropped,
        },
    });
    let news = news.collect();
    *told = played;
    news
}

/// Tells the service again and again where everything is.
fn report(
    parts: &Parts,
    window: impl Fn() -> Option<Remote>,
    has_failed: impl Fn() -> bool,
    is_left: impl Fn() -> bool,
    last: &AtomicU32,
    out: &SyncSender<FromVideo>,
) {
    let (mut was_hidden, mut round) = (false, 0u32);
    // the last part when nobody was left who sees anything
    let mut left = 0;
    loop {
        round = round.wrapping_add(1);
        std::thread::sleep(STATUS_INTERVAL);
        // (first the service hears what has become of everything)
        let is_last = has_failed();
        let is_hidden = window().is_some_and(|window| window.is_hidden());
        if is_hidden != was_hidden && out.try_send(FromVideo::Hidden { is_hidden }).is_ok() {
            was_hidden = is_hidden;
        }
        if round % PLAYED_ROUNDS == 0 {
            for (id, part) in lock(parts).iter_mut() {
                if let Part::Video { player, told, .. } = part {
                    for news in news_of(*id, player.played(), told) {
                        let _ = out.try_send(news);
                    }
                }
            }
        }
        for (id, part) in lock(parts).iter_mut() {
            let news = match part {
                Part::Video { player, is_told, .. } => {
                    if player.is_closed() && !*is_told {
                        *is_told = tell_end(*id, true, out);
                    }
                    status_of(*id, &player.status())
                }
                Part::Screen { shown, is_told, .. } if shown.is_over() && !*is_told => {
                    *is_told = tell_end(*id, shown.is_closed(), out);
                    continue;
                }
                Part::Screen { shown, gain, .. } if shown.gain() != *gain => {
                    *gain = shown.gain();
                    FromVideo::Gain { id: *id, gain: *gain }
                }
                Part::Screen { .. } => continue,
            };
            let _ = out.try_send(news);
        }
        // the last one has failed, or is over, and the phone sends nothing new: nobody else would end its mirroring
        let id = last.load(Acquire);
        if id != left && is_left() && tell_end(id, true, out) {
            left = id;
        }
        if is_last {
            return;
        }
    }
}

fn write(pipe: &Pipe, messages: &Receiver<FromVideo>) {
    for message in messages {
        if pipe.write_all(&message.to_bytes()).is_err() {
            break;
        }
    }
    // (the reading thread ends the program)
    pipe.close();
}

/// Comes back when the service has closed the pipe; the program should end then, whatever still runs.
/// `server`: the process which has to be at the other end. `test_server`: see [`Windows::new`].
pub fn run(name: &str, server: u32, desk: Arc<dyn Desk>, test_server: Option<String>) -> io::Result<()> {
    let end = Instant::now() + CONNECT_TIME;
    let pipe = loop {
        match Pipe::connect(name) {
            Ok(pipe) => break Arc::new(pipe),
            Err(e) if Instant::now() >= end => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    if pipe.server_process()? != server {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the pipe isn't that of the service"));
    }
    let (out, messages) = sync_channel(MAX_WAITING);
    let _ = out.try_send(FromVideo::Hello { protocol: PROTOCOL });
    std::thread::Builder::new().name("video writer".into()).spawn({
        let pipe = pipe.clone();
        move || write(&pipe, &messages)
    })?;
    let log = TestLog::to(Box::new({
        let out = out.clone();
        move |level, who, text| {
            let is_detail = level > log::Level::Info;
            let _ = out.try_send(FromVideo::Log { is_detail, text: format!("{who}: {text}") });
        }
    }));
    let windows = Windows::new("Tapline", desk, log.clone(), test_server)?;
    let (parts, last) = (Parts::default(), Arc::<AtomicU32>::default());
    std::thread::Builder::new().name("video status".into()).spawn({
        let (parts, last, out, pipe) = (parts.clone(), last.clone(), out.clone(), pipe.clone());
        let (window, has_failed, is_left) = (windows.remote(), windows.failure(), windows.is_left());
        move || {
            report(&parts, window, has_failed, is_left, &last, &out);
            // without a window there is nothing to do here: the service starts another program when it needs one
            std::thread::sleep(STATUS_INTERVAL * 3);
            pipe.close();
        }
    })?;
    let program = Program { windows, log, parts, last, out };

    let mut arrived = Messages::default();
    let mut data = vec![0; 64 * 1024];
    // (after an error there is nothing to clean up: the program ends)
    let program = std::mem::ManuallyDrop::new(program);
    while let Ok(n @ 1..) = pipe.read(&mut data) {
        arrived.push(&data[..n]);
        while let Some(message) = arrived.pop()? {
            program.take(message)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// If the service heard only that it has gone, the phone would go on mirroring for nobody.
    #[test]
    fn who_ended_it_isnt_lost_in_a_full_queue() {
        let is_closed =
            |message: &FromVideo| matches!(message, FromVideo::Status { phase: Phase::Closed, .. });
        let (out, messages) = sync_channel(1);
        out.try_send(FromVideo::Flush { id: 7 }).unwrap();
        assert!(!tell_end(1, true, &out));
        assert_eq!(messages.try_iter().count(), 1);
        // there is room for one of them: the other one doesn't come without it
        assert!(!tell_end(1, true, &out));
        assert!(messages.try_iter().all(|message| is_closed(&message)));
        let (out, messages) = sync_channel(2);
        assert!(tell_end(1, true, &out));
        assert!(is_closed(&messages.recv().unwrap()));
        assert_eq!(messages.recv().unwrap(), FromVideo::Gone { id: 1 });
        // (something else has the window)
        assert!(tell_end(2, false, &out));
        assert_eq!(messages.try_iter().collect::<Vec<_>>(), [FromVideo::Gone { id: 2 }]);
    }
}
