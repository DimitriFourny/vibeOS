//! [`Engine`]: the compositor engine and its host API (see the crate docs for the contract).

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Canvas, GlyphCache, Point, Rect, Region, ShadowCache, Size, Surface};
use vibe_proto::{Event, Request};
use vibe_ui::{Fonts, IconCache, Scale};

use crate::cursor::{CursorImage, CursorKind, CursorSet};
use crate::keymap::{Keyboard, Layout};
use crate::look::{wallpaper, Look};
use crate::osk::Osk;
use crate::phone::{PhoneShell, NAV_RESERVE, STATUS_BAR_H};
use crate::shell::{ClockFace, Launcher, Menu, Panel, Switcher};
use crate::window::{Ctl, Window};
use crate::{AppEntry, ClientId, ClientMemory, Config, FormFactor, HostAction, Rotation, Status};

/// Pointer grab: who receives pointer events while buttons are held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Grab {
    None,
    /// A button went down in a window's content: it gets all motion until release.
    Client { win: u32 },
    /// Dragging a window by its title bar.
    Move { win: u32, off: Point, start: Point, moved: bool },
    /// Resizing from `edges`.
    Resize { win: u32, edges: u8, start: Point, frame: Rect },
    /// A title-bar button is held.
    Ctl { win: u32, ctl: Ctl },
    /// A shell item is held (activated on release over the same item).
    Shell(crate::input::ShellTarget),
}

/// Per-client state.
pub(crate) struct Client {
    pub id: ClientId,
    pub greeted: bool,
    pub name: String,
    pub icon: vibe_ui::Icon,
    pub windows: u32,
    pub queued: u32,
    pub errors: u32,
    /// Settings subscription: 0 none, 1 `GetSettings` (gets `Settings` events), 2
    /// `GetFullSettings` (gets `FullSettings` events).
    pub settings_sub: u8,
}

/// Counters for tests and benchmarks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Frames rendered.
    pub frames: u64,
    /// Pixels composited (sum of damaged areas).
    pub pixels: u64,
    /// Client commits processed.
    pub commits: u64,
    /// Pixels copied from client buffers.
    pub copied: u64,
}

/// The compositor engine: scene, window management, input routing, client protocol, shell
/// and damage-tracked rendering. Pure: it never blocks, reads no clock and performs no I/O.
pub struct Engine {
    /// Logical screen size (width and height swapped at 90° and 270°).
    pub(crate) screen: Size,
    /// Physical framebuffer size.
    pub(crate) phys_screen: Size,
    pub(crate) rotation: Rotation,
    pub(crate) frame_interval: u64,
    pub(crate) reduce_motion: bool,
    pub(crate) hw_cursor_allowed: bool,
    pub(crate) sw_cursor: bool,
    pub(crate) stage: Option<Surface<'static>>,
    pub(crate) show_clock: bool,
    pub(crate) tz_minutes: i32,
    pub(crate) clock_24h: bool,

    pub(crate) fonts: Fonts,
    pub(crate) look: Look,
    pub(crate) glyphs: GlyphCache,
    pub(crate) icons: IconCache,
    pub(crate) shadows: ShadowCache,
    pub(crate) wallpaper: Surface<'static>,
    /// Coverage of a bottom-left content corner (`corner_r²`).
    pub(crate) corner: Vec<u8>,
    pub(crate) corner_r: i32,
    pub(crate) cursors: CursorSet,
    /// Cursor size at 100 % ([`Config::cursor_size`]).
    pub(crate) cursor_base: i32,
    /// The mode the display booted in.
    pub(crate) boot_screen: Size,
    /// [`Config::fixed_resolution`].
    pub(crate) fixed_resolution: bool,

    /// Windows, bottom to top.
    pub(crate) wins: Vec<Window>,
    pub(crate) next_win: u32,
    pub(crate) next_seq: u32,
    pub(crate) focus: Option<u32>,
    /// Most recently focused first.
    pub(crate) mru: Vec<u32>,
    pub(crate) clients: Vec<Client>,
    pub(crate) next_client: u32,

    pub(crate) kbd: Keyboard,
    pub(crate) pointer: Point,
    pub(crate) buttons: u8,
    pub(crate) grab: Grab,
    pub(crate) pointer_win: Option<u32>,
    pub(crate) last_title_click: Option<(u64, Point, u32)>,
    pub(crate) cursor: Option<CursorKind>,
    pub(crate) cursor_changed: bool,
    pub(crate) snap: Option<(crate::window::Mode, Rect)>,
    pub(crate) consumed: [u64; 4],
    pub(crate) logo_alone: bool,

    pub(crate) apps: Vec<AppEntry>,
    pub(crate) status: Status,
    pub(crate) wall_offset: Option<i64>,
    pub(crate) clock_face: ClockFace,
    pub(crate) panel: Panel,
    pub(crate) launcher: Launcher,
    pub(crate) menu: Menu,
    pub(crate) switcher: Switcher,
    pub(crate) phone_mode: bool,
    form_factor: FormFactor,
    pub(crate) phone: PhoneShell,
    pub(crate) osk: Osk,
    /// Active touch-drag scroll in phone mode: (win_id, start_pt, last_y, scrolling).
    pub(crate) touch_scroll: Option<(u32, Point, i32, bool)>,
    pub(crate) clipboard: String,

    pub(crate) now: u64,
    /// Panel visibility at the last frame (it hides under a top fullscreen window).
    pub(crate) panel_was_hidden: bool,
    pub(crate) damage: Region,
    pub(crate) last_frame: Option<u64>,
    pub(crate) events: VecDeque<(ClientId, Event)>,
    pub(crate) actions: VecDeque<HostAction>,
    pub(crate) stats: Stats,
}

