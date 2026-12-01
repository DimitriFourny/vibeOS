//! The non-generic engine behind [`Ui`](crate::Ui): the node arena, invalidation, event
//! routing, focus, hover, animations and popups. Layout lives in `layout.rs`, painting in
//! `render.rs`.
//!
//! Keeping all of this free of the app's message type means it is compiled once into the
//! library instead of being monomorphized per app.

use alloc::vec::Vec;

use vibe_gfx::{GlyphCache, Point, Rect, Region, ShadowCache, Size};

use crate::event::{CursorShape, Event, Key, Modifiers, MouseButton, Request};
use crate::icons::IconCache;
use crate::node::{flag, Node, WidgetId, NIL};
use crate::popup::{Popup, Tooltip};
use crate::theme::Theme;
use crate::widgets::{Action, Axis, Kind, Out, Panel, PanelStyle, WCx, WEvent};

/// Counters for tests and benchmarks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Widgets whose paint function ran.
    pub painted: u64,
    /// Widgets (re)positioned by layout.
    pub arranged: u64,
    /// Intrinsic-size computations (cache misses).
    pub measured: u64,
}

const DOUBLE_CLICK_MS: u64 = 400;

/// Glyph cache budget: 256 KiB at 100 %, growing with the glyph area (scale²).
pub(crate) fn glyph_budget(s: crate::Scale) -> usize {
    let p = s.percent() as usize;
    256 * 1024 * p * p / 10_000
}
const TOOLTIP_MS: u64 = 650;
const HOVER_IN_MS: u16 = 110;
const HOVER_OUT_MS: u16 = 180;
/// Frame interval requested while something animates.
pub(crate) const FRAME_MS: u64 = 16;

pub(crate) struct Core {
    pub nodes: Vec<Node>,
    free: Vec<u32>,
    pub root: u32,
    pub theme: Theme,
    pub size: Size,
    pub now: u64,
    pub hovered: u32,
    pub capture: u32,
    capture_button: Option<MouseButton>,
    pub focused: u32,
    /// Focus rings visible (keyboard navigation in progress).
    pub ring: bool,
    /// The window has keyboard focus.
    pub active: bool,
    pub pointer: Option<Point>,
    last_down: (u64, Point, u8, Option<MouseButton>),
    cursor: CursorShape,
    pub popup: Option<Popup>,
    pub tooltip: Option<Tooltip>,
    tip_pending: Option<(u32, u64)>,
    pub damage: Region,
    pub full: bool,
    pub pending: Vec<u32>,
    animating: Vec<u32>,
    blink_next: Option<u64>,
    pub glyphs: GlyphCache,
    pub icons: IconCache,
    pub shadows: ShadowCache,
    pub out: Out,
    pub scratch: Vec<i32>,
    pub stats: Stats,
    /// Unhandled key presses are reported as `Action::Key` (`Ui::on_key` is set).
    pub want_keys: bool,
    /// Root of the modal layer (`NIL` when none): painted over the window, the only part
    /// that gets input (see `modal.rs`).
    pub modal: u32,
    /// Focus to restore when the modal layer closes.
    pub modal_restore: u32,
}

impl Core {
    pub fn new(theme: Theme, size: Size) -> Core {
        let mut root_panel = Panel::new(Axis::Column);
        root_panel.style = PanelStyle::Window;
        let mut c = Core {
            nodes: Vec::new(),
            free: Vec::new(),
            root: 0,
            theme,
            size,
            now: 0,
            hovered: NIL,
            capture: NIL,
            capture_button: None,
            focused: NIL,
            ring: false,
            active: true,
            pointer: None,
            last_down: (0, Point::ZERO, 0, None),
            cursor: CursorShape::Default,
            popup: None,
            tooltip: None,
            tip_pending: None,
            damage: Region::new(),
            full: true,
            pending: Vec::new(),
            animating: Vec::new(),
            blink_next: None,
            glyphs: GlyphCache::new(glyph_budget(theme.scale)),
            icons: IconCache::new(),
            shadows: ShadowCache::new(4),
            out: Out::default(),
            scratch: Vec::new(),
            stats: Stats::default(),
            want_keys: false,
            modal: NIL,
            modal_restore: NIL,
        };
        c.root = c.alloc(Kind::Panel(root_panel));
        c
    }

    // -----------------------------------------------------------------------------------------
    // Tree

