//! Portrait phone-mode tests and 750x1334 preview renderer.

#[path = "common/raw.rs"]
mod raw;

use raw::Raw;
use vibe_proto::{Button, Event, Key, KeyState, Request, WindowFlags, WindowKind};
use vibe_wm::*;

fn write_ppm(path: &str, fb: &vibe_gfx::Surface<'_>) {
    let (w, h) = (fb.width() as usize, fb.height() as usize);
    let mut out = Vec::with_capacity(32 + w * h * 3);
    out.extend_from_slice(format!("P6\n{w} {h}\n255\n").as_bytes());
    for y in 0..h {
        for x in 0..w {
            let px = fb.pixel(x as i32, y as i32).unwrap_or(0);
            out.push(((px >> 16) & 0xff) as u8);
            out.push(((px >> 8) & 0xff) as u8);
            out.push((px & 0xff) as u8);
        }
    }
    std::fs::write(path, out).expect("write ppm");
}

#[test]
fn phone_mode_home_and_osk_render_and_type() {
    let parsed = vibe_wm::apps::parse(include_str!("../../../assets/etc/apps.conf"));
    let cfg = Config {
        screen: Size::new(750, 1334),
        dark: true,
        scale: 200,
        software_cursor: false,
        reduce_motion: true,
        apps: parsed.entries,
        ..Config::default()
    };
    let mut r = Raw::with(cfg);
    // 2026-12-04 14:57 local
    r.eng.set_wall_clock(r.now, Some(1_796_396_220_000));
    r.eng.set_status(Status { cpu: 18, mem_used: 34_000, mem_total: 980_000 });
    r.eng.render(r.now, &mut r.fb.canvas());

    if let Ok(dir) = std::env::var("PHONE_PREVIEW_DIR") {
        write_ppm(&format!("{dir}/phone_home.ppm"), &r.fb);
    }

    // Open a normal window: in phone mode it auto-maximizes.
    let c = r.eng.client_connected().unwrap();
    r.req(c, Request::Hello { version: vibe_proto::VERSION, app_name: "Terminal".into(), icon: 4 });
    r.req(c, Request::CreateWindow {
        window: 1,
        kind: WindowKind::Normal,
        parent: 0,
        flags: WindowFlags::RESIZABLE,
        title: "Terminal".into(),
        width: 400,
        height: 300,
        min_width: 0,
        min_height: 0,
        max_width: 0,
        max_height: 0,
    });
    let w0 = r.info(c, 1);
    assert_eq!(w0.mode, Mode::Maximized);
    // Frameless edge-to-edge in phone mode: content fills the entire frame (no wasted title bar).
    assert_eq!(w0.content, w0.frame);
    r.show(c, 1, w0.content.w as u32, w0.content.h as u32, 0xFF10_181B);
    r.eng.render(r.now, &mut r.fb.canvas());

    // Touch swipe-to-scroll inside content delivers Event::Scroll without a stray release click.
    r.take(c);
    r.eng.pointer_motion(r.now, 375, 500);
    r.eng.pointer_button(r.now, Button::Left, true);
    r.eng.pointer_motion(r.now, 375, 420);
    r.eng.pointer_motion(r.now, 375, 360);
    r.eng.pointer_button(r.now, Button::Left, false);
    r.drain();
    let scroll_evs = r.take(c);
    assert!(
        scroll_evs.iter().any(|e| matches!(e, Event::Scroll { dy, .. } if *dy > 0)),
        "expected vertical touch swipe to emit Event::Scroll, got {scroll_evs:?}"
    );
    assert!(
        scroll_evs.iter().any(|e| matches!(e, Event::PointerButton { pressed: false, .. })),
        "touch swipe must end with a release so the client does not keep the button pressed: {scroll_evs:?}"
    );

    // Tap the "Keys" button (3rd of 4 buttons in the bottom nav bar).
    let keys_x = 750 * 5 / 8;
    let keys_y = 1334 - 60;
    r.eng.pointer_motion(r.now, keys_x, keys_y);
    r.eng.pointer_button(r.now, Button::Left, true);
    r.eng.pointer_button(r.now, Button::Left, false);
    r.drain();
    let w1 = r.info(c, 1);
    assert!(w1.content.h < w0.content.h, "OSK should shrink maximized window height");
    // Client redraws at the new size above the keyboard.
    r.show(c, 1, w1.content.w as u32, w1.content.h as u32, 0xFF10_181B);
    r.eng.render(r.now, &mut r.fb.canvas());

    if let Ok(dir) = std::env::var("PHONE_PREVIEW_DIR") {
        write_ppm(&format!("{dir}/phone_osk.ppm"), &r.fb);
    }

    // Tap 'q' (top-left key on OSK) and verify the Terminal receives Key::Char('q').
    let q_x = 40;
    let q_y = 1334 - 120 - 416 + 40;
    r.take(c);
    r.eng.pointer_motion(r.now, q_x, q_y);
    r.eng.pointer_button(r.now, Button::Left, true);
    r.eng.pointer_button(r.now, Button::Left, false);
    r.drain();
    let evs = r.take(c);
    assert!(
        evs.iter().any(|e| matches!(e, Event::Key { key: Key::Char('q'), state: KeyState::Pressed, text: Some('q'), .. })),
        "expected OSK to deliver 'q', got {evs:?}"
    );
}

