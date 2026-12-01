//! The desktop shell built into the compositor: panel (launcher button, taskbar, status,
//! keyboard layout, clock, power), the app launcher, the quick-settings / power menu and the
//! Alt-Tab window switcher.
//!
//! Each element owns a small cached surface re-rendered only when its state changes; the
//! compositor blits it every frame it is damaged.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_gfx::{
    draw_text, draw_text_elided, measure, BlitMode, Canvas, Color, Filter, GlyphCache, Point, Rect, Size, Surface,
    TextStyle,
};
use vibe_ui::{Icon, IconCache};

use crate::keymap::Layout;
use crate::look::{Look, PANEL_H, PANEL_MARGIN};
use crate::window::Window;
use crate::{AppEntry, Status};

// ---------------------------------------------------------------------------------------------
// Small drawing helpers

/// A fixed-capacity string for formatting without allocation.
pub(crate) struct Buf<const N: usize> {
    b: [u8; N],
    n: usize,
}

impl<const N: usize> Buf<N> {
    pub fn new() -> Self {
        Buf { b: [0; N], n: 0 }
    }
    pub fn as_str(&self) -> &str {
        core::str::from_utf8(&self.b[..self.n]).unwrap_or("")
    }
}

impl<const N: usize> Write for Buf<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = N - self.n;
        let take = if s.len() <= room {
            s.len()
        } else {
            // Cut on a char boundary.
            (0..=room).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0)
        };
        self.b[self.n..self.n + take].copy_from_slice(&s.as_bytes()[..take]);
        self.n += take;
        Ok(())
    }
}

fn style(look: &Look, size: f32, color: Color) -> TextStyle<'static> {
    TextStyle::new(look.ui.fonts.ui, size, color)
}

/// Baseline that vertically centres a line of `st` in a box of height `h` starting at `y`.
fn baseline(st: &TextStyle<'_>, y: i32, h: i32) -> i32 {
    let lm = st.line_metrics();
    y + ((h as f32 + lm.ascent - lm.descent) / 2.0) as i32
}

fn text_centered(c: &mut Canvas<'_>, g: &mut GlyphCache, st: &TextStyle<'_>, r: Rect, s: &str) {
    let e = vibe_gfx::elide(st, s, r.w as f32);
    let x = r.x + ((r.w as f32 - e.width) / 2.0) as i32;
    draw_text_elided(c, g, st, Point::new(x, baseline(st, r.y, r.h)), s, r.w as f32);
}

/// Soft tints for launcher tiles, picked by app index: (background, icon) per theme.
fn tint(i: usize, dark: bool) -> (Color, Color) {
    const LIGHT: [(u32, u32); 6] = [
        (0xD5EEEA, 0x0C877C),
        (0xDCE8F7, 0x2F6DB5),
        (0xF6E8D3, 0xB86E12),
        (0xF5DEE2, 0xB83A55),
        (0xE6E1F4, 0x6650B0),
        (0xDDEDDA, 0x3C8A3A),
    ];
    const DARK: [(u32, u32); 6] = [
        (0x173D3A, 0x4FD1C0),
        (0x1B2E45, 0x7FB2EE),
        (0x3A2E1C, 0xEAB062),
        (0x3D2129, 0xEE8BA0),
        (0x2B2642, 0xB3A2F0),
        (0x203621, 0x8BD488),
    ];
    let (a, b) = if dark { DARK[i % 6] } else { LIGHT[i % 6] };
    (Color::hex(a), Color::hex(b))
}

// ---------------------------------------------------------------------------------------------
// Clock

/// Civil date from days since 1970-01-01 (proleptic Gregorian): (year, month 1..=12, day).
fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + (m <= 2) as i64, m, d)
}

/// What the clock shows for a given time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClockFace {
    /// Wall time: minutes since the epoch (local).
    Wall(i64),
    /// The same on a 12-hour clock ("2:05 PM").
    Wall12(i64),
    /// No real-time clock: minutes of uptime.
    Uptime(i64),
}

impl ClockFace {
    pub fn lines(self) -> (Buf<16>, Buf<24>) {
        let (mut a, mut b) = (Buf::new(), Buf::new());
        match self {
            ClockFace::Wall(min) | ClockFace::Wall12(min) => {
                let days = min.div_euclid(1440);
                let m = min.rem_euclid(1440);
                if let ClockFace::Wall12(_) = self {
                    let h = (m / 60 + 11) % 12 + 1;
                    let _ = write!(a, "{}:{:02} {}", h, m % 60, if m < 720 { "AM" } else { "PM" });
                } else {
                    let _ = write!(a, "{:02}:{:02}", m / 60, m % 60);
                }
                const WD: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
                const MO: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
                let (_, mo, d) = civil(days);
                let _ = write!(b, "{} {} {}", WD[days.rem_euclid(7) as usize], d, MO[(mo as usize - 1) % 12]);
            }
            ClockFace::Uptime(min) => {
                let _ = write!(a, "{}:{:02}", min / 60, min % 60);
                let _ = write!(b, "uptime");
            }
        }
        (a, b)
    }
}

