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
//!
//! Drivers, in order of preference ([`init`], late-init stage `display`, after virtio): virtio-gpu
//! (registers itself while virtio devices are probed), a firmware `simple-framebuffer` from the
//! device tree, QEMU `ramfb` (through fw_cfg), else headless. `display=virtio|simplefb|ramfb|none`
//! on the kernel command line forces one (or none). The two framebuffer drivers
//! ([`super::lfb`]) have no hardware cursor ([`DisplayDevice::has_hw_cursor`]) and the firmware
//! one cannot change mode ([`DisplayDevice::fixed_mode`]).

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::mm::PhysAddr;
use crate::mm::frame::{PAGE_SIZE, PhysPages};
use crate::sync::Once;
use crate::{bootargs, info, warn};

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
    /// The device cannot do this (no hardware cursor, fixed mode).
    Unsupported,
}

/// Cursor images are `CURSOR_SIZE x CURSOR_SIZE` `0xAARRGGBB` premultiplied pixels.
pub const CURSOR_SIZE: u32 = 64;

/// Where a framebuffer's pages come from.
enum Backing {
    /// Allocated by the kernel (virtio-gpu, ramfb), freed with the framebuffer.
    Owned(PhysPages),
    /// Set up by firmware (`simple-framebuffer`): never freed. `va` is the kernel mapping
    /// (the direct map when the pages are RAM, else a write-combining vmap mapping).
    Fixed {
        pa: PhysAddr,
        count: usize,
        va: usize,
        uncached: bool,
    },
}

/// A scanout framebuffer: physically contiguous, page aligned, `mode.stride * mode.height`
/// bytes (rounded up to whole pages). Kept alive by `Arc`: after a mode change the old buffer
/// lives on until its last user (e.g. a userspace mapping) drops it.
pub struct Framebuffer {
    backing: Backing,
    mode: ModeInfo,
}

impl Framebuffer {
    /// Zeroed framebuffer for `width x height` 32-bit pixels.
    pub fn new(width: u32, height: u32, format: PixelFormat) -> Option<Self> {
        let stride = width.checked_mul(4)?;
        let bytes = (stride as usize).checked_mul(height as usize)?;
        let pages = PhysPages::zeroed(bytes.div_ceil(PAGE_SIZE).max(1))?;
        Some(Self {
            backing: Backing::Owned(pages),
            mode: ModeInfo {
                width,
                height,
                stride,
                format,
            },
        })
    }

    /// A framebuffer the firmware set up at `pa` (page aligned, `mode.stride * mode.height`
    /// bytes). RAM is reached through the direct map (the range must be excluded from the frame
    /// allocator, which `mm::init` does for `simple-framebuffer` nodes); anything else is
    /// mapped write-combining (normal non-cacheable).
    pub fn firmware(pa: u64, mode: ModeInfo, in_ram: bool) -> Result<Self, DisplayError> {
        let bytes = mode.stride as usize * mode.height as usize;
        if !(pa as usize).is_multiple_of(PAGE_SIZE) || bytes == 0 {
            return Err(DisplayError::InvalidArgument);
        }
        let count = bytes.div_ceil(PAGE_SIZE);
        let pa = PhysAddr::new(pa as usize);
        let va = if in_ram {
            pa.to_virt().as_usize()
        } else {
            use crate::mm::{MapFlags, kernel_space, vm};
            let va = vm::vmap_reserve(count * PAGE_SIZE).ok_or(DisplayError::NoMemory)?;
            kernel_space()
                .map(va, pa, count * PAGE_SIZE, MapFlags::RW | MapFlags::UNCACHED)
                .map_err(|_| DisplayError::NoMemory)?;
            va.as_usize()
        };
        Ok(Self {
            backing: Backing::Fixed {
                pa,
                count,
                va,
                uncached: !in_ram,
            },
            mode,
        })
    }

    pub fn mode(&self) -> ModeInfo {
        self.mode
    }

    /// Physical address of the first pixel (page aligned).
    pub fn phys_base(&self) -> PhysAddr {
        match &self.backing {
            Backing::Owned(p) => p.pa(),
            Backing::Fixed { pa, .. } => *pa,
        }
    }

    /// Number of 4 KiB pages backing the framebuffer (contiguous from `phys_base`).
    pub fn page_count(&self) -> usize {
        match &self.backing {
            Backing::Owned(p) => p.count(),
            Backing::Fixed { count, .. } => *count,
        }
    }

    /// The pages are not RAM and must be mapped non-cacheable everywhere.
    pub fn uncached(&self) -> bool {
        matches!(self.backing, Backing::Fixed { uncached: true, .. })
    }

    /// Bytes of pixel data (`stride * height`).
    pub fn size_bytes(&self) -> usize {
        self.mode.stride as usize * self.mode.height as usize
    }

    /// Kernel virtual address of the first pixel (direct map).
    pub fn as_ptr(&self) -> *mut u32 {
        match &self.backing {
            Backing::Owned(p) => p.as_mut_ptr() as *mut u32,
            Backing::Fixed { va, .. } => *va as *mut u32,
        }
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

/// A display device (implemented by virtio-gpu and the linear framebuffers in `lfb`).
pub trait DisplayDevice: Send + Sync {
    /// Driver name for logs (`virtio-gpu`, `simplefb`, `ramfb`).
    fn name(&self) -> &'static str;

    /// The device composes a hardware cursor (otherwise cursor images fail with
    /// [`DisplayError::Unsupported`] and moves only record the position).
    fn has_hw_cursor(&self) -> bool {
        true
    }

    /// The mode cannot be changed ([`set_mode`](Self::set_mode) fails with
    /// [`DisplayError::Unsupported`]).
    fn fixed_mode(&self) -> bool {
        false
    }

    /// The framebuffer is scanned out directly: presents complete before they return.
    fn direct_scanout(&self) -> bool {
        false
    }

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

/// Display drivers `display=` may name.
const KINDS: [&str; 4] = ["virtio", "simplefb", "ramfb", "none"];

/// May the driver of kind `kind` (`virtio`, `simplefb`, `ramfb`) take the display? Yes unless
/// `display=` names another (an unknown value is ignored, with a warning from [`init`]).
pub fn wanted(kind: &str) -> bool {
    match bootargs::value("display") {
        Some(k) if KINDS.contains(&k) => k == kind,
        _ => true,
    }
}

/// Late-init stage `display` (after `virtio`, which registers virtio-gpu): falls back to a
/// firmware framebuffer, then to ramfb; logs the result. Headless is fine: the system still
/// boots to the serial shell.
pub fn init() {
    if let Some(k) = bootargs::value("display")
        && !KINDS.contains(&k)
    {
        warn!(
            "display: unknown display={} ignored (virtio, simplefb, ramfb or none)",
            k
        );
    }
    if get().is_none() && wanted("simplefb") {
        super::lfb::probe_simplefb();
    }
    if get().is_none() && wanted("ramfb") {
        super::lfb::probe_ramfb();
    }
    match get() {
        Some(d) => {
            let m = d.mode();
            info!(
                "display: {} {}x{} (stride {}){}{}",
                d.name(),
                m.width,
                m.height,
                m.stride,
                if d.has_hw_cursor() {
                    ""
                } else {
                    ", no hardware cursor"
                },
                if d.fixed_mode() { ", fixed mode" } else { "" }
            );
        }
        None => info!("display: none, headless"),
    }
    #[cfg(feature = "selftest")]
    super::gfxdemo::display_ready();
}
