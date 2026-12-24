//! Windows audio output (WASAPI): one render thread per stream, woken by the device whenever it
//! wants audio. It follows the default device, falls back to it when the chosen device is missing,
//! picks up changed settings while playing, and consumes the stream in real time while there is no
//! device at all.
//!
//! All unsafe code of the audio output is in this file.

use super::format::{PcmFormat, SampleType, default_channel_mask};
use super::pipe::AudioPipe;
use super::renderer::{DeviceBuffer, Renderer};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, PROPERTYKEY, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
    STGM_READ,
};
use windows::Win32::System::Threading::*;
use windows::core::{GUID, HRESULT, HSTRING, Interface, PWSTR, implement, w};

const HNS_PER_SECOND: i64 = 10_000_000;
const REOPEN_RETRY: Duration = Duration::from_secs(1);
const SETTINGS_CHECK: Duration = Duration::from_millis(250);
const INITIAL_FILL: Duration = Duration::from_millis(100);
/// on a discard, a longer device queue is dropped at once
const DEVICE_RESET_MS: usize = 25;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputSettings {
    /// "default" (follows the Windows default device), an id of [`list_devices`] or a device name
    pub device: String,
    /// WASAPI exclusive mode, bit-perfect at 100 % volume. Falls back to shared mode.
    pub exclusive: bool,
    /// device buffer (3 .. 500): lower = less latency, higher = more robust
    pub buffer_ms: u32,
}

impl Default for OutputSettings {
    fn default() -> Self {
        Self { device: "default".into(), exclusive: false, buffer_ms: 20 }
    }
}

impl OutputSettings {
    fn checked(mut self) -> Self {
        self.buffer_ms = self.buffer_ms.clamp(3, 500);
        self
    }

    fn follows_default(&self) -> bool {
        self.device.is_empty() || self.device.eq_ignore_ascii_case("default")
    }
}

/// The devices which have refused the exclusive mode.
///
/// Windows hands a device over to an exclusive stream before its driver has a say: the streams of
/// all other apps on the device are stopped, also when the driver refuses then (e.g. a virtual
/// device which reports the format as supported). Some apps don't get back from that: with an audio
/// enhancer on the device the whole PC stays silent. So a refused attempt is never repeated: the
/// device plays in shared mode.
#[derive(Default)]
pub struct RefusedDevices {
    ids: Mutex<BTreeSet<String>>,
    #[allow(clippy::type_complexity)]
    on_added: Option<Box<dyn Fn(&str, &str) + Send + Sync>>,
}

impl RefusedDevices {
    /// `on_added` is called once for each new device (id and name), on an audio thread.
    pub fn new(
        ids: impl IntoIterator<Item = String>,
        on_added: impl Fn(&str, &str) + Send + Sync + 'static,
    ) -> Self {
        Self { ids: Mutex::new(ids.into_iter().collect()), on_added: Some(Box::new(on_added)) }
    }

    pub fn replace(&self, ids: impl IntoIterator<Item = String>) {
        *self.ids.lock().unwrap_or_else(PoisonError::into_inner) = ids.into_iter().collect();
    }

    pub fn contains(&self, id: &str) -> bool {
        self.ids.lock().unwrap_or_else(PoisonError::into_inner).contains(id)
    }

    pub fn add(&self, id: &str, name: &str) {
        let new =
            !id.is_empty() && self.ids.lock().unwrap_or_else(PoisonError::into_inner).insert(id.to_owned());
        if let Some(on_added) = self.on_added.as_ref().filter(|_| new) {
            on_added(id, name);
        }
    }
}

/// What a playback needs besides its pipe. The settings are asked for a few times per second, and
/// a change moves the playback over without ending the stream.
#[derive(Clone)]
pub struct OutputContext {
    pub settings: Arc<dyn Fn() -> OutputSettings + Send + Sync>,
    pub refused: Arc<RefusedDevices>,
}

/// Plays the pipe until it is closed and empty, on a thread of its own.
pub fn play(pipe: Arc<AudioPipe>, context: OutputContext) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("audio output".into()).spawn(move || {
        let Some(_com) = Com::init() else {
            log::error!("Audio: COM initialization failed");
            return;
        };
        match Player::new(pipe, context) {
            Ok(mut player) => player.run(),
            Err(e) => log::error!("Audio: can't start the playback: {e}"),
        }
    })
}

/// Active output devices: id -> display name.
pub fn list_devices() -> BTreeMap<String, String> {
    fn list() -> windows::core::Result<BTreeMap<String, String>> {
        let devices = active_devices(&create_enumerator()?)?;
        let entry = |device: &IMMDevice| {
            let id = device_id(device)?;
            let name = friendly_name(device).unwrap_or_else(|| id.clone());
            Some((id, name))
        };
        Ok(devices.iter().filter_map(entry).collect())
    }
    // a thread of its own: the caller's COM apartment stays untouched
    let worker = std::thread::spawn(|| {
        let _com = Com::init()?;
        list().inspect_err(|e| log::warn!("Audio: can't list the output devices ({e})")).ok()
    });
    worker.join().ok().flatten().unwrap_or_default()
}

// --- small helpers ---

struct Com;

