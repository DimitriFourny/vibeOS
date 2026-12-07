//! [`Theme`]: colours, metrics and fonts, with the Femboy OS dark purple theme.
//!
//! The Femboy OS look: deep black surfaces, rich purple accents, soft rounded corners,
//! subtle borders, and a clean dark desktop. There is intentionally no white/light visual theme.

use alloc::boxed::Box;

use vibe_gfx::{Color, Font};

/// The fonts a theme draws with. Fonts are parsed once per process and live forever, hence
/// `'static` (see [`leak_font`]).
#[derive(Clone, Copy)]
pub struct Fonts {
    /// UI text (Lato Regular).
    pub ui: &'static Font<'static>,
    /// Large headings (Lato Light); may be the same as `ui`.
    pub light: &'static Font<'static>,
    /// Monospace (Source Code Pro).
    pub mono: &'static Font<'static>,
}

/// Parses a font from static bytes and leaks it, giving the `&'static Font` a [`Fonts`]
/// needs. Call once per font per process. `None` if the font does not parse.
pub fn leak_font(bytes: &'static [u8]) -> Option<&'static Font<'static>> {
    let f = Font::from_bytes(bytes).ok()?;
    Some(Box::leak(Box::new(f)))
}

/// Every colour the widgets use. All colours are premultiplied [`Color`]s.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    /// Window background.
    pub bg: Color,
    /// Raised panels and cards (group boxes, popups, list background).
    pub surface: Color,
    /// Toolbars and status bars (slightly different from `bg`).
    pub chrome: Color,
    /// Background of text inputs.
    pub input: Color,
    /// Secondary button / neutral control fill.
    pub control: Color,
    /// `control` while hovered.
    pub control_hover: Color,
    /// `control` while pressed.
    pub control_pressed: Color,
    /// Hairline borders and separators.
    pub border: Color,
    /// Borders of inputs and checkboxes.
    pub border_strong: Color,
    /// Primary text.
    pub text: Color,
    /// Secondary text (captions, placeholders, units).
    pub text_dim: Color,
    /// Text of disabled controls.
    pub text_disabled: Color,
    /// The accent (primary buttons, toggles, sliders, focus).
    pub accent: Color,
    /// Accent while hovered.
    pub accent_hover: Color,
    /// Accent while pressed.
    pub accent_pressed: Color,
    /// Text and glyphs drawn on top of the accent.
    pub on_accent: Color,
    /// Soft accent tint: selected rows, selected text background.
    pub accent_soft: Color,
    /// Destructive actions.
    pub danger: Color,
    /// `danger` while hovered.
    pub danger_hover: Color,
    /// Text on `danger`.
    pub on_danger: Color,
    /// Success / positive state.
    pub success: Color,
    /// Warning state.
    pub warning: Color,
    /// Neutral hover tint for rows and icon buttons (translucent).
    pub hover: Color,
    /// Neutral pressed tint (translucent).
    pub pressed: Color,
    /// Popup drop shadow.
    pub shadow: Color,
    /// Scrollbar thumb.
    pub scrollbar: Color,
    /// Tooltip background.
    pub tooltip: Color,
    /// Tooltip text.
    pub on_tooltip: Color,
}

/// The UI scale: an integer percentage, one of [`Scale::STEPS`] (100 = the reference
/// size). Sizes an app gives the toolkit (builder widths, paddings, icon sizes, window sizes)
/// are *logical* units; the toolkit turns them into physical pixels with [`Scale::px`], so
/// layout, damage and painting stay in integer pixels and nothing is ever resampled.
///
/// Rounding rule: [`Scale::px`] rounds half away from zero and never turns a non-zero length
/// into 0. Hairlines (borders, separators, focus-ring gaps) are `px(1)`: 1 px below 150 %,
/// 2 px from 150 % — the same rule as every other length, so a 1-unit line and a 1-unit gap
/// always match. At 200 % every length is exactly doubled; at 100 % everything is unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Scale(u16);

impl Scale {
    /// 100 %.
    pub const ONE: Scale = Scale(100);
    /// The supported percentages.
    pub const STEPS: [u16; 5] = [100, 125, 150, 175, 200];

    /// `percent` if it is one of [`Scale::STEPS`].
    pub const fn new(percent: u16) -> Option<Scale> {
        match percent {
            100 | 125 | 150 | 175 | 200 => Some(Scale(percent)),
            _ => None,
        }
    }

