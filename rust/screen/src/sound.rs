//! The sound of a video once more, for somebody else than the speakers. The player of Windows doesn't give out
//! what it plays, but all of it comes through our hands ([`crate::parts`]): it's decoded here a second time, and
//! handed out just before it's due. When that is comes from the player: the picture that is seen at a moment
//! and the sound given for that moment belong together. No volume is applied.

use crate::parts::{self, Frame, Track};
use crate::{Libraries, Log};
use std::collections::{BTreeMap, HashMap};
use std::mem::ManuallyDrop;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_core::{Error, Result};

/// So long before it's due it's handed out.
const LEAD: Duration = Duration::from_millis(100);
/// Another place than expected by this much: a jump.
const JUMP: i64 = 50_000;
/// Between two frames. More: something is missing.
const GAP: i64 = 5_000;
/// The decoder needs some frames before the first one that is heard.
const RUN_UP: i64 = 100_000;
/// It never comes this much further than that.
const AHEAD: Duration = Duration::from_millis(300);
const PAUSE: Duration = Duration::from_millis(10);
/// Encoded. An hour of good sound; what is the farthest from the playback goes first.
const MAX_BYTES: usize = 64 * 1024 * 1024;
/// Numbers in one piece, for two channels.
pub const MAX_PIECE: usize = 8192;
const MAX_FAILURES: u32 = 20;

pub enum Sound<'a> {
    /// `due`: when the first one is heard; two channels, one after the other
    Samples { due: Instant, rate: u32, samples: &'a [f32] },
    /// what isn't due yet isn't heard any more
    Flush,
}

pub type Sink = Arc<dyn Fn(Sound) + Send + Sync>;

/// Where the playback is. `time`: that in the stream, in microseconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clock {
    pub time: i64,
    pub at: Instant,
    pub rate: f64,
}

impl Clock {
    fn due(&self, time: i64) -> Instant {
        let micros = (time - self.time) as f64 / self.rate;
        let distance = Duration::from_micros(micros.abs().min(1e12) as u64);
        let due = if micros < 0. { self.at.checked_sub(distance) } else { self.at.checked_add(distance) };
        due.unwrap_or(self.at)
    }

    /// So long before it's due a frame is decoded. (For another speed some of the sound after it is needed.)
    fn lead(&self) -> Duration {
        if self.rate == 1. { LEAD } else { LEAD + Duration::from_secs_f64(0.06 / self.rate.max(0.1)) }
    }

    fn time_at(&self, now: Instant) -> i64 {
        let passed = now.saturating_duration_since(self.at).as_secs_f64();
        self.time + (passed * self.rate * 1e6) as i64
    }
}

#[derive(Default)]
struct State {
    frames: BTreeMap<i64, Vec<u8>>,
    bytes: usize,
    /// of each playlist
    tracks: HashMap<usize, Option<Track>>,
    /// None: it stands still
    clock: Option<Clock>,
    place: i64,
    is_over: bool,
}

impl State {
    fn add(&mut self, frames: Vec<Frame>) {
        let (Some(first), Some(last)) = (frames.first(), frames.last()) else { return };
        if last.time < first.time {
            return;
        }
        // (the same moment in another quality: the new one counts, as for the player)
        let old: Vec<i64> = self.frames.range(first.time - GAP..=last.time).map(|(time, _)| *time).collect();
        for time in old {
            self.remove(time);
        }
        for Frame { time, data } in frames {
            self.bytes += data.len();
            let old = self.frames.insert(time, data);
            self.bytes -= old.map_or(0, |old| old.len());
        }
        while self.bytes > MAX_BYTES {
            let ends = [self.frames.first_key_value(), self.frames.last_key_value()];
            let far = ends.into_iter().flatten().map(|(time, _)| *time);
            let Some(farthest) = far.max_by_key(|time| (time - self.place).abs()) else { return };
            self.remove(farthest);
        }
    }