/// Snapshot of a window for the host / tests ([`Engine::windows`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowInfo {
    /// Owning client.
    pub client: ClientId,
    /// The client's id for the window.
    pub id: u32,
    /// Title.
    pub title: String,
    /// Outer frame (decorations included), screen coordinates.
    pub frame: Rect,
    /// Content area, screen coordinates.
    pub content: Rect,
    /// Geometry mode.
    pub mode: crate::Mode,
    /// Minimized?
    pub minimized: bool,
    /// Has keyboard focus?
    pub focused: bool,
    /// Visible (mapped: the client committed at least once)?
    pub mapped: bool,
}

/// The screen size as a protocol resolution.
pub(crate) fn res_of(s: Size) -> vibe_proto::Resolution {
    vibe_proto::Resolution::new(s.w.clamp(0, u16::MAX as i32) as u16, s.h.clamp(0, u16::MAX as i32) as u16)
}

/// Glyph cache budget: 512 KiB at 100 %, growing with the glyph area (scale²).
fn glyph_budget(s: Scale) -> usize {
    let p = s.percent() as usize;
    512 * 1024 * p * p / 10_000
}

/// Cursor image size for a 100 % size `base` at scale `s` (at most 64: the hardware cursor).
fn cursor_px(base: i32, s: Scale) -> i32 {
    s.px(base).min(64)
}

fn corner_mask(r: i32) -> Vec<u8> {
    let mut v = Vec::with_capacity((r * r) as usize);
    let rf = r as f32;
    for y in 0..r {
        for x in 0..r {
            let dx = rf - (x as f32 + 0.5);
            let dy = y as f32 + 0.5;
            let d2 = dx * dx + dy * dy;
            // Signed distance to the circle edge, via a cheap sqrt (Newton from a guess).
            let mut s = if d2 > 0.0 { (d2 + rf * rf) / (2.0 * rf) } else { 0.0 };
            for _ in 0..3 {
                if s > 0.0 {
                    s = 0.5 * (s + d2 / s);
                }
            }
            let cov = (0.5 - (s - rf)).clamp(0.0, 1.0);
            v.push((cov * 255.0 + 0.5) as u8);
        }
    }
    v
}

impl Engine {
    /// Creates the engine for a screen of `cfg.screen` pixels. `fonts` are the desktop fonts
    /// (as for vibe-ui). Renders the wallpaper and rasterizes the cursors (a few ms).
    pub fn new(cfg: Config, fonts: Fonts) -> Engine {
        let phys_screen = Size::new(cfg.screen.w.clamp(64, vibe_gfx::MAX_DIM), cfg.screen.h.clamp(64, vibe_gfx::MAX_DIM));
        let rotation = cfg.rotation;
        let screen = rotation.logical_size(phys_screen);
        let hw_cursor_allowed = !cfg.software_cursor;
        let sw_cursor = !hw_cursor_allowed || rotation != Rotation::R0;
        let phone_mode = cfg.form_factor.is_touch(screen);
        let scale = Scale::new(vibe_proto::clamp_scale(res_of(screen), cfg.scale)).unwrap_or(Scale::ONE);
        let look = Look::new_with_phone(fonts, cfg.dark, scale, phone_mode);
        let corner_r = look.radius - look.line;
        let mut kbd = Keyboard::new(cfg.layout);
        kbd.repeat_delay = cfg.repeat_delay_ms;
        kbd.repeat_interval = cfg.repeat_interval_ms;
        let mut e = Engine {
            screen,
            phys_screen,
            rotation,
            frame_interval: cfg.frame_interval_ms.max(1) as u64,
            reduce_motion: cfg.reduce_motion,
            hw_cursor_allowed,
            sw_cursor,
            stage: None,
            show_clock: cfg.clock,
            tz_minutes: cfg.tz_minutes,
            clock_24h: cfg.clock_24h,
            fonts,
            look,
            glyphs: GlyphCache::new(glyph_budget(scale)),
            icons: IconCache::new(),
            shadows: ShadowCache::new(6),
            wallpaper: wallpaper(screen, cfg.dark),
            corner: corner_mask(corner_r),
            corner_r,
            cursors: CursorSet::new(cursor_px(cfg.cursor_size, scale)),
            cursor_base: cfg.cursor_size,
            boot_screen: cfg.boot_screen.unwrap_or(phys_screen),
            fixed_resolution: cfg.fixed_resolution,
            wins: Vec::new(),
            next_win: 1,
            next_seq: 0,
            focus: None,
            mru: Vec::new(),
            clients: Vec::new(),
            next_client: 1,
            kbd,
            pointer: Point::new(screen.w / 2, screen.h / 2),
            buttons: 0,
            grab: Grab::None,
            pointer_win: None,
            last_title_click: None,
            cursor: Some(CursorKind::Arrow),
            cursor_changed: true,
            snap: None,
            consumed: [0; 4],
            logo_alone: false,
            apps: cfg.apps,
            status: Status::default(),
            wall_offset: None,
            clock_face: ClockFace::Uptime(0),
            panel: Panel::new(screen, scale),
            launcher: Launcher::new(),
            menu: Menu::new(),
            switcher: Switcher::new(),
            phone_mode,
            form_factor: cfg.form_factor,
            phone: PhoneShell::new(screen, scale),
            osk: Osk::new(),
            touch_scroll: None,
            clipboard: String::new(),
            now: 0,
            panel_was_hidden: false,
            damage: Region::new(),
            last_frame: None,
            events: VecDeque::new(),
            actions: VecDeque::new(),
            stats: Stats::default(),
        };
        e.launcher.place(e.panel.rect, scale);
        e.osk.place(screen, scale);
        let apps = core::mem::take(&mut e.apps);
        e.launcher.filter(&apps);
        e.apps = apps;
        e.damage_all();
        e
    }

