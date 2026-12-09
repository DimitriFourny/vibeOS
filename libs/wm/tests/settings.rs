//! Desktop settings: the `GetSettings` / `SetSetting` protocol, validation, broadcasts, the
//! host persistence action, the shell's own switches, and pixel-exact damage for every live
//! change (theme with real toolkit apps open, layout chip, clock zone and 12/24 h format).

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
use vibe_proto::{ErrorCode, Event, Key, Request, Setting, Settings};
use vibe_wm::keymap::evdev::*;
use vibe_wm::*;

fn settings_events(evs: &[Event]) -> Vec<Settings> {
    evs.iter()
        .filter_map(|e| match e {
            Event::Settings { settings } => Some(settings.clone()),
            _ => None,
        })
        .collect()
}

fn changed(r: &mut Raw) -> Vec<Setting> {
    let out = r
        .actions
        .iter()
        .filter_map(|a| match a {
            HostAction::SettingChanged { setting } => Some(setting.clone()),
            _ => None,
        })
        .collect();
    r.actions.clear();
    out
}

#[test]
fn get_subscribes_and_set_applies_validates_and_broadcasts() {
    let mut r = Raw::new();
    let sub = r.client();
    let other = r.client();
    r.window(other, 1, 300, 200);
    r.wait(300);
    r.take(other);
    r.req(sub, Request::GetSettings);
    assert_eq!(settings_events(&r.take(sub)), vec![Settings::default()]);

    // Theme: applied, everyone gets ThemeChanged, only the subscriber gets Settings.
    r.req(
        other,
        Request::SetSetting {
            setting: Setting::Dark(true),
        },
    );
    assert!(r.eng.dark());
    let ev = r.take(other);
    assert!(ev.contains(&Event::ThemeChanged { dark: true }));
    assert!(settings_events(&ev).is_empty(), "not subscribed");
    let s = settings_events(&r.take(sub));
    assert_eq!(s.len(), 1);
    assert!(s[0].dark);
    assert_eq!(changed(&mut r), vec![Setting::Dark(true)]);

    // Layout by alias, normalized for persistence; subsequent keys use it.
    r.req(
        sub,
        Request::SetSetting {
            setting: Setting::Layout("AZERTY".into()),
        },
    );
    assert_eq!(r.eng.layout(), Layout::Fr);
    assert_eq!(changed(&mut r), vec![Setting::Layout("fr".into())]);
    assert_eq!(
        settings_events(&r.take(sub))
            .last()
            .map(|s| s.layout.clone()),
        Some("fr".into())
    );
    r.tap(KEY_Q);
    assert!(r.take(other).iter().any(|e| matches!(
        e,
        Event::Key {
            key: Key::Char('a'),
            text: Some('a'),
            ..
        }
    )));

    // Time zone, reduce motion, 12-hour clock.
    r.req(
        sub,
        Request::SetSetting {
            setting: Setting::TzMinutes(-330),
        },
    );
    r.req(
        sub,
        Request::SetSetting {
            setting: Setting::ReduceMotion(true),
        },
    );
    r.req(
        sub,
        Request::SetSetting {
            setting: Setting::Clock24h(false),
        },
    );
    assert_eq!(
        (r.eng.timezone(), r.eng.reduce_motion(), r.eng.clock_24h()),
        (-330, true, false)
    );
    assert_eq!(
        changed(&mut r),
        vec![
            Setting::TzMinutes(-330),
            Setting::ReduceMotion(true),
            Setting::Clock24h(false)
        ]
    );
    assert_eq!(settings_events(&r.take(sub)).len(), 3);
    assert_eq!(
        r.eng.settings(),
        Settings {
            dark: true,
            layout: "fr".into(),
            tz_minutes: -330,
            reduce_motion: true,
            clock_24h: false,
            scale: 100,
            resolution: vibe_proto::Resolution::new(1280, 800),
            boot_resolution: vibe_proto::Resolution::new(1280, 800),
            fixed_resolution: false,
            rotation: 0,
        }
    );

    // Setting the current value again: no broadcast, nothing to persist.
    r.req(
        sub,
        Request::SetSetting {
            setting: Setting::Dark(true),
        },
    );
    assert!(changed(&mut r).is_empty());
    assert!(r.take(sub).is_empty());

    // Invalid values: BadValue, nothing changes.
    let before = r.eng.settings();
    for bad in [
        Setting::Layout("dvorak".into()),
        Setting::Layout(String::new()),
        Setting::TzMinutes(14 * 60 + 1),
        Setting::TzMinutes(i32::MIN),
    ] {
        r.req(sub, Request::SetSetting { setting: bad });
        assert!(r.take(sub).contains(&Event::Error {
            code: ErrorCode::BadValue,
            window: 0
        }));
    }
    assert_eq!(r.eng.settings(), before);
    assert!(changed(&mut r).is_empty());

    // The host's own set_* calls notify subscribers but are not persisted.
    r.eng.set_dark(false);
    r.eng.set_timezone(60);
    r.drain();
    assert_eq!(settings_events(&r.take(sub)).len(), 2);
    assert!(changed(&mut r).is_empty());

    // Before Hello, settings requests are handshake errors.
    let c = r.eng.client_connected().unwrap();
    r.req(c, Request::GetSettings);
    assert!(r.take(c).contains(&Event::Error {
        code: ErrorCode::Handshake,
        window: 0
    }));
}