    fn remove(&mut self, time: i64) {
        self.bytes -= self.frames.remove(&time).map_or(0, |data| data.len());
    }

    fn next(&self, from: i64) -> Option<Frame> {
        let (time, data) = self.frames.range(from..).next()?;
        Some(Frame { time: *time, data: data.clone() })
    }
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Takes the parts and the clock of one playback.
pub struct Copy {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Copy {
    pub fn new(sink: Sink, log: Log) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let thread = std::thread::Builder::new().name("video sound".into()).spawn({
            let shared = shared.clone();
            move || {
                if let Err(e) = run(&shared, &sink, &log) {
                    log(format!("PROBLEM: OBS doesn't get the sound: {e}"));
                }
            }
        })?;
        Ok(Self { shared, thread: Some(thread) })
    }

    /// `list`: the playlist it belongs to.
    pub fn part(&self, list: usize, data: &[u8]) {
        let mut track = self.shared.lock().tracks.get(&list).copied().flatten();
        let frames = parts::sound(data, &mut track);
        let mut state = self.shared.lock();
        state.tracks.insert(list, track);
        state.add(frames);
    }

    /// None: a pause, or it waits for more.
    pub fn set_clock(&self, clock: Option<Clock>) {
        let mut state = self.shared.lock();
        state.place = clock.map_or(state.place, |clock| clock.time);
        let is_news = state.clock.is_some() != clock.is_some();
        state.clock = clock;
        drop(state);
        if is_news {
            self.shared.changed.notify_all();
        }
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        self.shared.lock().is_over = true;
        self.shared.changed.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Sound that goes on without a break.
struct Run {
    decoder: Decoder,
    /// the beginning of the frames: of the same kind
    kind: [u8; 2],
    rate: f64,
    /// the time after the last frame
    next: i64,
    /// only what is after this is heard
    from: i64,
    stretch: Option<Stretch>,
    /// of the next sample
    due: Option<Instant>,
}

fn kind_of(data: &[u8]) -> [u8; 2] {
    // rate, and channels
    [data[2] & 0x3D, data[3] & 0xC0]
}

impl Run {
    fn new(frame: &Frame, from: i64, rate: f64) -> Result<Self> {
        Ok(Self {
            decoder: Decoder::new(&frame.data)?,
            kind: kind_of(&frame.data),
            rate,
            next: frame.time,
            from,
            stretch: None,
            due: None,
        })
    }

    /// Hands out what comes of this frame. False: the times have jumped.
    fn play(&mut self, frame: &Frame, clock: &Clock, sink: &Sink) -> Result<bool> {
        let mut pieces = Vec::new();
        self.decoder.decode(frame, &mut pieces)?;
        for Piece { mut time, rate, mut samples } in pieces {
            let length = |samples: usize| samples as i64 / 2 * 1_000_000 / i64::from(rate);
            let early = (self.from - time).max(0) as u64 * u64::from(rate) / 1_000_000;
            let early = (early as usize * 2).min(samples.len());
            samples.drain(..early);
            time += length(early);
            // (all of it is before the beginning)
            if samples.is_empty() {
                continue;
            }
            if self.rate != 1. {
                let stretch = self.stretch.get_or_insert_with(|| Stretch::new(rate, self.rate, time));
                (time, samples) = stretch.put(&samples);
            }
            if samples.is_empty() {
                continue;
            }
            let wanted = clock.due(time);
            let mut due = self.due.unwrap_or(wanted);
            // (the clock of the player isn't quite that of the PC: a little nearer each time)
            let (late, early) =
                (wanted.saturating_duration_since(due), due.saturating_duration_since(wanted));
            if (late + early).as_micros() as i64 > JUMP {
                return Ok(false);
            }
            due = due + late / 32 - early / 32;
            for part in samples.chunks(MAX_PIECE) {
                sink(Sound::Samples { due, rate, samples: part });
                due += Duration::from_secs_f64(part.len() as f64 / 2. / f64::from(rate));
            }
            self.due = Some(due);
        }
        Ok(true)
    }
}

fn run(shared: &Shared, sink: &Sink, log: &Log) -> Result<()> {
    let _libraries = Libraries::start()?;
    let mut current: Option<Run> = None;
    let mut has_begun = false;
    let mut failures = 0;
    loop {
        let (clock, frame) = {
            let state = shared.lock();
            let result = shared.changed.wait_timeout_while(state, PAUSE, |state| !state.is_over);
            let mut state = result.unwrap_or_else(PoisonError::into_inner).0;
            if state.is_over || state.clock.is_none() {
                let is_over = state.is_over;
                if current.take().is_some() {
                    drop(state);
                    sink(Sound::Flush);
                    state = shared.lock();
                }
                if is_over {
                    return Ok(());
                }
                let is_idle = |state: &mut State| !state.is_over && state.clock.is_none();
                drop(shared.changed.wait_while(state, is_idle));
                continue;
            }
            let Some(clock) = state.clock else { continue };
            let from = current.as_ref().map_or(clock.time_at(Instant::now()) - RUN_UP, |run| run.next - GAP);
            (clock, state.next(from))
        };
        // everything that is due soon
        let mut next = frame;
        loop {
            let now = Instant::now();
            let here = clock.time_at(now);
            // it goes on at another place, or has fallen behind
            let is_wrong = current.as_ref().is_some_and(|run| {
                run.rate != clock.rate
                    || run.next.max(run.from) < here - JUMP
                    || clock.due(run.next) > now + clock.lead() + AHEAD
            });
            if is_wrong {
                current = None;
                sink(Sound::Flush);
                break;
            }
            let Some(frame) = next.take().filter(|frame| clock.due(frame.time) < now + clock.lead()) else {
                break;
            };
            // (after a gap the decoder begins anew)
            let is_new = current
                .as_ref()
                .is_none_or(|run| frame.time > run.next + GAP || run.kind != kind_of(&frame.data));
            let result = match current.take().filter(|_| !is_new) {
                Some(run) => Ok(run),
                None => Run::new(&frame, here.max(frame.time), clock.rate),
            };
            let result = result.and_then(|mut run| Ok((run.play(&frame, &clock, sink)?, run)));
            match result {
                Ok((true, mut run)) => {
                    run.next = frame.time + parts::length(&frame.data);
                    if !std::mem::replace(&mut has_begun, true) {
                        log(format!("sound for OBS: {} Hz", run.decoder.rate));
                    }
                    // (never the same one again)
                    next = shared.lock().next((run.next - GAP).max(frame.time + 1));
                    current = Some(run);
                }
                Ok((false, _)) => {
                    sink(Sound::Flush);
                    break;
                }
                Err(e) => {
                    sink(Sound::Flush);
                    failures += 1;
                    if failures >= MAX_FAILURES {
                        return Err(e);
                    }
                    // (the next ones may be better)
                    next = shared.lock().next(frame.time + 1);
                }
            }
        }
    }
}

// --- the decoder ---

struct Piece {
    time: i64,
    rate: u32,
    samples: Vec<f32>,
}

/// AAC (LC and HE) with the decoder of Windows, as the player has it.
struct Decoder {
    transform: IMFTransform,
    rate: u32,
    channels: usize,
    size: u32,
}

fn failed(text: &str) -> Error {
    Error::new(E_FAIL, text)
}

impl Decoder {
    fn new(frame: &[u8]) -> Result<Self> {
        let rate =
            *parts::RATES.get(usize::from(frame[2] >> 2 & 15)).ok_or_else(|| failed("a rate of its own"))?;
        let channels = match (frame[2] & 1) << 2 | frame[3] >> 6 {
            0 => return Err(failed("channels of its own")),
            7 => 8,
            n => n.into(),
        };
        // SAFETY: COM calls with valid arguments; the transform is used by this thread only
        unsafe {
            let transform: IMFTransform = CoCreateInstance(&CMSAACDecMFT, None, CLSCTX_INPROC_SERVER)?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels)?;
            // with headers (ADTS); of an unknown profile
            input.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 1)?;
            input.SetBlob(&MF_MT_USER_DATA, &[1, 0, 0xFE, 0, 0, 0, 0, 0, 0, 0, 0, 0])?;
            transform.SetInputType(0, &input, 0)?;
            let mut decoder = Self { transform, rate, channels: 0, size: 0 };
            decoder.choose_output()?;
            decoder.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(decoder)
        }
    }

