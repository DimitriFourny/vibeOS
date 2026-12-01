//! The Files app: state, messages and their handling.

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use files_core::fmt::{self, Clock};
use files_core::history::History;
use files_core::kinds::{self, FOLDER, Opener, Sniffed};
use files_core::listing::{Col, Entry, Listing, Sort};
use files_core::names;
use files_core::path::{file_name, is_within, join, parent, resolve};
use files_core::plan::{self, Choice, Mode, PlanError, Source, Step};
use vibe_app::Context;
use vibe_app::dialogs::{DialogMsg, Dialogs, MessageBox};
use vibe_rt::channel::Channel;
use vibe_rt::error::Error;
use vibe_rt::fs::{self, File};
use vibe_rt::println;
use vibe_rt::process::Command;
use vibe_rt::time::Instant;
use vibe_ui::*;

use crate::errors;
use crate::jobs::{self, Job, LoadState, SizeState, Waker};
use crate::ops::{self, OpKind, OpState};
use crate::places::{HOME, Places};
use crate::view::{self, SIDEBAR_W, W};

/// The text editor, by convention: `/bin/editor <path>`.
const EDITOR: &str = "/bin/editor";

/// Commands from menus, toolbar buttons and shortcuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cmd {
    Open,
    OpenText,
    NewFolder,
    NewFile,
    Rename,
    Delete,
    Copy,
    Cut,
    Paste,
    Duplicate,
    SelectAll,
    CopyPath,
    Properties,
    FolderProperties,
    ToggleHidden,
}

#[derive(Clone)]
pub enum Msg {
    Back,
    Forward,
    Up,
    Refresh,
    PathSubmit,
    Filter,
    Place(usize),
    Location(usize),
    Select,
    Activate(usize),
    Context(usize),
    Header(usize),
    Key(Key, Modifiers),
    Focus(bool),
    Resized(Size),
    Wake,
    Cmd(Cmd),
    More,
    DialogEdit,
    DialogOk,
    DialogCancel,
    Conflict(Choice),
    ApplyAll(bool),
    CancelOp,
    ShowOpBar(u32),
    DismissInfo,
    CloseRequested,
    /// Events of the shared dialogs (`vibe_app::dialogs`).
    Dialog(DialogMsg),
    DeleteAnswer(Option<usize>),
    /// Desktop time zone and 12/24-hour clock changed.
    Clock(i32, bool),
}

impl From<DialogMsg> for Msg {
    fn from(m: DialogMsg) -> Msg {
        Msg::Dialog(m)
    }
}

