//! editor: the vibeOS plain-text editor.
//!
//! `/bin/editor [path]` opens `path` (a missing file becomes a new document saved there);
//! without an argument it starts with an untitled document. `--bench` additionally logs
//! timings, memory and CPU use on the serial console (see `MERGE-NOTES.md` / the report).
//!
//! The text view is the toolkit's text area (`vibe_ui`, line index + damage-tracked
//! painting); this file is the document model around it: files in and out (atomic save,
//! encodings, line endings, see the `editor` library), find/replace, go to line, view
//! options, and the unsaved-changes questions through `vibe_app::dialogs`.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

use editor::doc::{self, LineEnding};
use editor::find;
use editor::save::{self, display_name, group};
use vibe_app::dialogs::{DialogMsg, Dialogs, FileDialog, MessageBox, describe};
use vibe_app::{Context, WindowOptions};
use vibe_rt::fs;
use vibe_rt::println;
use vibe_rt::time::Instant;
use vibe_ui::*;

vibe_rt::entry!(main);

/// Zoom steps (pixels); the theme's monospace size is 100 %.
const SIZES: [f32; 15] = [
    9.0, 10.0, 11.0, 12.0, 13.0, 14.0, 15.0, 16.0, 18.0, 20.0, 22.0, 24.0, 28.0, 32.0, 40.0,
];
/// Documents up to this size are searched on every keystroke in the find field; larger
/// ones after a short pause.
const LIVE_SEARCH_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug)]
enum Msg {
    Changed,
    Cursor,
    Context,
    Menu,
    New,
    NewWindow,
    Open,
    OpenChosen(Option<String>),
    Save,
    SaveAs,
    SaveChosen(Option<String>),
    Revert,
    Close,
    Answer(Option<usize>),
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
    Find,
    Replace,
    FindChanged,
    FindNext,
    FindPrev,
    FindCase(bool),
    Research(u32),
    ReplaceOne,
    ReplaceAll,
    GotoLine,
    GotoSubmit,
    ToggleWrap,
    ToggleNumbers,
    ToggleMono,
    Zoom(i32),
    CloseBars,
    Notice,
    Escape,
    Bench,
    /// Desktop time zone and 12/24-hour clock (dates in the file dialogs).
    Clock(i32, bool),
    Dialog(DialogMsg),
}

impl From<DialogMsg> for Msg {
    fn from(m: DialogMsg) -> Msg {
        Msg::Dialog(m)
    }
}

/// What to do once the user answered "save changes?" (and the save went through).
#[derive(Clone, Debug, PartialEq, Eq)]
enum After {
    Nothing,
    Close,
    New,
    /// Open this file, or ask which one.
    Open(Option<String>),
    Revert,
}

/// Which question the next `Msg::Answer` answers.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Ask {
    None,
    Unsaved(After),
    ChangedOnDisk,
    SaveFailed,
    Revert,
    Info,
}

/// The file behind the text.
struct Doc {
    path: Option<String>,
    ending: LineEnding,
    bom: bool,
    /// Not valid UTF-8: shown with replacement characters, never saved over the original.
    lossy: bool,
    saved_rev: u64,
    /// Modification time when loaded / last saved (0 = unknown).
    mtime: u64,
}

struct Editor {
    cx: Context<Msg>,
    dialogs: Dialogs<Msg>,
    doc: Doc,
    ask: Ask,
    /// Run after a successful save (Save chosen in an unsaved-changes question).
    after_save: After,
    area: WidgetId,
    notice: WidgetId,
    notice_text: WidgetId,
    findbar: WidgetId,
    find_field: WidgetId,
    replace_row: WidgetId,
    replace_field: WidgetId,
    find_count: WidgetId,
    gotobar: WidgetId,
    goto_field: WidgetId,
    goto_hint: WidgetId,
    st_msg: WidgetId,
    st_state: WidgetId,
    st_pos: WidgetId,
    st_lines: WidgetId,
    st_enc: WidgetId,
    st_eol: WidgetId,
    st_zoom: WidgetId,
    title: String,
    matches: Vec<Range<usize>>,
    current: Option<usize>,
    match_case: bool,
    /// Revision of the text the matches were computed on.
    find_rev: u64,
    find_gen: u32,
    zoom: Option<usize>,
    mono: bool,
    bench: bool,
    last_cpu: u64,
}

fn now_us() -> u64 {
    Instant::now().as_nanos() / 1000
}

impl Editor {
    fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> Editor {
        let mut args = vibe_rt::process::args().skip(1);
        let mut bench = false;
        let mut path = None;
        for a in args.by_ref() {
            match a {
                "--bench" => bench = true,
                p => path = Some(String::from(p)),
            }
        }
        let mut e = Editor {
            cx: cx.clone(),
            dialogs: Dialogs::new(),
            doc: Doc {
                path: None,
                ending: LineEnding::Lf,
                bom: false,
                lossy: false,
                saved_rev: 0,
                mtime: 0,
            },
            ask: Ask::None,
            after_save: After::Nothing,
            area: WidgetId::NONE,
            notice: WidgetId::NONE,
            notice_text: WidgetId::NONE,
            findbar: WidgetId::NONE,
            find_field: WidgetId::NONE,
            replace_row: WidgetId::NONE,
            replace_field: WidgetId::NONE,
            find_count: WidgetId::NONE,
            gotobar: WidgetId::NONE,
            goto_field: WidgetId::NONE,
            goto_hint: WidgetId::NONE,
            st_msg: WidgetId::NONE,
            st_state: WidgetId::NONE,
            st_pos: WidgetId::NONE,
            st_lines: WidgetId::NONE,
            st_enc: WidgetId::NONE,
            st_eol: WidgetId::NONE,
            st_zoom: WidgetId::NONE,
            title: String::new(),
            matches: Vec::new(),
            current: None,
            match_case: false,
            find_rev: u64::MAX,
            find_gen: 0,
            zoom: None,
            mono: true,
            bench,
            last_cpu: 0,
        };
        e.build(ui);
        e.doc.saved_rev = ui.text_revision(e.area);
        ui.on_key(|key, m, _| shortcut(key, m));
        ui.on_close_requested(Msg::Close);
        cx.watch_settings(|s| Msg::Clock(s.tz_minutes, s.clock_24h));
        ui.focus(e.area);
        match path {
            Some(p) => {
                let p = absolute(&p);
                if !e.load(ui, &p) {
                    e.refresh(ui);
                }
            }
            None => e.refresh(ui),
        }
        if bench {
            cx.every(2000, Msg::Bench);
        }
        e
    }