    // -----------------------------------------------------------------------------------------
    // Configuration

    /// Logical screen size (width and height swapped when rotated 90° or 270°).
    pub fn screen_size(&self) -> Size {
        self.screen
    }

    /// Physical framebuffer size in pixels.
    pub fn physical_screen_size(&self) -> Size {
        self.phys_screen
    }

    /// Current clockwise screen rotation.
    pub fn rotation(&self) -> Rotation {
        self.rotation
    }

    /// True if the compositor is currently drawing the cursor itself (software cursor
    /// configured, or rotated away from 0°).
    pub fn software_cursor_active(&self) -> bool {
        self.sw_cursor
    }

    /// Maps a physical framebuffer / absolute input point into logical screen coordinates.
    pub fn phys_to_logical(&self, p: Point) -> Point {
        let clamped = Point::new(
            p.x.clamp(0, self.phys_screen.w - 1),
            p.y.clamp(0, self.phys_screen.h - 1),
        );
        self.rotation.inv(self.phys_screen, clamped)
    }

    /// Maps a logical screen point into physical framebuffer coordinates.
    pub fn logical_to_phys(&self, p: Point) -> Point {
        let clamped = Point::new(
            p.x.clamp(0, self.screen.w - 1),
            p.y.clamp(0, self.screen.h - 1),
        );
        self.rotation.fwd(self.phys_screen, clamped)
    }

    /// The area windows maximize into (the screen minus the panel, or status + nav + OSK in phone mode).
    pub fn work_area(&self) -> Rect {
        if self.phone_mode {
            let top = self.look.px(STATUS_BAR_H);
            let osk_h = if self.osk.open { self.osk.rect.h } else { 0 };
            let bot = self.screen.h - self.look.px(NAV_RESERVE) - osk_h;
            Rect::new(0, top, self.screen.w, (bot - top).max(1))
        } else {
            Rect::new(0, 0, self.screen.w, self.screen.h - self.look.panel_reserve())
        }
    }

    pub(crate) fn has_visible_window(&self) -> bool {
        self.wins.iter().any(|w| w.mapped && !w.minimized && !w.dying)
    }

    pub(crate) fn toggle_osk(&mut self) {
        if !self.phone_mode {
            return;
        }
        self.osk.open = !self.osk.open;
        self.osk.pressed = None;
        self.osk.dirty = true;
        self.phone.nav_dirty = true;
        // Refit maximized windows above the keyboard so input fields stay visible.
        for i in 0..self.wins.len() {
            if self.wins[i].mode == crate::Mode::Maximized && !self.wins[i].dying {
                let f = self.work_area();
                self.wins[i].frame = f;
                self.wins[i].geo = None;
                self.wins[i].title_dirty = true;
                self.configure(i, true);
            }
        }
        self.damage_all();
    }

    pub(crate) fn phone_go_home(&mut self) {
        if self.menu.open {
            self.close_menu();
        }
        if self.switcher.open {
            self.close_switcher(false);
        }
        if self.osk.open {
            self.toggle_osk();
        }
        let ids: Vec<u32> = self
            .wins
            .iter()
            .filter(|w| w.mapped && !w.minimized && !w.dying && w.kind == vibe_proto::WindowKind::Normal)
            .map(|w| w.id)
            .collect();
        for id in ids {
            self.minimize(id);
        }
        self.phone.dirty_all();
        self.damage_all();
    }

    /// The UI scale.
    pub fn scale(&self) -> Scale {
        self.look.s
    }

    /// Changes the UI scale (lowered to the largest one allowed on this screen, see
    /// [`vibe_proto::scale_allowed`]): rebuilds the look, cursors and shell, keeps every
    /// normal window's logical size and relative position (re-fitting maximized, tiled and
    /// fullscreen ones), rescales size limits, configures every window and tells clients.
    pub fn set_scale(&mut self, scale: Scale) {
        let scale = Scale::new(vibe_proto::clamp_scale(res_of(self.screen), scale.percent())).unwrap_or(Scale::ONE);
        let old = self.look.s;
        if scale == old {
            return;
        }
        self.look = Look::new_with_phone(self.fonts, self.look.dark, scale, self.phone_mode);
        self.corner_r = self.look.radius - self.look.line;
        self.corner = corner_mask(self.corner_r);
        self.glyphs = GlyphCache::new(glyph_budget(scale));
        self.icons = IconCache::new();
        self.shadows = ShadowCache::new(6);
        self.cursors = CursorSet::new(cursor_px(self.cursor_base, scale));
        self.cursor_changed = true;
        self.panel.place(self.screen, scale);
        self.launcher.place(self.panel.rect, scale);
        self.phone.place(self.screen, scale);
        self.osk.place(self.screen, scale);
        self.launcher.dirty = true;
        self.menu.open = false;
        self.menu.dirty = true;
        self.switcher.open = false;
        self.snap = None;
        let (o, n) = (old.percent() as i64, scale.percent() as i64);
        let k = |v: i32| ((v as i64 * n + o / 2) / o) as i32;
        for i in 0..self.wins.len() {
            let look = self.look;
            let w = &mut self.wins[i];
            w.reach = look.reach;
            w.title_dirty = true;
            w.snap_dirty = true;
            w.geo = None;
            w.min = Size::new(k(w.min.w), k(w.min.h));
            w.max = Size::new(if w.max.w > 0 { k(w.max.w) } else { 0 }, if w.max.h > 0 { k(w.max.h) } else { 0 });
            // The normal frame: same logical content size, same relative centre.
            let d = crate::window::decor_for(crate::Mode::Normal, &look);
            let rescale = |f: Rect, old_d: crate::window::Decor| -> Rect {
                let c = crate::window::content_of(f, old_d);
                let size = crate::window::frame_for(Size::new(k(c.w).max(1), k(c.h).max(1)), d);
                // The screen is unchanged: keeping the centre keeps the relative position.
                let (cx, cy) = (f.x + f.w / 2, f.y + f.h / 2);
                Rect::new(cx - size.w / 2, cy - size.h / 2, size.w, size.h)
            };
            let old_look_d = crate::window::Decor { title: old.px(crate::look::TITLE_H), border: old.line(), radius: old.px(crate::look::RADIUS) };
            w.restore = rescale(w.restore, old_look_d);
            if w.mode == crate::Mode::Normal {
                w.frame = rescale(w.frame, old_look_d);
            }
        }
        for i in 0..self.wins.len() {
            let (mode, id) = (self.wins[i].mode, self.wins[i].id);
            let f = if mode == crate::Mode::Normal { self.fit(self.wins[i].frame) } else { self.mode_frame(id, mode) };
            self.wins[i].frame = f;
            let r = self.fit(self.wins[i].restore);
            self.wins[i].restore = r;
            self.configure(i, true);
        }
        self.relayout_panel();
        self.damage_all();
        self.refresh_pointer();
        self.broadcast_settings();
    }

