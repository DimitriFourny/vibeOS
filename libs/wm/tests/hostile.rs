//! Hostile and broken clients: bad sizes, damage outside buffers, commits without buffers,
//! unknown windows, floods, broken memory, garbage bytes, vanishing mid-interaction. The
//! engine must never panic, must keep its limits, and must keep rendering.

#[path = "common/raw.rs"]
mod raw;

use raw::Raw;
use vibe_proto::{Damage, ErrorCode, Event, Request, WindowFlags, WindowKind};
use vibe_wm::*;

fn errors(evs: &[Event]) -> Vec<ErrorCode> {
    evs.iter().filter_map(|e| if let Event::Error { code, .. } = e { Some(*code) } else { None }).collect()
}

#[test]
fn handshake_violations() {
    let mut r = Raw::new();
    let c = r.eng.client_connected().unwrap();
    r.req(c, Request::AttachBuffer { window: 1, buffer: 77, width: 1, height: 1, stride: 1 });
    assert_eq!(errors(&r.take(c)), [ErrorCode::Handshake]);
    // The handle of a refused attach is given back.
    assert!(r.actions.contains(&HostAction::ReleaseBuffer { client: c, buffer: 77 }));
    r.req(c, Request::Hello { version: vibe_proto::VERSION, app_name: "x".into(), icon: 9999 });
    r.req(c, Request::Hello { version: vibe_proto::VERSION, app_name: "x".into(), icon: 0 });
    assert_eq!(errors(&r.take(c)), [ErrorCode::Handshake]);
    let d = r.eng.client_connected().unwrap();
    r.req(d, Request::Hello { version: 999, app_name: "old".into(), icon: 0 });
    assert_eq!(errors(&r.take(d)), [ErrorCode::Version]);
    assert!(r.actions.contains(&HostAction::Disconnect { client: d }));
}

#[test]
fn bad_sizes_and_budgets() {
    let mut r = Raw::new();
    let c = r.client();
    // Absurd create sizes are clamped (the window still fits the work area).
    r.create_ex(c, 1, 0, u32::MAX, (u32::MAX, 0), (3, 3), WindowFlags(u32::MAX));
    let (w, h) = r.last_configure(c, 1).unwrap();
    assert!(w >= 1 && h >= 1 && w <= 1280 && h <= 800, "{w}x{h}");
    for (bw, bh, stride) in [(0, 10, 10), (10, 0, 10), (10, 10, 9), (9000, 10, 9000), (10, 10, 100_000), (u32::MAX, u32::MAX, u32::MAX)] {
        r.req(c, Request::AttachBuffer { window: 1, buffer: 5, width: bw, height: bh, stride });
        assert_eq!(errors(&r.take(c)), [ErrorCode::BadValue], "{bw}x{bh}/{stride}");
    }
    // Memory budget: 8 Mpx per client.
    r.create(c, 2, 100, 100);
    r.req(c, Request::AttachBuffer { window: 2, buffer: 6, width: 4000, height: 2000, stride: 4000 });
    r.mem.bufs.insert((c, 6), vec![0; 4000 * 2000]);
    r.req(c, Request::Commit { window: 2, damage: Damage::new() });
    r.req(c, Request::AttachBuffer { window: 1, buffer: 7, width: 4000, height: 2000, stride: 4000 });
    let e = errors(&r.take(c));
    assert_eq!(e, [ErrorCode::Limit]);
    assert!(r.actions.contains(&HostAction::ReleaseBuffer { client: c, buffer: 7 }));
}

#[test]
fn damage_outside_the_buffer_is_clipped() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 200, 100);
    r.wait(300);
    let mut d = Damage::new();
    for rect in [
        vibe_proto::Rect::new(i32::MIN, i32::MIN, i32::MAX, i32::MAX),
        vibe_proto::Rect::new(190, 90, 1000, 1000),
        vibe_proto::Rect::new(-5, -5, 0, -3),
        vibe_proto::Rect::new(i32::MAX, 0, i32::MAX, 5),
        vibe_proto::Rect::new(10, 10, 5, 5),
    ] {
        d.push(rect);
    }
    r.req(c, Request::Commit { window: 1, damage: d });
    assert!(errors(&r.take(c)).is_empty());
    let damage = r.frame();
    let content = r.info(c, 1).content;
    // Only the window's content was damaged.
    for rect in damage.iter() {
        assert!(content.contains_rect(rect), "{rect:?} outside {content:?}");
    }
}