    fn build(&mut self, ui: &mut Ui<Msg>) {
        let opts = TextAreaOptions {
            wrap: true,
            line_numbers: true,
            highlight_line: true,
            read_only: false,
            tab_indents: true,
            indent_width: 4,
            plain: true,
            font_size: None,
        };
        let e = self;
        ui.build(|b| {
            b.column().fill().children(|b| {
                b.row()
                    .insets(Insets::xy(6, 4))
                    .spacing(2)
                    .style(PanelStyle::Toolbar)
                    .children(|b| {
                        b.icon_button(Icon::Menu)
                            .flat()
                            .tooltip("Menu")
                            .on_click(Msg::Menu);
                        b.separator().height(20);
                        b.icon_button(Icon::File)
                            .flat()
                            .tooltip("New (Ctrl+N)")
                            .on_click(Msg::New);
                        b.icon_button(Icon::Folder)
                            .flat()
                            .tooltip("Open… (Ctrl+O)")
                            .on_click(Msg::Open);
                        b.icon_button(Icon::Download)
                            .flat()
                            .tooltip("Save (Ctrl+S)")
                            .on_click(Msg::Save);
                        b.separator().height(20);
                        b.icon_button(Icon::ArrowLeft)
                            .flat()
                            .tooltip("Undo (Ctrl+Z)")
                            .on_click(Msg::Undo);
                        b.icon_button(Icon::ArrowRight)
                            .flat()
                            .tooltip("Redo (Ctrl+Y)")
                            .on_click(Msg::Redo);
                        b.separator().height(20);
                        b.icon_button(Icon::Search)
                            .flat()
                            .tooltip("Find (Ctrl+F)")
                            .on_click(Msg::Find);
                        b.spacer().fill();
                        b.button("Wrap")
                            .flat()
                            .tooltip("Word wrap (Alt+Z)")
                            .on_click(Msg::ToggleWrap);
                        b.icon_button(Icon::Minus)
                            .flat()
                            .tooltip("Zoom out (Ctrl+-)")
                            .on_click(Msg::Zoom(-1));
                        b.icon_button(Icon::Plus)
                            .flat()
                            .tooltip("Zoom in (Ctrl+=)")
                            .on_click(Msg::Zoom(1));
                    });
                e.notice = b
                    .row()
                    .insets(Insets::xy(12, 6))
                    .spacing(8)
                    .style(PanelStyle::Toolbar)
                    .visible(false)
                    .children(|b| {
                        b.icon(Icon::Warning, 18).tone(Tone::Warning);
                        b.label("").fill().bind(&mut e.notice_text);
                        b.icon_button(Icon::Close)
                            .flat()
                            .tooltip("Dismiss")
                            .on_click(Msg::Notice);
                    });
                e.findbar = b
                    .column()
                    .insets(Insets::xy(8, 5))
                    .spacing(5)
                    .style(PanelStyle::Toolbar)
                    .visible(false)
                    .children(|b| {
                        b.row().spacing(6).children(|b| {
                            b.text_field("")
                                .placeholder("Find")
                                .fill()
                                .on_change(Msg::FindChanged)
                                .on_submit(Msg::FindNext)
                                .bind(&mut e.find_field);
                            b.label("")
                                .small()
                                .dim()
                                .min_width(84)
                                .bind(&mut e.find_count);
                            b.icon_button(Icon::ChevronUp)
                                .flat()
                                .tooltip("Previous (Shift+F3)")
                                .on_click(Msg::FindPrev);
                            b.icon_button(Icon::ChevronDown)
                                .flat()
                                .tooltip("Next (F3, Enter)")
                                .on_click(Msg::FindNext);
                            b.checkbox("Match case", false).on_toggle(Msg::FindCase);
                            b.icon_button(Icon::Close)
                                .flat()
                                .tooltip("Close (Escape)")
                                .on_click(Msg::CloseBars);
                        });
                        e.replace_row = b.row().spacing(6).visible(false).children(|b| {
                            b.text_field("")
                                .placeholder("Replace with")
                                .fill()
                                .on_submit(Msg::ReplaceOne)
                                .bind(&mut e.replace_field);
                            b.button("Replace").on_click(Msg::ReplaceOne);
                            b.button("Replace all").on_click(Msg::ReplaceAll);
                        });
                    });
                e.gotobar = b
                    .row()
                    .insets(Insets::xy(8, 5))
                    .spacing(6)
                    .style(PanelStyle::Toolbar)
                    .visible(false)
                    .children(|b| {
                        b.label("Go to line");
                        b.text_field("")
                            .width(120)
                            .on_submit(Msg::GotoSubmit)
                            .bind(&mut e.goto_field);
                        b.label("").small().dim().fill().bind(&mut e.goto_hint);
                        b.button("Go").on_click(Msg::GotoSubmit);
                        b.icon_button(Icon::Close)
                            .flat()
                            .tooltip("Close (Escape)")
                            .on_click(Msg::CloseBars);
                    });
                b.text_area("")
                    .mono()
                    .options(opts)
                    .fill()
                    .on_change(Msg::Changed)
                    .on_select(|_| Msg::Cursor)
                    .on_context_menu(|_| Msg::Context)
                    .bind(&mut e.area);
                b.row()
                    .insets(Insets::xy(12, 4))
                    .spacing(18)
                    .style(PanelStyle::StatusBar)
                    .children(|b| {
                        b.label("").small().dim().fill().bind(&mut e.st_msg);
                        b.label("").small().tone(Tone::Accent).bind(&mut e.st_state);
                        b.label("").small().bind(&mut e.st_pos);
                        b.label("").small().dim().bind(&mut e.st_lines);
                        b.label("UTF-8").small().dim().bind(&mut e.st_enc);
                        b.label("LF").small().dim().bind(&mut e.st_eol);
                        b.label("100%").small().dim().bind(&mut e.st_zoom);
                    });
            });
        });
    }

