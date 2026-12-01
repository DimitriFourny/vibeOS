//! The calculator window: a display (expression with caret + result, keyboard focus), a
//! keypad drawn in a canvas so its keys and labels scale with the window, and a history tape.
//!
//! Keyboard: digits, `. + - * / ^ % ! ( )` and letters (function names) are typed into the
//! expression; Enter or `=` evaluates; Backspace / Delete edit at the caret (Left, Right,
//! Home, End); Escape clears; Up / Down recall earlier expressions; Ctrl+C copies the result,
//! Ctrl+V pastes a number or expression. Every evaluation is echoed on the serial console
//! (`calc: <expression> = <result>`) for automated checks.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use calc::{Angle, DISPLAY_DIGITS, Decimal, Error, Syntax, display_text, evaluate};
use vibe_app::{Context, WindowOptions};
use vibe_gfx::{Path, PointF, TextStyle, draw_text, measure};
use vibe_rt::println;
use vibe_ui::*;

vibe_rt::entry!(main);

#[derive(Clone, Debug)]
enum Msg {
    Display(CanvasEvent),
    Keypad(CanvasEvent),
    Mode(usize),
    Copy,
    ToggleHistory,
    HistorySelect(usize),
    HistoryMenu(usize),
    UseResult(usize),
    UseExpr(usize),
    CopyEntry(usize),
    ClearHistory,
    Unflash,
    HideToast,
}

