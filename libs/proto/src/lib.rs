//! # vibe-proto — the client ⇄ compositor wire protocol of vibeOS
//!
//! Applications talk to the compositor over a kernel `Channel`: every message is a small byte
//! string plus up to [`MAX_HANDLES`] kernel handles travelling out-of-band. This crate defines
//! the typed messages of both directions and their compact binary encoding. It is pure
//! (`no_std` with `alloc`, no dependencies) and **total**: decoding arbitrary bytes yields a value or a
//! [`DecodeError`], never a panic.
//!
//! - [`Request`]: client → compositor (create a window, attach a buffer, commit damage, ...).
//! - [`Event`]: compositor → client (configure, pointer/key input, focus, frame done, ...).
//!
//! ## Session
//!
//! 1. The client connects and sends [`Request::Hello`] (protocol [`VERSION`], app name, icon).
//!    The compositor answers [`Event::Welcome`] (its version, screen size, light/dark theme).
//!    Any other request before `Hello` is a protocol error.
//! 2. The client picks a non-zero id for each window and sends [`Request::CreateWindow`]
//!    (title, kind, flags, initial / min / max **content** size — decorations are drawn by the
//!    compositor). The compositor answers [`Event::Configure`] with the size to use.
//! 3. The client allocates a shared-memory buffer (`Vmo`) of that size, draws into it and sends
//!    [`Request::AttachBuffer`] (the `Vmo` handle travels with the message) followed by
//!    [`Request::Commit`] listing the damaged rectangles. The window appears on its first
//!    commit. On commit the compositor copies the damaged pixels into its own copy, so the
//!    client may start drawing the next frame right away.
//! 4. After a commit, the client should wait for [`Event::FrameDone`] before committing again
//!    (one commit per displayed frame).
//! 5. On [`Event::Configure`] with a new size, the client allocates a new buffer, attaches it
//!    and commits it fully; until then the compositor keeps showing the old content.
//!
//! ## Encoding
//!
//! Byte 0 is the opcode (see the `OP_*`-numbered variants in the source); fields follow in
//! declaration order, little-endian, without padding:
//! `u8/u16/u32/i32/u64` as-is, `bool` as one byte `0`/`1` (anything else is an error), `char`
//! as `u32` (`0` = no character), strings as `u16` byte length + UTF-8 bytes, damage as `u8`
//! count + `count × (i32 x, i32 y, i32 w, i32 h)`. Messages must be consumed exactly (trailing
//! bytes are an error). Handles are not in the bytes: [`Request::AttachBuffer`] carries exactly
//! one handle, every other message none.
//!
//! ## Limits
//!
//! | what | limit |
//! |---|---|
//! | message bytes | [`MAX_BYTES`] (4096) |
//! | handles per message | [`MAX_HANDLES`] (4) |
//! | window title | [`MAX_TITLE`] bytes |
//! | app name | [`MAX_NAME`] bytes |
//! | damage rectangles per commit | [`MAX_DAMAGE_RECTS`] (more are merged into their bounds) |
//! | clipboard text | [`MAX_CLIPBOARD`] bytes |
//!
//! ## Mapping to `vibe_ui` (client-side glue)
//!
//! | compositor [`Event`] | `vibe_ui::Event` |
//! |---|---|
//! | `PointerEnter{x,y}` | `PointerEnter(Point(x,y))` |
//! | `PointerLeave` | `PointerLeave` |
//! | `PointerMotion{x,y}` | `PointerMove(Point(x,y))` |
//! | `PointerButton{pressed: true, ..}` | `PointerDown{pos, button, mods}` (`Back`/`Forward` ignored) |
//! | `PointerButton{pressed: false, ..}` | `PointerUp{pos, button}` |
//! | `Scroll{dx,dy}` | `Scroll{pos, dx, dy}` (pixels, positive = towards the end) |
//! | `Key{state: Pressed/Repeat}` | `KeyDown{key, mods}` then, if `text` is `Some(c)`, `Text(c)` |
//! | `Key{state: Released}` | `KeyUp{key, mods}` |
//! | `FocusIn` / `FocusOut` | `FocusGained` / `FocusLost` |
//! | `Configure{w,h}` | reallocate + attach a buffer, then `Resize(Size(w,h))` |
//! | `CloseRequested` | `CloseRequested` |
//! | `Clipboard{text}` | `Paste(text)` |
//! | `FrameDone` | (glue: allowed to paint + commit again) |
//!
//! [`Key`] maps 1:1 onto `vibe_ui::Key` for `Char`, `Enter` … `F(n)`; the modifier and media keys
//! (`Shift`, `Ctrl`, `Alt`, `AltGr`, `Logo`, `CapsLock`, `Menu`, ...) have no `vibe_ui`
//! equivalent and are dropped by the glue. [`Modifiers`] bits map to `vibe_ui::Modifiers`
//! (`ALTGR` and `CAPS_LOCK` are informational). Requests from `vibe_ui::Request`:
//! `SetTitle` → [`Request::SetTitle`], `SetCursor(shape)` → [`Request::SetCursor`] (same shape
//! names), `SetClipboard` → [`Request::SetClipboard`], `GetClipboard` →
//! [`Request::GetClipboard`], `Close` → [`Request::DestroyWindow`].
//!
//! ## Desktop settings
//!
//! [`Request::GetSettings`] answers [`Event::Settings`] with the current [`Settings`] (theme,
//! keyboard layout, time zone, reduce motion, 24-hour clock) and **subscribes** the client:
//! from then on every change, whoever made it (a client, the shell's quick menu, the panel),
//! is broadcast to it as another [`Event::Settings`]. [`Request::SetSetting`] changes one
//! [`Setting`]; the compositor validates it (an invalid value is answered with
//! [`ErrorCode::BadValue`]), applies it at once and persists it. Any greeted client may change
//! settings. [`Event::ThemeChanged`] is still sent to every client on a theme switch.
//!
//! ## Versioning
//!
//! [`VERSION`] changes only for incompatible changes (it must match exactly). Compatible
//! additions append messages with new opcodes, and a client only ever receives a new event
//! after opting in with a new request, so older clients are unaffected. A newer client talking
//! to an older compositor gets [`ErrorCode::Malformed`] for a request it does not know.
//! Additions since version 1 shipped: `GetSettings` (request 16), `SetSetting` (request 17),
//! `Settings` (event 16); then the display settings: `GetFullSettings` (request 18) answered
//! by `FullSettings` (event 17, every [`Settings`] field including the UI scale and the
//! screen resolution), and the [`Setting::Scale`] / [`Setting::Resolution`] values (tags 5 and
//! 6 of `SetSetting`). A client subscribed with `GetFullSettings` gets `FullSettings` (never
//! `Settings`) after every change; `Settings` keeps its version-1 encoding. `SetSize`
//! (request 19) lets a client resize its own window.
//!
//! ## Display: resolution and UI scale
//!
//! Everything on the wire is in physical pixels. The UI scale ([`Settings::scale`], one of
//! [`SCALES`]) tells clients how big to draw: a client lays out in logical units and
//! multiplies by `scale / 100` (vibe-app and vibe-ui do this). When the scale changes the
//! compositor resizes every window to keep its logical size (a `Configure` follows the
//! `FullSettings` event). The rule that keeps the desktop usable is [`scale_allowed`]: the
//! logical screen (`resolution × 100 / scale`) must be at least [`MIN_LOGICAL_W`] ×
//! [`MIN_LOGICAL_H`]. [`resolution_choices`] lists the modes the Settings app offers.
#![no_std]
#![warn(missing_docs)]

extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::string::String;
use alloc::vec::Vec;

/// Protocol version spoken by this crate. The compositor accepts clients with the same major
/// version (this number); there is no negotiation beyond that.
pub const VERSION: u16 = 1;
/// Maximum size of one encoded message in bytes.
pub const MAX_BYTES: usize = 4096;
/// Maximum number of handles carried by one message.
pub const MAX_HANDLES: usize = 4;
/// Maximum length of a window title in bytes (longer titles are rejected by the encoder).
pub const MAX_TITLE: usize = 256;
/// Maximum length of an application name in bytes.
pub const MAX_NAME: usize = 64;
/// Maximum number of damage rectangles in one [`Request::Commit`].
pub const MAX_DAMAGE_RECTS: usize = 32;
/// Maximum clipboard text carried in one message, in bytes.
pub const MAX_CLIPBOARD: usize = 4000;
/// "No icon" value for [`Request::Hello`]'s `icon`.
pub const NO_ICON: u16 = 0xFFFF;
/// Maximum length of a keyboard layout name in [`Settings`] / [`Setting::Layout`], in bytes.
pub const MAX_LAYOUT_NAME: usize = 16;
/// Smallest time zone offset accepted by [`Setting::TzMinutes`] (UTC−12:00).
pub const TZ_MIN_MINUTES: i32 = -12 * 60;
/// Largest time zone offset accepted by [`Setting::TzMinutes`] (UTC+14:00).
pub const TZ_MAX_MINUTES: i32 = 14 * 60;
/// The UI scales (percent) accepted by [`Setting::Scale`].
pub const SCALES: [u16; 5] = [100, 125, 150, 175, 200];
/// Screen rotations (clockwise degrees) accepted by [`Setting::Rotation`].
pub const ROTATIONS: [u16; 4] = [0, 90, 180, 270];
/// Smallest logical screen width a scale may leave ([`scale_allowed`]).
pub const MIN_LOGICAL_W: u32 = 800;
/// Smallest logical screen height a scale may leave ([`scale_allowed`]).
pub const MIN_LOGICAL_H: u32 = 480;
/// The common display modes offered for [`Setting::Resolution`] (see [`resolution_choices`]).
pub const MODES: [Resolution; 11] = [
    Resolution::new(1024, 768),
    Resolution::new(1280, 720),
    Resolution::new(1280, 800),
    Resolution::new(1440, 900),
    Resolution::new(1680, 1050),
    Resolution::new(1920, 1080),
    Resolution::new(1920, 1200),
    Resolution::new(2560, 1440),
    Resolution::new(2560, 1600),
    Resolution::new(3440, 1440),
    Resolution::new(3840, 2160),
];
/// Largest mode area offered or accepted (3840 × 2160, "4K"; a framebuffer is 32 MiB there, and
/// the compositor keeps a wallpaper copy of the same size).
pub const MAX_MODE_PIXELS: u32 = 3840 * 2160;
/// Largest mode side accepted.
pub const MAX_MODE_SIDE: u16 = 4096;

/// True if `scale` (percent) is one of [`SCALES`] and leaves a usable logical screen on a
/// `res` screen (`MIN_LOGICAL_W × MIN_LOGICAL_H` in landscape, or `360 × 600` in portrait
/// phone mode). 100 % is always allowed.
pub fn scale_allowed(res: Resolution, scale: u16) -> bool {
    if !SCALES.contains(&scale) {
        return false;
    }
    if scale == 100 {
        return true;
    }
    let (min_w, min_h) = if res.height > res.width {
        (360u32, 600u32)
    } else {
        (MIN_LOGICAL_W, MIN_LOGICAL_H)
    };
    res.width as u32 * 100 >= min_w * scale as u32
        && res.height as u32 * 100 >= min_h * scale as u32
}

/// The largest allowed scale at or below `scale` on a `res` screen (100 at worst).
pub fn clamp_scale(res: Resolution, scale: u16) -> u16 {
    SCALES
        .iter()
        .rev()
        .copied()
        .find(|&s| s <= scale && scale_allowed(res, s))
        .unwrap_or(100)
}

/// The modes the Settings app offers: [`MODES`] within [`MAX_MODE_PIXELS`], plus `current`
/// and `boot` (the mode the display started in), sorted by area then width, no duplicates.
pub fn resolution_choices(current: Resolution, boot: Resolution) -> Vec<Resolution> {
    let mut v: Vec<Resolution> = MODES
        .iter()
        .copied()
        .filter(|m| m.pixels() <= MAX_MODE_PIXELS)
        .collect();
    for m in [current, boot] {
        if m.width > 0 && m.height > 0 && !v.contains(&m) {
            v.push(m);
        }
    }
    v.sort_by_key(|m| (m.pixels(), m.width));
    v
}

/// True if `res` may be requested with [`Setting::Resolution`]: one of [`MODES`] or the
/// current or boot mode, and within the size limits.
pub fn resolution_allowed(res: Resolution, current: Resolution, boot: Resolution) -> bool {
    res.width >= 320
        && res.height >= 240
        && res.width <= MAX_MODE_SIDE
        && res.height <= MAX_MODE_SIDE
        && (res == current
            || res == boot
            || (MODES.contains(&res) && res.pixels() <= MAX_MODE_PIXELS))
}

// ---------------------------------------------------------------------------------------------
// Small value types

/// A rectangle in buffer (or content) pixel coordinates. Not validated by the codec: the
/// compositor clips it against the buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    /// Left edge.
    pub x: i32,
    /// Top edge.
    pub y: i32,
    /// Width.
    pub w: i32,
    /// Height.
    pub h: i32,
}

impl Rect {
    /// Creates a rectangle.
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }

    fn union(&self, o: &Rect) -> Rect {
        if self.w <= 0 || self.h <= 0 {
            return *o;
        }
        if o.w <= 0 || o.h <= 0 {
            return *self;
        }
        let x0 = self.x.min(o.x) as i64;
        let y0 = self.y.min(o.y) as i64;
        let x1 = (self.x as i64 + self.w as i64).max(o.x as i64 + o.w as i64);
        let y1 = (self.y as i64 + self.h as i64).max(o.y as i64 + o.h as i64);
        let c = |v: i64| v.clamp(0, i32::MAX as i64) as i32;
        Rect { x: x0 as i32, y: y0 as i32, w: c(x1 - x0), h: c(y1 - y0) }
    }
}

/// The damaged rectangles of a commit: a fixed-capacity list (no allocation). Pushing more
/// than [`MAX_DAMAGE_RECTS`] rectangles merges the extra ones into the last slot's bounds, so
/// the list always covers everything pushed.
#[derive(Clone, Copy, Debug)]
pub struct Damage {
    rects: [Rect; MAX_DAMAGE_RECTS],
    len: u8,
}

impl PartialEq for Damage {
    fn eq(&self, o: &Damage) -> bool {
        self.rects() == o.rects()
    }
}

impl Eq for Damage {}

impl Default for Damage {
    fn default() -> Self {
        Damage::new()
    }
}

impl Damage {
    /// An empty list.
    pub const fn new() -> Damage {
        Damage { rects: [Rect::new(0, 0, 0, 0); MAX_DAMAGE_RECTS], len: 0 }
    }

