//! Compositing: refreshes cached elements, then paints the damaged rectangles bottom to top
//! (wallpaper, windows with shadows, snap preview, panel, overlays, software cursor),
//! skipping everything hidden under an opaque window.

use vibe_gfx::{blend_over, mul_alpha, BlitMode, Canvas, Color, Filter, Point, Rect, Region, ShadowCache, Size, Surface};

use crate::cursor::CursorImage;
use crate::engine::Engine;
use crate::Rotation;
use crate::look::{
    ease_out, progress, subtract, Look, PANEL_RADIUS, SHADOW_BLUR_FOCUS, SHADOW_BLUR_IDLE, SHADOW_OFF_FOCUS, SHADOW_OFF_IDLE,
};
use crate::osk::{render_osk, Osk};
use crate::phone::{
    blit_surface, render_phone_home, render_phone_nav, render_phone_status, PhoneRenderState, PhoneShell,
};
use crate::shell::{
    blit_overlay, render_launcher, render_menu, render_panel, render_switcher, Launcher, Menu, MenuState, Panel, PanelState,
    Switcher, L_ANIM_MS,
};
use crate::window::{content_of, Window};

/// How far overlay shadows reach beyond their rectangle (logical units).
pub(crate) const OVERLAY_REACH: i32 = 48;

struct Ctx<'a> {
    look: &'a Look,
    shadows: &'a mut ShadowCache,
    corner: &'a [u8],
    corner_r: i32,
    now: u64,
    focus: Option<u32>,
}

struct Scene<'a> {
    wins: &'a [Window],
    wallpaper: &'a Surface<'static>,
    panel: &'a Panel,
    panel_hidden: bool,
    phone_mode: bool,
    phone: &'a PhoneShell,
    show_phone_home: bool,
    osk: &'a Osk,
    launcher: &'a Launcher,
    menu: &'a Menu,
    switcher: &'a Switcher,
    snap: Option<Rect>,
    cursor: Option<(&'a CursorImage, Point)>,
}

/// Paints a window's frame and content (no shadow) with its frame's top-left at `at`.
fn draw_body(c: &mut Canvas<'_>, w: &Window, at: Point, look: &Look, corner: &[u8], corner_r: i32, clip: Rect) {
    let d = w.decor(look);
    let f = Rect::new(at.x, at.y, w.frame.w, w.frame.h);
    c.set_clip(clip);
    if d.title > 0 {
        let t = &w.title_cache;
        c.blit(&t.view(), t.bounds(), at, BlitMode::Over);
    }
    let content = content_of(f, d);
    let rc = if d.radius > 0 { corner_r.min(content.w / 2).min(content.h / 2).max(0) } else { 0 };
    let px = &w.pixels;
    let shown = Rect::new(content.x, content.y, px.width(), px.height()).intersect(&content);
    let parts = [
        Rect::new(content.x, content.y, content.w, content.h - rc),
        Rect::new(content.x + rc, content.bottom() - rc, content.w - 2 * rc, rc),
    ];
    let bg = look.content_bg;
    for part in parts {
        let pc = part.intersect(&clip);
        if pc.is_empty() {
            continue;
        }
        c.set_clip(pc);
        if !shown.is_empty() {
            c.blit(&px.view(), px.bounds(), content.origin(), BlitMode::Copy);
        }
        let mut out = [Rect::EMPTY; 4];
        let n = subtract(pc, shown, &mut out);
        for r in &out[..n] {
            c.fill_rect(*r, bg);
        }
    }
    c.set_clip(clip);
    if rc > 0 {
        let y0 = content.bottom() - rc;
        for (right, x0) in [(false, content.x), (true, content.right() - rc)] {
            let sq = Rect::new(x0, y0, rc, rc).intersect(&clip);
            for y in sq.y..sq.bottom() {
                for x in sq.x..sq.right() {
                    let (lx, ly) = (x - x0, y - y0);
                    let lx = if right { rc - 1 - lx } else { lx };
                    let cov = corner.get((ly * corner_r + lx) as usize).copied().unwrap_or(0) as u32;
                    if cov == 0 {
                        continue;
                    }
                    let src = if shown.contains(Point::new(x, y)) {
                        px.pixel(x - content.x, y - content.y).unwrap_or(bg.0)
                    } else {
                        bg.0
                    };
                    if let Some(dst) = c.pixel(x, y) {
                        c.set_pixel(x, y, Color(blend_over(dst, mul_alpha(src, cov))));
                    }
                }
            }
        }
    }
    if d.border > 0 {
        c.set_clip(clip.intersect(&Rect::new(f.x, f.y + d.title, f.w, f.h - d.title)));
        c.stroke_rounded_rect(f, d.radius as f32, d.border as f32, look.border);
        c.set_clip(clip);
    }
}