    fn choose_output(&mut self) -> Result<()> {
        // SAFETY: COM calls with valid arguments
        unsafe {
            let mut index = 0;
            let kind = loop {
                let kind = self.transform.GetOutputAvailableType(0, index)?;
                if kind.GetGUID(&MF_MT_SUBTYPE)? == MFAudioFormat_Float {
                    break kind;
                }
                index += 1;
            };
            self.transform.SetOutputType(0, &kind, 0)?;
            self.rate = kind.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)?;
            self.channels = kind.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)? as usize;
            self.size = self.transform.GetOutputStreamInfo(0)?.cbSize.max(64 * 1024);
        }
        let is_possible = (1..=8).contains(&self.channels) && (7000..=192_000).contains(&self.rate);
        if is_possible { Ok(()) } else { Err(failed("a sound of an impossible kind")) }
    }

    fn decode(&mut self, frame: &Frame, out: &mut Vec<Piece>) -> Result<()> {
        // SAFETY: COM calls with valid arguments; the buffer has room for the frame
        unsafe {
            let buffer = MFCreateMemoryBuffer(frame.data.len() as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            std::ptr::copy_nonoverlapping(frame.data.as_ptr(), target, frame.data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(frame.data.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(frame.time.saturating_mul(10))?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        for _ in 0..16 {
            // SAFETY: COM calls with valid arguments; what the transform leaves in the buffer is taken out of
            // it exactly once, and only as much is read as there is
            unsafe {
                let sample = MFCreateSample()?;
                sample.AddBuffer(&MFCreateMemoryBuffer(self.size)?)?;
                let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                    pSample: ManuallyDrop::new(Some(sample)),
                    ..Default::default()
                }];
                let mut status = 0;
                let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
                let [buffer] = buffers;
                let sample = ManuallyDrop::into_inner(buffer.pSample);
                drop(ManuallyDrop::into_inner(buffer.pEvents));
                match result {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        self.choose_output()?;
                        continue;
                    }
                    Err(e) => return Err(e),
                }
                let sample = sample.ok_or_else(|| failed("no sound"))?;
                let buffer = sample.ConvertToContiguousBuffer()?;
                let (mut data, mut size) = (std::ptr::null_mut(), 0);
                buffer.Lock(&mut data, None, Some(&mut size))?;
                let samples = if data.is_null() {
                    Vec::new()
                } else {
                    let data = std::slice::from_raw_parts(data, size as usize);
                    let samples = data.as_chunks().0.iter().map(|b| f32::from_le_bytes(*b));
                    stereo(&samples.collect::<Vec<f32>>(), self.channels)
                };
                buffer.Unlock()?;
                out.push(Piece { time: sample.GetSampleTime()? / 10, rate: self.rate, samples });
            }
        }
        Err(failed("the decoder doesn't stop"))
    }
}

