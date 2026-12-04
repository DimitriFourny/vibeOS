//! Pure-Rust `#![no_std]` image decoders (PNG, BMP, PPM) for vibeOS `/bin/viewer`.
//! Zero third-party crates — uses `vibe-flate` for PNG zlib decompression.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::vec;
use alloc::vec::Vec;

pub mod jpeg;

/// Decoded image in vibeOS native `0xAARRGGBB` pixel format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
}

const MAX_DIM: u32 = 4096;
/// 8 megapixels (the iPhone 6 camera), 32 MiB decoded: a header alone cannot ask for more.
pub const MAX_PIXELS: usize = 8 * 1024 * 1024;

/// Rejects a size before anything is allocated for it.
pub(crate) fn check_size(width: u32, height: u32) -> Result<usize, &'static str> {
    if width == 0 || height == 0 || width > MAX_DIM || height > MAX_DIM {
        return Err("image dimensions out of range");
    }
    let px = width as usize * height as usize;
    if px > MAX_PIXELS {
        return Err("image too large (over 8 megapixels)");
    }
    Ok(px)
}

/// `0xAARRGGBB` premultiplied, as the whole graphics stack expects (`vibe_gfx` blends with
/// `src + dst * (1 - a)`): straight alpha would brighten translucent pixels and carry between
/// channels.
fn argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
    let mul = |c: u8| (c as u32 * a as u32 + 127) / 255;
    ((a as u32) << 24) | (mul(r) << 16) | (mul(g) << 8) | mul(b)
}

/// Auto-detects PNG, JPEG, BMP, or binary PPM (P6) and decodes to `0xAARRGGBB`.
pub fn decode_image(bytes: &[u8]) -> Result<DecodedImage, &'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        decode_png(bytes)
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        jpeg::decode_jpeg(bytes)
    } else if bytes.starts_with(b"BM") {
        decode_bmp(bytes)
    } else if bytes.starts_with(b"P6") {
        decode_ppm(bytes)
    } else {
        Err("unsupported image format (expected PNG, JPEG, BMP, or PPM)")
    }
}

