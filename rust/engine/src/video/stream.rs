//! A video of an app as a source for a player: the playlists come from the phone (or from the internet), the
//! parts from the internet. Who plays it only knows our own addresses. Everything stays in memory.

use super::describe::{describe_url, safe_text};
use super::fetch::Fetcher;
use super::hls::{self, BASE, MAX_PLAYLIST, Media, Part, Playlist, Wanted};
use super::log::Reporter;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// So many seconds are loaded in advance: the player of Windows would load the whole video at once.
const AHEAD: f64 = 60.;
/// But a part comes after this time at the latest: after some 40 seconds without an answer the player takes
/// the video for over there, in a long pause.
const LONGEST_WAIT: Duration = Duration::from_secs(20);
/// More between two reports of the place is a jump.
const JUMP: f64 = 3.;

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
    pub ask: Asker,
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

/// A playback. It ends when it's dropped.
pub trait VideoPlayer: Send {
    fn set_rate(&self, rate: f64);
    fn seek(&self, seconds: f64);
    fn set_volume(&self, volume: f64);
    fn status(&self) -> Status;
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
        self.fetcher.get(&part, MAX_PLAYLIST, &|| self.is_over()).map_err(|e| safe_text(&e.to_string(), 200))
    }

    /// The first playlist: its address and its text for the player.
    pub fn first(&self) -> Result<(String, Vec<u8>), String> {
        let data = self.load(&self.location)?;
        let mut lists = lock(&self.lists);
        match hls::parse(&data, &self.location).map_err(|e| format!("the first playlist: {e}"))? {
            Playlist::Master(mut master) => {
                let languages = lock(&self.languages).clone();
                let before = master.describe();
                master.choose(&languages);
                self.reporter.say(format!(
                    "VIDEO: the phone offers {before}. We take {}{}",
                    master.describe(),
                    if languages.is_empty() { "" } else { ", in the language the phone wants" }
                ));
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

    fn part(&self, playlist: usize, number: usize) -> Result<Vec<u8>, String> {
        let (part, begin) = {
            let lists = lock(&self.lists);
            let media = lists.known.get(playlist).cloned().flatten();
            let media = media.ok_or("a part we don't have")?;
            let part = media.parts().get(number).cloned().ok_or("a part we don't have")?;
            // (a live one has no beginning)
            (part, media.duration().map(|_| media.begin(number)))
        };
        if let Some(begin) = begin {
            self.wait_for(begin);
        }
        let start = Instant::now();
        let get = || self.fetcher.get(&part, super::fetch::MAX_PART, &|| self.is_over());
        // (once more: a server may have closed the connection meanwhile)
        let result = get().or_else(|e| {
            if self.is_over() || e.kind() == std::io::ErrorKind::PermissionDenied { Err(e) } else { get() }
        });
        let data = result.map_err(|e| safe_text(&e.to_string(), 200))?;
        let count = self.parts.fetch_add(1, Relaxed);
        self.bytes.fetch_add(data.len() as u64, Relaxed);
        if count < 4 {
            self.reporter.say(format!(
                "VIDEO: part {number} of list {playlist}: {} KB in {} ms",
                data.len() / 1024,
                start.elapsed().as_millis()
            ));
        }
        Ok(data)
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
            ask: Box::new(ask),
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
}
