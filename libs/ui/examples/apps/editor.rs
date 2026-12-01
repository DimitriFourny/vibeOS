//! "Editor": a full-window text area as a code editor uses it — plain frame, line numbers,
//! current-line tint, Tab indentation, search highlights, wrap on/off with horizontal
//! scrolling, zoom, read-only, shortcuts through `Ui::on_key` and a modal dialog.

#![allow(dead_code)]

use vibe_ui::*;

#[derive(Clone, Debug)]
pub enum Msg {
    Changed,
    Cursor,
    Context,
    Wrap,
    Numbers,
    ReadOnly,
    Zoom(i32),
    Find,
    Next,
    Escape,
    Dialog,
    DialogOk,
    DialogCancel,
}

pub struct Editor {
    pub area: WidgetId,
    pub status: WidgetId,
    pub dialog_field: WidgetId,
    pub needle: &'static str,
    pub matches: Vec<core::ops::Range<usize>>,
    pub current: usize,
    pub changes: usize,
    pub dialogs: usize,
    pub buttons: [WidgetId; 6],
}

pub fn sample() -> String {
    let mut s = String::from("fn main() {\n    let greeting = \"Hello, vibeOS\";\n    println!(\"{greeting}\");\n}\n\n");
    for i in 0..40 {
        s.push_str(&format!("line {i:02}: the quick brown fox jumps over the lazy dog, again and again\n"));
    }
    // One very long line (drawn from its first visible character without wrap).
    for i in 0..120 {
        s.push_str(&format!("segment{i} "));
    }
    s.push_str("\n\tTabbed line\nÜnïcödé — 😀 done\n");
    s
}

impl Editor {
    pub fn new(ui: &mut Ui<Msg>) -> Editor {
        let mut e = Editor {
            area: WidgetId::NONE,
            status: WidgetId::NONE,
            dialog_field: WidgetId::NONE,
            needle: "the",
            matches: Vec::new(),
            current: 0,
            changes: 0,
            dialogs: 0,
            buttons: [WidgetId::NONE; 6],
        };
        let mut bt = [WidgetId::NONE; 6];
        let opts = TextAreaOptions { line_numbers: true, highlight_line: true, tab_indents: true, plain: true, ..TextAreaOptions::default() };
        ui.build(|b| {
            b.column().fill().children(|b| {
                b.row().insets(Insets::xy(8, 4)).spacing(4).style(PanelStyle::Toolbar).children(|b| {
                    b.button("Wrap").flat().on_click(Msg::Wrap).bind(&mut bt[0]);
                    b.button("Numbers").flat().on_click(Msg::Numbers).bind(&mut bt[1]);
                    b.button("Read-only").flat().on_click(Msg::ReadOnly).bind(&mut bt[2]);
                    b.spacer().fill();
                    b.icon_button(Icon::Minus).flat().on_click(Msg::Zoom(-1)).bind(&mut bt[3]);
                    b.icon_button(Icon::Plus).flat().on_click(Msg::Zoom(1)).bind(&mut bt[4]);
                    b.button("Dialog…").on_click(Msg::Dialog).bind(&mut bt[5]);
                });
                b.text_area("")
                    .mono()
                    .options(opts)
                    .fill()
                    .on_change(Msg::Changed)
                    .on_select(|_| Msg::Cursor)
                    .on_context_menu(|_| Msg::Context)
                    .bind(&mut e.area);
                b.row().insets(Insets::xy(12, 4)).style(PanelStyle::StatusBar).children(|b| {
                    b.label("").small().dim().fill().bind(&mut e.status);
                });
            });
        });
        e.buttons = bt;
        ui.load_text(e.area, sample());
        ui.focus(e.area);
        ui.on_key(|k, m, _| match k {
            Key::Char('f') if m.ctrl => Some(Msg::Find),
            Key::F(3) => Some(Msg::Next),
            Key::Escape => Some(Msg::Escape),
            _ => None,
        });
        e.status(ui);
        e
    }

    fn status(&self, ui: &mut Ui<Msg>) {
        let p = ui.text_position(self.area);
        ui.set_text(self.status, &format!("Ln {}, Col {} · {} lines · {} selected", p.line + 1, p.column + 1, p.lines, p.selected_chars));
    }
}

