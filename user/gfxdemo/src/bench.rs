//! `gfxdemo bench`: framebuffer write throughput per mapping type and present round trips.
//! Ends with three horizontal bands drawn through the three mapping types and presented, so a
//! screenshot shows whether each type is *correct* (the host sees the pixels) as well as fast.

use alloc::vec::Vec;
use core::hint::black_box;

use vibe_gfx::{BlitMode, Canvas, Color, Point, Rect, View};
use vibe_rt::display::{self, Display};
use vibe_rt::println;
use vibe_rt::time::{Duration, Instant};

/// Band colours of the final frame (top: cached, middle: write-combine, bottom: device).
pub const BANDS: [u32; 3] = [0x00c0_3030, 0x0030_c030, 0x0030_30c0];

/// Runs `f` until ~250 ms have passed (2..=60 iterations); returns ns per iteration.
fn time(mut f: impl FnMut(u32)) -> u64 {
    let t0 = Instant::now();
    let mut n = 0u32;
    while n < 2 || (n < 60 && t0.elapsed() < Duration::from_millis(250)) {
        f(n);
        n += 1;
    }
    t0.elapsed().as_nanos() as u64 / n as u64
}

fn mpix(pixels: u64, ns: u64) -> u64 {
    pixels * 1000 / ns.max(1)
}

fn wait_done(d: &Display) {
    let _ = d.wait_present_done(Some(Instant::after(Duration::from_secs(2))));
}

