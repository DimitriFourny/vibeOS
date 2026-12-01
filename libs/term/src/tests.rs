//! Whole-terminal tests: sequences → screen state, resize/reflow, scrollback, selection,
//! replies, and the renderer's damage correctness (incremental frame == full repaint).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{GlyphCache, Surface};

use crate::cell::*;
use crate::*;

fn term(cols: u16, rows: u16) -> Terminal {
    Terminal::new(
        cols,
        rows,
        Config {
            cursor_blink: false,
            ..Config::default()
        },
    )
}

fn feed(t: &mut Terminal, s: &str) {
    t.feed(s.as_bytes());
}

fn screen_text(t: &Terminal) -> Vec<String> {
    (0..t.size().1).map(|r| t.line_text(r)).collect()
}

fn cell(t: &Terminal, x: usize, y: usize) -> Cell {
    t.screen.grid().row(y).cells[x]
}

// ---- cursor, wrap, editing ------------------------------------------------------------------

#[test]
fn cursor_movement_and_clamping() {
    let mut t = term(20, 10);
    feed(&mut t, "\x1b[5;7H");
    assert_eq!(t.cursor(), (6, 4));
    feed(&mut t, "\x1b[100A");
    assert_eq!(t.cursor(), (6, 0));
    feed(&mut t, "\x1b[100B\x1b[100C");
    assert_eq!(t.cursor(), (19, 9));
    feed(&mut t, "\x1b[3D\x1b[2A");
    assert_eq!(t.cursor(), (16, 7));
    feed(&mut t, "\x1b[999;999H");
    assert_eq!(t.cursor(), (19, 9));
    feed(&mut t, "\x1b[H\x1b[3E");
    assert_eq!(t.cursor(), (0, 3));
    feed(&mut t, "\x1b[8G\x1b[2F");
    assert_eq!(t.cursor(), (0, 1));
    feed(&mut t, "\x1b[5d\x1b[4`");
    assert_eq!(t.cursor(), (3, 4));
    feed(&mut t, "\x1b[0;0H");
    assert_eq!(t.cursor(), (0, 0));
    // Save / restore with attributes.
    feed(&mut t, "\x1b[3;4H\x1b[31m\x1b7\x1b[H\x1b[0m\x1b8X");
    assert_eq!(cell(&t, 3, 2).fg, indexed(1));
    // Backspace never leaves the line.
    feed(&mut t, "\r\x08\x08");
    assert_eq!(t.cursor(), (0, 2));
}

#[test]
fn wrap_and_pending_wrap() {
    let mut t = term(10, 4);
    feed(&mut t, "0123456789");
    assert_eq!(t.cursor(), (9, 0));
    assert!(t.screen.cur.pending);
    assert!(!t.screen.grid().row(0).wrapped);
    feed(&mut t, "\r");
    assert_eq!(t.cursor(), (0, 0));
    feed(&mut t, "0123456789A");
    assert_eq!(t.cursor(), (1, 1));
    assert!(t.screen.grid().row(0).wrapped);
    assert_eq!(screen_text(&t)[..2], ["0123456789", "A"]);
    // Cursor movement cancels the pending wrap.
    feed(&mut t, "\x1b[3;1H0123456789\x1b[D!");
    assert_eq!(t.line_text(2), "01234567!9");
    // Without autowrap the last column is overwritten.
    feed(&mut t, "\x1b[?7l\x1b[4;1Habcdefghijklmn\x1b[?7h");
    assert_eq!(t.line_text(3), "abcdefghin");
}

#[test]
fn scroll_regions() {
    let mut t = term(10, 6);
    for i in 0..6 {
        feed(&mut t, &format!("\x1b[{};1Hline{i}", i + 1));
    }
    feed(&mut t, "\x1b[2;4r"); // rows 2..4
    assert_eq!(t.cursor(), (0, 0));
    feed(&mut t, "\x1b[4;1H\nnew");
    assert_eq!(
        screen_text(&t),
        ["line0", "line2", "line3", "new", "line4", "line5"]
    );
    assert_eq!(t.scrollback_len(), 0);
    feed(&mut t, "\x1b[2;1H\x1bMtop");
    assert_eq!(
        screen_text(&t),
        ["line0", "top", "line2", "line3", "line4", "line5"]
    );
    feed(&mut t, "\x1b[2S");
    assert_eq!(
        screen_text(&t),
        ["line0", "line3", "", "", "line4", "line5"]
    );
    feed(&mut t, "\x1b[T");
    assert_eq!(
        screen_text(&t),
        ["line0", "", "line3", "", "line4", "line5"]
    );
    // Origin mode: positions relative to the region and clamped to it.
    feed(&mut t, "\x1b[?6h\x1b[1;1Ho\x1b[99;1Hp\x1b[6n\x1b[?6l");
    assert_eq!(t.line_text(1), "o");
    assert_eq!(t.line_text(3), "p");
    assert_eq!(t.take_replies(), b"\x1b[3;2R");
    // Full-screen scroll feeds the scrollback.
    feed(&mut t, "\x1b[r\x1b[6;1H\n\n");
    assert_eq!(t.scrollback_len(), 2);
    assert_eq!(t.view_text(0), "line3");
    t.scroll_lines(2);
    assert_eq!(t.view_text(0), "line0");
}

