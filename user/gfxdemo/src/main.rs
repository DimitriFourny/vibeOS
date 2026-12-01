//! gfxdemo: the userspace graphics proof. Started by init for the `ugfx` boot flag with the
//! display and input handles.
//!
//! * Maps the framebuffer, loads TrueType fonts zero-copy from `/fonts`, draws a scene with
//!   vibe-gfx (gradient wallpaper, shadowed panels, text, live RTC clock, performance readout).
//! * One event loop on `wait_many(input READABLE, timer SIGNALED, display PRESENT_DONE)`:
//!   pointer hover highlights tiles, clicks drop markers, keys are echoed, a ball animates at
//!   display pace. Only damaged rectangles are redrawn and presented, never more often than the
//!   refresh hint, and never while a present is in flight. With the animation paused (Tab) the
//!   only periodic work is the clock, once a second.
//! * The hardware cursor (an arrow drawn here) follows the pointer through the kernel's cursor
//!   tracking: no per-packet work in this process.
//! * F12 exits with status 3, to exercise init's restart of a failed session (e2e).
//!
//! `gfxdemo bench` (boot flag `ugfx=bench`) instead measures framebuffer throughput for each
//! mapping type and present round trips, prints them and exits.
//!
//! Serial log lines (`ugfx: ...`) are what `cargo xtask e2e` checks.

#![no_std]
#![no_main]

extern crate alloc;

mod bench;
mod scene;

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::{Canvas, Font, Rect, Region};
use vibe_rt::abi::{WaitItem, signals};
use vibe_rt::display::{self, Display, Framebuffer};
use vibe_rt::fs::File;
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::input::{self, InputEvent, InputQueue, Modifiers};
use vibe_rt::sysinfo::Timer;
use vibe_rt::time::{DateTime, Instant};
use vibe_rt::{println, process, vmo};

use scene::{Fonts, Marker, Scene};

vibe_rt::entry!(main);

/// Maps a font file read-only for the rest of the program (zero-copy from the system image).
fn load_font(path: &str) -> Result<&'static Font<'static>, String> {
    let f = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    let size = f.stat().map_err(|e| format!("{path}: {e}"))?.size as usize;
    let vmo = f.vmo().map_err(|e| format!("{path}: {e}"))?;
    let (addr, _) = vmo
        .map(0, size, vmo::READ)
        .map_err(|e| format!("{path}: {e}"))?
        .leak();
    // SAFETY: a leaked, never-unmapped read-only mapping of `size` bytes of an immutable file.
    let bytes: &'static [u8] = unsafe { core::slice::from_raw_parts(addr as *const u8, size) };
    let font = Font::from_bytes(bytes).map_err(|e| format!("{path}: {e}"))?;
    Ok(Box::leak(Box::new(font)))
}

fn to_display_rect(r: &Rect, w: i32, h: i32) -> Option<display::Rect> {
    let c = r.intersect(&Rect::new(0, 0, w, h));
    (!c.is_empty()).then(|| display::Rect::new(c.x as u32, c.y as u32, c.w as u32, c.h as u32))
}

/// Rolling performance numbers, shown on screen and logged.
#[derive(Default)]
struct Stats {
    frames: u32,
    draw_ns: u64,
    submit_ns: u64,
    done_ns: u64,
    pixels: u64,
    lat_sum: u64,
    lat_max: u64,
    lat_n: u64,
    events: u64,
    window_start: u64,
    // Last window, for display.
    fps: f32,
    avg_draw_us: u64,
    avg_submit_us: u64,
    avg_done_us: u64,
    avg_kpix: u64,
    lat_avg_us: u64,
    lat_max_us: u64,
}

impl Stats {
    fn lines(&self) -> [String; 6] {
        [
            format!(
                "fps       {:>5}.{}",
                (self.fps as u32),
                ((self.fps * 10.0) as u32) % 10
            ),
            format!("draw      {:>5} us/frame", self.avg_draw_us),
            format!(
                "present   {:>5} us submit, {} us done",
                self.avg_submit_us, self.avg_done_us
            ),
            format!("damage    {:>5} KPix/frame", self.avg_kpix),
            format!(
                "input     {:>5} us irq->app (max {})",
                self.lat_avg_us, self.lat_max_us
            ),
            format!("events    {:>5}", self.events),
        ]
    }