fn draw_window(c: &mut Canvas<'_>, ctx: &mut Ctx<'_>, w: &Window, clip: Rect) {
    if let Some((dst, op)) = Engine::anim_geom(w, ctx.now) {
        if op == 0 {
            return;
        }
        let d = w.decor(ctx.look);
        let blur = ctx.look.px(SHADOW_BLUR_IDLE);
        let mask = ctx.shadows.get(d.radius as f32, blur);
        if dst.w >= mask.min_size() && dst.h >= mask.min_size() && w.mode != crate::Mode::Fullscreen {
            c.draw_shadow(mask, dst.translate(0, ctx.look.px(SHADOW_OFF_IDLE)), ctx.look.shadow_idle.fade(op));
        }
        let src = if dst.size() == w.frame.size() { w.snap.as_ref() } else { w.scaled.as_ref() };
        if let Some(s) = src {
            let mode = if op == 255 { BlitMode::Over } else { BlitMode::Opacity(op) };
            c.blit(&s.view(), s.bounds(), dst.origin(), mode);
        }
        return;
    }
    let d = w.decor(ctx.look);
    if w.mode != crate::Mode::Fullscreen {
        let focused = ctx.focus == Some(w.id);
        let (blur, off, col) = if focused {
            (SHADOW_BLUR_FOCUS, SHADOW_OFF_FOCUS, ctx.look.shadow_focus)
        } else {
            (SHADOW_BLUR_IDLE, SHADOW_OFF_IDLE, ctx.look.shadow_idle)
        };
        let (blur, off) = (ctx.look.px(blur), ctx.look.px(off));
        let mask = ctx.shadows.get(d.radius as f32, blur);
        let f = w.frame;
        c.draw_shadow_occluded(mask, f.translate(0, off), col, f.inset(d.radius, d.radius));
    }
    draw_body(c, w, w.frame.origin(), ctx.look, ctx.corner, ctx.corner_r, clip);
}

/// Paints `r` starting from window index `start` (`None`: from the wallpaper up).
fn paint(c: &mut Canvas<'_>, ctx: &mut Ctx<'_>, s: &Scene<'_>, r: Rect, start: Option<usize>) {
    c.set_clip(r);
    if start.is_none() {
        c.blit(&s.wallpaper.view(), r, r.origin(), BlitMode::Copy);
        if s.phone_mode && s.show_phone_home && s.phone.home_rect.intersects(&r) {
            blit_surface(c, &s.phone.home_cache, s.phone.home_rect.origin());
        }
    }
    for w in &s.wins[start.unwrap_or(0)..] {
        if !w.drawn() {
            continue;
        }
        let vis = if w.anim.is_some() { w.anim_rect.union(&w.visual_bounds()) } else { w.visual_bounds() };
        if vis.intersects(&r) {
            draw_window(c, ctx, w, r);
            c.set_clip(r);
        }
    }
    let look = ctx.look;
    let (px, pxf) = (|v: i32| look.px(v), |v: f32| look.pxf(v));
    let reach = px(OVERLAY_REACH);
    let accent = look.ui.colors.accent;
    if let Some(sr) = s.snap
        && sr.intersects(&r) {
            c.fill_rounded_rect(sr, pxf(14.0), accent.fade(40));
            c.stroke_rounded_rect(sr, pxf(14.0), px(2) as f32, accent.fade(160));
        }
    if s.phone_mode {
        if s.phone.status_rect.intersects(&r) {
            blit_surface(c, &s.phone.status_cache, s.phone.status_rect.origin());
        }
        if s.osk.open && s.osk.rect.intersects(&r) {
            blit_surface(c, &s.osk.cache, s.osk.rect.origin());
        }
        if s.phone.nav_rect.outset(reach).intersects(&r) {
            let nr = s.phone.nav_rect;
            c.draw_shadow(
                ctx.shadows.get_for(pxf(18.0), px(14), nr.size()),
                nr.translate(0, px(3)),
                look.panel_shadow,
            );
            blit_surface(c, &s.phone.nav_cache, nr.origin());
        }
    } else if !s.panel_hidden && s.panel.rect.outset(reach).intersects(&r) {
        let pr = s.panel.rect;
        let pr_rad = px(PANEL_RADIUS) as f32;
        c.draw_shadow(ctx.shadows.get_for(pr_rad, px(16), pr.size()), pr.translate(0, px(4)), look.panel_shadow);
        c.fill_rounded_rect(pr, pr_rad, look.panel_bg);
        c.stroke_rounded_rect(pr, pr_rad, look.line as f32, look.panel_border);
        blit_overlay(c, &s.panel.cache, pr.origin(), 255);
    }
    if s.launcher.open && s.launcher.rect.outset(reach).intersects(&r) {
        let (op, dy) = match s.launcher.anim {
            Some((start, opening)) => {
                let p = ease_out(progress(start, L_ANIM_MS, ctx.now));
                let t = if opening { p } else { 1.0 - p };
                ((t * 255.0) as u8, ((1.0 - t) * pxf(10.0)) as i32)
            }
            None => (255, 0),
        };
        let at = s.launcher.rect.origin().offset(0, dy);
        let rr = Rect::new(at.x, at.y, s.launcher.rect.w, s.launcher.rect.h);
        c.draw_shadow(ctx.shadows.get(pxf(18.0), px(28)), rr.translate(0, px(8)), look.popup_shadow.fade(op));
        blit_overlay(c, &s.launcher.cache, at, op);
    }
    if s.menu.open && s.menu.rect.outset(reach).intersects(&r) {
        c.draw_shadow(ctx.shadows.get(pxf(14.0), px(24)), s.menu.rect.translate(0, px(6)), look.popup_shadow);
        blit_overlay(c, &s.menu.cache, s.menu.rect.origin(), 255);
    }
    if s.switcher.open && s.switcher.rect.outset(reach).intersects(&r) {
        c.draw_shadow(ctx.shadows.get(pxf(20.0), px(30)), s.switcher.rect.translate(0, px(10)), look.popup_shadow);
        blit_overlay(c, &s.switcher.cache, s.switcher.rect.origin(), 255);
    }
    if let Some((img, p)) = s.cursor {
        let at = Point::new(p.x - img.hotspot.x, p.y - img.hotspot.y);
        c.blit(&img.view(), Rect::new(0, 0, img.width, img.height), at, BlitMode::Over);
    }
}

