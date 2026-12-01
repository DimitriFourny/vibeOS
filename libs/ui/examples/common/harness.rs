//! A scripted host for examples and tests: plays the role of the OS glue (events with
//! timestamps, ticks at deadlines, paint after every event) and either dumps PNG frames or
//! checks that every incremental repaint equals a full repaint.

#![allow(dead_code)]

use std::path::PathBuf;

use vibe_gfx::Surface;
use vibe_ui::*;

#[path = "png.rs"]
mod png;

static LATO: &[u8] = include_bytes!("../../../../assets/fonts/Lato-Regular.ttf");
static LATO_LIGHT: &[u8] = include_bytes!("../../../../assets/fonts/Lato-Light.ttf");
static MONO: &[u8] = include_bytes!("../../../../assets/fonts/SourceCodePro-Regular.ttf");

/// The fonts, parsed once per process.
pub fn fonts() -> Fonts {
    use std::sync::OnceLock;
    static F: OnceLock<Fonts> = OnceLock::new();
    *F.get_or_init(|| Fonts { ui: leak_font(LATO).unwrap(), light: leak_font(LATO_LIGHT).unwrap(), mono: leak_font(MONO).unwrap() })
}

/// What to do at each frame / step.
pub enum Mode {
    /// Write `frame` PNGs into this directory.
    Dump(PathBuf),
    /// After every event, compare the incremental surface with a full repaint.
    Check,
}

pub struct Harness<A: App> {
    pub ui: Ui<A::Msg>,
    pub app: A,
    pub surface: Surface<'static>,
    pub now: u64,
    pub mode: Mode,
    pub prefix: String,
    pub frames: usize,
    pub checks: usize,
    pub pointer: Point,
    /// Region repainted by the last step (union of all paints since the previous step).
    pub last_damage: Region,
    pub clipboard: String,
}

impl<A: App> Harness<A> {
    pub fn new(theme: Theme, size: Size, mode: Mode, prefix: &str, build: impl FnOnce(&mut Ui<A::Msg>) -> A) -> Self {
        let mut ui = Ui::new(theme, size);
        let app = build(&mut ui);
        let mut h = Harness {
            ui,
            app,
            surface: Surface::new(size.w, size.h),
            now: 1_000,
            mode,
            prefix: prefix.to_string(),
            frames: 0,
            checks: 0,
            pointer: Point::new(-1, -1),
            last_damage: Region::new(),
            clipboard: String::new(),
        };
        h.drain();
        h.paint();
        h
    }

    fn drain(&mut self) {
        while let Some(m) = self.ui.next_message() {
            self.app.update(&mut self.ui, m);
        }
        for r in self.ui.take_requests() {
            match r {
                Request::SetClipboard(s) => self.clipboard = s,
                Request::GetClipboard => {
                    let s = self.clipboard.clone();
                    self.ui.handle_event(Event::Paste(s), self.now);
                    while let Some(m) = self.ui.next_message() {
                        self.app.update(&mut self.ui, m);
                    }
                }
                _ => {}
            }
        }
    }

    fn paint(&mut self) {
        let d = self.ui.paint(&mut self.surface.canvas());
        self.last_damage.add_region(&d);
        if let Mode::Check = self.mode {
            self.check();
        }
    }

    /// Asserts that the incrementally maintained surface equals a full repaint.
    pub fn check(&mut self) {
        let size = self.surface.size();
        let mut full = Surface::new(size.w, size.h);
        self.ui.invalidate_all();
        self.ui.paint(&mut full.canvas());
        self.checks += 1;
        if full.pixels() != self.surface.pixels() {
            let (w, _) = (size.w as usize, size.h);
            let mut bad = Rect::EMPTY;
            for (k, (a, b)) in full.pixels().iter().zip(self.surface.pixels()).enumerate() {
                if a != b {
                    bad = bad.union(&Rect::new((k % w) as i32, (k / w) as i32, 1, 1));
                }
            }
            let dir = std::env::temp_dir();
            let _ = png::write_surface(dir.join("vibe-ui-incremental.png"), &self.surface);
            let _ = png::write_surface(dir.join("vibe-ui-full.png"), &full);
            // 4x zooms around the difference, side by side: incremental | full.
            let area = bad.outset(24).intersect(&self.surface.bounds());
            let mut z = Surface::new(area.w * 8 + 8, area.h * 4);
            let zr = Rect::new(0, 0, area.w * 4, area.h * 4);
            z.canvas().blit_scaled(&self.surface.view(), area, zr, vibe_gfx::Filter::Nearest);
            z.canvas().blit_scaled(&full.view(), area, zr.translate(area.w * 4 + 8, 0), vibe_gfx::Filter::Nearest);
            let _ = png::write_surface(dir.join("vibe-ui-diff-zoom.png"), &z);
            panic!("{}: incremental repaint differs from full repaint in {:?} (step {}); see {:?}", self.prefix, bad, self.checks, dir);
        }
    }

