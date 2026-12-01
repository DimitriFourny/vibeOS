//! Multi-selection lists (with sort arrows and row-level repaints), window shortcuts (`on_key`), window
//! focus/resize messages, in-window modal dialogs and programmatic text selection — the
//! toolkit features a file manager needs — through the public API, with every incremental
//! repaint checked against a full repaint.

use vibe_gfx::Surface;
use vibe_ui::*;

#[path = "../examples/common/harness.rs"]
mod harness;

#[derive(Clone, Debug, PartialEq)]
enum Msg {
    Select(usize),
    Activate(usize),
    Context(usize),
    Header(usize),
    Key(Key, Modifiers),
    Focus(bool),
    Resized(Size),
    Ok,
    Cancel,
    Behind,
}

struct Env {
    ui: Ui<Msg>,
    surface: Surface<'static>,
    now: u64,
    msgs: Vec<Msg>,
}

impl Env {
    fn new(w: i32, h: i32, f: impl FnOnce(&mut Builder<'_, Msg>)) -> Env {
        let mut ui = Ui::new(Theme::light(harness::fonts()), Size::new(w, h));
        ui.build(f);
        let mut e = Env {
            ui,
            surface: Surface::new(w, h),
            now: 1000,
            msgs: Vec::new(),
        };
        e.ev(Event::Tick);
        e.msgs.clear();
        e.paint();
        e
    }
    fn paint(&mut self) -> Region {
        self.ui.paint(&mut self.surface.canvas())
    }
    fn ev(&mut self, ev: Event) {
        self.now += 10;
        self.ui.handle_event(ev, self.now);
        while let Some(m) = self.ui.next_message() {
            self.msgs.push(m);
        }
    }
    fn click_mods(&mut self, p: Point, button: MouseButton, mods: Modifiers) {
        self.ev(Event::PointerMove(p));
        self.ev(Event::PointerDown {
            pos: p,
            button,
            mods,
        });
        self.ev(Event::PointerUp { pos: p, button });
        self.now += 500; // never a double click by accident
    }
    fn click(&mut self, p: Point) {
        self.click_mods(p, MouseButton::Left, Modifiers::NONE);
    }
    fn key(&mut self, key: Key, mods: Modifiers) {
        self.ev(Event::KeyDown { key, mods });
    }
    /// Incremental repaint must equal a full repaint.
    fn check_pixels(&mut self) {
        self.paint();
        let size = self.ui.size();
        let mut full = Surface::new(size.w, size.h);
        self.ui.invalidate_all();
        self.ui.paint(&mut full.canvas());
        assert!(
            self.surface.pixels() == full.pixels(),
            "incremental repaint differs from a full one"
        );
    }
}

fn names(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("row {i}")).collect()
}

/// Header 30 px, rows 30 px.
fn row_point(list: Rect, i: i32) -> Point {
    Point::new(list.x + 40, list.y + 30 + 30 * i + 15)
}

fn multi_env(n: usize) -> (Env, WidgetId) {
    let mut list = WidgetId::NONE;
    let e = Env::new(300, 300, |b| {
        b.list(names(n))
            .columns(vec![
                Column::flex("Name", 1),
                Column::fixed("Size", 80).right(),
            ])
            .header(true)
            .row_height(30)
            .fill()
            .multi_select()
            .on_select(Msg::Select)
            .on_activate(Msg::Activate)
            .on_context_menu(Msg::Context)
            .on_header_click(Msg::Header)
            .bind(&mut list);
    });
    (e, list)
}