/// Paints `r`, starting as high in the stack as occlusion allows. Partially covering opaque
/// windows split the rectangle (a few levels deep) so the hidden part skips everything below.
fn compose_rect(c: &mut Canvas<'_>, ctx: &mut Ctx<'_>, s: &Scene<'_>, r: Rect, depth: u32) {
    for (i, w) in s.wins.iter().enumerate().rev() {
        if !w.drawn() || w.anim.is_some() || !w.frame.intersects(&r) {
            continue;
        }
        let opaque = w.opaque(ctx.look);
        if opaque.iter().any(|o| o.contains_rect(&r)) {
            paint(c, ctx, s, r, Some(i));
            return;
        }
        if depth < 3 {
            // Split on the larger opaque part that overlaps.
            let o = opaque.iter().copied().max_by_key(|o| o.intersect(&r).area()).unwrap_or(Rect::EMPTY);
            let inter = o.intersect(&r);
            if !inter.is_empty() {
                paint(c, ctx, s, inter, Some(i));
                let mut rest = [Rect::EMPTY; 4];
                let n = subtract(r, o, &mut rest);
                for piece in &rest[..n] {
                    compose_rect(c, ctx, s, *piece, depth + 1);
                }
                return;
            }
        }
    }
    paint(c, ctx, s, r, None);
}

