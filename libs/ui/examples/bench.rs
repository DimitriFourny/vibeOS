//! Toolkit benchmarks at 1280×800 with a ~200-widget window.
//!
//! `cargo run -p vibe-ui --example bench --release`

#[path = "common/harness.rs"]
mod harness;

use std::hint::black_box;
use std::time::{Duration, Instant};

use vibe_gfx::Surface;
use vibe_ui::*;

#[derive(Clone)]
#[allow(dead_code)]
enum Msg {
    Nop,
    Toggle(bool),
    Value(f32),
    Select(usize),
}

struct Ids {
    button: WidgetId,
    button2: WidgetId,
    list: WidgetId,
    field: WidgetId,
    status: WidgetId,
}

fn build(ui: &mut Ui<Msg>, rows: Vec<String>) -> Ids {
    let mut ids = Ids { button: WidgetId::NONE, button2: WidgetId::NONE, list: WidgetId::NONE, field: WidgetId::NONE, status: WidgetId::NONE };
    ui.build(|b| {
        b.column().fill().children(|b| {
            b.row().insets(Insets::xy(10, 8)).spacing(4).style(PanelStyle::Toolbar).children(|b| {
                for icon in [Icon::ChevronLeft, Icon::ChevronRight, Icon::ArrowUp, Icon::Refresh, Icon::Home] {
                    b.icon_button(icon).on_click(Msg::Nop);
                }
                b.text_field("search").fill().bind(&mut ids.field);
                for icon in [Icon::Grid, Icon::Menu, Icon::Settings, Icon::More] {
                    b.icon_button(icon).on_click(Msg::Nop);
                }
            });
            b.row().fill().align_items(Align::Stretch).children(|b| {
                b.list(rows).width(320).on_select(Msg::Select).bind(&mut ids.list);
                b.scroll().fill().padding(20).spacing(16).children(|b| {
                    for c in 0..6 {
                        b.card().children(|b| {
                            b.heading(&format!("Section {c}"));
                            for r in 0..4 {
                                b.row().spacing(12).children(|b| {
                                    b.label(&format!("Setting {c}.{r}")).fill();
                                    b.caption("hint");
                                    b.switch(r % 2 == 0).on_toggle(Msg::Toggle);
                                    b.slider(0.0, 1.0, 0.3).width(120).on_change(Msg::Value);
                                    let btn = b.button("Apply").on_click(Msg::Nop);
                                    if c == 0 && r == 0 {
                                        btn.bind(&mut ids.button);
                                    } else if c == 0 && r == 1 {
                                        btn.bind(&mut ids.button2);
                                    }
                                });
                            }
                            b.row().spacing(8).children(|b| {
                                b.checkbox("Enable", true);
                                b.dropdown(&["One", "Two", "Three"], 0);
                                b.spacer();
                                b.progress(0.5).width(100);
                            });
                        });
                    }
                });
            });
            b.row().insets(Insets::xy(12, 6)).style(PanelStyle::StatusBar).children(|b| {
                b.label("Ready").small().dim().fill().bind(&mut ids.status);
                b.label("10 000 items").small().dim();
            });
        });
    });
    ids
}

fn time<T>(iters: u32, mut f: impl FnMut() -> T) -> Duration {
    let start = Instant::now();
    for _ in 0..iters {
        black_box(f());
    }
    start.elapsed() / iters
}

fn us(d: Duration) -> String {
    format!("{:>9.1} us", d.as_nanos() as f64 / 1000.0)
}

