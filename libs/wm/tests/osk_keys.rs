//! The on-screen keyboard's key map and touch hit-testing.
//!
//! Every key of both pages is tapped by its centre and must type exactly what its label
//! says (the symbols page's '-' key is called out by name: a '~' there is the reported
//! bug). The hit boxes themselves must not overlap, must keep only the designed gap
//! between neighbours, and must resolve every tap near a key to *some* key — a finger
//! that lands between two keys still types the nearer one instead of dropping the tap,
//! which is how letters went missing while typing. Audited on the phone's portrait screen
//! and, with the form factor forced, its landscape one, at scale 200.

#[path = "common/raw.rs"]
mod raw;

use raw::Raw;
use vibe_proto::{Event, Key, KeyState};
use vibe_wm::{ClientId, Config, FormFactor, Point, Rect, Size};

/// UI scale percent of the screens under test (the phone runs at 200 %).
const SCALE: u16 = 200;

/// What tapping a key must do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Want {
    /// Types the character (`Key::Char(c)`, text `Some(c)`).
    Ch(char),
    /// Sends the special key (Enter types `\r`, Tab `\t`, the rest nothing).
    Sp(Key),
    /// Toggles Shift / Ctrl / the symbols page; types nothing.
    State,
}

/// The key map as it must behave, per page: four rows of keys in order.
fn keymap(symbols: bool) -> Vec<Vec<Want>> {
    let ch = |s: &str| s.chars().map(Want::Ch).collect::<Vec<_>>();
    if !symbols {
        vec![
            ch("qwertyuiop"),
            ch("asdfghjkl"),
            [
                vec![Want::State],
                ch("zxcvbnm"),
                vec![Want::Sp(Key::Backspace)],
            ]
            .concat(),
            [
                vec![Want::State, Want::State],
                ch(" ."),
                vec![Want::Sp(Key::Enter)],
            ]
            .concat(),
        ]
    } else {
        vec![
            ch("1234567890"),
            ch("-/:|()$&~\""),
            [
                vec![Want::Sp(Key::Escape), Want::Sp(Key::Tab)],
                ch("_=+?'*"),
                vec![Want::Sp(Key::Backspace)],
            ]
            .concat(),
            [
                vec![Want::State],
                [Key::Left, Key::Down, Key::Up, Key::Right]
                    .iter()
                    .copied()
                    .map(Want::Sp)
                    .collect::<Vec<Want>>(),
                vec![Want::Sp(Key::Enter)],
            ]
            .concat(),
        ]
    }
}

/// The text a tap on a key must deliver alongside it.
fn text_of(want: Want) -> Option<char> {
    match want {
        Want::Ch(c) => Some(c),
        Want::Sp(Key::Enter) => Some('\r'),
        Want::Sp(Key::Tab) => Some('\t'),
        _ => None,
    }
}

fn phone(w: i32, h: i32, ff: FormFactor) -> Raw {
    Raw::with(Config {
        screen: Size::new(w, h),
        scale: SCALE,
        form_factor: ff,
        reduce_motion: true,
        software_cursor: false,
        ..Config::default()
    })
}

/// A focused window and the open keyboard: what typing has to reach.
fn with_osk(w: i32, h: i32, ff: FormFactor) -> (Raw, ClientId) {
    let mut r = phone(w, h, ff);
    let c = r.client();
    r.window(c, 1, 400, 300);
    r.eng.set_osk_open(true);
    r.drain();
    assert!(r.eng.osk_open(), "the keyboard did not open on {w}x{h}");
    // 200 % is what the phone runs at, but the engine lowers it where it leaves no usable
    // logical screen (750 px of landscape height gives 150 %): the audit follows the scale
    // the shell actually chose.
    let want_scale =
        vibe_proto::clamp_scale(vibe_proto::Resolution::new(w as u16, h as u16), SCALE);
    assert_eq!(
        r.eng.scale().percent(),
        want_scale,
        "unexpected scale on {w}x{h}"
    );
    r.take(c);
    (r, c)
}

fn centre(k: Rect) -> Point {
    Point::new(k.x + k.w / 2, k.y + k.h / 2)
}

/// Violations collected so one run reports everything it found, not just the first.
type Issues = Vec<String>;

fn check(issues: &mut Issues, ok: bool, what: String) {
    if !ok {
        issues.push(what);
    }
}

