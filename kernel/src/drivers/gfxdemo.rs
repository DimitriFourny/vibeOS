//! `gfxdemo` boot mode: a test card for checking the display and input paths end to end
//! (`cargo xtask e2e` verifies it pixel by pixel; `cargo xtask run --append gfxdemo` to look).
//!
//! Layout for a `w x h` mode (the host-side checker in `xtask/src/e2e.rs` mirrors it):
//! * `y < h/4`: 8 colour bars (white, yellow, cyan, green, magenta, red, blue, black), bar `i`
//!   covering `x` in `[i*w/8, (i+1)*w/8)`.
//! * `h/4 <= y < h/2`: red, green and blue ramps (thirds of the band), value `x*255/(w-1)`.
//! * `h/2 <= y < h/2+40`: animation track (`TRACK_BG`) with a 24x24 `SQUARE` moving 4 px per
//!   16 ms frame; each frame presents just the old and new square positions.
//! * `h/2+40 <= y < 3h/4`: info panel (`PANEL_BG`): last key code in hex, event counter.
//! * `y >= 3h/4`: black with a 1-px `GRID` every 32 px (relative to the band origin).
//! * 1-px `BORDER` on all four edges.
//!
//! Input: the hardware cursor follows the tablet; every key is logged as
//! `gfxdemo: key <code> down|up`, every pointer packet as `gfxdemo: pointer <x>,<y>`, every
//! button press as `gfxdemo: click <code> at <x>,<y>`, and a `MARKER` cross is drawn at the
//! click position.

use alloc::vec;
use core::sync::atomic::{AtomicU8, Ordering};
use core::time::Duration;

use crate::drivers::display::{self, CURSOR_SIZE, DisplayDevice, Framebuffer, Rect};
use crate::drivers::input::{self, InputEvent, ev};
use crate::time::Instant;
use crate::{info, sched, warn};

pub const BORDER: u32 = 0xff8000;
pub const TRACK_BG: u32 = 0x303030;
pub const SQUARE: u32 = 0x40c0ff;
pub const PANEL_BG: u32 = 0x101010;
pub const GRID: u32 = 0x606060;
pub const MARKER: u32 = 0xfe01fe;
const TEXT: u32 = 0xe0e0e0;
const BARS: [u32; 8] = [
    0xffffff, 0xffff00, 0x00ffff, 0x00ff00, 0xff00ff, 0xff0000, 0x0000ff, 0x000000,
];
const SQ: u32 = 24;
const TRACK_H: u32 = 40;

/// 3x5 hex digit glyphs, rows top to bottom, 3 bits per row (MSB = left).
const GLYPHS: [u16; 16] = [
    0o75557, 0o26227, 0o71747, 0o71717, 0o55711, 0o74717, 0o74757, 0o71111, 0o75757, 0o75717,
    0o75755, 0o65656, 0o74447, 0o65556, 0o74747, 0o74744,
];

fn pixel(x: u32, y: u32, w: u32, h: u32) -> u32 {
    if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
        return BORDER;
    }
    if y < h / 4 {
        return BARS[(x * 8 / w) as usize];
    }
    if y < h / 2 {
        let v = x * 255 / (w - 1);
        return match (y - h / 4) * 3 / (h / 2 - h / 4) {
            0 => v << 16,
            1 => v << 8,
            _ => v,
        };
    }
    if y < h / 2 + TRACK_H {
        return TRACK_BG;
    }
    if y < h * 3 / 4 {
        return PANEL_BG;
    }
    let gy = y - h * 3 / 4;
    if x.is_multiple_of(32) || gy.is_multiple_of(32) {
        GRID
    } else {
        0
    }
}

fn draw_card(fb: &Framebuffer) {
    let m = fb.mode();
    let pitch = (m.stride / 4) as usize;
    // SAFETY: the demo thread is the only code creating a reference to the pixels.
    let px = unsafe { fb.pixels_mut() };
    for y in 0..m.height {
        let row = &mut px[y as usize * pitch..][..m.width as usize];
        for (x, p) in row.iter_mut().enumerate() {
            *p = pixel(x as u32, y, m.width, m.height);
        }
    }
}

fn draw_hex(fb: &Framebuffer, x0: u32, y0: u32, v: u32, digits: u32, scale: u32) -> Rect {
    let r = Rect::new(x0, y0, digits * 4 * scale, 5 * scale);
    fb.fill_rect(r, PANEL_BG);
    for d in 0..digits {
        let nib = (v >> (4 * (digits - 1 - d))) & 0xf;
        let g = GLYPHS[nib as usize];
        for row in 0..5 {
            for col in 0..3 {
                if g >> (3 * (4 - row) + (2 - col)) & 1 != 0 {
                    let cell =
                        Rect::new(x0 + (d * 4 + col) * scale, y0 + row * scale, scale, scale);
                    fb.fill_rect(cell, TEXT);
                }
            }
        }
    }
    r
}

fn draw_marker(fb: &Framebuffer, x: u32, y: u32) -> Rect {
    for d in 0..=8u32 {
        fb.put((x + d).wrapping_sub(4), y, MARKER);
        fb.put(x, (y + d).wrapping_sub(4), MARKER);
    }
    Rect::new(x.saturating_sub(4), y.saturating_sub(4), 9, 9)
}

/// A white arrow with a black outline, hotspot at its tip (0, 0).
fn arrow_cursor() -> vec::Vec<u32> {
    let n = CURSOR_SIZE as usize;
    let mut img = vec![0u32; n * n];
    for y in 0..20usize {
        for x in 0..=y.min(13) {
            let edge = x == 0 || x == y.min(13) || y == 19;
            img[y * n + x] = if edge { 0xff00_0000 } else { 0xffff_ffff };
        }
    }
    img
}

