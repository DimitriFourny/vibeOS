//! The constant tables of RFC 1951 section 3.2.5 and 3.2.6, shared by both directions.

/// Match length of length codes 257..=285 (index `code - 257`).
pub const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
/// Extra bits of length codes 257..=285.
pub const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
/// Distance of distance codes 0..=29.
pub const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
/// Extra bits of distance codes 0..=29.
pub const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
/// The order code-length code lengths are sent in.
pub const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// Code lengths of the fixed literal/length code (288 symbols, 286 and 287 never valid).
pub const fn fixed_lit_lengths() -> [u8; 288] {
    let mut l = [0u8; 288];
    let mut i = 0;
    while i < 288 {
        l[i] = if i < 144 {
            8
        } else if i < 256 {
            9
        } else if i < 280 {
            7
        } else {
            8
        };
        i += 1;
    }
    l
}

/// Length code index (`code - 257`) of match length `3 + i`.
pub static LEN_CODE: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut code = 0;
    while code < 29 {
        let base = LEN_BASE[code] as usize - 3;
        let n = 1usize << LEN_EXTRA[code];
        let mut j = 0;
        while j < n && base + j < 256 {
            t[base + j] = code as u8;
            j += 1;
        }
        code += 1;
    }
    // Length 258 has its own code (285), not 284 + 31.
    t[255] = 28;
    t
};

/// Distance code of distance `d`: `DIST_CODE[d - 1]` for `d <= 256`, else
/// `DIST_CODE[256 + ((d - 1) >> 7)]`.
pub static DIST_CODE: [u8; 512] = {
    let mut t = [0u8; 512];
    let mut code = 0;
    while code < 30 {
        let base = DIST_BASE[code] as usize - 1;
        let n = 1usize << DIST_EXTRA[code];
        let mut j = 0;
        while j < n {
            let d = base + j;
            if d < 256 {
                t[d] = code as u8;
            } else {
                t[256 + (d >> 7)] = code as u8;
            }
            j += 1;
        }
        code += 1;
    }
    t
};

#[inline(always)]
pub fn dist_code(d: usize) -> usize {
    if d <= 256 {
        DIST_CODE[d - 1] as usize
    } else {
        DIST_CODE[256 + ((d - 1) >> 7)] as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_lookups_agree_with_bases() {
        for len in 3..=258usize {
            let c = LEN_CODE[len - 3] as usize;
            let base = LEN_BASE[c] as usize;
            assert!(len >= base && len - base < (1 << LEN_EXTRA[c]), "len {len}");
            if c == 27 {
                assert!(len < 258);
            }
        }
        assert_eq!(LEN_CODE[255], 28);
        for d in 1..=32768usize {
            let c = dist_code(d);
            let base = DIST_BASE[c] as usize;
            assert!(d >= base && d - base < (1 << DIST_EXTRA[c]), "dist {d}");
        }
    }
}
