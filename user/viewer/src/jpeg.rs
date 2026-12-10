//! Pure-Rust `#![no_std]` Baseline DCT (`SOF0`) JPEG decoder (zero dependencies, no `libm`).
//! Supports 8-bit grayscale and YCbCr (4:4:4, 4:2:2, 4:2:0) with restart markers.

use alloc::vec;
use alloc::vec::Vec;

use crate::DecodedImage;

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10,
    17, 24, 32, 25, 18, 11, 4, 5,
    12, 19, 26, 33, 40, 48, 41, 34,
    27, 20, 13, 6, 7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36,
    29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46,
    53, 60, 61, 54, 47, 55, 62, 63,
];

#[derive(Clone, Default)]
struct HuffTable {
    valid: bool,
    max_code: [i32; 17],
    val_offset: [i32; 17],
    values: Vec<u8>,
}

impl HuffTable {
    fn build(&mut self, counts: &[u8; 16], vals: &[u8]) {
        self.values.clear();
        self.values.extend_from_slice(vals);
        let mut code = 0i32;
        let mut idx = 0i32;
        for bits in 1..=16 {
            let c = counts[bits - 1] as i32;
            if c == 0 {
                self.max_code[bits] = -1;
            } else {
                self.val_offset[bits] = idx - code;
                idx += c;
                code += c;
                self.max_code[bits] = code - 1;
            }
            code <<= 1;
        }
        self.valid = true;
    }
}

#[derive(Clone, Copy, Default)]
struct Component {
    id: u8,
    h_samp: u8,
    v_samp: u8,
    qt_id: usize,
    dc_id: usize,
    ac_id: usize,
    dc_pred: i32,
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u32,
    bits: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos, buf: 0, bits: 0 }
    }

    fn next_byte(&mut self) -> Option<u8> {
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            self.pos += 1;
            if b != 0xff {
                return Some(b);
            }
            if self.pos >= self.data.len() {
                return None;
            }
            let next = self.data[self.pos];
            if next == 0x00 {
                self.pos += 1;
                return Some(0xff);
            } else if next == 0xff {
                continue;
            } else {
                // Rewind before marker (e.g. RSTn / EOI).
                self.pos -= 1;
                return None;
            }
        }
        None
    }

    fn fill(&mut self) {
        while self.bits <= 24 {
            if let Some(b) = self.next_byte() {
                self.buf = (self.buf << 8) | (b as u32);
                self.bits += 8;
            } else {
                break;
            }
        }
    }

    fn read_bit(&mut self) -> Result<u32, &'static str> {
        if self.bits == 0 {
            self.fill();
            if self.bits == 0 {
                return Err("JPEG unexpected EOF");
            }
        }
        self.bits -= 1;
        Ok((self.buf >> self.bits) & 1)
    }

    fn read_bits(&mut self, n: u8) -> Result<u32, &'static str> {
        if n == 0 {
            return Ok(0);
        }
        if self.bits < n {
            self.fill();
            if self.bits < n {
                return Err("JPEG unexpected EOF");
            }
        }
        self.bits -= n;
        Ok((self.buf >> self.bits) & ((1u32 << n) - 1))
    }

    fn decode_huff(&mut self, t: &HuffTable) -> Result<u8, &'static str> {
        if !t.valid {
            return Err("JPEG missing Huffman table");
        }
        let mut code = 0i32;
        for bits in 1..=16 {
            code = (code << 1) | (self.read_bit()? as i32);
            if code <= t.max_code[bits] {
                let idx = (code + t.val_offset[bits]) as usize;
                return t.values.get(idx).copied().ok_or("JPEG bad Huffman index");
            }
        }
        Err("JPEG invalid Huffman code")
    }

    fn skip_restart(&mut self) {
        self.buf = 0;
        self.bits = 0;
        while self.pos + 1 < self.data.len() && self.data[self.pos] == 0xff {
            let m = self.data[self.pos + 1];
            if (0xd0..=0xd7).contains(&m) {
                self.pos += 2;
                break;
            } else if m == 0xff {
                self.pos += 1;
            } else {
                break;
            }
        }
    }
}