// ---------------------------------------------------------------------------------------------
// Panel

/// Something on the panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PanelHit {
    /// The bar itself (no item).
    Bar,
    Launcher,
    Task(u32),
    Layout,
    Status,
    Clock,
    Power,
}

pub(crate) struct Panel {
    pub rect: Rect,
    pub cache: Surface<'static>,
    pub dirty: bool,
    pub tasks: Vec<(u32, Rect)>,
    pub hover: Option<PanelHit>,
    pub pressed: Option<PanelHit>,
}

const P_BTN: i32 = 38;

impl Panel {
    pub fn new(screen: Size) -> Panel {
        let mut p = Panel { rect: Rect::EMPTY, cache: Surface::new(0, 0), dirty: true, tasks: Vec::new(), hover: None, pressed: None };
        p.place(screen);
        p
    }

    pub fn place(&mut self, screen: Size) {
        self.rect = Rect::new(PANEL_MARGIN, screen.h - PANEL_MARGIN - PANEL_H, screen.w - 2 * PANEL_MARGIN, PANEL_H);
        self.dirty = true;
    }

    fn y0(&self) -> i32 {
        (PANEL_H - P_BTN) / 2
    }

    pub fn launcher_btn(&self) -> Rect {
        Rect::new(6, self.y0(), P_BTN + 4, P_BTN)
    }
    pub fn power_btn(&self) -> Rect {
        Rect::new(self.rect.w - 6 - P_BTN, self.y0(), P_BTN, P_BTN)
    }
    pub fn clock_rect(&self) -> Rect {
        let p = self.power_btn();
        Rect::new(p.x - 4 - 84, self.y0(), 84, P_BTN)
    }
    pub fn layout_rect(&self) -> Rect {
        let c = self.clock_rect();
        Rect::new(c.x - 4 - 40, self.y0(), 40, P_BTN)
    }
    pub fn status_rect(&self) -> Rect {
        let l = self.layout_rect();
        Rect::new(l.x - 4 - 64, self.y0(), 64, P_BTN)
    }

    /// Lays out taskbar buttons: `items` are (window id, preferred width) in taskbar order.
    /// Buttons keep their preferred width when they fit, else share the room equally.
    pub fn layout_tasks(&mut self, items: &[(u32, i32)]) {
        self.tasks.clear();
        let x0 = self.launcher_btn().right() + 10;
        let x1 = self.status_rect().x - 12;
        let n = items.len() as i32;
        if n == 0 {
            return;
        }
        let room = x1 - x0 - (n - 1) * 4;
        let total: i32 = items.iter().map(|(_, w)| *w).sum();
        let fair = (room / n).max(44);
        let mut x = x0;
        for &(id, pref) in items {
            let w = if total <= room { pref } else { pref.min(fair) };
            if x + w > x1 {
                break; // no room: the switcher still lists every window
            }
            self.tasks.push((id, Rect::new(x, self.y0(), w, P_BTN)));
            x += w + 4;
        }
    }

    /// Preferred width of a taskbar button showing `title`.
    pub fn task_width(look: &Look, title: &str) -> i32 {
        let st = style(look, 13.5, look.ui.colors.text);
        (10 + 18 + 8 + measure(&st, title) as i32 + 14).clamp(44, 220)
    }

    /// Screen rect of a task button.
    pub fn task_rect(&self, id: u32) -> Option<Rect> {
        self.tasks.iter().find(|(i, _)| *i == id).map(|(_, r)| r.translate(self.rect.x, self.rect.y))
    }

    pub fn hit(&self, p: Point) -> Option<PanelHit> {
        if !self.rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        if self.launcher_btn().contains(l) {
            return Some(PanelHit::Launcher);
        }
        if self.power_btn().contains(l) {
            return Some(PanelHit::Power);
        }
        if self.clock_rect().contains(l) {
            return Some(PanelHit::Clock);
        }
        if self.layout_rect().contains(l) {
            return Some(PanelHit::Layout);
        }
        if self.status_rect().contains(l) {
            return Some(PanelHit::Status);
        }
        Some(self.tasks.iter().find(|(_, r)| r.contains(l)).map_or(PanelHit::Bar, |(id, _)| PanelHit::Task(*id)))
    }
}

