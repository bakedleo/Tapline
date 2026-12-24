//! The picture in the tray: the tile of the app icon with a dot for the state at the bottom right. It is
//! drawn for the size Windows shows (16 pixels, or more on a scaled screen), so nothing gets blurred.

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Playing,
    Ready,
    /// The service or the receiver isn't there, or has a problem.
    Stopped,
}

type Color = [f32; 3];

const GREEN: Color = [34.0, 197.0, 94.0];
const TEAL: Color = [13.0, 148.0, 136.0];
const WHITE: Color = [255.0; 3];
/// Around the dot, so that it stands out on every background.
const RING: Color = [17.0, 24.0, 28.0];

impl State {
    const fn color(self) -> Color {
        match self {
            Self::Playing => [74.0, 222.0, 96.0],
            Self::Ready => [176.0, 184.0, 190.0],
            Self::Stopped => [245.0, 158.0, 36.0],
        }
    }
}

// All lengths are for a tile of 16 x 16.
const CORNER: f32 = 3.5;
/// The pulse is bolder than in the app icon, and higher: the dot covers its end.
const PULSE: [(f32, f32); 6] = [(2.2, 7.8), (4.6, 7.8), (6.4, 3.0), (8.8, 11.6), (10.2, 7.8), (13.8, 7.8)];
const PULSE_WIDTH: f32 = 1.7;
const DOT: (f32, f32) = (12.4, 12.4);
const DOT_RADIUS: f32 = 2.75;
const RING_RADIUS: f32 = 3.6;

fn distance(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (abx, aby) = (b.0 - a.0, b.1 - a.1);
    let t = (((p.0 - a.0) * abx + (p.1 - a.1) * aby) / (abx * abx + aby * aby)).clamp(0.0, 1.0);
    (p.0 - a.0 - t * abx).hypot(p.1 - a.1 - t * aby)
}

fn is_in_tile((x, y): (f32, f32)) -> bool {
    let over = |v: f32| (CORNER - v).max(v - (16.0 - CORNER)).max(0.0);
    over(x).hypot(over(y)) <= CORNER
}

/// None: see-through.
fn color_at(p: (f32, f32), state: State) -> Option<Color> {
    let from_dot = (p.0 - DOT.0).hypot(p.1 - DOT.1);
    if from_dot <= DOT_RADIUS {
        return Some(state.color());
    }
    if from_dot <= RING_RADIUS {
        return Some(RING);
    }
    if !is_in_tile(p) {
        return None;
    }
    if PULSE.windows(2).any(|line| distance(p, line[0], line[1]) <= PULSE_WIDTH / 2.0) {
        return Some(WHITE);
    }
    let t = (p.0 + p.1) / 32.0;
    Some(std::array::from_fn(|i| GREEN[i] + (TEAL[i] - GREEN[i]) * t))
}

pub fn picture(size: u32, state: State) -> Image {
    /// Samples per pixel, in both directions.
    const FINE: u32 = 6;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(size, size);
    let scale = 16.0 / (size * FINE) as f32;
    let place = |pixel: u32, sample: u32| ((pixel * FINE + sample) as f32 + 0.5) * scale;
    let places = (0..size).flat_map(|y| (0..size).map(move |x| (x, y)));
    for (pixel, (x, y)) in buffer.make_mut_slice().iter_mut().zip(places) {
        let mut sum = [0.0; 3];
        let mut count = 0.0;
        for sample in 0..FINE * FINE {
            if let Some(color) = color_at((place(x, sample % FINE), place(y, sample / FINE)), state) {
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
    Image::from_rgba8(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_the_state() {
        for size in [16, 20, 24, 32, 48] {
            for state in [State::Playing, State::Ready, State::Stopped] {
                let image = picture(size, state).to_rgba8().unwrap();
                let at = |x: f32, y: f32| {
                    let pixel = |v: f32| (v / 16.0 * size as f32) as usize;
                    image.as_slice()[pixel(y) * size as usize + pixel(x)]
                };
                assert_eq!((image.width(), image.height()), (size, size));
                assert!(at(0.0, 0.0).a < 128, "the corner is round");
                let dot = at(DOT.0, DOT.1);
                assert_eq!([dot.r, dot.g, dot.b].map(f32::from), state.color());
                assert_eq!(dot.a, 255);
            }
        }
    }
}
