//! [`Builder`]: creating widgets, and [`WidgetRef`]: configuring the one just created.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::marker::PhantomData;

use vibe_gfx::Color;

use crate::event::CursorShape;
use crate::icons::Icon;
use crate::node::{Align, Insets, Justify, WidgetId};
use crate::paint::TextRole;
use crate::ui::{Handler, Trigger, Ui};
use crate::widgets::list::Column;
use crate::widgets::textarea::TextArea;
use crate::widgets::textfield::TextField;
use crate::widgets::{
    Axis, Button, ButtonStyle, CanvasEvent, CanvasWidget, Check, Dropdown, IconView, Kind, Label, ListModel, ListView,
    Panel, PanelStyle, Progress, Radio, ScrollBar, ScrollView, Segmented, Slider, TextAlign, Tone,
};

/// Marker types naming what a [`WidgetRef`] points to (they select which configuration
/// methods are available).
pub mod marker {
    /// A row, column, stack, card or scroll view.
    pub struct Container;
    /// A label.
    pub struct Label;
    /// A button or icon button.
    pub struct Button;
    /// A checkbox or switch.
    pub struct Check;
    /// A radio group.
    pub struct Radio;
    /// A slider.
    pub struct Slider;
    /// A segmented control, tab bar or dropdown.
    pub struct Choice;
    /// A single-line text field.
    pub struct TextField;
    /// A multi-line text area.
    pub struct TextArea;
    /// A list view.
    pub struct List;
    /// A canvas.
    pub struct Canvas;
    /// Anything else (separator, spacer, progress bar, icon).
    pub struct Plain;
}

/// Adds widgets to a container. Every method appends one widget and returns a
/// [`WidgetRef`] to configure it; containers take their children in a closure:
///
/// ```
/// # use vibe_ui::*;
/// # #[derive(Clone)] enum Msg { Name }
/// # fn f(b: &mut Builder<'_, Msg>) {
/// b.row().spacing(8).children(|b| {
///     b.label("Name");
///     b.text_field("").fill().on_change(Msg::Name);
/// });
/// # }
/// ```
pub struct Builder<'a, M> {
    ui: &'a mut Ui<M>,
    parent: u32,
}

/// The widget just created by a [`Builder`] method: chain configuration calls on it, then
/// drop it or call [`WidgetRef::id`] to keep its handle.
pub struct WidgetRef<'a, M, K> {
    ui: &'a mut Ui<M>,
    node: u32,
    _k: PhantomData<K>,
}

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| String::from(*s)).collect()
}

