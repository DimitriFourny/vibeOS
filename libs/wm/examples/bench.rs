//! Compositor benchmarks: full-screen composite of a busy desktop at 1280×800 and 1920×1080,
//! a small client commit end to end (copy + composite), a window-drag frame, an idle tick.
//!
//! `cargo run -p vibe-wm --example bench --release`

#[path = "../../ui/examples/common/harness.rs"]
mod harness;
#[path = "../../ui/examples/apps/files.rs"]
mod files;
#[path = "../../ui/examples/apps/notes.rs"]
mod notes;
#[path = "../../ui/examples/apps/settings.rs"]
mod settings;
#[path = "common/sim.rs"]
mod sim;

use std::time::Instant;

use sim::*;
use vibe_gfx::{Region, Surface};
use vibe_proto::{Button, Damage, Request};
use vibe_wm::{ClientMemory, Config, Icon, Size};

fn time<F: FnMut()>(n: u32, mut f: F) -> f64 {
    f(); // warm-up
    let t = Instant::now();
    for _ in 0..n {
        f();
    }
    t.elapsed().as_secs_f64() * 1e6 / n as f64
}

fn desktop(w: i32, h: i32) -> Sim {
    let mut s = Sim::new(Config { screen: Size::new(w, h), apps: demo_apps(), ..Config::default() });
    s.spawn_ui(Icon::Settings, (760, 600), settings::Settings::new);
    s.spawn_ui(Icon::Folder, (900, 560), files::Files::new);
    s.spawn_ui(Icon::Note, (780, 520), notes::Notes::new);
    s.spawn(Box::new(Term::new()), 0);
    s.spawn(Box::new(Painter::new(500, 360, 0x3A6EA5)), 0);
    s.settle();
    s.advance(500);
    s
}

struct Buf(Vec<u32>);

impl ClientMemory for Buf {
    fn read(&self, _: vibe_wm::ClientId, _: u32, offset: usize, dst: &mut [u32]) -> bool {
        match self.0.get(offset..offset + dst.len()) {
            Some(s) => {
                dst.copy_from_slice(s);
                true
            }
            None => false,
        }
    }
}

fn main() {
    for (w, h) in [(1280, 800), (1920, 1080)] {
        let t = Instant::now();
        let e = vibe_wm::Engine::new(Config { screen: Size::new(w, h), ..Config::default() }, fonts());
        println!("{w}x{h}  Engine::new (wallpaper + cursors)       {:8.0} µs", t.elapsed().as_secs_f64() * 1e6);
        drop(e);
        let mut s = desktop(w, h);
        let mut fb = Surface::new(w, h);
        // Full-screen composite (everything damaged, caches warm).
        let full = time(30, || {
            s.eng.damage_all();
            s.now += 16;
            let r: Region = s.eng.render(s.now, &mut fb.canvas());
            assert!(!r.is_empty());
        });
        println!("{w}x{h}  full composite (5 windows, panel)      {full:8.0} µs");

        let mut s90 = desktop(w, h);
        s90.eng.set_rotation(vibe_wm::Rotation::R90);
        s90.pump();
        let mut fb90 = Surface::new(w, h);
        s90.eng.render_surface(s90.now, &mut fb90);
        let full90 = time(30, || {
            s90.eng.damage_all();
            s90.now += 16;
            let r: Region = s90.eng.render_surface(s90.now, &mut fb90);
            assert!(!r.is_empty());
        });
        println!("{w}x{h}  full composite 90 deg                    {full90:8.0} µs");

        // A small commit end to end: copy 200×20 from client memory + composite + FrameDone.
        let c = vibe_wm::ClientId(999);
        let mut e2 = vibe_wm::Engine::new(Config { screen: Size::new(w, h), ..Config::default() }, fonts());
        let id = e2.client_connected().unwrap();
        let _ = c;
        let mem = Buf(vec![0xFF33_6699; 800 * 600]);
        e2.client_request(0, id, Request::Hello { version: vibe_proto::VERSION, app_name: "b".into(), icon: 0 }, &mem);
        e2.client_request(0, id, Request::CreateWindow {
            window: 1,
            kind: vibe_proto::WindowKind::Normal,
            parent: 0,
            flags: vibe_proto::WindowFlags::RESIZABLE,
            title: "bench".into(),
            width: 800,
            height: 600,
            min_width: 1,
            min_height: 1,
            max_width: 0,
            max_height: 0,
        }, &mem);
        e2.client_request(0, id, Request::AttachBuffer { window: 1, buffer: 1, width: 800, height: 600, stride: 800 }, &mem);
        e2.client_request(0, id, Request::Commit { window: 1, damage: Damage::new() }, &mem);
        let mut fb2 = Surface::new(w, h);
        let mut now = 10_000u64;
        e2.render(now, &mut fb2.canvas());
        let mut d = Damage::new();
        d.push(vibe_proto::Rect::new(40, 300, 200, 20));
        let small = time(2000, || {
            now += 16;
            e2.client_request(now, id, Request::Commit { window: 1, damage: d }, &mem);
            let r = e2.render(now, &mut fb2.canvas());
            assert_eq!(r.area(), 200 * 20);
            while e2.next_event().is_some() {}
        });
        println!("{w}x{h}  small commit 200x20 (copy + composite)  {small:8.1} µs");

        // Window drag: one frame of moving the 900x600 file manager by a few pixels.
        let wi = s.window(1);
        let (mut x, y) = (wi.frame.x + 200, wi.frame.y + 18);
        s.eng.pointer_motion(s.now, x, y);
        s.eng.pointer_button(s.now, Button::Left, true);
        let mut k = 0;
        let mut area = 0u64;
        let drag = time(200, || {
            k += 1;
            x += if (k / 40) % 2 == 0 { 7 } else { -7 };
            s.now += 16;
            s.eng.pointer_motion(s.now, x, y + (k % 5));
            let r = s.eng.render(s.now, &mut fb.canvas());
            area = r.area();
            while s.eng.next_event().is_some() {}
        });
        s.eng.pointer_button(s.now, Button::Left, false);
        println!("{w}x{h}  window drag frame ({area} px damaged)    {drag:8.0} µs");

        // Idle tick: nothing to do.
        s.settle();
        let t = s.now;
        let idle = time(100_000, || {
            s.eng.tick(t);
            std::hint::black_box(s.eng.next_deadline());
            std::hint::black_box(s.eng.frame_due(t));
        });
        println!("{w}x{h}  idle tick + deadline + frame_due        {idle:8.3} µs");
    }
}