fn receive_extend(br: &mut BitReader<'_>, n: u8) -> Result<i32, &'static str> {
    if n == 0 {
        return Ok(0);
    }
    // Baseline magnitudes: DC categories <= 11, AC sizes <= 10. A crafted Huffman table can
    // name up to 255, where `1 << n` overflows.
    if n > 15 {
        return Err("invalid JPEG coefficient size");
    }
    let v = br.read_bits(n)? as i32;
    if v < (1 << (n - 1)) {
        Ok(v - ((1 << n) - 1))
    } else {
        Ok(v)
    }
}

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// Exact integer 8x8 2D IDCT using 12-bit fixed-point cosine table (no `libm` required).
/// `COS[u][x] = round(cos((2x+1)*u*pi/16) * (u==0 ? 1/sqrt(2) : 1) * 1024)`.
const IDCT_COS: [[i32; 8]; 8] = [
    [724, 724, 724, 724, 724, 724, 724, 724],
    [1004, 851, 569, 200, -200, -569, -851, -1004],
    [946, 392, -392, -946, -946, -392, 392, 946],
    [851, -200, -1004, -569, 569, 1004, 200, -851],
    [724, -724, -724, 724, 724, -724, -724, 724],
    [569, -1004, 200, 851, -851, -200, 1004, -569],
    [392, -946, 946, -392, -392, 946, -946, 392],
    [200, -569, 851, -1004, 1004, -851, 569, -200],
];

fn idct_8x8(block: &[i32; 64], out: &mut [u8; 64]) {
    let mut tmp = [0i64; 64];
    // 1D IDCT on rows
    for y in 0..8 {
        let row = y * 8;
        for x in 0..8 {
            // i64: dequantized coefficients from a hostile file are unbounded.
            let mut sum = 0i64;
            for u in 0..8 {
                let c = block[row + u];
                if c != 0 {
                    sum += c as i64 * IDCT_COS[u][x] as i64;
                }
            }
            tmp[row + x] = (sum + 512) >> 10;
        }
    }
    // 1D IDCT on columns (overall scale factor is 1/4 = >> 2 after two >> 10 shifts)
    for x in 0..8 {
        for y in 0..8 {
            let mut sum = 0i64;
            for v in 0..8 {
                let c = tmp[v * 8 + x];
                if c != 0 {
                    sum = sum.saturating_add(c.saturating_mul(IDCT_COS[v][y] as i64));
                }
            }
            let val = sum.saturating_add(2048) >> 12;
            out[y * 8 + x] = clamp_u8(val.clamp(-1024, 1024) as i32 + 128);
        }
    }
}

/// Decodes a Baseline DCT (`SOF0`) JPEG to `0xFFRRGGBB`.
pub fn decode_jpeg(bytes: &[u8]) -> Result<DecodedImage, &'static str> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return Err("invalid JPEG header");
    }
    let mut pos = 2usize;
    let mut qtables = [[1u16; 64]; 4];
    let mut dc_tables: [HuffTable; 4] = Default::default();
    let mut ac_tables: [HuffTable; 4] = Default::default();
    let mut width = 0u32;
    let mut height = 0u32;
    let mut comps = [Component::default(); 3];
    let mut ncomp = 0usize;
    let mut restart_interval = 0u16;

    while pos + 2 <= bytes.len() {
        while pos < bytes.len() && bytes[pos] != 0xff {
            pos += 1;
        }
        while pos < bytes.len() && bytes[pos] == 0xff {
            pos += 1;
        }
        if pos >= bytes.len() {
            break;
        }
        let marker = bytes[pos];
        pos += 1;
        if marker == 0xd9 {
            break; // EOI
        }
        if marker == 0x00 || (0xd0..=0xd8).contains(&marker) {
            continue;
        }
        if pos + 2 > bytes.len() {
            return Err("truncated JPEG marker");
        }
        let seg_len = u16::from_be_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if seg_len < 2 || pos + seg_len > bytes.len() {
            return Err("invalid JPEG segment length");
        }
        let seg = &bytes[pos + 2..pos + seg_len];
        pos += seg_len;

        match marker {
            0xdb => {
                // DQT
                let mut i = 0;
                while i < seg.len() {
                    let info = seg[i];
                    i += 1;
                    let prec = info >> 4;
                    let id = (info & 0x0f) as usize;
                    if id >= 4 || prec > 1 {
                        return Err("unsupported JPEG DQT");
                    }
                    if prec == 0 {
                        if i + 64 > seg.len() {
                            return Err("truncated DQT");
                        }
                        for k in 0..64 {
                            qtables[id][ZIGZAG[k]] = seg[i + k] as u16;
                        }
                        i += 64;
                    } else {
                        if i + 128 > seg.len() {
                            return Err("truncated 16-bit DQT");
                        }
                        for k in 0..64 {
                            qtables[id][ZIGZAG[k]] =
                                u16::from_be_bytes([seg[i + k * 2], seg[i + k * 2 + 1]]);
                        }
                        i += 128;
                    }
                }
            }
            0xc4 => {
                // DHT
                let mut i = 0;
                while i + 17 <= seg.len() {
                    let info = seg[i];
                    i += 1;
                    let tc = info >> 4;
                    let th = (info & 0x0f) as usize;
                    if th >= 4 || tc > 1 {
                        return Err("invalid JPEG DHT");
                    }
                    let mut counts = [0u8; 16];
                    counts.copy_from_slice(&seg[i..i + 16]);
                    i += 16;
                    let total: usize = counts.iter().map(|&c| c as usize).sum();
                    if i + total > seg.len() {
                        return Err("truncated JPEG DHT");
                    }
                    let vals = &seg[i..i + total];
                    i += total;
                    if tc == 0 {
                        dc_tables[th].build(&counts, vals);
                    } else {
                        ac_tables[th].build(&counts, vals);
                    }
                }
            }
            0xc0 => {
                // SOF0 (Baseline DCT)
                if seg.len() < 6 || seg[0] != 8 {
                    return Err("only 8-bit baseline JPEG supported");
                }
                height = u16::from_be_bytes([seg[1], seg[2]]) as u32;
                width = u16::from_be_bytes([seg[3], seg[4]]) as u32;
                ncomp = seg[5] as usize;
                crate::check_size(width, height)?;
                if ncomp != 1 && ncomp != 3 {
                    return Err("only 1 or 3 component JPEG supported");
                }
                if seg.len() < 6 + ncomp * 3 {
                    return Err("truncated SOF0");
                }
                for c in 0..ncomp {
                    let o = 6 + c * 3;
                    let samp = seg[o + 1];
                    let h = samp >> 4;
                    let v = samp & 0x0f;
                    let qt = seg[o + 2] as usize;
                    if h == 0 || v == 0 || h > 2 || v > 2 || qt >= 4 {
                        return Err("unsupported JPEG sampling factor");
                    }
                    comps[c] = Component {
                        id: seg[o],
                        h_samp: h,
                        v_samp: v,
                        qt_id: qt,
                        dc_id: 0,
                        ac_id: 0,
                        dc_pred: 0,
                    };
                }
            }
            0xc2 => return Err("progressive JPEG not supported yet"),
            0xdd => {
                if seg.len() >= 2 {
                    restart_interval = u16::from_be_bytes([seg[0], seg[1]]);
                }
            }
            0xda => {
                // SOS — start of scan
                if width == 0 || height == 0 || ncomp == 0 {
                    return Err("SOS before SOF0");
                }
                if seg.is_empty() || seg[0] as usize != ncomp || seg.len() < 1 + ncomp * 2 {
                    return Err("invalid SOS");
                }
                for k in 0..ncomp {
                    let cid = seg[1 + k * 2];
                    let td_ta = seg[2 + k * 2];
                    let dc = (td_ta >> 4) as usize;
                    let ac = (td_ta & 0x0f) as usize;
                    if dc >= 4 || ac >= 4 {
                        return Err("invalid SOS table id");
                    }
                    if let Some(c) = comps[..ncomp].iter_mut().find(|c| c.id == cid) {
                        c.dc_id = dc;
                        c.ac_id = ac;
                    }
                }
                return decode_scan(
                    bytes,
                    pos,
                    width,
                    height,
                    &mut comps[..ncomp],
                    &qtables,
                    &dc_tables,
                    &ac_tables,
                    restart_interval,
                );
            }
            _ => {}
        }
    }
    Err("JPEG missing scan data")
}