impl App for Editor {
    type Msg = Msg;
    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Changed => {
                self.changes += 1;
                self.status(ui);
            }
            Msg::Cursor => self.status(ui),
            Msg::Context => {
                let at = ui.pointer().unwrap_or_default();
                ui.popup_menu(at, vec![MenuItem::new("Find", Msg::Find), MenuItem::new("Wrap", Msg::Wrap)], None);
            }
            Msg::Wrap | Msg::Numbers | Msg::ReadOnly => {
                let mut o = ui.text_options(self.area);
                match msg {
                    Msg::Wrap => o.wrap = !o.wrap,
                    Msg::Numbers => o.line_numbers = !o.line_numbers,
                    _ => o.read_only = !o.read_only,
                }
                ui.set_text_options(self.area, o);
            }
            Msg::Zoom(d) => {
                let mut o = ui.text_options(self.area);
                let s = o.font_size.unwrap_or(ui.theme().mono_size) + 2.0 * d as f32;
                o.font_size = Some(s.clamp(8.0, 40.0));
                ui.set_text_options(self.area, o);
            }
            Msg::Find => {
                let t = ui.text(self.area);
                self.matches = t.match_indices(self.needle).map(|(i, m)| i..i + m.len()).collect();
                self.current = 0;
                ui.set_highlights(self.area, &self.matches, Some(0));
            }
            Msg::Next => {
                if !self.matches.is_empty() {
                    self.current = (self.current + 1) % self.matches.len();
                    let r = self.matches[self.current].clone();
                    ui.select_text(self.area, r);
                    ui.set_highlights(self.area, &self.matches, Some(self.current));
                }
            }
            Msg::Escape => {
                self.matches.clear();
                ui.set_highlights(self.area, &[], None);
            }
            Msg::Dialog => {
                self.dialogs += 1;
                let mut field = WidgetId::NONE;
                ui.open_modal(|b| {
                    b.card().width(320).padding(18).spacing(12).children(|b| {
                        b.heading("Go to line");
                        b.text_field("12").bind(&mut field);
                        b.row().spacing(8).children(|b| {
                            b.spacer();
                            b.button("Cancel").cancel_button().on_click(Msg::DialogCancel);
                            b.button("Go").primary().default_button().on_click(Msg::DialogOk);
                        });
                    });
                });
                self.dialog_field = field;
                ui.focus(field);
            }
            Msg::DialogOk => {
                let n: usize = ui.text(self.dialog_field).trim().parse().unwrap_or(1);
                ui.close_modal();
                let off = ui.line_offset(self.area, n.saturating_sub(1));
                ui.select_text(self.area, off..off);
            }
            Msg::DialogCancel => ui.close_modal(),
        }
    }
}

