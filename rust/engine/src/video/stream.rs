//! A video of an app as a source for a player: the playlists come from the phone (or from the internet), the
//! parts from the internet. Who plays it only knows our own addresses. Everything stays in memory.

use super::describe::{describe_url, safe_text};
use super::ending::Ending;
use super::fetch::Fetcher;
use super::hls::{self, BASE, MAX_PLAYLIST, Media, Part, Playlist, Size, Wanted};
use super::log::Reporter;
use super::sizes::{OnTheWay, Sizes};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// So many seconds are loaded in advance: the player of Windows would load the whole video at once.
const AHEAD: f64 = 60.;
/// But a part comes after this time at the latest: after some 40 seconds without an answer the player takes
/// the video for over there, in a long pause.
const LONGEST_WAIT: Duration = Duration::from_secs(20);
/// More between two reports of the place is a jump.
const JUMP: f64 = 3.;
/// So many changes of the size are remembered, and parts that came.
pub const MAX_PLAYED: usize = 32;
const MAX_PIECES: usize = 500;
/// Of a live stream nobody can load more than the last seconds.
const LIVE_AHEAD: f64 = 10.;

/// Who shows the videos of apps. It gets what the sender wants to have played: not for a process with more
/// rights than those of the user.
pub trait VideoHost: Send + Sync {
    /// Somebody may want to play something soon.
    fn prepare(&self) {}

    fn open(&self, reporter: &Reporter, video: Video, start: Start) -> Option<Box<dyn VideoPlayer>>;
}

/// The languages which the phone wants, the best one first. They may come after the video.
pub type Languages = Arc<Mutex<Vec<String>>>;

/// What is to be played.
pub struct Video {
    /// of the app, for people; empty: not known
    pub name: String,
    /// the address of the first playlist
    pub location: String,
    pub languages: Languages,
    /// see [`new_session`]
    pub session: u32,
    pub ask: Asker,
    /// that of its connection
    pub ending: Arc<Ending>,
}

/// The number for something new. Another quality and the next video of the same app belong to the same session.
pub fn new_session() -> u32 {
    static LAST: AtomicU32 = AtomicU32::new(0);
    LAST.fetch_add(1, Relaxed) + 1
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Start {
    /// seconds
    pub position: f64,
    /// 0: a pause
    pub rate: f64,
    /// 0 to 1
    pub volume: f64,
}

/// What was played in one size, until another one was loaded. The sender may ask for it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Played {
    /// the address of its playlist
    pub location: String,
    pub size: (u32, u32),
    /// what it needs, in bits per second
    pub bandwidth: u32,
    pub bytes: u64,
    pub parts: u32,
    /// parts which took longer than they play
    pub late: u32,
    /// seconds: loaded; seen; where it began; until its first picture
    pub loaded: f64,
    pub watched: f64,
    pub start: f64,
    pub startup: f64,
    /// how fast it came, in bits per second
    pub speed: f64,
    pub stalls: u32,
    pub dropped: u32,
}

/// A playback. It ends when it's dropped.
pub trait VideoPlayer: Send {
    fn set_rate(&self, rate: f64);
    fn seek(&self, seconds: f64);
    fn set_volume(&self, volume: f64);
    fn status(&self) -> Status;

