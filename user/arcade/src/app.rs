//! Game Boy-style touch arcade window for vibeOS (`/bin/arcade`).

use alloc::format;
use alloc::string::String;

use vibe_app::{Context, WindowOptions};
use vibe_gfx::{Color, Point, Rect};
use vibe_ui::*;

use arcade::{BUILTIN_ROMS, Chip8, HEIGHT, WIDTH};

vibe_rt::entry!(main);

#[derive(Clone)]
enum Msg {
    Canvas(CanvasEvent),
    Tick,
    NextRom,
    NextPalette,
    Reset,
}

#[derive(Clone, Copy)]
struct Palette {
    name: &'static str,
    bg: Color,
    fg: Color,
}

const PALETTES: &[Palette] = &[
    Palette { name: "Lagoon", bg: Color::hex(0x091A1E), fg: Color::hex(0x52E5D2) },
    Palette { name: "GameBoy", bg: Color::hex(0x0F380F), fg: Color::hex(0x9BBC0F) },
    Palette { name: "Amber", bg: Color::hex(0x1C1206), fg: Color::hex(0xFFB347) },
];

/// Touch gamepad button indices: 0=Up, 1=Down, 2=Left, 3=Right, 4=A, 5=B.
struct ArcadeApp {
    _cx: Context<Msg>,
    canvas: WidgetId,
    title_lbl: WidgetId,
    vm: Chip8,
    rom_idx: usize,
    pal_idx: usize,
    custom_rom: Option<(String, alloc::vec::Vec<u8>)>,
    held_btn: Option<usize>,
    canvas_size: Size,
}

impl ArcadeApp {
    fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> Self {
        let mut custom_rom = None;
        if let Some(path) = vibe_rt::process::args().nth(1) {
            // A CHIP-8 program fits in 3584 bytes (0x200..0x1000); never read more than that.
            let small = vibe_rt::fs::metadata(&path).is_ok_and(|m| m.size <= 3584);
            if let Some(bytes) = small.then(|| vibe_rt::fs::read(&path).ok()).flatten() {
                let name = path.rsplit('/').next().unwrap_or(&path);
                custom_rom = Some((String::from(name), bytes));
            }
        }
        let mut app = Self {
            _cx: cx.clone(),
            canvas: WidgetId::NONE,
            title_lbl: WidgetId::NONE,
            vm: Chip8::new(),
            rom_idx: 0,
            pal_idx: 0,
            custom_rom,
            held_btn: None,
            canvas_size: Size::new(375, 520),
        };
        app.load_active_rom();

        ui.build(|b| {
            b.column().fill().children(|b| {
                b.row().padding(8).spacing(8).children(|b| {
                    b.label("Breakout").fill().bind(&mut app.title_lbl);
                    b.button("Game").primary().on_click(Msg::NextRom);
                    b.button("Color").on_click(Msg::NextPalette);
                    b.button("Reset").on_click(Msg::Reset);
                });
                b.canvas(Color::hex(0x0E1518))
                    .fill()
                    .focusable()
                    .on_event(Msg::Canvas)
                    .bind(&mut app.canvas);
            });
        });
        ui.focus(app.canvas);
        app.update_label(ui);
        cx.every_visible(16, Msg::Tick);
        app
    }

    fn keymap(&self) -> [u8; 6] {
        if self.custom_rom.is_some() {
            [0x2, 0x8, 0x4, 0x6, 0x5, 0x0]
        } else {
            BUILTIN_ROMS[self.rom_idx].keymap
        }
    }

    fn load_active_rom(&mut self) {
        if let Some((_, ref bytes)) = self.custom_rom {
            self.vm.load_rom(bytes);
        } else {
            self.vm.load_rom(BUILTIN_ROMS[self.rom_idx].bytes);
        }
    }

    fn update_label(&self, ui: &mut Ui<Msg>) {
        let name = if let Some((ref n, _)) = self.custom_rom {
            n.as_str()
        } else {
            BUILTIN_ROMS[self.rom_idx].name
        };
        let pal = PALETTES[self.pal_idx].name;
        ui.set_text(self.title_lbl, &format!("Arcade: {name} ({pal})"));
    }