#[test]
fn insert_delete_erase() {
    let mut t = term(10, 5);
    feed(&mut t, "abcdefghij\x1b[1;3H\x1b[2@");
    assert_eq!(t.line_text(0), "ab  cdefgh");
    feed(&mut t, "\x1b[3P");
    assert_eq!(t.line_text(0), "abdefgh");
    feed(&mut t, "\x1b[2X");
    assert_eq!(t.line_text(0), "ab  fgh");
    feed(&mut t, "\x1b[K");
    assert_eq!(t.line_text(0), "ab");
    feed(&mut t, "\x1b[2;1H0123456789\x1b[2;5H\x1b[1K");
    assert_eq!(t.line_text(1), "     56789");
    feed(&mut t, "\x1b[2K");
    assert_eq!(t.line_text(1), "");
    for i in 0..5 {
        feed(&mut t, &format!("\x1b[{};1Hrow{i}", i + 1));
    }
    feed(&mut t, "\x1b[2;3H\x1b[L");
    assert_eq!(screen_text(&t), ["row0", "", "row1", "row2", "row3"]);
    assert_eq!(t.cursor(), (0, 1));
    feed(&mut t, "\x1b[2M");
    assert_eq!(screen_text(&t), ["row0", "row2", "row3", "", ""]);
    feed(&mut t, "\x1b[2;2H\x1b[J");
    assert_eq!(screen_text(&t), ["row0", "r", "", "", ""]);
    feed(&mut t, "\x1b[1;3H\x1b[1J");
    assert_eq!(screen_text(&t), ["   0", "r", "", "", ""]);
    // Erase uses the current background.
    feed(&mut t, "\x1b[44m\x1b[2J\x1b[0m");
    assert_eq!(cell(&t, 5, 3).bg, indexed(4));
    // Insert mode.
    feed(&mut t, "\x1b[H\x1b[2Kxyz\x1b[1;2H\x1b[4hAB\x1b[4l");
    assert_eq!(t.line_text(0), "xAByz");
    // REP repeats the last character.
    feed(&mut t, "\x1b[2;1H-\x1b[4b");
    assert_eq!(t.line_text(1), "-----");
    // DECALN.
    feed(&mut t, "\x1b#8");
    assert_eq!(t.line_text(4), "EEEEEEEEEE");
}

#[test]
fn tabs() {
    let mut t = term(30, 3);
    feed(&mut t, "a\tb\tc");
    assert_eq!(t.line_text(0), "a       b       c");
    feed(&mut t, "\x1b[2;1H\x1b[3g\x1b[5G\x1bH\x1b[1G\tx\tY");
    assert_eq!(t.line_text(1), "    x                        Y");
    feed(
        &mut t,
        "\x1b[3;1H\x1b[0g\x1b[1;1H\x1b[3g\x1b[3;1H\x1b[10G\x1bH\x1b[20G\x1b[Z!",
    );
    assert_eq!(t.cursor(), (10, 2));
    feed(&mut t, "\x1b[3;1H\x1b[2I?");
    assert_eq!(t.cursor(), (29, 2));
}

#[test]
fn alternate_screen() {
    let mut t = term(10, 3);
    feed(&mut t, "main\x1b[2;3H");
    feed(&mut t, "\x1b[?1049h");
    assert!(t.modes().alt_screen);
    assert_eq!(screen_text(&t), ["", "", ""]);
    feed(&mut t, "\x1b[Halt\n\n\n\n");
    assert_eq!(t.scrollback_len(), 0);
    feed(&mut t, "\x1b[?1049l");
    assert!(!t.modes().alt_screen);
    assert_eq!(screen_text(&t), ["main", "", ""]);
    assert_eq!(t.cursor(), (2, 1));
    // 47 keeps the alternate content; 1047 clears it on exit.
    feed(&mut t, "\x1b[?47hX\x1b[?47l\x1b[?47h");
    assert_eq!(t.line_text(1), "  X");
    feed(&mut t, "\x1b[?1047l\x1b[?47h");
    assert_eq!(t.line_text(1), "");
}