    /// A list holding one rectangle.
    pub fn from_rect(r: Rect) -> Damage {
        let mut d = Damage::new();
        d.push(r);
        d
    }

    /// Adds a rectangle (empty ones are ignored).
    pub fn push(&mut self, r: Rect) {
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        if (self.len as usize) < MAX_DAMAGE_RECTS {
            self.rects[self.len as usize] = r;
            self.len += 1;
        } else {
            let last = &mut self.rects[MAX_DAMAGE_RECTS - 1];
            *last = last.union(&r);
        }
    }

    /// The rectangles.
    pub fn rects(&self) -> &[Rect] {
        &self.rects[..self.len as usize]
    }

    /// True if no rectangle was pushed.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// What kind of window a client creates; decides decorations, stacking and placement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum WindowKind {
    /// An ordinary application window.
    #[default]
    Normal,
    /// A dialog: placed centered over its parent, stacked above it, no minimize button.
    Dialog,
    /// A small tool window (palette, inspector): kept above normal windows, no taskbar entry.
    Utility,
}

/// Window creation flags (bit set).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WindowFlags(pub u32);

impl WindowFlags {
    /// No flag.
    pub const NONE: WindowFlags = WindowFlags(0);
    /// The user may resize and maximize the window.
    pub const RESIZABLE: WindowFlags = WindowFlags(1);
    /// Place the window centered instead of cascading.
    pub const CENTERED: WindowFlags = WindowFlags(2);
    /// Do not show the window in the taskbar / window switcher.
    pub const SKIP_TASKBAR: WindowFlags = WindowFlags(4);
    /// Bits the compositor understands; others are ignored.
    pub const ALL: u32 = 7;

    /// True if every bit of `f` is set.
    pub const fn has(self, f: WindowFlags) -> bool {
        self.0 & f.0 == f.0
    }
    /// Union of two flag sets.
    pub const fn with(self, f: WindowFlags) -> WindowFlags {
        WindowFlags(self.0 | f.0)
    }
}

/// Window state bits reported in [`Event::Configure`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct WindowStates(pub u8);

impl WindowStates {
    /// The window has keyboard focus.
    pub const FOCUSED: u8 = 1;
    /// Maximized (fills the work area).
    pub const MAXIMIZED: u8 = 2;
    /// Fullscreen (fills the screen, no decorations).
    pub const FULLSCREEN: u8 = 4;
    /// Minimized (hidden in the taskbar).
    pub const MINIMIZED: u8 = 8;
    /// Being resized interactively (sizes change every frame).
    pub const RESIZING: u8 = 16;
    /// Tiled to one half of the screen.
    pub const TILED: u8 = 32;

    /// True if `bit` is set.
    pub const fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }
}

/// Window edges for interactive resizing (bit set; corners combine two bits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Edges(pub u8);

impl Edges {
    /// Left edge.
    pub const LEFT: u8 = 1;
    /// Right edge.
    pub const RIGHT: u8 = 2;
    /// Top edge.
    pub const TOP: u8 = 4;
    /// Bottom edge.
    pub const BOTTOM: u8 = 8;
}

/// Mouse cursor shapes a client can ask for (a superset of `vibe_ui::CursorShape`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorShape {
    /// The normal arrow.
    #[default]
    Default,
    /// Pointing hand (links, clickable items).
    Pointer,
    /// Text I-beam.
    Text,
    /// Horizontal (east-west) resize.
    ResizeH,
    /// Vertical (north-south) resize.
    ResizeV,
    /// Crosshair.
    Crosshair,
    /// Action not allowed.
    NotAllowed,
    /// Busy / working.
    Busy,
    /// No cursor.
    Hidden,
    /// Diagonal resize, top-left ⇄ bottom-right.
    ResizeNwse,
    /// Diagonal resize, top-right ⇄ bottom-left.
    ResizeNesw,
    /// Move (four arrows).
    Move,
}

impl CursorShape {
    const ALL: [CursorShape; 12] = [
        CursorShape::Default,
        CursorShape::Pointer,
        CursorShape::Text,
        CursorShape::ResizeH,
        CursorShape::ResizeV,
        CursorShape::Crosshair,
        CursorShape::NotAllowed,
        CursorShape::Busy,
        CursorShape::Hidden,
        CursorShape::ResizeNwse,
        CursorShape::ResizeNesw,
        CursorShape::Move,
    ];
    fn code(self) -> u8 {
        CursorShape::ALL.iter().position(|&s| s == self).unwrap_or(0) as u8
    }
    fn from_code(c: u8) -> Option<CursorShape> {
        CursorShape::ALL.get(c as usize).copied()
    }
}

/// Modifier keys held during an input event (bit set).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers(pub u8);

impl Modifiers {
    /// No modifier.
    pub const NONE: Modifiers = Modifiers(0);
    /// Shift.
    pub const SHIFT: u8 = 1;
    /// Control (the shortcut modifier).
    pub const CTRL: u8 = 2;
    /// Alt (left Alt; right Alt too on layouts without AltGr).
    pub const ALT: u8 = 4;
    /// Logo / super.
    pub const LOGO: u8 = 8;
    /// AltGr (right Alt on layouts that use it for a third level).
    pub const ALTGR: u8 = 16;
    /// Caps Lock is on (a lock state, not a held key).
    pub const CAPS_LOCK: u8 = 32;

    /// True if `bit` is set.
    pub const fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }
}

/// A mouse button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Button {
    /// Primary.
    Left,
    /// Secondary.
    Right,
    /// Middle / wheel.
    Middle,
    /// Side button "back".
    Back,
    /// Side button "forward".
    Forward,
}

impl Button {
    const ALL: [Button; 5] = [Button::Left, Button::Right, Button::Middle, Button::Back, Button::Forward];
}

/// A logical key: the keyboard layout is applied by the compositor.
///
/// Printable keys are `Char` with the **unshifted** character of the key on the active layout
/// (lower-case letters; e.g. `Char('a')` for the key labelled A on both QWERTY and AZERTY) —
/// meant for shortcuts. The text a key produces (with Shift, AltGr, Caps Lock and dead keys
/// applied) travels separately in [`Event::Key`]'s `text`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// A printable key (unshifted character).
    Char(char),
    /// Return / keypad Enter.
    Enter,
    /// Escape.
    Escape,
    /// Backspace.
    Backspace,
    /// Delete.
    Delete,
    /// Tab.
    Tab,
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Home.
    Home,
    /// End.
    End,
    /// Page Up.
    PageUp,
    /// Page Down.
    PageDown,
    /// Insert.
    Insert,
    /// Function key 1..=24.
    F(u8),
    /// Either Shift.
    Shift,
    /// Either Control.
    Ctrl,
    /// Alt.
    Alt,
    /// AltGr.
    AltGr,
    /// Either logo key.
    Logo,
    /// Caps Lock.
    CapsLock,
    /// The context-menu key.
    Menu,
    /// Print Screen / SysRq.
    PrintScreen,
    /// Pause.
    Pause,
    /// Volume up.
    VolumeUp,
    /// Volume down.
    VolumeDown,
    /// Mute.
    Mute,
    /// A key without logical meaning; the raw evdev code.
    Unknown(u16),
}

/// Whether a key went down, auto-repeated or went up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum KeyState {
    /// Released.
    Released,
    /// Pressed.
    Pressed,
    /// Auto-repeat while held (generated by the compositor).
    Repeat,
}