/// `samples`: in the order of Windows, front left and right first, then the centre, the bass, the others.
fn stereo(samples: &[f32], channels: usize) -> Vec<f32> {
    let is_fine = |value: f32| if value.is_finite() { value.clamp(-4., 4.) } else { 0. };
    match channels {
        1 => samples.iter().flat_map(|v| [is_fine(*v); 2]).collect(),
        2 => samples.iter().map(|v| is_fine(*v)).collect(),
        _ => samples
            .chunks_exact(channels)
            .flat_map(|frame| {
                let centre = is_fine(frame[2]) * std::f32::consts::FRAC_1_SQRT_2;
                let mut out = [is_fine(frame[0]) + centre, is_fine(frame[1]) + centre];
                let others = if channels > 4 { &frame[4..] } else { &frame[3..] };
                for (i, value) in others.iter().enumerate() {
                    out[i % 2] += is_fine(*value) * std::f32::consts::FRAC_1_SQRT_2;
                }
                out
            })
            .collect(),
    }
}

// --- faster and slower ---

/// Another speed at the same pitch: pieces of the sound one over the other, each where it fits the best to
/// what was before (WSOLA).
struct Stretch {
    rate: u32,
    speed: f64,
    /// frames in a step
    step: usize,
    search: usize,
    /// two channels
    input: Vec<f32>,
    /// the time of the first one in it
    time: i64,
    /// frames given away since then
    gone: u64,
    /// where the last piece began, and where the next one should, in frames of the input
    last: Option<usize>,
    next: f64,
}

