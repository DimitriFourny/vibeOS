//! Font parsing, rasterization sweeps, text measurement and malformed-input robustness.

use vibe_gfx::*;

const FONTS: [(&str, &[u8]); 4] = [
    ("Lato-Regular", include_bytes!("../../../assets/fonts/Lato-Regular.ttf")),
    ("Lato-Light", include_bytes!("../../../assets/fonts/Lato-Light.ttf")),
    ("SourceCodePro-Regular", include_bytes!("../../../assets/fonts/SourceCodePro-Regular.ttf")),
    ("SourceCodePro-Bold", include_bytes!("../../../assets/fonts/SourceCodePro-Bold.ttf")),
];

#[test]
fn parse_all_fonts() {
    for (name, data) in FONTS {
        let f = Font::from_bytes(data).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(f.num_glyphs() > 200, "{name}");
        assert!(matches!(f.units_per_em(), 1000 | 2000), "{name}");
        let m = f.line_metrics(16.0);
        assert!(m.ascent > 12.0 && m.ascent < 18.0 && m.descent > 2.0 && m.descent < 7.0, "{name} {m:?}");
        assert!(f.x_height() > 0 && f.cap_height() > f.x_height(), "{name}");
        // Owned variant parses identically.
        let owned = Font::from_vec(data.to_vec()).unwrap();
        assert_eq!(owned.id(), f.id());
    }
    let ids: Vec<u32> = FONTS.iter().map(|(_, d)| Font::from_bytes(d).unwrap().id()).collect();
    for i in 0..ids.len() {
        for j in i + 1..ids.len() {
            assert_ne!(ids[i], ids[j]);
        }
    }
}

#[test]
fn latin1_and_wide_sweep_rasterize() {
    for (name, data) in FONTS {
        let f = Font::from_bytes(data).unwrap();
        let mut mapped = 0;
        for cp in (0x20u32..0x7F).chain(0xA0..0x100) {
            let c = char::from_u32(cp).unwrap();
            let g = f.glyph_index(c).unwrap_or_else(|| panic!("{name}: no glyph for U+{cp:04X}"));
            mapped += 1;
            for size in [11.0f32, 14.0, 32.0] {
                let b = f.rasterize(g, size, 0.25);
                if c.is_whitespace() || cp == 0xA0 || cp == 0xAD {
                    continue;
                }
                let b = b.unwrap_or_else(|| panic!("{name}: U+{cp:04X} rendered empty"));
                let ink: u32 = b.mask.data().iter().map(|&v| v as u32).sum();
                assert!(ink > 0, "{name}: U+{cp:04X} has no ink");
                // The bitmap sits around the baseline at a plausible place.
                assert!(b.top > -(size as i32) * 2 && b.top + b.mask.height() < size as i32, "{name} U+{cp:04X}");
            }
        }
        assert_eq!(mapped, 95 + 96);
        // Wider sweep: every BMP code point the font maps must rasterize without panicking.
        let mut count = 0;
        for cp in 0x100u32..0x10000 {
            let Some(c) = char::from_u32(cp) else { continue };
            if let Some(g) = f.glyph_index(c) {
                assert!(g < f.num_glyphs());
                let _ = f.rasterize(g, 13.0, 0.5);
                count += 1;
            }
        }
        // And every glyph id directly (covers unmapped glyphs and composites).
        for g in 0..f.num_glyphs() {
            let _ = f.rasterize(g, 12.0, 0.0);
            let _ = f.glyph_metrics(g);
        }
        eprintln!("{name}: {count} mapped code points above U+00FF");
    }
}

#[test]
fn composite_glyphs_match_their_parts() {
    // 'é' is a composite of 'e' and an acute accent in Lato: its ink must contain e's ink.
    let f = Font::from_bytes(FONTS[0].1).unwrap();
    let e = f.rasterize(f.glyph_index('e').unwrap(), 40.0, 0.0).unwrap();
    let ea = f.rasterize(f.glyph_index('é').unwrap(), 40.0, 0.0).unwrap();
    let ink = |b: &GlyphBitmap| b.mask.data().iter().map(|&v| v as u64).sum::<u64>();
    assert!(ink(&ea) > ink(&e) + 1000);
    assert!(ea.top < e.top - 5, "accent must extend above the e");
    // Bottom rows (the bowl of the e) are identical.
    assert_eq!(ea.top + ea.mask.height(), e.top + e.mask.height());
    for c in ['ü', 'ñ', 'Å', 'Ç', 'ø'] {
        let g = f.glyph_index(c).unwrap();
        assert!(f.rasterize(g, 20.0, 0.0).is_some(), "{c}");
    }
}

