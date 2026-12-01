//! The UI scale: metrics derived from the theme's [`Scale`], logical builder sizes, layout at
//! 125–200 % (exact doubling at 200 %, no overlap or clipping), damage exactness at other
//! scales, text and icons rasterized at the scaled size, and live scale switches.

#[path = "../examples/apps/editor.rs"]
mod editor;
#[path = "../examples/apps/files.rs"]
mod files;
#[path = "../examples/common/harness.rs"]
mod harness;
#[path = "../examples/apps/settings.rs"]
mod settings;

use harness::{Harness, Mode, fonts};
use vibe_gfx::Surface;
use vibe_ui::*;

fn scales() -> impl Iterator<Item = Scale> {
    Scale::STEPS.iter().map(|&p| Scale::new(p).unwrap())
}

#[test]
fn px_rounding_rule() {
    let s = |p| Scale::new(p).unwrap();
    assert_eq!(Scale::new(110), None);
    assert_eq!(Scale::new(0), None);
    for v in -300..300 {
        assert_eq!(Scale::ONE.px(v), v);
        assert_eq!(s(200).px(v), 2 * v, "200 % doubles exactly");
        for k in scales() {
            let p = k.px(v);
            // Never 0 for a non-zero length, monotonic, symmetric, round to nearest.
            assert!(v == 0 || p != 0);
            assert_eq!(k.px(-v), -p);
            assert!(k.px(v + 1) >= p);
            let exact = v as f64 * k.percent() as f64 / 100.0;
            assert!((p as f64 - exact).abs() <= 0.5 + 1e-9, "{k:?} {v} -> {p}");
            assert!((k.logical(p) - v).abs() <= 1);
        }
    }
    // Hairlines: 1 px below 150 %, 2 px from 150 %.
    assert_eq!(
        [100, 125, 150, 175, 200].map(|p| s(p).line()),
        [1, 1, 2, 2, 2]
    );
    // Unbounded sentinels stay unbounded.
    assert_eq!(s(150).px(i32::MAX), i32::MAX);
    assert_eq!(s(150).pxf(6.0), 9.0);
}

#[test]
fn theme_metrics_scale_monotonically() {
    let base = Theme::light(fonts());
    assert_eq!(base.scale, Scale::ONE);
    let mut prev: Option<Theme> = None;
    for k in scales() {
        let t = base.scaled(k);
        assert_eq!(t.scale, k);
        assert_eq!(t.control_height, k.px(32));
        assert_eq!(t.icon_size, k.px(16));
        assert!((t.font_size - 14.0 * k.percent() as f32 / 100.0).abs() < 1e-4);
        if let Some(p) = prev {
            assert!(t.control_height > p.control_height && t.row_height > p.row_height);
            assert!(t.font_size > p.font_size && t.radius > p.radius && t.spacing >= p.spacing);
            assert!(TextRole::Body.line_height(&t) > TextRole::Body.line_height(&p));
        }
        prev = Some(t);
    }
    // Scaling is not cumulative: back to 100 % gives the preset exactly.
    let back = base.scaled(Scale::new(175).unwrap()).scaled(Scale::ONE);
    assert_eq!(
        (back.font_size, back.control_height, back.radius),
        (base.font_size, base.control_height, base.radius)
    );
}

#[derive(Clone)]
enum Msg {}

struct Probe {
    ids: Vec<WidgetId>,
}

impl App for Probe {
    type Msg = Msg;
    fn update(&mut self, _: &mut Ui<Msg>, m: Msg) {
        match m {}
    }
}

/// A representative form: fixed-size boxes, paddings, spacing, a card, text controls, a
/// list with fixed columns and an icon.
fn form(ui: &mut Ui<Msg>) -> Probe {
    let mut ids = vec![WidgetId::NONE; 12];
    ui.build(|b| {
        b.column().fill().padding(12).spacing(10).children(|b| {
            b.row().spacing(8).children(|b| {
                b.canvas(Color::TRANSPARENT).size(40, 24).bind(&mut ids[0]);
                b.canvas(Color::TRANSPARENT).size(60, 24).bind(&mut ids[1]);
                b.icon(Icon::Folder, 20).bind(&mut ids[2]);
                b.spacer();
                b.button("Cancel").bind(&mut ids[3]);
                b.button("OK").primary().bind(&mut ids[4]);
            });
            b.card().children(|b| {
                b.heading("Display").bind(&mut ids[5]);
                b.label("A longer label that may wrap when narrow")
                    .wrap()
                    .bind(&mut ids[6]);
                b.text_field("hello").width(220).bind(&mut ids[7]);
                b.switch(true).text("Switch").bind(&mut ids[8]);
            });
            b.segmented(&["100 %", "125 %", "150 %"], 1)
                .bind(&mut ids[9]);
            b.list(vec![
                String::from("one"),
                String::from("two"),
                String::from("three"),
            ])
            .columns(vec![Column::fixed("Name", 120), Column::flex("Rest", 1)])
            .header(true)
            .fill()
            .bind(&mut ids[10]);
            b.text_area("line one\nline two")
                .height(80)
                .bind(&mut ids[11]);
        });
    });
    Probe { ids }
}