    /// Computes (screen_bezel, [Up, Down, Left, Right, A, B]) in canvas pixel coordinates.
    fn layout(&self, b: Rect) -> (Rect, [Rect; 6]) {
        let pad = (b.w / 24).max(10);
        let screen_w = (b.w - 2 * pad).max(64);
        let screen_h = (screen_w / 2).min((b.h * 46 / 100).max(64));
        let screen_w = screen_h * 2;
        let screen = Rect::new((b.w - screen_w) / 2, pad, screen_w, screen_h);

        let ctrl_top = screen.bottom() + pad;
        let ctrl_h = (b.h - ctrl_top - pad).max(80);
        let cy = ctrl_top + ctrl_h / 2;

        // D-Pad on left
        let dpad_cx = b.w / 4;
        let btn = (b.w / 7).clamp(36, 92);
        let up = Rect::new(dpad_cx - btn / 2, cy - btn * 3 / 2, btn, btn);
        let down = Rect::new(dpad_cx - btn / 2, cy + btn / 2, btn, btn);
        let left = Rect::new(dpad_cx - btn * 3 / 2, cy - btn / 2, btn, btn);
        let right = Rect::new(dpad_cx + btn / 2, cy - btn / 2, btn, btn);

        // A / B buttons on right
        let ab_w = (btn * 11 / 10).max(40);
        let btn_b = Rect::new(b.w * 3 / 4 - ab_w - pad / 2, cy + ab_w / 5 - ab_w / 2, ab_w, ab_w);
        let btn_a = Rect::new(b.w * 3 / 4 + pad / 2, cy - ab_w / 3 - ab_w / 2, ab_w, ab_w);

        (screen, [up, down, left, right, btn_a, btn_b])
    }

    fn hit_pad(&self, p: Point) -> Option<usize> {
        let b = Rect::new(0, 0, self.canvas_size.w, self.canvas_size.h);
        let (_, btns) = self.layout(b);
        btns.iter().position(|r| r.contains(p))
    }

    fn set_touch_btn(&mut self, btn: Option<usize>) {
        let km = self.keymap();
        if let Some(old) = self.held_btn {
            self.vm.keys[km[old] as usize] = false;
        }
        self.held_btn = btn;
        if let Some(new) = btn {
            self.vm.keys[km[new] as usize] = true;
        }
    }

    fn paint(&mut self, ui: &mut Ui<Msg>) {
        let pal = PALETTES[self.pal_idx];
        let fb = self.vm.fb;
        let held = self.held_btn;
        let canvas_size = &mut self.canvas_size;
        let layout_fn = |b: Rect| -> (Rect, [Rect; 6]) {
            let pad = (b.w / 24).max(10);
            let sw = (b.w - 2 * pad).max(64);
            let sh = (sw / 2).min((b.h * 46 / 100).max(64));
            let sw = sh * 2;
            let screen = Rect::new((b.w - sw) / 2, pad, sw, sh);
            let ctrl_top = screen.bottom() + pad;
            let ctrl_h = (b.h - ctrl_top - pad).max(80);
            let cy = ctrl_top + ctrl_h / 2;
            let dpad_cx = b.w / 4;
            let btn = (b.w / 7).clamp(36, 92);
            let up = Rect::new(dpad_cx - btn / 2, cy - btn * 3 / 2, btn, btn);
            let down = Rect::new(dpad_cx - btn / 2, cy + btn / 2, btn, btn);
            let left = Rect::new(dpad_cx - btn * 3 / 2, cy - btn / 2, btn, btn);
            let right = Rect::new(dpad_cx + btn / 2, cy - btn / 2, btn, btn);
            let ab_w = (btn * 11 / 10).max(40);
            let btn_b = Rect::new(b.w * 3 / 4 - ab_w - pad / 2, cy + ab_w / 5 - ab_w / 2, ab_w, ab_w);
            let btn_a = Rect::new(b.w * 3 / 4 + pad / 2, cy - ab_w / 3 - ab_w / 2, ab_w, ab_w);
            (screen, [up, down, left, right, btn_a, btn_b])
        };

        ui.draw_canvas_damage(self.canvas, |d| {
            let b = d.canvas.bounds();
            *canvas_size = Size::new(b.w, b.h);
            d.canvas.fill_rect(b, Color::hex(0x0E1518));

            let (screen, btns) = layout_fn(b);
            // Outer screen bezel
            let bezel = screen.outset(6);
            d.canvas.fill_rounded_rect(bezel, 14.0, Color::hex(0x1B2529));
            d.canvas.fill_rect(screen, pal.bg);

            // Render 64x32 CHIP-8 framebuffer
            for y in 0..HEIGHT {
                let py0 = screen.y + (y as i32 * screen.h) / HEIGHT as i32;
                let py1 = screen.y + ((y as i32 + 1) * screen.h) / HEIGHT as i32;
                for x in 0..WIDTH {
                    if fb[y * WIDTH + x] != 0 {
                        let px0 = screen.x + (x as i32 * screen.w) / WIDTH as i32;
                        let px1 = screen.x + ((x as i32 + 1) * screen.w) / WIDTH as i32;
                        d.canvas.fill_rect(
                            Rect::new(px0, py0, (px1 - px0).max(1), (py1 - py0).max(1)),
                            pal.fg,
                        );
                    }
                }
            }

            // D-Pad center cap
            let center = Rect::new(btns[0].x, btns[2].y, btns[0].w, btns[2].h);
            d.canvas.fill_rect(center, Color::hex(0x222F34));

            // Draw D-Pad + A/B buttons
            for (i, r) in btns.iter().enumerate() {
                let is_ab = i >= 4;
                let pressed = held == Some(i);
                let col = if pressed {
                    pal.fg
                } else if is_ab {
                    if i == 4 { Color::hex(0x176B62) } else { Color::hex(0x6B293C) }
                } else {
                    Color::hex(0x26343A)
                };
                if is_ab {
                    let rad = (r.w.min(r.h) as f32) * 0.5;
                    d.canvas.fill_circle(
                        r.x as f32 + r.w as f32 * 0.5,
                        r.y as f32 + r.h as f32 * 0.5,
                        rad,
                        col,
                    );
                } else {
                    d.canvas.fill_rounded_rect(*r, 10.0, col);
                }
            }
            let mut reg = vibe_gfx::Region::new();
            reg.add(b);
            reg
        });
    }
}

