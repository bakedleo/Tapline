//! The shared memory which the OBS plugin reads. The layout is that of
//! `shared/include/tapline/audio_ring.h`, where it is described.
//!
//! - One ring of audio blocks per receiver. Several readers follow it independently.
//! - The directory lists the receivers by name.
//! - "Now playing" of each receiver: track, cover, progress.
//!
//! The plugin also writes to the ring (that it's open, its fader, that OBS is live), and any program
//! of the signed-in user can: nothing read from there is trusted, and what the writer needs to know
//! it keeps to itself.

use std::cell::UnsafeCell;
use std::io;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI32, AtomicI64, AtomicU32, Ordering::*, fence};
use std::sync::{Mutex, MutexGuard, PoisonError};
use tapline_engine::clock::local_time_ns;
use tapline_ipc::security::SecurityDescriptor;
use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
    UnmapViewOfFile,
};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::core::{HSTRING, PCWSTR};

const RING_MAGIC: u32 = 0x314C_5054;
const RING_BLOCKS: usize = 512;
const BLOCK_FRAMES: usize = 480;
const MAX_CHANNELS: usize = 2;
const SEQ_WRITING: i64 = -1;

pub const FLAG_FEED_ENABLED: u32 = 1;
pub const FLAG_SESSION: u32 = 2;
pub const FLAG_LOW_LATENCY: u32 = 4;
const FLAG_SENDER_GAIN: u32 = 8;
const BLOCK_SILENT: u16 = 1;

const DIRECTORY_MAGIC: u32 = 0x3144_5054;
pub const MAX_RECEIVERS: usize = 10;
pub const ID_CHARS: usize = 16;
const NAME_CHARS: usize = 64;

const META_MAGIC: u32 = 0x3154_454D;
const META_TEXT_CHARS: usize = 256;
const META_HEADER_SIZE: usize = 4096;
const ART_MAX: usize = 4 * 1024 * 1024;
const META_PLAYING: u32 = 1;
const META_PROGRESS: u32 = 2;

const VERSION: u32 = 1;

/// SYSTEM and administrators: all. Everyone signed in (OBS runs as the user): read.
const READ_ONLY: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;GR;;;AU)";
/// Interactive users may also write.
const RING_ACCESS: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)(A;;GR;;;AU)(A;;GRGW;;;IU)";

/// Memory which other processes read (and could write) at any time.
#[repr(transparent)]
struct Raw<T>(UnsafeCell<T>);

impl<T: Copy> Raw<T> {
    fn set(&self, value: T) {
        // SAFETY: valid and aligned; the only writer of this process holds the lock of its object, and
        // readers in other processes check the sequence numbers
        unsafe { self.0.get().write_volatile(value) }
    }
    #[cfg(test)]
    fn get(&self) -> T {
        // SAFETY: as above
        unsafe { self.0.get().read_volatile() }
    }
}

type Text<const N: usize> = Raw<[u8; N]>;

#[repr(C)]
struct BlockInfo {
    due_ns: i64,
    sample_rate: u32,
    channels: u16,
    flags: u16,
    frames: u32,
    flush_epoch: u32,
}

impl Clone for BlockInfo {
    fn clone(&self) -> Self {
        *self
    }
}
impl Copy for BlockInfo {}

#[repr(C)]
struct Block {
    seq: AtomicI64,
    info: Raw<BlockInfo>,
    data: Raw<[f32; BLOCK_FRAMES * MAX_CHANNELS]>,
}

#[repr(C)]
struct Ring {
    magic: AtomicU32,
    version: AtomicU32,
    block_count: AtomicU32,
    block_frames: AtomicU32,
    write_seq: AtomicI64,
    heartbeat_ns: AtomicI64,
    flags: AtomicU32,
    flush_epoch: AtomicU32,
    flush_seq: AtomicI64,
    service_pid: AtomicU32,
    readers: AtomicI32,
    sender: Text<64>,
    /// f32
    sender_gain: AtomicU32,
    fader_seq: AtomicU32,
    /// f32
    fader_gain: AtomicU32,
    obs_live_s: AtomicU32,
    reserved: Raw<[u8; 168]>,
    blocks: [Block; RING_BLOCKS],
}