/// Everything the panel shows, gathered by the engine.
pub(crate) struct PanelState<'a> {
    pub wins: &'a [Window],
    pub focus: Option<u32>,
    pub launcher_open: bool,
    pub menu_open: bool,
    pub status: Status,
    pub clock: ClockFace,
    pub layout: Layout,
}

pub(crate) fn render_panel(p: &mut Panel, st: &PanelState<'_>, look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    p.dirty = false;
    let size = p.rect.size();
    if p.cache.size() != size {
        p.cache = Surface::new(size.w, size.h);
    }
    let (hover, pressed) = (p.hover, p.pressed);
    let lb = p.launcher_btn();
    let (pw, cr, lr, sr) = (p.power_btn(), p.clock_rect(), p.layout_rect(), p.status_rect());
    let tasks = p.tasks.clone();
    let colors = look.ui.colors;
    let mut c = p.cache.canvas();
    c.clear(Color::TRANSPARENT);
    let bg_for = |h: PanelHit, active: bool| -> Option<Color> {
        if pressed == Some(h) {
            Some(look.btn_press)
        } else if active {
            Some(colors.accent_soft)
        } else if hover == Some(h) {
            Some(look.btn_hover)
        } else {
            None
        }
    };
    // Launcher button.
    if let Some(bg) = bg_for(PanelHit::Launcher, st.launcher_open) {
        c.fill_rounded_rect(lb, 11.0, bg);
    }
    icons.draw_centered(&mut c, Icon::Grid, lb, 20, colors.accent);
    // Separator between launcher and tasks.
    c.fill_rect(Rect::new(lb.right() + 5, 14, 1, PANEL_H - 28), look.border);
    // Taskbar.
    for (id, r) in &tasks {
        let Some(w) = st.wins.iter().find(|w| w.id == *id) else { continue };
        let active = st.focus == Some(*id) && !w.minimized;
        if let Some(bg) = bg_for(PanelHit::Task(*id), active) {
            c.fill_rounded_rect(*r, 10.0, bg);
        }
        let dim = w.minimized;
        let ic = if active { colors.accent } else if dim { colors.text_disabled } else { colors.text_dim };
        let tc = if dim { colors.text_dim } else { colors.text };
        let icon_r = Rect::new(r.x + 10, r.y, 18, r.h);
        icons.draw_centered(&mut c, w.icon, icon_r, 18, ic);
        if r.w > 64 {
            let s = style(look, 13.5, tc);
            let x = icon_r.right() + 8;
            draw_text_elided(&mut c, g, &s, Point::new(x, baseline(&s, r.y, r.h)), &w.title, (r.right() - 10 - x) as f32);
        }
        // Running indicator: a short bar, accent and wider when active.
        let (iw, col) = if active { (16, colors.accent) } else { (6, colors.border_strong) };
        c.fill_rounded_rect(Rect::new(r.x + (r.w - iw) / 2, r.bottom() + 1, iw, 3), 1.5, col);
    }
    // Status meters: CPU and memory as two slim vertical gauges.
    if let Some(bg) = bg_for(PanelHit::Status, false) {
        c.fill_rounded_rect(sr, 10.0, bg);
    }
    let mem = (st.status.mem_used.min(st.status.mem_total).saturating_mul(100)).checked_div(st.status.mem_total).unwrap_or(0) as i32;
    for (k, (icon, v)) in [(Icon::Cpu, st.status.cpu.min(100) as i32), (Icon::Memory, mem)].iter().enumerate() {
        let x = sr.x + 6 + k as i32 * 30;
        icons.draw_centered(&mut c, *icon, Rect::new(x, sr.y, 16, sr.h), 16, colors.text_dim);
        let track = Rect::new(x + 19, sr.y + 9, 5, sr.h - 18);
        c.fill_rounded_rect(track, 2.5, look.btn_press);
        let h = (track.h * v / 100).clamp(if *v > 0 { 2 } else { 0 }, track.h);
        let col = if *v >= 90 { colors.danger } else if *v >= 70 { colors.warning } else { colors.accent };
        c.fill_rounded_rect(Rect::new(track.x, track.bottom() - h, track.w, h), 2.5, col);
    }
    // Keyboard layout chip.
    if let Some(bg) = bg_for(PanelHit::Layout, false) {
        c.fill_rounded_rect(lr, 10.0, bg);
    }
    let chip = Rect::new(lr.x + 5, lr.y + 9, lr.w - 10, lr.h - 18);
    c.stroke_rounded_rect(chip, 5.0, 1.0, colors.border_strong);
    text_centered(&mut c, g, &style(look, 11.5, colors.text_dim), chip, st.layout.short_name());
    // Clock.
    if let Some(bg) = bg_for(PanelHit::Clock, false) {
        c.fill_rounded_rect(cr, 10.0, bg);
    }
    let (l1, l2) = st.clock.lines();
    let s1 = style(look, 14.5, colors.text);
    let s2 = style(look, 11.0, colors.text_dim);
    let top = Rect::new(cr.x, cr.y + 2, cr.w, 19);
    let bot = Rect::new(cr.x, cr.y + 19, cr.w, 16);
    text_centered(&mut c, g, &s1, top, l1.as_str());
    text_centered(&mut c, g, &s2, bot, l2.as_str());
    // Power / quick settings.
    if let Some(bg) = bg_for(PanelHit::Power, st.menu_open) {
        c.fill_rounded_rect(pw, 11.0, bg);
    }
    icons.draw_centered(&mut c, Icon::Power, pw, 18, colors.text_dim);
}

