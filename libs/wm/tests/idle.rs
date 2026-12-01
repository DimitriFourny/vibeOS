//! Idle costs nothing: once everything has settled, ticking, asking for deadlines and frames
//! does no work and allocates nothing; pointer motion over a window and small commits stay
//! allocation-free in steady state too.

#[path = "common/raw.rs"]
mod raw;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use raw::Raw;
use vibe_proto::{Damage, Request};
use vibe_wm::*;

struct Counting;

thread_local! {
    static ALLOCS: Cell<usize> = const { Cell::new(0) };
}

// SAFETY: forwards to the system allocator unchanged; only counts calls (per thread, so
// parallel tests do not disturb each other).
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(p, l, n) }
    }
}

#[global_allocator]
static A: Counting = Counting;

fn allocs() -> usize {
    ALLOCS.with(|c| c.get())
}

fn settled() -> (Raw, ClientId) {
    let mut r = Raw::new();
    let a = r.client();
    let b = r.client();
    r.window(a, 1, 500, 360);
    r.window(b, 1, 420, 300);
    r.eng.set_status(Status { cpu: 30, mem_used: 200, mem_total: 1000 });
    r.wait(1000);
    (r, b)
}

#[test]
fn idle_is_free() {
    let (mut r, _) = settled();
    assert!(!r.eng.wants_frame());
    let clock = r.eng.next_deadline().expect("clock deadline");
    assert!(clock > r.now && clock - r.now <= 60_000);
    let mut px = vec![0u32; 4];
    let before = allocs();
    let frames = r.eng.stats().frames;
    let t0 = r.now;
    // Tick a thousand times inside the same minute.
    let mut t = t0;
    for _ in 0..1000 {
        t = (t + 7).min(clock - 1);
        r.eng.tick(t);
        assert_eq!(r.eng.next_deadline(), Some(clock));
        assert!(!r.eng.frame_due(t));
        assert!(r.eng.next_event().is_none() && r.eng.next_action().is_none());
    }
    // Rendering with nothing to do touches no pixel.
    let mut c = vibe_gfx::Canvas::new(&mut px, 2, 2, 2).unwrap();
    let d = r.eng.render(t, &mut c);
    assert!(d.is_empty());
    assert_eq!(px, [0; 4]);
    assert_eq!(allocs() - before, 0, "idle allocated");
    assert_eq!(r.eng.stats().frames, frames + 1);
    // With the clock off there is no deadline at all.
    let mut q = Raw::with(Config { clock: false, ..Config::default() });
    let c = q.client();
    q.window(c, 1, 300, 200);
    q.wait(1000);
    assert_eq!(q.eng.next_deadline(), None);
}

#[test]
fn steady_state_interaction_does_not_allocate() {
    let (mut r, b) = settled();
    let w = r.info(b, 1);
    // Warm up: pointer over the content, a small commit, a frame.
    let mut damage = Damage::new();
    damage.push(vibe_proto::Rect::new(10, 10, 200, 20));
    let warm = |r: &mut Raw, k: i32| {
        r.now += 16;
        r.eng.pointer_motion(r.now, w.content.x + 50 + k % 7, w.content.y + 40);
        r.eng.client_request(r.now, b, Request::Commit { window: 1, damage }, &r.mem);
        r.eng.tick(r.now);
        if r.eng.frame_due(r.now) {
            let mut c = r.fb.canvas();
            r.eng.render(r.now, &mut c);
        }
        while r.eng.next_event().is_some() {}
        while r.eng.next_action().is_some() {}
    };
    for k in 0..20 {
        warm(&mut r, k);
    }
    let before = allocs();
    for k in 0..200 {
        warm(&mut r, k);
    }
    assert_eq!(allocs() - before, 0, "steady-state motion + commits + frames allocated");
}

/// A status sample or a clock tick repaints only that panel item (its band), not the whole
/// panel: an idle desktop's periodic work stays a few thousand pixels.
#[test]
fn panel_ticks_repaint_only_their_item() {
    let (mut r, _) = settled();
    let panel_y = 800 - 8 - 48;
    let check = |d: &Region, max: u64| {
        assert!(!d.is_empty());
        assert!(d.area() <= max, "panel tick repainted {} px", d.area());
        for rect in d.iter() {
            assert!(rect.y >= panel_y && rect.bottom() <= 800 - 8, "{rect:?} outside the panel");
        }
    };
    r.eng.set_status(Status { cpu: 55, mem_used: 200, mem_total: 1000 });
    let d = r.frame();
    check(&d, 72 * 48);
    r.eng.set_wall_clock(r.now, Some(1_764_000_000_000));
    r.wait(100);
    r.now += 60_000;
    r.eng.tick(r.now);
    let d = r.frame();
    check(&d, 92 * 48);
}