impl App for ArcadeApp {
    type Msg = Msg;

    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Tick => {
                for _ in 0..8 {
                    self.vm.step();
                }
                self.vm.tick_timers();
                self.paint(ui);
            }
            Msg::NextRom => {
                self.custom_rom = None;
                self.rom_idx = (self.rom_idx + 1) % BUILTIN_ROMS.len();
                self.load_active_rom();
                self.update_label(ui);
                self.paint(ui);
            }
            Msg::NextPalette => {
                self.pal_idx = (self.pal_idx + 1) % PALETTES.len();
                self.update_label(ui);
                self.paint(ui);
            }
            Msg::Reset => {
                self.load_active_rom();
                self.paint(ui);
            }
            Msg::Canvas(CanvasEvent::Resized(_)) => self.paint(ui),
            Msg::Canvas(CanvasEvent::PointerDown { pos, .. }) => {
                self.set_touch_btn(self.hit_pad(pos));
                self.paint(ui);
            }
            Msg::Canvas(CanvasEvent::PointerMove { pos, dragging: true }) => {
                let next = self.hit_pad(pos);
                if next != self.held_btn {
                    self.set_touch_btn(next);
                    self.paint(ui);
                }
            }
            Msg::Canvas(CanvasEvent::PointerUp { .. }) | Msg::Canvas(CanvasEvent::PointerLeave) => {
                if self.held_btn.is_some() {
                    self.set_touch_btn(None);
                    self.paint(ui);
                }
            }
            Msg::Canvas(CanvasEvent::KeyDown { key, .. }) => {
                let km = self.keymap();
                match key {
                    Key::Up => self.vm.keys[km[0] as usize] = true,
                    Key::Down => self.vm.keys[km[1] as usize] = true,
                    Key::Left => self.vm.keys[km[2] as usize] = true,
                    Key::Right => self.vm.keys[km[3] as usize] = true,
                    Key::Char('z') | Key::Char(' ') => self.vm.keys[km[4] as usize] = true,
                    Key::Char('x') => self.vm.keys[km[5] as usize] = true,
                    _ => {}
                }
            }
            Msg::Canvas(CanvasEvent::KeyUp { key, .. }) => {
                let km = self.keymap();
                match key {
                    Key::Up => self.vm.keys[km[0] as usize] = false,
                    Key::Down => self.vm.keys[km[1] as usize] = false,
                    Key::Left => self.vm.keys[km[2] as usize] = false,
                    Key::Right => self.vm.keys[km[3] as usize] = false,
                    Key::Char('z') | Key::Char(' ') => self.vm.keys[km[4] as usize] = false,
                    Key::Char('x') => self.vm.keys[km[5] as usize] = false,
                    _ => {}
                }
            }
            Msg::Canvas(_) => {}
        }
    }
}

fn main() -> i32 {
    vibe_app::run(
        WindowOptions::new("Arcade", 420, 620).app("Arcade", Icon::Play),
        ArcadeApp::new,
    )
}
