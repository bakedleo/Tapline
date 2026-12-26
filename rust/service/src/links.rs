//! Finds the Apple Music link of a song with the iTunes Search API, once per song.

use crate::song::{match_artist, match_title, normalize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use windows::Win32::Globalization::{GEO_ISO2, GEOCLASS_NATION, GetGeoInfoW, GetUserGeoID};

const CACHE_SIZE: usize = 500;
const RETRY_AFTER: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Lookup {
    Off,
    Pending,
    Found(String),
    NotFound,
    Error,
}

impl Lookup {
    /// As the app and the song API name it.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Pending => "pending",
            Self::Found(_) => "found",
            Self::NotFound => "notFound",
            Self::Error => "error",
        }
    }

    pub fn link(&self) -> &str {
        match self {
            Self::Found(link) => link,
            _ => "",
        }
    }
}

#[derive(Clone)]
struct Song {
    title: String,
    artist: String,
    album: String,
}

impl Song {
    fn key(&self) -> (String, String) {
        (normalize(&self.title), normalize(&self.artist))
    }
}

type Key = (String, String);
/// The JSON at an address.
type Fetch = Box<dyn Fn(&str) -> io::Result<Value> + Send + Sync>;

#[derive(Default)]
struct State {
    stop: bool,
    enabled: bool,
    country: String,
    queue: VecDeque<Song>,
    cache: HashMap<Key, (Lookup, Instant)>,
    /// the keys of the cache, the oldest first
    order: VecDeque<Key>,
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
    fetch: Fetch,
    on_resolved: Box<dyn Fn() + Send + Sync>,
}

pub struct LinkResolver {
    shared: Arc<Shared>,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self) {
        loop {
            let state = self
                .wake
                .wait_while(self.state(), |state| !state.stop && state.queue.is_empty())
                .unwrap_or_else(PoisonError::into_inner);
            if state.stop {
                return;
            }
            // (it stays in the queue: until it's done nobody asks for it again)
            let Some(song) = state.queue.front().cloned() else { continue };
            let country = state.country.clone();
            drop(state);
            let lookup = find_link(&self.fetch, &song, &country_code(&country)).unwrap_or_else(|e| {
                log::info!("share: the search for \"{}\" failed: {e}", song.title);
                Lookup::Error
            });
            if let Lookup::Found(link) = &lookup {
                log::info!("share: \"{}\" by \"{}\": {link}", song.title, song.artist);
            }
            let mut state = self.state();
            state.queue.pop_front();
            if state.country == country {
                let key = song.key();
                if state.cache.insert(key.clone(), (lookup, Instant::now())).is_none() {
                    state.order.push_back(key);
                }
                if state.order.len() > CACHE_SIZE
                    && let Some(oldest) = state.order.pop_front()
                {
                    state.cache.remove(&oldest);
                }
            }
            drop(state);
            (self.on_resolved)();
        }
    }
}

impl LinkResolver {
    /// `on_resolved` is called after each search, on the thread of the resolver.
    pub fn new(on_resolved: impl Fn() + Send + Sync + 'static) -> io::Result<Self> {
        let fetch = |url: &str| {
            let mut body = Vec::new();
            match crate::network::https_get(url, 4 * 1024 * 1024, &mut body)? {
                200 => Ok(serde_json::from_slice(&body)?),
                status => Err(io::Error::other(format!("HTTP {status}"))),
            }
        };
        Self::with(Box::new(fetch), Box::new(on_resolved))
    }

    fn with(fetch: Fetch, on_resolved: Box<dyn Fn() + Send + Sync>) -> io::Result<Self> {
        let shared = Arc::new(Shared { state: Mutex::default(), wake: Condvar::new(), fetch, on_resolved });
        std::thread::Builder::new().name("song links".into()).spawn({
            let shared = shared.clone();
            move || shared.run()
        })?;
        Ok(Self { shared })
    }

