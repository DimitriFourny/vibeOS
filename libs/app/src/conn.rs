//! The low-level layer: a [`Connection`] to the compositor and [`Window`]s with their shared
//! pixel buffers, for programs that draw everything themselves (no `vibe_ui`).
//!
//! ```ignore
//! let mut conn = Connection::connect("painter", Some(Icon::Image))?;
//! let mut win = conn.create_window(&WindowOptions::new("Painter", 480, 320))?;
//! let mut dirty = true;
//! loop {
//!     while let Some(ev) = conn.poll()? {
//!         if win.handle(&ev) { continue; }          // Configure / FrameDone bookkeeping
//!         match ev {
//!             Event::CloseRequested { .. } => return Ok(()),
//!             Event::PointerButton { pressed: true, .. } => dirty = true,
//!             _ => {}
//!         }
//!     }
//!     if win.apply_configure(&mut conn)?.is_some() { dirty = true; } // resized
//!     if dirty && win.can_draw() && win.visible() {
//!         let size = win.size();
//!         if let Some(mut c) = win.canvas() { c.clear(Color::hex(0x204060)); }
//!         win.commit(&mut conn, &Region::from_rect(Rect::new(0, 0, size.w, size.h)))?;
//!         dirty = false;
//!     }
//!     conn.wait(None, &mut [])?;                     // + your own WaitItems
//! }
//! ```

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Canvas, Region, Size};
use vibe_proto::{Damage, Event, Request, Settings, WindowFlags, WindowKind, WindowStates};
use vibe_rt::abi::{WaitItem, rights, signals};
use vibe_rt::channel::Channel;
use vibe_rt::handle::{AsHandle, wait_item, wait_many};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::vmo::{self, Mapping, Vmo};
use vibe_rt::{Error, Handle, Result, service};
use vibe_ui::{Icon, Scale};

/// How long [`Connection::connect`] retries while the compositor is not up yet.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Everything needed to create a window (and, for [`crate::run`], to introduce the app).
#[derive(Clone, Debug)]
pub struct WindowOptions {
    /// Window title.
    pub title: String,
    /// Initial content size (decorations are added by the compositor). Window sizes are
    /// logical units for [`crate::run`] (which scales them by the desktop's UI scale) and
    /// physical pixels for [`Connection::create_window`].
    pub width: u32,
    pub height: u32,
    /// Minimum content size.
    pub min_width: u32,
    pub min_height: u32,
    /// Maximum content size (0 = unlimited).
    pub max_width: u32,
    pub max_height: u32,
    /// The user may resize / maximize it.
    pub resizable: bool,
    /// Centre it instead of cascading.
    pub centered: bool,
    /// Normal, dialog or utility window.
    pub kind: WindowKind,
    /// Parent window id for dialogs (0 = none).
    pub parent: u32,
    /// App name shown in the taskbar (default: the title). Used by [`crate::run`].
    pub app_name: String,
    /// Taskbar / switcher icon. Used by [`crate::run`].
    pub icon: Option<Icon>,
}

impl WindowOptions {
    /// A resizable normal window of `width × height` content pixels (min 160×100).
    pub fn new(title: &str, width: u32, height: u32) -> WindowOptions {
        WindowOptions {
            title: String::from(title),
            width,
            height,
            min_width: 160.min(width),
            min_height: 100.min(height),
            max_width: 0,
            max_height: 0,
            resizable: true,
            centered: false,
            kind: WindowKind::Normal,
            parent: 0,
            app_name: String::from(title),
            icon: None,
        }
    }

    /// The app's name and icon (taskbar, switcher).
    pub fn app(mut self, name: &str, icon: Icon) -> Self {
        self.app_name = String::from(name);
        self.icon = Some(icon);
        self
    }

    pub fn min_size(mut self, w: u32, h: u32) -> Self {
        self.min_width = w;
        self.min_height = h;
        self
    }

    /// `0` = unlimited.
    pub fn max_size(mut self, w: u32, h: u32) -> Self {
        self.max_width = w;
        self.max_height = h;
        self
    }

    /// Not resizable by the user.
    pub fn fixed(mut self) -> Self {
        self.resizable = false;
        self
    }

    pub fn centered(mut self) -> Self {
        self.centered = true;
        self
    }

    /// A dialog over window `parent` of the same connection.
    pub fn dialog(mut self, parent: u32) -> Self {
        self.kind = WindowKind::Dialog;
        self.parent = parent;
        self
    }
}

