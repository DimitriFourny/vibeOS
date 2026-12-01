//! Host simulator: plays the compositor glue *and* the client processes, in memory.
//!
//! Clients are real vibe-ui apps (or a hand-drawn terminal) that speak **encoded** vibe-proto
//! messages through byte queues; their "shared memory" buffers are plain vectors the engine
//! reads through [`ClientMemory`]. The client side (`Client::handle`, `to_ui_event`) is the
//! reference for the real client glue.

#![allow(dead_code)]

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;

use vibe_gfx::{BlitMode, Canvas, Color, Surface, TextStyle};
use vibe_proto::{Damage, Event as PEvent, Key as PKey, KeyState, Modifiers as PMods, Request, WindowFlags, WindowKind};
use vibe_ui::{App, Event as UEvent, Icon, Key as UKey, Modifiers as UMods, MouseButton, Request as UReq, Size, Theme, Ui};
use vibe_wm::keymap::evdev::*;
use vibe_wm::*;

#[path = "png.rs"]
mod png;

// ---------------------------------------------------------------------------------------------
// Client-side glue: compositor events → vibe-ui events

pub fn ui_key(k: PKey) -> Option<UKey> {
    Some(match k {
        PKey::Char(c) => UKey::Char(c),
        PKey::Enter => UKey::Enter,
        PKey::Escape => UKey::Escape,
        PKey::Backspace => UKey::Backspace,
        PKey::Delete => UKey::Delete,
        PKey::Tab => UKey::Tab,
        PKey::Left => UKey::Left,
        PKey::Right => UKey::Right,
        PKey::Up => UKey::Up,
        PKey::Down => UKey::Down,
        PKey::Home => UKey::Home,
        PKey::End => UKey::End,
        PKey::PageUp => UKey::PageUp,
        PKey::PageDown => UKey::PageDown,
        PKey::Insert => UKey::Insert,
        PKey::F(n) => UKey::F(n),
        _ => return None,
    })
}

pub fn ui_mods(m: PMods) -> UMods {
    UMods {
        shift: m.has(PMods::SHIFT),
        ctrl: m.has(PMods::CTRL),
        alt: m.has(PMods::ALT),
        logo: m.has(PMods::LOGO),
    }
}

fn ui_button(b: vibe_proto::Button) -> Option<MouseButton> {
    match b {
        vibe_proto::Button::Left => Some(MouseButton::Left),
        vibe_proto::Button::Right => Some(MouseButton::Right),
        vibe_proto::Button::Middle => Some(MouseButton::Middle),
        _ => None,
    }
}

