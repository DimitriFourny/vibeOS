//! # vibe-ui — the widget toolkit of vibeOS
//!
//! A retained-mode toolkit for the content area of a window. It is a pure library (no
//! syscalls, no globals, no clock): the host feeds it events with a timestamp, lets the app
//! react to the messages it produces, and asks it to paint into a [`vibe_gfx::Canvas`]. Only
//! what changed is repainted, and the repainted [`Region`] is returned for the compositor.
//!
//! ## Writing an app
//!
//! App state lives in a plain struct. The widget tree is **built once**; widgets report
//! interaction as **messages** of the app's own type (usually an `enum`); the app reacts in
//! `update` by changing its state and poking the few widgets that must change through their
//! [`WidgetId`] handles. Nothing is rebuilt per event, and a changed label repaints only
//! itself.
//!
//! ```
//! use vibe_ui::*;
//!
//! #[derive(Clone)]
//! enum Msg { Add, Reset, Name, Loud(bool) }
//!
//! struct Counter { count: u32, label: WidgetId, name: WidgetId }
//!
//! impl Counter {
//!     fn new(ui: &mut Ui<Msg>) -> Counter {
//!         let mut c = Counter { count: 0, label: WidgetId::NONE, name: WidgetId::NONE };
//!         ui.build(|b| {
//!             b.column().padding(20).spacing(12).fill().children(|b| {
//!                 b.title("Counter");
//!                 b.label("Clicked 0 times").bind(&mut c.label);
//!                 b.text_field("").placeholder("Your name").on_change(Msg::Name).bind(&mut c.name);
//!                 b.row().spacing(8).children(|b| {
//!                     b.switch(false).text("Loud").on_toggle(Msg::Loud);
//!                     b.spacer();
//!                     b.button("Reset").on_click(Msg::Reset);
//!                     b.button("Add one").primary().default_button().on_click(Msg::Add);
//!                 });
//!             });
//!         });
//!         c
//!     }
//! }
//!
//! impl App for Counter {
//!     type Msg = Msg;
//!     fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
//!         match msg {
//!             Msg::Add => self.count += 1,
//!             Msg::Reset => self.count = 0,
//!             Msg::Name => ui.set_title(ui.text(self.name).to_string().as_str()),
//!             Msg::Loud(on) => ui.set_text(self.label, if on { "LOUD!" } else { "quiet" }),
//!         }
//!         ui.set_text(self.label, &format!("Clicked {} times", self.count));
//!     }
//! }
//!
//! // --- what the OS glue does (here: a test) ---
//! # let ui_font = leak_font(include_bytes!("../../../assets/fonts/Lato-Regular.ttf")).unwrap();
//! # let light = leak_font(include_bytes!("../../../assets/fonts/Lato-Light.ttf")).unwrap();
//! # let mono = leak_font(include_bytes!("../../../assets/fonts/SourceCodePro-Regular.ttf")).unwrap();
//! let fonts = Fonts { ui: ui_font, light, mono };
//! let mut ui = Ui::new(Theme::light(fonts), Size::new(360, 200));
//! let mut app = Counter::new(&mut ui);
//! let mut surface = vibe_gfx::Surface::new(360, 200);
//!
//! let damage = ui.paint(&mut surface.canvas()); // first frame: everything
//! assert_eq!(damage.bounds(), Rect::new(0, 0, 360, 200));
//!
//! ui.dispatch(&mut app, Event::KeyDown { key: Key::Enter, mods: Modifiers::NONE }, 1000);
//! assert_eq!(app.count, 1); // Enter activated the default button
//! let damage = ui.paint(&mut surface.canvas());
//! assert!(damage.area() < 360 * 40); // only the label was repainted
//! assert!(!ui.needs_paint() && ui.next_deadline().is_none()); // idle: no work, no wake-ups
//! ```
//!
//! ## Building widgets
//!
//! [`Ui::build`] hands out a [`Builder`]; each method appends one widget and returns a
//! [`WidgetRef`] whose chainable methods configure it — layout (`width`, `height`, `fill`,
//! `flex`, `min_width`, `align`, ...), messages (`on_click`, `on_toggle`, ...), looks
//! (`primary`, `dim`, `small`, ...), `enabled`, `visible`, `tooltip`. `.bind(&mut slot)` or
//! `.id()` keeps the [`WidgetId`] for later. Containers (`column`, `row`, `stack`, `card`,
//! `scroll`) take their children in `.children(|b| ...)` and have `spacing`, `padding`,
//! `insets`, `justify`, `align_items` and `style` ([`PanelStyle`]: toolbar, status bar,
//! sidebar, card, ...).
//!
//! | Builder method | Widget | Messages |
//! |---|---|---|
//! | [`label`](Builder::label), [`heading`](Builder::heading), [`title`](Builder::title), [`caption`](Builder::caption) | text; `.wrap()`, `.max_lines(n)`, elides with "…" | — |
//! | [`button`](Builder::button), [`icon_button`](Builder::icon_button) | push button; `.primary()`, `.destructive()`, `.flat()`, `.icon(..)`, `.default_button()` (Enter), `.cancel_button()` (Escape) | `on_click(M)` |
//! | [`checkbox`](Builder::checkbox), [`switch`](Builder::switch) | on/off | `on_toggle(fn(bool) -> M)` |
//! | [`radio`](Builder::radio), [`segmented`](Builder::segmented), [`tabs`](Builder::tabs), [`dropdown`](Builder::dropdown) | one of many | `on_select(fn(usize) -> M)` |
//! | [`slider`](Builder::slider) | value in a range; `.step(s)` | `on_change(fn(f32) -> M)` |
//! | [`progress`](Builder::progress) | 0..1 bar | — |
//! | [`text_field`](Builder::text_field) | one line; `.placeholder(..)` | `on_change(M)`, `on_submit(M)` |
//! | [`text_area`](Builder::text_area) | multi-line editor; `.mono()`, `.wrap(..)`, `.line_numbers(..)`, `.tab_indents(..)`, `.read_only(..)`, `.plain()`, `.options(..)` | `on_change(M)`, `on_select`, `on_context_menu` (`fn(usize) -> M`, caret offset) |
//! | [`list`](Builder::list) | virtualized rows from a [`ListModel`]; `.columns(..)`, `.header(true)`, `.multi_select()` | `on_select`, `on_activate`, `on_context_menu`, `on_header_click` (`fn(usize) -> M`) |
//! | [`canvas`](Builder::canvas) | pixels the app draws ([`Ui::draw_canvas`]) | `on_event(fn(CanvasEvent) -> M)` |
//! | [`icon`](Builder::icon), [`separator`](Builder::separator), [`spacer`](Builder::spacer) | decoration | — |
//!
//! `fn(..) -> M` handlers accept enum variant constructors (`Msg::Volume`) and closures
//! that capture nothing (`|v| Msg::Volume(v as u8)`). Read current values with
//! [`Ui::text`], [`Ui::checked`], [`Ui::value`], [`Ui::selected`]; change them with
//! [`Ui::set_text`], [`Ui::set_checked`], [`Ui::set_value`], [`Ui::set_selected`],
//! [`Ui::set_items`], [`Ui::set_enabled`], [`Ui::set_visible`], [`Ui::set_role`],
//! [`Ui::focus`] — setters never send messages. Replace a container's content with
//! [`Ui::rebuild`] (old handles become inert). Lists also have [`Ui::selection`] /
//! [`Ui::set_selection`] (multi-selection), [`Ui::set_list_sort`] (the header's sort arrow),
//! [`Ui::set_columns`] and the row-level [`Ui::list_model_mut_rows`] /
//! [`Ui::list_rows_changed`]; text inputs [`Ui::select_text`].
//!
//! Window-level hooks: [`Ui::on_key`] (shortcuts: key presses nothing else used),
//! [`Ui::on_focus_change`], [`Ui::on_resize`], [`Ui::on_close_requested`]. In-window dialogs:
//! [`Ui::open_modal`] (see below).
//!
//! ## Lists, menus, canvases and timers
//!
//! ```
//! use vibe_ui::*;
//!
//! #[derive(Clone)]
//! enum Msg { Context(usize), Delete, Plot(CanvasEvent), Sample }
//!
//! struct Monitor { procs: WidgetId, plot: WidgetId, load: Vec<u8> }
//!
//! impl Monitor {
//!     fn new(ui: &mut Ui<Msg>) -> Monitor {
//!         let mut m = Monitor { procs: WidgetId::NONE, plot: WidgetId::NONE, load: vec![] };
//!         let rows = VecModel { items: vec![
//!             ListItem::new("init").icon(Icon::Cpu, Tone::Dim).cell("0.1 %"),
//!             ListItem::new("compositor").icon(Icon::Grid, Tone::Accent).cell("2.4 %"),
//!         ]};
//!         ui.build(|b| {
//!             b.column().fill().padding(12).spacing(12).children(|b| {
//!                 // The app paints this one itself; it gets raw input and its size.
//!                 b.canvas(Color::TRANSPARENT).height(80).on_event(Msg::Plot).bind(&mut m.plot);
//!                 b.list(rows)
//!                     .columns(vec![Column::flex("Process", 1), Column::fixed("CPU", 70).right()])
//!                     .header(true)
//!                     .fill()
//!                     .on_context_menu(Msg::Context)
//!                     .bind(&mut m.procs);
//!             });
//!         });
//!         ui.after(1000, Msg::Sample); // a one-shot timer; re-arm it to repeat
//!         m
//!     }
//!
//!     fn redraw(&self, ui: &mut Ui<Msg>) {
//!         let load = &self.load;
//!         ui.draw_canvas(self.plot, |d| {
//!             let size = d.size();
//!             d.canvas.clear(d.theme.colors.surface);
//!             for (x, v) in load.iter().enumerate() {
//!                 let h = *v as i32 * size.h / 100;
//!                 d.canvas.fill_rect(Rect::new(x as i32 * 4, size.h - h, 3, h), d.theme.colors.accent);
//!             }
//!         });
//!     }
//! }
//!
//! impl App for Monitor {
//!     type Msg = Msg;
//!     fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
//!         match msg {
//!             Msg::Plot(CanvasEvent::Resized(_)) => self.redraw(ui),
//!             Msg::Plot(_) => {}
//!             Msg::Sample => {
//!                 self.load.push(42);
//!                 self.redraw(ui);
//!                 ui.after(1000, Msg::Sample);
//!             }
//!             Msg::Context(_row) => {
//!                 let at = ui.pointer().unwrap_or_default();
//!                 ui.popup_menu(at, vec![
//!                     MenuItem::new("Copy name", Msg::Sample).icon(Icon::Copy),
//!                     MenuItem::separator(),
//!                     MenuItem::new("Stop process", Msg::Delete).icon(Icon::Close).danger(),
//!                 ], None);
//!             }
//!             Msg::Delete => {
//!                 let row = ui.selected(self.procs);
//!                 if let (Some(r), Some(model)) = (row, ui.list_model_mut::<VecModel>(self.procs)) {
//!                     model.items.remove(r);
//!                 }
//!             }
//!         }
//!     }
//! }
//! # let f = |b| leak_font(b).unwrap();
//! # let fonts = Fonts {
//! #     ui: f(include_bytes!("../../../assets/fonts/Lato-Regular.ttf")),
//! #     light: f(include_bytes!("../../../assets/fonts/Lato-Light.ttf")),
//! #     mono: f(include_bytes!("../../../assets/fonts/SourceCodePro-Regular.ttf")),
//! # };
//! let mut ui = Ui::new(Theme::dark(fonts), Size::new(400, 300));
//! let mut app = Monitor::new(&mut ui);
//! ui.dispatch(&mut app, Event::Tick, 0); // start-up: first layout, canvas sizes
//! assert_eq!(ui.next_deadline(), Some(1000)); // only the timer is pending
//! ui.dispatch(&mut app, Event::Tick, 1000);
//! assert_eq!(app.load.len(), 1);
//! // Right-click the second row: the app opens its menu, picking "Stop process" deletes it.
//! let r = ui.rect(app.procs);
//! let row = Point::new(r.x + 40, r.y + 30 + 30 + 15); // header + first row + half a row
//! ui.dispatch(&mut app, Event::PointerDown { pos: row, button: MouseButton::Right, mods: Modifiers::NONE }, 1100);
//! assert!(ui.popup_open());
//! ui.dispatch(&mut app, Event::KeyDown { key: Key::Up, mods: Modifiers::NONE }, 1200); // last entry
//! ui.dispatch(&mut app, Event::KeyDown { key: Key::Enter, mods: Modifiers::NONE }, 1300);
//! assert_eq!(ui.list_model::<VecModel>(app.procs).unwrap().items.len(), 1);
//! ```
//!
//! ## Text editing
//!
//! A text area is a complete plain-text editor that stays fast on megabyte documents: a line
//! index finds rows in O(log n), an edit re-wraps only its paragraph, and only changed rows
//! (or just the caret, for a blink) are repainted. [`TextAreaOptions`] (wrap or horizontal
//! scrolling, line-number gutter, current-line tint, read-only, Tab indentation and
//! auto-indent, frameless look, font size) are read and set with [`Ui::text_options`] /
//! [`Ui::set_text_options`]. The app drives it with [`Ui::load_text`] (verbatim, no copy),
//! [`Ui::select_text`], [`Ui::replace_text`], [`Ui::replace_ranges`] (one undo step),
//! [`Ui::text_undo`], [`Ui::text_position`] (line, column, line count), [`Ui::line_offset`],
//! [`Ui::set_highlights`] (search matches) and [`Ui::text_revision`] (equal to a saved value
//! = unmodified, also after undo). Undo keeps only what changed.
//!
//! ## Shortcuts and dialogs
//!
//! [`Ui::on_key`] receives the key presses nothing in the window used, with the focused
//! widget (keyboard shortcuts). [`Ui::open_modal`] builds a subtree over a dimmed window that
//! takes all input until [`Ui::close_modal`]: clicks outside it are swallowed, Tab cycles
//! inside it, Enter/Escape find its default/cancel buttons, [`Ui::on_modal_key`] replaces
//! the window's key hook meanwhile, and the previous focus comes back when it closes.
//! `vibe_app::dialogs` builds the standard dialogs on it; apps build their own the same way.
//! [`Ui::post`] queues a message for the app.
//!
//! ## Layout
//!
//! Rows and columns place children along their axis with `spacing` and `padding`. Each child
//! gets its intrinsic size (text-sized buttons and labels need no manual sizes) unless it is
//! flexible (`.flex(w)` / `.fill()`): flexible children share the free space by weight,
//! honouring `min_*`/`max_*`. Cross axis: columns stretch children by default, rows centre
//! them (`.align(..)` per child, `.align_items(..)` per container). `stack` overlays
//! children; `scroll` is a column that scrolls vertically (wheel, draggable scrollbar, and
//! automatically to reveal the focused widget). Give scroll views, lists, text areas and
//! canvases a size or `.fill()`.
//!
//! ## Keyboard
//!
//! Tab / Shift+Tab move focus (with a visible focus ring); Enter activates the default
//! button, Escape the cancel button or closes a popup; Space toggles/activates the focused
//! control; arrows move within sliders, radio groups, segmented controls, dropdowns and
//! lists; text inputs support Ctrl/Alt word jumps, Shift selection, Home/End, Ctrl+A/C/X/V
//! and Ctrl+Z / Ctrl+Shift+Z.
//!
//! ## The host contract (OS glue)
//!
//! The toolkit never blocks, allocates only when something changes, and never reads a clock.
//! The glue owns the window surface, the event source and the clock:
//!
//! 1. **Start**: parse fonts once ([`leak_font`]), create `Ui::new(theme, content_size)`,
//!    build the app, then `ui.dispatch(&mut app, Event::Tick, now)` once (first layout;
//!    canvases learn their size) and paint.
//! 2. **Input**: translate each compositor event into an [`Event`] (content-area
//!    coordinates; `Key::Char` for shortcuts *and* a separate [`Event::Text`] for typed text,
//!    except while Ctrl/Logo is held) and call [`Ui::dispatch`] (or [`Ui::handle_event`]
//!    followed by [`Ui::next_message`] until `None`) with a monotonic `now` in ms. On resize,
//!    reallocate the surface first, then send [`Event::Resize`].
//! 3. **Paint**: after a batch of events, if [`Ui::needs_paint`], call [`Ui::paint`] on a
//!    canvas over the window surface and send the returned [`Region`] (the only pixels that
//!    changed) to the compositor. Never needed otherwise.
//! 4. **Requests**: perform [`Ui::take_requests`]: [`Request::SetTitle`],
//!    [`Request::SetCursor`], [`Request::SetClipboard`], [`Request::Close`]; answer
//!    [`Request::GetClipboard`] by dispatching [`Event::Paste`].
//! 5. **Sleep** until the next input or [`Ui::next_deadline`] (absolute ms); at the deadline
//!    dispatch [`Event::Tick`]. `None` means "sleep until input": with no animation, no caret
//!    blinking (it stops after 10 s of inactivity) and no timer, a window costs nothing.
//!
//! ## UI scale
//!
//! Every size an app gives the toolkit — builder `width`/`height`/`min_*`/`max_*`,
//! `spacing`, `padding`/`insets`, icon sizes, list column widths and row heights, a text
//! area's font size — is in **logical units**. [`Theme::scaled`] (or [`Ui::set_scale`])
//! picks a [`Scale`] (100, 125, 150, 175 or 200 %) and the toolkit converts at layout and
//! paint time; layout, hit-testing, damage and painting stay in integer physical pixels and
//! text and icons are rasterized natively at the scaled size. A [`canvas`](Builder::canvas)
//! is physical: its paint closure scales its own lengths with [`CanvasDraw::px`] and its size
//! comes in pixels. At 100 % the output is exactly the unscaled one.
//!
//! ## Theme and icons
//!
//! [`Theme::light`] and [`Theme::dark`] are the vibeOS looks: calm grey-green neutrals, one
//! deep teal accent, 6 px corners, hairline borders and a gapped two-pixel focus ring. All
//! fields are public; switch at runtime with [`Ui::set_theme`]. [`Icon`] holds the desktop's
//! 50 line icons on a 24-unit grid; [`IconCache`] rasterizes each size once and draws by
//! colour from the cached mask.
//!
//! ## Cost model
//!
//! Widgets are nodes in an arena, dispatched by `match` (no trait objects, no per-widget
//! generics; only the thin [`Ui`] layer is generic over the message type). A changed widget
//! repaints only its own rectangle; layout re-runs only along the path from a widget whose
//! size changed to the first ancestor whose size did not. Lists only touch visible rows.
//! [`Ui::stats`] exposes counters to verify this.
#![no_std]
#![warn(missing_docs)]
#![allow(clippy::neg_cmp_op_on_partial_ord)]