    pub fn alloc(&mut self, kind: Kind) -> u32 {
        match self.free.pop() {
            Some(i) => {
                let g = self.nodes[i as usize].generation.wrapping_add(1);
                self.nodes[i as usize] = Node::new(kind, g);
                i
            }
            None => {
                self.nodes.push(Node::new(kind, 1));
                (self.nodes.len() - 1) as u32
            }
        }
    }

    pub fn append(&mut self, parent: u32, child: u32) {
        self.nodes[child as usize].parent = parent;
        self.nodes[parent as usize].children.push(child);
        self.mark_dirty_up(parent as usize);
    }

    pub fn id(&self, i: u32) -> WidgetId {
        match self.nodes.get(i as usize) {
            Some(n) => WidgetId { index: i, generation: n.generation },
            None => WidgetId::NONE,
        }
    }

    /// The node index of a live widget.
    pub fn index(&self, id: WidgetId) -> Option<usize> {
        let n = self.nodes.get(id.index as usize)?;
        (n.alive && n.generation == id.generation).then_some(id.index as usize)
    }

    /// Removes every child of `i` (recursively).
    pub fn clear_children(&mut self, i: usize) {
        self.damage_node_bounds(i);
        let kids = core::mem::take(&mut self.nodes[i].children);
        for c in &kids {
            self.free_subtree(*c);
        }
        let mut kids = kids;
        kids.clear();
        self.nodes[i].children = kids;
        self.mark_dirty_up(i);
    }

    pub(crate) fn free_subtree(&mut self, i: u32) {
        let kids = core::mem::take(&mut self.nodes[i as usize].children);
        for c in kids {
            self.free_subtree(c);
        }
        let n = &mut self.nodes[i as usize];
        n.alive = false;
        n.kind = Kind::Spacer;
        self.free.push(i);
        if self.hovered == i {
            self.hovered = NIL;
        }
        if self.capture == i {
            self.capture = NIL;
        }
        if self.focused == i {
            self.focused = NIL;
            self.blink_next = None;
        }
        if self.popup.as_ref().is_some_and(|p| p.owner == i) {
            self.close_popup(false);
        }
        if self.tip_pending.is_some_and(|(t, _)| t == i) {
            self.tip_pending = None;
        }
        if self.modal == i {
            self.modal = NIL;
        }
        self.animating.retain(|&a| a != i);
    }

    /// True if `i` and all its ancestors are visible.
    pub fn shown(&self, i: usize) -> bool {
        let mut k = i as u32;
        while k != NIL {
            let n = &self.nodes[k as usize];
            if !n.has(flag::VISIBLE) {
                return false;
            }
            k = n.parent;
        }
        true
    }

    /// True if `i` and all its ancestors are enabled.
    pub fn enabled(&self, i: usize) -> bool {
        let mut k = i as u32;
        while k != NIL {
            let n = &self.nodes[k as usize];
            if !n.has(flag::ENABLED) {
                return false;
            }
            k = n.parent;
        }
        true
    }

    pub fn set_visible(&mut self, i: usize, on: bool) {
        if self.nodes[i].has(flag::VISIBLE) == on {
            return;
        }
        if !on {
            self.damage_node_bounds(i);
            if self.focused != NIL && self.is_ancestor(i as u32, self.focused) {
                self.set_focus(NIL, false);
            }
        }
        self.nodes[i].set(flag::VISIBLE, on);
        if on {
            // Its old pixels are gone: make the next arrangement damage its whole area.
            self.nodes[i].flags |= flag::FRESH;
        }
        self.mark_dirty_up(i);
    }

    pub fn set_enabled(&mut self, i: usize, on: bool) {
        if self.nodes[i].has(flag::ENABLED) == on {
            return;
        }
        self.nodes[i].set(flag::ENABLED, on);
        if !on && self.focused != NIL && self.is_ancestor(i as u32, self.focused) {
            self.set_focus(NIL, false);
        }
        self.damage_node_bounds(i);
    }

    fn is_ancestor(&self, a: u32, mut k: u32) -> bool {
        while k != NIL {
            if k == a {
                return true;
            }
            k = self.nodes[k as usize].parent;
        }
        false
    }

    // -----------------------------------------------------------------------------------------
    // Invalidation

    pub fn win_rect(&self) -> Rect {
        Rect::new(0, 0, self.size.w, self.size.h)
    }

