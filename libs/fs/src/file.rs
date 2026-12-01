//! File data: inline data for small files, extents for the rest; reads, copy-on-write
//! writes, truncate.
//!
//! A file is either *inline* (`size <= INLINE_MAX`, bytes in one tree item next to the
//! inode), or a set of extents (holes read as zeros). Writes never touch blocks of a committed
//! extent: they go to newly allocated blocks (placed right after the file's preceding block
//! when it is free, so appends stay contiguous and extents merge), and the old blocks are freed
//! when the transaction commits. Blocks written earlier in the same transaction are updated in
//! place. Large aligned runs bypass the cache (one device request per run); small writes go
//! through the cache and are written back coalesced.
//!
//! Bytes past end-of-file inside the last block are not cleared on shrink; they are zeroed
//! whenever the file grows over them again.

use alloc::vec;
use alloc::vec::Vec;

use crate::fs::{Class, Fs};
use crate::layout::*;
use crate::tree::Path;
use crate::{BS, BlockDevice, Error, INLINE_MAX, Ino, Result};

/// Runs of at least this many whole blocks are transferred directly, bypassing the cache.
const DIRECT_MIN: u64 = 16;
/// Read-ahead on a cache miss, in blocks (bounded by the extent).
const READ_AHEAD: u64 = 32;
const BSU: u64 = BS as u64;
const LAST_FB: u64 = MAX_FILE_SIZE / BSU + 2;

#[derive(Clone, Copy)]
enum Src<'a> {
    Data(&'a [u8]),
    Zero(u64),
}

impl Src<'_> {
    fn len(&self) -> u64 {
        match self {
            Src::Data(d) => d.len() as u64,
            Src::Zero(n) => *n,
        }
    }
    fn copy_to(&self, dst: &mut [u8], at: usize) {
        match self {
            Src::Data(d) => dst.copy_from_slice(&d[at..at + dst.len()]),
            Src::Zero(_) => dst.fill(0),
        }
    }
}

/// Part of a write range: `n` blocks at file block `fb`, either mapped by an extent of the
/// open transaction (`inplace`), or needing new blocks (`old` = the committed block being
/// replaced, if any).
struct Seg {
    fb: u64,
    n: u64,
    inplace: Option<u64>,
    old: Option<u64>,
}

impl<D: BlockDevice> Fs<D> {
    /// Advances `cur` to the first extent of `ino` that ends after `fb`.
    fn next_ext(&mut self, cur: &mut Option<Path>, ino: Ino, fb: u64) -> Result<Option<Ext>> {
        while let Some(p) = *cur {
            match self.ext_at(&p, ino)? {
                Err(true) => *cur = self.path_next(p)?,
                Err(false) => return Ok(None),
                Ok(e) if e.end() <= fb => *cur = self.path_next(p)?,
                Ok(e) => return Ok(Some(e)),
            }
        }
        Ok(None)
    }

    fn advance(&mut self, cur: &mut Option<Path>) -> Result<()> {
        if let Some(p) = *cur {
            *cur = self.path_next(p)?;
        }
        Ok(())
    }

    /// Reads up to `buf.len()` bytes at `off`; returns the count (0 at or past the end).
    pub fn read_at(&mut self, ino: Ino, off: u64, buf: &mut [u8]) -> Result<usize> {
        let i = self.inode(ino)?;
        if i.is_dir() {
            return Err(Error::IsDir);
        }
        if off >= i.size || buf.is_empty() {
            return Ok(0);
        }
        let n = (buf.len() as u64).min(i.size - off) as usize;
        let out = &mut buf[..n];
        if i.flags & F_INLINE != 0 {
            let ok = self.tree_with(&k_inline(ino), |v| {
                if v.len() as u64 != i.size {
                    return false;
                }
                out.copy_from_slice(&v[off as usize..off as usize + n]);
                true
            })?;
            return if ok == Some(true) { Ok(n) } else { Err(Error::Corrupt) };
        }
        let end = off + n as u64;
        let mut pos = off;
        let mut cur = self.find_le(&k_ext(ino, off / BSU))?;
        while pos < end {
            let fb = pos / BSU;
            let o = (pos - off) as usize;
            match self.next_ext(&mut cur, ino, fb)? {
                Some(e) if e.fb <= fb => {
                    let stop = end.min(e.end() * BSU);
                    let l = (stop - pos) as usize;
                    self.read_mapped(e.disk + (fb - e.fb), (pos % BSU) as usize, &mut out[o..o + l], e.end() - fb)?;
                    pos = stop;
                    self.advance(&mut cur)?;
                }
                Some(e) => {
                    let stop = end.min(e.fb * BSU);
                    out[o..(stop - off) as usize].fill(0);
                    pos = stop;
                }
                None => {
                    out[o..].fill(0);
                    pos = end;
                }
            }
        }
        Ok(n)
    }