/// Why the compositor rejected a request (sent in [`Event::Error`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// The message did not decode.
    Malformed,
    /// A request arrived before `Hello`, or `Hello` was sent twice.
    Handshake,
    /// Unsupported protocol version.
    Version,
    /// Unknown window id, or the id is already in use.
    BadWindow,
    /// A size, stride or value is out of range.
    BadValue,
    /// A per-client limit (windows, memory, queue) was hit.
    Limit,
    /// Commit without an attached buffer, or the buffer could not be read.
    NoBuffer,
}

impl ErrorCode {
    const ALL: [ErrorCode; 7] = [
        ErrorCode::Malformed,
        ErrorCode::Handshake,
        ErrorCode::Version,
        ErrorCode::BadWindow,
        ErrorCode::BadValue,
        ErrorCode::Limit,
        ErrorCode::NoBuffer,
    ];
}

/// A screen mode in pixels (`0 × 0`: unknown).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Resolution {
    /// Width in pixels.
    pub width: u16,
    /// Height in pixels.
    pub height: u16,
}

impl Resolution {
    /// `width × height`.
    pub const fn new(width: u16, height: u16) -> Resolution {
        Resolution { width, height }
    }

    /// Number of pixels.
    pub const fn pixels(self) -> u32 {
        self.width as u32 * self.height as u32
    }

    /// Logical resolution after rotating clockwise by `deg` degrees (swapping width and height at 90° and 270°).
    pub const fn rotated(self, deg: u16) -> Resolution {
        if deg == 90 || deg == 270 {
            Resolution::new(self.height, self.width)
        } else {
            self
        }
    }

    /// Parses `"1920x1200"` (also `X` or `×`).
    pub fn parse(s: &str) -> Option<Resolution> {
        let s = s.trim();
        let (w, h) = s.split_once(['x', 'X']).or_else(|| s.split_once('×'))?;
        let num = |t: &str| -> Option<u16> {
            let t = t.trim();
            if t.is_empty() || t.len() > 5 || !t.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            t.parse().ok()
        };
        let (w, h) = (num(w)?, num(h)?);
        (w > 0 && h > 0).then_some(Resolution::new(w, h))
    }
}

impl core::fmt::Display for Resolution {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

/// The desktop preferences, as reported by [`Event::Settings`] (the version-1 fields) and
/// [`Event::FullSettings`] (all of them).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Settings {
    /// Dark theme.
    pub dark: bool,
    /// Keyboard layout: short lower-case name (`"us"`, `"fr"`), ≤ [`MAX_LAYOUT_NAME`] bytes.
    pub layout: String,
    /// Local time = UTC + this many minutes.
    pub tz_minutes: i32,
    /// Animations off.
    pub reduce_motion: bool,
    /// The panel clock shows 24-hour time (`false`: 12-hour with AM/PM).
    pub clock_24h: bool,
    /// UI scale in percent (one of [`SCALES`]).
    pub scale: u16,
    /// The current screen mode (`0 × 0` in a preferences file: keep the boot mode).
    pub resolution: Resolution,
    /// The mode the display started in (always offered by [`resolution_choices`]).
    pub boot_resolution: Resolution,
    /// The display cannot change mode (a firmware framebuffer): only the current resolution
    /// is offered, and [`Setting::Resolution`] accepts nothing else.
    pub fixed_resolution: bool,
    /// Clockwise screen rotation in degrees (`0`, `90`, `180`, `270`).
    pub rotation: u16,
}

impl Default for Settings {
    /// The built-in defaults: light, US layout, UTC, animations on, 24-hour clock, 100 %,
    /// resolution unknown, rotation 0°.
    fn default() -> Self {
        Settings {
            dark: false,
            layout: String::from("us"),
            tz_minutes: 0,
            reduce_motion: false,
            clock_24h: true,
            scale: 100,
            resolution: Resolution::default(),
            boot_resolution: Resolution::default(),
            fixed_resolution: false,
            rotation: 0,
        }
    }
}

impl Settings {
    /// Applies one change (no validation: the compositor validates).
    pub fn apply(&mut self, s: &Setting) {
        match s {
            Setting::Dark(v) => self.dark = *v,
            Setting::Layout(v) => self.layout = v.clone(),
            Setting::TzMinutes(v) => self.tz_minutes = *v,
            Setting::ReduceMotion(v) => self.reduce_motion = *v,
            Setting::Clock24h(v) => self.clock_24h = *v,
            Setting::Scale(v) => self.scale = *v,
            Setting::Resolution { w, h } => self.resolution = Resolution::new(*w, *h),
            Setting::Rotation(deg) => self.rotation = *deg,
        }
    }

    /// The resolution choices for these settings ([`resolution_choices`]).
    pub fn resolution_choices(&self) -> Vec<Resolution> {
        if self.fixed_resolution {
            return alloc::vec![self.resolution];
        }
        resolution_choices(self.resolution, self.boot_resolution)
    }
}

/// One desktop setting and its new value ([`Request::SetSetting`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Setting {
    /// Dark (`true`) or light theme.
    Dark(bool),
    /// Keyboard layout by short name (`"us"`, `"fr"`; unknown names are rejected).
    Layout(String),
    /// Time zone, minutes east of UTC, in [`TZ_MIN_MINUTES`]`..=`[`TZ_MAX_MINUTES`].
    TzMinutes(i32),
    /// Animations off (`true`) or on.
    ReduceMotion(bool),
    /// 24-hour (`true`) or 12-hour clock.
    Clock24h(bool),
    /// UI scale in percent: one of [`SCALES`] allowed on the current screen
    /// ([`scale_allowed`]); others are rejected.
    Scale(u16),
    /// Screen mode in pixels, one allowed by [`resolution_allowed`]. If the current scale
    /// is not allowed on the new mode it is lowered to [`clamp_scale`]. If the mode switch
    /// fails the desktop stays in its old mode and reports it in the next settings event.
    Resolution {
        /// Width.
        w: u16,
        /// Height.
        h: u16,
    },
    /// Clockwise screen rotation in degrees: one of [`ROTATIONS`]; others are rejected.
    Rotation(u16),
}

// ---------------------------------------------------------------------------------------------
// Messages