    /// Closes the current measurement window.
    fn roll(&mut self, now: u64) {
        let dt = now.saturating_sub(self.window_start).max(1);
        let f = self.frames.max(1) as u64;
        self.fps = self.frames as f32 * 1e9 / dt as f32;
        self.avg_draw_us = self.draw_ns / f / 1000;
        self.avg_submit_us = self.submit_ns / f / 1000;
        self.avg_done_us = self.done_ns / f / 1000;
        self.avg_kpix = self.pixels / f / 1000;
        if let Some(avg) = self.lat_sum.checked_div(self.lat_n) {
            self.lat_avg_us = avg / 1000;
            self.lat_max_us = self.lat_max / 1000;
        }
        (
            self.frames,
            self.draw_ns,
            self.submit_ns,
            self.done_ns,
            self.pixels,
        ) = (0, 0, 0, 0, 0);
        (self.lat_sum, self.lat_max, self.lat_n) = (0, 0, 0);
        self.window_start = now;
    }
}

struct App {
    d: Display,
    q: InputQueue,
    fb: Framebuffer,
    scene: Scene,
    damage: Region,
    mods: Modifiers,
    px: i32,
    py: i32,
    moved: bool,
    stats: Stats,
    log_every: u64,
}

impl App {
    fn add_damage(&mut self, r: Rect) {
        if !r.is_empty() {
            self.damage.add(r);
        }
    }

    fn handle_events(&mut self, evs: &[InputEvent]) {
        let now = Instant::now().as_nanos();
        if let Some(e) = evs.first() {
            let lat = now.saturating_sub(e.time_ns);
            self.stats.lat_sum += lat;
            self.stats.lat_max = self.stats.lat_max.max(lat);
            self.stats.lat_n += 1;
        }
        self.stats.events += evs.len() as u64;
        for e in evs {
            match (e.ev_type, e.code) {
                (input::EV_ABS, input::ABS_X) => {
                    self.px = e.value;
                    self.moved = true;
                }
                (input::EV_ABS, input::ABS_Y) => {
                    self.py = e.value;
                    self.moved = true;
                }
                (input::EV_REL, input::REL_X) => {
                    self.px = (self.px + e.value).clamp(0, self.scene.w - 1);
                    self.moved = true;
                }
                (input::EV_REL, input::REL_Y) => {
                    self.py = (self.py + e.value).clamp(0, self.scene.h - 1);
                    self.moved = true;
                }
                (input::EV_SYN, input::SYN_REPORT) if self.moved => {
                    self.moved = false;
                    println!("ugfx: pointer {},{}", self.px, self.py);
                    let hover = self.scene.tile_at(self.px, self.py);
                    if hover != self.scene.hover {
                        for t in [self.scene.hover, hover].into_iter().flatten() {
                            let r = self.scene.tile_rect(t);
                            self.add_damage(r);
                        }
                        self.scene.hover = hover;
                    }
                }
                (input::EV_SYN, input::SYN_DROPPED) => println!("ugfx: input events dropped"),
                (input::EV_KEY, c @ (input::BTN_LEFT | input::BTN_RIGHT | input::BTN_MIDDLE))
                    if e.value == input::KEY_PRESSED =>
                {
                    let color = match c {
                        input::BTN_LEFT => scene::MARKER_LEFT,
                        input::BTN_RIGHT => scene::MARKER_RIGHT,
                        _ => scene::MARKER_MIDDLE,
                    };
                    let (kx, ky) = self.d.info().map_or((-1, -1), |i| (i.cursor_x, i.cursor_y));
                    println!(
                        "ugfx: click {:#x} at {},{} (kernel cursor {},{})",
                        c, self.px, self.py, kx, ky
                    );
                    let r = self.scene.add_marker(Marker {
                        x: self.px,
                        y: self.py,
                        color,
                    });
                    self.add_damage(r);
                }
                (input::EV_KEY, code) => self.key(code, e.value),
                _ => {}
            }
        }
        if self.stats.lat_n > 0
            && self.stats.lat_n.is_multiple_of(64)
            && self.log_every != self.stats.lat_n
        {
            self.log_every = self.stats.lat_n;
            println!(
                "ugfx: input latency irq->app avg {} us, max {} us ({} batches)",
                self.stats.lat_sum / self.stats.lat_n / 1000,
                self.stats.lat_max / 1000,
                self.stats.lat_n
            );
        }
    }

