//! Steady state allocates nothing: idle paints, hover changes with their fade animation,
//! list scrolling and selection all run without touching the allocator once warm.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use vibe_gfx::Surface;
use vibe_ui::*;

#[path = "../examples/common/harness.rs"]
mod harness;

struct Counting;

static ALLOCS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator unchanged; only counts calls.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static A: Counting = Counting;

#[derive(Clone)]
enum Msg {
    Click,
    Select(#[allow(dead_code)] usize),
}

#[test]
fn steady_state_does_not_allocate() {
    let (mut b1, mut b2, mut list) = (WidgetId::NONE, WidgetId::NONE, WidgetId::NONE);
    let rows: Vec<String> = (0..5000).map(|i| format!("row {i}")).collect();
    let mut ui: Ui<Msg> = Ui::new(Theme::light(harness::fonts()), Size::new(500, 400));
    ui.build(|b| {
        b.row().fill().padding(10).spacing(10).align_items(Align::Stretch).children(|b| {
            b.column().spacing(8).children(|b| {
                b.button("One").on_click(Msg::Click).bind(&mut b1);
                b.button("Two").on_click(Msg::Click).bind(&mut b2);
                b.switch(true);
            });
            b.list(rows).fill().on_select(Msg::Select).bind(&mut list);
        });
    });
    let mut s = Surface::new(500, 400);
    let mut now = 0;
    let p1 = { let r = ui.rect(b1); Point::new(r.x + 5, r.y + 5) };
    let p2 = { let r = ui.rect(b2); Point::new(r.x + 5, r.y + 5) };
    let pl = { let r = ui.rect(list); Point::new(r.x + 20, r.y + 50) };
    let mut run = |ui: &mut Ui<Msg>, s: &mut Surface<'static>| {
        for p in [p1, p2, pl, p1] {
            now += 20;
            ui.handle_event(Event::PointerMove(p), now);
            while ui.next_message().is_some() {}
            ui.paint(&mut s.canvas());
            // Let the hover fade run to the end.
            while let Some(d) = ui.next_deadline() {
                now = d;
                ui.handle_event(Event::Tick, now);
                ui.paint(&mut s.canvas());
            }
        }
        for dy in [30, 30, -60] {
            now += 20;
            ui.handle_event(Event::Scroll { pos: pl, dx: 0, dy }, now);
            ui.paint(&mut s.canvas());
        }
        for key in [Key::Down, Key::Down, Key::Up] {
            now += 20;
            ui.handle_event(Event::KeyDown { key, mods: Modifiers::NONE }, now);
            while ui.next_message().is_some() {}
            ui.paint(&mut s.canvas());
        }
        for _ in 0..10 {
            ui.paint(&mut s.canvas());
        }
    };
    // Warm-up: fills glyph/icon caches and grows scratch buffers to their working size.
    ui.paint(&mut s.canvas());
    ui.focus(list);
    run(&mut ui, &mut s);
    run(&mut ui, &mut s);
    let before = ALLOCS.load(Ordering::Relaxed);
    run(&mut ui, &mut s);
    let after = ALLOCS.load(Ordering::Relaxed);
    assert_eq!(after - before, 0, "allocations in steady state");
}
