use super::*;
use alloc::string::ToString;
use alloc::vec;

fn requests() -> Vec<Request> {
    let mut damage = Damage::new();
    damage.push(Rect::new(0, 0, 10, 10));
    damage.push(Rect::new(-5, 7, 200, 20));
    vec![
        Request::Hello { version: VERSION, app_name: "Files".to_string(), icon: 0 },
        Request::Hello { version: 99, app_name: String::new(), icon: NO_ICON },
        Request::CreateWindow {
            window: 1,
            kind: WindowKind::Dialog,
            parent: 7,
            flags: WindowFlags::RESIZABLE.with(WindowFlags::CENTERED),
            title: "Ünïcödé ✓".to_string(),
            width: 640,
            height: 480,
            min_width: 200,
            min_height: 100,
            max_width: 0,
            max_height: 0,
        },
        Request::DestroyWindow { window: u32::MAX },
        Request::AttachBuffer { window: 1, buffer: 0xABCD, width: 640, height: 480, stride: 656 },
        Request::Commit { window: 1, damage },
        Request::Commit { window: 1, damage: Damage::new() },
        Request::SetTitle { window: 1, title: "x".repeat(MAX_TITLE) },
        Request::SetSizeLimits { window: 1, min_width: 1, min_height: 2, max_width: 3, max_height: 4 },
        Request::SetCursor { window: 1, shape: CursorShape::Move },
        Request::Minimize { window: 3 },
        Request::SetMaximized { window: 3, on: true },
        Request::SetFullscreen { window: 3, on: false },
        Request::StartMove { window: 3 },
        Request::StartResize { window: 3, edges: Edges(Edges::LEFT | Edges::BOTTOM) },
        Request::SetClipboard { text: "é".repeat(MAX_CLIPBOARD / 2) },
        Request::GetClipboard,
        Request::GetSettings,
        Request::SetSetting { setting: Setting::Dark(true) },
        Request::SetSetting { setting: Setting::Layout("fr".to_string()) },
        Request::SetSetting { setting: Setting::Layout("x".repeat(MAX_LAYOUT_NAME)) },
        Request::SetSetting { setting: Setting::TzMinutes(-345) },
        Request::SetSetting { setting: Setting::TzMinutes(i32::MIN) },
        Request::SetSetting { setting: Setting::ReduceMotion(false) },
        Request::SetSetting { setting: Setting::Clock24h(true) },
        Request::SetSetting { setting: Setting::Scale(150) },
        Request::SetSetting { setting: Setting::Scale(u16::MAX) },
        Request::SetSetting { setting: Setting::Resolution { w: 1920, h: 1200 } },
        Request::SetSetting { setting: Setting::Rotation(90) },
        Request::SetSetting { setting: Setting::Rotation(u16::MAX) },
        Request::GetFullSettings,
        Request::SetSize { window: 2, width: 1104, height: 708 },
    ]
}

fn events() -> Vec<Event> {
    vec![
        Event::Welcome { version: VERSION, screen_width: 1280, screen_height: 800, dark: true },
        Event::Configure { window: 1, width: 10, height: 20, states: WindowStates(WindowStates::FOCUSED) },
        Event::PointerEnter { window: 1, x: -3, y: 4 },
        Event::PointerLeave { window: 1 },
        Event::PointerMotion { window: 1, x: i32::MIN, y: i32::MAX },
        Event::PointerButton { window: 1, x: 1, y: 2, button: Button::Forward, pressed: true, mods: Modifiers(3) },
        Event::Scroll { window: 1, x: 1, y: 2, dx: -48, dy: 96 },
        Event::Key { window: 2, key: Key::Char('é'), mods: Modifiers(1), state: KeyState::Repeat, text: Some('É') },
        Event::Key { window: 2, key: Key::F(12), mods: Modifiers::NONE, state: KeyState::Pressed, text: None },
        Event::Key { window: 2, key: Key::Unknown(300), mods: Modifiers::NONE, state: KeyState::Released, text: None },
        Event::Key { window: 2, key: Key::Mute, mods: Modifiers::NONE, state: KeyState::Pressed, text: None },
        Event::FocusIn { window: 5 },
        Event::FocusOut { window: 5 },
        Event::CloseRequested { window: 5 },
        Event::FrameDone { window: 5, time_ms: u64::MAX - 3 },
        Event::Clipboard { text: "hello".to_string() },
        Event::ThemeChanged { dark: false },
        Event::Error { code: ErrorCode::NoBuffer, window: 9 },
        Event::Settings { settings: Settings::default() },
        Event::Settings {
            settings: Settings { dark: true, layout: "fr".to_string(), tz_minutes: 330, reduce_motion: true, clock_24h: false, ..Settings::default() },
        },
        Event::FullSettings { settings: Settings::default() },
        Event::FullSettings {
            settings: Settings {
                dark: true,
                layout: "fr".to_string(),
                tz_minutes: -330,
                reduce_motion: true,
                clock_24h: false,
                scale: 175,
                resolution: Resolution::new(2560, 1600),
                boot_resolution: Resolution::new(1280, 800),
                fixed_resolution: true,
                rotation: 270,
            },
        },
    ]
}