#[test]
fn sgr_forms() {
    let mut t = term(40, 2);
    let cases: &[(&str, u32, u32, u32)] = &[
        (
            "1;3;4;7;9",
            BOLD | ITALIC | UL_SINGLE | INVERSE | STRIKE,
            0,
            0,
        ),
        ("2;8", DIM | HIDDEN, 0, 0),
        ("4:3", UL_MASK, 0, 0),
        ("21", UL_DOUBLE, 0, 0),
        ("31;42", 0, indexed(1), indexed(2)),
        ("91;102", 0, indexed(9), indexed(10)),
        ("38;5;196;48;5;21", 0, indexed(196), indexed(21)),
        ("38:5:196", 0, indexed(196), 0),
        ("38;2;1;2;3", 0, rgb(1, 2, 3), 0),
        (
            "38:2::10:20:30;48:2:40:50:60",
            0,
            rgb(10, 20, 30),
            rgb(40, 50, 60),
        ),
        ("38:2:0:10:20:30;1", BOLD, rgb(10, 20, 30), 0),
        ("58:2::1:2:3;4", UL_SINGLE, 0, 0),
        ("1;22;3;23;4;24;7;27", 0, 0, 0),
        ("38;5", 0, 0, 0),
        ("31;39;41;49", 0, 0, 0),
    ];
    for (sgr, flags, fg, bg) in cases {
        feed(&mut t, &format!("\x1b[0m\x1b[H\x1b[{sgr}mX"));
        let c = cell(&t, 0, 0);
        assert_eq!(
            (c.c & SGR_MASK, c.fg, c.bg),
            (*flags, *fg, *bg),
            "SGR {sgr}"
        );
    }
    feed(&mut t, "\x1b[1;31m\x1b[mX");
    assert_eq!(
        cell(&t, 1, 0),
        Cell {
            c: 'X' as u32,
            fg: 0,
            bg: 0
        }
    );
}

#[test]
fn wide_chars_and_marks() {
    let mut t = term(6, 3);
    feed(&mut t, "ab中c");
    assert_eq!(t.line_text(0), "ab中c");
    assert!(cell(&t, 2, 0).c & WIDE != 0 && cell(&t, 3, 0).c & SPACER != 0);
    assert_eq!(t.cursor(), (5, 0));
    // A wide char at the last column wraps, leaving a spacer.
    feed(&mut t, "文x");
    assert_eq!(t.line_text(0), "ab中c");
    assert!(cell(&t, 5, 0).c & SPACER != 0);
    assert_eq!(t.line_text(1), "文x");
    assert!(t.screen.grid().row(0).wrapped);
    // Overwriting half a wide char blanks the other half.
    feed(&mut t, "\x1b[2;2HZ");
    assert_eq!(t.line_text(1), " Zx");
    assert_eq!(cell(&t, 0, 1).c, 0);
    // Combining marks attach to the previous cell.
    feed(&mut t, "\x1b[3;1He\u{301}x\u{0308}\u{0323}");
    assert_eq!(t.line_text(2), "e\u{301}x\u{308}\u{323}");
    assert_eq!(t.cursor(), (2, 2));
    // Selection copies the wrapped line without the margin spacer.
    t.select_start(0, 0, SelectionKind::Line);
    assert_eq!(t.selection_text().as_deref(), Some("ab中c Zx"));
}

#[test]
fn dec_special_graphics() {
    let mut t = term(12, 2);
    feed(&mut t, "\x1b(0lqqk\x1b(B lqk\x0e\x1b)0lq\x0fq");
    assert_eq!(t.line_text(0), "┌──┐ lqk┌─q");
}

#[test]
fn replies() {
    let mut t = term(80, 24);
    feed(
        &mut t,
        "\x1b[5n\x1b[3;7H\x1b[6n\x1b[c\x1b[>c\x1b[?6n\x1b[18t",
    );
    let r = String::from_utf8(t.take_replies()).unwrap();
    assert_eq!(
        r,
        "\x1b[0n\x1b[3;7R\x1b[?62;22c\x1b[>1;10;0c\x1b[?3;7;1R\x1b[8;24;80t"
    );
    assert!(t.take_replies().is_empty());
    feed(
        &mut t,
        "\x1b[?2004h\x1b[?2004$p\x1b[?1000$p\x1b[4$p\x1b]11;?\x07",
    );
    let r = String::from_utf8(t.take_replies()).unwrap();
    assert_eq!(
        r,
        "\x1b[?2004;1$y\x1b[?1000;2$y\x1b[4;2$y\x1b]11;rgb:1717/2121/2020\x1b\\"
    );
    // Bounded if never collected.
    for _ in 0..100_000 {
        feed(&mut t, "\x1b[c");
    }
    assert!(t.screen.replies.len() <= 16 * 1024);
}