/// Geometry of the page on screen: non-empty keys, every centre hits its own key,
/// neighbours in a row are exactly the designed gap apart, and rows keep the same
/// distance — no overlaps, no accidental holes.
fn audit_geometry(r: &Raw, symbols: bool, issues: &mut Issues) {
    let page = if symbols { "symbols" } else { "letters" };
    let gap = r.eng.scale().px(4);
    let mut row_start: Option<Rect> = None;
    for row in 0..4 {
        let n = r.eng.osk_row_len(row).expect("keyboard row");
        let mut prev: Option<Rect> = None;
        for col in 0..n {
            let k = r
                .eng
                .osk_key_rect(row, col)
                .unwrap_or_else(|| panic!("{page} key {row},{col}: no key rect"));
            check(
                issues,
                !k.is_empty(),
                format!("{page} key {row},{col}: empty hit box"),
            );
            let at = centre(k);
            check(
                issues,
                r.eng.osk_hit(at) == Some((row, col)),
                format!(
                    "{page} key {row},{col}: its centre hits {:?}",
                    r.eng.osk_hit(at)
                ),
            );
            if let Some(p) = prev {
                check(
                    issues,
                    k.x - p.right() == gap,
                    format!(
                        "{page} row {row}: keys {}|{col} are {} px apart, want {gap}",
                        col - 1,
                        k.x - p.right()
                    ),
                );
            }
            if col == 0 {
                if let Some(b) = row_start {
                    check(
                        issues,
                        k.y - b.bottom() == gap,
                        format!(
                            "{page} rows {}|{row} are {} px apart, want {gap}",
                            row - 1,
                            k.y - b.bottom()
                        ),
                    );
                }
                row_start = Some(k);
            }
            prev = Some(k);
        }
    }
}

/// Every point within a finger's width of a key must resolve to some key: the gaps
/// between keys are part of a touch target, not dead space that drops the tap.
fn audit_no_dead_zones(r: &Raw, issues: &mut Issues) {
    let gap = r.eng.scale().px(4);
    let mut missed = 0usize;
    for row in 0..4 {
        for col in 0..r.eng.osk_row_len(row).expect("keyboard row") {
            let k = r
                .eng
                .osk_key_rect(row, col)
                .unwrap_or_else(|| panic!("dead zones: key {row},{col}: no key rect"))
                .outset(gap - 1);
            let mut xs: Vec<i32> = (k.x..k.right()).step_by(3).collect();
            let mut ys: Vec<i32> = (k.y..k.bottom()).step_by(3).collect();
            xs.push(k.right() - 1);
            ys.push(k.bottom() - 1);
            for y in ys {
                for x in &xs {
                    if r.eng.osk_hit(Point::new(*x, y)).is_none() {
                        missed += 1;
                    }
                }
            }
        }
    }
    check(
        issues,
        missed == 0,
        format!("{missed} taps in and between the keys resolved to no key at all"),
    );
}

/// Taps every non-state key of the current page by its centre: it must type exactly what
/// the map says, as one press and one release and nothing else.
fn audit_typing(r: &mut Raw, c: ClientId, symbols: bool, issues: &mut Issues) {
    let page = if symbols { "symbols" } else { "letters" };
    for (row, want_row) in keymap(symbols).into_iter().enumerate() {
        for (col, want) in want_row.into_iter().enumerate() {
            // State keys are tapped by `audit_state_keys` alone: tapping the page toggle
            // here would flip the page under the audit, and a Shift or Ctrl tap arms a
            // one-shot that changes what every later key types.
            if want == Want::State {
                continue;
            }
            let at = centre(r.eng.osk_key_rect(row, col).unwrap_or_else(|| {
                let rows: Vec<usize> = (0..4).filter_map(|k| r.eng.osk_row_len(k)).collect();
                panic!(
                    "{page} typing: key {row},{col}: no rect (engine rows {rows:?}, want rows {:?})",
                    keymap(symbols).iter().map(|w| w.len()).collect::<Vec<_>>()
                )
            }));
            r.click(at.x, at.y);
            let keys: Vec<Event> = r
                .take(c)
                .into_iter()
                .filter(|e| matches!(e, Event::Key { .. }))
                .collect();
            let want_key = match want {
                Want::Ch(ch) => Key::Char(ch),
                Want::Sp(k) => k,
                Want::State => unreachable!("skipped above"),
            };
            let want_text = text_of(want);
            let ok = keys.len() == 2
                && matches!(&keys[0], Event::Key { key: k, state: KeyState::Pressed, text: t, .. } if *k == want_key && *t == want_text)
                && matches!(
                    &keys[1],
                    Event::Key {
                        state: KeyState::Released,
                        text: None,
                        ..
                    }
                );
            check(
                issues,
                ok,
                format!(
                    "{page} key {row},{col}: wanted {want_key:?} text {want_text:?}, got {keys:?}"
                ),
            );
        }
    }
}