#[test]
fn multi_select_with_mouse() {
    let (mut e, list) = multi_env(20);
    let r = e.ui.rect(list);
    e.click(row_point(r, 2));
    assert_eq!(e.ui.selection(list), vec![2]);
    assert_eq!(e.msgs, vec![Msg::Select(2)]);
    e.click_mods(row_point(r, 5), MouseButton::Left, Modifiers::CTRL);
    assert_eq!(e.ui.selection(list), vec![2, 5]);
    // Shift extends from the anchor (the last Ctrl-clicked row) and replaces the rest.
    e.click_mods(row_point(r, 3), MouseButton::Left, Modifiers::SHIFT);
    assert_eq!(e.ui.selection(list), vec![3, 4, 5]);
    assert_eq!(e.ui.selected(list), Some(3));
    // Ctrl-click a selected row deselects it.
    e.click_mods(row_point(r, 4), MouseButton::Left, Modifiers::CTRL);
    assert_eq!(e.ui.selection(list), vec![3, 5]);
    e.check_pixels();
    // Right click on a selected row keeps the selection; on another row selects only it.
    e.msgs.clear();
    e.click_mods(row_point(r, 5), MouseButton::Right, Modifiers::NONE);
    assert_eq!(e.ui.selection(list), vec![3, 5]);
    assert_eq!(e.msgs.last(), Some(&Msg::Context(5)));
    e.click_mods(row_point(r, 7), MouseButton::Right, Modifiers::NONE);
    assert_eq!(e.ui.selection(list), vec![7]);
    e.check_pixels();
    // Below the last row: a click clears, a right click asks for the empty-area menu.
    let (mut e, list) = multi_env(3);
    let r = e.ui.rect(list);
    e.click(row_point(r, 1));
    e.msgs.clear();
    e.click_mods(row_point(r, 6), MouseButton::Right, Modifiers::NONE);
    assert!(e.ui.selection(list).is_empty());
    assert_eq!(
        e.msgs,
        vec![Msg::Select(usize::MAX), Msg::Context(usize::MAX)]
    );
    e.check_pixels();
    // A double click selects only that row and activates it.
    e.ev(Event::PointerDown {
        pos: row_point(r, 2),
        button: MouseButton::Left,
        mods: Modifiers::NONE,
    });
    e.ev(Event::PointerUp {
        pos: row_point(r, 2),
        button: MouseButton::Left,
    });
    e.ev(Event::PointerDown {
        pos: row_point(r, 2),
        button: MouseButton::Left,
        mods: Modifiers::NONE,
    });
    assert_eq!(e.msgs.last(), Some(&Msg::Activate(2)));
    assert_eq!(e.ui.selection(list), vec![2]);
}

#[test]
fn multi_select_with_keyboard() {
    let (mut e, list) = multi_env(1000);
    e.ui.focus(list);
    e.key(Key::Down, Modifiers::NONE);
    assert_eq!(e.ui.selection(list), vec![0]);
    e.key(Key::Down, Modifiers::SHIFT);
    e.key(Key::Down, Modifiers::SHIFT);
    assert_eq!(e.ui.selection(list), vec![0, 1, 2]);
    // Shift+Up shrinks the range back towards the anchor.
    e.key(Key::Up, Modifiers::SHIFT);
    assert_eq!(e.ui.selection(list), vec![0, 1]);
    // Ctrl moves the cursor alone; Ctrl+Space toggles it.
    e.key(Key::Down, Modifiers::CTRL);
    e.key(Key::Down, Modifiers::CTRL);
    assert_eq!(e.ui.selected(list), Some(3));
    assert_eq!(e.ui.selection(list), vec![0, 1]);
    e.key(Key::Char(' '), Modifiers::CTRL);
    assert_eq!(e.ui.selection(list), vec![0, 1, 3]);
    e.check_pixels();
    // Ctrl+A: everything; Shift+End from a fresh anchor; plain End selects one row.
    e.key(Key::Char('a'), Modifiers::CTRL);
    assert_eq!(e.ui.selection(list).len(), 1000);
    e.key(Key::Home, Modifiers::NONE);
    e.key(Key::End, Modifiers::SHIFT);
    assert_eq!(e.ui.selection(list).len(), 1000);
    e.key(Key::End, Modifiers::NONE);
    assert_eq!(e.ui.selection(list), vec![999]);
    e.check_pixels();
    // Programmatic selection, and a shrinking model drops rows that are gone.
    e.ui.set_selection(list, &[10, 500, 998]);
    assert_eq!(e.ui.selected(list), Some(10));
    e.check_pixels();
    if let Some(m) = e.ui.list_model_mut::<Vec<String>>(list) {
        m.truncate(600);
    }
    e.paint();
    assert_eq!(e.ui.selection(list), vec![10, 500]);
    // Alt/Ctrl+Enter do not activate (left to the window, e.g. "Properties").
    e.msgs.clear();
    e.key(Key::Enter, Modifiers::ALT);
    e.key(Key::Enter, Modifiers::CTRL);
    assert!(e.msgs.is_empty());
    e.key(Key::Enter, Modifiers::NONE);
    assert_eq!(e.msgs, vec![Msg::Activate(10)]);
    // Keys a list does not use go to the window shortcuts (none here): not consumed.
    e.msgs.clear();
    e.key(Key::Delete, Modifiers::NONE);
    assert!(e.msgs.is_empty());
}

#[test]
fn single_select_lists_are_unchanged() {
    let mut list = WidgetId::NONE;
    let mut e = Env::new(300, 200, |b| {
        b.list(names(3))
            .row_height(30)
            .fill()
            .on_select(Msg::Select)
            .on_context_menu(Msg::Context)
            .bind(&mut list);
    });
    let r = e.ui.rect(list);
    e.click_mods(
        Point::new(r.x + 20, r.y + 45),
        MouseButton::Left,
        Modifiers::CTRL,
    );
    assert_eq!(e.ui.selection(list), vec![1]);
    // Below the rows: nothing happens (no usize::MAX for apps that index with it).
    e.msgs.clear();
    e.click_mods(
        Point::new(r.x + 20, r.y + 150),
        MouseButton::Right,
        Modifiers::NONE,
    );
    assert!(e.msgs.is_empty());
    assert_eq!(e.ui.selection(list), vec![1]);
}

