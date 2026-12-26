//! The controls over the picture: a [`Scene`] is a list of shapes and text in pixels of the window, and
//! [`Painter`] draws it with Direct2D into a texture, only when it has changed. The renderer lays that
//! texture over each picture. The scene, its look and the symbols are those of Porchlight's camera
//! windows (src/app/overlay.rs, MIT License, Copyright (c) 2026 Porchlight contributors).

use std::cell::RefCell;
use std::collections::HashMap;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_FACTORY_TYPE_MULTI_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Factory,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::IDXGISurface;
use windows_core::{BOOL, HSTRING, Interface, Result, w};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Button {
    Sound,
    OnTop,
    BackToCorner,
    FullScreen,
    Close,
}

pub mod glyph {
    pub const CLOSE: &str = "\u{E8BB}";
    pub const PIN: &str = "\u{E718}";
    pub const VOLUME: &str = "\u{E767}";
    pub const MUTE: &str = "\u{E74F}";
    pub const FULL_SCREEN: &str = "\u{E740}";
    pub const BACK_TO_WINDOW: &str = "\u{E73F}";
    pub const BACK_TO_CORNER: &str = "\u{E90E}";
}

pub const WHITE: u32 = 0xFFFFFF;
pub const BLACK: u32 = 0;

/// Colours (0xRRGGBB, some with an opacity) for the controls: dark and translucent, or light with dark symbols.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colors {
    pub is_dark: bool,
    pub back: (u32, f32),
    pub hot: (u32, f32),
    pub pressed: (u32, f32),
    pub text: u32,
    pub accent: u32,
    pub on_accent: u32,
}

