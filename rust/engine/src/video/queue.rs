//! The video of apps, the way iOS uses with a receiver that has the play queue (the features 33 and 49): a
//! remote control stream (type 130, controlType 1) without a port. The commands come as POST /command on
//! the connection of the session, the news go back on its event channel. A [`VideoHost`] plays; without one a
//! clock stands in for the player, so the phone stays connected and its controls work.
//!
//! What the messages look like is known from public descriptions and recordings; no code was taken:
//! https://github.com/draczer01/mirrorbridge (mirrorbridge/airplay_queue.py), https://github.com/stupside/castor
//! (pull request 86, what an LG TV reports) and https://github.com/abdelaziz-mahdy/dart_cast (doc/AIRPLAY.md),
//! all MIT.

use super::app::{playlist_event, playlist_request_body};
use super::describe::{
    describe, describe_playlist, describe_url, first_entry, name_for_people, playlist_seconds, safe_text,
};
use super::ending::Ending;
use super::log::Reporter;
use super::stream::{
    Asker, Phase, Played, Start, Status, Video, VideoHost, VideoPlayer, is_on_phone, new_session,
};
use crate::airplay2::events::{CurrentChannel, current};
use crate::airplay2::plist::Plist;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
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
/// Questions at the same time: a player reads the sound and the picture at once.
const MAX_QUESTIONS: usize = 8;
/// So long a player waits for a playlist.
const PLAYLIST_TIME: Duration = Duration::from_secs(20);
/// So long after the current item was taken away the sender may give another one, before we say that it's over.
/// For another quality YouTube takes the video away and gives it again; told "stopped", iOS hangs up.
const GAP: f64 = 2.;
/// Players which are ending at the same time. More: the queue waits for the first.
const MAX_CLOSING: usize = 4;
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

/// Lines about answers, for one queue.
const MAX_TOLD: usize = 20;
/// As in the log of a player of Apple. The last one is documented for that log
/// (AVPlayerItemAccessLogEvent.indicatedBitrate), but nobody has written that it's sent this way, too.
const ACCESS_FIELDS: [&str; 14] = [
    "uri",
    "cs-guid",
    "bytes",
    "sc-count",
    "c-start-time",
    "c-startup-time",
    "c-duration-downloaded",
    "c-duration-watched",
    "c-stalls",
    "c-overdue",
    "c-frames-dropped",
    "s-ip-changes",
    "c-observed-bitrate",
    "sc-indicated-bitrate",
];

fn access_entry(played: &Played, guid: &str) -> Plist {
    let count = |value: u32| Plist::from(i64::from(value));
    let values: [Plist; 14] = [
        played.location.as_str().into(),
        guid.into(),
        (played.bytes as i64).into(),
        count(played.parts),
        played.start.into(),
        played.startup.into(),
        played.loaded.into(),
        played.watched.into(),
        count(played.stalls),
        count(played.late),
        count(played.dropped),
        count(0),
        played.speed.into(),
        f64::from(played.bandwidth).into(),
    ];
    Plist::Dict(ACCESS_FIELDS.iter().map(|name| (*name).to_owned()).zip(values).collect())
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
    /// the same for everybody's log
    Told(String),
    /// for the player: a new one, with the address of the video
    Open(String, Start),
    Close,
    Rate(f64),
    Seek(f64),
    /// the answer to [`Queue::want`]; None: there is none
    Give(u32, Option<Vec<u8>>),
}

#[derive(Debug)]
struct Question {
    url: String,
    /// who waits for it; None: only the log
    asker: Option<u32>,
    /// the ways which weren't tried yet, the next one first
    forms: VecDeque<Form>,
    /// when the next one is due
    next: f64,
    /// those sent, with their numbers
    sent: Vec<(u32, Form)>,
}