    // ---- document state ------------------------------------------------------------------

    fn modified(&self, ui: &Ui<Msg>) -> bool {
        ui.text_revision(self.area) != self.doc.saved_rev
    }

    fn name(&self) -> String {
        String::from(display_name(self.doc.path.as_deref()))
    }

    /// Title and status bar.
    fn refresh(&mut self, ui: &mut Ui<Msg>) {
        let t = save::title(&self.name(), self.modified(ui), self.doc.lossy);
        if t != self.title {
            ui.set_title(&t);
            self.title = t;
        }
        self.status_pos(ui);
        let state = if ui.text_options(self.area).read_only {
            "Read-only"
        } else if self.modified(ui) {
            "Modified"
        } else {
            ""
        };
        ui.set_text(self.st_state, state);
        ui.set_text(
            self.st_enc,
            if self.doc.lossy {
                "Not UTF-8"
            } else if self.doc.bom {
                "UTF-8 BOM"
            } else {
                "UTF-8"
            },
        );
        ui.set_text(self.st_eol, self.doc.ending.name());
    }

    fn status_pos(&mut self, ui: &mut Ui<Msg>) {
        let p = ui.text_position(self.area);
        let mut s = format!("Ln {}, Col {}", p.line + 1, p.column + 1);
        if p.selected_chars > 0 {
            s.push_str(&format!(" ({} selected)", group(p.selected_chars)));
        }
        ui.set_text(self.st_pos, &s);
        ui.set_text(self.st_lines, &format!("{} lines", group(p.lines)));
    }

    fn say(&mut self, ui: &mut Ui<Msg>, s: &str) {
        ui.set_text(self.st_msg, s);
    }

    fn notice(&mut self, ui: &mut Ui<Msg>, s: &str) {
        ui.set_text(self.notice_text, s);
        ui.set_visible(self.notice, !s.is_empty());
    }

    fn info(&mut self, ui: &mut Ui<Msg>, title: &str, text: &str) {
        self.ask = Ask::Info;
        self.dialogs.message(
            ui,
            MessageBox::new(title, text)
                .icon(Icon::Warning)
                .button("OK"),
            Msg::Answer,
        );
    }

    // ---- files ---------------------------------------------------------------------------

    /// Opens `path` into this window (no question asked: callers check for changes).
    fn load(&mut self, ui: &mut Ui<Msg>, path: &str) -> bool {
        let t0 = now_us();
        let md = match fs::metadata(path) {
            Ok(m) => m,
            Err(vibe_rt::Error::NOT_FOUND)
                if fs::path::parent(path)
                    .is_some_and(|d| fs::metadata(d).is_ok_and(|m| m.is_dir())) =>
            {
                // A new file at a path that does not exist yet (e.g. `editor notes.txt`).
                self.reset_doc(ui, Some(String::from(path)));
                self.say(ui, "New file");
                return true;
            }
            Err(e) => {
                self.info(
                    ui,
                    "Cannot open file",
                    &format!("“{path}”: {}.", describe(e)),
                );
                return false;
            }
        };
        if md.is_dir() {
            self.info(ui, "Cannot open file", &format!("“{path}” is a folder."));
            return false;
        }
        if md.len() > doc::MAX_BYTES as u64 {
            self.info(
                ui,
                "File too large",
                &format!(
                    "“{}” is {:.1} MB. The editor opens files up to {} MB.",
                    display_name(Some(path)),
                    md.len() as f64 / 1_048_576.0,
                    doc::MAX_BYTES >> 20
                ),
            );
            return false;
        }
        // Room to type without the text's buffer doubling on the first keystroke.
        let slack = (md.len() as usize / 16).clamp(4096, 256 * 1024);
        let mut bytes = Vec::with_capacity(md.len() as usize + slack);
        match fs::File::open(path).and_then(|f| f.read_to_end(&mut bytes)) {
            Ok(_) => {}
            Err(e) => {
                self.info(
                    ui,
                    "Cannot open file",
                    &format!("“{path}”: {}.", describe(e)),
                );
                return false;
            }
        };
        let t1 = now_us();
        let n = bytes.len();
        let d = doc::decode(bytes);
        let t2 = now_us();
        let lossy = d.lossy;
        let indent = doc::detect_indent(&d.text);
        self.doc = Doc {
            path: Some(String::from(path)),
            ending: d.ending,
            bom: d.bom,
            lossy,
            saved_rev: 0,
            mtime: md.modified(),
        };
        ui.load_text(self.area, d.text);
        let mut o = ui.text_options(self.area);
        o.read_only = lossy;
        o.indent_width = indent;
        ui.set_text_options(self.area, o);
        self.doc.saved_rev = ui.text_revision(self.area);
        self.clear_find(ui);
        let ro_disk = fs::statfs(path).is_ok_and(|s| s.read_only());
        if lossy {
            self.notice(ui, "Not valid UTF-8: shown read-only, invalid bytes replaced. Save As keeps a UTF-8 copy.");
        } else if ro_disk {
            self.notice(ui, "This file is on a read-only disk. You can edit it and use Save As to keep a copy on a writable disk.");
        } else {
            self.notice(ui, "");
        }
        self.say(ui, "");
        self.refresh(ui);
        let t3 = now_us();
        let pos = ui.text_position(self.area);
        println!(
            "editor: opened {} ({} bytes, {} lines, {}): read {} us, decode {} us, load {} us",
            path,
            n,
            pos.lines,
            self.doc.ending.name(),
            t1 - t0,
            t2 - t1,
            t3 - t2
        );
        true
    }