fn main() {
    let fonts = harness::fonts();
    let size = Size::new(1280, 800);
    println!("vibe-ui bench — {}x{} window\n", size.w, size.h);

    // Build.
    let mut ui: Ui<Msg> = Ui::new(Theme::light(fonts), size);
    let rows: Vec<String> = (0..10_000).map(|i| format!("Item {i:05} — some descriptive text")).collect();
    let t0 = Instant::now();
    let ids = build(&mut ui, rows);
    let t_build = t0.elapsed();
    let mut s = Surface::new(size.w, size.h);
    let t0 = Instant::now();
    ui.rect(ui.root()); // forces layout
    let t_layout = t0.elapsed();
    let t0 = Instant::now();
    let d = ui.paint(&mut s.canvas());
    let t_paint_cold = t0.elapsed();
    let st = ui.stats();
    println!("widgets in window                     {:>9}", st.arranged);
    println!("build tree                            {}", us(t_build));
    println!("first full layout                     {}  ({} measures)", us(t_layout), st.measured);
    println!("first full paint (cold glyph cache)   {}  ({} px)", us(t_paint_cold), d.area());

    // Steady-state full repaint and full relayout.
    let t = time(50, || {
        ui.invalidate_all();
        ui.paint(&mut s.canvas())
    });
    println!("full repaint (warm caches)            {}", us(t));
    let t = time(50, || {
        ui.set_theme(Theme::light(fonts));
        ui.rect(ui.root())
    });
    println!("full relayout (theme change)          {}", us(t));
    ui.paint(&mut s.canvas());

    let mut now = 10_000u64;
    let feed = |ui: &mut Ui<Msg>, ev: Event, now: &mut u64| {
        *now += 16;
        ui.handle_event(ev, *now);
        while ui.next_message().is_some() {}
    };

    // Hover: move between two buttons (one leaves, one enters), event + paint.
    let a = { let r = ui.rect(ids.button); Point::new(r.x + r.w / 2, r.y + r.h / 2) };
    let b = { let r = ui.rect(ids.button2); Point::new(r.x + r.w / 2, r.y + r.h / 2) };
    feed(&mut ui, Event::PointerMove(a), &mut now);
    for _ in 0..30 {
        feed(&mut ui, Event::Tick, &mut now);
    }
    ui.paint(&mut s.canvas());
    let mut area = 0;
    let mut k = 0u32;
    let t = time(2000, || {
        k += 1;
        feed(&mut ui, Event::PointerMove(if k.is_multiple_of(2) { a } else { b }), &mut now);
        let d = ui.paint(&mut s.canvas());
        area = d.area();
    });
    println!("hover a button (event + paint)        {}  damage {} px", us(t), area);
    // One animation frame of the hover fade.
    let t = time(2000, || {
        now += 1;
        ui.handle_event(Event::Tick, now);
        ui.paint(&mut s.canvas())
    });
    println!("hover fade animation frame            {}", us(t));

    // Label update.
    let mut n = 0;
    let t = time(2000, || {
        n += 1;
        ui.set_text(ids.status, if n % 2 == 0 { "Ready" } else { "Saving…" });
        ui.paint(&mut s.canvas())
    });
    println!("change a status label (+ paint)       {}", us(t));

    // List: scroll by one row.
    let lr = ui.rect(ids.list);
    let lp = Point::new(lr.x + 100, lr.y + 100);
    feed(&mut ui, Event::PointerMove(lp), &mut now);
    ui.paint(&mut s.canvas());
    let mut dir = 1;
    let mut j = 0;
    let t = time(2000, || {
        j += 1;
        if j % 200 == 0 {
            dir = -dir;
        }
        feed(&mut ui, Event::Scroll { pos: lp, dx: 0, dy: 30 * dir }, &mut now);
        let d = ui.paint(&mut s.canvas());
        area = d.area();
    });
    println!("list scroll by one row                {}  damage {} px", us(t), area);
    // List: keyboard selection move.
    ui.focus(ids.list);
    let t = time(2000, || {
        j += 1;
        feed(&mut ui, Event::KeyDown { key: if j % 2 == 0 { Key::Down } else { Key::Up }, mods: Modifiers::NONE }, &mut now);
        let d = ui.paint(&mut s.canvas());
        area = d.area();
    });
    println!("list selection move (key)             {}  damage {} px", us(t), area);

    // Typing in a text field.
    ui.focus(ids.field);
    feed(&mut ui, Event::KeyDown { key: Key::End, mods: Modifiers::NONE }, &mut now);
    ui.paint(&mut s.canvas());
    let mut c = 0;
    let t = time(2000, || {
        c += 1;
        if c % 40 == 0 {
            feed(&mut ui, Event::KeyDown { key: Key::Char('a'), mods: Modifiers::CTRL }, &mut now);
            feed(&mut ui, Event::KeyDown { key: Key::Backspace, mods: Modifiers::NONE }, &mut now);
        }
        feed(&mut ui, Event::Text('x'), &mut now);
        let d = ui.paint(&mut s.canvas());
        area = d.area();
    });
    println!("type a character in a text field      {}  damage {} px", us(t), area);

    // Idle.
    ui.focus(WidgetId::NONE);
    for _ in 0..30 {
        feed(&mut ui, Event::Tick, &mut now);
    }
    ui.paint(&mut s.canvas());
    let t = time(10_000, || {
        let p = ui.paint(&mut s.canvas());
        assert!(p.is_empty());
        ui.next_deadline()
    });
    println!("idle (paint with no damage)           {}  next deadline: {:?}", us(t), ui.next_deadline());
}
