//! Built-in widgets. Each widget is a plain struct with `measure`, `paint` and `event`
//! functions; [`Kind`] dispatches to them with a `match` (no trait objects, no generics).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Color, Point, Rect, Region, Size};

use crate::event::{CursorShape, Key, Modifiers, MouseButton, Request};
use crate::node::{Insets, WidgetId};
use crate::paint::Painter;
use crate::theme::Theme;

pub(crate) mod basic;
pub(crate) mod button;
pub(crate) mod canvas;
pub(crate) mod choice;
pub(crate) mod list;
pub(crate) mod scroll;
pub(crate) mod slider;
pub(crate) mod textarea;
pub(crate) mod textfield;

pub(crate) use basic::{IconView, Label, Progress};
pub(crate) use button::{Button, Check};
pub(crate) use canvas::CanvasWidget;
pub(crate) use choice::{Dropdown, Radio, Segmented};
pub(crate) use list::{ListModel, ListView};
pub(crate) use scroll::{ScrollBar, ScrollView};
pub(crate) use slider::Slider;
pub(crate) use textarea::TextArea;
pub(crate) use textfield::TextField;

/// A semantic colour for text and icons.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    /// Primary text colour.
    #[default]
    Normal,
    /// Secondary text colour.
    Dim,
    /// The accent colour.
    Accent,
    /// Danger / error.
    Danger,
    /// Success.
    Success,
    /// Warning.
    Warning,
    /// An explicit colour.
    Custom(Color),
}

impl Tone {
    /// Resolves the tone against a theme.
    pub fn color(self, t: &Theme) -> Color {
        match self {
            Tone::Normal => t.colors.text,
            Tone::Dim => t.colors.text_dim,
            Tone::Accent => t.colors.accent,
            Tone::Danger => t.colors.danger,
            Tone::Success => t.colors.success,
            Tone::Warning => t.colors.warning,
            Tone::Custom(c) => c,
        }
    }
}

/// Horizontal alignment of text inside its box.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TextAlign {
    /// Left.
    #[default]
    Left,
    /// Centred.
    Center,
    /// Right.
    Right,
}

/// Visual style of a [`button`](crate::Builder::button).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonStyle {
    /// Neutral filled button.
    #[default]
    Secondary,
    /// Accent-filled call to action.
    Primary,
    /// Red, for destructive actions.
    Destructive,
    /// No background until hovered: toolbars and icon buttons.
    Flat,
}

/// Background of a container.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelStyle {
    /// Transparent.
    #[default]
    None,
    /// The window background colour.
    Window,
    /// A raised card: surface colour, hairline border, large radius.
    Card,
    /// A toolbar band: chrome colour with a bottom hairline.
    Toolbar,
    /// A status bar band: chrome colour with a top hairline.
    StatusBar,
    /// A sidebar: chrome colour with a right hairline.
    Sidebar,
    /// A plain fill.
    Fill(Color),
}

/// Direction a container lays its children out in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Axis {
    Row,
    Column,
    Stack,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Panel {
    pub axis: Axis,
    pub spacing: i32,
    pub padding: Insets,
    pub justify: crate::node::Justify,
    pub align: crate::node::Align,
    pub style: PanelStyle,
}

impl Panel {
    pub fn new(axis: Axis) -> Panel {
        let align = match axis {
            Axis::Row => crate::node::Align::Center,
            _ => crate::node::Align::Stretch,
        };
        Panel { axis, spacing: 0, padding: Insets::default(), justify: crate::node::Justify::Start, align, style: PanelStyle::None }
    }

    /// Spacing and padding in pixels at `s`.
    #[inline]
    pub fn scaled(&self, s: crate::Scale) -> Panel {
        if s.is_one() {
            return *self;
        }
        Panel { spacing: s.px(self.spacing), padding: self.padding.scaled(s), ..*self }
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect) {
        let c = &p.t.colors;
        let l = p.t.line();
        match self.style {
            PanelStyle::None => {}
            PanelStyle::Window => p.c.fill_rect(r, c.bg),
            PanelStyle::Fill(col) => p.c.fill_rect(r, col),
            PanelStyle::Card => {
                let (fill, border) = (c.surface, c.border);
                p.panel(r, p.t.radius_large, fill, border);
            }
            PanelStyle::Toolbar => {
                p.c.fill_rect(r, c.chrome);
                p.c.fill_rect(Rect::new(r.x, r.bottom() - l, r.w, l), c.border);
            }
            PanelStyle::StatusBar => {
                p.c.fill_rect(r, c.chrome);
                p.c.fill_rect(Rect::new(r.x, r.y, r.w, l), c.border);
            }
            PanelStyle::Sidebar => {
                p.c.fill_rect(r, c.chrome);
                p.c.fill_rect(Rect::new(r.right() - l, r.y, l, r.h), c.border);
            }
        }
    }
}

