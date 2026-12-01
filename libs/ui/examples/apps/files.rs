//! "Files": a toolbar with icon buttons and a path field, a sidebar of places, a
//! 10 000-row virtualized file list with columns, a context menu and a status bar.

#![allow(dead_code)]

use vibe_ui::*;

#[derive(Clone, Debug)]
pub enum Msg {
    Back,
    Forward,
    Up,
    Place(usize),
    Select(usize),
    Open(usize),
    Context(usize),
    Menu(&'static str),
    Path,
    Search,
    ViewMode(usize),
}

pub struct Entry {
    pub name: String,
    pub size: String,
    pub modified: String,
    pub icon: Icon,
    pub dir: bool,
}

/// The directory listing: owned by the list widget, generated once.
pub struct Listing {
    pub entries: Vec<Entry>,
}

impl ListModel for Listing {
    fn len(&self) -> usize {
        self.entries.len()
    }
    fn row<'a>(&'a self, index: usize, row: &mut Row<'a>) {
        let e = &self.entries[index];
        row.icon(e.icon, if e.dir { Tone::Accent } else { Tone::Dim });
        row.cell(&e.name).cell(&e.size).cell(&e.modified);
    }
}

pub fn listing(n: usize) -> Listing {
    const DIRS: [&str; 8] = ["Documents", "Pictures", "Music", "Projects", "Downloads", "Videos", "Archive", "Notes"];
    const KINDS: [(&str, Icon); 4] =
        [("txt", Icon::FileText), ("png", Icon::Image), ("md", Icon::FileText), ("bin", Icon::File)];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let mut entries = Vec::with_capacity(n);
    for i in 0..n {
        let modified = format!("{} {:2}, 2026  {:02}:{:02}", MONTHS[(i * 7) % 12], 1 + (i * 13) % 28, (i * 5) % 24, (i * 17) % 60);
        if i < DIRS.len() {
            entries.push(Entry { name: DIRS[i].to_string(), size: "—".to_string(), modified, icon: Icon::Folder, dir: true });
            continue;
        }
        let (ext, icon) = KINDS[i % KINDS.len()];
        let bytes = (i * 7919) % 5_000_000 + 120;
        let size = if bytes >= 1_000_000 {
            format!("{}.{} MB", bytes / 1_000_000, (bytes / 100_000) % 10)
        } else {
            format!("{} KB", bytes.div_ceil(1000))
        };
        let stem = ["report", "photo", "notes", "build", "draft", "invoice", "track", "sketch"][(i / 3) % 8];
        entries.push(Entry { name: format!("{stem}-{i:05}.{ext}"), size, modified, icon, dir: false });
    }
    Listing { entries }
}

#[derive(Default)]
pub struct Files {
    pub back: WidgetId,
    pub up: WidgetId,
    pub path: WidgetId,
    pub search: WidgetId,
    pub places: WidgetId,
    pub list: WidgetId,
    pub status: WidgetId,
    pub detail: WidgetId,
    pub cwd: String,
    pub selected: Option<usize>,
    pub menu_row: usize,
    pub last_action: String,
}

impl Files {
    pub fn new(ui: &mut Ui<Msg>) -> Files {
        Files::with_rows(ui, 10_000)
    }

    pub fn with_rows(ui: &mut Ui<Msg>, rows: usize) -> Files {
        let mut f = Files { cwd: "/home/ada".to_string(), ..Default::default() };
        ui.set_title("Files — /home/ada");
        let places = VecModel {
            items: vec![
                ListItem::new("Home").icon(Icon::Home, Tone::Dim),
                ListItem::new("Documents").icon(Icon::FileText, Tone::Dim),
                ListItem::new("Pictures").icon(Icon::Image, Tone::Dim),
                ListItem::new("Downloads").icon(Icon::Download, Tone::Dim),
                ListItem::new("Projects").icon(Icon::Folder, Tone::Dim),
                ListItem::new("Trash").icon(Icon::Trash, Tone::Dim),
            ],
        };
        let count = rows;
        ui.build(|b| {
            b.column().fill().children(|b| {
                b.row().insets(Insets::xy(10, 8)).spacing(4).style(PanelStyle::Toolbar).children(|b| {
                    b.icon_button(Icon::ChevronLeft).on_click(Msg::Back).tooltip("Back").bind(&mut f.back);
                    b.icon_button(Icon::ChevronRight).on_click(Msg::Forward).tooltip("Forward").enabled(false);
                    b.icon_button(Icon::ArrowUp).on_click(Msg::Up).tooltip("Parent folder").bind(&mut f.up);
                    b.text_field("/home/ada").fill().on_submit(Msg::Path).bind(&mut f.path);
                    b.text_field("").placeholder("Search").width(180).on_change(Msg::Search).bind(&mut f.search);
                    b.segmented(&["List", "Grid"], 0).on_select(Msg::ViewMode);
                    b.icon_button(Icon::More).tooltip("More actions");
                });
                b.row().fill().align_items(Align::Stretch).children(|b| {
                    b.column().width(196).insets(Insets::new(8, 12, 8, 8)).spacing(6).style(PanelStyle::Sidebar).children(|b| {
                        b.row().insets(Insets::new(12, 0, 0, 0)).children(|b| {
                            b.label("PLACES").small().dim();
                        });
                        b.list(places).row_height(32).transparent().fill().on_select(Msg::Place).bind(&mut f.places);
                    });
                    b.list(listing(count))
                        .columns(vec![Column::flex("Name", 1), Column::fixed("Size", 96).right(), Column::fixed("Modified", 170)])
                        .header(true)
                        .fill()
                        .on_select(Msg::Select)
                        .on_activate(Msg::Open)
                        .on_context_menu(Msg::Context)
                        .bind(&mut f.list);
                });
                b.row().insets(Insets::xy(14, 6)).spacing(10).style(PanelStyle::StatusBar).children(|b| {
                    b.label(&format!("{count} items")).small().dim().bind(&mut f.status);
                    b.spacer();
                    b.label("142 GB free").small().dim().bind(&mut f.detail);
                    b.progress(0.42).width(90);
                });
            });
        });
        ui.set_selected(f.places, Some(0));
        f
    }