    /// A frame moved fully inside the work area when it fits (else constrained as by a drag),
    /// with its content shrunk to fit if needed.
    pub(crate) fn fit(&self, f: Rect) -> Rect {
        let work = self.work_area();
        let w = f.w.min(work.w).max(1);
        let h = f.h.min(work.h).max(1);
        let x = f.x.clamp(work.x, (work.right() - w).max(work.x));
        let y = f.y.clamp(work.y, (work.bottom() - h).max(work.y));
        Rect::new(x, y, w, h)
    }

    /// The host switched the display after [`HostAction::SetResolution`] (or tried to):
    /// `size` is the physical mode it is in now. A real change re-lays out the desktop
    /// ([`Engine::resize_screen`]), lowers the scale if it is no longer allowed and emits
    /// [`HostAction::SettingChanged`] for what changed; either way clients get the current
    /// settings (so a failed switch shows the old mode again).
    pub fn resolution_changed(&mut self, size: Size) {
        let before = (self.phys_screen, self.look.s);
        self.resize_screen(size);
        if self.phys_screen != before.0 {
            let r = res_of(self.phys_screen);
            self.actions.push_back(HostAction::SettingChanged { setting: vibe_proto::Setting::Resolution { w: r.width, h: r.height } });
        }
        if self.look.s != before.1 {
            self.actions.push_back(HostAction::SettingChanged { setting: vibe_proto::Setting::Scale(self.look.s.percent()) });
        }
        self.broadcast_settings();
    }

    /// Changes the clockwise screen rotation and re-lays out the desktop in the new logical
    /// screen space. Falls back to the software cursor while rotated away from 0°.
    pub fn set_rotation(&mut self, rot: Rotation) {
        if rot == self.rotation {
            return;
        }
        let old_sw = self.sw_cursor;
        self.rotation = rot;
        self.sw_cursor = !self.hw_cursor_allowed || self.rotation != Rotation::R0;
        if self.sw_cursor != old_sw {
            self.cursor_changed = true;
        }
        if self.rotation == Rotation::R0 {
            self.stage = None;
        }
        self.relayout_screen();
    }

    /// Whether the touch shell (home screen, navigation bar, on-screen keyboard) is active.
    pub fn phone_mode(&self) -> bool {
        self.phone_mode
    }

    /// Opens or closes the on-screen keyboard (phone mode) — what the shell's "Keys" button
    /// does. Tests reach the keyboard through this instead of tapping the nav bar.
    pub fn set_osk_open(&mut self, open: bool) {
        if self.phone_mode && self.osk.open != open {
            self.toggle_osk();
        }
    }

    /// Whether the on-screen keyboard is open (phone mode only).
    pub fn osk_open(&self) -> bool {
        self.phone_mode && self.osk.open
    }

    /// The on-screen keyboard's rect for key `(row, col)` in screen coordinates. `None` in
    /// desktop mode or outside its grid of 4 rows (the key count of a row is
    /// [`Engine::osk_row_len`]); an empty keyboard gives empty rects.
    pub fn osk_key_rect(&self, row: usize, col: usize) -> Option<Rect> {
        if !self.phone_mode || row >= 4 {
            return None;
        }
        let r = self.osk.key_rect(row, col);
        (r != Rect::EMPTY).then(|| r.translate(self.osk.rect.x, self.osk.rect.y))
    }

    /// How many keys the on-screen keyboard's row `row` has. `None` in desktop mode or for
    /// a row out of range.
    pub fn osk_row_len(&self, row: usize) -> Option<usize> {
        if !self.phone_mode || row >= 4 {
            return None;
        }
        self.osk.row_len(row)
    }

    /// What a screen point means to the on-screen keyboard: its key, or `None` for a point
    /// that types nothing. Tests audit touch hit-testing with this; the shell routes taps
    /// through the same code.
    pub fn osk_hit(&self, p: Point) -> Option<(usize, usize)> {
        if !self.phone_mode {
            return None;
        }
        self.osk.hit(p)
    }

