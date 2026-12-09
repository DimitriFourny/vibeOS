//! Portrait touch-phone shell (active automatically when `screen.h > screen.w`, e.g. a 750×1334
//! panel at @2x = 375×667 logical pt):
//! - Top status bar (clock, active app title, CPU/RAM meters, Quick Settings / Power button)
//! - Always-on touch Home Screen (hero clock/date + 3-column squircle app grid)
//! - Bottom floating navigation bar (Home, Apps, Keyboard, Close/Power)

use core::fmt::Write;

use vibe_gfx::{
    draw_text_elided, BlitMode, Canvas, Color, GlyphCache, Point, Rect, Size, Surface, TextStyle,
};
use vibe_ui::{Icon, IconCache, Scale};

use crate::look::Look;
use crate::shell::{Buf, ClockFace};
use crate::{AppEntry, Status};

/// Logical heights (scaled by `Look::s`).
pub(crate) const STATUS_BAR_H: i32 = 34;
pub(crate) const NAV_BAR_H: i32 = 48;
pub(crate) const NAV_MARGIN: i32 = 6;
pub(crate) const NAV_RESERVE: i32 = NAV_BAR_H + 2 * NAV_MARGIN;

fn style(look: &Look, size: f32, color: Color) -> TextStyle<'static> {
    TextStyle::new(look.ui.fonts.ui, look.pxf(size), color)
}

fn baseline(st: &TextStyle<'_>, y: i32, h: i32) -> i32 {
    let lm = st.line_metrics();
    y + ((h as f32 + lm.ascent - lm.descent) / 2.0) as i32
}

fn text_centered(c: &mut Canvas<'_>, g: &mut GlyphCache, st: &TextStyle<'_>, r: Rect, s: &str) {
    let e = vibe_gfx::elide(st, s, r.w as f32);
    let x = r.x + ((r.w as f32 - e.width) / 2.0) as i32;
    draw_text_elided(c, g, st, Point::new(x, baseline(st, r.y, r.h)), s, r.w as f32);
}

fn app_tint(i: usize, dark: bool) -> (Color, Color) {
    const LIGHT: [(u32, u32); 9] = [
        (0xD5EEEA, 0x0C877C),
        (0xDCE8F7, 0x2F6DB5),
        (0x232B2E, 0x4FD1C0),
        (0xEFE3FA, 0x7A42B8),
        (0xF6E8D3, 0xB86E12),
        (0xDDEDDA, 0x2E7D32),
        (0xF5DEE2, 0xB83A55),
        (0xDCEAF4, 0x1E6B9B),
        (0xE4E8EC, 0x475569),
    ];
    const DARK: [(u32, u32); 9] = [
        (0x163E3B, 0x5CE0CF),
        (0x1B314D, 0x7AB8FF),
        (0x192529, 0x5AE6C8),
        (0x2E2246, 0xC49BFF),
        (0x3D2D18, 0xF5B963),
        (0x1D3822, 0x7CE08A),
        (0x421F2A, 0xF58BA4),
        (0x193447, 0x6EC8F5),
        (0x262F34, 0xA8BEC4),
    ];
    let (a, b) = if dark { DARK[i % 9] } else { LIGHT[i % 9] };
    (Color::hex(a), Color::hex(b))
}