impl<'a, M: Clone + 'static> Builder<'a, M> {
    pub(crate) fn new(ui: &'a mut Ui<M>, parent: u32) -> Builder<'a, M> {
        Builder { ui, parent }
    }

    fn add<K>(&mut self, kind: Kind) -> WidgetRef<'_, M, K> {
        let i = self.ui.core.alloc(kind);
        self.ui.core.append(self.parent, i);
        WidgetRef { ui: self.ui, node: i, _k: PhantomData }
    }

    /// The theme (to size things consistently with it).
    pub fn theme(&self) -> &crate::Theme {
        self.ui.theme()
    }

    // --- containers -------------------------------------------------------------------------

    /// A vertical stack of children. Children stretch to its width by default.
    pub fn column(&mut self) -> WidgetRef<'_, M, marker::Container> {
        self.add(Kind::Panel(Panel::new(Axis::Column)))
    }

    /// A horizontal row of children, vertically centred by default.
    pub fn row(&mut self) -> WidgetRef<'_, M, marker::Container> {
        self.add(Kind::Panel(Panel::new(Axis::Row)))
    }

    /// Children drawn on top of each other, each filling the stack (unless aligned).
    pub fn stack(&mut self) -> WidgetRef<'_, M, marker::Container> {
        self.add(Kind::Panel(Panel::new(Axis::Stack)))
    }

    /// A column inside a raised card (surface colour, border, rounded corners, 16 px padding,
    /// 12 px spacing).
    pub fn card(&mut self) -> WidgetRef<'_, M, marker::Container> {
        let mut p = Panel::new(Axis::Column);
        p.style = PanelStyle::Card;
        p.padding = Insets::all(16);
        p.spacing = 12;
        self.add(Kind::Panel(p))
    }

    /// A column that scrolls vertically when its content is taller than itself. Give it a
    /// size (usually `.fill()`).
    pub fn scroll(&mut self) -> WidgetRef<'_, M, marker::Container> {
        self.add(Kind::Scroll(ScrollView { panel: Panel::new(Axis::Column), bar: ScrollBar::default() }))
    }

    // --- display ------------------------------------------------------------------------------

    /// A single-line label (elided with "…" when too narrow; `.wrap()` for multi-line).
    pub fn label(&mut self, text: &str) -> WidgetRef<'_, M, marker::Label> {
        self.add(Kind::Label(Label::new(text)))
    }

    /// A section heading.
    pub fn heading(&mut self, text: &str) -> WidgetRef<'_, M, marker::Label> {
        let mut l = Label::new(text);
        l.role = TextRole::Heading;
        self.add(Kind::Label(l))
    }

    /// A page title (large, light).
    pub fn title(&mut self, text: &str) -> WidgetRef<'_, M, marker::Label> {
        let mut l = Label::new(text);
        l.role = TextRole::Title;
        self.add(Kind::Label(l))
    }

    /// Small secondary text (captions, hints).
    pub fn caption(&mut self, text: &str) -> WidgetRef<'_, M, marker::Label> {
        let mut l = Label::new(text);
        l.role = TextRole::Small;
        l.tone = Tone::Dim;
        self.add(Kind::Label(l))
    }

    /// A vector icon, `size` logical units square (rasterized at the scaled size).
    pub fn icon(&mut self, icon: Icon, size: i32) -> WidgetRef<'_, M, marker::Plain> {
        self.add(Kind::Icon(IconView { icon, size, tone: Tone::Normal }))
    }

    /// A progress bar, `value` in `0.0..=1.0`.
    pub fn progress(&mut self, value: f32) -> WidgetRef<'_, M, marker::Plain> {
        self.add(Kind::Progress(Progress { value: value.clamp(0.0, 1.0) }))
    }

    /// A hairline separator (horizontal in a column, vertical in a row).
    pub fn separator(&mut self) -> WidgetRef<'_, M, marker::Plain> {
        self.add(Kind::Separator)
    }

    /// Flexible empty space (pushes siblings apart in a row or column).
    pub fn spacer(&mut self) -> WidgetRef<'_, M, marker::Plain> {
        let r = self.add(Kind::Spacer);
        r.flex(1)
    }

    // --- controls -----------------------------------------------------------------------------

    /// A push button with text.
    pub fn button(&mut self, text: &str) -> WidgetRef<'_, M, marker::Button> {
        self.add(Kind::Button(Button { text: String::from(text), icon: None, style: ButtonStyle::Secondary, is_default: false, is_cancel: false }))
    }

    /// A square, borderless button showing only an icon (toolbars). Give it a
    /// `.tooltip(...)` so its meaning is discoverable.
    pub fn icon_button(&mut self, icon: Icon) -> WidgetRef<'_, M, marker::Button> {
        self.add(Kind::Button(Button { text: String::new(), icon: Some(icon), style: ButtonStyle::Flat, is_default: false, is_cancel: false }))
    }

    /// A checkbox with a label.
    pub fn checkbox(&mut self, text: &str, checked: bool) -> WidgetRef<'_, M, marker::Check> {
        self.add(Kind::Check(Check::new(text, checked, false)))
    }

    /// A toggle switch (optionally labelled with `.text(...)`).
    pub fn switch(&mut self, on: bool) -> WidgetRef<'_, M, marker::Check> {
        self.add(Kind::Check(Check::new("", on, true)))
    }

    /// A group of radio buttons (vertical; `.horizontal()` to lay them out in a row).
    pub fn radio(&mut self, items: &[&str], selected: Option<usize>) -> WidgetRef<'_, M, marker::Radio> {
        self.add(Kind::Radio(Radio::new(strings(items), selected)))
    }

    /// A horizontal slider over `min..=max`.
    pub fn slider(&mut self, min: f32, max: f32, value: f32) -> WidgetRef<'_, M, marker::Slider> {
        let mut s = Slider { value, min, max, step: 0.0 };
        s.value = s.clamp_value(value);
        self.add(Kind::Slider(s))
    }

    /// A segmented control (pill selector).
    pub fn segmented(&mut self, items: &[&str], selected: usize) -> WidgetRef<'_, M, marker::Choice> {
        self.add(Kind::Segmented(Segmented::new(strings(items), selected, false)))
    }

    /// A tab bar (underlined); swap the page content with [`Ui::rebuild`] or
    /// [`Ui::set_visible`] on selection.
    pub fn tabs(&mut self, items: &[&str], selected: usize) -> WidgetRef<'_, M, marker::Choice> {
        self.add(Kind::Segmented(Segmented::new(strings(items), selected, true)))
    }

    /// A dropdown (select box) whose list opens as an in-window popup.
    pub fn dropdown(&mut self, items: &[&str], selected: usize) -> WidgetRef<'_, M, marker::Choice> {
        let n = items.len();
        self.add(Kind::Dropdown(Dropdown { items: strings(items), selected: selected.min(n.saturating_sub(1)), open: false }))
    }

    /// A single-line text field.
    pub fn text_field(&mut self, text: &str) -> WidgetRef<'_, M, marker::TextField> {
        self.add(Kind::TextField(Box::new(TextField::new(text, false))))
    }

    /// A multi-line text editor with word wrap and scrolling.
    pub fn text_area(&mut self, text: &str) -> WidgetRef<'_, M, marker::TextArea> {
        self.add(Kind::TextArea(Box::new(TextArea::new(text, false))))
    }

    /// A virtualized list showing `model` (`Vec<String>`, [`VecModel`](crate::VecModel) or
    /// your own [`ListModel`]).
    pub fn list(&mut self, model: impl ListModel) -> WidgetRef<'_, M, marker::List> {
        self.add(Kind::List(Box::new(ListView::new(Box::new(model)))))
    }

    /// A widget the app draws itself (see [`Ui::draw_canvas`]); its pixels start as
    /// `background`. Give it a size or `.fill()`.
    pub fn canvas(&mut self, background: Color) -> WidgetRef<'_, M, marker::Canvas> {
        self.add(Kind::Canvas(Box::new(CanvasWidget::new(background))))
    }
}

