//! The video of apps, the way iOS uses with a receiver that has the play queue (the features 33 and 49): a
//! remote control stream (type 130, controlType 1) without a port. The commands come as POST /command on
//! the connection of the session, the news go back on its event channel. Nothing is played here: a clock
//! stands in for the player, so the phone stays connected and its controls work.
//!
//! What the messages look like is known from public descriptions and recordings; no code was taken:
//! https://github.com/draczer01/mirrorbridge (mirrorbridge/airplay_queue.py), https://github.com/stupside/castor
//! (pull request 86, what an LG TV reports) and https://github.com/abdelaziz-mahdy/dart_cast (doc/AIRPLAY.md),
//! all MIT.

use super::app::{playlist_event, playlist_request_body};
use super::describe::{describe, describe_playlist, describe_url, first_entry, playlist_seconds, safe_text};
use super::log::Reporter;
use crate::airplay2::events::{CurrentChannel, current};
use crate::airplay2::plist::Plist;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::time::{Duration, Instant};

/// The controlType of the stream for videos (2 is for remote control messages).
pub const VIDEO_CONTROL: i64 = 1;

const MAX_ITEMS: usize = 32;
const MAX_URL: usize = 4096;
/// More commands than this waiting: the sender has gone wild.
const MAX_WAITING: usize = 64;
/// The longest video, in seconds. Times come from the sender.
const MAX_TIME: f64 = 1e7;
/// Seconds until the playlist is asked for in another way.
const ANSWER_TIME: f64 = 3.;
/// The one with the variants, and one of them.
const MAX_PLAYLISTS: u32 = 2;
/// Not those of the requests on a reverse connection.
const FIRST_REQUEST: u32 = 101;
/// Each kind of message is written out so many times.
const REPEATS: u32 = 3;
const MAX_KINDS: usize = 64;

/// The message in the body of a /command: {params: {data: ...}}, or the property list itself.
pub fn unwrap_command(body: &[u8]) -> Option<Plist> {
    let outer = Plist::from_binary(body).filter(Plist::is_dict)?;
    match outer.get("params").get("data") {
        Plist::Data(data) => Plist::from_binary(data).filter(Plist::is_dict),
        _ => Some(outer),
    }
}

fn wrap(message: &Plist) -> Plist {
    Plist::dict([("params", Plist::dict([("data", message.to_binary().into())]))])
}

/// A CMTime.
fn time(seconds: f64) -> Plist {
    Plist::dict([
        ("value", ((seconds * 1000.) as i64).into()),
        ("timescale", 1000.into()),
        ("flags", 1.into()),
        ("epoch", 0.into()),
    ])
}

/// Seconds. None: not a valid time.
fn seconds(plist: &Plist) -> Option<f64> {
    let number = |plist: &Plist| plist.as_real().or_else(|| plist.as_int().map(|v| v as f64));
    let seconds = if plist.is_dict() {
        let is_valid = plist.get("flags").as_int().is_none_or(|flags| flags & 1 != 0);
        number(plist.get("value")).filter(|_| is_valid)? / number(plist.get("timescale"))?
    } else {
        number(plist)?
    };
    seconds.is_finite().then(|| seconds.clamp(0., MAX_TIME))
}

fn uuid_of(uuid: &str) -> Plist {
    Plist::dict([("uuid", uuid.into())])
}

/// A stand-in for a player: a position which goes on by itself. Times are seconds of any clock.
#[derive(Debug, Default)]
pub struct PretendClock {
    position: f64,
    since: f64,
    rate: f64,
    pub duration: Option<f64>,
}

impl PretendClock {
    pub fn position(&self, now: f64) -> f64 {
        let position = self.position + (now - self.since).max(0.) * self.rate;
        position.clamp(0., self.duration.unwrap_or(MAX_TIME))
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }

    pub fn seek(&mut self, position: f64, now: f64) {
        (self.position, self.since) = (position, now);
    }

