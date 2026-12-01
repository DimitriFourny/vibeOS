//! Layout math, hit-testing and event routing, focus traversal, text editing through events,
//! list virtualization, partial repaint and idle behaviour — all through the public API.

use std::cell::Cell;
use std::rc::Rc;

use vibe_gfx::Surface;
use vibe_ui::*;

#[path = "../examples/common/harness.rs"]
mod harness;

#[derive(Clone, Debug, PartialEq)]
enum Msg {
    Click(u32),
    Toggle(bool),
    Value(f32),
    Select(usize),
    Activate(usize),
    Changed,
    Submit,
    Canvas(CanvasEvent),
    Timer,
}

struct Env {
    ui: Ui<Msg>,
    surface: Surface<'static>,
    now: u64,
    msgs: Vec<Msg>,
}

impl Env {
    fn new(w: i32, h: i32, f: impl FnOnce(&mut Builder<'_, Msg>)) -> Env {
        let mut ui = Ui::new(Theme::light(harness::fonts()), Size::new(w, h));
        ui.build(f);
        let mut e = Env { ui, surface: Surface::new(w, h), now: 1000, msgs: Vec::new() };
        // Like the real glue: drain start-up messages (canvas sizes) before the first frame.
        e.ui.handle_event(Event::Tick, e.now);
        while let Some(m) = e.ui.next_message() {
            e.msgs.push(m);
        }
        e.paint();
        e
    }
    fn paint(&mut self) -> Region {
        self.ui.paint(&mut self.surface.canvas())
    }
    fn ev(&mut self, ev: Event) {
        self.now += 10;
        self.ui.handle_event(ev, self.now);
        while let Some(m) = self.ui.next_message() {
            self.msgs.push(m);
        }
    }
    fn tick_until_idle(&mut self) {
        for _ in 0..1000 {
            match self.ui.next_deadline() {
                Some(d) => {
                    self.now = d.max(self.now);
                    self.ui.handle_event(Event::Tick, self.now);
                    self.paint();
                }
                None => return,
            }
        }
        panic!("never went idle");
    }
    fn click(&mut self, p: Point) {
        self.ev(Event::PointerMove(p));
        self.ev(Event::PointerDown { pos: p, button: MouseButton::Left, mods: Modifiers::NONE });
        self.ev(Event::PointerUp { pos: p, button: MouseButton::Left });
    }
    fn key(&mut self, key: Key, mods: Modifiers) {
        self.ev(Event::KeyDown { key, mods });
    }
    fn typ(&mut self, s: &str) {
        for c in s.chars() {
            self.ev(Event::Text(c));
        }
    }
    fn center(&mut self, id: WidgetId) -> Point {
        let r = self.ui.rect(id);
        Point::new(r.x + r.w / 2, r.y + r.h / 2)
    }
}

// ---------------------------------------------------------------------------------------------
// Layout

#[test]
fn flex_distribution_padding_spacing() {
    let (mut a, mut b, mut c) = (WidgetId::NONE, WidgetId::NONE, WidgetId::NONE);
    let mut e = Env::new(400, 100, |bd| {
        bd.row().padding(10).spacing(10).fill().align_items(Align::Stretch).children(|bd| {
            bd.stack().width(50).bind(&mut a);
            bd.stack().flex(1).bind(&mut b);
            bd.stack().flex(3).bind(&mut c);
        });
    });
    // Inner width 380, two gaps of 10, fixed 50: 310 shared 1:3.
    assert_eq!(e.ui.rect(a), Rect::new(10, 10, 50, 80));
    assert_eq!(e.ui.rect(b), Rect::new(70, 10, 77, 80));
    assert_eq!(e.ui.rect(c), Rect::new(157, 10, 233, 80));
}

#[test]
fn flex_respects_min_and_max() {
    let (mut a, mut b, mut c) = (WidgetId::NONE, WidgetId::NONE, WidgetId::NONE);
    let mut e = Env::new(300, 50, |bd| {
        bd.row().fill().children(|bd| {
            bd.stack().flex(1).max_width(40).bind(&mut a);
            bd.stack().flex(1).bind(&mut b);
            bd.stack().flex(1).min_width(200).bind(&mut c);
        });
    });
    assert_eq!(e.ui.rect(a).w, 40);
    assert_eq!(e.ui.rect(c).w, 200);
    assert_eq!(e.ui.rect(b).w, 60, "the rest goes to the unconstrained child");
    assert_eq!(e.ui.rect(b).x, 40);
    assert_eq!(e.ui.rect(c).x, 100);
}

#[test]
fn cross_alignment_and_justify() {
    let (mut a, mut b, mut c, mut d) = (WidgetId::NONE, WidgetId::NONE, WidgetId::NONE, WidgetId::NONE);
    let mut e = Env::new(200, 200, |bd| {
        bd.column().fill().children(|bd| {
            // Row: children centred vertically by default.
            bd.row().height(100).justify(Justify::SpaceBetween).children(|bd| {
                bd.stack().size(20, 20).bind(&mut a);
                bd.stack().size(30, 40).align(Align::End).bind(&mut b);
            });
            // Column: children stretch horizontally by default.
            bd.column().justify(Justify::Center).fill().children(|bd| {
                bd.stack().height(10).bind(&mut c);
                bd.stack().size(50, 10).align(Align::Center).bind(&mut d);
            });
        });
    });
    assert_eq!(e.ui.rect(a), Rect::new(0, 40, 20, 20));
    assert_eq!(e.ui.rect(b), Rect::new(170, 60, 30, 40));
    // Second column has 100 px, content 20 px, centred.
    assert_eq!(e.ui.rect(c), Rect::new(0, 140, 200, 10));
    assert_eq!(e.ui.rect(d), Rect::new(75, 150, 50, 10));
}

#[test]
fn intrinsic_sizes_and_nesting() {
    let (mut btn, mut lbl, mut card, mut wrap) = (WidgetId::NONE, WidgetId::NONE, WidgetId::NONE, WidgetId::NONE);
    let t = Theme::light(harness::fonts());
    let mut e = Env::new(400, 300, |bd| {
        bd.row().padding(8).children(|bd| {
            bd.card().bind(&mut card).children(|bd| {
                bd.button("Continue").bind(&mut btn);
                bd.label("Hello").bind(&mut lbl);
            });
        });
        bd.column().width(120).children(|bd| {
            bd.label("one two three four five six seven eight").wrap().bind(&mut wrap);
        });
    });
    let tw = TextRole::Body.measure(&t, "Continue").ceil() as i32;
    let r = e.ui.rect(btn);
    assert_eq!(r.w, (tw + 2 * t.control_padding).max(80));
    assert_eq!(r.h, t.control_height);
    // Card: 16 px padding around the button and label, 12 px between them.
    let lh = TextRole::Body.line_height(&t);
    let cr = e.ui.rect(card);
    assert_eq!((cr.x, cr.y), (8, 8));
    assert_eq!(cr.h, 16 + t.control_height + 12 + lh + 16);
    assert_eq!(e.ui.rect(lbl).y, 8 + 16 + t.control_height + 12);
    // Wrapped label: several lines, never wider than its column.
    let wr = e.ui.rect(wrap);
    assert!(wr.w <= 120);
    assert!(wr.h >= 2 * lh && wr.h % lh == 0, "{wr:?}");
}

#[test]
fn scroll_extents_and_wheel() {
    let mut scroll = WidgetId::NONE;
    let mut first = WidgetId::NONE;
    let mut last = WidgetId::NONE;
    let mut e = Env::new(200, 200, |bd| {
        bd.scroll().fill().padding(10).spacing(10).bind(&mut scroll).children(|bd| {
            for k in 0..10 {
                let r = bd.stack().height(40);
                if k == 0 {
                    r.bind(&mut first);
                } else if k == 9 {
                    r.bind(&mut last);
                }
            }
        });
    });
    // Content: 10*40 + 9*10 + 20 = 510; viewport 200 → max offset 310.
    assert_eq!(e.ui.rect(first).y, 10);
    e.ev(Event::Scroll { pos: Point::new(100, 100), dx: 0, dy: 100 });
    assert_eq!(e.ui.rect(first).y, -90);
    e.ev(Event::Scroll { pos: Point::new(100, 100), dx: 0, dy: 10_000 });
    assert_eq!(e.ui.rect(first).y, 10 - 310);
    assert_eq!(e.ui.rect(last).bottom(), 200 - 10);
    e.ev(Event::Scroll { pos: Point::new(100, 100), dx: 0, dy: -10_000 });
    assert_eq!(e.ui.rect(first).y, 10);
    // Scrolling repaints the viewport only.
    e.paint();
    e.ev(Event::Scroll { pos: Point::new(100, 100), dx: 0, dy: 30 });
    let d = e.paint();
    assert!(d.bounds().contains_rect(&Rect::new(0, 0, 200, 200)) || d.area() >= 190 * 190);
}

// ---------------------------------------------------------------------------------------------
// Routing

#[test]
fn click_requires_press_and_release_inside() {
    let mut b = WidgetId::NONE;
    let mut e = Env::new(300, 100, |bd| {
        bd.row().padding(10).children(|bd| {
            bd.button("OK").on_click(Msg::Click(1)).bind(&mut b);
        });
    });
    let p = e.center(b);
    e.click(p);
    assert_eq!(e.msgs, vec![Msg::Click(1)]);
    e.msgs.clear();
    // Press inside, drag out, release outside: no click (capture keeps the button
    // informed, and it decides).
    e.ev(Event::PointerDown { pos: p, button: MouseButton::Left, mods: Modifiers::NONE });
    e.ev(Event::PointerMove(Point::new(250, 90)));
    e.ev(Event::PointerUp { pos: Point::new(250, 90), button: MouseButton::Left });
    assert!(e.msgs.is_empty());
    // Press outside, release inside: no click either.
    e.ev(Event::PointerDown { pos: Point::new(250, 90), button: MouseButton::Left, mods: Modifiers::NONE });
    e.ev(Event::PointerUp { pos: p, button: MouseButton::Left });
    assert!(e.msgs.is_empty());
    // Disabled buttons do nothing.
    e.ui.set_enabled(b, false);
    e.click(p);
    assert!(e.msgs.is_empty());
}

#[test]
fn canvas_gets_capture_enter_leave_and_local_coordinates() {
    let mut cv = WidgetId::NONE;
    let mut e = Env::new(300, 200, |bd| {
        bd.column().padding(50).children(|bd| {
            bd.canvas(Color::WHITE).size(100, 100).focusable().on_event(Msg::Canvas).bind(&mut cv);
        });
    });
    // First layout reported the size.
    assert_eq!(e.msgs, vec![Msg::Canvas(CanvasEvent::Resized(Size::new(100, 100)))]);
    e.msgs.clear();
    e.ev(Event::PointerMove(Point::new(60, 70)));
    assert_eq!(e.msgs, vec![Msg::Canvas(CanvasEvent::PointerMove { pos: Point::new(10, 20), dragging: false })]);
    e.msgs.clear();
    e.ev(Event::PointerDown { pos: Point::new(60, 70), button: MouseButton::Left, mods: Modifiers::NONE });
    e.ev(Event::PointerMove(Point::new(250, 190))); // outside: still captured
    e.ev(Event::PointerUp { pos: Point::new(250, 190), button: MouseButton::Left });
    assert_eq!(
        e.msgs,
        vec![
            Msg::Canvas(CanvasEvent::Focus(true)),
            Msg::Canvas(CanvasEvent::PointerDown { pos: Point::new(10, 20), button: MouseButton::Left, mods: Modifiers::NONE }),
            Msg::Canvas(CanvasEvent::PointerMove { pos: Point::new(200, 140), dragging: true }),
            Msg::Canvas(CanvasEvent::PointerUp { pos: Point::new(200, 140), button: MouseButton::Left }),
            Msg::Canvas(CanvasEvent::PointerLeave),
        ]
    );
    e.msgs.clear();
    // Keys and text go to the focused canvas.
    e.key(Key::Char('q'), Modifiers::CTRL);
    e.ev(Event::Text('x'));
    assert_eq!(
        e.msgs,
        vec![Msg::Canvas(CanvasEvent::KeyDown { key: Key::Char('q'), mods: Modifiers::CTRL }), Msg::Canvas(CanvasEvent::Text('x'))]
    );
    // Drawing into it repaints only the requested area.
    e.paint();
    e.ui.draw_canvas_in(cv, Rect::new(10, 10, 20, 8), |d| d.canvas.clear(Color::BLACK));
    let dmg = e.paint();
    assert_eq!(dmg.bounds(), Rect::new(60, 60, 20, 8));
    assert_eq!(e.surface.pixel(65, 62), Some(Color::BLACK.0));
    assert_eq!(e.surface.pixel(65, 75), Some(Color::WHITE.0));
}

#[test]
fn focus_traversal_order_skips_disabled_and_hidden() {
    let ids: Vec<Rc<Cell<WidgetId>>> = (0..5).map(|_| Rc::new(Cell::new(WidgetId::NONE))).collect();
    let mut e = Env::new(400, 400, |bd| {
        bd.column().children(|bd| {
            ids[0].set(bd.text_field("a").id());
            bd.label("not focusable");
            bd.row().children(|bd| {
                ids[1].set(bd.button("b").id());
                ids[2].set(bd.button("c").enabled(false).id());
            });
            ids[3].set(bd.checkbox("d", false).visible(false).id());
            ids[4].set(bd.slider(0.0, 1.0, 0.5).id());
        });
    });
    let id = |k: usize| Some(ids[k].get());
    assert_eq!(e.ui.focused(), None);
    e.key(Key::Tab, Modifiers::NONE);
    assert_eq!(e.ui.focused(), id(0));
    e.key(Key::Tab, Modifiers::NONE);
    assert_eq!(e.ui.focused(), id(1));
    e.key(Key::Tab, Modifiers::NONE);
    assert_eq!(e.ui.focused(), id(4));
    e.key(Key::Tab, Modifiers::NONE);
    assert_eq!(e.ui.focused(), id(0), "wraps around");
    e.key(Key::Tab, Modifiers::SHIFT);
    assert_eq!(e.ui.focused(), id(4));
    e.ui.set_visible(ids[3].get(), true);
    e.key(Key::Tab, Modifiers::SHIFT);
    assert_eq!(e.ui.focused(), id(3));
    // Clicking a non-focusable area clears focus.
    e.click(Point::new(390, 390));
    assert_eq!(e.ui.focused(), None);
}

#[test]
fn default_and_cancel_buttons() {
    let mut field = WidgetId::NONE;
    let mut e = Env::new(400, 200, |bd| {
        bd.column().children(|bd| {
            bd.text_field("").bind(&mut field);
            bd.text_field("").on_submit(Msg::Submit);
            bd.button("Cancel").cancel_button().on_click(Msg::Click(0));
            bd.button("OK").default_button().on_click(Msg::Click(1));
        });
    });
    e.key(Key::Enter, Modifiers::NONE);
    e.key(Key::Escape, Modifiers::NONE);
    assert_eq!(e.msgs, vec![Msg::Click(1), Msg::Click(0)]);
    e.msgs.clear();
    // A plain field lets Enter through; a submitting field keeps it.
    e.ui.focus(field);
    e.key(Key::Enter, Modifiers::NONE);
    e.key(Key::Tab, Modifiers::NONE);
    e.key(Key::Enter, Modifiers::NONE);
    assert_eq!(e.msgs, vec![Msg::Click(1), Msg::Submit]);
}

// ---------------------------------------------------------------------------------------------
// Editing

#[test]
fn text_field_editing_through_events() {
    let mut f = WidgetId::NONE;
    let mut e = Env::new(400, 100, |bd| {
        bd.text_field("").on_change(Msg::Changed).bind(&mut f);
    });
    let p = e.center(f);
    e.click(p);
    assert_eq!(e.ui.focused(), Some(f));
    e.typ("héllo wörld");
    assert_eq!(e.ui.text(f), "héllo wörld");
    assert_eq!(e.msgs.len(), 11, "one Changed per character");
    // Word jump left, select to the end, replace.
    e.key(Key::Left, Modifiers::CTRL);
    e.key(Key::End, Modifiers::SHIFT);
    e.typ("X");
    assert_eq!(e.ui.text(f), "héllo X");
    // Backspace across a multi-byte char.
    e.key(Key::Home, Modifiers::NONE);
    e.key(Key::Right, Modifiers::NONE);
    e.key(Key::Right, Modifiers::NONE);
    e.key(Key::Backspace, Modifiers::NONE);
    assert_eq!(e.ui.text(f), "hllo X");
    // Ctrl+Backspace deletes the word before the caret.
    e.key(Key::End, Modifiers::NONE);
    e.key(Key::Backspace, Modifiers::CTRL);
    assert_eq!(e.ui.text(f), "hllo ");
    // Clipboard round trip through requests.
    e.key(Key::Char('a'), Modifiers::CTRL);
    e.key(Key::Char('c'), Modifiers::CTRL);
    assert_eq!(e.ui.take_requests().last(), Some(&Request::SetClipboard("hllo ".into())));
    e.key(Key::End, Modifiers::NONE);
    e.key(Key::Char('v'), Modifiers::CTRL);
    assert_eq!(e.ui.take_requests(), vec![Request::GetClipboard]);
    e.ev(Event::Paste("again".into()));
    assert_eq!(e.ui.text(f), "hllo again");
    // Undo.
    e.key(Key::Char('z'), Modifiers::CTRL);
    assert_eq!(e.ui.text(f), "hllo ");
    // Typing repaints only the field.
    e.paint();
    e.typ("!");
    let d = e.paint();
    let r = e.ui.rect(f);
    assert!(r.outset(3).contains_rect(&d.bounds()), "{:?} vs {:?}", d.bounds(), r);
}

#[test]
fn text_area_vertical_movement_and_wrap() {
    let mut a = WidgetId::NONE;
    let mut e = Env::new(300, 300, |bd| {
        bd.text_area("first line\nsecond line is quite a bit longer and wraps around\nthird").fill().bind(&mut a);
    });
    let p = e.center(a);
    e.click(p);
    e.key(Key::Home, Modifiers::CTRL);
    e.key(Key::Down, Modifiers::NONE);
    e.typ(">");
    assert!(e.ui.text(a).starts_with("first line\n>second"));
    e.key(Key::End, Modifiers::CTRL);
    e.key(Key::Enter, Modifiers::NONE);
    e.typ("fourth");
    assert!(e.ui.text(a).ends_with("third\nfourth"));
    e.key(Key::Up, Modifiers::NONE);
    e.key(Key::Up, Modifiers::NONE);
    e.key(Key::Home, Modifiers::NONE);
    e.typ("#");
    // Two visual lines up from "fourth" is the wrapped tail of the long line, not "first".
    let t = e.ui.text(a).to_string();
    assert!(!t.starts_with('#') && t.contains('#') && !t.contains("#third"), "{t}");
}

// ---------------------------------------------------------------------------------------------
// Lists

struct Counting {
    n: usize,
    calls: Rc<Cell<usize>>,
    max_index: Rc<Cell<usize>>,
    names: Vec<String>,
}

impl ListModel for Counting {
    fn len(&self) -> usize {
        self.n
    }
    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        self.calls.set(self.calls.get() + 1);
        self.max_index.set(self.max_index.get().max(index));
        row.cell(&self.names[index % self.names.len()]);
    }
}

