//! [`Ui`]: the app-facing window content object, generic only over the app's message type.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::any::Any;

use vibe_gfx::{Canvas, GlyphCache, Point, Rect, Region, Size, TextStyle};

use crate::build::Builder;
use crate::core::{Core, Stats};
use crate::event::{Event, Key, Modifiers, Request};
use crate::icons::IconCache;
use crate::node::{flag, WidgetId, NIL};
use crate::paint::TextRole;
use crate::popup::MenuItem;
use crate::theme::Theme;
use crate::widgets::list::Column;
use crate::widgets::{assign, Action, CanvasEvent, Kind, ListModel};

/// Which widget report a handler is attached to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trigger {
    Click,
    Toggle,
    Change,
    Submit,
    Select,
    Activate,
    Context,
    HeaderClick,
    Canvas,
}

/// How a widget report becomes an app message. Plain function pointers (enum variant
/// constructors such as `Msg::Volume` coerce to them) keep this allocation-free and small.
pub(crate) enum Handler<M> {
    Msg(M),
    Bool(fn(bool) -> M),
    Num(fn(f32) -> M),
    Index(fn(usize) -> M),
    Canvas(fn(CanvasEvent) -> M),
}

/// An application: plain state plus an `update` function that reacts to its messages.
/// Used with [`Ui::dispatch`].
pub trait App {
    /// The app's message type (usually an `enum`).
    type Msg: Clone + 'static;
    /// Handles one message; may read and change widgets through `ui`.
    fn update(&mut self, ui: &mut Ui<Self::Msg>, msg: Self::Msg);
}

/// Drawing access to a [`canvas`](crate::Builder::canvas) widget's pixels, handed to the
/// closure of [`Ui::draw_canvas`]. The canvas is in physical pixels: scale the app's own
/// lengths with [`CanvasDraw::px`] (theme fonts and icon sizes are already scaled).
pub struct CanvasDraw<'a> {
    /// The canvas' own pixels (local coordinates, `(0, 0)` = top-left of the widget).
    pub canvas: Canvas<'a>,
    /// The current theme (colours, fonts).
    pub theme: &'a Theme,
    /// Glyph cache for [`vibe_gfx::draw_text`].
    pub glyphs: &'a mut GlyphCache,
    /// Icon cache.
    pub icons: &'a mut IconCache,
}

impl CanvasDraw<'_> {
    /// Size of the canvas in pixels.
    pub fn size(&self) -> Size {
        self.canvas.size()
    }

    /// Logical units to pixels at the theme's scale ([`Theme::px`]).
    pub fn px(&self, v: i32) -> i32 {
        self.theme.px(v)
    }

    /// Fractional logical lengths to pixels ([`Theme::pxf`]).
    pub fn pxf(&self, v: f32) -> f32 {
        self.theme.pxf(v)
    }

    /// Draws `text` in a theme text role with its baseline at `baseline`; returns the width.
    pub fn text(&mut self, role: TextRole, baseline: Point, text: &str, color: vibe_gfx::Color) -> f32 {
        let st: TextStyle<'static> = role.style(self.theme, color);
        vibe_gfx::draw_text(&mut self.canvas, self.glyphs, &st, baseline, text)
    }
}

/// The content of one window: a widget tree, its layout, focus, animations and damage.
///
/// `M` is the app's message type. See the [crate documentation](crate) for the full picture.
pub struct Ui<M> {
    pub(crate) core: Core,
    pub(crate) handlers: Vec<(WidgetId, Trigger, Handler<M>)>,
    messages: VecDeque<M>,
    menu: Vec<Option<M>>,
    menu_dismiss: Option<M>,
    timers: Vec<(u64, M)>,
    close_msg: Option<M>,
    focus_handler: Option<fn(bool) -> M>,
    resize_handler: Option<fn(Size) -> M>,
    pub(crate) key_hook: Option<KeyHook<M>>,
    pub(crate) modal_key_hook: Option<KeyHook<M>>,
}

/// A key filter installed with [`Ui::on_key`]: `(key, modifiers, focused widget)`, returns
/// the message that consumes the key, or `None` to let it through.
pub type KeyHook<M> = Box<dyn FnMut(Key, Modifiers, Option<WidgetId>) -> Option<M>>;