    pub fn set_rate(&mut self, rate: f64, now: f64) {
        self.seek(self.position(now), now);
        self.rate = if rate.is_finite() { rate.clamp(0., 4.) } else { 0. };
    }
}

/// The ways to ask the phone for a playlist which only it has. Which one iOS takes isn't documented.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// what an LG TV sends
    UnhandledUrl,
    /// the message of the old way in a /command
    WrappedOld,
    /// the same without the wrapper
    PlainOld,
    /// as on a reverse connection
    XmlEvent,
}

impl Form {
    const ALL: [Self; 4] = [Self::UnhandledUrl, Self::WrappedOld, Self::PlainOld, Self::XmlEvent];

    fn name(self) -> &'static str {
        match self {
            Self::UnhandledUrl => "unhandledURL in a /command (as an LG TV)",
            Self::WrappedOld => "unhandledURLRequest in a /command",
            Self::PlainOld => "unhandledURLRequest without the wrapper",
            Self::XmlEvent => "XML to /event",
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum Output {
    /// news for the sender, in the wrapper
    Tell(Plist),
    Ask {
        form: Form,
        id: u32,
        url: String,
        item: String,
    },
    Log(String),
}

#[derive(Debug)]
struct Question {
    url: String,
    /// the ways which weren't tried yet, the next one first
    forms: VecDeque<Form>,
    /// when the next one is due
    next: f64,
    /// those sent, with their numbers
    sent: Vec<(u32, Form)>,
}

struct Item {
    uuid: String,
    location: String,
    start: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    Loading,
    Ready,
    Stopped,
}

/// The queue without its connection: messages go in, answers and news come out.
pub struct Queue {
    items: VecDeque<Item>,
    state: State,
    clock: PretendClock,
    /// what the sender wants, also while it's loading
    rate: f64,
    question: Option<Question>,
    /// the way that worked
    works: Option<Form>,
    playlists: u32,
    last_request: u32,
    /// a /play of the old way: only the playlist is asked for
    is_old: bool,
    out: Vec<Output>,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            state: State::Idle,
            clock: PretendClock::default(),
            rate: 1.,
            question: None,
            works: None,
            playlists: 0,
            last_request: FIRST_REQUEST - 1,
            is_old: false,
            out: Vec::new(),
        }
    }
}

fn is_public(location: &str) -> bool {
    let scheme = location.split("://").next().unwrap_or("").to_ascii_lowercase();
    matches!(&*scheme, "http" | "https")
}

/// The answer with a playlist, wherever it is in the message.
fn playlist_in(message: &Plist) -> Option<&Plist> {
    ["params", "response", "request", "info"]
        .iter()
        .map(|key| message.get(key))
        .chain([message])
        .find(|part| part.has("FCUP_Response_Data") || part.has("FCUP_Response_StatusCode"))
}

impl Queue {
    fn say(&mut self, text: String) {
        self.out.push(Output::Log(text));
    }

    fn tell<const N: usize>(&mut self, kind: &str, name: &str, more: [(&str, Plist); N]) {
        if self.is_old {
            return;
        }
        let mut message = Plist::dict([("type", kind.into()), ("name", name.into())]);
        for (key, value) in more {
            message.set(key, value);
        }
        self.out.push(Output::Tell(message));
    }

    fn uuid(&self) -> String {
        self.items.front().map(|item| item.uuid.clone()).unwrap_or_default()
    }

    /// What it is asked for all the time, as an LG TV answers.
    fn info(&self, now: f64) -> Plist {
        let is_ready = self.state == State::Ready;
        let duration = self.clock.duration.unwrap_or(0.);
        let whole = Plist::from(vec![Plist::dict([("start", time(0.)), ("duration", time(duration))])]);
        let ranges = if is_ready { whole } else { Vec::<Plist>::new().into() };
        Plist::dict([
            ("rate", self.clock.rate().into()),
            ("readyToPlay", is_ready.into()),
            ("playbackLikelyToKeepUp", is_ready.into()),
            ("position", time(self.clock.position(now))),
            ("duration", time(duration)),
            ("seekableTimeRanges", ranges.clone()),
            ("loadedTimeRanges", ranges),
            ("playbackState", self.state_name().into()),
            ("isPlayingAtLive", false.into()),
        ])
    }

