//! The pictures for OBS: the source "Tapline Video" of the plugin takes them from here. The layout is that of
//! `shared/include/tapline/video_ring.h`, where it is described.
//!
//! Nothing is made unless a source looks. The window comes first: it has its picture before this begins, and
//! nobody waits for the graphics card here. Whoever reads is another program: what it writes (only when it
//! has looked) is a time, and nothing depends on it but whether there are pictures.

use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicI64, AtomicU8, AtomicU32, Ordering::*, fence};
use tapline_ipc::security::{SecurityDescriptor, logon_sid};
use windows::Win32::Foundation::{E_FAIL, GENERIC_ALL, HANDLE, INVALID_HANDLE_VALUE, S_OK, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
    UnmapViewOfFile,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_core::{Error, HSTRING, Interface, Result};

const NAME: &str = "Local\\TaplineVideo";
const MAGIC: u32 = 0x3156_5054;
const VERSION: u32 = 1;
const MAX_FAILURES: u32 = 5;
const SLOTS: usize = 8;
const WRITING: i64 = -1;
const SHOWN: u32 = 1;
const ID_CHARS: usize = 16;

const SECOND: i64 = 1_000_000_000;
/// Nobody looks any more after this time.
const LOOK_TIME: i64 = 2 * SECOND;
/// A time that is further away than this is wrong.
const MAX_AHEAD: i64 = SECOND;
/// Larger pictures aren't shared (8K).
const MAX_SIDE: u32 = 8192;
const MAX_DOTS: u32 = 7680 * 4320;

#[repr(C)]
struct Slot {
    seq: AtomicI64,
    due_ns: AtomicI64,
}

#[repr(C)]
struct Way {
    looks: AtomicI64,
    write_seq: AtomicI64,
    slot: [Slot; SLOTS],
}

#[repr(C)]
struct Header {
    magic: AtomicU32,
    version: AtomicU32,
    process: AtomicU32,
    flags: AtomicU32,
    heartbeat_ns: AtomicI64,
    adapter: AtomicI64,
    change: AtomicU32,
    ring: AtomicU32,
    width: AtomicU32,
    height: AtomicU32,
    slots: AtomicU32,
    receiver: [AtomicU8; ID_CHARS],
    reserved0: AtomicU32,
    way: [Way; 2],
    reserved: [AtomicU8; 128],
}

const _: () = assert!(size_of::<Header>() == 488 && std::mem::offset_of!(Header, way) == 72);

/// The clock of OBS and of the ring of the sound: the performance counter, in nanoseconds.
pub fn now_ns() -> i64 {
    let (mut count, mut frequency) = (0, 0);
    // SAFETY: both places are valid; the calls can't fail on a Windows of today
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    let frequency = frequency.max(1);
    count / frequency * SECOND + count % frequency * SECOND / frequency
}

/// The graphics card as Windows numbers it, until the next restart.
fn adapter(device: &ID3D11Device) -> Result<i64> {
    // SAFETY: COM calls without requirements
    let description = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? };
    let id = description.AdapterLuid;
    Ok(i64::from(id.HighPart) << 32 | i64::from(id.LowPart))
}

/// Shared memory with a name.
struct Mapping {
    view: NonNull<u8>,
    _handle: OwnedHandle,
}

impl Mapping {
    fn new(name: &str, size: usize, security: &SecurityDescriptor) -> Result<Self> {
        let attributes = security.attributes();
        // SAFETY: valid arguments; the view belongs to the handle, and both go together
        unsafe {
            let handle = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                Some(&attributes),
                PAGE_READWRITE,
                (size as u64 >> 32) as u32,
                size as u32,
                &HSTRING::from(name),
            )?;
            let handle = OwnedHandle::from_raw_handle(handle.0);
            // (fails for one that is there already and smaller)
            let view = MapViewOfFile(HANDLE(handle.as_raw_handle()), FILE_MAP_ALL_ACCESS, 0, 0, size);
            let view = NonNull::new(view.Value.cast()).ok_or_else(Error::from_thread)?;
            Ok(Self { view, _handle: handle })
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        let view = MEMORY_MAPPED_VIEW_ADDRESS { Value: self.view.as_ptr().cast() };
        // SAFETY: nobody has the view any more
        let _ = unsafe { UnmapViewOfFile(view) };
    }
}

