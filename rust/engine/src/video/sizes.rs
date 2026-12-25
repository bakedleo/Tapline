//! Which size of a video is loaded. The player of Windows could choose by itself, but it begins with the
//! smallest one, and it takes our waiting for the playback for a slow internet. So we measure how fast the parts
//! come and tell it what to load. How large the window is, or a source in OBS, plays no part.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Less says more about the way to the server than about its speed.
const MIN_SAMPLE: usize = 100_000;
const MAX_SAMPLES: usize = 5;
/// Then the internet may be another one.
const MAX_AGE: Duration = Duration::from_secs(15 * 60);
/// So much more than a size needs has to come: to begin with it, to go up, to stay, and if there is no time.
const BEGIN: f64 = 1.3;
const UP: f64 = 1.5;
const STAY: f64 = 1.1;
const HURRY: f64 = 2.5;
/// Seconds loaded ahead: with more than this nobody has to go down yet, with less it's urgent.
const PLENTY: f64 = 30.;
const SHORT: f64 = 8.;
/// A part is given up after this time at the earliest, in seconds.
const PATIENCE: f64 = 0.7;
/// So long may a part take, even if it's needed at once.
const ALLOWED: f64 = 2.5;

/// How fast the internet is, in bits per second. It stays for the next video.
#[derive(Debug, Default)]
pub struct Speed {
    /// bytes and seconds
    samples: VecDeque<(f64, f64)>,
    last: Option<Instant>,
}

impl Speed {
    pub fn add(&mut self, bytes: usize, seconds: f64) {
        if bytes < MIN_SAMPLE {
            return;
        }
        if self.is_old() {
            self.samples.clear();
        }
        if self.samples.len() >= MAX_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back((bytes as f64, seconds.max(1e-3)));
        self.last = Some(Instant::now());
    }

    fn is_old(&self) -> bool {
        self.last.is_none_or(|last| last.elapsed() > MAX_AGE)
    }

    /// The mean over the last parts, or over the last two if that is less.
    pub fn get(&self) -> Option<f64> {
        let mean = |count: usize| {
            let last = self.samples.iter().rev().take(count);
            let (bytes, seconds) = last.fold((0., 0.), |sum, one| (sum.0 + one.0, sum.1 + one.1));
            bytes * 8. / seconds
        };
        (!self.is_old() && !self.samples.is_empty()).then(|| mean(MAX_SAMPLES).min(mean(2)))
    }
}

/// The sizes of a video, by what they need.
#[derive(Debug)]
pub struct Sizes {
    /// bits per second, the smallest one first
    needs: Vec<u32>,
    current: usize,
}

/// A part on its way.
#[derive(Clone, Copy, Debug)]
pub struct OnTheWay {
    pub bytes: usize,
    /// all of it
    pub size: usize,
    /// since it was asked for
    pub elapsed: f64,
    /// what it plays, in seconds
    pub seconds: f64,
    /// until it's needed, in seconds
    pub ahead: f64,
}

impl Sizes {
    /// Without a known speed it's the largest one: if that is too much, it's noticed during the first part.
    pub fn new(needs: Vec<u32>, speed: Option<f64>) -> Self {
        let mut this = Self { current: needs.len().saturating_sub(1), needs };
        if let Some(speed) = speed {
            this.current = this.fitting(speed, BEGIN);
        }
        this
    }

    pub fn current(&self) -> usize {
        self.current
    }

    fn need(&self, size: usize) -> f64 {
        self.needs.get(size).map_or(0., |need| f64::from(*need))
    }

    fn fitting(&self, speed: f64, factor: f64) -> usize {
        self.needs.iter().rposition(|need| f64::from(*need) * factor <= speed).unwrap_or(0)
    }

