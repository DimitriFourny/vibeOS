//! The display: mode info, the mapped framebuffer, presents, pacing and the hardware cursor.
//!
//! Read the frame protocol in [`vibe_abi::display`] first. In short:
//!
//! ```ignore
//! let d = Display::take_startup().expect("no display");
//! let mut fb = d.map_framebuffer()?;               // cached RW mapping, u32 pixels
//! // draw into fb.pixels() (row stride fb.stride() pixels), then:
//! d.present(&[Rect::new(0, 0, fb.width(), fb.height())])?;
//! d.wait_present_done(None)?;                       // before touching those pixels again
//! ```
//!
//! Everything here is plain slices and [`Rect`]s (no `vibe-gfx` dependency): wrap
//! [`Framebuffer::pixels`] in `vibe_gfx::Canvas::new(px, w, h, stride)` to draw.

use vibe_abi::{obj, signals};

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::process;
use crate::sys;
use crate::time::Instant;
use crate::vmo::{self, Mapping, Vmo};

pub use vibe_abi::DisplayInfo;
pub use vibe_abi::DisplayRect as Rect;
pub use vibe_abi::display::{
    CACHE_DEFAULT, CACHE_DEVICE, CACHE_WRITE_COMBINE, CURSOR_SIZE, FLAG_CURSOR_TRACKING,
    FLAG_CURSOR_VISIBLE, FORMAT_ARGB8888, FORMAT_XRGB8888, RECTS_MAX,
};

/// A display handle (`obj::DISPLAY`).
#[derive(Debug)]
pub struct Display(Handle);

impl Display {
    pub fn from_handle(h: Handle) -> Self {
        Display(h)
    }

    pub fn into_handle(self) -> Handle {
        self.0
    }

    /// The display handle passed at process start (init gets the original; children get what
    /// their parent hands them).
    pub fn take_startup() -> Option<Display> {
        process::take_startup_handle_of_type(obj::DISPLAY).map(Display)
    }

    /// A new handle with `rights` (`vibe_abi::rights::SAME` keeps them).
    pub fn duplicate(&self, rights: u32) -> Result<Display> {
        self.0.duplicate(rights).map(Display)
    }

    /// Mode, pacing hint, cursor state, sequence numbers (clears `MODE_CHANGED`).
    pub fn info(&self) -> Result<DisplayInfo> {
        let mut i = DisplayInfo::default();
        sys::display_info(self.0.raw(), &mut i)?;
        Ok(i)
    }

    /// The framebuffer VMO (`cache`: `CACHE_*`; use `CACHE_DEFAULT`).
    pub fn framebuffer_vmo(&self, cache: u32) -> Result<Vmo> {
        let h = sys::display_framebuffer(self.0.raw(), cache)?;
        // SAFETY: fresh handle owned by us.
        Ok(Vmo::from_handle(unsafe { Handle::from_raw(h) }))
    }

    /// Maps the current framebuffer read/write with the default (cached) memory type.
    pub fn map_framebuffer(&self) -> Result<Framebuffer> {
        self.map_framebuffer_with(CACHE_DEFAULT)
    }

    /// Maps the current framebuffer with memory type `cache` (benchmarks).
    pub fn map_framebuffer_with(&self, cache: u32) -> Result<Framebuffer> {
        let info = self.info()?;
        let vmo = self.framebuffer_vmo(cache)?;
        let map = vmo.map(0, info.fb_size as usize, vmo::READ | vmo::WRITE)?;
        if info.stride % 4 != 0 || (info.stride as u64) * (info.height as u64) > info.fb_size {
            return Err(Error::BAD_STATE);
        }
        Ok(Framebuffer {
            map,
            width: info.width,
            height: info.height,
            stride: (info.stride / 4) as usize,
            mode_serial: info.mode_serial,
        })
    }

    /// Queues `damage` for the host to copy to the screen; returns the sequence number of the
    /// (last) present. More than `RECTS_MAX` rectangles are sent as several presents.
    pub fn present(&self, damage: &[Rect]) -> Result<u64> {
        if damage.is_empty() {
            return sys::display_present(self.0.raw(), &[]);
        }
        let mut seq = 0;
        for chunk in damage.chunks(RECTS_MAX) {
            seq = sys::display_present(self.0.raw(), chunk)?;
        }
        Ok(seq)
    }

    /// True when every submitted present has completed (`PRESENT_DONE`).
    pub fn is_present_done(&self) -> bool {
        self.0
            .signals()
            .is_ok_and(|s| s & signals::PRESENT_DONE != 0)
    }

    /// Blocks until every submitted present has completed (or `deadline`).
    pub fn wait_present_done(&self, deadline: Option<Instant>) -> Result<()> {
        self.0.wait(signals::PRESENT_DONE, deadline).map(|_| ())
    }

    /// Sets and shows the hardware cursor: `CURSOR_SIZE`² premultiplied ARGB pixels.
    pub fn set_cursor(&self, image: &[u32], hot_x: u32, hot_y: u32) -> Result<()> {
        sys::display_set_cursor(self.0.raw(), image, hot_x, hot_y).map(|_| ())
    }

    /// Moves the cursor hotspot to `(x, y)` (clamped to the screen).
    pub fn move_cursor(&self, x: i32, y: i32) -> Result<()> {
        sys::display_move_cursor(self.0.raw(), x, y).map(|_| ())
    }

    pub fn hide_cursor(&self) -> Result<()> {
        sys::display_hide_cursor(self.0.raw()).map(|_| ())
    }

    /// Lets the kernel move the cursor from pointer input (`true`) or not; returns the
    /// previous setting.
    pub fn track_cursor(&self, on: bool) -> Result<bool> {
        sys::display_track_cursor(self.0.raw(), on)
    }

    /// Switches mode (needs `MANAGE`); map the framebuffer again afterwards.
    pub fn set_mode(&self, width: u32, height: u32) -> Result<()> {
        sys::display_set_mode(self.0.raw(), width, height).map(|_| ())
    }
}

impl AsHandle for Display {
    fn as_handle(&self) -> &Handle {
        &self.0
    }
}

/// A mapped framebuffer (unmapped on drop). Stays valid after a mode change (it is then
/// simply no longer shown: compare [`mode_serial`](Self::mode_serial) with
/// `DisplayInfo::mode_serial`).
#[derive(Debug)]
pub struct Framebuffer {
    map: Mapping,
    width: u32,
    height: u32,
    /// Pixels per row.
    stride: usize,
    mode_serial: u32,
}

impl Framebuffer {
    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Pixels (not bytes) per row.
    pub fn stride(&self) -> usize {
        self.stride
    }

    pub fn mode_serial(&self) -> u32 {
        self.mode_serial
    }

    /// The whole screen: `stride() * height()` pixels, row-major.
    ///
    /// This is shared memory: another holder of the framebuffer may write it concurrently
    /// (racy pixel values, never memory unsafety for plain `u32`s).
    pub fn pixels(&mut self) -> &mut [u32] {
        let n = self.stride * self.height as usize;
        // SAFETY: the mapping is read/write, page aligned and at least `stride * height * 4`
        // bytes (checked in `map_framebuffer_with`) for the lifetime of `self`; `&mut self`
        // makes this the only slice handed out over it in this process.
        unsafe { core::slice::from_raw_parts_mut(self.map.as_mut_ptr() as *mut u32, n) }
    }

    /// Raw pointer to pixel (0, 0).
    pub fn as_mut_ptr(&self) -> *mut u32 {
        self.map.as_mut_ptr() as *mut u32
    }
}