/// A connection to the compositor (one per process is the norm).
pub struct Connection {
    ch: Channel,
    /// Screen size from the compositor's `Welcome`.
    pub screen: Size,
    /// Desktop theme (`Welcome`, then [`Event::ThemeChanged`]).
    pub dark: bool,
    /// The desktop's UI scale (100 % until [`Connection::fetch_settings`], then kept up to
    /// date by [`Event::FullSettings`]).
    pub scale: Scale,
    /// The desktop settings, once [`Connection::fetch_settings`] subscribed to them.
    pub settings: Option<Settings>,
    /// Events read while waiting for a specific answer, delivered first by [`Connection::poll`].
    pending: VecDeque<Event>,
    rbuf: Vec<u8>,
    rhandles: Vec<Handle>,
    items: Vec<WaitItem>,
    wbuf: Vec<u8>,
    whandles: Vec<u32>,
    next_window: u32,
}

impl Connection {
    /// Connects to the `"compositor"` service (retrying for [`CONNECT_TIMEOUT`] while it
    /// starts) and performs the handshake. `icon` is shown in the taskbar.
    pub fn connect(app_name: &str, icon: Option<Icon>) -> Result<Connection> {
        let end = Instant::after(CONNECT_TIMEOUT);
        let ch = loop {
            match service::connect("compositor") {
                Ok(ch) => break ch,
                Err(e) if Instant::now() >= end => return Err(e),
                Err(_) => vibe_rt::time::sleep(Duration::from_millis(20)),
            }
        };
        let mut c = Connection {
            ch,
            screen: Size::new(0, 0),
            dark: false,
            scale: Scale::ONE,
            settings: None,
            pending: VecDeque::new(),
            rbuf: Vec::with_capacity(256),
            rhandles: Vec::new(),
            items: Vec::with_capacity(8),
            wbuf: Vec::with_capacity(256),
            whandles: Vec::new(),
            next_window: 1,
        };
        let mut name = String::from(app_name);
        if name.len() > vibe_proto::MAX_NAME {
            let cut = (0..=vibe_proto::MAX_NAME)
                .rev()
                .find(|&k| name.is_char_boundary(k))
                .unwrap_or(0);
            name.truncate(cut);
        }
        let icon = icon
            .and_then(|i| Icon::ALL.iter().position(|&x| x == i))
            .map_or(vibe_proto::NO_ICON, |k| k as u16);
        c.send(&Request::Hello {
            version: vibe_proto::VERSION,
            app_name: name,
            icon,
        })?;
        let deadline = Instant::after(CONNECT_TIMEOUT);
        loop {
            match c.recv(Some(deadline))? {
                Event::Welcome {
                    screen_width,
                    screen_height,
                    dark,
                    ..
                } => {
                    c.screen = Size::new(screen_width as i32, screen_height as i32);
                    c.dark = dark;
                    return Ok(c);
                }
                Event::Error { .. } => return Err(Error::BAD_STATE),
                other => c.pending.push_back(other),
            }
        }
    }

    /// Subscribes to every desktop setting ([`Request::GetFullSettings`]) and waits for the
    /// first answer, which sets [`Connection::scale`] and [`Connection::settings`] (other
    /// events read meanwhile are kept for [`Connection::poll`]); every later change arrives as
    /// [`Event::FullSettings`]. A compositor that does not know the request (it answers an
    /// error) leaves the scale at 100 %.
    pub fn fetch_settings(&mut self) -> Result<Option<Settings>> {
        self.send(&Request::GetFullSettings)?;
        let deadline = Instant::after(CONNECT_TIMEOUT);
        let mut held = VecDeque::new();
        let r = loop {
            match self.recv(Some(deadline)) {
                Ok(Event::FullSettings { .. }) => break Ok(self.settings.clone()),
                Ok(Event::Error { window: 0, .. }) => break Ok(None),
                Ok(other) => held.push_back(other),
                Err(e) => break Err(e),
            }
        };
        while let Some(e) = held.pop_back() {
            self.pending.push_front(e);
        }
        r
    }

    /// The channel (to wait on it together with other handles; see [`Connection::wait`]).
    pub fn channel(&self) -> &Channel {
        &self.ch
    }

    /// Sends a request (waits if the compositor's queue is full; `PEER_CLOSED` if it is gone).
    /// Requests that carry a handle go through [`Window`].
    pub fn send(&mut self, r: &Request) -> Result<()> {
        r.encode(&mut self.wbuf, &mut self.whandles)
            .map_err(|_| Error::INVALID)?;
        if !self.whandles.is_empty() {
            return Err(Error::INVALID);
        }
        self.ch.write_blocking(&self.wbuf, &mut Vec::new())
    }