#[test]
fn requests_round_trip() {
    let (mut b, mut h) = (Vec::new(), Vec::new());
    for m in requests() {
        m.encode(&mut b, &mut h).unwrap();
        assert!(b.len() <= MAX_BYTES && h.len() <= MAX_HANDLES, "{m:?}");
        assert_eq!(Request::decode(&b, &h), Ok(m.clone()));
        // Every strict prefix is truncated, never a panic or a different message.
        for n in 0..b.len() {
            assert!(Request::decode(&b[..n], &h).is_err(), "{m:?} prefix {n}");
        }
        // A trailing byte is rejected.
        b.push(0);
        assert_eq!(Request::decode(&b, &h), Err(DecodeError::TrailingBytes));
    }
}

#[test]
fn events_round_trip() {
    let (mut b, mut h) = (Vec::new(), Vec::new());
    for m in events() {
        m.encode(&mut b, &mut h).unwrap();
        assert!(b.len() <= MAX_BYTES && h.is_empty());
        assert_eq!(Event::decode(&b, &h), Ok(m.clone()));
        for n in 0..b.len() {
            assert!(Event::decode(&b[..n], &h).is_err());
        }
    }
}

#[test]
fn handles_are_checked() {
    let (mut b, mut h) = (Vec::new(), Vec::new());
    Request::AttachBuffer { window: 1, buffer: 5, width: 1, height: 1, stride: 1 }.encode(&mut b, &mut h).unwrap();
    assert_eq!(h, [5]);
    assert_eq!(Request::decode(&b, &[]), Err(DecodeError::HandleCount));
    assert_eq!(Request::decode(&b, &[1, 2]), Err(DecodeError::HandleCount));
    Request::GetClipboard.encode(&mut b, &mut h).unwrap();
    assert_eq!(Request::decode(&b, &[1]), Err(DecodeError::HandleCount));
    assert_eq!(Request::decode(&b, &[1; 9]), Err(DecodeError::TooLarge));
    assert_eq!(Event::decode(&[9, 0, 0, 0, 0], &[1]), Err(DecodeError::HandleCount));
}

#[test]
fn limits_and_bad_values() {
    let (mut b, mut h) = (Vec::new(), Vec::new());
    let long = Request::SetTitle { window: 1, title: "x".repeat(MAX_TITLE + 1) };
    assert_eq!(long.encode(&mut b, &mut h), Err(EncodeError::TooLong));
    assert_eq!(Request::decode(&[], &[]), Err(DecodeError::Empty));
    assert_eq!(Request::decode(&[200], &[]), Err(DecodeError::UnknownOpcode(200)));
    assert_eq!(Request::decode(&vec![15; MAX_BYTES + 1], &[]), Err(DecodeError::TooLarge));
    // bool 2
    assert_eq!(Request::decode(&[10, 1, 0, 0, 0, 2], &[]), Err(DecodeError::BadValue));
    // bad utf-8 title
    assert_eq!(Request::decode(&[6, 1, 0, 0, 0, 2, 0, 0xC3, 0x28], &[]), Err(DecodeError::BadUtf8));
    // over-long title length
    let mut m = vec![6, 1, 0, 0, 0];
    m.extend_from_slice(&((MAX_TITLE + 1) as u16).to_le_bytes());
    m.extend(core::iter::repeat_n(b'a', MAX_TITLE + 1));
    assert_eq!(Request::decode(&m, &[]), Err(DecodeError::TooLong));
    // damage count above the limit
    assert_eq!(Request::decode(&[5, 1, 0, 0, 0, 33], &[]), Err(DecodeError::TooLong));
    // surrogate char in a key event
    let mut e = vec![8, 1, 0, 0, 0, 0];
    e.extend_from_slice(&0xD800u32.to_le_bytes());
    e.extend_from_slice(&[0, 1, 0, 0, 0, 0]);
    assert_eq!(Event::decode(&e, &[]), Err(DecodeError::BadValue));
    // Edges outside the four bits.
    assert_eq!(Request::decode(&[13, 1, 0, 0, 0, 0x10], &[]), Err(DecodeError::BadValue));
}