#[test]
fn title_and_bell() {
    let mut t = term(10, 2);
    feed(&mut t, "\x1b]0;hello\x07\x07");
    assert_eq!(t.title(), "hello");
    assert!(t.take_bell());
    assert!(!t.take_bell());
    feed(&mut t, "\x1b]2;wörld\x1b\\\x1b[22t\x1b]2;x\x07\x1b[23t");
    assert_eq!(t.title(), "wörld");
    feed(&mut t, "\x1bc");
    assert_eq!(t.title(), "");
}

#[test]
fn modes_and_input() {
    let mut t = term(10, 2);
    let mut out = Vec::new();
    feed(
        &mut t,
        "\x1b[?1h\x1b=\x1b[?2004h\x1b[?1002h\x1b[?1006h\x1b[?25l\x1b[5 q",
    );
    let m = t.modes();
    assert!(m.app_cursor && m.app_keypad && m.bracketed_paste && m.mouse_sgr && !m.cursor_visible);
    assert_eq!(m.mouse, MouseMode::Drag);
    assert_eq!(t.screen.cursor_shape, Some(CursorShape::Bar));
    t.key(Key::Up, Mods::NONE, &mut out);
    assert_eq!(out, b"\x1bOA");
    out.clear();
    t.paste("ls\n", &mut out);
    assert_eq!(out, b"\x1b[200~ls\r\x1b[201~");
    out.clear();
    let ev = MouseEvent {
        action: MouseAction::Press(MouseButton::Left),
        col: 3,
        row: 1,
        mods: Mods::NONE,
    };
    assert!(t.mouse(ev, &mut out));
    assert_eq!(out, b"\x1b[<0;4;2M");
    out.clear();
    assert!(!t.mouse(
        MouseEvent {
            mods: Mods::SHIFT,
            ..ev
        },
        &mut out
    ));
    assert!(t.wheel(2, 0, 0, Mods::NONE, &mut out));
    assert_eq!(out, b"\x1b[<64;1;1M\x1b[<64;1;1M");
    out.clear();
    feed(&mut t, "\x1b[?1002l\x1b[?1049h");
    assert!(t.wheel(-1, 0, 0, Mods::NONE, &mut out));
    assert_eq!(out, b"\x1bOB");
    out.clear();
    feed(&mut t, "\x1b[?1004h");
    t.set_focus(false, &mut out);
    assert_eq!(out, b"\x1b[O");
    feed(&mut t, "\x1b[!p");
    assert!(!t.modes().app_cursor && t.modes().cursor_visible);
}

// ---- scrollback, resize, selection ----------------------------------------------------------

#[test]
fn scrollback_limits_and_viewport() {
    let mut t = Terminal::new(
        20,
        5,
        Config {
            scrollback: 100,
            ..Config::default()
        },
    );
    for i in 0..1000 {
        feed(&mut t, &format!("line {i}\r\n"));
    }
    assert_eq!(t.scrollback_len(), 100);
    assert_eq!(t.view_text(0), "line 996");
    t.scroll_lines(3);
    assert_eq!(t.scroll_offset(), 3);
    assert_eq!(t.view_text(0), "line 993");
    // Output keeps the scrolled view on the same text.
    feed(&mut t, "more\r\nmore\r\n");
    assert_eq!(t.view_text(0), "line 993");
    t.scroll_to_top();
    assert_eq!(t.view_text(0), "line 898");
    t.scroll_pages(-1);
    assert_eq!(t.view_text(0), "line 902");
    let mut out = Vec::new();
    t.key(Key::Char('x'), Mods::NONE, &mut out);
    assert_eq!(t.scroll_offset(), 0);
    let m = t.memory_usage();
    for i in 0..10_000 {
        feed(&mut t, &format!("line {i} with some more text\r\n"));
    }
    assert!(
        t.memory_usage() < m + 64 * 1024,
        "{} {}",
        t.memory_usage(),
        m
    );
    t.set_scrollback(10);
    assert_eq!(t.scrollback_len(), 10);
    feed(&mut t, "\x1b[3J");
    assert_eq!(t.scrollback_len(), 0);
}