    fn key(&mut self, code: u16, value: i32) {
        if self.mods.update(&InputEvent {
            ev_type: input::EV_KEY,
            code,
            value,
            ..Default::default()
        }) {
            return;
        }
        if value == input::KEY_RELEASED {
            return;
        }
        if value == input::KEY_PRESSED {
            println!("ugfx: key {} down", code);
        }
        let text_area = self.scene.text_area();
        match code {
            input::KEY_TAB if value == input::KEY_PRESSED => {
                self.scene.anim_running = !self.scene.anim_running;
                println!(
                    "ugfx: animation {}",
                    if self.scene.anim_running {
                        "running"
                    } else {
                        "paused"
                    }
                );
                let r = self.scene.anim_label_rect();
                self.add_damage(r);
            }
            input::KEY_F12 if value == input::KEY_PRESSED => {
                // Exercises the take-over path: the kernel resets the cursor of a dead
                // controller and init restarts a failed session.
                println!("ugfx: exiting with 3 (F12)");
                process::exit(3);
            }
            input::KEY_ESC => {
                self.scene.typed.clear();
                let ms: Vec<Rect> = self.scene.markers.iter().map(Scene::marker_rect).collect();
                self.scene.markers.clear();
                for r in ms {
                    self.add_damage(r);
                }
                self.add_damage(text_area.outset(4));
                println!("ugfx: cleared");
            }
            input::KEY_BACKSPACE => {
                self.scene.typed.pop();
                self.add_damage(text_area.outset(4));
                println!("ugfx: text {:?}", self.scene.typed);
            }
            _ => {
                if let Some(ch) = input::char_for_key(code, &self.mods) {
                    if ch == '\t' {
                        return;
                    }
                    self.scene.type_char(ch);
                    self.add_damage(text_area.outset(4));
                    println!("ugfx: text {:?}", self.scene.typed);
                }
            }
        }
    }

    /// Updates the clock strings; returns true if they changed.
    fn update_clock(&mut self) -> bool {
        let (t, d) = match vibe_rt::time::wall_clock_ns() {
            Ok(ns) => {
                let dt = DateTime::from_unix_ns(ns);
                (
                    format!("{:02}:{:02}:{:02}", dt.hour, dt.minute, dt.second),
                    format!(
                        "{} {} {} {} \u{b7} UTC",
                        dt.weekday_name(),
                        dt.day,
                        dt.month_name(),
                        dt.year
                    ),
                )
            }
            Err(_) => {
                let s = Instant::now().as_nanos() / 1_000_000_000;
                (
                    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60),
                    String::from("uptime (no RTC)"),
                )
            }
        };
        let changed = t != self.scene.time_str || d != self.scene.date_str;
        self.scene.time_str = t;
        self.scene.date_str = d;
        changed
    }

    /// Draws the damage and presents it.
    fn draw_and_present(&mut self) -> u64 {
        let t0 = Instant::now();
        let (w, h) = (self.scene.w, self.scene.h);
        let stride = self.fb.stride();
        let mut rects: Vec<display::Rect> = Vec::with_capacity(self.damage.len());
        {
            let px = self.fb.pixels();
            let mut c = Canvas::new(px, w, h, stride).expect("framebuffer layout");
            for r in self.damage.iter() {
                let r = r.intersect(&self.scene.screen());
                if r.is_empty() {
                    continue;
                }
                self.scene.render(&mut c, r);
                self.stats.pixels += r.area();
                rects.extend(to_display_rect(&r, w, h));
            }
        }
        self.damage.clear();
        let t1 = Instant::now();
        let seq = self.d.present(&rects).unwrap_or(0);
        let t2 = Instant::now();
        self.stats.draw_ns += (t1 - t0).as_nanos() as u64;
        self.stats.submit_ns += (t2 - t1).as_nanos() as u64;
        self.stats.frames += 1;
        seq
    }
}

