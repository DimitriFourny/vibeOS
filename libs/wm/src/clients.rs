//! The client side of the engine: handshake, window requests, buffers and commits, with
//! validation against hostile input and per-client limits.

use alloc::string::String;

use vibe_gfx::{blend_over, Rect, Size, Surface};
use vibe_proto::{ErrorCode, Event, Request, WindowFlags, WindowKind, MAX_CLIPBOARD, NO_ICON};
use vibe_ui::Icon;

use crate::engine::{Engine, Grab};
use crate::window::{Buffer, Mode, Window};
use crate::{ClientId, ClientMemory, HostAction};

impl Engine {
    pub(crate) fn protocol_error(&mut self, client: ClientId, code: ErrorCode, window: u32) {
        let Some(c) = self.clients.iter_mut().find(|c| c.id == client) else { return };
        c.errors += 1;
        let errors = c.errors;
        self.send(client, Event::Error { code, window });
        if errors > crate::MAX_ERRORS && !self.actions.iter().any(|a| matches!(a, HostAction::Disconnect { client: x } if *x == client)) {
            self.actions.push_back(HostAction::Disconnect { client });
        }
    }

    fn release_buffer(&mut self, client: ClientId, buffer: u32) {
        self.actions.push_back(HostAction::ReleaseBuffer { client, buffer });
    }

    /// Pixels of shadow copies owned by `client`.
    fn client_pixels(&self, client: ClientId) -> usize {
        self.wins.iter().filter(|w| w.client == client && !w.dying).map(|w| w.pixels.pixels().len()).sum()
    }

    /// The client is gone (channel closed or killed): its windows close with their animation
    /// (from the compositor's copies), its queued messages are dropped.
    pub fn client_disconnected(&mut self, now: u64, client: ClientId) {
        self.now = self.now.max(now);
        let Some(pos) = self.clients.iter().position(|c| c.id == client) else { return };
        let mut i = self.wins.len();
        while i > 0 {
            i -= 1;
            if i < self.wins.len() && self.wins[i].client == client && !self.wins[i].dying {
                self.destroy_window(i, true);
            }
        }
        self.clients.remove(pos);
        self.events.retain(|(c, _)| *c != client);
    }