fn phone_with_window() -> (Raw, ClientId) {
    let cfg = Config { screen: Size::new(750, 1334), scale: 200, reduce_motion: true, software_cursor: false, ..Config::default() };
    let mut r = Raw::with(cfg);
    let c = r.client();
    let (w, h) = r.window(c, 1, 400, 300);
    assert!(w > 0 && h > 0);
    r.eng.render(r.now, &mut r.fb.canvas());
    r.take(c);
    (r, c)
}

fn tap_key_q(r: &mut Raw) {
    // Open the OSK ("Keys" nav button), then tap 'q' (top-left key).
    r.click(750 * 5 / 8, 1334 - 60);
    r.click(40, 1334 - 120 - 416 + 40);
}

#[test]
fn touch_scroll_releases_the_button_at_the_end() {
    let (mut r, c) = phone_with_window();
    r.drag((375, 500), (375, 300));
    let evs = r.take(c);
    let press = evs.iter().position(|e| matches!(e, Event::PointerButton { pressed: true, .. }));
    let release = evs.iter().rposition(|e| matches!(e, Event::PointerButton { pressed: false, .. }));
    assert!(evs.iter().any(|e| matches!(e, Event::Scroll { .. })), "{evs:?}");
    assert!(press.is_some() && release > press, "scroll drag never released: {evs:?}");
}

#[test]
fn osk_never_types_into_a_hidden_window() {
    let (mut r, c) = phone_with_window();
    r.tap(0xac); // Home: minimizes every window.
    r.wait(300);
    r.take(c);
    tap_key_q(&mut r);
    let evs = r.take(c);
    assert!(!evs.iter().any(|e| matches!(e, Event::Key { .. })), "hidden window got keys: {evs:?}");
}

#[test]
fn hidden_window_does_not_schedule_frames() {
    let (mut r, c) = phone_with_window();
    r.wait(100);
    r.tap(0xac); // Home.
    r.wait(300);
    // A client that keeps repainting while hidden must not wake the compositor.
    let (w, h) = r.last_configure(c, 1).unwrap_or((100, 100));
    r.take(c);
    r.show(c, 1, w, h, 0xFF10_181B);
    assert!(!r.eng.wants_frame(), "frame scheduled for a hidden window");
    r.wait(100);
    assert!(
        !r.take(c).iter().any(|e| matches!(e, Event::FrameDone { .. })),
        "FrameDone sent to a hidden window"
    );
}

#[test]
fn generic_library_has_no_device_names() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for e in std::fs::read_dir(src).unwrap() {
        let path = e.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("iPhone"), "{} hard-codes a device name", path.display());
        assert!(!text.contains("n61"), "{} hard-codes a board name", path.display());
    }
}

#[test]
fn landscape_phone_home_fits_all_twelve_apps_and_launches_last() {
    let parsed = vibe_wm::apps::parse(include_str!("../../../assets/etc/apps.conf"));
    assert!(parsed.entries.len() >= 12, "expected 12 apps in apps.conf");
    let last_cmd = parsed.entries[11].command.clone();
    let cfg = Config {
        screen: Size::new(1334, 750),
        dark: true,
        scale: 200,
        form_factor: FormFactor::Phone,
        software_cursor: false,
        reduce_motion: true,
        apps: parsed.entries,
        ..Config::default()
    };
    let mut r = Raw::with(cfg);
    // In landscape 1334x750, clamp_scale steps 200 -> 150 (MIN_LOGICAL_W=800, MIN_LOGICAL_H=480).
    assert_eq!(r.eng.scale().percent(), 150);
    r.eng.set_wall_clock(r.now, Some(1_796_396_220_000));
    r.eng.set_status(Status { cpu: 24, mem_used: 128, mem_total: 512 });
    r.eng.render(r.now, &mut r.fb.canvas());

    // Landscape 1334x750 @150% uses a 6x2 grid inside home_rect (y = 51..660):
    // pad_x = 24, grid_w = 1286, cell_w = 214, header_h = 78, cell_h = 162.
    // Slot 11 (row 1, col 5) center in screen coordinates:
    let tap_x = 24 + 5 * 214 + 107;
    let tap_y = 51 + 78 + 162 + 81;
    r.click(tap_x, tap_y);
    assert!(
        r.actions.iter().any(|a| matches!(a, HostAction::Launch { command, .. } if command == &last_cmd)),
        "expected landscape phone home slot 11 to launch {last_cmd}, got {:?}",
        r.actions
    );
}