// ---- keys ----------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Act {
    /// Insert text at the caret.
    Ins(&'static str),
    /// `(` or `)` depending on context.
    Paren,
    Clear,
    Back,
    Equals,
    AngleToggle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Look {
    Digit,
    Op,
    Equals,
    Clear,
    Func,
}

#[derive(Clone, Copy)]
struct KeyDef {
    label: &'static str,
    /// Superscript after the label (`x²` is "x" + "2").
    sup: &'static str,
    act: Act,
    look: Look,
}

const fn k(label: &'static str, act: Act, look: Look) -> KeyDef {
    KeyDef {
        label,
        sup: "",
        act,
        look,
    }
}

const fn ks(label: &'static str, sup: &'static str, act: Act) -> KeyDef {
    KeyDef {
        label,
        sup,
        act,
        look: Look::Func,
    }
}

const MAIN: [KeyDef; 20] = [
    k("C", Act::Clear, Look::Clear),
    k("( )", Act::Paren, Look::Op),
    k("%", Act::Ins("%"), Look::Op),
    k("\u{f7}", Act::Ins("\u{f7}"), Look::Op),
    k("7", Act::Ins("7"), Look::Digit),
    k("8", Act::Ins("8"), Look::Digit),
    k("9", Act::Ins("9"), Look::Digit),
    k("\u{d7}", Act::Ins("\u{d7}"), Look::Op),
    k("4", Act::Ins("4"), Look::Digit),
    k("5", Act::Ins("5"), Look::Digit),
    k("6", Act::Ins("6"), Look::Digit),
    k("\u{2212}", Act::Ins("\u{2212}"), Look::Op),
    k("1", Act::Ins("1"), Look::Digit),
    k("2", Act::Ins("2"), Look::Digit),
    k("3", Act::Ins("3"), Look::Digit),
    k("+", Act::Ins("+"), Look::Op),
    k("0", Act::Ins("0"), Look::Digit),
    k(".", Act::Ins("."), Look::Digit),
    k("", Act::Back, Look::Op), // drawn as a backspace glyph
    k("=", Act::Equals, Look::Equals),
];

const SCI: [KeyDef; 15] = [
    ks("sin", "", Act::Ins("sin(")),
    ks("cos", "", Act::Ins("cos(")),
    ks("tan", "", Act::Ins("tan(")),
    ks("ln", "", Act::Ins("ln(")),
    ks("log", "", Act::Ins("log(")),
    ks("\u{221a}", "", Act::Ins("\u{221a}(")),
    ks("x", "2", Act::Ins("^2")),
    ks("x", "y", Act::Ins("^")),
    ks("x!", "", Act::Ins("!")),
    ks("\u{3c0}", "", Act::Ins("\u{3c0}")),
    ks("e", "", Act::Ins("e")),
    ks("e", "x", Act::Ins("exp(")),
    ks("deg", "", Act::AngleToggle),
    ks("(", "", Act::Ins("(")),
    ks(")", "", Act::Ins(")")),
];

const GAP: i32 = 8;

/// `f32::ceil` / `round` are `std`-only; these are enough for pixel positions.
fn ceil(x: f32) -> i32 {
    let i = x as i32;
    if (i as f32) < x { i + 1 } else { i }
}

fn round(x: f32) -> i32 {
    if x >= 0.0 {
        (x + 0.5) as i32
    } else {
        (x - 0.5) as i32
    }
}

/// Key `i` of the current layout: its definition and its rectangle in the keypad.
struct Layout {
    keys: Vec<(KeyDef, Rect)>,
}

impl Layout {
    /// The keypad of a `size` pixel canvas; `gap` is [`GAP`] at the UI scale.
    fn new(size: Size, sci: bool, gap: i32) -> Layout {
        let (cols, rows) = (if sci { 7 } else { 4 }, 5);
        let extra = if sci { gap } else { 0 }; // wider gap between the two blocks
        let kw = (size.w - gap * (cols - 1) - extra) / cols;
        let kh = (size.h - gap * (rows - 1)) / rows;
        let mut keys = Vec::with_capacity(35);
        for r in 0..rows {
            for c in 0..cols {
                let (def, mc) = if sci && c < 3 {
                    (SCI[(r * 3 + c) as usize], c)
                } else {
                    let mc = if sci { c - 3 } else { c };
                    (MAIN[(r * 4 + mc) as usize], c)
                };
                let x = mc * (kw + gap) + if sci && c >= 3 { extra } else { 0 };
                keys.push((def, Rect::new(x, r * (kh + gap), kw, kh)));
            }
        }
        Layout { keys }
    }

    fn at(&self, p: Point) -> Option<usize> {
        self.keys.iter().position(|(_, r)| r.contains(p))
    }

    fn find(&self, act: Act) -> Option<usize> {
        self.keys.iter().position(|(d, _)| d.act == act)
    }
}

// ---- history ---------------------------------------------------------------------------------

#[derive(Clone)]
struct Entry {
    expr: String,
    result: String,
    value: Decimal,
}

/// The tape, newest first, painted as two right-aligned lines per row.
#[derive(Default)]
struct Tape {
    items: Vec<Entry>,
}

impl ListModel for Tape {
    fn len(&self) -> usize {
        self.items.len()
    }

    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        row.cell(&self.items[index].result);
    }

    fn paint_row(&self, index: usize, cx: &mut RowPaint<'_, '_>) -> bool {
        let e = &self.items[index];
        let t = cx.theme;
        let r = cx.rect;
        let px = |v: i32| t.px(v);
        let right = r.right() - px(16);
        let avail = (r.w - px(32)) as f32;
        let small = TextStyle::new(t.fonts.ui, t.small_size, t.colors.text_dim);
        let expr = format!("{} =", e.expr);
        let el = vibe_gfx::elide(&small, &expr, avail);
        let shown = &expr[..el.len];
        let w = measure(&small, shown)
            + if el.ellipsis {
                measure(&small, "\u{2026}")
            } else {
                0.0
            };
        let mut x = right - ceil(w);
        x += draw_text(
            cx.canvas,
            cx.glyphs,
            &small,
            Point::new(x, r.y + px(20)),
            shown,
        ) as i32;
        if el.ellipsis {
            draw_text(
                cx.canvas,
                cx.glyphs,
                &small,
                Point::new(x, r.y + px(20)),
                "\u{2026}",
            );
        }
        if index + 1 < self.items.len() {
            let l = t.line();
            cx.canvas.fill_rect(
                Rect::new(r.x + px(16), r.bottom() - l, r.w - px(32), l),
                t.colors.border,
            );
        }
        let big = TextStyle::new(t.fonts.ui, t.pxf(17.0), t.colors.text);
        let w = measure(&big, &e.result).min(avail);
        draw_text(
            cx.canvas,
            cx.glyphs,
            &big,
            Point::new(right - ceil(w), r.y + px(42)),
            &e.result,
        );
        true
    }
}

// ---- the app -------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Shown {
    /// Typing; the result line previews the value.
    Editing,
    /// After `=`: the expression is the question, the result the answer.
    Result(Decimal),
    Error(Error),
}

struct Calc {
    display: WidgetId,
    keypad: WidgetId,
    tape: WidgetId,
    tape_panel: WidgetId,
    tape_empty: WidgetId,
    expr: Vec<char>,
    caret: usize,
    shown: Shown,
    preview: Option<Decimal>,
    ans: Decimal,
    sci: bool,
    angle: Angle,
    history_wanted: bool,
    recall: Option<usize>,
    layout: Layout,
    hover: Option<usize>,
    pressed: Option<usize>,
    flash: Option<usize>,
    toast: Option<&'static str>,
}

fn is_operand_end(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | ')' | '%' | '!' | '\u{3c0}')
}

