//! Shell layout selection (`FormFactor`): touch mode is independent of the screen orientation.

#[path = "common/raw.rs"]
mod raw;

use raw::Raw;
use vibe_wm::{Config, FormFactor, Size};

fn raw(w: i32, h: i32, form_factor: FormFactor) -> Raw {
    let cfg = Config { screen: Size::new(w, h), form_factor, scale: 200, reduce_motion: true, ..Config::default() };
    let mut r = Raw::with(cfg);
    r.eng.render(r.now, &mut r.fb.canvas());
    r
}

#[test]
fn tablet_is_touch_in_both_orientations() {
    assert!(raw(1536, 2048, FormFactor::Tablet).eng.phone_mode());
    assert!(raw(2048, 1536, FormFactor::Tablet).eng.phone_mode());
}

#[test]
fn default_keeps_portrait_phone_and_landscape_desktop() {
    assert!(raw(750, 1334, FormFactor::default()).eng.phone_mode());
    assert!(!raw(1334, 750, FormFactor::default()).eng.phone_mode());
}

#[test]
fn desktop_in_portrait_is_not_phone() {
    assert!(!raw(1080, 1920, FormFactor::Desktop).eng.phone_mode());
}

#[test]
fn explicit_mode_survives_rotation() {
    let mut r = raw(1536, 2048, FormFactor::Tablet);
    r.eng.resize_screen(Size::new(2048, 1536));
    assert!(r.eng.phone_mode());
    let mut d = raw(1080, 1920, FormFactor::Desktop);
    d.eng.resize_screen(Size::new(1920, 1080));
    d.eng.resize_screen(Size::new(1080, 1920));
    assert!(!d.eng.phone_mode());
}

#[test]
fn boot_token_parsing() {
    assert_eq!(FormFactor::from_code("tablet"), Some(FormFactor::Tablet));
    assert_eq!(FormFactor::from_code("bogus"), None);
}