/// A texture others can open, and the way to draw into it.
struct Shared {
    mutex: IDXGIKeyedMutex,
    target: ID3D11RenderTargetView,
    /// keeps the name
    _handle: OwnedHandle,
}

/// For OBS on another card: a picture on its way to the memory.
struct Reading {
    texture: ID3D11Texture2D,
    target: ID3D11RenderTargetView,
    copy: ID3D11Texture2D,
    pixels: Mapping,
    /// when it's due, while the graphics card works on it
    pending: Option<i64>,
}

struct Ring {
    size: (u32, u32),
    textures: Vec<Shared>,
    reading: Option<Reading>,
}

pub struct Share {
    header: Mapping,
    security: SecurityDescriptor,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    number: u32,
    ring: Option<Ring>,
    /// what was looked for the last time
    looked: [bool; 2],
    /// the last picture was left out: somebody had its place
    is_missed: bool,
    last_due: i64,
    /// so often in a row there was no texture for OBS
    failures: u32,
}

fn failed() -> Error {
    Error::new(E_FAIL, "Direct3D gave nothing")
}

/// So many pictures: enough for the tenth of a second in which the sound of a mirrored screen comes later. (The
/// pictures of the largest ones aren't waited for.)
fn slots((width, height): (u32, u32)) -> usize {
    match width * height {
        ..=2_100_000 => SLOTS,
        2_100_001..=3_700_000 => 6,
        _ => 4,
    }
}