#[test]
fn reflow_roundtrip() {
    let mut t = term(20, 5);
    feed(&mut t, "first line\r\n");
    feed(&mut t, "0123456789abcdefghijKLMNOPQRSTUVWXYZ!\r\n"); // 37 chars: wraps once
    feed(&mut t, "short\r\n$ ");
    let before = screen_text(&t);
    assert_eq!(
        before,
        [
            "first line",
            "0123456789abcdefghij",
            "KLMNOPQRSTUVWXYZ!",
            "short",
            "$"
        ]
    );
    t.resize(40, 5);
    assert_eq!(
        screen_text(&t),
        [
            "first line",
            "0123456789abcdefghijKLMNOPQRSTUVWXYZ!",
            "short",
            "$",
            ""
        ]
    );
    assert_eq!(t.cursor(), (2, 3));
    t.resize(10, 5);
    // 7 physical lines: 2 go to the scrollback, the cursor stays on the prompt.
    assert_eq!(t.cursor(), (2, 4));
    assert_eq!(t.scrollback_len(), 2);
    assert_eq!(
        screen_text(&t),
        ["abcdefghij", "KLMNOPQRST", "UVWXYZ!", "short", "$"]
    );
    t.resize(20, 5);
    assert_eq!(screen_text(&t), before);
    assert_eq!(t.cursor(), (2, 4));
    assert_eq!(t.scrollback_len(), 0);
    // Taller window pulls lines back from the scrollback when the cursor is at the bottom.
    for i in 0..10 {
        feed(&mut t, &format!("\r\nl{i}"));
    }
    let hist = t.scrollback_len();
    t.resize(20, 8);
    assert_eq!(t.scrollback_len(), hist - 3);
    assert_eq!(t.line_text(7), "l9");
    // After `clear`, a resize does not pull old lines back above the prompt.
    feed(&mut t, "\x1b[H\x1b[2J$ ");
    t.resize(20, 12);
    assert_eq!(t.line_text(0), "$");
    assert_eq!(t.cursor(), (2, 0));
}

#[test]
fn reflow_wide_and_pending() {
    let mut t = term(7, 3);
    feed(&mut t, "abcdef中xyz");
    assert_eq!(screen_text(&t)[..2], ["abcdef", "中xyz"]);
    t.resize(8, 3);
    assert_eq!(screen_text(&t)[..2], ["abcdef中", "xyz"]);
    assert_eq!(t.cursor(), (3, 1));
    t.resize(7, 3);
    assert_eq!(screen_text(&t)[..2], ["abcdef", "中xyz"]);
    // Pending wrap survives a width change that keeps the line full.
    let mut t = term(5, 3);
    feed(&mut t, "abcde");
    t.resize(10, 3);
    assert_eq!(t.cursor(), (5, 0));
    // Scrollback lines are re-wrapped too.
    let mut t = term(10, 2);
    feed(&mut t, "0123456789ABCDE\r\nx\r\ny\r\nz");
    assert_eq!(t.scrollback_len(), 3);
    t.resize(20, 2);
    assert_eq!(t.scrollback_len(), 2);
    t.scroll_to_top();
    assert_eq!(t.view_text(0), "0123456789ABCDE");
}

#[test]
fn selection_text() {
    let mut t = term(10, 6);
    feed(&mut t, "hello  wor ld\r\nfoo.bar/baz  \r\n  x");
    // Char selection across a wrapped line (no newline) and a normal line (newline, no
    // trailing blanks).
    t.select_start(2, 0, SelectionKind::Char);
    assert!(!t.has_selection());
    t.select_update(4, 4);
    assert_eq!(
        t.selection_text().as_deref(),
        Some("llo  wor ld\nfoo.bar/baz\n  x")
    );
    t.select_start(8, 1, SelectionKind::Char);
    t.select_update(1, 1);
    assert_eq!(t.selection_text().as_deref(), Some("ld"));
    t.select_start(1, 2, SelectionKind::Word);
    assert_eq!(t.selection_text().as_deref(), Some("foo.bar/baz"));
    t.select_start(5, 0, SelectionKind::Word);
    assert_eq!(t.selection_text().as_deref(), Some("  "));
    t.select_start(3, 1, SelectionKind::Line);
    assert_eq!(t.selection_text().as_deref(), Some("hello  wor ld"));
    // Selection is anchored to text: it scrolls with it.
    t.select_start(0, 2, SelectionKind::Word);
    feed(&mut t, "\r\n\r\n");
    assert_eq!(t.selection_text().as_deref(), Some("foo.bar/baz"));
    // Clearing the screen drops it.
    feed(&mut t, "\x1b[2J");
    assert!(!t.has_selection());
    t.select_all();
    assert!(t.selection_text().unwrap().starts_with("hello  wor\n"));
}

// ---- parser robustness -------------------------------------------------------------------

