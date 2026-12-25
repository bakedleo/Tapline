//! The video program of the signed-in user, seen from the service. What a phone or a server in the internet
//! sends as a picture is never decoded in the service: it goes through a pipe to a program with the
//! rights of the user, see docs/VIDEO.md. The tray app starts it when it's needed. What it says is as
//! untrusted as what a phone says.

use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};
use tapline_engine::clock::local_time_ns;
use tapline_engine::video::ending::{By, Ending};
use tapline_engine::video::log::Reporter;
use tapline_engine::video::screen::{Gain, ScreenHost, ScreenInfo, ScreenSink};
use tapline_engine::video::stream::{self, Start, Video, VideoHost, VideoPlayer, is_on_phone, new_session};
use tapline_ipc::edition::PRODUCT;
use tapline_ipc::pipe::{Peer, Pipe};
use tapline_ipc::security::SecurityDescriptor;
use tapline_ipc::server::{Caller, RpcResult};
use tapline_ipc::video::{
    FromVideo, MAX_FORMAT, MAX_FRAME, MAX_PLAYLIST, MAX_TIME, Message, Messages, PROTOCOL, Phase, ToVideo,
};
use tapline_ipc::{RpcError, RpcServer};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;

/// The app has this long to start the program, and the program to say something.
const START_TIME: Duration = Duration::from_secs(10);
/// The program stays for a while, in case something else comes.
const IDLE_TIME: Duration = Duration::from_secs(60);
/// A player says where it is ten times a second.
const SILENCE: Duration = Duration::from_secs(10);
/// What may wait for a program which doesn't read. More: it hangs.
const MAX_WAITING: usize = 4000;
const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_QUESTIONS: usize = 8;
const MAX_APPS: usize = 32;
/// So many ends by a fault in this time: something is broken, and the next ones have to wait.
const MAX_FAULTS: usize = 4;
const FAULT_TIME: Duration = Duration::from_secs(60);
/// Between now and the time of a piece of sound.
const MAX_DISTANCE: Duration = Duration::from_secs(1);
/// Lines of the program for the log, per minute.
const MAX_LINES: u32 = 300;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What is shown for a receiver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shows {
    Screen,
    Video,
}

/// The copy of the sound of a video, for OBS: samples of two channels, their rate and when the first one is due.
/// None: what isn't due yet isn't heard any more.
pub type SoundCopy = Arc<dyn Fn(Option<(&[f32], u32, i64)>) + Send + Sync>;

enum Content {
    Screen(Arc<Gain>),
    Video(Video, SoundCopy),
}

/// A screen or a playback in the program.
struct Part {
    /// the id of the receiver
    receiver: String,
    shows: Shows,
    /// of a video, and when it came
    status: Mutex<(stream::Status, Instant)>,
    /// nobody needs it any more, or it isn't shown any more
    is_over: AtomicBool,
    video: Option<Video>,
    /// for the sound of a screen, which is played here
    gain: Option<Arc<Gain>>,
    /// for that of a video, which is played there
    copy: Option<SoundCopy>,
    /// about playlists, which wait for the phone
    questions: AtomicUsize,
    played: Mutex<Vec<stream::Played>>,
    /// It was closed, and isn't shown any more: with both of them somebody at the PC has ended it.
    is_closed: AtomicBool,
    is_gone: AtomicBool,
    ending: Arc<Ending>,
    /// the app has said so: as if the window had been closed
    is_stopped: AtomicBool,
}

impl Part {
    fn end(&self, by: By) {
        match self.shows {
            Shows::Screen => self.ending.end_screen(by),
            Shows::Video => self.ending.end_video(by),
        }
    }
}

#[derive(Default)]
struct Out {
    messages: VecDeque<Vec<u8>>,
    bytes: usize,
}

/// What was in the program last. If it has failed there, or is over, the phone may go on mirroring, but there is
/// no part any more that could be ended.
struct Rest {
    id: u32,
    ending: Weak<Ending>,
    is_closed: bool,
}

