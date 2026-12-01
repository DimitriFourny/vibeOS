//! [`Context`]: the app's handle on its event loop — extra event sources (kernel handles,
//! periodic timers), window state, quitting.

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;
use core::cell::RefCell;

use vibe_gfx::Size;
use vibe_proto::{Request, Setting, Settings};
use vibe_rt::abi::{WaitItem, limits};
use vibe_rt::handle::AsHandle;
use vibe_rt::{Error, Result};

/// Identifies a registered source (for [`Context::cancel`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SourceId(u32);

/// Handles one loop iteration can wait on besides the compositor channel and the timer.
pub const MAX_WATCHES: usize = limits::WAIT_MANY_MAX - 2;

struct Watch<M> {
    id: SourceId,
    handle: u32,
    signals: u32,
    once: bool,
    f: Box<dyn FnMut(u32) -> M>,
}

struct Every<M> {
    id: SourceId,
    period: u64,
    next: u64,
    msg: M,
    /// Paused while the window is minimized ([`Context::every_visible`]).
    visible_only: bool,
}

type SettingsFn<M> = Box<dyn FnMut(&Settings) -> M>;

pub(crate) struct Inner<M> {
    next_id: u32,
    watches: Vec<Watch<M>>,
    timers: Vec<Every<M>>,
    pub(crate) now: u64,
    pub(crate) visible: bool,
    pub(crate) focused: bool,
    pub(crate) dark: bool,
    pub(crate) screen: Size,
    pub(crate) scale: vibe_ui::Scale,
    /// The protocol id of the app's window (set by `run`).
    pub(crate) window: u32,
    pub(crate) quit: Option<i32>,
    /// Message for the next frame ([`Context::request_frame`]).
    frame: Option<M>,
    theme_cb: Option<Box<dyn FnMut(bool) -> M>>,
    /// Desktop settings, once the compositor sent them (after `watch_settings`).
    pub(crate) settings: Option<Settings>,
    pub(crate) on_settings: Option<SettingsFn<M>>,
    pub(crate) on_visibility: Option<Box<dyn FnMut(bool) -> M>>,
    /// Requests for the compositor, sent by the loop.
    pub(crate) outbox: Vec<Request>,
}

/// The app's handle on its event loop, given to the `build` closure of [`crate::run`].
/// Cheap to clone: keep a copy in the app struct to register sources from `update`.
///
/// **Extra event sources** turn readiness of any kernel handle into an app message, in the
/// same loop as input (no threads):
/// * [`Context::watch`]: whenever `handle` asserts one of `signals`, `f(observed)` is sent to
///   `update`. Level-triggered: consume the readiness in `update` (read the channel, ...) or
///   it fires again on the next iteration.
/// * [`Context::watch_once`]: the same, removed after it fired (process `TERMINATED`, a
///   one-shot timer object).
/// * [`Context::every`]: a periodic message (`period_ms`, first one after one period).
///
/// The app must keep a watched handle open until it cancels the watch; a watch whose handle
/// was closed is dropped (with a log line) the first time the wait reports it.
pub struct Context<M> {
    pub(crate) inner: Rc<RefCell<Inner<M>>>,
}

impl<M> Clone for Context<M> {
    fn clone(&self) -> Self {
        Context {
            inner: self.inner.clone(),
        }
    }
}