#[test]
fn damage_overflow_still_covers() {
    let mut d = Damage::new();
    for i in 0..100 {
        d.push(Rect::new(i * 10, i * 3, 5, 5));
    }
    assert_eq!(d.rects().len(), MAX_DAMAGE_RECTS);
    let last = d.rects()[MAX_DAMAGE_RECTS - 1];
    assert!(last.x <= 310 && last.x + last.w >= 995 && last.y + last.h >= 302);
    d.push(Rect::new(0, 0, 0, 5));
    assert_eq!(d.rects().len(), MAX_DAMAGE_RECTS);
}

/// Random bytes, random mutations of valid messages: decoding never panics, and whatever
/// decodes re-encodes to a message that decodes to the same value.
#[test]
fn fuzz_decoders() {
    let mut seed = 0x9E37_79B9u32;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let mut valid: Vec<(Vec<u8>, Vec<u32>, bool)> = Vec::new();
    for m in requests() {
        let (mut b, mut h) = (Vec::new(), Vec::new());
        m.encode(&mut b, &mut h).unwrap();
        valid.push((b, h, true));
    }
    for m in events() {
        let (mut b, mut h) = (Vec::new(), Vec::new());
        m.encode(&mut b, &mut h).unwrap();
        valid.push((b, h, false));
    }
    let (mut b2, mut h2) = (Vec::new(), Vec::new());
    for i in 0..200_000 {
        let (mut bytes, handles) = if i % 3 == 0 {
            let n = (rnd() % 64) as usize;
            ((0..n).map(|_| rnd() as u8).collect::<Vec<u8>>(), vec![rnd(); (rnd() % 3) as usize])
        } else {
            let (b, h, _) = &valid[rnd() as usize % valid.len()];
            (b.clone(), h.clone())
        };
        if !bytes.is_empty() && i % 3 != 0 {
            for _ in 0..1 + rnd() % 4 {
                let k = rnd() as usize % bytes.len();
                bytes[k] = match rnd() % 4 {
                    0 => rnd() as u8,
                    1 => bytes[k] ^ (1 << (rnd() % 8)),
                    2 => 0xFF,
                    _ => 0,
                };
            }
            if rnd() % 5 == 0 {
                let cut = rnd() as usize % bytes.len();
                bytes.truncate(cut);
            }
        }
        if let Ok(m) = Request::decode(&bytes, &handles) {
            m.encode(&mut b2, &mut h2).unwrap();
            assert_eq!(Request::decode(&b2, &h2), Ok(m));
        }
        if let Ok(m) = Event::decode(&bytes, &handles) {
            m.encode(&mut b2, &mut h2).unwrap();
            assert_eq!(Event::decode(&b2, &h2), Ok(m));
        }
    }
}

