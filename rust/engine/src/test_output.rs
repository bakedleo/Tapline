//! A simulated audio output for the tests: it takes the audio from the pipe in real time, like a
//! device, and notes when each frame is heard.

use crate::airplay2::playback::frames_to_ns;
use crate::clock::local_time_ns;
use crate::output::pipe::AudioPipe;
use crate::session::AudioHost;
use std::io;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering::*};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

pub const RATE: u32 = 44100;
pub const PACKET: u32 = 352;

/// A device with a period of 10 ms and a fixed latency.
pub const PERIOD_FRAMES: usize = 441;
pub const LATENCY_NS: i64 = 25_000_000;

#[derive(Default)]
pub struct Sim {
    /// (when it's heard, sample left, sample right)
    pub heard: Mutex<Vec<(i64, i16, i16)>>,
    pub outputs: AtomicU32,
    pub flushes: AtomicU32,
    pub tapped: AtomicI64,
}

impl Sim {
    /// (heard at, packet number, position in the packet) of the intact frames. A fade or a slipped
    /// frame changes the samples: a frame counts if the next one follows it exactly.
    pub fn heard(&self) -> Vec<(i64, u32, u32)> {
        let heard = self.heard.lock().unwrap();
        let intact = heard.windows(2).filter(|w| {
            let ((_, l, r), (_, next_l, next_r)) = (w[0], w[1]);
            l > 0 && l == next_l && r % 80 == 0 && next_r == r + 80
        });
        intact.map(|w| (w[0].0, w[0].1 as u32 - 1, w[0].2 as u32 / 80)).collect()
    }
}

pub struct SimHost(pub Arc<Sim>);

impl AudioHost for SimHost {
    fn speaker_gain(&self) -> f32 {
        1.
    }
    fn on_pcm(&self, samples: &[f32], _: u32, _: i64) {
        self.0.tapped.fetch_add(samples.len() as i64 / 2, Relaxed);
    }
    fn on_flush(&self) {
        self.0.flushes.fetch_add(1, Relaxed);
    }
    fn play(&self, pipe: Arc<AudioPipe>) -> io::Result<JoinHandle<()>> {
        let sim = self.0.clone();
        sim.outputs.fetch_add(1, Relaxed);
        std::thread::Builder::new().spawn(move || run_device(&sim, &pipe))
    }
}

fn run_device(sim: &Sim, pipe: &AudioPipe) {
    let _timer = crate::clock::TimerResolution::one_ms();
    let mut discards = 0;
    let period_ns = frames_to_ns(PERIOD_FRAMES as i64, RATE);
    let start = local_time_ns();
    // as the real output reports it: behind the period just taken, seen from the middle of it
    pipe.set_output_latency_ns(LATENCY_NS + period_ns / 2);
    for period in 0.. {
        let due = start + period * period_ns;
        while local_time_ns() < due {
            std::thread::sleep(Duration::from_micros(500));
        }
        if pipe.discards() != discards {
            discards = pipe.discards();
            pipe.skip_discarded();
            sim.heard.lock().unwrap().retain(|h| h.0 < due);
        }
        if pipe.is_finished() {
            return;
        }
        let mut data = [0; PERIOD_FRAMES * 4];
        let frames = pipe.read(&mut data);
        let mut heard = sim.heard.lock().unwrap();
        for (i, &[a, b, c, d]) in data[..frames * 4].as_chunks().0.iter().enumerate() {
            let at = due + LATENCY_NS + frames_to_ns(i as i64, RATE);
            heard.push((at, i16::from_le_bytes([a, b]), i16::from_le_bytes([c, d])));
        }
    }
}

/// An uncompressed ALAC frame. The samples tell the timestamp: the number of the packet (left) and
/// the position in it (right).
pub fn alac_frame(timestamp: u32) -> Vec<u8> {
    let mut bits = Vec::new();
    let mut put = |value: u32, n: u32| bits.extend((0..n).rev().map(|i| value >> i & 1 == 1));
    put(1, 3); // stereo
    put(0, 4 + 12);
    put(0, 1 + 2);
    put(1, 1); // not compressed
    for i in 0..PACKET {
        put(timestamp / PACKET % 30000 + 1, 16);
        put(i * 80, 16);
    }
    put(7, 3);
    bits.chunks(8)
        .map(|c| c.iter().enumerate().fold(0, |b, (i, &bit)| b | u8::from(bit) << (7 - i)))
        .collect()
}
