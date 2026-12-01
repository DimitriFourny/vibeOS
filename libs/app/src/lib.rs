//! # vibe-app — writing a vibeOS GUI app
//!
//! The glue between a program and the desktop: it connects to the compositor, creates the
//! window and its shared pixel buffer, translates the compositor protocol ([`vibe_proto`])
//! to toolkit events ([`vibe_ui`]) and back, and runs a single-threaded event loop that
//! sleeps until something happens. An app is a `vibe_ui::App` plus one call to [`run`].
//!
//! ## Recipe
//!
//! 1. `cargo new --vcs none user/hello`, then `user/hello/Cargo.toml`:
//!    ```toml
//!    [package]
//!    name = "hello"
//!    version.workspace = true
//!    edition.workspace = true
//!
//!    [[bin]]
//!    name = "hello"
//!    test = false
//!    bench = false
//!
//!    [dependencies]
//!    vibe-rt = { workspace = true }
//!    vibe-ui = { workspace = true }
//!    vibe-app = { workspace = true }
//!    ```
//! 2. `user/hello/src/main.rs` — a complete app (a counter with a clock that ticks every
//!    second through an extra event source):
//!    ```ignore
//!    #![no_std]
//!    #![no_main]
//!    extern crate alloc;
//!    use alloc::format;
//!    use vibe_app::{Context, WindowOptions};
//!    use vibe_ui::*;
//!
//!    vibe_rt::entry!(main);
//!
//!    #[derive(Clone)]
//!    enum Msg { Add, Second, Quit }
//!
//!    struct Hello { count: u32, label: WidgetId, clock: WidgetId, cx: Context<Msg> }
//!
//!    impl Hello {
//!        fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> Hello {
//!            let mut h = Hello { count: 0, label: WidgetId::NONE, clock: WidgetId::NONE, cx: cx.clone() };
//!            ui.build(|b| {
//!                b.column().fill().padding(20).spacing(12).children(|b| {
//!                    b.title("Hello, vibeOS");
//!                    b.label("Clicked 0 times").bind(&mut h.label);
//!                    b.caption("up 0 s").bind(&mut h.clock);
//!                    b.row().spacing(8).children(|b| {
//!                        b.spacer();
//!                        b.button("Quit").on_click(Msg::Quit);
//!                        b.button("Add one").primary().default_button().on_click(Msg::Add);
//!                    });
//!                });
//!            });
//!            cx.every(1000, Msg::Second);
//!            h
//!        }
//!    }
//!
//!    impl App for Hello {
//!        type Msg = Msg;
//!        fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
//!            match msg {
//!                Msg::Add => {
//!                    self.count += 1;
//!                    ui.set_text(self.label, &format!("Clicked {} times", self.count));
//!                }
//!                Msg::Second => {
//!                    let s = vibe_rt::time::Instant::now().as_nanos() / 1_000_000_000;
//!                    ui.set_text(self.clock, &format!("up {s} s"));
//!                }
//!                Msg::Quit => self.cx.quit(0),
//!            }
//!        }
//!    }
//!
//!    fn main() -> i32 {
//!        vibe_app::run(WindowOptions::new("Hello", 360, 180).app("Hello", Icon::Star), Hello::new)
//!    }
//!    ```
//! 3. Add one line to `assets/etc/apps.conf` (`Hello, star, /bin/hello`) so the launcher
//!    offers it. `cargo xtask run`, open the launcher, type "hel", Enter.
//!
//! Every crate under `user/` is built and installed as `/bin/<name>`; files under `assets/`
//! are packed into the system image at the same path. Icon names for `apps.conf` are
//! [`vibe_ui::Icon::name`] (`folder`, `file`, `file-text`, `image`, `terminal`, `settings`,
//! `search`, `info`, `warning`, `cpu`, `memory`, `clock`, `power`, `wifi`, `network`, `volume`, `grid`,
//! `edit`, `copy`, `star`, `sun`, `moon`, `download`, `upload`, `lock`, `user`, `eye`,
//! `calculator`, `note`, `home`, `trash`, `refresh`, `play`, ...).
//!
//! ## The event loop ([`run`])
//!
//! One `wait_many` over the compositor channel, one timer (the toolkit's next deadline —
//! animations, caret blink, `ui.after` — and the app's [`Context::every`] timers) and the
//! app's watched handles. Each wake-up: compositor events → `ui.dispatch` → `update`; a
//! resize reallocates the buffer (or reuses it while it fits) and sends `Resize`; due timers
//! and fired sources become messages for `update`; the toolkit's requests are performed
//! (title, cursor, clipboard, close); if something changed, the window is not minimized and
//! the previous frame is on screen (`FrameDone`), `ui.paint` draws only the damage into the
//! shared buffer and the damage is committed. An idle app is blocked in `wait_many` with no
//! timer armed: zero CPU.
//!
//! ## Extra event sources
//!
//! A terminal waits on its shell's channel, a system monitor on a periodic timer, a launcher
//! on its children: all in the same loop, through the [`Context`] given to `build` (clone
//! it into the app to use it from `update`):
//!
//! ```ignore
//! // A channel: level-triggered, so `update` must read what is there.
//! cx.watch(&shell_channel, signals::READABLE | signals::PEER_CLOSED, |obs| Msg::Shell(obs))?;
//! // A child process: fires once.
//! cx.watch_once(&child, signals::TERMINATED, move |_| Msg::Exited(pid))?;
//! // A periodic tick (missed periods are skipped, not replayed).
//! let id = cx.every(1000, Msg::Sample);
//! cx.cancel(id);
//! ```
//!
//! Data that changes faster than the screen (a terminal fed by a busy program) is drawn in
//! the message of [`Context::request_frame`]: delivered once right before the next frame
//! that can be shown, never while minimized. [`Context::on_theme_change`] reports light/dark
//! switches for what the app draws itself.
//!
//! ## Desktop settings
//!
//! [`Context::watch_settings`] subscribes to the desktop [`Settings`] (theme, keyboard layout,
//! time zone, reduce motion, 12/24-hour clock, UI scale, resolution): a message on the first
//! answer and after every change. [`Context::set_setting`] changes one ([`Setting`]); the compositor validates,
//! applies and persists it. The toolkit theme follows the desktop by itself either way.
//!
//! ```ignore
//! #[derive(Clone)]
//! enum Msg { Settings(Settings), Dark(bool) }
//! // in build:
//! cx.watch_settings(|s| Msg::Settings(s.clone()));
//! b.switch(false).on_toggle(Msg::Dark).bind(&mut app.dark);
//! // in update:
//! Msg::Settings(s) => ui.set_checked(self.dark, s.dark),
//! Msg::Dark(on) => self.cx.set_setting(Setting::Dark(on)),
//! ```
//!
//! ## UI scale
//!
//! [`run`] learns the desktop's UI scale before it creates the window and follows changes
//! live. Window sizes in [`WindowOptions`] (initial, min, max) are **logical units**, like
//! every size given to the `vibe_ui` builder (`width`, `padding`, `spacing`, icon sizes,
//! columns): the toolkit and `run` multiply them by the scale, so an app written for 100 %
//! needs no change. What stays physical: the window and canvas sizes the app is told
//! (`ui.size()`, `CanvasEvent::Resized`), pointer positions and anything the app measures
//! itself (text widths). A canvas paints with `d.px(..)` / `d.theme` (fonts and icon sizes
//! already scaled) and redraws on `CanvasEvent::Resized`, which also comes after a scale
//! change; `ui.scale()` / [`Context::scale`] give the current scale.
//!
//! ## Dialogs
//!
//! [`dialogs`] has the standard file chooser (open / save, places, type-ahead, filters, new
//! folder, overwrite confirmation) and a message box (title, text, up to three buttons),
//! shown in the app's window and answered with one of the app's own messages:
//!
//! ```ignore
//! // impl From<DialogMsg> for Msg { fn from(m) -> Msg { Msg::Dialog(m) } } — once
//! Msg::Dialog(m) => self.dialogs.update(ui, m),
//! Msg::Open => self.dialogs.file(ui, FileDialog::open().filter("Text", &["txt"]), Msg::Opened),
//! Msg::Opened(Some(path)) => self.load(&path),
//! ```
//!
//! ## Measuring
//!
//! Boot with `appperf` on the kernel command line: every app's loop then logs, every 2 s
//! while it paints, the paint+commit time per frame and the input-to-commit latency of the
//! frames that showed the result of input (key, pointer, wheel).
//!
//! ## Lower level
//!
//! [`Connection`] + [`Window`] are the same machinery without the toolkit, for programs that
//! draw every pixel themselves (games, image viewers, the terminal's grid): see the
//! [`conn`] module for a complete loop. [`fonts`] and [`theme`] give the shared fonts
//! (mapped zero-copy from `/fonts`, parsed once per process) and the desktop look.
//!
//! ## Behaviour worth knowing
//!
//! * The window's pixels are a `Vmo` shared read-only with the compositor; it copies the
//!   committed damage into its own copy, so the app may draw again after `FrameDone`.
//! * When the compositor dies (init restarts it), apps see their channel close and [`run`]
//!   returns [`EXIT_DISCONNECTED`]: windows do not survive a compositor restart.
//! * `run` prints `<app>: window shown at <t> ms` when the first frame is on screen.
//! * With `appperf` on the kernel command line, `run` logs paint+commit times every 2 s
//!   while frames are drawn (`<app>: perf N frames, paint+commit avg .. us max .. us`).