#[test]
fn largest_messages_fit() {
    let (mut b, mut h) = (Vec::new(), Vec::new());
    let mut damage = Damage::new();
    for i in 0..MAX_DAMAGE_RECTS as i32 {
        damage.push(Rect::new(i, i, 1, 1));
    }
    Request::Commit { window: 1, damage }.encode(&mut b, &mut h).unwrap();
    assert!(b.len() <= MAX_BYTES);
    Request::SetClipboard { text: "x".repeat(MAX_CLIPBOARD) }.encode(&mut b, &mut h).unwrap();
    assert!(b.len() <= MAX_BYTES);
    Event::Clipboard { text: "x".repeat(MAX_CLIPBOARD) }.encode(&mut b, &mut h).unwrap();
    assert!(b.len() <= MAX_BYTES);
    Request::CreateWindow {
        window: 1,
        kind: WindowKind::Normal,
        parent: 0,
        flags: WindowFlags::NONE,
        title: "x".repeat(MAX_TITLE),
        width: 1,
        height: 1,
        min_width: 1,
        min_height: 1,
        max_width: 1,
        max_height: 1,
    }
    .encode(&mut b, &mut h)
    .unwrap();
    assert!(b.len() <= MAX_BYTES);
}

#[test]
fn settings_messages() {
    let (mut b, mut h) = (Vec::new(), Vec::new());
    // Wire layout of SetSetting(TzMinutes(60)): opcode, tag, i32.
    Request::SetSetting { setting: Setting::TzMinutes(60) }.encode(&mut b, &mut h).unwrap();
    assert_eq!(b, [17, 2, 60, 0, 0, 0]);
    Request::GetSettings.encode(&mut b, &mut h).unwrap();
    assert_eq!(b, [16]);
    // Unknown setting tag, bad bool, over-long layout name.
    assert_eq!(Request::decode(&[17, 8, 0], &[]), Err(DecodeError::BadValue));
    assert_eq!(Request::decode(&[17, 0, 2], &[]), Err(DecodeError::BadValue));
    let long = Request::SetSetting { setting: Setting::Layout("x".repeat(MAX_LAYOUT_NAME + 1)) };
    assert_eq!(long.encode(&mut b, &mut h), Err(EncodeError::TooLong));
    let mut m = vec![17, 1];
    m.extend_from_slice(&((MAX_LAYOUT_NAME + 1) as u16).to_le_bytes());
    m.extend(core::iter::repeat_n(b'a', MAX_LAYOUT_NAME + 1));
    assert_eq!(Request::decode(&m, &[]), Err(DecodeError::TooLong));
    // No handles on settings messages.
    assert_eq!(Request::decode(&[16], &[3]), Err(DecodeError::HandleCount));
    // Settings::apply mirrors every Setting.
    let mut s = Settings::default();
    for c in [
        Setting::Dark(true),
        Setting::Layout("fr".to_string()),
        Setting::TzMinutes(-300),
        Setting::ReduceMotion(true),
        Setting::Clock24h(false),
        Setting::Scale(125),
        Setting::Resolution { w: 1440, h: 900 },
        Setting::Rotation(180),
    ] {
        s.apply(&c);
    }
    assert_eq!(
        s,
        Settings {
            dark: true,
            layout: "fr".to_string(),
            tz_minutes: -300,
            reduce_motion: true,
            clock_24h: false,
            scale: 125,
            resolution: Resolution::new(1440, 900),
            boot_resolution: Resolution::default(),
            fixed_resolution: false,
            rotation: 180,
        }
    );
    // Settings events are not about a window.
    assert_eq!(Event::Settings { settings: s }.window(), None);
}