/// Keeps what an expression can contain; `*`, `/`, `-` become `×`, `÷`, `−`.
fn sanitize(s: &str) -> Vec<char> {
    s.chars()
        .filter_map(|c| match c {
            '*' => Some('\u{d7}'),
            '/' => Some('\u{f7}'),
            '-' => Some('\u{2212}'),
            ',' | ' ' | '\u{a0}' | '\u{2009}' | '\u{202f}' | '\n' | '\r' | '\t' => None,
            c if c.is_ascii_alphanumeric() => Some(c),
            '.' | '+' | '^' | '%' | '!' | '(' | ')' | '\u{d7}' | '\u{f7}' | '\u{2212}'
            | '\u{3c0}' | '\u{221a}' => Some(c),
            _ => None,
        })
        .take(256)
        .collect()
}

/// Plain text of a value to put back into an expression (`−` for minus).
fn value_text(v: &Decimal) -> String {
    v.to_text(DISPLAY_DIGITS).replace('-', "\u{2212}")
}

impl Calc {
    fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> Calc {
        let _ = cx;
        let mut c = Calc {
            display: WidgetId::NONE,
            keypad: WidgetId::NONE,
            tape: WidgetId::NONE,
            tape_panel: WidgetId::NONE,
            tape_empty: WidgetId::NONE,
            expr: Vec::new(),
            caret: 0,
            shown: Shown::Editing,
            preview: None,
            ans: Decimal::ZERO,
            sci: false,
            angle: Angle::Degrees,
            history_wanted: true,
            recall: None,
            layout: Layout { keys: Vec::new() },
            hover: None,
            pressed: None,
            flash: None,
            toast: None,
        };
        ui.build(|b| {
            b.column().fill().children(|b| {
                b.row()
                    .insets(Insets::xy(12, 8))
                    .spacing(6)
                    .style(PanelStyle::Toolbar)
                    .children(|b| {
                        b.segmented(&["Standard", "Scientific"], 0)
                            .on_select(Msg::Mode);
                        b.spacer();
                        b.icon_button(Icon::Copy)
                            .flat()
                            .tooltip("Copy result (Ctrl+C)")
                            .on_click(Msg::Copy);
                        b.icon_button(Icon::Clock)
                            .flat()
                            .tooltip("Show or hide the history")
                            .on_click(Msg::ToggleHistory);
                    });
                b.row().fill().align_items(Align::Stretch).children(|b| {
                    b.column()
                        .fill()
                        .insets(Insets::new(14, 8, 14, 14))
                        .spacing(10)
                        .children(|b| {
                            b.canvas(Color::TRANSPARENT)
                                .height(112)
                                .focusable()
                                .cursor(CursorShape::Text)
                                .on_event(Msg::Display)
                                .bind(&mut c.display);
                            b.canvas(Color::TRANSPARENT)
                                .fill()
                                .on_event(Msg::Keypad)
                                .bind(&mut c.keypad);
                        });
                    b.column()
                        .width(250)
                        .style(PanelStyle::Sidebar)
                        .bind(&mut c.tape_panel)
                        .children(|b| {
                            b.row().insets(Insets::new(16, 12, 8, 6)).children(|b| {
                                b.heading("History").fill();
                                b.button("Clear").flat().on_click(Msg::ClearHistory);
                            });
                            b.label("No calculations yet")
                                .dim()
                                .small()
                                .align(Align::Center)
                                .bind(&mut c.tape_empty);
                            b.list(Tape::default())
                                .transparent()
                                .row_height(52)
                                .fill()
                                .on_select(Msg::HistorySelect)
                                .on_context_menu(Msg::HistoryMenu)
                                .bind(&mut c.tape);
                        });
                });
            });
        });
        ui.focus(c.display);
        c
    }

    // ---- expression editing ---------------------------------------------------------------

    fn text(&self) -> String {
        self.expr.iter().collect()
    }

    /// Leaves the "showing a result" state before an edit; `continues` says whether the
    /// edit continues the result (an operator) or starts afresh (a digit).
    fn begin_edit(&mut self, continues: bool) {
        if let Shown::Result(v) = self.shown {
            self.expr.clear();
            if continues {
                // The full value when it is short, `Ans` when display rounding would lose digits.
                let full = v.to_text(calc::PRECISION);
                let t = if full == v.to_text(DISPLAY_DIGITS) {
                    full.replace('-', "\u{2212}")
                } else {
                    String::from("Ans")
                };
                self.expr.extend(t.chars());
            }
            self.caret = self.expr.len();
        }
        self.shown = Shown::Editing;
        self.recall = None;
    }

    fn insert(&mut self, s: &str) {
        let first = s.chars().next().unwrap_or(' ');
        let continues = matches!(
            first,
            '+' | '\u{2212}' | '\u{d7}' | '\u{f7}' | '^' | '%' | '!'
        );
        self.begin_edit(continues);
        for ch in s.chars() {
            if self.expr.len() >= 256 {
                break;
            }
            self.expr.insert(self.caret, ch);
            self.caret += 1;
        }
    }

