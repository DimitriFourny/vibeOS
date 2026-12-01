//! UI scale and screen resolution in the compositor engine: scaled decorations, shell and
//! cursors, live scale switches that keep windows' logical sizes, the scale/resolution
//! validity rule, the host round trip of a resolution change, the full-settings protocol, and
//! pixel-exact damage at other scales.

#![allow(dead_code)]

#[path = "common/raw.rs"]
mod raw;

#[path = "../../ui/examples/common/harness.rs"]
mod harness;
#[path = "../../ui/examples/apps/notes.rs"]
mod notes;
#[path = "../../ui/examples/apps/settings.rs"]
mod settings_app;
#[path = "../examples/common/sim.rs"]
mod sim;

use raw::Raw;
use vibe_proto::{Event, Request, Resolution, Setting, Settings, WindowFlags};
use vibe_ui::Scale;
use vibe_wm::keymap::evdev::*;
use vibe_wm::*;

fn k(p: u16) -> Scale {
    Scale::new(p).unwrap()
}

fn full_settings(evs: &[Event]) -> Vec<Settings> {
    evs.iter()
        .filter_map(|e| match e {
            Event::FullSettings { settings } => Some(settings.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn decorations_and_panel_scale() {
    for p in [100u16, 125, 150, 175, 200] {
        let mut r = Raw::with(Config {
            screen: Size::new(2560, 1600),
            scale: p,
            ..Config::default()
        });
        assert_eq!(r.eng.scale(), k(p));
        let c = r.client();
        r.window(c, 1, k(p).px(400) as u32, k(p).px(300) as u32);
        let w = r.info(c, 1);
        let s = k(p);
        // Title bar and border scale; the content keeps what the client asked for.
        assert_eq!(w.content.size(), Size::new(s.px(400), s.px(300)), "{p}");
        assert_eq!(w.content.y - w.frame.y, s.px(38));
        assert_eq!(w.content.x - w.frame.x, s.line());
        // The work area leaves the scaled panel's room.
        assert_eq!(r.eng.work_area().h, 1600 - s.px(64));
        let tb = r.eng.taskbar_button(c, 1).expect("taskbar");
        assert_eq!(tb.h, s.px(38));
        // Cursors: rasterized at the scaled size (64 at 200 %), hotspot scaled with them.
        let img = r.eng.cursor_image(CursorKind::Arrow);
        assert_eq!(img.width, s.px(32).min(64));
        let hot = |v: i32| (v * img.width * 2 + 32) / 64;
        assert_eq!(img.hotspot, Point::new(hot(4), hot(3)), "{p}");
        let ink = img.pixels.iter().filter(|&&px| px >> 24 > 128).count() as i32;
        assert!(
            ink > 40 * (img.width * img.width) / (32 * 32),
            "{p}: arrow ink {ink}"
        );
    }
}

#[test]
fn scale_rule_and_clamping() {
    // 200 % is refused on 1280x800 (logical 640x400 < 800x480); 150 % is fine.
    let mut r = Raw::new();
    assert!(!r.eng.change_setting(Setting::Scale(200)));
    assert!(!r.eng.change_setting(Setting::Scale(175)));
    assert!(!r.eng.change_setting(Setting::Scale(110)));
    assert_eq!(r.eng.scale(), Scale::ONE);
    assert!(r.eng.change_setting(Setting::Scale(150)));
    assert_eq!(r.eng.scale(), k(150));
    r.drain();
    assert!(r.actions.contains(&HostAction::SettingChanged {
        setting: Setting::Scale(150)
    }));
    // A config asking for too much is lowered at start.
    let r = Raw::with(Config {
        scale: 200,
        ..Config::default()
    });
    assert_eq!(r.eng.scale(), k(150));
    let r = Raw::with(Config {
        screen: Size::new(1024, 768),
        scale: 175,
        ..Config::default()
    });
    assert_eq!(r.eng.scale(), k(125));
}

#[test]
fn live_scale_keeps_logical_sizes_and_tells_clients() {
    let mut r = Raw::with(Config {
        screen: Size::new(1920, 1200),
        boot_screen: Some(Size::new(1920, 1200)),
        ..Config::default()
    });
    let sub = r.client();
    r.req(sub, Request::GetFullSettings);
    let s0 = full_settings(&r.take(sub));
    assert_eq!(s0.len(), 1);
    assert_eq!(
        (s0[0].scale, s0[0].resolution, s0[0].boot_resolution),
        (
            100,
            Resolution::new(1920, 1200),
            Resolution::new(1920, 1200)
        )
    );
    let c = r.client();
    r.create_ex(c, 1, 600, 400, (300, 200), (900, 0), WindowFlags::RESIZABLE);
    let (w, h) = r.last_configure(c, 1).unwrap();
    r.show(c, 1, w, h, 0xFF20_4060);
    r.create(c, 2, 500, 300);
    let (w2, h2) = r.last_configure(c, 2).unwrap();
    r.show(c, 2, w2, h2, 0xFF60_4020);
    r.wait(400);
    // Window 2 maximized.
    let f2 = r.info(c, 2).frame;
    r.move_to(f2.x + f2.w / 3, f2.y + 10);
    r.eng.key(r.now, KEY_LEFTMETA, true);
    r.eng.key(r.now, KEY_UP, true);
    r.eng.key(r.now, KEY_UP, false);
    r.eng.key(r.now, KEY_LEFTMETA, false);
    r.wait(400);
    assert_eq!(r.info(c, 2).mode, Mode::Maximized);
    let before = r.info(c, 1);
    let centre = |f: Rect| (f.x + f.w / 2, f.y + f.h / 2);
    r.take(c);
    r.take(sub);
    // 150 %: through the protocol, as the Settings app does it.
    r.req(
        sub,
        Request::SetSetting {
            setting: Setting::Scale(150),
        },
    );
    r.wait(400);
    let after = r.info(c, 1);
    assert_eq!(
        after.content.size(),
        Size::new(900, 600),
        "logical size kept: 600x400 at 150 %"
    );
    let (a, b) = (centre(before.frame), centre(after.frame));
    assert!(
        (a.0 - b.0).abs() <= 2 && (a.1 - b.1).abs() <= 2,
        "same centre {a:?} {b:?}"
    );
    assert_eq!(r.last_configure(c, 1), Some((900, 600)));
    // The maximized window refits the (smaller) work area.
    let work = r.eng.work_area();
    assert_eq!(r.info(c, 2).frame, work);
    assert_eq!(work.h, 1200 - 96);
    let s = full_settings(&r.take(sub));
    assert_eq!(s.last().map(|s| s.scale), Some(150));
    r.drain();
    assert!(r.actions.contains(&HostAction::SettingChanged {
        setting: Setting::Scale(150)
    }));
    // Size limits were rescaled: the window cannot be made smaller than 450x300 now.
    // Raise window 1 above the maximized one (taskbar), then drag its corner inwards.
    let tb = r.eng.taskbar_button(c, 1).unwrap();
    r.click(tb.x + tb.w / 2, tb.y + tb.h / 2);
    r.wait(300);
    let f = r.info(c, 1).frame;
    r.drag((f.right() - 2, f.bottom() - 2), (f.x + 10, f.y + 10));
    r.wait(300);
    assert_eq!(r.info(c, 1).content.size(), Size::new(450, 300));
    // Back to 100 %: the logical size comes back exactly.
    r.eng.change_setting(Setting::Scale(100));
    r.wait(400);
    assert_eq!(r.info(c, 1).content.size(), Size::new(300, 200));
}

#[test]
fn resolution_round_trip_with_the_host() {
    let mut r = Raw::new();
    let sub = r.client();
    r.req(sub, Request::GetFullSettings);
    r.take(sub);
    let c = r.client();
    r.window(c, 1, 500, 300);
    r.wait(300);
    r.eng.change_setting(Setting::Scale(150));
    r.drain();
    r.actions.clear();
    // Not offered: refused. The current mode: accepted, nothing to do.
    assert!(
        !r.eng
            .change_setting(Setting::Resolution { w: 1366, h: 768 })
    );
    assert!(
        r.eng
            .change_setting(Setting::Resolution { w: 1280, h: 800 })
    );
    r.drain();
    assert!(r.actions.is_empty());
    // A listed mode: the engine asks the host and changes nothing yet.
    assert!(
        r.eng
            .change_setting(Setting::Resolution { w: 2560, h: 1600 })
    );
    r.drain();
    assert_eq!(
        r.actions,
        vec![HostAction::SetResolution {
            width: 2560,
            height: 1600
        }]
    );
    assert_eq!(r.eng.screen_size(), Size::new(1280, 800));
    r.actions.clear();
    // The switch failed: settings are re-sent unchanged (the app shows the old mode again).
    r.eng.resolution_changed(Size::new(1280, 800));
    r.drain();
    assert!(r.actions.is_empty());
    assert_eq!(
        full_settings(&r.take(sub)).last().map(|s| s.resolution),
        Some(Resolution::new(1280, 800))
    );
    // It worked: re-laid out, persisted.
    r.eng.resolution_changed(Size::new(2560, 1600));
    r.fb = vibe_gfx::Surface::new(2560, 1600);
    r.wait(300);
    assert_eq!(r.eng.screen_size(), Size::new(2560, 1600));
    assert!(r.actions.contains(&HostAction::SettingChanged {
        setting: Setting::Resolution { w: 2560, h: 1600 }
    }));
    assert_eq!(
        full_settings(&r.take(sub))
            .last()
            .map(|s| (s.resolution, s.scale)),
        Some((Resolution::new(2560, 1600), 150))
    );
    // 200 % is allowed now; going back to 1024x768 lowers it to 125 % (and persists that).
    assert!(r.eng.change_setting(Setting::Scale(200)));
    r.actions.clear();
    r.eng.resolution_changed(Size::new(1024, 768));
    r.fb = vibe_gfx::Surface::new(1024, 768);
    r.wait(300);
    assert_eq!(r.eng.scale(), k(125));
    assert!(r.actions.contains(&HostAction::SettingChanged {
        setting: Setting::Scale(125)
    }));
    let w = r.info(c, 1);
    let work = r.eng.work_area();
    assert!(
        work.contains_rect(&w.frame),
        "window {:?} inside {:?}",
        w.frame,
        work
    );
}

/// A scripted session at each scale with real toolkit apps, every frame checked against a
/// full repaint; then live scale and resolution changes with the launcher open.
#[test]
fn damage_is_exact_at_other_scales() {
    use sim::*;
    for (n, p) in [125u16, 150, 175, 200].into_iter().enumerate() {
        let s = k(p);
        let mut sim = Sim::new(Config {
            screen: Size::new(2560, 1600),
            scale: p,
            dark: n % 2 == 1,
            apps: demo_apps(),
            ..Config::default()
        });
        sim.check = true;
        sim.prefix = format!("wm-scale-{p}");
        sim.spawn_ui(
            Icon::Settings,
            (s.px(620), s.px(480)),
            settings_app::Settings::new,
        );
        sim.spawn_ui(Icon::Note, (s.px(600), s.px(420)), notes::Notes::new);
        sim.spawn(Box::new(Painter::new(s.px(300), s.px(200), 0x336699)), 0);
        sim.settle();
        let w = sim.window(0);
        // Title-bar drag, double-click maximize and restore, edge resize.
        sim.drag(
            (w.frame.x + s.px(200), w.frame.y + s.px(15)),
            (w.frame.x + s.px(260), w.frame.y + s.px(90)),
            6,
            true,
        );
        let w = sim.window(0);
        sim.double_click(w.frame.x + s.px(200), w.frame.y + s.px(15));
        sim.settle();
        sim.double_click(w.frame.x + s.px(200), s.px(15));
        sim.settle();
        let w = sim.window(1);
        sim.drag(
            (w.frame.right() - 1, w.frame.bottom() - 1),
            (w.frame.right() + s.px(60), w.frame.bottom() + s.px(40)),
            5,
            true,
        );
        sim.settle();
        // Launcher, quick menu, switcher.
        sim.combo(&[KEY_LEFTALT], KEY_F1);
        sim.settle();
        sim.type_text("no");
        sim.settle();
        sim.tap(KEY_ESC);
        sim.settle();
        sim.eng.change_setting(Setting::Dark(n % 2 == 0));
        sim.settle();
        sim.key(KEY_LEFTALT, true);
        sim.tap(KEY_TAB);
        sim.advance(100);
        sim.key(KEY_LEFTALT, false);
        sim.settle();
        let pr = sim.eng.screen_size();
        sim.click(pr.w - s.px(40), pr.h - s.px(30));
        sim.settle();
        sim.tap(KEY_ESC);
        sim.settle();
        // Live changes: scale down and up again, then a mode switch, launcher open.
        sim.combo(&[KEY_LEFTALT], KEY_F1);
        sim.advance(60);
        sim.eng.change_setting(Setting::Scale(100));
        sim.settle();
        sim.eng.change_setting(Setting::Scale(p));
        sim.settle();
        sim.eng.resolution_changed(Size::new(1920, 1200));
        let size = sim.eng.screen_size();
        sim.fb = vibe_gfx::Surface::new(size.w, size.h);
        sim.eng.damage_all();
        sim.settle();
        assert!(sim.checks > 40, "{p}: {} checks", sim.checks);
        sim.advance(1500);
        assert!(!sim.eng.wants_frame(), "{p}: settles to idle");
    }
}

#[test]
fn clients_can_resize_their_own_window() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 400, 300);
    r.wait(300);
    let before = r.info(c, 1);
    r.req(c, Request::SetSize { window: 1, width: 500, height: 320 });
    let after = r.info(c, 1);
    assert_eq!(after.content.size(), Size::new(500, 320));
    // Grows about its centre.
    assert!((before.frame.x + before.frame.w / 2 - (after.frame.x + after.frame.w / 2)).abs() <= 1);
    assert_eq!(r.last_configure(c, 1), Some((500, 320)));
    // Clamped to the screen; unknown windows are errors.
    r.req(c, Request::SetSize { window: 1, width: 9000, height: 9000 });
    assert!(r.eng.work_area().contains_rect(&r.info(c, 1).frame));
    r.req(c, Request::SetSize { window: 7, width: 10, height: 10 });
    assert!(r.take(c).iter().any(|e| matches!(e, Event::Error { window: 7, .. })));
}

#[test]
fn fixed_resolution_offers_only_the_current_mode() {
    let mut r = Raw::with(Config {
        screen: Size::new(1024, 768),
        fixed_resolution: true,
        ..Config::default()
    });
    let sub = r.client();
    r.req(sub, Request::GetFullSettings);
    let s = full_settings(&r.take(sub));
    assert!(s[0].fixed_resolution);
    assert_eq!(s[0].resolution_choices(), [Resolution::new(1024, 768)]);
    // Another mode (even one of the usual list) is refused; nothing reaches the host.
    r.req(
        sub,
        Request::SetSetting {
            setting: Setting::Resolution { w: 1280, h: 800 },
        },
    );
    r.wait(100);
    r.drain();
    assert!(
        !r.actions
            .iter()
            .any(|a| matches!(a, HostAction::SetResolution { .. }))
    );
    // Scale still works on a fixed mode.
    r.req(
        sub,
        Request::SetSetting {
            setting: Setting::Scale(125),
        },
    );
    r.wait(100);
    assert_eq!(r.eng.scale(), k(125));
}