    /// Handles one decoded request.
    ///
    /// Buffers: when the glue decodes an [`Request::AttachBuffer`] it maps the `Vmo` handle,
    /// then passes the request here; the engine reads pixels only during
    /// [`Request::Commit`], through `mem` ([`ClientMemory::read`]), and emits
    /// [`HostAction::ReleaseBuffer`] once it no longer needs a buffer (replaced, window
    /// destroyed, or rejected).
    pub fn client_request(&mut self, now: u64, client: ClientId, req: Request, mem: &dyn ClientMemory) {
        self.now = self.now.max(now);
        let Some(ci) = self.clients.iter().position(|c| c.id == client) else {
            if let Request::AttachBuffer { buffer, .. } = req {
                self.release_buffer(client, buffer);
            }
            return;
        };
        if !self.clients[ci].greeted {
            match req {
                Request::Hello { version, app_name, icon } => {
                    if version != vibe_proto::VERSION {
                        self.send(client, Event::Error { code: ErrorCode::Version, window: 0 });
                        self.actions.push_back(HostAction::Disconnect { client });
                        return;
                    }
                    let c = &mut self.clients[ci];
                    c.greeted = true;
                    c.name = app_name;
                    c.icon = if icon == NO_ICON { Icon::Grid } else { Icon::ALL.get(icon as usize).copied().unwrap_or(Icon::Grid) };
                    let (w, h, dark) = (self.screen.w as u32, self.screen.h as u32, self.look.dark);
                    self.send(client, Event::Welcome { version: vibe_proto::VERSION, screen_width: w, screen_height: h, dark });
                }
                other => {
                    if let Request::AttachBuffer { buffer, .. } = other {
                        self.release_buffer(client, buffer);
                    }
                    self.protocol_error(client, ErrorCode::Handshake, 0);
                }
            }
            return;
        }
        match req {
            Request::Hello { .. } => self.protocol_error(client, ErrorCode::Handshake, 0),
            Request::CreateWindow { window, kind, parent, flags, title, width, height, min_width, min_height, max_width, max_height } => {
                self.create_window(client, ci, window, kind, parent, flags, title, [width, height, min_width, min_height, max_width, max_height]);
            }
            Request::DestroyWindow { window } => match self.idx_of(client, window) {
                Some(i) => self.destroy_window(i, true),
                None => self.protocol_error(client, ErrorCode::BadWindow, window),
            },
            Request::AttachBuffer { window, buffer, width, height, stride } => self.attach(client, window, buffer, width, height, stride),
            Request::Commit { window, damage } => self.commit(client, window, damage.rects(), mem),
            Request::SetTitle { window, title } => {
                let Some(i) = self.idx_of(client, window) else {
                    return self.protocol_error(client, ErrorCode::BadWindow, window);
                };
                if self.wins[i].title != title {
                    self.wins[i].title = title;
                    self.wins[i].title_dirty = true;
                    self.wins[i].snap_dirty = true;
                    let f = self.wins[i].frame;
                    if self.wins[i].drawn() {
                        self.damage.add(Rect::new(f.x, f.y, f.w, self.look.title_h));
                    }
                    if self.wins[i].in_taskbar() {
                        self.relayout_panel();
                    }
                    let id = self.wins[i].id;
                    self.dirty_switcher_win(id);
                }
            }
            Request::SetSizeLimits { window, min_width, min_height, max_width, max_height } => {
                let Some(i) = self.idx_of(client, window) else {
                    return self.protocol_error(client, ErrorCode::BadWindow, window);
                };
                let (min, max) = limits(min_width, min_height, max_width, max_height);
                self.wins[i].min = min;
                self.wins[i].max = max;
                if self.wins[i].mode == Mode::Normal {
                    let d = self.wins[i].decor(&self.look);
                    let cs = self.wins[i].clamp_content(self.wins[i].content_size(&self.look));
                    let fs = crate::window::frame_for(cs, d);
                    let f = self.wins[i].frame;
                    if fs != f.size() {
                        self.damage_win(i);
                        self.wins[i].frame = Rect::new(f.x, f.y, fs.w, fs.h);
                        self.wins[i].title_dirty = true;
                        self.damage_win(i);
                    }
                }
                self.configure(i, false);
            }
            Request::SetSize { window, width, height } => {
                let Some(i) = self.idx_of(client, window) else {
                    return self.protocol_error(client, ErrorCode::BadWindow, window);
                };
                if self.wins[i].mode == Mode::Normal {
                    let d = self.wins[i].decor(&self.look);
                    let cs = self.wins[i].clamp_content(Size::new(dim(width), dim(height)));
                    let fs = crate::window::frame_for(cs, d);
                    let f = self.wins[i].frame;
                    // Grows from the centre, kept inside the work area.
                    let nf = self.fit(Rect::new(f.x + (f.w - fs.w) / 2, f.y + (f.h - fs.h) / 2, fs.w, fs.h));
                    if nf != f {
                        self.damage_win(i);
                        self.wins[i].frame = nf;
                        self.wins[i].title_dirty = true;
                        self.damage_win(i);
                    }
                }
                self.configure(i, true);
            }
            Request::SetCursor { window, shape } => {
                let Some(i) = self.idx_of(client, window) else {
                    return self.protocol_error(client, ErrorCode::BadWindow, window);
                };
                self.wins[i].cursor = shape;
                if self.pointer_win == Some(self.wins[i].id) {
                    self.refresh_pointer();
                }
            }
            Request::Minimize { window } => match self.idx_of(client, window) {
                Some(i) => {
                    let id = self.wins[i].id;
                    self.minimize(id);
                }
                None => self.protocol_error(client, ErrorCode::BadWindow, window),
            },
            Request::SetMaximized { window, on } => match self.idx_of(client, window) {
                Some(i) => {
                    let id = self.wins[i].id;
                    self.set_mode(id, if on { Mode::Maximized } else { Mode::Normal });
                }
                None => self.protocol_error(client, ErrorCode::BadWindow, window),
            },
            Request::SetFullscreen { window, on } => match self.idx_of(client, window) {
                Some(i) => {
                    let id = self.wins[i].id;
                    self.set_mode(id, if on { Mode::Fullscreen } else { Mode::Normal });
                }
                None => self.protocol_error(client, ErrorCode::BadWindow, window),
            },
            Request::StartMove { window } => {
                // Only honoured while a button pressed in that window's content is held.
                let Some(i) = self.idx_of(client, window) else { return };
                let id = self.wins[i].id;
                if self.grab == (Grab::Client { win: id }) && self.buttons & 1 != 0 && self.wins[i].mode != Mode::Fullscreen {
                    let f = self.wins[i].frame;
                    let p = self.pointer;
                    self.pointer_leave();
                    self.grab = Grab::Move { win: id, off: vibe_gfx::Point::new(p.x - f.x, p.y - f.y), start: p, moved: true };
                }
            }
            Request::StartResize { window, edges } => {
                let Some(i) = self.idx_of(client, window) else { return };
                let id = self.wins[i].id;
                if self.grab == (Grab::Client { win: id }) && self.buttons & 1 != 0 && self.wins[i].mode == Mode::Normal && self.wins[i].resizable && edges.0 != 0 {
                    let frame = self.wins[i].frame;
                    self.pointer_leave();
                    self.wins[i].resizing = true;
                    self.grab = Grab::Resize { win: id, edges: edges.0, start: self.pointer, frame };
                }
            }
            Request::SetClipboard { text } => {
                let mut t = text;
                if t.len() > MAX_CLIPBOARD {
                    let cut = (0..=MAX_CLIPBOARD).rev().find(|&k| t.is_char_boundary(k)).unwrap_or(0);
                    t.truncate(cut);
                }
                self.clipboard = t;
            }
            Request::GetClipboard => {
                let text = self.clipboard.clone();
                self.send(client, Event::Clipboard { text });
            }
            Request::GetSettings => {
                let c = &mut self.clients[ci];
                c.settings_sub = c.settings_sub.max(1);
                let settings = self.settings();
                self.send_settings(client, settings);
            }
            Request::GetFullSettings => {
                self.clients[ci].settings_sub = 2;
                let settings = self.settings();
                self.send_settings(client, settings);
            }
            Request::SetSetting { setting } => {
                // Any greeted client may change the desktop settings (there is no per-app
                // permission model yet); values are validated here.
                if !self.change_setting(setting) {
                    self.protocol_error(client, ErrorCode::BadValue, 0);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn create_window(&mut self, client: ClientId, ci: usize, window: u32, kind: WindowKind, parent: u32, flags: WindowFlags, title: String, s: [u32; 6]) {
        if window == 0 || self.idx_of(client, window).is_some() {
            return self.protocol_error(client, ErrorCode::BadWindow, window);
        }
        if self.clients[ci].windows as usize >= crate::MAX_WINDOWS_PER_CLIENT || self.wins.len() >= crate::MAX_WINDOWS {
            return self.protocol_error(client, ErrorCode::Limit, window);
        }
        let (min, max) = limits(s[2], s[3], s[4], s[5]);
        let parent = if parent != 0 { self.idx_of(client, parent).map(|i| self.wins[i].id) } else { None };
        let icon = self.clients[ci].icon;
        self.clients[ci].windows += 1;
        let id = self.next_win;
        self.next_win = self.next_win.wrapping_add(1).max(1);
        let seq = self.next_seq;
        self.next_seq += 1;
        let mut w = Window {
            id,
            client,
            cid: window,
            kind,
            parent,
            resizable: flags.has(WindowFlags::RESIZABLE),
            skip_taskbar: flags.has(WindowFlags::SKIP_TASKBAR),
            title,
            icon,
            frame: Rect::EMPTY,
            restore: Rect::EMPTY,
            mode: Mode::Normal,
            minimized: false,
            mapped: false,
            min,
            max,
            buffer: None,
            full_copy: true,
            pixels: Surface::new(0, 0),
            cursor: vibe_proto::CursorShape::Default,
            sent_size: Size::new(0, 0),
            sent_states: 0,
            configure_wait: false,
            configure_at: 0,
            configure_pending: false,
            resizing: false,
            frame_cb: false,
            anim: None,
            geo: None,
            anim_rect: Rect::EMPTY,
            hover: None,
            pressed: None,
            title_cache: Surface::new(0, 0),
            reach: self.look.reach,
            title_dirty: true,
            snap: None,
            scaled: None,
            snap_dirty: true,
            dying: false,
            seq,
        };
        let want = w.clamp_content(Size::new(dim(s[0]), dim(s[1])));
        let frame = self.place(want, kind, parent, flags.has(WindowFlags::CENTERED));
        w.restore = frame;
        if self.phone_mode && kind == WindowKind::Normal {
            w.mode = Mode::Maximized;
            w.frame = self.work_area();
        } else {
            w.frame = frame;
        }
        // Insert below utilities (it is raised properly when mapped).
        let pos = self.wins.iter().position(|x| x.kind == WindowKind::Utility).unwrap_or(self.wins.len());
        self.wins.insert(pos, w);
        self.configure(pos, true);
    }

    fn attach(&mut self, client: ClientId, window: u32, buffer: u32, width: u32, height: u32, stride: u32) {
        let Some(i) = self.idx_of(client, window) else {
            self.release_buffer(client, buffer);
            return self.protocol_error(client, ErrorCode::BadWindow, window);
        };
        let max = crate::MAX_WINDOW_DIM as u32;
        let ok_dims = (1..=max).contains(&width) && (1..=max).contains(&height) && stride >= width && stride <= vibe_gfx::MAX_DIM as u32;
        let budget_ok = ok_dims && {
            let others = self.client_pixels(client) - self.wins[i].pixels.pixels().len();
            others + (width as usize * height as usize) <= crate::MAX_CLIENT_PIXELS
        };
        if !ok_dims || !budget_ok {
            self.release_buffer(client, buffer);
            let code = if ok_dims { ErrorCode::Limit } else { ErrorCode::BadValue };
            return self.protocol_error(client, code, window);
        }
        let nb = Buffer { handle: buffer, w: width as i32, h: height as i32, stride: stride as usize };
        if let Some(old) = self.wins[i].buffer.replace(nb)
            && old.handle != buffer {
                self.release_buffer(client, old.handle);
            }
        self.wins[i].full_copy = true;
    }

    fn commit(&mut self, client: ClientId, window: u32, rects: &[vibe_proto::Rect], mem: &dyn ClientMemory) {
        let Some(i) = self.idx_of(client, window) else {
            return self.protocol_error(client, ErrorCode::BadWindow, window);
        };
        let Some(b) = self.wins[i].buffer else {
            return self.protocol_error(client, ErrorCode::NoBuffer, window);
        };
        self.stats.commits += 1;
        let bounds = Rect::new(0, 0, b.w, b.h);
        let resized = self.wins[i].pixels.size() != bounds.size();
        let full = self.wins[i].full_copy || resized;
        if resized {
            self.wins[i].pixels = Surface::new(b.w, b.h);
        }
        let bg = self.look.content_bg.0;
        let copy = |r: Rect, w: &mut Window| -> bool {
            let r = r.intersect(&bounds);
            if r.is_empty() {
                return true;
            }
            let dst_stride = w.pixels.stride();
            let px = w.pixels.pixels_mut();
            for y in r.y..r.bottom() {
                let off = y as usize * b.stride + r.x as usize;
                let d0 = y as usize * dst_stride + r.x as usize;
                let row = &mut px[d0..d0 + r.w as usize];
                if !mem.read(client, b.handle, off, row) {
                    return false;
                }
                // The copy is made opaque so windows can be culled and blitted as copies.
                // Client pixels are untrusted: channels above alpha (not premultiplied) are
                // clamped first, so blending can never overflow.
                for p in row.iter_mut() {
                    let a = *p >> 24;
                    if a != 255 {
                        let ch = |s: u32| ((*p >> s) & 255).min(a) << s;
                        *p = blend_over(bg, a << 24 | ch(16) | ch(8) | ch(0));
                    }
                }
            }
            true
        };
        let mut ok = true;
        let mut screen_damage = vibe_gfx::Region::new();
        if full {
            ok = copy(bounds, &mut self.wins[i]);
            // A new size also uncovers (or covers) background: repaint the whole content.
            screen_damage.add(if resized { Rect::new(0, 0, vibe_gfx::MAX_DIM, vibe_gfx::MAX_DIM) } else { bounds });
            self.stats.copied += bounds.area();
        } else {
            for r in rects {
                let r = Rect::new(r.x, r.y, r.w, r.h);
                if !copy(r, &mut self.wins[i]) {
                    ok = false;
                    break;
                }
                let r = r.intersect(&bounds);
                self.stats.copied += r.area();
                screen_damage.add(r);
            }
        }
        if !ok {
            return self.protocol_error(client, ErrorCode::NoBuffer, window);
        }
        self.wins[i].full_copy = false;
        let wid = self.wins[i].id;
        let w = &mut self.wins[i];
        w.frame_cb = true;
        w.snap_dirty = true;
        w.configure_wait = false;
        let pending = w.configure_pending;
        if !w.mapped {
            self.map_window(i);
        } else if self.wins[i].drawn() {
            let c = self.wins[i].content_rect(&self.look);
            screen_damage.translate(c.x, c.y);
            screen_damage.clip_to(&c);
            self.damage.add_region(&screen_damage);
        }
        if pending
            && let Some(j) = self.idx_of(client, window) {
                self.configure(j, false);
            }
        // Live thumbnails while Alt-Tab is held.
        self.dirty_switcher_win(wid);
    }
}

fn dim(v: u32) -> i32 {
    v.clamp(1, crate::MAX_WINDOW_DIM as u32) as i32
}

/// Sanitized content size limits: `min` at least 1×1, `max` 0 (unlimited) or ≥ `min`.
fn limits(minw: u32, minh: u32, maxw: u32, maxh: u32) -> (Size, Size) {
    let min = Size::new(dim(minw.max(1)), dim(minh.max(1)));
    let mx = |m: u32, lo: i32| if m == 0 { 0 } else { dim(m).max(lo) };
    (min, Size::new(mx(maxw, min.w), mx(maxh, min.h)))
}