/// Client → compositor messages.
// `Commit` carries its damage inline (≈ 0.5 KiB) so the per-frame hot path never allocates.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// First message of a session: protocol version and app identity (shown in the taskbar).
    /// `icon` is an index into `vibe_ui::Icon::ALL`, or [`NO_ICON`].
    Hello {
        /// Must equal [`VERSION`].
        version: u16,
        /// Application name (≤ [`MAX_NAME`] bytes).
        app_name: String,
        /// Icon index or [`NO_ICON`].
        icon: u16,
    },
    /// Creates a window with a client-chosen non-zero id. Sizes are **content** sizes in
    /// pixels; `max_* == 0` means unlimited. The compositor answers with [`Event::Configure`].
    CreateWindow {
        /// Client-chosen id (non-zero, unique among the client's live windows).
        window: u32,
        /// Kind of window.
        kind: WindowKind,
        /// Parent window id for dialogs (0 = none).
        parent: u32,
        /// Flags.
        flags: WindowFlags,
        /// Initial title (≤ [`MAX_TITLE`] bytes).
        title: String,
        /// Wanted content width.
        width: u32,
        /// Wanted content height.
        height: u32,
        /// Minimum content width.
        min_width: u32,
        /// Minimum content height.
        min_height: u32,
        /// Maximum content width (0 = unlimited).
        max_width: u32,
        /// Maximum content height (0 = unlimited).
        max_height: u32,
    },
    /// Destroys a window (the compositor plays the close animation from its own copy).
    DestroyWindow {
        /// Window id.
        window: u32,
    },
    /// Attaches a shared-memory buffer (`Vmo`, one handle) of `width × height` pixels with rows
    /// `stride` pixels apart (format: premultiplied `0xAARRGGBB`). Replaces the previous
    /// buffer; the next commit must cover the whole buffer (it is copied fully anyway).
    AttachBuffer {
        /// Window id.
        window: u32,
        /// The `Vmo` handle (travels out-of-band).
        buffer: u32,
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// Row pitch in pixels (≥ width).
        stride: u32,
    },
    /// The listed rectangles of the attached buffer changed: the compositor copies them now
    /// and shows them on the next frame, then sends [`Event::FrameDone`].
    Commit {
        /// Window id.
        window: u32,
        /// Damaged rectangles in buffer coordinates.
        damage: Damage,
    },
    /// Changes the title.
    SetTitle {
        /// Window id.
        window: u32,
        /// New title.
        title: String,
    },
    /// Changes the content size limits (`max == 0` = unlimited).
    SetSizeLimits {
        /// Window id.
        window: u32,
        /// Minimum width.
        min_width: u32,
        /// Minimum height.
        min_height: u32,
        /// Maximum width.
        max_width: u32,
        /// Maximum height.
        max_height: u32,
    },
    /// The cursor shape to show while the pointer is over the window's content.
    SetCursor {
        /// Window id.
        window: u32,
        /// Shape.
        shape: CursorShape,
    },
    /// Minimizes the window to the taskbar.
    Minimize {
        /// Window id.
        window: u32,
    },
    /// Maximizes (`on`) or restores the window.
    SetMaximized {
        /// Window id.
        window: u32,
        /// Maximized?
        on: bool,
    },
    /// Enters (`on`) or leaves fullscreen.
    SetFullscreen {
        /// Window id.
        window: u32,
        /// Fullscreen?
        on: bool,
    },
    /// Starts an interactive move driven by the pointer button currently held over the
    /// window (for client-drawn drag areas). Ignored if no button is held over it.
    StartMove {
        /// Window id.
        window: u32,
    },
    /// Starts an interactive resize from `edges` (same conditions as `StartMove`).
    StartResize {
        /// Window id.
        window: u32,
        /// Edges being dragged.
        edges: Edges,
    },
    /// Puts text on the clipboard (≤ [`MAX_CLIPBOARD`] bytes).
    SetClipboard {
        /// Text.
        text: String,
    },
    /// Asks for the clipboard; answered by [`Event::Clipboard`].
    GetClipboard,
    /// Asks for the desktop settings: answered by [`Event::Settings`], and every later change
    /// is broadcast to this client as another [`Event::Settings`].
    GetSettings,
    /// Changes one desktop setting (validated, applied at once, persisted).
    SetSetting {
        /// The setting and its new value.
        setting: Setting,
    },
    /// Like [`Request::GetSettings`] for every field (UI scale, resolution, ...): answered by
    /// [`Event::FullSettings`], and every later change is sent as another `FullSettings`.
    GetFullSettings,
    /// Asks for a new content size (pixels; clamped to the window's limits and the screen),
    /// e.g. a terminal keeping its grid across a UI scale change. Only windows in the normal
    /// (not maximized, tiled or fullscreen) state are resized; a `Configure` answers.
    SetSize {
        /// Window id.
        window: u32,
        /// Content width.
        width: u32,
        /// Content height.
        height: u32,
    },
}

/// Compositor → client messages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Answer to `Hello`.
    Welcome {
        /// The compositor's protocol version.
        version: u16,
        /// Screen width in pixels.
        screen_width: u32,
        /// Screen height in pixels.
        screen_height: u32,
        /// True when the desktop uses the dark theme.
        dark: bool,
    },
    /// The content size the window must have, plus its state. Sent after creation, on every
    /// size/state change; during interactive resize at most once per client commit.
    Configure {
        /// Window id.
        window: u32,
        /// Content width.
        width: u32,
        /// Content height.
        height: u32,
        /// State bits ([`WindowStates`]).
        states: WindowStates,
    },
    /// The pointer entered the content area at `(x, y)` (content coordinates).
    PointerEnter {
        /// Window id.
        window: u32,
        /// X.
        x: i32,
        /// Y.
        y: i32,
    },
    /// The pointer left the content area.
    PointerLeave {
        /// Window id.
        window: u32,
    },
    /// Pointer motion in content coordinates (also outside the content while a button
    /// pressed in it is held).
    PointerMotion {
        /// Window id.
        window: u32,
        /// X.
        x: i32,
        /// Y.
        y: i32,
    },
    /// A button went down or up.
    PointerButton {
        /// Window id.
        window: u32,
        /// X.
        x: i32,
        /// Y.
        y: i32,
        /// Which button.
        button: Button,
        /// Pressed or released.
        pressed: bool,
        /// Modifiers held.
        mods: Modifiers,
    },
    /// Scrolling in pixels (positive `dy` = towards the end of the content).
    Scroll {
        /// Window id.
        window: u32,
        /// Pointer x.
        x: i32,
        /// Pointer y.
        y: i32,
        /// Horizontal delta.
        dx: i32,
        /// Vertical delta.
        dy: i32,
    },
    /// A key event for the focused window.
    Key {
        /// Window id.
        window: u32,
        /// Logical key.
        key: Key,
        /// Modifiers (after this event).
        mods: Modifiers,
        /// Pressed / repeat / released.
        state: KeyState,
        /// Text produced (layout, Shift, AltGr, Caps Lock and dead keys applied); `None` for
        /// releases, non-printing keys and while Ctrl, Alt or Logo is held.
        text: Option<char>,
    },
    /// The window gained keyboard focus.
    FocusIn {
        /// Window id.
        window: u32,
    },
    /// The window lost keyboard focus.
    FocusOut {
        /// Window id.
        window: u32,
    },
    /// The user asked to close the window (close button, Alt+F4).
    CloseRequested {
        /// Window id.
        window: u32,
    },
    /// The last commit is on screen: the client may draw and commit the next frame.
    FrameDone {
        /// Window id.
        window: u32,
        /// Presentation time (compositor monotonic clock, ms).
        time_ms: u64,
    },
    /// Clipboard contents (answer to `GetClipboard`).
    Clipboard {
        /// Text.
        text: String,
    },
    /// The desktop switched between light and dark.
    ThemeChanged {
        /// True for dark.
        dark: bool,
    },
    /// A request was rejected. Repeated errors get the client disconnected.
    Error {
        /// Why.
        code: ErrorCode,
        /// Window concerned (0 = none).
        window: u32,
    },
    /// The desktop settings: answer to [`Request::GetSettings`], then after every change.
    /// Carries only the version-1 fields (the others decode as their defaults).
    Settings {
        /// Current values.
        settings: Settings,
    },
    /// Every desktop setting: answer to [`Request::GetFullSettings`], then after every
    /// change.
    FullSettings {
        /// Current values.
        settings: Settings,
    },
}