impl Stretch {
    fn new(rate: u32, speed: f64, time: i64) -> Self {
        let step = (rate / 50) as usize;
        Self { rate, speed, step, search: step / 2, input: Vec::new(), time, gone: 0, last: None, next: 0. }
    }

    fn mono(&self, at: usize) -> f32 {
        self.input[at * 2] + self.input[at * 2 + 1]
    }

    /// The place near `wanted` where the sound looks the most like that at `like`.
    fn best(&self, wanted: usize, like: usize) -> usize {
        let score = |from: usize| {
            let (mut product, mut energy) = (0f32, 1e-6f32);
            for i in (0..self.step).step_by(4) {
                let value = self.mono(from + i);
                product += value * self.mono(like + i);
                energy += value * value;
            }
            product / energy.sqrt()
        };
        let places = (wanted.saturating_sub(self.search)..=wanted + self.search).step_by(4);
        // (as it was wanted, if nothing is better: silence)
        places.map(|at| (at, score(at))).fold((wanted, score(wanted)), |a, b| if b.1 > a.1 { b } else { a }).0
    }

    /// Gives what is finished, and the time in the stream it belongs to.
    fn put(&mut self, samples: &[f32]) -> (i64, Vec<f32>) {
        self.input.extend_from_slice(samples);
        let begin = self.time + ((self.gone as f64 + self.next) * 1e6 / f64::from(self.rate)) as i64;
        let mut out = Vec::new();
        loop {
            let wanted = self.next as usize;
            let like = self.last.map(|last| last + self.step);
            let end = (wanted + self.search).max(like.unwrap_or(0)) + self.step;
            if end * 2 > self.input.len() {
                break;
            }
            let place = like.map_or(wanted, |like| self.best(wanted, like));
            for i in 0..self.step {
                let part = (i as f32 + 0.5) / self.step as f32;
                for channel in 0..2 {
                    let new = self.input[(place + i) * 2 + channel];
                    let old = like.map_or(new, |like| self.input[(like + i) * 2 + channel]);
                    out.push(old + (new - old) * part);
                }
            }
            self.last = Some(place);
            self.next += self.step as f64 * self.speed;
        }
        let unused = self.last.unwrap_or(0).min((self.next as usize).saturating_sub(self.search));
        let unused = unused.min(self.input.len() / 2);
        self.input.drain(..unused * 2);
        self.gone += unused as u64;
        self.next -= unused as f64;
        self.last = self.last.map(|last| last - unused);
        (begin, out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_media::{SOUND_RATE, packed_sound, sound, tones};

    /// In units of a second / 90000, as the parts have it.
    const BEGIN: u64 = 900_000;
    const BEGIN_MICROS: i64 = 10_000_000;

    #[derive(Default)]
    struct Heard {
        /// when each tone begins
        tones: Vec<Instant>,
        quiet: u32,
        flushes: u32,
        /// what came after its time
        late: u32,
    }

    /// A copy with some seconds of tones, one at the beginning of each second.
    fn copy() -> (Copy, Arc<Mutex<Heard>>) {
        let _libraries = Libraries::start().unwrap();
        let frames = sound(&tones(6, 880.)).unwrap();
        let heard = Arc::new(Mutex::new(Heard { quiet: SOUND_RATE, ..Heard::default() }));
        let sink: Sink = Arc::new({
            let heard = heard.clone();
            move |sound| {
                let mut heard = heard.lock().unwrap();
                let Sound::Samples { due, rate, samples } = sound else {
                    heard.flushes += 1;
                    return;
                };
                heard.late += u32::from(due < Instant::now());
                for (i, frame) in samples.chunks(2).enumerate() {
                    if frame[0].abs() > 0.12 {
                        if heard.quiet > rate / 10 {
                            heard.tones.push(due + Duration::from_secs_f64(i as f64 / f64::from(rate)));
                        }
                        heard.quiet = 0;
                    } else {
                        heard.quiet += 1;
                    }
                }
            }
        });
        let copy = Copy::new(sink, Arc::new(|_| {})).unwrap();
        copy.part(0, &packed_sound(&frames, BEGIN));
        (copy, heard)
    }

    /// Plays from here, and gives how far the first tone is from its time, in milliseconds.
    fn first_tone(rate: f64) -> f64 {
        let (copy, heard) = copy();
        let clock = Clock { time: BEGIN_MICROS + 1_600_000, at: Instant::now(), rate };
        copy.set_clock(Some(clock));
        let end = Instant::now() + Duration::from_secs(20);
        while heard.lock().unwrap().tones.is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        let (tone, wanted) = (heard.lock().unwrap().tones[0], clock.due(BEGIN_MICROS + 2_000_000));
        tone.saturating_duration_since(wanted).as_secs_f64() * 1e3
            - wanted.saturating_duration_since(tone).as_secs_f64() * 1e3
    }

    #[test]
    fn a_tone_comes_in_time() {
        let distance = first_tone(1.);
        assert!(distance.abs() < 5., "{distance} ms");
    }

    #[test]
    fn at_other_speeds() {
        for rate in [0.5, 1.5, 2.] {
            let distance = first_tone(rate);
            assert!(distance.abs() < 45., "{distance} ms at {rate}");
        }
    }

    #[test]
    fn a_pause_and_a_jump() {
        let (copy, heard) = copy();
        copy.set_clock(Some(Clock { time: BEGIN_MICROS + 200_000, at: Instant::now(), rate: 1. }));
        std::thread::sleep(Duration::from_millis(100));
        // what was given isn't heard, and nothing more comes
        copy.set_clock(None);
        std::thread::sleep(Duration::from_millis(1500));
        {
            let heard = heard.lock().unwrap();
            // (on a busy PC it falls behind, and begins anew)
            assert!(heard.flushes >= 1 && heard.tones.is_empty());
        }
        let clock = Clock { time: BEGIN_MICROS + 3_800_000, at: Instant::now(), rate: 1. };
        copy.set_clock(Some(clock));
        std::thread::sleep(Duration::from_millis(100));
        let clock = Clock { time: BEGIN_MICROS + 2_700_000, at: Instant::now(), rate: 1. };
        copy.set_clock(Some(clock));
        std::thread::sleep(Duration::from_millis(1200));
        drop(copy);
        let heard = heard.lock().unwrap();
        let last = heard.tones.last().unwrap();
        let wanted = clock.due(BEGIN_MICROS + 3_000_000);
        assert!(
            last.saturating_duration_since(wanted) + wanted.saturating_duration_since(*last)
                < Duration::from_millis(5)
        );
        assert!(heard.flushes >= 3);
    }
}