    fn send_with(&mut self, r: &Request, h: Handle) -> Result<()> {
        r.encode(&mut self.wbuf, &mut self.whandles)
            .map_err(|_| Error::INVALID)?;
        let mut hs = alloc::vec![h];
        self.ch.write_blocking(&self.wbuf, &mut hs)
    }

    /// The next event without blocking: `Ok(None)` when there is none, `Err(PEER_CLOSED)` when
    /// the compositor is gone. Undecodable messages are skipped.
    pub fn poll(&mut self) -> Result<Option<Event>> {
        if let Some(e) = self.pending.pop_front() {
            return Ok(Some(e));
        }
        loop {
            match self.ch.read(&mut self.rbuf, &mut self.rhandles) {
                Ok(()) => {
                    // The compositor never sends handles; drop any.
                    self.rhandles.clear();
                    match Event::decode(&self.rbuf, &[]) {
                        Ok(Event::ThemeChanged { dark }) => {
                            self.dark = dark;
                            return Ok(Some(Event::ThemeChanged { dark }));
                        }
                        Ok(Event::FullSettings { settings }) => {
                            self.scale = Scale::new(settings.scale).unwrap_or(Scale::ONE);
                            self.screen = Size::new(
                                settings.resolution.width as i32,
                                settings.resolution.height as i32,
                            );
                            self.settings = Some(settings.clone());
                            return Ok(Some(Event::FullSettings { settings }));
                        }
                        Ok(e) => return Ok(Some(e)),
                        Err(_) => continue,
                    }
                }
                Err(Error::SHOULD_WAIT) => return Ok(None),
                Err(e) => return Err(e),
            }
        }
    }

    fn recv(&mut self, deadline: Option<Instant>) -> Result<Event> {
        loop {
            if let Some(e) = self.poll()? {
                return Ok(e);
            }
            self.ch
                .as_handle()
                .wait(signals::READABLE | signals::PEER_CLOSED, deadline)?;
        }
    }

