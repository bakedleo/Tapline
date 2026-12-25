//! Black bars that belong to the picture: a phone that plays an upright video while it's mirrored may send
//! a wide picture with the video in the middle of it. The window is to have the shape of the video.
//!
//! A phone is dark in places all the time, so this is careful: only the pictures of a television, only bars
//! on both sides that are alike, and only next to an edge that is lit for much of its length.

use std::time::{Duration, Instant};
use windows::Win32::Foundation::RECT;

/// Of a column or a row, from 0 to 255.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Line {
    /// its brightest place
    pub brightest: u8,
    /// how much of it is lit: brighter than [`DARK`]
    pub lit: u8,
}

/// What there is of a picture, column by column and row by row.
#[derive(Clone, Debug, Default)]
pub struct Profile {
    pub columns: Vec<Line>,
    pub rows: Vec<Line>,
}

/// Black, with what a codec makes of it.
pub const DARK: u8 = 14;
/// Something is in the bars.
const BRIGHT: u8 = 28;
/// So much of an edge is lit.
const EDGE: u8 = 100;
/// An edge may be this soft, in pixels, and the two bars that different.
const SOFT: usize = 8;
/// A bar takes at least this part.
const MIN_BAR: usize = 25;
/// So many looks in a row see the same.
const STEADY: u32 = 4;
/// After something was in the bars, longer each time.
const FIRST_PAUSE: Duration = Duration::from_millis(500);
const MAX_PAUSE: Duration = Duration::from_secs(8);

type Size = (u32, u32);

pub struct Bars {
    size: Size,
    /// what the sender says about it; it's only believed if the rest is black
    told: Option<RECT>,
    found: Option<RECT>,
    /// what the last looks saw, and how many of them
    seen: Option<(RECT, u32)>,
    pause: Duration,
    begin: Option<Instant>,
}

/// The part between two bars. Some(None): there are no bars. None: it can't be said.
fn between(lines: &[Line]) -> Option<Option<(usize, usize)>> {
    let first = lines.iter().position(|line| line.brightest > DARK)?;
    let last = lines.iter().rposition(|line| line.brightest > DARK)? + 1;
    let (before, after) = (first, lines.len() - last);
    let least = lines.len() / MIN_BAR;
    // (one side only: something is dark there)
    if (before < least && after < least) || before.abs_diff(after) > SOFT {
        return Some(None);
    }
    let is_edge = |line: &Line| line.lit >= EDGE;
    let from = lines[first..last].iter().take(SOFT).position(is_edge)?;
    let to = lines[first..last].iter().rev().take(SOFT).position(is_edge)?;
    // (the colours have half as many places)
    let (from, to) = ((first + from).next_multiple_of(2), (last - to) & !1);
    (from < to).then_some(Some((from, to)))
}

fn is_near(a: &RECT, b: &RECT) -> bool {
    [(a.left, b.left), (a.top, b.top), (a.right, b.right), (a.bottom, b.bottom)]
        .iter()
        .all(|(a, b)| a.abs_diff(*b) <= 2)
}

/// Whether nothing is outside of this part.
fn is_dark_around(profile: &Profile, part: &RECT, limit: u8) -> bool {
    let is_dark = |lines: &[Line], from: i32, to: i32| {
        let (from, to) = ((from.max(0) as usize).saturating_sub(SOFT), to.max(0) as usize + SOFT);
        lines.iter().enumerate().all(|(at, line)| (from..to).contains(&at) || line.brightest <= limit)
    };
    is_dark(&profile.columns, part.left, part.right) && is_dark(&profile.rows, part.top, part.bottom)
}