    fn state_name(&self) -> &'static str {
        match self.state {
            State::Loading => "loading",
            State::Ready if self.clock.rate() > 0. => "playing",
            State::Ready => "paused",
            State::Idle | State::Stopped => "stopped",
        }
    }

    fn tell_state(&mut self, now: f64) {
        let (name, uuid, info) = (self.state_name(), self.uuid(), self.info(now));
        self.tell("playbackState", name, [("item", uuid_of(&uuid)), ("params", info)]);
    }

    /// The first item of the queue is the current one from now on.
    fn load(&mut self, reason: &str, now: f64) {
        (self.question, self.playlists) = (None, 0);
        self.clock = PretendClock::default();
        let Some(item) = self.items.front() else {
            self.state = State::Stopped;
            return self.tell("playbackState", "stopped", []);
        };
        let (uuid, location, start) = (item.uuid.clone(), item.location.clone(), item.start);
        self.clock.seek(start, now);
        self.state = State::Loading;
        let uuid = uuid_of(&uuid);
        self.tell(
            "notification",
            "currentItemChanged",
            [("reason", reason.into()), ("itemCurrent", uuid.clone())],
        );
        self.tell("playbackState", "loading", [("item", uuid)]);
        if location.is_empty() || is_public(&location) {
            self.ready(now);
        } else {
            self.ask(location, now);
        }
    }

    fn ask(&mut self, url: String, now: f64) {
        self.playlists += 1;
        let forms = match self.works {
            Some(form) => VecDeque::from([form]),
            None if self.is_old => {
                VecDeque::from([Form::XmlEvent, Form::PlainOld, Form::WrappedOld, Form::UnhandledUrl])
            }
            None => VecDeque::from(Form::ALL),
        };
        // (the sender of the old way may still open its reverse connection)
        let next = if self.is_old && self.works.is_none() { now + ANSWER_TIME } else { now };
        self.question = Some(Question { url, forms, next, sent: Vec::new() });
        self.tick(now);
    }

    /// As far as a real player would have something to show now.
    fn ready(&mut self, now: f64) {
        self.state = State::Ready;
        self.clock.set_rate(self.rate, now);
        self.clock.seek(self.clock.position, now);
        let uuid = uuid_of(&self.uuid());
        self.tell("notification", "seekableTimeRangesChanged", [("item", uuid.clone())]);
        self.tell("notification", "playbackLikelyToKeepUp", [("value", true.into()), ("itemCurrent", uuid)]);
        self.tell_state(now);
    }

    /// Called often: what is due by the time.
    pub fn tick(&mut self, now: f64) {
        let mut is_unanswered = false;
        if let Some(question) = self.question.as_mut().filter(|question| now >= question.next) {
            if let Some(form) = question.forms.pop_front() {
                self.last_request += 1;
                let id = self.last_request;
                question.sent.push((id, form));
                question.next = now + ANSWER_TIME;
                let url = question.url.clone();
                let item = self.uuid();
                self.out.push(Output::Ask { form, id, url, item });
            } else {
                is_unanswered = true;
            }
        }
        if is_unanswered {
            self.question = None;
            self.say("VIDEO QUEUE: the phone gave no playlist, whichever way it was asked".into());
            self.ready(now);
        }
        let is_over = self.clock.duration.is_some_and(|end| end > 0. && self.clock.position(now) >= end);
        if self.state == State::Ready && self.clock.rate() > 0. && is_over {
            self.clock.set_rate(0., now);
            let uuid = uuid_of(&self.uuid());
            self.tell("notification", "itemPlayedToEnd", [("item", uuid.clone())]);
            self.tell("playbackState", "stopped", [("reason", "ended".into()), ("item", uuid)]);
            self.state = State::Stopped;
        }
    }

    fn take_playlist(&mut self, answer: &Plist, now: f64) {
        let data = answer.get("FCUP_Response_Data").as_data();
        let status = answer.get("FCUP_Response_StatusCode").as_int();
        let status = status.map_or("no status".into(), |status| format!("status {status}"));
        let Some(question) = self.question.take() else {
            return self.say(format!("VIDEO QUEUE: a playlist nobody waits for ({status})"));
        };
        let id = answer.get("FCUP_Response_RequestID").as_int();
        let form = question.sent.iter().find(|(sent, _)| Some(i64::from(*sent)) == id);
        let way = match (form, question.sent.last()) {
            (Some((_, form)), _) => {
                self.works = Some(*form);
                format!("asked with {}", form.name())
            }
            // (it may still be the one before that)
            (None, Some((_, form))) => format!("without our number; the last question was {}", form.name()),
            (None, None) => "nobody has asked yet".into(),
        };
        self.say(format!(
            "VIDEO QUEUE: THE PHONE GIVES A PLAYLIST, {way}, {status}: {}",
            describe_playlist(data)
        ));
        if let Some(seconds) = playlist_seconds(data) {
            self.clock.duration = Some(seconds.min(MAX_TIME));
        }
        match first_entry(data).filter(|url| !is_public(url)) {
            Some(url) if self.playlists < MAX_PLAYLISTS => self.ask(url, now),
            _ => self.ready(now),
        }
    }

    fn insert(&mut self, item: &Plist, now: f64) {
        let location = ["Content-Location", "HLS-Content-Location"].map(|key| item.get(key).as_str());
        let location = location.into_iter().find(|location| !location.is_empty()).unwrap_or("");
        let uuid = item.get("uuid").as_str();
        if self.items.len() >= MAX_ITEMS || location.len() > MAX_URL || uuid.len() > 100 {
            return self.say("VIDEO QUEUE: an item that is too large, or too many: left out".into());
        }
        let app = safe_text(item.get("clientProcName").as_str(), 60);
        let app = if app.is_empty() { "an app".into() } else { format!("\"{app}\"") };
        let place = if location.is_empty() {
            "nothing with an address".into()
        } else {
            let place = if is_public(location) { "a public address" } else { "the playlist is on the phone" };
            format!("{} ({place})", describe_url(location))
        };
        self.say(format!("VIDEO QUEUE: {app} wants to play {place}"));
        let start =
            ["Start-Position", "Start-Position-Seconds"].iter().find_map(|key| seconds(item.get(key)));
        self.items.push_back(Item {
            uuid: uuid.into(),
            location: location.into(),
            start: start.unwrap_or(0.),
        });
        if self.items.len() == 1 {
            self.load("ReasonAddToPlayQueue", now);
        }
    }

    /// A /play of the old way whose reverse connection is missing.
    pub fn play_old(&mut self, url: &str, now: f64) {
        if url.len() <= MAX_URL {
            self.is_old = true;
            self.items = VecDeque::from([Item { uuid: String::new(), location: url.into(), start: 0. }]);
            self.load("", now);
        }
    }

    /// A message of the sender.
    pub fn message(&mut self, message: &Plist, now: f64) {
        let kind = message.get("type").as_str();
        if let Some(answer) = playlist_in(message) {
            return self.take_playlist(answer, now);
        }
        match kind {
            "insertPlayQueueItem" => self.insert(message.get("item"), now),
            "removePlayQueueItem" => {
                let uuid = message.get("item").get("uuid").as_str();
                let uuid = if uuid.is_empty() { message.get("uuid").as_str() } else { uuid };
                let is_current = !self.items.is_empty() && self.uuid() == uuid;
                self.items.retain(|item| item.uuid != uuid);
                self.tell("notification", "itemRemoved", [("item", uuid_of(uuid))]);
                if is_current {
                    self.load("ReasonItemRemoved", now);
                }
            }
            "setRate" => {
                self.rate = message.get("rate").as_real().or(message.get("value").as_real()).unwrap_or(1.);
                if self.state == State::Ready {
                    self.clock.set_rate(self.rate, now);
                    self.tell_state(now);
                }
            }
            "seek" => {
                let wanted = ["time", "position"].iter().find_map(|key| seconds(message.get(key)));
                if let Some(position) = wanted {
                    self.clock.seek(position, now);
                    let item = uuid_of(&self.uuid());
                    let more = [("position", time(position)), ("item", item)];
                    self.tell("notification", "timeJumped", more);
                }
            }
            "stop" => {
                self.items.clear();
                self.question = None;
                self.state = State::Stopped;
                self.clock.set_rate(0., now);
                self.tell("playbackState", "stopped", []);
            }
            // (setProperty and whatever there is else: only seen in the log)
            _ => {}
        }
        if message.get("kind").as_str() == "request" {
            let mut answer = Plist::dict([
                ("type", kind.into()),
                ("kind", "response".into()),
                ("messageID", message.get("messageID").clone()),
            ]);
            if kind == "playbackInfo" {
                let mut info = self.info(now);
                info.set("item", uuid_of(&self.uuid()));
                answer.set("info", info);
            }
            self.out.push(Output::Tell(answer));
        }
    }

    pub fn take_output(&mut self) -> Vec<Output> {
        std::mem::take(&mut self.out)
    }
}