struct Item {
    /// of the app, for people
    app: String,
    uuid: String,
    location: String,
    start: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    Loading,
    Ready,
    /// the item was taken away, and there may be another one at once: until this time
    Between(Deadline),
    Stopped,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Deadline(f64);

impl Eq for Deadline {}

/// The queue without its connection: messages go in, answers and news come out.
pub struct Queue {
    items: VecDeque<Item>,
    state: State,
    clock: PretendClock,
    /// what the sender wants, also while it's loading
    rate: f64,
    questions: Vec<Question>,
    /// the way that worked
    works: Option<Form>,
    playlists: u32,
    last_request: u32,
    /// a /play of the old way: only the playlist is asked for
    is_old: bool,
    /// a real one plays, else the clock pretends
    has_player: bool,
    /// a player was opened and not closed
    is_open: bool,
    is_waiting: bool,
    /// the languages the phone wants
    languages: Arc<Mutex<Vec<String>>>,
    /// how it said so
    selection: Plist,
    /// what the player has played of the current item
    played: Vec<Played>,
    /// the lines about answers
    told: Vec<String>,
    out: Vec<Output>,
}

impl Default for Queue {
    fn default() -> Self {
        Self {
            items: VecDeque::new(),
            state: State::Idle,
            clock: PretendClock::default(),
            rate: 1.,
            questions: Vec::new(),
            works: None,
            playlists: 0,
            last_request: FIRST_REQUEST - 1,
            is_old: false,
            has_player: false,
            is_open: false,
            is_waiting: false,
            languages: Arc::default(),
            selection: Plist::Null,
            played: Vec::new(),
            told: Vec::new(),
            out: Vec::new(),
        }
    }
}

/// The language of the sound in a selection of media: each entry has a kind ("soun") and a language.
fn sound_languages(selection: &Plist) -> Vec<String> {
    let mut found = Vec::new();
    for entry in selection.as_array().iter().take(16) {
        let Plist::Dict(items) = entry else { continue };
        let is_sound = items.iter().any(|(key, value)| key.contains("MediaType") && value.as_str() == "soun");
        let language =
            items.iter().filter(|(key, _)| key.contains("Language")).map(|(_, value)| value.as_str());
        let is_tag = |tag: &&str| {
            (2..=35).contains(&tag.len()) && tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        };
        if is_sound {
            found.extend(language.filter(is_tag).map(str::to_owned));
        }
    }
    found.truncate(8);
    found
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
            ("playbackLikelyToKeepUp", (is_ready && !self.is_waiting).into()),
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
            State::Loading | State::Between(_) => "loading",
            State::Ready if self.is_waiting => "loading",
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
        (self.playlists, self.is_waiting) = (0, false);
        self.forget_questions();
        self.played.clear();
        self.clock = PretendClock::default();
        let Some(item) = self.items.front() else {
            return self.stopped();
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
        if self.has_player && !location.is_empty() {
            self.is_open = true;
            self.out.push(Output::Open(location, Start { position: start, rate: self.rate, volume: 1. }));
        } else if location.is_empty() || !is_on_phone(&location) {
            self.ready(now);
        } else {
            self.playlists += 1;
            self.ask(location, None, now);
        }
    }

    /// Nobody waits for the answers any more.
    fn forget_questions(&mut self) {
        let askers = self.questions.drain(..).filter_map(|question| question.asker);
        self.out.extend(askers.map(|asker| Output::Give(asker, None)));
    }

    fn close(&mut self) {
        if std::mem::take(&mut self.is_open) {
            self.out.push(Output::Close);
        }
    }

    fn stopped(&mut self) {
        self.close();
        self.state = State::Stopped;
        self.tell("playbackState", "stopped", []);
    }

    /// Nothing is left in the queue. The last picture stays for the moment, without sound.
    fn wait_for_another(&mut self, now: f64) {
        self.state = State::Between(Deadline(now + GAP));
        self.forget_questions();
        self.is_waiting = false;
        self.clock.set_rate(0., now);
        if self.is_open {
            self.out.push(Output::Rate(0.));
        }
    }

    fn remove(&mut self, uuid: &str, now: f64) {
        // (only the first one: the next may have the same)
        let place = self.items.iter().position(|item| item.uuid == uuid);
        if let Some(place) = place {
            self.items.remove(place);
        }
        self.tell("notification", "itemRemoved", [("item", uuid_of(uuid))]);
        if place != Some(0) {
            return;
        }
        let is_over = !matches!(self.state, State::Loading | State::Ready);
        if self.items.is_empty() && !is_over {
            self.wait_for_another(now);
        } else {
            self.load("ReasonItemRemoved", now);
        }
    }

    fn seek(&mut self, message: &Plist, now: f64) {
        let uuid = message.get("item").get("uuid").as_str();
        let wanted = ["time", "position"].iter().find_map(|key| seconds(message.get(key)));
        let Some(position) = wanted.filter(|_| !self.items.is_empty()) else { return };
        if !uuid.is_empty() && uuid != self.uuid() {
            return self.say("VIDEO QUEUE: a jump in another item than the current one: left out".into());
        }
        // (while it's loading it begins there: neither the player nor we have said anything else yet)
        if let Some(item) = self.items.front_mut() {
            item.start = position;
        }
        if self.is_open {
            self.out.push(Output::Seek(position));
            // (from the end it goes back into the video)
            if self.state == State::Stopped {
                self.state = State::Ready;
            }
        }
        self.clock.seek(position, now);
        let more = [("position", time(position)), ("item", uuid_of(&self.uuid()))];
        self.tell("notification", "timeJumped", more);
    }

    /// The player needs a playlist of the phone. The answer comes as [`Output::Give`] with this number.
    pub fn want(&mut self, url: String, asker: u32, now: f64) {
        if self.questions.len() >= MAX_QUESTIONS || url.len() > MAX_URL {
            self.out.push(Output::Give(asker, None));
        } else {
            self.ask(url, Some(asker), now);
        }
    }

    /// What the player does.
    pub fn player(&mut self, status: &Status, now: f64) {
        if !self.has_player || !matches!(self.state, State::Loading | State::Ready) {
            return;
        }
        let was_waiting = std::mem::replace(&mut self.is_waiting, status.is_waiting);
        self.clock.duration = status.duration.map(|seconds| seconds.clamp(0., MAX_TIME));
        let is_running = status.phase == Phase::Ready && !status.is_waiting;
        // (between two looks at it the position goes on)
        self.clock.rate = if is_running { self.rate.clamp(0., 4.) } else { 0. };
        if status.position.is_finite() {
            self.clock.seek(status.position.clamp(0., MAX_TIME), now);
        }
        let uuid = uuid_of(&self.uuid());
        match status.phase {
            Phase::Opening => {}
            // (it has begun, but there isn't enough yet)
            Phase::Ready if self.state == State::Loading && status.is_waiting => {}
            Phase::Ready if self.state == State::Loading => {
                self.out.push(Output::Told("a video of an app plays".into()));
                self.state = State::Ready;
                self.tell_ready(now);
            }
            Phase::Ready if was_waiting != status.is_waiting => {
                let value = !status.is_waiting;
                let more = [("value", value.into()), ("itemCurrent", uuid)];
                self.tell("notification", "playbackLikelyToKeepUp", more);
                self.tell_state(now);
            }
            Phase::Ready => {}
            Phase::Ended => self.at_end(now),
            Phase::Failed => {
                self.state = State::Stopped;
                let mut message = Plist::dict([("type", "error".into()), ("uuid", self.uuid().into())]);
                message.set("error", Plist::dict([("domain", "".into()), ("code", (-60009).into())]));
                self.out.push(Output::Tell(message));
                self.tell("playbackState", "stopped", [("item", uuid)]);
                self.close();
            }
            Phase::Closed => self.end(now),
        }
    }

    /// The playback is over, whoever wanted that.
    pub fn end(&mut self, now: f64) {
        self.items.clear();
        self.forget_questions();
        self.is_waiting = false;
        self.clock.set_rate(0., now);
        self.stopped();
    }

    fn at_end(&mut self, now: f64) {
        self.clock.set_rate(0., now);
        let uuid = uuid_of(&self.uuid());
        self.tell("notification", "itemPlayedToEnd", [("item", uuid.clone())]);
        if self.has_player && self.items.len() > 1 {
            self.items.pop_front();
            return self.load("ReasonAdvance", now);
        }
        self.tell("playbackState", "stopped", [("reason", "ended".into()), ("item", uuid)]);
        self.state = State::Stopped;
    }

    fn ask(&mut self, url: String, asker: Option<u32>, now: f64) {
        let forms = match self.works {
            Some(form) => VecDeque::from([form]),
            None if self.is_old => {
                VecDeque::from([Form::XmlEvent, Form::PlainOld, Form::WrappedOld, Form::UnhandledUrl])
            }
            None => VecDeque::from(Form::ALL),
        };
        // (the sender of the old way may still open its reverse connection)
        let next = if self.is_old && self.works.is_none() { now + ANSWER_TIME } else { now };
        self.questions.push(Question { url, asker, forms, next, sent: Vec::new() });
        self.tick(now);
    }

    /// As far as a real player would have something to show now.
    fn ready(&mut self, now: f64) {
        self.state = State::Ready;
        self.clock.set_rate(self.rate, now);
        self.clock.seek(self.clock.position, now);
        self.tell_ready(now);
    }

    fn tell_ready(&mut self, now: f64) {
        let uuid = uuid_of(&self.uuid());
        self.tell("notification", "seekableTimeRangesChanged", [("item", uuid.clone())]);
        self.tell("notification", "playbackLikelyToKeepUp", [("value", true.into()), ("itemCurrent", uuid)]);
        self.tell_state(now);
    }

    /// Called often: what is due by the time.
    pub fn tick(&mut self, now: f64) {
        if matches!(self.state, State::Between(Deadline(end)) if now >= end) {
            self.stopped();
        }
        let item = self.uuid();
        let mut unanswered = Vec::new();
        for question in self.questions.iter_mut().filter(|question| now >= question.next) {
            if let Some(form) = question.forms.pop_front() {
                self.last_request += 1;
                let id = self.last_request;
                question.sent.push((id, form));
                question.next = now + ANSWER_TIME;
                self.out.push(Output::Ask { form, id, url: question.url.clone(), item: item.clone() });
            } else {
                question.next = f64::INFINITY;
                unanswered.push(question.asker);
            }
        }
        self.questions.retain(|question| question.next < f64::INFINITY);
        for asker in unanswered {
            self.out.push(Output::Told(
                "the phone gave no playlist for its video, whichever way it was asked".into(),
            ));
            match asker {
                Some(asker) => self.out.push(Output::Give(asker, None)),
                None => self.ready(now),
            }
        }
        if self.has_player {
            return;
        }
        let is_over = self.clock.duration.is_some_and(|end| end > 0. && self.clock.position(now) >= end);
        if self.state == State::Ready && self.clock.rate() > 0. && is_over {
            self.at_end(now);
        }
    }

    fn take_playlist(&mut self, answer: &Plist, now: f64) {
        let data = answer.get("FCUP_Response_Data").as_data();
        let status = answer.get("FCUP_Response_StatusCode").as_int();
        let status = status.map_or("no status".into(), |status| format!("status {status}"));
        let id = answer.get("FCUP_Response_RequestID").as_int();
        let url = answer.get("FCUP_Response_URL").as_str();
        let has_id = |question: &Question| question.sent.iter().any(|(sent, _)| Some(i64::from(*sent)) == id);
        let known = self.questions.iter().position(has_id);
        let known = known.or_else(|| self.questions.iter().position(|question| question.url == url));
        // (without any hint it's for the only one there is; with one it's for one of the item before)
        let has_hint = id.is_some() || !url.is_empty();
        let known = known.or_else(|| (self.questions.len() == 1 && !has_hint).then_some(0));
        let Some(known) = known else {
            return self.say(format!("VIDEO QUEUE: a playlist nobody waits for ({status})"));
        };
        let question = self.questions.remove(known);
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
        if let Some(asker) = question.asker {
            return self.out.push(Output::Give(asker, Some(data.to_vec()).filter(|data| !data.is_empty())));
        }
        if let Some(seconds) = playlist_seconds(data) {
            self.clock.duration = Some(seconds.min(MAX_TIME));
        }
        match first_entry(data).filter(|url| is_on_phone(url)) {
            Some(url) if self.playlists < MAX_PLAYLISTS => {
                self.playlists += 1;
                self.ask(url, None, now);
            }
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
            let place =
                if is_on_phone(location) { "the playlist is on the phone" } else { "a public address" };
            format!("{} ({place})", describe_url(location))
        };
        self.say(format!("VIDEO QUEUE: {app} wants to play {place}"));
        let start =
            ["Start-Position", "Start-Position-Seconds"].iter().find_map(|key| seconds(item.get(key)));
        self.choose_languages(item.get("selectedMediaArray"));
        self.selection = item.get("selectedMediaArray").clone();
        self.items.push_back(Item {
            app: name_for_people(item.get("clientProcName").as_str()),
            uuid: uuid.into(),
            location: location.into(),
            start: start.unwrap_or(0.),
        });
        // (the one before is over: this one comes next, whether or not it was removed)
        if self.items.len() > 1 && self.state == State::Stopped {
            self.items.drain(..self.items.len() - 1);
        }
        if self.items.len() == 1 {
            self.load("ReasonAddToPlayQueue", now);
        }
    }

    fn choose_languages(&mut self, selection: &Plist) {
        let languages = sound_languages(selection);
        if !languages.is_empty() {
            self.say(format!("VIDEO QUEUE: the phone wants the sound in {}", languages.join(", ")));
            *self.languages.lock().unwrap_or_else(PoisonError::into_inner) = languages;
        }
    }

    /// A /play of the old way whose reverse connection is missing.
    pub fn play_old(&mut self, url: &str, now: f64) {
        if url.len() <= MAX_URL {
            self.is_old = true;
            self.items = VecDeque::from([Item {
                app: String::new(),
                uuid: String::new(),
                location: url.into(),
                start: 0.,
            }]);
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
                self.remove(uuid, now);
            }
            "setRate" => {
                self.rate = message.get("rate").as_real().or(message.get("value").as_real()).unwrap_or(1.);
                if !self.rate.is_finite() {
                    self.rate = 0.;
                }
                if self.is_open && matches!(self.state, State::Loading | State::Ready) {
                    self.out.push(Output::Rate(self.rate.clamp(0., 4.)));
                }
                if self.state == State::Ready {
                    self.clock.set_rate(self.rate, now);
                    self.tell_state(now);
                }
            }
            "seek" => self.seek(message, now),
            "stop" => self.end(now),
            "setProperty" => {
                if message.get("property").as_str() == "selectedMediaArray" {
                    self.selection = message.get("value").clone();
                }
                for value in [message.get("value"), message.get("params"), message.get("selectedMediaArray")]
                {
                    self.choose_languages(value);
                }
            }
            // (whatever there is else: only seen in the log)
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
            let property = message.get("property").as_str();
            if let Some(value) = self.property(property).filter(|_| kind == "property") {
                answer.set("property", Plist::from(property));
                answer.set("errorCode", Plist::from(0));
                answer.set("value", value);
                self.tell_property(property);
            }
            self.out.push(Output::Tell(answer));
        }
    }