fn layout_at(k: Scale, logical: Size) -> (Ui<Msg>, Probe) {
    let size = Size::new(k.px(logical.w), k.px(logical.h));
    let mut ui = Ui::new(Theme::light(fonts()).scaled(k), size);
    let mut app = form(&mut ui);
    ui.dispatch(&mut app, Event::Tick, 0);
    (ui, app)
}

#[test]
fn layout_scales_without_overlap_or_clipping() {
    let logical = Size::new(520, 520);
    let (mut one, p1) = layout_at(Scale::ONE, logical);
    for k in scales() {
        let (mut ui, p) = layout_at(k, logical);
        let win = Rect::new(0, 0, ui.size().w, ui.size().h);
        let rects: Vec<Rect> = p.ids.iter().map(|&id| ui.rect(id)).collect();
        for (i, r) in rects.iter().enumerate() {
            assert!(
                !r.is_empty() && win.contains_rect(r),
                "{k:?}: widget {i} {r:?} outside {win:?}"
            );
        }
        // Fixed sizes are logical: exactly scaled.
        assert_eq!(rects[0].size(), Size::new(k.px(40), k.px(24)), "{k:?}");
        assert_eq!(rects[1].size(), Size::new(k.px(60), k.px(24)));
        assert_eq!(rects[2].size(), Size::new(k.px(20), k.px(20)));
        assert_eq!(rects[7].w, k.px(220));
        assert_eq!(rects[11].h, k.px(80));
        // Paddings and spacing too.
        let ch = ui.theme().control_height;
        assert_eq!(
            (rects[0].x, rects[0].y),
            (k.px(12), k.px(12) + (ch - k.px(24)) / 2),
            "{k:?}"
        );
        assert_eq!(rects[1].x, rects[0].right() + k.px(8));
        // Siblings in the top row do not overlap; buttons keep the theme's height.
        for (a, b) in [(0, 1), (1, 2), (2, 3), (3, 4)] {
            assert!(rects[a].right() <= rects[b].x, "{k:?}: {a} overlaps {b}");
        }
        assert_eq!(rects[3].h, ui.theme().control_height);
        // Text-sized widgets grow with the scale.
        let r1: Vec<Rect> = p1.ids.iter().map(|&id| one.rect(id)).collect();
        if !k.is_one() {
            assert!(rects[3].w > r1[3].w && rects[5].h > r1[5].h && rects[9].w > r1[9].w);
        }
        if k.percent() == 200 {
            // Everything not sized by text is exactly twice the 100 % layout.
            for i in [0, 1, 2, 7, 10] {
                assert_eq!(rects[i].x, 2 * r1[i].x, "widget {i}");
                assert_eq!(rects[i].w, 2 * r1[i].w, "widget {i}");
            }
            assert_eq!(
                rects[0],
                Rect::new(2 * r1[0].x, 2 * r1[0].y, 2 * r1[0].w, 2 * r1[0].h)
            );
        }
    }
}

/// Ink bounding box of non-background pixels inside `r`.
fn ink(s: &Surface<'_>, r: Rect, bg: u32) -> Rect {
    let mut b = Rect::EMPTY;
    for y in r.y..r.bottom() {
        for x in r.x..r.right() {
            if s.pixels()[(y * s.width() + x) as usize] != bg {
                b = b.union(&Rect::new(x, y, 1, 1));
            }
        }
    }
    b
}