impl Com {
    fn init() -> Option<Self> {
        // SAFETY: balanced by the drop on the same thread (the value isn't sent anywhere)
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok().then_some(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        // SAFETY: only exists after a successful initialization
        unsafe { CoUninitialize() }
    }
}

/// An auto-reset event.
struct Event(HANDLE);

// SAFETY: event handles may be used from any thread
unsafe impl Send for Event {}
// SAFETY: as above
unsafe impl Sync for Event {}

impl Event {
    fn new() -> windows::core::Result<Self> {
        // SAFETY: no pointers are passed
        unsafe { CreateEventW(None, false, false, None) }.map(Self)
    }

    fn set(&self) {
        // SAFETY: the handle is valid as long as self
        let _ = unsafe { SetEvent(self.0) };
    }

    fn reset(&self) {
        // SAFETY: as above
        let _ = unsafe { ResetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: owned by self
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Realtime scheduling of the calling thread (MMCSS).
struct ProAudioPriority(HANDLE);

impl ProAudioPriority {
    fn new() -> Option<Self> {
        let mut task = 0;
        // SAFETY: the task index is a local variable; reverted by the drop on the same thread
        unsafe {
            match AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut task) {
                Ok(handle) => {
                    let _ = AvSetMmThreadPriority(handle, AVRT_PRIORITY_HIGH);
                    Some(Self(handle))
                }
                Err(e) => {
                    log::debug!(
                        "Audio: MMCSS registration failed ({e}), raising the thread priority instead"
                    );
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
                    None
                }
            }
        }
    }
}

impl Drop for ProAudioPriority {
    fn drop(&mut self) {
        // SAFETY: the handle of the registration above
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

fn take_string(p: PWSTR) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: a null terminated string allocated by COM for the caller, freed once
    unsafe {
        let s = p.to_hstring().to_string_lossy();
        CoTaskMemFree(Some(p.0.cast()));
        Some(s)
    }
}

fn create_enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    // SAFETY: COM is initialized on the threads which call this
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn active_devices(enumerator: &IMMDeviceEnumerator) -> windows::core::Result<Vec<IMMDevice>> {
    // SAFETY: plain COM calls on valid interfaces
    unsafe {
        let devices = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        Ok((0..devices.GetCount()?).filter_map(|i| devices.Item(i).ok()).collect())
    }
}

fn default_device(enumerator: &IMMDeviceEnumerator) -> Option<IMMDevice> {
    // SAFETY: plain COM call
    unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia) }.ok()
}

fn device_id(device: &IMMDevice) -> Option<String> {
    // SAFETY: plain COM call; the string is ours
    take_string(unsafe { device.GetId() }.ok()?)
}

fn friendly_name(device: &IMMDevice) -> Option<String> {
    // SAFETY: plain COM calls; the PROPVARIANT frees itself
    let value =
        unsafe { device.OpenPropertyStore(STGM_READ).ok()?.GetValue(&PKEY_Device_FriendlyName).ok()? };
    Some(value.to_string()).filter(|name| !name.is_empty())
}

fn is_active(device: &IMMDevice) -> bool {
    // SAFETY: plain COM call
    unsafe { device.GetState() }.is_ok_and(|state| state == DEVICE_STATE_ACTIVE)
}

fn activate(device: &IMMDevice) -> windows::core::Result<IAudioClient> {
    // SAFETY: plain COM call
    unsafe { device.Activate(CLSCTX_ALL, None) }
}

// --- device changes ---

#[derive(Default)]
struct DeviceChanges {
    changed: AtomicBool,
}

/// Reported on a system thread: only a flag and a wake-up here, the render thread does the work.
#[implement(IMMNotificationClient)]
struct DeviceNotifications {
    changes: Arc<DeviceChanges>,
    wake: Arc<Event>,
}

impl DeviceNotifications {
    fn changed(&self) -> windows::core::Result<()> {
        self.changes.changed.store(true, Release);
        self.wake.set();
        Ok(())
    }
}

impl IMMNotificationClient_Impl for DeviceNotifications_Impl {
    fn OnDeviceStateChanged(&self, _: &windows::core::PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        self.changed()
    }
    fn OnDeviceAdded(&self, _: &windows::core::PCWSTR) -> windows::core::Result<()> {
        self.changed()
    }
    fn OnDeviceRemoved(&self, _: &windows::core::PCWSTR) -> windows::core::Result<()> {
        self.changed()
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        _: &windows::core::PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender && role == eMultimedia { self.changed() } else { Ok(()) }
    }
    fn OnPropertyValueChanged(
        &self,
        _: &windows::core::PCWSTR,
        _: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

/// The registration, undone on drop.
struct Watcher {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // SAFETY: registered with this enumerator
        let _ = unsafe { self.enumerator.UnregisterEndpointNotificationCallback(&self.client) };
    }
}

// --- formats ---

fn wave_format(f: &PcmFormat, extensible: bool) -> WAVEFORMATEXTENSIBLE {
    let bits = f.sample.bytes() as u16 * 8;
    let block = f.frame_bytes() as u16;
    let mut w = WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: if f.is_integer() { WAVE_FORMAT_PCM as u16 } else { WAVE_FORMAT_IEEE_FLOAT as u16 },
            nChannels: f.channels,
            nSamplesPerSec: f.sample_rate,
            nAvgBytesPerSec: f.sample_rate * u32::from(block),
            nBlockAlign: block,
            wBitsPerSample: bits,
            cbSize: 0,
        },
        ..Default::default()
    };
    if extensible {
        w.Format.wFormatTag = WAVE_FORMAT_EXTENSIBLE as u16;
        w.Format.cbSize = (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16;
        w.Samples.wValidBitsPerSample = if f.is_integer() { f.bits() } else { 32 };
        w.dwChannelMask = f.mask();
        w.SubFormat = if f.is_integer() { KSDATAFORMAT_SUBTYPE_PCM } else { KSDATAFORMAT_SUBTYPE_IEEE_FLOAT };
    }
    w
}

/// The format of a device; None if it isn't one we can write.
fn parse_wave_format(w: &WAVEFORMATEXTENSIBLE) -> Option<PcmFormat> {
    // (the structures are packed: copies, no references)
    let f = w.Format;
    let (mut float, mut valid_bits, mut mask) =
        (u32::from(f.wFormatTag) == WAVE_FORMAT_IEEE_FLOAT, f.wBitsPerSample, 0);
    if u32::from(f.wFormatTag) == WAVE_FORMAT_EXTENSIBLE {
        let sub_format: GUID = w.SubFormat;
        float = sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        if !float && sub_format != KSDATAFORMAT_SUBTYPE_PCM {
            return None;
        }
        // SAFETY: every member of the union is a u16
        valid_bits = unsafe { w.Samples.wValidBitsPerSample };
        mask = w.dwChannelMask;
    } else if !float && u32::from(f.wFormatTag) != WAVE_FORMAT_PCM {
        return None;
    }
    let sample = match (float, f.wBitsPerSample) {
        (true, 32) => SampleType::Float32,
        (false, 16) => SampleType::Int16,
        (false, 24) => SampleType::Int24,
        (false, 32) => SampleType::Int32,
        _ => return None,
    };
    let format = PcmFormat {
        sample_rate: f.nSamplesPerSec,
        channels: f.nChannels,
        sample,
        valid_bits: if (8..=f.wBitsPerSample).contains(&valid_bits) { valid_bits } else { f.wBitsPerSample },
        // no mask or an incomplete one: the default layout
        channel_mask: if mask.count_ones() < f.nChannels.into() { 0 } else { mask },
    };
    let valid = (1..=32).contains(&format.channels)
        && (1000..=768_000).contains(&format.sample_rate)
        && usize::from(f.nBlockAlign) == format.frame_bytes();
    valid.then_some(format)
}

/// Exclusive mode formats to try: first the ones which hold the stream's samples unchanged.
fn exclusive_candidates(stream: &PcmFormat) -> Vec<PcmFormat> {
    const INT16: (SampleType, u16) = (SampleType::Int16, 16);
    const INT24: (SampleType, u16) = (SampleType::Int24, 24);
    const INT24_IN_32: (SampleType, u16) = (SampleType::Int32, 24);
    const INT32: (SampleType, u16) = (SampleType::Int32, 32);

    let kinds = match (stream.is_integer(), stream.bits()) {
        (true, ..=16) => [INT16, INT24_IN_32, INT24, INT32],
        (true, 25..) => [INT32, INT24_IN_32, INT24, INT16],
        _ => [INT24_IN_32, INT24, INT32, INT16],
    };
    // mono: most devices only take stereo in exclusive mode
    let channels = if stream.channels == 1 { vec![2, 1] } else { vec![stream.channels] };
    channels
        .into_iter()
        .flat_map(|channels| {
            kinds.map(|(sample, valid_bits)| PcmFormat {
                sample_rate: stream.sample_rate,
                channels,
                sample,
                valid_bits,
                channel_mask: if channels == stream.channels {
                    stream.mask()
                } else {
                    default_channel_mask(channels)
                },
            })
        })
        .collect()
}

// --- the player ---

/// Why no exclusive stream was opened.
struct NotExclusive {
    reason: HRESULT,
    /// the device was asked for a stream (not only for its formats) and didn't give one
    refused: bool,
}

/// An open device.
struct Device {
    client: IAudioClient,
    render: IAudioRenderClient,
    id: String,
    name: String,
    device: IMMDevice,
    renderer: Renderer,
    started: bool,
    timeout_ms: u32,
}

impl Drop for Device {
    fn drop(&mut self) {
        // SAFETY: plain COM call
        let _ = unsafe { self.client.Stop() };
    }
}

struct Player {
    /// (first: dropped before the event it signals)
    device: Option<Device>,
    pipe: Arc<AudioPipe>,
    context: OutputContext,
    settings: OutputSettings,
    /// WASAPI wants data
    audio_event: Event,
    /// device changes
    wake_event: Arc<Event>,
    changes: Arc<DeviceChanges>,
    watcher: Option<Watcher>,
    configured_id: Option<String>,
    next_open: Instant,
    next_settings_check: Instant,
    no_device_logged: bool,
    timeouts: u32,
    discards_seen: u64,
    discards: u64,
    interruptions: u64,
    /// no device: when the input was consumed last, and the fraction of a frame left over
    silent_since: Option<(Instant, f64)>,
}

impl Player {
    fn new(pipe: Arc<AudioPipe>, context: OutputContext) -> windows::core::Result<Self> {
        let now = Instant::now();
        Ok(Self {
            settings: (context.settings)().checked(),
            audio_event: Event::new()?,
            wake_event: Arc::new(Event::new()?),
            changes: Arc::default(),
            watcher: None,
            configured_id: None,
            device: None,
            next_open: now,
            next_settings_check: now + SETTINGS_CHECK,
            no_device_logged: false,
            timeouts: 0,
            discards_seen: pipe.discards(),
            discards: 0,
            interruptions: 0,
            silent_since: None,
            pipe,
            context,
        })
    }

