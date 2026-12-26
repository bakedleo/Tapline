//! The queue between a stream's player and the audio output: a lock-free ring with one writer and
//! one reader, so the render thread never waits for another thread.

use super::format::PcmFormat;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU16, AtomicU32, AtomicU64, Ordering::*};

pub struct AudioPipe {
    format: PcmFormat,
    /// 16 bit words (every frame size is a multiple of it). Relaxed atomics are plain memory
    /// accesses on the hardware, and make sharing the buffer safe without unsafe code.
    words: Box<[AtomicU16]>,
    words_per_frame: usize,
    capacity: u64,
    /// positions in frames since the start; the ring index is the position modulo the capacity
    written: AtomicU64,
    read: AtomicU64,
    /// everything before this position isn't to be played any more
    discarded: AtomicU64,
    discards: AtomicU64,
    closed: AtomicBool,
    reading: AtomicBool,
    gain: AtomicU32,
    output_latency_ns: AtomicI64,
    wanted: AtomicU32,
}

impl AudioPipe {
    /// Holds a second of audio.
    pub fn new(format: PcmFormat) -> Self {
        let words_per_frame = format.frame_bytes() / 2;
        let capacity = format.sample_rate as usize;
        Self {
            format,
            words: (0..capacity * words_per_frame).map(|_| AtomicU16::new(0)).collect(),
            words_per_frame,
            capacity: capacity as u64,
            written: AtomicU64::new(0),
            read: AtomicU64::new(0),
            discarded: AtomicU64::new(0),
            discards: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            reading: AtomicBool::new(false),
            gain: AtomicU32::new(1f32.to_bits()),
            output_latency_ns: AtomicI64::new(0),
            wanted: AtomicU32::new(format.sample_rate / 100),
        }
    }

    pub fn format(&self) -> &PcmFormat {
        &self.format
    }

    fn slots(&self, position: u64) -> impl Iterator<Item = &AtomicU16> {
        let start = (position % self.capacity) as usize * self.words_per_frame;
        self.words[start..].iter().chain(&self.words[..start])
    }

    // --- the writer ---

    /// Appends whole frames as long as there is room; returns how many. Only one thread may write.
    pub fn write(&self, data: &[u8]) -> usize {
        let written = self.written.load(Relaxed);
        let free = self.capacity - (written - self.read.load(Acquire));
        let frames = (data.len() / self.format.frame_bytes()).min(free as usize);
        let (pairs, _) = data[..frames * self.format.frame_bytes()].as_chunks();
        for (slot, &pair) in self.slots(written).zip(pairs) {
            slot.store(u16::from_le_bytes(pair), Relaxed);
        }
        self.written.store(written + frames as u64, Release);
        frames
    }

    /// Frames written and still to be played.
    pub fn queued_frames(&self) -> usize {
        // (the reader's position first: it never passes the writer's)
        let start = self.read.load(Acquire).max(self.discarded.load(Acquire));
        self.written.load(Acquire).saturating_sub(start) as usize
    }

    /// Drops everything which was written but not played yet. The output fades out what its
    /// device still holds. (From any thread.)
    pub fn discard(&self) {
        self.discarded.fetch_max(self.written.load(Acquire), AcqRel);
        self.discards.fetch_add(1, AcqRel);
    }

    /// Nothing more is written: the output ends when it has played the rest.
    pub fn close(&self) {
        self.closed.store(true, Release);
    }

    /// Linear gain the output applies smoothly.
    pub fn set_gain(&self, gain: f32) {
        self.gain.store(gain.to_bits(), Relaxed);
    }

    /// Time from a frame leaving the pipe until it is heard.
    pub fn output_latency_ns(&self) -> i64 {
        self.output_latency_ns.load(Relaxed)
    }

    /// The output has started to take audio.
    pub fn is_being_read(&self) -> bool {
        self.reading.load(Relaxed)
    }

    /// How many frames the output needs to find in the pipe to run without interruptions.
    pub fn wanted_frames(&self) -> usize {
        self.wanted.load(Relaxed) as usize
    }

    // --- the output ---

    pub fn gain(&self) -> f32 {
        f32::from_bits(self.gain.load(Relaxed))
    }

    pub fn set_output_latency_ns(&self, ns: i64) {
        self.output_latency_ns.store(ns, Relaxed);
    }

    pub fn set_wanted_frames(&self, frames: usize) {
        self.wanted.store(frames.min(self.capacity as usize * 3 / 4) as u32, Relaxed);
    }