/// The one-shot keys toggle silently (and are tapped twice to leave no state behind); the
/// page toggle at (3, 0), present on both pages, flips it.
fn audit_state_keys(r: &mut Raw, c: ClientId, symbols: bool, issues: &mut Issues) {
    if !symbols {
        for (row, col, name) in [(2, 0, "Shift"), (3, 1, "Ctrl")] {
            for _ in 0..2 {
                let at = centre(r.eng.osk_key_rect(row, col).expect("key rect"));
                r.click(at.x, at.y);
                let evs = r.take(c);
                check(
                    issues,
                    !evs.iter().any(|e| matches!(e, Event::Key { .. })),
                    format!("{name} tap typed {evs:?}"),
                );
            }
        }
    }
    let at = centre(r.eng.osk_key_rect(3, 0).expect("the page toggle"));
    r.click(at.x, at.y);
    let evs = r.take(c);
    check(
        issues,
        !evs.iter().any(|e| matches!(e, Event::Key { .. })),
        format!("the page toggle typed {evs:?}"),
    );
    r.drain();
    let want = if symbols { 5 } else { 6 };
    assert_eq!(
        r.eng.osk_row_len(3),
        Some(want),
        "page toggle (symbols={symbols}) did not flip the page: pressed={:?}, osk rect {:?}, tap {at:?}",
        r.eng.osk_hit(at),
        r.eng.osk_key_rect(3, 0)
    );
}

/// The reported repro: typing `dmesg` by key centres must keep every letter.
fn audit_dmesg(r: &mut Raw, c: ClientId, issues: &mut Issues) {
    let mut typed = String::new();
    for &(_ch, row, col) in [
        ('d', 1, 2),
        ('m', 2, 7),
        ('e', 0, 2),
        ('s', 1, 1),
        ('g', 1, 4),
    ]
    .iter()
    {
        let at = centre(r.eng.osk_key_rect(row, col).expect("key rect"));
        r.click(at.x, at.y);
        for e in r.take(c) {
            if let Event::Key {
                state: KeyState::Pressed,
                text: Some(t),
                ..
            } = e
            {
                typed.push(t);
            }
        }
    }
    check(
        issues,
        typed == "dmesg",
        format!("typing dmesg produced {typed:?}"),
    );
}

/// Both pages, both orientations of the phone screen: centres type their own keys, hit
/// boxes leave no dead zones, and `dmesg` types whole.
#[test]
fn osk_pages_type_and_hit_by_centres() {
    for (w, h, ff, name) in [
        (750, 1334, FormFactor::Auto, "portrait"),
        (1334, 750, FormFactor::Phone, "landscape"),
    ] {
        let mut issues = Issues::new();
        let (mut r, c) = with_osk(w, h, ff);
        for symbols in [false, true] {
            audit_geometry(&r, symbols, &mut issues);
            audit_no_dead_zones(&r, &mut issues);
            audit_typing(&mut r, c, symbols, &mut issues);
            audit_state_keys(&mut r, c, symbols, &mut issues);
        }
        audit_dmesg(&mut r, c, &mut issues);
        assert!(
            issues.is_empty(),
            "{name} {w}x{h} at scale {SCALE}: {} problem(s):\n  - {}",
            issues.len(),
            issues.join("\n  - ")
        );
    }
}

/// The reported bug by name: on the symbols page, the '-' key (first key of the second
/// row) types '-', never '~'.
#[test]
fn osk_dash_key_types_a_dash() {
    let (mut r, c) = with_osk(750, 1334, FormFactor::Auto);
    // "123" opens the symbols page; opening it types nothing.
    let at = centre(r.eng.osk_key_rect(3, 0).expect("the page toggle"));
    r.click(at.x, at.y);
    let opened = r.take(c);
    assert!(
        !opened.iter().any(|e| matches!(e, Event::Key { .. })),
        "the page toggle typed {opened:?}"
    );
    // The '-' key's centre types exactly '-', as one press and one release.
    let at = centre(r.eng.osk_key_rect(1, 0).expect("the '-' key"));
    r.click(at.x, at.y);
    let evs = r.take(c);
    assert!(
        matches!(
            &evs[..],
            [
                Event::Key {
                    key: Key::Char('-'),
                    state: KeyState::Pressed,
                    text: Some('-'),
                    ..
                },
                Event::Key {
                    state: KeyState::Released,
                    text: None,
                    ..
                }
            ]
        ),
        "the '-' key must type exactly '-', got {evs:?}"
    );
}