/// One run of the program, from the moment it's asked for.
struct Link {
    pipe: Pipe,
    app: Peer,
    begin: Instant,
    is_ready: AtomicBool,
    is_dead: AtomicBool,
    out: Mutex<Out>,
    wake: Condvar,
    parts: Mutex<HashMap<u32, Arc<Part>>>,
    rest: Mutex<Option<Rest>>,
    last_id: AtomicU32,
    last_use: Mutex<Instant>,
    /// there is no window for what is shown
    is_hidden: AtomicBool,
    /// when a program ended without being asked to
    faults: Arc<Mutex<Vec<Instant>>>,
}

impl Link {
    fn is_dead(&self) -> bool {
        self.is_dead.load(Acquire)
    }

    /// Ends the program, and tells everybody who has something in it.
    fn end(&self, why: &str) {
        if self.is_dead.swap(true, AcqRel) {
            return;
        }
        // (what nobody uses may end)
        if !lock(&self.parts).is_empty() {
            lock(&self.faults).push(Instant::now());
        }
        log::info!("video: the program ends: {why}");
        self.pipe.disconnect();
        *lock(&self.out) = Out::default();
        self.wake.notify_all();
        for part in lock(&self.parts).values() {
            part.is_over.store(true, Release);
        }
    }

    /// Never waits for the program.
    fn send(&self, message: &ToVideo) {
        if self.is_dead() {
            return;
        }
        let bytes = message.to_bytes();
        let mut out = lock(&self.out);
        if out.messages.len() >= MAX_WAITING || out.bytes + bytes.len() > MAX_BYTES {
            drop(out);
            log::warn!("video: PROBLEM: the program doesn't take anything any more");
            return self.end("it hangs");
        }
        out.bytes += bytes.len();
        out.messages.push_back(bytes);
        self.wake.notify_one();
    }

    fn write(&self) {
        loop {
            let is_idle = |out: &mut Out| out.messages.is_empty() && !self.is_dead();
            let mut out =
                self.wake.wait_while(lock(&self.out), is_idle).unwrap_or_else(PoisonError::into_inner);
            let Some(message) = out.messages.pop_front() else { return };
            out.bytes -= message.len();
            drop(out);
            if self.pipe.write_all(&message).is_err() {
                return self.end("its pipe is closed");
            }
        }
    }

    /// Waits for the program, checks who it is, and reads what it says until its end.
    fn read(self: &Arc<Self>) -> io::Result<()> {
        self.pipe.accept_within(START_TIME)?;
        let mut arrived = Messages::default();
        let mut data = vec![0; 16 * 1024];
        let mut lines = (Instant::now(), 0);
        loop {
            let n = self.pipe.read(&mut data)?;
            if n == 0 {
                return Ok(());
            }
            arrived.push(&data[..n]);
            while let Some(message) = arrived.pop()? {
                if !self.is_ready.load(Relaxed) {
                    self.check(&message)?;
                    let this = self.clone();
                    std::thread::Builder::new().name("video writer".into()).spawn(move || this.write())?;
                    self.is_ready.store(true, Release);
                    log::info!("video: the program is there after {} ms", self.begin.elapsed().as_millis());
                    continue;
                }
                self.take(message, &mut lines)?;
            }
        }
    }

    /// The first message: is it the program we have asked for?
    fn check(&self, message: &FromVideo) -> io::Result<()> {
        let refused = |text| Err(io::Error::new(io::ErrorKind::PermissionDenied, text));
        // (the rights of the pipe let nobody else in; this is for the case that they don't)
        let peer = self.pipe.client()?;
        if peer.sid != self.app.sid || peer.session != self.app.session {
            return refused("somebody else has connected");
        }
        if *message != (FromVideo::Hello { protocol: PROTOCOL }) {
            return refused("it is of another version");
        }
        Ok(())
    }