    pub fn discards(&self) -> u64 {
        self.discards.load(Acquire)
    }

    /// Closed, and everything has been taken.
    pub fn is_finished(&self) -> bool {
        self.closed.load(Acquire) && self.queued_frames() == 0
    }

    /// Skips the discarded audio; to be called when [`Self::discards`] has changed.
    pub fn skip_discarded(&self) {
        let discarded = self.discarded.load(Acquire);
        if discarded > self.read.load(Relaxed) {
            self.read.store(discarded, Release);
        }
    }

    /// Takes up to `out` whole frames; returns how many. Only one thread may read. Nothing is
    /// returned between a discard and [`Self::skip_discarded`].
    pub fn read(&self, out: &mut [u8]) -> usize {
        let read = self.read.load(Relaxed);
        if self.discarded.load(Acquire) > read {
            return 0;
        }
        let available = (self.written.load(Acquire) - read) as usize;
        let frames = (out.len() / self.format.frame_bytes()).min(available);
        let (pairs, _) = out[..frames * self.format.frame_bytes()].as_chunks_mut();
        for (slot, pair) in self.slots(read).zip(pairs) {
            *pair = slot.load(Relaxed).to_le_bytes();
        }
        self.read.store(read + frames as u64, Release);
        if frames > 0 {
            self.reading.store(true, Relaxed);
        }
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::super::format::SampleType;
    use super::*;

    fn pipe(sample: SampleType) -> AudioPipe {
        AudioPipe::new(PcmFormat::stereo(8000, sample))
    }

    #[test]
    fn keeps_order_and_wraps() {
        let pipe = pipe(SampleType::Int24);
        let mut next = (0u8, 0u8);
        let mut out = [0; 6 * 777];
        for _ in 0..50 {
            let data: Vec<u8> = (0..6 * 700).map(|_| (next.0, next.0 = next.0.wrapping_add(7)).0).collect();
            assert_eq!(pipe.write(&data), 700);
            assert_eq!(pipe.queued_frames(), 700);
            assert_eq!(pipe.read(&mut out), 700);
            for &b in &out[..6 * 700] {
                assert_eq!(b, next.1);
                next.1 = next.1.wrapping_add(7);
            }
        }
        assert_eq!(pipe.read(&mut out), 0);
        // full
        assert_eq!(pipe.write(&vec![0; 6 * 9000]), 8000);
        assert_eq!(pipe.write(&[0; 6]), 0);
        // an incomplete frame isn't taken
        assert_eq!(pipe.read(&mut out[..11]), 1);
        assert_eq!(pipe.write(&[0; 11]), 1);
    }

    #[test]
    fn discards_what_was_not_played() {
        let pipe = pipe(SampleType::Int16);
        pipe.write(&[1; 400]);
        pipe.discard();
        assert_eq!((pipe.queued_frames(), pipe.discards()), (0, 1));
        pipe.write(&[2; 40]);
        assert_eq!(pipe.queued_frames(), 10);
        // nothing until the output has noticed
        let mut out = [0; 400];
        assert_eq!(pipe.read(&mut out), 0);
        pipe.skip_discarded();
        assert_eq!(pipe.read(&mut out), 10);
        assert_eq!(out[..40], [2; 40]);

        assert!(!pipe.is_finished());
        pipe.write(&[3; 4]);
        pipe.close();
        assert!(!pipe.is_finished());
        pipe.read(&mut out);
        assert!(pipe.is_finished());
    }

    #[test]
    fn across_threads() {
        let pipe = pipe(SampleType::Int16);
        const TOTAL: u32 = 300_000;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut next = 0u32;
                while next < TOTAL {
                    let end = (next + 97).min(TOTAL);
                    let data: Vec<u8> = (next..end).flat_map(u32::to_le_bytes).collect();
                    next += pipe.write(&data) as u32;
                    if pipe.queued_frames() > 7000 {
                        std::thread::yield_now();
                    }
                }
                pipe.close();
            });
            let mut expected = 0;
            let mut out = [0; 4 * 131];
            while !pipe.is_finished() {
                let n = pipe.read(&mut out);
                for &frame in out[..n * 4].as_chunks().0 {
                    assert_eq!(u32::from_le_bytes(frame), expected);
                    expected += 1;
                }
            }
            assert_eq!(expected, TOTAL);
        });
    }
}
