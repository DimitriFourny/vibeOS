//! A widget the app paints itself: it owns an offscreen surface the app draws into whenever
//! its state changes (see [`Ui::draw_canvas`](crate::Ui::draw_canvas)); window repaints just
//! blit it. Raw input is forwarded to the app as [`CanvasEvent`]s.

use vibe_gfx::{BlitMode, Color, Point, Rect, Surface};

use super::{Action, CanvasEvent, State, WCx, WEvent};
use crate::event::{CursorShape, Key};
use crate::paint::Painter;

pub(crate) struct CanvasWidget {
    pub surface: Surface<'static>,
    pub background: Color,
    pub focusable: bool,
    pub cursor: CursorShape,
    /// Tab goes to the app instead of moving focus (terminals).
    pub tab: bool,
    origin: Point,
}

impl CanvasWidget {
    pub fn new(background: Color) -> CanvasWidget {
        CanvasWidget { surface: Surface::new(0, 0), background, focusable: false, cursor: CursorShape::Default, tab: false, origin: Point::ZERO }
    }

    /// Resizes the backing surface to the new rect; true if the size changed.
    pub fn arranged(&mut self, r: Rect) -> bool {
        self.origin = r.origin();
        if r.size() == self.surface.size() {
            return false;
        }
        self.surface = Surface::new(r.w.max(0), r.h.max(0));
        self.surface.canvas().clear(self.background);
        true
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        let mode = if self.background.is_opaque() { BlitMode::Copy } else { BlitMode::Over };
        p.c.blit(&self.surface.view(), self.surface.bounds(), r.origin(), mode);
        if s.focused && s.ring {
            p.focus_ring(r, p.t.pxf(2.0));
        }
    }

    fn local(&self, p: Point) -> Point {
        Point::new(p.x - self.origin.x, p.y - self.origin.y)
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        let ev = match *e {
            WEvent::Down { pos, button, mods, .. } => CanvasEvent::PointerDown { pos: self.local(pos), button, mods },
            WEvent::Move { pos, captured } => CanvasEvent::PointerMove { pos: self.local(pos), dragging: captured },
            WEvent::Up { pos, button } => CanvasEvent::PointerUp { pos: self.local(pos), button },
            WEvent::Leave => CanvasEvent::PointerLeave,
            WEvent::Scroll { dx, dy } => CanvasEvent::Scroll { dx, dy },
            WEvent::Key { key: Key::Tab, .. } if !self.tab => return false,
            WEvent::Key { key, mods } => CanvasEvent::KeyDown { key, mods },
            WEvent::KeyUp { key, mods } => CanvasEvent::KeyUp { key, mods },
            WEvent::Text(c) => CanvasEvent::Text(c),
            WEvent::Paste(s) => CanvasEvent::Paste(alloc::string::String::from(s)),
            WEvent::Focus(on) => {
                cx.repaint();
                CanvasEvent::Focus(on)
            }
        };
        cx.action(Action::Canvas(ev));
        true
    }
}