    /// Changes the physical screen size (mode change): re-renders the wallpaper, re-fits
    /// maximized, tiled and fullscreen windows, keeps the others reachable, repaints everything.
    pub fn resize_screen(&mut self, size: Size) {
        let size = Size::new(size.w.clamp(64, vibe_gfx::MAX_DIM), size.h.clamp(64, vibe_gfx::MAX_DIM));
        if size == self.phys_screen {
            return;
        }
        self.phys_screen = size;
        self.relayout_screen();
    }

    fn relayout_screen(&mut self) {
        let size = self.rotation.logical_size(self.phys_screen);
        self.screen = size;
        self.phone_mode = self.form_factor.is_touch(size);
        self.look.phone = self.phone_mode;
        self.wallpaper = wallpaper(size, self.look.dark);
        let s = Scale::new(vibe_proto::clamp_scale(res_of(size), self.look.s.percent())).unwrap_or(Scale::ONE);
        if s != self.look.s {
            // The new logical screen is too small for the scale: lower it first (it re-lays out).
            self.set_scale(s);
        }
        self.panel.place(size, self.look.s);
        self.launcher.place(self.panel.rect, self.look.s);
        self.phone.place(size, self.look.s);
        self.osk.place(size, self.look.s);
        self.launcher.dirty = true;
        self.menu.open = false;
        self.menu.dirty = true;
        self.switcher.open = false;
        self.snap = None;
        self.phone.dirty_all();
        self.osk.dirty = true;
        for i in 0..self.wins.len() {
            let mode = self.wins[i].mode;
            let id = self.wins[i].id;
            let restore = self.fit(self.wins[i].restore);
            self.wins[i].restore = restore;
            if mode != crate::Mode::Normal {
                let f = self.mode_frame(id, mode);
                self.wins[i].frame = f;
            } else {
                let f = self.fit(self.wins[i].frame);
                self.wins[i].frame = f;
            }
            self.wins[i].geo = None;
            self.wins[i].title_dirty = true;
            self.wins[i].snap_dirty = true;
            self.configure(i, false);
        }
        self.relayout_panel();
        self.pointer = Point::new(self.pointer.x.clamp(0, size.w - 1), self.pointer.y.clamp(0, size.h - 1));
        self.refresh_pointer();
        self.damage_all();
        self.broadcast_settings();
    }

    /// True if the dark theme is active.
    pub fn dark(&self) -> bool {
        self.look.dark
    }

    /// Switches between the light and dark theme (repaints everything and tells clients).
    pub fn set_dark(&mut self, dark: bool) {
        if dark == self.look.dark {
            return;
        }
        self.look = Look::new_with_phone(self.fonts, dark, self.look.s, self.phone_mode);
        self.wallpaper = wallpaper(self.screen, dark);
        for w in &mut self.wins {
            w.title_dirty = true;
            w.snap_dirty = true;
        }
        self.panel.dirty = true;
        self.launcher.dirty = true;
        self.menu.dirty = true;
        self.switcher.dirty = true;
        self.phone.dirty_all();
        self.osk.dirty = true;
        let ids: Vec<ClientId> = self.clients.iter().filter(|c| c.greeted).map(|c| c.id).collect();
        for c in ids {
            self.send(c, Event::ThemeChanged { dark });
        }
        self.damage_all();
        self.broadcast_settings();
    }

    /// The active keyboard layout.
    pub fn layout(&self) -> Layout {
        self.kbd.layout()
    }

    /// Changes the keyboard layout.
    pub fn set_layout(&mut self, l: Layout) {
        if l != self.kbd.layout() {
            self.kbd.set_layout(l);
            self.dirty_panel();
            self.menu.dirty = true;
            if self.menu.open {
                self.damage.add(self.menu.rect);
            }
            self.broadcast_settings();
        }
    }

    /// Turns animations off (`true`) or on.
    pub fn set_reduce_motion(&mut self, on: bool) {
        if on == self.reduce_motion {
            return;
        }
        self.reduce_motion = on;
        self.menu.dirty = true;
        if self.menu.open {
            self.damage.add(self.menu.rect);
        }
        self.broadcast_settings();
    }

    /// True if animations are off.
    pub fn reduce_motion(&self) -> bool {
        self.reduce_motion
    }

    /// The time zone (minutes east of UTC) the host's wall clock is shifted by.
    pub fn timezone(&self) -> i32 {
        self.tz_minutes
    }

    /// Changes the time zone (clamped to ±24 h). The wall clock given to
    /// [`Engine::set_wall_clock`] is assumed to be shifted by the old zone: it is re-shifted
    /// at once (the panel clock updates now), and the host must shift later wall clock
    /// samples by [`Engine::timezone`].
    pub fn set_timezone(&mut self, minutes: i32) {
        let m = minutes.clamp(-24 * 60, 24 * 60);
        if m == self.tz_minutes {
            return;
        }
        if let Some(off) = self.wall_offset.as_mut() {
            *off += (m - self.tz_minutes) as i64 * 60_000;
        }
        self.tz_minutes = m;
        self.update_clock(self.now);
        self.broadcast_settings();
    }

    /// True if the panel clock shows 24-hour time.
    pub fn clock_24h(&self) -> bool {
        self.clock_24h
    }

    /// 24-hour (`true`) or 12-hour panel clock.
    pub fn set_clock_24h(&mut self, on: bool) {
        if on == self.clock_24h {
            return;
        }
        self.clock_24h = on;
        self.update_clock(self.now);
        self.broadcast_settings();
    }

