//! Standard dialogs: a **file chooser** (open / save) and a **message box** (title, text, up to
//! three buttons), shown as a modal layer over the app's window ([`Ui::open_modal`]): no
//! extra window, buffer or process, the app's state stays where it is, and the result comes
//! back as one of the app's own messages.
//!
//! ## Wiring (once per app)
//!
//! ```ignore
//! use vibe_app::dialogs::{DialogMsg, Dialogs, FileDialog, MessageBox};
//!
//! #[derive(Clone)]
//! enum Msg { Open, Opened(Option<String>), Quit, QuitAnswer(Option<usize>), Dialog(DialogMsg) }
//! impl From<DialogMsg> for Msg {
//!     fn from(m: DialogMsg) -> Msg { Msg::Dialog(m) }
//! }
//!
//! struct App { dialogs: Dialogs<Msg>, /* ... */ }
//!
//! fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
//!     match msg {
//!         Msg::Dialog(m) => self.dialogs.update(ui, m),      // the dialog's own events
//!         Msg::Open => self.dialogs.file(ui, FileDialog::open().filter("Text", &["txt", "md"]), Msg::Opened),
//!         Msg::Opened(Some(path)) => { /* load it */ }
//!         Msg::Opened(None) => {}                              // cancelled
//!         Msg::Quit => self.dialogs.message(ui,
//!             MessageBox::new("Unsaved changes", "Save “notes.txt” before closing?")
//!                 .icon(Icon::Warning).button("Save").destructive("Don't Save").cancel("Cancel"),
//!             Msg::QuitAnswer),
//!         Msg::QuitAnswer(Some(0)) => { /* save */ }
//!         Msg::QuitAnswer(Some(_)) => { /* discard */ }
//!         Msg::QuitAnswer(None) => {}                          // cancelled (Escape)
//!     }
//! }
//! ```
//!
//! One dialog is open at a time (opening another replaces it, reporting `None` for the first).
//! While open, the window underneath gets no input and [`Ui::on_key`] shortcuts pause.
//!
//! ## File chooser ([`FileDialog`])
//!
//! Places (Home `/data/home`, Data `/data`, System `/`), a path field (type a folder and
//! Enter, or a full file path), the folder listed with folders first and names sorted
//! case-insensitively (hidden dot-files left out), an extension filter, a "New folder"
//! button, and in save mode a name field with overwrite confirmation. Keyboard: Tab cycles;
//! in the list, arrows / Page / Home / End move, typing selects by name (type-ahead),
//! Enter opens a folder or accepts a file, Backspace goes up; Enter in the name or path
//! field accepts; Escape cancels. The last folder used is remembered for the process.
//!
//! ## Message box ([`MessageBox`])
//!
//! Buttons are listed right to left in the order given; the first is the default (Enter,
//! accent colour), [`MessageBox::destructive`] ones are red, the cancel button (Escape) reports
//! `None`. The result is the index of the button among those added with `button` /
//! `destructive`.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::format::{self, Clock};
use vibe_rt::fs;
use vibe_rt::sync::Mutex;
use vibe_ui::{
    Align, Column, Icon, Insets, Key, ListItem, PanelStyle, Tone, Ui, VecModel, WidgetId,
};

/// Events of the open dialog: route them back with [`Dialogs::update`] (the app's message
/// type implements `From<DialogMsg>`).
#[derive(Clone, Debug)]
pub struct DialogMsg(Inner);

#[derive(Clone, Debug)]
enum Inner {
    Place(usize),
    Up,
    PathSubmit,
    Select(usize),
    Activate(usize),
    NameSubmit,
    Filter(usize),
    NewFolder,
    NewFolderOk,
    NewFolderCancel,
    Accept,
    Cancel,
    TypeAhead(char),
    TypeAheadReset(u32),
    Replace,
    KeepEditing,
    Button(usize),
}

fn m<M: From<DialogMsg>>(i: Inner) -> M {
    M::from(DialogMsg(i))
}
fn on_place<M: From<DialogMsg>>(i: usize) -> M {
    m(Inner::Place(i))
}
fn on_select<M: From<DialogMsg>>(i: usize) -> M {
    m(Inner::Select(i))
}
fn on_activate<M: From<DialogMsg>>(i: usize) -> M {
    m(Inner::Activate(i))
}
fn on_filter<M: From<DialogMsg>>(i: usize) -> M {
    m(Inner::Filter(i))
}