    fn run(&mut self) {
        log::info!("Audio: stream {}", self.pipe.format());
        let _priority = ProAudioPriority::new();
        self.wait_for_initial_fill();
        self.open();

        while !self.is_finished() {
            self.step();
            self.handle_device_changes();
            self.handle_changed_settings();
        }
        self.close();
        log::info!(
            "Audio: playback finished ({} interruptions, {} discards)",
            self.interruptions,
            self.discards
        );
    }

    fn is_finished(&self) -> bool {
        match &self.device {
            Some(device) => device.renderer.is_finished(),
            None => self.pipe.is_finished(),
        }
    }

    fn step(&mut self) {
        let Some(device) = &self.device else {
            // SAFETY: a valid event handle
            unsafe { WaitForSingleObject(self.wake_event.0, 10) };
            self.consume_silently();
            if Instant::now() >= self.next_open {
                self.open();
            }
            return;
        };
        let handles = [self.audio_event.0, self.wake_event.0];
        // SAFETY: valid event handles
        let wait = unsafe { WaitForMultipleObjects(&handles, false, device.timeout_ms) };

        if wait == WAIT_OBJECT_0 {
            self.timeouts = 0;
            if !self.render() {
                // device lost, invalidated, or the audio service restarted
                self.close();
                self.open();
            }
        } else if wait == WAIT_TIMEOUT {
            self.timeouts += 1;
            if self.timeouts <= 3 {
                log::warn!("Audio: '{}' stopped asking for audio, reopening it", device.name);
            }
            self.close();
            // (at the end of the stream there is nothing left to play anyway)
            if !self.pipe.is_finished() {
                self.open();
            }
        } else if wait.0 != WAIT_OBJECT_0.0 + 1 {
            log::error!("Audio: waiting for the device failed");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_for_initial_fill(&self) {
        let start = Instant::now();
        while !self.pipe.is_finished()
            && self.pipe.queued_frames() < self.pipe.wanted_frames()
            && start.elapsed() < INITIAL_FILL
        {
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    // --- choosing a device ---

    fn enumerator(&mut self) -> Option<IMMDeviceEnumerator> {
        if let Some(watcher) = &self.watcher {
            return Some(watcher.enumerator.clone());
        }
        let enumerator = create_enumerator()
            .inspect_err(|e| {
                if !self.no_device_logged {
                    log::error!("Audio: no access to the audio devices ({e})");
                }
            })
            .ok()?;
        let client: IMMNotificationClient =
            DeviceNotifications { changes: self.changes.clone(), wake: self.wake_event.clone() }.into();
        // SAFETY: the client is unregistered by the watcher's drop
        match unsafe { enumerator.RegisterEndpointNotificationCallback(&client) } {
            Ok(()) => self.watcher = Some(Watcher { enumerator: enumerator.clone(), client }),
            Err(e) => log::warn!("Audio: no device change notifications ({e})"),
        }
        Some(enumerator)
    }

    fn configured_device(&mut self, enumerator: &IMMDeviceEnumerator) -> Option<IMMDevice> {
        let by_id = |id: &str| {
            // SAFETY: the string outlives the call
            unsafe { enumerator.GetDevice(&HSTRING::from(id)) }.ok()
        };
        if let Some(id) = &self.configured_id {
            return by_id(id).filter(is_active);
        }
        if let Some(device) = by_id(&self.settings.device) {
            self.configured_id = Some(self.settings.device.clone());
            return Some(device).filter(is_active);
        }
        // a device name; names saved by old versions may be cut off
        let wanted = self.settings.device.to_lowercase();
        let named: Vec<(String, IMMDevice)> = active_devices(enumerator)
            .ok()?
            .into_iter()
            .filter_map(|device| Some((friendly_name(&device)?.to_lowercase(), device)))
            .collect();
        let found = named
            .iter()
            .find(|(name, _)| *name == wanted)
            .or_else(|| named.iter().find(|(name, _)| name.starts_with(&wanted)))?;
        self.configured_id = device_id(&found.1);
        Some(found.1.clone())
    }

    /// The chosen device, or the default device as long as that one isn't there.
    fn resolve(&mut self) -> Option<IMMDevice> {
        let enumerator = self.enumerator()?;
        let configured =
            if self.settings.follows_default() { None } else { self.configured_device(&enumerator) };
        configured.or_else(|| default_device(&enumerator))
    }

    // --- opening ---

    fn open(&mut self) {
        self.next_open = Instant::now() + REOPEN_RETRY;
        if let Some(device) = self.resolve() {
            if self.open_on(&device) {
                return;
            }
            // the default device as the last resort
            let fallback = self.watcher.as_ref().and_then(|w| default_device(&w.enumerator));
            if let Some(fallback) = fallback
                && device_id(&fallback) != device_id(&device)
                && self.open_on(&fallback)
            {
                return;
            }
        }
        if !self.no_device_logged {
            self.no_device_logged = true;
            log::warn!("Audio: no usable output device, the stream continues silently until there is one");
        }
    }

    fn open_on(&mut self, device: &IMMDevice) -> bool {
        self.close();
        let id = device_id(device).unwrap_or_default();
        let name = friendly_name(device).unwrap_or_else(|| id.clone());

        let opened = match self.open_client(device, &id, &name) {
            Ok(opened) => opened,
            Err(e) => {
                log::warn!("Audio: can't open '{name}' ({e})");
                return false;
            }
        };
        let (client, render, buffer) = opened;
        let renderer = Renderer::new(self.pipe.clone(), buffer);
        let ms = |frames: usize| buffer.format.frames_to_ns(frames as f64) / 1e6;
        let description = format!(
            "{} mode, {}, buffer {:.1} ms, period {:.1} ms, device latency {:.1} ms{}{}",
            if buffer.exclusive { "exclusive" } else { "shared" },
            buffer.format,
            ms(buffer.buffer_frames),
            ms(buffer.period_frames),
            buffer.stream_latency_ns as f64 / 1e6,
            if renderer.is_resampling() { ", resampling" } else { "" },
            if renderer.can_pass_through() { ", bit-perfect at 100% volume" } else { "" },
        );
        self.device = Some(Device {
            client,
            render,
            id,
            name: name.clone(),
            device: device.clone(),
            renderer,
            started: false,
            // no event for this long: the device is stuck
            timeout_ms: (8. * ms(buffer.buffer_frames)).max(200.) as u32,
        });
        self.silent_since = None;

        // the first buffer before the start (the wanted fill may have grown with the period)
        self.wait_for_initial_fill();
        if !self.render() {
            self.close();
            return false;
        }
        if let Some(device) = &mut self.device {
            // SAFETY: plain COM call
            if let Err(e) = unsafe { device.client.Start() } {
                log::error!("Audio: can't start '{name}' ({e})");
                self.close();
                return false;
            }
            device.started = true;
        }
        self.no_device_logged = false;
        log::info!("Audio: playing on '{name}', {description}");
        true
    }

    fn open_client(
        &self,
        device: &IMMDevice,
        id: &str,
        name: &str,
    ) -> windows::core::Result<(IAudioClient, IAudioRenderClient, DeviceBuffer)> {
        // (a device which has refused isn't asked again: each attempt stops the other apps' streams)
        if self.settings.exclusive && !self.context.refused.contains(id) {
            match self.open_exclusive(device) {
                Ok(opened) => return Ok(opened),
                Err(NotExclusive { reason, refused }) => {
                    log::info!(
                        "Audio: exclusive mode isn't possible on '{name}' for {} ({reason}), using shared mode",
                        self.pipe.format()
                    );
                    if refused {
                        log::warn!(
                            "Audio: '{name}' has refused the exclusive mode after Windows had handed it over \
                             (which stops the sound of the other apps on it): shared mode on this device from now on"
                        );
                        self.context.refused.add(id, name);
                    }
                }
            }
        }
        self.open_shared(device)
    }

    fn open_exclusive(
        &self,
        device: &IMMDevice,
    ) -> Result<(IAudioClient, IAudioRenderClient, DeviceBuffer), NotExclusive> {
        let mut result = NotExclusive { reason: AUDCLNT_E_UNSUPPORTED_FORMAT, refused: false };
        let not_available =
            |code| code == AUDCLNT_E_DEVICE_IN_USE || code == AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED;

        for format in exclusive_candidates(self.pipe.format()) {
            for extensible in [true, false] {
                // some older drivers only know the plain WAVEFORMATEX (up to 2 channels)
                if !extensible && (format.channels > 2 || format.sample == SampleType::Int32) {
                    continue;
                }
                let wave = wave_format(&format, extensible);
                let client = match activate(device) {
                    Ok(client) => client,
                    Err(e) => return Err(NotExclusive { reason: e.code(), ..result }),
                };
                // SAFETY: the format is a complete WAVEFORMATEXTENSIBLE
                let supported = unsafe {
                    client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &raw const wave.Format, None)
                };
                if not_available(supported) {
                    return Err(NotExclusive { reason: supported, ..result });
                }
                if supported.0 != 0 {
                    continue;
                }
                let opened = self
                    .initialize_exclusive(device, client, &wave, &format)
                    .and_then(|client| self.finish_open(client, format, true, 0));
                match opened {
                    Ok(opened) => return Ok(opened),
                    Err(e) => {
                        log::debug!("Audio: exclusive {format} failed ({e})");
                        result.reason = e.code();
                        if not_available(e.code()) {
                            // (in use by another exclusive stream, or not allowed in the device's
                            // properties: nothing was taken away from the other apps, and it may
                            // work later)
                            return Err(result);
                        }
                        result.refused = true;
                    }
                }
            }
        }
        Err(result)
    }

    fn initialize_exclusive(
        &self,
        device: &IMMDevice,
        client: IAudioClient,
        wave: &WAVEFORMATEXTENSIBLE,
        format: &PcmFormat,
    ) -> windows::core::Result<IAudioClient> {
        let initialize = |client: &IAudioClient, period: i64| {
            // SAFETY: the format is a complete WAVEFORMATEXTENSIBLE
            unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_EXCLUSIVE,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                    period,
                    period,
                    &raw const wave.Format,
                    None,
                )
            }
        };
        let mut shortest = 0;
        // SAFETY: writes to a local variable
        unsafe { client.GetDevicePeriod(None, Some(&mut shortest)) }?;
        // the buffer is played in two halves of a period each
        let period = shortest.max(i64::from(self.settings.buffer_ms) * HNS_PER_SECOND / 2000);

        match initialize(&client, period) {
            Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                // the next aligned period: from the buffer size the driver suggests
                // SAFETY: plain COM call
                let frames = unsafe { client.GetBufferSize() }?;
                if frames == 0 {
                    return Err(e);
                }
                let period = HNS_PER_SECOND as f64 * f64::from(frames) / f64::from(format.sample_rate);
                // an IAudioClient can't be initialized twice
                drop(client);
                let client = activate(device)?;
                initialize(&client, period.round() as i64)?;
                Ok(client)
            }
            result => result.map(|()| client),
        }
    }

