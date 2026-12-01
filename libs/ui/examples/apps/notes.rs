//! "Notes": a list of notes with custom two-line rows, a title field and a multi-line
//! editor with a word count.

#![allow(dead_code)]

use vibe_gfx::{draw_text_elided, Point, Rect};
use vibe_ui::*;

#[derive(Clone, Debug)]
pub enum Msg {
    Pick(usize),
    Title,
    Body,
    New,
    Delete,
    Mono(bool),
}

pub struct Note {
    pub title: String,
    pub body: String,
    pub date: &'static str,
}

pub struct NoteList {
    pub notes: Vec<Note>,
}

impl ListModel for NoteList {
    fn len(&self) -> usize {
        self.notes.len()
    }
    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        row.cell(&self.notes[index].title);
    }
    /// Two-line rows: bold-ish title and a dim preview of the body, date on the right.
    fn paint_row(&self, index: usize, cx: &mut RowPaint<'_, '_>) -> bool {
        let n = &self.notes[index];
        let t = cx.theme;
        let r = cx.rect;
        let x = r.x + 16;
        let title = TextRole::Body.style(t, t.colors.text);
        let small = TextRole::Small.style(t, t.colors.text_dim);
        let date_w = vibe_gfx::measure(&small, n.date) as i32;
        let b1 = r.y + 22;
        let b2 = r.y + 41;
        let title_text = if n.title.is_empty() { "Untitled" } else { &n.title };
        draw_text_elided(cx.canvas, cx.glyphs, &title, Point::new(x, b1), title_text, (r.w - 32 - date_w - 8) as f32);
        vibe_gfx::draw_text(cx.canvas, cx.glyphs, &small, Point::new(r.right() - 14 - date_w, b1), n.date);
        let preview = n.body.lines().find(|l| !l.trim().is_empty()).unwrap_or("No additional text");
        draw_text_elided(cx.canvas, cx.glyphs, &small, Point::new(x, b2), preview, (r.w - 30) as f32);
        // Hairline between rows.
        cx.canvas.fill_rect(Rect::new(x, r.bottom() - 1, r.w - x + r.x - 12, 1), t.colors.border);
        true
    }
}

pub struct Notes {
    pub list: WidgetId,
    pub title: WidgetId,
    pub body: WidgetId,
    pub words: WidgetId,
    pub current: usize,
}

fn words(s: &str) -> usize {
    s.split_whitespace().count()
}

pub fn sample_notes() -> Vec<Note> {
    vec![
        Note {
            title: "Groceries".into(),
            body: "Oat milk\nCoffee beans (light roast)\nTomatoes, basil\nSourdough".into(),
            date: "09:41",
        },
        Note {
            title: "vibeOS ideas".into(),
            body: "Compositor: damage-tracked, one blit per window.\n\nToolkit: retained tree, messages, no rebuilds. Keep the idle path at zero work and zero wake-ups — a window that does nothing should cost nothing.\n\nNext: virtio-sound, a terminal, a tiny file manager.".into(),
            date: "Yesterday",
        },
        Note { title: "Books to read".into(), body: "The Soul of a New Machine\nA Philosophy of Software Design".into(), date: "Mon" },
        Note { title: "Bike service".into(), body: "Chain, brake pads, check the rear hub.".into(), date: "Nov 21" },
        Note { title: "Quotes".into(), body: "“Simplicity is prerequisite for reliability.” — Dijkstra".into(), date: "Nov 3" },
    ]
}