    /// Feeds one event at the current time and paints.
    pub fn event(&mut self, ev: Event) {
        self.last_damage.clear();
        self.ui.handle_event(ev, self.now);
        self.drain();
        self.paint();
    }

    /// Lets `ms` milliseconds pass, ticking at every deadline the UI asks for.
    pub fn wait(&mut self, ms: u64) {
        let end = self.now + ms;
        while let Some(d) = self.ui.next_deadline() {
            if d > end {
                break;
            }
            self.now = d.max(self.now);
            self.event(Event::Tick);
        }
        self.now = end;
        self.event(Event::Tick);
    }

    /// Waits until no animation is running (but at most 2 s).
    pub fn settle(&mut self) {
        self.wait(400);
    }

    pub fn move_to(&mut self, p: Point) {
        self.now += 16;
        self.pointer = p;
        self.event(Event::PointerMove(p));
    }

    /// Moves in a few steps from the current pointer position (like a real mouse).
    pub fn glide_to(&mut self, p: Point) {
        let a = self.pointer;
        for k in 1..=4 {
            let q = Point::new(a.x + (p.x - a.x) * k / 4, a.y + (p.y - a.y) * k / 4);
            self.move_to(q);
        }
    }

    pub fn press(&mut self, p: Point, button: MouseButton) {
        self.move_to(p);
        self.now += 30;
        self.event(Event::PointerDown { pos: p, button, mods: Modifiers::NONE });
    }

    pub fn release(&mut self, p: Point, button: MouseButton) {
        self.now += 60;
        self.event(Event::PointerUp { pos: p, button });
    }

    pub fn click(&mut self, p: Point) {
        self.press(p, MouseButton::Left);
        self.release(p, MouseButton::Left);
    }

    pub fn double_click(&mut self, p: Point) {
        self.click(p);
        self.now += 40;
        self.event(Event::PointerDown { pos: p, button: MouseButton::Left, mods: Modifiers::NONE });
        self.release(p, MouseButton::Left);
    }

    pub fn right_click(&mut self, p: Point) {
        self.press(p, MouseButton::Right);
        self.release(p, MouseButton::Right);
    }

    pub fn center(&mut self, id: WidgetId) -> Point {
        let r = self.ui.rect(id);
        Point::new(r.x + r.w / 2, r.y + r.h / 2)
    }

    pub fn click_id(&mut self, id: WidgetId) {
        let p = self.center(id);
        self.click(p);
    }

    pub fn hover_id(&mut self, id: WidgetId) {
        let p = self.center(id);
        self.glide_to(p);
    }

    pub fn drag(&mut self, from: Point, to: Point) {
        self.press(from, MouseButton::Left);
        for k in 1..=6 {
            let q = Point::new(from.x + (to.x - from.x) * k / 6, from.y + (to.y - from.y) * k / 6);
            self.move_to(q);
        }
        self.release(to, MouseButton::Left);
    }

    pub fn key_mods(&mut self, key: Key, mods: Modifiers) {
        self.now += 50;
        self.event(Event::KeyDown { key, mods });
        self.now += 20;
        self.event(Event::KeyUp { key, mods });
    }

    pub fn key(&mut self, key: Key) {
        self.key_mods(key, Modifiers::NONE);
    }

    pub fn type_text(&mut self, s: &str) {
        for c in s.chars() {
            self.now += 45;
            self.event(Event::KeyDown { key: Key::Char(c.to_ascii_lowercase()), mods: Modifiers::NONE });
            self.event(Event::Text(c));
        }
    }

    pub fn scroll(&mut self, p: Point, dy: i32) {
        self.move_to(p);
        self.now += 16;
        self.event(Event::Scroll { pos: p, dx: 0, dy });
    }

    /// Records a frame: a PNG in dump mode, nothing extra in check mode (every step is
    /// checked anyway).
    pub fn frame(&mut self, name: &str) {
        self.frames += 1;
        if let Mode::Dump(dir) = &self.mode {
            let path = dir.join(format!("{}-{:02}-{}.png", self.prefix, self.frames, name));
            png::write_surface(&path, &self.surface).expect("write png");
            println!("wrote {}", path.display());
        }
    }
}

impl<A: App> Harness<A> {
    /// Writes a nearest-neighbour `scale`× zoom of `r` (dump mode only), for inspecting
    /// anti-aliasing, focus rings and baselines up close.
    pub fn zoom(&self, name: &str, r: Rect, scale: i32) {
        let Mode::Dump(dir) = &self.mode else { return };
        let mut z = Surface::new(r.w * scale, r.h * scale);
        let zb = z.bounds();
        z.canvas().blit_scaled(&self.surface.view(), r, zb, vibe_gfx::Filter::Nearest);
        let path = dir.join(format!("{}-zoom-{}.png", self.prefix, name));
        png::write_surface(&path, &z).expect("write png");
        println!("wrote {}", path.display());
    }
}

/// Output directory for example frames (`target/ui-demo`).
pub fn out_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/ui-demo");
    std::fs::create_dir_all(&dir).expect("create target/ui-demo");
    dir.canonicalize().unwrap_or(dir)
}