    fn reset_doc(&mut self, ui: &mut Ui<Msg>, path: Option<String>) {
        ui.load_text(self.area, String::new());
        let mut o = ui.text_options(self.area);
        o.read_only = false;
        o.indent_width = 4;
        ui.set_text_options(self.area, o);
        self.doc = Doc {
            path,
            ending: LineEnding::Lf,
            bom: false,
            lossy: false,
            saved_rev: ui.text_revision(self.area),
            mtime: 0,
        };
        self.clear_find(ui);
        self.notice(ui, "");
        self.say(ui, "");
        self.refresh(ui);
    }

    /// Writes the document to `path` atomically. Errors are shown; returns success.
    fn write(&mut self, ui: &mut Ui<Msg>, path: &str) -> bool {
        let t0 = now_us();
        let bytes = doc::encode(ui.text(self.area), self.doc.ending, self.doc.bom);
        let existed = fs::exists(path);
        match write_atomic(path, &bytes) {
            Ok(()) => {
                let was_deleted =
                    self.doc.path.as_deref() == Some(path) && self.doc.mtime != 0 && !existed;
                self.doc.path = Some(String::from(path));
                self.doc.saved_rev = ui.text_revision(self.area);
                self.doc.mtime = fs::metadata(path).map(|m| m.modified()).unwrap_or(0);
                if self.doc.lossy {
                    // A copy of the replacement-character text is now a normal UTF-8 file.
                    self.doc.lossy = false;
                    let mut o = ui.text_options(self.area);
                    o.read_only = false;
                    ui.set_text_options(self.area, o);
                }
                self.notice(ui, "");
                ui.text_break_undo(self.area);
                let msg = if was_deleted {
                    format!(
                        "Saved (the file had been deleted on disk) \u{b7} {} bytes",
                        group(bytes.len())
                    )
                } else {
                    format!("Saved \u{b7} {} bytes", group(bytes.len()))
                };
                self.say(ui, &msg);
                self.refresh(ui);
                println!(
                    "editor: saved {} ({} bytes) in {} us",
                    path,
                    bytes.len(),
                    now_us() - t0
                );
                true
            }
            Err(e) => {
                println!("editor: save {} failed: {:?}", path, e);
                let name = display_name(Some(path));
                let why = match e {
                    vibe_rt::Error::READ_ONLY => format!(
                        "“{name}” is on a read-only disk, nothing was written. Use Save As to keep a copy on a writable disk."
                    ),
                    vibe_rt::Error::NO_SPACE => {
                        let free = fs::statfs(path).map(|s| s.avail_bytes()).unwrap_or(0);
                        format!(
                            "There is not enough space on the disk to save “{name}” ({} KB needed, {} KB free). The file on disk was not changed.",
                            bytes.len().div_ceil(1024),
                            free / 1024
                        )
                    }
                    vibe_rt::Error::NOT_FOUND => format!(
                        "The folder of “{name}” no longer exists. Choose another place with Save As."
                    ),
                    vibe_rt::Error::IS_DIR => format!("“{path}” is a folder."),
                    e => format!(
                        "“{name}” could not be saved: {}. The file on disk was not changed.",
                        describe(e)
                    ),
                };
                self.ask = Ask::SaveFailed;
                self.dialogs.message(
                    ui,
                    MessageBox::new("Could not save", &why)
                        .icon(Icon::Warning)
                        .button("Save As…")
                        .cancel("Cancel"),
                    Msg::Answer,
                );
                false
            }
        }
    }

    /// Saves to the current path (or asks for one). Returns true when it is saved now; false
    /// if it failed or a dialog is asking.
    fn save(&mut self, ui: &mut Ui<Msg>) -> bool {
        let Some(path) = self.doc.path.clone().filter(|_| !self.doc.lossy) else {
            self.save_as(ui);
            return false;
        };
        // Changed on disk by someone else since we loaded/saved it?
        if self.doc.mtime != 0
            && let Ok(md) = fs::metadata(&path)
            && md.modified() != self.doc.mtime
        {
            self.ask = Ask::ChangedOnDisk;
            self.dialogs.message(
                ui,
                MessageBox::new("File changed on disk", &format!("“{}” was changed by another program since you opened it. Overwrite it with your version?", self.name()))
                    .icon(Icon::Warning)
                    .destructive("Overwrite")
                    .button("Save As…")
                    .cancel("Cancel"),
                Msg::Answer,
            );
            return false;
        }
        self.write(ui, &path)
    }

    fn save_as(&mut self, ui: &mut Ui<Msg>) {
        let mut name = self.name();
        if self.doc.path.is_none() {
            name = String::from("Untitled.txt");
        }
        let mut d = FileDialog::save(&name).filter(
            "Text files",
            &[
                "txt", "md", "rs", "toml", "conf", "c", "h", "py", "sh", "json", "log",
            ],
        );
        if let Some(dir) = self.doc.path.as_deref().and_then(fs::path::parent)
            && !fs::statfs(dir).is_ok_and(|s| s.read_only())
        {
            d = d.dir(dir);
        }
        self.dialogs.file(ui, d, Msg::SaveChosen);
    }

    /// Runs `a`, first asking to save changes if there are any.
    fn guard(&mut self, ui: &mut Ui<Msg>, a: After) {
        if self.modified(ui) {
            println!("editor: unsaved changes in {}, asking", self.name());
            self.ask = Ask::Unsaved(a.clone());
            let q = match a {
                After::Close => format!("Save changes to “{}” before closing?", self.name()),
                _ => format!("Save changes to “{}” first?", self.name()),
            };
            self.dialogs.message(
                ui,
                MessageBox::new(
                    "Unsaved changes",
                    &format!("{q} Your changes are lost if you don't save them."),
                )
                .icon(Icon::Warning)
                .button("Save")
                .destructive("Don't Save")
                .cancel("Cancel"),
                Msg::Answer,
            );
        } else {
            self.run(ui, a);
        }
    }

