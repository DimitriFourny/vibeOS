//! terminal: the vibeOS terminal window — a [`vibe_term::Terminal`] in a `vibe_ui` canvas,
//! connected to `/bin/sh` (or `terminal <program> [args]`) through channels.
//!
//! * **Output** is read in bounded batches ([`vibe_rt::session`]) and fed to the terminal; the grid
//!   is painted at most once per displayed frame ([`Context::request_frame`]), only the cells
//!   that changed, and never while minimized. Idle and unfocused: no timer, no wake-up.
//! * **Input**: keys/text through [`keys`]; Ctrl-C interrupts (the `vibe_rt::tty`
//!   convention); Ctrl+Shift+C / Ctrl+Shift+V (or Ctrl/Shift+Insert) copy and paste; mouse
//!   selection (drag; double-click word, triple-click line; Shift+click extends), middle-click
//!   pastes, the wheel and Shift+PgUp/PgDn scroll back; programs that enable mouse reporting
//!   get the pointer (hold Shift to select anyway); right-click opens a menu.
//! * **Size**: the grid follows the window and the program receives `WINSIZE`.
//! * Title from OSC 0/2, colours follow the desktop theme, the cursor blinks only while focused.
//! * The program exiting with 0 closes the window; otherwise the exit status is shown.
//! * Ctrl+Shift+F11 logs the visible text (`terminal: row NN |...`) — for tests.
//! * A startup resource with exactly the secret store's launch rights (the launcher's
//!   `secrets` capability, given to `/bin/terminal /bin/agent` only) is moved into the program
//!   it starts and kept nowhere else; a plain `terminal` (a shell) never has one.

#![no_std]
#![no_main]

extern crate alloc;

mod keys;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_app::{Context, WindowOptions};
use vibe_gfx::{Font, GlyphCache};
use vibe_rt::abi::signals;
use vibe_rt::process::Command;
use vibe_rt::session::{READ_BUDGET, Session, onlcr};
use vibe_rt::tty::WinSize;
use vibe_rt::{println, process};
use vibe_term::{
    Config, Mods, MouseAction, MouseButton as TButton, MouseEvent, MouseMode, Scheme,
    SelectionKind, Terminal,
};
use vibe_ui::*;

use keys::Action;

vibe_rt::entry!(main);

const TITLE: &str = "Terminal";
const DOUBLE_CLICK_MS: u64 = 400;
/// Wheel motion per scrolled line, logical units (a 48-unit notch scrolls 3 lines).
const WHEEL_PX_PER_LINE: i32 = 16;

#[derive(Clone, Debug)]
enum Msg {
    Canvas(CanvasEvent),
    Output,
    Writable,
    Control,
    Exited,
    Frame,
    /// The blink timer set for this time fired.
    Blink(u64),
    /// Paint soon after a key press (the echo usually comes first and is painted with it).
    AfterKey,
    Theme(bool),
    Copy,
    Paste,
    SelectAll,
    ClearScrollback,
}

struct App_ {
    cx: Context<Msg>,
    term: Terminal,
    glyphs: GlyphCache,
    canvas: WidgetId,
    sess: Session,
    /// Watch on the input channel's `WRITABLE` while input is pending.
    writable: Option<vibe_app::SourceId>,
    output_watch: Option<vibe_app::SourceId>,
    ctl_watch: Option<vibe_app::SourceId>,
    title: String,
    /// Bytes for the program, reused.
    out: Vec<u8>,
    /// Program output after `\n` → `\r\n`, reused.
    crlf: Vec<u8>,
    // Pointer state.
    pointer: Point,
    selecting: bool,
    pressed: Option<TButton>,
    last_click: (u64, (u16, u16), u8),
    wheel: i32,
    /// When the pending blink timer fires.
    blink_at: Option<u64>,
    /// Exit status once the program is gone and the window stays.
    exited: Option<i64>,
    start_ms: u64,
    first_output: bool,
    shown_output: bool,
    /// The first canvas size arrived.
    sized: bool,
    /// The UI scale the cell metrics are set for.
    scale: Scale,
    /// After a scale change: the canvas size asked for to keep the grid (cols, rows), which
    /// is kept until that size (or any other the user picks later) arrives.
    /// `(wanted size, grid, size it was asked from)`.
    keep_grid: Option<(Size, (u16, u16), Size)>,
}