    fn take(self: &Arc<Self>, message: FromVideo, lines: &mut (Instant, u32)) -> io::Result<()> {
        let part = |id| lock(&self.parts).get(&id).cloned();
        match message {
            FromVideo::Hello { .. } => return Err(io::ErrorKind::InvalidData.into()),
            FromVideo::Status { id, phase, position, duration, is_waiting } => {
                if let Some(part) = part(id) {
                    let phase = match phase {
                        Phase::Opening => stream::Phase::Opening,
                        Phase::Ready => stream::Phase::Ready,
                        Phase::Ended => stream::Phase::Ended,
                        Phase::Failed => stream::Phase::Failed,
                        Phase::Closed => stream::Phase::Closed,
                    };
                    let status = stream::Status { phase, position, duration, is_waiting };
                    *lock(&part.status) = (status, Instant::now());
                    if phase == stream::Phase::Closed && !part.is_closed.swap(true, AcqRel) {
                        self.look_at_end(&part);
                    }
                } else if phase == Phase::Closed
                    && let Some(rest) = lock(&self.rest).as_mut().filter(|rest| rest.id == id)
                {
                    rest.is_closed = true;
                }
            }
            FromVideo::Want { id, question, location } => {
                if let Some(part) = part(id) {
                    self.ask(id, part, question, location)?;
                }
            }
            FromVideo::Gone { id } => {
                if let Some(part) = part(id) {
                    part.is_over.store(true, Release);
                    if !part.is_gone.swap(true, AcqRel) {
                        self.look_at_end(&part);
                    }
                } else if let Some(rest) = lock(&self.rest).take_if(|rest| rest.id == id && rest.is_closed)
                    && let Some(ending) = rest.ending.upgrade()
                    && ending.by().is_none()
                {
                    // (nothing, if the phone doesn't mirror)
                    ending.end_video(self.by());
                }
            }
            FromVideo::Gain { id, gain } => {
                // (a video has its sound in the program)
                if let Some(gain_of) = part(id).and_then(|part| part.gain.clone()) {
                    gain_of.set(gain as f32);
                }
            }
            FromVideo::Sound { id, due, rate, samples } => {
                let copy = part(id).filter(|part| !part.is_over.load(Acquire));
                // (another time than about now: nothing to line up with a picture)
                let is_near = local_time_ns().abs_diff(due) < MAX_DISTANCE.as_nanos() as u64;
                if let Some(copy) = copy.and_then(|part| part.copy.clone()).filter(|_| is_near) {
                    copy(Some((&samples, rate, due)));
                }
            }
            FromVideo::Flush { id } => {
                if let Some(copy) = part(id).and_then(|part| part.copy.clone()) {
                    copy(None);
                }
            }
            FromVideo::Hidden { is_hidden } => self.is_hidden.store(is_hidden, Release),
            FromVideo::Played { id, number, played } => {
                let played = stream::Played {
                    location: played.location,
                    size: played.size,
                    bandwidth: played.bandwidth,
                    bytes: played.bytes,
                    parts: played.parts,
                    late: played.late,
                    loaded: played.loaded,
                    watched: played.watched,
                    start: played.start,
                    startup: played.startup,
                    speed: played.speed,
                    stalls: played.stalls,
                    dropped: played.dropped,
                };
                // (it goes back to the phone it's from)
                let is_odd = played.location.chars().any(char::is_control);
                let Some(part) = part(id).filter(|part| part.video.is_some() && !is_odd) else {
                    return Ok(());
                };
                let mut known = lock(&part.played);
                let (number, count) = (number as usize, known.len());
                if let Some(old) = known.get_mut(number) {
                    *old = played;
                } else if number == count && count < stream::MAX_PLAYED {
                    known.push(played);
                }
            }
            FromVideo::Log { is_detail, text } => {
                if lines.0.elapsed() > Duration::from_secs(60) {
                    *lines = (Instant::now(), 0);
                }
                lines.1 += 1;
                if lines.1 <= MAX_LINES {
                    let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
                    let level = match () {
                        () if text.contains("PROBLEM") => log::Level::Warn,
                        () if is_detail => log::Level::Debug,
                        () => log::Level::Info,
                    };
                    log::log!(level, "{text}");
                }
            }
        }
        Ok(())
    }