    /// `country`: two letters, or empty for the one set in Windows.
    pub fn configure(&self, enabled: bool, country: &str) {
        let mut state = self.shared.state();
        if state.country != country {
            state.cache.clear();
            state.order.clear();
            state.country = country.into();
        }
        state.enabled = enabled;
    }

    /// The link as far as it's known; the first time this starts the search.
    pub fn get(&self, title: &str, artist: &str, album: &str) -> Lookup {
        let mut state = self.shared.state();
        if title.is_empty() || !state.enabled {
            return Lookup::Off;
        }
        let song = Song { title: title.into(), artist: artist.into(), album: album.into() };
        let key = song.key();
        match state.cache.get(&key) {
            // (offline, or too many requests)
            Some((Lookup::Error, at)) if at.elapsed() > RETRY_AFTER => {}
            Some((lookup, _)) => return lookup.clone(),
            None => {}
        }
        if !state.queue.iter().any(|queued| queued.key() == key) {
            state.queue.push_back(song);
            self.shared.wake.notify_all();
        }
        Lookup::Pending
    }
}

impl Drop for LinkResolver {
    fn drop(&mut self) {
        self.shared.state().stop = true;
        // (it isn't waited for: a search takes some seconds without a network)
        self.shared.wake.notify_all();
    }
}

fn country_code(configured: &str) -> String {
    let is_code = |code: &str| code.len() == 2 && code.bytes().all(|b| b.is_ascii_alphabetic());
    if is_code(configured) {
        return configured.to_ascii_uppercase();
    }
    let mut code = [0u16; 8];
    // SAFETY: the buffer is passed with its length
    let length = unsafe { GetGeoInfoW(GetUserGeoID(GEOCLASS_NATION), GEO_ISO2, Some(&mut code), 0) };
    // (with the terminating 0)
    let code = String::from_utf16_lossy(&code[..(length.max(1) - 1) as usize]);
    if is_code(&code) { code } else { "US".into() }
}

fn url_encode(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => char::from(b).to_string(),
            b => format!("%{b:02X}"),
        })
        .collect()
}

/// The link of the best match in a list of results. Title and artist have to match, the album is a
/// plus.
fn pick(song: &Song, found: &Value) -> Option<String> {
    let mut best = (0, None);
    for result in found["results"].as_array().into_iter().flatten() {
        let text = |key: &str| result[key].as_str().unwrap_or("");
        let title = match_title(&song.title, text("trackName"));
        let artist = if song.artist.is_empty() { 2 } else { match_artist(&song.artist, text("artistName")) };
        if title == 0 || artist == 0 {
            continue;
        }
        let same_album = match_artist(&song.album, text("collectionName")) > 0;
        let score = title + artist + u32::from(same_album);
        if score > best.0 {
            // the short address: Apple sends every visitor to their own country's store
            let link = match result["trackId"].as_u64() {
                Some(id) => format!("https://music.apple.com/song/{id}"),
                None => text("trackViewUrl").into(),
            };
            best = (score, Some(link).filter(|link| !link.is_empty()));
        }
    }
    best.1
}