    fn run(&mut self, ui: &mut Ui<Msg>, a: After) {
        match a {
            After::Nothing => {}
            After::Close => {
                if self.modified(ui) {
                    println!("editor: closing without saving {}", self.name());
                }
                self.cx.quit(0)
            }
            After::New => {
                self.reset_doc(ui, None);
                ui.focus(self.area);
            }
            After::Open(Some(p)) => {
                self.load(ui, &p);
                ui.focus(self.area);
            }
            After::Open(None) => {
                println!("editor: choosing a file to open");
                let mut d = FileDialog::open().filter(
                    "Text files",
                    &[
                        "txt", "md", "rs", "toml", "conf", "c", "h", "py", "sh", "json", "log",
                    ],
                );
                if let Some(dir) = self.doc.path.as_deref().and_then(fs::path::parent) {
                    d = d.dir(dir);
                }
                self.dialogs.file(ui, d, Msg::OpenChosen);
            }
            After::Revert => {
                if let Some(p) = self.doc.path.clone() {
                    let caret = ui.text_selection(self.area).end;
                    if self.load(ui, &p) {
                        let n = ui.text(self.area).len();
                        ui.select_text(self.area, caret.min(n)..caret.min(n));
                        self.say(ui, "Reverted to the saved version");
                    }
                }
            }
        }
    }

    fn answer(&mut self, ui: &mut Ui<Msg>, k: Option<usize>) {
        match (core::mem::replace(&mut self.ask, Ask::None), k) {
            (Ask::Unsaved(a), Some(0)) => {
                if self.save(ui) {
                    self.run(ui, a);
                } else {
                    // Continues when the Save As / overwrite question is answered.
                    self.after_save = a;
                }
            }
            (Ask::Unsaved(a), Some(_)) => self.run(ui, a),
            (Ask::ChangedOnDisk, Some(0)) => {
                if let Some(p) = self.doc.path.clone()
                    && self.write(ui, &p)
                {
                    let a = core::mem::replace(&mut self.after_save, After::Nothing);
                    self.run(ui, a);
                }
            }
            (Ask::ChangedOnDisk, Some(_)) | (Ask::SaveFailed, Some(0)) => self.save_as(ui),
            (Ask::Revert, Some(0)) => self.run(ui, After::Revert),
            _ => self.after_save = After::Nothing,
        }
    }

    // ---- find / replace ------------------------------------------------------------------

    fn open_find(&mut self, ui: &mut Ui<Msg>, replace: bool) {
        ui.set_visible(self.gotobar, false);
        ui.set_visible(self.findbar, true);
        ui.set_visible(self.replace_row, replace);
        let sel = ui.text_selection(self.area);
        let text = ui.text(self.area);
        if !sel.is_empty() && sel.len() < 200 && !text[sel.clone()].contains('\n') {
            let s = String::from(&text[sel]);
            ui.set_text(self.find_field, &s);
        }
        ui.focus(self.find_field);
        let n = ui.text(self.find_field).len();
        ui.select_text(self.find_field, 0..n);
        self.research(ui);
    }

    fn clear_find(&mut self, ui: &mut Ui<Msg>) {
        self.matches.clear();
        self.current = None;
        self.find_rev = u64::MAX;
        ui.set_highlights(self.area, &[], None);
        ui.set_text(self.find_count, "");
    }

    /// Recomputes the matches and highlights them, the current one at the caret.
    fn research(&mut self, ui: &mut Ui<Msg>) {
        if !ui.is_visible(self.findbar) {
            return;
        }
        let needle = String::from(ui.text(self.find_field));
        if needle.is_empty() {
            self.clear_find(ui);
            return;
        }
        let t0 = now_us();
        self.matches = find::find_all(
            ui.text(self.area),
            &needle,
            self.match_case,
            find::MAX_MATCHES,
        );
        let dt = now_us() - t0;
        if self.bench {
            println!(
                "editor: find {:?}: {} matches in {} us",
                needle,
                self.matches.len(),
                dt
            );
        }
        self.find_rev = ui.text_revision(self.area);
        self.current = find::nearest(&self.matches, ui.text_selection(self.area).start);
        self.show_matches(ui);
    }

    fn show_matches(&mut self, ui: &mut Ui<Msg>) {
        ui.set_highlights(self.area, &self.matches, self.current);
        let n = self.matches.len();
        let s = match (n, self.current) {
            (0, _) => String::from("No results"),
            (n, Some(c)) if n < find::MAX_MATCHES => format!("{} of {}", c + 1, group(n)),
            (n, _) if n >= find::MAX_MATCHES => format!("{}+ matches", group(n)),
            (n, _) => format!("{} matches", group(n)),
        };
        ui.set_text(self.find_count, &s);
    }

    fn find_step(&mut self, ui: &mut Ui<Msg>, forward: bool) {
        if !ui.is_visible(self.findbar) {
            self.open_find(ui, false);
            return;
        }
        if self.find_rev != ui.text_revision(self.area) {
            self.research(ui);
        }
        let sel = ui.text_selection(self.area);
        let Some((k, wrapped)) = find::step(&self.matches, sel, forward) else {
            return;
        };
        self.current = Some(k);
        let r = self.matches[k].clone();
        ui.select_text(self.area, r);
        self.show_matches(ui);
        self.say(
            ui,
            if wrapped {
                if forward {
                    "Search wrapped to the top"
                } else {
                    "Search wrapped to the bottom"
                }
            } else {
                ""
            },
        );
        self.status_pos(ui);
    }