    /// The current desktop settings.
    pub fn settings(&self) -> vibe_proto::Settings {
        vibe_proto::Settings {
            dark: self.look.dark,
            layout: String::from(self.kbd.layout().code()),
            tz_minutes: self.tz_minutes,
            reduce_motion: self.reduce_motion,
            clock_24h: self.clock_24h,
            scale: self.look.s.percent(),
            resolution: res_of(self.phys_screen),
            boot_resolution: res_of(self.boot_screen),
            fixed_resolution: self.fixed_resolution,
            rotation: self.rotation.degrees(),
        }
    }

    /// Validates and applies a setting as a change made by the user (or a client): returns
    /// false (nothing changed) for an invalid value. A real change emits
    /// [`HostAction::SettingChanged`] for the host to persist.
    pub fn change_setting(&mut self, s: vibe_proto::Setting) -> bool {
        use vibe_proto::Setting;
        let changed = match &s {
            Setting::Dark(v) => {
                let c = *v != self.look.dark;
                self.set_dark(*v);
                c
            }
            Setting::Layout(name) => {
                let Some(l) = Layout::from_code(name) else { return false };
                let c = l != self.kbd.layout();
                self.set_layout(l);
                c
            }
            Setting::TzMinutes(m) => {
                if !(vibe_proto::TZ_MIN_MINUTES..=vibe_proto::TZ_MAX_MINUTES).contains(m) {
                    return false;
                }
                let c = *m != self.tz_minutes;
                self.set_timezone(*m);
                c
            }
            Setting::ReduceMotion(v) => {
                let c = *v != self.reduce_motion;
                self.set_reduce_motion(*v);
                c
            }
            Setting::Clock24h(v) => {
                let c = *v != self.clock_24h;
                self.set_clock_24h(*v);
                c
            }
            Setting::Scale(v) => {
                let Some(k) = Scale::new(*v).filter(|_| vibe_proto::scale_allowed(res_of(self.screen), *v)) else { return false };
                let c = k != self.look.s;
                self.set_scale(k);
                c
            }
            Setting::Resolution { w, h } => {
                let r = vibe_proto::Resolution::new(*w, *h);
                if !vibe_proto::resolution_allowed(r, res_of(self.phys_screen), res_of(self.boot_screen)) {
                    return false;
                }
                if self.fixed_resolution && r != res_of(self.phys_screen) {
                    return false;
                }
                if r != res_of(self.phys_screen) {
                    // Applied by the host; persisted by `resolution_changed` once it worked.
                    self.actions.push_back(HostAction::SetResolution { width: *w as u32, height: *h as u32 });
                }
                return true;
            }
            Setting::Rotation(deg) => {
                let Some(rot) = Rotation::from_degrees(*deg) else { return false };
                let old_rot = self.rotation;
                let old_scale = self.look.s;
                self.set_rotation(rot);
                if self.rotation != old_rot {
                    self.actions.push_back(HostAction::SettingChanged { setting: Setting::Rotation(self.rotation.degrees()) });
                }
                if self.look.s != old_scale {
                    self.actions.push_back(HostAction::SettingChanged { setting: Setting::Scale(self.look.s.percent()) });
                }
                return true;
            }
        };
        if changed {
            // Normalized (e.g. "AZERTY" → "fr") so the host persists the canonical value.
            let setting = match s {
                Setting::Layout(_) => Setting::Layout(String::from(self.kbd.layout().code())),
                other => other,
            };
            self.actions.push_back(HostAction::SettingChanged { setting });
        }
        true
    }

    /// Sends the current settings to every subscribed client.
    pub(crate) fn broadcast_settings(&mut self) {
        if !self.clients.iter().any(|c| c.settings_sub > 0) {
            return;
        }
        let settings = self.settings();
        let ids: Vec<ClientId> = self.clients.iter().filter(|c| c.settings_sub > 0).map(|c| c.id).collect();
        for c in ids {
            self.send_settings(c, settings.clone());
        }
    }

    /// Sends `settings` in the event the client subscribed with.
    pub(crate) fn send_settings(&mut self, client: ClientId, settings: vibe_proto::Settings) {
        let full = self.clients.iter().any(|c| c.id == client && c.settings_sub >= 2);
        let ev = if full {
            Event::FullSettings { settings }
        } else {
            // Exactly what a version-1 client decodes: the newer fields at their defaults.
            let d = vibe_proto::Settings::default();
            Event::Settings { settings: vibe_proto::Settings { scale: d.scale, resolution: d.resolution, boot_resolution: d.boot_resolution, rotation: d.rotation, ..settings } }
        };
        self.send(client, ev);
    }

    /// Replaces the launcher's app list.
    pub fn set_apps(&mut self, apps: Vec<AppEntry>) {
        self.apps = apps;
        self.launcher.filter(&self.apps);
        self.phone.home_dirty = true;
        if self.launcher.open {
            self.damage.add(self.launcher.rect);
        }
        if self.phone_mode {
            self.damage.add(self.phone.home_rect);
        }
    }

    /// Updates the panel's CPU / memory indicators (repaints only if a gauge visibly moves).
    pub fn set_status(&mut self, s: Status) {
        let old = self.status;
        self.status = s;
        let pct = |u: u64, t: u64| u.min(t).saturating_mul(100).checked_div(t).unwrap_or(0);
        if old.cpu != s.cpu || pct(old.mem_used, old.mem_total) != pct(s.mem_used, s.mem_total) {
            self.dirty_panel_item(crate::shell::PanelHit::Status);
            if self.phone_mode {
                self.phone.status_dirty = true;
                self.damage.add(self.phone.status_rect);
                if !self.has_visible_window() {
                    self.phone.home_dirty = true;
                    self.damage.add(self.phone.home_rect);
                }
            }
        }
    }