/// A named set of file extensions (without dots, matched case-insensitively); no extension
/// means every file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileFilter {
    pub name: String,
    pub extensions: Vec<String>,
}

impl FileFilter {
    /// True if `name` passes the filter.
    pub fn matches(&self, name: &str) -> bool {
        if self.extensions.is_empty() {
            return true;
        }
        match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => {
                self.extensions.iter().any(|e| e.eq_ignore_ascii_case(ext))
            }
            _ => false,
        }
    }
}

/// Open or save.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileMode {
    /// Choose an existing file.
    Open,
    /// Choose a name to save under (the file may not exist yet).
    Save,
}

/// What a file chooser asks for. Build with [`FileDialog::open`] / [`FileDialog::save`].
#[derive(Clone, Debug)]
pub struct FileDialog {
    mode: FileMode,
    title: String,
    dir: Option<String>,
    name: String,
    filters: Vec<FileFilter>,
}

impl FileDialog {
    /// Choose an existing file to open.
    pub fn open() -> FileDialog {
        FileDialog {
            mode: FileMode::Open,
            title: String::from("Open File"),
            dir: None,
            name: String::new(),
            filters: Vec::new(),
        }
    }

    /// Choose where to save, suggesting `name` (e.g. "Untitled.txt").
    pub fn save(name: &str) -> FileDialog {
        FileDialog {
            mode: FileMode::Save,
            title: String::from("Save As"),
            dir: None,
            name: String::from(name),
            filters: Vec::new(),
        }
    }

    /// The title.
    pub fn title(mut self, t: &str) -> FileDialog {
        self.title = String::from(t);
        self
    }

    /// The folder to start in (default: the last one used, else Home).
    pub fn dir(mut self, d: &str) -> FileDialog {
        self.dir = Some(String::from(d));
        self
    }

    /// Adds an extension filter (the first one added is active; "All files" is appended).
    pub fn filter(mut self, name: &str, extensions: &[&str]) -> FileDialog {
        self.filters.push(FileFilter {
            name: String::from(name),
            extensions: extensions.iter().map(|e| String::from(*e)).collect(),
        });
        self
    }
}

/// A short message with up to three buttons. See the [module docs](self).
#[derive(Clone, Debug)]
pub struct MessageBox {
    title: String,
    text: String,
    icon: Option<Icon>,
    buttons: Vec<(String, bool)>,
    cancel: Option<String>,
}

impl MessageBox {
    /// A message box with a title and a (wrapped) text; add buttons.
    pub fn new(title: &str, text: &str) -> MessageBox {
        MessageBox {
            title: String::from(title),
            text: String::from(text),
            icon: None,
            buttons: Vec::new(),
            cancel: None,
        }
    }

    /// An icon next to the title (`Icon::Warning`, `Icon::Info`, ...).
    pub fn icon(mut self, i: Icon) -> MessageBox {
        self.icon = Some(i);
        self
    }

    /// Adds a button; the first one is the default (Enter).
    pub fn button(mut self, label: &str) -> MessageBox {
        self.buttons.push((String::from(label), false));
        self
    }

    /// Adds a red button for a destructive choice (never the default unless it is the only
    /// one).
    pub fn destructive(mut self, label: &str) -> MessageBox {
        self.buttons.push((String::from(label), true));
        self
    }

    /// The cancel button (Escape), reported as `None`.
    pub fn cancel(mut self, label: &str) -> MessageBox {
        self.cancel = Some(String::from(label));
        self
    }
}

/// One directory entry as the chooser shows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: u64,
}

/// Sorts folders first, then by name (case-insensitive, then exact), and drops hidden
/// (dot) entries and files the filter rejects.
pub fn arrange_entries(entries: &mut Vec<Entry>, filter: Option<&FileFilter>) {
    entries.retain(|e| {
        !e.name.starts_with('.') && (e.dir || filter.is_none_or(|f| f.matches(&e.name)))
    });
    entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| cmp_names(&a.name, &b.name)));
}

fn cmp_names(a: &str, b: &str) -> core::cmp::Ordering {
    let la = a.chars().flat_map(char::to_lowercase);
    let lb = b.chars().flat_map(char::to_lowercase);
    la.cmp(lb).then_with(|| a.cmp(b))
}

