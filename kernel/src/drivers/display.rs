//! The primary display, as the kernel sees it (userspace reaches it through the `Display`
//! object in `object::display`).
//!
//! * [`get`] — the display, if any (headless boots have none: callers must cope with `None`).
//! * [`DisplayDevice::mode`] / [`DisplayDevice::framebuffer`] — mode info and the scanout
//!   framebuffer, a physically contiguous run of pages ([`Framebuffer::phys_base`],
//!   [`Framebuffer::page_count`]) that can be mapped into the compositor as a shared memory
//!   object, and is reachable from the kernel through the direct map ([`Framebuffer::as_ptr`]).
//! * [`DisplayDevice::present`] — push damage rectangles to the screen. Returns once the
//!   commands are queued (it only waits if two earlier presents are still in flight); completion
//!   is reported by [`DisplayDevice::presented_seq`] and the observer.
//! * Hardware cursor: [`DisplayDevice::set_cursor`] (64x64 ARGB image + hotspot),
//!   [`DisplayDevice::move_cursor`] (no recomposition, no wait).
//!
//! Pixels are `u32` `0xAARRGGBB` (little-endian B,G,R,A bytes). The scanout ignores alpha.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::mm::PhysAddr;
use crate::mm::frame::{PAGE_SIZE, PhysPages};
use crate::sync::Once;

pub use super::observer::Observer;