#[repr(C)]
struct DirectoryEntry {
    id: Text<ID_CHARS>,
    name: Text<NAME_CHARS>,
}

#[repr(C)]
struct Directory {
    magic: AtomicU32,
    version: AtomicU32,
    /// odd while the list is written
    change: AtomicU32,
    count: AtomicU32,
    service_pid: AtomicU32,
    reserved0: AtomicU32,
    heartbeat_ns: AtomicI64,
    entries: [DirectoryEntry; MAX_RECEIVERS],
    reserved: Raw<[u8; 256]>,
}

#[repr(C)]
struct Meta {
    magic: AtomicU32,
    version: AtomicU32,
    /// odd while written
    change: AtomicU32,
    flags: AtomicU32,
    track_version: AtomicU32,
    art_version: AtomicU32,
    art_size: AtomicU32,
    show_count: AtomicU32,
    position_ms: AtomicI64,
    position_at_ns: AtomicI64,
    duration_ms: AtomicI64,
    heartbeat_ns: AtomicI64,
    title: Text<META_TEXT_CHARS>,
    artist: Text<META_TEXT_CHARS>,
    album: Text<META_TEXT_CHARS>,
    art_type: Text<32>,
    reserved: Raw<[u8; META_HEADER_SIZE - 64 - 3 * META_TEXT_CHARS - 32]>,
    art: UnsafeCell<[u8; ART_MAX]>,
}

const _: () = {
    assert!(size_of::<Block>() == 32 + 3840);
    assert!(std::mem::offset_of!(Ring, sender_gain) == 120);
    assert!(std::mem::offset_of!(Ring, blocks) == 304);
    assert!(size_of::<Directory>() == 32 + 800 + 256);
    assert!(std::mem::offset_of!(Meta, title) == 64);
    assert!(std::mem::offset_of!(Meta, art) == META_HEADER_SIZE);
};

/// Types which are valid with any content, and are only changed through cells.
///
/// # Safety
/// All fields are atomics or in cells, and have no invalid bit patterns.
unsafe trait SharedLayout {}
// SAFETY: see the types
unsafe impl SharedLayout for Ring {}
// SAFETY: as above
unsafe impl SharedLayout for Directory {}
// SAFETY: as above
unsafe impl SharedLayout for Meta {}

struct Mapping<T: SharedLayout> {
    view: NonNull<T>,
    _handle: OwnedHandle,
}

// SAFETY: the memory is valid in the whole process; the owners write the non-atomic parts under a lock
unsafe impl<T: SharedLayout> Send for Mapping<T> {}
// SAFETY: as above
unsafe impl<T: SharedLayout> Sync for Mapping<T> {}

impl<T: SharedLayout> Mapping<T> {
    /// With the name, or if that's not possible (it belongs to somebody else) without one: then
    /// everything works but OBS doesn't see it.
    fn create_or_hide(name: &str, sddl: &str) -> io::Result<Self> {
        Self::create(name, sddl).or_else(|e| {
            log::error!("obs feed: can't create the shared memory {name}: {e}");
            Self::create("", sddl)
        })
    }

    /// An empty name: only for this process.
    fn create(name: &str, sddl: &str) -> io::Result<Self> {
        let name = HSTRING::from(name);
        let security = SecurityDescriptor::from_sddl(sddl)?;
        let attributes = security.attributes();
        let size = size_of::<T>();
        // SAFETY: the attributes and the name outlive the call
        let handle = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&attributes),
                PAGE_READWRITE,
                0,
                size as u32,
                if name.is_empty() { PCWSTR::null() } else { PCWSTR(name.as_ptr()) },
            )
        }?;
        // SAFETY: just created, owned by nobody else
        let handle_owner = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        // SAFETY: a valid mapping. An existing one which is too small makes this fail.
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, size) };
        let view = NonNull::new(view.Value.cast()).ok_or_else(io::Error::last_os_error)?;
        Ok(Self { view, _handle: handle_owner })
    }

    /// Clears the first bytes.
    fn clear(&self, bytes: usize) {
        assert!(bytes <= size_of::<T>());
        // SAFETY: within the view, and zero is valid for all fields
        unsafe { self.view.cast::<u8>().write_bytes(0, bytes) };
    }
}

