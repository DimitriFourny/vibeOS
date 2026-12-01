//! Damage correctness: after every rendered frame, the incrementally maintained framebuffer
//! must equal a full repaint of the same state, pixel for pixel. Driven by a long random
//! "monkey" session (pointer, keyboard, window operations, client commits, connects and
//! kills, theme/layout/motion switches, screen mode changes) and by a scripted session with
//! real vibe-ui apps.

#![allow(dead_code)]

#[path = "../../ui/examples/common/harness.rs"]
mod harness;
#[path = "../../ui/examples/apps/notes.rs"]
mod notes;
#[path = "../../ui/examples/apps/settings.rs"]
mod settings;
#[path = "../examples/common/sim.rs"]
mod sim;

use sim::*;
use vibe_proto::Button;
use vibe_wm::keymap::evdev::*;
use vibe_wm::{Config, Icon, Size, Status};

struct Rng(u32);

impl Rng {
    fn next(&mut self) -> u32 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        self.0 = x;
        x
    }
    fn below(&mut self, n: u32) -> u32 {
        self.next() % n.max(1)
    }
    fn range(&mut self, lo: i32, hi: i32) -> i32 {
        lo + self.below((hi - lo).max(1) as u32) as i32
    }
}

const COMBOS: &[(&[u16], u16)] = &[
    (&[KEY_LEFTALT], KEY_TAB),
    (&[KEY_LEFTALT], KEY_F4),
    (&[KEY_LEFTALT], KEY_F10),
    (&[KEY_LEFTALT], KEY_F11),
    (&[KEY_LEFTALT], KEY_F1),
    (&[KEY_LEFTMETA], KEY_UP),
    (&[KEY_LEFTMETA], KEY_DOWN),
    (&[KEY_LEFTMETA], KEY_LEFT),
    (&[KEY_LEFTMETA], KEY_RIGHT),
    (&[], KEY_LEFTMETA),
    (&[], KEY_ESC),
    (&[], KEY_ENTER),
    (&[], KEY_DOWN),
    (&[], KEY_A),
];

fn monkey(seed: u32, steps: usize, cfg: Config) -> usize {
    let mut rng = Rng(seed);
    let mut s = Sim::new(cfg);
    s.check = true;
    s.prefix = format!("monkey-{seed:x}");
    // A wall clock, so time zone / 12-24 h switches change pixels.
    s.eng.set_wall_clock(s.now, Some(1_764_513_150_000 + seed as i64 % 86_400_000));
    for k in 0..3 {
        s.spawn(Box::new(Painter::new(rng.range(150, 500), rng.range(100, 360), 0x406080 + k * 0x203010)), 0);
    }
    s.settle();
    for _ in 0..steps {
        let screen = s.eng.screen_size();
        let wins = s.eng.windows();
        let win = if wins.is_empty() { None } else { Some(wins[rng.below(wins.len() as u32) as usize].clone()) };
        match rng.below(22) {
            0..=2 => {
                let (x, y) = (rng.range(-10, screen.w + 10), rng.range(-10, screen.h + 10));
                let steps = rng.range(1, 4);
                s.glide(x, y, steps);
            }
            3 | 4 => s.click(rng.range(0, screen.w), rng.range(0, screen.h)),
            5 | 6 => {
                if let Some(w) = &win {
                    // Grab the title bar, an edge or a corner.
                    let f = w.frame;
                    let from = match rng.below(4) {
                        0 => (f.x + f.w / 3, f.y + 12),
                        1 => (f.right() - 1, f.y + f.h / 2),
                        2 => (f.right() - 1, f.bottom() - 1),
                        _ => (f.x, f.y),
                    };
                    let to = (rng.range(-40, screen.w + 40), rng.range(-40, screen.h + 40));
                    let release = rng.below(4) != 0;
                    s.drag(from, to, rng.range(1, 6), release);
                    if !release {
                        s.advance(rng.below(60) as u64);
                        s.button(Button::Left, false);
                    }
                }
            }
            7 => {
                if let Some(w) = &win {
                    s.double_click(w.frame.x + w.frame.w / 2, w.frame.y + 14);
                }
            }
            8 | 9 => {
                let (mods, key) = COMBOS[rng.below(COMBOS.len() as u32) as usize];
                if rng.below(3) == 0 && mods == [KEY_LEFTALT] {
                    // Hold Alt over a few Tabs (switcher open for a while).
                    s.key(KEY_LEFTALT, true);
                    for _ in 0..rng.range(1, 4) {
                        s.tap(KEY_TAB);
                        s.advance(20);
                    }
                    s.key(KEY_LEFTALT, false);
                } else {
                    s.combo(mods, key);
                }
            }
            10..=13 => {
                if !s.clients.is_empty() {
                    let k = rng.below(s.clients.len() as u32) as usize;
                    let seed = rng.next();
                    s.clients[k].app.poke(seed);
                    s.pump();
                    s.frame();
                }
            }
            14 => {
                if s.clients.iter().filter(|c| c.alive).count() < 5 {
                    let (w, h) = (rng.range(80, 700), rng.range(60, 500));
                    s.spawn(Box::new(Painter::new(w, h, rng.next() & 0xFFFFFF)), rng.below(3) as u64 * 150);
                }
            }
            15 => {
                let alive: Vec<usize> = (0..s.clients.len()).filter(|&k| s.clients[k].alive).collect();
                if alive.len() > 1 {
                    let k = alive[rng.below(alive.len() as u32) as usize];
                    s.kill(k);
                }
            }
            16 => match rng.below(6) {
                0 => {
                    let d = !s.eng.dark();
                    s.eng.set_dark(d);
                }
                1 => {
                    let l = s.eng.layout().next();
                    s.eng.set_layout(l);
                }
                2 => {
                    let m = !s.eng.reduce_motion();
                    s.eng.set_reduce_motion(m);
                }
                3 => {
                    let tz = rng.range(-720, 840);
                    s.eng.change_setting(vibe_proto::Setting::TzMinutes(tz));
                }
                4 => {
                    let h = !s.eng.clock_24h();
                    s.eng.change_setting(vibe_proto::Setting::Clock24h(h));
                }
                _ => s.eng.set_status(Status { cpu: rng.below(101) as u8, mem_used: rng.below(1024) as u64, mem_total: 1024 }),
            },
            17 | 18 => s.advance(rng.below(120) as u64),
            19 => {
                if rng.below(8) == 0 {
                    let sizes = [(800, 600), (640, 480), (1024, 640)];
                    let (w, h) = sizes[rng.below(3) as usize];
                    s.resize_screen(w, h);
                }
            }
            20 => {
                // Panel: launcher button, a task button, the power menu.
                let y = screen.h - 8 - 24;
                let x = match rng.below(3) {
                    0 => 30,
                    1 => rng.range(60, screen.w - 200),
                    _ => screen.w - 33,
                };
                s.click(x, y);
            }
            _ => s.type_text("hi there"),
        }
    }
    s.advance(1000);
    // Settles to idle: no frame wanted, only the clock deadline.
    assert!(!s.eng.wants_frame(), "{}: still busy after settling", s.prefix);
    s.checks
}