/// Builds an in-window dialog card on the toolkit's modal layer (dimmed window, input
/// confined to the card, focus restored when it closes).
fn modal_card(ui: &mut Ui<Msg>, f: impl FnOnce(&mut Builder<'_, Msg>)) {
    ui.open_modal(|b| {
        b.card().width(400).spacing(12).children(f);
    });
}

/// A directory load in progress.
struct Load {
    job: Arc<Job<LoadState>>,
    /// Reloading the folder on screen (swap when complete) rather than opening a new one
    /// (show rows as they come).
    refresh: bool,
    acc: Vec<Entry>,
    /// Names to select when done (empty: keep the current selection on refresh).
    select: Vec<String>,
    t0: u64,
    first_ms: Option<u64>,
}

/// A file operation in progress.
struct Op {
    job: Arc<Job<OpState>>,
    serial: u32,
    bar: bool,
    /// The clipboard was a cut: empty it when the move succeeded.
    clear_clip: bool,
}

struct Clip {
    mode: Mode,
    items: Vec<Source>,
}

enum NameFor {
    NewFolder,
    NewFile,
    Rename { old: String, is_dir: bool },
}

enum Dialog {
    None,
    Name {
        what: NameFor,
        field: WidgetId,
        error: WidgetId,
        ok: WidgetId,
    },
    Delete {
        items: Vec<(String, bool)>,
    },
    Conflict {
        steps: Vec<Step>,
        mode: Mode,
        clear_clip: bool,
        at: usize,
        all: bool,
    },
    Props {
        size: WidgetId,
        contains: WidgetId,
        job: Option<Arc<Job<SizeState>>>,
    },
}

/// What is selected, by value.
struct Sel {
    name: String,
    is_dir: bool,
    size: u64,
    ty: u8,
}

pub struct Files {
    cx: Context<Msg>,
    w: W,
    rx: Channel,
    waker: Waker,
    cwd: String,
    /// The current folder is on a read-only filesystem.
    ro: bool,
    history: History,
    load: Option<Load>,
    load_error: Option<Error>,
    op: Option<Op>,
    op_gen: u32,
    clip: Option<Clip>,
    dialog: Dialog,
    dialogs: Dialogs<Msg>,
    typeahead: String,
    typeahead_at: u64,
    /// (mtime, entry count) of the folder when it was loaded: skip refreshes on focus
    /// when it did not change.
    stamp: (u64, u64),
    sidebar: bool,
    clock: Clock,
    quit_after_op: bool,
    /// When the last load finished (ms): focus changes right after it need no refresh.
    loaded_at: u64,
}

fn now_ms() -> u64 {
    Instant::now().as_nanos() / 1_000_000
}

fn quoted(s: &str) -> String {
    format!("\u{201c}{s}\u{201d}")
}

/// The name shown for a folder (title, messages).
fn display_name(path: &str) -> &str {
    match path {
        "/" => "System",
        "/data" => "Data disk",
        HOME => "Home",
        p => file_name(p),
    }
}

fn dir_stamp(path: &str) -> (u64, u64) {
    fs::metadata(path).map_or((0, 0), |m| (m.mtime, m.size))
}

/// Local time zone from the kernel command line (`tz=<minutes>`, as the desktop uses).
fn tz_minutes() -> i32 {
    let cmd = vibe_rt::sysinfo::cmdline().unwrap_or_default();
    for a in cmd.split_whitespace() {
        if let Some(v) = a.strip_prefix("tz=")
            && let Ok(m) = v.parse::<i32>()
            && (-24 * 60..=24 * 60).contains(&m)
        {
            return m;
        }
    }
    0
}

impl Files {
    pub fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>, start: Option<String>, home: bool) -> Files {
        let (rx, waker) = jobs::wake_channel().expect("files: wake channel");
        let clock = Clock::new(vibe_rt::time::wall_clock_ns().unwrap_or(0), tz_minutes());
        let data = fs::metadata("/data").is_ok_and(|m| m.is_dir());
        let mut w = W::default();
        view::build(
            ui,
            &mut w,
            Places::favourites(home),
            Places::locations(data),
            Listing::new(clock),
        );
        let mut f = Files {
            cx: cx.clone(),
            w,
            rx,
            waker,
            cwd: String::new(),
            ro: false,
            history: History::new(),
            load: None,
            load_error: None,
            op: None,
            op_gen: 0,
            clip: None,
            dialog: Dialog::None,
            dialogs: Dialogs::new(),
            typeahead: String::new(),
            typeahead_at: 0,
            stamp: (0, 0),
            sidebar: true,
            clock,
            quit_after_op: false,
            loaded_at: 0,
        };
        if cx
            .watch(&f.rx, vibe_rt::abi::signals::READABLE, |_| Msg::Wake)
            .is_err()
        {
            println!("files: cannot watch the worker channel");
        }
        ui.on_key(|k, m, _| Some(Msg::Key(k, m)));
        cx.watch_settings(|s| Msg::Clock(s.tz_minutes, s.clock_24h));
        ui.on_focus_change(Msg::Focus);
        ui.on_resize(Msg::Resized);
        ui.on_close_requested(Msg::CloseRequested);
        f.adapt(ui, ui.size());
        let arrow = f.model(ui).sort_arrow();
        ui.set_list_sort(f.w.list, arrow);
        let mut note = None;
        let target = match start {
            Some(p) => {
                // A relative path is taken from the working directory, like every
                // command-line program does (`files home` typed in `/data`).
                let p = resolve(&vibe_rt::env::current_dir(), HOME, &p);
                match fs::metadata(&p) {
                    Ok(m) if m.is_dir() => p,
                    Ok(_) => {
                        // A file: show it selected in its folder.
                        let dir = String::from(parent(&p).unwrap_or("/"));
                        f.go(ui, dir, false, vec![String::from(file_name(&p))]);
                        ui.focus(f.w.list);
                        return f;
                    }
                    Err(e) => {
                        note = Some(format!(
                            "Can\u{2019}t open {}: {}",
                            quoted(&p),
                            errors::reason(e)
                        ));
                        if home {
                            String::from(HOME)
                        } else {
                            String::from("/")
                        }
                    }
                }
            }
            None if home => String::from(HOME),
            None => String::from("/"),
        };
        f.go(ui, target, false, Vec::new());
        if let Some(n) = note {
            f.info(ui, &n, true);
        } else if !data {
            f.info(
                ui,
                "No data disk is attached: only the read-only system is available.",
                false,
            );
        }
        ui.focus(f.w.list);
        f
    }

    // ---- model access ------------------------------------------------------------------------

    fn model<'u>(&self, ui: &'u Ui<Msg>) -> &'u Listing {
        ui.list_model::<Listing>(self.w.list)
            .expect("the file list holds a Listing")
    }

    fn model_mut<'u>(&self, ui: &'u mut Ui<Msg>) -> &'u mut Listing {
        ui.list_model_mut::<Listing>(self.w.list)
            .expect("the file list holds a Listing")
    }

    fn selection(&self, ui: &Ui<Msg>) -> Vec<Sel> {
        let m = self.model(ui);
        ui.selection(self.w.list)
            .into_iter()
            .filter_map(|r| m.get(r))
            .map(|e| Sel {
                name: String::from(&*e.name),
                is_dir: e.is_dir(),
                size: e.size,
                ty: e.ty,
            })
            .collect()
    }

    fn selected_names(&self, ui: &Ui<Msg>) -> Vec<String> {
        self.selection(ui).into_iter().map(|s| s.name).collect()
    }

    /// Selects the rows showing `names` (the first one becomes the cursor).
    fn select_names(&self, ui: &mut Ui<Msg>, names: &[String]) {
        let m = self.model(ui);
        let set: BTreeSet<&str> = names.iter().map(String::as_str).collect();
        let first = names.first().and_then(|n| m.row_of(n));
        let mut rows: Vec<usize> = Vec::with_capacity(names.len());
        if let Some(f) = first {
            rows.push(f);
        }
        for r in 0..m.rows() {
            if Some(r) != first && m.get(r).is_some_and(|e| set.contains(&*e.name)) {
                rows.push(r);
            }
        }
        ui.set_selection(self.w.list, &rows);
    }

    // ---- navigation ----------------------------------------------------------------------------

    /// Opens folder `path`; `push` records the current one in the history.
    fn go(&mut self, ui: &mut Ui<Msg>, path: String, push: bool, select: Vec<String>) {
        // A prefix typed in the previous folder must not leak into this one ("Doc", Enter,
        // "notes" typed quickly would otherwise search for "docnotes").
        self.typeahead.clear();
        if push && path != self.cwd && !self.cwd.is_empty() {
            self.history.visit(&self.cwd);
        }
        let same = path == self.cwd;
        self.cwd = path;
        self.hide_info(ui);
        if !same {
            ui.set_text(self.w.search, "");
        }
        self.start_load(ui, same, select);
        self.chrome(ui);
    }

    /// Path field, title, buttons, sidebar highlight, volume info.
    fn chrome(&mut self, ui: &mut Ui<Msg>) {
        ui.set_text(self.w.path, &self.cwd);
        ui.set_title(&format!("Files \u{2014} {}", display_name(&self.cwd)));
        ui.set_enabled(self.w.back, self.history.can_back());
        ui.set_enabled(self.w.forward, self.history.can_forward());
        ui.set_enabled(self.w.up, parent(&self.cwd).is_some());
        for (list, places) in [(self.w.favourites, true), (self.w.locations, false)] {
            let k = ui
                .list_model::<Places>(list)
                .and_then(|p| p.index_of(&self.cwd));
            let _ = places;
            ui.set_selected(list, k);
        }
        self.volume(ui);
    }

    /// Free space, read-only state.
    fn volume(&mut self, ui: &mut Ui<Msg>) {
        match fs::statfs(&self.cwd) {
            Ok(s) => {
                self.ro = s.read_only();
                let total = s.total_bytes();
                let text = if self.ro && s.has_errors() {
                    String::from("Read-only (disk error)")
                } else if self.ro {
                    format!("Read-only \u{b7} {}", fmt::size(total))
                } else {
                    format!(
                        "{} free of {}",
                        fmt::size(s.avail_bytes()),
                        fmt::size(total)
                    )
                };
                ui.set_text(self.w.free, &text);
                let used = if total > 0 {
                    1.0 - s.avail_bytes() as f32 / total as f32
                } else {
                    0.0
                };
                ui.set_value(self.w.usage, used);
                ui.set_visible(self.w.usage, !self.ro);
            }
            Err(_) => {
                self.ro = true;
                ui.set_text(self.w.free, "");
                ui.set_visible(self.w.usage, false);
            }
        }
        ui.set_visible(self.w.lock, self.ro);
        ui.set_enabled(self.w.new_folder, !self.ro);
    }

    fn start_load(&mut self, ui: &mut Ui<Msg>, refresh: bool, select: Vec<String>) {
        if let Some(l) = self.load.take() {
            l.job.cancel();
        }
        self.load_error = None;
        if !refresh {
            let old = self.model(ui);
            let mut l = Listing::new(self.clock);
            l.cols = old.cols.clone();
            l.sort = old.sort;
            l.show_hidden = old.show_hidden;
            ui.set_list_model(self.w.list, l);
        }
        self.stamp = dir_stamp(&self.cwd);
        match jobs::load_dir(self.cwd.clone(), &self.waker) {
            Ok(job) => {
                self.load = Some(Load {
                    job,
                    refresh,
                    acc: Vec::new(),
                    select,
                    t0: now_ms(),
                    first_ms: None,
                })
            }
            Err(e) => self.info(
                ui,
                &format!("Can\u{2019}t list this folder: {}", errors::reason(e)),
                true,
            ),
        }
        self.status(ui);
    }

    fn refresh(&mut self, ui: &mut Ui<Msg>, select: Vec<String>) {
        let cwd = self.cwd.clone();
        self.go(ui, cwd, false, select);
    }

    fn poll_load(&mut self, ui: &mut Ui<Msg>) {
        let Some(l) = &mut self.load else { return };
        let (batch, done, error, count) = {
            let mut st = l.job.state.lock();
            (core::mem::take(&mut st.batch), st.done, st.error, st.count)
        };
        if l.refresh {
            l.acc.extend(batch);
        } else if !batch.is_empty() {
            l.first_ms.get_or_insert(now_ms() - l.t0);
            let keep = if ui.selection(self.w.list).is_empty() {
                Vec::new()
            } else {
                self.selected_names(ui)
            };
            self.model_mut(ui).append(batch);
            if !keep.is_empty() {
                self.select_names(ui, &keep);
            }
        }
        if !done {
            ui.set_text(self.w.status, &format!("Loading\u{2026} {count} items"));
            return;
        }
        let Some(l) = self.load.take() else { return };
        self.loaded_at = now_ms();
        let ms = self.loaded_at - l.t0;
        if let Some(e) = error {
            if l.refresh && e == Error::NOT_FOUND {
                // The folder went away under us: show the nearest one that still exists.
                let mut p = String::from(parent(&self.cwd).unwrap_or("/"));
                while !fs::exists(&p) {
                    p = String::from(parent(&p).unwrap_or("/"));
                }
                let gone = self.cwd.clone();
                self.history.prune(|h| is_within(h, &gone));
                self.go(ui, p, false, Vec::new());
                self.info(
                    ui,
                    &format!(
                        "The folder {} no longer exists.",
                        quoted(display_name(&gone))
                    ),
                    false,
                );
                return;
            }
            self.load_error = Some(e);
        }
        if l.refresh {
            let keep = if l.select.is_empty() {
                self.selected_names(ui)
            } else {
                l.select
            };
            self.model_mut(ui).set_entries(l.acc);
            self.select_names(ui, &keep);
        } else if !l.select.is_empty() {
            self.select_names(ui, &l.select);
        }
        let n = self.model(ui).total();
        println!(
            "files: listed {} ({} entries): first rows {} ms, complete {} ms{}",
            self.cwd,
            n,
            l.first_ms.unwrap_or(ms),
            ms,
            if l.refresh { " (refresh)" } else { "" }
        );
        self.status(ui);
    }

    /// Re-reads the folder if it may have changed while the window was in the background.
    fn refresh_if_changed(&mut self, ui: &mut Ui<Msg>) {
        if self.load.is_some()
            || !matches!(self.dialog, Dialog::None)
            || self.ro
            || now_ms() < self.loaded_at + 1000
        {
            return;
        }
        // Folder times catch entries added, removed and renamed; small folders are reloaded
        // anyway so that size changes of files written in place show up too.
        if dir_stamp(&self.cwd) != self.stamp || self.model(ui).total() < 2000 {
            let keep = self.selected_names(ui);
            self.start_load(ui, true, keep);
            self.volume(ui);
        }
    }

    // ---- status ------------------------------------------------------------------------------

    fn status(&mut self, ui: &mut Ui<Msg>) {
        let sel = self.selection(ui);
        let m = self.model(ui);
        let (rows, total) = (m.rows(), m.total());
        let filtered = !m.filter().is_empty();
        let hidden = m.hidden_count();
        let mut s = if self.load.is_some() && rows == 0 {
            String::from("Loading\u{2026}")
        } else if filtered {
            format!(
                "{rows} of {} match",
                fmt::count(total as u64, "item", "items")
            )
        } else {
            let mut t = fmt::count(rows as u64, "item", "items");
            if hidden > 0 {
                t.push_str(&format!(" ({hidden} hidden)"));
            }
            t
        };
        match sel.len() {
            0 => {}
            1 => {
                let e = &sel[0];
                let what = if e.is_dir {
                    fmt::items(e.size)
                } else {
                    fmt::size(e.size)
                };
                s.push_str(&format!("  \u{b7}  {} selected ({what})", quoted(&e.name)));
            }
            k => {
                let bytes: u64 = sel.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
                let dirs = sel.iter().filter(|e| e.is_dir).count();
                let mut t = format!("  \u{b7}  {k} selected");
                if dirs == k {
                    t.push_str(&format!(
                        " ({})",
                        fmt::count(dirs as u64, "folder", "folders")
                    ));
                } else if dirs > 0 {
                    t.push_str(&format!(
                        " ({}, {})",
                        fmt::count(dirs as u64, "folder", "folders"),
                        fmt::size(bytes)
                    ));
                } else {
                    t.push_str(&format!(" ({})", fmt::size(bytes)));
                }
                s.push_str(&t);
            }
        }
        ui.set_text(self.w.status, &s);
        self.placeholder(ui);
    }

    /// The empty / error state over the list.
    fn placeholder(&mut self, ui: &mut Ui<Msg>) {
        let m = self.model(ui);
        let (rows, total, filter) = (m.rows(), m.total(), m.filter().is_empty());
        let show = rows == 0 && (self.load.is_none() || self.load_error.is_some());
        if show {
            let (icon_dim, title, detail) = if let Some(e) = self.load_error {
                (
                    false,
                    String::from("Can\u{2019}t open this folder"),
                    format!("Because {}", errors::reason(e)),
                )
            } else if !filter {
                let f = String::from(ui.text(self.w.search));
                (
                    true,
                    String::from("No matches"),
                    format!("Nothing in this folder matches {}.", quoted(f.trim())),
                )
            } else if total > 0 {
                (
                    true,
                    String::from("Only hidden items"),
                    String::from("Show them with Ctrl+H."),
                )
            } else if self.ro {
                (true, String::from("This folder is empty"), String::new())
            } else {
                (
                    true,
                    String::from("This folder is empty"),
                    String::from("Right-click to create a folder or a file."),
                )
            };
            let _ = icon_dim;
            ui.set_text(self.w.empty_title, &title);
            ui.set_text(self.w.empty_detail, &detail);
        }
        ui.set_visible(self.w.empty, show);
    }

    fn info(&mut self, ui: &mut Ui<Msg>, text: &str, error: bool) {
        println!("files: {} {}", if error { "error:" } else { "note:" }, text);
        ui.set_text(self.w.info_text, text);
        ui.set_visible(self.w.info_error, error);
        ui.set_visible(self.w.info_note, !error);
        ui.set_visible(self.w.info, true);
    }

    fn hide_info(&mut self, ui: &mut Ui<Msg>) {
        ui.set_visible(self.w.info, false);
    }

    // ---- layout ------------------------------------------------------------------------------

    /// Adapts to the window size: the sidebar goes below 640 px, columns drop as the list
    /// narrows, secondary toolbar buttons hide on small windows.
    fn adapt(&mut self, ui: &mut Ui<Msg>, size: Size) {
        // Thresholds and column widths are logical, like every builder size.
        let k = ui.scale();
        let size = Size::new(k.logical(size.w), k.logical(size.h));
        self.sidebar = size.w >= 640;
        ui.set_visible(self.w.sidebar, self.sidebar);
        let small = size.w < 600;
        ui.set_visible(self.w.refresh, !small);
        ui.set_visible(self.w.new_folder, !small);
        let list_w = size.w - if self.sidebar { SIDEBAR_W } else { 0 };
        let cols = Col::for_width(list_w);
        if cols != self.model(ui).cols {
            self.model_mut(ui).cols = cols;
            let (c, arrow) = (self.model(ui).columns(), self.model(ui).sort_arrow());
            ui.set_columns(self.w.list, c);
            ui.set_list_sort(self.w.list, arrow);
        }
    }

    // ---- opening -------------------------------------------------------------------------------

    fn activate(&mut self, ui: &mut Ui<Msg>, row: usize) {
        let Some((name, ty)) = self
            .model(ui)
            .get(row)
            .map(|e| (String::from(&*e.name), e.ty))
        else {
            return;
        };
        self.open(ui, &name, ty, false);
    }

    fn open(&mut self, ui: &mut Ui<Msg>, name: &str, ty: u8, force_text: bool) {
        let path = join(&self.cwd, name);
        if ty == FOLDER {
            self.go(ui, path, true, Vec::new());
            return;
        }
        let t = kinds::get(ty);
        let how = if force_text {
            Opener::Text
        } else {
            match t.open {
                Opener::Sniff => match sniff(&path) {
                    Some(Sniffed::Elf) => Opener::Run,
                    Some(Sniffed::Text) => Opener::Text,
                    _ => Opener::Nothing,
                },
                o => o,
            }
        };
        match how {
            Opener::Run => match Command::new(&path).spawn() {
                Ok(p) => println!("files: launched {} (pid {})", path, p.pid()),
                Err(e) => self.info(ui, &errors::failed("open", name, e), true),
            },
            Opener::Text => {
                if !fs::exists(EDITOR) {
                    self.info(
                        ui,
                        &format!(
                            "{} is a text file, but no text editor is installed ({EDITOR}).",
                            quoted(name)
                        ),
                        true,
                    );
                    return;
                }
                match Command::new(EDITOR).arg(&path).spawn() {
                    Ok(_) => println!("files: opened {} with {}", path, EDITOR),
                    Err(e) => self.info(ui, &errors::failed("open", name, e), true),
                }
            }
            _ => {
                let kind = if ty == kinds::FILE {
                    "this kind of file"
                } else {
                    t.kind
                };
                self.info(
                    ui,
                    &format!("vibeOS has no app to open {} ({kind}).", quoted(name)),
                    false,
                );
            }
        }
    }

    // ---- menus ---------------------------------------------------------------------------------

    fn item_menu(&mut self, ui: &mut Ui<Msg>) {
        let sel = self.selection(ui);
        if sel.is_empty() {
            return;
        }
        let one = sel.len() == 1;
        let dir = one && sel[0].is_dir;
        let rw = !self.ro;
        let mut items = vec![
            MenuItem::new("Open", Msg::Cmd(Cmd::Open))
                .icon(Icon::Folder)
                .shortcut("Enter")
                .enabled(one),
        ];
        if one && !dir {
            items.push(
                MenuItem::new("Open with Text Editor", Msg::Cmd(Cmd::OpenText))
                    .icon(Icon::FileText),
            );
        }
        items.extend([
            MenuItem::separator(),
            MenuItem::new("Cut", Msg::Cmd(Cmd::Cut))
                .shortcut("Ctrl+X")
                .enabled(rw),
            MenuItem::new("Copy", Msg::Cmd(Cmd::Copy))
                .icon(Icon::Copy)
                .shortcut("Ctrl+C"),
            MenuItem::new("Duplicate", Msg::Cmd(Cmd::Duplicate))
                .shortcut("Ctrl+D")
                .enabled(rw),
            MenuItem::new("Rename\u{2026}", Msg::Cmd(Cmd::Rename))
                .icon(Icon::Edit)
                .shortcut("F2")
                .enabled(rw && one),
            MenuItem::separator(),
            MenuItem::new("Copy Path", Msg::Cmd(Cmd::CopyPath)),
            MenuItem::new("Properties", Msg::Cmd(Cmd::Properties))
                .icon(Icon::Info)
                .shortcut("Alt+Enter"),
            MenuItem::separator(),
            MenuItem::new("Delete\u{2026}", Msg::Cmd(Cmd::Delete))
                .icon(Icon::Trash)
                .danger()
                .shortcut("Del")
                .enabled(rw),
        ]);
        let at = ui.pointer().unwrap_or_default();
        ui.popup_menu(at, items, None);
    }

    fn folder_menu(&mut self, ui: &mut Ui<Msg>, at: Point) {
        let rw = !self.ro;
        let hidden = self.model(ui).show_hidden;
        let items = vec![
            MenuItem::new("New Folder\u{2026}", Msg::Cmd(Cmd::NewFolder))
                .icon(Icon::Folder)
                .shortcut("Ctrl+Shift+N")
                .enabled(rw),
            MenuItem::new("New Empty File\u{2026}", Msg::Cmd(Cmd::NewFile))
                .icon(Icon::File)
                .enabled(rw),
            MenuItem::separator(),
            MenuItem::new("Paste", Msg::Cmd(Cmd::Paste))
                .shortcut("Ctrl+V")
                .enabled(rw && self.clip.is_some()),
            MenuItem::new("Select All", Msg::Cmd(Cmd::SelectAll)).shortcut("Ctrl+A"),
            MenuItem::separator(),
            MenuItem::new(
                if hidden {
                    "Hide Hidden Files"
                } else {
                    "Show Hidden Files"
                },
                Msg::Cmd(Cmd::ToggleHidden),
            )
            .icon(Icon::Eye)
            .shortcut("Ctrl+H"),
            MenuItem::new("Refresh", Msg::Refresh)
                .icon(Icon::Refresh)
                .shortcut("F5"),
            MenuItem::new("Folder Properties", Msg::Cmd(Cmd::FolderProperties)).icon(Icon::Info),
        ];
        ui.popup_menu(at, items, None);
    }

    /// The toolbar's "More" menu: the folder menu, plus the places when the sidebar is
    /// hidden (small windows).
    fn more_menu(&mut self, ui: &mut Ui<Msg>) {
        let r = ui.rect(self.w.more);
        let at = Point::new(r.right(), r.bottom());
        if self.sidebar {
            self.folder_menu(ui, at);
            return;
        }
        let rw = !self.ro;
        let mut items = vec![
            MenuItem::new("New Folder\u{2026}", Msg::Cmd(Cmd::NewFolder))
                .icon(Icon::Folder)
                .enabled(rw),
            MenuItem::new("Paste", Msg::Cmd(Cmd::Paste)).enabled(rw && self.clip.is_some()),
            MenuItem::new("Refresh", Msg::Refresh)
                .icon(Icon::Refresh)
                .shortcut("F5"),
            MenuItem::separator(),
        ];
        for (list, msg) in [
            (self.w.favourites, Msg::Place as fn(usize) -> Msg),
            (self.w.locations, Msg::Location),
        ] {
            if let Some(p) = ui.list_model::<Places>(list) {
                for (k, pl) in
                    p.0.iter()
                        .enumerate()
                        .filter(|(k, _)| list == self.w.locations || *k == 0)
                {
                    items.push(
                        MenuItem::new(pl.name, msg(k))
                            .icon(pl.icon)
                            .enabled(pl.available),
                    );
                }
            }
        }
        ui.popup_menu(at, items, None);
    }

    // ---- commands ------------------------------------------------------------------------------

    fn busy(&mut self, ui: &mut Ui<Msg>) -> bool {
        if self.op.is_some() {
            self.info(
                ui,
                "Another operation is still running: wait for it or cancel it.",
                false,
            );
            return true;
        }
        false
    }

    fn read_only(&mut self, ui: &mut Ui<Msg>) -> bool {
        if self.ro {
            let what = if self.cwd == "/" || !is_within(&self.cwd, "/data") {
                "the read-only system image"
            } else {
                "a read-only disk"
            };
            self.info(
                ui,
                &format!(
                    "{} is on {what}: it can\u{2019}t be changed.",
                    quoted(display_name(&self.cwd))
                ),
                true,
            );
            return true;
        }
        false
    }

    fn command(&mut self, ui: &mut Ui<Msg>, c: Cmd) {
        match c {
            Cmd::Open => {
                if let Some(r) = ui
                    .selected(self.w.list)
                    .filter(|r| ui.selection(self.w.list).contains(r))
                {
                    self.activate(ui, r);
                }
            }
            Cmd::OpenText => {
                if let [s] = &self.selection(ui)[..] {
                    let (n, ty) = (s.name.clone(), s.ty);
                    self.open(ui, &n, ty, true);
                }
            }
            Cmd::NewFolder | Cmd::NewFile => {
                if self.read_only(ui) {
                    return;
                }
                let dir = c == Cmd::NewFolder;
                let base = if dir { "New folder" } else { "Untitled.txt" };
                let cwd = self.cwd.clone();
                let name = names::unique_name(base, dir, |n| fs::exists(&join(&cwd, n)));
                let what = if dir {
                    NameFor::NewFolder
                } else {
                    NameFor::NewFile
                };
                self.name_dialog(ui, what, &name, dir);
            }
            Cmd::Rename => {
                if self.read_only(ui) {
                    return;
                }
                if let [s] = &self.selection(ui)[..] {
                    let (n, d) = (s.name.clone(), s.is_dir);
                    self.name_dialog(
                        ui,
                        NameFor::Rename {
                            old: n.clone(),
                            is_dir: d,
                        },
                        &n,
                        d,
                    );
                }
            }
            Cmd::Delete => {
                let sel = self.selection(ui);
                if sel.is_empty() || self.read_only(ui) || self.busy(ui) {
                    return;
                }
                self.delete_dialog(ui, sel);
            }
            Cmd::Copy | Cmd::Cut => {
                let sel = self.selection(ui);
                if sel.is_empty() || (c == Cmd::Cut && self.read_only(ui)) {
                    return;
                }
                let items: Vec<Source> = sel
                    .iter()
                    .map(|s| Source {
                        path: join(&self.cwd, &s.name),
                        is_dir: s.is_dir,
                    })
                    .collect();
                let text = items
                    .iter()
                    .map(|s| s.path.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                ui.request(Request::SetClipboard(text));
                let n = items.len();
                self.clip = Some(Clip {
                    mode: if c == Cmd::Copy {
                        Mode::Copy
                    } else {
                        Mode::Move
                    },
                    items,
                });
                let verb = if c == Cmd::Copy { "copy" } else { "move" };
                let what = if n == 1 {
                    quoted(&sel[0].name)
                } else {
                    format!("{n} items")
                };
                ui.set_text(
                    self.w.status,
                    &format!("Ready to {verb} {what}: open a folder and paste (Ctrl+V)."),
                );
            }
            Cmd::Paste => self.paste(ui),
            Cmd::Duplicate => {
                let sel = self.selection(ui);
                if sel.is_empty() || self.read_only(ui) || self.busy(ui) {
                    return;
                }
                let items: Vec<Source> = sel
                    .iter()
                    .map(|s| Source {
                        path: join(&self.cwd, &s.name),
                        is_dir: s.is_dir,
                    })
                    .collect();
                self.start_paste(ui, items, Mode::Copy, false);
            }
            Cmd::SelectAll => {
                let n = self.model(ui).rows();
                let all: Vec<usize> = (0..n).collect();
                ui.set_selection(self.w.list, &all);
                ui.focus(self.w.list);
                self.status(ui);
            }
            Cmd::CopyPath => {
                let sel = self.selection(ui);
                let text = if sel.is_empty() {
                    self.cwd.clone()
                } else {
                    sel.iter()
                        .map(|s| join(&self.cwd, &s.name))
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                ui.request(Request::SetClipboard(text));
            }
            Cmd::Properties => {
                let sel = self.selection(ui);
                if sel.is_empty() {
                    self.props_dialog(ui, Vec::new());
                } else {
                    self.props_dialog(ui, sel);
                }
            }
            Cmd::FolderProperties => self.props_dialog(ui, Vec::new()),
            Cmd::ToggleHidden => {
                let keep = self.selected_names(ui);
                let m = self.model_mut(ui);
                let on = !m.show_hidden;
                m.set_show_hidden(on);
                self.select_names(ui, &keep);
                self.status(ui);
            }
        }
    }

    // ---- paste and operations ----------------------------------------------------------------

    fn paste(&mut self, ui: &mut Ui<Msg>) {
        let Some(clip) = &self.clip else {
            self.info(ui, "Nothing to paste: copy or cut something first.", false);
            return;
        };
        let (items, mode) = (clip.items.clone(), clip.mode);
        if self.read_only(ui) || self.busy(ui) {
            return;
        }
        // Sources may have gone since they were copied.
        let items: Vec<Source> = items.into_iter().filter(|s| fs::exists(&s.path)).collect();
        if items.is_empty() {
            self.clip = None;
            self.info(ui, "The copied items no longer exist.", true);
            return;
        }
        self.start_paste(ui, items, mode, mode == Mode::Move);
    }

    fn start_paste(&mut self, ui: &mut Ui<Msg>, items: Vec<Source>, mode: Mode, clear_clip: bool) {
        let steps = match plan::plan(&items, &self.cwd, mode, fs::exists) {
            Ok(s) => s,
            Err(PlanError::IntoItself(n)) => {
                let verb = if mode == Mode::Copy { "copy" } else { "move" };
                self.info(
                    ui,
                    &format!("Can\u{2019}t {verb} the folder {} into itself.", quoted(&n)),
                    true,
                );
                return;
            }
        };
        if steps.is_empty() {
            return;
        }
        match steps.iter().position(|s| s.conflict) {
            Some(at) => self.conflict_dialog(ui, steps, mode, clear_clip, at, false),
            None => self.run_paste(ui, steps, mode, clear_clip),
        }
    }

    fn run_paste(&mut self, ui: &mut Ui<Msg>, steps: Vec<Step>, mode: Mode, clear_clip: bool) {
        if steps.is_empty() {
            return;
        }
        match ops::paste(steps, mode, &self.waker) {
            Ok(job) => self.started(ui, job, clear_clip),
            Err(e) => self.info(
                ui,
                &format!("Couldn\u{2019}t start: {}", errors::reason(e)),
                true,
            ),
        }
    }

    fn started(&mut self, ui: &mut Ui<Msg>, job: Arc<Job<OpState>>, clear_clip: bool) {
        self.op_gen += 1;
        self.op = Some(Op {
            job,
            serial: self.op_gen,
            bar: false,
            clear_clip,
        });
        // Quick operations finish before the bar would flash.
        ui.after(300, Msg::ShowOpBar(self.op_gen));
    }

    fn op_text(st: &OpState) -> String {
        let what = if st.top == 1 {
            String::new()
        } else {
            format!(" {} items", st.top)
        };
        if st.preparing {
            return format!("Preparing to {}{what}\u{2026}", st.kind.verb());
        }
        let mut t = String::from(st.kind.progressive());
        if !st.current.is_empty() {
            t.push_str(&format!(" {}", quoted(&st.current)));
        }
        let mut parts: Vec<String> = Vec::new();
        if st.items_total > 1 {
            parts.push(format!(
                "{} of {} items",
                fmt::grouped(st.items_done),
                fmt::grouped(st.items_total)
            ));
        }
        if st.bytes_total > 0 {
            parts.push(format!(
                "{} of {}",
                fmt::size(st.bytes_done),
                fmt::size(st.bytes_total)
            ));
        }
        if !parts.is_empty() {
            t.push_str(" \u{2014} ");
            t.push_str(&parts.join(", "));
        }
        t
    }

    fn poll_op(&mut self, ui: &mut Ui<Msg>) {
        let Some(op) = &self.op else { return };
        let st = op.job.state.lock();
        if !st.done {
            if op.bar {
                let (t, f) = (Self::op_text(&st), st.fraction());
                drop(st);
                ui.set_text(self.w.op_text, &t);
                ui.set_value(self.w.op_progress, f);
            }
            return;
        }
        let kind = st.kind;
        let error = st.error.clone();
        let canceled = st.canceled;
        let finished = st.finished.clone();
        let (bytes, items_done, top) = (st.bytes_done, st.items_done, st.top);
        let ms = (st.ended_ns - st.started_ns) / 1_000_000;
        drop(st);
        let clear = op.clear_clip;
        self.op = None;
        ui.set_visible(self.w.opbar, false);
        let rate = (bytes * 1000).checked_div(ms).unwrap_or(0);
        println!(
            "files: {} {}: {} items, {} bytes in {} ms ({}/s){}",
            kind.verb(),
            if error.is_some() {
                "failed"
            } else if canceled {
                "canceled"
            } else {
                "done"
            },
            items_done,
            bytes,
            ms,
            fmt::size(rate),
            error
                .as_ref()
                .map(|(e, p)| format!(" at {p}: {e:?}"))
                .unwrap_or_default()
        );
        if let Some((e, p)) = error {
            let mut msg = errors::failed(kind.verb(), file_name(&p), e);
            if top > 1 {
                msg.push_str(&format!(" ({} of {top} done.)", finished.len()));
            }
            self.info(ui, &msg, true);
        } else if canceled {
            self.info(
                ui,
                &format!("Canceled. {} of {top} items were done.", finished.len()),
                false,
            );
        } else if clear {
            self.clip = None;
        }
        let select: Vec<String> = if kind == OpKind::Delete {
            Vec::new()
        } else {
            finished
                .iter()
                .filter(|d| parent(d) == Some(self.cwd.as_str()))
                .map(|d| String::from(file_name(d)))
                .collect()
        };
        if kind != OpKind::Copy {
            let gone: Vec<String> = finished.clone();
            self.history.prune(|h| gone.iter().any(|g| is_within(h, g)));
        }
        if fs::exists(&self.cwd) {
            let info_shown = ui.is_visible(self.w.info);
            self.start_load(ui, true, select);
            self.volume(ui);
            if !info_shown {
                self.hide_info(ui);
            }
        } else {
            self.refresh(ui, Vec::new());
        }
        if self.quit_after_op {
            self.cx.quit(0);
        }
    }

    // ---- dialogs -------------------------------------------------------------------------------

    /// Records the dialog the modal layer (built just before) shows.
    fn show_dialog(&mut self, _ui: &mut Ui<Msg>, d: Dialog) {
        self.dialog = d;
    }

    fn close_dialog(&mut self, ui: &mut Ui<Msg>) {
        if let Dialog::Props { job: Some(j), .. } = &self.dialog {
            j.cancel();
        }
        self.dialog = Dialog::None;
        ui.close_modal();
        ui.focus(self.w.list);
    }

    fn name_dialog(&mut self, ui: &mut Ui<Msg>, what: NameFor, initial: &str, is_dir: bool) {
        let (title, verb) = match &what {
            NameFor::NewFolder => (String::from("New Folder"), "Create"),
            NameFor::NewFile => (String::from("New Empty File"), "Create"),
            NameFor::Rename { is_dir: true, .. } => (String::from("Rename Folder"), "Rename"),
            NameFor::Rename { .. } => (String::from("Rename File"), "Rename"),
        };
        let place = format!("In {}", quoted(display_name(&self.cwd)));
        let (mut field, mut error, mut ok) = (WidgetId::NONE, WidgetId::NONE, WidgetId::NONE);
        modal_card(ui, |b| {
            b.column().spacing(2).children(|b| {
                b.heading(&title);
                b.caption(&place);
            });
            b.text_field(initial)
                .on_change(Msg::DialogEdit)
                .on_submit(Msg::DialogOk)
                .bind(&mut field);
            b.label("")
                .small()
                .tone(Tone::Danger)
                .max_lines(2)
                .bind(&mut error);
            b.row().spacing(8).children(|b| {
                b.spacer();
                b.button("Cancel")
                    .cancel_button()
                    .on_click(Msg::DialogCancel);
                b.button(verb)
                    .primary()
                    .default_button()
                    .on_click(Msg::DialogOk)
                    .bind(&mut ok);
            });
        });
        self.show_dialog(
            ui,
            Dialog::Name {
                what,
                field,
                error,
                ok,
            },
        );
        ui.focus(field);
        ui.select_text(field, names::stem_range(initial, is_dir));
        self.check_name(ui);
    }

    /// Validates the name field: `Ok(name)` when the button may be pressed.
    fn check_name(&mut self, ui: &mut Ui<Msg>) -> Option<String> {
        let Dialog::Name {
            what,
            field,
            error,
            ok,
        } = &self.dialog
        else {
            return None;
        };
        let (field, error, ok) = (*field, *error, *ok);
        let name = String::from(ui.text(field));
        let old = match what {
            NameFor::Rename { old, .. } => Some(old.as_str()),
            _ => None,
        };
        let verdict = match names::validate(&name) {
            Err(names::NameError::Empty) => Err(String::new()),
            Err(e) => Err(e.message()),
            Ok(()) if Some(name.as_str()) == old => Ok(name),
            Ok(()) => match fs::metadata(&join(&self.cwd, &name)) {
                Ok(m) => Err(format!(
                    "A {} with this name already exists here.",
                    if m.is_dir() { "folder" } else { "file" }
                )),
                Err(_) => Ok(name),
            },
        };
        let (msg, good) = match &verdict {
            Ok(_) => (String::new(), true),
            Err(m) => (m.clone(), false),
        };
        ui.set_text(error, &msg);
        ui.set_enabled(ok, good);
        verdict.ok()
    }

    fn name_ok(&mut self, ui: &mut Ui<Msg>) {
        let Some(name) = self.check_name(ui) else {
            return;
        };
        let Dialog::Name { what, error, .. } = &self.dialog else {
            return;
        };
        let error = *error;
        let path = join(&self.cwd, &name);
        let (r, verb) = match what {
            NameFor::NewFolder => (fs::create_dir(&path), "create"),
            NameFor::NewFile => (File::create_new(&path).map(drop), "create"),
            NameFor::Rename { old, .. } if *old == name => {
                self.close_dialog(ui);
                return;
            }
            NameFor::Rename { old, .. } => {
                let from = join(&self.cwd, old);
                // `rename` replaces silently: make sure nothing appeared meanwhile.
                let r = if fs::exists(&path) {
                    Err(Error::ALREADY_EXISTS)
                } else {
                    fs::rename(&from, &path)
                };
                if r.is_ok() {
                    self.history.prune(|h| is_within(h, &from));
                    if let Some(c) = &mut self.clip {
                        c.items.retain(|s| !is_within(&s.path, &from));
                    }
                    println!("files: renamed {} -> {}", from, path);
                }
                (r, "rename")
            }
        };
        match r {
            Ok(()) => {
                if verb == "create" {
                    println!("files: created {}", path);
                }
                self.close_dialog(ui);
                self.start_load(ui, true, vec![name]);
                self.volume(ui);
            }
            Err(e) => {
                let shown = name.as_str();
                ui.set_text(error, &errors::failed(verb, shown, e));
                println!("files: error: {} {}: {:?}", verb, path, e);
            }
        }
    }

    fn delete_dialog(&mut self, ui: &mut Ui<Msg>, sel: Vec<Sel>) {
        let n = sel.len();
        let dirs = sel.iter().filter(|s| s.is_dir).count();
        let title = if n == 1 {
            format!("Delete {}?", quoted(&sel[0].name))
        } else {
            format!("Delete {n} items?")
        };
        let body = match (n, dirs) {
            (1, 1) if sel[0].size > 0 => format!(
                "The folder and everything in it ({}) will be permanently deleted. This can\u{2019}t be undone.",
                fmt::items(sel[0].size).to_lowercase()
            ),
            (1, 1) => String::from("The empty folder will be permanently deleted."),
            (1, _) => {
                String::from("The file will be permanently deleted. This can\u{2019}t be undone.")
            }
            (_, 0) => String::from(
                "These files will be permanently deleted. This can\u{2019}t be undone.",
            ),
            _ => String::from(
                "These items, and everything in the selected folders, will be permanently deleted. This can\u{2019}t be undone.",
            ),
        };
        // The desktop's standard confirmation (Delete is the default: Enter confirms).
        self.dialogs.message(
            ui,
            MessageBox::new(&title, &body)
                .icon(Icon::Trash)
                .destructive("Delete")
                .cancel("Cancel"),
            Msg::DeleteAnswer,
        );
        let items = sel
            .into_iter()
            .map(|s| (join(&self.cwd, &s.name), s.is_dir))
            .collect();
        self.show_dialog(ui, Dialog::Delete { items });
    }

    /// The delete confirmation was answered (`Some(0)`: Delete).
    fn delete_answer(&mut self, ui: &mut Ui<Msg>, k: Option<usize>) {
        let Dialog::Delete { items } = core::mem::replace(&mut self.dialog, Dialog::None) else {
            return;
        };
        ui.focus(self.w.list);
        if k != Some(0) {
            return;
        }
        let n = items.len();
        match ops::delete(items, &self.waker) {
            Ok(job) => {
                println!("files: deleting {n} items");
                self.started(ui, job, false);
            }
            Err(e) => self.info(
                ui,
                &format!("Couldn\u{2019}t start: {}", errors::reason(e)),
                true,
            ),
        }
    }

    /// The desktop time zone or clock style changed: dates are re-made by a reload.
    fn set_clock(&mut self, ui: &mut Ui<Msg>, tz: i32, h24: bool) {
        let clock = Clock::new(vibe_rt::time::wall_clock_ns().unwrap_or(0), tz).with_24h(h24);
        self.dialogs.set_clock(tz, h24);
        if clock == self.clock {
            return;
        }
        self.clock = clock;
        if !self.cwd.is_empty() && self.load.is_none() {
            self.start_load(ui, true, Vec::new());
        }
    }

    fn conflict_dialog(
        &mut self,
        ui: &mut Ui<Msg>,
        steps: Vec<Step>,
        mode: Mode,
        clear_clip: bool,
        at: usize,
        all: bool,
    ) {
        let s = &steps[at];
        let name = String::from(file_name(&s.dst));
        let existing_dir = fs::metadata(&s.dst).is_ok_and(|m| m.is_dir());
        let others = steps[at + 1..].iter().filter(|s| s.conflict).count();
        let taken = |p: &str| fs::exists(p) || steps.iter().any(|o| o.dst == p);
        let mut probe = s.clone();
        plan::resolve(&mut probe, Choice::KeepBoth, taken);
        let both = String::from(file_name(&probe.dst));
        let body = format!(
            "{} {} already exists in {}.",
            if existing_dir {
                "A folder named"
            } else {
                "A file named"
            },
            quoted(&name),
            quoted(display_name(&self.cwd)),
        );
        let hint = format!("Keep Both saves the new one as {}.", quoted(&both));
        let replace_note =
            existing_dir.then_some("Replacing a folder deletes everything in it first.");
        modal_card(ui, |b| {
            b.row().spacing(14).align_items(Align::Start).children(|b| {
                b.icon(Icon::Copy, 28).tone(Tone::Accent);
                b.column().spacing(6).fill().children(|b| {
                    b.heading(&format!("{} already exists", quoted(&name)));
                    b.label(&body).wrap();
                    b.label(&hint).small().dim().wrap();
                    if let Some(n) = replace_note {
                        b.label(n).small().dim().wrap();
                    }
                });
            });
            if others > 0 {
                b.checkbox(
                    &format!(
                        "Do the same for the {} other conflict{}",
                        others,
                        if others == 1 { "" } else { "s" }
                    ),
                    all,
                )
                .on_toggle(Msg::ApplyAll);
            }
            b.row().spacing(8).children(|b| {
                b.button("Cancel")
                    .flat()
                    .cancel_button()
                    .on_click(Msg::DialogCancel);
                b.spacer();
                b.button("Skip").on_click(Msg::Conflict(Choice::Skip));
                b.button("Replace")
                    .destructive()
                    .on_click(Msg::Conflict(Choice::Replace));
                b.button("Keep Both")
                    .primary()
                    .default_button()
                    .on_click(Msg::Conflict(Choice::KeepBoth));
            });
        });
        self.show_dialog(
            ui,
            Dialog::Conflict {
                steps,
                mode,
                clear_clip,
                at,
                all,
            },
        );
        ui.focus(WidgetId::NONE);
    }

    fn conflict_choice(&mut self, ui: &mut Ui<Msg>, choice: Choice) {
        let Dialog::Conflict {
            steps,
            mode,
            clear_clip,
            at,
            all,
        } = core::mem::replace(&mut self.dialog, Dialog::None)
        else {
            return;
        };
        let mut steps = steps;
        let mut drop_idx: Vec<usize> = Vec::new();
        let last = if all { steps.len() } else { at + 1 };
        for k in at..last {
            if !steps[k].conflict {
                continue;
            }
            let others: Vec<String> = steps
                .iter()
                .enumerate()
                .filter(|(j, _)| *j != k)
                .map(|(_, s)| s.dst.clone())
                .collect();
            let taken = |p: &str| fs::exists(p) || others.iter().any(|o| o == p);
            let mut s = steps[k].clone();
            if plan::resolve(&mut s, choice, taken) {
                steps[k] = s;
            } else {
                steps[k].conflict = false;
                drop_idx.push(k);
            }
        }
        let next = steps.iter().position(|s| s.conflict);
        // Drop skipped steps (indices shift: rebuild the vector).
        let kept: Vec<Step> = steps
            .into_iter()
            .enumerate()
            .filter(|(k, _)| !drop_idx.contains(k))
            .map(|(_, s)| s)
            .collect();
        match next {
            Some(_) => {
                let at = kept.iter().position(|s| s.conflict).unwrap_or(0);
                self.conflict_dialog(ui, kept, mode, clear_clip, at, false);
            }
            None => {
                self.close_dialog(ui);
                self.run_paste(ui, kept, mode, clear_clip);
            }
        }
    }

    fn props_dialog(&mut self, ui: &mut Ui<Msg>, sel: Vec<Sel>) {
        // Rows: (label, value); the size and contents values of folders fill in later.
        let mut rows: Vec<(&str, String)> = Vec::new();
        let (title, icon, kind);
        let mut roots: Vec<(String, bool)> = Vec::new();
        let mut size_text = String::new();
        let mut contains_text: Option<String> = None;
        match &sel[..] {
            [] | [_] => {
                let (path, is_dir, ty) = match &sel[..] {
                    [s] => (join(&self.cwd, &s.name), s.is_dir, s.ty),
                    _ => (self.cwd.clone(), true, FOLDER),
                };
                let m = fs::metadata(&path);
                let t = kinds::get(ty);
                title = String::from(if path == "/" {
                    "System"
                } else {
                    file_name(&path)
                });
                icon = t.icon;
                kind = String::from(t.kind);
                rows.push(("Location", String::from(parent(&path).unwrap_or("/"))));
                match m {
                    Ok(m) => {
                        if is_dir {
                            size_text = String::from("Calculating\u{2026}");
                            contains_text = Some(fmt::items(m.size));
                            roots.push((path.clone(), true));
                        } else {
                            size_text =
                                format!("{} ({} bytes)", fmt::size(m.size), fmt::grouped(m.size));
                        }
                        rows.push(("Created", self.clock.long(m.crtime)));
                        rows.push(("Modified", self.clock.long(m.mtime)));
                        rows.push((
                            "Access",
                            String::from(if m.read_only() {
                                "Read-only"
                            } else {
                                "Read and write"
                            }),
                        ));
                    }
                    Err(e) => rows.push(("Error", errors::reason(e))),
                }
            }
            many => {
                title = format!("{} items", many.len());
                icon = Icon::Copy;
                let dirs = many.iter().filter(|s| s.is_dir).count();
                kind = format!(
                    "{}, {}",
                    fmt::count(dirs as u64, "folder", "folders"),
                    fmt::count((many.len() - dirs) as u64, "file", "files")
                );
                rows.push(("Location", self.cwd.clone()));
                size_text = String::from("Calculating\u{2026}");
                contains_text = Some(String::new());
                roots = many
                    .iter()
                    .map(|s| (join(&self.cwd, &s.name), s.is_dir))
                    .collect();
            }
        }
        let (mut size_id, mut contains_id) = (WidgetId::NONE, WidgetId::NONE);
        modal_card(ui, |b| {
            b.row().spacing(14).children(|b| {
                b.icon(icon, 36).tone(Tone::Accent);
                b.column().spacing(2).fill().children(|b| {
                    b.heading(&title);
                    b.caption(&kind);
                });
            });
            b.separator();
            b.column().spacing(6).children(|b| {
                let row = |b: &mut Builder<'_, Msg>, k: &str, v: &str| -> WidgetId {
                    let mut id = WidgetId::NONE;
                    b.row().spacing(12).align_items(Align::Start).children(|b| {
                        b.label(k).dim().width(84).text_align(TextAlign::Right);
                        b.label(v).fill().max_lines(3).bind(&mut id);
                    });
                    id
                };
                size_id = row(b, "Size", &size_text);
                if let Some(c) = &contains_text {
                    contains_id = row(b, "Contains", c);
                }
                for (k, v) in &rows {
                    row(b, k, v);
                }
            });
            b.row().spacing(8).children(|b| {
                b.spacer();
                b.button("Close")
                    .primary()
                    .default_button()
                    .cancel_button()
                    .on_click(Msg::DialogCancel);
            });
        });
        let job = if roots.iter().any(|r| r.1) || roots.len() > 1 {
            jobs::folder_size(roots, &self.waker).ok()
        } else {
            None
        };
        self.show_dialog(
            ui,
            Dialog::Props {
                size: size_id,
                contains: contains_id,
                job,
            },
        );
        ui.focus(WidgetId::NONE);
    }

    fn poll_props(&mut self, ui: &mut Ui<Msg>) {
        let Dialog::Props {
            size,
            contains,
            job: Some(job),
        } = &self.dialog
        else {
            return;
        };
        let st = *job.state.lock();
        let (size, contains) = (*size, *contains);
        let mut s = format!("{} ({} bytes)", fmt::size(st.bytes), fmt::grouped(st.bytes));
        if !st.done {
            s = format!("{}\u{2026}", fmt::size(st.bytes));
        }
        ui.set_text(size, &s);
        let files = format!(
            "{} {}",
            fmt::grouped(st.files),
            if st.files == 1 { "file" } else { "files" }
        );
        let dirs = format!(
            "{} {}",
            fmt::grouped(st.dirs),
            if st.dirs == 1 { "folder" } else { "folders" }
        );
        let mut c = match (st.files, st.dirs) {
            (0, 0) => String::from("Nothing"),
            (_, 0) => files,
            (0, _) => dirs,
            _ => format!("{files}, {dirs}"),
        };
        if st.unreadable > 0 {
            c.push_str(&format!(" ({} unreadable)", st.unreadable));
        }
        ui.set_text(contains, &c);
        if st.done
            && let Dialog::Props { job, .. } = &mut self.dialog
        {
            *job = None;
        }
    }

    // ---- keyboard ------------------------------------------------------------------------------

    fn key(&mut self, ui: &mut Ui<Msg>, k: Key, m: Modifiers) {
        let focus = ui.focused();
        let in_list = focus.is_none() || focus == Some(self.w.list);
        let plain = !m.ctrl && !m.alt && !m.logo;
        match k {
            Key::Char(c) if m.ctrl && !m.alt => match (c, m.shift) {
                ('c', false) => self.command(ui, Cmd::Copy),
                ('x', false) => self.command(ui, Cmd::Cut),
                ('v', false) => self.command(ui, Cmd::Paste),
                ('d', false) => self.command(ui, Cmd::Duplicate),
                ('a', false) => self.command(ui, Cmd::SelectAll),
                ('h', false) => self.command(ui, Cmd::ToggleHidden),
                ('n', true) => self.command(ui, Cmd::NewFolder),
                ('l', false) => {
                    ui.focus(self.w.path);
                    let n = ui.text(self.w.path).len();
                    ui.select_text(self.w.path, 0..n);
                }
                ('f', false) => {
                    ui.focus(self.w.search);
                    let n = ui.text(self.w.search).len();
                    ui.select_text(self.w.search, 0..n);
                }
                _ => {}
            },
            Key::Delete if plain => self.command(ui, Cmd::Delete),
            Key::F(2) => self.command(ui, Cmd::Rename),
            Key::F(5) => self.update(ui, Msg::Refresh),
            Key::Backspace if plain && in_list => self.update(ui, Msg::Up),
            Key::Up if m.alt => self.update(ui, Msg::Up),
            Key::Left if m.alt => self.update(ui, Msg::Back),
            Key::Right if m.alt => self.update(ui, Msg::Forward),
            Key::Enter if m.alt => self.command(ui, Cmd::Properties),
            Key::Escape => {
                if !ui.text(self.w.search).is_empty() {
                    ui.set_text(self.w.search, "");
                    self.filter(ui);
                    ui.focus(self.w.list);
                } else if focus == Some(self.w.path) || focus == Some(self.w.search) {
                    ui.set_text(self.w.path, &self.cwd);
                    ui.focus(self.w.list);
                } else {
                    ui.set_selection(self.w.list, &[]);
                    self.status(ui);
                }
            }
            Key::Char(c) if plain && in_list && !c.is_control() => self.type_ahead(ui, c),
            _ => {}
        }
    }

    /// Typing a name's first letters jumps to it.
    fn type_ahead(&mut self, ui: &mut Ui<Msg>, c: char) {
        let now = self.cx.now_ms();
        if now.saturating_sub(self.typeahead_at) > 1000 {
            self.typeahead.clear();
        }
        self.typeahead_at = now;
        self.typeahead.extend(c.to_lowercase());
        let cur = ui.selected(self.w.list).unwrap_or(0);
        // A fresh single letter moves on to the next match; a longer prefix stays put if
        // the current row still matches.
        let from = if self.typeahead.chars().count() == 1 {
            cur + 1
        } else {
            cur
        };
        if let Some(r) = self.model(ui).find_prefix(&self.typeahead, from) {
            ui.set_selection(self.w.list, &[r]);
            ui.focus(self.w.list);
            self.status(ui);
        }
    }

    fn filter(&mut self, ui: &mut Ui<Msg>) {
        let keep = self.selected_names(ui);
        let text = String::from(ui.text(self.w.search));
        self.model_mut(ui).set_filter(&text);
        self.select_names(ui, &keep);
        self.status(ui);
    }

    fn path_submit(&mut self, ui: &mut Ui<Msg>) {
        let input = String::from(ui.text(self.w.path));
        let p = resolve(&self.cwd, HOME, &input);
        match fs::metadata(&p) {
            Ok(m) if m.is_dir() => {
                self.go(ui, p, true, Vec::new());
                ui.focus(self.w.list);
            }
            Ok(_) => {
                // A file: open its folder with it selected.
                let dir = String::from(parent(&p).unwrap_or("/"));
                self.go(ui, dir, true, vec![String::from(file_name(&p))]);
                ui.focus(self.w.list);
            }
            Err(e) => {
                let msg = if e == Error::NOT_FOUND {
                    format!("There is no folder {}.", quoted(&p))
                } else {
                    format!("Can\u{2019}t open {}: {}", quoted(&p), errors::reason(e))
                };
                self.info(ui, &msg, true);
            }
        }
    }

    fn sort_by(&mut self, ui: &mut Ui<Msg>, col: usize) {
        let Some(&c) = self.model(ui).cols.get(col) else {
            return;
        };
        let cur = self.model(ui).sort;
        let sort = if cur.col == c {
            Sort {
                col: c,
                asc: !cur.asc,
            }
        } else {
            // Sizes and dates: biggest / newest first.
            Sort {
                col: c,
                asc: matches!(c, Col::Name | Col::Kind),
            }
        };
        let keep = self.selected_names(ui);
        self.model_mut(ui).set_sort(sort);
        let arrow = self.model(ui).sort_arrow();
        ui.set_list_sort(self.w.list, arrow);
        self.select_names(ui, &keep);
    }

    fn place(&mut self, ui: &mut Ui<Msg>, list: WidgetId, k: usize) {
        let Some((path, ok)) = ui
            .list_model::<Places>(list)
            .and_then(|p| p.0.get(k))
            .map(|p| (p.path.clone(), p.available))
        else {
            return;
        };
        if !ok {
            self.chrome(ui);
            self.info(
                ui,
                "This place is on the data disk, which is not attached.",
                true,
            );
            return;
        }
        if path != self.cwd {
            self.go(ui, path, true, Vec::new());
        }
        ui.focus(self.w.list);
    }
}