#[test]
fn display_settings() {
    let (mut b, mut h) = (Vec::new(), Vec::new());
    // Wire layouts: SetSetting(Scale(150)) and Resolution, GetFullSettings.
    Request::SetSetting { setting: Setting::Scale(150) }.encode(&mut b, &mut h).unwrap();
    assert_eq!(b, [17, 5, 150, 0]);
    Request::SetSetting { setting: Setting::Resolution { w: 1920, h: 1200 } }.encode(&mut b, &mut h).unwrap();
    assert_eq!(b, [17, 6, 0x80, 0x07, 0xB0, 0x04]);
    Request::SetSetting { setting: Setting::Rotation(90) }.encode(&mut b, &mut h).unwrap();
    assert_eq!(b, [17, 7, 90, 0]);
    Request::GetFullSettings.encode(&mut b, &mut h).unwrap();
    assert_eq!(b, [18]);
    // The version-1 event keeps its exact encoding and drops the new fields.
    let s = Settings { scale: 200, resolution: Resolution::new(2560, 1600), rotation: 90, ..Settings::default() };
    assert_eq!(s.resolution.rotated(0), Resolution::new(2560, 1600));
    assert_eq!(s.resolution.rotated(90), Resolution::new(1600, 2560));
    assert_eq!(s.resolution.rotated(180), Resolution::new(2560, 1600));
    assert_eq!(s.resolution.rotated(270), Resolution::new(1600, 2560));
    Event::Settings { settings: s.clone() }.encode(&mut b, &mut h).unwrap();
    assert_eq!(b.len(), 1 + 1 + 2 + 2 + 4 + 1 + 1);
    assert_eq!(Event::decode(&b, &[]), Ok(Event::Settings { settings: Settings::default() }));
    Event::FullSettings { settings: s.clone() }.encode(&mut b, &mut h).unwrap();
    assert_eq!(Event::decode(&b, &[]), Ok(Event::FullSettings { settings: s.clone() }));
    // Truncated FullSettings.
    assert!(Event::decode(&b[..b.len() - 1], &[]).is_err());
    // A fixed-mode display offers only its current resolution.
    let f = Settings { fixed_resolution: true, ..s.clone() };
    assert_eq!(f.resolution_choices(), [Resolution::new(2560, 1600)]);
    assert!(s.resolution_choices().len() > 1);
}

#[test]
fn scale_and_resolution_rules() {
    let r = Resolution::new;
    // Logical screen at least 800 x 480.
    assert!(scale_allowed(r(1280, 800), 150));
    assert!(!scale_allowed(r(1280, 800), 175));
    assert!(!scale_allowed(r(1280, 800), 200));
    assert!(scale_allowed(r(1280, 720), 150));
    assert!(scale_allowed(r(1024, 768), 125));
    assert!(!scale_allowed(r(1024, 768), 150));
    assert!(scale_allowed(r(1920, 1200), 200));
    assert!(scale_allowed(r(2560, 1600), 200));
    assert!(scale_allowed(r(640, 480), 100), "100 % is always allowed");
    assert!(!scale_allowed(r(2560, 1600), 110), "not a step");
    assert_eq!(clamp_scale(r(1280, 800), 200), 150);
    assert_eq!(clamp_scale(r(1024, 768), 200), 125);
    assert_eq!(clamp_scale(r(2560, 1600), 175), 175);
    assert_eq!(clamp_scale(r(800, 600), 150), 100);
    // Choices: the fixed list plus the current and boot modes, sorted, no duplicates.
    let c = resolution_choices(r(1280, 800), r(1280, 800));
    assert_eq!(c, MODES.to_vec());
    let c = resolution_choices(r(1600, 1000), r(1366, 768));
    assert_eq!(c.len(), MODES.len() + 2);
    assert!(c.windows(2).all(|w| (w[0].pixels(), w[0].width) < (w[1].pixels(), w[1].width)));
    assert!(c.contains(&r(1600, 1000)) && c.contains(&r(1366, 768)));
    assert!(resolution_allowed(r(1920, 1200), r(1280, 800), r(1280, 800)));
    assert!(resolution_allowed(r(1366, 768), r(1280, 800), r(1366, 768)));
    assert!(!resolution_allowed(r(1366, 768), r(1280, 800), r(1280, 800)));
    assert!(!resolution_allowed(r(0, 0), r(0, 0), r(0, 0)));
    assert!(!resolution_allowed(r(8000, 8000), r(8000, 8000), r(1, 1)));
    // Parsing.
    assert_eq!(Resolution::parse("1920x1200"), Some(r(1920, 1200)));
    assert_eq!(Resolution::parse(" 2560X1600 "), Some(r(2560, 1600)));
    assert_eq!(Resolution::parse("1280×800"), Some(r(1280, 800)));
    for bad in ["", "x", "1920", "1920x", "0x10", "-1x5", "99999x1", "12a4x5"] {
        assert_eq!(Resolution::parse(bad), None, "{bad}");
    }
    assert_eq!(alloc::format!("{}", r(1440, 900)), "1440x900");
}