    pub fn damage(&mut self, r: Rect) {
        let r = r.intersect(&self.win_rect());
        if !r.is_empty() {
            self.damage.add(r);
        }
    }

    /// Damages what node `i` itself paints.
    pub fn repaint(&mut self, i: usize) {
        let n = &self.nodes[i];
        if n.has(flag::FRESH) || !n.alive {
            return;
        }
        let r = n.paint_rect(crate::node::overdraw(&self.theme));
        self.damage(r);
    }

    fn damage_node_bounds(&mut self, i: usize) {
        let n = &self.nodes[i];
        if !n.has(flag::FRESH) {
            let r = n.bounds;
            self.damage(r);
        }
    }

    /// Marks `i` and its ancestors as needing layout.
    pub fn mark_dirty_up(&mut self, i: usize) {
        let mut k = i as u32;
        let mut first = true;
        while k != NIL {
            let n = &mut self.nodes[k as usize];
            let was = n.has(flag::DIRTY);
            n.flags |= flag::DIRTY;
            n.cache.clear();
            if was && !first {
                break;
            }
            first = false;
            k = n.parent;
        }
    }

    /// The content of leaf `i` changed in a way that may change its size. If its intrinsic
    /// size turns out unchanged, only `i` itself is re-arranged; otherwise its ancestors are
    /// laid out again.
    pub fn relayout(&mut self, i: usize) {
        self.repaint(i);
        let old = self.nodes[i].cache;
        self.nodes[i].cache.clear();
        if old.len > 0 && !self.nodes[i].has(flag::FRESH) {
            let same = old.entries[..old.len as usize].iter().all(|&(a, s)| self.measure(i, a) == s);
            if same {
                self.nodes[i].flags |= flag::DIRTY;
                self.pending.push(i as u32);
                return;
            }
        }
        self.mark_dirty_up(i);
    }

    /// Re-positions the children of `i` (its own size is unchanged), e.g. after scrolling.
    pub fn rearrange(&mut self, i: usize) {
        self.nodes[i].flags |= flag::DIRTY;
        self.pending.push(i as u32);
        self.repaint(i);
    }

    pub fn needs_paint(&self) -> bool {
        self.full
            || !self.damage.is_empty()
            || self.nodes[self.root as usize].has(flag::DIRTY)
            || !self.pending.is_empty()
            || (self.modal != NIL && self.nodes[self.modal as usize].has(flag::DIRTY))
    }

    // -----------------------------------------------------------------------------------------
    // Events

    pub fn handle(&mut self, ev: Event, now: u64) {
        self.now = self.now.max(now);
        self.layout();
        match ev {
            Event::PointerMove(p) | Event::PointerEnter(p) => self.pointer_move(p),
            Event::PointerDown { pos, button, mods } => self.pointer_down(pos, button, mods),
            Event::PointerUp { pos, button } => self.pointer_up(pos, button),
            Event::Scroll { pos, dx, dy } => self.scroll(pos, dx, dy),
            Event::PointerLeave => {
                self.pointer = None;
                if self.capture == NIL {
                    self.set_hover(NIL);
                }
                self.hide_tooltip();
            }
            Event::KeyDown { key, mods } => self.key_down(key, mods),
            Event::KeyUp { key, mods } => {
                if self.focused != NIL && self.popup.is_none() {
                    self.dispatch(self.focused as usize, WEvent::KeyUp { key, mods });
                }
            }
            Event::Text(c) => {
                if self.focused != NIL && self.popup.is_none() && !c.is_control() {
                    self.dispatch(self.focused as usize, WEvent::Text(c));
                }
            }
            Event::Paste(s) => {
                if self.focused != NIL {
                    self.dispatch(self.focused as usize, WEvent::Paste(&s));
                }
            }
            Event::FocusGained | Event::FocusLost => {
                self.active = ev == Event::FocusGained;
                if !self.active {
                    self.hide_tooltip();
                    self.close_popup(false);
                }
                if self.focused != NIL {
                    self.repaint(self.focused as usize);
                    // A focused canvas learns that keyboard input stops/resumes with the window.
                    if matches!(self.nodes[self.focused as usize].kind, Kind::Canvas(_)) {
                        let active = self.active;
                        self.dispatch(self.focused as usize, WEvent::Focus(active));
                    }
                    if let Kind::TextField(f) = &mut self.nodes[self.focused as usize].kind {
                        f.blink_start = self.now;
                    } else if let Kind::TextArea(a) = &mut self.nodes[self.focused as usize].kind {
                        a.blink_start = self.now;
                    }
                }
            }
            Event::Resize(s) => {
                if s != self.size {
                    self.size = Size::new(s.w.max(0), s.h.max(0));
                    self.mark_dirty_up(self.root as usize);
                    if self.modal != NIL {
                        self.mark_dirty_up(self.modal as usize);
                    }
                    self.close_popup(false);
                    self.hide_tooltip();
                }
                self.full = true;
            }
            Event::CloseRequested | Event::Tick => {}
        }
        self.tick();
        self.layout();
    }