// ---------------------------------------------------------------------------------------------
// Errors

/// Why a message could not be decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// No bytes.
    Empty,
    /// More than [`MAX_BYTES`] bytes or [`MAX_HANDLES`] handles.
    TooLarge,
    /// Unknown opcode.
    UnknownOpcode(u8),
    /// The message ended inside a field.
    Truncated,
    /// Bytes left after the last field.
    TrailingBytes,
    /// A string is not valid UTF-8.
    BadUtf8,
    /// A string or list is longer than its limit.
    TooLong,
    /// A field has an invalid value (bool not 0/1, unknown enum, invalid char).
    BadValue,
    /// Wrong number of handles for this message.
    HandleCount,
}

/// Why a message could not be encoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EncodeError {
    /// A string exceeds its limit.
    TooLong,
}

// ---------------------------------------------------------------------------------------------
// Wire primitives

struct W<'a>(&'a mut Vec<u8>);

impl W<'_> {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i32(&mut self, v: i32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn bool(&mut self, v: bool) {
        self.u8(v as u8);
    }
    fn str(&mut self, s: &str, max: usize) -> Result<(), EncodeError> {
        if s.len() > max {
            return Err(EncodeError::TooLong);
        }
        self.u16(s.len() as u16);
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
    fn opt_char(&mut self, c: Option<char>) {
        self.u32(c.map_or(0, |c| c as u32));
    }
}

struct R<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::Truncated)?;
        let s = self.b.get(self.pos..end).ok_or(DecodeError::Truncated)?;
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn i32(&mut self) -> Result<i32, DecodeError> {
        Ok(self.u32()? as i32)
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        let lo = self.u32()? as u64;
        let hi = self.u32()? as u64;
        Ok(lo | hi << 32)
    }
    fn bool(&mut self) -> Result<bool, DecodeError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(DecodeError::BadValue),
        }
    }
    fn str(&mut self, max: usize) -> Result<String, DecodeError> {
        let n = self.u16()? as usize;
        if n > max {
            return Err(DecodeError::TooLong);
        }
        let s = core::str::from_utf8(self.take(n)?).map_err(|_| DecodeError::BadUtf8)?;
        Ok(String::from(s))
    }
    fn opt_char(&mut self) -> Result<Option<char>, DecodeError> {
        match self.u32()? {
            0 => Ok(None),
            v => char::from_u32(v).map(Some).ok_or(DecodeError::BadValue),
        }
    }
    fn end(&self) -> Result<(), DecodeError> {
        if self.pos == self.b.len() { Ok(()) } else { Err(DecodeError::TrailingBytes) }
    }
}

fn enum_from<T: Copy>(all: &[T], code: u8) -> Result<T, DecodeError> {
    all.get(code as usize).copied().ok_or(DecodeError::BadValue)
}

fn enum_code<T: Copy + PartialEq>(all: &[T], v: T) -> u8 {
    all.iter().position(|&x| x == v).unwrap_or(0) as u8
}

const KINDS: [WindowKind; 3] = [WindowKind::Normal, WindowKind::Dialog, WindowKind::Utility];
const STATES: [KeyState; 3] = [KeyState::Released, KeyState::Pressed, KeyState::Repeat];

impl Key {
    fn encode(self, w: &mut W<'_>) {
        let (tag, v): (u8, u32) = match self {
            Key::Char(c) => (0, c as u32),
            Key::Enter => (1, 0),
            Key::Escape => (2, 0),
            Key::Backspace => (3, 0),
            Key::Delete => (4, 0),
            Key::Tab => (5, 0),
            Key::Left => (6, 0),
            Key::Right => (7, 0),
            Key::Up => (8, 0),
            Key::Down => (9, 0),
            Key::Home => (10, 0),
            Key::End => (11, 0),
            Key::PageUp => (12, 0),
            Key::PageDown => (13, 0),
            Key::Insert => (14, 0),
            Key::F(n) => (15, n as u32),
            Key::Shift => (16, 0),
            Key::Ctrl => (17, 0),
            Key::Alt => (18, 0),
            Key::AltGr => (19, 0),
            Key::Logo => (20, 0),
            Key::CapsLock => (21, 0),
            Key::Menu => (22, 0),
            Key::PrintScreen => (23, 0),
            Key::Pause => (24, 0),
            Key::VolumeUp => (25, 0),
            Key::VolumeDown => (26, 0),
            Key::Mute => (27, 0),
            Key::Unknown(c) => (28, c as u32),
        };
        w.u8(tag);
        w.u32(v);
    }

    fn decode(r: &mut R<'_>) -> Result<Key, DecodeError> {
        let tag = r.u8()?;
        let v = r.u32()?;
        let plain = [
            Key::Enter,
            Key::Escape,
            Key::Backspace,
            Key::Delete,
            Key::Tab,
            Key::Left,
            Key::Right,
            Key::Up,
            Key::Down,
            Key::Home,
            Key::End,
            Key::PageUp,
            Key::PageDown,
            Key::Insert,
        ];
        let mods = [
            Key::Shift,
            Key::Ctrl,
            Key::Alt,
            Key::AltGr,
            Key::Logo,
            Key::CapsLock,
            Key::Menu,
            Key::PrintScreen,
            Key::Pause,
            Key::VolumeUp,
            Key::VolumeDown,
            Key::Mute,
        ];
        let need_zero = |k: Key| if v == 0 { Ok(k) } else { Err(DecodeError::BadValue) };
        match tag {
            0 => char::from_u32(v).map(Key::Char).ok_or(DecodeError::BadValue),
            1..=14 => need_zero(plain[tag as usize - 1]),
            15 if (1..=24).contains(&v) => Ok(Key::F(v as u8)),
            16..=27 => need_zero(mods[tag as usize - 16]),
            28 if v <= u16::MAX as u32 => Ok(Key::Unknown(v as u16)),
            _ => Err(DecodeError::BadValue),
        }
    }
}

impl Setting {
    fn encode(&self, w: &mut W<'_>) -> Result<(), EncodeError> {
        match self {
            Setting::Dark(v) => {
                w.u8(0);
                w.bool(*v);
            }
            Setting::Layout(v) => {
                w.u8(1);
                w.str(v, MAX_LAYOUT_NAME)?;
            }
            Setting::TzMinutes(v) => {
                w.u8(2);
                w.i32(*v);
            }
            Setting::ReduceMotion(v) => {
                w.u8(3);
                w.bool(*v);
            }
            Setting::Clock24h(v) => {
                w.u8(4);
                w.bool(*v);
            }
            Setting::Scale(v) => {
                w.u8(5);
                w.u16(*v);
            }
            Setting::Resolution { w: width, h } => {
                w.u8(6);
                w.u16(*width);
                w.u16(*h);
            }
            Setting::Rotation(deg) => {
                w.u8(7);
                w.u16(*deg);
            }
        }
        Ok(())
    }

    fn decode(r: &mut R<'_>) -> Result<Setting, DecodeError> {
        Ok(match r.u8()? {
            0 => Setting::Dark(r.bool()?),
            1 => Setting::Layout(r.str(MAX_LAYOUT_NAME)?),
            2 => Setting::TzMinutes(r.i32()?),
            3 => Setting::ReduceMotion(r.bool()?),
            4 => Setting::Clock24h(r.bool()?),
            5 => Setting::Scale(r.u16()?),
            6 => Setting::Resolution { w: r.u16()?, h: r.u16()? },
            7 => Setting::Rotation(r.u16()?),
            _ => return Err(DecodeError::BadValue),
        })
    }
}