// --- common configuration ---------------------------------------------------------------------

impl<'a, M: Clone + 'static, K> WidgetRef<'a, M, K> {
    /// The widget's handle.
    pub fn id(&self) -> WidgetId {
        self.ui.core.id(self.node)
    }

    /// Stores the handle in `slot` and continues configuring.
    pub fn bind(self, slot: &mut WidgetId) -> Self {
        *slot = self.id();
        self
    }

    fn lp(&mut self) -> &mut crate::node::LayoutProps {
        &mut self.ui.core.nodes[self.node as usize].lp
    }

    pub(crate) fn kind(&mut self) -> &mut Kind {
        &mut self.ui.core.nodes[self.node as usize].kind
    }

    fn on(self, t: Trigger, h: Handler<M>) -> Self {
        let id = self.id();
        self.ui.handlers.retain(|(i, tt, _)| !(*i == id && *tt == t));
        self.ui.handlers.push((id, t, h));
        self
    }

    /// Fixed width (logical units, like every size given to the builder: see [`Scale`](crate::Scale)).
    pub fn width(mut self, w: i32) -> Self {
        self.lp().width = Some(w);
        self
    }

    /// Fixed height in pixels.
    pub fn height(mut self, h: i32) -> Self {
        self.lp().height = Some(h);
        self
    }

    /// Fixed size.
    pub fn size(self, w: i32, h: i32) -> Self {
        self.width(w).height(h)
    }

    /// Minimum width.
    pub fn min_width(mut self, w: i32) -> Self {
        self.lp().min.w = w;
        self
    }

    /// Minimum height.
    pub fn min_height(mut self, h: i32) -> Self {
        self.lp().min.h = h;
        self
    }

    /// Maximum width.
    pub fn max_width(mut self, w: i32) -> Self {
        self.lp().max.w = w;
        self
    }

    /// Maximum height.
    pub fn max_height(mut self, h: i32) -> Self {
        self.lp().max.h = h;
        self
    }

    /// Takes a `weight` share of the free space along the parent row/column.
    pub fn flex(mut self, weight: u16) -> Self {
        self.lp().flex = weight;
        self
    }

    /// Same as `flex(1)`: fill the free space.
    pub fn fill(self) -> Self {
        self.flex(1)
    }

    /// Cross-axis alignment in the parent (both axes in a stack).
    pub fn align(mut self, a: Align) -> Self {
        self.lp().align = Some(a);
        self
    }

    /// Enables or disables the widget.
    pub fn enabled(self, on: bool) -> Self {
        let n = &mut self.ui.core.nodes[self.node as usize];
        n.set(crate::node::flag::ENABLED, on);
        self
    }

    /// Shows or hides the widget.
    pub fn visible(self, on: bool) -> Self {
        let n = &mut self.ui.core.nodes[self.node as usize];
        n.set(crate::node::flag::VISIBLE, on);
        self
    }

    /// A tooltip shown after hovering the widget for a moment.
    pub fn tooltip(self, text: &str) -> Self {
        self.ui.core.nodes[self.node as usize].tooltip = Some(String::from(text));
        self
    }
}