    fn replace_one(&mut self, ui: &mut Ui<Msg>) {
        if ui.text_options(self.area).read_only {
            return;
        }
        if self.find_rev != ui.text_revision(self.area) {
            self.research(ui);
        }
        let sel = ui.text_selection(self.area);
        if self.matches.contains(&sel) {
            let with = String::from(ui.text(self.replace_field));
            ui.replace_text(self.area, sel, &with);
            self.research(ui);
            self.refresh(ui);
        }
        self.find_step(ui, true);
    }

    fn replace_all(&mut self, ui: &mut Ui<Msg>) {
        if ui.text_options(self.area).read_only {
            return;
        }
        self.research(ui);
        if self.matches.is_empty() {
            return;
        }
        let with = String::from(ui.text(self.replace_field));
        let t0 = now_us();
        let n = ui.replace_ranges(self.area, &self.matches, &with);
        if self.bench {
            println!("editor: replace all: {} in {} us", n, now_us() - t0);
        }
        let more = if n >= find::MAX_MATCHES {
            " (search again for more)"
        } else {
            ""
        };
        self.research(ui);
        self.say(
            ui,
            &format!(
                "Replaced {} occurrence{}{more}",
                group(n),
                if n == 1 { "" } else { "s" }
            ),
        );
        self.refresh(ui);
    }

    // ---- view ----------------------------------------------------------------------------

    fn zoom(&mut self, ui: &mut Ui<Msg>, d: i32) {
        let base = ui.theme().mono_size;
        let cur = self
            .zoom
            .unwrap_or_else(|| SIZES.iter().position(|&s| s >= base).unwrap_or(4));
        self.zoom = match d {
            0 => None,
            d => Some((cur as i32 + d).clamp(0, SIZES.len() as i32 - 1) as usize),
        };
        let mut o = ui.text_options(self.area);
        o.font_size = self.zoom.map(|k| SIZES[k]);
        ui.set_text_options(self.area, o);
        let pct = (o.font_size.unwrap_or(base) / base * 100.0 + 0.5) as u32;
        ui.set_text(self.st_zoom, &format!("{pct}%"));
    }

    fn menu(&mut self, ui: &mut Ui<Msg>) {
        let o = ui.text_options(self.area);
        let (u, r) = ui.text_history(self.area);
        let check = |on: bool, it: MenuItem<Msg>| if on { it.icon(Icon::Check) } else { it };
        let items = alloc::vec![
            MenuItem::new("New", Msg::New)
                .shortcut("Ctrl+N")
                .icon(Icon::File),
            MenuItem::new("New Window", Msg::NewWindow).shortcut("Ctrl+Shift+N"),
            MenuItem::new("Open…", Msg::Open)
                .shortcut("Ctrl+O")
                .icon(Icon::Folder),
            MenuItem::new("Save", Msg::Save)
                .shortcut("Ctrl+S")
                .icon(Icon::Download),
            MenuItem::new("Save As…", Msg::SaveAs).shortcut("Ctrl+Shift+S"),
            MenuItem::new("Revert", Msg::Revert)
                .enabled(self.doc.path.is_some() && self.modified(ui)),
            MenuItem::separator(),
            MenuItem::new("Undo", Msg::Undo)
                .shortcut("Ctrl+Z")
                .enabled(u),
            MenuItem::new("Redo", Msg::Redo)
                .shortcut("Ctrl+Y")
                .enabled(r),
            MenuItem::new("Find…", Msg::Find)
                .shortcut("Ctrl+F")
                .icon(Icon::Search),
            MenuItem::new("Replace…", Msg::Replace).shortcut("Ctrl+H"),
            MenuItem::new("Go to Line…", Msg::GotoLine).shortcut("Ctrl+G"),
            MenuItem::separator(),
            check(
                o.wrap,
                MenuItem::new("Word Wrap", Msg::ToggleWrap).shortcut("Alt+Z")
            ),
            check(
                o.line_numbers,
                MenuItem::new("Line Numbers", Msg::ToggleNumbers)
            ),
            check(self.mono, MenuItem::new("Monospace Font", Msg::ToggleMono)),
            MenuItem::new("Zoom In", Msg::Zoom(1)).shortcut("Ctrl+="),
            MenuItem::new("Zoom Out", Msg::Zoom(-1)).shortcut("Ctrl+-"),
            MenuItem::new("Actual Size", Msg::Zoom(0)).shortcut("Ctrl+0"),
            MenuItem::separator(),
            MenuItem::new("Close", Msg::Close)
                .shortcut("Ctrl+W")
                .icon(Icon::Close),
        ];
        let r = ui.rect(ui.root());
        ui.popup_menu(Point::new(r.x + ui.px(8), r.y + ui.px(38)), items, None);
    }

    fn context_menu(&mut self, ui: &mut Ui<Msg>) {
        let (u, r) = ui.text_history(self.area);
        let sel = !ui.text_selection(self.area).is_empty();
        let ro = ui.text_options(self.area).read_only;
        let items = alloc::vec![
            MenuItem::new("Undo", Msg::Undo)
                .shortcut("Ctrl+Z")
                .enabled(u && !ro),
            MenuItem::new("Redo", Msg::Redo)
                .shortcut("Ctrl+Y")
                .enabled(r && !ro),
            MenuItem::separator(),
            MenuItem::new("Cut", Msg::Cut)
                .shortcut("Ctrl+X")
                .enabled(sel && !ro),
            MenuItem::new("Copy", Msg::Copy)
                .shortcut("Ctrl+C")
                .enabled(sel)
                .icon(Icon::Copy),
            MenuItem::new("Paste", Msg::Paste)
                .shortcut("Ctrl+V")
                .enabled(!ro),
            MenuItem::separator(),
            MenuItem::new("Select All", Msg::SelectAll).shortcut("Ctrl+A"),
            MenuItem::new("Find…", Msg::Find).shortcut("Ctrl+F"),
        ];
        let at = ui.pointer().unwrap_or_default();
        ui.popup_menu(at, items, None);
    }