/// 0: display not chosen yet, 1: `start` asked before that, 2: display chosen.
static STATE: AtomicU8 = AtomicU8::new(0);

/// Starts the demo, or defers it until the `display` stage has chosen a display (virtio-gpu
/// registers during the `virtio` stage, the framebuffer drivers only after it).
pub fn start() {
    if STATE
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        return;
    }
    start_now();
}

/// Called by the `display` stage once the display (or its absence) is final.
pub fn display_ready() {
    if STATE.swap(2, Ordering::AcqRel) == 1 {
        start_now();
    }
}

fn start_now() {
    let Some(d) = display::get() else {
        warn!("gfxdemo: no display");
        return;
    };
    let fb = d.framebuffer();
    let m = fb.mode();
    let t = Instant::now();
    draw_card(&fb);
    let draw_us = t.elapsed().as_micros();
    let t = Instant::now();
    let _ = d.present(&[Rect::new(0, 0, m.width, m.height)]);
    d.wait_presented();
    info!(
        "gfxdemo: test card {}x{} drawn in {} us, presented in {} us",
        m.width,
        m.height,
        draw_us,
        t.elapsed().as_micros()
    );
    if d.has_hw_cursor()
        && let Err(e) = d.set_cursor(&arrow_cursor(), 0, 0)
    {
        warn!("gfxdemo: set_cursor: {:?}", e);
    }
    let _ = d.move_cursor(m.width / 2, m.height / 2);
    let q = input::subscribe();
    let fb2 = fb.clone();
    let _ = sched::spawn("gfxdemo-anim", move || animate(d, &fb2));
    let _ = sched::spawn("gfxdemo-input", move || {
        info!("gfxdemo: ready");
        let mut evs = [InputEvent::default(); 64];
        let (mut x, mut y, mut moved) = (0i32, 0i32, false);
        let mut count = 0u32;
        let (kx, ky) = (16, m.height / 2 + TRACK_H + 12);
        // IRQ -> reader latency, per batch (first event's timestamp).
        let (mut lat_sum, mut lat_max, mut lat_n) = (0u64, 0u64, 0u64);
        loop {
            let n = q.read(&mut evs);
            let lat = Instant::now().as_nanos().saturating_sub(evs[0].time_ns);
            lat_sum += lat;
            lat_max = lat_max.max(lat);
            lat_n += 1;
            if lat_n == 32 {
                info!(
                    "gfxdemo: input latency irq->reader avg {} us, max {} us (32 batches)",
                    lat_sum / lat_n / 1000,
                    lat_max / 1000
                );
                (lat_sum, lat_max, lat_n) = (0, 0, 0);
            }
            let mut damage = [Rect::default(); 8];
            let mut nd = 0;
            for e in &evs[..n] {
                count += 1;
                match (e.ev_type, e.code) {
                    (ev::EV_ABS, ev::ABS_X) => {
                        x = e.value;
                        moved = true;
                    }
                    (ev::EV_ABS, ev::ABS_Y) => {
                        y = e.value;
                        moved = true;
                    }
                    (ev::EV_SYN, ev::SYN_REPORT) if moved => {
                        moved = false;
                        let _ = d.move_cursor(x as u32, y as u32);
                        info!("gfxdemo: pointer {},{}", x, y);
                    }
                    (ev::EV_KEY, c) if (ev::BTN_LEFT..=0x117).contains(&c) => {
                        if e.value == 1 {
                            info!("gfxdemo: click {:#x} at {},{}", c, x, y);
                            if nd < damage.len() {
                                damage[nd] = draw_marker(&fb, x as u32, y as u32);
                                nd += 1;
                            }
                        }
                    }
                    (ev::EV_KEY, c) => {
                        info!(
                            "gfxdemo: key {} {}",
                            c,
                            match e.value {
                                0 => "up",
                                1 => "down",
                                _ => "repeat",
                            }
                        );
                        if e.value == 1 && nd < damage.len() {
                            damage[nd] = draw_hex(&fb, kx, ky, c as u32, 3, 6);
                            nd += 1;
                        }
                    }
                    (ev::EV_SYN, ev::SYN_DROPPED) => warn!("gfxdemo: input events dropped"),
                    _ => {}
                }
            }
            if nd < damage.len() {
                damage[nd] = draw_hex(&fb, kx + 100, ky, count & 0xfff, 3, 6);
                nd += 1;
            }
            let _ = d.present(&damage[..nd]);
        }
    });
}

fn animate(d: &'static dyn DisplayDevice, fb: &Framebuffer) {
    let m = fb.mode();
    let y0 = m.height / 2 + 8;
    let (min_x, max_x) = (8, m.width - 8 - SQ);
    let (mut x, mut dx) = (min_x, 4i32);
    let mut next = Instant::now();
    let mut frames = 0u64;
    let mut busy_ns = 0u64;
    loop {
        let old = Rect::new(x, y0, SQ, SQ);
        let nx = (x as i32 + dx).clamp(min_x as i32, max_x as i32) as u32;
        if nx == min_x || nx == max_x {
            dx = -dx;
        }
        let new = Rect::new(nx, y0, SQ, SQ);
        let t = Instant::now();
        fb.fill_rect(old, TRACK_BG);
        fb.fill_rect(new, SQUARE);
        let _ = d.present(&[old, new]);
        busy_ns += t.elapsed().as_nanos() as u64;
        x = nx;
        frames += 1;
        if frames.is_multiple_of(600) {
            info!(
                "gfxdemo: {} frames, draw+present {} us/frame",
                frames,
                busy_ns / 600 / 1000
            );
            busy_ns = 0;
        }
        next = next + Duration::from_millis(16);
        sched::sleep_until(next);
    }
}