    /// The percentage.
    pub const fn percent(self) -> u16 {
        self.0
    }

    /// True at 100 %.
    pub const fn is_one(self) -> bool {
        self.0 == 100
    }

    /// Logical units to physical pixels (see the type docs for the rounding rule). Huge
    /// values (unbounded sentinels such as `i32::MAX`) are returned unchanged.
    #[inline]
    pub const fn px(self, v: i32) -> i32 {
        if self.0 == 100 || v >= i32::MAX / 4 || v <= i32::MIN / 4 {
            return v;
        }
        let p = self.0 as i64;
        let a = (v as i64).abs() * p;
        let mut r = ((a + 50) / 100) as i32;
        if r == 0 && v != 0 {
            r = 1;
        }
        if v < 0 { -r } else { r }
    }

    /// [`Scale::px`] for fractional lengths (radii, stroke widths, font sizes).
    #[inline]
    pub fn pxf(self, v: f32) -> f32 {
        if self.0 == 100 { v } else { v * self.0 as f32 / 100.0 }
    }

    /// Physical pixels back to logical units (rounded).
    #[inline]
    pub const fn logical(self, v: i32) -> i32 {
        if self.0 == 100 || v >= i32::MAX / 4 || v <= i32::MIN / 4 {
            return v;
        }
        let p = self.0 as i64;
        let a = (v as i64).abs() * 100;
        let r = ((a + p / 2) / p) as i32;
        if v < 0 { -r } else { r }
    }

    /// Width of hairlines: `px(1)`.
    #[inline]
    pub const fn line(self) -> i32 {
        self.px(1)
    }
}

impl Default for Scale {
    fn default() -> Self {
        Scale::ONE
    }
}

/// Visual parameters of the toolkit. Build one with [`Theme::light`] or [`Theme::dark`] and
/// tweak fields freely; apply changes with [`Ui::set_theme`](crate::Ui::set_theme).
///
/// The metric fields are physical pixels at [`Theme::scale`]: [`Theme::light`] /
/// [`Theme::dark`] give the 100 % look and [`Theme::scaled`] derives every metric (font sizes
/// included) for another scale.
#[derive(Clone, Copy)]
pub struct Theme {
    /// True for dark themes (used e.g. to pick shadow strength).
    pub dark: bool,
    /// The UI scale the metrics below are computed for.
    pub scale: Scale,
    /// Colours.
    pub colors: Palette,
    /// Fonts.
    pub fonts: Fonts,
    /// Body text size in pixels (labels, buttons, inputs).
    pub font_size: f32,
    /// Small text size (captions, status bars, list secondary columns).
    pub small_size: f32,
    /// Heading size (section titles).
    pub heading_size: f32,
    /// Title size (page titles, drawn with the light font).
    pub title_size: f32,
    /// Monospace text size.
    pub mono_size: f32,
    /// Corner radius of controls.
    pub radius: f32,
    /// Corner radius of popups and cards.
    pub radius_large: f32,
    /// Height of buttons, text fields, dropdowns and segmented controls.
    pub control_height: i32,
    /// Default list row height.
    pub row_height: i32,
    /// Base spacing unit; containers default to multiples of it.
    pub spacing: i32,
    /// Horizontal padding inside buttons and inputs.
    pub control_padding: i32,
    /// Size of icons inside buttons and rows.
    pub icon_size: i32,
}

/// The vibeOS teal accent (light variant).
pub const ACCENT_LIGHT: Color = Color::hex(0x8B5CF6);
/// The vibeOS teal accent (dark variant).
pub const ACCENT_DARK: Color = Color::hex(0xA78BFA);

impl Theme {
    fn metrics(dark: bool, colors: Palette, fonts: Fonts) -> Theme {
        Theme {
            dark,
            scale: Scale::ONE,
            colors,
            fonts,
            font_size: 14.0,
            small_size: 12.5,
            heading_size: 15.5,
            title_size: 24.0,
            mono_size: 13.0,
            radius: 6.0,
            radius_large: 10.0,
            control_height: 32,
            row_height: 30,
            spacing: 8,
            control_padding: 14,
            icon_size: 16,
        }
    }