    fn open_shared(
        &self,
        device: &IMMDevice,
    ) -> windows::core::Result<(IAudioClient, IAudioRenderClient, DeviceBuffer)> {
        let mut client = activate(device)?;
        let mix = MixFormat::of(&client)?;
        let format = mix.parse().ok_or(windows::core::Error::from(AUDCLNT_E_UNSUPPORTED_FORMAT))?;
        let mut default_period = 0;
        // SAFETY: writes to a local variable
        if unsafe { client.GetDevicePeriod(Some(&mut default_period), None) }.is_err() || default_period <= 0
        {
            default_period = HNS_PER_SECOND / 100;
        }
        // low-latency shared mode: an engine period below the default 10 ms
        if self.settings.buffer_ms < 20
            && let Some(period) = self.short_shared_period(&client, &mix, &format)
        {
            let opened = client.cast::<IAudioClient3>().and_then(|client3| {
                // SAFETY: the mix format belongs to this device and outlives the call
                unsafe {
                    client3.InitializeSharedAudioStream(
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        period,
                        mix.0,
                        None,
                    )
                }
            });
            match opened {
                Ok(()) => return self.finish_open(client, format, false, period),
                Err(e) => log::debug!("Audio: low-latency shared mode failed ({e})"),
            }
            // an IAudioClient can't be initialized twice
            client = activate(device)?;
        }
        // at least two engine periods: we refill once per period
        let duration = (i64::from(self.settings.buffer_ms) * 10_000).max(2 * default_period);
        // SAFETY: the mix format outlives the call
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                duration,
                0,
                mix.0,
                None,
            )
        }?;
        let period = i64::from(format.sample_rate) * default_period / HNS_PER_SECOND;
        self.finish_open(client, format, false, period as u32)
    }