#[test]
fn kerning_and_measurement() {
    let lato = Font::from_bytes(FONTS[0].1).unwrap();
    let (a, v) = (lato.glyph_index('A').unwrap(), lato.glyph_index('V').unwrap());
    assert!(lato.kerning(a, v) < 0, "Lato kerns AV");
    let st = TextStyle::new(&lato, 20.0, Color::BLACK);
    let no_kern = TextStyle { kerning: false, ..st };
    assert!(measure(&st, "AVAVAV") < measure(&no_kern, "AVAVAV") - 3.0);
    // Measurement is additive for unkerned text.
    let w1 = measure(&no_kern, "Hello, ");
    let w2 = measure(&no_kern, "world");
    assert!((measure(&no_kern, "Hello, world") - (w1 + w2)).abs() < 1e-3);
    assert_eq!(measure(&st, ""), 0.0);
    // Monospace: every ASCII glyph has the same advance.
    let mono = Font::from_bytes(FONTS[2].1).unwrap();
    let ms = TextStyle::new(&mono, 13.0, Color::BLACK);
    let one = measure(&ms, "m");
    assert!((measure(&ms, "il1|.MW@") - 8.0 * one).abs() < 1e-3);
    // draw_text returns exactly what measure says, regardless of clipping or position.
    let mut cache = GlyphCache::new(64 * 1024);
    let mut s = Surface::new(120, 30);
    for text in ["Hello, world", "AVA Ta", "tab\there", "é ü ñ — “q”", "\u{4E2D}x"] {
        for x in [-50, 3, 100] {
            let w = draw_text(&mut s.canvas(), &mut cache, &st, Point::new(x, 20), text);
            assert!((w - measure(&st, text)).abs() < 1e-3, "{text}");
        }
    }
    // Tab = 4 spaces, control characters are zero-width.
    assert!((measure(&st, "\t") - 4.0 * measure(&st, " ")).abs() < 1e-3);
    assert_eq!(measure(&st, "a\u{7}b"), measure(&st, "ab"));
}

#[test]
fn elision() {
    let lato = Font::from_bytes(FONTS[0].1).unwrap();
    let st = TextStyle::new(&lato, 14.0, Color::BLACK);
    let text = "The quick brown fox jumps over the lazy dog";
    let full = measure(&st, text);
    let e = elide(&st, text, full + 1.0);
    assert_eq!((e.len, e.ellipsis), (text.len(), false));
    for max in [12.0f32, 40.0, 100.0, 200.0, full - 1.0] {
        let e = elide(&st, text, max);
        assert!(e.ellipsis);
        assert!(text.is_char_boundary(e.len));
        assert!(e.width <= max + 1e-3, "{max} {e:?}");
        assert!(!text[..e.len].ends_with(' '));
    }
    let tiny = elide(&st, text, 2.0);
    assert_eq!(tiny.len, 0);
    // Multi-byte input cuts on char boundaries.
    let e = elide(&st, "ééééééééééééééééééé", 50.0);
    assert!(e.len.is_multiple_of(2));
    let mut cache = GlyphCache::new(64 * 1024);
    let mut s = Surface::new(200, 30);
    let w = draw_text_elided(&mut s.canvas(), &mut cache, &st, Point::new(0, 20), text, 100.0);
    assert!(w <= 100.0 + 1e-3 && w > 50.0);
    // Nothing drawn right of the limit.
    for y in 0..30 {
        for x in 101..200 {
            assert_eq!(s.pixel(x, y), Some(0));
        }
    }
}