/// Index of the first entry at or after `from` (wrapping) whose name starts with `prefix`
/// (case-insensitive), for type-ahead.
pub fn type_ahead(entries: &[Entry], prefix: &str, from: usize) -> Option<usize> {
    let n = entries.len();
    let p: String = prefix.chars().flat_map(char::to_lowercase).collect();
    (0..n).map(|k| (from + k) % n).find(|&i| {
        let name: String = entries[i]
            .name
            .chars()
            .flat_map(char::to_lowercase)
            .take(p.chars().count())
            .collect();
        name == p
    })
}

/// Why a file name typed in the save field is not acceptable (`None` = fine).
pub fn check_name(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        Some("Type a file name.")
    } else if name == "." || name == ".." {
        Some("That name is reserved.")
    } else if name.contains('/') {
        Some("A file name cannot contain “/”.")
    } else if name.len() > fs::NAME_MAX {
        Some("That name is too long.")
    } else if name.chars().any(char::is_control) {
        Some("A file name cannot contain control characters.")
    } else {
        None
    }
}

/// The time zone (`tz=` on the kernel command line, minutes east of UTC) until the app
/// passes the desktop settings with [`Dialogs::set_clock`].
fn cmdline_tz() -> i32 {
    let Ok(c) = vibe_rt::sysinfo::cmdline() else {
        return 0;
    };
    c.split_whitespace()
        .find_map(|w| w.strip_prefix("tz="))
        .and_then(|v| v.parse::<i32>().ok())
        .filter(|m| (-24 * 60..=24 * 60).contains(m))
        .unwrap_or(0)
}

fn ceil_i(x: f32) -> i32 {
    let t = x as i32;
    if (t as f32) < x { t + 1 } else { t }
}

static LAST_DIR: Mutex<Option<String>> = Mutex::new(None);

/// Home: `/data/home` (created on first use when `/data` is writable), else `/data`, else `/`.
pub fn home_dir() -> String {
    if fs::metadata("/data/home").is_ok_and(|m| m.is_dir())
        || fs::create_dir_all("/data/home").is_ok()
    {
        return String::from("/data/home");
    }
    if fs::metadata("/data").is_ok_and(|m| m.is_dir()) {
        String::from("/data")
    } else {
        String::from("/")
    }
}

const PLACES: [(&str, Icon); 3] = [
    ("Home", Icon::Home),
    ("Data", Icon::Folder),
    ("System", Icon::Settings),
];

fn place_path(i: usize) -> String {
    match i {
        0 => home_dir(),
        1 => String::from("/data"),
        _ => String::from("/"),
    }
}

struct FileState<M> {
    opts: FileDialog,
    done: fn(Option<String>) -> M,
    dir: String,
    entries: Vec<Entry>,
    filters: Vec<FileFilter>,
    filter: usize,
    clock: Clock,
    typed: String,
    typed_gen: u32,
    replace: Option<String>,
    list: WidgetId,
    path: WidgetId,
    name: WidgetId,
    status: WidgetId,
    error: WidgetId,
    accept: WidgetId,
    bottom: WidgetId,
    confirm: WidgetId,
    confirm_text: WidgetId,
    replace_btn: WidgetId,
    newrow: WidgetId,
    newname: WidgetId,
}

struct MsgState<M> {
    done: fn(Option<usize>) -> M,
}

enum State<M> {
    File(Box<FileState<M>>),
    Message(MsgState<M>),
}

/// The dialogs of one window. Keep it in the app; see the [module docs](self).
pub struct Dialogs<M> {
    state: Option<State<M>>,
    /// Desktop time zone and clock style for dates (see [`Dialogs::set_clock`]).
    tz: Option<i32>,
    h24: bool,
}

impl<M> Default for Dialogs<M> {
    fn default() -> Self {
        Dialogs {
            state: None,
            tz: None,
            h24: true,
        }
    }
}