#![no_std]

extern crate alloc;

pub mod conn;
mod context;
pub mod convert;
pub mod dialogs;
pub mod format;
mod run;

pub use conn::{Connection, Window, WindowOptions};
pub use context::{Context, MAX_WATCHES, SourceId};
pub use run::{EXIT_DISCONNECTED, run};
pub use vibe_proto::{Event, Request, Resolution, Setting, Settings, WindowKind, WindowStates};

use vibe_rt::sync::Once;
use vibe_rt::{Error, Result};
use vibe_ui::{Font, Fonts, Theme};

/// Maps and parses a font file once for the life of the process (zero-copy from the system
/// image). For extra fonts beyond [`fonts`] (e.g. `/fonts/SourceCodePro-Bold.ttf`).
pub fn load_font(path: &str) -> Result<&'static Font<'static>> {
    let bytes = vibe_rt::fs::map_static(path)?;
    vibe_ui::leak_font(bytes).ok_or(Error::DECODE)
}

static FONTS: Once<Option<Fonts>> = Once::new();

/// The desktop fonts (Lato Regular / Light, Source Code Pro), loaded on first use and shared
/// by every window of the process.
pub fn fonts() -> Result<Fonts> {
    let f = FONTS.get_or_init(|| {
        Some(Fonts {
            ui: load_font("/fonts/Lato-Regular.ttf").ok()?,
            light: load_font("/fonts/Lato-Light.ttf").ok()?,
            mono: load_font("/fonts/SourceCodePro-Regular.ttf").ok()?,
        })
    });
    f.ok_or(Error::NOT_FOUND)
}

/// The desktop's light or dark toolkit theme.
pub fn theme(fonts: Fonts, dark: bool) -> Theme {
    if dark {
        Theme::dark(fonts)
    } else {
        Theme::light(fonts)
    }
}
