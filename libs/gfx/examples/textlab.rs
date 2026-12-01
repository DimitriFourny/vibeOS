//! Text rendering comparison sheet: contrast settings × sizes × dark/light backgrounds.
//!
//! `cargo run -p vibe-gfx --example textlab --release -- out.png`

#[path = "common/png.rs"]
mod png;

use vibe_gfx::*;

fn main() {
    let out = std::env::args().nth(1).unwrap_or_else(|| "target/gfx-textlab.png".into());
    let lato = Font::from_bytes(include_bytes!("../../../assets/fonts/Lato-Regular.ttf")).unwrap();
    let mono = Font::from_bytes(include_bytes!("../../../assets/fonts/SourceCodePro-Regular.ttf")).unwrap();
    let contrasts = [0.0f32, 0.3, 0.5, 0.8];
    let mut s = Surface::new(1000, 130 * contrasts.len() as i32);
    let mut c = s.canvas();
    for (row, &k) in contrasts.iter().enumerate() {
        let mut cache = GlyphCache::new(256 * 1024);
        cache.set_text_contrast(k);
        let y0 = row as i32 * 130;
        c.fill_rect(Rect::new(0, y0, 500, 130), Color::hex(0xFBFBFD));
        c.fill_rect(Rect::new(500, y0, 500, 130), Color::hex(0x1C1D24));
        for (i, size) in [12.0f32, 13.0, 14.0, 16.0].iter().enumerate() {
            let y = y0 + 22 + i as i32 * 24;
            let t = format!("{k:.1} {size}px The quick brown fox jumps; g@&8%");
            draw_text(&mut c, &mut cache, &TextStyle::new(&lato, *size, Color::hex(0x23242B)), Point::new(8, y), &t);
            let f = if i == 3 { &mono } else { &lato };
            draw_text(&mut c, &mut cache, &TextStyle::new(f, *size, Color::hex(0xD6D8E0)), Point::new(508, y), &t);
        }
    }
    png::write_surface(&out, &s).unwrap();
}