    /// An engine period of half the wanted buffer, if the device has one below its default.
    fn short_shared_period(&self, client: &IAudioClient, mix: &MixFormat, format: &PcmFormat) -> Option<u32> {
        let client = client.cast::<IAudioClient3>().ok()?;
        let (mut default, mut step, mut min, mut max) = (0, 0, 0, 0);
        // SAFETY: writes to local variables; the mix format outlives the call
        unsafe { client.GetSharedModeEnginePeriod(mix.0, &mut default, &mut step, &mut min, &mut max) }
            .ok()?;
        if step == 0 {
            return None;
        }
        let wanted = (u64::from(format.sample_rate) * u64::from(self.settings.buffer_ms) / 2000) as u32;
        let wanted = wanted.next_multiple_of(step).clamp(min, max.max(min));
        (wanted < default).then_some(wanted)
    }

    fn finish_open(
        &self,
        client: IAudioClient,
        format: PcmFormat,
        exclusive: bool,
        period_frames: u32,
    ) -> windows::core::Result<(IAudioClient, IAudioRenderClient, DeviceBuffer)> {
        // the event is shared by all devices of the playback: forget a signal of the previous one
        self.audio_event.reset();
        // SAFETY: the event outlives the client (dropped before the player's fields)
        let (buffer_frames, latency, render) = unsafe {
            client.SetEventHandle(self.audio_event.0)?;
            (client.GetBufferSize()?, client.GetStreamLatency().unwrap_or(0).max(0), client.GetService()?)
        };
        if buffer_frames == 0 {
            return Err(AUDCLNT_E_BUFFER_SIZE_ERROR.into());
        }
        let period_frames = if exclusive {
            // each event wants one buffer
            buffer_frames
        } else if (1..=buffer_frames).contains(&period_frames) {
            period_frames
        } else {
            (buffer_frames / 2).max(1)
        };
        let buffer = DeviceBuffer {
            format,
            exclusive,
            buffer_frames: buffer_frames as usize,
            period_frames: period_frames as usize,
            stream_latency_ns: latency * 100,
        };
        Ok((client, render, buffer))
    }