fn main() -> i32 {
    let args: Vec<&str> = process::args().collect();
    let Some(d) = Display::take_startup() else {
        println!("ugfx: no display handle");
        return 1;
    };
    let Some(q) = InputQueue::take_startup() else {
        println!("ugfx: no input handle");
        return 1;
    };
    if args.contains(&"bench") {
        return bench::run(&d);
    }
    let info = match d.info() {
        Ok(i) => i,
        Err(e) => {
            println!("ugfx: display info: {:?}", e);
            return 1;
        }
    };
    let fonts = match (|| -> Result<Fonts, String> {
        Ok(Fonts {
            regular: load_font("/fonts/Lato-Regular.ttf")?,
            light: load_font("/fonts/Lato-Light.ttf")?,
            mono: load_font("/fonts/SourceCodePro-Regular.ttf")?,
            mono_bold: load_font("/fonts/SourceCodePro-Bold.ttf")?,
        })
    })() {
        Ok(f) => f,
        Err(e) => {
            println!("ugfx: cannot load fonts: {}", e);
            return 1;
        }
    };
    let fb = match d.map_framebuffer() {
        Ok(f) => f,
        Err(e) => {
            println!("ugfx: cannot map the framebuffer: {:?}", e);
            return 1;
        }
    };
    let (w, h) = (info.width as i32, info.height as i32);
    let subtitle = format!(
        "{}x{} \u{b7} pid {} \u{b7} {} input devices",
        w,
        h,
        process::pid(),
        q.devices().map_or(0, |v| v.len())
    );
    let scene = Scene::new(w, h, fonts, subtitle);
    // Hardware cursor, moved by the kernel from now on.
    let _ = d.move_cursor(w / 2, h / 2);
    if let Err(e) = d.set_cursor(&scene::cursor_image(), 1, 1) {
        println!("ugfx: set_cursor: {:?}", e);
    }
    let _ = d.track_cursor(true);
    let timer = Timer::create().expect("timer");
    let mut app = App {
        d,
        q,
        fb,
        scene,
        damage: Region::new(),
        mods: Modifiers::default(),
        px: w / 2,
        py: h / 2,
        moved: false,
        stats: Stats::default(),
        log_every: 0,
    };
    // Geometry for `cargo xtask e2e` (which checks pixels against it).
    let sc = &app.scene;
    for (name, r) in [
        ("header", sc.header),
        ("clock", sc.clock),
        ("stats", sc.stats),
        ("text", sc.text_area()),
        ("play", sc.play),
        ("grid", sc.grid),
        ("track", sc.track),
        ("tile0", sc.tile_rect(0)),
        (
            "tile_last",
            sc.tile_rect((scene::COLS * scene::ROWS) as usize - 1),
        ),
    ] {
        println!("ugfx: rect {} {},{} {}x{}", name, r.x, r.y, r.w, r.h);
    }
    println!("ugfx: tiles {}x{}", scene::COLS, scene::ROWS);
    app.update_clock();
    app.stats.window_start = Instant::now().as_nanos();
    app.scene.stats_lines = app.stats.lines();
    app.add_damage(app.scene.screen());

    let frame_ns = (1_000_000_000_000u64 / info.refresh_mhz.max(1000) as u64).max(1_000_000);
    let start = Instant::now().as_nanos();
    // Frames are due on a fixed grid (`next_frame`); timer wake-ups are requested early by the
    // measured wake-up lateness (macOS hosts coalesce QEMU's timers by several ms), so frames
    // land on time instead of drifting to ~40 fps.
    let mut next_frame = 0u64;
    let mut late_ema = 0u64;
    const TOLERANCE: u64 = 1_000_000;
    let mut in_flight: Option<u64> = None; // present start time
    let mut next_clock = 0u64;
    let mut next_stats = start + 1_000_000_000;
    let mut first = true;
    let mut evs = [InputEvent::default(); 64];
    let mut log_frames = 0u64;
    let mut log_start = start;
    loop {
        let now = Instant::now().as_nanos();
        if now >= next_clock {
            if app.update_clock() {
                let r = app.scene.time_rect();
                app.add_damage(r);
            }
            let wall_frac = vibe_rt::time::wall_clock_ns().unwrap_or(now) % 1_000_000_000;
            next_clock = now + (1_000_000_000 - wall_frac) + 1_000_000;
        }
        if now >= next_stats {
            app.stats.roll(now);
            let lines = app.stats.lines();
            if lines != app.scene.stats_lines {
                app.scene.stats_lines = lines;
                let r = app.scene.stats_text_rect();
                app.add_damage(r);
            }
            next_stats = now + 1_000_000_000;
        }
        let frame_due = in_flight.is_none() && now + TOLERANCE >= next_frame;
        if app.scene.anim_running && frame_due {
            let x = app.scene.ball_pos(now.max(next_frame) - start);
            if x != app.scene.ball_x {
                let old = app.scene.ball_rect();
                app.scene.ball_x = x;
                let new = app.scene.ball_rect();
                app.add_damage(old.union(&new));
            }
        }
        if !app.damage.is_empty() && frame_due {
            app.draw_and_present();
            in_flight = Some(Instant::now().as_nanos());
            next_frame = if now < next_frame + frame_ns {
                next_frame + frame_ns
            } else {
                now + frame_ns
            };
            log_frames += 1;
        }
        // Next wake-up: clock tick, stats window (only while something happens), next frame.
        let mut deadline = next_clock;
        if app.scene.anim_running || app.stats.frames > 0 || app.stats.lat_n > 0 {
            deadline = deadline.min(next_stats);
        }
        if in_flight.is_none() && (app.scene.anim_running || !app.damage.is_empty()) {
            deadline = deadline.min(next_frame.saturating_sub(late_ema));
        }
        let requested = deadline;
        let _ = timer.set(Some(Instant::from_nanos(deadline)));
        let mut items: [WaitItem; 3] = [
            wait_item(&app.q, signals::READABLE),
            wait_item(&timer, signals::SIGNALED),
            wait_item(&app.d, signals::PRESENT_DONE),
        ];
        let n = if in_flight.is_some() { 3 } else { 2 };
        if let Err(e) = wait_many(&mut items[..n], None) {
            println!("ugfx: wait failed: {:?}", e);
            return 1;
        }
        if items[1].observed & signals::SIGNALED != 0 {
            let late = Instant::now().as_nanos().saturating_sub(requested);
            late_ema = ((late_ema * 7 + late.min(frame_ns / 2)) / 8).min(frame_ns / 2);
        }
        if n == 3 && items[2].observed & signals::PRESENT_DONE != 0 {
            if let Some(t) = in_flight.take() {
                app.stats.done_ns += Instant::now().as_nanos().saturating_sub(t);
            }
            if first {
                first = false;
                println!(
                    "ugfx: ready {}x{} (first frame {} ms after start)",
                    w,
                    h,
                    (Instant::now().as_nanos() - start) / 1_000_000
                );
            }
        }
        if items[0].observed & signals::READABLE != 0 {
            loop {
                match app.q.read(&mut evs) {
                    Ok(0) | Err(_) => break,
                    Ok(k) => app.handle_events(&evs[..k]),
                }
            }
        }
        let now = Instant::now().as_nanos();
        if app.scene.anim_running && now - log_start >= 5_000_000_000 {
            println!(
                "ugfx: {} frames in {} ms ({} fps), draw {} us, submit {} us, done {} us, {} KPix/frame",
                log_frames,
                (now - log_start) / 1_000_000,
                log_frames * 1000 / ((now - log_start) / 1_000_000).max(1),
                app.stats.avg_draw_us,
                app.stats.avg_submit_us,
                app.stats.avg_done_us,
                app.stats.avg_kpix
            );
            log_frames = 0;
            log_start = now;
        } else if !app.scene.anim_running {
            log_frames = 0;
            log_start = now;
        }
    }
}