    /// Copies from disk blocks `disk..` (first block at byte `boff`) into `out`; `avail`
    /// blocks of the extent remain from `disk` (read-ahead bound).
    fn read_mapped(&mut self, disk: u64, mut boff: usize, out: &mut [u8], avail: u64) -> Result<()> {
        let mut o = 0;
        let mut d = disk;
        while o < out.len() {
            let rem = out.len() - o;
            if boff == 0 && rem as u64 >= DIRECT_MIN * BSU {
                let k = rem / BS;
                self.disk.read(d, &mut out[o..o + k * BS])?;
                for j in 0..k {
                    if let Some(ci) = self.cache.find(d + j as u64) {
                        out[o + j * BS..o + (j + 1) * BS].copy_from_slice(&self.cache.buf(ci)[..]);
                    }
                }
                o += k * BS;
                d += k as u64;
                continue;
            }
            if self.cache.find(d).is_none() {
                self.read_ahead(d, READ_AHEAD.min(avail - (d - disk)))?;
            }
            let ci = self.cache.get(&self.disk, d)?;
            let l = (BS - boff).min(rem);
            out[o..o + l].copy_from_slice(&self.cache.buf(ci)[boff..boff + l]);
            o += l;
            d += 1;
            boff = 0;
        }
        Ok(())
    }

    /// Loads up to `n` uncached blocks starting at `d` into the cache in one request.
    fn read_ahead(&mut self, d: u64, n: u64) -> Result<()> {
        let mut c = 0;
        while c < n.min(crate::cache::IO_MAX as u64) && (c == 0 || self.cache.find(d + c).is_none()) {
            c += 1;
        }
        let len = c as usize * BS;
        self.disk.read(d, &mut self.stage[..len])?;
        for j in 0..c as usize {
            self.cache.insert_clean(&self.disk, d + j as u64, &self.stage[j * BS..(j + 1) * BS])?;
        }
        Ok(())
    }