impl<T: SharedLayout> std::ops::Deref for Mapping<T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: mapped as long as `self`, page aligned, any content is valid
        unsafe { self.view.as_ref() }
    }
}

impl<T: SharedLayout> Drop for Mapping<T> {
    fn drop(&mut self) {
        let address = MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view.as_ptr().cast() };
        // SAFETY: mapped by `create`, unmapped once
        let _ = unsafe { UnmapViewOfFile(address) };
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// NUL-terminated, not cut within a character.
fn text<const N: usize>(text: &str) -> [u8; N] {
    let mut out = [0; N];
    let end = text.floor_char_boundary(N - 1);
    out[..end].copy_from_slice(&text.as_bytes()[..end]);
    out
}

/// A change of data which is read under a sequence lock.
fn write_locked(change: &AtomicU32, write: impl FnOnce()) {
    change.fetch_add(1, Relaxed);
    fence(Release);
    write();
    change.fetch_add(1, Release);
}

/// Where the names are: all sessions see "Global", which takes a privilege that services have.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Global,
    Local,
}

impl Scope {
    fn name(self, name: &str) -> String {
        format!("{self:?}\\{name}")
    }
}

pub struct FeedDirectory {
    shared: Mapping<Directory>,
    writing: Mutex<()>,
}

impl FeedDirectory {
    pub fn create(scope: Scope) -> io::Result<Self> {
        Self::with_name(&scope.name("TaplineReceivers"))
    }

    fn with_name(name: &str) -> io::Result<Self> {
        let shared = Mapping::<Directory>::create(name, READ_ONLY)?;
        shared.clear(size_of::<Directory>());
        shared.version.store(VERSION, Relaxed);
        shared.service_pid.store(std::process::id(), Relaxed);
        shared.heartbeat_ns.store(local_time_ns(), Relaxed);
        shared.magic.store(DIRECTORY_MAGIC, Release);
        Ok(Self { shared, writing: Mutex::default() })
    }

    /// The receivers: id and name.
    pub fn set(&self, receivers: &[(String, String)]) {
        let _writing = lock(&self.writing);
        write_locked(&self.shared.change, || {
            for (i, entry) in self.shared.entries.iter().enumerate() {
                let (id, name) = receivers.get(i).map_or(("", ""), |(id, name)| (id, name));
                entry.id.set(text(id));
                entry.name.set(text(name));
            }
            self.shared.count.store(receivers.len().min(MAX_RECEIVERS) as u32, Relaxed);
        });
    }

    /// At least every 500 ms.
    pub fn heartbeat(&self) {
        self.shared.heartbeat_ns.store(local_time_ns(), Relaxed);
    }
}

impl Drop for FeedDirectory {
    fn drop(&mut self) {
        self.shared.heartbeat_ns.store(0, Relaxed);
        self.shared.count.store(0, Relaxed);
    }
}

#[derive(Default)]
struct RingState {
    write_seq: i64,
    flush_epoch: u32,
    fader_seq: u32,
}

/// The audio of a receiver for OBS.
pub struct AudioRing {
    shared: Mapping<Ring>,
    state: Mutex<RingState>,
}

