//! Scripted desktop sessions rendered to `target/wm-demo/wm-{light,dark}-NN-*.png`: real
//! vibe-ui apps as clients speaking encoded vibe-proto through in-memory channels.
//!
//! `cargo run -p vibe-wm --example demo --release`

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

use sim::*;
use vibe_proto::Button;
use vibe_wm::keymap::evdev::*;
use vibe_wm::{Config, Icon, Size};

fn script(dark: bool, check: bool) {
    let cfg = Config { screen: Size::new(1280, 800), dark, apps: demo_apps(), ..Config::default() };
    let mut s = Sim::new(cfg);
    s.eng.set_wall_clock(s.now, Some(1_796_049_120_000 + 14 * 3_600_000 + 32 * 60_000 - 1_796_049_120_000 % 86_400_000));
    s.check = check;
    s.out = if check { None } else { Some(out_dir()) };
    s.prefix = format!("wm-{}", if dark { "dark" } else { "light" });
    s.move_to(900, 300);
    s.settle();
    s.shot("empty-desktop");

    // Launcher from the panel button, then type-to-filter.
    let p = s.eng.work_area();
    s.click(30, p.bottom() + 8 + 24);
    s.settle();
    s.move_to(260, 520);
    s.shot("launcher");
    s.type_text("te");
    s.settle();
    s.shot("launcher-search");
    s.tap(KEY_ESC);
    s.settle();

    // Four apps.
    let set = s.spawn_ui(Icon::Settings, (760, 600), settings::Settings::new);
    s.settle();
    let fil = s.spawn_ui(Icon::Folder, (900, 560), files::Files::new);
    s.settle();
    let not = s.spawn_ui(Icon::Note, (780, 520), notes::Notes::new);
    s.settle();
    let term = s.spawn(Box::new(Term::new()), 0);
    s.settle();
    s.move_to(1000, 120);
    s.settle();
    s.shot("windows");
    let w = s.window(term);
    s.zoom("titlebar", vibe_gfx::Rect::new(w.frame.x - 20, w.frame.y - 12, 300, 70), 3);
    s.zoom("corner", vibe_gfx::Rect::new(w.frame.right() - 40, w.frame.bottom() - 30, 80, 70), 6);
    s.zoom("panel", vibe_gfx::Rect::new(0, 730, 520, 70), 2);
    s.zoom("panel-right", vibe_gfx::Rect::new(1000, 730, 280, 70), 3);

    // Focus change: click the Settings title bar (it comes to the front).
    let w = s.window(set);
    s.click(w.frame.x + 200, w.frame.y + 18);
    s.settle();
    s.shot("focus-change");

    // Drag the terminal by its title bar (mid-drag), then towards the right edge (snap preview).
    s.activate(term);
    s.settle();
    let t = s.window(term);
    let grab = (t.frame.x + 160, t.frame.y + 18);
    s.drag(grab, (grab.0 + 180, grab.1 + 90), 6, false);
    s.shot("dragging");
    s.glide(1279, 300, 6);
    s.advance(50);
    s.shot("snap-preview");
    s.button(Button::Left, false);
    s.settle();
    s.shot("tiled-right");
    s.combo(&[KEY_LEFTMETA], KEY_RIGHT); // back to normal
    s.settle();

    // Interactive resize with a slow client (answers configures after 700 ms).
    s.clients[not].delay_ms = 700;
    s.activate(not);
    s.settle();
    let n = s.window(not);
    let corner = (n.frame.right() - 2, n.frame.bottom() - 2);
    s.drag(corner, (corner.0 + 150, corner.1 + 110), 5, false);
    s.advance(40);
    s.shot("resize-slow-client");
    s.button(Button::Left, false);
    s.advance(900);
    s.shot("resize-settled");
    s.clients[not].delay_ms = 0;

    // Maximize the file manager with a double click on its title bar.
    s.activate(fil);
    s.settle();
    let f = s.window(fil);
    s.double_click(f.frame.x + 300, f.frame.y + 18);
    s.advance(60);
    s.shot("maximizing");
    s.settle();
    s.move_to(700, 400);
    s.shot("maximized");
    let f = s.window(fil);
    s.double_click(f.frame.x + 300, f.frame.y + 18);
    s.settle();

    // Minimize Settings with its title-bar button: mid-animation, then in the panel.
    s.activate(set);
    s.settle();
    let w = s.window(set);
    let min_btn = (w.frame.right() - 6 - 34 * 3 - 4 + 17, w.frame.y + 19);
    s.move_to(min_btn.0, min_btn.1);
    s.settle();
    s.shot("minimize-hover");
    s.button(Button::Left, true);
    s.button(Button::Left, false);
    s.advance(90);
    s.shot("minimizing");
    s.settle();
    s.move_to(640, 760);
    s.settle();
    s.shot("minimized-to-panel");

    // Alt-Tab.
    s.key(KEY_LEFTALT, true);
    s.tap(KEY_TAB);
    s.advance(30);
    s.shot("alt-tab");
    s.tap(KEY_TAB);
    s.advance(30);
    s.key(KEY_LEFTALT, false);
    s.settle();
    s.shot("after-alt-tab");

    // Quick settings / power menu.
    let pr = s.eng.screen_size();
    s.click(pr.w - 8 - 6 - 19, pr.h - 8 - 24);
    s.settle();
    s.move_to(pr.w - 150, pr.h - 120);
    s.shot("quick-menu");
    s.tap(KEY_ESC);
    s.settle();

    // The terminal's process dies: its window closes from the compositor's copy.
    s.activate(term);
    s.settle();
    s.type_text("ls -la");
    s.settle();
    s.shot("terminal-typing");
    s.kill(term);
    s.advance(60);
    s.shot("client-killed-closing");
    s.settle();
    s.shot("client-killed");
    let _ = (fil, set);
    if check {
        println!("{}: {} frames verified against full repaints", s.prefix, s.checks);
    }
}

/// All cursor images on light and dark backgrounds, zoomed 3×.
fn cursor_sheet() {
    use vibe_gfx::{BlitMode, Color, Filter, Point, Rect, Surface};
    let set = vibe_wm::CursorSet::new(32);
    let n = vibe_wm::CursorKind::ALL.len() as i32;
    let mut s = Surface::new(n * 40, 80);
    s.canvas().fill_rect(Rect::new(0, 0, n * 40, 40), Color::hex(0xE8F0EF));
    s.canvas().fill_rect(Rect::new(0, 40, n * 40, 40), Color::hex(0x0E1E22));
    for (k, kind) in vibe_wm::CursorKind::ALL.iter().enumerate() {
        let img = set.get(*kind);
        for row in 0..2 {
            let at = Point::new(k as i32 * 40 + 4, row * 40 + 4);
            s.canvas().blit(&img.view(), Rect::new(0, 0, img.width, img.height), at, BlitMode::Over);
            // Hotspot marker.
            s.canvas().fill_rect(Rect::new(at.x + img.hotspot.x, at.y + img.hotspot.y, 1, 1), Color::RED);
        }
    }
    let mut z = Surface::new(n * 120, 240);
    let zb = z.bounds();
    z.canvas().blit_scaled(&s.view(), s.bounds(), zb, Filter::Nearest);
    let path = out_dir().join("wm-cursors.png");
    sim::write_png(&path, &z);
    println!("wrote {}", path.display());
}

fn main() {
    let check = std::env::args().any(|a| a == "--check");
    if !check {
        cursor_sheet();
    }
    script(false, check);
    script(true, check);
}