// --- containers -------------------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::Container> {
    fn panel(&mut self) -> &mut Panel {
        match self.kind() {
            Kind::Panel(p) => p,
            Kind::Scroll(s) => &mut s.panel,
            _ => unreachable!("container marker on a non-container"),
        }
    }

    /// Gap between children (logical units).
    pub fn spacing(mut self, px: i32) -> Self {
        self.panel().spacing = px;
        self
    }

    /// The same padding on every side.
    pub fn padding(mut self, px: i32) -> Self {
        self.panel().padding = Insets::all(px);
        self
    }

    /// Explicit padding.
    pub fn insets(mut self, i: Insets) -> Self {
        self.panel().padding = i;
        self
    }

    /// Main-axis distribution when no child is flexible.
    pub fn justify(mut self, j: Justify) -> Self {
        self.panel().justify = j;
        self
    }

    /// Default cross-axis alignment of the children.
    pub fn align_items(mut self, a: Align) -> Self {
        self.panel().align = a;
        self
    }

    /// Background style.
    pub fn style(mut self, s: PanelStyle) -> Self {
        self.panel().style = s;
        self
    }

    /// Builds the children and returns the container's handle.
    pub fn children(self, f: impl FnOnce(&mut Builder<'_, M>)) -> WidgetId {
        let id = self.id();
        let node = self.node;
        f(&mut Builder::new(self.ui, node));
        id
    }
}

// --- labels -----------------------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::Label> {
    fn label(&mut self) -> &mut Label {
        match self.kind() {
            Kind::Label(l) => l,
            _ => unreachable!(),
        }
    }

    /// Text colour.
    pub fn tone(mut self, t: Tone) -> Self {
        self.label().tone = t;
        self
    }

    /// Secondary text colour.
    pub fn dim(self) -> Self {
        self.tone(Tone::Dim)
    }

    /// Text style.
    pub fn role(mut self, r: TextRole) -> Self {
        self.label().role = r;
        self
    }

    /// Monospace text.
    pub fn mono(self) -> Self {
        self.role(TextRole::Mono)
    }

    /// Small text.
    pub fn small(self) -> Self {
        self.role(TextRole::Small)
    }

    /// Wraps at word boundaries instead of eliding.
    pub fn wrap(mut self) -> Self {
        self.label().wrap = true;
        self
    }

    /// Wraps to at most `n` lines, eliding the last one.
    pub fn max_lines(mut self, n: u16) -> Self {
        let l = self.label();
        l.wrap = true;
        l.max_lines = n;
        self
    }

    /// Horizontal text alignment within the label's box.
    pub fn text_align(mut self, a: TextAlign) -> Self {
        self.label().align = a;
        self
    }
}

// --- buttons ----------------------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::Button> {
    fn button(&mut self) -> &mut Button {
        match self.kind() {
            Kind::Button(b) => b,
            _ => unreachable!(),
        }
    }

    /// Sends `msg` when clicked (or activated with Space/Enter while focused).
    pub fn on_click(self, msg: M) -> Self {
        self.on(Trigger::Click, Handler::Msg(msg))
    }

    /// Visual style.
    pub fn style(mut self, s: ButtonStyle) -> Self {
        self.button().style = s;
        self
    }

    /// Accent-filled call to action.
    pub fn primary(self) -> Self {
        self.style(ButtonStyle::Primary)
    }

    /// Red destructive action.
    pub fn destructive(self) -> Self {
        self.style(ButtonStyle::Destructive)
    }

    /// Borderless until hovered.
    pub fn flat(self) -> Self {
        self.style(ButtonStyle::Flat)
    }

    /// Adds a leading icon.
    pub fn icon(mut self, i: Icon) -> Self {
        self.button().icon = Some(i);
        self
    }

    /// Makes this the default button: Enter activates it unless the focused widget uses Enter.
    pub fn default_button(mut self) -> Self {
        self.button().is_default = true;
        self
    }

    /// Makes this the cancel button: Escape activates it.
    pub fn cancel_button(mut self) -> Self {
        self.button().is_cancel = true;
        self
    }
}