    /// Advances animations, blink and tooltip timers to `self.now`.
    fn tick(&mut self) {
        let now = self.now;
        let mut k = 0;
        while k < self.animating.len() {
            let i = self.animating[k] as usize;
            if let Kind::TextArea(a) = &mut self.nodes[i].kind {
                let t = self.theme;
                a.tick(&t);
            }
            self.repaint(i);
            let n = &self.nodes[i];
            if n.alive && (n.hover.running(now) || n.kind.animating(now)) {
                k += 1;
            } else {
                self.animating.swap_remove(k);
            }
        }
        if let Some((i, at)) = self.tip_pending
            && now >= at
        {
            self.tip_pending = None;
            let n = &self.nodes[i as usize];
            if n.alive
                && i == self.hovered
                && let Some(text) = n.tooltip.as_deref()
            {
                let tip = Tooltip::new(&self.theme, text, n.rect, self.size);
                self.damage(tip.paint_bounds());
                self.tooltip = Some(tip);
            }
        }
        self.update_blink();
    }

    fn update_blink(&mut self) {
        let f = self.focused;
        if f == NIL || !self.active {
            self.blink_next = None;
            return;
        }
        if let Some(t) = self.blink_next
            && self.now >= t
        {
            // A text area can fill the window: repaint just its caret.
            match self.nodes[f as usize].kind.blink_rect(&self.theme) {
                Some(r) => {
                    let clip = self.nodes[f as usize].clip;
                    self.damage(r.intersect(&clip));
                }
                None => self.repaint(f as usize),
            }
        }
        self.blink_next = self.nodes[f as usize].kind.blink_deadline(self.now);
    }

    /// When the host must wake the window up next (absolute ms), or `None` if nothing is
    /// scheduled.
    pub fn next_deadline(&self) -> Option<u64> {
        let mut d: Option<u64> = None;
        let mut take = |t: u64| d = Some(d.map_or(t, |x: u64| x.min(t)));
        if !self.animating.is_empty() {
            take(self.now + FRAME_MS);
        }
        if let Some(t) = self.blink_next {
            take(t);
        }
        if let Some((_, t)) = self.tip_pending {
            take(t);
        }
        d
    }

    pub fn start_anim(&mut self, i: usize) {
        let i = i as u32;
        if !self.animating.contains(&i) {
            self.animating.push(i);
        }
    }

    /// Delivers `e` to node `i` and applies the side effects. Returns whether it was handled.
    pub fn dispatch(&mut self, i: usize, e: WEvent<'_>) -> bool {
        if !self.nodes[i].alive {
            return false;
        }
        if !self.enabled(i) && !matches!(e, WEvent::Leave | WEvent::Focus(false)) {
            return false;
        }
        let id = self.id(i as u32);
        self.out.reset();
        let n = &mut self.nodes[i];
        let mut cx = WCx { t: &self.theme, now: self.now, id, rect: n.rect, out: &mut self.out };
        let handled = n.kind.event(&e, &mut cx);
        self.apply_out(i);
        handled
    }

    fn apply_out(&mut self, i: usize) {
        if self.out.repaint {
            self.repaint(i);
        }
        if !self.out.damage.is_empty() {
            let clip = self.nodes[i].clip;
            let d = self.out.damage.clone();
            for r in d.iter() {
                self.damage(r.intersect(&clip));
            }
        }
        if self.out.rearrange {
            self.rearrange(i);
        }
        if self.out.animate {
            self.start_anim(i);
        }
        if let Some(p) = self.out.popup.take() {
            self.open_popup(i as u32, p.entries, p.checked, p.anchor);
        }
        if self.out.reset_blink {
            self.blink_next = None;
            self.update_blink();
        }
        if let Some(r) = self.out.reveal.take() {
            self.reveal(i, r);
        }
    }