#[test]
fn text_baseline_and_subpixel() {
    let lato = Font::from_bytes(FONTS[0].1).unwrap();
    let st = TextStyle::new(&lato, 16.0, Color::BLACK);
    let mut cache = GlyphCache::new(64 * 1024);
    let mut s = Surface::new(40, 40);
    draw_text(&mut s.canvas(), &mut cache, &st, Point::new(5, 25), "H");
    // 'H' sits on the baseline: row 24 has ink, row 25 (below baseline) has none.
    let row_ink = |y: i32| (0..40).map(|x| s.pixel(x, y).unwrap() >> 24).sum::<u32>();
    assert!(row_ink(24) > 255 * 3);
    assert_eq!(row_ink(25), 0);
    // Cap height ≈ 0.72 em → ~11-12 px of ink above the baseline.
    let top = (0..40).find(|&y| row_ink(y) > 0).unwrap();
    assert!((13..=14).contains(&top), "{top}");
}

/// Truncated and corrupted fonts must never panic, whatever the API used afterwards.
#[test]
fn malformed_fonts_never_panic() {
    fn exercise(f: &Font<'_>, cache: &mut GlyphCache) {
        let st = TextStyle::new(f, 13.0, Color::BLACK);
        let mut s = Surface::new(64, 24);
        let _ = draw_text(&mut s.canvas(), cache, &st, Point::new(0, 16), "Hag&é\u{FFFD}");
        let _ = measure(&st, "AVWaÅ");
        let _ = f.line_metrics(13.0);
        for g in (0..f.num_glyphs().min(64)).chain([f.num_glyphs(), u16::MAX]) {
            let _ = f.glyph_metrics(g);
            let _ = f.kerning(g, g.wrapping_add(1));
            let _ = f.rasterize(g, 12.0, 0.3);
        }
        for c in ['A', 'é', '€', '\u{1F600}', '\u{10FFFF}'] {
            let _ = f.glyph_index(c);
        }
    }
    let mut cache = GlyphCache::new(32 * 1024);
    for (name, data) in FONTS {
        // Truncation at many lengths (dense near the start where the directory lives).
        let mut lens: Vec<usize> = (0..200).collect();
        lens.extend((200..data.len()).step_by(1499));
        for len in lens {
            if let Ok(f) = Font::from_bytes(&data[..len]) {
                exercise(&f, &mut cache);
            }
        }
        // Random byte corruption.
        let mut seed = 0x1234_5678u32 ^ data.len() as u32;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        // Byte ranges worth hitting: table directory, and the start of each of these tables.
        let table = |tag: &[u8]| -> (usize, usize) {
            let n = u16::from_be_bytes([data[4], data[5]]) as usize;
            (0..n)
                .find(|i| &data[12 + 16 * i..16 + 16 * i] == tag)
                .map(|i| {
                    let r = 12 + 16 * i;
                    let off = u32::from_be_bytes(data[r + 8..r + 12].try_into().unwrap()) as usize;
                    let len = u32::from_be_bytes(data[r + 12..r + 16].try_into().unwrap()) as usize;
                    (off, len.min(4096))
                })
                .unwrap_or((0, 400))
        };
        let targets = [(0, 400), table(b"glyf"), table(b"loca"), table(b"cmap"), table(b"hmtx"), table(b"kern")];
        let mut parsed = 0;
        for round in 0..600 {
            let mut d = data.to_vec();
            let n = 1 + rnd() % 32;
            let (off, len) = targets[round % targets.len()];
            for _ in 0..n {
                let i = if round % 7 == 6 { rnd() as usize % d.len() } else { off + rnd() as usize % len.max(1) };
                if i < d.len() {
                    d[i] = rnd() as u8;
                }
            }
            if let Ok(f) = Font::from_bytes(&d) {
                exercise(&f, &mut cache);
                parsed += 1;
            }
        }
        assert!(parsed > 300, "{name}: only {parsed} corrupted fonts parsed; fuzzing too shallow");
        // Garbage of every small size.
        for len in 0..64 {
            let junk: Vec<u8> = (0..len).map(|i| (i * 37 + 1) as u8).collect();
            assert!(Font::from_bytes(&junk).is_err());
        }
        eprintln!("{name}: fuzz ok ({parsed} corrupted fonts parsed and exercised)");
    }
    let mut otto = FONTS[0].1.to_vec();
    otto[..4].copy_from_slice(b"OTTO");
    assert_eq!(Font::from_bytes(&otto).err(), Some(FontError::Unsupported));
}
