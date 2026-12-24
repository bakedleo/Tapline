//! Shows a screen which comes over the network as H.264: a window, a decoder and what goes between them.
//!
//! The content is the sender's, so this belongs into the process of the user, never into a service with
//! more rights. It knows nothing of AirPlay: [`Screen`] gets the parameter sets and the frames.

pub mod bitstream;
pub mod decoder;
pub mod render;
pub mod window;

use self::decoder::{Decoder, Picture};
use self::render::Renderer;
use self::window::Window;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows_core::Result;

/// What may wait for the decoder. More than that: it's too slow, and goes on at the next key frame.
const MAX_FRAMES: usize = 120;
const MAX_BYTES: usize = 48 * 1024 * 1024;
/// A picture is shown at least so often, also when more are waiting.
const MAX_SKIPPED: Duration = Duration::from_millis(100);
const FIRST_REPORT: Duration = Duration::from_secs(10);
const NEXT_REPORTS: Duration = Duration::from_secs(60);
/// The decoder is made anew after a failure, but not forever.
const MAX_FAILURES: u32 = 20;

/// Lines for the log. They tell nothing about the content.
pub type Log = Arc<dyn Fn(String) + Send + Sync>;

struct Frame {
    data: Vec<u8>,
    is_key: bool,
    arrived: Instant,
}

#[derive(Default)]
struct Waiting {
    frames: VecDeque<Frame>,
    bytes: usize,
    /// for the next key frame
    parameters: Option<Vec<u8>>,
    needs_key: bool,
    dropped: u64,
    is_over: bool,
}

impl Waiting {
    fn push(&mut self, mut data: Vec<u8>, arrived: Instant) {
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
        self.frames.push_back(Frame { data, is_key, arrived });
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
}

impl Queue {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The window for one stream. It opens with the first picture and closes when this is dropped.
pub struct Screen {
    queue: Arc<Queue>,
    last_parameters: Vec<u8>,
    thread: Option<JoinHandle<()>>,
}

impl Screen {
    pub fn open(title: String, log: Log) -> std::io::Result<Self> {
        let start = Instant::now();
        let queue = Arc::new(Queue::default());
        // (nothing can be decoded before the first key frame)
        queue.lock().needs_key = true;
        let thread = std::thread::Builder::new().name("screen decoder".into()).spawn({
            let queue = queue.clone();
            move || {
                if let Err(e) = show(&queue, start, &title, &log) {
                    log(format!("PROBLEM: the picture can't be shown: {e}"));
                }
                // whatever comes now has nobody to wait for
                let mut waiting = queue.lock();
                waiting.is_over = true;
                waiting.frames.clear();
            }
        })?;
        Ok(Self { queue, last_parameters: Vec::new(), thread: Some(thread) })
    }

    /// The parameter sets, as an avcC: with the first frame, and when the picture changes its size. False:
    /// it's something else.
    pub fn set_format(&mut self, avcc: &[u8]) -> bool {
        let Some(parameters) = bitstream::parameters(avcc) else { return false };
        self.last_parameters.clone_from(&parameters);
        self.queue.lock().parameters = Some(parameters);
        true
    }