#[test]
fn list_is_virtualized() {
    let calls = Rc::new(Cell::new(0));
    let maxi = Rc::new(Cell::new(0));
    let model = Counting { n: 100_000, calls: calls.clone(), max_index: maxi.clone(), names: vec!["alpha".into(), "beta".into()] };
    let mut list = WidgetId::NONE;
    let mut e = Env::new(300, 300, |bd| {
        bd.list(model).row_height(30).fill().on_select(Msg::Select).on_activate(Msg::Activate).bind(&mut list);
    });
    // 300 px / 30 px rows: 10 rows painted, nothing else touched.
    assert!(calls.get() <= 11, "{} rows built", calls.get());
    assert!(maxi.get() <= 10);
    // Keyboard: End jumps to the last row, only the visible window is built.
    e.ui.focus(list);
    calls.set(0);
    e.key(Key::End, Modifiers::NONE);
    e.paint();
    assert_eq!(e.ui.selected(list), Some(99_999));
    assert!(calls.get() <= 12, "{} rows built", calls.get());
    assert_eq!(e.msgs, vec![Msg::Select(99_999)]);
    // Moving the selection by one row repaints just the two rows.
    e.key(Key::Up, Modifiers::NONE);
    e.paint();
    calls.set(0);
    e.key(Key::Up, Modifiers::NONE);
    let d = e.paint();
    assert!(d.area() <= 2 * 32 * 300, "damage {:?}", d.rects());
    assert!(calls.get() <= 4);
    e.key(Key::Enter, Modifiers::NONE);
    assert_eq!(e.msgs.last(), Some(&Msg::Activate(99_997)));
}