impl<M: Clone + From<DialogMsg> + 'static> Dialogs<M> {
    pub fn new() -> Dialogs<M> {
        Dialogs::default()
    }

    /// The desktop's time zone (minutes east of UTC) and 12/24-hour setting for the dates
    /// the file chooser shows (from `Context::watch_settings`; until then the `tz=` of the
    /// kernel command line and 24-hour times).
    pub fn set_clock(&mut self, tz_minutes: i32, clock_24h: bool) {
        self.tz = Some(tz_minutes);
        self.h24 = clock_24h;
    }

    /// True while a dialog is open.
    pub fn is_open(&self) -> bool {
        self.state.is_some()
    }

    /// Closes the open dialog, if any, reporting `None` (cancel) to its requester.
    pub fn cancel(&mut self, ui: &mut Ui<M>) {
        match self.state.take() {
            Some(State::File(f)) => ui.post((f.done)(None)),
            Some(State::Message(s)) => ui.post((s.done)(None)),
            None => return,
        }
        ui.close_modal();
    }

    /// Opens a message box; `done(Some(button index))` or `done(None)` (cancel) comes back.
    pub fn message(&mut self, ui: &mut Ui<M>, mb: MessageBox, done: fn(Option<usize>) -> M) {
        self.cancel(ui);
        // Builder sizes are logical: so is the window size here.
        let w = (ui.scale().logical(ui.size().w) - 48).clamp(200, 440);
        let mut first = WidgetId::NONE;
        ui.open_modal(|b| {
            b.card().width(w).padding(20).spacing(14).children(|b| {
                b.row().spacing(10).children(|b| {
                    if let Some(i) = mb.icon {
                        let tone = match i {
                            Icon::Warning => Tone::Warning,
                            Icon::Trash => Tone::Danger,
                            _ => Tone::Accent,
                        };
                        b.icon(i, 22).tone(tone);
                    }
                    b.heading(&mb.title).fill();
                });
                if !mb.text.is_empty() {
                    b.label(&mb.text).wrap();
                }
                b.row()
                    .spacing(8)
                    .insets(Insets::new(0, 6, 0, 0))
                    .children(|b| {
                        b.spacer();
                        if let Some(c) = &mb.cancel {
                            b.button(c).cancel_button().on_click(m(Inner::Cancel));
                        }
                        for (k, (label, danger)) in mb.buttons.iter().enumerate().rev() {
                            let mut btn = b.button(label).on_click(m(Inner::Button(k)));
                            if *danger {
                                btn = btn.destructive();
                            } else if k == 0 {
                                btn = btn.primary();
                            }
                            if k == 0 {
                                btn = btn.default_button();
                            }
                            if mb.cancel.is_none() && k + 1 == mb.buttons.len() {
                                btn = btn.cancel_button();
                            }
                            if k == 0 {
                                btn.bind(&mut first);
                            }
                        }
                    });
            });
        });
        ui.focus(first);
        self.state = Some(State::Message(MsgState { done }));
    }

    /// Opens a file chooser; `done(Some(absolute path))` or `done(None)` comes back.
    pub fn file(&mut self, ui: &mut Ui<M>, opts: FileDialog, done: fn(Option<String>) -> M) {
        self.cancel(ui);
        let mut filters = opts.filters.clone();
        if !filters.iter().any(|f| f.extensions.is_empty()) {
            filters.push(FileFilter {
                name: String::from("All files"),
                extensions: Vec::new(),
            });
        }
        let dir = opts
            .dir
            .clone()
            .or_else(|| LAST_DIR.lock().clone())
            .filter(|d| fs::metadata(d).is_ok_and(|m| m.is_dir()))
            .unwrap_or_else(home_dir);
        let mut s = Box::new(FileState {
            opts,
            done,
            dir: String::new(),
            entries: Vec::new(),
            filters,
            filter: 0,
            clock: Clock::new(
                vibe_rt::time::wall_clock_ns().unwrap_or(0),
                self.tz.unwrap_or_else(cmdline_tz),
            )
            .with_24h(self.h24),
            typed: String::new(),
            typed_gen: 0,
            replace: None,
            list: WidgetId::NONE,
            path: WidgetId::NONE,
            name: WidgetId::NONE,
            status: WidgetId::NONE,
            error: WidgetId::NONE,
            accept: WidgetId::NONE,
            bottom: WidgetId::NONE,
            confirm: WidgetId::NONE,
            confirm_text: WidgetId::NONE,
            replace_btn: WidgetId::NONE,
            newrow: WidgetId::NONE,
            newname: WidgetId::NONE,
        });
        let k = ui.scale();
        let size = ui.size();
        let (w, h) = (
            (k.logical(size.w) - 40).clamp(320, 700),
            (k.logical(size.h) - 40).clamp(260, 480),
        );
        let save = s.opts.mode == FileMode::Save;
        let filter_names: Vec<String> = s.filters.iter().map(|f| f.name.clone()).collect();
        let names: Vec<&str> = filter_names.iter().map(String::as_str).collect();
        // Columns as wide as their widest text: they never elide.
        let theme = *ui.theme();
        // Measured in pixels, given to the builder in logical units (rounded up).
        let up = |v: i32| (v * 100 + k.percent() as i32 - 1) / k.percent() as i32;
        let mw = |t: &str| up(ceil_i(vibe_ui::TextRole::Body.measure(&theme, t))) + 28;
        let size_w = mw("1023 bytes").max(mw("99999 items"));
        let date_w = mw(s.clock.widest_short()).max(mw("28 Sep 2026"));
        let st = &mut *s;
        ui.open_modal(|b| {
            b.card().width(w).height(h).children(|b| {
                b.row()
                    .insets(Insets::new(18, 14, 14, 8))
                    .spacing(6)
                    .children(|b| {
                        b.heading(&st.opts.title).fill();
                        b.icon_button(Icon::Close)
                            .flat()
                            .tooltip("Cancel (Escape)")
                            .on_click(m(Inner::Cancel));
                    });
                b.row().insets(Insets::xy(14, 4)).spacing(6).children(|b| {
                    b.icon_button(Icon::ArrowUp)
                        .tooltip("Parent folder (Backspace)")
                        .on_click(m(Inner::Up));
                    b.text_field("")
                        .fill()
                        .on_submit(m(Inner::PathSubmit))
                        .bind(&mut st.path);
                    b.button("New folder")
                        .icon(Icon::Plus)
                        .on_click(m(Inner::NewFolder));
                });
                st.newrow = b
                    .row()
                    .insets(Insets::xy(14, 4))
                    .spacing(6)
                    .visible(false)
                    .children(|b| {
                        b.label("Folder name");
                        b.text_field("")
                            .fill()
                            .on_submit(m(Inner::NewFolderOk))
                            .bind(&mut st.newname);
                        b.button("Create").primary().on_click(m(Inner::NewFolderOk));
                        b.button("Cancel").on_click(m(Inner::NewFolderCancel));
                    });
                b.row()
                    .fill()
                    .insets(Insets::new(14, 6, 14, 6))
                    .spacing(10)
                    .align_items(Align::Stretch)
                    .children(|b| {
                        let places: Vec<String> =
                            PLACES.iter().map(|p| String::from(p.0)).collect();
                        let items = VecModel {
                            items: PLACES
                                .iter()
                                .zip(&places)
                                .map(|(p, n)| ListItem::new(n).icon(p.1, Tone::Accent))
                                .collect(),
                        };
                        b.list(items).width(130).on_select(on_place::<M>);
                        b.list(VecModel::new())
                            .columns(alloc::vec![
                                Column::flex("Name", 1),
                                Column::fixed("Size", size_w).right(),
                                Column::fixed("Modified", date_w)
                            ])
                            .header(true)
                            .fill()
                            .on_select(on_select::<M>)
                            .on_activate(on_activate::<M>)
                            .bind(&mut st.list);
                    });
                if save {
                    b.row().insets(Insets::xy(14, 4)).spacing(8).children(|b| {
                        b.label("Name");
                        b.text_field(&st.opts.name)
                            .fill()
                            .on_submit(m(Inner::NameSubmit))
                            .bind(&mut st.name);
                    });
                }
                st.bottom = b
                    .row()
                    .insets(Insets::new(14, 8, 14, 14))
                    .spacing(8)
                    .children(|b| {
                        b.dropdown(&names, 0).width(150).on_select(on_filter::<M>);
                        b.label("").small().dim().fill().bind(&mut st.status);
                        b.label("")
                            .small()
                            .tone(Tone::Danger)
                            .fill()
                            .visible(false)
                            .bind(&mut st.error);
                        b.button("Cancel")
                            .cancel_button()
                            .on_click(m(Inner::Cancel));
                        b.button(if save { "Save" } else { "Open" })
                            .primary()
                            .default_button()
                            .on_click(m(Inner::Accept))
                            .bind(&mut st.accept);
                    });
                st.confirm = b
                    .row()
                    .insets(Insets::new(14, 8, 14, 14))
                    .spacing(8)
                    .visible(false)
                    .style(PanelStyle::None)
                    .children(|b| {
                        b.icon(Icon::Warning, 20).tone(Tone::Warning);
                        b.label("").fill().bind(&mut st.confirm_text);
                        b.button("Cancel")
                            .cancel_button()
                            .on_click(m(Inner::KeepEditing));
                        b.button("Replace")
                            .destructive()
                            .default_button()
                            .on_click(m(Inner::Replace))
                            .bind(&mut st.replace_btn);
                    });
            });
        });
        let list = s.list;
        ui.on_modal_key(move |key, mods, focused| {
            if focused != Some(list) || mods.ctrl || mods.alt || mods.logo {
                return None;
            }
            match key {
                Key::Backspace => Some(m(Inner::Up)),
                Key::Char(c) if c != ' ' => Some(m(Inner::TypeAhead(c))),
                _ => None,
            }
        });
        s.navigate(ui, &dir);
        if save {
            ui.focus(s.name);
            // Select the stem so typing replaces the name but keeps the extension.
            let n = ui.text(s.name).len();
            let stem = s.opts.name.rfind('.').filter(|&i| i > 0).unwrap_or(n);
            ui.select_text(s.name, 0..stem);
        } else {
            ui.focus(s.list);
        }
        self.state = Some(State::File(s));
    }

    /// Feeds a dialog event (from the app's `update`).
    pub fn update(&mut self, ui: &mut Ui<M>, msg: DialogMsg) {
        let finished = match &mut self.state {
            Some(State::Message(s)) => match msg.0 {
                Inner::Button(k) => Some((s.done)(Some(k))),
                Inner::Cancel => Some((s.done)(None)),
                _ => None,
            },
            Some(State::File(f)) => f.update(ui, msg.0),
            None => None,
        };
        if let Some(result) = finished {
            self.state = None;
            ui.close_modal();
            ui.post(result);
        }
    }
}