/// A small deterministic PRNG.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// A stream of plausible terminal output: text, colours, cursor motion, editing, regions,
/// screens, wide characters and marks.
fn random_stream(rng: &mut Rng, n: usize) -> Vec<u8> {
    let pieces: &[&str] = &[
        "hello ",
        "world",
        "\r\n",
        "\n",
        "\r",
        "\t",
        "\x08",
        "中文",
        "é",
        "e\u{301}",
        "─┼│╔═╗",
        "▀▄█░",
        "\x1b[K",
        "\x1b[1K",
        "\x1b[2K",
        "\x1b[J",
        "\x1b[1J",
        "\x1b[2J",
        "\x1b[3@",
        "\x1b[2P",
        "\x1b[4X",
        "\x1b[L",
        "\x1b[2M",
        "\x1b[S",
        "\x1b[T",
        "\x1bM",
        "\x1bD",
        "\x1b7",
        "\x1b8",
        "\x1b[?1049h",
        "\x1b[?1049l",
        "\x1b[?47h",
        "\x1b[?47l",
        "\x1b[4h",
        "\x1b[4l",
        "\x1b[?7l",
        "\x1b[?7h",
        "\x1b[0m",
        "\x1b[1;31m",
        "\x1b[7m",
        "\x1b[4:3m",
        "\x1b[38;5;214m",
        "\x1b[48;2;10;80;90m",
        "\x1b[2;9m",
        "\x1b[8m",
        "\x1b[?25l",
        "\x1b[?25h",
        "\x1b[3 q",
        "\x1b[5 q",
        "\x1b(0lqk\x1b(B",
        "\x1b[?5h",
        "\x1b[?5l",
        "\x1b[?6h",
        "\x1b[?6l",
    ];
    let mut v = Vec::new();
    for _ in 0..n {
        match rng.below(10) {
            0 => {
                let (r, c) = (rng.below(30), rng.below(90));
                v.extend_from_slice(format!("\x1b[{r};{c}H").as_bytes());
            }
            1 => {
                let (a, b) = (rng.below(12), rng.below(30));
                v.extend_from_slice(format!("\x1b[{a};{b}r").as_bytes());
            }
            2 => {
                for _ in 0..rng.below(40) {
                    v.push(b'a' + rng.below(26) as u8);
                }
            }
            _ => v.extend_from_slice(pieces[rng.below(pieces.len() as u64) as usize].as_bytes()),
        }
    }
    v
}

#[test]
fn fuzz_random_bytes_and_resizes() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut t = Terminal::new(
        40,
        12,
        Config {
            scrollback: 500,
            ..Config::default()
        },
    );
    let mut peak = 0;
    for round in 0..200 {
        let n = rng.below(4000) as usize;
        let bytes: Vec<u8> = if round % 2 == 0 {
            (0..n).map(|_| rng.next() as u8).collect()
        } else {
            random_stream(&mut rng, n / 10)
        };
        // Feed in random pieces.
        let mut i = 0;
        while i < bytes.len() {
            let k = (rng.below(64) as usize + 1).min(bytes.len() - i);
            t.feed(&bytes[i..i + k]);
            i += k;
        }
        let _ = t.take_replies();
        if rng.below(4) == 0 {
            t.resize(rng.below(120) as u16, rng.below(50) as u16);
        }
        if rng.below(5) == 0 {
            t.select_start(
                rng.below(50) as u16,
                rng.below(20) as u16,
                SelectionKind::Word,
            );
            t.select_update(rng.below(50) as u16, rng.below(20) as u16);
            let _ = t.selection_text();
        }
        t.scroll_lines(rng.below(20) as i32 - 10);
        if round > 50 {
            peak = peak.max(t.memory_usage());
        }
    }
    // 500 lines of scrollback at ≤ 120 columns plus two screens: well under a few MB.
    assert!(peak < 4 << 20, "{peak}");
    t.resize(1000, 1000);
    t.resize(u16::MAX, u16::MAX);
    t.resize(0, 0);
    assert_eq!(t.size(), (2, 1));
    t.feed(b"\x1b[9999;9999Hx\x1b[9999@\x1b[9999M\x1b[65535b");
}

#[test]
fn split_feeds_give_identical_screens() {
    let mut rng = Rng(42);
    let stream = random_stream(&mut rng, 300);
    let mut whole = term(30, 8);
    whole.feed(&stream);
    let expect = whole.screen.dump();
    for step in [1usize, 2, 3, 5, 7, 64] {
        let mut t = term(30, 8);
        for c in stream.chunks(step) {
            t.feed(c);
        }
        assert_eq!(t.screen.dump(), expect, "chunk size {step}");
    }
    // Every single split point of a dense sequence sample.
    let sample = "a\x1b[1;38:2::1:2:3m\u{4e2d}e\u{301}\x1b]0;t\x07\x1b[?1049h\x1b[5;5Hz\x1b[?1049l\x1b(0q\x1b(B\r\n".as_bytes();
    let mut whole = term(30, 8);
    whole.feed(sample);
    for k in 0..=sample.len() {
        let mut t = term(30, 8);
        t.feed(&sample[..k]);
        t.feed(&sample[k..]);
        assert_eq!(t.screen.dump(), whole.screen.dump(), "split at {k}");
    }
}

// ---- rendering: damage correctness -------------------------------------------------------------