    /// One frame: units with their length in front.
    pub fn frame(&self, data: Vec<u8>, arrived: Instant) {
        let mut waiting = self.queue.lock();
        if waiting.is_over {
            return;
        }
        // a decoder that starts anew needs them again
        if waiting.needs_key && waiting.parameters.is_none() && !self.last_parameters.is_empty() {
            waiting.parameters = Some(self.last_parameters.clone());
        }
        waiting.push(data, arrived);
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
struct Libraries;

impl Libraries {
    fn start() -> Result<Self> {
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

#[derive(Default)]
struct Statistics {
    decoded: u64,
    shown: u64,
    /// from the arrival to the display, of those shown
    total: Duration,
    longest: Duration,
    skipped: u64,
}

impl Statistics {
    fn text(&self, dropped: u64) -> String {
        let Self { decoded, shown, total, longest, skipped } = self;
        let ms = |time: Duration| time.as_secs_f64() * 1000.;
        let mean = ms(*total) / (*shown).max(1) as f64;
        format!(
            "{decoded} frames decoded, {shown} shown, {skipped} skipped for a newer one, {dropped} dropped; from the arrival to the display {mean:.1} ms on average, {:.1} ms at most",
            ms(*longest)
        )
    }
}

/// `start`: before the first frame.
fn show(queue: &Queue, start: Instant, title: &str, log: &Log) -> Result<()> {
    // (declared first: it goes last)
    let _libraries = Libraries::start()?;
    let (device, has_video) = render::create_device()?;
    let mut decoder = None;
    if has_video {
        match Decoder::new(Some(&device)) {
            Ok(on_card) => decoder = Some(on_card),
            Err(e) => log(format!("the graphics card doesn't decode ({e})")),
        }
    }
    let mut is_on_card = decoder.is_some();
    let mut decoder = match decoder {
        Some(decoder) => decoder,
        None => Decoder::new(None)?,
    };
    let place = |is_on_card| if is_on_card { "the graphics card" } else { "the processor" };
    log(format!("shown with {}, decoded by {}", render::device_name(&device), place(is_on_card)));
    let window = Window::open(title.into())?;
    let mut renderer = Renderer::new(&device, window.handle())?;

    let mut statistics = Statistics::default();
    let (mut size, mut failures) = ((0, 0), 0);
    let mut last_shown = start;
    let mut next_report = Instant::now() + FIRST_REPORT;
    let mut pictures: Vec<Picture> = Vec::new();
    let end = loop {
        let (frame, more) = {
            let mut waiting = queue.lock();
            if waiting.frames.is_empty() && !waiting.is_over {
                // (the window wants something now and then, too)
                let result = queue.changed.wait_timeout(waiting, Duration::from_millis(15));
                waiting = result.unwrap_or_else(PoisonError::into_inner).0;
            }
            if waiting.is_over {
                break "the stream is over";
            }
            (waiting.pop(), !waiting.frames.is_empty())
        };
        if window.is_closed() {
            break "the window was closed";
        }
        let mut is_new = false;
        if let Some(frame) = frame {
            let time = (frame.arrived.saturating_duration_since(start).as_nanos() / 100) as i64;
            let mut result = decoder.decode(&frame.data, time, &mut pictures);
            if result.is_err() && is_on_card && frame.is_key {
                // the processor may do better, and it begins with this frame
                is_on_card = false;
                log(format!("the graphics card can't decode this: {result:?}; from now on {}", place(false)));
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
                continue;
            }
            statistics.decoded += pictures.len() as u64;
            // only the newest one counts
            if let Some(picture) = pictures.pop() {
                statistics.skipped += pictures.len() as u64;
                pictures.clear();
                if more && last_shown.elapsed() < MAX_SKIPPED {
                    statistics.skipped += 1;
                } else {
                    let new_size = picture.layout.size();
                    if new_size != size {
                        size = new_size;
                        window.set_picture_size(size);
                        log(format!("the picture has {} x {} pixels", size.0, size.1));
                    }
                    renderer.load(&picture)?;
                    is_new = true;
                    renderer.draw(window.size())?;
                    last_shown = Instant::now();
                    let arrived = start + Duration::from_nanos(picture.time.max(0) as u64 * 100);
                    let delay = last_shown.saturating_duration_since(arrived);
                    statistics.shown += 1;
                    statistics.total += delay;
                    statistics.longest = statistics.longest.max(delay);
                }
            }
        }
        if !is_new && window.take_dirty() {
            renderer.draw(window.size())?;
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
        waiting.push(frame(0x41, 10), now);
        assert!(waiting.pop().is_none());
        waiting.push(frame(0x65, 10), now);
        waiting.push(frame(0x41, 10), now);
        waiting.push(vec![0, 0, 1], now);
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
            waiting.push(frame(0x41, 10), now);
        }
        assert_eq!(waiting.frames.len(), MAX_FRAMES);
        waiting.push(frame(0x41, 10), now);
        assert_eq!((waiting.frames.len(), waiting.bytes, waiting.dropped), (0, 0, MAX_FRAMES as u64 + 1));
        for _ in 0..10 {
            waiting.push(frame(0x65, MAX_BYTES / 4), now);
            assert!(waiting.bytes <= MAX_BYTES);
        }
        waiting.push(frame(0x65, MAX_BYTES + 1), now);
        assert!(waiting.bytes <= MAX_BYTES);
    }
}