// ---------------------------------------------------------------------------------------------
// Launcher

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LauncherHit {
    App(usize),
    Power,
    Inside,
}

pub(crate) struct Launcher {
    pub open: bool,
    /// Open/close fade: (start, opening).
    pub anim: Option<(u64, bool)>,
    pub rect: Rect,
    pub query: String,
    pub matches: Vec<usize>,
    pub sel: usize,
    pub hover: Option<LauncherHit>,
    pub cache: Surface<'static>,
    pub dirty: bool,
}

const L_W: i32 = 572;
const L_COLS: i32 = 5;
const L_ROWS: i32 = 3;
const L_TILE: Size = Size::new(104, 104);
const L_PAD: i32 = 26;
const L_GRID_Y: i32 = 112;
const L_FOOT: i32 = 60;
pub(crate) const L_ANIM_MS: u32 = 140;

impl Launcher {
    pub fn new() -> Launcher {
        Launcher {
            open: false,
            anim: None,
            rect: Rect::EMPTY,
            query: String::new(),
            matches: Vec::new(),
            sel: 0,
            hover: None,
            cache: Surface::new(0, 0),
            dirty: true,
        }
    }

    pub fn size() -> Size {
        Size::new(L_W, L_GRID_Y + L_ROWS * L_TILE.h + 12 + L_FOOT)
    }

    pub fn place(&mut self, panel: Rect) {
        let s = Launcher::size();
        self.rect = Rect::new(panel.x, panel.y - 10 - s.h, s.w, s.h);
    }

    pub fn filter(&mut self, apps: &[AppEntry]) {
        self.matches.clear();
        let q = self.query.as_str();
        for (i, a) in apps.iter().enumerate() {
            if q.is_empty() || contains_ci(&a.name, q) {
                self.matches.push(i);
            }
        }
        self.matches.truncate((L_COLS * L_ROWS) as usize);
        self.sel = self.sel.min(self.matches.len().saturating_sub(1));
        self.dirty = true;
    }

    fn tile(&self, k: usize) -> Rect {
        let col = k as i32 % L_COLS;
        let row = k as i32 / L_COLS;
        let x0 = (L_W - L_COLS * L_TILE.w) / 2;
        Rect::new(x0 + col * L_TILE.w, L_GRID_Y + row * L_TILE.h, L_TILE.w, L_TILE.h)
    }

    fn power_btn(&self) -> Rect {
        let h = self.rect.h;
        Rect::new(L_W - L_PAD - 36 + 6, h - L_FOOT + (L_FOOT - 36) / 2, 36, 36)
    }

    pub fn hit(&self, p: Point) -> Option<LauncherHit> {
        if !self.open || !self.rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        if self.power_btn().contains(l) {
            return Some(LauncherHit::Power);
        }
        for k in 0..self.matches.len() {
            if self.tile(k).inset(4, 4).contains(l) {
                return Some(LauncherHit::App(k));
            }
        }
        Some(LauncherHit::Inside)
    }

    /// Moves the selection by `dx` columns / `dy` rows (clamped).
    pub fn nav(&mut self, dx: i32, dy: i32) {
        let n = self.matches.len() as i32;
        if n == 0 {
            return;
        }
        let s = (self.sel as i32 + dx + dy * L_COLS).clamp(0, n - 1);
        if s as usize != self.sel {
            self.sel = s as usize;
            self.dirty = true;
        }
    }
}