fn be32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn le16(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn le32(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (a, b, c) = (a as i32, b as i32, c as i32);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

/// Decodes an 8-bit non-interlaced PNG (Gray, RGB, Indexed/PLTE, Gray+Alpha, RGBA).
pub fn decode_png(bytes: &[u8]) -> Result<DecodedImage, &'static str> {
    if bytes.len() < 33 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("invalid PNG header");
    }
    let mut pos = 8usize;
    let mut width = 0u32;
    let mut height = 0u32;
    let mut color_type = 0u8;
    let mut palette: Vec<[u8; 3]> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat: Vec<u8> = Vec::new();

    while pos + 12 <= bytes.len() {
        let len = be32(bytes, pos).ok_or("truncated PNG chunk")? as usize;
        let ctype = bytes.get(pos + 4..pos + 8).ok_or("truncated chunk type")?;
        let data_start = pos + 8;
        let data_end = data_start.checked_add(len).ok_or("chunk overflow")?;
        if data_end + 4 > bytes.len() {
            return Err("truncated PNG chunk data");
        }
        let data = &bytes[data_start..data_end];
        match ctype {
            b"IHDR" => {
                if data.len() < 13 {
                    return Err("invalid IHDR");
                }
                width = be32(data, 0).unwrap();
                height = be32(data, 4).unwrap();
                let bit_depth = data[8];
                color_type = data[9];
                let interlace = data[12];
                check_size(width, height)?;
                if bit_depth != 8 {
                    return Err("only 8-bit PNG supported");
                }
                if interlace != 0 {
                    return Err("interlaced PNG not supported");
                }
            }
            b"PLTE" => {
                for rgb in data.chunks_exact(3) {
                    palette.push([rgb[0], rgb[1], rgb[2]]);
                }
            }
            b"tRNS" => {
                trns.extend_from_slice(data);
            }
            b"IDAT" => {
                idat.extend_from_slice(data);
            }
            b"IEND" => break,
            _ => {}
        }
        pos = data_end + 4;
    }

    if width == 0 || height == 0 || idat.is_empty() {
        return Err("missing PNG image data");
    }
    let bpp: usize = match color_type {
        0 => 1, // Gray
        2 => 3, // RGB
        3 => 1, // Indexed
        4 => 2, // Gray + Alpha
        6 => 4, // RGBA
        _ => return Err("unsupported PNG color type"),
    };
    let row_bytes = (width as usize).checked_mul(bpp).ok_or("row overflow")?;
    let expected = (row_bytes + 1)
        .checked_mul(height as usize)
        .ok_or("image too large")?;

    // Decompress zlib stream via vibe-flate.
    let mut dec = vibe_flate::zlib::Decoder::new();
    // Grown as data inflates, not reserved from the header: a 100-byte file must not cost
    // the full image size before its first scanline decodes.
    let mut raw = Vec::new();
    let mut out_buf = [0u8; 8192];
    let mut rest = idat.as_slice();
    loop {
        let p = dec.decode(rest, &mut out_buf).map_err(|_| "PNG zlib error")?;
        if p.produced > 0 {
            raw.extend_from_slice(&out_buf[..p.produced]);
            if raw.len() > expected + 64 {
                return Err("PNG decompressed size overflow");
            }
        }
        rest = &rest[p.consumed..];
        if p.consumed == 0 && p.produced == 0 {
            break;
        }
    }
    dec.finish().map_err(|_| "PNG zlib truncated")?;
    if raw.len() < expected {
        return Err("PNG scanlines truncated");
    }

    let mut prev = vec![0u8; row_bytes];
    let mut cur = vec![0u8; row_bytes];
    let total_px = check_size(width, height)?;
    let mut pixels = Vec::with_capacity(total_px);

    for y in 0..height as usize {
        let off = y * (row_bytes + 1);
        let filter = raw[off];
        let src = &raw[off + 1..off + 1 + row_bytes];
        for x in 0..row_bytes {
            let a = if x >= bpp { cur[x - bpp] } else { 0 };
            let b = prev[x];
            let c = if x >= bpp { prev[x - bpp] } else { 0 };
            cur[x] = match filter {
                0 => src[x],
                1 => src[x].wrapping_add(a),
                2 => src[x].wrapping_add(b),
                3 => src[x].wrapping_add(((a as u16 + b as u16) >> 1) as u8),
                4 => src[x].wrapping_add(paeth(a, b, c)),
                _ => return Err("invalid PNG filter"),
            };
        }
        match color_type {
            0 => {
                for &g in &cur {
                    pixels.push(0xFF00_0000 | ((g as u32) << 16) | ((g as u32) << 8) | g as u32);
                }
            }
            2 => {
                for rgb in cur.chunks_exact(3) {
                    pixels.push(
                        0xFF00_0000
                            | ((rgb[0] as u32) << 16)
                            | ((rgb[1] as u32) << 8)
                            | rgb[2] as u32,
                    );
                }
            }
            3 => {
                for &idx in &cur {
                    let [r, g, b] = palette.get(idx as usize).copied().unwrap_or([0, 0, 0]);
                    let a = trns.get(idx as usize).copied().unwrap_or(255);
                    pixels.push(argb(a, r, g, b));
                }
            }
            4 => {
                for ga in cur.chunks_exact(2) {
                    pixels.push(argb(ga[1], ga[0], ga[0], ga[0]));
                }
            }
            6 => {
                for rgba in cur.chunks_exact(4) {
                    pixels.push(argb(rgba[3], rgba[0], rgba[1], rgba[2]));
                }
            }
            _ => unreachable!(),
        }
        core::mem::swap(&mut prev, &mut cur);
    }

    Ok(DecodedImage { width, height, pixels })
}

/// Decodes an uncompressed 24-bit or 32-bit BMP.
pub fn decode_bmp(bytes: &[u8]) -> Result<DecodedImage, &'static str> {
    if bytes.len() < 54 || &bytes[0..2] != b"BM" {
        return Err("invalid BMP header");
    }
    let data_off = le32(bytes, 10).ok_or("bad BMP offset")? as usize;
    let w = le32(bytes, 18).ok_or("bad BMP width")? as i32;
    let h_raw = le32(bytes, 22).ok_or("bad BMP height")? as i32;
    let bpp = le16(bytes, 28).ok_or("bad BMP bpp")?;
    let comp = le32(bytes, 30).ok_or("bad BMP comp")?;
    if comp != 0 || (bpp != 24 && bpp != 32) {
        return Err("only uncompressed 24/32-bit BMP supported");
    }
    let top_down = h_raw < 0;
    let width = w.unsigned_abs();
    let height = h_raw.unsigned_abs();
    let total_px = check_size(width, height)?;
    let bytes_per_px = (bpp / 8) as usize;
    let stride = (width as usize * bytes_per_px).next_multiple_of(4);
    let end = stride
        .checked_mul(height as usize)
        .and_then(|n| n.checked_add(data_off))
        .ok_or("BMP size overflow")?;
    if end > bytes.len() {
        return Err("BMP pixel data truncated");
    }
    // Most 32-bit BMPs are xRGB: an alpha byte that is 0 everywhere means "no alpha".
    let has_alpha = bytes_per_px == 4
        && (0..height as usize).any(|row| {
            let r = &bytes[data_off + row * stride..data_off + row * stride + width as usize * 4];
            r.chunks_exact(4).any(|p| p[3] != 0)
        });
    let mut pixels = vec![0u32; total_px];
    for row in 0..height as usize {
        let dst_y = if top_down { row } else { height as usize - 1 - row };
        let src_row = &bytes[data_off + row * stride..data_off + (row + 1) * stride];
        for x in 0..width as usize {
            let o = x * bytes_per_px;
            let a = if has_alpha { src_row[o + 3] } else { 255 };
            pixels[dst_y * width as usize + x] = argb(a, src_row[o + 2], src_row[o + 1], src_row[o]);
        }
    }
    Ok(DecodedImage { width, height, pixels })
}