#[test]
fn header_clicks_sort_arrow_and_columns() {
    let (mut e, list) = multi_env(5);
    let r = e.ui.rect(list);
    e.click(Point::new(r.x + 20, r.y + 15));
    e.click(Point::new(r.right() - 30, r.y + 15));
    assert_eq!(e.msgs, vec![Msg::Header(0), Msg::Header(1)]);
    // A header click is not a click below the rows: the selection stays.
    assert!(e.ui.selection(list).is_empty());
    e.ui.set_selection(list, &[1, 3]);
    e.click(Point::new(r.x + 20, r.y + 15));
    assert_eq!(e.ui.selection(list), vec![1, 3]);
    // Sort arrow and column changes are damage-correct, so is the header hover.
    e.ui.set_list_sort(list, Some((1, true)));
    e.check_pixels();
    e.ui.set_columns(list, vec![Column::flex("Name", 1)]);
    e.ui.set_list_sort(list, Some((0, false)));
    e.check_pixels();
    e.ev(Event::PointerMove(Point::new(r.x + 30, r.y + 10)));
    e.check_pixels();
    e.ev(Event::PointerMove(Point::new(r.x + 30, r.y + 100)));
    e.check_pixels();
    // Equal columns: no work.
    e.paint();
    e.ui.set_columns(list, vec![Column::flex("Name", 1)]);
    assert!(!e.ui.needs_paint());
}

#[test]
fn multi_selection_and_row_level_repaints() {
    let (mut e, list) = multi_env(200);
    e.ui.set_selection(list, &[2, 4, 6]);
    e.check_pixels();
    // Changing rows in place keeps the selection and repaints only those rows.
    if let Some(m) = e.ui.list_model_mut_rows::<Vec<String>>(list) {
        m[4] = String::from("changed");
        m[150] = String::from("off screen");
    }
    e.ui.list_rows_changed(list, [4, 150]);
    let d = e.paint();
    assert!(d.area() <= 32 * 300, "damage {:?}", d.rects());
    assert_eq!(e.ui.selection(list), vec![2, 4, 6]);
    e.check_pixels();
    // set_selected on a multi-select list selects one row: everything else is cleared.
    e.ui.set_selected(list, Some(5));
    assert_eq!(e.ui.selection(list), vec![5]);
    e.check_pixels();
    // From one selected row to another: only two rows repaint.
    e.ui.set_selected(list, Some(7));
    let d = e.paint();
    assert!(d.area() <= 2 * 32 * 300, "damage {:?}", d.rects());
    assert_eq!(e.ui.selection(list), vec![7]);
    e.check_pixels();
    // Arrows repaint only the rows that change (once the list has focus: gaining it
    // repaints the list; so does any press on it, single or multi-select).
    let r = e.ui.rect(list);
    e.ui.focus(list);
    e.click(row_point(r, 2));
    e.check_pixels();
    e.key(Key::Down, Modifiers::NONE);
    let d = e.paint();
    assert!(d.area() <= 3 * 32 * 300, "damage {:?}", d.rects());
    assert_eq!(e.ui.selection(list), vec![3]);
    e.check_pixels();
    // A shrinking model through the row-level path falls back to a full re-layout.
    if let Some(m) = e.ui.list_model_mut_rows::<Vec<String>>(list) {
        m.truncate(2);
    }
    e.ui.list_rows_changed(list, [0]);
    e.paint();
    assert!(e.ui.selection(list).is_empty());
    e.check_pixels();
    e.ui.set_selected(list, None);
    assert!(e.ui.selection(list).is_empty());
    e.check_pixels();
}

fn key_msg(k: Key, m: Modifiers) -> Option<Msg> {
    (k != Key::Char('q')).then_some(Msg::Key(k, m))
}