/// Font size and padding of the terminal at 100 %.
const FONT_SIZE: f32 = 15.0;
const PADDING: i32 = 8;

/// Sets the terminal's font for UI scale `k`: the largest size (from `15 × k` down, in
/// quarter-pixel steps) whose cell is at most `k ×` the 100 % cell in both directions, with
/// `k ×` the padding. A window sized for `cols × rows` at 100 % and scaled by `k` (which is
/// what the compositor and `vibe_app::run` do) then holds exactly the same grid: the terminal
/// keeps its columns and rows and only its pixel size changes.
fn set_scale(term: &mut Terminal, k: Scale) {
    term.set_font_size(FONT_SIZE, PADDING);
    let base = term.cell_size();
    if k.is_one() {
        return;
    }
    let (max_w, max_h) = (
        base.w * k.percent() as i32 / 100,
        base.h * k.percent() as i32 / 100,
    );
    let mut size = k.pxf(FONT_SIZE);
    let floor = size * 0.8;
    loop {
        term.set_font_size(size, k.px(PADDING));
        let c = term.cell_size();
        if (c.w <= max_w && c.h <= max_h) || size - 0.25 < floor {
            break;
        }
        size -= 0.25;
    }
}

fn win_size(t: &Terminal, px: Size) -> WinSize {
    let (cols, rows) = t.size();
    WinSize {
        cols,
        rows,
        width_px: px.w.clamp(0, u16::MAX as i32) as u16,
        height_px: px.h.clamp(0, u16::MAX as i32) as u16,
    }
}

fn scheme(dark: bool) -> Scheme {
    if dark {
        Scheme::dark()
    } else {
        Scheme::light()
    }
}

impl App_ {
    fn new(
        ui: &mut Ui<Msg>,
        cx: &Context<Msg>,
        term: Terminal,
        sess: Session,
        start_ms: u64,
    ) -> App_ {
        let mut term = term;
        term.set_scheme(scheme(cx.dark()));
        let mut a = App_ {
            cx: cx.clone(),
            term,
            glyphs: GlyphCache::new(256 * 1024),
            canvas: WidgetId::NONE,
            sess,
            writable: None,
            output_watch: None,
            ctl_watch: None,
            title: String::new(),
            out: Vec::new(),
            crlf: Vec::new(),
            pointer: Point::ZERO,
            selecting: false,
            pressed: None,
            last_click: (0, (u16::MAX, 0), 0),
            wheel: 0,
            blink_at: None,
            exited: None,
            start_ms,
            first_output: false,
            shown_output: false,
            sized: false,
            scale: Scale::ONE,
            keep_grid: None,
        };
        let bg = a.term.config().scheme.bg;
        ui.build(|b| {
            b.canvas(bg)
                .fill()
                .focusable()
                .capture_tab()
                .cursor(CursorShape::Text)
                .on_event(Msg::Canvas)
                .bind(&mut a.canvas);
        });
        ui.focus(a.canvas);
        let s = &a.sess;
        a.output_watch = cx
            .watch(s.output(), signals::READABLE | signals::PEER_CLOSED, |_| {
                Msg::Output
            })
            .ok();
        a.ctl_watch = s.control().and_then(|c| {
            cx.watch(c, vibe_rt::tty::Control::SIGNALS, |_| Msg::Control)
                .ok()
        });
        let _ = cx.watch_once(s.process(), signals::TERMINATED, |_| Msg::Exited);
        cx.on_theme_change(Msg::Theme);
        a
    }

    fn frame(&mut self) {
        self.cx.request_frame(Msg::Frame);
    }