    /// Sets the wall clock: `unix_ms` is the Unix time (ms, already shifted to the local time
    /// zone) at monotonic time `now`. `None` (the default, e.g. no RTC yet) makes the clock
    /// show uptime.
    pub fn set_wall_clock(&mut self, now: u64, unix_ms: Option<i64>) {
        self.wall_offset = unix_ms.map(|u| u - now as i64);
        self.update_clock(now);
    }

    // -----------------------------------------------------------------------------------------
    // Time, frames

    /// When the engine next needs [`Engine::tick`] or a frame (absolute monotonic ms), or
    /// `None` when idle (nothing animates, no key repeats and the clock is off): the host may
    /// sleep until the next input or client message.
    pub fn next_deadline(&self) -> Option<u64> {
        let mut d: Option<u64> = None;
        let mut min = |t: u64| d = Some(d.map_or(t, |x: u64| x.min(t)));
        if self.wants_frame() {
            min(self.last_frame.map_or(self.now, |t| (t + self.frame_interval).max(self.now)));
        }
        if let Some(t) = self.kbd.next_repeat() {
            min(t);
        }
        if self.show_clock {
            let wall = self.now as i64 + self.wall_offset.unwrap_or(0);
            let next = 60_000 - wall.rem_euclid(60_000);
            min(self.now + next as u64);
        }
        d
    }

    /// Advances timers to `now` (key repeat, clock). Cheap; call it whenever a deadline passes
    /// (calling it more often is harmless).
    pub fn tick(&mut self, now: u64) {
        self.now = self.now.max(now);
        while let Some(ev) = self.kbd.repeat(self.now) {
            self.key_event(ev);
            if self.kbd.next_repeat().is_none_or(|t| t > self.now) {
                break;
            }
        }
        self.update_clock(self.now);
    }

    fn update_clock(&mut self, now: u64) {
        let face = match self.wall_offset {
            Some(off) if !self.clock_24h => ClockFace::Wall12((now as i64 + off).div_euclid(60_000)),
            Some(off) => ClockFace::Wall((now as i64 + off).div_euclid(60_000)),
            None => ClockFace::Uptime((now / 60_000) as i64),
        };
        if face != self.clock_face {
            self.clock_face = face;
            if self.show_clock {
                self.dirty_panel_item(crate::shell::PanelHit::Clock);
                if self.phone_mode {
                    self.phone.status_dirty = true;
                    self.phone.home_dirty = true;
                    self.damage.add(self.phone.status_rect);
                    if !self.has_visible_window() {
                        self.damage.add(self.phone.home_rect);
                    }
                }
            }
        }
    }

    pub(crate) fn anims_active(&self) -> bool {
        self.launcher.anim.is_some() || self.wins.iter().any(|w| w.anim.is_some() || w.geo.is_some())
    }

    /// True if a frame should be rendered (damage, animation or owed frame callbacks).
    pub fn wants_frame(&self) -> bool {
        !self.damage.is_empty() || self.anims_active() || self.wins.iter().any(|w| w.frame_cb && w.interactive())
    }

    /// True if a frame is wanted and the frame interval since the last one has passed.
    pub fn frame_due(&self, now: u64) -> bool {
        self.wants_frame() && self.last_frame.is_none_or(|t| now >= t + self.frame_interval)
    }

    pub(crate) fn begin_render(&mut self, now: u64) -> Region {
        self.now = self.now.max(now);
        self.step_anims();
        let hidden = self.panel_hidden();
        if hidden != self.panel_was_hidden {
            self.panel_was_hidden = hidden;
            self.damage.add(self.panel.rect.outset(self.overlay_reach()));
        }
        self.prepare();
        let mut damage = core::mem::take(&mut self.damage);
        damage.clip_to(&Rect::new(0, 0, self.screen.w, self.screen.h));
        damage
    }

    pub(crate) fn end_render(&mut self, pixels: u64) {
        self.stats.frames += 1;
        self.stats.pixels += pixels;
        let now = self.now;
        for i in 0..self.wins.len() {
            // Hidden windows keep their callback owed (no frame is scheduled for them); it is
            // answered once they are visible again.
            if self.wins[i].frame_cb && self.wins[i].interactive() {
                self.wins[i].frame_cb = false;
                let (c, id) = (self.wins[i].client, self.wins[i].cid);
                self.send(c, Event::FrameDone { window: id, time_ms: now });
            }
        }
        // Frames stay on the interval grid: one that is late by less than an interval counts
        // from when it was due, so host timer slack does not add up into a lower frame rate.
        let due = self.last_frame.map(|t| t + self.frame_interval);
        self.last_frame = Some(match due {
            Some(d) if now >= d && now < d + self.frame_interval => d,
            _ => now,
        });
    }

    /// Renders a frame into `target` (the framebuffer, `screen_size()` pixels): advances
    /// animations to `now`, composites only the damaged area and returns it (present exactly
    /// these rectangles). Sends [`Event::FrameDone`] to windows that committed since the last
    /// frame. Returns an empty region (touching no pixel) when nothing changed.
    pub fn render(&mut self, now: u64, target: &mut Canvas<'_>) -> Region {
        let mut damage = self.begin_render(now);
        damage.clip_to(&target.bounds());
        self.compose(target, &damage);
        self.end_render(damage.area());
        damage
    }

    pub(crate) fn prepare_full(&mut self) -> Region {
        for w in &mut self.wins {
            w.title_dirty = true;
            w.snap_dirty = true;
        }
        self.panel.dirty = true;
        self.launcher.dirty = true;
        self.menu.dirty = true;
        if self.switcher.open {
            self.switcher.dirty = true;
            self.switcher.thumbs_dirty = true;
        }
        self.prepare();
        let mut all = Region::new();
        all.add(Rect::new(0, 0, self.screen.w, self.screen.h));
        all
    }

