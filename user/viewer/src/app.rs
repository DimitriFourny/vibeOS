//! Touch-friendly image gallery & viewer window for vibeOS.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vibe_app::{Context, WindowOptions};
use vibe_gfx::{Color, Filter, Rect, Surface};
use vibe_rt::fs;
use vibe_ui::*;

use viewer::{DecodedImage, decode_image};

vibe_rt::entry!(main);

#[derive(Clone)]
enum Msg {
    Canvas(CanvasEvent),
    Prev,
    Next,
    ToggleZoom,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Zoom {
    Fit,
    OneX,
    TwoX,
}

struct ViewerApp {
    _cx: Context<Msg>,
    canvas: WidgetId,
    info_lbl: WidgetId,
    zoom_btn: WidgetId,
    paths: Vec<String>,
    idx: usize,
    zoom: Zoom,
    image: Option<Surface<'static>>,
    img_dims: (u32, u32),
    err: Option<String>,
}

fn is_image_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".bmp")
        || lower.ends_with(".ppm")
}

fn scan_dir(dir: &str, out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        if is_image_name(&e.name) {
            let full = if dir == "/" {
                format!("/{}", e.name)
            } else {
                format!("{dir}/{}", e.name)
            };
            if !out.contains(&full) {
                out.push(full);
            }
        }
    }
}

fn to_surface(d: DecodedImage) -> Surface<'static> {
    let mut s = Surface::new(d.width as i32, d.height as i32);
    let dst = s.pixels_mut();
    let n = dst.len().min(d.pixels.len());
    dst[..n].copy_from_slice(&d.pixels[..n]);
    s
}

impl ViewerApp {
    fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> Self {
        let mut paths = Vec::new();
        for arg in vibe_rt::process::args().skip(1) {
            if !arg.is_empty() {
                paths.push(arg.to_string());
            }
        }
        scan_dir("/usr/share/images", &mut paths);
        scan_dir("/data", &mut paths);
        paths.sort();

        let mut app = Self {
            _cx: cx.clone(),
            canvas: WidgetId::NONE,
            info_lbl: WidgetId::NONE,
            zoom_btn: WidgetId::NONE,
            paths,
            idx: 0,
            zoom: Zoom::Fit,
            image: None,
            img_dims: (0, 0),
            err: None,
        };

        let bg = if cx.dark() { Color::hex(0x0E1417) } else { Color::hex(0xEEF2F2) };
        ui.build(|b| {
            b.column().fill().children(|b| {
                b.canvas(bg)
                    .fill()
                    .focusable()
                    .on_event(Msg::Canvas)
                    .bind(&mut app.canvas);
                b.row().padding(10).spacing(8).children(|b| {
                    b.button("Prev").on_click(Msg::Prev);
                    b.label("No images").fill().bind(&mut app.info_lbl);
                    b.button("Fit").on_click(Msg::ToggleZoom).bind(&mut app.zoom_btn);
                    b.button("Next").primary().on_click(Msg::Next);
                });
            });
        });

        app.load_current(ui);
        app
    }

    fn load_current(&mut self, ui: &mut Ui<Msg>) {
        self.image = None;
        self.img_dims = (0, 0);
        self.err = None;
        if self.paths.is_empty() {
            ui.set_text(self.info_lbl, "No images in /usr/share/images");
            self.paint(ui);
            return;
        }
        let path = &self.paths[self.idx];
        let short = path.rsplit('/').next().unwrap_or(path);
        // A photo is a few MiB; refuse to read a huge file whole before decoding even starts.
        const MAX_FILE: u64 = 32 * 1024 * 1024;
        let read = match fs::metadata(path) {
            Ok(m) if m.size > MAX_FILE => Err(None),
            _ => fs::read(path).map_err(Some),
        };
        match read {
            Ok(bytes) => match decode_image(&bytes) {
                Ok(dec) => {
                    self.img_dims = (dec.width, dec.height);
                    self.image = Some(to_surface(dec));
                    ui.set_text(
                        self.info_lbl,
                        &format!(
                            "{short} ({}x{}) [{}/{}]",
                            self.img_dims.0,
                            self.img_dims.1,
                            self.idx + 1,
                            self.paths.len()
                        ),
                    );
                }
                Err(e) => {
                    self.err = Some(e.to_string());
                    ui.set_text(self.info_lbl, &format!("{short}: {e}"));
                }
            },
            Err(_) => {
                self.err = Some("read failed".into());
                ui.set_text(self.info_lbl, &format!("{short}: unreadable"));
            }
        }
        self.paint(ui);
    }

    fn paint(&mut self, ui: &mut Ui<Msg>) {
        let img = &self.image;
        let zoom = self.zoom;
        let bg = if ui.theme().dark {
            Color::hex(0x0E1417)
        } else {
            Color::hex(0xEEF2F2)
        };
        ui.draw_canvas_damage(self.canvas, |d| {
            let b = d.canvas.bounds();
            d.canvas.fill_rect(b, bg);
            if let Some(src) = img {
                let (sw, sh) = (src.width().max(1), src.height().max(1));
                let (dw, dh) = match zoom {
                    Zoom::Fit => {
                        let scale_w = (b.w - 16).max(1) as f32 / sw as f32;
                        let scale_h = (b.h - 16).max(1) as f32 / sh as f32;
                        let sc = scale_w.min(scale_h);
                        ((sw as f32 * sc) as i32, (sh as f32 * sc) as i32)
                    }
                    Zoom::OneX => (sw, sh),
                    Zoom::TwoX => (sw * 2, sh * 2),
                };
                let dst = Rect::new((b.w - dw) / 2, (b.h - dh) / 2, dw.max(1), dh.max(1));
                d.canvas
                    .blit_scaled(&src.view(), src.bounds(), dst, Filter::Bilinear);
            }
            let mut reg = vibe_gfx::Region::new();
            reg.add(b);
            reg
        });
    }
}

impl App for ViewerApp {
    type Msg = Msg;

    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Canvas(CanvasEvent::Resized(_)) => self.paint(ui),
            Msg::Canvas(CanvasEvent::KeyDown { key: Key::Left, .. }) | Msg::Prev => {
                if !self.paths.is_empty() {
                    self.idx = (self.idx + self.paths.len() - 1) % self.paths.len();
                    self.load_current(ui);
                }
            }
            Msg::Canvas(CanvasEvent::KeyDown { key: Key::Right, .. }) | Msg::Next => {
                if !self.paths.is_empty() {
                    self.idx = (self.idx + 1) % self.paths.len();
                    self.load_current(ui);
                }
            }
            Msg::ToggleZoom => {
                self.zoom = match self.zoom {
                    Zoom::Fit => Zoom::OneX,
                    Zoom::OneX => Zoom::TwoX,
                    Zoom::TwoX => Zoom::Fit,
                };
                let lbl = match self.zoom {
                    Zoom::Fit => "Fit",
                    Zoom::OneX => "1:1",
                    Zoom::TwoX => "2x",
                };
                ui.set_text(self.zoom_btn, lbl);
                self.paint(ui);
            }
            Msg::Canvas(_) => {}
        }
    }
}

fn main() -> i32 {
    vibe_app::run(
        WindowOptions::new("Photos", 640, 480).app("Photos", Icon::Image),
        ViewerApp::new,
    )
}