    fn bench_tick(&mut self, ui: &mut Ui<Msg>) {
        self.report_memory(ui);
        let me = vibe_rt::process::pid();
        if let Ok(ps) = vibe_rt::sysinfo::processes()
            && let Some(p) = ps.iter().find(|p| p.pid == me)
        {
            println!(
                "editor: cpu {} us in the last 2 s, mem {} KB",
                (p.cpu_ns - self.last_cpu.min(p.cpu_ns)) / 1000,
                p.mem_bytes / 1024
            );
            self.last_cpu = p.cpu_ns;
        }
        let _ = ui;
    }

    fn report_memory(&mut self, ui: &mut Ui<Msg>) {
        let s = ui.text_stats(self.area);
        println!(
            "editor: text {} KB (capacity {} KB), {} rows, row index {} KB, undo {} KB",
            s.bytes / 1024,
            s.capacity / 1024,
            s.rows,
            s.index_bytes / 1024,
            s.history_bytes / 1024
        );
    }
}

/// Window-wide shortcuts: the keys the focused widget did not use (the text area and the
/// fields handle their editing keys themselves).
fn shortcut(key: Key, m: Modifiers) -> Option<Msg> {
    if m.ctrl && !m.alt {
        return match key {
            Key::Char('n') if m.shift => Some(Msg::NewWindow),
            Key::Char('n') => Some(Msg::New),
            Key::Char('o') => Some(Msg::Open),
            Key::Char('s') if m.shift => Some(Msg::SaveAs),
            Key::Char('s') => Some(Msg::Save),
            Key::Char('w') | Key::Char('q') => Some(Msg::Close),
            Key::Char('f') => Some(Msg::Find),
            Key::Char('h') => Some(Msg::Replace),
            Key::Char('g') => Some(Msg::GotoLine),
            Key::Char('=') | Key::Char('+') => Some(Msg::Zoom(1)),
            Key::Char('-') => Some(Msg::Zoom(-1)),
            Key::Char('0') => Some(Msg::Zoom(0)),
            _ => None,
        };
    }
    match key {
        Key::F(3) => Some(if m.shift {
            Msg::FindPrev
        } else {
            Msg::FindNext
        }),
        Key::Char('z') if m.alt && !m.ctrl => Some(Msg::ToggleWrap),
        Key::Escape => Some(Msg::Escape),
        _ => None,
    }
}

/// `path` made absolute and normalised. A relative path is taken from the working directory,
/// like every command-line program does (`editor home/a.txt` typed in `/data` is
/// `/data/home/a.txt`), not from the home folder.
fn absolute(p: &str) -> String {
    fs::path::resolve("/", &vibe_rt::env::absolute(p))
}

/// The atomic save: temporary file in the same folder, `sync_all`, `rename` over the target,
/// `sync`. On failure the temporary file is removed and the target left as it was.
fn write_atomic(path: &str, bytes: &[u8]) -> vibe_rt::Result<()> {
    if fs::metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(vibe_rt::Error::IS_DIR);
    }
    let mut n = 0;
    let (tmp, f) = loop {
        let tmp = save::temp_path(path, n);
        match fs::File::create_new(&tmp) {
            Ok(f) => break (tmp, f),
            Err(vibe_rt::Error::ALREADY_EXISTS) if n < 16 => {
                // A leftover of a crash mid-save: replace it.
                let _ = fs::remove_file(&tmp);
                n += 1;
            }
            Err(e) => return Err(e),
        }
    };
    let r = f.write_all(bytes).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = r.and_then(|_| fs::rename(&tmp, path)) {
        // Remove the partial copy and commit that now: `sync_all` may already have made it
        // durable, and a full disk needs the space back.
        if let Err(e2) = fs::remove_file(&tmp) {
            println!("editor: cannot remove {}: {:?}", tmp, e2);
        }
        let _ = fs::sync();
        return Err(e);
    }
    let _ = fs::sync();
    Ok(())
}

impl App for Editor {
    type Msg = Msg;

    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        if self.bench {
            let name = format!("{msg:?}");
            let t0 = now_us();
            self.handle(ui, msg);
            let dt = now_us() - t0;
            if dt > 2000 {
                println!("editor: slow update {} {} us", name, dt);
            }
        } else {
            self.handle(ui, msg);
        }
    }
}

impl Editor {
    /// Toolbar and find-bar buttons take the focus when clicked: give it back to where the
    /// user types (the text, or the find field for find-bar buttons).
    fn refocus(&self, ui: &mut Ui<Msg>, msg: &Msg) {
        if ui.modal_open() || ui.popup_open() {
            return;
        }
        let f = ui.focused();
        let typing = [
            self.area,
            self.find_field,
            self.replace_field,
            self.goto_field,
        ];
        if f.is_some_and(|f| typing.contains(&f)) {
            return;
        }
        match msg {
            Msg::FindNext
            | Msg::FindPrev
            | Msg::FindCase(_)
            | Msg::ReplaceOne
            | Msg::ReplaceAll
                if ui.is_visible(self.findbar) =>
            {
                ui.focus(if matches!(msg, Msg::ReplaceOne | Msg::ReplaceAll) {
                    self.replace_field
                } else {
                    self.find_field
                })
            }
            Msg::Undo
            | Msg::Redo
            | Msg::ToggleWrap
            | Msg::ToggleNumbers
            | Msg::ToggleMono
            | Msg::Zoom(_)
            | Msg::Save
            | Msg::Notice => ui.focus(self.area),
            _ => {}
        }
    }