impl Engine {
    /// Re-renders every dirty cached element (title bars, snapshots, shell surfaces).
    pub(crate) fn prepare(&mut self) {
        let look = self.look;
        let now = self.now;
        for i in 0..self.wins.len() {
            if !self.wins[i].drawn() && !self.wins[i].title_dirty {
                continue;
            }
            let focused = self.focus == Some(self.wins[i].id);
            self.wins[i].refresh_title(&look, focused, &mut self.glyphs, &mut self.icons);
            let w = &mut self.wins[i];
            let Some((dst, _)) = Engine::anim_geom(w, now) else { continue };
            if w.snap_dirty || w.snap.as_ref().is_none_or(|s| s.size() != w.frame.size()) {
                let mut snap = w.snap.take().filter(|s| s.size() == w.frame.size()).unwrap_or_else(|| Surface::new(w.frame.w, w.frame.h));
                {
                    let mut c = snap.canvas();
                    c.clear(Color::TRANSPARENT);
                    let b = c.bounds();
                    draw_body(&mut c, w, Point::ZERO, &look, &self.corner, self.corner_r, b);
                }
                w.snap = Some(snap);
                w.snap_dirty = false;
            }
            if dst.size() != w.frame.size() && dst.w > 0 && dst.h > 0 {
                let mut sc = w.scaled.take().filter(|s| s.size() == dst.size()).unwrap_or_else(|| Surface::new(dst.w, dst.h));
                if let Some(snap) = &w.snap {
                    let mut c = sc.canvas();
                    c.clear(Color::TRANSPARENT);
                    c.blit_scaled(&snap.view(), snap.bounds(), Rect::new(0, 0, dst.w, dst.h), Filter::Bilinear);
                }
                w.scaled = Some(sc);
            }
        }
        if self.phone_mode {
            let active_title = self
                .focus
                .and_then(|id| self.idx(id))
                .filter(|&i| !self.wins[i].minimized && !self.wins[i].dying)
                .map(|i| self.wins[i].title.as_str());
            let has_open_window = self.has_visible_window();
            let window_count = self.wins.iter().filter(|w| w.mapped && !w.dying).count();
            let st = PhoneRenderState {
                apps: &self.apps,
                active_title,
                has_open_window,
                window_count,
                osk_open: self.osk.open,
                menu_open: self.menu.open,
                clock: self.clock_face,
                status: self.status,
            };
            if self.phone.status_dirty {
                render_phone_status(&mut self.phone, &st, &look, &mut self.glyphs, &mut self.icons);
            }
            if self.phone.nav_dirty {
                render_phone_nav(&mut self.phone, &st, &look, &mut self.glyphs, &mut self.icons);
            }
            if !has_open_window && self.phone.home_dirty {
                render_phone_home(&mut self.phone, &st, &look, &mut self.glyphs, &mut self.icons);
            }
            if self.osk.open && self.osk.dirty {
                render_osk(&mut self.osk, &look, &mut self.glyphs);
            }
        } else if self.panel.dirty || !self.panel.part.is_empty() {
            let st = PanelState {
                wins: &self.wins,
                focus: self.focus,
                launcher_open: self.launcher_active(),
                menu_open: self.menu.open,
                status: self.status,
                clock: self.clock_face,
                layout: self.kbd.layout(),
            };
            render_panel(&mut self.panel, &st, &look, &mut self.glyphs, &mut self.icons);
        }
        if self.launcher.open && self.launcher.dirty {
            render_launcher(&mut self.launcher, &self.apps, &look, &mut self.glyphs, &mut self.icons);
        }
        if self.menu.open && self.menu.dirty {
            let st = MenuState { dark: look.dark, layout: self.kbd.layout(), reduce_motion: self.reduce_motion };
            render_menu(&mut self.menu, &st, &look, &mut self.glyphs, &mut self.icons);
        }
        if self.switcher.open && (self.switcher.dirty || self.switcher.thumbs_dirty || !self.switcher.part.is_empty()) {
            render_switcher(&mut self.switcher, &self.wins, &look, &mut self.glyphs, &mut self.icons);
        }
    }

    pub(crate) fn compose(&mut self, target: &mut Canvas<'_>, damage: &Region) {
        if damage.is_empty() {
            return;
        }
        let panel_hidden = self.panel_hidden();
        let show_phone_home = self.phone_mode && !self.has_visible_window();
        let cursor = if self.sw_cursor && !self.phone_mode {
            self.cursor.map(|k| (self.cursors.get(k), self.pointer))
        } else {
            None
        };
        let scene = Scene {
            wins: &self.wins,
            wallpaper: &self.wallpaper,
            panel: &self.panel,
            panel_hidden,
            phone_mode: self.phone_mode,
            phone: &self.phone,
            show_phone_home,
            osk: &self.osk,
            launcher: &self.launcher,
            menu: &self.menu,
            switcher: &self.switcher,
            snap: self.snap.map(|(_, r)| r),
            cursor,
        };
        let mut ctx = Ctx {
            look: &self.look,
            shadows: &mut self.shadows,
            corner: &self.corner,
            corner_r: self.corner_r,
            now: self.now,
            focus: self.focus,
        };
        for r in damage.iter() {
            compose_rect(target, &mut ctx, &scene, *r, 0);
        }
        target.reset_clip();
    }

    /// Renders a frame into the physical framebuffer `target`, applying [`Engine::rotation`].
    /// At `0°` this delegates directly to [`Engine::render`] with zero extra allocation or
    /// per-pixel branch. Returns the physical damaged [`Region`] to present.
    pub fn render_surface(&mut self, now: u64, target: &mut Surface<'_>) -> Region {
        if self.rotation == Rotation::R0 {
            return self.render(now, &mut target.canvas());
        }
        let logical_damage = self.begin_render(now);
        if logical_damage.is_empty() {
            self.end_render(0);
            return Region::new();
        }
        let need = self.screen;
        let mut stage = self.stage.take().filter(|s| s.size() == need).unwrap_or_else(|| Surface::new(need.w, need.h));
        {
            let mut canvas = stage.canvas();
            self.compose(&mut canvas, &logical_damage);
        }
        let phys_damage = blit_rotated(&stage, target, self.phys_screen, self.rotation, &logical_damage);
        self.stage = Some(stage);
        self.end_render(phys_damage.area());
        phys_damage
    }