    fn update_cursor(&mut self) {
        let k = if self.capture != NIL { self.capture } else { self.hovered };
        let c = if k == NIL { CursorShape::Default } else { self.nodes[k as usize].kind.cursor() };
        if c != self.cursor {
            self.cursor = c;
            self.out.requests.push(Request::SetCursor(c));
        }
    }

    fn set_hover(&mut self, t: u32) {
        if t == self.hovered {
            return;
        }
        let old = self.hovered;
        self.hovered = t;
        let now = self.now;
        if old != NIL {
            let n = &mut self.nodes[old as usize];
            n.set(flag::HOVER, false);
            let anim = n.kind.hoverable() && n.hover.set(0, now, HOVER_OUT_MS);
            if anim {
                self.start_anim(old as usize);
            }
            self.repaint(old as usize);
            self.dispatch(old as usize, WEvent::Leave);
        }
        self.hide_tooltip();
        if t != NIL {
            let enabled = self.enabled(t as usize);
            let n = &mut self.nodes[t as usize];
            n.set(flag::HOVER, true);
            let anim = enabled && n.kind.hoverable() && n.hover.set(255, now, HOVER_IN_MS);
            let tip = n.tooltip.is_some();
            if anim {
                self.start_anim(t as usize);
            }
            if tip && self.capture == NIL {
                self.tip_pending = Some((t, now + TOOLTIP_MS));
            }
            self.repaint(t as usize);
        }
        self.update_cursor();
    }

    /// Forgets hover and capture (the layer under the pointer changed); the next pointer
    /// event re-targets.
    pub(crate) fn pointer_reset(&mut self) {
        self.capture = NIL;
        self.capture_button = None;
        self.set_hover(NIL);
    }

    pub(crate) fn hide_tooltip(&mut self) {
        self.tip_pending = None;
        if let Some(t) = self.tooltip.take() {
            self.damage(t.paint_bounds());
        }
    }

    pub fn hit(&self, p: Point) -> u32 {
        if self.modal != NIL {
            // The modal layer takes every pointer event; its backdrop swallows the rest.
            return self.hit_rec(self.modal as usize, p).unwrap_or(self.modal);
        }
        self.hit_rec(self.root as usize, p).unwrap_or(NIL)
    }

    fn hit_rec(&self, i: usize, p: Point) -> Option<u32> {
        let n = &self.nodes[i];
        if !n.has(flag::VISIBLE) || !n.clip.contains(p) || !n.bounds.contains(p) {
            return None;
        }
        let inside = n.rect.contains(p);
        if inside && n.kind.claims(n.rect, p) {
            return Some(i as u32);
        }
        for &c in n.children.iter().rev() {
            if let Some(h) = self.hit_rec(c as usize, p) {
                return Some(h);
            }
        }
        (inside && n.kind.interactive()).then_some(i as u32)
    }

    fn pointer_move(&mut self, p: Point) {
        self.pointer = Some(p);
        if let Some(pop) = &mut self.popup {
            let h = pop.item_at(p);
            if h.is_some() && h != pop.hovered {
                pop.hovered = h;
                let b = pop.rect;
                self.damage(b);
            }
            return;
        }
        if self.capture != NIL {
            let c = self.capture as usize;
            let inside = self.nodes[c].rect.contains(p);
            let was = self.nodes[c].has(flag::HOVER);
            if inside != was {
                self.nodes[c].set(flag::HOVER, inside);
                self.repaint(c);
            }
            self.dispatch(c, WEvent::Move { pos: p, captured: true });
            return;
        }
        let t = self.hit(p);
        self.set_hover(t);
        if t != NIL {
            self.dispatch(t as usize, WEvent::Move { pos: p, captured: false });
        }
    }