/// Raw input delivered to a [`canvas`](crate::Builder::canvas) widget, in coordinates local
/// to the canvas.
#[derive(Clone, Debug, PartialEq)]
pub enum CanvasEvent {
    /// A button was pressed over the canvas (it now receives moves until release).
    PointerDown {
        /// Local position.
        pos: Point,
        /// Button.
        button: MouseButton,
        /// Modifiers.
        mods: Modifiers,
    },
    /// The pointer moved over the canvas, or anywhere while a button pressed on it is held.
    PointerMove {
        /// Local position.
        pos: Point,
        /// True while a button pressed on the canvas is held.
        dragging: bool,
    },
    /// A button pressed on the canvas was released.
    PointerUp {
        /// Local position.
        pos: Point,
        /// Button.
        button: MouseButton,
    },
    /// The pointer left the canvas.
    PointerLeave,
    /// Wheel scroll over the canvas (pixels; see [`Event::Scroll`](crate::Event::Scroll)).
    Scroll {
        /// Horizontal delta.
        dx: i32,
        /// Vertical delta.
        dy: i32,
    },
    /// A key went down while the canvas had focus (Tab is kept for focus traversal).
    KeyDown {
        /// Key.
        key: Key,
        /// Modifiers.
        mods: Modifiers,
    },
    /// A key was released while the canvas had focus.
    KeyUp {
        /// Key.
        key: Key,
        /// Modifiers.
        mods: Modifiers,
    },
    /// Text input while focused.
    Text(char),
    /// Clipboard text delivered while focused (after the app sent
    /// [`Request::GetClipboard`](crate::Request::GetClipboard)).
    Paste(String),
    /// The canvas got a new size (or the theme changed); its pixels were cleared to its
    /// background, redraw now.
    Resized(Size),
    /// Keyboard focus gained (`true`) or lost.
    Focus(bool),
}

/// What a widget reports to the app (mapped to app messages by [`Ui`](crate::Ui)).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    Click,
    Toggle(bool),
    Value(f32),
    Changed,
    Submit,
    Select(usize),
    Activate(usize),
    Context(usize),
    /// A clickable list header title was clicked (column index).
    HeaderClick(usize),
    Canvas(CanvasEvent),
    /// An entry of an app-opened popup menu was picked.
    MenuPick(usize),
    /// A popup menu closed without a pick.
    MenuDismiss,
    /// A key press nothing in the window used (window shortcuts, see `Ui::on_key`).
    Key(Key, Modifiers),
}

/// Internal event delivered to one widget.
#[derive(Clone, Copy, Debug)]
pub(crate) enum WEvent<'a> {
    Down { pos: Point, button: MouseButton, mods: Modifiers, clicks: u8 },
    /// `captured`: this widget holds the pointer capture (a button pressed on it is held).
    Move { pos: Point, captured: bool },
    Up { pos: Point, button: MouseButton },
    Scroll { dx: i32, dy: i32 },
    Key { key: Key, mods: Modifiers },
    KeyUp { key: Key, mods: Modifiers },
    Text(char),
    Paste(&'a str),
    Leave,
    Focus(bool),
}

/// A popup the widget asks the core to open.
pub(crate) struct PopupRequest {
    pub entries: Vec<crate::popup::MenuEntry>,
    pub anchor: Rect,
    pub checked: Option<usize>,
}

/// Side effects of handling one event, collected by the core.
#[derive(Default)]
pub(crate) struct Out {
    pub repaint: bool,
    pub damage: Region,
    /// The widget's children must be re-positioned (scrolling), its own size is unchanged.
    pub rearrange: bool,
    pub animate: bool,
    pub actions: Vec<(WidgetId, Action)>,
    pub requests: Vec<Request>,
    pub popup: Option<PopupRequest>,
    pub reset_blink: bool,
    pub reveal: Option<Rect>,
    pub cursor: Option<CursorShape>,
}

impl Out {
    pub fn rearrange(&mut self) {
        self.rearrange = true;
        self.repaint = true;
    }

    pub fn reset(&mut self) {
        self.repaint = false;
        self.damage.clear();
        self.rearrange = false;
        self.animate = false;
        self.popup = None;
        self.reset_blink = false;
        self.reveal = None;
        self.cursor = None;
    }
}