impl<M: Clone + 'static> Context<M> {
    pub(crate) fn new(dark: bool, screen: Size, now: u64) -> Context<M> {
        Context {
            inner: Rc::new(RefCell::new(Inner {
                next_id: 1,
                watches: Vec::new(),
                timers: Vec::new(),
                now,
                visible: true,
                focused: false,
                dark,
                screen,
                scale: vibe_ui::Scale::ONE,
                window: 0,
                quit: None,
                frame: None,
                theme_cb: None,
                settings: None,
                on_settings: None,
                on_visibility: None,
                outbox: Vec::new(),
            })),
        }
    }

    fn add_watch(
        &self,
        h: u32,
        signals: u32,
        once: bool,
        f: Box<dyn FnMut(u32) -> M>,
    ) -> Result<SourceId> {
        let mut i = self.inner.borrow_mut();
        if i.watches.len() >= MAX_WATCHES {
            return Err(Error::LIMIT);
        }
        let id = SourceId(i.next_id);
        i.next_id = i.next_id.wrapping_add(1).max(1);
        i.watches.push(Watch {
            id,
            handle: h,
            signals,
            once,
            f,
        });
        Ok(id)
    }

    /// Sends `f(observed signals)` to `update` whenever `h` asserts any of `signals` (e.g.
    /// `signals::READABLE | signals::PEER_CLOSED` on a channel). `Err(LIMIT)` beyond
    /// [`MAX_WATCHES`].
    pub fn watch(
        &self,
        h: &impl AsHandle,
        signals: u32,
        f: impl FnMut(u32) -> M + 'static,
    ) -> Result<SourceId> {
        self.add_watch(h.raw(), signals, false, Box::new(f))
    }

    /// Like [`Context::watch`], but fires once (e.g. `signals::TERMINATED` of a child).
    pub fn watch_once(
        &self,
        h: &impl AsHandle,
        signals: u32,
        f: impl FnMut(u32) -> M + 'static,
    ) -> Result<SourceId> {
        self.add_watch(h.raw(), signals, true, Box::new(f))
    }

    /// Sends `msg` every `period_ms` milliseconds (at least 1), starting one period from now.
    /// Keeps running while the window is minimized: check [`Context::visible`] to skip work.
    pub fn every(&self, period_ms: u64, msg: M) -> SourceId {
        self.add_every(period_ms, msg, false)
    }

    /// Like [`Context::every`], but paused while the window is minimized: no wake-ups at all
    /// while hidden; on restore the message is sent right away and the period starts again.
    /// For work that only feeds the display (a system monitor's sampling).
    pub fn every_visible(&self, period_ms: u64, msg: M) -> SourceId {
        self.add_every(period_ms, msg, true)
    }

    fn add_every(&self, period_ms: u64, msg: M, visible_only: bool) -> SourceId {
        let mut i = self.inner.borrow_mut();
        let id = SourceId(i.next_id);
        i.next_id = i.next_id.wrapping_add(1).max(1);
        let period = period_ms.max(1);
        let next = i.now + period;
        i.timers.push(Every {
            id,
            period,
            next,
            msg,
            visible_only,
        });
        id
    }

    /// Removes a source (no effect if it is already gone).
    pub fn cancel(&self, id: SourceId) {
        let mut i = self.inner.borrow_mut();
        i.watches.retain(|w| w.id != id);
        i.timers.retain(|t| t.id != id);
    }

    /// False while the window is minimized.
    pub fn visible(&self) -> bool {
        self.inner.borrow().visible
    }

    /// True while the window has keyboard focus.
    pub fn focused(&self) -> bool {
        self.inner.borrow().focused
    }

    /// True when the desktop uses the dark theme (the toolkit theme follows automatically).
    pub fn dark(&self) -> bool {
        self.inner.borrow().dark
    }

    /// Subscribes to the desktop settings (theme, keyboard layout, time zone, reduce motion,
    /// clock format): `f(&settings)` is sent to `update` as soon as the compositor answers,
    /// then after every change, whoever made it. Calling it again replaces `f`.
    ///
    /// ```ignore
    /// cx.watch_settings(|s| Msg::Settings(s.clone()));
    /// // later, from update:
    /// cx.set_setting(Setting::Dark(true)); // applied by the compositor, then Msg::Settings
    /// ```
    pub fn watch_settings(&self, f: impl FnMut(&Settings) -> M + 'static) {
        let mut i = self.inner.borrow_mut();
        if i.on_settings.is_none() {
            // `run` is subscribed already; asking again brings the first message.
            i.outbox.push(Request::GetFullSettings);
        }
        i.on_settings = Some(Box::new(f));
    }

    /// The desktop settings last reported by the compositor (`None` before
    /// [`Context::watch_settings`] got its first answer).
    pub fn settings(&self) -> Option<Settings> {
        self.inner.borrow().settings.clone()
    }

    /// Asks the compositor to change a desktop setting. It validates the value, applies it to
    /// the whole desktop at once, saves it in the preferences file and reports the new
    /// settings to every subscriber (an invalid value is logged as a compositor error).
    pub fn set_setting(&self, s: Setting) {
        self.inner.borrow_mut().outbox.push(Request::SetSetting { setting: s });
    }

    /// Sends `f(visible)` to `update` when the window is minimized (`false`) or restored
    /// (`true`): e.g. to stop a periodic timer while nobody can see its effect.
    pub fn on_visibility(&self, f: impl FnMut(bool) -> M + 'static) {
        self.inner.borrow_mut().on_visibility = Some(Box::new(f));
    }

    /// Screen size in pixels.
    pub fn screen_size(&self) -> Size {
        self.inner.borrow().screen
    }

    /// Asks the compositor to resize the window's content to `size` **pixels** (clamped to
    /// its limits and the screen; ignored while maximized, tiled or fullscreen). The new size
    /// arrives as usual (`Event::Resize`, canvas `Resized`). For apps whose natural size is a
    /// whole number of something, like a terminal's character grid after a scale change.
    pub fn request_size(&self, size: Size) {
        let mut i = self.inner.borrow_mut();
        let window = i.window;
        i.outbox.push(Request::SetSize {
            window,
            width: size.w.max(1) as u32,
            height: size.h.max(1) as u32,
        });
    }

    /// The desktop's UI scale (the toolkit follows it by itself; `ui.scale()` is the same).
    pub fn scale(&self) -> vibe_ui::Scale {
        self.inner.borrow().scale
    }

    /// Monotonic time of the current loop iteration, in ms (the `now` the toolkit sees).
    pub fn now_ms(&self) -> u64 {
        self.inner.borrow().now
    }

    /// Ends the event loop after the current message: the window closes and [`crate::run`]
    /// returns `code`.
    pub fn quit(&self, code: i32) {
        self.inner.borrow_mut().quit = Some(code);
    }

    /// Sends `msg` to `update` right before the next frame is painted — once, when the
    /// window is visible and its previous frame is on screen; a later request before that
    /// replaces it. Draw a canvas there to paint at most once per displayed frame however
    /// often the data behind it changes (a terminal under a flood of output), and not at
    /// all while minimized.
    pub fn request_frame(&self, msg: M) {
        self.inner.borrow_mut().frame = Some(msg);
    }

    /// True while a [`Context::request_frame`] message waits for its frame.
    pub fn frame_requested(&self) -> bool {
        self.inner.borrow().frame.is_some()
    }

    /// Sends `f(dark)` to `update` whenever the desktop switches between light and dark (the
    /// toolkit theme already follows; this is for what the app draws itself).
    pub fn on_theme_change(&self, f: impl FnMut(bool) -> M + 'static) {
        self.inner.borrow_mut().theme_cb = Some(Box::new(f));
    }

    // ---- loop side ---------------------------------------------------------------------

    pub(crate) fn take_frame(&self) -> Option<M> {
        self.inner.borrow_mut().frame.take()
    }

    /// The app's message for a theme switch, if it asked for one.
    pub(crate) fn theme_changed(&self, dark: bool) -> Option<M> {
        let mut cb = self.inner.borrow_mut().theme_cb.take()?;
        let m = cb(dark);
        self.inner.borrow_mut().theme_cb.get_or_insert(cb);
        Some(m)
    }

    /// Earliest periodic deadline.
    pub(crate) fn next_deadline(&self) -> Option<u64> {
        let i = self.inner.borrow();
        let visible = i.visible;
        i.timers
            .iter()
            .filter(|t| visible || !t.visible_only)
            .map(|t| t.next)
            .min()
    }

    /// Records the window's visibility; on restore, [`Context::every_visible`] timers are
    /// due at once.
    pub(crate) fn set_visible(&self, visible: bool, now: u64) {
        let mut i = self.inner.borrow_mut();
        if visible && !i.visible {
            for t in i.timers.iter_mut().filter(|t| t.visible_only) {
                t.next = now;
            }
        }
        i.visible = visible;
    }

    /// Messages of the periodic timers due at `now` (re-armed on the period grid; missed
    /// periods are skipped, not replayed).
    pub(crate) fn due(&self, now: u64, out: &mut Vec<M>) {
        let mut i = self.inner.borrow_mut();
        let visible = i.visible;
        for t in &mut i.timers {
            if t.next <= now && (visible || !t.visible_only) {
                out.push(t.msg.clone());
                let behind = (now - t.next) / t.period + 1;
                t.next += behind * t.period;
            }
        }
    }

    /// Appends the watched handles to `items`.
    pub(crate) fn wait_items(&self, items: &mut Vec<WaitItem>) {
        for w in &self.inner.borrow().watches {
            items.push(WaitItem {
                handle: w.handle,
                signals: w.signals,
                ..Default::default()
            });
        }
    }

    /// Messages for the watches whose items (in [`Context::wait_items`] order) fired. The
    /// closures run without the context borrowed, so they may use it.
    pub(crate) fn fired(&self, items: &[WaitItem], out: &mut Vec<M>) {
        let mut ws = core::mem::take(&mut self.inner.borrow_mut().watches);
        let mut k = 0;
        for it in items {
            if k >= ws.len() {
                break;
            }
            let obs = it.observed & ws[k].signals;
            if obs != 0 {
                out.push((ws[k].f)(obs));
                if ws[k].once {
                    ws.remove(k);
                    continue;
                }
            }
            k += 1;
        }
        let mut i = self.inner.borrow_mut();
        let added = core::mem::take(&mut i.watches);
        ws.extend(added);
        i.watches = ws;
    }

    /// Drops watches whose handle is no longer valid (after `wait_many` failed).
    pub(crate) fn prune(&self) {
        let mut i = self.inner.borrow_mut();
        i.watches.retain(|w| {
            let mut it = [WaitItem { handle: w.handle, signals: w.signals, ..Default::default() }];
            let ok = !matches!(vibe_rt::handle::wait_many(&mut it, Some(vibe_rt::time::Instant::from_nanos(0))), Err(e) if e != Error::TIMED_OUT);
            if !ok {
                vibe_rt::println!("vibe-app: dropping a watch on closed handle {}", w.handle);
            }
            ok
        });
    }
}