    /// After a part has come: why there is another size from now on. `ahead`: seconds loaded in advance.
    pub fn next(&mut self, speed: f64, ahead: f64) -> Option<&'static str> {
        let need = self.need(self.current);
        // (with little in advance a larger part would be given up again)
        let up = self.fitting(speed, if ahead < SHORT { HURRY } else { UP });
        let (size, why) = if up > self.current {
            (up, "it's fast enough")
        } else if need * STAY > speed && ahead < PLENTY {
            (self.fitting(speed, BEGIN), "it's too slow")
        } else if need * BEGIN > speed && ahead < SHORT {
            (self.fitting(speed, UP), "there is little left")
        } else {
            return None;
        };
        (std::mem::replace(&mut self.current, size) != size).then_some(why)
    }

    /// While a part comes: true if it takes too long and a smaller one is chosen instead.
    pub fn gives_up(&mut self, part: OnTheWay) -> bool {
        if part.elapsed < PATIENCE || self.current == 0 {
            return false;
        }
        let speed = part.bytes as f64 * 8. / part.elapsed;
        let rest = part.size.saturating_sub(part.bytes) as f64 * 8. / speed.max(1.);
        if rest <= (part.ahead - 2.).max(ALLOWED) {
            return false;
        }
        let size = self.fitting(speed, if part.ahead < SHORT { HURRY } else { UP });
        // (it begins again: that has to be worth it)
        let is_quicker = self.need(size) * part.seconds / speed.max(1.) < 0.6 * rest;
        if size < self.current && is_quicker {
            self.current = size;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEEDS: [u32; 5] = [450_000, 750_000, 1_250_000, 2_450_000, 4_450_000];

    fn sizes(speed: Option<f64>) -> Sizes {
        Sizes::new(NEEDS.to_vec(), speed)
    }

    #[test]
    fn measures() {
        let mut speed = Speed::default();
        assert_eq!(speed.get(), None);
        // (a part of sound)
        speed.add(80_000, 0.1);
        assert_eq!(speed.get(), None);
        for _ in 0..7 {
            speed.add(1_000_000, 1.);
        }
        assert_eq!(speed.samples.len(), MAX_SAMPLES);
        assert!((speed.get().unwrap() - 8e6).abs() < 1.);
        // slower: soon; faster: slowly
        speed.add(1_000_000, 4.);
        speed.add(1_000_000, 4.);
        assert!((speed.get().unwrap() - 2e6).abs() < 1.);
        speed.add(1_000_000, 0.1);
        assert!(speed.get().unwrap() < 5e6);
        speed.add(1_000_000, 0.);
        assert!(speed.get().unwrap().is_finite());
    }

    #[test]
    fn begins_high() {
        assert_eq!(sizes(None).current(), 4);
        for (speed, size) in [(50e6, 4), (4.5e6, 3), (2e6, 2), (1e6, 1), (1e5, 0), (0., 0)] {
            assert_eq!(sizes(Some(speed)).current(), size, "{speed}");
        }
        let mut none = Sizes::new(Vec::new(), None);
        assert_eq!((none.current(), none.next(1., 0.)), (0, None));
    }

    #[test]
    fn follows_the_speed() {
        let mut sizes = sizes(None);
        // enough; too little, but there is plenty; and then not any more
        assert_eq!(sizes.next(6e6, 5.), None);
        assert_eq!(sizes.next(2e6, 50.), None);
        assert!(sizes.next(2e6, 25.).is_some());
        assert_eq!(sizes.current(), 2);
        // it neither goes up nor down around its limits
        for speed in [1.5e6, 2e6, 3e6, 3.6e6] {
            assert_eq!(sizes.next(speed, 20.), None, "{speed}");
        }
        assert!(sizes.next(1.5e6, 5.).is_some());
        assert_eq!(sizes.current(), 1);
        // up again only when there is time for it
        assert_eq!(sizes.next(2.2e6, 5.), None);
        assert!(sizes.next(2.2e6, 9.).is_some());
        assert!(sizes.next(50e6, 5.).is_some());
        assert_eq!((sizes.current(), sizes.next(50e6, 5.)), (4, None));
    }

    #[test]
    fn gives_a_slow_part_up() {
        let part = |bytes, elapsed, ahead| OnTheWay { bytes, size: 2_700_000, elapsed, seconds: 5., ahead };
        // 2 Mbit/s: too early to say, then clear
        let mut slow = sizes(None);
        assert!(!slow.gives_up(part(125_000, 0.5, 0.)));
        assert!(slow.gives_up(part(250_000, 1., 0.)));
        assert_eq!(slow.current(), 1);
        // the same with a minute in advance
        assert!(!sizes(None).gives_up(part(250_000, 1., 50.)));
        // fast enough; nearly there
        assert!(!sizes(None).gives_up(part(1_500_000, 1., 0.)));
        assert!(!sizes(None).gives_up(part(2_300_000, 9., 0.)));
        // nothing comes at all; there is nothing smaller
        assert!(sizes(None).gives_up(part(0, 3., 0.)));
        assert!(!sizes(Some(0.)).gives_up(part(0, 3., 0.)));
    }
}