    /// Blocks until the compositor sent something, `deadline` passes or one of `extra` is
    /// satisfied (their `observed` fields are filled in). Returns `Err(PEER_CLOSED)` only
    /// through a later [`Connection::poll`].
    pub fn wait(&mut self, deadline: Option<Instant>, extra: &mut [WaitItem]) -> Result<()> {
        if !self.pending.is_empty() {
            return Ok(());
        }
        self.items.clear();
        self.items.push(wait_item(
            &self.ch,
            signals::READABLE | signals::PEER_CLOSED,
        ));
        self.items.extend_from_slice(extra);
        let r = wait_many(&mut self.items, deadline);
        for (dst, src) in extra.iter_mut().zip(&self.items[1..]) {
            dst.observed = src.observed;
        }
        match r {
            Ok(_) | Err(Error::TIMED_OUT) => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// Creates a window and waits for its first [`Event::Configure`] (other events read
    /// meanwhile are kept for [`Connection::poll`]). The returned window has a pending
    /// configure: call [`Window::apply_configure`] before drawing.
    pub fn create_window(&mut self, o: &WindowOptions) -> Result<Window> {
        let id = self.next_window;
        self.next_window += 1;
        let mut flags = WindowFlags::NONE;
        if o.resizable {
            flags = flags.with(WindowFlags::RESIZABLE);
        }
        if o.centered {
            flags = flags.with(WindowFlags::CENTERED);
        }
        let mut title = o.title.clone();
        if title.len() > vibe_proto::MAX_TITLE {
            let cut = (0..=vibe_proto::MAX_TITLE)
                .rev()
                .find(|&k| title.is_char_boundary(k))
                .unwrap_or(0);
            title.truncate(cut);
        }
        self.send(&Request::CreateWindow {
            window: id,
            kind: o.kind,
            parent: o.parent,
            flags,
            title,
            width: o.width,
            height: o.height,
            min_width: o.min_width,
            min_height: o.min_height,
            max_width: o.max_width,
            max_height: o.max_height,
        })?;
        let mut w = Window::new(id);
        let deadline = Instant::after(CONNECT_TIMEOUT);
        let mut held = VecDeque::new();
        let r = loop {
            match self.recv(Some(deadline)) {
                Ok(ev @ Event::Configure { .. }) if ev.window() == Some(id) => {
                    w.handle(&ev);
                    break Ok(w);
                }
                Ok(Event::Error { window, .. }) if window == id => break Err(Error::INVALID),
                Ok(other) => held.push_back(other),
                Err(e) => break Err(e),
            }
        };
        // Keep the order: events held here come before anything still queued.
        while let Some(e) = held.pop_back() {
            self.pending.push_front(e);
        }
        r
    }
}

/// The shared pixel buffer of a window: a VMO mapped read/write here and read-only in the
/// compositor. Its capacity may exceed the window size (cheap interactive resizing).
struct Buffer {
    vmo: Vmo,
    map: Mapping,
    /// Allocated width (= row stride) and height in pixels.
    cap_w: u32,
    cap_h: u32,
}

impl Buffer {
    fn new(w: u32, h: u32) -> Result<Buffer> {
        let bytes = (w as usize)
            .checked_mul(h as usize)
            .and_then(|p| p.checked_mul(4))
            .ok_or(Error::INVALID)?;
        let vmo = Vmo::create(bytes)?;
        let map = vmo.map(0, bytes, vmo::READ | vmo::WRITE)?;
        Ok(Buffer {
            vmo,
            map,
            cap_w: w,
            cap_h: h,
        })
    }

    fn fits(&self, w: u32, h: u32) -> bool {
        // Reuse while the size fits and not much more than half of it would be wasted.
        let need = w as u64 * h as u64;
        w <= self.cap_w
            && h <= self.cap_h
            && (self.cap_w as u64 * self.cap_h as u64) <= need * 2 + 64 * 1024
    }
}

/// A window: its id, size, state, buffer and frame pacing.
pub struct Window {
    id: u32,
    size: Size,
    states: WindowStates,
    buf: Option<Buffer>,
    /// Configure received but not applied: (size, states).
    pending: Option<(Size, WindowStates)>,
    /// The buffer (or its size) changed: attach it before the next commit.
    attach: bool,
    /// A commit is waiting for its `FrameDone`.
    awaiting_frame: bool,
    /// The whole buffer must be committed next (new buffer).
    full: bool,
    frames: u64,
    first_frame_ms: Option<u64>,
}

impl Window {
    fn new(id: u32) -> Window {
        Window {
            id,
            size: Size::new(0, 0),
            states: WindowStates(0),
            buf: None,
            pending: None,
            attach: false,
            awaiting_frame: false,
            full: true,
            frames: 0,
            first_frame_ms: None,
        }
    }

    /// The protocol id (for requests and to match [`Event::window`]).
    pub fn id(&self) -> u32 {
        self.id
    }

    /// Current content size (that of the buffer being drawn).
    pub fn size(&self) -> Size {
        self.size
    }

    /// The size the compositor asked for most recently (applied or not).
    pub fn configured_size(&self) -> Size {
        self.pending.map_or(self.size, |(s, _)| s)
    }

    pub fn states(&self) -> WindowStates {
        self.pending.map_or(self.states, |(_, s)| s)
    }

    /// False while minimized: skip drawing (the compositor shows its last copy on restore).
    pub fn visible(&self) -> bool {
        !self.states().has(WindowStates::MINIMIZED)
    }

    pub fn focused(&self) -> bool {
        self.states().has(WindowStates::FOCUSED)
    }

    /// Frames shown so far (`FrameDone`s received).
    pub fn frames(&self) -> u64 {
        self.frames
    }

    /// Bookkeeping for events about this window (`Configure`, `FrameDone`); returns true if
    /// the event was one of those (it needs no further handling).
    pub fn handle(&mut self, ev: &Event) -> bool {
        match *ev {
            Event::Configure {
                window,
                width,
                height,
                states,
            } if window == self.id => {
                let s = Size::new(width.clamp(1, 8192) as i32, height.clamp(1, 8192) as i32);
                self.pending = Some((s, states));
                true
            }
            Event::FrameDone { window, time_ms } if window == self.id => {
                self.awaiting_frame = false;
                self.frames += 1;
                if self.first_frame_ms.is_none() {
                    self.first_frame_ms = Some(time_ms);
                }
                true
            }
            _ => false,
        }
    }

    /// Compositor time (ms) of the first frame that showed this window.
    pub fn first_frame_ms(&self) -> Option<u64> {
        self.first_frame_ms
    }

    /// True if a pending configure would change the size.
    pub fn resize_pending(&self) -> bool {
        self.pending.is_some_and(|(s, _)| s != self.size)
    }

    /// Applies a pending configure. If the size changed, the buffer is reallocated (or reused
    /// when it still fits) and `Some(new size)` is returned: redraw everything. Sizes are
    /// only applied between frames (never while a commit awaits its `FrameDone`), because
    /// the buffer may be reused.
    pub fn apply_configure(&mut self, _conn: &mut Connection) -> Result<Option<Size>> {
        let Some((size, states)) = self.pending else {
            return Ok(None);
        };
        if size == self.size && self.buf.is_some() {
            self.pending = None;
            self.states = states;
            return Ok(None);
        }
        if self.awaiting_frame {
            return Ok(None);
        }
        let (w, h) = (size.w as u32, size.h as u32);
        if !self.buf.as_ref().is_some_and(|b| b.fits(w, h)) {
            // Room for a bit of growth while the user drags a corner.
            let (cw, ch) = if self.buf.is_some() {
                (w + w / 8 + 32, h + h / 8 + 32)
            } else {
                (w, h)
            };
            self.buf = None;
            self.buf =
                Some(Buffer::new(cw.min(8192), ch.min(8192)).or_else(|_| Buffer::new(w, h))?);
        }
        self.pending = None;
        self.states = states;
        self.size = size;
        self.attach = true;
        self.full = true;
        Ok(Some(size))
    }

    /// True when a frame may be drawn and committed: configured, no configure pending, and
    /// the previous commit is on screen.
    pub fn can_draw(&self) -> bool {
        self.buf.is_some() && !self.awaiting_frame && !self.resize_pending()
    }

    /// True while a commit waits for its `FrameDone`.
    pub fn awaiting_frame(&self) -> bool {
        self.awaiting_frame
    }

    /// The window's pixels (`size()` pixels; premultiplied `0xAARRGGBB`), `None` before the
    /// first [`Window::apply_configure`]. Only draw when [`Window::can_draw`].
    pub fn canvas(&mut self) -> Option<Canvas<'_>> {
        let b = self.buf.as_ref()?;
        let n = b.cap_w as usize * b.cap_h as usize;
        // SAFETY: the mapping is read/write, `cap_w * cap_h * 4` bytes, and lives as long as
        // `self.buf` (borrowed mutably with `self`, so this is the only slice over it). The
        // compositor maps it read-only and copies from it only while processing our commit,
        // and we draw only after its `FrameDone`, so it never sees a frame in progress.
        let px = unsafe { core::slice::from_raw_parts_mut(b.map.as_mut_ptr() as *mut u32, n) };
        Canvas::new(px, self.size.w, self.size.h, b.cap_w as usize)
    }

    /// Sends the damaged region (attaching the buffer first if it changed) and starts
    /// waiting for `FrameDone`.
    pub fn commit(&mut self, conn: &mut Connection, damage: &Region) -> Result<()> {
        let Some(b) = &self.buf else {
            return Err(Error::BAD_STATE);
        };
        let mut d = Damage::new();
        if self.full {
            d.push(vibe_proto::Rect::new(0, 0, self.size.w, self.size.h));
        } else {
            for r in damage.iter() {
                d.push(vibe_proto::Rect::new(r.x, r.y, r.w, r.h));
            }
        }
        if d.is_empty() {
            return Ok(());
        }
        if self.attach {
            // The compositor gets a read-only handle.
            let h = b
                .vmo
                .as_handle()
                .duplicate(rights::BASIC | rights::READ | rights::MAP)?;
            let req = Request::AttachBuffer {
                window: self.id,
                buffer: h.raw(),
                width: self.size.w as u32,
                height: self.size.h as u32,
                stride: b.cap_w,
            };
            conn.send_with(&req, h)?;
            self.attach = false;
        }
        conn.send(&Request::Commit {
            window: self.id,
            damage: d,
        })?;
        self.full = false;
        self.awaiting_frame = true;
        Ok(())
    }

    pub fn set_title(&self, conn: &mut Connection, title: &str) -> Result<()> {
        let mut t = String::from(title);
        if t.len() > vibe_proto::MAX_TITLE {
            let cut = (0..=vibe_proto::MAX_TITLE)
                .rev()
                .find(|&k| t.is_char_boundary(k))
                .unwrap_or(0);
            t.truncate(cut);
        }
        conn.send(&Request::SetTitle {
            window: self.id,
            title: t,
        })
    }

    /// Closes the window (the compositor animates it out from its own copy).
    pub fn destroy(self, conn: &mut Connection) -> Result<()> {
        conn.send(&Request::DestroyWindow { window: self.id })
    }
}

/// Raw access for programs that manage their own wait sets.
impl AsHandle for Connection {
    fn as_handle(&self) -> &Handle {
        self.ch.as_handle()
    }
}