    fn look_at_end(&self, part: &Part) {
        if part.is_closed.load(Acquire) && part.is_gone.load(Acquire) {
            part.end(self.by());
        }
    }

    fn by(&self) -> By {
        if self.is_hidden.load(Acquire) { By::Obs } else { By::Window }
    }

    /// Nothing is shown, but somebody has put the window away while the phone mirrors: only the program knows when
    /// nobody in OBS wants it any more.
    fn is_waiting(&self) -> bool {
        let ending = lock(&self.rest).as_ref().and_then(|rest| rest.ending.upgrade());
        self.is_hidden.load(Acquire) && ending.is_some_and(|ending| ending.has_mirroring())
    }

    /// The program needs a playlist of the phone. The address goes to the phone, and nowhere else.
    fn ask(self: &Arc<Self>, id: u32, part: Arc<Part>, question: u32, location: String) -> io::Result<()> {
        if part.video.is_none() || !is_on_phone(&location) || location.chars().any(char::is_control) {
            log::warn!("video: PROBLEM: the program wants something odd");
            return Ok(());
        }
        let none = ToVideo::Playlist { id, question, languages: Vec::new(), data: None };
        if part.questions.fetch_add(1, AcqRel) >= MAX_QUESTIONS {
            part.questions.fetch_sub(1, AcqRel);
            self.send(&none);
            return Ok(());
        }
        let this = self.clone();
        std::thread::Builder::new().name("video question".into()).spawn(move || {
            let answer = part.video.as_ref().and_then(|video| {
                let data = (video.ask)(&location, &part.is_over).filter(|data| data.len() <= MAX_PLAYLIST)?;
                Some((lock(&video.languages).clone(), data))
            });
            part.questions.fetch_sub(1, AcqRel);
            this.send(&answer.map_or(none, |(languages, data)| ToVideo::Playlist {
                id,
                question,
                languages,
                data: Some(data),
            }));
        })?;
        Ok(())
    }

    fn add(self: &Arc<Self>, receiver: &str, position: f64, content: Content, ending: Arc<Ending>) -> Entry {
        let (shows, video, gain, copy) = match content {
            Content::Screen(gain) => (Shows::Screen, None, Some(gain), None),
            Content::Video(video, copy) => (Shows::Video, Some(video), None, Some(copy)),
        };
        let id = self.last_id.fetch_add(1, Relaxed) + 1;
        let phase = stream::Phase::Opening;
        let status = stream::Status { phase, position, duration: None, is_waiting: true };
        let part = Arc::new(Part {
            receiver: receiver.into(),
            shows,
            status: Mutex::new((status, Instant::now() + START_TIME)),
            is_over: AtomicBool::new(false),
            video,
            gain,
            copy,
            questions: AtomicUsize::new(0),
            played: Mutex::default(),
            is_stopped: AtomicBool::new(false),
            is_closed: AtomicBool::new(false),
            is_gone: AtomicBool::new(false),
            ending,
        });
        lock(&self.parts).insert(id, part.clone());
        Entry { link: self.clone(), id, part, is_low_latency: false }
    }
}

/// Something in the program. It ends when this is dropped.
struct Entry {
    link: Arc<Link>,
    id: u32,
    part: Arc<Part>,
    /// the pictures for OBS don't wait for the sound
    is_low_latency: bool,
}