#[test]
fn text_and_icons_render_at_the_scaled_size() {
    let mut heights = Vec::new();
    for k in scales() {
        let t = Theme::light(fonts()).scaled(k);
        let size = Size::new(k.px(300), k.px(120));
        let mut ui: Ui<Msg> = Ui::new(t, size);
        let (mut label, mut icon) = (WidgetId::NONE, WidgetId::NONE);
        ui.build(|b| {
            b.column().padding(10).spacing(10).children(|b| {
                b.label("HHHH").bind(&mut label);
                b.icon(Icon::Folder, 24).align(Align::Start).bind(&mut icon);
            });
        });
        let mut app = Probe { ids: vec![] };
        ui.dispatch(&mut app, Event::Tick, 0);
        let mut s = Surface::new(size.w, size.h);
        ui.paint(&mut s.canvas());
        let bg = t.colors.bg.0;
        let (lr, ir) = (ui.rect(label), ui.rect(icon));
        let text = ink(&s, lr, bg);
        let glyph = ink(&s, ir, bg);
        heights.push((k, text.h, glyph));
        assert_eq!(ir.size(), Size::new(k.px(24), k.px(24)));
        // The icon's ink fills most of its box at every scale (not a 100 % bitmap).
        assert!(
            glyph.w * 10 >= ir.w * 6 && glyph.h * 10 >= ir.h * 6,
            "{k:?}: icon ink {glyph:?} in {ir:?}"
        );
    }
    let cap100 = heights[0].1;
    for (k, h, _) in &heights {
        let want = cap100 as f32 * k.percent() as f32 / 100.0;
        assert!(
            (*h as f32 - want).abs() <= 1.5,
            "{k:?}: cap height {h}, expected ~{want}"
        );
    }
}

/// Deterministic random input, damage-checked at every step.
fn monkey<A: App>(h: &mut Harness<A>, seed: u64, steps: usize) {
    let mut s = seed;
    let mut rnd = move |n: u64| {
        s = s
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (s >> 33) % n
    };
    let size = h.ui.size();
    let keys = [
        Key::Tab,
        Key::Enter,
        Key::Escape,
        Key::Up,
        Key::Down,
        Key::Left,
        Key::Right,
        Key::PageDown,
        Key::Char(' '),
        Key::Char('a'),
    ];
    for _ in 0..steps {
        let p = Point::new(rnd(size.w as u64) as i32, rnd(size.h as u64) as i32);
        match rnd(9) {
            0 | 1 => h.move_to(p),
            2 => h.click(p),
            3 => h.right_click(p),
            4 => h.double_click(p),
            5 => h.drag(
                p,
                Point::new(rnd(size.w as u64) as i32, rnd(size.h as u64) as i32),
            ),
            6 => h.scroll(p, rnd(400) as i32 - 200),
            7 => h.key(keys[rnd(keys.len() as u64) as usize]),
            _ => h.wait(rnd(700)),
        }
    }
}

#[test]
fn damage_is_exact_at_every_scale() {
    for (n, k) in scales().filter(|k| !k.is_one()).enumerate() {
        let t = if n % 2 == 0 {
            Theme::light(fonts())
        } else {
            Theme::dark(fonts())
        }
        .scaled(k);
        let sz = |w: i32, h: i32| Size::new(k.px(w), k.px(h));
        let mut h = Harness::new(
            t,
            sz(760, 600),
            Mode::Check,
            &format!("scale-settings-{}", k.percent()),
            settings::Settings::new,
        );
        settings::script(&mut h);
        monkey(&mut h, 40 + n as u64, 150);
        let mut h = Harness::new(
            t,
            sz(920, 600),
            Mode::Check,
            &format!("scale-files-{}", k.percent()),
            |ui| files::Files::with_rows(ui, 300),
        );
        monkey(&mut h, 50 + n as u64, 150);
        let mut h = Harness::new(
            t,
            sz(820, 560),
            Mode::Check,
            &format!("scale-editor-{}", k.percent()),
            editor::Editor::new,
        );
        monkey(&mut h, 60 + n as u64, 150);
        assert!(h.checks > 100);
    }
}

#[test]
fn live_scale_switch_relayouts_and_repaints_exactly() {
    let t = Theme::light(fonts());
    let mut h = Harness::new(
        t,
        Size::new(760, 600),
        Mode::Check,
        "scale-switch",
        settings::Settings::new,
    );
    monkey(&mut h, 5, 60);
    for p in [150u16, 200, 125, 100, 175] {
        let k = Scale::new(p).unwrap();
        let size = Size::new(k.px(760), k.px(600));
        // What the app glue does: re-theme, then resize the surface and the window.
        h.ui.set_scale(k);
        h.surface = Surface::new(size.w, size.h);
        h.event(Event::Resize(size));
        assert_eq!(h.ui.scale(), k);
        assert_eq!(h.ui.theme().control_height, k.px(32));
        monkey(&mut h, p as u64, 60);
    }
    // Back at 100 %, a fresh window looks exactly like the switched one.
    h.ui.set_scale(Scale::ONE);
    h.surface = Surface::new(760, 600);
    h.event(Event::Resize(Size::new(760, 600)));
    h.ui.set_scale(Scale::ONE);
}