// --- checkboxes and switches ------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::Check> {
    /// Sends `f(checked)` when toggled by the user.
    pub fn on_toggle(self, f: fn(bool) -> M) -> Self {
        self.on(Trigger::Toggle, Handler::Bool(f))
    }

    /// Label text next to the indicator.
    pub fn text(mut self, t: &str) -> Self {
        if let Kind::Check(c) = self.kind() {
            c.text = String::from(t);
        }
        self
    }
}

// --- radio ------------------------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::Radio> {
    /// Sends `f(index)` when the user picks an entry.
    pub fn on_select(self, f: fn(usize) -> M) -> Self {
        self.on(Trigger::Select, Handler::Index(f))
    }

    /// Lays the options out in a row.
    pub fn horizontal(mut self) -> Self {
        if let Kind::Radio(r) = self.kind() {
            r.horizontal = true;
        }
        self
    }
}

// --- slider -----------------------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::Slider> {
    /// Sends `f(value)` while the user drags or uses the arrow keys.
    pub fn on_change(self, f: fn(f32) -> M) -> Self {
        self.on(Trigger::Change, Handler::Num(f))
    }

    /// Snaps values to multiples of `step` from `min`.
    pub fn step(mut self, step: f32) -> Self {
        if let Kind::Slider(s) = self.kind() {
            s.step = step.max(0.0);
            s.value = s.clamp_value(s.value);
        }
        self
    }
}

// --- segmented / tabs / dropdown ----------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::Choice> {
    /// Sends `f(index)` when the user picks an entry.
    pub fn on_select(self, f: fn(usize) -> M) -> Self {
        self.on(Trigger::Select, Handler::Index(f))
    }
}

// --- text field -------------------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::TextField> {
    fn field(&mut self) -> &mut TextField {
        match self.kind() {
            Kind::TextField(f) => f,
            _ => unreachable!(),
        }
    }

    /// Grey hint shown while empty.
    pub fn placeholder(mut self, s: &str) -> Self {
        self.field().placeholder = String::from(s);
        self
    }

    /// Sends `msg` after every edit (read the text with [`Ui::text`]).
    pub fn on_change(self, msg: M) -> Self {
        self.on(Trigger::Change, Handler::Msg(msg))
    }

    /// Sends `msg` when Enter is pressed in the field.
    pub fn on_submit(mut self, msg: M) -> Self {
        self.field().submits = true;
        self.on(Trigger::Submit, Handler::Msg(msg))
    }
}

// --- text area --------------------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::TextArea> {
    fn area(&mut self) -> &mut TextArea {
        match self.kind() {
            Kind::TextArea(a) => a,
            _ => unreachable!(),
        }
    }

    /// Grey hint shown while empty.
    pub fn placeholder(mut self, s: &str) -> Self {
        self.area().placeholder = String::from(s);
        self
    }

    /// Monospace text.
    pub fn mono(mut self) -> Self {
        let a = self.area();
        a.role = TextRole::Mono;
        a.invalidate();
        self
    }

    /// All options at once (see [`TextAreaOptions`](crate::TextAreaOptions)).
    pub fn options(mut self, o: crate::TextAreaOptions) -> Self {
        let a = self.area();
        a.opts = o;
        a.invalidate();
        self
    }

    /// Word wrap (default) or horizontal scrolling.
    pub fn wrap(mut self, on: bool) -> Self {
        let a = self.area();
        a.opts.wrap = on;
        a.invalidate();
        self
    }

    /// A line-number gutter.
    pub fn line_numbers(mut self, on: bool) -> Self {
        let a = self.area();
        a.opts.line_numbers = on;
        a.invalidate();
        self
    }

    /// Selectable but not editable.
    pub fn read_only(mut self, on: bool) -> Self {
        self.area().opts.read_only = on;
        self
    }

    /// Tab / Shift+Tab indent and outdent, Enter keeps the indentation (Tab no longer moves
    /// the focus out).
    pub fn tab_indents(mut self, on: bool) -> Self {
        self.area().opts.tab_indents = on;
        self
    }

    /// No frame: for an editor that fills its window.
    pub fn plain(mut self) -> Self {
        let a = self.area();
        a.opts.plain = true;
        a.invalidate();
        self
    }

    /// Sends `f(caret byte offset)` whenever the caret or the selection moves (also after
    /// edits), e.g. to show the line and column.
    pub fn on_select(self, f: fn(usize) -> M) -> Self {
        self.on(Trigger::Select, Handler::Index(f))
    }

    /// Sends `f(caret byte offset)` on a right click (the caret moves there unless the click
    /// is inside the selection), e.g. to open an edit menu with [`Ui::popup_menu`].
    pub fn on_context_menu(self, f: fn(usize) -> M) -> Self {
        self.on(Trigger::Context, Handler::Index(f))
    }

    /// Sends `msg` after every edit.
    pub fn on_change(self, msg: M) -> Self {
        self.on(Trigger::Change, Handler::Msg(msg))
    }
}