#[allow(clippy::too_many_arguments)]
fn decode_scan(
    bytes: &[u8],
    pos: usize,
    width: u32,
    height: u32,
    comps: &mut [Component],
    qtables: &[[u16; 64]; 4],
    dc_tables: &[HuffTable; 4],
    ac_tables: &[HuffTable; 4],
    restart_interval: u16,
) -> Result<DecodedImage, &'static str> {
    let max_h = comps.iter().map(|c| c.h_samp as usize).max().unwrap_or(1);
    let max_v = comps.iter().map(|c| c.v_samp as usize).max().unwrap_or(1);
    let mcu_w = max_h * 8;
    let mcu_h = max_v * 8;
    let mcus_x = (width as usize).div_ceil(mcu_w);
    let mcus_y = (height as usize).div_ceil(mcu_h);

    let mut br = BitReader::new(bytes, pos);
    let mut pixels = vec![0xFF00_0000u32; (width as usize) * (height as usize)];
    let mut mcu_buf = [[[128u8; 64]; 4]; 3];
    let mut mcu_count = 0u32;

    for my in 0..mcus_y {
        for mx in 0..mcus_x {
            if restart_interval > 0 && mcu_count > 0 && (mcu_count % restart_interval as u32) == 0 {
                br.skip_restart();
                for c in comps.iter_mut() {
                    c.dc_pred = 0;
                }
            }
            for (ci, c) in comps.iter_mut().enumerate() {
                let blocks = (c.h_samp as usize) * (c.v_samp as usize);
                for bi in 0..blocks {
                    let mut coeffs = [0i32; 64];
                    let cat = br.decode_huff(&dc_tables[c.dc_id])?;
                    let diff = receive_extend(&mut br, cat)?;
                    c.dc_pred = c.dc_pred.wrapping_add(diff);
                    coeffs[0] = c.dc_pred.wrapping_mul(qtables[c.qt_id][0] as i32);

                    let mut k = 1usize;
                    while k < 64 {
                        let rs = br.decode_huff(&ac_tables[c.ac_id])?;
                        if rs == 0 {
                            break; // EOB
                        }
                        let run = (rs >> 4) as usize;
                        let size = rs & 0x0f;
                        if rs == 0xf0 {
                            k += 16;
                            continue;
                        }
                        k += run;
                        if k >= 64 {
                            break;
                        }
                        let val = receive_extend(&mut br, size)?;
                        let zz = ZIGZAG[k];
                        coeffs[zz] = val.wrapping_mul(qtables[c.qt_id][zz] as i32);
                        k += 1;
                    }
                    idct_8x8(&coeffs, &mut mcu_buf[ci][bi]);
                }
            }

            // Convert MCU to RGB pixels.
            for py in 0..mcu_h {
                let y = my * mcu_h + py;
                if y >= height as usize {
                    break;
                }
                for px in 0..mcu_w {
                    let x = mx * mcu_w + px;
                    if x >= width as usize {
                        break;
                    }
                    let sample = |ci: usize, h_s: usize, v_s: usize| -> i32 {
                        let sx = (px * h_s) / max_h;
                        let sy = (py * v_s) / max_v;
                        let bi = (sy / 8) * h_s + (sx / 8);
                        mcu_buf[ci][bi][(sy & 7) * 8 + (sx & 7)] as i32
                    };
                    let px_u32 = if comps.len() == 1 {
                        let g = sample(0, comps[0].h_samp as usize, comps[0].v_samp as usize) as u32;
                        0xFF00_0000 | (g << 16) | (g << 8) | g
                    } else {
                        let yv = sample(0, comps[0].h_samp as usize, comps[0].v_samp as usize);
                        let cb = sample(1, comps[1].h_samp as usize, comps[1].v_samp as usize) - 128;
                        let cr = sample(2, comps[2].h_samp as usize, comps[2].v_samp as usize) - 128;
                        let r = clamp_u8(yv + ((359 * cr + 128) >> 8)) as u32;
                        let g = clamp_u8(yv - ((88 * cb + 183 * cr + 128) >> 8)) as u32;
                        let b = clamp_u8(yv + ((454 * cb + 128) >> 8)) as u32;
                        0xFF00_0000 | (r << 16) | (g << 8) | b
                    };
                    pixels[y * width as usize + x] = px_u32;
                }
            }
            mcu_count += 1;
        }
    }

    Ok(DecodedImage { width, height, pixels })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_minimal_baseline_jpeg() {
        // Minimal valid 1x1 grayscale Baseline DCT JPEG (SOF0, DQT, DHT, SOS, EOI).
        const TINY_JPG: &[u8] = &[
            0xFF, 0xD8,
            // DQT (table 0, all 1s)
            0xFF, 0xDB, 0x00, 0x43, 0x00,
            1,1,1,1,1,1,1,1, 1,1,1,1,1,1,1,1, 1,1,1,1,1,1,1,1, 1,1,1,1,1,1,1,1,
            1,1,1,1,1,1,1,1, 1,1,1,1,1,1,1,1, 1,1,1,1,1,1,1,1, 1,1,1,1,1,1,1,1,
            // SOF0: 1x1, 1 component (grayscale)
            0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00,
            // DHT DC 0: 1 symbol (0x00) of length 1 (bit '0')
            0xFF, 0xC4, 0x00, 0x14, 0x00,
            1,0,0,0,0,0,0,0, 0,0,0,0,0,0,0,0, 0x00,
            // DHT AC 0: 1 symbol (0x00 = EOB) of length 1 (bit '0')
            0xFF, 0xC4, 0x00, 0x14, 0x10,
            1,0,0,0,0,0,0,0, 0,0,0,0,0,0,0,0, 0x00,
            // SOS: 1 component, DC0/AC0, data = 0b00_000000 (DC=0, AC=EOB)
            0xFF, 0xDA, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3F, 0x00,
            0x00,
            0xFF, 0xD9,
        ];
        let img = decode_jpeg(TINY_JPG).unwrap();
        assert_eq!((img.width, img.height), (1, 1));
        assert_eq!(img.pixels[0], 0xFF80_8080); // mid-gray (128)
    }
}