impl Bars {
    /// `told`: left, top, width and height of the part with something in it, as the sender says.
    pub fn new(size: Size, told: [u32; 4]) -> Self {
        let [left, top, width, height] = told.map(u64::from);
        let (right, bottom) = (left + width, top + height);
        let (wide, high) = (u64::from(size.0), u64::from(size.1));
        let is_inside = width >= 16 && height >= 16 && right <= wide && bottom <= high;
        let is_less = (wide - width.min(wide)) * MIN_BAR as u64 > wide
            || (high - height.min(high)) * MIN_BAR as u64 > high;
        let part = RECT { left: left as i32, top: top as i32, right: right as i32, bottom: bottom as i32 };
        Self {
            size,
            told: (is_inside && is_less).then_some(part),
            found: None,
            seen: None,
            pause: FIRST_PAUSE,
            begin: None,
        }
    }

    /// Whether this can be such a picture: a wide one of 16 to 9. That of a phone itself has the shape of its
    /// screen, and stays as it is.
    pub fn is_possible(&self) -> bool {
        let (width, height) = (f64::from(self.size.0), f64::from(self.size.1.max(1)));
        self.told.is_some() || (width >= 320. && (width / height / (16. / 9.) - 1.).abs() < 0.02)
    }

    /// The part to show, if it's another one from now on.
    pub fn look(&mut self, profile: &Profile, now: Instant) -> Option<Option<RECT>> {
        if (profile.columns.len(), profile.rows.len()) != (self.size.0 as usize, self.size.1 as usize) {
            return None;
        }
        if let Some(found) = &self.found {
            // (a dark scene changes nothing)
            if is_dark_around(profile, found, BRIGHT) {
                return None;
            }
            self.found = None;
            self.told = None;
            self.seen = None;
            self.begin = Some(now + self.pause);
            self.pause = (self.pause * 2).min(MAX_PAUSE);
            return Some(None);
        }
        if self.begin.is_some_and(|begin| now < begin) {
            return None;
        }
        if let Some(told) = self.told.filter(|told| is_dark_around(profile, told, DARK)) {
            self.found = Some(told);
            return Some(self.found);
        }
        let part = between(&profile.columns).zip(between(&profile.rows));
        let part = part.filter(|(across, down)| across.is_some() || down.is_some()).map(|(across, down)| {
            let (left, right) = across.unwrap_or((0, profile.columns.len()));
            let (top, bottom) = down.unwrap_or((0, profile.rows.len()));
            RECT { left: left as i32, top: top as i32, right: right as i32, bottom: bottom as i32 }
        });
        self.seen = part.map(|part| match self.seen {
            Some((before, count)) if is_near(&before, &part) => (before, count + 1),
            _ => (part, 1),
        });
        let (part, count) = self.seen?;
        if count < STEADY {
            return None;
        }
        self.found = Some(part);
        Some(self.found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Size = (1920, 1080);
    const UPRIGHT: RECT = RECT { left: 656, top: 0, right: 1264, bottom: 1080 };

    /// Lit parts of a black picture: left, top, right, bottom.
    fn picture(parts: &[RECT]) -> Profile {
        let lines = |length: i32, other: i32, side: fn(&RECT) -> (i32, i32, i32)| {
            let line = |at: i32| {
                let hits = parts.iter().map(side).filter(|(from, to, _)| (*from..*to).contains(&at));
                let lit: i32 = hits.map(|(.., across)| across).sum();
                Line { brightest: if lit > 0 { 200 } else { 6 }, lit: (lit * 255 / other).min(255) as u8 }
            };
            (0..length).map(line).collect()
        };
        Profile {
            columns: lines(1920, 1080, |part| (part.left, part.right, part.bottom - part.top)),
            rows: lines(1080, 1920, |part| (part.top, part.bottom, part.right - part.left)),
        }
    }

    /// Looks every 100 ms. What it says, and when.
    fn looks(bars: &mut Bars, now: &mut Instant, profile: &Profile, count: u32) -> Vec<(u32, Option<RECT>)> {
        let look = |i| {
            *now += Duration::from_millis(100);
            bars.look(profile, *now).map(|change| (i, change))
        };
        (0..count).filter_map(look).collect()
    }

    fn part(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT { left, top, right, bottom }
    }

    #[test]
    fn an_upright_video() {
        let (mut bars, mut now) = (Bars::new(SIZE, [0; 4]), Instant::now());
        assert!(bars.is_possible());
        // it begins dark, with a title
        assert!(looks(&mut bars, &mut now, &picture(&[]), 20).is_empty());
        assert!(looks(&mut bars, &mut now, &picture(&[part(800, 500, 1120, 560)]), 20).is_empty());
        let video = picture(&[UPRIGHT]);
        assert_eq!(looks(&mut bars, &mut now, &video, 20), [(3, Some(UPRIGHT))]);
        // a dark scene, and one with a light in the middle
        assert!(looks(&mut bars, &mut now, &picture(&[]), 50).is_empty());
        assert!(looks(&mut bars, &mut now, &picture(&[part(900, 500, 1000, 600)]), 50).is_empty());
        // a button in the bars
        let button = picture(&[UPRIGHT, part(40, 40, 100, 100)]);
        assert_eq!(looks(&mut bars, &mut now, &button, 20), [(0, None)]);
        // it goes again: not at once, and later the next time
        assert_eq!(looks(&mut bars, &mut now, &video, 20), [(3, Some(UPRIGHT))]);
        assert_eq!(looks(&mut bars, &mut now, &button, 1), [(0, None)]);
        assert_eq!(looks(&mut bars, &mut now, &video, 20).len(), 1);
        assert_eq!(looks(&mut bars, &mut now, &button, 1), [(0, None)]);
        let again = looks(&mut bars, &mut now, &video, 40);
        assert!(again.len() == 1 && again[0].0 > 15, "{again:?}");
    }

    #[test]
    fn other_pictures() {
        let mut now = Instant::now();
        let mut find = |parts: &[RECT]| {
            looks(&mut Bars::new(SIZE, [0; 4]), &mut now, &picture(parts), 10)
                .pop()
                .and_then(|(_, part)| part)
        };
        // a whole one, one with the bars of a film, and a small one
        assert_eq!(find(&[part(0, 0, 1920, 1080)]), None);
        assert_eq!(find(&[part(0, 140, 1920, 940)]), Some(part(0, 140, 1920, 940)));
        assert_eq!(find(&[part(480, 270, 1440, 810)]), Some(part(480, 270, 1440, 810)));
        // a film which is dark on one side
        assert_eq!(find(&[part(0, 140, 1700, 940)]), Some(part(0, 140, 1920, 940)));
        // not in the middle, only narrow bars, a narrow thing in the middle of a dark picture
        assert_eq!(find(&[part(100, 0, 708, 1080)]), None);
        assert_eq!(find(&[part(20, 0, 1900, 1080)]), None);
        assert_eq!(find(&[part(660, 400, 1260, 500)]), None);
        // a moving edge
        let mut bars = Bars::new(SIZE, [0; 4]);
        for i in 0..40 {
            let wide = 300 + 6 * (i % 20);
            assert_eq!(bars.look(&picture(&[part(960 - wide, 0, 960 + wide, 1080)]), now), None);
        }
        // the screens of phones
        for size in [(498, 1080), (1080, 498), (0, 0), (160, 90)] {
            assert!(!Bars::new(size, [0; 4]).is_possible());
        }
    }

    #[test]
    fn what_the_sender_says() {
        let mut now = Instant::now();
        let told = [656, 0, 608, 1080];
        // (it doesn't need light)
        let mut bars = Bars::new(SIZE, told);
        assert_eq!(looks(&mut bars, &mut now, &picture(&[]), 5), [(0, Some(UPRIGHT))]);
        // it's wrong, or nonsense
        let whole = picture(&[part(0, 0, 1920, 1080)]);
        assert!(looks(&mut Bars::new(SIZE, told), &mut now, &whole, 9).is_empty());
        for told in
            [[0, 0, 1920, 1080], [1400, 0, 608, 1080], [u32::MAX; 4], [0, 0, 1900, 1080], [5, 5, 0, 0]]
        {
            assert!(Bars::new(SIZE, told).told.is_none(), "{told:?}");
        }
        let mut bars = Bars::new(SIZE, told);
        assert_eq!(bars.look(&Profile::default(), now), None);
    }
}
