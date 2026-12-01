//! B-tree node format: a slotted 4 KiB page.
//!
//! ```text
//! 0   magic u32 "VFSN"     4  crc32c u32 (over bytes 8..4096)
//! 8   own block number u64 16 generation u64 (transaction that wrote it)
//! 24  level u8 (0 = leaf)  26 nitems u16    28 free_end u16 (lowest value byte)
//! 32  slot[i]: key.a u64, key.b u64, value offset u16, value length u16   (20 bytes each)
//! ... free space ...
//! free_end..4096: values, packed (internal nodes: 8-byte child block numbers)
//! ```

use crate::BS;
use crate::crc::crc32c;
use crate::layout::{get16, get32, get64, put16, put32, put64};
use crate::{Error, Result};

pub(crate) const MAGIC: u32 = 0x4e46_5356; // "VSFN" little-endian
pub(crate) const HDR: usize = 32;
pub(crate) const SLOT: usize = 20;
/// Bytes available for slots + values.
pub(crate) const CAP: usize = BS - HDR;
/// Largest item value. With `SLOT + MAX_VAL <= CAP / 3` a split of an overflowing node into
/// two always succeeds.
pub(crate) const MAX_VAL: usize = 1300;
/// Below this many used bytes a non-root node tries to merge with a sibling.
pub(crate) const UNDERFULL: usize = CAP / 4;
pub(crate) const MAX_LEVELS: usize = 12;

const _: () = assert!(3 * (SLOT + MAX_VAL) <= CAP);

/// Tree key, ordered by `(a, b)`. `a` = `ino << 4 | type`, `b` = type-specific offset.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub(crate) struct Key {
    pub a: u64,
    pub b: u64,
}

pub(crate) fn nitems(b: &[u8]) -> usize {
    get16(b, 26) as usize
}
pub(crate) fn level(b: &[u8]) -> usize {
    b[24] as usize
}
pub(crate) fn txn(b: &[u8]) -> u64 {
    get64(b, 16)
}
fn free_end(b: &[u8]) -> usize {
    get16(b, 28) as usize
}
fn slot(i: usize) -> usize {
    HDR + i * SLOT
}
pub(crate) fn key(b: &[u8], i: usize) -> Key {
    let o = slot(i);
    Key { a: get64(b, o), b: get64(b, o + 8) }
}
pub(crate) fn set_key(b: &mut [u8], i: usize, k: Key) {
    let o = slot(i);
    put64(b, o, k.a);
    put64(b, o + 8, k.b);
}
fn voff(b: &[u8], i: usize) -> usize {
    get16(b, slot(i) + 16) as usize
}
pub(crate) fn vlen(b: &[u8], i: usize) -> usize {
    get16(b, slot(i) + 18) as usize
}
pub(crate) fn val(b: &[u8], i: usize) -> &[u8] {
    let o = voff(b, i);
    &b[o..o + vlen(b, i)]
}
pub(crate) fn val_mut(b: &mut [u8], i: usize) -> &mut [u8] {
    let o = voff(b, i);
    let l = vlen(b, i);
    &mut b[o..o + l]
}
pub(crate) fn child(b: &[u8], i: usize) -> u64 {
    get64(val(b, i), 0)
}
pub(crate) fn set_child(b: &mut [u8], i: usize, c: u64) {
    put64(val_mut(b, i), 0, c);
}

/// Bytes of `CAP` in use.
pub(crate) fn used(b: &[u8]) -> usize {
    nitems(b) * SLOT + (BS - free_end(b))
}
pub(crate) fn fits(b: &[u8], vl: usize) -> bool {
    used(b) + SLOT + vl <= CAP
}

pub(crate) fn init(b: &mut [u8], blk: u64, txn: u64, level: usize) {
    b[..HDR].fill(0);
    put32(b, 0, MAGIC);
    put64(b, 8, blk);
    put64(b, 16, txn);
    b[24] = level as u8;
    put16(b, 26, 0);
    put16(b, 28, BS as u16);
}

/// Re-stamps a copied node with its new location and generation.
pub(crate) fn set_owner(b: &mut [u8], blk: u64, txn: u64) {
    put64(b, 8, blk);
    put64(b, 16, txn);
}

pub(crate) fn seal(b: &mut [u8]) {
    let c = crc32c(&b[8..]);
    put32(b, 4, c);
}

/// Inserts at slot `i`. The caller checked [`fits`].
pub(crate) fn insert_at(b: &mut [u8], i: usize, k: Key, v: &[u8]) {
    let n = nitems(b);
    let fe = free_end(b) - v.len();
    b[fe..fe + v.len()].copy_from_slice(v);
    b.copy_within(slot(i)..slot(n), slot(i) + SLOT);
    set_key(b, i, k);
    put16(b, slot(i) + 16, fe as u16);
    put16(b, slot(i) + 18, v.len() as u16);
    put16(b, 26, (n + 1) as u16);
    put16(b, 28, fe as u16);
}