    fn pointer_down(&mut self, pos: Point, button: MouseButton, mods: Modifiers) {
        self.hide_tooltip();
        let (t0, p0, n0, b0) = self.last_down;
        let slop = self.theme.px(4);
        let near = (pos.x - p0.x).abs() <= slop && (pos.y - p0.y).abs() <= slop;
        let clicks = if b0 == Some(button) && near && self.now.saturating_sub(t0) <= DOUBLE_CLICK_MS { n0.saturating_add(1) } else { 1 };
        self.last_down = (self.now, pos, clicks, Some(button));
        if let Some(pop) = &self.popup {
            match pop.item_at(pos) {
                Some(k) => self.pick_popup(k),
                None => {
                    if !pop.rect.contains(pos) {
                        self.close_popup(true);
                    }
                }
            }
            return;
        }
        self.set_ring(false);
        let t = self.hit(pos);
        if self.modal != NIL && (t == NIL || t == self.modal) {
            // On the backdrop or an empty part of the dialog: ignored (keeps the dialog's focus).
            return;
        }
        if button == MouseButton::Left {
            let f = if t != NIL && self.nodes[t as usize].kind.focusable() && self.enabled(t as usize) { t } else { NIL };
            self.set_focus(f, false);
        }
        if t != NIL {
            self.set_hover(t);
            self.capture = t;
            self.capture_button = Some(button);
            self.nodes[t as usize].set(flag::PRESSED, true);
            self.repaint(t as usize);
            self.dispatch(t as usize, WEvent::Down { pos, button, mods, clicks });
            self.update_cursor();
        }
    }

    fn pointer_up(&mut self, pos: Point, button: MouseButton) {
        if self.capture == NIL || self.capture_button != Some(button) {
            return;
        }
        let c = self.capture as usize;
        self.capture = NIL;
        self.capture_button = None;
        self.nodes[c].set(flag::PRESSED, false);
        self.repaint(c);
        self.dispatch(c, WEvent::Up { pos, button });
        if self.popup.is_none() {
            let t = self.hit(pos);
            self.set_hover(t);
        }
        self.update_cursor();
    }

    fn scroll(&mut self, pos: Point, dx: i32, dy: i32) {
        self.hide_tooltip();
        if self.popup.is_some() {
            return;
        }
        let mut k = self.hit(pos);
        while k != NIL {
            if self.dispatch(k as usize, WEvent::Scroll { dx, dy }) {
                break;
            }
            k = self.nodes[k as usize].parent;
        }
        // Content moved under the pointer.
        self.layout();
        if self.capture == NIL {
            let t = self.hit(pos);
            self.set_hover(t);
            if t != NIL {
                self.dispatch(t as usize, WEvent::Move { pos, captured: false });
            }
        }
    }

    fn key_down(&mut self, key: Key, mods: Modifiers) {
        self.hide_tooltip();
        if self.popup.is_some() {
            self.popup_key(key);
            return;
        }
        if self.focused != NIL && self.dispatch(self.focused as usize, WEvent::Key { key, mods }) {
            return;
        }
        match key {
            Key::Tab if !mods.ctrl => self.focus_next(!mods.shift),
            Key::Enter | Key::Escape if self.find_button(key == Key::Enter).is_some() => {
                if let Some(b) = self.find_button(key == Key::Enter) {
                    let id = self.id(b as u32);
                    self.out.actions.push((id, Action::Click));
                }
            }
            _ => {
                // The Ui hands it to the window's hook, or to the modal layer's while one is open.
                if self.want_keys {
                    self.out.actions.push((WidgetId::NONE, Action::Key(key, mods)));
                }
            }
        }
    }

    fn find_button(&self, default: bool) -> Option<usize> {
        (0..self.nodes.len()).find(|&i| {
            let n = &self.nodes[i];
            n.alive
                && matches!(&n.kind, Kind::Button(b) if if default { b.is_default } else { b.is_cancel })
                && self.shown(i)
                && self.enabled(i)
                && (self.modal == NIL || self.is_ancestor(self.modal, i as u32))
        })
    }

    // -----------------------------------------------------------------------------------------
    // Focus

    /// Shows or hides focus rings, repainting the focused widget if that changes.
    fn set_ring(&mut self, on: bool) {
        if self.ring != on {
            self.ring = on;
            if self.focused != NIL {
                self.repaint(self.focused as usize);
            }
        }
    }

    pub fn set_focus(&mut self, i: u32, ring: bool) {
        self.set_ring(ring);
        if i == self.focused {
            if i != NIL {
                self.repaint(i as usize);
            }
            return;
        }
        let old = self.focused;
        self.focused = i;
        if old != NIL {
            self.nodes[old as usize].set(flag::FOCUSED, false);
            self.repaint(old as usize);
            self.dispatch(old as usize, WEvent::Focus(false));
        }
        if i != NIL {
            self.nodes[i as usize].set(flag::FOCUSED, true);
            self.repaint(i as usize);
            self.dispatch(i as usize, WEvent::Focus(true));
            let r = self.nodes[i as usize].rect;
            self.reveal(i as usize, r);
        }
        self.blink_next = None;
        self.update_blink();
    }