fn check_sizes(bytes: &[u8], handles: &[u32]) -> Result<(), DecodeError> {
    if bytes.is_empty() {
        return Err(DecodeError::Empty);
    }
    if bytes.len() > MAX_BYTES || handles.len() > MAX_HANDLES {
        return Err(DecodeError::TooLarge);
    }
    Ok(())
}

fn no_handles(handles: &[u32]) -> Result<(), DecodeError> {
    if handles.is_empty() { Ok(()) } else { Err(DecodeError::HandleCount) }
}

impl Request {
    /// Encodes the message: `bytes` and `handles` are cleared and filled (their capacity is
    /// reused, so a long-lived pair of buffers makes encoding allocation-free).
    pub fn encode(&self, bytes: &mut Vec<u8>, handles: &mut Vec<u32>) -> Result<(), EncodeError> {
        bytes.clear();
        handles.clear();
        let mut w = W(bytes);
        match self {
            Request::Hello { version, app_name, icon } => {
                w.u8(1);
                w.u16(*version);
                w.str(app_name, MAX_NAME)?;
                w.u16(*icon);
            }
            Request::CreateWindow {
                window,
                kind,
                parent,
                flags,
                title,
                width,
                height,
                min_width,
                min_height,
                max_width,
                max_height,
            } => {
                w.u8(2);
                w.u32(*window);
                w.u8(enum_code(&KINDS, *kind));
                w.u32(*parent);
                w.u32(flags.0);
                w.str(title, MAX_TITLE)?;
                for v in [width, height, min_width, min_height, max_width, max_height] {
                    w.u32(*v);
                }
            }
            Request::DestroyWindow { window } => {
                w.u8(3);
                w.u32(*window);
            }
            Request::AttachBuffer { window, buffer, width, height, stride } => {
                w.u8(4);
                w.u32(*window);
                w.u32(*width);
                w.u32(*height);
                w.u32(*stride);
                handles.push(*buffer);
            }
            Request::Commit { window, damage } => {
                w.u8(5);
                w.u32(*window);
                w.u8(damage.len);
                for r in damage.rects() {
                    w.i32(r.x);
                    w.i32(r.y);
                    w.i32(r.w);
                    w.i32(r.h);
                }
            }
            Request::SetTitle { window, title } => {
                w.u8(6);
                w.u32(*window);
                w.str(title, MAX_TITLE)?;
            }
            Request::SetSizeLimits { window, min_width, min_height, max_width, max_height } => {
                w.u8(7);
                w.u32(*window);
                for v in [min_width, min_height, max_width, max_height] {
                    w.u32(*v);
                }
            }
            Request::SetCursor { window, shape } => {
                w.u8(8);
                w.u32(*window);
                w.u8(shape.code());
            }
            Request::Minimize { window } => {
                w.u8(9);
                w.u32(*window);
            }
            Request::SetMaximized { window, on } => {
                w.u8(10);
                w.u32(*window);
                w.bool(*on);
            }
            Request::SetFullscreen { window, on } => {
                w.u8(11);
                w.u32(*window);
                w.bool(*on);
            }
            Request::StartMove { window } => {
                w.u8(12);
                w.u32(*window);
            }
            Request::StartResize { window, edges } => {
                w.u8(13);
                w.u32(*window);
                w.u8(edges.0);
            }
            Request::SetClipboard { text } => {
                w.u8(14);
                w.str(text, MAX_CLIPBOARD)?;
            }
            Request::GetClipboard => w.u8(15),
            Request::GetSettings => w.u8(16),
            Request::SetSetting { setting } => {
                w.u8(17);
                setting.encode(&mut w)?;
            }
            Request::GetFullSettings => w.u8(18),
            Request::SetSize { window, width, height } => {
                w.u8(19);
                w.u32(*window);
                w.u32(*width);
                w.u32(*height);
            }
        }
        Ok(())
    }

    /// Decodes a message. Total: any input gives `Ok` or `Err`, never a panic.
    pub fn decode(bytes: &[u8], handles: &[u32]) -> Result<Request, DecodeError> {
        check_sizes(bytes, handles)?;
        let mut r = R { b: bytes, pos: 1 };
        let op = bytes[0];
        if op != 4 {
            no_handles(handles)?;
        }
        let m = match op {
            1 => Request::Hello { version: r.u16()?, app_name: r.str(MAX_NAME)?, icon: r.u16()? },
            2 => {
                let window = r.u32()?;
                let kind = enum_from(&KINDS, r.u8()?)?;
                let parent = r.u32()?;
                let flags = WindowFlags(r.u32()?);
                let title = r.str(MAX_TITLE)?;
                Request::CreateWindow {
                    window,
                    kind,
                    parent,
                    flags,
                    title,
                    width: r.u32()?,
                    height: r.u32()?,
                    min_width: r.u32()?,
                    min_height: r.u32()?,
                    max_width: r.u32()?,
                    max_height: r.u32()?,
                }
            }
            3 => Request::DestroyWindow { window: r.u32()? },
            4 => {
                if handles.len() != 1 {
                    return Err(DecodeError::HandleCount);
                }
                Request::AttachBuffer {
                    window: r.u32()?,
                    buffer: handles[0],
                    width: r.u32()?,
                    height: r.u32()?,
                    stride: r.u32()?,
                }
            }
            5 => {
                let window = r.u32()?;
                let n = r.u8()? as usize;
                if n > MAX_DAMAGE_RECTS {
                    return Err(DecodeError::TooLong);
                }
                let mut damage = Damage::new();
                for slot in &mut damage.rects[..n] {
                    *slot = Rect::new(r.i32()?, r.i32()?, r.i32()?, r.i32()?);
                }
                damage.len = n as u8;
                Request::Commit { window, damage }
            }
            6 => Request::SetTitle { window: r.u32()?, title: r.str(MAX_TITLE)? },
            7 => Request::SetSizeLimits {
                window: r.u32()?,
                min_width: r.u32()?,
                min_height: r.u32()?,
                max_width: r.u32()?,
                max_height: r.u32()?,
            },
            8 => Request::SetCursor {
                window: r.u32()?,
                shape: CursorShape::from_code(r.u8()?).ok_or(DecodeError::BadValue)?,
            },
            9 => Request::Minimize { window: r.u32()? },
            10 => Request::SetMaximized { window: r.u32()?, on: r.bool()? },
            11 => Request::SetFullscreen { window: r.u32()?, on: r.bool()? },
            12 => Request::StartMove { window: r.u32()? },
            13 => {
                let window = r.u32()?;
                let e = r.u8()?;
                if e & !0x0F != 0 {
                    return Err(DecodeError::BadValue);
                }
                Request::StartResize { window, edges: Edges(e) }
            }
            14 => Request::SetClipboard { text: r.str(MAX_CLIPBOARD)? },
            15 => Request::GetClipboard,
            16 => Request::GetSettings,
            17 => Request::SetSetting { setting: Setting::decode(&mut r)? },
            18 => Request::GetFullSettings,
            19 => Request::SetSize { window: r.u32()?, width: r.u32()?, height: r.u32()? },
            op => return Err(DecodeError::UnknownOpcode(op)),
        };
        r.end()?;
        Ok(m)
    }
}