impl<M: Clone + From<DialogMsg> + 'static> FileState<M> {
    fn filter(&self) -> &FileFilter {
        &self.filters[self.filter.min(self.filters.len() - 1)]
    }

    fn show_error(&self, ui: &mut Ui<M>, e: &str) {
        ui.set_text(self.error, e);
        ui.set_visible(self.error, !e.is_empty());
        ui.set_visible(self.status, e.is_empty());
    }

    /// Lists `dir` (absolute); on failure stays where it was and says why.
    fn navigate(&mut self, ui: &mut Ui<M>, dir: &str) -> bool {
        let rd = match fs::read_dir(dir) {
            Ok(rd) => rd,
            Err(e) => {
                self.show_error(ui, &format!("Cannot open {dir}: {}", describe(e)));
                return false;
            }
        };
        let mut v: Vec<Entry> = rd
            .filter_map(|e| e.ok())
            .map(|e| Entry {
                name: e.name,
                dir: e.kind == fs::KIND_DIR,
                size: e.size,
                mtime: e.mtime,
            })
            .collect();
        arrange_entries(&mut v, Some(self.filter()));
        self.dir = String::from(dir);
        *LAST_DIR.lock() = Some(self.dir.clone());
        let items = v
            .iter()
            .map(|e| {
                let (icon, tone) = if e.dir {
                    (Icon::Folder, Tone::Accent)
                } else {
                    (Icon::FileText, Tone::Dim)
                };
                // As the file manager shows them: a folder's size is its entry count.
                let size = if e.dir {
                    format::items(e.size)
                } else {
                    format::size(e.size)
                };
                ListItem::new(&e.name)
                    .icon(icon, tone)
                    .cell(&size)
                    .cell(&self.clock.short(e.mtime))
            })
            .collect();
        ui.set_list_model(self.list, VecModel { items });
        let (nd, nf) = (
            v.iter().filter(|e| e.dir).count(),
            v.iter().filter(|e| !e.dir).count(),
        );
        self.entries = v;
        ui.set_text(self.path, &self.dir);
        let ro = fs::statfs(dir).is_ok_and(|s| s.read_only());
        let mut st = format!(
            "{nd} folder{}, {nf} file{}",
            if nd == 1 { "" } else { "s" },
            if nf == 1 { "" } else { "s" }
        );
        if ro {
            st.push_str(" \u{b7} read-only");
        }
        ui.set_text(self.status, &st);
        self.show_error(ui, "");
        self.typed.clear();
        true
    }

    fn chosen(&self, name: &str) -> String {
        fs::path::join(&self.dir, name)
    }

    fn update(&mut self, ui: &mut Ui<M>, msg: Inner) -> Option<M> {
        let save = self.opts.mode == FileMode::Save;
        match msg {
            Inner::Place(i) => {
                let p = place_path(i);
                self.navigate(ui, &p);
                ui.focus(self.list);
            }
            Inner::Up => {
                if let Some(p) = fs::path::parent(&self.dir).map(String::from) {
                    let from = String::from(fs::path::file_name(&self.dir));
                    if self.navigate(ui, &p)
                        && let Some(k) = self.entries.iter().position(|e| e.name == from)
                    {
                        ui.set_selected(self.list, Some(k));
                    }
                }
            }
            Inner::PathSubmit => {
                let typed = String::from(ui.text(self.path).trim());
                let p = fs::path::resolve(&self.dir, &typed);
                match fs::metadata(&p) {
                    Ok(md) if md.is_dir() => {
                        self.navigate(ui, &p);
                        ui.focus(self.list);
                    }
                    Ok(_) if !save => return Some((self.done)(Some(p))),
                    Ok(_) | Err(_) if save => {
                        // A full path for the new file: its folder must exist.
                        let parent = fs::path::parent(&p).unwrap_or("/");
                        if fs::metadata(parent).is_ok_and(|m| m.is_dir()) {
                            self.navigate(ui, parent);
                            ui.set_text(self.name, fs::path::file_name(&p));
                            return self.accept(ui);
                        }
                        self.show_error(ui, &format!("No folder {parent}"));
                    }
                    _ => self.show_error(ui, &format!("{p} does not exist")),
                }
            }
            Inner::Select(i) => {
                if save
                    && let Some(e) = self.entries.get(i)
                    && !e.dir
                {
                    ui.set_text(self.name, &e.name);
                }
            }
            Inner::Activate(i) => {
                if let Some(e) = self.entries.get(i).cloned() {
                    if e.dir {
                        let p = self.chosen(&e.name);
                        self.navigate(ui, &p);
                    } else if save {
                        ui.set_text(self.name, &e.name);
                        return self.accept(ui);
                    } else {
                        return Some((self.done)(Some(self.chosen(&e.name))));
                    }
                }
            }
            Inner::NameSubmit | Inner::Accept => return self.accept(ui),
            Inner::Filter(k) => {
                self.filter = k;
                let d = self.dir.clone();
                self.navigate(ui, &d);
            }
            Inner::NewFolder => {
                ui.set_visible(self.newrow, true);
                ui.set_text(self.newname, "New Folder");
                ui.focus(self.newname);
                ui.select_text(self.newname, 0..10);
            }
            Inner::NewFolderCancel => {
                ui.set_visible(self.newrow, false);
                ui.focus(self.list);
            }
            Inner::NewFolderOk => {
                let name = String::from(ui.text(self.newname).trim());
                if let Some(why) = check_name(&name) {
                    self.show_error(ui, why);
                    return None;
                }
                let p = self.chosen(&name);
                match fs::create_dir(&p) {
                    Ok(()) => {
                        ui.set_visible(self.newrow, false);
                        let d = self.dir.clone();
                        self.navigate(ui, &d);
                        if let Some(k) = self.entries.iter().position(|e| e.name == name) {
                            ui.set_selected(self.list, Some(k));
                        }
                        ui.focus(self.list);
                    }
                    Err(e) => {
                        self.show_error(ui, &format!("Cannot create “{name}”: {}", describe(e)))
                    }
                }
            }
            Inner::Cancel => return Some((self.done)(None)),
            Inner::TypeAhead(c) => {
                self.typed.push(c);
                self.typed_gen = self.typed_gen.wrapping_add(1);
                ui.after(1000, m(Inner::TypeAheadReset(self.typed_gen)));
                let from = ui.selected(self.list).unwrap_or(0);
                // A new first letter searches from the next row; a longer prefix from this one.
                let from = if self.typed.chars().count() == 1 {
                    from + 1
                } else {
                    from
                };
                if let Some(k) = type_ahead(&self.entries, &self.typed, from) {
                    ui.set_selected(self.list, Some(k));
                }
            }
            Inner::TypeAheadReset(g) => {
                if g == self.typed_gen {
                    self.typed.clear();
                }
            }
            Inner::Replace => {
                if let Some(p) = self.replace.take() {
                    return Some((self.done)(Some(p)));
                }
            }
            Inner::KeepEditing => {
                self.replace = None;
                ui.set_visible(self.confirm, false);
                ui.set_visible(self.bottom, true);
                ui.focus(self.name);
            }
            Inner::Button(_) => {}
        }
        None
    }

    fn accept(&mut self, ui: &mut Ui<M>) -> Option<M> {
        if self.opts.mode == FileMode::Open {
            let sel = ui
                .selected(self.list)
                .and_then(|k| self.entries.get(k))
                .cloned();
            match sel {
                Some(e) if e.dir => {
                    let p = self.chosen(&e.name);
                    self.navigate(ui, &p);
                }
                Some(e) => return Some((self.done)(Some(self.chosen(&e.name)))),
                None => {
                    if ui.text(self.path).trim() != self.dir {
                        return self.update(ui, Inner::PathSubmit);
                    }
                    self.show_error(ui, "Select a file.");
                }
            }
            return None;
        }
        let mut name = String::from(ui.text(self.name).trim());
        if let Some(why) = check_name(&name) {
            self.show_error(ui, why);
            ui.focus(self.name);
            return None;
        }
        let ext = self.filter().extensions.first().cloned();
        if let Some(ext) = ext
            && !name.contains('.')
        {
            name.push('.');
            name.push_str(&ext);
        }
        let p = self.chosen(&name);
        match fs::metadata(&p) {
            Ok(md) if md.is_dir() => {
                self.navigate(ui, &p);
                None
            }
            Ok(_) => {
                ui.set_text(
                    self.confirm_text,
                    &format!("“{name}” already exists. Replace it?"),
                );
                ui.set_visible(self.bottom, false);
                ui.set_visible(self.confirm, true);
                ui.focus(self.replace_btn);
                self.replace = Some(p);
                None
            }
            Err(_) => Some((self.done)(Some(p))),
        }
    }
}