// ---------------------------------------------------------------------------------------------
// Hit targets

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PhoneNavBtn {
    Home,
    Apps,
    Keyboard,
    Action, // Close active app, or Power/Settings on Home
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PhoneHit {
    StatusMenu,
    Nav(PhoneNavBtn),
    HomeApp(usize),
}

// ---------------------------------------------------------------------------------------------
// PhoneShell state

pub(crate) struct PhoneShell {
    pub screen: Size,
    pub s: Scale,
    pub status_rect: Rect,
    pub nav_rect: Rect,
    pub home_rect: Rect,
    pub status_cache: Surface<'static>,
    pub nav_cache: Surface<'static>,
    pub home_cache: Surface<'static>,
    pub status_dirty: bool,
    pub nav_dirty: bool,
    pub home_dirty: bool,
    pub pressed: Option<PhoneHit>,
}

impl PhoneShell {
    pub fn new(screen: Size, s: Scale) -> Self {
        let mut p = Self {
            screen,
            s,
            status_rect: Rect::EMPTY,
            nav_rect: Rect::EMPTY,
            home_rect: Rect::EMPTY,
            status_cache: Surface::new(0, 0),
            nav_cache: Surface::new(0, 0),
            home_cache: Surface::new(0, 0),
            status_dirty: true,
            nav_dirty: true,
            home_dirty: true,
            pressed: None,
        };
        p.place(screen, s);
        p
    }

    pub fn place(&mut self, screen: Size, s: Scale) {
        self.screen = screen;
        self.s = s;
        let sh = s.px(STATUS_BAR_H);
        let nh = s.px(NAV_BAR_H);
        let nm = s.px(NAV_MARGIN);
        self.status_rect = Rect::new(0, 0, screen.w, sh);
        self.nav_rect = Rect::new(nm, screen.h - nm - nh, (screen.w - 2 * nm).max(1), nh);
        let top = sh;
        let bot = screen.h - s.px(NAV_RESERVE);
        self.home_rect = Rect::new(0, top, screen.w, (bot - top).max(1));
        self.status_dirty = true;
        self.nav_dirty = true;
        self.home_dirty = true;
    }

    pub fn nav_btn_rect(&self, btn: PhoneNavBtn) -> Rect {
        let pad = self.s.px(4);
        let inner_w = (self.nav_rect.w - 2 * pad).max(4);
        let slot = inner_w / 4;
        let idx = match btn {
            PhoneNavBtn::Home => 0,
            PhoneNavBtn::Apps => 1,
            PhoneNavBtn::Keyboard => 2,
            PhoneNavBtn::Action => 3,
        };
        Rect::new(pad + idx * slot, pad, slot, (self.nav_rect.h - 2 * pad).max(1))
    }

    fn is_landscape_home(&self) -> bool {
        self.home_rect.w > self.home_rect.h
    }

    pub fn home_app_rect(&self, index: usize) -> Rect {
        let pad_x = self.s.px(16);
        let (cols, grid_y, cell_h) = if self.is_landscape_home() {
            let cols = if self.home_rect.w >= self.s.px(540) { 6i32 } else { 4i32 };
            let rows = (12 + cols - 1) / cols;
            let header_h = self.s.px(52);
            let pad_y = self.s.px(6);
            let avail_h = (self.home_rect.h - header_h - pad_y).max(rows);
            let cell_h = (avail_h / rows).clamp(self.s.px(74), self.s.px(108));
            (cols, header_h, cell_h)
        } else {
            (3i32, self.s.px(136), self.s.px(108))
        };
        let col = (index as i32) % cols;
        let row = (index as i32) / cols;
        let grid_w = (self.home_rect.w - 2 * pad_x).max(cols);
        let cell_w = grid_w / cols;
        Rect::new(pad_x + col * cell_w, grid_y + row * cell_h, cell_w, cell_h)
    }

    pub fn hit_bars(&self, p: Point) -> Option<PhoneHit> {
        if self.status_rect.contains(p) {
            return Some(PhoneHit::StatusMenu);
        }
        if self.nav_rect.contains(p) {
            let l = Point::new(p.x - self.nav_rect.x, p.y - self.nav_rect.y);
            for btn in [
                PhoneNavBtn::Home,
                PhoneNavBtn::Apps,
                PhoneNavBtn::Keyboard,
                PhoneNavBtn::Action,
            ] {
                if self.nav_btn_rect(btn).contains(l) {
                    return Some(PhoneHit::Nav(btn));
                }
            }
        }
        None
    }

    pub fn hit_home(&self, p: Point, app_count: usize) -> Option<PhoneHit> {
        if !self.home_rect.contains(p) {
            return None;
        }
        let l = Point::new(p.x - self.home_rect.x, p.y - self.home_rect.y);
        for i in 0..app_count.min(12) {
            if self.home_app_rect(i).inset(self.s.px(4), self.s.px(4)).contains(l) {
                return Some(PhoneHit::HomeApp(i));
            }
        }
        None
    }

    pub fn dirty_all(&mut self) {
        self.status_dirty = true;
        self.nav_dirty = true;
        self.home_dirty = true;
    }
}

pub(crate) struct PhoneRenderState<'a> {
    pub apps: &'a [AppEntry],
    pub active_title: Option<&'a str>,
    pub has_open_window: bool,
    pub window_count: usize,
    pub osk_open: bool,
    pub menu_open: bool,
    pub clock: ClockFace,
    pub status: Status,
}