impl<M: Clone + 'static> Ui<M> {
    /// An empty window of `size` pixels. Add widgets with [`Ui::build`].
    pub fn new(theme: Theme, size: Size) -> Ui<M> {
        Ui {
            core: Core::new(theme, size),
            handlers: Vec::new(),
            messages: VecDeque::new(),
            menu: Vec::new(),
            menu_dismiss: None,
            timers: Vec::new(),
            close_msg: None,
            focus_handler: None,
            resize_handler: None,
            key_hook: None,
            modal_key_hook: None,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Building

    /// Adds widgets to the window's root column (which fills the window and paints the
    /// window background).
    pub fn build(&mut self, f: impl FnOnce(&mut Builder<'_, M>)) {
        let root = self.core.root;
        f(&mut Builder::new(self, root));
    }

    /// Appends more children to `container` (a row, column, stack, scroll view or card).
    pub fn append(&mut self, container: WidgetId, f: impl FnOnce(&mut Builder<'_, M>)) {
        if let Some(i) = self.core.index(container) {
            f(&mut Builder::new(self, i as u32));
        }
    }

    /// Replaces all children of `container` with new ones (e.g. the page of a tab bar).
    /// Handles to the removed widgets become invalid.
    pub fn rebuild(&mut self, container: WidgetId, f: impl FnOnce(&mut Builder<'_, M>)) {
        let Some(i) = self.core.index(container) else { return };
        self.core.clear_children(i);
        let core = &self.core;
        self.handlers.retain(|(id, _, _)| core.index(*id).is_some());
        f(&mut Builder::new(self, i as u32));
    }

    /// Handle of the root column.
    pub fn root(&self) -> WidgetId {
        self.core.id(self.core.root)
    }

    // -----------------------------------------------------------------------------------------
    // The host contract

    /// Feeds one event. `now_ms` is a monotonic clock in milliseconds (used for animations,
    /// caret blink, double clicks and timers). Afterwards drain messages with
    /// [`Ui::next_message`] (or use [`Ui::dispatch`]), then call [`Ui::paint`] if
    /// [`Ui::needs_paint`].
    pub fn handle_event(&mut self, ev: Event, now_ms: u64) {
        if ev == Event::CloseRequested {
            match &self.close_msg {
                Some(m) => self.messages.push_back(m.clone()),
                None => self.core.out.requests.push(Request::Close),
            }
        }
        let window_msg = match ev {
            Event::FocusGained | Event::FocusLost => self.focus_handler.map(|f| f(ev == Event::FocusGained)),
            Event::Resize(s) if s != self.core.size => self.resize_handler.map(|f| f(s)),
            _ => None,
        };
        self.core.handle(ev, now_ms);
        if let Some(m) = window_msg {
            self.messages.push_back(m);
        }
        let now = self.core.now;
        let mut k = 0;
        while k < self.timers.len() {
            if self.timers[k].0 <= now {
                let (_, m) = self.timers.remove(k);
                self.messages.push_back(m);
            } else {
                k += 1;
            }
        }
        self.collect();
    }

    /// The next app message produced by the events fed so far, if any.
    pub fn next_message(&mut self) -> Option<M> {
        if self.messages.is_empty() {
            // Changes made by the app may resize canvases, which reports back.
            self.core.layout();
            self.collect();
        }
        self.messages.pop_front()
    }

    /// Feeds `ev` and runs `app.update` for every resulting message.
    pub fn dispatch<A: App<Msg = M>>(&mut self, app: &mut A, ev: Event, now_ms: u64) {
        self.handle_event(ev, now_ms);
        while let Some(m) = self.next_message() {
            app.update(self, m);
        }
    }

    fn collect(&mut self) {
        if self.core.out.actions.is_empty() {
            return;
        }
        let actions = core::mem::take(&mut self.core.out.actions);
        for (id, a) in &actions {
            match a {
                Action::MenuPick(k) => {
                    if let Some(m) = self.menu.get_mut(*k).and_then(Option::take) {
                        self.messages.push_back(m);
                    }
                    self.menu.clear();
                    self.menu_dismiss = None;
                }
                Action::MenuDismiss => {
                    self.menu.clear();
                    if let Some(m) = self.menu_dismiss.take() {
                        self.messages.push_back(m);
                    }
                }
                Action::Key(k, mods) => {
                    let focused = self.focused();
                    let hook = if self.core.modal != NIL { self.modal_key_hook.as_mut() } else { self.key_hook.as_mut() };
                    if let Some(m) = hook.and_then(|h| h(*k, *mods, focused)) {
                        self.messages.push_back(m);
                    }
                }
                _ => {
                    if let Some(m) = self.map(*id, a) {
                        self.messages.push_back(m);
                    }
                }
            }
        }
        let mut actions = actions;
        actions.clear();
        if self.core.out.actions.is_empty() {
            self.core.out.actions = actions;
        }
    }

    fn map(&self, id: WidgetId, a: &Action) -> Option<M> {
        let trig = match a {
            Action::Click => Trigger::Click,
            Action::Toggle(_) => Trigger::Toggle,
            Action::Value(_) | Action::Changed => Trigger::Change,
            Action::Submit => Trigger::Submit,
            Action::Select(_) => Trigger::Select,
            Action::Activate(_) => Trigger::Activate,
            Action::Context(_) => Trigger::Context,
            Action::HeaderClick(_) => Trigger::HeaderClick,
            Action::Canvas(_) => Trigger::Canvas,
            Action::MenuPick(_) | Action::MenuDismiss | Action::Key(..) => return None,
        };
        let (_, _, h) = self.handlers.iter().find(|(i, t, _)| *i == id && *t == trig)?;
        Some(match (h, a) {
            (Handler::Msg(m), _) => m.clone(),
            (Handler::Bool(f), Action::Toggle(b)) => f(*b),
            (Handler::Num(f), Action::Value(v)) => f(*v),
            (
                Handler::Index(f),
                Action::Select(i) | Action::Activate(i) | Action::Context(i) | Action::HeaderClick(i),
            ) => f(*i),
            (Handler::Canvas(f), Action::Canvas(e)) => f(e.clone()),
            _ => return None,
        })
    }

    /// True if something changed since the last [`Ui::paint`].
    pub fn needs_paint(&self) -> bool {
        self.core.needs_paint()
    }

    /// Repaints what changed into `canvas` (the window's content surface, same size as the
    /// window) and returns the region that was repainted, to forward to the compositor.
    /// Returns an empty region (and touches no pixel) when nothing changed.
    pub fn paint(&mut self, canvas: &mut Canvas<'_>) -> Region {
        self.core.paint(canvas)
    }

    /// Forces the next [`Ui::paint`] to repaint the whole window (e.g. after the host lost
    /// the surface contents).
    pub fn invalidate_all(&mut self) {
        self.core.full = true;
    }

    /// When to wake the app up next: absolute time in ms for the next animation frame,
    /// caret blink, tooltip or [`Ui::after`] timer; `None` when nothing is scheduled (the
    /// app can sleep until the next input event). At that time, send [`Event::Tick`].
    pub fn next_deadline(&self) -> Option<u64> {
        let t = self.timers.iter().map(|t| t.0).min();
        match (self.core.next_deadline(), t) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Takes the queued [`Request`]s (title, cursor, clipboard, close) for the host to carry
    /// out.
    pub fn take_requests(&mut self) -> Vec<Request> {
        core::mem::take(&mut self.core.out.requests)
    }

    // -----------------------------------------------------------------------------------------
    // Window-level

    /// Current window size.
    pub fn size(&self) -> Size {
        self.core.size
    }

    /// The theme in use.
    pub fn theme(&self) -> &Theme {
        &self.core.theme
    }

    /// Switches theme: everything is re-measured and repainted. A theme with another
    /// [`Theme::scale`] also drops the glyph, icon and shadow caches (sized for the old scale),
    /// closes popups and tooltips, and keeps scroll positions proportionally.
    pub fn set_theme(&mut self, theme: Theme) {
        let (old, new) = (self.core.theme.scale, theme.scale);
        if old != new {
            self.core.glyphs = GlyphCache::new(crate::core::glyph_budget(new));
            self.core.icons = IconCache::new();
            self.core.shadows = vibe_gfx::ShadowCache::new(4);
            self.core.close_popup(false);
            self.core.hide_tooltip();
            let k = |v: i32| (v as i64 * new.percent() as i64 / old.percent() as i64) as i32;
            for n in self.core.nodes.iter_mut().filter(|n| n.alive) {
                match &mut n.kind {
                    Kind::Scroll(sv) => sv.bar.offset = k(sv.bar.offset),
                    Kind::List(l) => l.bar.offset = k(l.bar.offset),
                    Kind::TextArea(a) => a.rescale_offsets(k),
                    _ => {}
                }
            }
        }
        self.core.theme = theme;
        for i in 0..self.core.nodes.len() {
            let n = &mut self.core.nodes[i];
            if !n.alive {
                continue;
            }
            n.cache.clear();
            n.flags |= flag::DIRTY;
            match &mut n.kind {
                Kind::Label(l) => l.text_changed(),
                Kind::TextField(f) => f.text_changed(&theme),
                Kind::TextArea(a) => a.invalidate(),
                // The app drew these with the old colours: an empty surface makes the
                // next layout send `CanvasEvent::Resized`, the app's cue to redraw.
                Kind::Canvas(c) => c.surface = vibe_gfx::Surface::new(0, 0),
                _ => {}
            }
        }
        self.core.full = true;
    }

    /// The UI scale in use ([`Theme::scale`]).
    pub fn scale(&self) -> crate::Scale {
        self.core.theme.scale
    }

    /// Switches to the same theme at another UI scale (see [`Ui::set_theme`]); no effect if
    /// it is the current one.
    pub fn set_scale(&mut self, scale: crate::Scale) {
        if scale != self.core.theme.scale {
            let t = self.core.theme.scaled(scale);
            self.set_theme(t);
        }
    }

    /// Logical units to pixels at the current scale (e.g. for sizes computed by the app).
    pub fn px(&self, v: i32) -> i32 {
        self.core.theme.px(v)
    }

    /// Asks the host to set the window title.
    pub fn set_title(&mut self, title: &str) {
        self.core.out.requests.push(Request::SetTitle(String::from(title)));
    }

    /// Asks the host to close the window.
    pub fn close(&mut self) {
        self.core.out.requests.push(Request::Close);
    }

    /// Queues a raw request for the host.
    pub fn request(&mut self, r: Request) {
        self.core.out.requests.push(r);
    }

    /// Sends `msg` instead of closing when the user clicks the window's close button
    /// (without this, [`Event::CloseRequested`] closes the window directly).
    pub fn on_close_requested(&mut self, msg: M) {
        self.close_msg = Some(msg);
    }

    /// Window shortcuts: `f(key, mods, focused widget)` is called for every key press that
    /// nothing in the window used — the focused widget ignored it, it was not Tab focus
    /// traversal, nor an Enter/Escape that activated a default/cancel button — and its
    /// message (if any) is sent. Not called while a popup menu is open; while a
    /// [modal layer](Ui::open_modal) is open its own hook ([`Ui::on_modal_key`]) is called
    /// instead.
    ///
    /// ```ignore
    /// ui.on_key(|key, mods, _focused| match key {
    ///     Key::Char('s') if mods.ctrl => Some(Msg::Save),
    ///     Key::F(3) => Some(if mods.shift { Msg::FindPrev } else { Msg::FindNext }),
    ///     _ => None,
    /// });
    /// ```
    ///
    /// Typed text arrives separately as [`Event::Text`] (the host sends none while Ctrl is
    /// held), so a hook that sees a plain character does not stop it from being typed.
    pub fn on_key(&mut self, f: impl FnMut(Key, Modifiers, Option<WidgetId>) -> Option<M> + 'static) {
        self.key_hook = Some(Box::new(f));
        self.core.want_keys = true;
    }

    /// Sends `f(true)` when the window gains keyboard focus, `f(false)` when it loses it
    /// (e.g. refresh data that may have changed while another window was active).
    pub fn on_focus_change(&mut self, f: fn(bool) -> M) {
        self.focus_handler = Some(f);
    }

    /// Sends `f(new_size)` after the window was resized (e.g. to adapt columns or hide a
    /// sidebar at small sizes). The layout already has the new size when it arrives.
    pub fn on_resize(&mut self, f: fn(Size) -> M) {
        self.resize_handler = Some(f);
    }

    /// Queues `msg` for the app, handled right after the current message (e.g. a component
    /// reporting its result to the app).
    pub fn post(&mut self, msg: M) {
        self.messages.push_back(msg);
    }

    /// Sends `msg` once, `delay_ms` after the time of the last event.
    pub fn after(&mut self, delay_ms: u64, msg: M) {
        self.timers.push((self.core.now + delay_ms, msg));
    }

    /// Opens a popup menu at `at` (window coordinates; usually [`Ui::pointer`]). Picking an
    /// entry sends its message; dismissing it sends `on_dismiss` if given.
    pub fn popup_menu(&mut self, at: Point, items: Vec<MenuItem<M>>, on_dismiss: Option<M>) {
        let mut entries = Vec::with_capacity(items.len());
        self.menu.clear();
        for it in items {
            entries.push(it.entry);
            self.menu.push(it.msg);
        }
        self.core.open_popup(NIL, entries, None, Rect::new(at.x, at.y, 1, 1));
        self.menu_dismiss = on_dismiss;
    }

    /// True while a popup menu or dropdown list is open.
    pub fn popup_open(&self) -> bool {
        self.core.popup.is_some()
    }

    /// Last known pointer position.
    pub fn pointer(&self) -> Option<Point> {
        self.core.pointer
    }

    /// Diagnostic counters (painted / arranged / measured widgets since creation).
    pub fn stats(&self) -> Stats {
        self.core.stats
    }

    // -----------------------------------------------------------------------------------------
    // Widgets

    fn kind(&self, id: WidgetId) -> Option<&Kind> {
        self.core.index(id).map(|i| &self.core.nodes[i].kind)
    }

    /// Rectangle of a widget in window coordinates (empty if unknown or not laid out yet).
    pub fn rect(&mut self, id: WidgetId) -> Rect {
        self.core.layout();
        self.core.index(id).map_or(Rect::EMPTY, |i| self.core.nodes[i].rect)
    }

    /// The text of a label, button, checkbox, text field or text area ("" otherwise).
    pub fn text(&self, id: WidgetId) -> &str {
        self.kind(id).and_then(Kind::text).unwrap_or("")
    }

    /// Empties a text field or area, overwriting its text and undo history first
    /// ([`crate::EditBuffer::wipe`]).
    pub fn wipe_text(&mut self, id: WidgetId) {
        let Some(i) = self.core.index(id) else { return };
        let t = self.core.theme;
        match &mut self.core.nodes[i].kind {
            Kind::TextField(f) => {
                f.buf.wipe();
                f.text_changed(&t);
                self.core.repaint(i);
            }
            Kind::TextArea(a) => {
                a.buf.wipe();
                a.invalidate();
                self.core.rearrange(i);
            }
            _ => {}
        }
    }

    /// Sets the text of a label, button, checkbox, text field or text area. Only that widget
    /// is repainted; layout runs only if its size changes.
    pub fn set_text(&mut self, id: WidgetId, text: &str) {
        let Some(i) = self.core.index(id) else { return };
        let t = self.core.theme;
        let changed = match &mut self.core.nodes[i].kind {
            Kind::Label(l) => {
                let c = assign(&mut l.text, text);
                if c {
                    l.text_changed();
                }
                c
            }
            Kind::Button(b) => assign(&mut b.text, text),
            Kind::Check(c) => assign(&mut c.text, text),
            Kind::TextField(f) => {
                if f.buf.text() == text {
                    false
                } else {
                    f.buf.set_text(text);
                    f.text_changed(&t);
                    self.core.repaint(i);
                    return;
                }
            }
            Kind::TextArea(a) => {
                if a.buf.text() == text {
                    false
                } else {
                    a.buf.set_text(text);
                    a.invalidate();
                    self.core.rearrange(i);
                    return;
                }
            }
            _ => false,
        };
        if changed {
            self.core.relayout(i);
        }
    }

    /// Changes the text style of a label, text field or text area (e.g. switch an editor
    /// to [`TextRole::Mono`]).
    pub fn set_role(&mut self, id: WidgetId, role: TextRole) {
        let Some(i) = self.core.index(id) else { return };
        let t = self.core.theme;
        match &mut self.core.nodes[i].kind {
            Kind::Label(l) if l.role != role => {
                l.role = role;
                l.text_changed();
            }
            Kind::TextField(f) if f.role != role => {
                f.role = role;
                f.text_changed(&t);
            }
            Kind::TextArea(a) if a.role != role => {
                a.role = role;
                a.invalidate();
            }
            _ => return,
        }
        self.core.relayout(i);
        self.core.rearrange(i);
    }

    /// Checked state of a checkbox or switch.
    pub fn checked(&self, id: WidgetId) -> bool {
        matches!(self.kind(id), Some(Kind::Check(c)) if c.checked)
    }

    /// Sets a checkbox or switch (animated, no message sent).
    pub fn set_checked(&mut self, id: WidgetId, on: bool) {
        let Some(i) = self.core.index(id) else { return };
        let now = self.core.now;
        if let Kind::Check(c) = &mut self.core.nodes[i].kind {
            if c.set(on, now) {
                self.core.start_anim(i);
            }
            self.core.repaint(i);
        }
    }

    /// Value of a slider or progress bar.
    pub fn value(&self, id: WidgetId) -> f32 {
        match self.kind(id) {
            Some(Kind::Slider(s)) => s.value,
            Some(Kind::Progress(p)) => p.value,
            _ => 0.0,
        }
    }

    /// Sets a slider (clamped and snapped to its step) or a progress bar (`0.0..=1.0`).
    pub fn set_value(&mut self, id: WidgetId, v: f32) {
        let Some(i) = self.core.index(id) else { return };
        let changed = match &mut self.core.nodes[i].kind {
            Kind::Slider(s) => {
                let v = s.clamp_value(v);
                let c = s.value != v;
                s.value = v;
                c
            }
            Kind::Progress(p) => {
                let v = v.clamp(0.0, 1.0);
                let c = p.value != v;
                p.value = v;
                c
            }
            _ => false,
        };
        if changed {
            self.core.repaint(i);
        }
    }

    /// Selected index of a radio group, segmented control, tab bar, dropdown or list.
    pub fn selected(&self, id: WidgetId) -> Option<usize> {
        match self.kind(id)? {
            Kind::Radio(r) => r.selected,
            Kind::Segmented(s) => Some(s.selected),
            Kind::Dropdown(d) => Some(d.selected),
            Kind::List(l) => l.selected,
            _ => None,
        }
    }

    /// The selected rows of a list, ascending (multi-select lists may have many; a
    /// single-select list has at most one). Empty for other widgets.
    pub fn selection(&self, id: WidgetId) -> Vec<usize> {
        match self.kind(id) {
            Some(Kind::List(l)) => l.selection(),
            _ => Vec::new(),
        }
    }

    /// Replaces the selection of a list (no message sent). In a multi-select list every
    /// row in `rows` is selected and the first one becomes the cursor (scrolled into view);
    /// a single-select list selects `rows[0]`.
    pub fn set_selection(&mut self, id: WidgetId, rows: &[usize]) {
        let Some(i) = self.core.index(id) else { return };
        let t = self.core.theme;
        let Kind::List(l) = &mut self.core.nodes[i].kind else { return };
        if !l.multi {
            self.set_selected(id, rows.first().copied());
            return;
        }
        l.set_selection(rows);
        if let Some(k) = l.selected {
            let rh = if l.row_h > 0 { t.px(l.row_h) } else { t.row_height };
            l.bar.reveal(k as i32 * rh, (k as i32 + 1) * rh);
        }
        self.core.rearrange(i);
    }

    /// Replaces the columns of a list (e.g. to hide columns when the window gets narrow;
    /// the sort arrow set with [`Ui::set_list_sort`] refers to the new column indices).
    pub fn set_columns(&mut self, id: WidgetId, cols: Vec<Column>) {
        let Some(i) = self.core.index(id) else { return };
        if let Kind::List(l) = &mut self.core.nodes[i].kind
            && !cols.is_empty()
            && l.columns != cols
        {
            l.columns = cols;
            self.core.rearrange(i);
        }
    }

    /// Selects `range` (byte offsets, clamped to char boundaries) in a text field or text
    /// area, caret at its end — e.g. the name without its extension in a rename field, or a
    /// search match (a text area scrolls to it). No message is sent.
    pub fn select_text(&mut self, id: WidgetId, range: core::ops::Range<usize>) {
        let Some(i) = self.core.index(id) else { return };
        let t = self.core.theme;
        match &mut self.core.nodes[i].kind {
            Kind::TextField(f) => f.select(range),
            Kind::TextArea(a) => {
                if a.select_and_reveal(&t, range) {
                    self.core.rearrange(i);
                    return;
                }
            }
            _ => return,
        }
        self.core.repaint(i);
    }

    /// Selects an entry (no message sent). Lists scroll to show it.
    pub fn set_selected(&mut self, id: WidgetId, index: Option<usize>) {
        let Some(i) = self.core.index(id) else { return };
        let now = self.core.now;
        let t = self.core.theme;
        let mut anim = false;
        match &mut self.core.nodes[i].kind {
            Kind::Radio(r) => r.selected = index.filter(|&k| k < r.items.len()),
            Kind::Segmented(s) => anim = index.is_some_and(|k| s.select(k, now)),
            Kind::Dropdown(d) => {
                if let Some(k) = index.filter(|&k| k < d.items.len()) {
                    d.selected = k;
                }
            }
            Kind::List(l) => {
                // Only the two rows change unless the list had to scroll.
                if let Some(rows) = l.set_selected(&t, index) {
                    let clip = self.core.nodes[i].clip;
                    for r in rows {
                        self.core.damage(r.intersect(&clip));
                    }
                    return;
                }
            }
            _ => return,
        }
        self.core.repaint(i);
        if anim {
            self.core.start_anim(i);
        }
    }

    /// Replaces the entries of a dropdown, segmented control, tab bar or radio group.
    pub fn set_items(&mut self, id: WidgetId, items: &[&str]) {
        let Some(i) = self.core.index(id) else { return };
        let v: Vec<String> = items.iter().map(|s| String::from(*s)).collect();
        match &mut self.core.nodes[i].kind {
            Kind::Dropdown(d) => {
                d.selected = d.selected.min(v.len().saturating_sub(1));
                d.items = v;
            }
            Kind::Segmented(s) => {
                s.selected = s.selected.min(v.len().saturating_sub(1));
                s.items = v;
            }
            Kind::Radio(r) => {
                r.items = v;
            }
            _ => return,
        }
        self.core.mark_dirty_up(i);
        self.core.repaint(i);
    }

    /// Enables or disables single entries of a segmented control or tab bar
    /// (`enabled[k]` for entry `k`; missing entries are enabled). A disabled entry is greyed
    /// out and cannot be picked by pointer or arrow keys; [`Ui::set_selected`] still works.
    pub fn set_items_enabled(&mut self, id: WidgetId, enabled: &[bool]) {
        let Some(i) = self.core.index(id) else { return };
        if let Kind::Segmented(s) = &mut self.core.nodes[i].kind {
            let mask = enabled.iter().take(64).enumerate().filter(|(_, on)| !**on).fold(0u64, |m, (k, _)| m | 1 << k);
            if mask != s.disabled {
                s.disabled = mask;
                self.core.repaint(i);
            }
        }
    }

    /// Enables or disables a widget (and its subtree).
    pub fn set_enabled(&mut self, id: WidgetId, on: bool) {
        if let Some(i) = self.core.index(id) {
            self.core.set_enabled(i, on);
        }
    }

    /// Shows or hides a widget (hidden widgets take no space).
    pub fn set_visible(&mut self, id: WidgetId, on: bool) {
        if let Some(i) = self.core.index(id) {
            self.core.set_visible(i, on);
        }
    }

    /// True if the widget exists and is visible.
    pub fn is_visible(&self, id: WidgetId) -> bool {
        self.core.index(id).is_some_and(|i| self.core.shown(i))
    }

    /// Gives keyboard focus to a widget (`WidgetId::NONE` clears focus).
    pub fn focus(&mut self, id: WidgetId) {
        let i = self.core.index(id).map_or(NIL, |i| i as u32);
        self.core.set_focus(i, false);
    }

    /// The focused widget.
    pub fn focused(&self) -> Option<WidgetId> {
        (self.core.focused != NIL).then(|| self.core.id(self.core.focused))
    }

    /// The model of a list, if it is a `T`.
    pub fn list_model<T: ListModel>(&self, id: WidgetId) -> Option<&T> {
        match self.kind(id)? {
            Kind::List(l) => {
                let m: &dyn Any = &*l.model;
                m.downcast_ref::<T>()
            }
            _ => None,
        }
    }

    /// The model of a list for modification; the list is refreshed (row count, repaint).
    pub fn list_model_mut<T: ListModel>(&mut self, id: WidgetId) -> Option<&mut T> {
        let i = self.core.index(id)?;
        self.core.rearrange(i);
        match &mut self.core.nodes[i].kind {
            Kind::List(l) => {
                let m: &mut dyn Any = &mut *l.model;
                m.downcast_mut::<T>()
            }
            _ => None,
        }
    }

    /// The model of a list for modification **without** repainting it: report the rows
    /// whose content changed with [`Ui::list_rows_changed`] afterwards, so only those are
    /// repainted (a monitor refreshing a table where most rows stay the same).
    pub fn list_model_mut_rows<T: ListModel>(&mut self, id: WidgetId) -> Option<&mut T> {
        let i = self.core.index(id)?;
        match &mut self.core.nodes[i].kind {
            Kind::List(l) => {
                let m: &mut dyn Any = &mut *l.model;
                m.downcast_mut::<T>()
            }
            _ => None,
        }
    }

    /// Repaints the given rows of a list after [`Ui::list_model_mut_rows`] (rows off screen
    /// cost nothing). If the row count changed, the whole list is refreshed instead.
    pub fn list_rows_changed(&mut self, id: WidgetId, rows: impl IntoIterator<Item = usize>) {
        let Some(i) = self.core.index(id) else { return };
        self.core.layout();
        let t = self.core.theme;
        let clip = self.core.nodes[i].clip;
        let Kind::List(l) = &mut self.core.nodes[i].kind else { return };
        if !l.same_len() {
            self.core.rearrange(i);
            return;
        }
        let rects: Vec<Rect> = rows.into_iter().map(|r| l.row_damage(&t, r)).collect();
        for r in rects {
            self.core.damage(r.intersect(&clip));
        }
    }

    /// Shows a sort arrow in a list header: `Some((column, descending))`, or none.
    pub fn set_list_sort(&mut self, id: WidgetId, sort: Option<(usize, bool)>) {
        let Some(i) = self.core.index(id) else { return };
        if let Kind::List(l) = &mut self.core.nodes[i].kind
            && l.sort != sort
        {
            l.sort = sort;
            self.core.repaint(i);
        }
    }

    /// Replaces a list's model.
    pub fn set_list_model(&mut self, id: WidgetId, model: impl ListModel) {
        let Some(i) = self.core.index(id) else { return };
        if let Kind::List(l) = &mut self.core.nodes[i].kind {
            l.model = Box::new(model);
            l.set_selection(&[]);
            l.selected = None;
            l.bar.offset = 0;
            self.core.rearrange(i);
        }
    }

    /// Draws into a canvas widget's pixels; the whole canvas is repainted on screen.
    pub fn draw_canvas(&mut self, id: WidgetId, f: impl FnOnce(&mut CanvasDraw<'_>)) {
        self.draw_canvas_rect(id, None, f);
    }

    /// Like [`Ui::draw_canvas`] but clipped to `area` (canvas-local), and only that area is
    /// repainted on screen — e.g. one changed terminal line.
    pub fn draw_canvas_in(&mut self, id: WidgetId, area: Rect, f: impl FnOnce(&mut CanvasDraw<'_>)) {
        self.draw_canvas_rect(id, Some(area), f);
    }

    /// Like [`Ui::draw_canvas`] (no clip), but only the region `f` returns (canvas-local) is
    /// repainted on screen — for painters that track their own damage, such as
    /// `vibe_term::Terminal::paint`.
    pub fn draw_canvas_damage(&mut self, id: WidgetId, f: impl FnOnce(&mut CanvasDraw<'_>) -> Region) {
        self.core.layout();
        let Some(i) = self.core.index(id) else { return };
        let Core { nodes, theme, glyphs, icons, .. } = &mut self.core;
        let n = &mut nodes[i];
        let origin = n.rect.origin();
        let Kind::Canvas(cw) = &mut n.kind else { return };
        let mut d = CanvasDraw { canvas: cw.surface.canvas(), theme, glyphs, icons };
        let damage = f(&mut d);
        let (rect, clip) = (self.core.nodes[i].rect, self.core.nodes[i].clip);
        for r in damage.iter() {
            let r = r.translate(origin.x, origin.y).intersect(&rect);
            self.core.damage(r.intersect(&clip));
        }
    }

    fn draw_canvas_rect(&mut self, id: WidgetId, area: Option<Rect>, f: impl FnOnce(&mut CanvasDraw<'_>)) {
        self.core.layout();
        let Some(i) = self.core.index(id) else { return };
        let Core { nodes, theme, glyphs, icons, .. } = &mut self.core;
        let n = &mut nodes[i];
        let origin = n.rect.origin();
        let Kind::Canvas(cw) = &mut n.kind else { return };
        let mut canvas = cw.surface.canvas();
        if let Some(a) = area {
            canvas.set_clip(a);
        }
        let mut d = CanvasDraw { canvas, theme, glyphs, icons };
        f(&mut d);
        match area {
            Some(a) => {
                let r = a.translate(origin.x, origin.y).intersect(&self.core.nodes[i].rect);
                let clip = self.core.nodes[i].clip;
                self.core.damage(r.intersect(&clip));
            }
            None => self.core.repaint(i),
        }
    }
}