impl Entry {
    fn is_over(&self) -> bool {
        self.part.is_over.load(Acquire) || self.link.is_dead()
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.part.is_over.store(true, Release);
        if let Some(gain) = &self.part.gain {
            gain.set(1.);
        }
        if let Some(copy) = &self.part.copy {
            copy(None);
        }
        self.link.send(&ToVideo::Close { id: self.id });
        {
            // (one that began later may be over already)
            let mut rest = lock(&self.link.rest);
            if rest.as_ref().is_none_or(|rest| rest.id < self.id) {
                let ending = Arc::downgrade(&self.part.ending);
                *rest = Some(Rest { id: self.id, ending, is_closed: self.part.is_closed.load(Acquire) });
            }
        }
        lock(&self.link.parts).remove(&self.id);
        *lock(&self.link.last_use) = Instant::now();
    }
}

impl ScreenSink for Entry {
    fn format(&mut self, data: &[u8], part: [u32; 4]) {
        if data.len() <= MAX_FORMAT {
            self.link.send(&ToVideo::Format { id: self.id, part, data: data.to_vec() });
        }
    }

    fn frame(&mut self, data: Vec<u8>, arrived: Instant, due: Option<i64>) -> bool {
        if data.len() <= MAX_FRAME && !self.is_over() {
            let arrived = local_time_ns() - arrived.elapsed().as_nanos() as i64;
            let due = due.filter(|_| !self.is_low_latency).unwrap_or(0);
            self.link.send(&ToVideo::Frame { id: self.id, arrived, due, data });
        }
        !self.is_over()
    }
}

fn number(value: f64, max: f64) -> f64 {
    if value.is_finite() { value.clamp(0., max) } else { 0. }
}

impl VideoPlayer for Entry {
    fn set_rate(&self, rate: f64) {
        self.link.send(&ToVideo::Rate { id: self.id, rate: number(rate, 4.) });
    }

    fn seek(&self, seconds: f64) {
        let position = number(seconds, MAX_TIME);
        // (what the program said before is about the old place)
        let mut status = lock(&self.part.status);
        status.0.position = position;
        if status.0.phase == stream::Phase::Ended {
            status.0.phase = stream::Phase::Ready;
        }
        drop(status);
        self.link.send(&ToVideo::Seek { id: self.id, position });
    }

    fn set_volume(&self, volume: f64) {
        self.link.send(&ToVideo::Volume { id: self.id, volume: number(volume, 1.) });
    }

    fn status(&self) -> stream::Status {
        let (mut status, at) = *lock(&self.part.status);
        let is_known = matches!(status.phase, stream::Phase::Closed | stream::Phase::Failed);
        if self.part.is_stopped.load(Acquire) {
            status.phase = stream::Phase::Closed;
        } else if !is_known && (self.link.is_dead() || at.elapsed() > SILENCE) {
            status.phase = stream::Phase::Failed;
        }
        status
    }

    fn played(&self) -> Vec<stream::Played> {
        lock(&self.part.played).clone()
    }
}

/// All receivers have one program together.
pub struct VideoProgram {
    /// the tray apps which can start it
    apps: Mutex<Vec<(Caller, Peer)>>,
    link: Mutex<Option<Arc<Link>>>,
    faults: Arc<Mutex<Vec<Instant>>>,
}

impl VideoProgram {
    pub fn new(rpc: &RpcServer) -> Arc<Self> {
        let this = Arc::new(Self { apps: Mutex::default(), link: Mutex::default(), faults: Arc::default() });
        let weak = Arc::downgrade(&this);
        for (method, is_stop) in [("video.show", false), ("video.stop", true)] {
            let weak = Arc::downgrade(&this);
            rpc.register(method, move |params| {
                let this = weak.upgrade();
                let this =
                    this.ok_or_else(|| RpcError::new(tapline_ipc::FAILED, "the service is stopping"))?;
                let receiver = params["receiver"].as_str().ok_or_else(|| RpcError::invalid("receiver"))?;
                Ok(json!({ "ok": this.act(receiver, is_stop) }))
            });
        }
        rpc.register_for("video.register", move |params, caller| match weak.upgrade() {
            Some(this) => this.register(params, caller),
            None => Err(RpcError::new(tapline_ipc::FAILED, "the service is stopping")),
        });
        this
    }

