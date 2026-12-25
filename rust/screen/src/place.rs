//! Where the window goes, and how large it is.

use windows::Win32::Foundation::RECT;

/// The window takes at most this part of the height of the screen.
const MAX_HEIGHT: f64 = 0.9;
const MIN_SIDE: f64 = 120.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Corner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
    Centre,
}

/// What somebody at the PC wants.
#[derive(Clone, Debug, PartialEq)]
pub struct Look {
    /// see [`crate::monitors::Monitor`]; empty: the main one
    pub monitor: String,
    pub corner: Corner,
    /// the longer side of the picture, as a part of the width of the screen
    pub size: f64,
    pub is_on_top: bool,
    /// it begins in full screen
    pub is_full: bool,
}

impl Default for Look {
    fn default() -> Self {
        Self {
            monitor: String::new(),
            corner: Corner::BottomRight,
            size: 1. / 3.,
            is_on_top: true,
            is_full: false,
        }
    }
}

pub fn size_of(rect: &RECT) -> (i32, i32) {
    (rect.right - rect.left, rect.bottom - rect.top)
}

/// The longer side for a screen of this width.
pub fn long_side(look: &Look, work: &RECT) -> i32 {
    (f64::from(size_of(work).0) * look.size.clamp(0.1, 1.)) as i32
}

/// The inside of the window for a picture, with this longer side if there is enough room.
pub fn inside(picture: (u32, u32), long_side: i32, work: &RECT) -> (i32, i32) {
    let (width, height) = (f64::from(picture.0.max(1)), f64::from(picture.1.max(1)));
    let (wide, high) = size_of(work);
    let scale = (f64::from(long_side) / width.max(height))
        .max(MIN_SIDE / width.min(height))
        .min(f64::from(wide) / width)
        .min(f64::from(high) * MAX_HEIGHT / height);
    (((width * scale).round() as i32).max(1), ((height * scale).round() as i32).max(1))
}

/// The upper left end of a window of this size in its corner of the screen. `top`: the room to leave above
/// it (on the other sides the window has an invisible edge of its own).
pub fn position(corner: Corner, (width, height): (i32, i32), work: &RECT, top: i32) -> (i32, i32) {
    let (left, right) = (work.left, work.right - width);
    let (upper, lower) = (work.top + top, work.bottom - height);
    let (x, y) = match corner {
        Corner::TopLeft => (left, upper),
        Corner::TopRight => (right, upper),
        Corner::BottomLeft => (left, lower),
        Corner::BottomRight => (right, lower),
        Corner::Centre => (left + (right - left) / 2, work.top + (work.bottom - work.top - height) / 2),
    };
    (x.max(work.left), y.max(work.top))
}

/// The same for a window that gets another size and keeps its corner where it is.
pub fn keep_corner(
    corner: Corner,
    before: &RECT,
    (width, height): (i32, i32),
    work: &RECT,
) -> (i32, i32) {
    let (x, y) = match corner {
        Corner::TopLeft => (before.left, before.top),
        Corner::TopRight => (before.right - width, before.top),
        Corner::BottomLeft => (before.left, before.bottom - height),
        Corner::BottomRight => (before.right - width, before.bottom - height),
        Corner::Centre => {
            ((before.left + before.right - width) / 2, (before.top + before.bottom - height) / 2)
        }
    };
    (x.min(work.right - width).max(work.left), y.min(work.bottom - height).max(work.top))
}

/// Whether two pictures have about the same shape.
pub fn has_same_shape(a: (u32, u32), b: (u32, u32)) -> bool {
    let shape = |(width, height): (u32, u32)| f64::from(width.max(1)) / f64::from(height.max(1));
    (shape(a) / shape(b) - 1.).abs() < 0.03
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORK: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };

    #[test]
    fn sizes() {
        let third = long_side(&Look::default(), &WORK);
        assert_eq!(third, 640);
        // a video, a phone on its side and upright, whatever they have in pixels
        assert_eq!(inside((1920, 1080), third, &WORK), (640, 360));
        assert_eq!(inside((640, 360), third, &WORK), (640, 360));
        assert_eq!(inside((1080, 498), third, &WORK), (640, 295));
        assert_eq!(inside((498, 1080), third, &WORK), (295, 640));
        // the whole width doesn't fit
        assert_eq!(inside((1920, 1080), 1920, &WORK), (1664, 936));
        assert_eq!(inside((498, 1080), 1920, &WORK), (432, 936));
        let odd = inside((0, 0), third, &WORK);
        assert!(odd.0 > 0 && odd.1 > 0);
        let flat = inside((4096, 1), third, &WORK);
        assert!(flat.0 <= 1920 && flat.1 > 0);
    }

    #[test]
    fn corners() {
        // the second screen, to the left of the main one
        let work = RECT { left: -1000, top: 100, right: 0, bottom: 900 };
        let size = (300, 200);
        assert_eq!(position(Corner::TopLeft, size, &work, 8), (-1000, 108));
        assert_eq!(position(Corner::TopRight, size, &work, 8), (-300, 108));
        assert_eq!(position(Corner::BottomLeft, size, &work, 8), (-1000, 700));
        assert_eq!(position(Corner::BottomRight, size, &work, 8), (-300, 700));
        assert_eq!(position(Corner::Centre, size, &work, 8), (-650, 400));
        // larger than the screen: the title bar stays there
        assert_eq!(position(Corner::BottomRight, (2000, 2000), &work, 8), (-1000, 100));
    }

    #[test]
    fn turning_keeps_the_corner() {
        let before = RECT { left: 1265, top: 640, right: 1920, bottom: 1040 };
        let turned = (311, 679);
        assert_eq!(keep_corner(Corner::BottomRight, &before, turned, &WORK), (1609, 361));
        assert_eq!(keep_corner(Corner::TopLeft, &before, turned, &WORK), (1265, 361));
        let before = RECT { left: 100, top: 100, right: 755, bottom: 500 };
        assert_eq!(keep_corner(Corner::TopLeft, &before, turned, &WORK), (100, 100));
        assert_eq!(keep_corner(Corner::Centre, &before, turned, &WORK), (272, 0));
    }

    #[test]
    fn shapes() {
        assert!(has_same_shape((1920, 1080), (640, 360)) && has_same_shape((854, 480), (1280, 720)));
        assert!(!has_same_shape((498, 1080), (1080, 498)) && !has_same_shape((0, 0), (16, 9)));
    }
}