pub fn run(d: &Display) -> i32 {
    let Ok(info) = d.info() else { return 1 };
    let (w, h) = (info.width as i32, info.height as i32);
    let n = (w * h) as usize;
    let px_count = n as u64;
    println!(
        "ugfx-bench: {}x{}, {} KiB framebuffer",
        w,
        h,
        info.fb_size / 1024
    );
    let src: Vec<u32> = (0..n as u32)
        .map(|i| 0xff00_0000 | i.wrapping_mul(2_654_435_761) >> 8)
        .collect();
    let half: Vec<u32> = (0..n as u32).map(|i| 0x8040_2000 | (i & 0x3f)).collect();
    let modes = [
        ("cached", display::CACHE_DEFAULT),
        ("write-combine", display::CACHE_WRITE_COMBINE),
        ("device", display::CACHE_DEVICE),
    ];
    for (name, cache) in modes {
        let mut fb = match d.map_framebuffer_with(cache) {
            Ok(f) => f,
            Err(e) => {
                println!("ugfx-bench: {}: cannot map: {:?}", name, e);
                continue;
            }
        };
        let stride = fb.stride();
        let px = &mut fb.pixels()[..stride * h as usize];
        let fill = time(|i| {
            black_box(&mut *px).fill(0x0010_2030 + i);
        });
        let copy = time(|_| {
            black_box(&mut *px).copy_from_slice(black_box(&src[..]));
        });
        let gfill = time(|i| {
            let mut c = Canvas::new(px, w, h, stride).unwrap();
            c.fill_rect(Rect::new(0, 0, w, h), Color(0xff20_3040 + i));
        });
        let view = View::new(&half, w, h, w as usize).unwrap();
        let gblend = time(|_| {
            let mut c = Canvas::new(px, w, h, stride).unwrap();
            c.blit(
                &view,
                Rect::new(0, 0, w, h),
                Point::new(0, 0),
                BlitMode::Over,
            );
        });
        let read = time(|_| {
            let mut acc = 0u32;
            for p in black_box(&*px).iter() {
                acc = acc.wrapping_add(*p);
            }
            black_box(acc);
        });
        println!(
            "ugfx-bench: {:<13} fill {:>5} MPix/s ({} us/frame), copy {:>5} MPix/s ({} us), gfx fill {:>5} MPix/s, gfx blend {:>5} MPix/s, read {:>5} MPix/s",
            name,
            mpix(px_count, fill),
            fill / 1000,
            mpix(px_count, copy),
            copy / 1000,
            mpix(px_count, gfill),
            mpix(px_count, gblend),
            mpix(px_count, read)
        );
    }

    // Present round trips through the default mapping.
    let mut fb = d.map_framebuffer().expect("map");
    let stride = fb.stride();
    let full = [display::Rect::new(0, 0, w as u32, h as u32)];
    wait_done(d);
    let (mut draw, mut submit, mut done) = (0u64, 0u64, 0u64);
    const FULL_N: u64 = 30;
    for i in 0..FULL_N {
        let t0 = Instant::now();
        fb.pixels()[..stride * h as usize].copy_from_slice(&src[..]);
        fb.pixels()[i as usize] = 0;
        let t1 = Instant::now();
        let _ = d.present(&full);
        let t2 = Instant::now();
        wait_done(d);
        let t3 = Instant::now();
        draw += (t1 - t0).as_nanos() as u64;
        submit += (t2 - t1).as_nanos() as u64;
        done += (t3 - t2).as_nanos() as u64;
    }
    println!(
        "ugfx-bench: full-screen frame: draw {} us + present submit {} us + completion {} us = {} us ({} fps max)",
        draw / FULL_N / 1000,
        submit / FULL_N / 1000,
        done / FULL_N / 1000,
        (draw + submit + done) / FULL_N / 1000,
        1_000_000_000 * FULL_N / (draw + submit + done).max(1)
    );
    let (mut draw, mut submit, mut done) = (0u64, 0u64, 0u64);
    const SMALL_N: u64 = 200;
    for i in 0..SMALL_N {
        let (x, y) = ((i as i32 * 37) % (w - 64), (i as i32 * 13) % (h - 64));
        let t0 = Instant::now();
        {
            let mut c = Canvas::new(fb.pixels(), w, h, stride).unwrap();
            c.fill_rect(
                Rect::new(x, y, 64, 64),
                Color(0xff00_0000 | (i as u32 * 0x010203)),
            );
        }
        let t1 = Instant::now();
        let _ = d.present(&[display::Rect::new(x as u32, y as u32, 64, 64)]);
        let t2 = Instant::now();
        wait_done(d);
        let t3 = Instant::now();
        draw += (t1 - t0).as_nanos() as u64;
        submit += (t2 - t1).as_nanos() as u64;
        done += (t3 - t2).as_nanos() as u64;
    }
    println!(
        "ugfx-bench: 64x64 frame: draw {} us + present submit {} us + completion {} us = {} us",
        draw / SMALL_N / 1000,
        submit / SMALL_N / 1000,
        done / SMALL_N / 1000,
        (draw + submit + done) / SMALL_N / 1000
    );
    let t0 = Instant::now();
    for i in 0..SMALL_N {
        let (x, y) = (
            (i as u32 * 53) % (w as u32 - 64),
            (i as u32 * 29) % (h as u32 - 64),
        );
        let _ = d.present(&[display::Rect::new(x, y, 64, 64)]);
    }
    wait_done(d);
    println!(
        "ugfx-bench: 64x64 presents pipelined (no wait between): {} us each",
        t0.elapsed().as_micros() as u64 / SMALL_N
    );

    // Correctness: one band per mapping type, then one full present.
    let band = h / 3;
    for (k, (_, cache)) in modes.iter().enumerate() {
        if let Ok(mut f) = d.map_framebuffer_with(*cache) {
            let stride = f.stride();
            let end = if k == 2 { h } else { (k as i32 + 1) * band };
            let rows = (k as i32 * band) as usize..end as usize;
            let p = f.pixels();
            for y in rows {
                p[y * stride..y * stride + w as usize].fill(BANDS[k]);
            }
        }
    }
    let _ = d.present(&full);
    wait_done(d);
    println!("ugfx-bench: done (bands: cached / write-combine / device)");
    0
}