#[test]
fn canvas_is_told_to_redraw_after_a_theme_change() {
    let mut e = Env::new(200, 100, |bd| {
        bd.canvas(Color::TRANSPARENT).fill().on_event(Msg::Canvas);
    });
    assert_eq!(e.msgs, vec![Msg::Canvas(CanvasEvent::Resized(Size::new(200, 100)))]);
    e.msgs.clear();
    e.ui.set_theme(Theme::dark(harness::fonts()));
    e.ev(Event::Tick);
    assert_eq!(e.msgs, vec![Msg::Canvas(CanvasEvent::Resized(Size::new(200, 100)))]);
}

#[test]
fn list_header_clicks_sort_arrow_and_row_damage() {
    let mut list = WidgetId::NONE;
    let model = VecModel {
        items: (0..20).map(|i| ListItem::new(&format!("row {i}")).cell("0.0 %")).collect(),
    };
    let mut e = Env::new(300, 300, |bd| {
        bd.list(model)
            .columns(vec![Column::flex("Name", 1), Column::fixed("CPU", 80).right()])
            .header(true)
            .row_height(30)
            .fill()
            .on_select(Msg::Select)
            .on_header_click(Msg::Activate)
            .bind(&mut list);
    });
    let r = e.ui.rect(list);
    // Header titles report their column; rows are not selected by it.
    e.click(Point::new(r.right() - 40, r.y + 15));
    e.click(Point::new(r.x + 30, r.y + 15));
    assert_eq!(e.msgs, vec![Msg::Activate(1), Msg::Activate(0)]);
    assert_eq!(e.ui.selected(list), None);
    // The sort arrow repaints the list once, then nothing when unchanged.
    e.paint();
    e.ui.set_list_sort(list, Some((1, true)));
    assert!(e.paint().area() > 0);
    e.ui.set_list_sort(list, Some((1, true)));
    assert_eq!(e.paint().area(), 0);
    // Changing two rows' text repaints only those two rows (header 30 px + rows of 30 px).
    let m = e.ui.list_model_mut_rows::<VecModel>(list).unwrap();
    m.items[2].cells[1] = "12.5 %".into();
    m.items[5].cells[1] = "3.0 %".into();
    e.ui.list_rows_changed(list, [2, 5]);
    let d = e.paint();
    assert!(d.area() <= 2 * 32 * 300, "damage {:?}", d.rects());
    assert!(d.rects().iter().all(|q| q.y >= r.y + 30 + 2 * 30 - 1), "{:?}", d.rects());
    // A row count change refreshes the whole list.
    e.ui.list_model_mut_rows::<VecModel>(list).unwrap().items.pop();
    e.ui.list_rows_changed(list, []);
    assert!(e.paint().area() >= 280 * 250);
    // Selecting by API repaints the old and the new row only.
    e.ui.set_selected(list, Some(3));
    e.paint();
    e.ui.set_selected(list, Some(4));
    let d = e.paint();
    assert!(d.area() <= 2 * 32 * 300, "damage {:?}", d.rects());
}