/// Decodes a binary PPM (`P6`).
pub fn decode_ppm(bytes: &[u8]) -> Result<DecodedImage, &'static str> {
    if !bytes.starts_with(b"P6") {
        return Err("invalid PPM magic");
    }
    let mut i = 2usize;
    let mut nums = [0u32; 3];
    for slot in &mut nums {
        while i < bytes.len() {
            if bytes[i] == b'#' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            } else if bytes[i].is_ascii_whitespace() {
                i += 1;
            } else {
                break;
            }
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let s = core::str::from_utf8(bytes.get(start..i).ok_or("bad PPM")?).map_err(|_| "bad PPM")?;
        *slot = s.parse().map_err(|_| "bad PPM number")?;
    }
    if i >= bytes.len() || !bytes[i].is_ascii_whitespace() {
        return Err("bad PPM header");
    }
    i += 1;
    let (width, height, maxval) = (nums[0], nums[1], nums[2]);
    check_size(width, height)?;
    if maxval != 255 {
        return Err("unsupported PPM parameters");
    }
    let need = (width as usize) * (height as usize) * 3;
    let rgb = bytes.get(i..i + need).ok_or("PPM pixel data truncated")?;
    let mut pixels = Vec::with_capacity((width as usize) * (height as usize));
    for px in rgb.chunks_exact(3) {
        pixels.push(0xFF00_0000 | ((px[0] as u32) << 16) | ((px[1] as u32) << 8) | px[2] as u32);
    }
    Ok(DecodedImage { width, height, pixels })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bmp32(px: [u8; 4]) -> Vec<u8> {
        let mut b = vec![0u8; 54];
        b[0..2].copy_from_slice(b"BM");
        b[10..14].copy_from_slice(&54u32.to_le_bytes());
        b[18..22].copy_from_slice(&1u32.to_le_bytes());
        b[22..26].copy_from_slice(&1u32.to_le_bytes());
        b[28..30].copy_from_slice(&32u16.to_le_bytes());
        b.extend_from_slice(&px);
        b
    }

    #[test]
    fn bmp32_without_alpha_is_opaque() {
        let img = decode_bmp(&bmp32([0x30, 0x20, 0x10, 0x00])).unwrap();
        assert_eq!(img.pixels, vec![0xFF10_2030]);
    }

    #[test]
    fn bmp32_alpha_is_premultiplied() {
        let img = decode_bmp(&bmp32([0xff, 0xff, 0xff, 0x80])).unwrap();
        assert_eq!(img.pixels, vec![0x8080_8080]);
    }

    #[test]
    fn oversized_headers_are_refused_before_allocating() {
        // PNG IHDR announcing 4096x4096 (16 MP).
        let mut png = Vec::from(&[0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a][..]);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&4096u32.to_be_bytes());
        png.extend_from_slice(&4096u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
        assert!(decode_png(&png).is_err());
        // JPEG SOF0 announcing 4096x4096.
        let jpg = [
            0xff, 0xd8, 0xff, 0xc0, 0x00, 0x11, 8, 0x10, 0x00, 0x10, 0x00, 3, 1, 0x11, 0, 2,
            0x11, 0, 3, 0x11, 0, 0xff, 0xd9,
        ];
        assert!(jpeg::decode_jpeg(&jpg).is_err());
    }

    #[test]
    fn decodes_ppm_p6() {
        let ppm = b"P6\n2 1\n255\n\xff\x00\x00\x00\xff\x00";
        let img = decode_image(ppm).unwrap();
        assert_eq!(img.width, 2);
        assert_eq!(img.height, 1);
        assert_eq!(img.pixels, alloc::vec![0xFFFF_0000, 0xFF00_FF00]);
    }

    #[test]
    fn decodes_real_iphone6_png() {
        let png = include_bytes!("../../../docs/screenshots/iphone6-home.png");
        let img = decode_image(png).unwrap();
        assert_eq!(img.width, 750);
        assert_eq!(img.height, 1334);
        assert_eq!(img.pixels.len(), 750 * 1334);
    }
}