/// Case-insensitive (ASCII + Latin-1 lower-casing via `char::to_lowercase`) substring test,
/// without allocating.
fn contains_ci(hay: &str, needle: &str) -> bool {
    let lower = |c: char| c.to_lowercase().next().unwrap_or(c);
    let hs: Vec<char> = hay.chars().map(lower).collect();
    let ns: Vec<char> = needle.chars().map(lower).collect();
    if ns.is_empty() {
        return true;
    }
    hs.windows(ns.len()).any(|w| w == ns.as_slice())
}

pub(crate) fn render_launcher(l: &mut Launcher, apps: &[AppEntry], look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    l.dirty = false;
    let size = l.rect.size();
    if l.cache.size() != size {
        l.cache = Surface::new(size.w, size.h);
    }
    let colors = look.ui.colors;
    let tiles: Vec<Rect> = (0..l.matches.len()).map(|k| l.tile(k)).collect();
    let power = l.power_btn();
    let (hover, sel, matches) = (l.hover, l.sel, l.matches.clone());
    let mut c = l.cache.canvas();
    c.clear(Color::TRANSPARENT);
    let full = Rect::new(0, 0, size.w, size.h);
    c.fill_rounded_rect(full, 18.0, look.popup_bg);
    c.stroke_rounded_rect(full, 18.0, 1.0, look.popup_border);
    // Search field.
    let field = Rect::new(L_PAD, 24, size.w - 2 * L_PAD, 44);
    let field_bg = if look.dark { Color::hex(0x141A1B) } else { Color::hex(0xEEF2F2) };
    c.fill_rounded_rect(field, 12.0, field_bg);
    c.stroke_rounded_rect(field, 12.0, 2.0, colors.accent);
    icons.draw_centered(&mut c, Icon::Search, Rect::new(field.x + 12, field.y, 20, field.h), 18, colors.text_dim);
    let tx = field.x + 44;
    let s = style(look, 15.0, colors.text);
    let by = baseline(&s, field.y, field.h);
    let w = if l.query.is_empty() {
        draw_text(&mut c, g, &style(look, 15.0, colors.text_dim), Point::new(tx + 4, by), "Search apps");
        0.0
    } else {
        draw_text_elided(&mut c, g, &s, Point::new(tx, by), &l.query, (field.right() - 20 - tx) as f32)
    };
    // Caret (static: no blinking, so an open launcher costs nothing while idle).
    c.fill_rect(Rect::new(tx + w as i32 + 1, field.y + 12, 2, field.h - 24), colors.accent);
    // Section caption.
    let cap = style(look, 12.0, colors.text_dim);
    let caption = if l.query.is_empty() { "Applications" } else { "Results" };
    draw_text(&mut c, g, &cap, Point::new(L_PAD + 2, 98), caption);
    // Grid.
    if matches.is_empty() {
        let r = Rect::new(0, L_GRID_Y, size.w, L_ROWS * L_TILE.h);
        let mut msg: Buf<96> = Buf::new();
        let _ = write!(msg, "No app matches \u{201C}{}\u{201D}", l.query);
        text_centered(&mut c, g, &style(look, 14.0, colors.text_dim), r, msg.as_str());
    }
    for (k, (&app, t)) in matches.iter().zip(&tiles).enumerate() {
        let Some(a) = apps.get(app) else { continue };
        let cell = t.inset(4, 4);
        if k == sel {
            c.fill_rounded_rect(cell, 14.0, colors.accent_soft.fade(if look.dark { 200 } else { 255 }));
            c.stroke_rounded_rect(cell, 14.0, 1.5, colors.accent.fade(150));
        } else if hover == Some(LauncherHit::App(k)) {
            c.fill_rounded_rect(cell, 14.0, look.btn_hover);
        }
        let (bg, fg) = tint(app, look.dark);
        let badge = Rect::new(cell.x + (cell.w - 52) / 2, cell.y + 10, 52, 52);
        c.fill_rounded_rect(badge, 15.0, bg);
        icons.draw_centered(&mut c, a.icon, badge, 26, fg);
        let name = Rect::new(cell.x + 4, badge.bottom() + 6, cell.w - 8, 20);
        text_centered(&mut c, g, &style(look, 13.0, colors.text), name, &a.name);
    }
    // Footer.
    let fy = size.h - L_FOOT;
    let foot_bg = if look.dark { Color::rgba(0, 0, 0, 40) } else { Color::rgba(20, 60, 60, 10) };
    c.set_clip(Rect::new(0, fy, size.w, L_FOOT));
    c.fill_rounded_rect(full, 18.0, foot_bg);
    c.reset_clip();
    c.fill_rect(Rect::new(1, fy, size.w - 2, 1), look.popup_border);
    let avatar = Rect::new(L_PAD - 4, fy + (L_FOOT - 32) / 2, 32, 32);
    c.fill_circle(avatar.x as f32 + 16.0, avatar.y as f32 + 16.0, 16.0, colors.accent);
    icons.draw_centered(&mut c, Icon::User, avatar, 18, colors.on_accent);
    let n1 = style(look, 14.0, colors.text);
    draw_text(&mut c, g, &n1, Point::new(avatar.right() + 10, fy + 26), "vibeOS");
    draw_text(&mut c, g, &style(look, 11.5, colors.text_dim), Point::new(avatar.right() + 10, fy + 43), "Lagoon desktop");
    if hover == Some(LauncherHit::Power) {
        c.fill_rounded_rect(power, 10.0, look.btn_hover);
    }
    icons.draw_centered(&mut c, Icon::Power, power, 18, colors.text_dim);
}

