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
        !scroll_evs.iter().any(|e| matches!(e, Event::PointerButton { pressed: false, .. })),
        "touch swipe must not emit a stray click release"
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