/// A rectangle in pixels (`x`,`y` top-left; `w`,`h` size).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    pub const fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    pub const fn right(&self) -> u32 {
        self.x.saturating_add(self.w)
    }

    pub const fn bottom(&self) -> u32 {
        self.y.saturating_add(self.h)
    }

    /// Intersection with `[0, width) x [0, height)`; `None` if empty.
    pub fn clip(&self, width: u32, height: u32) -> Option<Rect> {
        let r = self.right().min(width);
        let b = self.bottom().min(height);
        (self.x < r && self.y < b).then(|| Rect::new(self.x, self.y, r - self.x, b - self.y))
    }

    /// Smallest rectangle containing both (an empty side is ignored).
    pub fn union(&self, o: &Rect) -> Rect {
        if self.is_empty() {
            return *o;
        }
        if o.is_empty() {
            return *self;
        }
        let x = self.x.min(o.x);
        let y = self.y.min(o.y);
        Rect::new(
            x,
            y,
            self.right().max(o.right()) - x,
            self.bottom().max(o.bottom()) - y,
        )
    }

    pub const fn area(&self) -> u64 {
        self.w as u64 * self.h as u64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// `u32` `0xXXRRGGBB` little-endian (memory: B, G, R, X). virtio-gpu `B8G8R8X8_UNORM`.
    Xrgb8888,
    /// `u32` `0xAARRGGBB` premultiplied (memory: B, G, R, A). virtio-gpu `B8G8R8A8_UNORM`.
    Argb8888,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeInfo {
    pub width: u32,
    pub height: u32,
    /// Bytes per row.
    pub stride: u32,
    pub format: PixelFormat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayError {
    InvalidArgument,
    NoMemory,
    /// The device rejected a command.
    Device,
}

/// Cursor images are `CURSOR_SIZE x CURSOR_SIZE` `0xAARRGGBB` premultiplied pixels.
pub const CURSOR_SIZE: u32 = 64;

/// A scanout framebuffer: physically contiguous, page aligned, `mode.stride * mode.height`
/// bytes (rounded up to whole pages). Kept alive by `Arc`: after a mode change the old buffer
/// lives on until its last user (e.g. a userspace mapping) drops it.
pub struct Framebuffer {
    pages: PhysPages,
    mode: ModeInfo,
}

impl Framebuffer {
    /// Zeroed framebuffer for `width x height` 32-bit pixels.
    pub fn new(width: u32, height: u32, format: PixelFormat) -> Option<Self> {
        let stride = width.checked_mul(4)?;
        let bytes = (stride as usize).checked_mul(height as usize)?;
        let pages = PhysPages::zeroed(bytes.div_ceil(PAGE_SIZE).max(1))?;
        Some(Self {
            pages,
            mode: ModeInfo {
                width,
                height,
                stride,
                format,
            },
        })
    }

    pub fn mode(&self) -> ModeInfo {
        self.mode
    }

    /// Physical address of the first pixel (page aligned).
    pub fn phys_base(&self) -> PhysAddr {
        self.pages.pa()
    }

    /// Number of 4 KiB pages backing the framebuffer (contiguous from `phys_base`).
    pub fn page_count(&self) -> usize {
        self.pages.count()
    }

    /// Bytes of pixel data (`stride * height`).
    pub fn size_bytes(&self) -> usize {
        self.mode.stride as usize * self.mode.height as usize
    }

    /// Kernel virtual address of the first pixel (direct map).
    pub fn as_ptr(&self) -> *mut u32 {
        self.pages.as_mut_ptr() as *mut u32
    }

    /// The pixels as a mutable slice (`stride / 4` pixels per row).
    ///
    /// # Safety
    /// The framebuffer is shared memory: the caller must be the only one creating a reference
    /// to these pixels for the lifetime of the slice (other writers — the device reading it, a
    /// userspace mapping — are fine as long as no other Rust reference aliases it).
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn pixels_mut(&self) -> &mut [u32] {
        // SAFETY: the pages are owned by `self`, mapped in the direct map and at least
        // `size_bytes` long; exclusivity is the caller's contract.
        unsafe { core::slice::from_raw_parts_mut(self.as_ptr(), self.size_bytes() / 4) }
    }

    /// Fills `r` (clipped) with `color`.
    pub fn fill_rect(&self, r: Rect, color: u32) {
        let Some(r) = r.clip(self.mode.width, self.mode.height) else {
            return;
        };
        let pitch = (self.mode.stride / 4) as usize;
        for y in r.y..r.bottom() {
            let row = y as usize * pitch;
            for x in r.x..r.right() {
                // SAFETY: (x, y) is inside the clipped mode, so the offset is inside the pages.
                unsafe { self.as_ptr().add(row + x as usize).write_volatile(color) };
            }
        }
    }

    /// Sets one pixel (ignored outside the framebuffer).
    pub fn put(&self, x: u32, y: u32, color: u32) {
        if x < self.mode.width && y < self.mode.height {
            let off = y as usize * (self.mode.stride / 4) as usize + x as usize;
            // SAFETY: bounds checked above.
            unsafe { self.as_ptr().add(off).write_volatile(color) };
        }
    }
}

/// A display device (implemented by virtio-gpu).
pub trait DisplayDevice: Send + Sync {
    /// Current mode of the framebuffer.
    fn mode(&self) -> ModeInfo;

    /// The scanout framebuffer currently on screen.
    fn framebuffer(&self) -> Arc<Framebuffer>;

    /// Copies `damage` (clipped to the mode; empty rects ignored) from the framebuffer to the
    /// screen. Commands for all rectangles are queued together with a single device
    /// notification; returns the sequence number of this present once queued. Blocks only
    /// while the two previous presents are still in flight (back-pressure).
    fn present(&self, damage: &[Rect]) -> Result<u64, DisplayError>;

    /// Sequence number of the last present the device has completed (0 = none).
    fn presented_seq(&self) -> u64;

    /// Waits until every queued present has completed.
    fn wait_presented(&self);

    /// Defines the cursor image (`CURSOR_SIZE^2` pixels, row-major) with its hotspot, and
    /// shows it.
    fn set_cursor(&self, image: &[u32], hot_x: u32, hot_y: u32) -> Result<(), DisplayError>;

    fn hide_cursor(&self) -> Result<(), DisplayError>;

    /// Moves the cursor hotspot to `(x, y)` in screen pixels. Never blocks and never fails for
    /// lack of queue space: if the device lags behind, moves are coalesced (latest wins).
    /// IRQ-safe.
    fn move_cursor(&self, x: u32, y: u32) -> Result<(), DisplayError>;

    /// Switches to a new framebuffer of `width x height` (the old `Arc<Framebuffer>` stays
    /// valid until dropped).
    fn set_mode(&self, width: u32, height: u32) -> Result<ModeInfo, DisplayError>;

    /// Mode the host would like (e.g. after the window was resized), if it differs from the
    /// current one.
    fn preferred_mode(&self) -> Option<(u32, u32)>;

    /// Called (possibly from IRQ context) when a present completes or the host's preferred
    /// mode changes.
    fn set_observer(&self, obs: Option<Observer>);

    /// True while a host mode-change event has not been consumed by
    /// [`preferred_mode`](Self::preferred_mode). Lock-free, IRQ-safe (for observers).
    fn mode_event_pending(&self) -> bool {
        false
    }
}

static PRIMARY: Once<&'static dyn DisplayDevice> = Once::new();
/// `width << 32 | height` of the primary display, readable from IRQ context.
static SCREEN: AtomicU64 = AtomicU64::new(0);

/// Installs the primary display (first one wins).
pub fn register(d: &'static dyn DisplayDevice) -> bool {
    let ok = PRIMARY.set(d).is_ok();
    if ok {
        update_screen_size(d.mode());
    }
    ok
}

/// The primary display, or `None` on a headless machine.
pub fn get() -> Option<&'static dyn DisplayDevice> {
    PRIMARY.get().copied()
}

/// Size of the primary display in pixels (lock-free, IRQ-safe).
pub fn screen_size() -> Option<(u32, u32)> {
    match SCREEN.load(Ordering::Relaxed) {
        0 => None,
        v => Some(((v >> 32) as u32, v as u32)),
    }
}

pub(crate) fn update_screen_size(m: ModeInfo) {
    SCREEN.store((m.width as u64) << 32 | m.height as u64, Ordering::Relaxed);
}