impl Notes {
    pub fn new(ui: &mut Ui<Msg>) -> Notes {
        let mut s = Notes { list: WidgetId::NONE, title: WidgetId::NONE, body: WidgetId::NONE, words: WidgetId::NONE, current: 0 };
        ui.set_title("Notes");
        let notes = sample_notes();
        let first_title = notes[0].title.clone();
        let first_body = notes[0].body.clone();
        ui.build(|b| {
            b.row().fill().align_items(Align::Stretch).children(|b| {
                b.column().width(250).style(PanelStyle::Sidebar).children(|b| {
                    b.row().insets(Insets::new(16, 12, 10, 12)).spacing(4).children(|b| {
                        b.heading("Notes").fill();
                        b.icon_button(Icon::Plus).on_click(Msg::New).tooltip("New note");
                    });
                    b.separator();
                    b.list(NoteList { notes }).row_height(56).fill().on_select(Msg::Pick).bind(&mut s.list);
                });
                b.column().fill().children(|b| {
                    b.row().insets(Insets::new(20, 12, 12, 12)).spacing(6).children(|b| {
                        b.text_field(&first_title).placeholder("Title").fill().on_change(Msg::Title).bind(&mut s.title);
                        b.icon_button(Icon::Trash).on_click(Msg::Delete).tooltip("Delete note");
                    });
                    b.column().insets(Insets::new(20, 0, 20, 0)).fill().children(|b| {
                        b.text_area(&first_body).placeholder("Start writing…").fill().on_change(Msg::Body).bind(&mut s.body);
                    });
                    b.row().insets(Insets::new(20, 10, 20, 12)).spacing(10).children(|b| {
                        b.label(&format!("{} words", words(&first_body))).small().dim().fill().bind(&mut s.words);
                        b.switch(false).text("Monospace").on_toggle(Msg::Mono);
                    });
                });
            });
        });
        ui.set_selected(s.list, Some(0));
        s
    }

    fn load(&mut self, ui: &mut Ui<Msg>, i: usize) {
        self.current = i;
        let (t, b) = match ui.list_model::<NoteList>(self.list).and_then(|l| l.notes.get(i)) {
            Some(n) => (n.title.clone(), n.body.clone()),
            None => (String::new(), String::new()),
        };
        ui.set_text(self.title, &t);
        ui.set_text(self.body, &b);
        ui.set_text(self.words, &format!("{} words", words(&b)));
    }
}

impl App for Notes {
    type Msg = Msg;
    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Pick(i) => self.load(ui, i),
            Msg::Title => {
                let t = ui.text(self.title).to_string();
                let cur = self.current;
                if let Some(l) = ui.list_model_mut::<NoteList>(self.list) {
                    l.notes[cur].title = t;
                }
            }
            Msg::Body => {
                let b = ui.text(self.body).to_string();
                ui.set_text(self.words, &format!("{} words", words(&b)));
                let cur = self.current;
                if let Some(l) = ui.list_model_mut::<NoteList>(self.list) {
                    l.notes[cur].body = b;
                }
            }
            Msg::New => {
                if let Some(l) = ui.list_model_mut::<NoteList>(self.list) {
                    l.notes.insert(0, Note { title: String::new(), body: String::new(), date: "Now" });
                }
                ui.set_selected(self.list, Some(0));
                self.load(ui, 0);
                ui.focus(self.title);
            }
            Msg::Delete => {
                let cur = self.current;
                if let Some(l) = ui.list_model_mut::<NoteList>(self.list)
                    && l.notes.len() > 1
                {
                    l.notes.remove(cur);
                }
                let i = cur.saturating_sub(1);
                ui.set_selected(self.list, Some(i));
                self.load(ui, i);
            }
            Msg::Mono(on) => ui.set_role(self.body, if on { TextRole::Mono } else { TextRole::Body }),
        }
    }
}

pub fn script(h: &mut crate::harness::Harness<Notes>) {
    h.frame("initial");
    // Pick the second note.
    let list = h.app.list;
    let r = h.ui.rect(list);
    h.click(Point::new(r.x + 80, r.y + 56 + 28));
    h.frame("second-note");
    // Click at the end of the text and type a new paragraph.
    let body = h.app.body;
    let br = h.ui.rect(body);
    h.click(Point::new(br.x + 200, br.bottom() - 20));
    h.key_mods(Key::End, Modifiers::CTRL);
    h.key(Key::Enter);
    h.key(Key::Enter);
    h.type_text("Typing in the editor wraps long lines at word boundaries, keeps the caret visible and updates the word count.");
    h.frame("typed");
    // Select two words backwards with Ctrl+Shift+Left.
    h.key_mods(Key::Left, Modifiers::CTRL_SHIFT);
    h.key_mods(Key::Left, Modifiers::CTRL_SHIFT);
    h.frame("selection");
    // Up arrow keeps the column.
    h.key(Key::Up);
    h.key(Key::Up);
    h.type_text("[*]");
    h.frame("caret-moved");
    // Switch the editor to monospace.
    let w = h.ui.size();
    h.click(Point::new(w.w - 110, w.h - 24));
    h.settle();
    h.frame("monospace");
    // New note: title gets focus.
    h.key(Key::Tab);
    h.click(Point::new(r.right() - 26, r.y - 26));
    h.type_text("Meeting notes");
    h.frame("new-note");
}