// ---------------------------------------------------------------------------------------------
// Incremental work and idling

#[test]
fn idle_does_nothing() {
    let mut e = Env::new(400, 300, |bd| {
        bd.column().padding(10).spacing(8).children(|bd| {
            bd.button("A");
            bd.switch(false).on_toggle(Msg::Toggle);
            bd.slider(0.0, 10.0, 5.0).on_change(Msg::Value);
            bd.text_field("x");
        });
    });
    assert!(!e.ui.needs_paint());
    assert_eq!(e.ui.next_deadline(), None);
    let before = e.ui.stats();
    let d = e.paint();
    assert!(d.is_empty());
    assert_eq!(e.ui.stats(), before);
    // Events that change nothing visible cause no work either.
    e.ev(Event::PointerMove(Point::new(390, 290)));
    e.ev(Event::KeyUp { key: Key::Char('a'), mods: Modifiers::NONE });
    assert!(!e.ui.needs_paint());
    assert!(e.paint().is_empty());
    assert_eq!(e.ui.stats().painted, before.painted);
}

#[test]
fn animations_and_blink_stop_requesting_wakeups() {
    let (mut b, mut s, mut f) = (WidgetId::NONE, WidgetId::NONE, WidgetId::NONE);
    let mut e = Env::new(400, 300, |bd| {
        bd.column().padding(10).spacing(8).children(|bd| {
            bd.button("Hover me").bind(&mut b);
            bd.switch(false).on_toggle(Msg::Toggle).bind(&mut s);
            bd.text_field("caret").bind(&mut f);
        });
    });
    let p = e.center(b);
    e.ev(Event::PointerMove(p));
    let d = e.ui.next_deadline().expect("hover fade animates");
    assert!(d <= e.now + 20);
    e.tick_until_idle();
    assert_eq!(e.ui.next_deadline(), None);
    let p = e.center(s);
    e.click(p);
    assert_eq!(e.msgs, vec![Msg::Toggle(true)]);
    assert!(e.ui.checked(s));
    e.tick_until_idle();
    // A focused text field blinks for a while, then the caret stays on and wake-ups stop.
    let start = e.now;
    let p = e.center(f);
    e.click(p);
    let d = e.ui.next_deadline().unwrap();
    assert!(d > e.now && d <= e.now + 600);
    e.tick_until_idle();
    assert!(e.now - start >= 9_000 && e.now - start <= 11_000, "{}", e.now - start);
    // Leaving the window idle and unfocused costs nothing.
    e.ev(Event::FocusLost);
    assert_eq!(e.ui.next_deadline(), None);
}