/// Maps one compositor event to vibe-ui events (a key press may give `KeyDown` + `Text`).
pub fn to_ui_events(ev: &PEvent, out: &mut Vec<UEvent>) {
    use vibe_gfx::Point;
    match *ev {
        PEvent::PointerEnter { x, y, .. } => out.push(UEvent::PointerEnter(Point::new(x, y))),
        PEvent::PointerLeave { .. } => out.push(UEvent::PointerLeave),
        PEvent::PointerMotion { x, y, .. } => out.push(UEvent::PointerMove(Point::new(x, y))),
        PEvent::PointerButton { x, y, button, pressed, mods, .. } => {
            if let Some(button) = ui_button(button) {
                let pos = Point::new(x, y);
                out.push(if pressed { UEvent::PointerDown { pos, button, mods: ui_mods(mods) } } else { UEvent::PointerUp { pos, button } });
            }
        }
        PEvent::Scroll { x, y, dx, dy, .. } => out.push(UEvent::Scroll { pos: Point::new(x, y), dx, dy }),
        PEvent::Key { key, mods, state, text, .. } => {
            if let Some(k) = ui_key(key) {
                match state {
                    KeyState::Released => out.push(UEvent::KeyUp { key: k, mods: ui_mods(mods) }),
                    _ => out.push(UEvent::KeyDown { key: k, mods: ui_mods(mods) }),
                }
            }
            if state != KeyState::Released
                && let Some(c) = text {
                    out.push(UEvent::Text(c));
                }
        }
        PEvent::FocusIn { .. } => out.push(UEvent::FocusGained),
        PEvent::FocusOut { .. } => out.push(UEvent::FocusLost),
        PEvent::CloseRequested { .. } => out.push(UEvent::CloseRequested),
        PEvent::Clipboard { ref text } => out.push(UEvent::Paste(text.clone())),
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Apps

/// What a simulated client runs.
pub trait ClientApp {
    fn title(&mut self) -> String;
    fn icon(&self) -> Icon;
    fn initial_size(&self) -> (i32, i32);
    fn min_size(&self) -> (i32, i32) {
        (320, 200)
    }
    fn resize(&mut self, w: i32, h: i32, now: u64);
    fn event(&mut self, ev: UEvent, now: u64);
    fn needs_paint(&self) -> bool;
    fn paint(&mut self, c: &mut Canvas<'_>) -> vibe_gfx::Region;
    fn deadline(&self) -> Option<u64>;
    fn requests(&mut self) -> Vec<UReq>;
    fn set_dark(&mut self, dark: bool);
    /// Test hook: draw something (pseudo-random from `seed`) on the next paint.
    fn poke(&mut self, _seed: u32) {}
}

/// A client that paints random rectangles (some translucent) when poked: exercises commits
/// with arbitrary damage, without any toolkit.
pub struct Painter {
    size: (i32, i32),
    full: bool,
    todo: Vec<(vibe_gfx::Rect, u32)>,
    color: u32,
}

impl Painter {
    pub fn new(w: i32, h: i32, color: u32) -> Painter {
        Painter { size: (w, h), full: true, todo: Vec::new(), color }
    }
}

impl ClientApp for Painter {
    fn title(&mut self) -> String {
        format!("Painter {:06x}", self.color & 0xFFFFFF)
    }
    fn icon(&self) -> Icon {
        Icon::Image
    }
    fn initial_size(&self) -> (i32, i32) {
        self.size
    }
    fn min_size(&self) -> (i32, i32) {
        (100, 60)
    }
    fn resize(&mut self, w: i32, h: i32, _now: u64) {
        self.size = (w, h);
        self.full = true;
    }
    fn event(&mut self, ev: UEvent, _now: u64) {
        if let UEvent::PointerDown { pos, .. } = ev {
            self.todo.push((vibe_gfx::Rect::new(pos.x - 4, pos.y - 4, 9, 9), 0xFF20_2020));
        }
    }
    fn needs_paint(&self) -> bool {
        self.full || !self.todo.is_empty()
    }
    fn paint(&mut self, c: &mut Canvas<'_>) -> vibe_gfx::Region {
        let mut d = vibe_gfx::Region::new();
        if self.full {
            c.clear(Color(self.color | 0xFF00_0000));
            d.add(vibe_gfx::Rect::new(0, 0, self.size.0, self.size.1));
            self.full = false;
        }
        for (r, col) in self.todo.drain(..) {
            // Translucent pixels too: the compositor must make its copy opaque.
            c.fill_rect_copy(r, Color(col));
            d.add(r);
        }
        d
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn requests(&mut self) -> Vec<UReq> {
        Vec::new()
    }
    fn set_dark(&mut self, _dark: bool) {}
    fn poke(&mut self, seed: u32) {
        let mut x = seed | 1;
        let mut rnd = move || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for _ in 0..1 + rnd() % 4 {
            let (w, h) = (self.size.0.max(1), self.size.1.max(1));
            // Rects may stick out of the buffer: commits must clip them.
            let r = vibe_gfx::Rect::new(rnd() as i32 % (w + 40) - 20, rnd() as i32 % (h + 40) - 20, 1 + (rnd() % 200) as i32, 1 + (rnd() % 80) as i32);
            let a = [0xFFu32, 0x80, 0x00, 0xFF][(rnd() % 4) as usize];
            let col = Color::rgba(rnd() as u8, rnd() as u8, rnd() as u8, a as u8).0;
            self.todo.push((r, col));
        }
    }
}

/// Any vibe-ui app.
pub struct UiApp<A: App> {
    pub ui: Ui<A::Msg>,
    pub app: A,
    icon: Icon,
    size: (i32, i32),
    pending: Vec<UReq>,
}

impl<A: App> UiApp<A> {
    pub fn new(icon: Icon, size: (i32, i32), dark: bool, build: impl FnOnce(&mut Ui<A::Msg>) -> A) -> Self {
        let theme = if dark { Theme::dark(fonts()) } else { Theme::light(fonts()) };
        let mut ui = Ui::new(theme, Size::new(size.0, size.1));
        let app = build(&mut ui);
        let mut s = UiApp { ui, app, icon, size, pending: Vec::new() };
        s.ui.dispatch(&mut s.app, UEvent::Tick, 0);
        s
    }
}

impl<A: App> ClientApp for UiApp<A> {
    fn title(&mut self) -> String {
        let reqs = self.ui.take_requests();
        let mut t = String::from("Untitled");
        for r in reqs {
            match r {
                UReq::SetTitle(s) => t = s,
                other => self.pending.push(other),
            }
        }
        t
    }
    fn icon(&self) -> Icon {
        self.icon
    }
    fn initial_size(&self) -> (i32, i32) {
        self.size
    }
    fn resize(&mut self, w: i32, h: i32, now: u64) {
        self.size = (w, h);
        self.ui.dispatch(&mut self.app, UEvent::Resize(Size::new(w, h)), now);
    }
    fn event(&mut self, ev: UEvent, now: u64) {
        self.ui.dispatch(&mut self.app, ev, now);
    }
    fn needs_paint(&self) -> bool {
        self.ui.needs_paint()
    }
    fn paint(&mut self, c: &mut Canvas<'_>) -> vibe_gfx::Region {
        self.ui.paint(c)
    }
    fn deadline(&self) -> Option<u64> {
        self.ui.next_deadline()
    }
    fn requests(&mut self) -> Vec<UReq> {
        let mut v = std::mem::take(&mut self.pending);
        v.extend(self.ui.take_requests());
        v
    }
    fn set_dark(&mut self, dark: bool) {
        let t = if dark { Theme::dark(fonts()) } else { Theme::light(fonts()) };
        self.ui.set_theme(t);
    }
}

/// A terminal-looking client that draws text itself (no toolkit): prompt, scrollback,
/// typed input with a block cursor.
pub struct Term {
    lines: Vec<(String, u8)>,
    input: String,
    size: (i32, i32),
    full: bool,
    dirty_line: bool,
    title: String,
}

impl Term {
    pub fn new() -> Term {
        let mut lines = Vec::new();
        let l = |s: &str, k: u8| (s.to_string(), k);
        lines.push(l("vibeOS 0.1 (aarch64) — tty1", 2));
        lines.push(l("", 0));
        lines.push(l("ada@vibe:~$ ls", 1));
        lines.push(l("Documents  Music  Pictures  Projects  notes.txt", 0));
        lines.push(l("ada@vibe:~$ cat /proc/meminfo | head -2", 1));
        lines.push(l("MemTotal:      1048576 kB", 0));
        lines.push(l("MemFree:        871204 kB", 0));
        lines.push(l("ada@vibe:~$ uptime", 1));
        lines.push(l(" 14:32  up 0:07,  1 user,  load: 0.08 0.03 0.01", 0));
        Term { lines, input: String::new(), size: (640, 400), full: true, dirty_line: false, title: "Terminal".into() }
    }

    fn line_h() -> i32 {
        19
    }
}

impl ClientApp for Term {
    fn title(&mut self) -> String {
        self.title.clone()
    }
    fn icon(&self) -> Icon {
        Icon::Terminal
    }
    fn initial_size(&self) -> (i32, i32) {
        self.size
    }
    fn min_size(&self) -> (i32, i32) {
        (240, 120)
    }
    fn resize(&mut self, w: i32, h: i32, _now: u64) {
        self.size = (w, h);
        self.full = true;
    }
    fn event(&mut self, ev: UEvent, _now: u64) {
        match ev {
            UEvent::Text(c) => {
                self.input.push(c);
                self.dirty_line = true;
            }
            UEvent::KeyDown { key: UKey::Backspace, .. } => {
                self.input.pop();
                self.dirty_line = true;
            }
            UEvent::KeyDown { key: UKey::Enter, .. } => {
                let cmd = std::mem::take(&mut self.input);
                self.lines.push((format!("ada@vibe:~$ {cmd}"), 1));
                if !cmd.is_empty() {
                    self.lines.push((format!("vsh: {cmd}: command not found"), 0));
                }
                self.full = true;
            }
            _ => {}
        }
    }
    fn needs_paint(&self) -> bool {
        self.full || self.dirty_line
    }
    fn paint(&mut self, c: &mut Canvas<'_>) -> vibe_gfx::Region {
        let mut g = vibe_gfx::GlyphCache::new(128 * 1024);
        let mono = fonts().mono;
        let (w, h) = self.size;
        let lh = Term::line_h();
        let rows = ((h - 16) / lh).max(1) as usize;
        let total = self.lines.len() + 1;
        let first = total.saturating_sub(rows);
        let mut damage = vibe_gfx::Region::new();
        let bg = Color::hex(0x0F1517);
        let prompt_row = (total - 1 - first) as i32;
        if self.full {
            c.clear(bg);
            for (k, (s, kind)) in self.lines[first.min(self.lines.len())..].iter().enumerate() {
                let y = 10 + k as i32 * lh + 14;
                let col = match kind {
                    1 => Color::hex(0x5FD3C3),
                    2 => Color::hex(0x7C8C8E),
                    _ => Color::hex(0xD5DEDE),
                };
                if *kind == 1
                    && let Some((p, rest)) = s.split_once('$') {
                        let st = TextStyle::new(mono, 13.0, col);
                        let x = vibe_gfx::draw_text(c, &mut g, &st, vibe_gfx::Point::new(12, y), &format!("{p}$"));
                        let st2 = TextStyle::new(mono, 13.0, Color::hex(0xEDF2F2));
                        vibe_gfx::draw_text(c, &mut g, &st2, vibe_gfx::Point::new(12 + x as i32, y), rest);
                        continue;
                    }
                vibe_gfx::draw_text(c, &mut g, &TextStyle::new(mono, 13.0, col), vibe_gfx::Point::new(12, y), s);
            }
            damage.add(vibe_gfx::Rect::new(0, 0, w, h));
        }
        // Prompt line.
        let y0 = 10 + prompt_row * lh;
        let r = vibe_gfx::Rect::new(0, y0, w, lh);
        c.fill_rect(r, bg);
        let st = TextStyle::new(mono, 13.0, Color::hex(0x5FD3C3));
        let x = vibe_gfx::draw_text(c, &mut g, &st, vibe_gfx::Point::new(12, y0 + 14), "ada@vibe:~$ ");
        let st2 = TextStyle::new(mono, 13.0, Color::hex(0xEDF2F2));
        let x2 = vibe_gfx::draw_text(c, &mut g, &st2, vibe_gfx::Point::new(12 + x as i32, y0 + 14), &self.input);
        c.fill_rect(vibe_gfx::Rect::new(12 + (x + x2) as i32, y0 + 2, 8, 16), Color::hex(0x5FD3C3));
        damage.add(r);
        self.full = false;
        self.dirty_line = false;
        damage
    }
    fn deadline(&self) -> Option<u64> {
        None
    }
    fn requests(&mut self) -> Vec<UReq> {
        Vec::new()
    }
    fn set_dark(&mut self, _dark: bool) {}
}

// ---------------------------------------------------------------------------------------------
// Fonts

pub fn fonts() -> vibe_ui::Fonts {
    crate::harness::fonts()
}

// ---------------------------------------------------------------------------------------------
// Simulated client process

pub struct Client {
    pub id: ClientId,
    pub app: Box<dyn ClientApp>,
    /// Messages to the compositor (encoded).
    pub outbox: VecDeque<(Vec<u8>, Vec<u32>)>,
    /// Messages from the compositor (encoded).
    pub inbox: VecDeque<Vec<u8>>,
    /// Buffers by handle (the "Vmos").
    pub buffers: HashMap<u32, (Vec<u32>, i32, i32)>,
    pub current: Option<u32>,
    pub awaiting_frame: bool,
    pub configured: Option<(i32, i32)>,
    /// Simulated slowness: a configure is handled this long after it arrives.
    pub delay_ms: u64,
    pub pending_configure: Option<(u64, i32, i32)>,
    pub alive: bool,
    pub frames: u32,
    next_handle: u32,
}

impl Client {
    fn send(&mut self, r: Request) {
        let (mut b, mut h) = (Vec::new(), Vec::new());
        r.encode(&mut b, &mut h).expect("encode");
        self.outbox.push_back((b, h));
    }

    /// Handles inbound messages; returns true if anything happened.
    fn handle(&mut self, now: u64) -> bool {
        let mut any = false;
        while let Some(bytes) = self.inbox.pop_front() {
            any = true;
            let ev = PEvent::decode(&bytes, &[]).expect("compositor sent a malformed message");
            match ev {
                PEvent::Configure { width, height, .. } => {
                    self.pending_configure = Some((now + self.delay_ms, width as i32, height as i32));
                }
                PEvent::FrameDone { .. } => {
                    self.awaiting_frame = false;
                    self.frames += 1;
                }
                PEvent::ThemeChanged { dark } => self.app.set_dark(dark),
                PEvent::Welcome { .. } | PEvent::Error { .. } => {}
                ref other => {
                    let mut evs = Vec::new();
                    to_ui_events(other, &mut evs);
                    for e in evs {
                        self.app.event(e, now);
                    }
                }
            }
        }
        if let Some((t, w, h)) = self.pending_configure
            && now >= t {
                self.pending_configure = None;
                if self.configured != Some((w, h)) {
                    self.configured = Some((w, h));
                    // A new buffer for the new size; the old one stays alive until released.
                    let handle = self.next_handle;
                    self.next_handle += 1;
                    self.buffers.insert(handle, (vec![0; (w * h) as usize], w, h));
                    self.current = Some(handle);
                    self.app.resize(w, h, now);
                    self.send(Request::AttachBuffer { window: 1, buffer: handle, width: w as u32, height: h as u32, stride: w as u32 });
                }
                any = true;
            }
        for r in self.app.requests() {
            any = true;
            match r {
                UReq::SetTitle(t) => self.send(Request::SetTitle { window: 1, title: t }),
                UReq::Close => {
                    self.send(Request::DestroyWindow { window: 1 });
                    self.alive = false;
                }
                UReq::SetCursor(s) => {
                    use vibe_proto::CursorShape as C;
                    use vibe_ui::CursorShape as U;
                    let shape = match s {
                        U::Default => C::Default,
                        U::Pointer => C::Pointer,
                        U::Text => C::Text,
                        U::ResizeH => C::ResizeH,
                        U::ResizeV => C::ResizeV,
                        U::Crosshair => C::Crosshair,
                        U::NotAllowed => C::NotAllowed,
                        U::Busy => C::Busy,
                        U::Hidden => C::Hidden,
                    };
                    self.send(Request::SetCursor { window: 1, shape });
                }
                UReq::SetClipboard(text) => self.send(Request::SetClipboard { text }),
                UReq::GetClipboard => self.send(Request::GetClipboard),
            }
        }
        // Paint + commit, at most once per displayed frame.
        if self.alive && !self.awaiting_frame && self.app.needs_paint()
            && let Some(h) = self.current {
                let (buf, w, hh) = self.buffers.get_mut(&h).unwrap();
                let (w, hh) = (*w, *hh);
                let mut c = Canvas::new(buf, w, hh, w as usize).unwrap();
                let region = self.app.paint(&mut c);
                let mut damage = Damage::new();
                for r in region.iter() {
                    damage.push(vibe_proto::Rect::new(r.x, r.y, r.w, r.h));
                }
                self.send(Request::Commit { window: 1, damage });
                self.awaiting_frame = true;
                any = true;
            }
        any
    }
}

// ---------------------------------------------------------------------------------------------
// The simulated machine

struct Mem<'a>(&'a [Client]);

impl ClientMemory for Mem<'_> {
    fn read(&self, client: ClientId, buffer: u32, offset: usize, dst: &mut [u32]) -> bool {
        let Some(c) = self.0.iter().find(|c| c.id == client) else { return false };
        let Some((px, _, _)) = c.buffers.get(&buffer) else { return false };
        match px.get(offset..offset + dst.len()) {
            Some(s) => {
                dst.copy_from_slice(s);
                true
            }
            None => false,
        }
    }
}

pub struct Sim {
    pub eng: Engine,
    pub fb: Surface<'static>,
    pub now: u64,
    pub clients: Vec<Client>,
    pub actions: Vec<HostAction>,
    /// Compare every incremental frame with a full repaint.
    pub check: bool,
    pub checks: usize,
    pub out: Option<PathBuf>,
    pub prefix: String,
    pub shots: usize,
    pub dark: bool,
}

pub fn demo_apps() -> Vec<AppEntry> {
    vec![
        AppEntry::new("Files", Icon::Folder, "/bin/files"),
        AppEntry::new("Terminal", Icon::Terminal, "/bin/term"),
        AppEntry::new("Notes", Icon::Note, "/bin/notes"),
        AppEntry::new("Settings", Icon::Settings, "/bin/settings"),
        AppEntry::new("Calculator", Icon::Calculator, "/bin/calc"),
        AppEntry::new("Photos", Icon::Image, "/bin/photos"),
        AppEntry::new("Monitor", Icon::Cpu, "/bin/monitor"),
        AppEntry::new("Clock", Icon::Clock, "/bin/clock"),
        AppEntry::new("Music", Icon::Volume, "/bin/music"),
        AppEntry::new("Editor", Icon::Edit, "/bin/edit"),
    ]
}

impl Sim {
    pub fn new(cfg: Config) -> Sim {
        let dark = cfg.dark;
        let size = cfg.screen;
        let mut eng = Engine::new(cfg, fonts());
        eng.set_status(Status { cpu: 12, mem_used: 310, mem_total: 1024 });
        Sim {
            eng,
            fb: Surface::new(size.w, size.h),
            now: 1_000,
            clients: Vec::new(),
            actions: Vec::new(),
            check: false,
            checks: 0,
            out: None,
            prefix: String::new(),
            shots: 0,
            dark,
        }
    }

    /// Starts a client running `app` (slow if `delay_ms > 0`). Returns its index.
    pub fn spawn(&mut self, mut app: Box<dyn ClientApp>, delay_ms: u64) -> usize {
        let id = self.eng.client_connected().expect("too many clients");
        let title = app.title();
        let (w, h) = app.initial_size();
        let (mw, mh) = app.min_size();
        let icon = Icon::ALL.iter().position(|&i| i == app.icon()).unwrap_or(0) as u16;
        let mut c = Client {
            id,
            app,
            outbox: VecDeque::new(),
            inbox: VecDeque::new(),
            buffers: HashMap::new(),
            current: None,
            awaiting_frame: false,
            configured: None,
            delay_ms,
            pending_configure: None,
            alive: true,
            frames: 0,
            next_handle: 100 + id.0 * 1000,
        };
        c.send(Request::Hello { version: vibe_proto::VERSION, app_name: title.clone(), icon });
        c.send(Request::CreateWindow {
            window: 1,
            kind: WindowKind::Normal,
            parent: 0,
            flags: WindowFlags::RESIZABLE,
            title,
            width: w as u32,
            height: h as u32,
            min_width: mw as u32,
            min_height: mh as u32,
            max_width: 0,
            max_height: 0,
        });
        self.clients.push(c);
        self.pump();
        self.clients.len() - 1
    }

    pub fn spawn_ui<A: App + 'static>(&mut self, icon: Icon, size: (i32, i32), build: impl FnOnce(&mut Ui<A::Msg>) -> A) -> usize {
        let app = UiApp::new(icon, size, self.dark, build);
        self.spawn(Box::new(app), 0)
    }

    /// Exchanges messages until nothing moves.
    pub fn pump(&mut self) {
        for _ in 0..64 {
            let mut any = false;
            // Clients → compositor (real encoded bytes).
            for k in 0..self.clients.len() {
                while let Some((b, h)) = self.clients[k].outbox.pop_front() {
                    any = true;
                    if std::env::var_os("SIM_TRACE").is_some() { eprintln!("req c{} {:?}", k, Request::decode(&b, &h).map(|r| format!("{r:?}").chars().take(90).collect::<String>())); }
                    let id = self.clients[k].id;
                    let mem = Mem(&self.clients);
                    self.eng.client_message(self.now, id, &b, &h, &mem);
                }
            }
            // Compositor → clients.
            let (mut b, mut h) = (Vec::new(), Vec::new());
            while let Some((id, ev)) = self.eng.next_event() {
                any = true;
                ev.encode(&mut b, &mut h).expect("encode event");
                if let Some(c) = self.clients.iter_mut().find(|c| c.id == id) {
                    c.inbox.push_back(b.clone());
                }
            }
            while let Some(a) = self.eng.next_action() {
                if let HostAction::ReleaseBuffer { client, buffer } = &a
                    && let Some(c) = self.clients.iter_mut().find(|c| c.id == *client) {
                        c.buffers.remove(buffer);
                    }
                self.actions.push(a);
            }
            let now = self.now;
            for c in &mut self.clients {
                any |= c.handle(now);
            }
            if !any {
                break;
            }
        }
    }

    /// Renders a frame if one is due (and checks it against a full repaint).
    pub fn frame(&mut self) {
        self.eng.tick(self.now);
        if self.eng.frame_due(self.now) {
            let d = self.eng.render(self.now, &mut self.fb.canvas());
            if std::env::var_os("SIM_TRACE").is_some() {
                eprintln!("t={} damage={:?} focus={:?}", self.now, d.rects(), self.eng.focused());
                for w in self.eng.windows() {
                    eprintln!("    {:?} frame={:?} mode={:?} min={}", w.client, w.frame, w.mode, w.minimized);
                }
            }
            if self.check {
                self.verify();
            }
        }
        self.pump();
    }

    pub fn verify(&mut self) {
        let size = self.fb.size();
        let mut full = Surface::new(size.w, size.h);
        self.eng.render_full(&mut full.canvas());
        self.checks += 1;
        if full.pixels() != self.fb.pixels() {
            let w = size.w as usize;
            let mut bad = vibe_gfx::Rect::EMPTY;
            for (k, (a, b)) in full.pixels().iter().zip(self.fb.pixels()).enumerate() {
                if a != b {
                    bad = bad.union(&vibe_gfx::Rect::new((k % w) as i32, (k / w) as i32, 1, 1));
                }
            }
            let dir = std::env::temp_dir();
            for w in self.eng.windows() {
                eprintln!("  win {:?} {} frame={:?} mode={:?} min={} focus={}", w.client, w.title, w.frame, w.mode, w.minimized, w.focused);
            }
            let _ = png::write_surface(dir.join("vibe-wm-incremental.png"), &self.fb);
            let _ = png::write_surface(dir.join("vibe-wm-full.png"), &full);
            panic!("{}: incremental frame differs from full repaint in {:?} (check {}), see {:?}", self.prefix, bad, self.checks, dir);
        }
    }

    /// Lets `ms` pass in display frames, delivering client timers.
    pub fn advance(&mut self, ms: u64) {
        let end = self.now + ms;
        while self.now < end {
            self.now = (self.now + 8).min(end);
            for c in &mut self.clients {
                if let Some(d) = c.app.deadline()
                    && d <= self.now {
                        c.app.event(UEvent::Tick, self.now);
                    }
            }
            self.pump();
            self.frame();
        }
    }

    pub fn settle(&mut self) {
        self.advance(450);
    }

    // ---- input ---------------------------------------------------------------------------

    pub fn move_to(&mut self, x: i32, y: i32) {
        self.now += 8;
        self.eng.pointer_motion(self.now, x, y);
        self.pump();
        self.frame();
    }

    pub fn glide(&mut self, x: i32, y: i32, steps: i32) {
        let p = self.eng.pointer();
        for k in 1..=steps {
            self.move_to(p.x + (x - p.x) * k / steps, p.y + (y - p.y) * k / steps);
        }
    }

    pub fn button(&mut self, b: vibe_proto::Button, down: bool) {
        self.now += 30;
        self.eng.pointer_button(self.now, b, down);
        self.pump();
        self.frame();
    }

    pub fn click(&mut self, x: i32, y: i32) {
        self.move_to(x, y);
        self.button(vibe_proto::Button::Left, true);
        self.button(vibe_proto::Button::Left, false);
    }

    pub fn double_click(&mut self, x: i32, y: i32) {
        self.click(x, y);
        self.click(x, y);
    }

    /// Press at `from`, move in `steps` to `to`, optionally release.
    pub fn drag(&mut self, from: (i32, i32), to: (i32, i32), steps: i32, release: bool) {
        self.move_to(from.0, from.1);
        self.button(vibe_proto::Button::Left, true);
        self.glide(to.0, to.1, steps);
        if release {
            self.button(vibe_proto::Button::Left, false);
        }
    }

    pub fn key(&mut self, code: u16, down: bool) {
        self.now += 20;
        self.eng.key(self.now, code, down);
        self.pump();
        self.frame();
    }

    pub fn tap(&mut self, code: u16) {
        self.key(code, true);
        self.key(code, false);
    }

    /// Holds `mods`, taps `code`, releases `mods`.
    pub fn combo(&mut self, mods: &[u16], code: u16) {
        for &m in mods {
            self.key(m, true);
        }
        self.tap(code);
        for &m in mods.iter().rev() {
            self.key(m, false);
        }
    }

    /// Types ASCII text on the US layout.
    pub fn type_text(&mut self, s: &str) {
        for ch in s.chars() {
            if let Some((code, shift)) = us_code(ch) {
                if shift {
                    self.key(KEY_LEFTSHIFT, true);
                }
                self.tap(code);
                if shift {
                    self.key(KEY_LEFTSHIFT, false);
                }
            }
        }
    }

    /// Clicks client `k`'s taskbar button (activates, or minimizes if already active).
    pub fn activate(&mut self, k: usize) {
        let id = self.clients[k].id;
        let r = self.eng.taskbar_button(id, 1).expect("taskbar button");
        self.click(r.x + r.w / 2, r.y + r.h / 2);
    }

    /// Changes the screen size (mode switch).
    pub fn resize_screen(&mut self, w: i32, h: i32) {
        self.eng.resize_screen(Size::new(w, h));
        let size = self.eng.screen_size();
        if size != self.fb.size() {
            self.fb = Surface::new(size.w, size.h);
        }
        self.pump();
        self.frame();
    }

    pub fn kill(&mut self, k: usize) {
        let id = self.clients[k].id;
        self.clients[k].alive = false;
        self.clients[k].outbox.clear();
        self.eng.client_disconnected(self.now, id);
        self.pump();
        self.frame();
    }

    pub fn window(&self, k: usize) -> WindowInfo {
        let id = self.clients[k].id;
        self.eng.windows().into_iter().find(|w| w.client == id).expect("window")
    }

    // ---- output --------------------------------------------------------------------------

    /// Writes the framebuffer (with the cursor drawn where the hardware cursor would be).
    pub fn shot(&mut self, name: &str) {
        self.shots += 1;
        let Some(dir) = &self.out else { return };
        let mut s = Surface::new(self.fb.width(), self.fb.height());
        s.canvas().blit(&self.fb.view(), self.fb.bounds(), vibe_gfx::Point::ZERO, BlitMode::Copy);
        if let Some(k) = self.eng.cursor() {
            let img = self.eng.cursor_image(k);
            let p = self.eng.pointer();
            let at = vibe_gfx::Point::new(p.x - img.hotspot.x, p.y - img.hotspot.y);
            s.canvas().blit(&img.view(), vibe_gfx::Rect::new(0, 0, img.width, img.height), at, BlitMode::Over);
        }
        let path = dir.join(format!("{}-{:02}-{}.png", self.prefix, self.shots, name));
        png::write_surface(&path, &s).expect("png");
        println!("wrote {}", path.display());
    }

    /// Writes a nearest-neighbour zoom of a screen area.
    pub fn zoom(&self, name: &str, r: vibe_gfx::Rect, scale: i32) {
        let Some(dir) = &self.out else { return };
        let mut z = Surface::new(r.w * scale, r.h * scale);
        let zb = z.bounds();
        z.canvas().blit_scaled(&self.fb.view(), r, zb, vibe_gfx::Filter::Nearest);
        let path = dir.join(format!("{}-zoom-{}.png", self.prefix, name));
        png::write_surface(&path, &z).expect("png");
        println!("wrote {}", path.display());
    }
}

/// US-layout key for an ASCII character: (evdev code, needs shift).
pub fn us_code(c: char) -> Option<(u16, bool)> {
    const ROW_Q: &str = "qwertyuiop";
    const ROW_A: &str = "asdfghjkl";
    const ROW_Z: &str = "zxcvbnm";
    let lower = c.to_ascii_lowercase();
    let shift = c.is_ascii_uppercase();
    if let Some(i) = ROW_Q.find(lower) {
        return Some((KEY_Q + i as u16, shift));
    }
    if let Some(i) = ROW_A.find(lower) {
        return Some((KEY_A + i as u16, shift));
    }
    if let Some(i) = ROW_Z.find(lower) {
        return Some((KEY_Z + i as u16, shift));
    }
    Some(match c {
        '1'..='9' => (KEY_1 + (c as u16 - '1' as u16), false),
        '0' => (KEY_0, false),
        ' ' => (KEY_SPACE, false),
        '-' => (12, false),
        '.' => (52, false),
        '/' => (53, false),
        ',' => (51, false),
        '!' => (KEY_1, true),
        '?' => (53, true),
        _ => return None,
    })
}

pub fn write_png(path: &std::path::Path, s: &Surface<'_>) {
    png::write_surface(path, s).expect("png");
}

pub fn out_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/wm-demo");
    std::fs::create_dir_all(&dir).expect("create target/wm-demo");
    dir.canonicalize().unwrap_or(dir)
}