    fn paren(&mut self) {
        if matches!(self.shown, Shown::Result(_)) {
            self.insert("(");
            return;
        }
        let before = &self.expr[..self.caret];
        let open = before.iter().filter(|&&c| c == '(').count();
        let close = before.iter().filter(|&&c| c == ')').count();
        let prev = before.last().copied();
        if open > close && prev.is_some_and(is_operand_end) {
            self.insert(")");
        } else {
            self.insert("(");
        }
    }

    fn backspace(&mut self) {
        if matches!(self.shown, Shown::Result(_) | Shown::Error(_)) {
            // Back to editing the expression that produced it.
            self.shown = Shown::Editing;
            self.caret = self.caret.min(self.expr.len());
            return;
        }
        if self.caret == 0 {
            return;
        }
        // A function name and its parenthesis go together.
        let mut n = 1;
        if self.expr[self.caret - 1] == '(' {
            let mut k = self.caret - 1;
            while k > 0 && self.expr[k - 1].is_ascii_alphabetic() {
                k -= 1;
            }
            n = self.caret - k;
        }
        self.expr.drain(self.caret - n..self.caret);
        self.caret -= n;
    }

    fn delete(&mut self) {
        if self.shown == Shown::Editing && self.caret < self.expr.len() {
            self.expr.remove(self.caret);
        }
    }

    fn clear(&mut self) {
        self.expr.clear();
        self.caret = 0;
        self.shown = Shown::Editing;
        self.recall = None;
    }

    fn equals(&mut self, ui: &mut Ui<Msg>) {
        if self.shown != Shown::Editing || self.expr.is_empty() {
            return;
        }
        let text = self.text();
        match evaluate(&text, self.ans, self.angle) {
            Ok(v) => {
                let result = display_text(&v);
                println!("calc: {} = {}", text, result);
                self.ans = v;
                self.shown = Shown::Result(v);
                let entry = Entry {
                    expr: text,
                    result,
                    value: v,
                };
                if let Some(t) = ui.list_model_mut::<Tape>(self.tape) {
                    t.items.insert(0, entry);
                    t.items.truncate(200);
                }
                ui.set_visible(self.tape_empty, false);
            }
            Err(Error::Syntax(Syntax::Empty)) => {}
            Err(e) => {
                println!("calc: {} = error: {}", text, e.message());
                self.shown = Shown::Error(e);
            }
        }
    }

    fn recall(&mut self, ui: &Ui<Msg>, older: bool) {
        let t = ui
            .list_model::<Tape>(self.tape)
            .map_or(0, |t| t.items.len());
        if t == 0 {
            return;
        }
        let next = match (self.recall, older) {
            (None, true) => Some(0),
            (None, false) => return,
            (Some(i), true) => Some((i + 1).min(t - 1)),
            (Some(0), false) => None,
            (Some(i), false) => Some(i - 1),
        };
        let e = next.and_then(|i| self.entry(ui, i));
        self.expr = e.map_or(Vec::new(), |e| e.expr.chars().collect());
        self.caret = self.expr.len();
        self.shown = Shown::Editing;
        self.recall = next;
    }

    fn update_preview(&mut self) {
        self.preview = None;
        if self.shown != Shown::Editing {
            return;
        }
        // A lone number previews nothing (the line would just repeat it).
        if Decimal::parse(&self.text().replace('\u{2212}', "-")).is_ok() {
            return;
        }
        self.preview = evaluate(&self.text(), self.ans, self.angle).ok();
    }

    /// The value Ctrl+C copies: the result, else the preview, else the expression.
    fn copy_text(&self) -> String {
        match self.shown {
            Shown::Result(v) => v.to_text(DISPLAY_DIGITS),
            _ => match self.preview {
                Some(v) => v.to_text(DISPLAY_DIGITS),
                None => self.text(),
            },
        }
    }

    fn act(&mut self, ui: &mut Ui<Msg>, a: Act) {
        match a {
            Act::Ins(s) => self.insert(s),
            Act::Paren => self.paren(),
            Act::Clear => self.clear(),
            Act::Back => self.backspace(),
            Act::Equals => self.equals(ui),
            Act::AngleToggle => {
                self.angle = if self.angle == Angle::Degrees {
                    Angle::Radians
                } else {
                    Angle::Degrees
                };
                self.redraw_keypad(ui);
            }
        }
        self.changed(ui);
    }

    /// Flashes the keypad key bound to `a` (keyboard feedback).
    fn flash(&mut self, ui: &mut Ui<Msg>, a: Act) {
        let Some(k) = self.layout.find(a) else { return };
        let old = self.flash.replace(k);
        if let Some(o) = old {
            self.redraw_key(ui, o);
        }
        self.redraw_key(ui, k);
        ui.after(110, Msg::Unflash);
    }