impl Event {
    /// The window this event is about, if any.
    pub fn window(&self) -> Option<u32> {
        match self {
            Event::Configure { window, .. }
            | Event::PointerEnter { window, .. }
            | Event::PointerLeave { window }
            | Event::PointerMotion { window, .. }
            | Event::PointerButton { window, .. }
            | Event::Scroll { window, .. }
            | Event::Key { window, .. }
            | Event::FocusIn { window }
            | Event::FocusOut { window }
            | Event::CloseRequested { window }
            | Event::FrameDone { window, .. } => Some(*window),
            Event::Error { window, .. } if *window != 0 => Some(*window),
            _ => None,
        }
    }

    /// Encodes the message (no handles are ever sent to clients; `handles` is cleared).
    pub fn encode(&self, bytes: &mut Vec<u8>, handles: &mut Vec<u32>) -> Result<(), EncodeError> {
        bytes.clear();
        handles.clear();
        let mut w = W(bytes);
        match self {
            Event::Welcome { version, screen_width, screen_height, dark } => {
                w.u8(1);
                w.u16(*version);
                w.u32(*screen_width);
                w.u32(*screen_height);
                w.bool(*dark);
            }
            Event::Configure { window, width, height, states } => {
                w.u8(2);
                w.u32(*window);
                w.u32(*width);
                w.u32(*height);
                w.u8(states.0);
            }
            Event::PointerEnter { window, x, y } => {
                w.u8(3);
                w.u32(*window);
                w.i32(*x);
                w.i32(*y);
            }
            Event::PointerLeave { window } => {
                w.u8(4);
                w.u32(*window);
            }
            Event::PointerMotion { window, x, y } => {
                w.u8(5);
                w.u32(*window);
                w.i32(*x);
                w.i32(*y);
            }
            Event::PointerButton { window, x, y, button, pressed, mods } => {
                w.u8(6);
                w.u32(*window);
                w.i32(*x);
                w.i32(*y);
                w.u8(enum_code(&Button::ALL, *button));
                w.bool(*pressed);
                w.u8(mods.0);
            }
            Event::Scroll { window, x, y, dx, dy } => {
                w.u8(7);
                w.u32(*window);
                w.i32(*x);
                w.i32(*y);
                w.i32(*dx);
                w.i32(*dy);
            }
            Event::Key { window, key, mods, state, text } => {
                w.u8(8);
                w.u32(*window);
                key.encode(&mut w);
                w.u8(mods.0);
                w.u8(enum_code(&STATES, *state));
                w.opt_char(*text);
            }
            Event::FocusIn { window } => {
                w.u8(9);
                w.u32(*window);
            }
            Event::FocusOut { window } => {
                w.u8(10);
                w.u32(*window);
            }
            Event::CloseRequested { window } => {
                w.u8(11);
                w.u32(*window);
            }
            Event::FrameDone { window, time_ms } => {
                w.u8(12);
                w.u32(*window);
                w.u64(*time_ms);
            }
            Event::Clipboard { text } => {
                w.u8(13);
                w.str(text, MAX_CLIPBOARD)?;
            }
            Event::ThemeChanged { dark } => {
                w.u8(14);
                w.bool(*dark);
            }
            Event::Error { code, window } => {
                w.u8(15);
                w.u8(enum_code(&ErrorCode::ALL, *code));
                w.u32(*window);
            }
            Event::Settings { settings } => {
                w.u8(16);
                w.bool(settings.dark);
                w.str(&settings.layout, MAX_LAYOUT_NAME)?;
                w.i32(settings.tz_minutes);
                w.bool(settings.reduce_motion);
                w.bool(settings.clock_24h);
            }
            Event::FullSettings { settings } => {
                w.u8(17);
                w.bool(settings.dark);
                w.str(&settings.layout, MAX_LAYOUT_NAME)?;
                w.i32(settings.tz_minutes);
                w.bool(settings.reduce_motion);
                w.bool(settings.clock_24h);
                w.u16(settings.scale);
                w.u16(settings.resolution.width);
                w.u16(settings.resolution.height);
                w.u16(settings.boot_resolution.width);
                w.u16(settings.boot_resolution.height);
                w.bool(settings.fixed_resolution);
                w.u16(settings.rotation);
            }
        }
        Ok(())
    }

    /// Decodes a message. Total: any input gives `Ok` or `Err`, never a panic.
    pub fn decode(bytes: &[u8], handles: &[u32]) -> Result<Event, DecodeError> {
        check_sizes(bytes, handles)?;
        no_handles(handles)?;
        let mut r = R { b: bytes, pos: 1 };
        let m = match bytes[0] {
            1 => Event::Welcome {
                version: r.u16()?,
                screen_width: r.u32()?,
                screen_height: r.u32()?,
                dark: r.bool()?,
            },
            2 => Event::Configure {
                window: r.u32()?,
                width: r.u32()?,
                height: r.u32()?,
                states: WindowStates(r.u8()?),
            },
            3 => Event::PointerEnter { window: r.u32()?, x: r.i32()?, y: r.i32()? },
            4 => Event::PointerLeave { window: r.u32()? },
            5 => Event::PointerMotion { window: r.u32()?, x: r.i32()?, y: r.i32()? },
            6 => Event::PointerButton {
                window: r.u32()?,
                x: r.i32()?,
                y: r.i32()?,
                button: enum_from(&Button::ALL, r.u8()?)?,
                pressed: r.bool()?,
                mods: Modifiers(r.u8()?),
            },
            7 => Event::Scroll { window: r.u32()?, x: r.i32()?, y: r.i32()?, dx: r.i32()?, dy: r.i32()? },
            8 => Event::Key {
                window: r.u32()?,
                key: Key::decode(&mut r)?,
                mods: Modifiers(r.u8()?),
                state: enum_from(&STATES, r.u8()?)?,
                text: r.opt_char()?,
            },
            9 => Event::FocusIn { window: r.u32()? },
            10 => Event::FocusOut { window: r.u32()? },
            11 => Event::CloseRequested { window: r.u32()? },
            12 => Event::FrameDone { window: r.u32()?, time_ms: r.u64()? },
            13 => Event::Clipboard { text: r.str(MAX_CLIPBOARD)? },
            14 => Event::ThemeChanged { dark: r.bool()? },
            15 => Event::Error { code: enum_from(&ErrorCode::ALL, r.u8()?)?, window: r.u32()? },
            16 => Event::Settings {
                settings: Settings {
                    dark: r.bool()?,
                    layout: r.str(MAX_LAYOUT_NAME)?,
                    tz_minutes: r.i32()?,
                    reduce_motion: r.bool()?,
                    clock_24h: r.bool()?,
                    ..Settings::default()
                },
            },
            17 => Event::FullSettings {
                settings: Settings {
                    dark: r.bool()?,
                    layout: r.str(MAX_LAYOUT_NAME)?,
                    tz_minutes: r.i32()?,
                    reduce_motion: r.bool()?,
                    clock_24h: r.bool()?,
                    scale: r.u16()?,
                    resolution: Resolution::new(r.u16()?, r.u16()?),
                    boot_resolution: Resolution::new(r.u16()?, r.u16()?),
                    fixed_resolution: r.bool()?,
                    rotation: r.u16()?,
                },
            },
            op => return Err(DecodeError::UnknownOpcode(op)),
        };
        r.end()?;
        Ok(m)
    }
}

#[cfg(test)]
mod tests;
