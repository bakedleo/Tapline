//! Shows a screen which comes over the network as H.264: a window, a decoder and what goes between them.
//!
//! The content is the sender's, so this belongs into the process of the user, never into a service with
//! more rights. It knows nothing of AirPlay: [`Screen`] gets the parameter sets and the frames.

pub mod bars;
pub mod bitstream;
mod controls;
pub mod decoder;
pub mod hold;
mod mark;
pub mod menu;
pub mod monitors;
pub mod overlay;
pub mod parts;
pub mod place;
pub mod player;
pub mod render;
pub mod share;
pub mod sound;
pub mod stack;
pub mod stacked;
pub mod stage;
#[cfg(any(test, feature = "test-media"))]
pub mod test_media;
pub mod window;

use self::bars::Bars;
use self::bitstream::Order;
use self::decoder::{Decoder, Layout, Picture};
use self::share::now_ns;
use self::stage::{Stage, Turn};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows_core::{Result, w};

/// What may wait for the decoder. More than that: it's too slow, and goes on at the next key frame.
const MAX_FRAMES: usize = 120;
const MAX_BYTES: usize = 48 * 1024 * 1024;
/// A picture is shown at least so often, also when more are waiting.
const MAX_SKIPPED: Duration = Duration::from_millis(100);
/// Between two looks for black bars.
const BARS_INTERVAL: Duration = Duration::from_millis(80);
/// The same while nothing is shown until they are found.
const OPENING_INTERVAL: Duration = Duration::from_millis(25);
const FIRST_REPORT: Duration = Duration::from_secs(10);
const NEXT_REPORTS: Duration = Duration::from_secs(60);
/// So long the decoder is asked for a picture that isn't there yet, and so often.
const LATE_PICTURE: Duration = Duration::from_millis(60);
const LATE_INTERVAL: Duration = Duration::from_millis(1);
/// The decoder is made anew after a failure, but not forever.
const MAX_FAILURES: u32 = 20;

/// Lines for the log. They tell nothing about the content.
pub type Log = Arc<dyn Fn(String) + Send + Sync>;

struct Frame {
    data: Vec<u8>,
    /// of [`Screen::set_format`], if it came with this frame
    part: Option<[u32; 4]>,
    is_key: bool,
    arrived: Instant,
    /// for OBS, see [`Screen::frame`]
    due: i64,
}

#[derive(Default)]
struct Waiting {
    frames: VecDeque<Frame>,
    bytes: usize,
    /// for the next key frame
    parameters: Option<Vec<u8>>,
    part: Option<[u32; 4]>,
    needs_key: bool,
    dropped: u64,
    is_over: bool,
    /// somebody has closed the window
    is_closed: bool,
}

impl Waiting {
    fn push(&mut self, mut data: Vec<u8>, arrived: Instant, due: i64) {
        if !bitstream::to_start_codes(&mut data) {
            self.dropped += 1;
            return;
        }
        let is_key = bitstream::is_key_frame(&data);
        if self.frames.len() >= MAX_FRAMES || self.bytes + data.len() > MAX_BYTES {
            self.dropped += self.frames.len() as u64;
            self.frames.clear();
            self.bytes = 0;
            self.needs_key = true;
        }
        if (self.needs_key && !is_key) || data.len() > MAX_BYTES {
            self.dropped += 1;
            return;
        }
        self.needs_key = false;
        if let Some(mut parameters) = self.parameters.take_if(|_| is_key) {
            parameters.append(&mut data);
            data = parameters;
        }
        self.bytes += data.len();
        let part = self.part.take_if(|_| is_key);
        self.frames.push_back(Frame { data, part, is_key, arrived, due });
    }

    fn pop(&mut self) -> Option<Frame> {
        let frame = self.frames.pop_front()?;
        self.bytes -= frame.data.len();
        Some(frame)
    }
}