    /// Sends what the terminal produced for the program (`self.out`).
    fn flush_out(&mut self) {
        if self.out.is_empty() || self.exited.is_some() {
            self.out.clear();
            return;
        }
        self.sess.send(&self.out);
        self.out.clear();
        self.watch_writable();
    }

    fn watch_writable(&mut self) {
        if self.sess.input_blocked()
            && self.writable.is_none()
            && let Some(input) = self.sess.input()
        {
            self.writable = self
                .cx
                .watch(input, signals::WRITABLE | signals::PEER_CLOSED, |_| {
                    Msg::Writable
                })
                .ok();
        } else if !self.sess.input_blocked()
            && let Some(id) = self.writable.take()
        {
            self.cx.cancel(id);
        }
    }

    fn output(&mut self, ui: &mut Ui<Msg>) {
        let (term, crlf) = (&mut self.term, &mut self.crlf);
        let r = self.sess.read_output(READ_BUDGET, |b| {
            onlcr(b, crlf);
            term.feed(crlf)
        });
        if r > 0 {
            if !self.first_output {
                self.first_output = true;
            }
            let replies = self.term.take_replies();
            self.out.extend_from_slice(&replies);
            self.flush_out();
            let _ = self.term.take_bell();
            if self.term.title() != self.title {
                self.title = String::from(self.term.title());
                let t = if self.title.is_empty() {
                    TITLE
                } else {
                    self.title.as_str()
                };
                ui.set_title(t);
            }
            self.frame();
        }
        if self.sess.output_closed()
            && let Some(id) = self.output_watch.take()
        {
            self.cx.cancel(id);
        }
    }

    fn paint(&mut self, ui: &mut Ui<Msg>) {
        let now = self.cx.now_ms();
        let due = self.term.next_deadline(now).is_some_and(|d| d <= now);
        if self.term.needs_paint() || due {
            let (term, glyphs) = (&mut self.term, &mut self.glyphs);
            ui.draw_canvas_damage(self.canvas, |d| term.paint(&mut d.canvas, glyphs, now));
            if self.first_output && !self.shown_output {
                self.shown_output = true;
                println!(
                    "terminal: first output painted {} ms after start",
                    now.saturating_sub(self.start_ms)
                );
            }
        }
        if let Some(d) = self.term.next_deadline(now)
            && self.blink_at.is_none_or(|b| d < b)
        {
            self.blink_at = Some(d);
            ui.after(d.saturating_sub(now).max(1), Msg::Blink(d));
        }
    }

    fn exited(&mut self, ui: &mut Ui<Msg>) {
        // Show whatever the program wrote last (bounded: a background job of it may still
        // be writing).
        for _ in 0..16 {
            if self.sess.output_closed() {
                break;
            }
            let (term, crlf) = (&mut self.term, &mut self.crlf);
            let n = self.sess.read_output(READ_BUDGET, |b| {
                onlcr(b, crlf);
                term.feed(crlf)
            });
            if n == 0 {
                break;
            }
        }
        let code = self.sess.try_status().unwrap_or(-1);
        println!("terminal: program exited with {}", code);
        if code == 0 {
            ui.close();
            return;
        }
        self.exited = Some(code);
        let what = match code {
            vibe_rt::abi::EXIT_KILLED => String::from("killed"),
            vibe_rt::abi::EXIT_PANIC => String::from("crashed (panic)"),
            vibe_rt::abi::EXIT_FAULT => String::from("crashed (memory fault)"),
            c => format!("exited with code {c}"),
        };
        // Reset attributes, hide the cursor, leave the alternate screen if a program used it.
        let msg = format!(
            "\x1b[0m\x1b[?1049l\x1b[?25l\r\n\x1b[2m[process {what} \u{2014} press a key to close]\x1b[0m"
        );
        self.term.feed(msg.as_bytes());
        self.frame();
    }