// ---------------------------------------------------------------------------------------------
// Quick settings / power menu

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuItem {
    Dark,
    Layout,
    Motion,
    Restart,
    PowerOff,
    Settings,
}

const MENU: [Option<MenuItem>; 7] = [
    Some(MenuItem::Dark),
    Some(MenuItem::Layout),
    Some(MenuItem::Motion),
    Some(MenuItem::Settings),
    None,
    Some(MenuItem::Restart),
    Some(MenuItem::PowerOff),
];
const M_W: i32 = 248;
const M_ROW: i32 = 38;
const M_SEP: i32 = 11;
const M_PAD: i32 = 6;

pub(crate) struct Menu {
    pub open: bool,
    pub rect: Rect,
    pub hover: Option<usize>,
    pub sel: Option<usize>,
    pub cache: Surface<'static>,
    pub dirty: bool,
}

/// Values shown in the menu.
pub(crate) struct MenuState {
    pub dark: bool,
    pub layout: Layout,
    pub reduce_motion: bool,
}

impl Menu {
    pub fn new() -> Menu {
        Menu { open: false, rect: Rect::EMPTY, hover: None, sel: None, cache: Surface::new(0, 0), dirty: true }
    }

    fn rows() -> impl Iterator<Item = (usize, Option<MenuItem>, Rect)> {
        let mut y = M_PAD;
        MENU.iter().enumerate().map(move |(i, m)| {
            let h = if m.is_some() { M_ROW } else { M_SEP };
            let r = Rect::new(M_PAD, y, M_W - 2 * M_PAD, h);
            y += h;
            (i, *m, r)
        })
    }

    pub fn size() -> Size {
        let h: i32 = Menu::rows().map(|(_, _, r)| r.h).sum();
        Size::new(M_W, h + 2 * M_PAD)
    }

    /// Opens above `anchor` (screen rect), right-aligned with it.
    pub fn place(&mut self, anchor: Rect, screen: Size) {
        let s = Menu::size();
        let x = (anchor.right() - s.w).clamp(4, (screen.w - s.w - 4).max(4));
        self.rect = Rect::new(x, anchor.y - 10 - s.h, s.w, s.h);
    }

    pub fn hit(&self, p: Point) -> Option<Option<usize>> {
        if !self.open || !self.rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        Some(Menu::rows().find(|(_, m, r)| m.is_some() && r.contains(l)).map(|(i, _, _)| i))
    }

    pub fn item(i: usize) -> Option<MenuItem> {
        MENU.get(i).copied().flatten()
    }

    /// Moves the keyboard selection to the next/previous item.
    pub fn nav(&mut self, d: i32) {
        let n = MENU.len() as i32;
        let mut i = self.sel.map_or(if d > 0 { -1 } else { n }, |s| s as i32);
        for _ in 0..n {
            i = (i + d).rem_euclid(n);
            if MENU[i as usize].is_some() {
                break;
            }
        }
        self.sel = Some(i as usize);
        self.dirty = true;
    }
}