impl Share {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        Self::with_name(device, NAME)
    }

    fn with_name(device: &ID3D11Device, name: &str) -> Result<Self> {
        // the programs of this logon, also those of an administrator; none with a low integrity, as the
        // pages of a browser have it
        let rights = format!("D:P(A;;GA;;;{})S:(ML;;NWNRNX;;;ME)", logon_sid()?);
        let security = SecurityDescriptor::from_sddl(&rights)?;
        let header = Mapping::new(name, size_of::<Header>(), &security)?;
        // SAFETY: a call without requirements
        let context = unsafe { device.GetImmediateContext()? };
        let share = Self {
            header,
            security,
            device: device.clone(),
            context,
            number: 0,
            ring: None,
            looked: [false; 2],
            is_missed: false,
            last_due: 0,
            failures: 0,
        };
        // (there may be one of a program that has ended, which a source still has open)
        let head = share.head();
        head.magic.store(0, Release);
        for (slot, way) in head.way.iter().flat_map(|way| way.slot.iter().map(move |slot| (slot, way))) {
            slot.seq.store(WRITING, Relaxed);
            way.write_seq.store(0, Relaxed);
        }
        head.version.store(VERSION, Relaxed);
        head.process.store(std::process::id(), Relaxed);
        head.flags.store(0, Relaxed);
        head.adapter.store(adapter(device)?, Relaxed);
        head.change.store(head.change.load(Relaxed) & !1, Relaxed);
        head.width.store(0, Relaxed);
        head.magic.store(MAGIC, Release);
        Ok(share)
    }

    fn head(&self) -> &Header {
        // SAFETY: as large as this, aligned to a page; all of it are atomics, whatever others write there
        unsafe { self.header.view.cast::<Header>().as_ref() }
    }

    /// From now on it's something of this receiver. Pictures of another one aren't there any more.
    pub fn begin(&mut self, receiver: &str) {
        self.end();
        let head = self.head();
        head.change.fetch_add(1, AcqRel);
        let id = receiver.bytes().chain(std::iter::repeat(0));
        head.receiver[..ID_CHARS - 1].iter().zip(id).for_each(|(to, byte)| to.store(byte, Relaxed));
        head.change.fetch_add(1, Release);
    }

    /// Nothing is shown any more.
    pub fn end(&mut self) {
        self.head().flags.store(0, Release);
        self.forget();
        self.looked = [false; 2];
    }

    fn forget(&mut self) {
        self.ring = None;
        for slot in self.head().way.iter().flat_map(|way| &way.slot) {
            slot.seq.store(WRITING, Release);
        }
    }

    fn looks(&self) -> [bool; 2] {
        let now = now_ns();
        let is_near = |looks: i64| now.abs_diff(looks) < LOOK_TIME as u64;
        [0, 1].map(|way| is_near(self.head().way[way].looks.load(Relaxed)))
    }

    /// This was the last try with textures.
    pub fn has_failed(&self) -> bool {
        self.failures == MAX_FAILURES
    }

    /// Whether a source in OBS takes the pictures.
    pub fn is_taken(&self) -> bool {
        self.looks() != [false; 2]
    }

    /// Now and then. True: the last picture is wanted again, as somebody has begun to look, or has missed it.
    pub fn poll(&mut self) -> bool {
        if let Err(e) = self.read_back() {
            // (OBS has none then; the window goes on)
            let _ = e;
            self.forget();
        }
        let looks = self.looks();
        let is_new = (0..2).any(|way| looks[way] && !self.looked[way]);
        self.looked = looks;
        if looks == [false; 2] && self.ring.is_some() {
            // (they take memory of the graphics card)
            self.forget();
        }
        if self.head().flags.load(Relaxed) & SHOWN != 0 {
            self.head().heartbeat_ns.store(now_ns(), Relaxed);
        }
        let is_free =
            self.ring.as_ref().and_then(|ring| ring.reading.as_ref()).is_none_or(|r| r.pending.is_none());
        is_new || (is_free && std::mem::take(&mut self.is_missed))
    }

    fn texture(&self, (width, height): (u32, u32), usage: D3D11_USAGE, misc: i32) -> Result<ID3D11Texture2D> {
        let is_copy = usage == D3D11_USAGE_STAGING;
        let bind = D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE;
        let description = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: usage,
            BindFlags: if is_copy { 0 } else { bind.0 as u32 },
            CPUAccessFlags: if is_copy { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
            MiscFlags: misc as u32,
        };
        let mut texture = None;
        // SAFETY: valid arguments
        unsafe { self.device.CreateTexture2D(&description, None, Some(&mut texture))? };
        texture.ok_or_else(failed)
    }

    fn target(&self, texture: &ID3D11Texture2D) -> Result<ID3D11RenderTargetView> {
        let mut target = None;
        // SAFETY: valid arguments
        unsafe { self.device.CreateRenderTargetView(texture, None, Some(&mut target))? };
        target.ok_or_else(failed)
    }

    fn shared(&self, size: (u32, u32), slot: usize) -> Result<Shared> {
        let kind = D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX;
        let texture = self.texture(size, D3D11_USAGE_DEFAULT, kind.0)?;
        let name = format!("{NAME}Texture.{}.{}.{slot}", std::process::id(), self.number);
        let attributes = self.security.attributes();
        // SAFETY: valid arguments; the handle is new and ours
        let handle = unsafe {
            let resource = texture.cast::<IDXGIResource1>()?;
            let handle =
                resource.CreateSharedHandle(Some(&attributes), GENERIC_ALL.0, &HSTRING::from(name))?;
            OwnedHandle::from_raw_handle(handle.0)
        };
        Ok(Shared { mutex: texture.cast()?, target: self.target(&texture)?, _handle: handle })
    }

    fn reading(&self, size: (u32, u32)) -> Result<Reading> {
        let texture = self.texture(size, D3D11_USAGE_DEFAULT, 0)?;
        let bytes = 4 * size.0 as usize * size.1 as usize * slots(size);
        let name = format!("{NAME}Pixels.{}.{}", std::process::id(), self.number);
        Ok(Reading {
            target: self.target(&texture)?,
            copy: self.texture(size, D3D11_USAGE_STAGING, 0)?,
            pixels: Mapping::new(&name, bytes, &self.security)?,
            texture,
            pending: None,
        })
    }

    /// What this way needs for pictures of this size.
    fn prepare(&mut self, size: (u32, u32), way: usize) -> Result<()> {
        if self.ring.as_ref().is_none_or(|ring| ring.size != size) {
            self.forget();
            self.number = self.number.wrapping_add(1);
            self.ring = Some(Ring { size, textures: Vec::new(), reading: None });
            let head = self.head();
            head.change.fetch_add(1, AcqRel);
            head.ring.store(self.number, Relaxed);
            head.width.store(size.0, Relaxed);
            head.height.store(size.1, Relaxed);
            head.slots.store(slots(size) as u32, Relaxed);
            head.change.fetch_add(1, Release);
        }
        let has = |ring: &Ring| if way == 0 { !ring.textures.is_empty() } else { ring.reading.is_some() };
        if self.ring.as_ref().is_some_and(has) {
            return Ok(());
        }
        if way == 0 {
            let textures: Result<Vec<Shared>> =
                (0..slots(size)).map(|slot| self.shared(size, slot)).collect();
            let textures = textures?;
            self.ring.as_mut().map(|ring| ring.textures = textures).ok_or_else(failed)
        } else {
            let reading = Some(self.reading(size)?);
            self.ring.as_mut().map(|ring| ring.reading = reading).ok_or_else(failed)
        }
    }

    /// One picture, if anybody looks. `due`: when it's to be seen, on the clock of [`now_ns`]. `draw` draws it.
    pub fn write(
        &mut self,
        size: (u32, u32),
        due: i64,
        draw: impl Fn(&ID3D11RenderTargetView),
    ) -> Result<()> {
        let looks = self.looks();
        let is_possible = |side| (1..=MAX_SIDE).contains(&side);
        if !(is_possible(size.0) && is_possible(size.1)) || size.0 * size.1 > MAX_DOTS {
            return Ok(());
        }
        let now = now_ns();
        let due = if due.abs_diff(now) < MAX_AHEAD as u64 { due } else { now };
        // (a picture that is given again isn't due before the one it follows)
        let due = if self.last_due - now < MAX_AHEAD { due.max(self.last_due) } else { due };
        self.last_due = due;
        self.is_missed = false;
        for way in (0..2).filter(|way| looks[*way]) {
            let result = self.prepare(size, way).and_then(|()| match way {
                0 => self.write_texture(due, &draw),
                _ => self.start_reading(due, &draw),
            });
            if let Err(e) = result {
                self.forget();
                self.failures += u32::from(way == 0);
                if self.has_failed() {
                    // (as if it were another graphics card: the source takes the other way then)
                    self.head().adapter.store(0, Release);
                }
                return Err(e);
            }
            if way == 0 {
                self.failures = 0;
            }
            self.head().heartbeat_ns.store(now, Relaxed);
            self.head().flags.store(SHOWN, Release);
        }
        Ok(())
    }

    fn write_texture(&mut self, due: i64, draw: &impl Fn(&ID3D11RenderTargetView)) -> Result<()> {
        let ring = self.ring.as_ref().ok_or_else(failed)?;
        let way = &self.head().way[0];
        let seq = way.write_seq.load(Relaxed);
        let at = seq.rem_euclid(ring.textures.len() as i64) as usize;
        let shared = &ring.textures[at];
        // (the call of the crate takes "not now" for a success)
        // SAFETY: the object lives, and the call has no requirements
        let got = unsafe { (shared.mutex.vtable().AcquireSync)(shared.mutex.as_raw(), 0, 0) };
        if got.0 == WAIT_TIMEOUT.0 as i32 {
            // OBS copies it at this moment: it gets the next one
            self.is_missed = true;
            return Ok(());
        }
        if got != S_OK {
            // OBS has ended in the middle of it, or the card is gone
            return Err(Error::from_hresult(if got.is_err() { got } else { E_FAIL }));
        }
        let slot = &way.slot[at];
        slot.seq.store(WRITING, Relaxed);
        fence(Release);
        draw(&shared.target);
        slot.due_ns.store(due, Relaxed);
        // SAFETY: it was acquired above
        unsafe { shared.mutex.ReleaseSync(0)? };
        slot.seq.store(seq, Release);
        way.write_seq.store(seq + 1, Release);
        Ok(())
    }

    fn start_reading(&mut self, due: i64, draw: &impl Fn(&ID3D11RenderTargetView)) -> Result<()> {
        // (one at a time: one that comes too early has to wait)
        self.read_back()?;
        let is_busy =
            self.ring.as_ref().and_then(|ring| ring.reading.as_ref()).is_some_and(|r| r.pending.is_some());
        self.is_missed |= is_busy;
        let Some(reading) = self.ring.as_mut().and_then(|ring| ring.reading.as_mut()) else { return Ok(()) };
        if reading.pending.is_none() {
            draw(&reading.target);
            // SAFETY: the two textures are alike
            unsafe {
                self.context.CopyResource(&reading.copy, &reading.texture);
                self.context.Flush();
            }
            reading.pending = Some(due);
        }
        Ok(())
    }

    /// Takes the pending picture into the memory, if the graphics card is done with it.
    fn read_back(&mut self) -> Result<()> {
        let Some(ring) = &mut self.ring else { return Ok(()) };
        let (width, height) = (ring.size.0 as usize, ring.size.1 as usize);
        let count = slots(ring.size);
        let Some(reading) = &mut ring.reading else { return Ok(()) };
        let Some(due) = reading.pending else { return Ok(()) };
        let mut map = D3D11_MAPPED_SUBRESOURCE::default();
        let flags = D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32;
        // SAFETY: a texture for the processor; an error if the graphics card still writes to it
        match unsafe { self.context.Map(&reading.copy, 0, D3D11_MAP_READ, flags, Some(&mut map)) } {
            Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => return Ok(()),
            result => result?,
        }
        reading.pending = None;
        // SAFETY: see `head`
        let way = unsafe { &self.header.view.cast::<Header>().as_ref().way[1] };
        let seq = way.write_seq.load(Relaxed);
        let at = seq.rem_euclid(count as i64) as usize;
        let slot = &way.slot[at];
        slot.seq.store(WRITING, Relaxed);
        fence(Release);
        // SAFETY: the memory has `count` pictures of this size, the texture as many rows, each of at least
        // that many bytes; readers check the number after they have copied
        unsafe {
            let to = reading.pixels.view.as_ptr().add(at * 4 * width * height);
            for row in 0..height {
                let from = map.pData.cast::<u8>().add(row * map.RowPitch as usize);
                std::ptr::copy_nonoverlapping(from, to.add(row * 4 * width), 4 * width);
            }
            self.context.Unmap(&reading.copy, 0);
        }
        slot.due_ns.store(due, Relaxed);
        slot.seq.store(seq, Release);
        way.write_seq.store(seq + 1, Release);
        Ok(())
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.head().flags.store(0, Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::create_device;
    use std::time::{Duration, Instant};

    /// As the plugin does it.
    fn look(share: &Share, way: usize) {
        share.head().way[way].looks.store(now_ns(), Relaxed);
    }

    fn clear(context: &ID3D11DeviceContext, target: &ID3D11RenderTargetView, light: f32) {
        // SAFETY: a call with valid arguments
        unsafe { context.ClearRenderTargetView(target, &[light, 0., 0., 1.]) };
    }

    #[test]
    fn only_for_somebody_who_looks() {
        let (device, _) = create_device().unwrap();
        let mut share = Share::with_name(&device, "Local\\TaplineVideo.test1").unwrap();
        share.begin("abc");
        share.write((64, 32), now_ns(), |_| panic!("nobody looks")).unwrap();
        assert_eq!(share.head().flags.load(Relaxed), 0);
        assert!(!share.poll());
        look(&share, 1);
        assert!(share.poll() && !share.poll());
        // a time that makes no sense
        let context = share.context.clone();
        share.write((64, 32), 5, |target| clear(&context, target, 1.)).unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while share.head().way[1].write_seq.load(Relaxed) == 0 && Instant::now() < end {
            share.poll();
            std::thread::sleep(Duration::from_millis(5));
        }
        let slot = &share.head().way[1].slot[0];
        assert_eq!(slot.seq.load(Relaxed), 0);
        assert!(now_ns() - slot.due_ns.load(Relaxed) < 10 * SECOND);
        let ring = share.ring.as_ref().unwrap();
        // SAFETY: the memory is there, with this size
        let bytes = unsafe {
            std::slice::from_raw_parts(ring.reading.as_ref().unwrap().pixels.view.as_ptr(), 4 * 64 * 32)
        };
        assert!(bytes.chunks(4).all(|dot| dot == [0, 0, 255, 255]), "{:?}", &bytes[..8]);
        assert_eq!(share.head().flags.load(Relaxed), SHOWN);
        share.end();
        assert_eq!((share.head().flags.load(Relaxed), slot_of(&share)), (0, WRITING));
    }

    fn slot_of(share: &Share) -> i64 {
        share.head().way[1].slot[0].seq.load(Relaxed)
    }

    #[test]
    fn textures_for_others() {
        let (device, _) = create_device().unwrap();
        let mut share = Share::with_name(&device, "Local\\TaplineVideo.test2").unwrap();
        let context = share.context.clone();
        look(&share, 0);
        share.begin("abc");
        for i in 0..20 {
            share.write((64, 32), now_ns(), |target| clear(&context, target, i as f32 / 20.)).unwrap();
        }
        let head = share.head();
        assert_eq!((head.way[0].write_seq.load(Relaxed), head.slots.load(Relaxed)), (20, 8));
        assert_eq!(head.way[0].slot[19 % 8].seq.load(Relaxed), 19);
        assert_eq!((head.width.load(Relaxed), head.height.load(Relaxed)), (64, 32));
        // another device opens it by its name
        let (other, _) = create_device().unwrap();
        let other: ID3D11Device1 = other.cast().unwrap();
        let ring = share.number;
        let name = |slot| HSTRING::from(format!("{NAME}Texture.{}.{ring}.{slot}", std::process::id()));
        let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
        // SAFETY: valid arguments
        let texture: Result<ID3D11Texture2D> = unsafe { other.OpenSharedResourceByName(&name(3), access) };
        let texture = texture.unwrap();
        // while it's taken, the picture is left out, and nobody waits
        let mutex: IDXGIKeyedMutex = texture.cast().unwrap();
        // SAFETY: calls without requirements
        unsafe { mutex.AcquireSync(0, 1000).unwrap() };
        while share.head().way[0].write_seq.load(Relaxed) % 8 != 3 {
            share.write((64, 32), now_ns(), |target| clear(&context, target, 0.)).unwrap();
        }
        let before = share.head().way[0].write_seq.load(Relaxed);
        share.write((64, 32), now_ns(), |_| panic!("it's taken")).unwrap();
        assert_eq!(share.head().way[0].write_seq.load(Relaxed), before);
        // SAFETY: it was acquired above
        unsafe { mutex.ReleaseSync(0).unwrap() };
        // another size is another ring
        share.write((32, 64), now_ns(), |target| clear(&context, target, 0.)).unwrap();
        assert_eq!(share.head().ring.load(Relaxed), ring + 1);
        // SAFETY: valid arguments
        let old: Result<ID3D11Texture2D> = unsafe { other.OpenSharedResourceByName(&name(0), access) };
        assert!(old.is_err(), "the names of the old ring are gone");
    }
}