pub(crate) fn render_phone_status(
    p: &mut PhoneShell,
    st: &PhoneRenderState<'_>,
    look: &Look,
    g: &mut GlyphCache,
    icons: &mut IconCache,
) {
    let size = p.status_rect.size();
    if p.status_cache.size() != size {
        p.status_cache = Surface::new(size.w, size.h);
    }
    p.status_dirty = false;
    let colors = look.ui.colors;
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let mut c = p.status_cache.canvas();
    c.clear(Color::TRANSPARENT);

    let bg = if look.dark {
        Color::rgba(10, 18, 22, 210)
    } else {
        Color::rgba(244, 249, 249, 215)
    };
    c.fill_rect(Rect::new(0, 0, size.w, size.h), bg);
    c.fill_rect(Rect::new(0, size.h - look.line, size.w, look.line), look.panel_border);

    // Left: Clock
    let (time_s, _) = st.clock.lines();
    let clock_r = Rect::new(px(12), 0, px(86), size.h);
    let ts = style(look, 14.0, colors.text);
    draw_text_elided(
        &mut c,
        g,
        &ts,
        Point::new(clock_r.x, baseline(&ts, 0, size.h)),
        time_s.as_str(),
        clock_r.w as f32,
    );

    // Center: active app title or vibeOS pill
    let title = st.active_title.unwrap_or("vibeOS");
    let center_r = Rect::new(px(98), 0, (size.w - px(208)).max(px(40)), size.h);
    text_centered(&mut c, g, &style(look, 13.0, colors.text_dim), center_r, title);

    // Right: compact CPU & RAM bars + menu icon
    let right_x = size.w - px(106);
    if st.menu_open || p.pressed == Some(PhoneHit::StatusMenu) {
        let pill = Rect::new(right_x - px(4), px(4), px(102), size.h - px(8));
        c.fill_rounded_rect(pill, pxf(9.0), colors.accent_soft);
    }
    let mem = (st.status.mem_used.min(st.status.mem_total).saturating_mul(100))
        .checked_div(st.status.mem_total)
        .unwrap_or(0) as i32;
    for (k, v) in [st.status.cpu.min(100) as i32, mem].iter().enumerate() {
        let gx = right_x + px(4) + k as i32 * px(26);
        let icon = if k == 0 { Icon::Cpu } else { Icon::Memory };
        icons.draw_centered(&mut c, icon, Rect::new(gx, 0, px(14), size.h), px(13), colors.text_dim);
        let tw = px(4);
        let track = Rect::new(gx + px(16), px(8), tw, size.h - px(16));
        c.fill_rounded_rect(track, tw as f32 * 0.5, look.btn_press);
        let h = (track.h * *v / 100).clamp(if *v > 0 { px(2) } else { 0 }, track.h);
        let col = if *v >= 90 {
            colors.danger
        } else if *v >= 70 {
            colors.warning
        } else {
            colors.accent
        };
        c.fill_rounded_rect(Rect::new(track.x, track.bottom() - h, track.w, h), tw as f32 * 0.5, col);
    }
    let menu_r = Rect::new(size.w - px(38), 0, px(30), size.h);
    icons.draw_centered(
        &mut c,
        Icon::Power,
        menu_r,
        px(16),
        if st.menu_open { colors.accent } else { colors.text },
    );
}