    fn changed(&mut self, ui: &mut Ui<Msg>) {
        self.update_preview();
        self.redraw_display(ui);
    }

    fn display_key(&mut self, ui: &mut Ui<Msg>, key: Key, mods: Modifiers) {
        let shortcut = mods.ctrl || mods.logo;
        match key {
            Key::Enter => {
                self.flash(ui, Act::Equals);
                self.equals(ui);
            }
            Key::Backspace => {
                self.flash(ui, Act::Back);
                self.backspace();
            }
            Key::Delete => self.delete(),
            Key::Escape => {
                self.flash(ui, Act::Clear);
                self.clear();
            }
            Key::Left | Key::Right | Key::Home | Key::End => {
                if self.shown != Shown::Editing {
                    self.shown = Shown::Editing;
                }
                self.caret = match key {
                    Key::Left => self.caret.saturating_sub(1),
                    Key::Right => (self.caret + 1).min(self.expr.len()),
                    Key::Home => 0,
                    _ => self.expr.len(),
                };
            }
            Key::Up => self.recall(ui, true),
            Key::Down => self.recall(ui, false),
            Key::Char('c') if shortcut => self.copy(ui),
            Key::Char('v') if shortcut => ui.request(Request::GetClipboard),
            _ => return,
        }
        self.changed(ui);
    }