fn find_link(fetch: &Fetch, song: &Song, country: &str) -> io::Result<Lookup> {
    let search = |parameters: &str, term: &str| {
        let term = url_encode(term);
        fetch(&format!(
            "https://itunes.apple.com/search?media=music&{parameters}&country={country}&term={term}"
        ))
    };
    let title = normalize(&song.title);
    if song.artist.is_empty() {
        let found = pick(song, &search("entity=song&limit=15", &song.title)?);
        return Ok(found.map_or(Lookup::NotFound, Lookup::Found));
    }
    if let Some(link) = pick(song, &search("entity=song&limit=15", &format!("{} {title}", song.artist))?) {
        return Ok(Lookup::Found(link));
    }
    // The search doesn't find everything (new songs): the title alone, then all songs of the artist.
    if let Ok(found) = search("entity=song&limit=50", &title)
        && let Some(link) = pick(song, &found)
    {
        return Ok(Lookup::Found(link));
    }
    let artists = search("entity=musicArtist&limit=5", &song.artist).unwrap_or_default();
    for artist in artists["results"].as_array().into_iter().flatten() {
        let name = artist["artistName"].as_str().unwrap_or("");
        let Some(id) = artist["artistId"].as_u64().filter(|_| match_artist(&song.artist, name) > 0) else {
            continue;
        };
        let url = format!("https://itunes.apple.com/lookup?entity=song&limit=200&country={country}&id={id}");
        if let Some(link) = fetch(&url).ok().and_then(|songs| pick(song, &songs)) {
            return Ok(Lookup::Found(link));
        }
    }
    log::info!("share: \"{}\" by \"{}\" isn't in the catalogue", song.title, song.artist);
    Ok(Lookup::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc::{Receiver, channel};

    type Answers = fn(&str) -> io::Result<Value>;

    fn resolver(answers: Answers) -> (LinkResolver, Receiver<String>, Receiver<()>) {
        let (request_tx, requests) = channel();
        let (resolved_tx, resolved) = channel();
        let fetch = move |url: &str| {
            let _ = request_tx.send(url.to_owned());
            answers(url)
        };
        let on_resolved = move || {
            let _ = resolved_tx.send(());
        };
        let links = LinkResolver::with(Box::new(fetch), Box::new(on_resolved)).unwrap();
        links.configure(true, "de");
        (links, requests, resolved)
    }

    fn wait(resolved: &Receiver<()>) {
        resolved.recv_timeout(Duration::from_secs(5)).unwrap();
    }

    #[test]
    fn finds_the_best_match_once() {
        let (links, requests, resolved) = resolver(|_| {
            Ok(json!({ "results": [
                { "trackName": "Go", "artistName": "Another", "trackId": 1 },
                { "trackName": "Go (Live)", "artistName": "M83", "trackId": 2 },
                { "trackName": "Go", "artistName": "M83", "trackId": 3, "collectionName": "Hits" },
                { "trackName": "Go", "artistName": "M83", "trackId": 4, "collectionName": "Junk" },
                { "kind": 5 },
            ] }))
        });
        assert_eq!(links.get("", "M83", ""), Lookup::Off);
        assert_eq!(links.get("Go", "M83", "Junk"), Lookup::Pending);
        wait(&resolved);
        assert_eq!(links.get("Go", "M83", "Junk").link(), "https://music.apple.com/song/4");
        let url = requests.recv().unwrap();
        assert!(url.ends_with("&country=DE&term=M83%20go"), "{url}");
        assert!(requests.try_recv().is_err());
        links.configure(false, "de");
        assert_eq!(links.get("Go", "M83", "Junk"), Lookup::Off);
    }

    #[test]
    fn looks_further() {
        let (links, requests, resolved) = resolver(|url| {
            Ok(if url.contains("musicArtist") {
                json!({ "results": [{ "artistName": "M83", "artistId": 7 }] })
            } else if url.contains("lookup") {
                json!({ "results": [{ "artistName": "M83", "trackName": "New", "trackId": 9 }] })
            } else {
                json!({ "results": [] })
            })
        });
        links.get("New", "M83", "");
        wait(&resolved);
        assert_eq!(links.get("New", "M83", ""), Lookup::Found("https://music.apple.com/song/9".into()));
        assert_eq!(requests.try_iter().count(), 4);
        links.get("Unknown", "M83", "");
        wait(&resolved);
        assert_eq!(links.get("Unknown", "M83", ""), Lookup::NotFound);
    }

    #[test]
    fn errors() {
        let (links, requests, resolved) = resolver(|_| Err(io::ErrorKind::TimedOut.into()));
        links.get("Go", "M83", "");
        wait(&resolved);
        assert_eq!(links.get("Go", "M83", ""), Lookup::Error);
        assert_eq!(requests.try_iter().count(), 1);
        assert_eq!(country_code("de"), "DE");
        assert_eq!(country_code("").len(), 2);
    }
}