#[test]
fn single_label_change_is_local() {
    let mut status = WidgetId::NONE;
    let mut fixed = WidgetId::NONE;
    let mut e = Env::new(600, 400, |bd| {
        bd.column().padding(10).spacing(6).children(|bd| {
            for k in 0..40 {
                bd.row().spacing(6).children(|bd| {
                    bd.label(&format!("Row {k}"));
                    bd.spacer();
                    bd.button("Edit");
                });
            }
            bd.row().children(|bd| {
                bd.label("Status: ok").fill().bind(&mut status);
                bd.label("12:00").width(60).bind(&mut fixed);
            });
        });
    });
    let s0 = e.ui.stats();
    // Same-size change: no layout above the label, one widget repainted.
    e.ui.set_text(fixed, "12:01");
    let d = e.paint();
    let s1 = e.ui.stats();
    assert!(s1.arranged - s0.arranged <= 1, "arranged {}", s1.arranged - s0.arranged);
    assert!(d.area() <= 70 * 30, "{:?}", d.rects());
    // Size-changing text inside a flexible slot: still only that row's path.
    e.ui.set_text(status, "Status: everything is fine");
    let d = e.paint();
    let s2 = e.ui.stats();
    assert!(s2.arranged - s1.arranged <= 6, "arranged {}", s2.arranged - s1.arranged);
    assert!(s2.painted - s1.painted <= 6, "painted {}", s2.painted - s1.painted);
    assert!(d.bounds().h <= 40);
}

