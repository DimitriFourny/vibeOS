//! Input events fed in by the host, and requests the host drains out.
//!
//! These are the only types the OS glue has to translate to and from: it converts compositor
//! messages into [`Event`]s, calls [`Ui::handle_event`](crate::Ui::handle_event), and performs
//! the [`Request`]s returned by [`Ui::take_requests`](crate::Ui::take_requests).

use alloc::string::String;

use vibe_gfx::{Point, Size};

/// A logical key (layout already applied by the host).
///
/// Printable keys arrive as [`Key::Char`] in [`Event::KeyDown`] (lower-case, for shortcuts such
/// as Ctrl+C) **and**, when they produce text, as a separate [`Event::Text`]. Widgets insert
/// text only from `Event::Text`, so the host should not send `Text` while Ctrl or Logo is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// A printable key, lower-case (`' '` for the space bar).
    Char(char),
    /// Return / Enter.
    Enter,
    /// Escape.
    Escape,
    /// Backspace (delete backwards).
    Backspace,
    /// Delete (delete forwards).
    Delete,
    /// Tab (focus traversal; Shift+Tab goes backwards).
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
    /// Function key `F1`..=`F12` (the number is 1..=12).
    F(u8),
}

/// Modifier keys held during a key or pointer event.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers {
    /// Shift.
    pub shift: bool,
    /// Control — the shortcut modifier on vibeOS (Ctrl+C, Ctrl+A, ...).
    pub ctrl: bool,
    /// Alt / Option.
    pub alt: bool,
    /// The "logo" (super) key.
    pub logo: bool,
}

impl Modifiers {
    /// No modifier held.
    pub const NONE: Modifiers = Modifiers { shift: false, ctrl: false, alt: false, logo: false };
    /// Shift only.
    pub const SHIFT: Modifiers = Modifiers { shift: true, ctrl: false, alt: false, logo: false };
    /// Ctrl only.
    pub const CTRL: Modifiers = Modifiers { shift: false, ctrl: true, alt: false, logo: false };
    /// Ctrl + Shift.
    pub const CTRL_SHIFT: Modifiers = Modifiers { shift: true, ctrl: true, alt: false, logo: false };
    /// Alt only.
    pub const ALT: Modifiers = Modifiers { shift: false, ctrl: false, alt: true, logo: false };

    /// True if Ctrl or Alt is held: the modifier that makes arrows and Backspace work on
    /// whole words.
    pub fn word(&self) -> bool {
        self.ctrl || self.alt
    }
}

/// A pointer button.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    /// Primary button.
    Left,
    /// Secondary button (context menus).
    Right,
    /// Middle button / wheel click.
    Middle,
}

/// An input or window event, in window-content coordinates (pixels, origin at the top-left of
/// the content area).
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    /// The pointer moved (with or without buttons held).
    PointerMove(Point),
    /// A button was pressed. Double clicks are detected by the toolkit (two presses within
    /// 400 ms and 4 px), so the host just forwards every press.
    PointerDown {
        /// Position.
        pos: Point,
        /// Which button.
        button: MouseButton,
        /// Modifiers held.
        mods: Modifiers,
    },
    /// A button was released.
    PointerUp {
        /// Position.
        pos: Point,
        /// Which button.
        button: MouseButton,
    },
    /// Wheel / touchpad scroll, in pixels. Positive `dy` scrolls the content down (towards the
    /// end), positive `dx` towards the right. A wheel notch is typically 48 px.
    Scroll {
        /// Pointer position.
        pos: Point,
        /// Horizontal delta.
        dx: i32,
        /// Vertical delta.
        dy: i32,
    },
    /// The pointer entered the window.
    PointerEnter(Point),
    /// The pointer left the window.
    PointerLeave,
    /// A key was pressed (auto-repeat sends more `KeyDown`s).
    KeyDown {
        /// The key.
        key: Key,
        /// Modifiers held.
        mods: Modifiers,
    },
    /// A key was released.
    KeyUp {
        /// The key.
        key: Key,
        /// Modifiers held.
        mods: Modifiers,
    },
    /// Text input (one character), already processed by the keyboard layout.
    Text(char),
    /// Clipboard contents, delivered by the host in reply to [`Request::GetClipboard`].
    Paste(String),
    /// The window gained keyboard focus.
    FocusGained,
    /// The window lost keyboard focus.
    FocusLost,
    /// The content area was resized. The next [`Ui::paint`](crate::Ui::paint) repaints
    /// everything into the (new) canvas.
    Resize(Size),
    /// The user asked to close the window (compositor close button).
    CloseRequested,
    /// A timer wake-up the host scheduled from [`Ui::next_deadline`](crate::Ui::next_deadline).
    /// Carries nothing: the current time is passed to `handle_event` with every event.
    Tick,
}

/// The mouse cursor shape the window wants (sent as [`Request::SetCursor`] when it changes).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CursorShape {
    /// The normal arrow.
    #[default]
    Default,
    /// A pointing hand (links).
    Pointer,
    /// Text I-beam.
    Text,
    /// Horizontal resize.
    ResizeH,
    /// Vertical resize.
    ResizeV,
    /// Crosshair (canvases, games).
    Crosshair,
    /// Action not allowed.
    NotAllowed,
    /// Busy / working.
    Busy,
    /// No cursor at all.
    Hidden,
}

/// Something only the OS can do, queued by the toolkit for the host to perform.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    /// Set the window title.
    SetTitle(String),
    /// Close the window (the app is done with it).
    Close,
    /// Change the cursor shape while it is over this window.
    SetCursor(CursorShape),
    /// Put text on the clipboard.
    SetClipboard(String),
    /// Read the clipboard; the host answers with [`Event::Paste`].
    GetClipboard,
}
