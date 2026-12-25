//! Plays a stream (HTTP Live Streaming) with the player of Windows. It gets every playlist and every part from
//! a [`Source`], never from the network, and draws into the window of the [`Stage`]. The sound goes to the
//! device it is told, or to the default one.

use crate::share::now_ns;
use crate::sound::{Clock, Copy, Sink};
use crate::stage::{Stage, Taken, Turn};
use crate::{Libraries, Log};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Foundation::{
    IAsyncOperationWithProgress, IClosable, IClosable_Impl, IReference, PropertyValue, TypedEventHandler, Uri,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DSurface;
use windows::Media::Core::MediaSource;
use windows::Media::Playback::{
    IMediaPlaybackSource, MediaPlaybackState, MediaPlayer, MediaPlayerError, MediaPlayerFailedEventArgs,
};
use windows::Media::Streaming::Adaptive::*;
use windows::Storage::Streams::{DataWriter, IBuffer, InMemoryRandomAccessStream};
use windows::Web::Http::Filters::{IHttpFilter, IHttpFilter_Impl};
use windows::Web::Http::{
    HttpBufferContent, HttpClient, HttpProgress, HttpRequestMessage, HttpResponseMessage, HttpStatusCode,
};
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11SurfaceFromDXGISurface;
use windows_core::{Error, HSTRING, Interface, Ref, Result, implement};

/// Requests of the player at the same time. It has two or three.
const MAX_REQUESTS: usize = 8;
const PLAYLIST_TYPE: &str = "application/vnd.apple.mpegurl";
const MAX_SIDE: u32 = 4096;
const TICKS: f64 = 1e7;
/// The pause between two looks at the state.
const PAUSE: Duration = Duration::from_millis(15);
const STATUS_INTERVAL: Duration = Duration::from_millis(100);
/// A picture for the beginning has to come within this time.
const OPEN_TIME: Duration = Duration::from_secs(40);
/// Now and then the player of Windows stops for no reason, mostly at the beginning, while the PC is busy. It's
/// begun again when it had all it wanted for so long.
const STUCK_TIME: Duration = Duration::from_secs(5);
const MAX_RESTARTS: u32 = 3;

/// Where the stream comes from.
pub trait Source: Send + Sync {
    /// The address of the first playlist, and its text.
    fn first(&self) -> std::result::Result<(String, Vec<u8>), String>;

    /// What is at an address of the playlists. It may take its time; None: there is nothing.
    fn get(&self, address: &str) -> Option<Vec<u8>>;

    /// The number of the playlist this part belongs to, if the sound that is heard is in it.
    fn sound_list(&self, _address: &str) -> Option<usize> {
        None
    }

    /// The BANDWIDTH of what is to be loaded from now on; None: the player chooses.
    fn bandwidth(&self) -> Option<u32> {
        None
    }

    /// There are pictures: so many were left out, and so often it had to wait.
    fn seen(&self, _dropped: u32, _stalls: u32) {}

    /// The playback is there, in seconds: often while it goes on, and at once after a jump.
    fn at(&self, _seconds: f64) {}

    /// Nothing is needed any more: [`Self::get`] has to come back.
    fn end(&self);
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Opening,
    /// it has shown something, or waits for more of it
    Ready,
    Ended,
    Failed(String),
    /// the window was closed, or somebody else has it
    Closed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub phase: Phase,
    pub position: f64,
    /// None: not known, or without an end
    pub duration: Option<f64>,
    /// it wants to play, but has nothing to play now
    pub is_waiting: bool,
    pub size: (u32, u32),
}

#[derive(Debug, Default)]
struct Wishes {
    rate: f64,
    /// seconds
    seek: Option<f64>,
    /// 0 to 1
    volume: f64,
    is_over: bool,
}

struct Control {
    wishes: Mutex<Wishes>,
    changed: Condvar,
    status: Mutex<Status>,
    has_frame: AtomicBool,
    /// how many the player had
    pictures: AtomicU32,
    has_ended: AtomicBool,
    /// somebody has closed the window
    is_closed: AtomicBool,
    failure: Mutex<Option<String>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Control {
    fn fail(&self, text: String) {
        lock(&self.failure).get_or_insert(text);
        self.changed.notify_all();
    }
}

pub struct Player {
    control: Arc<Control>,
    source: Arc<dyn Source>,
    thread: Option<JoinHandle<()>>,
}

pub struct Start {
    /// seconds
    pub position: f64,
    pub rate: f64,
    pub volume: f64,
    /// of the app, for people
    pub name: String,
    /// The id of the output, as the Core Audio functions have it. Empty: the default one.
    pub device: String,
    /// the id of the receiver, for OBS
    pub receiver: String,
    /// see [`Stage::ask`]
    pub session: u32,
    /// gets the sound, too, without the volume
    pub sink: Option<Sink>,
}

impl Player {
    /// Comes back at once; see [`Self::status`].
    pub fn open(stage: &Stage, source: Arc<dyn Source>, start: &Start, log: Log) -> std::io::Result<Self> {
        let control = Arc::new(Control {
            wishes: Mutex::new(Wishes {
                rate: start.rate,
                seek: Some(start.position).filter(|position| *position > 0.),
                volume: start.volume,
                is_over: false,
            }),
            changed: Condvar::new(),
            status: Mutex::new(Status {
                phase: Phase::Opening,
                position: start.position,
                duration: None,
                is_waiting: true,
                size: (0, 0),
            }),
            has_frame: AtomicBool::new(false),
            pictures: AtomicU32::new(0),
            has_ended: AtomicBool::new(false),
            is_closed: AtomicBool::new(false),
            failure: Mutex::default(),
        });
        source.at(start.position);
        let turn = stage.ask(&start.name, &start.receiver, start.session);
        let thread = std::thread::Builder::new().name("video player".into()).spawn({
            let (control, source, device) = (control.clone(), source.clone(), start.device.clone());
            let sink = start.sink.clone();
            move || {
                let sound = sink.and_then(|sink| Copy::new(sink, log.clone()).ok()).map(Arc::new);
                let result = play(&control, &source, &device, sound, turn, &log);
                source.end();
                let mut status = lock(&control.status);
                status.is_waiting = false;
                let is_wanted = !lock(&control.wishes).is_over;
                if let Err(e) = result.or_else(|e| if is_wanted { Err(e) } else { Ok(()) }) {
                    let text = lock(&control.failure).take().unwrap_or_else(|| e.to_string());
                    log(format!("PROBLEM: the video can't be played: {text}"));
                    status.phase = Phase::Failed(text);
                }
            }
        })?;
        Ok(Self { control, source, thread: Some(thread) })
    }

    fn wish(&self, change: impl FnOnce(&mut Wishes)) {
        change(&mut lock(&self.control.wishes));
        self.control.changed.notify_all();
    }

    /// 0: a pause.
    pub fn set_rate(&self, rate: f64) {
        self.wish(|wishes| wishes.rate = rate);
    }

    pub fn seek(&self, seconds: f64) {
        self.wish(|wishes| wishes.seek = Some(seconds));
        // (nobody may see the end of the old place at the new one)
        let mut status = lock(&self.control.status);
        status.position = seconds;
        if status.phase == Phase::Ended {
            status.phase = Phase::Ready;
        }
        drop(status);
        self.source.at(seconds);
    }

    /// 0 to 1.
    pub fn set_volume(&self, volume: f64) {
        self.wish(|wishes| wishes.volume = volume);
    }

    /// Somebody at the PC has ended it; else something else is in the window.
    pub fn is_closed(&self) -> bool {
        self.control.is_closed.load(Acquire)
    }

    pub fn status(&self) -> Status {
        lock(&self.control.status).clone()
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.source.end();
        self.wish(|wishes| wishes.is_over = true);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn buffer(data: &[u8]) -> Result<IBuffer> {
    let writer = DataWriter::new()?;
    writer.WriteBytes(data)?;
    writer.DetachBuffer()
}

fn failed(text: impl Into<String>) -> Error {
    let text: String = text.into();
    Error::new(E_FAIL, text)
}

/// Answers what the player asks for, in the place of the network: it has no other way to get anything. (Its
/// event DownloadRequested would come too late for the playlist it reads first.)
#[implement(IHttpFilter, IClosable)]
struct Answers {
    source: Arc<dyn Source>,
    sound: Option<Arc<Copy>>,
    requests: Arc<AtomicUsize>,
}

impl IClosable_Impl for Answers_Impl {
    fn Close(&self) -> Result<()> {
        Ok(())
    }
}

/// Counts a request as long as it lives.
struct Request(Arc<AtomicUsize>);

impl Drop for Request {
    fn drop(&mut self) {
        self.0.fetch_sub(1, AcqRel);
    }
}

/// The player doesn't find out by itself what a part is.
fn content_type(data: &[u8]) -> &'static str {
    match data {
        _ if data.starts_with(b"#EXTM3U") => PLAYLIST_TYPE,
        [b'I', b'D', b'3', ..] | [0xFF, 0xF0..=0xFF, ..] => "audio/aac",
        [0x47, ..] => "video/mp2t",
        [_, _, _, _, b'f' | b's' | b'm', b't' | b'o', b'y' | b'o', b'p' | b'f' | b'v', ..] => "video/mp4",
        _ => "application/octet-stream",
    }
}

fn respond(
    source: &Arc<dyn Source>,
    sound: Option<&Copy>,
    request: &HttpRequestMessage,
    is_possible: bool,
) -> Result<HttpResponseMessage> {
    let address = request.RequestUri()?.AbsoluteUri()?.to_string_lossy();
    let data = if is_possible { source.get(&address) } else { None };
    let Some(data) = data else { return HttpResponseMessage::Create(HttpStatusCode::NotFound) };
    if let Some((sound, list)) = sound.zip(source.sound_list(&address)) {
        sound.part(list, &data);
    }
    let content = HttpBufferContent::CreateFromBuffer(&buffer(&data)?)?;
    let kind = content_type(&data);
    content.Headers()?.TryAppendWithoutValidation(&HSTRING::from("Content-Type"), &HSTRING::from(kind))?;
    let response = HttpResponseMessage::Create(HttpStatusCode::Ok)?;
    response.SetContent(&content)?;
    response.SetRequestMessage(request)?;
    Ok(response)
}

impl IHttpFilter_Impl for Answers_Impl {
    fn SendRequestAsync(
        &self,
        request: Ref<HttpRequestMessage>,
    ) -> Result<IAsyncOperationWithProgress<HttpResponseMessage, HttpProgress>> {
        let request = request.ok()?.clone();
        let (source, sound) = (self.source.clone(), self.sound.clone());
        let is_possible = self.requests.fetch_add(1, AcqRel) < MAX_REQUESTS;
        let counted = Request(self.requests.clone());
        Ok(IAsyncOperationWithProgress::spawn(move || {
            let _counted = counted;
            respond(&source, sound.as_deref(), &request, is_possible)
        }))
    }
}

/// The same device for the player.
fn output(device: &str) -> Result<DeviceInformation> {
    let id = format!(r"\\?\SWD#MMDEVAPI#{device}#{{e6327cad-dcec-4949-ae8a-991e976a79d2}}");
    DeviceInformation::CreateFromIdAsync(&HSTRING::from(id))?.join()
}

/// Loads only this size from now on. The player would choose by itself, and begin with the smallest one.
fn load_only(media: &AdaptiveMediaSource, bandwidth: u32) -> Result<()> {
    let known = media.AvailableBitrates()?;
    if !known.into_iter().any(|known| known == bandwidth) {
        return Ok(());
    }
    let any: IReference<u32> = PropertyValue::CreateUInt32(bandwidth)?.cast()?;
    // (never a limit below the other one)
    media.SetDesiredMinBitrate(None::<&IReference<u32>>)?;
    media.SetDesiredMaxBitrate(&any)?;
    media.SetDesiredMinBitrate(&any)
}

fn open(
    control: &Arc<Control>,
    source: &Arc<dyn Source>,
    device: &str,
    sound: Option<Arc<Copy>>,
    log: &Log,
) -> Result<Running> {
    let (address, text) = source.first().map_err(failed)?;
    let stream = InMemoryRandomAccessStream::new()?;
    stream.WriteAsync(&buffer(&text)?)?.join()?;
    stream.Seek(0)?;
    let kind = HSTRING::from(PLAYLIST_TYPE);
    let requests = Arc::<AtomicUsize>::default();
    let answers: IHttpFilter = Answers { source: source.clone(), sound, requests: requests.clone() }.into();
    let client = HttpClient::Create(&answers)?;
    let input = stream.GetInputStreamAt(0)?;
    let uri = Uri::CreateUri(&HSTRING::from(address))?;
    let result =
        AdaptiveMediaSource::CreateFromStreamWithDownloaderAsync(&input, &uri, &kind, &client)?.join()?;
    let status = result.Status()?;
    if status != AdaptiveMediaSourceCreationStatus::Success {
        let why = result.ExtendedError().map_or_else(|e| e.to_string(), |code| format!("{:#x}", code.0));
        return Err(failed(format!("Windows doesn't take the playlist (status {}, {why})", status.0)));
    }
    let media = result.MediaSource()?;
    if let Some(bandwidth) = source.bandwidth()
        && let Err(e) = media.SetInitialBitrate(bandwidth).and_then(|()| load_only(&media, bandwidth))
    {
        log(format!("PROBLEM: the player doesn't take the size to begin with: {e}"));
    }
    let player = MediaPlayer::new()?;
    // (not the player of the PC: the media keys belong to somebody else)
    player.CommandManager()?.SetIsEnabled(false)?;
    player.SetAutoPlay(false)?;
    if !device.is_empty()
        && let Err(e) = output(device).and_then(|device| player.SetAudioDevice(&device))
    {
        // (it was unplugged, for example)
        log(format!("the chosen speakers can't be used, the sound goes to the default ones: {e}"));
    }
    player.SetIsVideoFrameServerEnabled(true)?;
    player.VideoFrameAvailable(&TypedEventHandler::new({
        let control = Arc::downgrade(control);
        move |_, _| {
            if let Some(control) = control.upgrade() {
                control.pictures.fetch_add(1, Relaxed);
                control.has_frame.store(true, Release);
                control.changed.notify_all();
            }
            Ok(())
        }
    }))?;
    player.MediaEnded(&TypedEventHandler::new({
        let control = Arc::downgrade(control);
        move |_, _| {
            if let Some(control) = control.upgrade() {
                control.has_ended.store(true, Release);
                control.changed.notify_all();
            }
            Ok(())
        }
    }))?;
    player.MediaFailed(&TypedEventHandler::new({
        let control = Arc::downgrade(control);
        move |_, failure: Ref<MediaPlayerFailedEventArgs>| {
            let failure = failure.ok()?;
            let kind = match failure.Error()? {
                MediaPlayerError::NetworkError => "network",
                MediaPlayerError::DecodingError => "decoding",
                MediaPlayerError::SourceNotSupported => "not supported",
                MediaPlayerError::Aborted => "aborted",
                _ => "unknown",
            };
            if let Some(control) = control.upgrade() {
                control.fail(format!("{kind}, {:#010x}", failure.ExtendedErrorCode()?.0));
            }
            Ok(())
        }
    }))?;
    player.SetSource(&MediaSource::CreateFromAdaptiveMediaSource(&media)?)?;
    Ok(Running(player, media, requests))
}

/// The player ends with this. And how many of its requests have no answer yet.
struct Running(MediaPlayer, AdaptiveMediaSource, Arc<AtomicUsize>);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.Pause();
        let _ = self.0.SetSource(None::<&IMediaPlaybackSource>);
        let _ = self.0.Close();
        let _ = self.1.Close();
    }
}

struct Picture {
    size: (u32, u32),
    surface: IDirect3DSurface,
}

fn canvas(stage: &mut Taken, size: (u32, u32)) -> Result<Picture> {
    let texture = stage.renderer.canvas(size)?;
    // SAFETY: a valid texture of our device
    let surface = unsafe { CreateDirect3D11SurfaceFromDXGISurface(&texture.cast::<IDXGISurface>()?)? };
    Ok(Picture { size, surface: surface.cast()? })
}

/// How much later the times in the stream are than those of the player, in microseconds.
fn distance(media: &AdaptiveMediaSource) -> Option<i64> {
    let times = media.GetCorrelatedTimes().ok()?;
    let position = times.Position().ok()?.Value().ok()?.duration;
    let time = times.PresentationTimeStamp().ok()?.Value().ok()?.duration;
    Some((time - position) / 10)
}

fn play(
    control: &Arc<Control>,
    source: &Arc<dyn Source>,
    device: &str,
    sound: Option<Arc<Copy>>,
    turn: Turn,
    log: &Log,
) -> Result<()> {
    let _libraries = Libraries::start()?;
    let begin = Instant::now();
    let mut stage = turn.take()?;
    let mut running = open(control, source, device, sound.clone(), log)?;
    let (mut player, mut media) = (running.0.clone(), running.1.clone());
    let mut session = player.PlaybackSession()?;
    // since when it has everything it has asked for, but doesn't go on; and how often it was begun again for that
    let (mut stuck, mut restarts, mut played_before) = (None::<Instant>, 0, 0.);
    let mut bandwidth = source.bandwidth();
    let (mut rate, mut volume) = (0., -1.);
    let mut picture: Option<Picture> = None;
    let (mut frames, mut copies, mut longest_copy) = (0u32, Duration::ZERO, Duration::ZERO);
    let mut next_status = Instant::now();
    let mut waited = 0;
    // seconds of the video that were played, and where it was last
    let (mut played, mut last) = (0., None);
    let mut was_waiting = false;
    let mut is_held = false;
    let mut to_stream = None;
    let end = loop {
        let seek = {
            let wishes = lock(&control.wishes);
            let is_idle = |wishes: &mut Wishes| {
                !wishes.is_over
                    && (is_held || wishes.seek.is_none() && wishes.rate == rate)
                    && wishes.volume * stage.window.gain() == volume
                    && !control.has_frame.load(Acquire)
            };
            let result = control.changed.wait_timeout_while(wishes, PAUSE, is_idle);
            let mut wishes = result.unwrap_or_else(PoisonError::into_inner).0;
            if wishes.is_over {
                break "stopped";
            }
            // (the window has a volume of its own)
            let wanted = wishes.volume * stage.window.gain();
            if volume != wanted {
                volume = wanted;
                player.SetVolume(volume.clamp(0., 1.))?;
            }
            // A jump before there is anything would be lost, and one while it opens now and then stops the player of
            // Windows for good. So it doesn't play before it's at its place.
            let is_open = session.PlaybackState()? != MediaPlaybackState::Opening;
            let can_jump = is_open && (picture.is_some() || session.NaturalDuration()?.duration > 0);
            is_held = wishes.seek.is_some() && picture.is_none();
            if rate != wishes.rate && !is_held {
                let new = wishes.rate;
                if new > 0. {
                    session.SetPlaybackRate(new.clamp(0.25, 4.))?;
                    if rate == 0. {
                        player.Play()?;
                    }
                } else {
                    player.Pause()?;
                }
                rate = new;
            }
            wishes.seek.take_if(|_| can_jump)
        };
        if !stage.is_mine() {
            break "something else is shown";
        }
        if stage.window.is_closed() {
            control.is_closed.store(stage.window.is_ended(), Release);
            break "the window was closed";
        }
        if let Some(seconds) = seek {
            control.has_ended.store(false, Release);
            let place = Duration::try_from_secs_f64(seconds).unwrap_or_default();
            session.SetPosition(place.try_into().map_err(|_| failed("a jump too far"))?)?;
            // (it stands still at the end)
            if rate > 0. {
                player.Play()?;
            }
        }
        if let Some(text) = lock(&control.failure).clone() {
            return Err(failed(text));
        }
        if control.has_frame.swap(false, AcqRel) {
            let size = (session.NaturalVideoWidth()?, session.NaturalVideoHeight()?);
            let is_possible = |side| (1..=MAX_SIDE).contains(&side);
            if is_possible(size.0) && is_possible(size.1) {
                if picture.as_ref().is_none_or(|picture| picture.size != size) {
                    let new = canvas(&mut stage, size)?;
                    if frames == 0 {
                        log(format!("the video begins after {} ms", begin.elapsed().as_millis()));
                        stage.window.set_picture_size(size);
                    }
                    log(format!("the video has {} x {} pixels", size.0, size.1));
                    picture = Some(new);
                }
                if let Some(picture) = &picture {
                    let start = Instant::now();
                    player.CopyFrameToVideoSurface(&picture.surface)?;
                    stage.window.set_moving();
                    stage.draw()?;
                    stage.give(now_ns());
                    let time = start.elapsed();
                    frames += 1;
                    copies += time;
                    longest_copy = longest_copy.max(time);
                }
            }
        } else if stage.window.take_dirty() {
            stage.draw()?;
        }
        stage.look_after();
        if let Some(sound) = &sound {
            // (often: it's the clock for somebody else)
            let is_playing = rate > 0. && session.PlaybackState()? == MediaPlaybackState::Playing;
            let time = session.Position()?.duration / 10;
            let at = Instant::now();
            let clock = to_stream.filter(|_| is_playing).map(|more| Clock { time: time + more, at, rate });
            sound.set_clock(clock);
        }
        let wanted = source.bandwidth();
        if let Some(new) = wanted.filter(|_| wanted != bandwidth) {
            bandwidth = wanted;
            load_only(&media, new)?;
        }
        if Instant::now() < next_status && !control.has_ended.load(Acquire) {
            continue;
        }
        next_status = Instant::now() + STATUS_INTERVAL;
        to_stream = distance(&media).or(to_stream);
        let state = session.PlaybackState()?;
        let is_ready = picture.is_some() || state == MediaPlaybackState::Playing;
        if !is_ready && begin.elapsed() > OPEN_TIME {
            return Err(failed("there is no picture"));
        }
        let duration = session.NaturalDuration()?.duration as f64 / TICKS;
        let is_live = media.IsLive()?;
        let is_waiting =
            rate > 0. && matches!(state, MediaPlaybackState::Opening | MediaPlaybackState::Buffering);
        waited += u32::from(is_waiting && !was_waiting && is_ready);
        was_waiting = is_waiting;
        // (a jump that isn't done yet is where it is already)
        let mut ahead = lock(&control.wishes).seek;
        let position = session.Position()?.duration as f64 / TICKS;
        let is_stuck = (rate > 0. || is_held)
            && state != MediaPlaybackState::Playing
            && running.2.load(Acquire) == 0
            && !is_live
            && !control.has_ended.load(Acquire);
        stuck = stuck.filter(|_| is_stuck).or_else(|| is_stuck.then(Instant::now));
        if stuck.is_some_and(|since| since.elapsed() > STUCK_TIME) {
            if played - played_before > 30. {
                restarts = 0;
            }
            if restarts >= MAX_RESTARTS {
                return Err(failed("the player doesn't go on"));
            }
            (restarts, played_before, stuck) = (restarts + 1, played, None);
            // (one which hasn't begun may not know its place yet)
            let place = if picture.is_some() { position } else { lock(&control.status).position };
            let place = *lock(&control.wishes).seek.get_or_insert(place);
            ahead = Some(place);
            log(format!(
                "the player of Windows doesn't go on: once more, from {place:.0} s (state {})",
                state.0
            ));
            running = open(control, source, device, sound.clone(), log)?;
            (player, media) = (running.0.clone(), running.1.clone());
            session = player.PlaybackSession()?;
            (rate, volume, picture, last, to_stream) = (0., -1., None, None, None);
            bandwidth = source.bandwidth();
            control.has_frame.store(false, Release);
        }
        source.at(ahead.unwrap_or(position));
        if picture.is_some() {
            let step = position - last.replace(position).unwrap_or(position);
            played += if (0. ..2.).contains(&step) { step } else { 0. };
            source.seen(control.pictures.load(Relaxed).saturating_sub(frames), waited);
        }
        let mut status = lock(&control.status);
        status.position = ahead.unwrap_or(position);
        status.duration = Some(duration).filter(|duration| *duration > 0. && !is_live);
        status.is_waiting = is_waiting;
        status.size = picture.as_ref().map_or((0, 0), |picture| picture.size);
        if ahead.is_none() {
            status.phase = match () {
                () if control.has_ended.load(Acquire) => Phase::Ended,
                () if is_ready => Phase::Ready,
                () => Phase::Opening,
            };
        }
    };
    let mean = copies.as_secs_f64() * 1000. / f64::from(frames.max(1));
    log(format!(
        "video: {end}. {played:.1} seconds of it were played: {} pictures came ({:.1} per second), {frames} shown, {mean:.1} ms each on average, {} ms at most; it had to wait for more {waited} times",
        control.pictures.load(Relaxed),
        f64::from(control.pictures.load(Relaxed)) / f64::max(played, 0.1),
        longest_copy.as_millis()
    ));
    lock(&control.status).phase = Phase::Closed;
    Ok(())
}