    /// An app is there.
    fn register(&self, params: &Value, caller: &Caller) -> RpcResult {
        if params["protocol"] != PROTOCOL {
            return Err(RpcError::invalid("The app and the service are of different versions"));
        }
        let peer = caller.peer()?;
        let mut apps = lock(&self.apps);
        apps.retain(|(app, _)| app.is_connected() && !app.is_same(caller));
        if apps.len() >= MAX_APPS {
            return Err(RpcError::new(tapline_ipc::FAILED, "too many apps"));
        }
        apps.push((caller.clone(), peer));
        Ok(json!({ "ok": true }))
    }

    /// The app of whoever sits at the PC, else the last one that came.
    fn app(&self) -> Option<(Caller, Peer)> {
        let mut apps = lock(&self.apps);
        apps.retain(|(app, _)| app.is_connected());
        // SAFETY: a call without requirements
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        apps.iter().rev().find(|(_, peer)| peer.session == session).or(apps.last()).cloned()
    }

    /// The program, or one that is about to be there: it gets everything that is sent until then.
    fn link(&self) -> Option<Arc<Link>> {
        let mut current = lock(&self.link);
        if let Some(link) = current.as_ref().filter(|link| !link.is_dead()) {
            *lock(&link.last_use) = Instant::now();
            return Some(link.clone());
        }
        let Some((app, peer)) = self.app() else {
            log::warn!("video: PROBLEM: the Tapline app doesn't run, there is nobody to show it");
            return None;
        };
        let is_broken = {
            let mut faults = lock(&self.faults);
            faults.retain(|at| at.elapsed() < FAULT_TIME);
            faults.len() >= MAX_FAULTS
        };
        if is_broken {
            log::warn!("video: PROBLEM: the program has ended too often; it has to wait");
            return None;
        }
        let link = Self::start(&app, peer, self.faults.clone())
            .inspect_err(|e| log::error!("video: PROBLEM: no pipe for the program: {e}"))
            .ok()?;
        *current = Some(link.clone());
        Some(link)
    }

    fn start(app: &Caller, peer: Peer, faults: Arc<Mutex<Vec<Instant>>>) -> io::Result<Arc<Link>> {
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let random: String = random.iter().map(|b| format!("{b:02x}")).collect();
        let name = format!("{PRODUCT}-video-{random}");
        // for this user and for the account of the service, not over the network
        let rights = format!("D:P(D;;GA;;;NU)(A;;GA;;;OW)(A;;GRGW;;;{})", peer.sid);
        let pipe = Pipe::serve_one(&name, &SecurityDescriptor::from_sddl(&rights)?)?;
        let now = Instant::now();
        let link = Arc::new(Link {
            pipe,
            app: peer,
            begin: now,
            is_ready: AtomicBool::new(false),
            is_dead: AtomicBool::new(false),
            out: Mutex::default(),
            wake: Condvar::new(),
            parts: Mutex::default(),
            rest: Mutex::default(),
            last_id: AtomicU32::new(0),
            last_use: Mutex::new(now),
            is_hidden: AtomicBool::new(false),
            faults,
        });
        std::thread::Builder::new().name("video reader".into()).spawn({
            let link = link.clone();
            move || match link.read() {
                Ok(()) => link.end("it has closed its pipe"),
                Err(_) if link.is_dead() => {}
                Err(e) => {
                    log::warn!("video: PROBLEM: the program: {e}");
                    link.end("it can't be used");
                }
            }
        })?;
        app.notify("video.start", &json!({ "pipe": name, "process": std::process::id() }));
        Ok(link)
    }

    /// Now and then: ends a program which nobody needs, or which doesn't come.
    pub fn tick(&self) {
        let mut current = lock(&self.link);
        let Some(link) = current.as_ref() else { return };
        if link.is_dead() {
            *current = None;
        } else if !link.is_ready.load(Acquire) && link.begin.elapsed() > START_TIME {
            log::warn!("video: PROBLEM: the program doesn't start");
            link.end("it isn't there");
        } else if lock(&link.parts).is_empty()
            && lock(&link.last_use).elapsed() > IDLE_TIME
            && !link.is_waiting()
        {
            link.end("nothing is shown");
        }
    }