pub(crate) fn push(b: &mut [u8], k: Key, v: &[u8]) {
    insert_at(b, nitems(b), k, v)
}

/// Removes slot `i`, compacting the value area.
pub(crate) fn remove_at(b: &mut [u8], i: usize) {
    let n = nitems(b);
    let (o, l) = (voff(b, i), vlen(b, i));
    let fe = free_end(b);
    b.copy_within(fe..o, fe + l);
    for j in 0..n {
        let oj = voff(b, j);
        // `<=`: a zero-length value may sit exactly at `o` and must move with the rest.
        if j != i && oj <= o {
            put16(b, slot(j) + 16, (oj + l) as u16);
        }
    }
    b.copy_within(slot(i + 1)..slot(n), slot(i));
    put16(b, 26, (n - 1) as u16);
    put16(b, 28, (fe + l) as u16);
}

/// Binary search: `Ok(i)` exact match, `Err(i)` insertion position.
pub(crate) fn search(b: &[u8], k: &Key) -> core::result::Result<usize, usize> {
    let (mut lo, mut hi) = (0, nitems(b));
    while lo < hi {
        let mid = (lo + hi) / 2;
        match key(b, mid).cmp(k) {
            core::cmp::Ordering::Less => lo = mid + 1,
            core::cmp::Ordering::Greater => hi = mid,
            core::cmp::Ordering::Equal => return Ok(mid),
        }
    }
    Err(lo)
}

/// Internal node: the child whose subtree may contain `k` (slot 0's key acts as -inf).
pub(crate) fn child_index(b: &[u8], k: &Key) -> usize {
    match search(b, k) {
        Ok(i) => i,
        Err(0) => 0,
        Err(i) => i - 1,
    }
}

/// Full validation of a node read from disk. Guarantees every slot/value access is in
/// bounds and values do not overlap, so later edits cannot panic.
pub(crate) fn check(b: &[u8], blk: u64, lvl: usize, max_gen: u64) -> Result<()> {
    if get32(b, 0) != MAGIC || get32(b, 4) != crc32c(&b[8..]) {
        return Err(Error::Corrupt);
    }
    let n = nitems(b);
    let fe = free_end(b);
    if get64(b, 8) != blk
        || level(b) != lvl
        || txn(b) > max_gen
        || txn(b) == 0
        || slot(n) > fe
        || fe > BS
        || (lvl > 0 && n == 0)
    {
        return Err(Error::Corrupt);
    }
    let mut seen = [0u64; BS / 64];
    let mut total = 0;
    for i in 0..n {
        let (o, l) = (voff(b, i), vlen(b, i));
        if o < fe || o + l > BS || l > MAX_VAL || (lvl > 0 && l != 8) {
            return Err(Error::Corrupt);
        }
        for x in o..o + l {
            let (w, m) = (x / 64, 1u64 << (x % 64));
            if seen[w] & m != 0 {
                return Err(Error::Corrupt);
            }
            seen[w] |= m;
        }
        total += l;
        if i > 0 && key(b, i - 1) >= key(b, i) {
            return Err(Error::Corrupt);
        }
    }
    if total != BS - fe {
        return Err(Error::Corrupt);
    }
    Ok(())
}

/// Size of combined item `j` when a value of length `nv` is inserted at `pos`.
fn csize(b: &[u8], j: usize, pos: usize, nv: usize) -> usize {
    SLOT + if j < pos {
        vlen(b, j)
    } else if j == pos {
        nv
    } else {
        vlen(b, j - 1)
    }
}

/// Where to split node `b` plus a new item (value length `nv` at `pos`): the first index of
/// the right half, chosen to balance bytes.
pub(crate) fn split_point(b: &[u8], pos: usize, nv: usize) -> usize {
    let n = nitems(b) + 1;
    let total: usize = (0..n).map(|j| csize(b, j, pos, nv)).sum();
    let mut left = 0;
    let mut best = (usize::MAX, 1);
    for m in 1..n {
        left += csize(b, m - 1, pos, nv);
        let worst = left.max(total - left);
        if worst < best.0 {
            best = (worst, m);
        }
    }
    best.1
}

/// Appends combined items `lo..hi` of (`src` + new item at `pos`) to `dst`.
pub(crate) fn append_combined(dst: &mut [u8], src: &[u8], lo: usize, hi: usize, pos: usize, k: Key, v: &[u8]) {
    for j in lo..hi {
        if j < pos {
            push(dst, key(src, j), val(src, j));
        } else if j == pos {
            push(dst, k, v);
        } else {
            push(dst, key(src, j - 1), val(src, j - 1));
        }
    }
}

/// Appends all items of `src` to `dst` (caller checked they fit and stay sorted).
pub(crate) fn append_all(dst: &mut [u8], src: &[u8]) {
    for i in 0..nitems(src) {
        push(dst, key(src, i), val(src, i));
    }
}