impl Default for Colors {
    fn default() -> Self {
        Self {
            is_dark: true,
            back: (0x272727, 0.55),
            hot: (0x3D3D3D, 0.9),
            pressed: (0x4A4A4A, 1.),
            text: WHITE,
            accent: 0x3ECF97,
            on_accent: 0x10241B,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Font {
    /// the size of the letters in pixels
    pub size: u32,
    pub is_bold: bool,
    pub is_icon: bool,
}

impl Font {
    pub fn text(size: f32, is_bold: bool) -> Self {
        Self { size: size.round().max(6.) as u32, is_bold, is_icon: false }
    }

    pub fn icon(size: f32) -> Self {
        Self { size: size.round().max(6.) as u32, is_bold: false, is_icon: true }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Item {
    Rect {
        rect: RECT,
        radius: i32,
        color: u32,
        opacity: f32,
    },
    /// from the opacity `top` at the top to `bottom` at the bottom
    Shade {
        rect: RECT,
        top: f32,
        bottom: f32,
    },
    /// in the middle of the height; from the left, or in the middle
    Text {
        rect: RECT,
        text: String,
        font: Font,
        color: u32,
        is_centred: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ButtonState {
    pub is_hot: bool,
    pub is_pressed: bool,
    pub is_on: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Scene {
    pub size: (i32, i32),
    /// pixels per 1/96 inch
    pub scale: f32,
    pub colors: Colors,
    pub items: Vec<Item>,
    pub buttons: Vec<(Button, RECT)>,
}

pub fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
    RECT { left, top, right, bottom }
}

impl Scene {
    pub fn new(size: (i32, i32), scale: f32, colors: Colors) -> Self {
        Self { size, scale, colors, items: Vec::new(), buttons: Vec::new() }
    }

    pub fn px(&self, length: f32) -> i32 {
        (length * self.scale).round() as i32
    }

    pub fn fill(&mut self, rect: RECT, radius: i32, (color, opacity): (u32, f32)) {
        self.items.push(Item::Rect { rect, radius, color, opacity });
    }

    pub fn shade(&mut self, rect: RECT, top: f32, bottom: f32) {
        self.items.push(Item::Shade { rect, top, bottom });
    }

    pub fn text(&mut self, rect: RECT, text: &str, font: Font, color: u32, is_centred: bool) {
        self.items.push(Item::Text { rect, text: text.into(), font, color, is_centred });
    }

    pub fn button_at(&self, x: i32, y: i32) -> Option<Button> {
        let is_there =
            |rect: &RECT| (rect.left..rect.right).contains(&x) && (rect.top..rect.bottom).contains(&y);
        self.buttons.iter().find(|(_, rect)| is_there(rect)).map(|(button, _)| *button)
    }

    /// A round one with a symbol.
    pub fn button(&mut self, button: Button, rect: RECT, glyph: &str, state: ButtonState) {
        let colors = self.colors;
        let height = rect.bottom - rect.top;
        let (face, ink) = match state {
            ButtonState { is_on: true, is_hot, .. } => {
                ((colors.accent, if is_hot { 1. } else { 0.92 }), colors.on_accent)
            }
            ButtonState { is_pressed: true, .. } => (colors.pressed, colors.text),
            ButtonState { is_hot: true, .. } => (colors.hot, colors.text),
            _ => (colors.back, colors.text),
        };
        self.fill(rect, height, face);
        self.text(rect, glyph, Font::icon(height as f32 * 0.5), ink, true);
        self.buttons.push((button, rect));
    }
}

/// Fonts and the widths of texts. For one thread.
pub struct Fonts {
    factory: IDWriteFactory,
    icons: HSTRING,
    formats: RefCell<HashMap<Font, IDWriteTextFormat>>,
}

impl Fonts {
    pub fn new() -> Result<Self> {
        // SAFETY: calls with valid arguments
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut fonts = None;
            factory.GetSystemFontCollection(&mut fonts, false)?;
            let (mut index, mut is_there) = (0, BOOL::default());
            if let Some(fonts) = fonts {
                fonts.FindFamilyName(w!("Segoe Fluent Icons"), &mut index, &mut is_there)?;
            }
            // (Windows 10 has the older one)
            let icons = if is_there.as_bool() { "Segoe Fluent Icons" } else { "Segoe MDL2 Assets" };
            Ok(Self { factory, icons: icons.into(), formats: RefCell::default() })
        }
    }

    fn format(&self, font: Font) -> Result<IDWriteTextFormat> {
        if let Some(format) = self.formats.borrow().get(&font) {
            return Ok(format.clone());
        }
        let family = if font.is_icon { self.icons.clone() } else { "Segoe UI".into() };
        let weight = if font.is_bold { DWRITE_FONT_WEIGHT_SEMI_BOLD } else { DWRITE_FONT_WEIGHT_NORMAL };
        // SAFETY: calls with valid arguments
        let format = unsafe {
            let format = self.factory.CreateTextFormat(
                &family,
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font.size as f32,
                w!("en-us"),
            )?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            // what is too long ends with "…"
            let sign = self.factory.CreateEllipsisTrimmingSign(&format)?;
            let trimming =
                DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
            format.SetTrimming(&trimming, &sign)?;
            format
        };
        self.formats.borrow_mut().insert(font, format.clone());
        Ok(format)
    }

    /// In pixels.
    pub fn width(&self, text: &str, font: Font) -> i32 {
        let letters: Vec<u16> = text.encode_utf16().collect();
        let measure = || {
            let mut metrics = DWRITE_TEXT_METRICS::default();
            // SAFETY: calls with valid arguments
            unsafe {
                self.factory
                    .CreateTextLayout(&letters, &self.format(font)?, 1e5, 1e3)?
                    .GetMetrics(&mut metrics)?;
            }
            Ok::<_, windows_core::Error>(metrics.width.ceil() as i32)
        };
        measure().unwrap_or(0)
    }
}

/// Draws scenes. For one thread at a time.
pub struct Painter {
    factory: ID2D1Factory,
    fonts: Fonts,
}

fn float(rect: &RECT) -> D2D_RECT_F {
    D2D_RECT_F {
        left: rect.left as f32,
        top: rect.top as f32,
        right: rect.right as f32,
        bottom: rect.bottom as f32,
    }
}

fn color_of(color: u32, opacity: f32) -> D2D1_COLOR_F {
    let part = |shift: u32| (color >> shift & 0xFF) as f32 / 255.;
    D2D1_COLOR_F { r: part(16), g: part(8), b: part(0), a: opacity }
}

impl Painter {
    pub fn new() -> Result<Self> {
        // SAFETY: a call with valid arguments
        let factory = unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_MULTI_THREADED, None)? };
        Ok(Self { factory, fonts: Fonts::new()? })
    }

    /// Into a texture of the size of the scene, with premultiplied colours.
    pub fn paint(&self, scene: &Scene, texture: &ID3D11Texture2D) -> Result<()> {
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.,
            dpiY: 96.,
            ..Default::default()
        };
        // SAFETY: COM calls with valid arguments, between the begin and the end of the drawing
        unsafe {
            let surface: IDXGISurface = texture.cast()?;
            let target = self.factory.CreateDxgiSurfaceRenderTarget(&surface, &properties)?;
            // (ClearType needs to know what is behind it)
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            target.BeginDraw();
            target.Clear(Some(&color_of(0, 0.)));
            for item in &scene.items {
                match item {
                    Item::Rect { rect, radius, color, opacity } => {
                        let brush = target.CreateSolidColorBrush(&color_of(*color, *opacity), None)?;
                        let most = (rect.right - rect.left).min(rect.bottom - rect.top) / 2;
                        let radius = (*radius).min(most) as f32;
                        let shape = D2D1_ROUNDED_RECT { rect: float(rect), radiusX: radius, radiusY: radius };
                        target.FillRoundedRectangle(&shape, &brush);
                    }
                    Item::Shade { rect, top, bottom } => {
                        let brush = target.CreateSolidColorBrush(&color_of(BLACK, 1.), None)?;
                        let height = (rect.bottom - rect.top).max(1);
                        for row in 0..height {
                            brush.SetOpacity(top + (bottom - top) * (row as f32 + 0.5) / height as f32);
                            let line = RECT { top: rect.top + row, bottom: rect.top + row + 1, ..*rect };
                            target.FillRectangle(&float(&line), &brush);
                        }
                    }
                    Item::Text { rect, text, font, color, is_centred } => {
                        let brush = target.CreateSolidColorBrush(&color_of(*color, 1.), None)?;
                        let format = self.fonts.format(*font)?;
                        let place = if *is_centred {
                            DWRITE_TEXT_ALIGNMENT_CENTER
                        } else {
                            DWRITE_TEXT_ALIGNMENT_LEADING
                        };
                        format.SetTextAlignment(place)?;
                        let letters: Vec<u16> = text.encode_utf16().collect();
                        let place = float(rect);
                        let options = D2D1_DRAW_TEXT_OPTIONS_CLIP;
                        target.DrawText(
                            &letters,
                            &format,
                            &place,
                            &brush,
                            options,
                            DWRITE_MEASURING_MODE_NATURAL,
                        );
                    }
                }
            }
            target.EndDraw(None, None)
        }
    }
}

/// Which of the buttons (width, importance) have room: the least important ones go first. From Porchlight
/// (src/core/layout.rs).
pub fn fit_by_priority(items: &[(i32, u8)], gap: i32, room: i32) -> Vec<usize> {
    let mut keep: Vec<usize> = (0..items.len()).collect();
    let total = |keep: &[usize]| {
        keep.iter().map(|at| items[*at].0).sum::<i32>() + gap * (keep.len() as i32 - 1).max(0)
    };
    while total(&keep) > room {
        let least = (0..keep.len()).min_by_key(|at| (items[keep[*at]].1, usize::MAX - at));
        let Some(least) = least else { break };
        keep.remove(least);
    }
    keep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_least_important_go_first() {
        let items = [(32, 3), (32, 1), (32, 5), (32, 2)];
        assert_eq!(fit_by_priority(&items, 4, 200), [0, 1, 2, 3]);
        assert_eq!(fit_by_priority(&items, 4, 104), [0, 2, 3]);
        assert_eq!(fit_by_priority(&items, 4, 70), [0, 2]);
        assert!(fit_by_priority(&items, 4, 10).is_empty());
    }

    #[test]
    fn finds_buttons() {
        let mut scene = Scene::new((300, 200), 1.5, Colors::default());
        assert_eq!(scene.px(10.), 15);
        scene.button(Button::Close, rect(10, 10, 40, 40), glyph::CLOSE, ButtonState::default());
        assert_eq!((scene.button_at(10, 39), scene.button_at(40, 20)), (Some(Button::Close), None));
    }

    #[test]
    fn measures_text() {
        let fonts = Fonts::new().unwrap();
        let font = Font::text(12., true);
        let (short, long) = (fonts.width("You", font), fonts.width("YouTube", font));
        assert!(0 < short && short < long && long < 100);
    }
}