    fn close(&mut self) {
        if let Some(device) = self.device.take() {
            self.interruptions += device.renderer.interruptions;
        }
        self.pipe.set_output_latency_ns(0);
        self.silent_since = None;
    }

    // --- while playing ---

    fn handle_device_changes(&mut self) {
        if !self.changes.changed.swap(false, AcqRel) {
            return;
        }
        let Some(current) = self.device.as_ref().map(|d| (d.id.clone(), is_active(&d.device))) else {
            // maybe there's a device now
            self.next_open = Instant::now();
            return;
        };
        // (without any device the current one fails soon, then we wait for one)
        if let Some(wanted) = self.resolve()
            && (device_id(&wanted).unwrap_or_default() != current.0 || !current.1)
        {
            log::info!("Audio: switching to '{}'", friendly_name(&wanted).unwrap_or_default());
            if !self.open_on(&wanted) {
                self.next_open = Instant::now() + REOPEN_RETRY;
            }
        }
    }

    fn handle_changed_settings(&mut self) {
        let now = Instant::now();
        if now < self.next_settings_check {
            return;
        }
        self.next_settings_check = now + SETTINGS_CHECK;
        let settings = (self.context.settings)().checked();
        if settings != self.settings {
            log::info!("Audio: output settings changed, reopening the device");
            self.settings = settings;
            self.configured_id = None;
            self.close();
            self.open();
        }
    }