impl AudioRing {
    pub fn create(scope: Scope, id: &str) -> io::Result<Self> {
        let shared =
            Mapping::<Ring>::create_or_hide(&scope.name(&format!("TaplineAudio.{id}")), RING_ACCESS)?;
        // Start over: readers notice it and follow. Those which have it open already stay counted.
        let readers = if shared.magic.load(Acquire) == RING_MAGIC { shared.readers.load(Relaxed) } else { 0 };
        shared.clear(std::mem::offset_of!(Ring, blocks));
        shared.version.store(VERSION, Relaxed);
        shared.block_count.store(RING_BLOCKS as u32, Relaxed);
        shared.block_frames.store(BLOCK_FRAMES as u32, Relaxed);
        shared.service_pid.store(std::process::id(), Relaxed);
        shared.readers.store(readers, Relaxed);
        shared.heartbeat_ns.store(local_time_ns(), Relaxed);
        for block in &shared.blocks {
            block.seq.store(SEQ_WRITING, Relaxed);
        }
        shared.magic.store(RING_MAGIC, Release);
        Ok(Self { shared, state: Mutex::default() })
    }

    /// `due_ns`: when the first frame is heard at the speakers.
    pub fn write(&self, samples: &[f32], sample_rate: u32, channels: u16, due_ns: i64, silent: bool) {
        if channels == 0 || sample_rate == 0 {
            return;
        }
        let mut state = lock(&self.state);
        let channels = usize::from(channels);
        let out_channels = channels.min(MAX_CHANNELS);
        let mut frames_before = 0;
        for part in samples.chunks(BLOCK_FRAMES * channels) {
            let frames = part.len() / channels;
            let block = &self.shared.blocks[(state.write_seq as u64 % RING_BLOCKS as u64) as usize];
            block.seq.store(SEQ_WRITING, Relaxed);
            fence(Release);
            block.info.set(BlockInfo {
                due_ns: due_ns + frames_before * 1_000_000_000 / i64::from(sample_rate),
                sample_rate,
                channels: out_channels as u16,
                flags: if silent { BLOCK_SILENT } else { 0 },
                frames: frames as u32,
                flush_epoch: state.flush_epoch,
            });
            let data = block.data.0.get().cast::<f32>();
            for (i, frame) in part.chunks_exact(channels).enumerate() {
                for (channel, &sample) in frame[..out_channels].iter().enumerate() {
                    // SAFETY: i < BLOCK_FRAMES and channel < MAX_CHANNELS; written under the lock
                    unsafe { data.add(i * out_channels + channel).write(sample) };
                }
            }
            block.seq.store(state.write_seq, Release);
            state.write_seq += 1;
            self.shared.write_seq.store(state.write_seq, Release);
            frames_before += frames as i64;
        }
    }

    /// What has been written must not be played any more.
    pub fn flush(&self) {
        let mut state = lock(&self.state);
        state.flush_epoch = state.flush_epoch.wrapping_add(1);
        self.shared.flush_seq.store(state.write_seq, Relaxed);
        self.shared.flush_epoch.store(state.flush_epoch, Release);
    }

    pub fn set_flag(&self, flag: u32, on: bool) {
        if on {
            self.shared.flags.fetch_or(flag, Relaxed);
        } else {
            self.shared.flags.fetch_and(!flag, Relaxed);
        }
    }

    pub fn set_sender(&self, name: &str) {
        let _state = lock(&self.state);
        self.shared.sender.set(text(name));
    }

    /// The sender's volume, linear. The audio doesn't have it applied.
    pub fn set_sender_gain(&self, gain: f32) {
        self.shared.sender_gain.store(gain.to_bits(), Relaxed);
        self.set_flag(FLAG_SENDER_GAIN, true);
    }

    /// At least every 500 ms.
    pub fn heartbeat(&self) {
        self.shared.heartbeat_ns.store(local_time_ns(), Relaxed);
    }

    /// How many OBS sources read it.
    pub fn readers(&self) -> i32 {
        self.shared.readers.load(Relaxed)
    }

    /// An OBS with a source of this receiver is streaming or recording.
    pub fn is_obs_live(&self) -> bool {
        // SAFETY: no arguments
        let now = (unsafe { GetTickCount64() } / 1000) as u32;
        let live = self.shared.obs_live_s.load(Relaxed);
        live != 0 && now.wrapping_sub(live) <= 5
    }

