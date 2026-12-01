//! Damage correctness: after every scripted step of every example app (both themes), the
//! incrementally repainted window must be pixel-identical to a full repaint.

#[path = "../examples/apps/editor.rs"]
mod editor;
#[path = "../examples/apps/files.rs"]
mod files;
#[path = "../examples/common/harness.rs"]
mod harness;
#[path = "../examples/apps/notes.rs"]
mod notes;
#[path = "../examples/apps/settings.rs"]
mod settings;

use harness::{fonts, Harness, Mode};
use vibe_ui::{Size, Theme};

fn themes() -> [(&'static str, Theme); 2] {
    [("light", Theme::light(fonts())), ("dark", Theme::dark(fonts()))]
}

#[test]
fn settings_incremental_equals_full() {
    for (name, t) in themes() {
        let mut h = Harness::new(t, Size::new(760, 600), Mode::Check, &format!("settings-{name}"), settings::Settings::new);
        settings::script(&mut h);
        assert!(h.checks > 100, "only {} checks", h.checks);
    }
}

#[test]
fn files_incremental_equals_full() {
    for (name, t) in themes() {
        let mut h = Harness::new(t, Size::new(920, 600), Mode::Check, &format!("files-{name}"), files::Files::new);
        files::script(&mut h);
        assert!(h.checks > 100);
        assert_eq!(h.app.cwd, "/home/ada/Projects");
    }
}

#[test]
fn notes_incremental_equals_full() {
    for (name, t) in themes() {
        let mut h = Harness::new(t, Size::new(820, 560), Mode::Check, &format!("notes-{name}"), notes::Notes::new);
        notes::script(&mut h);
        assert!(h.checks > 100);
    }
}

#[test]
fn editor_incremental_equals_full() {
    for (name, t) in themes() {
        let mut h = Harness::new(t, Size::new(820, 560), Mode::Check, &format!("editor-{name}"), editor::Editor::new);
        editor::script(&mut h);
        assert!(h.checks > 150, "only {} checks", h.checks);
    }
}

/// Deterministic pseudo-random input: pointer moves, clicks (left/right/double), drags,
/// wheel, keys with modifiers, text, waits. Every step is damage-checked; nothing may panic.
fn monkey<A: vibe_ui::App>(h: &mut Harness<A>, seed: u64, steps: usize) {
    use vibe_ui::{Key, Modifiers, MouseButton, Point};
    let mut s = seed;
    let mut rnd = move |n: u64| {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (s >> 33) % n
    };
    let size = h.ui.size();
    let keys = [
        Key::Tab, Key::Enter, Key::Escape, Key::Up, Key::Down, Key::Left, Key::Right, Key::Home, Key::End,
        Key::PageUp, Key::PageDown, Key::Backspace, Key::Delete, Key::Char(' '), Key::Char('a'), Key::Char('z'),
        Key::Char('c'), Key::Char('v'), Key::Char('x'),
    ];
    let mods = [Modifiers::NONE, Modifiers::SHIFT, Modifiers::CTRL, Modifiers::CTRL_SHIFT, Modifiers::ALT];
    for _ in 0..steps {
        let p = Point::new(rnd(size.w as u64) as i32, rnd(size.h as u64) as i32);
        match rnd(10) {
            0 | 1 => h.move_to(p),
            2 => h.click(p),
            3 => h.right_click(p),
            4 => h.double_click(p),
            5 => {
                let q = Point::new(rnd(size.w as u64) as i32, rnd(size.h as u64) as i32);
                h.drag(p, q);
            }
            6 => h.scroll(p, rnd(400) as i32 - 200),
            7 => h.key_mods(keys[rnd(keys.len() as u64) as usize], mods[rnd(mods.len() as u64) as usize]),
            8 => h.type_text(["a", "Hé", " ", "wörd", "\u{1F600}"][rnd(5) as usize]),
            _ => {
                if rnd(4) == 0 {
                    h.press(p, MouseButton::Left);
                    h.wait(rnd(900));
                    h.release(p, MouseButton::Left);
                } else {
                    h.wait(rnd(700));
                }
            }
        }
    }
}

#[test]
fn monkey_settings() {
    for (k, (name, t)) in themes().into_iter().enumerate() {
        let mut h = Harness::new(t, Size::new(760, 600), Mode::Check, &format!("monkey-settings-{name}"), settings::Settings::new);
        monkey(&mut h, 11 + k as u64, 400);
    }
}

#[test]
fn monkey_files() {
    let mut h = Harness::new(Theme::light(fonts()), Size::new(920, 600), Mode::Check, "monkey-files", |ui| files::Files::with_rows(ui, 500));
    monkey(&mut h, 7, 400);
}

#[test]
fn monkey_notes() {
    let mut h = Harness::new(Theme::dark(fonts()), Size::new(820, 560), Mode::Check, "monkey-notes", notes::Notes::new);
    monkey(&mut h, 3, 400);
}

#[test]
fn monkey_editor() {
    for (k, (name, t)) in themes().into_iter().enumerate() {
        let mut h = Harness::new(t, Size::new(820, 560), Mode::Check, &format!("monkey-editor-{name}"), editor::Editor::new);
        monkey(&mut h, 21 + k as u64, 500);
    }
}

/// Long randomized run over many seeds: `cargo test -p vibe-ui --release -- --ignored`.
#[test]
#[ignore]
fn monkey_long() {
    for seed in 100..130 {
        let t = if seed % 2 == 0 { Theme::light(fonts()) } else { Theme::dark(fonts()) };
        let mut h = Harness::new(t, Size::new(760, 600), Mode::Check, &format!("long-settings-{seed}"), settings::Settings::new);
        monkey(&mut h, seed, 800);
        let mut h = Harness::new(t, Size::new(920, 600), Mode::Check, &format!("long-files-{seed}"), |ui| files::Files::with_rows(ui, 300));
        monkey(&mut h, seed, 800);
        let mut h = Harness::new(t, Size::new(820, 560), Mode::Check, &format!("long-notes-{seed}"), notes::Notes::new);
        monkey(&mut h, seed, 800);
        let mut h = Harness::new(t, Size::new(820, 560), Mode::Check, &format!("long-editor-{seed}"), editor::Editor::new);
        monkey(&mut h, seed, 800);
    }
}
