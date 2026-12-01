//! # vibe-gfx — the 2D graphics library of vibeOS
//!
//! Pure computation (no syscalls, no globals, no I/O), `no_std` + `alloc`, zero dependencies.
//! Used by the compositor, the widget toolkit and every GUI application.
//!
//! ## Pixel format
//!
//! Every pixel is a `u32` `0xAARRGGBB` with **premultiplied alpha** (it matches the
//! virtio-gpu `B8G8R8A8` scanout). [`Color`] wraps such a value; build colors from straight
//! RGBA with [`Color::rgba`].
//!
//! ## Main types
//!
//! - Geometry: [`Point`], [`Size`], [`Rect`] (integer, saturating), [`PointF`], and
//!   [`Region`] — a bounded, allocation-free set of damage rectangles.
//! - Pixels: [`Surface`] owns or borrows pixel memory; [`View`] is a read-only image (blit
//!   source); [`Canvas`] is the drawing target with a clip rectangle and an origin, from
//!   [`Surface::canvas`], [`Canvas::new`] over raw memory, or [`Canvas::sub`] for a child area.
//!   All drawing is a `Canvas` method and is clipped — it can never write out of bounds.
//! - Raster ops on `Canvas`: `clear`, `fill_rect`, `blit` ([`BlitMode`]), `blit_scaled`
//!   ([`Filter`]), `hline`/`vline`/`draw_line`, `fill_rounded_rect`/`stroke_rounded_rect`
//!   ([`Radii`]), `fill_circle`/`fill_ellipse`/strokes, `fill_gradient`
//!   ([`LinearGradient`]), `draw_shadow` ([`ShadowMask`], [`ShadowCache`]), `fill_mask`
//!   ([`Mask`]), `fill_path`/`stroke_path` ([`Path`], [`Rasterizer`], [`Transform`]).
//! - Text: [`Font`] (TrueType parser), [`GlyphCache`], [`TextStyle`], and the functions
//!   [`draw_text`], [`measure`], [`elide`], [`draw_text_elided`], and [`draw_glyph`] for grid
//!   renderers that place each glyph themselves.
//!
//! ## Example
//!
//! ```
//! use vibe_gfx::*;
//!
//! // Long-lived state: fonts, glyph cache, shadow cache.
//! let font = Font::from_bytes(include_bytes!("../../../assets/fonts/Lato-Regular.ttf")).unwrap();
//! let mut glyphs = GlyphCache::new(256 * 1024);
//! let mut shadows = ShadowCache::new(4);
//!
//! // A window surface: transparent outside its rounded corners.
//! let mut win = Surface::new(320, 200);
//! {
//!     let mut c = win.canvas();
//!     c.fill_rounded_rect(Rect::new(0, 0, 320, 200), 10.0, Color::rgb(250, 250, 252));
//!     c.fill_rounded_rect(Rect::new(0, 0, 320, 32), Radii::top(10.0), Color::hex(0xE8E8EE));
//!     let title = TextStyle::new(&font, 13.0, Color::hex(0x202024));
//!     let w = measure(&title, "Hello");
//!     let baseline = 16 + title.line_metrics().baseline() / 2;
//!     draw_text(&mut c, &mut glyphs, &title, Point::new(160 - (w / 2.0) as i32, baseline), "Hello");
//! }
//!
//! // Compositing: wallpaper, shadow, then the window, restricted to the damaged area.
//! let mut screen = Surface::new(800, 600);
//! let mut damage = Region::new();
//! damage.add(Rect::new(100, 100, 360, 260));
//! let mut c = screen.canvas();
//! let sky = [GradientStop::new(0.0, Color::hex(0x334466)), GradientStop::new(1.0, Color::hex(0x112233))];
//! for r in damage.iter() {
//!     c.set_clip(*r); // every operation below only touches the damaged pixels
//!     c.fill_gradient(screen_rect(), &LinearGradient::vertical(screen_rect(), &sky));
//!     c.draw_shadow(shadows.get(10.0, 24), Rect::new(120, 128, 320, 200), Color::rgba(0, 0, 0, 90));
//!     c.blit(&win.view(), win.bounds(), Point::new(120, 120), BlitMode::Over);
//! }
//! # fn screen_rect() -> Rect { Rect::new(0, 0, 800, 600) }
//! ```
#![no_std]
#![warn(missing_docs)]
// `!(x > 0.0)` is used on purpose throughout: unlike `x <= 0.0` it is also true for NaN,
// which is how hostile float arguments get rejected.
#![allow(clippy::neg_cmp_op_on_partial_ord)]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod blit;
mod color;
mod font;
mod geom;
mod gradient;
mod mask;
mod math;
mod path;
mod region;
mod shadow;
mod shapes;
mod span;
mod surface;
mod text;

pub use blit::{BlitMode, Filter};
pub use color::{blend_over, mul_alpha, Color};
pub use font::{Font, FontError, GlyphBitmap, GlyphId, GlyphMetrics, LineMetrics, MAX_GLYPH_SIZE};
pub use geom::{Point, PointF, Rect, Size};
pub use gradient::{GradientStop, LinearGradient};
pub use mask::Mask;
pub use path::{Path, Rasterizer, Transform, MAX_MASK_DIM};
pub use region::{Region, REGION_CAPACITY};
pub use shadow::{ShadowCache, ShadowMask};
pub use shapes::Radii;
pub use surface::{Canvas, Surface, View, MAX_DIM};
pub use text::{
    draw_glyph, draw_text, draw_text_at, draw_text_elided, elide, measure, CacheStats, Elided, GlyphCache, TextStyle,
    DEFAULT_TEXT_CONTRAST, SUBPIXEL_STEPS,
};