    /// The position of the fader (linear), if the user has moved it since the last call.
    pub fn take_fader(&self) -> Option<f32> {
        let mut state = lock(&self.state);
        let seq = self.shared.fader_seq.load(Acquire);
        if seq == state.fader_seq {
            return None;
        }
        state.fader_seq = seq;
        Some(f32::from_bits(self.shared.fader_gain.load(Relaxed))).filter(|gain| gain.is_finite())
    }
}

impl Drop for AudioRing {
    fn drop(&mut self) {
        self.shared.heartbeat_ns.store(0, Relaxed);
        self.shared.flags.store(0, Relaxed);
    }
}

#[derive(Default)]
struct Shown {
    track: (String, String, String),
    playing: bool,
    /// position and duration in ms
    progress: Option<(i64, i64)>,
    at_ns: i64,
}

/// "Now playing" of a receiver for the overlay in OBS.
pub struct NowPlaying {
    shared: Mapping<Meta>,
    shown: Mutex<Shown>,
}

impl NowPlaying {
    pub fn create(scope: Scope, id: &str) -> io::Result<Self> {
        let shared = Mapping::<Meta>::create_or_hide(&scope.name(&format!("TaplineMeta.{id}")), READ_ONLY)?;
        shared.clear(META_HEADER_SIZE);
        shared.version.store(VERSION, Relaxed);
        shared.heartbeat_ns.store(local_time_ns(), Relaxed);
        shared.magic.store(META_MAGIC, Release);
        Ok(Self { shared, shown: Mutex::default() })
    }

    pub fn set_track(&self, title: &str, artist: &str, album: &str) {
        let mut shown = lock(&self.shown);
        let track = (title.to_owned(), artist.to_owned(), album.to_owned());
        if shown.track == track {
            return;
        }
        shown.track = track;
        write_locked(&self.shared.change, || {
            self.shared.title.set(text(title));
            self.shared.artist.set(text(artist));
            self.shared.album.set(text(album));
            self.shared.track_version.fetch_add(1, Relaxed);
        });
    }

    /// The cover; empty: none.
    pub fn set_art(&self, mut data: &[u8], mime: &str) {
        if data.len() > ART_MAX {
            log::info!("now playing: a cover of {} bytes left out (too large)", data.len());
            data = &[];
        }
        let _shown = lock(&self.shown);
        write_locked(&self.shared.change, || {
            let art = self.shared.art.get().cast::<u8>();
            // SAFETY: not longer than ART_MAX; written under the lock
            unsafe { art.copy_from_nonoverlapping(data.as_ptr(), data.len()) };
            self.shared.art_size.store(data.len() as u32, Relaxed);
            self.shared.art_type.set(text(mime));
            self.shared.art_version.fetch_add(1, Relaxed);
        });
    }

    /// `progress`: position and duration in ms.
    pub fn set_progress(&self, playing: bool, progress: Option<(i64, i64)>) {
        self.set_progress_at(local_time_ns(), playing, progress);
    }

    fn set_progress_at(&self, now: i64, playing: bool, progress: Option<(i64, i64)>) {
        let mut shown = lock(&self.shown);
        // The position of the sender comes in whole seconds: ours stays while they agree.
        let elapsed = if shown.playing { (now - shown.at_ns) / 1_000_000 } else { 0 };
        let predicted = shown.progress.map(|(position, duration)| (position + elapsed, duration));
        let agrees = match (predicted, progress) {
            (Some(ours), Some(new)) => ours.1 == new.1 && ours.0.abs_diff(new.0) <= 1500,
            (None, None) => true,
            _ => false,
        };
        if agrees && playing == shown.playing {
            return;
        }
        let progress = if agrees { predicted } else { progress };
        *shown = Shown { track: std::mem::take(&mut shown.track), playing, progress, at_ns: now };
        let (position, duration) = progress.unwrap_or_default();
        write_locked(&self.shared.change, || {
            self.shared.position_ms.store(position, Relaxed);
            self.shared.position_at_ns.store(now, Relaxed);
            self.shared.duration_ms.store(duration, Relaxed);
            let flags =
                if playing { META_PLAYING } else { 0 } | if progress.is_some() { META_PROGRESS } else { 0 };
            self.shared.flags.store(flags, Relaxed);
        });
    }

