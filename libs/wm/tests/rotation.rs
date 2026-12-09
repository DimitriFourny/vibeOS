//! Screen rotation (0°, 90°, 180°, 270°): coordinate transforms, partial damage isolation,
//! pixel-exact rotated compositing, live rotation relayout, software cursor fallback, and prefs.

#![allow(dead_code)]

#[path = "common/raw.rs"]
mod raw;

use raw::Raw;
use vibe_gfx::{Point, Rect, Size, Surface};
use vibe_proto::{ErrorCode, Event, Request, Resolution, Setting, Settings};
use vibe_ui::Scale;
use vibe_wm::prefs::{self, Overrides};
use vibe_wm::*;

fn full_settings(evs: &[Event]) -> Vec<Settings> {
    evs.iter()
        .filter_map(|e| match e {
            Event::FullSettings { settings } => Some(settings.clone()),
            _ => None,
        })
        .collect()
}

fn rotate_surface_ref(logical: &Surface<'_>, phys: Size, rot: Rotation) -> Surface<'static> {
    let mut out = Surface::new(phys.w, phys.h);
    let stride = out.stride();
    let dst = out.pixels_mut();
    for ly in 0..logical.height() {
        for lx in 0..logical.width() {
            let p = rot.fwd(phys, Point::new(lx, ly));
            let c = logical.pixel(lx, ly).unwrap();
            dst[p.y as usize * stride + p.x as usize] = c;
        }
    }
    out
}

#[test]
fn point_and_rect_transforms_round_trip() {
    for phys in [
        Size::new(1280, 800),
        Size::new(750, 1334),
        Size::new(37, 53),
        Size::new(101, 67),
    ] {
        for rot in Rotation::ALL {
            let log = rot.logical_size(phys);
            assert_eq!(rot.swaps_axes(), rot == Rotation::R90 || rot == Rotation::R270);
            assert_eq!(Rotation::from_degrees(rot.degrees()), Some(rot));

            // Corner and interior points round-trip in both directions.
            let pts = [
                Point::new(0, 0),
                Point::new(log.w - 1, 0),
                Point::new(0, log.h - 1),
                Point::new(log.w - 1, log.h - 1),
                Point::new(log.w / 2, log.h / 2),
                Point::new(7.min(log.w - 1), 13.min(log.h - 1)),
            ];
            for p in pts {
                let pp = rot.fwd(phys, p);
                assert!(pp.x >= 0 && pp.x < phys.w && pp.y >= 0 && pp.y < phys.h, "{rot:?} {phys:?} {p:?} -> {pp:?}");
                assert_eq!(rot.inv(phys, pp), p, "{rot:?} {phys:?} {p:?}");
            }

            // Edge, 1x1, strip, interior, and full-screen rects match point-by-point transforms.
            let rects = [
                Rect::new(0, 0, 1, 1),
                Rect::new(log.w - 1, 0, 1, 1),
                Rect::new(0, log.h - 1, 1, 1),
                Rect::new(log.w - 1, log.h - 1, 1, 1),
                Rect::new(0, 0, log.w, 1),
                Rect::new(0, 0, 1, log.h),
                Rect::new(log.w - 5, log.h - 7, 5, 7),
                Rect::new(3, 5, 19.min(log.w - 3), 23.min(log.h - 5)),
                Rect::new(0, 0, log.w, log.h),
            ];
            for r in rects {
                let pr = rot.rect(phys, r);
                assert!(pr.x >= 0 && pr.y >= 0 && pr.right() <= phys.w && pr.bottom() <= phys.h, "{rot:?} {r:?} -> {pr:?}");
                assert_eq!(pr.area(), r.area(), "{rot:?} {r:?} -> {pr:?}");
                for y in r.y..r.bottom() {
                    for x in r.x..r.right() {
                        let pp = rot.fwd(phys, Point::new(x, y));
                        assert!(pr.contains(pp), "{rot:?} {r:?} point ({x},{y}) -> {pp:?} not in {pr:?}");
                    }
                }
                for py in pr.y..pr.bottom() {
                    for px in pr.x..pr.right() {
                        let lp = rot.inv(phys, Point::new(px, py));
                        assert!(r.contains(lp), "{rot:?} {pr:?} phys ({px},{py}) -> {lp:?} not in {r:?}");
                    }
                }
            }
            assert_eq!(rot.rect(phys, Rect::EMPTY), Rect::EMPTY);
        }
    }
    assert_eq!(Rotation::from_degrees(45), None);
}

#[test]
fn pixel_exact_rotated_scenes_and_non_tile_multiples() {
    // Include non-tile-multiple sizes (e.g. 101x67, 130x99) and landscape/portrait sizes.
    for phys in [
        Size::new(101, 67),
        Size::new(130, 99),
        Size::new(320, 240),
        Size::new(640, 480),
    ] {
        for rot in Rotation::ALL {
            let mut r = Raw::with(Config {
                screen: phys,
                rotation: rot,
                reduce_motion: true,
                form_factor: FormFactor::Desktop,
                ..Config::default()
            });
            let log = r.eng.screen_size();
            r.fb = Surface::new(log.w, log.h);
            let c = r.client();
            r.window(c, 1, 50, 40);
            r.wait(100);
            // Move pointer so software cursor is drawn inside the scene at non-zero rotations.
            r.eng.pointer_motion(r.now, log.w / 3, log.h / 2);
            r.eng.damage_all();
            r.now += 20;

            let mut target = Surface::new(phys.w, phys.h);
            let damaged = r.eng.render_surface(r.now, &mut target);
            assert_eq!(damaged.bounds(), Rect::new(0, 0, phys.w, phys.h));

            // Render logical reference and rotate pixel-by-pixel to verify exactness.
            let mut logical_ref = Surface::new(log.w, log.h);
            r.eng.render_full(&mut logical_ref.canvas());
            let expected = rotate_surface_ref(&logical_ref, phys, rot);
            assert_eq!(target.pixels(), expected.pixels(), "render_surface mismatch for {phys:?} {rot:?}");

            // render_full_surface must produce the exact same pixels.
            let mut full_target = Surface::new(phys.w, phys.h);
            r.eng.render_full_surface(&mut full_target);
            assert_eq!(full_target.pixels(), expected.pixels(), "render_full_surface mismatch for {phys:?} {rot:?}");
        }
    }
}

#[test]
fn partial_damage_only_touches_rotated_rect_and_clips_defensively() {
    for rot in Rotation::ALL {
        let phys = Size::new(257, 193);
        let mut r = Raw::with(Config {
            screen: phys,
            rotation: rot,
            reduce_motion: true,
            form_factor: FormFactor::Desktop,
            ..Config::default()
        });
        let log = r.eng.screen_size();
        r.fb = Surface::new(log.w, log.h);
        let c = r.client();
        r.create(c, 1, 100, 80);
        let handle = r.show(c, 1, 100, 80, 0xFF11_2233);
        r.wait(100);

        let mut fb = Surface::new(phys.w, phys.h);
        r.eng.damage_all();
        r.now += 20;
        let _ = r.eng.render_surface(r.now, &mut fb);

        // Paint a sentinel colour everywhere in fb, then commit a small 13x9 damage rect.
        let sentinel = 0xDEAD_BEEF;
        fb.pixels_mut().fill(sentinel);
        let info = r.info(c, 1);
        let local_dmg = vibe_proto::Rect::new(11, 7, 13, 9);
        let expected_logical = Rect::new(info.content.x + 11, info.content.y + 7, 13, 9);
        let expected_phys = rot.rect(phys, expected_logical);

        // Update the client's buffer in that sub-rect to a distinct colour.
        let new_color = 0xFF44_AA77;
        let buf = r.mem.bufs.get_mut(&(c, handle)).unwrap();
        for y in 7..16usize {
            for x in 11..24usize {
                buf[y * 100 + x] = new_color;
            }
        }
        r.req(
            c,
            Request::Commit {
                window: 1,
                damage: vibe_proto::Damage::from_rect(local_dmg),
            },
        );
        r.now += 20;
        let phys_dmg = r.eng.render_surface(r.now, &mut fb);
        assert_eq!(phys_dmg.rects(), &[expected_phys], "{rot:?}");

        // Every pixel outside expected_phys MUST remain untouched (sentinel).
        for py in 0..phys.h {
            for px in 0..phys.w {
                let val = fb.pixel(px, py).unwrap();
                if expected_phys.contains(Point::new(px, py)) {
                    assert_eq!(val, new_color, "{rot:?} inside damage ({px},{py})");
                } else {
                    assert_eq!(val, sentinel, "{rot:?} outside damage ({px},{py})");
                }
            }
        }

        // Defensive clipping when target surface is smaller than phys_screen.
        let mut small = Surface::new(80, 70);
        r.eng.damage_all();
        r.now += 20;
        let clipped = r.eng.render_surface(r.now, &mut small);
        for rect in clipped.iter() {
            assert!(small.bounds().contains_rect(rect), "{rot:?} {rect:?}");
        }
    }
}

#[test]
fn live_rotation_relayout_cursor_and_scale_clamping() {
    let mut r = Raw::with(Config {
        screen: Size::new(1280, 800),
        boot_screen: Some(Size::new(1280, 800)),
        reduce_motion: true,
        ..Config::default()
    });
    let sub = r.client();
    r.req(sub, Request::GetFullSettings);
    r.take(sub);

    assert_eq!(r.eng.rotation(), Rotation::R0);
    assert_eq!(r.eng.physical_screen_size(), Size::new(1280, 800));
    assert_eq!(r.eng.screen_size(), Size::new(1280, 800));
    assert!(!r.eng.software_cursor_active());

    // Open a wide normal window (1000x500) and a maximized window.
    let c = r.client();
    r.window(c, 1, 1000, 500);
    r.window(c, 2, 400, 300);
    r.eng.client_request(r.now, c, Request::SetMaximized { window: 2, on: true }, &r.mem);
    r.wait(100);
    r.take(c);

    // Move pointer near right edge of landscape screen (1250, 100).
    r.eng.pointer_motion(r.now, 1250, 100);

    // Rotate 0 -> 90: logical becomes 800x1280 (portrait), software cursor turns on.
    assert!(r.eng.change_setting(Setting::Rotation(90)));
    r.drain();
    assert_eq!(r.eng.rotation(), Rotation::R90);
    assert_eq!(r.eng.physical_screen_size(), Size::new(1280, 800));
    assert_eq!(r.eng.screen_size(), Size::new(800, 1280));
    assert!(r.eng.software_cursor_active());
    assert!(r.actions.contains(&HostAction::SettingChanged { setting: Setting::Rotation(90) }));
    assert_eq!(r.eng.settings().resolution, Resolution::new(1280, 800));
    assert_eq!(r.eng.settings().rotation, 90);

    // Normal window was fitted inside the 800px-wide logical work area; maximized window refitted.
    let work90 = r.eng.work_area();
    assert!(work90.contains_rect(&r.info(c, 1).frame), "normal fitted: {:?} in {:?}", r.info(c, 1).frame, work90);
    assert_eq!(r.info(c, 2).frame, work90);
    assert!(r.last_configure(c, 1).is_some());

    // Pointer clamped to 800x1280; phys <-> logical round-trips.
    let lp = r.eng.pointer();
    assert!(lp.x >= 0 && lp.x < 800 && lp.y >= 0 && lp.y < 1280);
    assert_eq!(r.eng.phys_to_logical(r.eng.logical_to_phys(lp)), lp);

    // In 800x1280 portrait, 200% scale is allowed.
    assert!(r.eng.change_setting(Setting::Scale(200)));
    assert_eq!(r.eng.scale(), Scale::new(200).unwrap());

    // Rotate 90 -> 270: logical stays 800x1280, scale stays 200%, FullSettings updates.
    r.actions.clear();
    r.take(sub);
    assert!(r.eng.change_setting(Setting::Rotation(270)));
    r.drain();
    assert_eq!(r.eng.rotation(), Rotation::R270);
    assert_eq!(r.eng.screen_size(), Size::new(800, 1280));
    assert_eq!(r.eng.scale(), Scale::new(200).unwrap());
    assert_eq!(full_settings(&r.take(sub)).last().map(|s| s.rotation), Some(270));

    // Rotate 270 -> 180: logical becomes 1280x800, 200% is too big so scale clamps to 150%.
    r.actions.clear();
    assert!(r.eng.change_setting(Setting::Rotation(180)));
    r.drain();
    assert_eq!(r.eng.rotation(), Rotation::R180);
    assert_eq!(r.eng.screen_size(), Size::new(1280, 800));
    assert_eq!(r.eng.scale(), Scale::new(150).unwrap());
    assert!(r.eng.software_cursor_active());
    assert!(r.actions.contains(&HostAction::SettingChanged { setting: Setting::Rotation(180) }));
    assert!(r.actions.contains(&HostAction::SettingChanged { setting: Setting::Scale(150) }));

    // Rotate 180 -> 0: same logical size (1280x800), HW cursor restored, stage freed, broadcasts.
    r.take(sub);
    r.actions.clear();
    assert!(r.eng.change_setting(Setting::Rotation(0)));
    r.drain();
    assert_eq!(r.eng.rotation(), Rotation::R0);
    assert!(!r.eng.software_cursor_active());
    assert_eq!(full_settings(&r.take(sub)).last().map(|s| s.rotation), Some(0));

    // Invalid rotation angle rejected.
    r.req(sub, Request::SetSetting { setting: Setting::Rotation(45) });
    assert!(r.take(sub).contains(&Event::Error { code: ErrorCode::BadValue, window: 0 }));

    // When Config::software_cursor is true, returning to 0° keeps software_cursor_active() true.
    let mut sw = Raw::with(Config { software_cursor: true, rotation: Rotation::R90, ..Config::default() });
    assert!(sw.eng.software_cursor_active());
    sw.eng.set_rotation(Rotation::R0);
    assert!(sw.eng.software_cursor_active());
}

#[test]
fn prefs_orientation_round_trip() {
    let mut p = prefs::Prefs::new();
    prefs::store(&mut p, &Setting::Rotation(90));
    assert!(p.to_text().contains("orientation = 90\n"));

    let r = prefs::resolve(Some(p.to_text().as_bytes()), &Overrides::default());
    assert!(r.file_warnings.is_empty(), "{:?}", r.file_warnings);
    assert_eq!(r.settings.rotation, 90);

    let r_deg = prefs::resolve(Some(b"orientation = 180\xc2\xb0\n"), &Overrides::default());
    assert!(r_deg.file_warnings.is_empty(), "{:?}", r_deg.file_warnings);
    assert_eq!(r_deg.settings.rotation, 180);

    let mut w = Vec::new();
    let o = Overrides::parse(["rotate=270"].into_iter(), &mut w);
    assert!(w.is_empty(), "{w:?}");
    assert_eq!(o.rotation, Some(270));
    assert_eq!(prefs::resolve(Some(p.to_text().as_bytes()), &o).settings.rotation, 270);

    let o2 = Overrides::parse(["rot=90"].into_iter(), &mut w);
    assert!(w.is_empty(), "{w:?}");
    assert_eq!(o2.rotation, Some(90));

    let bad = prefs::resolve(Some(b"orientation = 45\n"), &Overrides::default());
    assert_eq!(bad.file_warnings.len(), 1);
    assert_eq!(bad.settings.rotation, 0);
}