    fn typed(&mut self, ui: &mut Ui<Msg>, ch: char) {
        let s: &'static str = match ch {
            '=' => {
                self.flash(ui, Act::Equals);
                self.equals(ui);
                self.changed(ui);
                return;
            }
            '0' => "0",
            '1' => "1",
            '2' => "2",
            '3' => "3",
            '4' => "4",
            '5' => "5",
            '6' => "6",
            '7' => "7",
            '8' => "8",
            '9' => "9",
            '.' | ',' => ".",
            '+' => "+",
            '-' | '\u{2212}' => "\u{2212}",
            '*' | '\u{d7}' => "\u{d7}",
            '/' | '\u{f7}' => "\u{f7}",
            '^' => "^",
            '%' => "%",
            '!' => "!",
            '(' => "(",
            ')' => ")",
            c if c.is_ascii_alphabetic() => {
                // Letters spell function and constant names.
                let mut b = [0u8; 4];
                let s = c.encode_utf8(&mut b);
                let owned = String::from(&*s);
                self.insert(&owned);
                self.changed(ui);
                return;
            }
            _ => return,
        };
        let act = if s == "(" || s == ")" {
            Act::Paren
        } else {
            Act::Ins(s)
        };
        if s != "(" && s != ")" {
            self.flash(ui, act);
        }
        self.insert(s);
        self.changed(ui);
    }

    fn copy(&mut self, ui: &mut Ui<Msg>) {
        let t = self.copy_text();
        if t.is_empty() {
            return;
        }
        ui.request(Request::SetClipboard(t));
        self.toast = Some("Copied");
        ui.after(1500, Msg::HideToast);
        self.redraw_display(ui);
    }

    // ---- painting ---------------------------------------------------------------------------

    fn redraw_display(&mut self, ui: &mut Ui<Msg>) {
        let focused = ui.focused() == Some(self.display);
        let expr: String = self.text();
        let caret_chars = self.caret;
        let shown = self.shown;
        let preview = self.preview;
        let sci = self.sci;
        let angle = self.angle;
        let toast = self.toast;
        ui.draw_canvas(self.display, |d| {
            let t = *d.theme;
            let c = t.colors;
            let size = d.size();
            d.canvas.clear(Color::TRANSPARENT);
            let r = Rect::new(0, 0, size.w, size.h);
            d.canvas.fill_rounded_rect(r, t.radius_large, c.surface);
            d.canvas
                .stroke_rounded_rect(r, t.radius_large, t.line() as f32, c.border);
            let (px, pxf) = (|v: i32| t.px(v), |v: f32| t.pxf(v));
            let pad = px(16);
            let avail = (size.w - 2 * pad) as f32;
            // Status line: angle unit and transient notes, top left.
            let small = TextStyle::new(t.fonts.ui, t.small_size, c.text_dim);
            let mut x = pad;
            if sci {
                let unit = if angle == Angle::Degrees {
                    "DEG"
                } else {
                    "RAD"
                };
                x += draw_text(&mut d.canvas, d.glyphs, &small, Point::new(x, px(22)), unit) as i32
                    + px(12);
            }
            if let Some(m) = toast {
                draw_text(
                    &mut d.canvas,
                    d.glyphs,
                    &small.with_color(c.accent),
                    Point::new(x, px(22)),
                    m,
                );
            }
            // Expression line.
            let es = (size.h as f32 * 0.19).clamp(pxf(15.0), pxf(22.0));
            let (ecol, etext) = match shown {
                Shown::Result(_) => (c.text_dim, format!("{expr} =")),
                _ => (c.text, expr.clone()),
            };
            let est = TextStyle::new(t.fonts.ui, es, ecol);
            let base = (size.h as f32 * 0.42) as i32;
            let full_w = measure(&est, &etext);
            let caret_x = measure(&est, &etext.chars().take(caret_chars).collect::<String>());
            // Right-aligned when it fits; otherwise scrolled to keep the caret in view.
            let origin = if full_w <= avail {
                pad as f32 + avail - full_w
            } else {
                let o = pad as f32 + avail - full_w;
                let o = o.max(pad as f32 + avail * 0.85 - caret_x);
                o.min(pad as f32)
            };
            let saved = d.canvas.clip();
            d.canvas
                .set_clip(Rect::new(pad - px(2), 0, size.w - 2 * pad + px(4), size.h));
            draw_text(
                &mut d.canvas,
                d.glyphs,
                &est,
                Point::new(origin as i32, base),
                &etext,
            );
            if focused && shown == Shown::Editing {
                let lm = est.line_metrics();
                let cx = round(origin + caret_x);
                let top = base - ceil(lm.ascent);
                d.canvas.fill_rect(
                    Rect::new(cx, top, px(2), ceil(lm.ascent + lm.descent)),
                    c.accent,
                );
            }
            d.canvas.set_clip(saved);
            // Result line: big when it is the answer, dim while previewing, red for errors.
            let rbase = size.h - (size.h as f32 * 0.17) as i32;
            let (text, color, max) = match shown {
                Shown::Result(v) => (display_text(&v), c.text, 46.0),
                Shown::Error(e) => (String::from(e.message()), c.danger, 22.0),
                Shown::Editing => match preview {
                    Some(v) => (display_text(&v), c.text_dim, 32.0),
                    None if expr.is_empty() => (String::from("0"), c.text_dim, 46.0),
                    None => (String::new(), c.text_dim, 32.0),
                },
            };
            let mut rs = (size.h as f32 * 0.42).min(pxf(max));
            let font = if matches!(shown, Shown::Error(_)) {
                t.fonts.ui
            } else {
                t.fonts.light
            };
            let mut st = TextStyle::new(font, rs, color);
            let mut w = measure(&st, &text);
            while w > avail && rs > pxf(14.0) {
                rs -= pxf(2.0);
                st = TextStyle::new(font, rs, color);
                w = measure(&st, &text);
            }
            draw_text(
                &mut d.canvas,
                d.glyphs,
                &st,
                Point::new(pad + (avail - w).max(0.0) as i32, rbase),
                &text,
            );
        });
    }

    fn redraw_keypad(&mut self, ui: &mut Ui<Msg>) {
        let rect = ui.rect(self.keypad);
        self.layout = Layout::new(rect.size(), self.sci, ui.px(GAP));
        let (hover, pressed, flash, angle) = (self.hover, self.pressed, self.flash, self.angle);
        let keys = &self.layout.keys;
        ui.draw_canvas(self.keypad, |d| {
            d.canvas.clear(Color::TRANSPARENT);
            for (i, (def, r)) in keys.iter().enumerate() {
                let st = KeyState {
                    hover: hover == Some(i),
                    pressed: pressed == Some(i) || flash == Some(i),
                };
                paint_key(d, def, *r, st, angle);
            }
        });
    }

    fn redraw_key(&mut self, ui: &mut Ui<Msg>, i: usize) {
        let Some(&(def, r)) = self.layout.keys.get(i) else {
            return;
        };
        let st = KeyState {
            hover: self.hover == Some(i),
            pressed: self.pressed == Some(i) || self.flash == Some(i),
        };
        let angle = self.angle;
        ui.draw_canvas_in(self.keypad, r, |d| {
            d.canvas.clear(Color::TRANSPARENT);
            paint_key(d, &def, r, st, angle);
        });
    }

    fn keypad_event(&mut self, ui: &mut Ui<Msg>, e: CanvasEvent) {
        match e {
            CanvasEvent::Resized(_) => {
                self.fit_history(ui);
                self.redraw_keypad(ui);
            }
            CanvasEvent::PointerMove { pos, dragging } => {
                let h = if dragging {
                    self.pressed
                        .filter(|&p| self.layout.keys[p].1.contains(pos))
                } else {
                    self.layout.at(pos)
                };
                if h != self.hover {
                    let old = core::mem::replace(&mut self.hover, h);
                    old.into_iter()
                        .chain(h)
                        .for_each(|k| self.redraw_key(ui, k));
                }
            }
            CanvasEvent::PointerLeave => {
                if let Some(old) = self.hover.take() {
                    self.redraw_key(ui, old);
                }
            }
            CanvasEvent::PointerDown {
                pos,
                button: MouseButton::Left,
                ..
            } => {
                self.pressed = self.layout.at(pos);
                if let Some(k) = self.pressed {
                    self.redraw_key(ui, k);
                }
                ui.focus(self.display);
            }
            CanvasEvent::PointerUp { pos, .. } => {
                if let Some(k) = self.pressed.take() {
                    self.redraw_key(ui, k);
                    if self.layout.keys[k].1.contains(pos) {
                        let act = self.layout.keys[k].0.act;
                        self.act(ui, act);
                        if act == Act::AngleToggle {
                            self.redraw_key(ui, k);
                        }
                    }
                }
                ui.focus(self.display);
                self.redraw_display(ui);
            }
            _ => {}
        }
    }

    /// History beside the keypad when there is room and the user wants it.
    fn fit_history(&mut self, ui: &mut Ui<Msg>) {
        let room = ui.scale().logical(ui.size().w) >= if self.sci { 700 } else { 540 };
        let show = self.history_wanted && room;
        if ui.is_visible(self.tape_panel) != show {
            ui.set_visible(self.tape_panel, show);
        }
    }

    fn entry(&self, ui: &Ui<Msg>, i: usize) -> Option<Entry> {
        ui.list_model::<Tape>(self.tape)?.items.get(i).cloned()
    }
}

