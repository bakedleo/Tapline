//! Random and damaged data for everything that comes from the network: nothing may panic, hang or
//! take much memory. Each test runs for a moment; TAPLINE_FUZZ_SECONDS makes it longer (and different
//! each time). TAPLINE_FUZZ_SEED repeats the one in the message of a failure.

use std::time::{Duration, Instant};

pub struct Fuzzer {
    state: u64,
}

impl Fuzzer {
    pub fn next(&mut self) -> u64 {
        // xorshift64*
        self.state ^= self.state >> 12;
        self.state ^= self.state << 25;
        self.state ^= self.state >> 27;
        self.state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, limit: usize) -> usize {
        (self.next() % limit.max(1) as u64) as usize
    }

    pub fn chance(&mut self, one_in: usize) -> bool {
        self.below(one_in) == 0
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    /// Numbers at the borders of all types, and others.
    pub fn number(&mut self) -> u64 {
        let border = 1u64.checked_shl(self.below(65) as u32).unwrap_or(0);
        match self.below(6) {
            0 => border,
            1 => border.wrapping_sub(1),
            2 => border.wrapping_neg(),
            3 => self.below(300) as u64,
            4 => 0,
            _ => self.next(),
        }
    }

    pub fn bytes(&mut self, max: usize) -> Vec<u8> {
        (0..self.below(max + 1)).map(|_| self.next() as u8).collect()
    }

    /// Damages the data at some places.
    pub fn damage(&mut self, data: &mut Vec<u8>) {
        for _ in 0..=self.below(4) {
            let at = self.below(data.len() + 1);
            let end = (at + 1 + self.below(16)).min(data.len());
            match self.below(8) {
                0 => data.truncate(at),
                1 => drop(data.drain(at.min(end)..end)),
                2 => {
                    let part = data[at.min(end)..end].to_vec();
                    data.splice(at..at, part.repeat(1 + self.below(8)));
                }
                3 => {
                    let new = self.bytes(16);
                    data.splice(at..at, new);
                }
                4 => {
                    // a number, in one of the usual sizes
                    let size = 1 << self.below(4);
                    let number = self.number().to_be_bytes();
                    for (to, from) in data.iter_mut().skip(at).zip(&number[8 - size..]) {
                        *to = *from;
                    }
                }
                _ => {
                    if let Some(byte) = data.get_mut(at) {
                        *byte ^= 1 << self.below(8);
                    }
                }
            }
        }
    }

    pub fn damaged(&mut self, data: &[u8]) -> Vec<u8> {
        let mut data = data.to_vec();
        self.damage(&mut data);
        data
    }
}

/// For attempts with connections: Windows keeps the port of each one for a while, and has 16,000 of them.
pub fn spare_ports() {
    if asked_time().is_some() {
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// How long the tests run, if it was asked for.
pub fn asked_time() -> Option<Duration> {
    Some(Duration::from_secs(std::env::var("TAPLINE_FUZZ_SECONDS").ok()?.parse().ok()?))
}

fn given_seed() -> Option<u64> {
    std::env::var("TAPLINE_FUZZ_SEED").ok()?.parse().ok()
}

/// Runs `attempt` again and again.
pub fn fuzz(times: usize, mut attempt: impl FnMut(&mut Fuzzer)) {
    let end = asked_time().map(|time| Instant::now() + time);
    let mut seed = if end.is_some() { getrandom::u64().unwrap() >> 16 } else { 0 };
    let mut times = times as u64;
    if let Some(given) = given_seed() {
        (seed, times) = (given - 1, given);
    }
    let first = seed;
    while end.map_or(seed < times, |end| Instant::now() < end) {
        seed += 1;
        let mut fuzzer = Fuzzer { state: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1 };
        let start = Instant::now();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| attempt(&mut fuzzer)));
        assert!(result.is_ok(), "failed with the seed {seed}");
        assert!(start.elapsed() < Duration::from_secs(15), "seed {seed} took {:?}", start.elapsed());
    }
    if end.is_some() {
        println!("{} attempts", seed - first);
    }
}