pub fn script(h: &mut crate::harness::Harness<Editor>) {
    let area = h.app.area;
    let r = h.ui.rect(area);
    h.frame("initial");
    // Type at the end of line 2, with auto-indent on Enter.
    h.click(Point::new(r.x + 400, r.y + 26));
    h.key(Key::End);
    h.key(Key::Enter);
    h.type_text("let answer = 42;");
    h.frame("typed");
    // Smart Home toggles between the first non-blank and column 0.
    h.key(Key::Home);
    h.type_text("[");
    h.key(Key::Home);
    h.key(Key::Home);
    h.type_text("]");
    // Select three lines with Shift+Down and indent / outdent them.
    h.key(Key::Down);
    h.key_mods(Key::Down, Modifiers::SHIFT);
    h.key_mods(Key::Down, Modifiers::SHIFT);
    h.key(Key::Tab);
    h.frame("indented");
    h.key_mods(Key::Tab, Modifiers::SHIFT);
    h.key_mods(Key::Tab, Modifiers::SHIFT);
    h.frame("outdented");
    // Undo / redo.
    h.key_mods(Key::Char('z'), Modifiers::CTRL);
    h.key_mods(Key::Char('z'), Modifiers::CTRL);
    h.key_mods(Key::Char('z'), Modifiers::CTRL_SHIFT);
    // Double and triple click.
    h.double_click(Point::new(r.x + 160, r.y + 140));
    h.frame("word");
    h.click(Point::new(r.x + 160, r.y + 140));
    h.now += 30;
    h.event(Event::PointerDown { pos: Point::new(r.x + 160, r.y + 140), button: MouseButton::Left, mods: Modifiers::NONE });
    h.release(Point::new(r.x + 160, r.y + 140), MouseButton::Left);
    h.frame("line");
    // Drag below the bottom edge: autoscroll while held.
    h.press(Point::new(r.x + 120, r.y + 100), MouseButton::Left);
    h.move_to(Point::new(r.x + 300, r.bottom() + 40));
    h.wait(300);
    h.frame("autoscroll");
    h.release(Point::new(r.x + 300, r.bottom() + 40), MouseButton::Left);
    // Search highlights, stepping through them.
    h.key_mods(Key::Char('f'), Modifiers::CTRL);
    h.key(Key::F(3));
    h.key(Key::F(3));
    h.frame("highlights");
    // Typing inside a highlighted line keeps the other highlights in place.
    h.type_text("THE");
    h.key(Key::Escape);
    // Wrap off: horizontal scrolling, the long line, End on it.
    let [wrap, numbers, ro, minus, plus, dialog] = h.app.buttons;
    h.click_id(wrap);
    h.click(Point::new(r.x + 300, r.y + 100));
    h.key_mods(Key::End, Modifiers::CTRL);
    h.key(Key::Up);
    h.key(Key::Up);
    h.key(Key::Up);
    h.key(Key::End);
    h.frame("nowrap-end");
    h.event(Event::Scroll { pos: Point::new(r.x + 200, r.y + 200), dx: -300, dy: 0 });
    h.event(Event::Scroll { pos: Point::new(r.x + 200, r.y + 200), dx: 0, dy: -400 });
    h.frame("hscroll");
    h.click_id(wrap);
    // Zoom in and out, line numbers off and on.
    h.click_id(plus);
    h.click_id(plus);
    h.frame("zoomed");
    h.click_id(numbers);
    h.frame("no-numbers");
    h.click_id(numbers);
    h.click_id(minus);
    // Read-only: typing changes nothing.
    h.click_id(ro);
    let before = h.ui.text(area).to_string();
    h.click(Point::new(r.x + 200, r.y + 60));
    h.type_text("nope");
    h.key(Key::Backspace);
    assert_eq!(h.ui.text(area), before, "read-only text changed");
    h.click_id(ro);
    // A dialog over everything: Tab cycles inside it, Escape cancels, Enter accepts.
    h.click_id(dialog);
    h.frame("dialog");
    h.key(Key::Tab);
    h.key(Key::Tab);
    h.key(Key::Escape);
    assert!(!h.ui.modal_open());
    h.click_id(dialog);
    // Clicks outside the dialog do not reach the editor.
    let t = h.ui.text(area).to_string();
    h.click(Point::new(r.x + 20, r.bottom() - 20));
    h.type_text("zz");
    assert!(h.ui.modal_open() && h.ui.text(area) == t);
    // (The backdrop click kept the dialog's focus: "zz" went into its field.)
    assert_eq!(h.ui.text(h.app.dialog_field), "12zz");
    h.ui.set_text(h.app.dialog_field, "12");
    h.click_id(h.app.dialog_field);
    h.key(Key::Enter);
    assert!(!h.ui.modal_open());
    assert_eq!(h.ui.text_position(area).line, 11);
    h.frame("after-dialog");
    // A short document: damage below the last row must not reach past it. (The dialog gave
    // the focus back to its button: click into the text first.)
    h.click(Point::new(r.x + 300, r.y + 100));
    h.key_mods(Key::Char('a'), Modifiers::CTRL);
    h.type_text("x");
    for _ in 0..4 {
        h.key(Key::Enter);
    }
    h.key(Key::Backspace);
    h.key_mods(Key::Char('a'), Modifiers::CTRL);
    h.key(Key::Delete);
    h.frame("short");
    assert_eq!(h.ui.text(area), "");
    // The desktop switches theme while the editor is open: everything follows.
    let dark = !h.ui.theme().dark;
    let fonts = h.ui.theme().fonts;
    h.ui.set_theme(if dark { Theme::dark(fonts) } else { Theme::light(fonts) });
    h.event(Event::Tick);
    h.type_text("theme switched");
    h.frame("theme-switched");
}