// --- list -------------------------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::List> {
    fn list(&mut self) -> &mut ListView {
        match self.kind() {
            Kind::List(l) => l,
            _ => unreachable!(),
        }
    }

    /// Columns (and their widths); with `header(true)` their titles are shown.
    pub fn columns(mut self, cols: Vec<Column>) -> Self {
        if !cols.is_empty() {
            self.list().columns = cols;
        }
        self
    }

    /// Shows the column titles in a header row.
    pub fn header(mut self, on: bool) -> Self {
        self.list().header = on;
        self
    }

    /// No background behind the rows (lists inside sidebars and cards).
    pub fn transparent(mut self) -> Self {
        self.list().background = false;
        self
    }

    /// Row height in logical units (default: the theme's `row_height`).
    pub fn row_height(mut self, h: i32) -> Self {
        self.list().row_h = h.max(1);
        self
    }

    /// Sends `f(row)` when the selection changes.
    pub fn on_select(self, f: fn(usize) -> M) -> Self {
        self.on(Trigger::Select, Handler::Index(f))
    }

    /// Sends `f(row)` on double click or Enter.
    pub fn on_activate(self, f: fn(usize) -> M) -> Self {
        self.on(Trigger::Activate, Handler::Index(f))
    }

    /// Sends `f(row)` on right click (open a menu with [`Ui::popup_menu`]). In a
    /// multi-select list a right click on an unselected row selects only it (on a selected
    /// one the selection is kept), and a right click below the last row sends
    /// `f(usize::MAX)` (the menu of the empty area).
    pub fn on_context_menu(self, f: fn(usize) -> M) -> Self {
        self.on(Trigger::Context, Handler::Index(f))
    }

    /// Multi-selection: Ctrl+click toggles a row, Shift+click and Shift+arrows extend from
    /// the anchor, Ctrl+arrows move the cursor alone (Ctrl+Space toggles it), Ctrl+A selects
    /// everything and a click below the rows clears the selection. `on_select` then reports
    /// the cursor row (`usize::MAX` when the selection became empty) after every change;
    /// read the rows with [`Ui::selection`], set them with [`Ui::set_selection`].
    pub fn multi_select(mut self) -> Self {
        self.list().multi = true;
        self
    }

    /// Makes the header titles clickable: sends `f(column)` (sort by it; show the arrow
    /// with [`Ui::set_list_sort`]).
    pub fn on_header_click(mut self, f: fn(usize) -> M) -> Self {
        self.list().header_clicks = true;
        self.on(Trigger::HeaderClick, Handler::Index(f))
    }
}

// --- canvas -----------------------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::Canvas> {
    /// Sends `f(event)` for every pointer/keyboard/resize event of the canvas.
    pub fn on_event(self, f: fn(CanvasEvent) -> M) -> Self {
        self.on(Trigger::Canvas, Handler::Canvas(f))
    }

    /// Lets the canvas take keyboard focus (click or Tab) to receive keys and text.
    pub fn focusable(mut self) -> Self {
        if let Kind::Canvas(c) = self.kind() {
            c.focusable = true;
        }
        self
    }

    /// Delivers Tab / Shift+Tab to the canvas as keys instead of moving the focus (a
    /// terminal needs them for completion).
    pub fn capture_tab(mut self) -> Self {
        if let Kind::Canvas(c) = self.kind() {
            c.tab = true;
        }
        self
    }

    /// Cursor shape over the canvas.
    pub fn cursor(mut self, c: CursorShape) -> Self {
        if let Kind::Canvas(cw) = self.kind() {
            cw.cursor = c;
        }
        self
    }
}

// --- plain ------------------------------------------------------------------------------------

impl<'a, M: Clone + 'static> WidgetRef<'a, M, marker::Plain> {
    /// Colour of an icon.
    pub fn tone(mut self, t: Tone) -> Self {
        if let Kind::Icon(i) = self.kind() {
            i.tone = t;
        }
        self
    }
}
