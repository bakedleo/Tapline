//! What floats over the picture while the mouse moves: the name at the top left, a button to close at the
//! top right, the others at the bottom right. The arrangement is that of Porchlight's camera windows
//! (src/app/camview.rs, MIT License, Copyright (c) 2026 Porchlight contributors).

use crate::overlay::{
    BLACK, Button, ButtonState, Colors, Font, Fonts, Scene, WHITE, fit_by_priority, glyph, rect,
};

/// In units of 1/96 inch.
const PAD: f32 = 10.;
const BUTTON: f32 = 34.;
const MIN_BUTTON: i32 = 22;
const BUTTON_GAP: f32 = 6.;
const TOP_SHADE: f32 = 78.;
const BOTTOM_SHADE: f32 = 96.;
const NAME_SIZE: f32 = 13.;
const NAME_HEIGHT: f32 = 28.;
const NAME_PAD: f32 = 12.;

/// Everything that the controls look like now.
#[derive(Clone, Debug, PartialEq)]
pub struct Controls {
    pub size: (i32, i32),
    pub scale: f32,
    pub colors: Colors,
    /// at the top left
    pub name: String,
    pub is_muted: bool,
    pub is_on_top: bool,
    pub is_full: bool,
    /// it isn't in its corner
    pub is_moved: bool,
    pub hot: Option<Button>,
    pub pressed: Option<Button>,
}

impl Controls {
    fn state(&self, button: Button, is_on: bool) -> ButtonState {
        ButtonState { is_hot: self.hot == Some(button), is_pressed: self.pressed == Some(button), is_on }
    }

    /// (button, symbol, whether it's on, importance), from the left to the right.
    fn row(&self) -> Vec<(Button, &'static str, bool, u8)> {
        let mut row = Vec::new();
        if self.is_moved && !self.is_full {
            row.push((Button::BackToCorner, glyph::BACK_TO_CORNER, false, 1));
        }
        let sound = if self.is_muted { glyph::MUTE } else { glyph::VOLUME };
        row.push((Button::Sound, sound, self.is_muted, 4));
        // (in full screen it's always on top)
        if !self.is_full {
            row.push((Button::OnTop, glyph::PIN, self.is_on_top, 2));
        }
        let size = if self.is_full { glyph::BACK_TO_WINDOW } else { glyph::FULL_SCREEN };
        row.push((Button::FullScreen, size, false, 3));
        row
    }

    pub fn scene(&self, fonts: &Fonts) -> Scene {
        let mut scene = Scene::new(self.size, self.scale, self.colors);
        let (width, height) = self.size;
        let pad = scene.px(PAD);
        let side = scene.px(BUTTON).max(MIN_BUTTON);
        let gap = scene.px(BUTTON_GAP);
        scene.shade(rect(0, 0, width, scene.px(TOP_SHADE).min(height / 2)), 0.6, 0.);
        scene.shade(rect(0, height - scene.px(BOTTOM_SHADE).min(height / 2), width, height), 0., 0.7);

        let close = rect(width - pad - side, pad, width - pad, pad + side);
        scene.button(Button::Close, close, glyph::CLOSE, self.state(Button::Close, false));
        let font = Font::text(NAME_SIZE * self.scale, false);
        let (inner, high) = (scene.px(NAME_PAD), scene.px(NAME_HEIGHT));
        let room = close.left - gap - pad - 2 * inner;
        if room > side && !self.name.is_empty() {
            let width = fonts.width(&self.name, font).min(room) + 1;
            // (in the middle of the height of the button)
            let top = pad + (side - high) / 2;
            scene.fill(rect(pad, top, pad + width + 2 * inner, top + high), high, (BLACK, 0.55));
            let name = rect(pad + inner, top, pad + inner + width, top + high);
            scene.text(name, &self.name, font, WHITE, false);
        }

        let row = self.row();
        let sizes: Vec<(i32, u8)> = row.iter().map(|(.., importance)| (side, *importance)).collect();
        let kept = fit_by_priority(&sizes, gap, width - 2 * pad);
        let top = height - pad - side;
        let mut right = width - pad;
        // (a window that is very low has only the upper ones)
        for at in kept.into_iter().rev().filter(|_| top >= close.bottom) {
            let (button, glyph, is_on, _) = row[at];
            scene.button(
                button,
                rect(right - side, top, right, top + side),
                glyph,
                self.state(button, is_on),
            );
            right -= side + gap;
        }
        scene
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controls(size: (i32, i32)) -> Controls {
        Controls {
            size,
            scale: 1.,
            colors: Colors::default(),
            name: "YouTube".into(),
            is_muted: false,
            is_on_top: true,
            is_full: false,
            is_moved: false,
            hot: None,
            pressed: None,
        }
    }

    fn buttons(controls: &Controls) -> Vec<Button> {
        controls.scene(&Fonts::new().unwrap()).buttons.iter().map(|(button, _)| *button).collect()
    }

    #[test]
    fn which_buttons_are_there() {
        use Button::*;
        let mut controls = controls((640, 360));
        assert_eq!(buttons(&controls), [Close, FullScreen, OnTop, Sound]);
        controls.is_moved = true;
        assert_eq!(buttons(&controls), [Close, FullScreen, OnTop, Sound, BackToCorner]);
        controls.is_full = true;
        assert_eq!(buttons(&controls), [Close, FullScreen, Sound]);
        // narrow, low, and next to nothing
        (controls.is_full, controls.size) = (false, (110, 240));
        assert_eq!(buttons(&controls), [Close, FullScreen, Sound]);
        controls.size = (640, 60);
        assert_eq!(buttons(&controls), [Close]);
        controls.size = (1, 1);
        assert_eq!(buttons(&controls), [Close]);
    }

    #[test]
    fn they_are_inside() {
        let fonts = Fonts::new().unwrap();
        for scale in [1., 1.5, 3.] {
            for size in [(640, 360), (166, 360), (1920, 1080)] {
                let size = ((size.0 as f32 * scale) as i32, (size.1 as f32 * scale) as i32);
                let scene = Controls { scale, is_moved: true, ..controls(size) }.scene(&fonts);
                for (button, rect) in &scene.buttons {
                    assert!(rect.left >= 0 && rect.right <= size.0 && rect.bottom <= size.1, "{button:?}");
                    assert_eq!(scene.button_at(rect.left, rect.top), Some(*button));
                }
            }
        }
    }
}