/// A short human description of a filesystem error.
pub fn describe(e: vibe_rt::Error) -> &'static str {
    use vibe_rt::Error as E;
    match e {
        E::NOT_FOUND => "it does not exist",
        E::ALREADY_EXISTS => "it already exists",
        E::NOT_DIR => "not a folder",
        E::IS_DIR => "it is a folder",
        E::NO_SPACE => "the disk is full",
        E::READ_ONLY => "the disk is read-only",
        E::NAME_TOO_LONG => "the name is too long",
        E::ACCESS => "access denied",
        E::IO => "disk input/output error",
        _ => "unexpected error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn e(name: &str, dir: bool) -> Entry {
        Entry {
            name: String::from(name),
            dir,
            size: 0,
            mtime: 0,
        }
    }

    #[test]
    fn sorting_filtering_and_type_ahead() {
        let mut v = vec![
            e("b.txt", false),
            e("Zeta", true),
            e(".hidden", false),
            e("a.md", false),
            e("alpha", true),
            e("C.TXT", false),
            e("x.bin", false),
        ];
        let f = FileFilter {
            name: String::from("Text"),
            extensions: vec![String::from("txt"), String::from("md")],
        };
        arrange_entries(&mut v, Some(&f));
        let names: Vec<&str> = v.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["alpha", "Zeta", "a.md", "b.txt", "C.TXT"]);
        assert_eq!(type_ahead(&v, "z", 0), Some(1));
        assert_eq!(type_ahead(&v, "A", 1), Some(2));
        assert_eq!(type_ahead(&v, "a", 3), Some(0), "wraps around");
        assert_eq!(type_ahead(&v, "q", 0), None);
        assert!(!f.matches(".txt") && f.matches("x.TxT") && !f.matches("txt"));
    }

    #[test]
    fn names() {
        assert!(check_name("notes.txt").is_none());
        assert!(
            check_name("").is_some() && check_name("..").is_some() && check_name("a/b").is_some()
        );
    }
}