    /// Repaints the whole screen into the physical framebuffer `target`, applying
    /// [`Engine::rotation`], without side effects on frame pacing or clients.
    pub fn render_full_surface(&mut self, target: &mut Surface<'_>) {
        if self.rotation == Rotation::R0 {
            self.render_full(&mut target.canvas());
            return;
        }
        let all = self.prepare_full();
        let need = self.screen;
        let mut stage = self.stage.take().filter(|s| s.size() == need).unwrap_or_else(|| Surface::new(need.w, need.h));
        {
            let mut canvas = stage.canvas();
            self.compose(&mut canvas, &all);
        }
        let _ = blit_rotated(&stage, target, self.phys_screen, self.rotation, &all);
        self.stage = Some(stage);
    }
}

/// Copies only the damaged logical rectangles from `src` into `target` under `rot`, using
/// linear row reversal for 180° and L1-resident `32 × 32` stack tiles for 90°/270°.
fn blit_rotated(src: &Surface<'_>, target: &mut Surface<'_>, phys: Size, rot: Rotation, logical_damage: &Region) -> Region {
    const TILE: usize = 32;
    const TILE_I32: i32 = TILE as i32;

    let mut phys_damage = Region::new();
    let target_bounds = target.bounds();
    let src_stride = src.stride();
    let dst_stride = target.stride();
    let src_px = src.pixels();
    let dst_px = target.pixels_mut();
    let mut tile = [0u32; TILE * TILE];

    for &lr in logical_damage.iter() {
        let pr = rot.rect(phys, lr).intersect(&target_bounds);
        if pr.is_empty() {
            continue;
        }
        match rot {
            Rotation::R0 => {}
            Rotation::R180 => {
                let lx0 = (phys.w - pr.x - pr.w) as usize;
                let w = pr.w as usize;
                let px0 = pr.x as usize;
                for py in pr.y..pr.bottom() {
                    let ly = (phys.h - 1 - py) as usize;
                    let src_row = &src_px[ly * src_stride + lx0..][..w];
                    let dst_row = &mut dst_px[py as usize * dst_stride + px0..][..w];
                    for (d, &s) in dst_row.iter_mut().zip(src_row.iter().rev()) {
                        *d = s;
                    }
                }
            }
            Rotation::R90 => {
                for by in (pr.y..pr.bottom()).step_by(TILE) {
                    let bh = TILE_I32.min(pr.bottom() - by);
                    let lx0 = by as usize;
                    for bx in (pr.x..pr.right()).step_by(TILE) {
                        let bw = TILE_I32.min(pr.right() - bx);
                        for tx in 0..bw {
                            let ly = (phys.w - 1 - (bx + tx)) as usize;
                            let src_row = &src_px[ly * src_stride + lx0..][..bh as usize];
                            for (ty, &v) in src_row.iter().enumerate() {
                                tile[ty * TILE + tx as usize] = v;
                            }
                        }
                        for ty in 0..bh {
                            let py = (by + ty) as usize;
                            let dst_row = &mut dst_px[py * dst_stride + bx as usize..][..bw as usize];
                            dst_row.copy_from_slice(&tile[ty as usize * TILE..][..bw as usize]);
                        }
                    }
                }
            }
            Rotation::R270 => {
                for by in (pr.y..pr.bottom()).step_by(TILE) {
                    let bh = TILE_I32.min(pr.bottom() - by);
                    let lx0 = (phys.h - (by + bh)) as usize;
                    for bx in (pr.x..pr.right()).step_by(TILE) {
                        let bw = TILE_I32.min(pr.right() - bx);
                        for tx in 0..bw {
                            let ly = (bx + tx) as usize;
                            let src_row = &src_px[ly * src_stride + lx0..][..bh as usize];
                            for (ty, &v) in (0..bh as usize).rev().zip(src_row.iter()) {
                                tile[ty * TILE + tx as usize] = v;
                            }
                        }
                        for ty in 0..bh {
                            let py = (by + ty) as usize;
                            let dst_row = &mut dst_px[py * dst_stride + bx as usize..][..bw as usize];
                            dst_row.copy_from_slice(&tile[ty as usize * TILE..][..bw as usize]);
                        }
                    }
                }
            }
        }
        phys_damage.add(pr);
    }
    phys_damage
}