    fn update_status(&mut self, ui: &mut Ui<Msg>) {
        let n = ui.list_model::<Listing>(self.list).map_or(0, |l| l.entries.len());
        let text = match self.selected.and_then(|i| ui.list_model::<Listing>(self.list).map(|l| &l.entries[i])) {
            Some(e) if e.dir => format!("{n} items  ·  “{}” selected (folder)", e.name),
            Some(e) => format!("{n} items  ·  “{}” selected ({})", e.name, e.size),
            None => format!("{n} items"),
        };
        ui.set_text(self.status, &text);
    }
}

impl App for Files {
    type Msg = Msg;
    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Select(i) => {
                self.selected = Some(i);
                self.update_status(ui);
            }
            Msg::Open(i) => {
                let name = ui.list_model::<Listing>(self.list).map(|l| (l.entries[i].name.clone(), l.entries[i].dir));
                if let Some((name, true)) = name {
                    self.cwd = format!("{}/{}", self.cwd, name);
                    ui.set_text(self.path, &self.cwd);
                    ui.set_title(&format!("Files — {}", self.cwd));
                }
            }
            Msg::Context(i) => {
                self.menu_row = i;
                self.selected = Some(i);
                self.update_status(ui);
                let at = ui.pointer().unwrap_or_default();
                ui.popup_menu(
                    at,
                    vec![
                        MenuItem::new("Open", Msg::Menu("open")).icon(Icon::Folder).shortcut("Enter"),
                        MenuItem::new("Open in Terminal", Msg::Menu("terminal")).icon(Icon::Terminal),
                        MenuItem::separator(),
                        MenuItem::new("Rename…", Msg::Menu("rename")).icon(Icon::Edit).shortcut("F2"),
                        MenuItem::new("Copy", Msg::Menu("copy")).icon(Icon::Copy).shortcut("Ctrl+C"),
                        MenuItem::new("Compress", Msg::Menu("zip")).enabled(false),
                        MenuItem::separator(),
                        MenuItem::new("Move to Trash", Msg::Menu("trash")).icon(Icon::Trash).danger().shortcut("Del"),
                    ],
                    None,
                );
            }
            Msg::Menu(what) => {
                self.last_action = what.to_string();
                if what == "trash" {
                    let row = self.menu_row;
                    if let Some(l) = ui.list_model_mut::<Listing>(self.list) {
                        l.entries.remove(row);
                    }
                    self.update_status(ui);
                }
            }
            Msg::Up => {
                if let Some(p) = self.cwd.rfind('/').filter(|&p| p > 0) {
                    self.cwd.truncate(p);
                    ui.set_text(self.path, &self.cwd);
                }
            }
            Msg::Path => self.cwd = ui.text(self.path).to_string(),
            _ => {}
        }
    }
}

pub fn script(h: &mut crate::harness::Harness<Files>) {
    h.frame("initial");
    let up = h.app.up;
    h.hover_id(up);
    h.wait(800);
    h.frame("toolbar-hover-tooltip");
    // Select a row with the mouse, then move with the keyboard.
    let list = h.app.list;
    let r = h.ui.rect(list);
    h.click(Point::new(r.x + 200, r.y + 30 + 30 * 3 + 12));
    h.key(Key::Down);
    h.key(Key::Down);
    h.glide_to(Point::new(r.x + 260, r.y + 30 + 30 * 8 + 10));
    h.frame("selected-and-hover");
    // Wheel scroll, then drag the scrollbar far down (row ~6000).
    for _ in 0..5 {
        h.scroll(Point::new(r.x + 300, r.y + 200), 48);
    }
    h.frame("wheel-scrolled");
    let thumb_x = r.right() - 6;
    h.drag(Point::new(thumb_x, r.y + 30 + 6), Point::new(thumb_x, r.y + r.h * 6 / 10));
    h.frame("scrollbar-dragged");
    // Context menu on a row.
    let p = Point::new(r.x + 180, r.y + 30 + 30 * 5 + 15);
    h.right_click(p);
    h.glide_to(Point::new(p.x + 40, p.y + 5 + 30 * 3 + 9 + 14));
    h.frame("context-menu");
    h.key(Key::Escape);
    // Type a path.
    let path = h.app.path;
    h.click_id(path);
    h.key_mods(Key::Char('a'), Modifiers::CTRL);
    h.type_text("/home/ada/Projects/vibeOS");
    h.frame("path-typed");
    // Double-click the "Projects" folder at the top.
    h.key(Key::Escape);
    h.click_id(list);
    h.key(Key::Home);
    h.double_click(Point::new(r.x + 120, r.y + 30 + 30 * 3 + 15));
    h.settle();
    h.frame("folder-opened");
}