#[derive(Clone, Copy)]
struct KeyState {
    hover: bool,
    pressed: bool,
}

fn paint_key(d: &mut CanvasDraw<'_>, def: &KeyDef, r: Rect, s: KeyState, angle: Angle) {
    let t = *d.theme;
    let c = t.colors;
    let (base, hover, pressed, fg) = match def.look {
        Look::Digit => (c.surface, c.control, c.control_hover, c.text),
        Look::Op => (c.control, c.control_hover, c.control_pressed, c.accent),
        Look::Func => (c.control, c.control_hover, c.control_pressed, c.text),
        Look::Clear => (c.control, c.control_hover, c.control_pressed, c.danger),
        Look::Equals => (c.accent, c.accent_hover, c.accent_pressed, c.on_accent),
    };
    let bg = if s.pressed {
        pressed
    } else if s.hover {
        hover
    } else {
        base
    };
    let pxf = |v: f32| t.pxf(v);
    d.canvas.fill_rounded_rect(r, t.radius + pxf(2.0), bg);
    if def.look == Look::Digit && !s.pressed && !s.hover {
        d.canvas
            .stroke_rounded_rect(r, t.radius + pxf(2.0), t.line() as f32, c.border);
    }
    let size = (r.h as f32 * 0.36)
        .min(r.w as f32 * 0.32)
        .clamp(pxf(13.0), pxf(26.0));
    let size = match def.look {
        Look::Func => (size * 0.8).max(pxf(12.0)),
        // Lato's operator glyphs are small next to its digits.
        Look::Op | Look::Equals
            if matches!(def.label, "\u{f7}" | "\u{d7}" | "\u{2212}" | "+" | "=") =>
        {
            size * 1.25
        }
        _ => size,
    };
    if def.act == Act::Back {
        paint_backspace(d, r, size, fg, t.pxf(1.4));
        return;
    }
    let label = match def.act {
        Act::AngleToggle if angle == Angle::Radians => "rad",
        _ => def.label,
    };
    let st = TextStyle::new(t.fonts.ui, size, fg);
    let sup = TextStyle::new(t.fonts.ui, size * 0.62, fg);
    let w = measure(&st, label)
        + if def.sup.is_empty() {
            0.0
        } else {
            measure(&sup, def.sup) + pxf(1.0)
        };
    let lm = st.line_metrics();
    let base = r.y + round(r.h as f32 * 0.5 + lm.ascent * 0.36);
    let x = r.x + round((r.w as f32 - w) * 0.5);
    let adv = draw_text(&mut d.canvas, d.glyphs, &st, Point::new(x, base), label);
    if !def.sup.is_empty() {
        let sb = base - (size * 0.42) as i32;
        draw_text(
            &mut d.canvas,
            d.glyphs,
            &sup,
            Point::new(x + adv as i32 + t.px(1), sb),
            def.sup,
        );
    }
}

/// A backspace key glyph: a left-pointing tag with a cross.
fn paint_backspace(d: &mut CanvasDraw<'_>, r: Rect, size: f32, color: Color, min_lw: f32) {
    let (cx, cy) = (r.x as f32 + r.w as f32 * 0.5, r.y as f32 + r.h as f32 * 0.5);
    let w = size * 1.15;
    let h = size * 0.78;
    let (l, rt, top, bot) = (cx - w * 0.5, cx + w * 0.5, cy - h * 0.5, cy + h * 0.5);
    let mut p = Path::new();
    p.move_to(l, cy)
        .line_to(l + h * 0.5, top)
        .line_to(rt, top)
        .line_to(rt, bot)
        .line_to(l + h * 0.5, bot)
        .close();
    let lw = (size / 13.0).max(min_lw);
    d.canvas.stroke_path(&p, lw, color);
    let (xc, xs) = (cx + h * 0.22, h * 0.2);
    d.canvas.draw_line(
        PointF::new(xc - xs, cy - xs),
        PointF::new(xc + xs, cy + xs),
        lw,
        color,
    );
    d.canvas.draw_line(
        PointF::new(xc - xs, cy + xs),
        PointF::new(xc + xs, cy - xs),
        lw,
        color,
    );
}