extern crate alloc;
#[cfg(test)]
extern crate std;

mod anim;
mod build;
mod core;
mod edit;
mod event;
mod icons;
mod indent;
mod layout;
mod math;
mod modal;
mod node;
mod paint;
mod popup;
mod render;
mod rows;
pub mod textlayout;
mod theme;
mod ui;
mod widgets;

pub use vibe_gfx::{Canvas, Color, Font, Point, Rect, Region, Size};

pub use crate::anim::Anim;
pub use crate::build::{marker, Builder, WidgetRef};
pub use crate::core::Stats;
pub use crate::edit::EditBuffer;
pub use crate::event::{CursorShape, Event, Key, Modifiers, MouseButton, Request};
pub use crate::icons::{icon_ops, rasterize_icon, Icon, IconCache, IconOp};
pub use crate::node::{Align, Insets, Justify, WidgetId};
pub use crate::paint::TextRole;
pub use crate::popup::MenuItem;
pub use crate::theme::{leak_font, Fonts, Palette, Scale, Theme, ACCENT_DARK, ACCENT_LIGHT};
pub use crate::ui::{App, CanvasDraw, KeyHook, Ui};
pub use crate::widgets::list::{Column, ListItem, ListModel, Row, RowPaint, VecModel, MAX_CELLS};
pub use crate::widgets::textarea::{TextAreaOptions, TextPosition, TextStats};
pub use crate::widgets::{ButtonStyle, CanvasEvent, PanelStyle, TextAlign, Tone};