/// The first bytes of a file, classified.
fn sniff(path: &str) -> Option<Sniffed> {
    let f = File::open(path).ok()?;
    let mut buf = [0u8; 1024];
    let n = f.read(&mut buf).ok()?;
    Some(kinds::sniff(&buf[..n]))
}

impl App for Files {
    type Msg = Msg;

    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Back => {
                if let Some(p) = self.history.back(&self.cwd) {
                    let from = String::from(file_name(&self.cwd));
                    self.go(ui, p, false, vec![from]);
                }
            }
            Msg::Forward => {
                if let Some(p) = self.history.forward(&self.cwd) {
                    self.go(ui, p, false, Vec::new());
                }
            }
            Msg::Up => {
                if let Some(p) = parent(&self.cwd).map(String::from) {
                    let from = String::from(file_name(&self.cwd));
                    self.go(ui, p, true, vec![from]);
                }
            }
            Msg::Refresh => {
                let keep = self.selected_names(ui);
                self.start_load(ui, true, keep);
                self.volume(ui);
            }
            Msg::PathSubmit => self.path_submit(ui),
            Msg::Filter => self.filter(ui),
            Msg::Place(k) => self.place(ui, self.w.favourites, k),
            Msg::Location(k) => self.place(ui, self.w.locations, k),
            Msg::Select => self.status(ui),
            Msg::Activate(r) => self.activate(ui, r),
            Msg::Context(r) => {
                self.status(ui);
                if r == usize::MAX {
                    let at = ui.pointer().unwrap_or_default();
                    self.folder_menu(ui, at);
                } else {
                    self.item_menu(ui);
                }
            }
            Msg::Header(c) => self.sort_by(ui, c),
            Msg::Key(k, m) => self.key(ui, k, m),
            Msg::Focus(true) => self.refresh_if_changed(ui),
            Msg::Focus(false) => {}
            Msg::Resized(s) => self.adapt(ui, s),
            Msg::Wake => {
                jobs::drain(&self.rx);
                self.poll_load(ui);
                self.poll_op(ui);
                self.poll_props(ui);
            }
            Msg::Cmd(c) => self.command(ui, c),
            Msg::More => self.more_menu(ui),
            Msg::DialogEdit => {
                self.check_name(ui);
            }
            Msg::DialogOk => match &self.dialog {
                Dialog::Name { .. } => self.name_ok(ui),
                _ => self.close_dialog(ui),
            },
            Msg::Dialog(m) => self.dialogs.update(ui, m),
            Msg::DeleteAnswer(k) => self.delete_answer(ui, k),
            Msg::Clock(tz, h24) => self.set_clock(ui, tz, h24),
            Msg::DialogCancel => self.close_dialog(ui),
            Msg::Conflict(c) => self.conflict_choice(ui, c),
            Msg::ApplyAll(on) => {
                if let Dialog::Conflict { all, .. } = &mut self.dialog {
                    *all = on;
                }
            }
            Msg::CancelOp => {
                if let Some(op) = &self.op {
                    op.job.cancel();
                    ui.set_text(self.w.op_text, "Canceling\u{2026}");
                }
            }
            Msg::ShowOpBar(serial) => {
                if let Some(op) = &mut self.op
                    && op.serial == serial
                {
                    op.bar = true;
                    let st = op.job.state.lock();
                    let (t, f) = (Self::op_text(&st), st.fraction());
                    drop(st);
                    ui.set_text(self.w.op_text, &t);
                    ui.set_value(self.w.op_progress, f);
                    ui.set_visible(self.w.opbar, true);
                }
            }
            Msg::DismissInfo => self.hide_info(ui),
            Msg::CloseRequested => {
                if let Some(op) = &self.op {
                    // Stop cleanly (no half-written file), then quit.
                    op.job.cancel();
                    self.quit_after_op = true;
                } else {
                    self.cx.quit(0);
                }
            }
        }
    }
}