#[test]
fn monkey_light() {
    let n = monkey(0xC0FFEE, 450, Config { screen: Size::new(800, 600), ..Config::default() });
    assert!(n > 300, "only {n} frames checked");
}

#[test]
fn monkey_dark_software_cursor() {
    let n = monkey(0xBADC0DE, 450, Config { screen: Size::new(800, 600), dark: true, software_cursor: true, ..Config::default() });
    assert!(n > 300, "only {n} frames checked");
}

#[test]
fn monkey_reduced_motion_azerty() {
    let n = monkey(
        0x5EED_1234,
        450,
        Config { screen: Size::new(800, 600), reduce_motion: true, layout: vibe_wm::Layout::Fr, ..Config::default() },
    );
    assert!(n > 100, "only {n} frames checked");
}

/// Real toolkit apps: open, focus, type, resize slowly, maximize, minimize, close.
#[test]
fn scripted_session_with_ui_apps() {
    let mut s = Sim::new(Config { screen: Size::new(1024, 700), apps: demo_apps(), ..Config::default() });
    s.check = true;
    s.prefix = "ui-session".into();
    let a = s.spawn_ui(Icon::Settings, (620, 480), settings::Settings::new);
    let b = s.spawn_ui(Icon::Note, (600, 420), notes::Notes::new);
    s.settle();
    let wa = s.window(a);
    s.click(wa.frame.right() - 60, wa.frame.y + 18);
    s.settle();
    s.activate(b);
    s.settle();
    s.type_text("Hello");
    s.settle();
    s.clients[b].delay_ms = 300;
    let wb = s.window(b);
    s.drag((wb.frame.right() - 1, wb.frame.bottom() - 1), (wb.frame.right() + 120, wb.frame.bottom() + 40), 4, true);
    s.advance(500);
    s.combo(&[KEY_LEFTMETA], KEY_UP);
    s.settle();
    s.combo(&[KEY_LEFTMETA], KEY_DOWN);
    s.settle();
    s.combo(&[KEY_LEFTMETA], KEY_DOWN);
    s.settle();
    s.combo(&[KEY_LEFTALT], KEY_F4);
    s.settle();
    assert!(s.checks > 50, "{} checks", s.checks);
}

/// More seeds, longer sessions (`MONKEY_SEEDS=n` to run more).
#[test]
fn monkey_many_seeds() {
    let n: u32 = std::env::var("MONKEY_SEEDS").ok().and_then(|s| s.parse().ok()).unwrap_or(4);
    for k in 0..n {
        let seed = 0x9E37_79B9u32.wrapping_mul(k + 1) | 1;
        let cfg = Config { screen: Size::new(640 + 64 * (k % 3) as i32, 480), dark: k % 2 == 1, software_cursor: k % 3 == 0, ..Config::default() };
        monkey(seed, 900, cfg);
    }
}