    fn handle(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        self.refocus(ui, &msg);
        match msg {
            Msg::Dialog(m) => self.dialogs.update(ui, m),
            Msg::Changed => {
                self.refresh(ui);
                if ui.is_visible(self.findbar) && !ui.text(self.find_field).is_empty() {
                    self.find_gen = self.find_gen.wrapping_add(1);
                    ui.after(250, Msg::Research(self.find_gen));
                }
            }
            Msg::Cursor => self.status_pos(ui),
            Msg::Context => self.context_menu(ui),
            Msg::Menu => self.menu(ui),
            Msg::New => self.guard(ui, After::New),
            Msg::NewWindow => {
                if let Err(e) = vibe_rt::process::Command::new("/bin/editor").spawn() {
                    self.say(ui, &format!("Cannot start a new window: {e:?}"));
                }
            }
            Msg::Open => self.guard(ui, After::Open(None)),
            Msg::OpenChosen(Some(p)) => {
                self.load(ui, &p);
                ui.focus(self.area);
            }
            Msg::OpenChosen(None) => ui.focus(self.area),
            Msg::Save => {
                if self.save(ui) {
                    ui.focus(self.area);
                }
            }
            Msg::SaveAs => self.save_as(ui),
            Msg::SaveChosen(Some(p)) => {
                if self.write(ui, &p) {
                    ui.focus(self.area);
                    let a = core::mem::replace(&mut self.after_save, After::Nothing);
                    self.run(ui, a);
                }
            }
            Msg::SaveChosen(None) => {
                self.after_save = After::Nothing;
                ui.focus(self.area);
            }
            Msg::Revert => {
                if self.doc.path.is_some() && self.modified(ui) {
                    self.ask = Ask::Revert;
                    self.dialogs.message(
                        ui,
                        MessageBox::new(
                            "Revert",
                            &format!(
                                "Discard your changes and reload “{}” from the disk?",
                                self.name()
                            ),
                        )
                        .icon(Icon::Warning)
                        .destructive("Revert")
                        .cancel("Cancel"),
                        Msg::Answer,
                    );
                }
            }
            Msg::Close => self.guard(ui, After::Close),
            Msg::Answer(k) => self.answer(ui, k),
            Msg::Undo => {
                ui.text_undo(self.area, false);
                self.refresh(ui);
            }
            Msg::Redo => {
                ui.text_undo(self.area, true);
                self.refresh(ui);
            }
            Msg::Cut | Msg::Copy => {
                let sel = ui.text_selection(self.area);
                if !sel.is_empty() {
                    let s = String::from(&ui.text(self.area)[sel.clone()]);
                    ui.request(Request::SetClipboard(s));
                    if matches!(msg, Msg::Cut) && !ui.text_options(self.area).read_only {
                        ui.replace_text(self.area, sel, "");
                        self.refresh(ui);
                    }
                }
            }
            Msg::Paste => {
                ui.focus(self.area);
                ui.request(Request::GetClipboard);
            }
            Msg::SelectAll => {
                let n = ui.text(self.area).len();
                ui.select_text(self.area, 0..n);
                self.status_pos(ui);
            }
            Msg::Find => self.open_find(ui, false),
            Msg::Replace => self.open_find(ui, true),
            Msg::FindChanged => {
                if ui.text(self.area).len() <= LIVE_SEARCH_BYTES {
                    self.research(ui);
                } else {
                    self.find_gen = self.find_gen.wrapping_add(1);
                    ui.after(150, Msg::Research(self.find_gen));
                }
            }
            Msg::Research(g) => {
                if g == self.find_gen {
                    self.research(ui);
                }
            }
            Msg::FindNext => self.find_step(ui, true),
            Msg::FindPrev => self.find_step(ui, false),
            Msg::FindCase(on) => {
                self.match_case = on;
                self.research(ui);
            }
            Msg::ReplaceOne => self.replace_one(ui),
            Msg::ReplaceAll => self.replace_all(ui),
            Msg::GotoLine => {
                ui.set_visible(self.findbar, false);
                ui.set_visible(self.gotobar, true);
                let p = ui.text_position(self.area);
                ui.set_text(self.goto_hint, &format!("1 – {}", group(p.lines)));
                ui.set_text(self.goto_field, &format!("{}", p.line + 1));
                ui.focus(self.goto_field);
                let n = ui.text(self.goto_field).len();
                ui.select_text(self.goto_field, 0..n);
            }
            Msg::GotoSubmit => {
                let lines = ui.text_position(self.area).lines;
                match ui.text(self.goto_field).trim().parse::<usize>() {
                    Ok(n) if n >= 1 => {
                        let off = ui.line_offset(self.area, n.min(lines) - 1);
                        ui.select_text(self.area, off..off);
                        ui.set_visible(self.gotobar, false);
                        ui.focus(self.area);
                        self.status_pos(ui);
                    }
                    _ => ui.set_text(
                        self.goto_hint,
                        &format!("Type a line number, 1 – {}", group(lines)),
                    ),
                }
            }
            Msg::ToggleWrap => {
                let mut o = ui.text_options(self.area);
                o.wrap = !o.wrap;
                ui.set_text_options(self.area, o);
                self.say(
                    ui,
                    if o.wrap {
                        "Word wrap on"
                    } else {
                        "Word wrap off"
                    },
                );
            }
            Msg::ToggleNumbers => {
                let mut o = ui.text_options(self.area);
                o.line_numbers = !o.line_numbers;
                ui.set_text_options(self.area, o);
            }
            Msg::ToggleMono => {
                self.mono = !self.mono;
                ui.set_role(
                    self.area,
                    if self.mono {
                        TextRole::Mono
                    } else {
                        TextRole::Body
                    },
                );
            }
            Msg::Zoom(d) => self.zoom(ui, d),
            Msg::CloseBars | Msg::Escape => {
                let open = ui.is_visible(self.findbar) || ui.is_visible(self.gotobar);
                if open {
                    ui.set_visible(self.findbar, false);
                    ui.set_visible(self.gotobar, false);
                    self.clear_find(ui);
                    ui.focus(self.area);
                }
            }
            Msg::Notice => self.notice(ui, ""),
            Msg::Bench => self.bench_tick(ui),
            Msg::Clock(tz, h24) => self.dialogs.set_clock(tz, h24),
        }
    }
}

fn main() -> i32 {
    vibe_app::run(
        WindowOptions::new("Editor", 760, 540)
            .min_size(360, 240)
            .app("Editor", Icon::Edit),
        Editor::new,
    )
}