    pub fn stop(&self) {
        if let Some(link) = lock(&self.link).take() {
            link.end("the service stops");
        }
    }

    /// The app wants to see the window, or has had enough of what is shown for this receiver.
    fn act(&self, receiver: &str, is_stop: bool) -> bool {
        let Some(link) = lock(&self.link).clone() else { return false };
        let is_ours = |part: &&Arc<Part>| part.receiver == receiver && !part.is_over.load(Acquire);
        // (not under the lock: a program that hangs is ended by it, and that takes the lock, too)
        let ours: Vec<_> = lock(&link.parts).values().filter(is_ours).cloned().collect();
        if ours.is_empty() {
            return false;
        }
        if !is_stop {
            link.send(&ToVideo::Show);
        }
        for part in ours.iter().filter(|_| is_stop) {
            part.is_stopped.store(true, Release);
            part.is_over.store(true, Release);
            part.end(By::App);
        }
        true
    }

    /// Whether there is a window for what is shown.
    pub fn is_hidden(&self) -> bool {
        lock(&self.link).as_ref().is_some_and(|link| link.is_hidden.load(Acquire))
    }

    /// What is shown for this receiver.
    pub fn shows(&self, receiver: &str) -> Option<Shows> {
        let link = lock(&self.link).clone()?;
        let parts = lock(&link.parts);
        let mut ours = parts.values().filter(|part| part.receiver == receiver && !part.is_over.load(Acquire));
        ours.next().map(|part| part.shows)
    }
}

/// The program as a receiver has it.
pub struct ReceiverVideo {
    pub program: Arc<VideoProgram>,
    /// the id of the receiver
    pub receiver: String,
    /// The output for the sound of videos; empty: the default one of Windows.
    pub device: Box<dyn Fn() -> String + Send + Sync>,
    pub copy: SoundCopy,
    /// OBS has the sound of a screen without waiting for the speakers.
    pub is_low_latency: Box<dyn Fn() -> bool + Send + Sync>,
}

impl ScreenHost for ReceiverVideo {
    fn prepare(&self) {
        self.program.link();
    }

    fn is_there(&self) -> bool {
        self.program.app().is_some()
    }

    fn open(&self, _: &Reporter, info: &ScreenInfo) -> Option<Box<dyn ScreenSink>> {
        info.gain.set(1.);
        let mut entry = self.program.link()?.add(
            &self.receiver,
            0.,
            Content::Screen(info.gain.clone()),
            info.ending.clone(),
        );
        entry.is_low_latency = (self.is_low_latency)();
        let (receiver, name) = (self.receiver.clone(), info.name.clone());
        entry.link.send(&ToVideo::Screen { id: entry.id, session: new_session(), receiver, name });
        Some(Box::new(entry))
    }
}

impl VideoHost for ReceiverVideo {
    fn prepare(&self) {
        self.program.link();
    }

    fn open(&self, _: &Reporter, video: Video, start: Start) -> Option<Box<dyn VideoPlayer>> {
        let link = self.program.link()?;
        let (location, name, session) = (video.location.clone(), video.name.clone(), video.session);
        let position = number(start.position, MAX_TIME);
        let ending = video.ending.clone();
        let entry = link.add(&self.receiver, position, Content::Video(video, self.copy.clone()), ending);
        entry.link.send(&ToVideo::Open {
            id: entry.id,
            session,
            location,
            position,
            rate: number(start.rate, 4.),
            volume: number(start.volume, 1.),
            device: (self.device)(),
            receiver: self.receiver.clone(),
            name,
        });
        Some(Box::new(entry))
    }
}

#[cfg(test)]
#[path = "video_tests.rs"]
mod tests;