/// Paints `t` incrementally into its surface and a twin with a full repaint, and checks
/// that the pixels are identical and the damage covers every changed pixel.
struct Harness {
    inc: Terminal,
    full: Terminal,
    s_inc: Surface<'static>,
    s_full: Surface<'static>,
    g1: GlyphCache,
    g2: GlyphCache,
    now: u64,
}

impl Harness {
    fn new(cols: u16, rows: u16, config: Config) -> Harness {
        let inc = Terminal::new(cols, rows, config);
        let full = Terminal::new(cols, rows, config);
        let sz = inc.pixel_size_for(cols, rows);
        let (w, h) = (sz.w + 5, sz.h + 3); // not an exact fit: exercise the margins
        Harness {
            inc,
            full,
            s_inc: Surface::new(w, h),
            s_full: Surface::new(w, h),
            g1: GlyphCache::new(1 << 20),
            g2: GlyphCache::new(1 << 20),
            now: 1000,
        }
    }

    fn both(&mut self, f: impl Fn(&mut Terminal)) {
        f(&mut self.inc);
        f(&mut self.full);
    }

    fn check(&mut self, what: &str) {
        self.now += 37;
        let before: Vec<u32> = self.s_inc.pixels().to_vec();
        let damage = self
            .inc
            .paint(&mut self.s_inc.canvas(), &mut self.g1, self.now);
        self.full.invalidate();
        self.full
            .paint(&mut self.s_full.canvas(), &mut self.g2, self.now);
        let w = self.s_inc.width();
        let (a, b) = (self.s_inc.pixels(), self.s_full.pixels());
        if let Some(i) = (0..a.len()).find(|&i| a[i] != b[i]) {
            let (x, y) = (i as i32 % w, i as i32 / w);
            panic!(
                "{what}: incremental != full at ({x}, {y}): {:08x} vs {:08x}",
                a[i], b[i]
            );
        }
        for (i, (&old, &new)) in before.iter().zip(a).enumerate() {
            if old != new {
                let p = vibe_gfx::Point::new(i as i32 % w, i as i32 / w);
                assert!(
                    damage.contains(p),
                    "{what}: pixel {p:?} changed outside the damage"
                );
            }
        }
    }
}

#[test]
fn damage_incremental_equals_full() {
    for scheme in [Scheme::dark(), Scheme::light()] {
        let cfg = Config {
            scheme,
            scrollback: 200,
            cursor_blink: true,
            ..Config::default()
        };
        let mut h = Harness::new(24, 8, cfg);
        h.check("initial");
        let steps: &[&str] = &[
            "$ ls\r\n\x1b[1;34mdir\x1b[0m  file.txt  \x1b[32mrun.sh\x1b[0m\r\n$ ",
            "x",
            "\x08 \x08",
            "\x1b[3;5H\x1b[7mINV\x1b[0m\x1b[4:3mcurly\x1b[0m\x1b[9mstrike",
            "中文字\x1b[2;23H中",
            "\x1b[5;1H╔══╦══╗\r\n║  ║  ║\r\n╚══╩══╝ ░▒▓█ ╭─╮",
            "\x1b[2;7r\x1b[7;1H\n\n\x1b[2;1H\x1bM\x1b[r",
            "\x1b[8;1H\r\n\r\n\r\nscrolled\r\n",
            "\x1b[?25l",
            "\x1b[?25h\x1b[6 q",
            "\x1b[?1049h\x1b[H\x1b[44mALT\x1b[0m\x1b[3;3Hz",
            "\x1b[?1049l",
            "e\u{301}\u{20D7}a\u{308}",
            "\x1b[?5h",
            "\x1b[?5l\x1b[2 q",
        ];
        for (i, s) in steps.iter().enumerate() {
            h.both(|t| t.feed(s.as_bytes()));
            h.check(&format!("step {i}"));
        }
        // Viewport scrolling, selection, focus, blink.
        h.both(|t| {
            for i in 0..30 {
                t.feed(format!("output line {i}\r\n").as_bytes());
            }
        });
        h.check("burst");
        h.both(|t| {
            t.scroll_lines(5);
        });
        h.check("scroll back 5");
        h.both(|t| {
            t.scroll_lines(-2);
        });
        h.check("scroll fwd 2");
        h.both(|t| t.feed(b"more\r\nmore\r\n"));
        h.check("output while scrolled");
        h.both(|t| {
            t.scroll_to_bottom();
        });
        h.check("bottom");
        h.both(|t| {
            t.scroll_lines(3);
        });
        h.check("back 3");
        h.both(|t| {
            t.feed(b"\x1b[2;6r\x1b[6;1H\n\n\x1b[r\x1b[8;1H");
            t.scroll_to_bottom();
        });
        h.check("region scroll while scrolled back");
        h.both(|t| {
            t.select_start(3, 2, SelectionKind::Char);
            t.select_update(10, 5);
        });
        h.check("select");
        h.both(|t| t.feed(b"\r\n\r\n"));
        h.check("select scrolled");
        h.both(|t| t.select_start(1, 1, SelectionKind::Line));
        h.check("select line");
        h.both(|t| t.select_clear());
        h.check("unselect");
        h.both(|t| t.set_focus(false, &mut Vec::new()));
        h.check("unfocus");
        h.both(|t| t.set_focus(true, &mut Vec::new()));
        h.check("focus");
        h.now += 600; // blink phase change
        h.check("blink");
        h.both(|t| t.resize(30, 9));
        h.check("resize");
    }
}

