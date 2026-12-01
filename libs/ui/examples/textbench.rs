//! Text area benchmarks with a 1 MiB / 20 000-line document in a 1280×800 window.
//!
//! `cargo run -p vibe-ui --example textbench --release`

#[path = "common/harness.rs"]
mod harness;

use std::hint::black_box;
use std::time::{Duration, Instant};

use vibe_gfx::Surface;
use vibe_ui::*;

#[derive(Clone)]
enum Msg {
    Changed,
}

/// A deterministic ~1 MiB document of 20 000 lines (code-like and prose-like lines).
pub fn big_text() -> String {
    let words = [
        "let", "value", "the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog", "fn", "match", "struct", "impl", "return", "self", "buffer",
        "index", "=>", "{", "}", "(x)", "+", "42", "// note:", "éàü", "data",
    ];
    let mut s = String::with_capacity(1 << 20);
    let mut r = 12345u64;
    for i in 0..20_000 {
        let indent = (i % 7) * 2;
        for _ in 0..indent {
            s.push(' ');
        }
        let target = 1_048_576 * (i + 1) / 20_000 - 1;
        while s.len() < target {
            r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let w = words[(r >> 33) as usize % words.len()];
            if s.len() + w.len() + 1 > target {
                break;
            }
            s.push_str(w);
            s.push(' ');
        }
        while s.len() < target {
            s.push('x');
        }
        s.push('\n');
    }
    s
}

fn us(d: Duration) -> String {
    format!("{:>10.1} us", d.as_nanos() as f64 / 1000.0)
}

fn main() {
    let fonts = harness::fonts();
    let size = Size::new(1280, 800);
    let text = big_text();
    println!("text area bench — {}x{} window, {} bytes, {} lines\n", size.w, size.h, text.len(), text.lines().count());
    for (name, wrap, mono) in [("mono, wrap", true, true), ("mono, no wrap", false, true), ("proportional, wrap", true, false)] {
        println!("== {name}");
        let mut ui: Ui<Msg> = Ui::new(Theme::light(fonts), size);
        let mut area = WidgetId::NONE;
        ui.build(|b| {
            let mut a = b.text_area("").fill().on_change(Msg::Changed);
            if mono {
                a = a.mono();
            }
            a.bind(&mut area);
        });
        let mut o = ui.text_options(area);
        o.wrap = wrap;
        o.line_numbers = true;
        o.plain = true;
        o.highlight_line = true;
        ui.set_text_options(area, o);
        let mut s = Surface::new(size.w, size.h);
        ui.paint(&mut s.canvas());
        let t0 = Instant::now();
        ui.load_text(area, text.clone());
        let d = ui.paint(&mut s.canvas());
        println!("open: set_text + layout + paint       {}  ({} px)", us(t0.elapsed()), d.area());
        ui.focus(area);
        let mut now = 10_000u64;
        let mut feed = |ui: &mut Ui<Msg>, ev: Event| {
            now += 50;
            ui.handle_event(ev, now);
            while ui.next_message().is_some() {}
        };
        // Middle of the document.
        let mid = text.len() / 2;
        ui.select_text(area, mid..mid);
        ui.paint(&mut s.canvas());
        let n = 400;
        let mut worst = Duration::ZERO;
        let mut tot = Duration::ZERO;
        let mut px = 0;
        for k in 0..n {
            let t0 = Instant::now();
            if k % 10 == 9 {
                feed(&mut ui, Event::KeyDown { key: Key::Backspace, mods: Modifiers::NONE });
            } else {
                feed(&mut ui, Event::KeyDown { key: Key::Char('a'), mods: Modifiers::NONE });
                feed(&mut ui, Event::Text('a'));
            }
            let d = ui.paint(&mut s.canvas());
            let e = t0.elapsed();
            px = d.area();
            worst = worst.max(e);
            tot += e;
        }
        println!("type in the middle (event + paint)    {}  worst {}  damage {} px", us(tot / n), us(worst), px);
        let t0 = Instant::now();
        feed(&mut ui, Event::KeyDown { key: Key::Enter, mods: Modifiers::NONE });
        let d = ui.paint(&mut s.canvas());
        println!("Enter in the middle                   {}  damage {} px", us(t0.elapsed()), d.area());
        let r = ui.rect(area);
        let p = Point::new(r.x + 200, r.y + 200);
        let mut tot = Duration::ZERO;
        for k in 0..200 {
            let t0 = Instant::now();
            feed(&mut ui, Event::Scroll { pos: p, dx: 0, dy: if k < 100 { 60 } else { -60 } });
            ui.paint(&mut s.canvas());
            tot += t0.elapsed();
        }
        println!("scroll by 60 px (event + paint)       {}", us(tot / 200));
        let t0 = Instant::now();
        feed(&mut ui, Event::KeyDown { key: Key::Char('z'), mods: Modifiers::CTRL });
        ui.paint(&mut s.canvas());
        println!("undo                                  {}", us(t0.elapsed()));
        let t0 = Instant::now();
        feed(&mut ui, Event::Resize(Size::new(1000, 700)));
        ui.paint(&mut s.canvas());
        println!("resize (re-wrap)                      {}", us(t0.elapsed()));
        black_box(&s);
        println!();
    }
}