    /// True if the pipe has discarded audio since the last call.
    fn take_discard(&mut self) -> bool {
        let count = self.pipe.discards();
        if count == self.discards_seen {
            return false;
        }
        self.discards_seen = count;
        self.discards += 1;
        self.pipe.skip_discarded();
        true
    }

    /// No device: consumes the input in real time, so the producer keeps going.
    fn consume_silently(&mut self) {
        self.take_discard();
        let format = *self.pipe.format();
        let now = Instant::now();
        let (since, credit) = self.silent_since.unwrap_or((now, 0.));
        let frames = (now - since).as_secs_f64() * f64::from(format.sample_rate) + credit;
        self.silent_since = Some((now, frames.fract()));

        let mut buffer = [0; 4096];
        let mut left = frames as usize * format.frame_bytes();
        while left > 0 {
            let want = left.min(buffer.len());
            let n = self.pipe.read(&mut buffer[..want]);
            if n == 0 {
                break;
            }
            left -= n * format.frame_bytes();
        }
    }

    /// False if the device failed and has to be opened again.
    fn render(&mut self) -> bool {
        let discard = self.take_discard();
        let Some(device) = &mut self.device else {
            return true;
        };
        if discard {
            let dropped = device.drop_long_queue();
            device.renderer.on_discard(dropped);
        }
        device
            .render()
            .inspect_err(|e| log::warn!("Audio: '{}' failed ({e}), reopening", device.name))
            .is_ok()
    }
}

impl Device {
    fn render(&mut self) -> windows::core::Result<()> {
        let buffer = *self.renderer.device();
        let padding = if buffer.exclusive {
            0
        } else {
            // SAFETY: plain COM call
            unsafe { self.client.GetCurrentPadding() }? as usize
        };
        let frames = buffer.buffer_frames.saturating_sub(padding);
        let mut written = 0;

        if frames > 0 {
            // SAFETY: plain COM call
            let data = match unsafe { self.render.GetBuffer(frames as u32) } {
                Ok(data) => data,
                // exclusive mode: an event of the previous device
                Err(e) if e.code() == AUDCLNT_E_BUFFER_TOO_LARGE => return Ok(()),
                Err(e) => return Err(e),
            };
            // SAFETY: WASAPI hands out room for `frames` frames of the format the client was
            // initialized with, ours until ReleaseBuffer
            let slice = unsafe { std::slice::from_raw_parts_mut(data, frames * buffer.format.frame_bytes()) };
            written = self.renderer.produce(slice, padding);
            // SAFETY: not more frames than requested; the slice isn't used any more
            unsafe { self.render.ReleaseBuffer(written as u32, 0) }?;
        }
        self.renderer.publish_latency(padding, written);
        Ok(())
    }

    /// After a discard: what the device holds is played out with a fade, or dropped if it's long.
    fn drop_long_queue(&mut self) -> bool {
        let buffer = *self.renderer.device();
        let queued = if buffer.exclusive {
            2 * buffer.buffer_frames
        } else {
            // SAFETY: plain COM call
            unsafe { self.client.GetCurrentPadding() }.unwrap_or(0) as usize
        };
        if !self.started || queued <= buffer.format.sample_rate as usize * DEVICE_RESET_MS / 1000 {
            return false;
        }
        // SAFETY: plain COM calls; the buffer is released unwritten as silence
        let result = unsafe {
            (|| {
                self.client.Stop()?;
                self.client.Reset()?;
                if buffer.exclusive {
                    // exclusive mode starts with a full buffer
                    self.render.GetBuffer(buffer.buffer_frames as u32)?;
                    let silent = AUDCLNT_BUFFERFLAGS_SILENT.0 as u32;
                    self.render.ReleaseBuffer(buffer.buffer_frames as u32, silent)?;
                }
                self.client.Start()
            })()
        };
        result.inspect_err(|e| log::warn!("Audio: dropping the device buffer failed ({e})")).is_ok()
    }
}