    /// Repaints the whole screen into `target` from the current state, re-rendering every
    /// cached element first, without any side effect on frame pacing or clients. Used to
    /// verify incremental rendering (the result must equal the incrementally maintained
    /// framebuffer) and for screenshots.
    pub fn render_full(&mut self, target: &mut Canvas<'_>) {
        let all = self.prepare_full();
        self.compose(target, &all);
    }

    /// Marks the whole screen for repainting (e.g. the framebuffer was lost).
    pub fn damage_all(&mut self) {
        self.damage.add(Rect::new(0, 0, self.screen.w, self.screen.h));
    }

    // -----------------------------------------------------------------------------------------
    // Outputs

    /// The next message for a client, if any. Drain until `None` after every batch of input
    /// and after `render`.
    pub fn next_event(&mut self) -> Option<(ClientId, Event)> {
        let (c, e) = self.events.pop_front()?;
        if let Some(cl) = self.clients.iter_mut().find(|x| x.id == c) {
            cl.queued = cl.queued.saturating_sub(1);
        }
        Some((c, e))
    }

    /// The next action for the host (launch an app, power off, release a buffer, ...).
    pub fn next_action(&mut self) -> Option<HostAction> {
        self.actions.pop_front()
    }

    /// The cursor image changed since the last call: `Some(Some(kind))` → show
    /// [`Engine::cursor_image`]`(kind)`, `Some(None)` → hide the cursor.
    pub fn take_cursor(&mut self) -> Option<Option<CursorKind>> {
        if !self.cursor_changed {
            return None;
        }
        self.cursor_changed = false;
        Some(self.cursor)
    }

    /// The current cursor image, if visible.
    pub fn cursor(&self) -> Option<CursorKind> {
        self.cursor
    }

    /// The rasterized image of a cursor kind.
    pub fn cursor_image(&self, kind: CursorKind) -> &CursorImage {
        self.cursors.get(kind)
    }

    /// The pointer position (screen pixels): move the hardware cursor so that its hotspot
    /// lands here.
    pub fn pointer(&self) -> Point {
        self.pointer
    }

    /// Counters (frames, composited pixels, commits, copied pixels).
    pub fn stats(&self) -> Stats {
        self.stats
    }

    // -----------------------------------------------------------------------------------------
    // Introspection

    /// Every window, bottom to top (closing windows excluded).
    pub fn windows(&self) -> Vec<WindowInfo> {
        self.wins
            .iter()
            .filter(|w| !w.dying)
            .map(|w| WindowInfo {
                client: w.client,
                id: w.cid,
                title: w.title.clone(),
                frame: w.frame,
                content: w.content_rect(&self.look),
                mode: w.mode,
                minimized: w.minimized,
                focused: self.focus == Some(w.id),
                mapped: w.mapped,
            })
            .collect()
    }

    /// The focused window as `(client, window id)`.
    pub fn focused(&self) -> Option<(ClientId, u32)> {
        let id = self.focus?;
        self.wins.iter().find(|w| w.id == id).map(|w| (w.client, w.cid))
    }

    /// Is the launcher open?
    pub fn launcher_open(&self) -> bool {
        self.launcher.open
    }

    /// Is the Alt-Tab switcher shown?
    pub fn switcher_open(&self) -> bool {
        self.switcher.open
    }

    /// Is the quick-settings / power menu open?
    pub fn menu_open(&self) -> bool {
        self.menu.open
    }

    /// Is the panel on screen (it hides under a fullscreen window)? The host only needs to
    /// sample [`Engine::set_status`] data while it is.
    pub fn panel_visible(&self) -> bool {
        !self.panel_hidden()
    }

    /// Screen rect of a window's taskbar button, if it has one.
    pub fn taskbar_button(&self, client: ClientId, id: u32) -> Option<Rect> {
        let i = self.idx_of(client, id)?;
        self.panel.task_rect(self.wins[i].id)
    }

    /// Number of connected clients.
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    // -----------------------------------------------------------------------------------------
    // Clients (thin wrappers; logic in clients.rs)

    /// A client connected: returns its id. `None` if [`crate::MAX_CLIENTS`] are connected
    /// (refuse the connection).
    pub fn client_connected(&mut self) -> Option<ClientId> {
        if self.clients.len() >= crate::MAX_CLIENTS {
            return None;
        }
        let id = ClientId(self.next_client);
        self.next_client = self.next_client.wrapping_add(1).max(1);
        self.clients.push(Client { id, greeted: false, name: String::new(), icon: vibe_ui::Icon::Grid, windows: 0, queued: 0, errors: 0, settings_sub: 0 });
        Some(id)
    }

    /// Decodes and handles one message from a client. A message that does not decode is
    /// answered with [`vibe_proto::Event::Error`] and counted; too many errors queue
    /// [`HostAction::Disconnect`]. See [`Engine::client_request`] for buffers.
    pub fn client_message(&mut self, now: u64, client: ClientId, bytes: &[u8], handles: &[u32], mem: &dyn ClientMemory) {
        match Request::decode(bytes, handles) {
            Ok(req) => self.client_request(now, client, req, mem),
            Err(_) => {
                // The handles of a rejected message are not ours: give them back to the host.
                for &h in handles {
                    self.actions.push_back(HostAction::ReleaseBuffer { client, buffer: h });
                }
                self.protocol_error(client, vibe_proto::ErrorCode::Malformed, 0);
            }
        }
    }
}