#[derive(Default)]
struct Queue {
    waiting: Mutex<Waiting>,
    changed: Condvar,
    /// what the window has made of the sound, in thousandths
    gain: AtomicU32,
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One stream in the window of the [`Stage`]. It opens with the first picture and closes when this is dropped.
pub struct Screen {
    queue: Arc<Queue>,
    last_parameters: Vec<u8>,
    last_order: Option<Order>,
    log: Log,
    thread: Option<JoinHandle<()>>,
}

impl Screen {
    /// `name`: for people. `receiver`: its id, for OBS. `session`: see [`Stage::ask`].
    pub fn open(stage: &Stage, name: &str, receiver: &str, session: u32, log: Log) -> std::io::Result<Self> {
        let start = Instant::now();
        let turn = stage.ask(name, receiver, session);
        let queue = Arc::new(Queue::default());
        // (nothing can be decoded before the first key frame)
        queue.lock().needs_key = true;
        queue.gain.store(1000, Relaxed);
        let thread = std::thread::Builder::new().name("screen decoder".into()).spawn({
            let (queue, log) = (queue.clone(), log.clone());
            move || {
                if let Err(e) = show(&queue, start, turn, &log) {
                    log(format!("PROBLEM: the picture can't be shown: {e}"));
                }
                // whatever comes now has nobody to wait for
                let mut waiting = queue.lock();
                waiting.is_over = true;
                waiting.frames.clear();
            }
        })?;
        Ok(Self { queue, last_parameters: Vec::new(), last_order: None, log, thread: Some(thread) })
    }

    /// The parameter sets, as an avcC: with the first frame, and when the picture changes its size. False:
    /// it's something else. `part`: left, top, width and height of what there is to see, if the sender says so.
    pub fn set_format(&mut self, avcc: &[u8], part: [u32; 4]) -> bool {
        let Some((parameters, order)) = bitstream::parameters(avcc) else { return false };
        if self.last_order.replace(order) != Some(order) {
            (self.log)(match order {
                Order::Told(0) => "the stream says that its pictures come in order".into(),
                Order::Told(count) => format!("the stream lets {count} pictures wait for others: we don't"),
                Order::Untold => "the stream doesn't say that its pictures come in order: we add it".into(),
                Order::Unknown => "the stream's parameters can't be read: pictures may have to wait".into(),
            });
        }
        self.last_parameters.clone_from(&parameters);
        let mut waiting = self.queue.lock();
        (waiting.parameters, waiting.part) = (Some(parameters), Some(part));
        true
    }

    /// It isn't shown any more: somebody has closed the window, or something else is in it.
    pub fn is_over(&self) -> bool {
        self.queue.lock().is_over
    }

    /// Somebody at the PC has ended it; else something else is in the window, or it can't be shown.
    pub fn is_closed(&self) -> bool {
        self.queue.lock().is_closed
    }

    /// What somebody at the window has made of the sound, 0 to 1. (It's played elsewhere.)
    pub fn gain(&self) -> f64 {
        f64::from(self.queue.gain.load(Relaxed)) / 1000.
    }

    /// One frame: units with their length in front. `due`: when its sound is heard, on the clock of
    /// [`share::now_ns`], or 0. The window shows it at once, OBS with the sound.
    pub fn frame(&self, data: Vec<u8>, arrived: Instant, due: i64) {
        let mut waiting = self.queue.lock();
        if waiting.is_over {
            return;
        }
        // a decoder that starts anew needs them again
        if waiting.needs_key && waiting.parameters.is_none() && !self.last_parameters.is_empty() {
            waiting.parameters = Some(self.last_parameters.clone());
        }
        waiting.push(data, arrived, due);
        self.queue.changed.notify_one();
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.queue.lock().is_over = true;
        self.queue.changed.notify_one();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// COM and Media Foundation for this thread.
pub struct Libraries;

impl Libraries {
    /// An error where Media Foundation is missing (the N editions of Windows without the Media Feature Pack).
    pub fn start() -> Result<Self> {
        // SAFETY: a part of Windows, which stays loaded; nothing else of it is called before
        unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)? };
        // SAFETY: both are ended by the same thread
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_LITE) {
                CoUninitialize();
                return Err(e);
            }
        }
        Ok(Self)
    }
}