/// The mix format of the shared mode, allocated by COM.
struct MixFormat(*mut WAVEFORMATEX);

impl MixFormat {
    fn of(client: &IAudioClient) -> windows::core::Result<Self> {
        // SAFETY: plain COM call; freed by the drop
        let mix = unsafe { client.GetMixFormat() }?;
        if mix.is_null() { Err(AUDCLNT_E_UNSUPPORTED_FORMAT.into()) } else { Ok(Self(mix)) }
    }

    fn parse(&self) -> Option<PcmFormat> {
        // SAFETY: a valid WAVEFORMATEX, followed by cbSize more bytes; unaligned reads because the
        // structures are packed
        let full = unsafe {
            let base = self.0.read_unaligned();
            let extra = size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>();
            if u32::from(base.wFormatTag) == WAVE_FORMAT_EXTENSIBLE {
                if usize::from(base.cbSize) < extra {
                    return None;
                }
                self.0.cast::<WAVEFORMATEXTENSIBLE>().read_unaligned()
            } else {
                WAVEFORMATEXTENSIBLE { Format: base, ..Default::default() }
            }
        };
        parse_wave_format(&full)
    }
}

impl Drop for MixFormat {
    fn drop(&mut self) {
        // SAFETY: allocated by GetMixFormat for us
        unsafe { CoTaskMemFree(Some(self.0.cast())) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(settings: OutputSettings) -> OutputContext {
        OutputContext { settings: Arc::new(move || settings.clone()), refused: Arc::default() }
    }

    #[test]
    fn wave_formats_round_trip() {
        for sample in [SampleType::Int16, SampleType::Int24, SampleType::Int32, SampleType::Float32] {
            let format = PcmFormat::stereo(44100, sample);
            assert_eq!(parse_wave_format(&wave_format(&format, false)), Some(format));
            let parsed = parse_wave_format(&wave_format(&format, true)).unwrap();
            assert_eq!(parsed, PcmFormat { channel_mask: 3, ..format });
        }
        let surround = PcmFormat {
            sample_rate: 96000,
            channels: 6,
            sample: SampleType::Int32,
            valid_bits: 24,
            channel_mask: 0x60f,
        };
        let mut wave = wave_format(&surround, true);
        assert_eq!(parse_wave_format(&wave), Some(surround));
        wave.dwChannelMask = 3; // incomplete
        assert_eq!(parse_wave_format(&wave).unwrap().channel_mask, 0);
        wave.Format.nBlockAlign = 5;
        assert_eq!(parse_wave_format(&wave), None);
        wave = wave_format(&surround, true);
        wave.SubFormat = GUID::zeroed();
        assert_eq!(parse_wave_format(&wave), None);
    }

    #[test]
    fn exclusive_candidates_hold_the_stream_first() {
        let first = |sample| {
            let c = exclusive_candidates(&PcmFormat::stereo(44100, sample));
            assert_eq!(c.len(), 4);
            (c[0].sample, c[0].valid_bits)
        };
        assert_eq!(first(SampleType::Int16), (SampleType::Int16, 16));
        assert_eq!(first(SampleType::Int24), (SampleType::Int32, 24));
        assert_eq!(first(SampleType::Float32), (SampleType::Int32, 24));
        let mono = PcmFormat { channels: 1, ..PcmFormat::stereo(44100, SampleType::Int16) };
        assert_eq!(exclusive_candidates(&mono).len(), 8);
    }

    #[test]
    fn a_refused_device_is_told_once() {
        let told = Arc::new(Mutex::new(Vec::new()));
        let log = told.clone();
        let refused = RefusedDevices::new(["b".to_owned()], move |id, name| {
            log.lock().unwrap().push(format!("{id}|{name}"));
        });
        for (id, name) in [("a", "Device A"), ("a", "Device A"), ("", "no id"), ("b", "Device B")] {
            refused.add(id, name);
        }
        assert!(refused.contains("a") && refused.contains("b") && !refused.contains("c"));
        assert_eq!(*told.lock().unwrap(), ["a|Device A"]);
    }

    /// Plays silence on the default device; without one the stream is consumed in real time.
    #[test]
    fn plays_to_the_end() {
        for settings in [
            OutputSettings::default(),
            OutputSettings { device: "no such device".into(), exclusive: false, buffer_ms: 5 },
        ] {
            let pipe = Arc::new(AudioPipe::new(PcmFormat::stereo(44100, SampleType::Int16)));
            assert_eq!(pipe.write(&[0; 8820 * 4]), 8820);
            pipe.close();
            let start = Instant::now();
            play(pipe.clone(), context(settings)).unwrap().join().unwrap();
            let elapsed = start.elapsed();
            assert!(pipe.is_finished());
            assert!(elapsed > Duration::from_millis(150) && elapsed < Duration::from_secs(10), "{elapsed:?}");
        }
        println!("devices: {:?}", list_devices());
    }
}