#[test]
fn timers_rebuild_and_popups() {
    let mut page = WidgetId::NONE;
    let mut old = WidgetId::NONE;
    let mut dd = WidgetId::NONE;
    let mut e = Env::new(400, 300, |bd| {
        bd.column().padding(10).bind(&mut page).children(|bd| {
            bd.label("old").bind(&mut old);
        });
        bd.dropdown(&["One", "Two", "Three"], 0).on_select(Msg::Select).bind(&mut dd);
    });
    e.ui.after(500, Msg::Timer);
    assert_eq!(e.ui.next_deadline(), Some(e.now + 500));
    e.now += 500;
    e.ui.handle_event(Event::Tick, e.now);
    assert_eq!(e.ui.next_message(), Some(Msg::Timer));
    assert_eq!(e.ui.next_deadline(), None);
    // Rebuild drops old handles.
    let mut new = WidgetId::NONE;
    e.ui.rebuild(page, |bd| {
        bd.label("new").bind(&mut new);
    });
    assert_eq!(e.ui.text(old), "");
    assert_eq!(e.ui.text(new), "new");
    // Dropdown: click opens, keyboard picks, Escape closes without a message.
    let p = e.center(dd);
    e.click(p);
    assert!(e.ui.popup_open());
    e.key(Key::Down, Modifiers::NONE);
    e.key(Key::Enter, Modifiers::NONE);
    assert!(!e.ui.popup_open());
    assert_eq!(e.msgs, vec![Msg::Select(1)]);
    assert_eq!(e.ui.selected(dd), Some(1));
    e.click(p);
    e.key(Key::Escape, Modifiers::NONE);
    assert!(!e.ui.popup_open());
    assert_eq!(e.msgs.len(), 1);
}