    /// This theme at `scale`: every metric is recomputed from the preset's 100 % values
    /// (colours and fonts are kept; set custom metrics after scaling).
    pub fn scaled(self, scale: Scale) -> Theme {
        let mut t = Theme::metrics(self.dark, self.colors, self.fonts);
        t.scale = scale;
        let (p, f) = (|v: i32| scale.px(v), |v: f32| scale.pxf(v));
        t.font_size = f(t.font_size);
        t.small_size = f(t.small_size);
        t.heading_size = f(t.heading_size);
        t.title_size = f(t.title_size);
        t.mono_size = f(t.mono_size);
        t.radius = f(t.radius);
        t.radius_large = f(t.radius_large);
        t.control_height = p(t.control_height);
        t.row_height = p(t.row_height);
        t.spacing = p(t.spacing);
        t.control_padding = p(t.control_padding);
        t.icon_size = p(t.icon_size);
        t
    }

    /// Logical units to physical pixels at this theme's scale ([`Scale::px`]).
    #[inline]
    pub fn px(&self, v: i32) -> i32 {
        self.scale.px(v)
    }

    /// Fractional logical lengths to pixels ([`Scale::pxf`]).
    #[inline]
    pub fn pxf(&self, v: f32) -> f32 {
        self.scale.pxf(v)
    }

    /// Hairline width in pixels ([`Scale::line`]).
    #[inline]
    pub fn line(&self) -> i32 {
        self.scale.line()
    }

    /// The Femboy OS dark-purple preset.
    pub fn light(fonts: Fonts) -> Theme {
        let accent = ACCENT_LIGHT;
        let colors = Palette {
            bg: Color::hex(0x09070D),
            surface: Color::hex(0x100C18),
            chrome: Color::hex(0x0D0A12),
            input: Color::hex(0x0B0910),
            control: Color::hex(0x171022),
            control_hover: Color::hex(0x211631),
            control_pressed: Color::hex(0x2A1B3E),
            border: Color::hex(0x2A2038),
            border_strong: Color::hex(0x4A3766),
            text: Color::hex(0xF5F3FF),
            text_dim: Color::hex(0xA8A3B5),
            text_disabled: Color::hex(0x5F596B),
            accent,
            accent_hover: Color::hex(0xA78BFA),
            accent_pressed: Color::hex(0x7C3AED),
            on_accent: Color::WHITE,
            accent_soft: Color::hex(0x261642),
            danger: Color::hex(0xE0568A),
            danger_hover: Color::hex(0xF06AA0),
            on_danger: Color::WHITE,
            success: Color::hex(0x58C98B),
            warning: Color::hex(0xD9A441),
            hover: Color::rgba(167, 139, 250, 18),
            pressed: Color::rgba(167, 139, 250, 30),
            shadow: Color::rgba(0, 0, 0, 150),
            scrollbar: Color::rgba(167, 139, 250, 100),
            tooltip: Color::hex(0x1B1428),
            on_tooltip: Color::hex(0xF5F3FF),
        };
        Theme::metrics(true, colors, fonts)
    }

    /// The Femboy OS dark-purple preset.
    pub fn dark(fonts: Fonts) -> Theme {
        let colors = Palette {
            bg: Color::hex(0x09070D),
            surface: Color::hex(0x100C18),
            chrome: Color::hex(0x0D0A12),
            input: Color::hex(0x0B0910),
            control: Color::hex(0x171022),
            control_hover: Color::hex(0x211631),
            control_pressed: Color::hex(0x2A1B3E),
            border: Color::hex(0x2A2038),
            border_strong: Color::hex(0x4A3766),
            text: Color::hex(0xF5F3FF),
            text_dim: Color::hex(0xA8A3B5),
            text_disabled: Color::hex(0x5F596B),
            accent: ACCENT_DARK,
            accent_hover: Color::hex(0xC4B5FD),
            accent_pressed: Color::hex(0x8B5CF6),
            on_accent: Color::hex(0x0B0810),
            accent_soft: Color::hex(0x261642),
            danger: Color::hex(0xE0568A),
            danger_hover: Color::hex(0xF06AA0),
            on_danger: Color::hex(0x220912),
            success: Color::hex(0x58C98B),
            warning: Color::hex(0xD9A441),
            hover: Color::rgba(167, 139, 250, 18),
            pressed: Color::rgba(167, 139, 250, 30),
            shadow: Color::rgba(0, 0, 0, 150),
            scrollbar: Color::rgba(167, 139, 250, 100),
            tooltip: Color::hex(0x1B1428),
            on_tooltip: Color::hex(0xF5F3FF),
        };
        Theme::metrics(true, colors, fonts)
    }
}