    fn focusable_order(&self, i: usize, out: &mut Vec<u32>) {
        let n = &self.nodes[i];
        if !n.has(flag::VISIBLE) || !n.has(flag::ENABLED) {
            return;
        }
        if n.kind.focusable() {
            out.push(i as u32);
        }
        for &c in &n.children {
            self.focusable_order(c as usize, out);
        }
    }

    pub fn focus_next(&mut self, forward: bool) {
        let mut order = Vec::new();
        let top = if self.modal != NIL { self.modal } else { self.root };
        self.focusable_order(top as usize, &mut order);
        if order.is_empty() {
            return;
        }
        let n = order.len();
        let next = match order.iter().position(|&k| k == self.focused) {
            Some(p) if forward => order[(p + 1) % n],
            Some(p) => order[(p + n - 1) % n],
            None if forward => order[0],
            None => order[n - 1],
        };
        self.set_focus(next, true);
    }

    /// Scrolls every scrolling ancestor of `i` so that `r` (absolute) becomes visible.
    pub fn reveal(&mut self, i: usize, r: Rect) {
        let mut k = self.nodes[i].parent;
        while k != NIL {
            let kk = k as usize;
            let rect = self.nodes[kk].rect;
            if let Kind::Scroll(sv) = &mut self.nodes[kk].kind {
                let top = r.y - rect.y + sv.bar.offset;
                let m = self.theme.px(8);
                if sv.bar.reveal(top - m, top + r.h + m) {
                    self.rearrange(kk);
                }
            }
            k = self.nodes[kk].parent;
        }
    }

    // -----------------------------------------------------------------------------------------
    // Popups

    pub fn open_popup(&mut self, owner: u32, entries: Vec<crate::popup::MenuEntry>, checked: Option<usize>, anchor: Rect) {
        self.close_popup(false);
        self.hide_tooltip();
        let p = Popup::new(&self.theme, owner, entries, checked, anchor, self.size);
        self.damage(p.paint_bounds());
        self.popup = Some(p);
        if self.hovered != NIL {
            self.set_hover(NIL);
        }
    }

    /// Closes the popup; `dismissed` reports a close without a pick to app menus.
    pub fn close_popup(&mut self, dismissed: bool) {
        let Some(p) = self.popup.take() else { return };
        self.damage(p.paint_bounds());
        if p.owner != NIL {
            let o = p.owner as usize;
            if let Kind::Dropdown(d) = &mut self.nodes[o].kind {
                d.open = false;
            }
            self.repaint(o);
        } else if dismissed {
            self.out.actions.push((WidgetId::NONE, Action::MenuDismiss));
        }
    }

    fn pick_popup(&mut self, k: usize) {
        let Some(p) = &self.popup else { return };
        let owner = p.owner;
        self.close_popup(false);
        if owner == NIL {
            self.out.actions.push((WidgetId::NONE, Action::MenuPick(k)));
            return;
        }
        let o = owner as usize;
        let id = self.id(owner);
        if let Kind::Dropdown(d) = &mut self.nodes[o].kind
            && d.selected != k
        {
            d.selected = k;
            self.out.actions.push((id, Action::Select(k)));
        }
        self.repaint(o);
    }

    fn popup_key(&mut self, key: Key) {
        let Some(p) = &mut self.popup else { return };
        match key {
            Key::Up | Key::Down => {
                p.step(if key == Key::Up { -1 } else { 1 });
                let r = p.rect;
                self.damage(r);
            }
            Key::Enter | Key::Char(' ') => {
                if let Some(k) = p.hovered {
                    self.pick_popup(k);
                } else {
                    self.close_popup(true);
                }
            }
            Key::Escape | Key::Tab => self.close_popup(true),
            _ => {}
        }
    }
}

impl Kind {
    /// True if `p` falls on a part of the widget that must win over its children
    /// (scrollbars).
    pub(crate) fn claims(&self, r: Rect, p: Point) -> bool {
        match self {
            Kind::Scroll(s) => s.bar.claims(r, p),
            Kind::TextArea(a) => a.bar.claims(r, p),
            _ => false,
        }
    }
}