#[test]
fn resize_relayouts_and_repaints_everything() {
    let mut b = WidgetId::NONE;
    let mut e = Env::new(200, 100, |bd| {
        bd.row().fill().children(|bd| {
            bd.spacer();
            bd.button("Right").bind(&mut b);
        });
    });
    assert_eq!(e.ui.rect(b).right(), 200);
    e.surface = Surface::new(300, 120);
    e.ev(Event::Resize(Size::new(300, 120)));
    assert_eq!(e.ui.rect(b).right(), 300);
    let d = e.paint();
    assert_eq!(d.bounds(), Rect::new(0, 0, 300, 120));
}

/// Incremental surface must equal a full repaint.
fn assert_matches_full(e: &mut Env) {
    e.paint();
    let size = e.ui.size();
    let mut full = Surface::new(size.w, size.h);
    e.ui.invalidate_all();
    e.ui.paint(&mut full.canvas());
    assert!(full.pixels() == e.surface.pixels(), "incremental repaint differs from full repaint");
}

#[test]
fn hide_and_show_again_repaints() {
    let (mut a, mut b) = (WidgetId::NONE, WidgetId::NONE);
    let mut e = Env::new(300, 200, |bd| {
        bd.row().padding(10).spacing(10).children(|bd| {
            bd.button("Left").bind(&mut a);
            bd.button("Right").bind(&mut b);
        });
    });
    e.ui.set_visible(b, false);
    assert_matches_full(&mut e);
    e.ui.set_visible(b, true);
    assert_matches_full(&mut e);
    e.ui.set_visible(a, false);
    assert_matches_full(&mut e);
    e.ui.set_visible(a, true);
    assert_matches_full(&mut e);
    e.ui.set_enabled(a, false);
    assert_matches_full(&mut e);
}