/// Event context: the widget's situation plus the effect collector.
pub(crate) struct WCx<'a> {
    pub t: &'a Theme,
    pub now: u64,
    pub id: WidgetId,
    pub rect: Rect,
    pub out: &'a mut Out,
}

impl WCx<'_> {
    pub fn repaint(&mut self) {
        self.out.repaint = true;
    }
    pub fn damage(&mut self, r: Rect) {
        self.out.damage.add(r);
    }
    pub fn animate(&mut self) {
        self.out.animate = true;
    }
    pub fn action(&mut self, a: Action) {
        self.out.actions.push((self.id, a));
    }
    pub fn request(&mut self, r: Request) {
        self.out.requests.push(r);
    }
}

/// The paint-time state of a widget.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct State {
    /// Hover highlight, animated 0..=255.
    pub hover: u8,
    /// Pressed (button held on it, pointer inside).
    pub pressed: bool,
    pub focused: bool,
    /// Draw a focus ring (keyboard navigation in progress).
    pub ring: bool,
    pub enabled: bool,
    /// The window has keyboard focus.
    pub active: bool,
}

pub(crate) enum Kind {
    Panel(Panel),
    Scroll(ScrollView),
    Label(Label),
    Button(Button),
    Check(Check),
    Radio(Radio),
    Slider(Slider),
    Progress(Progress),
    TextField(Box<TextField>),
    TextArea(Box<TextArea>),
    List(Box<ListView>),
    Separator,
    Spacer,
    Segmented(Segmented),
    Dropdown(Dropdown),
    Canvas(Box<CanvasWidget>),
    Icon(IconView),
}

impl Kind {
    /// Receives pointer input (hit-test target).
    pub fn interactive(&self) -> bool {
        !matches!(self, Kind::Panel(_) | Kind::Label(_) | Kind::Separator | Kind::Spacer | Kind::Progress(_) | Kind::Icon(_))
    }

    /// Can hold keyboard focus.
    pub fn focusable(&self) -> bool {
        match self {
            Kind::Canvas(c) => c.focusable,
            Kind::Scroll(_) => false,
            k => k.interactive(),
        }
    }

    /// Shows hover feedback (hover animation).
    pub fn hoverable(&self) -> bool {
        matches!(self, Kind::Button(_) | Kind::Check(_) | Kind::Slider(_) | Kind::Dropdown(_) | Kind::TextField(_))
            || matches!(self, Kind::TextArea(a) if !a.opts.plain)
    }

    pub fn cursor(&self) -> CursorShape {
        match self {
            Kind::TextField(_) | Kind::TextArea(_) => CursorShape::Text,
            Kind::Canvas(c) => c.cursor,
            _ => CursorShape::Default,
        }
    }

    /// Leaf intrinsic size (containers are measured by the layout code).
    pub fn measure(&mut self, t: &Theme, avail: i32) -> Size {
        match self {
            Kind::Panel(_) | Kind::Scroll(_) => Size::new(0, 0),
            Kind::Label(l) => l.measure(t, avail),
            Kind::Button(b) => b.measure(t),
            Kind::Check(c) => c.measure(t),
            Kind::Radio(r) => r.measure(t),
            Kind::Slider(_) => Size::new(t.px(160), t.px(24)),
            Kind::Progress(_) => Size::new(t.px(160), t.px(6)),
            Kind::TextField(f) => f.measure(t),
            Kind::TextArea(a) => a.measure(t),
            Kind::List(l) => l.measure(t),
            Kind::Separator => Size::new(t.line(), t.line()),
            Kind::Spacer => Size::new(0, 0),
            Kind::Segmented(s) => s.measure(t),
            Kind::Dropdown(d) => d.measure(t),
            Kind::Canvas(_) => Size::new(t.px(64), t.px(64)),
            Kind::Icon(i) => Size::new(t.px(i.size), t.px(i.size)),
        }
    }

    /// Called after the node got its final rect (wrap text, resize buffers, clamp scroll).
    pub fn arranged(&mut self, t: &Theme, r: Rect, out: &mut Out, id: WidgetId) {
        match self {
            Kind::Label(l) => l.arranged(t, r),
            Kind::TextArea(a) => a.arranged(t, r),
            Kind::TextField(f) => f.arranged(t, r),
            Kind::List(l) => l.arranged(t, r),
            Kind::Segmented(s) => s.arranged(t, r),
            Kind::Canvas(c) => {
                if c.arranged(r) {
                    out.actions.push((id, Action::Canvas(CanvasEvent::Resized(r.size()))));
                }
            }
            _ => {}
        }
    }