    fn key(&mut self, ui: &mut Ui<Msg>, key: Key, m: Modifiers) {
        if self.exited.is_some() {
            if !matches!(keys::map(key, m), Action::Copy) {
                ui.close();
            }
            return;
        }
        if key == Key::F(11) && m.ctrl && m.shift {
            self.dump();
            return;
        }
        match keys::map(key, m) {
            Action::Send(k, mods) => {
                let sent = self.term.key(k, mods, &mut self.out);
                self.flush_out();
                if sent {
                    // The echo usually follows within a frame: paint with it, not before.
                    ui.after(30, Msg::AfterKey);
                } else {
                    self.frame(); // scrolled back
                }
            }
            Action::Interrupt => {
                self.term.scroll_to_bottom();
                // A tty's INTR: never held back behind input waiting for room, which it
                // drops (what the program's queue took stays ahead of it).
                self.sess.discard_pending_input();
                self.watch_writable();
                let _ = self.sess.interrupt();
                self.frame();
            }
            Action::Copy => self.copy(ui),
            Action::Paste => ui.request(Request::GetClipboard),
            Action::Ignore => {}
        }
    }

    fn copy(&mut self, ui: &mut Ui<Msg>) {
        if let Some(t) = self.term.selection_text()
            && !t.is_empty()
        {
            ui.request(Request::SetClipboard(t));
        }
    }

    fn cell(&self, p: Point) -> (u16, u16) {
        self.term.cell_at(p)
    }

    fn mouse_report(&mut self, action: MouseAction, mods: Mods) -> bool {
        if self.term.modes().mouse == MouseMode::Off || self.exited.is_some() {
            return false;
        }
        let (col, row) = self.cell(self.pointer);
        let sent = self.term.mouse(
            MouseEvent {
                action,
                col,
                row,
                mods,
            },
            &mut self.out,
        );
        self.flush_out();
        sent
    }