    /// A chat bot asks for the song: overlays may show themselves.
    pub fn request_show(&self) {
        let _shown = lock(&self.shown);
        write_locked(&self.shared.change, || {
            self.shared.show_count.fetch_add(1, Relaxed);
        });
    }

    /// At least every 500 ms.
    pub fn heartbeat(&self) {
        self.shared.heartbeat_ns.store(local_time_ns(), Relaxed);
    }
}

impl Drop for NowPlaying {
    fn drop(&mut self) {
        self.shared.heartbeat_ns.store(0, Relaxed);
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// The last block of a ring: its samples, and whether it's marked as silent.
    pub fn last_block(ring: &AudioRing) -> (Vec<f32>, bool) {
        let seq = ring.shared.write_seq.load(Relaxed) - 1;
        let block = &ring.shared.blocks[seq as usize % RING_BLOCKS];
        assert_eq!(block.seq.load(Relaxed), seq);
        let info = block.info.get();
        (block.data.get()[..info.frames as usize * 2].to_vec(), info.flags & BLOCK_SILENT != 0)
    }

    pub fn written(ring: &AudioRing) -> i64 {
        ring.shared.write_seq.load(Relaxed)
    }

    pub fn flags(ring: &AudioRing) -> u32 {
        ring.shared.flags.load(Relaxed)
    }

    /// As the plugin does it.
    pub fn move_fader(ring: &AudioRing, gain: f32) {
        ring.shared.fader_gain.store(gain.to_bits(), Relaxed);
        ring.shared.fader_seq.fetch_add(1, Release);
    }

    fn string<const N: usize>(text: &Text<N>) -> String {
        std::ffi::CStr::from_bytes_until_nul(&text.get()).unwrap().to_str().unwrap().into()
    }

    #[test]
    fn blocks_and_flush() {
        let ring = AudioRing::create(Scope::Local, "test1").unwrap();
        ring.write(&[0.5; 2000], 48000, 2, 1_000_000_000, false);
        assert_eq!(written(&ring), 3); // 480 + 480 + 40 frames
        let info = |seq: usize| ring.shared.blocks[seq].info.get();
        assert_eq!((info(0).frames, info(2).frames), (480, 40));
        assert_eq!(info(2).due_ns, 1_000_000_000 + 960 * 1_000_000_000 / 48000);
        assert_eq!(ring.shared.blocks[2].data.get()[79], 0.5);
        ring.flush();
        assert_eq!(ring.shared.flush_epoch.load(Relaxed), 1);
        assert_eq!(ring.shared.flush_seq.load(Relaxed), 3);
        ring.write(&[0.; 20], 44100, 2, 0, true);
        assert_eq!((info(0).flush_epoch, info(3).flush_epoch), (0, 1));

        assert_eq!(flags(&ring) & FLAG_SENDER_GAIN, 0);
        ring.set_sender_gain(0.25);
        assert_ne!(flags(&ring) & FLAG_SENDER_GAIN, 0);

        // the first two channels of more
        ring.write(&[1., 2., 3., 4., 5., 6.], 44100, 3, 0, false);
        assert_eq!(last_block(&ring).0, [1., 2., 4., 5.]);
        // more than the ring holds
        ring.write(&vec![0.; 480 * 2 * 600], 44100, 2, 0, false);
        assert_eq!(written(&ring), 605);
        assert_eq!(ring.shared.blocks[604 % 512].seq.load(Relaxed), 604);
    }

    #[test]
    fn trusts_nothing_in_the_ring() {
        let ring = AudioRing::create(Scope::Local, "test2").unwrap();
        ring.shared.block_count.store(0, Relaxed);
        ring.shared.write_seq.store(1_000_000_000_000, Relaxed);
        ring.write(&[0.5; 960], 48000, 2, 0, false);
        assert_eq!(written(&ring), 1);
        ring.shared.flush_epoch.store(77, Relaxed);
        ring.flush();
        assert_eq!(ring.shared.flush_epoch.load(Relaxed), 1);
        move_fader(&ring, f32::NAN);
        assert_eq!(ring.take_fader(), None);
        move_fader(&ring, 0.5);
        assert_eq!(ring.take_fader(), Some(0.5));
        assert_eq!(ring.take_fader(), None);
        assert!(!ring.is_obs_live());
    }

    #[test]
    fn a_new_writer_keeps_the_readers() {
        let first = AudioRing::create(Scope::Local, "test3").unwrap();
        first.shared.readers.store(2, Relaxed);
        first.write(&[0.5; 960], 48000, 2, 0, false);
        // (the plugin has the memory open while the service restarts)
        let second = AudioRing::create(Scope::Local, "test3").unwrap();
        assert_eq!((second.readers(), written(&second)), (2, 0));
        assert_eq!(second.shared.blocks[0].seq.load(Relaxed), SEQ_WRITING);
    }

    #[test]
    fn directory() {
        let directory = FeedDirectory::with_name("Local\\TaplineReceivers.test").unwrap();
        directory.set(&[("abc123".into(), "Living room".into()), ("def456".into(), "ä".repeat(100))]);
        let shared = &directory.shared;
        assert_eq!((shared.count.load(Relaxed), shared.change.load(Relaxed)), (2, 2));
        assert_eq!(string(&shared.entries[0].id), "abc123");
        assert_eq!(string(&shared.entries[0].name), "Living room");
        assert_eq!(string(&shared.entries[1].name), "ä".repeat(31));
        directory.set(&[]);
        assert_eq!(string(&shared.entries[0].id), "");
    }

    #[test]
    fn now_playing() {
        let now_playing = NowPlaying::create(Scope::Local, "test4").unwrap();
        let shared = &now_playing.shared;
        now_playing.set_track("Title", "Artist", "Album");
        now_playing.set_track("Title", "Artist", "Album");
        assert_eq!(string(&shared.title), "Title");
        assert_eq!((shared.track_version.load(Relaxed), shared.change.load(Relaxed)), (1, 2));
        now_playing.set_art(&[1, 2, 3], "image/png");
        assert_eq!((shared.art_size.load(Relaxed), string(&shared.art_type)), (3, "image/png".into()));
        now_playing.set_art(&vec![0; ART_MAX + 1], "image/png");
        assert_eq!((shared.art_size.load(Relaxed), shared.art_version.load(Relaxed)), (0, 2));

        const S: i64 = 1_000_000_000;
        let position = || (shared.position_ms.load(Relaxed), shared.position_at_ns.load(Relaxed));
        now_playing.set_progress_at(S, true, Some((10_000, 200_000)));
        assert_eq!((position(), shared.flags.load(Relaxed)), ((10_000, S), META_PLAYING | META_PROGRESS));
        // the sender's whole seconds don't move ours
        now_playing.set_progress_at(3 * S, true, Some((11_000, 200_000)));
        assert_eq!(position(), (10_000, S));
        // a pause is where we are
        now_playing.set_progress_at(4 * S, false, Some((12_000, 200_000)));
        assert_eq!((position(), shared.flags.load(Relaxed)), ((13_000, 4 * S), META_PROGRESS));
        // a seek
        now_playing.set_progress_at(5 * S, false, Some((60_000, 200_000)));
        assert_eq!(position(), (60_000, 5 * S));
        now_playing.set_progress_at(6 * S, true, None);
        assert_eq!((position(), shared.flags.load(Relaxed)), ((0, 6 * S), META_PLAYING));
    }
}