    /// Writes `data` at `off`, extending the file as needed (a gap becomes a hole). Returns
    /// `data.len()`; on error nothing visible changed.
    pub fn write_at(&mut self, ino: Ino, off: u64, data: &[u8]) -> Result<usize> {
        self.writable()?;
        let mut i = self.inode(ino)?;
        if i.is_dir() {
            return Err(Error::IsDir);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end = off.checked_add(data.len() as u64).filter(|&e| e <= MAX_FILE_SIZE).ok_or(Error::FileTooLarge)?;
        let new_size = i.size.max(end);
        let now = self.now();
        if i.blocks == 0 && new_size <= INLINE_MAX as u64 {
            self.ensure_space(self.meta_bound(2, 1), Class::Normal)?;
            return self.op(|fs| {
                let mut v = vec![0u8; new_size as usize];
                if i.flags & F_INLINE != 0 {
                    fs.read_inline(ino, &i, &mut v)?;
                }
                v[off as usize..end as usize].copy_from_slice(data);
                fs.tree_put(k_inline(ino), &v)?;
                i.flags |= F_INLINE;
                i.size = new_size;
                i.mtime = now;
                fs.put_inode(ino, &i)?;
                Ok(data.len())
            });
        }
        let (b0, b1) = (off / BSU, end.div_ceil(BSU));
        let nexts = self.count_extents(ino, b0, b1, 1 << 16)?;
        // Early estimate (assumes one data run); `write_range` re-checks with the real runs.
        self.ensure_space(b1 - b0 + 2 + self.meta_bound(3 * nexts + 12, 12), Class::Normal)?;
        self.op(|fs| {
            if i.flags & F_INLINE != 0 {
                fs.convert_inline(ino, &mut i)?;
            }
            let eof_end = i.size.next_multiple_of(BSU);
            if i.size % BSU != 0 && off >= eof_end {
                fs.zero_tail(ino, &mut i, eof_end)?;
            }
            fs.write_range(ino, &mut i, off, Src::Data(data))?;
            i.size = new_size;
            i.mtime = now;
            fs.put_inode(ino, &i)?;
            Ok(data.len())
        })
    }

    /// Sets the file size: shrinking frees the blocks past the end, growing leaves a hole.
    pub fn truncate(&mut self, ino: Ino, size: u64) -> Result<()> {
        self.writable()?;
        let mut i = self.inode(ino)?;
        if i.is_dir() {
            return Err(Error::IsDir);
        }
        if size > MAX_FILE_SIZE {
            return Err(Error::FileTooLarge);
        }
        let now = self.now();
        let inline = i.flags & F_INLINE != 0;
        if size >= i.size {
            if inline && size <= INLINE_MAX as u64 {
                self.ensure_space(self.meta_bound(2, 1), Class::Normal)?;
                return self.op(|fs| {
                    let mut v = vec![0u8; size as usize];
                    fs.read_inline(ino, &i, &mut v)?;
                    fs.tree_put(k_inline(ino), &v)?;
                    i.size = size;
                    i.mtime = now;
                    fs.put_inode(ino, &i)
                });
            }
            self.ensure_space(2 + self.meta_bound(8, 6), Class::Normal)?;
            return self.op(|fs| {
                if inline {
                    fs.convert_inline(ino, &mut i)?;
                } else if i.size % BSU != 0 && size > i.size {
                    let upto = size.min(i.size.next_multiple_of(BSU));
                    fs.zero_tail(ino, &mut i, upto)?;
                }
                i.size = size;
                i.mtime = now;
                fs.put_inode(ino, &i)
            });
        }
        if inline {
            self.ensure_space(self.meta_bound(2, 1), Class::Delete)?;
            return self.op(|fs| {
                if size == 0 {
                    fs.tree_del(&k_inline(ino))?;
                    i.flags &= !F_INLINE;
                } else {
                    let mut v = vec![0u8; i.size as usize];
                    fs.read_inline(ino, &i, &mut v)?;
                    fs.tree_put(k_inline(ino), &v[..size as usize])?;
                }
                i.size = size;
                i.mtime = now;
                fs.put_inode(ino, &i)
            });
        }
        let from = size.div_ceil(BSU);
        let n = self.count_extents(ino, from, LAST_FB, 1 << 20)?;
        self.ensure_space(self.meta_bound(2 * n + 2, 1), Class::Delete)?;
        self.op(|fs| {
            fs.punch(ino, from, LAST_FB, &mut i)?;
            i.size = size;
            i.mtime = now;
            fs.put_inode(ino, &i)
        })
    }

    // ---- internals -------------------------------------------------------------------------

    fn read_inline(&mut self, ino: Ino, i: &Inode, out: &mut [u8]) -> Result<()> {
        let n = (i.size as usize).min(out.len());
        let ok = self.tree_with(&k_inline(ino), |v| {
            if v.len() as u64 != i.size {
                return false;
            }
            out[..n].copy_from_slice(&v[..n]);
            true
        })?;
        if ok == Some(true) { Ok(()) } else { Err(Error::Corrupt) }
    }

    /// Moves inline data into a data block (file block 0).
    fn convert_inline(&mut self, ino: Ino, i: &mut Inode) -> Result<()> {
        let mut v = vec![0u8; BS];
        self.read_inline(ino, i, &mut v)?;
        self.tree_del(&k_inline(ino))?;
        i.flags &= !F_INLINE;
        if i.size > 0 {
            self.mutations += 1;
            let Some((d, _)) = self.space.alloc_data(None, 1) else {
                self.poison(Error::NoSpace);
                return Err(Error::Poisoned);
            };
            let c = self.cache.put_new(&self.disk, d)?;
            self.cache.buf_mut(c).copy_from_slice(&v);
            self.insert_extent(ino, 0, 1, d)?;
            i.blocks = 1;
        }
        self.put_inode(ino, i)
    }

    /// Zeroes `i.size..upto` (inside the last block) if that block is mapped.
    fn zero_tail(&mut self, ino: Ino, i: &mut Inode, upto: u64) -> Result<()> {
        if upto <= i.size || self.map_block(ino, i.size / BSU)?.is_none() {
            return Ok(());
        }
        self.write_range(ino, i, i.size, Src::Zero(upto - i.size))?;
        self.put_inode(ino, i)
    }

    /// Disk block of file block `fb`.
    fn map_block(&mut self, ino: Ino, fb: u64) -> Result<Option<u64>> {
        let mut cur = self.find_le(&k_ext(ino, fb))?;
        Ok(match self.next_ext(&mut cur, ino, fb)? {
            Some(e) if e.fb <= fb => Some(e.disk + fb - e.fb),
            _ => None,
        })
    }

    /// Extents overlapping file blocks `b0..b1` (at most `cap`).
    fn count_extents(&mut self, ino: Ino, b0: u64, b1: u64, cap: u64) -> Result<u64> {
        let mut cur = self.find_le(&k_ext(ino, b0))?;
        let mut n = 0;
        while n < cap {
            match self.next_ext(&mut cur, ino, b0)? {
                Some(e) if e.fb < b1 => {
                    n += 1;
                    self.advance(&mut cur)?;
                }
                _ => break,
            }
        }
        Ok(n)
    }

    /// Writes `src` at byte `off` into file blocks (copy-on-write), updating extents and
    /// `i.blocks`. `i.size` is the size before the write (bytes past it are zeroed in the
    /// block that contains it). Fails with `NoSpace` before changing anything.
    fn write_range(&mut self, ino: Ino, i: &mut Inode, off: u64, src: Src) -> Result<()> {
        let end = off + src.len();
        let (b0, b1) = (off / BSU, end.div_ceil(BSU));
        let mut segs: Vec<Seg> = Vec::new();
        let mut cur = self.find_le(&k_ext(ino, b0))?;
        let mut fb = b0;
        while fb < b1 {
            match self.next_ext(&mut cur, ino, fb)? {
                Some(e) if e.fb <= fb => {
                    let t = b1.min(e.end());
                    let d = e.disk + (fb - e.fb);
                    if e.txn == self.txn {
                        segs.push(Seg { fb, n: t - fb, inplace: Some(d), old: None });
                    } else {
                        segs.push(Seg { fb, n: t - fb, inplace: None, old: Some(d) });
                    }
                    fb = t;
                    self.advance(&mut cur)?;
                }
                Some(e) => {
                    let t = b1.min(e.fb);
                    segs.push(Seg { fb, n: t - fb, inplace: None, old: None });
                    fb = t;
                }
                None => {
                    segs.push(Seg { fb, n: b1 - fb, inplace: None, old: None });
                    fb = b1;
                }
            }
        }
        let need: u64 = segs.iter().filter(|s| s.inplace.is_none()).map(|s| s.n).sum();
        let mut runs: Vec<(u64, u64)> = Vec::new();
        if need > 0 {
            let mut goal = if b0 > 0 { self.map_block(ino, b0 - 1)?.map(|d| d + 1) } else { None };
            let mut left = need;
            while left > 0 {
                match self.space.alloc_data(goal, left) {
                    Some((s, l)) => {
                        runs.push((s, l));
                        left -= l;
                        goal = Some(s + l);
                    }
                    None => break,
                }
            }
            // Each (segment, run) piece: punch (<= 2 edits) + insert or extend (1 edit).
            // Inserts: a punch leaves a right remainder only where a run boundary or the
            // range end splits an old extent; a new extent fails to extend its predecessor
            // only at the range start, at run starts and after an in-place segment.
            let edits = (3 * (segs.len() + runs.len()) + 2) as u64;
            let inplace = segs.iter().filter(|s| s.inplace.is_some()).count();
            let inserts = (2 * runs.len() + inplace + 4) as u64;
            if left > 0 || self.space.free() < self.meta_bound(edits, inserts) {
                for (s, l) in runs {
                    self.space.free_now(s, l)?;
                }
                return Err(Error::NoSpace);
            }
        }
        self.mutations += 1;
        let old_size = i.size;
        let (mut ri, mut roff) = (0, 0);
        for s in &segs {
            if let Some(d) = s.inplace {
                self.write_blocks(s.fb, s.n, d, None, true, off, src, old_size)?;
                continue;
            }
            let (mut fb, mut left) = (s.fb, s.n);
            while left > 0 {
                let (rs, rl) = runs[ri];
                let take = left.min(rl - roff);
                let d = rs + roff;
                let old = s.old.map(|o| o + (fb - s.fb));
                self.write_blocks(fb, take, d, old, false, off, src, old_size)?;
                if old.is_some() {
                    self.punch(ino, fb, fb + take, i)?;
                }
                self.insert_extent(ino, fb, take, d)?;
                i.blocks = i.blocks.saturating_add(take);
                fb += take;
                left -= take;
                roff += take;
                if roff == rl {
                    ri += 1;
                    roff = 0;
                }
            }
        }
        Ok(())
    }

    /// Writes file blocks `fb..fb+n` to disk blocks `d..d+n`. The bytes of `src` (which
    /// starts at file byte `off`) are overlaid on the block's previous contents: the block
    /// itself (`inplace`), the committed block `old`, or zeros.
    #[allow(clippy::too_many_arguments)]
    fn write_blocks(
        &mut self,
        fb: u64,
        n: u64,
        d: u64,
        old: Option<u64>,
        inplace: bool,
        off: u64,
        src: Src,
        old_size: u64,
    ) -> Result<()> {
        let end = off + src.len();
        let full = |f: u64| matches!(src, Src::Data(_)) && f * BSU >= off && (f + 1) * BSU <= end;
        let mut j = 0;
        while j < n {
            let f = fb + j;
            // A long run of whole blocks goes straight to the device.
            let mut run = 0;
            while j + run < n && full(f + run) {
                run += 1;
            }
            if run >= DIRECT_MIN {
                if let Src::Data(data) = src {
                    let a = (f * BSU - off) as usize;
                    self.disk.write(d + j, &data[a..a + run as usize * BS])?;
                }
                self.cache.discard_range(d + j, run);
                j += run;
                continue;
            }
            let bstart = f * BSU;
            let lo = off.max(bstart);
            let hi = end.min(bstart + BSU);
            let (ilo, ihi) = ((lo - bstart) as usize, (hi - bstart) as usize);
            let at = (lo - off) as usize;
            if full(f) {
                let c = self.cache.put_new(&self.disk, d + j)?;
                src.copy_to(&mut self.cache.buf_mut(c)[..], at);
            } else {
                let zero_from = old_size.saturating_sub(bstart).min(BSU) as usize;
                if inplace {
                    let c = self.cache.get(&self.disk, d + j)?;
                    let b = self.cache.buf_mut(c);
                    b[zero_from..].fill(0);
                    src.copy_to(&mut b[ilo..ihi], at);
                } else {
                    match old {
                        Some(o) if zero_from > 0 => {
                            let c = self.cache.get(&self.disk, o + j)?;
                            self.tmp.copy_from_slice(&self.cache.buf(c)[..]);
                        }
                        _ => self.tmp.fill(0),
                    }
                    self.tmp[zero_from..].fill(0);
                    src.copy_to(&mut self.tmp[ilo..ihi], at);
                    let c = self.cache.put_new(&self.disk, d + j)?;
                    self.cache.buf_mut(c).copy_from_slice(&self.tmp[..]);
                }
            }
            j += 1;
        }
        Ok(())
    }

    /// Maps file blocks `fb..fb+n` to disk blocks `d..` (generation = open transaction),
    /// extending the preceding extent when contiguous.
    fn insert_extent(&mut self, ino: Ino, fb: u64, n: u64, d: u64) -> Result<()> {
        if fb > 0 {
            let mut cur = self.find_le(&k_ext(ino, fb - 1))?;
            if let Some(e) = self.next_ext(&mut cur, ino, fb - 1)?
                && e.end() == fb
                && e.disk + e.len == d
                && e.txn == self.txn
            {
                let len = e.len + n;
                if !self.tree_update(&k_ext(ino, e.fb), |v| put64(v, 8, len))? {
                    return Err(Error::Corrupt);
                }
                return Ok(());
            }
        }
        let e = Ext { fb, disk: d, len: n, txn: self.txn };
        self.tree_put(k_ext(ino, fb), &e.encode())
    }

    /// Unmaps file blocks `fb0..fb1`, freeing their disk blocks.
    pub(crate) fn punch(&mut self, ino: Ino, fb0: u64, fb1: u64, i: &mut Inode) -> Result<()> {
        loop {
            let mut cur = self.find_le(&k_ext(ino, fb0))?;
            let Some(e) = self.next_ext(&mut cur, ino, fb0)? else { break };
            if e.fb >= fb1 {
                break;
            }
            let (s, t) = (fb0.max(e.fb), fb1.min(e.end()));
            self.free_blocks(e.disk + (s - e.fb), t - s, e.txn)?;
            i.blocks = i.blocks.checked_sub(t - s).ok_or(Error::Corrupt)?;
            let found = if s == e.fb {
                self.tree_del(&k_ext(ino, e.fb))?
            } else {
                let len = s - e.fb;
                self.tree_update(&k_ext(ino, e.fb), |v| put64(v, 8, len))?
            };
            if !found {
                // The tree's key order is broken (it could not find what iteration found).
                return Err(Error::Corrupt);
            }
            if t < e.end() {
                let r = Ext { fb: t, disk: e.disk + (t - e.fb), len: e.end() - t, txn: e.txn };
                self.tree_put(k_ext(ino, t), &r.encode())?;
            }
        }
        Ok(())
    }
}