    pub fn paint(&self, p: &mut Painter<'_, '_>, r: Rect, s: State) {
        match self {
            Kind::Panel(pl) => pl.paint(p, r),
            Kind::Scroll(sv) => sv.panel.paint(p, r),
            Kind::Label(l) => l.paint(p, r, s),
            Kind::Button(b) => b.paint(p, r, s),
            Kind::Check(c) => c.paint(p, r, s),
            Kind::Radio(x) => x.paint(p, r, s),
            Kind::Slider(x) => x.paint(p, r, s),
            Kind::Progress(x) => x.paint(p, r),
            Kind::TextField(x) => x.paint(p, r, s),
            Kind::TextArea(x) => x.paint(p, r, s),
            Kind::List(x) => x.paint(p, r, s),
            Kind::Separator => {
                let (c, l) = (p.t.colors.border, p.t.line());
                if r.w >= r.h {
                    p.c.fill_rect(Rect::new(r.x, r.y + (r.h - l + 1) / 2, r.w, l), c);
                } else {
                    p.c.fill_rect(Rect::new(r.x + (r.w - l + 1) / 2, r.y, l, r.h), c);
                }
            }
            Kind::Spacer => {}
            Kind::Segmented(x) => x.paint(p, r, s),
            Kind::Dropdown(x) => x.paint(p, r, s),
            Kind::Canvas(x) => x.paint(p, r, s),
            Kind::Icon(x) => x.paint(p, r),
        }
    }

    /// Painted after the children (scrollbars over content).
    pub fn paint_over(&self, p: &mut Painter<'_, '_>, r: Rect) {
        if let Kind::Scroll(sv) = self {
            sv.bar.paint(p, r);
        }
    }

    pub fn event(&mut self, e: &WEvent<'_>, cx: &mut WCx<'_>) -> bool {
        match self {
            Kind::Button(b) => b.event(e, cx),
            Kind::Check(c) => c.event(e, cx),
            Kind::Radio(r) => r.event(e, cx),
            Kind::Slider(s) => s.event(e, cx),
            Kind::TextField(f) => f.event(e, cx),
            Kind::TextArea(a) => a.event(e, cx),
            Kind::List(l) => l.event(e, cx),
            Kind::Segmented(s) => s.event(e, cx),
            Kind::Dropdown(d) => d.event(e, cx),
            Kind::Canvas(c) => c.event(e, cx),
            Kind::Scroll(s) => s.event(e, cx),
            _ => false,
        }
    }

    /// True while a widget-specific animation (knob slide, pill slide) is running.
    pub fn animating(&self, now: u64) -> bool {
        match self {
            Kind::Check(c) => c.anim.running(now),
            Kind::Segmented(s) => s.anim.running(now),
            Kind::TextArea(a) => a.autoscroll.is_some(),
            _ => false,
        }
    }

    /// Next caret blink transition for focused text inputs.
    pub fn blink_deadline(&self, now: u64) -> Option<u64> {
        match self {
            Kind::TextField(f) => crate::widgets::textfield::blink_next(f.blink_start, now),
            Kind::TextArea(a) => crate::widgets::textfield::blink_next(a.blink_start, now),
            _ => None,
        }
    }

    /// The part a caret blink changes, when smaller than the widget (`None`: all of it).
    pub fn blink_rect(&self, t: &Theme) -> Option<Rect> {
        match self {
            Kind::TextArea(a) => a.caret_rect(t),
            _ => None,
        }
    }

    pub fn text(&self) -> Option<&str> {
        match self {
            Kind::Label(l) => Some(&l.text),
            Kind::Button(b) => Some(&b.text),
            Kind::Check(c) => Some(&c.text),
            Kind::TextField(f) => Some(f.buf.text()),
            Kind::TextArea(a) => Some(a.buf.text()),
            _ => None,
        }
    }
}

/// Copies `s` into `dst`, reusing its allocation. Returns false if unchanged.
pub(crate) fn assign(dst: &mut String, s: &str) -> bool {
    if dst == s {
        return false;
    }
    dst.clear();
    dst.push_str(s);
    true
}

/// Mixes the hover tint into `base` by the animated hover amount.
pub(crate) fn hover_mix(base: Color, hover: Color, amount: u8) -> Color {
    base.lerp(hover, amount)
}