impl App for Calc {
    type Msg = Msg;

    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Display(e) => match e {
                CanvasEvent::Resized(_) | CanvasEvent::Focus(_) => self.redraw_display(ui),
                CanvasEvent::KeyDown { key, mods } => self.display_key(ui, key, mods),
                CanvasEvent::Text(ch) => self.typed(ui, ch),
                CanvasEvent::Paste(s) => {
                    let chars = sanitize(&s);
                    let text: String = chars.iter().collect();
                    if !text.is_empty() {
                        self.insert(&text);
                        self.changed(ui);
                    }
                }
                CanvasEvent::PointerDown { .. } => ui.focus(self.display),
                _ => {}
            },
            Msg::Keypad(e) => self.keypad_event(ui, e),
            Msg::Mode(i) => {
                self.sci = i == 1;
                self.fit_history(ui);
                self.redraw_keypad(ui);
                self.redraw_display(ui);
                ui.focus(self.display);
            }
            Msg::Copy => {
                self.copy(ui);
                ui.focus(self.display);
            }
            Msg::ToggleHistory => {
                self.history_wanted = !self.history_wanted;
                self.fit_history(ui);
                ui.focus(self.display);
            }
            Msg::HistorySelect(i) => {
                ui.set_selected(self.tape, None);
                if let Some(e) = self.entry(ui, i) {
                    self.use_value(ui, &e.value);
                }
            }
            Msg::HistoryMenu(i) => {
                let at = ui.pointer().unwrap_or_default();
                ui.popup_menu(
                    at,
                    vec![
                        MenuItem::new("Use result", Msg::UseResult(i)),
                        MenuItem::new("Edit expression", Msg::UseExpr(i)).icon(Icon::Edit),
                        MenuItem::new("Copy result", Msg::CopyEntry(i)).icon(Icon::Copy),
                        MenuItem::separator(),
                        MenuItem::new("Clear history", Msg::ClearHistory)
                            .icon(Icon::Trash)
                            .danger(),
                    ],
                    None,
                );
            }
            Msg::UseResult(i) => {
                if let Some(e) = self.entry(ui, i) {
                    self.use_value(ui, &e.value);
                }
            }
            Msg::UseExpr(i) => {
                if let Some(e) = self.entry(ui, i) {
                    self.expr = e.expr.chars().collect();
                    self.caret = self.expr.len();
                    self.shown = Shown::Editing;
                    self.changed(ui);
                }
                ui.set_selected(self.tape, None);
                ui.focus(self.display);
            }
            Msg::CopyEntry(i) => {
                if let Some(e) = self.entry(ui, i) {
                    ui.request(Request::SetClipboard(e.value.to_text(DISPLAY_DIGITS)));
                }
                ui.set_selected(self.tape, None);
                ui.focus(self.display);
            }
            Msg::ClearHistory => {
                if let Some(t) = ui.list_model_mut::<Tape>(self.tape) {
                    t.items.clear();
                }
                ui.set_visible(self.tape_empty, true);
                ui.focus(self.display);
            }
            Msg::Unflash => {
                if let Some(k) = self.flash.take() {
                    self.redraw_key(ui, k);
                }
            }
            Msg::HideToast => {
                self.toast = None;
                self.redraw_display(ui);
            }
        }
    }
}

impl Calc {
    /// Puts a history value into the expression (replacing a shown result).
    fn use_value(&mut self, ui: &mut Ui<Msg>, v: &Decimal) {
        let mut t = value_text(v);
        if v.is_negative() && self.shown == Shown::Editing && !self.expr.is_empty() {
            t = format!("({t})");
        }
        if self.shown != Shown::Editing {
            self.clear();
        }
        // After a number, the value multiplies implicitly — make it explicit.
        if self.caret > 0 && self.expr[self.caret - 1].is_ascii_digit() {
            self.insert("\u{d7}");
        }
        self.insert(&t);
        self.changed(ui);
        ui.focus(self.display);
    }
}

fn main() -> i32 {
    vibe_app::run(
        WindowOptions::new("Calculator", 620, 470)
            .app("Calculator", Icon::Calculator)
            .min_size(300, 400),
        Calc::new,
    )
}