pub(crate) fn render_phone_nav(
    p: &mut PhoneShell,
    st: &PhoneRenderState<'_>,
    look: &Look,
    g: &mut GlyphCache,
    icons: &mut IconCache,
) {
    let size = p.nav_rect.size();
    if p.nav_cache.size() != size {
        p.nav_cache = Surface::new(size.w, size.h);
    }
    p.nav_dirty = false;
    let colors = look.ui.colors;
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let btn_rects = [
        p.nav_btn_rect(PhoneNavBtn::Home),
        p.nav_btn_rect(PhoneNavBtn::Apps),
        p.nav_btn_rect(PhoneNavBtn::Keyboard),
        p.nav_btn_rect(PhoneNavBtn::Action),
    ];
    let pressed_hit = p.pressed;
    let mut c = p.nav_cache.canvas();
    c.clear(Color::TRANSPARENT);

    let full = Rect::new(0, 0, size.w, size.h);
    let rad = pxf(18.0);
    c.fill_rounded_rect(full, rad, look.panel_bg);
    c.stroke_rounded_rect(full, rad, look.line as f32, look.panel_border);

    let btns = [
        (PhoneNavBtn::Home, Icon::Home, "Home", !st.has_open_window),
        (PhoneNavBtn::Apps, Icon::Grid, "Apps", false),
        (PhoneNavBtn::Keyboard, Icon::Edit, "Keys", st.osk_open),
        (
            PhoneNavBtn::Action,
            if st.has_open_window { Icon::Close } else { Icon::Power },
            if st.has_open_window { "Close" } else { "Power" },
            st.menu_open && !st.has_open_window,
        ),
    ];

    for ((btn, icon, label, active), r) in btns.into_iter().zip(btn_rects) {
        let pressed = pressed_hit == Some(PhoneHit::Nav(btn));
        if pressed {
            c.fill_rounded_rect(r, pxf(13.0), look.btn_press);
        } else if active {
            c.fill_rounded_rect(r, pxf(13.0), colors.accent_soft);
        }
        let fg = if active {
            colors.accent
        } else if btn == PhoneNavBtn::Action && st.has_open_window {
            colors.danger
        } else {
            colors.text
        };
        let icon_r = Rect::new(r.x, r.y + px(2), r.w, px(22));
        icons.draw_centered(&mut c, icon, icon_r, px(18), fg);

        // Small badge count on Apps button when windows are open
        if btn == PhoneNavBtn::Apps && st.window_count > 0 {
            let mut b: Buf<8> = Buf::new();
            let _ = write!(b, "{}", st.window_count);
            let badge = Rect::new(r.x + r.w / 2 + px(8), r.y + px(2), px(15), px(13));
            c.fill_rounded_rect(badge, pxf(6.5), colors.accent);
            text_centered(&mut c, g, &style(look, 9.5, colors.on_accent), badge, b.as_str());
        }

        let lbl_r = Rect::new(r.x, r.y + px(24), r.w, px(14));
        text_centered(&mut c, g, &style(look, 10.0, if active { colors.accent } else { colors.text_dim }), lbl_r, label);
    }
}