    fn canvas(&mut self, ui: &mut Ui<Msg>, ev: CanvasEvent) {
        match ev {
            CanvasEvent::Resized(size) => {
                let k = ui.scale();
                let rescaled = k != self.scale;
                if rescaled {
                    self.scale = k;
                    set_scale(&mut self.term, k);
                    let p = k.percent() as usize;
                    self.glyphs = GlyphCache::new(256 * 1024 * p * p / 10_000);
                    // Same grid, new cell size: ask for exactly the window that holds it (the
                    // compositor scaled the window, but cells are whole pixels).
                    let grid = self.term.size();
                    let want = self.term.pixel_size_for(grid.0, grid.1);
                    if want != size {
                        let c = ui.rect(self.canvas);
                        let extra = Size::new(ui.size().w - c.w, ui.size().h - c.h);
                        self.cx
                            .request_size(Size::new(want.w + extra.w, want.h + extra.h));
                        self.keep_grid = Some((want, grid, size));
                    }
                }
                if let Some((_, grid, from)) = self.keep_grid {
                    if size == from && self.term.size() == grid {
                        // The window is still on its way to `want`: keep the grid.
                        self.term.invalidate();
                        self.frame();
                        return;
                    }
                    // Arrived (or the compositor chose another size): follow the window.
                    self.keep_grid = None;
                }
                if self.term.resize_to_fit(size) || !self.sized || rescaled {
                    self.sized = true;
                    let ws = win_size(&self.term, size);
                    self.sess.set_size(ws);
                    self.watch_writable();
                    let c = self.term.cell_size();
                    let pad = self.term.config().padding;
                    println!(
                        "terminal: grid {}x{} cell {}x{} padding {}",
                        ws.cols, ws.rows, c.w, c.h, pad
                    );
                }
                self.term.invalidate();
                self.frame();
            }
            CanvasEvent::KeyDown { key, mods } => self.key(ui, key, mods),
            CanvasEvent::KeyUp { .. } => {}
            CanvasEvent::Text(c) => {
                if self.exited.is_some() {
                    ui.close();
                    return;
                }
                self.term
                    .key(vibe_term::Key::Char(c), Mods::NONE, &mut self.out);
                self.flush_out();
                ui.after(30, Msg::AfterKey);
            }
            CanvasEvent::Paste(text) => {
                if self.exited.is_none() {
                    self.term.paste(&text, &mut self.out);
                    self.flush_out();
                    self.frame();
                }
            }
            CanvasEvent::Focus(on) => {
                self.term.set_focus(on, &mut self.out);
                self.flush_out();
                self.frame();
            }
            CanvasEvent::PointerDown { pos, button, mods } => {
                self.pointer = pos;
                let tm = keys::mods(mods);
                let b = match button {
                    MouseButton::Left => TButton::Left,
                    MouseButton::Middle => TButton::Middle,
                    MouseButton::Right => TButton::Right,
                };
                self.pressed = Some(b);
                if self.mouse_report(MouseAction::Press(b), tm) {
                    return;
                }
                match button {
                    MouseButton::Left => self.select_press(pos, mods.shift),
                    MouseButton::Middle => ui.request(Request::GetClipboard),
                    MouseButton::Right => self.menu(ui, pos),
                }
                self.frame();
            }
            CanvasEvent::PointerMove { pos, dragging } => {
                let moved = self.cell(pos) != self.cell(self.pointer);
                self.pointer = pos;
                if moved && self.mouse_report(MouseAction::Move(self.pressed), Mods::NONE) {
                    return;
                }
                if dragging && self.selecting {
                    // Dragging past the top or bottom edge scrolls.
                    let h = ui.rect(self.canvas).h;
                    if pos.y < 0 {
                        self.term.scroll_lines(1);
                    } else if pos.y >= h {
                        self.term.scroll_lines(-1);
                    }
                    let (c, r) = self.cell(pos);
                    self.term.select_update(c, r);
                    self.frame();
                }
            }
            CanvasEvent::PointerUp { pos, button } => {
                self.pointer = pos;
                let b = match button {
                    MouseButton::Left => TButton::Left,
                    MouseButton::Middle => TButton::Middle,
                    MouseButton::Right => TButton::Right,
                };
                self.pressed = None;
                self.selecting = false;
                self.mouse_report(MouseAction::Release(b), Mods::NONE);
            }
            CanvasEvent::PointerLeave => {}
            CanvasEvent::Scroll { dy, .. } => {
                self.wheel += dy;
                let step = ui.scale().px(WHEEL_PX_PER_LINE);
                let lines = self.wheel / step;
                if lines == 0 {
                    return;
                }
                self.wheel -= lines * step;
                // Programs that take the mouse get one event per notch-ish (3 lines).
                let n = if self.term.modes().mouse != MouseMode::Off {
                    (lines / 3).max(1) * lines.signum()
                } else {
                    lines
                };
                let (col, row) = self.cell(self.pointer);
                if self.exited.is_none() {
                    self.term.wheel(-n, col, row, Mods::NONE, &mut self.out);
                    self.flush_out();
                } else {
                    self.term.scroll_lines(-n);
                }
                self.frame();
            }
        }
    }

    fn select_press(&mut self, pos: Point, extend: bool) {
        let now = self.cx.now_ms();
        let cell = self.cell(pos);
        let (t, c, n) = self.last_click;
        let clicks = if now.saturating_sub(t) <= DOUBLE_CLICK_MS && c == cell {
            n % 3 + 1
        } else {
            1
        };
        self.last_click = (now, cell, clicks);
        self.selecting = true;
        if extend && self.term.has_selection() {
            self.term.select_update(cell.0, cell.1);
            return;
        }
        let kind = match clicks {
            1 => SelectionKind::Char,
            2 => SelectionKind::Word,
            _ => SelectionKind::Line,
        };
        self.term.select_start(cell.0, cell.1, kind);
    }

    fn menu(&mut self, ui: &mut Ui<Msg>, pos: Point) {
        let r = ui.rect(self.canvas);
        let at = Point::new(r.x + pos.x, r.y + pos.y);
        let has = self.term.has_selection();
        let mut items = Vec::new();
        let copy = MenuItem::new("Copy", Msg::Copy).icon(Icon::Copy);
        items.push(if has { copy } else { copy.enabled(false) });
        items.push(MenuItem::new("Paste", Msg::Paste).icon(Icon::Download));
        items.push(MenuItem::separator());
        items.push(MenuItem::new("Select all", Msg::SelectAll));
        items.push(MenuItem::new("Clear scrollback", Msg::ClearScrollback).icon(Icon::Trash));
        ui.popup_menu(at, items, None);
    }