#[test]
fn unknown_windows_duplicates_and_limits() {
    let mut r = Raw::new();
    let c = r.client();
    for req in [
        Request::DestroyWindow { window: 9 },
        Request::Commit { window: 9, damage: Damage::new() },
        Request::SetTitle { window: 9, title: "x".into() },
        Request::SetCursor { window: 9, shape: vibe_proto::CursorShape::Busy },
        Request::Minimize { window: 9 },
        Request::SetMaximized { window: 9, on: true },
        Request::SetFullscreen { window: 9, on: true },
        Request::SetSizeLimits { window: 9, min_width: 1, min_height: 1, max_width: 0, max_height: 0 },
    ] {
        r.req(c, req);
        assert_eq!(errors(&r.take(c)), [ErrorCode::BadWindow]);
    }
    r.req(c, Request::AttachBuffer { window: 9, buffer: 3, width: 1, height: 1, stride: 1 });
    assert_eq!(errors(&r.take(c)), [ErrorCode::BadWindow]);
    assert!(r.actions.contains(&HostAction::ReleaseBuffer { client: c, buffer: 3 }));
    r.create(c, 0, 10, 10);
    assert_eq!(errors(&r.take(c)), [ErrorCode::BadWindow], "window id 0 is reserved");
    r.create(c, 1, 10, 10);
    r.create(c, 1, 10, 10);
    assert_eq!(errors(&r.take(c)), [ErrorCode::BadWindow], "duplicate id");
    for id in 2..=MAX_WINDOWS_PER_CLIENT as u32 {
        r.create(c, id, 10, 10);
    }
    assert!(errors(&r.take(c)).is_empty());
    r.create(c, 100, 10, 10);
    assert_eq!(errors(&r.take(c)), [ErrorCode::Limit]);
    // Other clients are unaffected.
    let d = r.client();
    r.window(d, 1, 50, 50);
    assert!(errors(&r.take(d)).is_empty());
}

#[test]
fn broken_memory_is_reported_not_fatal() {
    let mut r = Raw::new();
    let c = r.client();
    r.create(c, 1, 100, 100);
    // Attached buffer smaller than declared: reads fail.
    r.mem.bufs.insert((c, 9), vec![0; 50]);
    r.req(c, Request::AttachBuffer { window: 1, buffer: 9, width: 100, height: 100, stride: 100 });
    r.req(c, Request::Commit { window: 1, damage: Damage::new() });
    assert_eq!(errors(&r.take(c)), [ErrorCode::NoBuffer]);
    r.mem.broken = true;
    r.req(c, Request::Commit { window: 1, damage: Damage::new() });
    assert_eq!(errors(&r.take(c)), [ErrorCode::NoBuffer]);
    r.frame();
}

#[test]
fn error_floods_and_undrained_queues_disconnect() {
    let mut r = Raw::new();
    let c = r.client();
    for _ in 0..=MAX_ERRORS {
        r.eng.client_message(r.now, c, &[0xEE, 1, 2], &[], &r.mem);
    }
    r.drain();
    assert!(r.actions.contains(&HostAction::Disconnect { client: c }));
    // A client whose events are never drained.
    let d = r.client();
    r.window(d, 1, 300, 200);
    r.wait(300);
    let w = r.info(d, 1);
    for k in 0..(MAX_QUEUED_EVENTS as i32 + 10) {
        // Alternate positions so motion cannot coalesce; scroll does not coalesce at all.
        r.eng.pointer_motion(r.now, w.content.x + 10 + (k % 2), w.content.y + 10);
        r.eng.pointer_scroll(r.now, 0, 1);
    }
    let mut disconnect = false;
    while let Some(a) = r.eng.next_action() {
        disconnect |= a == HostAction::Disconnect { client: d };
    }
    assert!(disconnect);
    // Coalescing: a stream of motion to an idle client stays one event.
    while r.eng.next_event().is_some() {}
    for k in 0..100 {
        r.eng.pointer_motion(r.now, w.content.x + 20 + k, w.content.y + 20);
    }
    let mut n = 0;
    while r.eng.next_event().is_some() {
        n += 1;
    }
    assert_eq!(n, 1);
}

#[test]
fn client_vanishing_mid_drag_and_mid_animation() {
    let mut r = Raw::new();
    let c = r.client();
    r.window(c, 1, 400, 300);
    r.wait(300);
    let w = r.info(c, 1);
    r.move_to(w.frame.x + 100, w.frame.y + 15);
    r.button(true);
    r.move_to(w.frame.x + 200, w.frame.y + 115);
    r.eng.client_disconnected(r.now, c);
    r.drain();
    r.move_to(500, 500);
    r.button(false);
    r.wait(50); // closing animation runs from the compositor's copy
    assert!(r.eng.wants_frame());
    r.wait(400);
    assert!(r.eng.windows().is_empty());
    assert_eq!(r.eng.client_count(), 0);
    // Messages for a vanished client are ignored.
    r.log.clear();
    r.eng.client_request(r.now, c, Request::GetClipboard, &r.mem);
    r.drain();
    assert!(r.log.iter().all(|(id, _)| *id != c));
    // Its buffers were released.
    assert!(r.actions.iter().any(|a| matches!(a, HostAction::ReleaseBuffer { client, .. } if *client == c)));
    // Vanishing while opening.
    let d = r.client();
    r.window(d, 1, 200, 200);
    r.wait(20);
    r.eng.client_disconnected(r.now, d);
    r.wait(400);
    assert!(r.eng.windows().is_empty());
}

