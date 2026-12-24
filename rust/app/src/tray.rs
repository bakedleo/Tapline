//! Draws the icon: a tile with a pulse, in the tray with a dot for the state at the bottom right. It is drawn for
//! the size that is shown (16 pixels in the tray, or more on a scaled screen), so nothing gets blurred.

use crate::appearance::{IconStyle, channels};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Playing,
    Ready,
    /// The service or the receiver isn't there, or has a problem.
    Stopped,
}

/// Around the dot, so that it stands out on every background.
const RING: u32 = 0x11181c;

impl State {
    pub const fn color(self) -> u32 {
        match self {
            Self::Playing => 0x4ade60,
            Self::Ready => 0xb0b8be,
            Self::Stopped => 0xf59e24,
        }
    }
}

type Point = (f32, f32);

// All lengths are for a tile of 16 x 16.
const CORNER: f32 = 3.5;
const PULSE: [Point; 6] = [(3.15, 8.3), (5.7, 8.3), (6.8, 4.5), (8.9, 11.5), (10.1, 8.3), (12.85, 8.3)];
const PULSE_WIDTH: f32 = 1.15;
/// Bolder than in the large icon, and higher: the dot covers its end.
const TRAY_PULSE: [Point; 6] = [(2.2, 7.8), (4.6, 7.8), (6.4, 3.0), (8.8, 11.6), (10.2, 7.8), (13.8, 7.8)];
const TRAY_PULSE_WIDTH: f32 = 1.7;
const DOT: Point = (12.4, 12.4);
const DOT_RADIUS: f32 = 2.75;
const RING_RADIUS: f32 = 3.6;

fn distance(p: Point, a: Point, b: Point) -> f32 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let t = (((p.0 - a.0) * abx + (p.1 - a.1) * aby) / (abx * abx + aby * aby)).clamp(0.0, 1.0);
    (p.0 - a.0 - t * abx).hypot(p.1 - a.1 - t * aby)
}

fn is_in_tile((x, y): Point) -> bool {
    let over = |v: f32| (CORNER - v).max(v - (16.0 - CORNER)).max(0.0);
    over(x).hypot(over(y)) <= CORNER
}

/// None: see-through.
fn color_at(p: Point, icon: &IconStyle, state: Option<State>) -> Option<[f32; 3]> {
    let (pulse, width) = if state.is_some() { (TRAY_PULSE, TRAY_PULSE_WIDTH) } else { (PULSE, PULSE_WIDTH) };
    if let Some(state) = state {
        let from_dot = (p.0 - DOT.0).hypot(p.1 - DOT.1);
        if from_dot <= DOT_RADIUS {
            return Some(channels(state.color()));
        }
        if from_dot <= RING_RADIUS {
            return Some(channels(RING));
        }
    }
    if !is_in_tile(p) {
        return None;
    }
    if pulse.windows(2).any(|line| distance(p, line[0], line[1]) <= width / 2.0) {
        return Some(channels(icon.pulse));
    }
    let [from, to] = icon.tile.map(channels);
    let t = (p.0 + p.1) / 32.0;
    Some(std::array::from_fn(|i| from[i] + (to[i] - from[i]) * t))
}

pub fn picture(icon: &IconStyle, size: u32, state: Option<State>) -> Image {
    Image::from_rgba8(pixels(icon, size, state))
}

pub fn pixels(icon: &IconStyle, size: u32, state: Option<State>) -> SharedPixelBuffer<Rgba8Pixel> {
    /// Samples per pixel, in both directions.
    const FINE: u32 = 5;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(size, size);
    let scale = 16.0 / (size * FINE) as f32;
    let place = |pixel: u32, sample: u32| ((pixel * FINE + sample) as f32 + 0.5) * scale;
    let places = (0..size).flat_map(|y| (0..size).map(move |x| (x, y)));
    for (pixel, (x, y)) in buffer.make_mut_slice().iter_mut().zip(places) {
        let mut sum = [0.0; 3];
        let mut count = 0.0;
        for sample in 0..FINE * FINE {
            let p = (place(x, sample % FINE), place(y, sample / FINE));
            if let Some(color) = color_at(p, icon, state) {
                sum = std::array::from_fn(|i| sum[i] + color[i]);
                count += 1.0;
            }
        }
        if count > 0.0 {
            let [r, g, b] = sum.map(|c| (c / count).round() as u8);
            let a = (255.0 * count / (FINE * FINE) as f32).round() as u8;
            *pixel = Rgba8Pixel { r, g, b, a };
        }
    }
    buffer
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::appearance::ICONS;

    #[test]
    fn shows_the_state() {
        for icon in &ICONS {
            for size in [16, 20, 24, 32, 48] {
                for state in [None, Some(State::Playing), Some(State::Ready), Some(State::Stopped)] {
                    let image = picture(icon, size, state).to_rgba8().unwrap();
                    let at = |x: f32, y: f32| {
                        let pixel = |v: f32| (v / 16.0 * size as f32) as usize;
                        image.as_slice()[pixel(y) * size as usize + pixel(x)]
                    };
                    assert_eq!((image.width(), image.height()), (size, size));
                    assert!(at(0.0, 0.0).a < 128, "the corner is round");
                    let dot = at(DOT.0, DOT.1);
                    assert_eq!(dot.a, 255);
                    if let Some(state) = state {
                        assert_eq!([dot.r, dot.g, dot.b].map(f32::from), channels(state.color()));
                    }
                }
            }
        }
    }
}