    /// What the app may want to know. The names are those of an Apple TV
    /// (https://nto.github.io/AirPlay.html, /getProperty); what isn't known stays without a value.
    fn property(&self, name: &str) -> Option<Plist> {
        match name {
            "playbackAccessLog" => {
                let guid = self.uuid();
                let entries = self.played.iter().map(|played| access_entry(played, &guid));
                Some(entries.collect::<Vec<_>>().into())
            }
            // (nobody has seen what would be in it)
            "playbackErrorLog" => Some(Vec::<Plist>::new().into()),
            "selectedMediaArray" => Some(self.selection.clone()).filter(|value| *value != Plist::Null),
            _ => None,
        }
    }

    /// For the log: without the addresses, and only if it's something new.
    fn tell_property(&mut self, name: &str) {
        let text = match self.played.last().filter(|_| name == "playbackAccessLog") {
            Some(played) => {
                let (width, height) = played.size;
                format!(
                    "{name}: {} entries, the last one says {width}x{height} with {:.1} Mbit/s ({})",
                    self.played.len(),
                    f64::from(played.bandwidth) / 1e6,
                    ACCESS_FIELDS.join(", ")
                )
            }
            None => format!("{name}: nothing special"),
        };
        if self.told.len() < MAX_TOLD && !self.told.contains(&text) {
            self.say(format!("VIDEO QUEUE: the phone asks for {text}"));
            self.told.push(text);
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
    /// the player needs a playlist of the phone
    Want(String, SyncSender<Option<Vec<u8>>>),
}

/// What a queue has to have for playing.
#[derive(Clone)]
pub struct Playing {
    pub host: Arc<dyn VideoHost>,
    /// the volume of the receiver, 0 to 1
    pub volume: Arc<dyn Fn() -> f64 + Send + Sync>,
    /// Goes on with each thing that is played, of whatever kind and by whomever: the one before ends.
    pub turn: Arc<AtomicU64>,
    /// Ends the music.
    pub take_over: Arc<dyn Fn(u64) + Send + Sync>,
    /// that of the connection
    pub ending: Arc<Ending>,
}

impl Playing {
    /// Asks the phone, through the thread of the queue.
    fn asker(inputs: SyncSender<Input>) -> Asker {
        Box::new(move |url, is_over| {
            let (sender, answer) = sync_channel(1);
            inputs.try_send(Input::Want(url.into(), sender)).ok()?;
            let end = Instant::now() + PLAYLIST_TIME;
            while Instant::now() < end && !is_over.load(Acquire) {
                match answer.recv_timeout(Duration::from_millis(50)) {
                    Ok(data) => return data,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return None,
                }
            }
            None
        })
    }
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
    playing: Option<Playing>,
    inputs: SyncSender<Input>,
    player: Option<Box<dyn VideoPlayer>>,
    /// the players from before, on their way out
    closing: Vec<JoinHandle<()>>,
    turn: u64,
    session: u32,
    volume: f64,
    /// who waits for a playlist
    askers: Vec<(u32, SyncSender<Option<Vec<u8>>>)>,
    last_asker: u32,
}

impl Worker {
    /// Ends the player, without waiting for it: the sender waits for answers.
    fn close(&mut self) {
        let Some(player) = self.player.take() else { return };
        // (its sound ends at once)
        player.set_rate(0.);
        self.closing.retain(|thread| !thread.is_finished());
        if self.closing.len() >= MAX_CLOSING {
            let _ = self.closing.remove(0).join();
        }
        // (without a thread it goes here, with the closure)
        let thread = std::thread::Builder::new().name("video end".into()).spawn(move || drop(player));
        self.closing.extend(thread);
    }

    fn open(&mut self, location: String, start: Start) {
        // (the window goes from the one before to the new one, see the stage: only one has it)
        self.close();
        let Some(playing) = &self.playing else { return };
        self.turn = playing.turn.fetch_add(1, AcqRel) + 1;
        (playing.take_over)(self.turn);
        self.volume = (playing.volume)();
        let (languages, ask) = (self.queue.languages.clone(), Playing::asker(self.inputs.clone()));
        let name = self.queue.items.front().map(|item| item.app.clone()).unwrap_or_default();
        let ending = playing.ending.clone();
        let video = Video { name, location, languages, session: self.session, ask, ending };
        let start = Start { volume: self.volume, ..start };
        self.player = playing.host.open(&self.reporter, video, start);
        if self.player.is_none() {
            let status = Status { phase: Phase::Failed, position: 0., duration: None, is_waiting: false };
            self.queue.player(&status, 0.);
        }
    }

    /// Looks after the player.
    fn watch(&mut self, now: f64) {
        let (Some(playing), Some(player)) = (&self.playing, &self.player) else { return };
        if playing.turn.load(Acquire) != self.turn {
            self.reporter.say("video queue: something else is played now");
            return self.queue.end(now);
        }
        let volume = (playing.volume)();
        if volume != self.volume {
            self.volume = volume;
            player.set_volume(volume);
        }
        self.queue.player(&player.status(), now);
        self.queue.played = player.played();
    }

    fn post(&self, path: &str, stream: u32, content_type: &str, body: &[u8]) -> io::Result<u16> {
        // (the sender may open the event channel after the first command)
        for _ in 0..50 {
            if self.stop.load(Acquire) {
                let text = "the sender has ended the stream for videos";
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, text));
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
            Output::Told(text) => self.reporter.tell(text),
            Output::Open(location, start) => self.open(location, start),
            Output::Close => self.close(),
            Output::Rate(rate) => {
                if let Some(player) = &self.player {
                    player.set_rate(rate);
                }
            }
            Output::Seek(seconds) => {
                if let Some(player) = &self.player {
                    player.seek(seconds);
                }
            }
            Output::Give(asker, data) => {
                if let Some(at) = self.askers.iter().position(|(known, _)| *known == asker) {
                    let _ = self.askers.remove(at).1.try_send(data);
                }
            }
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

    fn put_all_out(&mut self) {
        for output in self.queue.take_output() {
            self.put_out(output);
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
                Ok(Input::Want(url, sender)) => {
                    self.last_asker = self.last_asker.wrapping_add(1);
                    self.askers.push((self.last_asker, sender));
                    self.queue.want(url, self.last_asker, now());
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            // (first a new player, if there is one: else the old one would speak for the new item)
            self.put_all_out();
            self.watch(now());
            self.queue.tick(now());
            self.put_all_out();
        }
        self.askers.clear();
        self.close();
        for thread in self.closing.drain(..) {
            let _ = thread.join();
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
    pub fn start(
        stream: u32,
        channel: CurrentChannel,
        reporter: Reporter,
        playing: Option<Playing>,
    ) -> io::Result<Self> {
        let (inputs, receiver) = sync_channel(MAX_WAITING);
        let stop = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            reporter,
            channel,
            stream,
            queue: Queue { has_player: playing.is_some(), ..Queue::default() },
            received: Kinds::default(),
            sent: Kinds::default(),
            stop: stop.clone(),
            playing,
            inputs: inputs.clone(),
            player: None,
            closing: Vec::new(),
            turn: 0,
            session: new_session(),
            volume: 0.,
            askers: Vec::new(),
            last_asker: 0,
        };
        std::thread::Builder::new().name("video queue".into()).spawn(move || worker.run(&receiver))?;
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
            Output::Told(_) | Output::Log(_) => None,
            Output::Open(url, start) => Some(format!("open {url} at {}", start.position)),
            Output::Close => Some("close".into()),
            Output::Rate(rate) => Some(format!("rate {rate}")),
            Output::Seek(to) => Some(format!("seek {to}")),
            Output::Give(asker, data) => Some(format!("give {asker} {}", data.is_some())),
        };
        queue.take_output().into_iter().filter_map(name).collect()
    }

    #[test]
    fn tells_what_is_played() {
        let mut queue = Queue::default();
        queue.message(&insert(MASTER), 0.);
        queue.take_output();
        let ask = |queue: &mut Queue, property: &str| {
            queue.message(
                &Plist::dict([
                    ("type", "property".into()),
                    ("kind", "request".into()),
                    ("messageID", 8.into()),
                    ("property", property.into()),
                ]),
                1.,
            );
            let output = queue.take_output();
            let answer = output.iter().rev().find_map(|output| match output {
                Output::Tell(message) => Some(message.clone()),
                _ => None,
            });
            let answer = answer.unwrap();
            assert_eq!(
                (answer.get("messageID").as_int(), answer.get("kind").as_str()),
                (Some(8), "response")
            );
            let lines: Vec<String> = output
                .into_iter()
                .filter_map(|output| if let Output::Log(text) = output { Some(text) } else { None })
                .collect();
            (answer, lines.join(" "))
        };
        // nothing yet; and what isn't known is answered as ever
        let (answer, _) = ask(&mut queue, "playbackAccessLog");
        assert!(matches!(answer.get("value"), Plist::Array(entries) if entries.is_empty()));
        for unknown in ["selectedMediaArray", "somethingElse", ""] {
            let (answer, _) = ask(&mut queue, unknown);
            assert!(!answer.has("value") && !answer.has("errorCode"), "{unknown}");
        }
        let small = Played { location: MEDIA.into(), size: (640, 360), ..Played::default() };
        let large =
            Played { size: (1920, 1080), bandwidth: 4_000_000, speed: 5e7, bytes: 9, ..small.clone() };
        queue.played = vec![small, large];
        let (answer, log) = ask(&mut queue, "playbackAccessLog");
        assert_eq!(answer.get("property").as_str(), "playbackAccessLog");
        let Plist::Array(entries) = answer.get("value") else { panic!() };
        let last = &entries[1];
        assert_eq!(
            (entries.len(), last.get("uri").as_str(), last.get("cs-guid").as_str()),
            (2, MEDIA, "ITEM")
        );
        assert_eq!(last.get("c-observed-bitrate").as_real(), Some(5e7));
        assert_eq!(last.get("bytes").as_int(), Some(9));
        assert!(log.contains("1920x1080") && !log.contains("localhost"), "{log}");
        // (once is enough for the log)
        assert_eq!(ask(&mut queue, "playbackAccessLog").1, "");
        let (answer, _) = ask(&mut queue, "playbackErrorLog");
        assert!(matches!(answer.get("value"), Plist::Array(entries) if entries.is_empty()));
        // what the phone has chosen comes back as it was
        let choice = Plist::from(vec![Plist::dict([("x", 1.into())])]);
        let set = [
            ("type", "setProperty".into()),
            ("property", "selectedMediaArray".into()),
            ("value", choice.clone()),
        ];
        queue.message(&Plist::dict(set), 2.);
        assert_eq!(*ask(&mut queue, "selectedMediaArray").0.get("value"), choice);
        // another item has a new log
        queue.load("", 3.);
        queue.take_output();
        let (answer, _) = ask(&mut queue, "playbackAccessLog");
        assert!(matches!(answer.get("value"), Plist::Array(entries) if entries.is_empty()));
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
    fn follows_the_player() {
        let mut queue = Queue { has_player: true, ..Queue::default() };
        let mut item = insert(MASTER);
        let mut inner = item.get("item").clone();
        let entry = |kind: &str, language: &str| {
            Plist::dict([
                ("MediaSelectionGroupMediaType", kind.into()),
                ("MediaSelectionOptionsExtendedLanguageTag", language.into()),
            ])
        };
        inner.set("selectedMediaArray", vec![entry("sbtl", "fr"), entry("soun", "de-DE")]);
        item.set("item", inner);
        queue.message(&item, 0.);
        assert_eq!(*queue.languages.lock().unwrap(), ["de-DE"]);
        let open = format!("open {MASTER} at 5");
        assert_eq!(names(&mut queue), ["notification currentItemChanged", "playbackState loading", &*open]);
        // two questions at once, answered the other way round
        queue.want(MASTER.into(), 1, 0.);
        queue.want(MEDIA.into(), 2, 0.);
        assert_eq!(names(&mut queue).len(), 2);
        queue.message(&playlist(102, "#EXTM3U\n"), 0.);
        queue.message(&playlist(101, "#EXTM3U\n"), 0.);
        assert_eq!(names(&mut queue), ["give 2 true", "give 1 true"]);

        let status =
            |phase, position, is_waiting| Status { phase, position, duration: Some(20.), is_waiting };
        queue.player(&status(Phase::Opening, 5., true), 1.);
        assert!(names(&mut queue).is_empty());
        queue.player(&status(Phase::Ready, 5., false), 2.);
        assert_eq!(names(&mut queue).last().unwrap(), "playbackState playing");
        assert_eq!(queue.clock.position(2.5), 5.5);
        queue.player(&status(Phase::Ready, 6., true), 3.);
        assert_eq!(names(&mut queue), ["notification playbackLikelyToKeepUp", "playbackState loading"]);
        assert_eq!(queue.clock.position(9.), 6.);
        queue.player(&status(Phase::Ready, 6., false), 4.);
        assert_eq!(names(&mut queue).last().unwrap(), "playbackState playing");
        queue.message(&Plist::dict([("type", "setRate".into()), ("rate", 0.0.into())]), 4.);
        assert_eq!(names(&mut queue), ["rate 0", "playbackState paused"]);
        queue.message(&Plist::dict([("type", "seek".into()), ("time", time(12.))]), 4.);
        assert_eq!(names(&mut queue), ["seek 12", "notification timeJumped"]);
        queue.player(&status(Phase::Ended, 20., false), 5.);
        assert_eq!(names(&mut queue), ["notification itemPlayedToEnd", "playbackState stopped"]);
        queue.player(&status(Phase::Ended, 20., false), 5.1);
        assert!(names(&mut queue).is_empty());
        // back into it, and the window is closed
        queue.message(&Plist::dict([("type", "seek".into()), ("time", time(1.))]), 6.);
        queue.player(&status(Phase::Ready, 1., false), 6.);
        names(&mut queue);
        queue.player(&status(Phase::Closed, 1., false), 7.);
        assert_eq!(names(&mut queue), ["close", "playbackState stopped"]);

        // something that can't be played
        queue.message(&insert(MASTER), 8.);
        names(&mut queue);
        queue.player(&status(Phase::Failed, 0., false), 9.);
        assert_eq!(names(&mut queue), ["error ", "playbackState stopped", "close"]);
    }

    fn uuid_item(uuid: &str, start: f64) -> Plist {
        let mut message = insert(MASTER);
        let mut item = message.get("item").clone();
        item.set("uuid", uuid);
        item.set("Start-Position", time(start));
        message.set("item", item);
        message
    }

    fn about(kind: &str, uuid: &str) -> Plist {
        Plist::dict([("type", kind.into()), ("item", uuid_of(uuid))])
    }

    fn jump(uuid: &str, to: f64) -> Plist {
        let mut message = about("seek", uuid);
        message.set("kind", "request");
        message.set("messageID", 26);
        message.set("time", time(to));
        message
    }

    const READY: Status =
        Status { phase: Phase::Ready, position: 30., duration: Some(100.), is_waiting: false };

    /// One that plays the item "A".
    fn playing() -> Queue {
        let mut queue = Queue { has_player: true, ..Queue::default() };
        queue.message(&uuid_item("A", 0.), 0.);
        queue.player(&READY, 1.);
        names(&mut queue);
        queue
    }

    /// What YouTube does for another quality.
    #[test]
    fn another_quality() {
        let mut queue = playing();
        queue.message(&about("removePlayQueueItem", "A"), 2.);
        assert_eq!(names(&mut queue), ["notification itemRemoved", "rate 0"]);
        assert_eq!(queue.info(2.).get("playbackState").as_str(), "loading");
        // the old player says something, and time goes by
        queue.player(&READY, 2.1);
        queue.tick(2. + GAP - 0.1);
        queue.message(&Plist::dict([("type", "setRate".into()), ("rate", 1.0.into())]), 3.);
        assert!(names(&mut queue).is_empty());
        queue.message(&uuid_item("B", 30.), 3.);
        let open = format!("open {MASTER} at 30");
        assert_eq!(names(&mut queue), ["notification currentItemChanged", "playbackState loading", &*open]);
        // while it's loading
        queue.message(&jump("B", 31.), 3.);
        assert_eq!(names(&mut queue), ["seek 31", "notification timeJumped", "seek response"]);
        assert_eq!(queue.clock.position(3.), 31.);
        // one for the old item: only answered
        queue.message(&jump("A", 5.), 3.);
        assert_eq!(names(&mut queue), ["seek response"]);
        assert_eq!(queue.clock.position(3.), 31.);
        queue.player(&Status { is_waiting: true, ..READY }, 3.5);
        assert!(names(&mut queue).is_empty());
        queue.player(&READY, 4.);
        assert_eq!(names(&mut queue).iter().filter(|name| name.starts_with("playback")).count(), 1);
        queue.tick(20.);
        assert_eq!(queue.state_name(), "playing");
    }

    #[test]
    fn another_quality_the_other_way_round() {
        let mut queue = playing();
        queue.message(&uuid_item("B", 30.), 2.);
        // (one that isn't the current one yet)
        queue.message(&jump("B", 31.), 2.);
        assert_eq!(names(&mut queue), ["seek response"]);
        queue.message(&about("removePlayQueueItem", "A"), 2.);
        let told = names(&mut queue);
        assert_eq!(told[0], "notification itemRemoved");
        assert_eq!(*told.last().unwrap(), format!("open {MASTER} at 30"));
        assert!(!told.contains(&"playbackState stopped".into()));

        // one that isn't the current one, and one nobody knows
        let mut queue = playing();
        queue.message(&uuid_item("B", 30.), 2.);
        for uuid in ["B", "C"] {
            queue.message(&about("removePlayQueueItem", uuid), 2.);
            assert_eq!(names(&mut queue), ["notification itemRemoved"]);
        }
        assert_eq!((queue.items.len(), queue.state_name()), (1, "playing"));
        // the same item again
        queue.message(&uuid_item("A", 30.), 2.);
        queue.message(&about("removePlayQueueItem", "A"), 2.);
        assert_eq!(names(&mut queue).last().unwrap(), &format!("open {MASTER} at 30"));
    }

    #[test]
    fn nothing_comes_after_the_item() {
        let mut queue = playing();
        queue.message(&about("removePlayQueueItem", "A"), 2.);
        names(&mut queue);
        queue.message(&jump("A", 5.), 2.);
        assert_eq!(names(&mut queue), ["seek response"]);
        queue.tick(2. + GAP);
        assert_eq!(names(&mut queue), ["close", "playbackState stopped"]);
        // "stop" doesn't wait, and what has ended is over at once
        let mut queue = playing();
        queue.message(&about("removePlayQueueItem", "A"), 2.);
        names(&mut queue);
        queue.message(&Plist::dict([("type", "stop".into())]), 2.);
        assert_eq!(names(&mut queue), ["close", "playbackState stopped"]);
        let mut queue = playing();
        queue.player(&Status { phase: Phase::Ended, ..READY }, 2.);
        names(&mut queue);
        queue.message(&about("removePlayQueueItem", "A"), 2.);
        assert_eq!(names(&mut queue), ["notification itemRemoved", "close", "playbackState stopped"]);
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
            about("removePlayQueueItem", "ITEM"),
            jump("ITEM", 3.),
            Plist::dict([("type", "playbackInfo".into()), ("kind", "request".into())]),
            Plist::dict([("type", "stop".into())]),
        ];
        fuzz(1500, |random| {
            let mut queue = Queue { has_player: random.chance(2), ..Queue::default() };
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
                if random.chance(3) {
                    queue.want(MASTER.into(), 1, now);
                    let phase = random.pick(&[Phase::Ready, Phase::Ended, Phase::Failed, Phase::Closed]);
                    let status = Status {
                        phase: *phase,
                        position: f64::from_bits(random.next()),
                        duration: Some(f64::from_bits(random.next())).filter(|d| !d.is_nan()),
                        is_waiting: random.chance(2),
                    };
                    queue.player(&status, now);
                }
                queue.tick(now);
                assert!(
                    queue.questions.len() <= MAX_QUESTIONS
                        && queue.take_output().len() < 40
                        && queue.items.len() <= MAX_ITEMS
                );
                assert!((0. ..=MAX_TIME).contains(&queue.clock.position(now)));
            }
        });
    }
}