/// Random requests with random field values, random raw bytes and random input, all
/// interleaved: nothing panics and frames keep rendering.
#[test]
fn fuzz_requests_and_input() {
    let mut seed = 0x1234_5678u32;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let mut r = Raw::with(Config { screen: Size::new(640, 480), ..Config::default() });
    let mut clients = vec![r.client(), r.client(), r.client()];
    let pick = |v: u32| [0u32, 1, 2, 3, u32::MAX, 0x8000_0000, 7][(v % 7) as usize];
    for step in 0..20_000 {
        if clients.is_empty() {
            clients.push(r.client());
        }
        let c = clients[(rnd() % clients.len() as u32) as usize];
        let win = 1 + rnd() % 4;
        let small = |v: u32| v % 700;
        let req = match rnd() % 16 {
            0 => Request::CreateWindow {
                window: win,
                kind: [WindowKind::Normal, WindowKind::Dialog, WindowKind::Utility][(rnd() % 3) as usize],
                parent: rnd() % 5,
                flags: WindowFlags(rnd()),
                title: "fz".repeat((rnd() % 10) as usize),
                width: if rnd() % 4 == 0 { pick(rnd()) } else { small(rnd()) },
                height: small(rnd()),
                min_width: small(rnd()),
                min_height: pick(rnd()),
                max_width: small(rnd()),
                max_height: small(rnd()),
            },
            1 => Request::DestroyWindow { window: win },
            2 | 3 => {
                let (w, h) = (1 + rnd() % 300, 1 + rnd() % 300);
                let handle = rnd() % 8;
                let stride = if rnd() % 5 == 0 { pick(rnd()) } else { w + rnd() % 4 };
                if rnd() % 3 != 0 {
                    r.mem.bufs.insert((c, handle), vec![rnd(); (stride.min(400) * h) as usize]);
                }
                Request::AttachBuffer { window: win, buffer: handle, width: w, height: h, stride }
            }
            4..=6 => {
                let mut d = Damage::new();
                for _ in 0..rnd() % 40 {
                    d.push(vibe_proto::Rect::new(rnd() as i32 % 400, rnd() as i32 % 400, (rnd() % 500) as i32, (rnd() % 500) as i32));
                }
                Request::Commit { window: win, damage: d }
            }
            7 => Request::SetTitle { window: win, title: "t".into() },
            8 => Request::SetSizeLimits { window: win, min_width: pick(rnd()), min_height: small(rnd()), max_width: pick(rnd()), max_height: small(rnd()) },
            9 => Request::Minimize { window: win },
            10 => Request::SetMaximized { window: win, on: rnd() % 2 == 0 },
            11 => Request::SetFullscreen { window: win, on: rnd() % 2 == 0 },
            12 => Request::StartMove { window: win },
            13 => Request::StartResize { window: win, edges: vibe_proto::Edges((rnd() % 16) as u8) },
            14 => Request::SetCursor { window: win, shape: vibe_proto::CursorShape::Move },
            _ => Request::SetClipboard { text: "c".repeat((rnd() % 50) as usize) },
        };
        r.eng.client_request(r.now, c, req, &r.mem);
        // Raw garbage too.
        let n = (rnd() % 24) as usize;
        let bytes: Vec<u8> = (0..n).map(|_| rnd() as u8).collect();
        r.eng.client_message(r.now, c, &bytes, &[rnd()], &r.mem);
        // Input.
        match rnd() % 6 {
            0 => r.eng.pointer_motion(r.now, rnd() as i32 % 800 - 80, rnd() as i32 % 600 - 60),
            1 => r.eng.pointer_button(r.now, vibe_proto::Button::Left, rnd() % 2 == 0),
            2 => r.eng.key(r.now, (rnd() % 140) as u16, rnd() % 2 == 0),
            3 => r.eng.pointer_scroll(r.now, 0, rnd() as i32 % 100),
            _ => {}
        }
        r.now += (rnd() % 20) as u64;
        r.eng.tick(r.now);
        if r.eng.frame_due(r.now) {
            r.frame();
        }
        // Drain, honouring disconnects; reconnect to keep three clients.
        r.log.clear();
        while let Some(_e) = r.eng.next_event() {}
        while let Some(a) = r.eng.next_action() {
            if let HostAction::Disconnect { client } = a {
                r.eng.client_disconnected(r.now, client);
                clients.retain(|&x| x != client);
            }
        }
        if clients.len() < 3 && step % 50 == 0 {
            clients.push(r.client());
        }
    }
    r.wait(1000);
    assert!(r.eng.windows().len() <= 3 * MAX_WINDOWS_PER_CLIENT);
}