#[test]
fn shell_switches_are_user_changes() {
    let mut r = Raw::with(Config {
        apps: vec![
            AppEntry::new("Files", Icon::Folder, "/bin/files"),
            AppEntry::new("Settings", Icon::Settings, "/bin/settings --x"),
        ],
        ..Config::default()
    });
    let c = r.client();
    r.req(c, Request::GetSettings);
    r.window(c, 1, 300, 200);
    r.wait(300);
    r.take(c);
    let s = r.eng.screen_size();
    let power = (s.w - 8 - 6 - 19, s.h - 8 - 24);
    // Quick menu: theme, layout, motion (keyboard), then "All settings…".
    r.click(power.0, power.1);
    for _ in 0..3 {
        r.tap(KEY_DOWN);
        r.tap(KEY_ENTER);
    }
    assert_eq!(
        changed(&mut r),
        vec![
            Setting::Dark(true),
            Setting::Layout("fr".into()),
            Setting::ReduceMotion(true)
        ]
    );
    assert_eq!(settings_events(&r.take(c)).len(), 3);
    r.tap(KEY_DOWN);
    r.tap(KEY_ENTER);
    assert!(!r.eng.menu_open());
    assert_eq!(
        r.actions.last(),
        Some(&HostAction::Launch {
            command: "/bin/settings --x".into()
        })
    );
    // The layout chip on the panel.
    r.actions.clear();
    r.wait(400);
    let mut chip = None;
    for x in (s.w - 250..s.w - 100).step_by(4) {
        r.click(x, power.1);
        if r.eng.layout() == Layout::Us {
            chip = Some(x);
            break;
        }
        if r.eng.menu_open() || r.eng.launcher_open() {
            r.tap(KEY_ESC);
        }
    }
    assert!(chip.is_some(), "layout chip not found");
    assert_eq!(changed(&mut r), vec![Setting::Layout("us".into())]);
}

#[test]
fn timezone_and_clock_format_move_the_wall_clock() {
    let mut r = Raw::new();
    r.wait(100);
    // 2026-11-30 14:32:30 UTC, shown as local UTC+1.
    let utc = 20_787i64 * 86_400_000 + (14 * 60 + 32) * 60_000 + 30_000;
    r.eng.set_timezone(60);
    r.eng.set_wall_clock(r.now, Some(utc + 3_600_000));
    r.wait(100);
    assert!(r.frame().is_empty(), "settled");
    let dl0 = r.eng.next_deadline().unwrap();
    // Zone change: the clock is re-shifted at once (panel damage only), the next-minute
    // deadline keeps its phase.
    r.eng.change_setting(Setting::TzMinutes(-300));
    let d = r.frame();
    assert!(!d.is_empty());
    let panel_top = r.eng.screen_size().h - 80;
    assert!(
        d.rects().iter().all(|x| x.y >= panel_top),
        "{:?}",
        d.rects()
    );
    assert_eq!(
        r.eng.next_deadline(),
        Some(dl0),
        "the next minute keeps its phase"
    );
    // 12-hour format repaints the clock; same value again does nothing.
    r.eng.change_setting(Setting::Clock24h(false));
    assert!(!r.frame().is_empty());
    r.eng.change_setting(Setting::Clock24h(false));
    assert!(r.frame().is_empty());
}

/// Every live change with real toolkit apps open: the incrementally maintained framebuffer
/// equals a full repaint after each frame, and the apps follow the theme.
#[test]
fn live_changes_are_damage_exact() {
    use sim::*;
    for dark in [false, true] {
        let mut s = Sim::new(Config {
            screen: Size::new(1024, 700),
            dark,
            apps: demo_apps(),
            ..Config::default()
        });
        s.check = true;
        s.prefix = format!("settings-live-{dark}");
        s.spawn_ui(Icon::Settings, (620, 480), settings_app::Settings::new);
        s.spawn_ui(Icon::Note, (600, 420), notes::Notes::new);
        s.spawn(Box::new(Painter::new(300, 200, 0x336699)), 0);
        s.settle();
        s.eng.set_wall_clock(s.now, Some(1_764_513_150_000));
        s.settle();
        let changes = [
            Setting::Dark(!dark),
            Setting::Layout("fr".into()),
            Setting::TzMinutes(345),
            Setting::Clock24h(false),
            Setting::ReduceMotion(true),
            Setting::Dark(dark),
            Setting::TzMinutes(-720),
            Setting::Layout("us".into()),
            Setting::Clock24h(true),
        ];
        for c in changes {
            // Through the protocol, as the Settings app does it.
            s.clients[2]
                .outbox
                .push_back(encode(Request::SetSetting { setting: c }));
            s.pump();
            s.advance(40);
        }
        // Theme flips while the launcher and the quick menu are open.
        s.combo(&[KEY_LEFTALT], KEY_F1);
        s.advance(60);
        s.eng.change_setting(Setting::Dark(!dark));
        s.advance(60);
        s.tap(KEY_ESC);
        s.settle();
        assert_eq!(s.eng.dark(), !dark);
        assert!(s.checks > 15, "{} checks", s.checks);
        s.advance(1000);
        assert!(!s.eng.wants_frame(), "settles to idle");
    }
}

fn encode(r: Request) -> (Vec<u8>, Vec<u32>) {
    let (mut b, mut h) = (Vec::new(), Vec::new());
    r.encode(&mut b, &mut h).unwrap();
    (b, h)
}