#[test]
fn damage_random_streams() {
    for seed in 1..7u64 {
        let mut rng = Rng(seed * 7919);
        let light = seed % 2 == 0;
        let mut h = Harness::new(
            30,
            10,
            Config {
                scrollback: 50,
                scheme: if light {
                    Scheme::light()
                } else {
                    Scheme::dark()
                },
                cursor_shape: [CursorShape::Block, CursorShape::Bar, CursorShape::Underline]
                    [seed as usize % 3],
                ..Config::default()
            },
        );
        for round in 0..200 {
            let n = 1 + rng.below(25) as usize;
            let s = random_stream(&mut rng, n);
            h.both(|t| t.feed(&s));
            match rng.below(12) {
                0 | 8 => {
                    let n = rng.below(9) as i32 - 4;
                    h.both(|t| {
                        t.scroll_lines(n);
                    });
                }
                9 => {
                    // Grids larger than the canvas too: off-canvas rows must never be scrolled in.
                    let (c, r) = (10 + rng.below(30) as u16, 3 + rng.below(10) as u16);
                    h.both(|t| t.resize(c, r));
                }
                10 => {
                    let on = rng.below(2) == 0;
                    h.both(|t| t.set_focus(on, &mut Vec::new()));
                }
                11 => h.both(|t| t.select_clear()),
                1 => {
                    let (a, b, c, d) = (
                        rng.below(30) as u16,
                        rng.below(10) as u16,
                        rng.below(30) as u16,
                        rng.below(10) as u16,
                    );
                    h.both(|t| {
                        t.select_start(a, b, SelectionKind::Char);
                        t.select_update(c, d);
                    });
                }
                _ => {}
            }
            h.check(&format!("seed {seed} round {round}"));
        }
    }
}

#[test]
fn incremental_paint_is_small() {
    let mut t = term(80, 24);
    let sz = t.pixel_size_for(80, 24);
    let mut s = Surface::new(sz.w, sz.h);
    let mut g = GlyphCache::new(1 << 20);
    t.feed(b"$ ");
    t.paint(&mut s.canvas(), &mut g, 0);
    t.feed(b"l");
    let d = t.paint(&mut s.canvas(), &mut g, 10);
    let cell = t.cell_size();
    assert!(d.area() <= (3 * cell.w * cell.h) as u64, "{:?}", d);
    let d = t.paint(&mut s.canvas(), &mut g, 20);
    assert!(d.is_empty());
    // A replaced canvas (same size) is noticed and fully repainted.
    let mut fresh = Surface::new(sz.w, sz.h);
    let d = t.paint(&mut fresh.canvas(), &mut g, 25);
    assert_eq!(d.bounds(), fresh.bounds());
    assert_eq!(fresh.pixels(), s.pixels());
    assert!(!t.needs_paint());
    // Idle: no wake-ups once blinking is off.
    assert_eq!(t.next_deadline(30), None);
    let mut b = Terminal::new(80, 24, Config::default());
    b.feed(b"x");
    b.paint(&mut s.canvas(), &mut g, 1000);
    assert_eq!(b.next_deadline(1000), Some(1530));
    assert_eq!(b.next_deadline(1600), Some(2060));
    assert_eq!(b.next_deadline(1000 + 15_000), None);
    // Synchronized output holds painting back, with a timeout.
    b.feed(b"\x1b[?2026hhidden");
    assert!(b.paint(&mut s.canvas(), &mut g, 2000).is_empty());
    assert!(!b.needs_paint()); // held: no busy loop
    assert_eq!(b.next_deadline(2000), Some(2150));
    assert!(!b.paint(&mut s.canvas(), &mut g, 2200).is_empty());
    assert!(!b.needs_paint());
    assert_ne!(b.next_deadline(2200), Some(2350)); // nothing new to show: no sync wake-up
    b.feed(b"more");
    assert!(!b.needs_paint());
    assert_eq!(b.next_deadline(2210), Some(2350));
    b.feed(b"\x1b[?2026l");
    assert!(b.needs_paint());
    assert!(!b.paint(&mut s.canvas(), &mut g, 2300).is_empty());
}