impl Drop for Libraries {
    fn drop(&mut self) {
        // SAFETY: see `start`
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

/// How long a picture takes, in parts.
#[derive(Clone, Copy, Default)]
struct Times {
    /// from its arrival until the decoder gets it
    waiting: Duration,
    /// it stays in the decoder until another frame comes
    held: Duration,
    decoding: Duration,
    drawing: Duration,
}

impl Times {
    fn total(&self) -> Duration {
        self.waiting + self.held + self.decoding + self.drawing
    }
}

/// Waits of a millisecond, not of 15.
struct ShortWaits;

impl ShortWaits {
    fn start() -> Self {
        // SAFETY: a call without requirements, undone by the drop
        unsafe { timeBeginPeriod(1) };
        Self
    }
}

impl Drop for ShortWaits {
    fn drop(&mut self) {
        // SAFETY: matches the call above
        unsafe { timeEndPeriod(1) };
    }
}

#[derive(Default)]
struct Statistics {
    decoded: u64,
    shown: u64,
    /// of those shown
    sum: Times,
    longest: Times,
    /// so many pictures weren't those of the frame just given to the decoder
    held: u64,
    skipped: u64,
}

impl Statistics {
    fn add(&mut self, times: Times) {
        self.shown += 1;
        self.held += u64::from(times.held > Duration::ZERO);
        self.sum.waiting += times.waiting;
        self.sum.held += times.held;
        self.sum.decoding += times.decoding;
        self.sum.drawing += times.drawing;
        if times.total() > self.longest.total() {
            self.longest = times;
        }
    }

    fn times(&self) -> String {
        let Self { shown, sum, longest, held, .. } = self;
        let parts = |times: &Times, count: f64| {
            let ms = |time: Duration| time.as_secs_f64() * 1000. / count;
            format!(
                "{:.1} ms (waiting {:.1}, held back by the decoder {:.1}, decoding {:.1}, drawing {:.1})",
                ms(times.total()),
                ms(times.waiting),
                ms(times.held),
                ms(times.decoding),
                ms(times.drawing)
            )
        };
        format!(
            "{held} of them held back; from the arrival to the display {} on average, {} at most",
            parts(sum, (*shown).max(1) as f64),
            parts(longest, 1.)
        )
    }

    fn text(&self, dropped: u64) -> String {
        let Self { decoded, shown, skipped, .. } = self;
        format!(
            "{decoded} frames decoded, {skipped} skipped for a newer one, {dropped} dropped, {shown} shown, {}",
            self.times()
        )
    }
}

/// The frame the decoder got last.
struct Given {
    time: i64,
    arrived: Instant,
    due: i64,
    begin: Instant,
    /// its picture has come
    is_done: bool,
}

fn is_late(given: &Option<Given>) -> bool {
    given.as_ref().is_some_and(|given| !given.is_done && given.begin.elapsed() < LATE_PICTURE)
}

fn next_decoder(stage: &mut stage::Taken) -> Result<Decoder> {
    stage.decoder.take().map_or_else(|| Decoder::new(None), Ok)
}

/// `start`: before the first frame.
fn show(queue: &Queue, start: Instant, turn: Turn, log: &Log) -> Result<()> {
    // (declared first: it goes last)
    let _libraries = Libraries::start()?;
    let mut stage = turn.take()?;
    let mut decoder = next_decoder(&mut stage)?;
    let mut is_on_card = decoder.is_on_card();
    log(format!("the window was free after {} ms", start.elapsed().as_millis()));

    // the beginning by itself: a phone sends its first pictures at once
    let mut beginning = Some(Statistics::default());
    let mut statistics = Statistics::default();
    let (mut size, mut failures) = ((0, 0), 0);
    let mut last_shown = start;
    let mut next_report = Instant::now() + FIRST_REPORT;
    let mut pictures: Vec<Picture> = Vec::new();
    let mut given: Option<Given> = None;
    let mut part = [0; 4];
    let mut bars = Bars::new(size, part, start);
    // (pictures that weren't shown as their shape wasn't known, since when, and when the last one is due)
    let (mut kept, mut kept_since, mut kept_due) = (0, start, 0);
    let mut has_shown = false;
    let first_shown = |time: Instant| {
        let since = time.saturating_duration_since(start).as_millis();
        log(format!("the first picture, {since} ms after the beginning of the stream"));
    };
    // (since the last look for bars there was another picture)
    let (mut is_unseen, mut last_look) = (false, start);
    let _timer = ShortWaits::start();
    let end = loop {
        let (frame, more) = {
            let mut waiting = queue.lock();
            if waiting.frames.is_empty() && !waiting.is_over {
                // (the window wants something now and then, too)
                let time = if is_late(&given) { LATE_INTERVAL } else { Duration::from_millis(15) };
                let result = queue.changed.wait_timeout(waiting, time);
                waiting = result.unwrap_or_else(PoisonError::into_inner).0;
            }
            if waiting.is_over {
                break "the stream is over";
            }
            (waiting.pop(), !waiting.frames.is_empty())
        };
        if !stage.is_mine() {
            break "something else is shown";
        }
        if stage.window.is_closed() {
            queue.lock().is_closed = stage.window.is_ended();
            break "the window was closed";
        }
        queue.gain.store((stage.window.gain() * 1000.) as u32, Relaxed);
        let mut is_new = false;
        if let Some(told) = frame.as_ref().and_then(|frame| frame.part).filter(|told| *told != part) {
            part = told;
            size = (0, 0);
        }
        if let Some(frame) = &frame {
            let time = (frame.arrived.saturating_duration_since(start).as_nanos() / 100) as i64;
            let (arrived, due) = (frame.arrived, frame.due);
            given = Some(Given { time, arrived, due, begin: Instant::now(), is_done: false });
            let mut result = decoder.decode(&frame.data, time, &mut pictures);
            if result.is_err() && is_on_card && frame.is_key {
                // the processor may do better, and it begins with this frame
                is_on_card = false;
                log(format!("the graphics card can't decode this: {result:?}; from now on the processor"));
                pictures.clear();
                decoder = Decoder::new(None)?;
                result = decoder.decode(&frame.data, time, &mut pictures);
            }
            if let Err(e) = result {
                failures += 1;
                log(format!("a frame can't be decoded: {e}"));
                if failures > MAX_FAILURES {
                    return Err(e);
                }
                pictures.clear();
                is_on_card = false;
                decoder = Decoder::new(None)?;
                let mut waiting = queue.lock();
                waiting.dropped += 1;
                waiting.needs_key = true;
                while waiting.frames.front().is_some_and(|frame| !frame.is_key) {
                    waiting.pop();
                    waiting.dropped += 1;
                }
                given = None;
                continue;
            }
        } else if is_late(&given) {
            // (an error comes again with the next frame)
            let _ = decoder.poll(&mut pictures);
        }
        if let Some(given) = &mut given {
            statistics.decoded += pictures.len() as u64;
            // only the newest one counts
            if let Some(picture) = pictures.pop() {
                given.is_done = picture.time >= given.time;
                statistics.skipped += pictures.len() as u64;
                pictures.clear();
                if more && last_shown.elapsed() < MAX_SKIPPED {
                    statistics.skipped += 1;
                } else {
                    let decoded = Instant::now();
                    let new_size = picture.layout.size();
                    if new_size != size {
                        size = new_size;
                        bars = Bars::new(size, part, decoded);
                        stage.renderer.forget_profile();
                        stage.keep(bars.is_open());
                        (kept, kept_since) = (0, decoded);
                        if !bars.is_open() {
                            stage.renderer.cut(None);
                            stage.window.set_picture_size(size);
                        }
                        let Layout { width, height, visible, .. } = picture.layout;
                        log(format!(
                            "the picture has {} x {} pixels ({width} x {height} with what isn't to be seen, from {}, {})",
                            size.0, size.1, visible.left, visible.top
                        ));
                    }
                    stage.renderer.load(&picture)?;
                    stage.window.set_moving();
                    is_new = true;
                    is_unseen = true;
                    // (without a time: at once)
                    let due = if given.due == 0 { now_ns() } else { given.due };
                    if bars.is_open() {
                        (kept, kept_due) = (kept + 1, due);
                        last_shown = Instant::now();
                    } else {
                        stage.draw()?;
                        last_shown = Instant::now();
                        stage.give(due);
                        let arrived = start + Duration::from_nanos(picture.time.max(0) as u64 * 100);
                        // (the frame it belongs to may have been given to the decoder long ago)
                        let is_held = !given.is_done;
                        let before = given.begin.saturating_duration_since(arrived);
                        let newest = given.begin.saturating_duration_since(given.arrived);
                        let times = Times {
                            waiting: if is_held { newest } else { before },
                            held: if is_held { before.saturating_sub(newest) } else { Duration::ZERO },
                            decoding: decoded.saturating_duration_since(given.begin),
                            drawing: last_shown.saturating_duration_since(decoded),
                        };
                        if !std::mem::replace(&mut has_shown, true) {
                            first_shown(last_shown);
                        }
                        statistics.add(times);
                        if let Some(first) = &mut beginning {
                            first.add(times);
                        }
                    }
                }
            }
        }
        if !is_new && stage.window.take_dirty() {
            stage.draw()?;
        }
        stage.look_after();
        let was_open = bars.is_open();
        let change = stage.renderer.take_profile()?.and_then(|profile| bars.look(&profile, Instant::now()));
        if let Some(visible) = change.or_else(|| bars.limit(Instant::now())) {
            let shown = visible
                .map_or(size, |part| ((part.right - part.left) as u32, (part.bottom - part.top) as u32));
            log(match visible {
                Some(_) => format!("black bars around {} x {} pixels: they aren't shown", shown.0, shown.1),
                None if was_open => "no black bars: all is shown".into(),
                None => "there is something in the black bars: all is shown".into(),
            });
            if was_open {
                let time = kept_since.elapsed().as_millis();
                log(format!("the shape was known after {time} ms, {kept} pictures weren't shown until then"));
                stage.keep(false);
            }
            stage.renderer.cut(visible);
            stage.window.set_picture_size(shown);
            stage.draw()?;
            stage.give(if was_open { kept_due } else { now_ns() });
            if !std::mem::replace(&mut has_shown, true) {
                first_shown(Instant::now());
            }
        }
        if is_unseen
            && bars.is_possible()
            && last_look.elapsed() >= if bars.is_open() { OPENING_INTERVAL } else { BARS_INTERVAL }
            && stage.renderer.start_profile()?
        {
            (is_unseen, last_look) = (false, Instant::now());
        }
        if let Some(first) = beginning.take_if(|first| first.shown >= 60) {
            log(format!("the first pictures: {}", first.times()));
        }
        if Instant::now() >= next_report {
            next_report = Instant::now() + NEXT_REPORTS;
            log(format!("picture so far: {}", statistics.text(queue.lock().dropped)));
        }
    };
    log(format!("picture: {end}. In all: {}", statistics.text(queue.lock().dropped)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(kind: u8, size: usize) -> Vec<u8> {
        let mut data = (size as u32).to_be_bytes().to_vec();
        data.push(kind);
        data.resize(4 + size, 1);
        data
    }

    #[test]
    fn waits_for_a_key_frame() {
        let now = Instant::now();
        let mut waiting = Waiting { needs_key: true, parameters: Some(vec![9; 3]), ..Waiting::default() };
        waiting.push(frame(0x41, 10), now, 0);
        assert!(waiting.pop().is_none());
        waiting.push(frame(0x65, 10), now, 0);
        waiting.push(frame(0x41, 10), now, 0);
        waiting.push(vec![0, 0, 1], now, 0);
        let first = waiting.pop().unwrap();
        assert!(first.is_key && first.data[..3] == [9; 3] && first.data.len() == 17);
        assert_eq!(waiting.pop().unwrap().data.len(), 14);
        assert_eq!((waiting.bytes, waiting.dropped), (0, 2));
    }

    #[test]
    fn has_limits() {
        let now = Instant::now();
        let mut waiting = Waiting::default();
        for _ in 0..MAX_FRAMES {
            waiting.push(frame(0x41, 10), now, 0);
        }
        assert_eq!(waiting.frames.len(), MAX_FRAMES);
        waiting.push(frame(0x41, 10), now, 0);
        assert_eq!((waiting.frames.len(), waiting.bytes, waiting.dropped), (0, 0, MAX_FRAMES as u64 + 1));
        for _ in 0..10 {
            waiting.push(frame(0x65, MAX_BYTES / 4), now, 0);
            assert!(waiting.bytes <= MAX_BYTES);
        }
        waiting.push(frame(0x65, MAX_BYTES + 1), now, 0);
        assert!(waiting.bytes <= MAX_BYTES);
    }
}
