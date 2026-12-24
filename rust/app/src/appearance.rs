//! Theme, colour scheme and icon, as in Porchlight: each icon has a scheme built on one colour of its own, and
//! "Default" is Tapline's green on neutral greys. Text keeps a contrast of at least 4.5:1.

use crate::app_settings::AppSettings;
use crate::ui::Colors;
use slint::Color;

/// One icon of the pack; the colours are 0xRRGGBB.
#[derive(Debug, PartialEq)]
pub struct IconStyle {
    /// Stored in the settings.
    pub id: &'static str,
    pub name: &'static str,
    /// The tile, from the top left to the bottom right.
    pub tile: [u32; 2],
    pub pulse: u32,
    /// What its colour scheme is built on.
    pub seed: u32,
}

const fn icon(id: &'static str, name: &'static str, tile: [u32; 2], pulse: u32, seed: u32) -> IconStyle {
    IconStyle { id, name, tile, pulse, seed }
}

/// The first is the default. The others have the names and colours of Porchlight's icons, so that the two
/// can be told apart by their shapes, or go together.
pub const ICONS: [IconStyle; 15] = [
    icon("heartbeat", "Heartbeat", [0x22c55e, 0x0d9488], 0xffffff, 0x16a974),
    icon("lagoon", "Lagoon", [0x91fff0, 0x00b7d6], 0x063752, 0x00b7d6),
    icon("sky", "Sky", [0xbceaff, 0x5495ff], 0x102c72, 0x5495ff),
    icon("lilac", "Lilac", [0xe9d3ff, 0xa687ff], 0x3b176f, 0xa687ff),
    icon("orchid", "Orchid", [0xffc0eb, 0xee68ad], 0x611452, 0xee68ad),
    icon("honey", "Honey", [0xfff398, 0xffab31], 0x442509, 0xffab31),
    icon("peach", "Peach", [0xffdb9a, 0xff8066], 0x622337, 0xff8066),
    icon("cherry", "Cherry", [0xff7368, 0xc81746], 0xfff8eb, 0xc81746),
    icon("cobalt", "Cobalt", [0x439cff, 0x1634bd], 0xf6fbff, 0x1634bd),
    icon("evergreen", "Evergreen", [0x119780, 0x02443f], 0xdbffe8, 0x119780),
    icon("firefly", "Firefly", [0x253358, 0x060c1c], 0xffc455, 0xffc455),
    icon("aurora", "Aurora", [0x163e49, 0x04141e], 0x58f9c4, 0x58f9c4),
    icon("ice", "Ice", [0x203d69, 0x060e21], 0x68dfff, 0x68dfff),
    icon("neon", "Neon", [0x382159, 0x100b24], 0xe4b4ff, 0xe4b4ff),
    icon("eclipse", "Eclipse", [0x393b42, 0x090a0e], 0xf4f5fa, 0xd51f46),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Appearance {
    /// None: as Windows.
    pub dark: Option<bool>,
    pub icon: &'static IconStyle,
    /// None: the default one.
    pub scheme: Option<&'static IconStyle>,
    pub match_icon: bool,
}

impl Appearance {
    pub fn new(settings: &AppSettings) -> Self {
        let find = |key| ICONS.iter().find(|icon| icon.id == settings.text(key));
        Self {
            dark: match settings.text("theme") {
                "light" => Some(false),
                "dark" => Some(true),
                _ => None,
            },
            icon: find("icon").unwrap_or(&ICONS[0]),
            scheme: find("scheme"),
            match_icon: settings.is_on("matchIcon"),
        }
    }

    pub fn colors(&self, is_windows_dark: bool) -> Colors {
        self.colors_in(self.dark.unwrap_or(is_windows_dark))
    }

    pub fn colors_in(&self, dark: bool) -> Colors {
        let scheme = if self.match_icon { Some(self.icon) } else { self.scheme };
        colors(scheme.map(|icon| icon.seed), dark)
    }
}

pub fn color(rgb: u32) -> Color {
    let [_, r, g, b] = rgb.to_be_bytes();
    Color::from_rgb_u8(r, g, b)
}

fn colors(seed: Option<u32>, dark: bool) -> Colors {
    let plain = if dark { 0x3ecf97 } else { 0x00875a };
    let seeded = seed.map_or(plain, |seed| accent_of(seed, dark));
    let tint = |base: u32, t: f32| if seed.is_some() { mix(base, seeded, t) } else { base };
    let white_or = |white: u32, black: u32| if dark { black } else { white };
    // the surfaces: page, pane, card, control and the two ends of the flyout
    let page = tint(white_or(0xf9f9f9, 0x272727), 0.06);
    let pane = tint(white_or(0xf3f3f3, 0x202020), 0.08);
    let card = tint(white_or(0xfdfdfd, 0x323232), if dark { 0.08 } else { 0.02 });
    let control = tint(white_or(0xffffff, 0x3b3b3b), if dark { 0.09 } else { 0.0 });
    let flyout_top = if seed.is_some() { tint(white_or(0xffffff, 0x1e1e1e), 0.11) } else { white_or(0xf0f8f4, 0x1c2a24) };
    let flyout_bottom =
        if seed.is_some() { tint(white_or(0xffffff, 0x1e1e1e), 0.05) } else { white_or(0xf8fbf9, 0x1d2220) };
    let flyout_card = if seed.is_some() && dark { tint(0x2e2e2e, 0.09) } else { white_or(0xffffff, 0x28332e) };
    let flyout_line = if seed.is_some() { tint(white_or(0xdcdcdc, 0x3c3c3c), 0.14) } else { white_or(0xd5e2db, 0x36443d) };
    let surfaces = [page, pane, card, control, flyout_top, flyout_bottom, flyout_card];
    let text = white_or(0x1b1b1b, 0xffffff);
    let reads = |color: u32| if seed.is_some() { readable(color, &surfaces, text) } else { color };
    let accent = reads(seeded);
    let on_accent = if seed.is_none() {
        white_or(0xffffff, 0x10241b)
    } else if contrast(0xffffff, accent) >= 4.5 {
        0xffffff
    } else {
        0x101010
    };
    let alpha = |color: Color, alpha: f32| color.with_alpha(alpha);
    Colors {
        dark,
        text: color(text),
        dim: color(reads(tint(white_or(0x5f5f5f, 0xc9c9c9), 0.05))),
        disabled: color(white_or(0xa3a3a3, 0x6f6f6f)),
        accent: color(accent),
        accent_hover: color(if seed.is_some() { mix(accent, 0xffffff, 0.14) } else { white_or(0x1f9f70, 0x5bdcaa) }),
        accent_pressed: color(if seed.is_some() { mix(accent, 0, 0.14) } else { white_or(0x00704a, 0x2fb381) }),
        on_accent: color(on_accent),
        page: color(page),
        pane: color(pane),
        card: color(card),
        line: color(tint(white_or(0xe5e5e5, 0x434343), 0.12)),
        control: color(control),
        control_line: color(tint(white_or(0xd2d2d2, 0x505050), 0.12)),
        hover: if dark { alpha(color(0xffffff), 0.07) } else { alpha(color(0), 0.04) },
        track: color(white_or(0x8a8a8a, 0x9a9a9a)),
        good: color(white_or(0xdff6dd, 0x393d1b)),
        caution: color(white_or(0xfff4ce, 0x433519)),
        caution_text: color(white_or(0x9d5d00, 0xfce100)),
        flyout_top: color(flyout_top),
        flyout_bottom: color(flyout_bottom),
        flyout_card: color(flyout_card),
        flyout_line: color(flyout_line),
        flyout_dim: color(if seed.is_some() {
            reads(tint(white_or(0x606060, 0xa8a8a8), 0.08))
        } else {
            white_or(0x5d6862, 0xa3b0a9)
        }),
    }
}

/// `color` moved toward `toward` until it reads at 4.5:1 on every surface.
fn readable(color: u32, surfaces: &[u32], toward: u32) -> u32 {
    let reads = |color: &u32| surfaces.iter().all(|surface| contrast(*color, *surface) >= 4.5);
    (0..=40).map(|i| mix(color, toward, i as f32 / 40.0)).find(reads).unwrap_or(toward)
}

/// The seed's hue at the lightness Windows 11 uses for controls.
fn accent_of(seed: u32, dark: bool) -> u32 {
    let (lightness, ..) = to_oklch(if dark { 0x60cdff } else { 0x005fb8 });
    let (_, chroma, hue) = to_oklch(seed);
    from_oklch(lightness, chroma, hue)
}

pub fn channels(rgb: u32) -> [f32; 3] {
    [16, 8, 0].map(|shift| ((rgb >> shift) & 0xff) as f32)
}

fn mix(a: u32, b: u32, t: f32) -> u32 {
    let (a, b) = (channels(a), channels(b));
    (0..3).fold(0, |rgb, i| rgb << 8 | (a[i] + (b[i] - a[i]) * t).round() as u32)
}

fn linear(rgb: u32) -> [f32; 3] {
    channels(rgb).map(|value| {
        let v = value / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    })
}

/// WCAG's, from 1 to 21.
fn contrast(a: u32, b: u32) -> f32 {
    let luminance = |rgb| {
        let [r, g, b] = linear(rgb);
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Lightness, chroma and hue as people see them (<https://bottosson.github.io/posts/oklab/>).
fn to_oklch(rgb: u32) -> (f32, f32, f32) {
    let [r, g, b] = linear(rgb);
    let l = (0.412_221_46 * r + 0.536_332_55 * g + 0.051_445_995 * b).cbrt();
    let m = (0.211_903_5 * r + 0.680_699_5 * g + 0.107_396_96 * b).cbrt();
    let s = (0.088_302_46 * r + 0.281_718_85 * g + 0.629_978_7 * b).cbrt();
    let lightness = 0.210_454_26 * l + 0.793_617_8 * m - 0.004_072_047 * s;
    let x = 1.977_998_5 * l - 2.428_592_2 * m + 0.450_593_7 * s;
    let y = 0.025_904_037 * l + 0.782_771_77 * m - 0.808_675_77 * s;
    (lightness, x.hypot(y), y.atan2(x))
}

fn from_oklch(lightness: f32, chroma: f32, hue: f32) -> u32 {
    let (x, y) = (chroma * hue.cos(), chroma * hue.sin());
    let l = (lightness + 0.396_337_78 * x + 0.215_803_76 * y).powi(3);
    let m = (lightness - 0.105_561_346 * x - 0.063_854_17 * y).powi(3);
    let s = (lightness - 0.089_484_18 * x - 1.291_485_5 * y).powi(3);
    let rgb = [
        4.076_741_7 * l - 3.307_711_6 * m + 0.230_969_94 * s,
        -1.268_438 * l + 2.609_757_4 * m - 0.341_319_4 * s,
        -0.004_196_086 * l - 0.703_418_6 * m + 1.707_614_7 * s,
    ];
    rgb.iter().fold(0, |rgb, value| {
        let v = value.clamp(0.0, 1.0);
        let v = if v <= 0.003_130_8 { v * 12.92 } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 };
        rgb << 8 | (v * 255.0).round() as u32
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(color: Color) -> u32 {
        u32::from_be_bytes([0, color.red(), color.green(), color.blue()])
    }

    #[test]
    fn text_reads_in_every_scheme() {
        for scheme in std::iter::once(None).chain(ICONS.iter().map(Some)) {
            for dark in [false, true] {
                let c = colors(scheme.map(|icon| icon.seed), dark);
                let name = scheme.map_or("default", |icon| icon.id);
                for surface in [c.page, c.pane, c.card, c.flyout_top, c.flyout_bottom, c.flyout_card].map(rgb) {
                    for (what, ink) in [("text", c.text), ("dim", c.dim), ("small", c.flyout_dim)] {
                        let found = contrast(rgb(ink), surface);
                        assert!(found >= 4.5, "{name}, dark {dark}: {what} on {surface:06x}: {found:.2}");
                    }
                }
                let button = contrast(rgb(c.on_accent), rgb(c.accent));
                assert!(button >= 4.4, "{name}, dark {dark}: {button:.2} on a button");
            }
        }
    }

    #[test]
    fn settings_choose() {
        let mut settings = AppSettings::load(std::env::temp_dir().join("tapline-no-such-file.json"));
        let look = Appearance::new(&settings);
        assert_eq!((look.dark, look.icon.id, look.scheme, look.match_icon), (None, "heartbeat", None, false));
        assert!(look.colors(true).dark && !look.colors(false).dark);
        let default = look.colors(false);
        settings.set("theme", "dark");
        settings.set("icon", "ice");
        settings.set("scheme", "cherry");
        let look = Appearance::new(&settings);
        assert!(look.colors(false).dark);
        let cherry = look.colors(false);
        assert_eq!(cherry, colors(Some(0xc81746), true));
        settings.set("matchIcon", true);
        assert_ne!(Appearance::new(&settings).colors(false), cherry);
        // of a later version
        settings.set("icon", "?");
        settings.set("scheme", "?");
        settings.set("theme", "?");
        settings.set("matchIcon", false);
        let look = Appearance::new(&settings);
        assert_eq!(look.icon.id, "heartbeat");
        assert_eq!(look.colors(false), default);
    }

    #[test]
    fn hues_stay() {
        for seed in [0x005fb8, 0x60cdff, 0xd51f46, 0x808080] {
            let (lightness, chroma, hue) = to_oklch(seed);
            assert!(contrast(from_oklch(lightness, chroma, hue), seed) < 1.02, "{seed:06x}");
        }
    }
}