pub(crate) fn render_menu(m: &mut Menu, st: &MenuState, look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    m.dirty = false;
    let size = m.rect.size();
    if m.cache.size() != size {
        m.cache = Surface::new(size.w, size.h);
    }
    let colors = look.ui.colors;
    let (hover, sel) = (m.hover, m.sel);
    let mut c = m.cache.canvas();
    c.clear(Color::TRANSPARENT);
    let full = Rect::new(0, 0, size.w, size.h);
    c.fill_rounded_rect(full, 14.0, look.popup_bg);
    c.stroke_rounded_rect(full, 14.0, 1.0, look.popup_border);
    for (i, item, r) in Menu::rows() {
        let Some(item) = item else {
            c.fill_rect(Rect::new(r.x + 8, r.y + r.h / 2, r.w - 16, 1), look.border);
            continue;
        };
        if hover == Some(i) || sel == Some(i) {
            c.fill_rounded_rect(r, 9.0, look.btn_hover);
        }
        let danger = item == MenuItem::PowerOff;
        let (icon, label) = match item {
            MenuItem::Dark => (if st.dark { Icon::Moon } else { Icon::Sun }, "Dark appearance"),
            MenuItem::Layout => (Icon::More, "Keyboard layout"),
            MenuItem::Motion => (Icon::Eye, "Reduce motion"),
            MenuItem::Settings => (Icon::Settings, "All settings\u{2026}"),
            MenuItem::Restart => (Icon::Refresh, "Restart"),
            MenuItem::PowerOff => (Icon::Power, "Shut down"),
        };
        let fg = if danger { colors.danger } else { colors.text };
        let ir = Rect::new(r.x + 10, r.y, 18, r.h);
        if item == MenuItem::Layout {
            // No keyboard icon in the set: a small keycap grid drawn in the icon style.
            let k = Rect::new(ir.x, ir.y + (ir.h - 13) / 2, 18, 13);
            c.stroke_rounded_rect(k, 2.5, 1.5, colors.text_dim);
            for (dx, dy) in [(4, 3), (8, 3), (12, 3), (4, 6), (8, 6), (12, 6)] {
                c.fill_rect(Rect::new(k.x + dx, k.y + dy, 2, 2), colors.text_dim);
            }
            c.fill_rect(Rect::new(k.x + 5, k.y + 9, 8, 1), colors.text_dim);
        } else {
            icons.draw_centered(&mut c, icon, ir, 18, if danger { colors.danger } else { colors.text_dim });
        }
        let s = style(look, 14.0, fg);
        draw_text(&mut c, g, &s, Point::new(r.x + 40, baseline(&s, r.y, r.h)), label);
        let toggle = match item {
            MenuItem::Dark => Some(st.dark),
            MenuItem::Motion => Some(st.reduce_motion),
            _ => None,
        };
        if let Some(on) = toggle {
            // A miniature switch, matching vibe-ui's.
            let t = Rect::new(r.right() - 10 - 32, r.y + (r.h - 18) / 2, 32, 18);
            c.fill_rounded_rect(t, 9.0, if on { colors.accent } else { colors.border_strong });
            let kx = if on { t.right() - 9 } else { t.x + 9 };
            c.fill_circle(kx as f32, t.y as f32 + 9.0, 7.0, Color::WHITE);
        }
        if item == MenuItem::Layout {
            let s = style(look, 13.0, colors.accent);
            let txt = st.layout.short_name();
            let w = measure(&s, txt) as i32;
            draw_text(&mut c, g, &s, Point::new(r.right() - 12 - w, baseline(&s, r.y, r.h)), txt);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Window switcher

pub(crate) struct Switcher {
    pub open: bool,
    pub order: Vec<u32>,
    pub sel: usize,
    pub rect: Rect,
    pub tiles: Vec<Rect>,
    pub cache: Surface<'static>,
    pub dirty: bool,
    /// Thumbnails must be (re)rendered from the windows' pixels.
    pub thumbs_dirty: bool,
    pub hover: Option<usize>,
}

const S_TILE: Size = Size::new(208, 176);
const S_THUMB: Size = Size::new(184, 120);
const S_PAD: i32 = 18;

impl Switcher {
    pub fn new() -> Switcher {
        Switcher {
            open: false,
            order: Vec::new(),
            sel: 0,
            rect: Rect::EMPTY,
            tiles: Vec::new(),
            cache: Surface::new(0, 0),
            dirty: true,
            thumbs_dirty: true,
            hover: None,
        }
    }

    pub fn place(&mut self, screen: Size) {
        let n = self.order.len().max(1) as i32;
        let per_row = ((screen.w - 2 * S_PAD - 80) / S_TILE.w).clamp(1, 6);
        let cols = n.min(per_row);
        let rows = (n + per_row - 1) / per_row;
        let size = Size::new(cols * S_TILE.w + 2 * S_PAD, rows * S_TILE.h + 2 * S_PAD);
        self.rect = crate::look::center_in(size, Rect::new(0, 0, screen.w, screen.h - crate::look::PANEL_RESERVE));
        self.tiles = (0..n).map(|i| Rect::new(S_PAD + (i % per_row) * S_TILE.w, S_PAD + (i / per_row) * S_TILE.h, S_TILE.w, S_TILE.h)).collect();
        self.dirty = true;
        self.thumbs_dirty = true;
    }

    pub fn hit(&self, p: Point) -> Option<Option<usize>> {
        if !self.open || !self.rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.rect.x, p.y - self.rect.y);
        Some(self.tiles.iter().take(self.order.len()).position(|t| t.contains(l)))
    }
}

pub(crate) fn render_switcher(s: &mut Switcher, wins: &[Window], look: &Look, g: &mut GlyphCache, icons: &mut IconCache) {
    s.dirty = false;
    s.thumbs_dirty = false;
    let size = s.rect.size();
    if s.cache.size() != size {
        s.cache = Surface::new(size.w, size.h);
    }
    let colors = look.ui.colors;
    let (sel, hover) = (s.sel, s.hover);
    let tiles = s.tiles.clone();
    let order = s.order.clone();
    let mut c = s.cache.canvas();
    c.clear(Color::TRANSPARENT);
    let full = Rect::new(0, 0, size.w, size.h);
    c.fill_rounded_rect(full, 20.0, look.popup_bg);
    c.stroke_rounded_rect(full, 20.0, 1.0, look.popup_border);
    for (k, (id, t)) in order.iter().zip(&tiles).enumerate() {
        let Some(w) = wins.iter().find(|w| w.id == *id) else { continue };
        let cell = t.inset(6, 6);
        if k == sel {
            c.fill_rounded_rect(cell, 14.0, colors.accent_soft);
            c.stroke_rounded_rect(cell, 14.0, 2.0, colors.accent);
        } else if hover == Some(k) {
            c.fill_rounded_rect(cell, 14.0, look.btn_hover);
        }
        // Thumbnail: the window content scaled to fit, on a neutral card.
        let area = Rect::new(t.x + (t.w - S_THUMB.w) / 2, t.y + 14, S_THUMB.w, S_THUMB.h);
        let src = w.pixels.size();
        if src.w > 0 && src.h > 0 {
            let k = (area.w as f32 / src.w as f32).min(area.h as f32 / src.h as f32).min(1.0);
            let (tw, th) = (((src.w as f32 * k) as i32).max(1), ((src.h as f32 * k) as i32).max(1));
            let dst = Rect::new(area.x + (area.w - tw) / 2, area.y + (area.h - th) / 2, tw, th);
            c.fill_rect(dst.outset(1), look.border);
            c.blit_scaled(&w.pixels.view(), w.pixels.bounds(), dst, Filter::Bilinear);
            if w.minimized {
                c.fill_rect(dst, look.popup_bg.fade(110));
            }
        } else {
            c.fill_rounded_rect(area, 8.0, look.content_bg);
        }
        let label = Rect::new(t.x + 14, area.bottom() + 8, t.w - 28, 22);
        icons.draw_centered(&mut c, w.icon, Rect::new(label.x, label.y, 16, label.h), 16, if k == sel { colors.accent } else { colors.text_dim });
        let st = style(look, 13.0, colors.text);
        draw_text_elided(&mut c, g, &st, Point::new(label.x + 22, baseline(&st, label.y, label.h)), &w.title, (label.w - 22) as f32);
    }
}

/// Blits a cached overlay surface with an opacity and vertical offset.
pub(crate) fn blit_overlay(c: &mut Canvas<'_>, s: &Surface<'_>, at: Point, opacity: u8) {
    let mode = if opacity == 255 { BlitMode::Over } else { BlitMode::Opacity(opacity) };
    c.blit(&s.view(), s.bounds(), at, mode);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_faces() {
        // 2026-11-30 14:32 UTC: 20_787 days since the epoch.
        let min = 20_787 * 1440 + 14 * 60 + 32;
        let (a, b) = ClockFace::Wall(min).lines();
        assert_eq!(a.as_str(), "14:32");
        assert_eq!(b.as_str(), "Mon 30 Nov");
        let (a, _) = ClockFace::Wall12(min).lines();
        assert_eq!(a.as_str(), "2:32 PM");
        let midnight = 20_787 * 1440 + 5;
        assert_eq!(ClockFace::Wall12(midnight).lines().0.as_str(), "12:05 AM");
        assert_eq!(ClockFace::Wall12(midnight + 12 * 60).lines().0.as_str(), "12:05 PM");
        let (a, b) = ClockFace::Uptime(125).lines();
        assert_eq!((a.as_str(), b.as_str()), ("2:05", "uptime"));
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(-1), (1969, 12, 31));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    #[test]
    fn buf_truncates_on_char_boundary() {
        let mut b: Buf<4> = Buf::new();
        let _ = write!(b, "aéé");
        assert_eq!(b.as_str(), "aé");
    }

    #[test]
    fn search_is_case_insensitive() {
        assert!(contains_ci("Terminal", "term"));
        assert!(contains_ci("Éditeur", "édit"));
        assert!(!contains_ci("Files", "x"));
    }
}
