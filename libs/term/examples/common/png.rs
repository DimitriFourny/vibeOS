//! Minimal std-only PNG writer (RGBA8, zlib "stored" blocks — no compression) used by the
//! examples and tests to dump surfaces. Converts premultiplied `0xAARRGGBB` to straight RGBA.

#![allow(dead_code)]

use std::io::{self, Write};
use std::path::Path;

fn crc32(data: &[u8], mut crc: u32) -> u32 {
    crc = !crc;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(data, crc32(kind, 0));
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Encodes `width × height` premultiplied pixels (rows `stride` apart) as a PNG.
pub fn encode(width: u32, height: u32, pixels: &[u32], stride: usize) -> Vec<u8> {
    let mut raw = Vec::with_capacity((width as usize * 4 + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0); // filter: none
        for &p in &pixels[y * stride..y * stride + width as usize] {
            let a = p >> 24;
            let un = |c: u32| {
                (c * 255 + a / 2)
                    .checked_div(a)
                    .map_or(0, |v| v.min(255) as u8)
            };
            raw.extend_from_slice(&[
                un((p >> 16) & 255),
                un((p >> 8) & 255),
                un(p & 255),
                a as u8,
            ]);
        }
    }
    // zlib stream with stored deflate blocks.
    let mut z = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65535).peekable();
    if chunks.peek().is_none() {
        z.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    }
    while let Some(c) = chunks.next() {
        let last = chunks.peek().is_none();
        z.push(last as u8);
        z.extend_from_slice(&(c.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(c.len() as u16)).to_le_bytes());
        z.extend_from_slice(c);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &v in &raw {
        a = (a + v as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&((b << 16) | a).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    out
}

/// Writes a PNG file.
pub fn write(
    path: impl AsRef<Path>,
    width: u32,
    height: u32,
    pixels: &[u32],
    stride: usize,
) -> io::Result<()> {
    let mut f = std::fs::File::create(path)?;
    f.write_all(&encode(width, height, pixels, stride))
}

/// Writes a surface as PNG.
pub fn write_surface(path: impl AsRef<Path>, s: &vibe_gfx::Surface<'_>) -> io::Result<()> {
    write(
        path,
        s.width() as u32,
        s.height() as u32,
        s.pixels(),
        s.stride(),
    )
}