#[test]
fn terminal_canvas_tab_window_focus_and_own_damage() {
    let mut cv = WidgetId::NONE;
    let mut e = Env::new(300, 200, |bd| {
        bd.column().padding(50).children(|bd| {
            bd.canvas(Color::WHITE).size(100, 100).focusable().capture_tab().on_event(Msg::Canvas).bind(&mut cv);
            bd.button("Other").on_click(Msg::Click(1));
        });
    });
    e.ui.focus(cv);
    e.ev(Event::Tick);
    assert_eq!(e.msgs.pop(), Some(Msg::Canvas(CanvasEvent::Focus(true))));
    e.msgs.clear();
    // Tab reaches the canvas and does not move the focus.
    e.key(Key::Tab, Modifiers::NONE);
    assert_eq!(e.msgs, vec![Msg::Canvas(CanvasEvent::KeyDown { key: Key::Tab, mods: Modifiers::NONE })]);
    assert_eq!(e.ui.focused(), Some(cv));
    e.msgs.clear();
    // The window losing / regaining focus is reported to the focused canvas.
    e.ev(Event::FocusLost);
    e.ev(Event::FocusGained);
    assert_eq!(e.msgs, vec![Msg::Canvas(CanvasEvent::Focus(false)), Msg::Canvas(CanvasEvent::Focus(true))]);
    // A painter that returns its own damage repaints only that on screen.
    e.paint();
    e.ui.draw_canvas_damage(cv, |d| {
        d.canvas.fill_rect(Rect::new(5, 5, 10, 4), Color::BLACK);
        Region::from_rect(Rect::new(5, 5, 10, 4))
    });
    let dmg = e.paint();
    assert_eq!(dmg.bounds(), Rect::new(55, 55, 10, 4));
    assert_eq!(e.surface.pixel(57, 56), Some(Color::BLACK.0));
}