    /// Logs the visible text (tests).
    fn dump(&self) {
        let (_, rows) = self.term.size();
        for r in 0..rows {
            println!("terminal: row {:02} |{}", r, self.term.view_text(r));
        }
        println!("terminal: end of screen");
    }
}

impl App for App_ {
    type Msg = Msg;
    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Canvas(ev) => self.canvas(ui, ev),
            Msg::Output => self.output(ui),
            Msg::Writable => {
                self.sess.flush();
                self.watch_writable();
            }
            Msg::Control => {
                self.sess.read_control();
                if self.sess.control_closed()
                    && let Some(id) = self.ctl_watch.take()
                {
                    self.cx.cancel(id);
                }
            }
            Msg::Exited => self.exited(ui),
            Msg::Frame => self.paint(ui),
            Msg::Blink(at) => {
                if self.blink_at == Some(at) {
                    self.blink_at = None;
                }
                self.frame();
            }
            Msg::AfterKey => self.frame(),
            Msg::Theme(dark) => {
                let s = scheme(dark);
                self.term.set_scheme(s);
                self.frame();
            }
            Msg::Copy => self.copy(ui),
            Msg::Paste => ui.request(Request::GetClipboard),
            Msg::SelectAll => {
                self.term.select_all();
                self.frame();
            }
            Msg::ClearScrollback => {
                // ED 3: erase the scrollback (the screen stays).
                self.term.feed(b"\x1b[3J");
                self.frame();
            }
        }
    }
}

fn load(path: &str) -> Option<Font<'static>> {
    let bytes = vibe_rt::fs::map_static(path).ok()?;
    Font::from_bytes(bytes).ok()
}

fn main() -> i32 {
    let start_ms = vibe_rt::time::Instant::now().as_nanos() / 1_000_000;
    let Some(regular) = load("/fonts/SourceCodePro-Regular.ttf") else {
        println!("terminal: cannot load /fonts/SourceCodePro-Regular.ttf");
        return 1;
    };
    let bold = load("/fonts/SourceCodePro-Bold.ttf");
    let (cols, rows) = (80, 24);
    let term = Terminal::with_fonts(cols, rows, Config::default(), regular, bold);
    let px = term.pixel_size_for(cols, rows);
    let min = term.pixel_size_for(20, 5);
    let args: Vec<&str> = process::args().skip(1).collect();
    let (path, rest) = match args.split_first() {
        Some((p, r)) => (*p, r),
        None => ("/bin/sh", &[][..]),
    };
    // A bare name is a program in /bin.
    let path = if path.starts_with('/') {
        String::from(path)
    } else {
        format!("/bin/{path}")
    };
    // A `TERM=dumb` inherited from the serial console's shell does not describe this one.
    let cmd = Command::new(&path)
        .args(rest.iter().copied())
        .env_remove("TERM");
    // The secret store's capability goes to the program the launcher named, after its
    // streams (`Session::spawn_with`): moved, not copied. Only when a program was named.
    let extra = if args.is_empty() {
        Vec::new()
    } else {
        vibe_rt::secret::take_for_launch().into_iter().collect()
    };
    let sess = match Session::spawn_with(cmd, Some(win_size(&term, px)), extra) {
        Ok(s) => s,
        Err(e) => {
            println!("terminal: cannot start {}: {}", path, e);
            return 1;
        }
    };
    vibe_app::run(
        WindowOptions::new(TITLE, px.w as u32, px.h as u32)
            .app(TITLE, Icon::Terminal)
            .min_size(min.w as u32, min.h as u32),
        move |ui, cx| App_::new(ui, cx, term, sess, start_ms),
    )
}