#[test]
fn window_shortcuts_focus_and_resize() {
    let mut field = WidgetId::NONE;
    let mut list = WidgetId::NONE;
    let mut e = Env::new(300, 300, |b| {
        b.text_field("abc").bind(&mut field);
        b.list(names(5)).fill().bind(&mut list);
        b.button("Ok").default_button().on_click(Msg::Ok);
    });
    e.ui.on_key(|k, m, _| key_msg(k, m));
    e.ui.on_focus_change(Msg::Focus);
    e.ui.on_resize(Msg::Resized);
    // Nothing focused: keys go to the shortcuts, Enter still activates the default button.
    e.key(Key::F(5), Modifiers::NONE);
    e.key(Key::Char('n'), Modifiers::CTRL_SHIFT);
    e.key(Key::Char('q'), Modifiers::NONE);
    e.key(Key::Enter, Modifiers::NONE);
    assert_eq!(
        e.msgs,
        vec![
            Msg::Key(Key::F(5), Modifiers::NONE),
            Msg::Key(Key::Char('n'), Modifiers::CTRL_SHIFT),
            Msg::Ok
        ]
    );
    // A focused text field keeps its editing keys; others fall through.
    e.msgs.clear();
    e.ui.focus(field);
    e.key(Key::Backspace, Modifiers::NONE);
    e.key(Key::Char('c'), Modifiers::CTRL);
    e.key(Key::F(2), Modifiers::NONE);
    assert_eq!(e.ui.text(field), "ab");
    assert_eq!(e.msgs, vec![Msg::Key(Key::F(2), Modifiers::NONE)]);
    // A focused list keeps its navigation keys.
    e.msgs.clear();
    e.ui.focus(list);
    e.key(Key::Down, Modifiers::NONE);
    e.key(Key::Delete, Modifiers::NONE);
    assert_eq!(e.msgs, vec![Msg::Key(Key::Delete, Modifiers::NONE)]);
    // Window focus and size.
    e.msgs.clear();
    e.ev(Event::FocusLost);
    e.ev(Event::FocusGained);
    e.ev(Event::Resize(Size::new(300, 300)));
    e.ev(Event::Resize(Size::new(200, 250)));
    assert_eq!(
        e.msgs,
        vec![
            Msg::Focus(false),
            Msg::Focus(true),
            Msg::Resized(Size::new(200, 250))
        ]
    );
    assert_eq!(e.ui.size(), Size::new(200, 250));
}

#[test]
fn modal_dialog_captures_input() {
    let mut behind = WidgetId::NONE;
    let mut e = Env::new(400, 300, |b| {
        b.column().fill().padding(10).children(|b| {
            b.button("Behind").on_click(Msg::Behind).bind(&mut behind);
            b.button("Also behind")
                .default_button()
                .on_click(Msg::Behind);
        });
    });
    e.ui.on_key(|k, m, _| key_msg(k, m));
    let bp = {
        let r = e.ui.rect(behind);
        Point::new(r.x + 5, r.y + 5)
    };
    e.click(bp);
    assert_eq!(e.msgs, vec![Msg::Behind]);
    e.msgs.clear();
    // Open the dialog on the modal layer: focus outside it is dropped.
    e.ui.focus(behind);
    let mut field = WidgetId::NONE;
    e.ui.open_modal(|b| {
        b.card().width(240).children(|b| {
            b.text_field("report.txt").bind(&mut field);
            b.row().spacing(8).children(|b| {
                b.button("Cancel").cancel_button().on_click(Msg::Cancel);
                b.button("Rename").default_button().on_click(Msg::Ok);
            });
        });
    });
    assert!(e.ui.modal_open());
    assert_eq!(e.ui.focused(), None);
    e.check_pixels();
    // Clicks behind the dialog do nothing (not even unfocus the field).
    e.ui.focus(field);
    e.ui.select_text(field, 0..6);
    e.click(bp);
    assert!(e.msgs.is_empty());
    assert_eq!(e.ui.focused(), Some(field));
    // Typing replaces the selected stem; the extension stays.
    e.ev(Event::Text('x'));
    assert_eq!(e.ui.text(field), "x.txt");
    // Tab cycles inside the dialog only (field, Cancel, Rename).
    let mut seen = Vec::new();
    for _ in 0..6 {
        e.key(Key::Tab, Modifiers::NONE);
        seen.push(e.ui.focused());
    }
    assert!(seen.iter().all(|f| f.is_some()));
    assert!(!seen.contains(&Some(behind)));
    // Enter finds the dialog's default button, not the one behind; the window's shortcuts
    // pause while modal, the dialog's own key hook gets the keys nothing used.
    e.ui.on_modal_key(|k, _, focused| (k == Key::F(6)).then_some(Msg::Key(k, Modifiers::NONE)).filter(|_| focused.is_some()));
    e.ui.focus(field);
    e.key(Key::F(5), Modifiers::NONE);
    e.key(Key::F(6), Modifiers::NONE);
    e.key(Key::Enter, Modifiers::NONE);
    assert_eq!(e.msgs, vec![Msg::Key(Key::F(6), Modifiers::NONE), Msg::Ok]);
    e.msgs.clear();
    e.key(Key::Escape, Modifiers::NONE);
    assert_eq!(e.msgs, vec![Msg::Cancel]);
    e.check_pixels();
    // Closing: everything works again, the focus is back where it was.
    e.ui.close_modal();
    assert_eq!(e.ui.focused(), Some(behind));
    e.check_pixels();
    e.msgs.clear();
    e.key(Key::F(5), Modifiers::NONE);
    e.click(bp);
    assert_eq!(e.msgs, vec![Msg::Key(Key::F(5), Modifiers::NONE), Msg::Behind]);
}