    /// The sizes that were played, the current one last.
    fn played(&self) -> Vec<Played> {
        Vec::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Opening,
    Ready,
    Ended,
    Failed,
    /// the window was closed, or shows something else
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Status {
    pub phase: Phase,
    pub position: f64,
    pub duration: Option<f64>,
    /// it has to wait for more
    pub is_waiting: bool,
}

/// Asks the phone for a playlist and waits for the answer. The flag: give up.
pub type Asker = Box<dyn Fn(&str, &AtomicBool) -> Option<Vec<u8>> + Send + Sync>;

#[derive(Default)]
struct Lists {
    /// the media playlists, with their numbers
    addresses: Vec<String>,
    known: Vec<Option<Arc<Media>>>,
    /// for the log: what was written about each already
    told: Vec<bool>,
    /// the first one with sound only; 0: the sound is in all of them
    first_sound: usize,
    /// of the variants
    sizes: Vec<Size>,
}

impl Lists {
    fn is_sound(&self, playlist: usize) -> bool {
        self.first_sound > 0 && playlist >= self.first_sound
    }
}

/// A part that has come: its time in the video, and to which of the played ones it belongs.
struct Piece {
    begin: f64,
    end: f64,
    played: usize,
}

/// What was loaded and seen.
#[derive(Default)]
struct History {
    /// the variant and what is known about it
    played: VecDeque<(usize, Played)>,
    /// so many of them are forgotten
    forgotten: usize,
    pieces: VecDeque<Piece>,
    /// the one that is seen, by its number, and the place where it was seen last
    seen: Option<usize>,
    last: f64,
    stalls: u32,
    dropped: u32,
    has_begun: bool,
}

/// Where the playback is.
#[derive(Default)]
struct Place {
    seconds: f64,
    jumps: u32,
}

pub struct Stream {
    location: String,
    languages: Languages,
    ask: Asker,
    fetcher: Arc<Fetcher>,
    reporter: Reporter,
    lists: Mutex<Lists>,
    place: Mutex<Place>,
    moved: Condvar,
    sizes: Mutex<Sizes>,
    history: Mutex<History>,
    begin: Instant,
    is_over: AtomicBool,
    parts: AtomicU64,
    bytes: AtomicU64,
    failures: AtomicU64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether the phone has it, and not the internet.
pub fn is_on_phone(location: &str) -> bool {
    let scheme = location.split("://").next().unwrap_or("").to_ascii_lowercase();
    !matches!(&*scheme, "http" | "https")
}

impl Stream {
    pub fn new(video: Video, fetcher: Arc<Fetcher>, reporter: Reporter) -> Self {
        let Video { location, languages, ask, .. } = video;
        Self {
            location,
            languages,
            ask,
            fetcher,
            reporter,
            lists: Mutex::default(),
            place: Mutex::default(),
            moved: Condvar::new(),
            sizes: Mutex::new(Sizes::new(Vec::new(), None)),
            history: Mutex::default(),
            begin: Instant::now(),
            is_over: AtomicBool::new(false),
            parts: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            failures: AtomicU64::new(0),
        }
    }

    fn is_over(&self) -> bool {
        self.is_over.load(Acquire)
    }

    fn load(&self, address: &str) -> Result<Vec<u8>, String> {
        if is_on_phone(address) {
            return (self.ask)(address, &self.is_over).ok_or_else(|| "the phone gave no playlist".into());
        }
        let part = Part { url: address.into(), range: None };
        self.fetcher
            .get(&part, MAX_PLAYLIST, &mut |_, _| self.is_over())
            .map_err(|e| safe_text(&e.to_string(), 200))
    }

    /// The first playlist: its address and its text for the player.
    pub fn first(&self) -> Result<(String, Vec<u8>), String> {
        let data = self.load(&self.location)?;
        let mut lists = lock(&self.lists);
        match hls::parse(&data, &self.location).map_err(|e| format!("the first playlist: {e}"))? {
            Playlist::Master(mut master) => {
                let languages = lock(&self.languages).clone();
                let before = master.describe();
                let order = master.order();
                master.choose(&languages);
                self.reporter.say(format!(
                    "VIDEO: the phone offers {before}. We take {}{}",
                    master.describe(),
                    if languages.is_empty() { "" } else { ", in the language the phone wants" }
                ));
                self.reporter.say(format!("VIDEO: the order of the phone: {order}"));
                lists.sizes = master.sizes();
                let speed = self.fetcher.speed();
                let sizes = Sizes::new(lists.sizes.iter().map(|size| size.bandwidth).collect(), speed);
                if let Some(size) = lists.sizes.get(sizes.current()) {
                    self.reporter.say(format!(
                        "VIDEO: we begin with {size}: {}",
                        speed.map_or("nothing is known about the internet yet".into(), |speed| {
                            format!("the internet gave {:.1} Mbit/s", speed / 1e6)
                        })
                    ));
                }
                *lock(&self.sizes) = sizes;
                lists.addresses = master.addresses();
                lists.first_sound = master.first_sound();
                lists.known = vec![None; lists.addresses.len()];
                lists.told = vec![false; lists.addresses.len()];
                Ok((format!("{BASE}main.m3u8"), master.text().into_bytes()))
            }
            Playlist::Media(media) => {
                let text = media.text(0);
                lists.addresses = vec![self.location.clone()];
                lists.known = vec![Some(Arc::new(media))];
                lists.told = vec![false];
                lists.sizes = vec![Size::default()];
                Ok((format!("{BASE}p0.m3u8"), text.into_bytes()))
            }
        }
    }

    fn playlist(&self, number: usize) -> Result<Vec<u8>, String> {
        let address = {
            let lists = lock(&self.lists);
            if let Some(Some(media)) = lists.known.get(number).filter(|media| {
                // (a live one is read again)
                media.as_ref().is_some_and(|media| media.duration().is_some())
            }) {
                return Ok(media.text(number).into_bytes());
            }
            lists.addresses.get(number).cloned().ok_or("a playlist we don't have")?
        };
        let data = self.load(&address)?;
        let media = match hls::parse(&data, &address) {
            Ok(Playlist::Media(media)) => media,
            Ok(Playlist::Master(_)) => return Err("a list of lists of lists".into()),
            Err(e) => return Err(format!("a playlist: {e}")),
        };
        let text = media.text(number).into_bytes();
        let mut lists = lock(&self.lists);
        if !std::mem::replace(&mut lists.told[number], true) {
            let length =
                media.duration().map_or("no end (live)".into(), |seconds| format!("{seconds:.0} seconds"));
            let from = media.parts().first().map(|part| describe_url(&part.url)).unwrap_or_default();
            self.reporter
                .say(format!("VIDEO: list {number}: {} parts, {length}, from {from}", media.segments()));
        }
        lists.known[number] = Some(Arc::new(media));
        Ok(text)
    }

    /// What the player should load, by its BANDWIDTH. None: there is no choice.
    pub fn bandwidth(&self) -> Option<u32> {
        let current = lock(&self.sizes).current();
        lock(&self.lists).sizes.get(current).map(|size| size.bandwidth).filter(|bandwidth| *bandwidth > 0)
    }

    /// The sizes that were loaded, the current one last.
    pub fn played(&self) -> Vec<Played> {
        lock(&self.history).played.iter().map(|(_, played)| played.clone()).collect()
    }

    /// Something is seen: how many pictures were left out and how often it had to wait, all in all.
    pub fn seen(&self, dropped: u32, stalls: u32) {
        let seconds = lock(&self.place).seconds;
        let mut history = lock(&self.history);
        let is_first = !std::mem::replace(&mut history.has_begun, true);
        let step = seconds - std::mem::replace(&mut history.last, seconds);
        let new_stalls = stalls.saturating_sub(std::mem::replace(&mut history.stalls, stalls));
        let new_dropped = dropped.saturating_sub(std::mem::replace(&mut history.dropped, dropped));
        // (a part may have come twice: the last one counts)
        let is_here = |piece: &&Piece| (piece.begin..piece.end).contains(&seconds);
        let number = history.pieces.iter().rev().find(is_here).map(|piece| piece.played);
        let Some(number) = number else { return };
        let is_new = history.seen.replace(number) != Some(number);
        let at = number.checked_sub(history.forgotten);
        let Some((_, played)) = at.and_then(|at| history.played.get_mut(at)) else { return };
        played.stalls += new_stalls;
        played.dropped += new_dropped;
        if is_first {
            played.startup = self.begin.elapsed().as_secs_f64();
        } else if (0. ..JUMP).contains(&step) {
            played.watched += step;
        }
        if is_new {
            let (width, height) = played.size;
            self.reporter.say(format!("VIDEO: {width}x{height} is seen now, at {seconds:.1} s"));
        }
    }

    /// Something of a size has come. `begin`: None: live.
    fn note(&self, size: usize, begin: Option<f64>, seconds: f64, bytes: usize, time: f64) {
        let (location, about) = {
            let lists = lock(&self.lists);
            let known = lists.addresses.get(size).cloned().zip(lists.sizes.get(size).cloned());
            let Some(known) = known else { return };
            known
        };
        let speed = self.fetcher.speed();
        let mut history = lock(&self.history);
        if history.played.back().is_none_or(|(last, _)| *last != size) {
            if history.played.len() >= MAX_PLAYED {
                history.played.pop_front();
                history.forgotten += 1;
            }
            let played = Played {
                location,
                size: about.size.unwrap_or_default(),
                bandwidth: about.bandwidth,
                start: begin.unwrap_or(0.),
                ..Played::default()
            };
            history.played.push_back((size, played));
        }
        if let Some((_, played)) = history.played.back_mut() {
            played.bytes += bytes as u64;
            played.parts += 1;
            played.late += u32::from(time > seconds);
            played.loaded += seconds;
            played.speed = speed.unwrap_or(played.speed);
        }
        if let Some(begin) = begin {
            let played = history.forgotten + history.played.len() - 1;
            if history.pieces.len() >= MAX_PIECES {
                history.pieces.pop_front();
            }
            history.pieces.push_back(Piece { begin, end: begin + seconds, played });
        }
    }

    /// The playback has come to this place.
    pub fn at(&self, seconds: f64) {
        let mut place = lock(&self.place);
        if (seconds - place.seconds).abs() > JUMP {
            place.jumps += 1;
        }
        place.seconds = seconds;
        drop(place);
        self.moved.notify_all();
    }

    /// Waits until the playback is near enough. After a jump nobody waits any longer for the old place: the
    /// player may have given up its request, but it doesn't tell.
    fn wait_for(&self, begin: f64) {
        let mut place = lock(&self.place);
        let (jumps, start) = (place.jumps, Instant::now());
        while !self.is_over()
            && place.jumps == jumps
            && begin > place.seconds + AHEAD
            && start.elapsed() < LONGEST_WAIT
        {
            let result = self.moved.wait_timeout(place, Duration::from_millis(500));
            place = result.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// The list of a size, from the phone if need be.
    fn media(&self, number: usize) -> Option<Arc<Media>> {
        let known = |lists: &Lists| lists.known.get(number).cloned().flatten();
        let media = known(&lock(&self.lists));
        media.or_else(|| self.playlist(number).ok().and_then(|_| known(&lock(&self.lists))))
    }

    /// Something from the internet, once more if it doesn't work: a server may have closed the connection
    /// meanwhile.
    fn fetch(&self, part: &Part, watch: &mut dyn FnMut(usize, usize) -> bool) -> std::io::Result<Vec<u8>> {
        use std::io::ErrorKind::{Interrupted, PermissionDenied};
        match self.fetcher.get(part, super::fetch::MAX_PART, watch) {
            Err(e) if !self.is_over() && !matches!(e.kind(), Interrupted | PermissionDenied) => {
                self.fetcher.get(part, super::fetch::MAX_PART, watch)
            }
            result => result,
        }
    }

    fn part(&self, playlist: usize, number: usize) -> Result<Vec<u8>, String> {
        let (media, is_sound) = {
            let lists = lock(&self.lists);
            let media = lists.known.get(playlist).cloned().flatten().ok_or("a part we don't have")?;
            (media, lists.is_sound(playlist))
        };
        if number >= media.parts().len() {
            return Err("a part we don't have".into());
        }
        // (a live one has no beginning)
        let begin = media.duration().map(|_| media.begin(number));
        if let Some(begin) = begin {
            self.wait_for(begin);
        }
        let seconds = media.seconds(number);
        if is_sound || seconds == 0. {
            let data = self.fetch(&media.parts()[number], &mut |_, _| self.is_over());
            return data.map(|data| self.came(data)).map_err(|e| safe_text(&e.to_string(), 200));
        }
        // Another size may be better by now than the one the player asks for: it gets the same seconds of that.
        // (Each part of a stream like that of YouTube says by itself what it is.)
        let mut size = playlist;
        loop {
            let wanted = lock(&self.sizes).current();
            let other = (wanted != size).then(|| self.media(wanted)).flatten();
            let other = other.filter(|other| media.is_same_part(other, number));
            let can_change = other.is_some() || wanted == size;
            let source = match other {
                Some(other) => {
                    size = wanted;
                    other
                }
                // (it was changed already, and that one can't be had)
                None if size != playlist => self.media(size).ok_or("a list we don't have")?,
                None => media.clone(),
            };
            let part = source.parts().get(number).ok_or("a part we don't have")?;
            let ahead = || begin.map_or(LIVE_AHEAD, |begin| begin - lock(&self.place).seconds);
            let (start, before) = (Instant::now(), self.fetcher.received());
            let mut first = None;
            let mut is_given_up = false;
            let result = self.fetch(part, &mut |bytes, promised| {
                first.get_or_insert_with(|| start.elapsed());
                let need = lock(&self.lists).sizes.get(size).map_or(0, |size| size.bandwidth);
                let usual = (f64::from(need) * seconds / 8.) as usize;
                let elapsed = start.elapsed().as_secs_f64();
                let on_the_way = OnTheWay {
                    bytes,
                    size: if promised > 0 { promised } else { usual },
                    elapsed,
                    seconds,
                    ahead: ahead() - elapsed,
                };
                is_given_up = can_change && lock(&self.sizes).gives_up(on_the_way);
                is_given_up || self.is_over()
            });
            let time = start.elapsed().as_secs_f64();
            let all = (self.fetcher.received() - before) as usize;
            // (until the first byte it's the way to the server that counts, not its speed)
            let real = (time - first.unwrap_or_default().as_secs_f64()).max(time / 4.);
            let is_worth = result.is_ok() || is_given_up;
            if is_worth {
                self.fetcher.measured(all, real);
            }
            if is_given_up {
                self.tell_size(size, ahead(), "that part took too long");
                continue;
            }
            let data = result.map_err(|e| safe_text(&e.to_string(), 200))?;
            self.note(size, begin, seconds, data.len(), time);
            if self.parts.load(Relaxed) < 6 {
                self.reporter.say(format!(
                    "VIDEO: part {number} of {}: {} KB in {:.0} ms",
                    lock(&self.lists).sizes.get(size).cloned().unwrap_or_default(),
                    data.len() / 1024,
                    time * 1000.
                ));
            }
            let speed = self.fetcher.speed();
            let before = lock(&self.sizes).current();
            let why = speed.and_then(|speed| lock(&self.sizes).next(speed, ahead() + seconds));
            if let Some(why) = why {
                self.tell_size(before, ahead() + seconds, why);
            }
            return Ok(self.came(data));
        }
    }

    fn came(&self, data: Vec<u8>) -> Vec<u8> {
        self.parts.fetch_add(1, Relaxed);
        self.bytes.fetch_add(data.len() as u64, Relaxed);
        data
    }

    fn tell_size(&self, before: usize, ahead: f64, why: &str) {
        let current = lock(&self.sizes).current();
        let lists = lock(&self.lists);
        let name = |size: usize| lists.sizes.get(size).cloned().unwrap_or_default();
        self.reporter.say(format!(
            "VIDEO: {} is loaded from now on, not {}: {why}; the internet gives {:.1} Mbit/s, {ahead:.0} s are there in advance",
            name(current),
            name(before),
            self.fetcher.speed().unwrap_or(0.) / 1e6
        ));
    }

    /// What is at one of the addresses in our playlists.
    pub fn get(&self, address: &str) -> Option<Vec<u8>> {
        let result = match hls::wanted(address) {
            _ if self.is_over() => return None,
            Some(Wanted::Playlist(number)) => self.playlist(number),
            Some(Wanted::Segment(playlist, number)) => self.part(playlist, number),
            None => Err("the player wants something odd".into()),
        };
        result
            .inspect_err(|e| {
                if !self.is_over() && self.failures.fetch_add(1, Relaxed) < 20 {
                    self.reporter.say(format!("PROBLEM: video: {e}"));
                }
            })
            .ok()
    }

    /// The number of the playlist of this part, if the sound that is heard is in it.
    pub fn sound_list(&self, address: &str) -> Option<usize> {
        match hls::wanted(address)? {
            Wanted::Segment(playlist, _) if playlist >= lock(&self.lists).first_sound => Some(playlist),
            _ => None,
        }
    }

    pub fn end(&self) {
        if !self.is_over.swap(true, AcqRel) {
            self.moved.notify_all();
            let count = |counter: &AtomicU64| counter.load(Relaxed);
            self.reporter.say(format!(
                "VIDEO: {} parts with {} KB came, {} problems",
                count(&self.parts),
                count(&self.bytes) / 1024,
                count(&self.failures)
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::log::TestLog;
    use super::super::log::tests::Written;
    use super::*;

    fn stream(location: &str, answers: &'static [(&str, &str)], written: &Written) -> Stream {
        let log = TestLog::new(Box::new(written.clone()));
        let ask = |url: &str, _: &AtomicBool| {
            answers.iter().find(|(known, _)| *known == url).map(|(_, text)| text.as_bytes().to_vec())
        };
        let fetcher = Arc::new(Fetcher::new(None).unwrap());
        let video = Video {
            name: String::new(),
            location: location.into(),
            languages: Arc::default(),
            session: 1,
            ask: Box::new(ask),
            ending: Arc::default(),
        };
        Stream::new(video, fetcher, Reporter::new(log, "test", 1))
    }

    const ANSWERS: &[(&str, &str)] = &[
        (
            "mlhls://localhost/m",
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1,CODECS=\"avc1.1\"\nsecret/a.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2,CODECS=\"av01\"\nb.m3u8\n",
        ),
        (
            "mlhls://localhost/secret/a.m3u8",
            "#EXTM3U\n#EXTINF:4,\nhttps://192.168.1.1/secret/x.ts\n#EXTINF:4,\nhttp://a.example/secret.ts\n#EXT-X-ENDLIST\n",
        ),
        ("mlhls://localhost/live", "#EXTM3U\n#EXTINF:4,\nhttps://localhost/x.ts\n"),
    ];

    #[test]
    fn gives_only_what_is_in_the_lists() {
        let written = Written::default();
        let stream = stream("mlhls://localhost/m", ANSWERS, &written);
        let get = |name: &str| stream.get(&format!("{BASE}{name}"));
        assert_eq!(get("p0.m3u8"), None);
        let (address, text) = stream.first().unwrap();
        assert!(address.starts_with(BASE) && !String::from_utf8(text).unwrap().contains("secret"));
        assert_eq!(get("s0-0"), None);
        let list = String::from_utf8(get("p0.m3u8").unwrap()).unwrap();
        assert!(list.contains(&format!("{BASE}s0-1\n")) && !list.contains("192"));
        // neither the own network nor anything else
        for name in ["s0-0", "s0-1", "s0-2", "p1.m3u8", "s1-0"] {
            assert_eq!(get(name), None, "{name}");
        }
        stream.end();
        assert_eq!(get("p0.m3u8"), None);
        let log = written.text();
        assert!(log.contains("1 x av01") && log.contains("2 parts, 8 seconds"), "{log}");
        assert!(!log.contains("secret") && !log.contains("192.168"), "{log}");
    }

    #[test]
    fn waits_until_a_part_is_near() {
        let stream = Arc::new(stream("mlhls://localhost/m", ANSWERS, &Written::default()));
        stream.at(10.);
        // near enough
        let start = Instant::now();
        stream.wait_for(10. + AHEAD);
        assert!(start.elapsed() < Duration::from_secs(1));
        // the playback comes near, a jump back, the end
        let moves: [fn(&Stream); 3] = [|stream| stream.at(12.), |stream| stream.at(0.), Stream::end];
        for (begin, change) in [11.5, 500., 500.].into_iter().zip(moves) {
            let waiting = std::thread::spawn({
                let stream = stream.clone();
                move || stream.wait_for(begin + AHEAD)
            });
            std::thread::sleep(Duration::from_millis(100));
            assert!(!waiting.is_finished());
            change(&stream);
            let end = Instant::now() + Duration::from_secs(5);
            while !waiting.is_finished() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(waiting.is_finished());
        }
    }

    #[test]
    fn plays_a_list_without_variants() {
        let written = Written::default();
        let live = stream("mlhls://localhost/live", ANSWERS, &written);
        assert_eq!(live.first().unwrap().0, format!("{BASE}p0.m3u8"));
        assert!(live.get(&format!("{BASE}p0.m3u8")).is_some());
        for location in ["mlhls://localhost/other", "http://a.example/x.m3u8", "https://10.0.0.1/x.m3u8"] {
            assert!(stream(location, ANSWERS, &written).first().is_err(), "{location}");
        }
    }

    /// A server which gives this many bytes for each part, in pieces with a pause.
    fn server(pause: Arc<AtomicU64>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let place = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let pause = pause.clone();
                std::thread::spawn(move || {
                    let mut head = [0; 2048];
                    let size = stream.read(&mut head).unwrap_or(0);
                    let kind = if head[..size].starts_with(b"GET /big") { b'b' } else { b's' };
                    let count = if kind == b'b' { 40 } else { 4 };
                    let length = count * 65536;
                    let head =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n");
                    let _ = stream.write_all(head.as_bytes());
                    for _ in 0..count {
                        if stream.write_all(&[kind; 65536]).is_err() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(pause.load(Relaxed)));
                    }
                });
            }
        });
        place
    }

    #[test]
    fn begins_high_and_gives_up_what_is_too_slow() {
        let pause = Arc::new(AtomicU64::new(200));
        let place = server(pause.clone());
        let written = Written::default();
        let log = TestLog::new(Box::new(written.clone()));
        let list = |name: &str| {
            let parts: String = (0..9).map(|i| format!("#EXTINF:5,\n{place}/{name}-{i}.ts\n")).collect();
            format!("#EXTM3U\n{parts}#EXT-X-ENDLIST\n")
        };
        let (big, small) = (list("big"), list("small"));
        let ask = move |url: &str, _: &AtomicBool| {
            let text = match url {
                "mlhls://localhost/big" => &big,
                "mlhls://localhost/small" => &small,
                _ => {
                    "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=4200000,RESOLUTION=1920x1080\nbig\n#EXT-X-STREAM-INF:BANDWIDTH=420000,RESOLUTION=640x360\nsmall\n"
                }
            };
            Some(text.as_bytes().to_vec())
        };
        let video = Video {
            name: String::new(),
            location: "mlhls://localhost/m".into(),
            languages: Arc::default(),
            session: 1,
            ask: Box::new(ask),
            ending: Arc::default(),
        };
        let fetcher = Arc::new(Fetcher::new(Some(place.clone())).unwrap());
        let stream = Stream::new(video, fetcher.clone(), Reporter::new(log, "test", 1));
        let get = |name: &str| stream.get(&format!("{BASE}{name}")).unwrap();
        stream.first().unwrap();
        // nothing is known: the largest one, which is the second one of the smallest-first list
        assert_eq!(stream.bandwidth(), Some(4_200_000));
        get("p1.m3u8");
        // 2.6 Mbit/s: it doesn't wait eight seconds, but gets the same part in the other size
        let start = Instant::now();
        assert_eq!(get("s1-0")[0], b's');
        assert!(start.elapsed() < Duration::from_secs(4), "{:?}", start.elapsed());
        assert_eq!(stream.bandwidth(), Some(420_000));
        // the player still asks for the large one; then it's fast again
        assert_eq!(get("s1-1")[0], b's');
        pause.store(0, Relaxed);
        let kinds: Vec<u8> = (2..8).map(|i| get(&format!("s0-{i}"))[0]).collect();
        let is_large = kinds.contains(&b'b');
        assert!(is_large && stream.bandwidth() == Some(4_200_000), "{}", written.text());

        // what was seen of it
        stream.seen(0, 0);
        for i in 1..=60 {
            stream.at(f64::from(i) * 0.5);
            stream.seen(3, 1);
        }
        let played = stream.played();
        assert_eq!(played.len(), 2);
        assert_eq!((played[0].location.as_str(), played[0].size), ("mlhls://localhost/small", (640, 360)));
        assert_eq!((played[1].size, played[0].dropped, played[0].stalls), ((1920, 1080), 3, 1));
        assert!((played[0].watched + played[1].watched - 30.).abs() < 0.1);
        let bytes: u64 = played.iter().map(|played| played.bytes).sum();
        assert_eq!(bytes, stream.bytes.load(Relaxed));
        let log = written.text();
        assert!(
            log.contains("1920x1080 (4.2 Mbit/s) avc") || log.contains("1920x1080 (4.2 Mbit/s) "),
            "{log}"
        );
        assert!(log.contains("took too long") && log.contains("640x360 is seen now"), "{log}");
        assert!(!log.contains("127.0.0.1"), "{log}");
    }
}