pub(crate) fn render_phone_home(
    p: &mut PhoneShell,
    st: &PhoneRenderState<'_>,
    look: &Look,
    g: &mut GlyphCache,
    icons: &mut IconCache,
) {
    let size = p.home_rect.size();
    if p.home_cache.size() != size {
        p.home_cache = Surface::new(size.w, size.h);
    }
    p.home_dirty = false;
    let colors = look.ui.colors;
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let count = st.apps.len().min(12);
    let app_rects: alloc::vec::Vec<Rect> = (0..count).map(|i| p.home_app_rect(i)).collect();
    let pressed_hit = p.pressed;
    let landscape = p.is_landscape_home();
    let mut c = p.home_cache.canvas();
    c.clear(Color::TRANSPARENT);

    let (l1, l2) = st.clock.lines();
    let mem_pct = (st.status.mem_used.min(st.status.mem_total).saturating_mul(100))
        .checked_div(st.status.mem_total)
        .unwrap_or(0);
    let mut pill_buf: Buf<48> = Buf::new();
    if st.status.mem_total == 0 && st.status.cpu == 0 {
        let _ = write!(pill_buf, "vibeOS");
    } else {
        let _ = write!(
            pill_buf,
            "vibeOS  \u{2022}  CPU {}%  \u{2022}  RAM {}%",
            st.status.cpu.min(100),
            mem_pct
        );
    }
    let pill_bg = if look.dark {
        Color::rgba(255, 255, 255, 16)
    } else {
        Color::rgba(0, 40, 44, 14)
    };

    if landscape {
        // Compact single-row header inside y = 0..px(52) so all rows fit in landscape.
        let clock_st = style(look, 26.0, colors.text);
        let clock_r = Rect::new(px(16), px(8), px(94), px(36));
        draw_text_elided(
            &mut c,
            g,
            &clock_st,
            Point::new(clock_r.x, baseline(&clock_st, clock_r.y, clock_r.h)),
            l1.as_str(),
            clock_r.w as f32,
        );
        let date_st = style(look, 13.0, colors.text_dim);
        let pill_w = px(224).min((size.w - px(210)).max(px(120)));
        let date_w = (size.w - px(138) - pill_w).max(px(60));
        let date_r = Rect::new(px(114), px(12), date_w, px(28));
        draw_text_elided(
            &mut c,
            g,
            &date_st,
            Point::new(date_r.x, baseline(&date_st, date_r.y, date_r.h)),
            l2.as_str(),
            date_r.w as f32,
        );
        let pill = Rect::new(size.w - px(16) - pill_w, px(15), pill_w, px(22));
        c.fill_rounded_rect(pill, pxf(11.0), pill_bg);
        text_centered(&mut c, g, &style(look, 10.5, colors.text_dim), pill, pill_buf.as_str());
    } else {
        // Hero Clock & Date
        let clock_r = Rect::new(px(16), px(22), size.w - px(32), px(58));
        text_centered(&mut c, g, &style(look, 48.0, colors.text), clock_r, l1.as_str());

        let sub_r = Rect::new(px(16), px(82), size.w - px(32), px(22));
        text_centered(&mut c, g, &style(look, 14.0, colors.text_dim), sub_r, l2.as_str());

        // Subtle frosted status pill
        let pill_w = px(236);
        let pill = Rect::new((size.w - pill_w) / 2, px(108), pill_w, px(22));
        c.fill_rounded_rect(pill, pxf(11.0), pill_bg);
        text_centered(&mut c, g, &style(look, 10.5, colors.text_dim), pill, pill_buf.as_str());
    }

    // Responsive App Grid (3x4 portrait, 6x2 or 4x3 landscape)
    for (i, cell) in app_rects.into_iter().enumerate() {
        let a = &st.apps[i];
        let hit_r = cell.inset(px(4), px(4));
        if pressed_hit == Some(PhoneHit::HomeApp(i)) {
            c.fill_rounded_rect(hit_r, pxf(18.0), look.btn_press);
        }
        let (bg, fg) = app_tint(i, look.dark);
        let bs = (cell.h - px(36)).clamp(px(36), px(62));
        let top_pad = if cell.h < px(90) { px(4) } else { px(8) };
        let badge = Rect::new(cell.x + (cell.w - bs) / 2, cell.y + top_pad, bs, bs);
        c.fill_rounded_rect(badge, pxf(18.0), bg);
        c.stroke_rounded_rect(
            badge,
            pxf(18.0),
            look.line as f32,
            if look.dark {
                Color::rgba(255, 255, 255, 26)
            } else {
                Color::rgba(0, 40, 44, 22)
            },
        );
        let icon_px = (bs / 2).max(px(18));
        icons.draw_centered(&mut c, a.icon, badge, icon_px, fg);

        let lbl_gap = if cell.h < px(90) { px(4) } else { px(7) };
        let lbl_r = Rect::new(cell.x + px(4), badge.bottom() + lbl_gap, cell.w - px(8), px(20));
        text_centered(&mut c, g, &style(look, 12.5, colors.text), lbl_r, &a.name);
    }
}

pub(crate) fn blit_surface(c: &mut Canvas<'_>, src: &Surface<'static>, at: Point) {
    if src.width() > 0 && src.height() > 0 {
        c.blit(&src.view(), src.bounds(), at, BlitMode::Over);
    }
}