/// Counts how often each kind of message came, to write only the first ones.
#[derive(Default)]
struct Kinds(Vec<(String, u32)>);

impl Kinds {
    fn is_worth_a_line(&mut self, message: &Plist) -> bool {
        let part = |key| safe_text(message.get(key).as_str(), 40);
        let kind = [part("type"), part("name"), part("property")].join(" ");
        if let Some((_, count)) = self.0.iter_mut().find(|(known, _)| *known == kind) {
            *count = count.saturating_add(1);
            return *count <= REPEATS;
        }
        let has_room = self.0.len() < MAX_KINDS;
        if has_room {
            self.0.push((kind, 1));
        }
        has_room
    }

    fn summary(&self) -> String {
        self.0.iter().map(|(kind, count)| format!("{} x{count}", kind.trim())).collect::<Vec<_>>().join(", ")
    }
}

enum Input {
    Message(Plist),
    OldPlay(String),
}

/// The thread which speaks with the sender. It isn't waited for: it ends when the queue is dropped.
struct Worker {
    reporter: Reporter,
    channel: CurrentChannel,
    stream: u32,
    queue: Queue,
    received: Kinds,
    sent: Kinds,
    stop: Arc<AtomicBool>,
}

impl Worker {
    fn post(&self, path: &str, stream: u32, content_type: &str, body: &[u8]) -> io::Result<u16> {
        // (the sender may open the event channel after the first command)
        for _ in 0..50 {
            if self.stop.load(Acquire) {
                break;
            }
            if let Some(channel) = current(&self.channel) {
                return channel.send(path, stream, content_type, body);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err(io::Error::new(io::ErrorKind::NotConnected, "there is no event channel"))
    }

    fn put_out(&mut self, output: Output) {
        const BINARY: &str = "application/x-apple-binary-plist";
        let said = |result: io::Result<u16>| {
            result.map_or_else(|e| format!("no answer ({e})"), |status| status.to_string())
        };
        match output {
            Output::Log(text) => self.reporter.say(text),
            Output::Tell(message) => {
                let result = self.post("/command", self.stream, BINARY, &wrap(&message).to_binary());
                let is_fine = matches!(result, Ok(200..300));
                if self.sent.is_worth_a_line(&message) || !is_fine {
                    let name = [message.get("type").as_str(), message.get("name").as_str()].join(" ");
                    self.reporter.say(format!("video queue: we tell {} -> {}", name.trim(), said(result)));
                }
            }
            Output::Ask { form, id, url, item } => {
                let result = match form {
                    Form::UnhandledUrl => {
                        let message = Plist::dict([
                            ("type", "unhandledURL".into()),
                            ("kind", "request".into()),
                            ("request", playlist_request_body(&url, id, None)),
                            ("item", uuid_of(&item)),
                        ]);
                        self.post("/command", self.stream, BINARY, &wrap(&message).to_binary())
                    }
                    Form::WrappedOld => {
                        let body = wrap(&playlist_event(&url, id, &item)).to_binary();
                        self.post("/command", self.stream, BINARY, &body)
                    }
                    Form::PlainOld => {
                        let body = playlist_event(&url, id, &item).to_binary();
                        self.post("/command", self.stream, BINARY, &body)
                    }
                    Form::XmlEvent => {
                        let body = super::app::xml(&playlist_event(&url, id, &item));
                        self.post("/event", self.stream, super::app::XML_TYPE, &body)
                    }
                };
                let (url, name) = (describe_url(&url), form.name());
                self.reporter
                    .say(format!("video queue: we ask for {url}, question {id}, {name} -> {}", said(result)));
            }
        }
    }

    fn run(mut self, inputs: &std::sync::mpsc::Receiver<Input>) {
        let start = Instant::now();
        let now = || start.elapsed().as_secs_f64();
        while !self.stop.load(Acquire) {
            match inputs.recv_timeout(Duration::from_millis(100)) {
                Ok(Input::Message(message)) => {
                    if self.received.is_worth_a_line(&message) {
                        self.reporter.say(format!("video queue: the sender says {}", describe(&message)));
                    }
                    self.queue.message(&message, now());
                }
                Ok(Input::OldPlay(url)) => self.queue.play_old(&url, now()),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            self.queue.tick(now());
            for output in self.queue.take_output() {
                self.put_out(output);
            }
        }
        self.reporter.say(format!(
            "video queue: over. The sender said: {}. We told: {}",
            self.received.summary(),
            self.sent.summary()
        ));
    }
}

pub struct VideoQueue {
    stream: u32,
    inputs: SyncSender<Input>,
    stop: Arc<AtomicBool>,
}

impl VideoQueue {
    /// `stream`: its number, 0 for the old way.
    pub fn start(stream: u32, channel: CurrentChannel, reporter: Reporter) -> io::Result<Self> {
        let (inputs, receiver) = sync_channel(MAX_WAITING);
        let stop = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            reporter,
            channel,
            stream,
            queue: Queue::default(),
            received: Kinds::default(),
            sent: Kinds::default(),
            stop: stop.clone(),
        };
        std::thread::Builder::new().name("video test queue".into()).spawn(move || worker.run(&receiver))?;
        Ok(Self { stream, inputs, stop })
    }

    pub fn stream(&self) -> u32 {
        self.stream
    }

    /// The body of a /command (or /action). False: it can't be used, or too many are waiting.
    pub fn take(&self, body: &[u8]) -> bool {
        unwrap_command(body).is_some_and(|message| self.inputs.try_send(Input::Message(message)).is_ok())
    }

    pub fn play_old(&self, url: String) {
        let _ = self.inputs.try_send(Input::OldPlay(url));
    }
}

impl Drop for VideoQueue {
    fn drop(&mut self) {
        self.stop.store(true, Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fuzz_tests::random_plist;
    use crate::test_fuzz::fuzz;

    const MASTER: &str = "mlhls://localhost/master.m3u8";
    const MEDIA: &str = "mlhls://localhost/itag/1/media.m3u8";

    fn insert(location: &str) -> Plist {
        let item = Plist::dict([
            ("uuid", "ITEM".into()),
            ("mediaType", "streaming".into()),
            ("Content-Location", location.into()),
            ("Start-Position", time(5.)),
        ]);
        Plist::dict([("type", "insertPlayQueueItem".into()), ("item", item)])
    }

    fn playlist(id: u32, text: &str) -> Plist {
        let params = Plist::dict([
            ("FCUP_Response_RequestID", id.into()),
            ("FCUP_Response_StatusCode", 200.into()),
            ("FCUP_Response_Data", text.as_bytes().to_vec().into()),
        ]);
        Plist::dict([("type", "unhandledURLResponse".into()), ("params", params)])
    }

    /// The news without their content, and the questions.
    fn names(queue: &mut Queue) -> Vec<String> {
        let name = |output: Output| match output {
            Output::Tell(m) => {
                let last = if m.has("messageID") { "kind" } else { "name" };
                Some(format!("{} {}", m.get("type").as_str(), m.get(last).as_str()))
            }
            Output::Ask { form, id, url, .. } => Some(format!("ask {id} {form:?} {url}")),
            Output::Log(_) => None,
        };
        queue.take_output().into_iter().filter_map(name).collect()
    }

    #[test]
    fn plays_a_video_of_the_phone() {
        let mut queue = Queue::default();
        queue.message(&insert(MASTER), 0.);
        assert_eq!(
            names(&mut queue),
            [
                "notification currentItemChanged".to_owned(),
                "playbackState loading".into(),
                format!("ask 101 UnhandledUrl {MASTER}")
            ]
        );
        queue.message(&playlist(101, &format!("#EXTM3U\n#EXT-X-STREAM-INF:X=1\n{MEDIA}\n")), 1.);
        assert_eq!(names(&mut queue), [format!("ask 102 UnhandledUrl {MEDIA}")]);
        let media =
            "#EXTM3U\n#EXTINF:10.5,\nhttps://a.b/1.ts\n#EXTINF:9.5,\nhttps://a.b/2.ts\n#EXT-X-ENDLIST\n";
        queue.message(&playlist(102, media), 2.);
        assert_eq!(names(&mut queue).last().unwrap(), "playbackState playing");
        let position = |queue: &mut Queue, now: f64| {
            let ask = Plist::dict([
                ("type", "playbackInfo".into()),
                ("kind", "request".into()),
                ("messageID", 7.into()),
            ]);
            queue.message(&ask, now);
            let Some(Output::Tell(answer)) = queue.take_output().pop() else { panic!() };
            assert_eq!(answer.get("messageID").as_int(), Some(7));
            let info = answer.get("info");
            assert_eq!(seconds(info.get("duration")), Some(20.));
            (seconds(info.get("position")).unwrap(), info.get("playbackState").as_str().to_owned())
        };
        // (it starts at 5 s)
        assert_eq!(position(&mut queue, 4.), (7., "playing".into()));
        let rate = |rate: f64| Plist::dict([("type", "setRate".into()), ("rate", rate.into())]);
        queue.message(&rate(0.), 5.);
        assert_eq!(names(&mut queue), ["playbackState paused"]);
        assert_eq!(position(&mut queue, 9.), (8., "paused".into()));
        let seek = Plist::dict([
            ("type", "seek".into()),
            ("kind", "request".into()),
            ("messageID", 8.into()),
            ("time", time(18.)),
        ]);
        queue.message(&seek, 9.);
        assert_eq!(names(&mut queue), ["notification timeJumped", "seek response"]);
        queue.message(&rate(1.), 10.);
        queue.tick(11.);
        assert_eq!(names(&mut queue), ["playbackState playing"]);
        queue.tick(12.5);
        assert_eq!(names(&mut queue), ["notification itemPlayedToEnd", "playbackState stopped"]);
        queue.message(&Plist::dict([("type", "stop".into())]), 13.);
        assert_eq!(names(&mut queue), ["playbackState stopped"]);
    }

    #[test]
    fn asks_in_every_way() {
        let mut queue = Queue::default();
        queue.message(&insert(MASTER), 0.);
        names(&mut queue);
        let mut asked = Vec::new();
        for tenth in 1..200 {
            queue.tick(f64::from(tenth) / 10.);
            asked.extend(names(&mut queue).iter().filter_map(|n| n.split(' ').nth(2).map(str::to_owned)));
        }
        assert_eq!(asked, ["WrappedOld", "PlainOld", "XmlEvent"]);
        assert_eq!(queue.state_name(), "playing");

        // a late answer to the first question counts, and tells which way works
        let mut queue = Queue::default();
        queue.message(&insert(MASTER), 0.);
        queue.tick(3.1);
        queue.message(&playlist(101, &format!("#EXTM3U\n{MEDIA}\n")), 3.5);
        assert_eq!(names(&mut queue).last().unwrap(), &format!("ask 103 UnhandledUrl {MEDIA}"));
        queue.message(&insert("https://example.org/a.mp4"), 4.);
        assert_eq!(queue.items.len(), 2);
    }

    #[test]
    fn the_old_way_without_a_reverse_connection() {
        let mut queue = Queue::default();
        queue.play_old(MASTER, 0.);
        queue.tick(1.);
        assert!(names(&mut queue).is_empty());
        queue.tick(3.);
        assert_eq!(names(&mut queue), [format!("ask 101 XmlEvent {MASTER}")]);
    }

    #[test]
    fn times() {
        assert_eq!(seconds(&time(2.5)), Some(2.5));
        assert_eq!(seconds(&3.into()), Some(3.));
        let odd = |value: i64, scale: i64, flags: i64| {
            let items = [("value", value.into()), ("timescale", scale.into()), ("flags", flags.into())];
            seconds(&Plist::dict(items))
        };
        assert_eq!(odd(5, 0, 1), None);
        assert_eq!(odd(0, 0, 1), None);
        assert_eq!(odd(5, 1, 0), None);
        assert_eq!(odd(i64::MAX, 1, 1), Some(MAX_TIME));
        assert_eq!(odd(-5, 1, 1), Some(0.));
        assert_eq!(seconds(&f64::NAN.into()), None);
    }

    /// Anything as a command: nothing breaks, and nothing grows without a limit.
    #[test]
    fn damaged_commands() {
        let known = [
            insert(MASTER),
            insert("https://example.org/a.m3u8"),
            playlist(101, "#EXTM3U\n#EXTINF:1e308,\nmlhls://a/b\n"),
            Plist::dict([("type", "setRate".into()), ("rate", f64::NAN.into())]),
            Plist::dict([("type", "seek".into()), ("kind", "request".into()), ("time", time(1e6))]),
            Plist::dict([("type", "removePlayQueueItem".into()), ("item", uuid_of("ITEM"))]),
            Plist::dict([("type", "playbackInfo".into()), ("kind", "request".into())]),
            Plist::dict([("type", "stop".into())]),
        ];
        fuzz(1500, |random| {
            let mut queue = Queue::default();
            let mut now = 0.;
            for _ in 0..random.below(40) {
                now += random.below(40) as f64 / 10.;
                let mut message = random.pick(&known).clone();
                if random.chance(3) {
                    let keys = ["type", "item", "params", "rate", "time", "kind", "messageID", "uuid"];
                    message.set(random.pick(&keys), random_plist(random, 3));
                }
                let mut body =
                    if random.chance(2) { wrap(&message).to_binary() } else { message.to_binary() };
                if random.chance(4) {
                    random.damage(&mut body);
                }
                if let Some(message) = unwrap_command(&body) {
                    queue.message(&message, now);
                    describe(&message);
                }
                queue.tick(now);
                assert!(queue.take_output().len() < 20 && queue.items.len() <= MAX_ITEMS);
                assert!((0. ..=MAX_TIME).contains(&queue.clock.position(now)));
            }
        });
    }
}
