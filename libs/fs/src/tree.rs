//! The copy-on-write B+tree holding all metadata (inodes, inline data, extents, directory
//! entries, orphans), keyed by [`Key`].
//!
//! Modifications descend with `cow = true`: every node on the path that belongs to an older
//! transaction is copied to a newly allocated block first (the old block is freed deferred),
//! so committed nodes are never written. Nodes of the open transaction are edited in place.
//! Splits balance bytes; deletions free empty nodes and merge underfull ones with a sibling;
//! a root with a single child collapses. All loops are iterative (no recursion), and every
//! node is validated (checksum, owner block, level, generation bound, slot layout) when it
//! enters the cache.

use crate::fs::Fs;
use crate::layout::{Ext, k_ext, obj, T_EXTENT};
use crate::node::{self, CAP, Key, MAX_LEVELS, UNDERFULL};
use crate::{BlockDevice, Error, Ino, Result};

/// A position in the tree: the node and slot at every level (`blk[0]`/`idx[0]` = leaf).
#[derive(Clone, Copy)]
pub(crate) struct Path {
    pub blk: [u64; MAX_LEVELS],
    pub idx: [usize; MAX_LEVELS],
    pub top: usize,
}

impl<D: BlockDevice> Fs<D> {
    /// Cache index of validated node `blk`, expected at `level`, generation at most `bound`.
    pub(crate) fn nget(&mut self, blk: u64, level: usize, bound: u64) -> Result<u32> {
        self.check_ptr(blk)?;
        let i = self.cache.get(&self.disk, blk)?;
        let b = self.cache.buf(i);
        if !self.cache.is_checked(i) {
            node::check(&b[..], blk, level, bound)?;
            self.cache.set_node(i);
        } else if node::level(&b[..]) != level || node::txn(&b[..]) > bound {
            return Err(Error::Corrupt);
        }
        Ok(i)
    }

    /// Node of the open transaction, for modification.
    pub(crate) fn nmut(&mut self, blk: u64, level: usize) -> Result<u32> {
        let i = self.nget(blk, level, self.txn)?;
        if node::txn(&self.cache.buf(i)[..]) != self.txn {
            // Would modify the committed state.
            return Err(Error::Corrupt);
        }
        self.mutations += 1;
        self.cache.buf_mut(i);
        Ok(i)
    }

    /// Copy-on-write: a version of node `blk` that the open transaction may modify.
    fn cow(&mut self, blk: u64, level: usize, bound: u64) -> Result<u64> {
        let i = self.nget(blk, level, bound)?;
        let old_gen = node::txn(&self.cache.buf(i)[..]);
        if old_gen == self.txn {
            return Ok(blk);
        }
        self.tmp.copy_from_slice(&self.cache.buf(i)[..]);
        let nb = self.alloc_meta()?;
        let j = self.cache.put_new(&self.disk, nb)?;
        self.cache.set_node(j);
        let b = self.cache.buf_mut(j);
        b.copy_from_slice(&self.tmp[..]);
        node::set_owner(b, nb, self.txn);
        self.free_node(blk, old_gen)?;
        Ok(nb)
    }

    /// Descends to the leaf where `k` is or would be. With `cow`, the whole path is made
    /// writable (copied as needed) and recorded with the new block numbers.
    pub(crate) fn descend(&mut self, k: &Key, cow: bool) -> Result<(Path, bool)> {
        let mut p = Path { blk: [0; MAX_LEVELS], idx: [0; MAX_LEVELS], top: self.root_level };
        if cow {
            self.root = self.cow(self.root, self.root_level, self.txn)?;
        }
        let mut blk = self.root;
        let mut level = self.root_level;
        let mut bound = self.txn;
        loop {
            let i = self.nget(blk, level, bound)?;
            let b = &self.cache.buf(i)[..];
            p.blk[level] = blk;
            if level == 0 {
                let (pos, found) = match node::search(b, k) {
                    Ok(x) => (x, true),
                    Err(x) => (x, false),
                };
                p.idx[0] = pos;
                return Ok((p, found));
            }
            let ci = node::child_index(b, k);
            let child = node::child(b, ci);
            let g = node::txn(b);
            p.idx[level] = ci;
            let next = if cow {
                let nc = self.cow(child, level - 1, g)?;
                if nc != child {
                    let j = self.nmut(blk, level)?;
                    node::set_child(&mut self.cache.buf_mut(j)[..], ci, nc);
                }
                nc
            } else {
                child
            };
            blk = next;
            level -= 1;
            bound = g;
        }
    }

    /// Calls `f` with the value stored under `k`.
    pub(crate) fn tree_with<R>(&mut self, k: &Key, f: impl FnOnce(&[u8]) -> R) -> Result<Option<R>> {
        let (p, found) = self.descend(k, false)?;
        if !found {
            return Ok(None);
        }
        let i = self.nget(p.blk[0], 0, self.txn)?;
        Ok(Some(f(node::val(&self.cache.buf(i)[..], p.idx[0]))))
    }

    /// Inserts or replaces.
    pub(crate) fn tree_put(&mut self, k: Key, v: &[u8]) -> Result<()> {
        debug_assert!(v.len() <= node::MAX_VAL);
        let (p, found) = self.descend(&k, true)?;
        let pos = p.idx[0];
        let i = self.nmut(p.blk[0], 0)?;
        let b = &mut self.cache.buf_mut(i)[..];
        if found {
            if node::vlen(b, pos) == v.len() {
                node::val_mut(b, pos).copy_from_slice(v);
                return Ok(());
            }
            node::remove_at(b, pos);
        }
        self.insert_up(&p, pos, k, v)
    }

    /// Edits the value under `k` in place (same length). `false` if absent.
    pub(crate) fn tree_update(&mut self, k: &Key, f: impl FnOnce(&mut [u8])) -> Result<bool> {
        if !self.descend(k, false)?.1 {
            return Ok(false);
        }
        let (p, _) = self.descend(k, true)?;
        let i = self.nmut(p.blk[0], 0)?;
        f(node::val_mut(&mut self.cache.buf_mut(i)[..], p.idx[0]));
        Ok(true)
    }

    /// Removes `k`. `false` if absent.
    pub(crate) fn tree_del(&mut self, k: &Key) -> Result<bool> {
        if !self.descend(k, false)?.1 {
            return Ok(false);
        }
        let (p, _) = self.descend(k, true)?;
        let i = self.nmut(p.blk[0], 0)?;
        node::remove_at(&mut self.cache.buf_mut(i)[..], p.idx[0]);
        self.rebalance(&p)?;
        Ok(true)
    }

    fn insert_up(&mut self, p: &Path, pos: usize, k: Key, v: &[u8]) -> Result<()> {
        let mut split = self.insert_one(p.blk[0], 0, pos, k, v)?;
        let mut level = 0;
        while let Some((sep, right)) = split {
            if level == self.root_level {
                if level + 1 >= MAX_LEVELS {
                    return Err(Error::Corrupt);
                }
                let left = p.blk[level];
                let li = self.nget(left, level, self.txn)?;
                let lk = node::key(&self.cache.buf(li)[..], 0);
                let nr = self.alloc_meta()?;
                let j = self.cache.put_new(&self.disk, nr)?;
                self.cache.set_node(j);
                let b = &mut self.cache.buf_mut(j)[..];
                node::init(b, nr, self.txn, level + 1);
                node::push(b, lk, &left.to_le_bytes());
                node::push(b, sep, &right.to_le_bytes());
                self.root = nr;
                self.root_level = level + 1;
                return Ok(());
            }
            split = self.insert_one(p.blk[level + 1], level + 1, p.idx[level + 1] + 1, sep, &right.to_le_bytes())?;
            level += 1;
        }
        Ok(())
    }

    /// Inserts into one node; on overflow splits it and returns the new right sibling.
    fn insert_one(&mut self, blk: u64, level: usize, pos: usize, k: Key, v: &[u8]) -> Result<Option<(Key, u64)>> {
        let i = self.nmut(blk, level)?;
        if node::fits(&self.cache.buf(i)[..], v.len()) {
            node::insert_at(&mut self.cache.buf_mut(i)[..], pos, k, v);
            return Ok(None);
        }
        self.tmp.copy_from_slice(&self.cache.buf(i)[..]);
        let n = node::nitems(&self.tmp[..]) + 1;
        let m = node::split_point(&self.tmp[..], pos, v.len());
        let rb = self.alloc_meta()?;
        let i = self.nmut(blk, level)?;
        let b = &mut self.cache.buf_mut(i)[..];
        node::init(b, blk, self.txn, level);
        node::append_combined(b, &self.tmp[..], 0, m, pos, k, v);
        let j = self.cache.put_new(&self.disk, rb)?;
        self.cache.set_node(j);
        let b = &mut self.cache.buf_mut(j)[..];
        node::init(b, rb, self.txn, level);
        node::append_combined(b, &self.tmp[..], m, n, pos, k, v);
        Ok(Some((node::key(b, 0), rb)))
    }

    /// After a removal at `p`: frees empty nodes, merges underfull ones, collapses the root.
    fn rebalance(&mut self, p: &Path) -> Result<()> {
        let mut level = 0;
        while level < self.root_level {
            let blk = p.blk[level];
            let i = self.nget(blk, level, self.txn)?;
            let (n, used) = (node::nitems(&self.cache.buf(i)[..]), node::used(&self.cache.buf(i)[..]));
            let (parent, pi) = (p.blk[level + 1], p.idx[level + 1]);
            if n == 0 {
                self.free_node(blk, self.txn)?;
                let j = self.nmut(parent, level + 1)?;
                node::remove_at(&mut self.cache.buf_mut(j)[..], pi);
                level += 1;
                continue;
            }
            if used >= UNDERFULL {
                break;
            }
            let j = self.nget(parent, level + 1, self.txn)?;
            let pn = node::nitems(&self.cache.buf(j)[..]);
            if pn < 2 {
                level += 1;
                continue;
            }
            let si = if pi + 1 < pn { pi + 1 } else { pi - 1 };
            let sib = node::child(&self.cache.buf(j)[..], si);
            if sib == blk {
                return Err(Error::Corrupt);
            }
            let s = self.nget(sib, level, self.txn)?;
            let sb = &self.cache.buf(s)[..];
            let (sused, sgen) = (node::used(sb), node::txn(sb));
            if used + sused > CAP {
                break;
            }
            self.tmp.copy_from_slice(sb);
            if si > pi {
                let i = self.nmut(blk, level)?;
                node::append_all(&mut self.cache.buf_mut(i)[..], &self.tmp[..]);
                let j = self.nmut(parent, level + 1)?;
                node::remove_at(&mut self.cache.buf_mut(j)[..], si);
            } else {
                let i = self.nmut(blk, level)?;
                self.tmp2.copy_from_slice(&self.cache.buf(i)[..]);
                let b = &mut self.cache.buf_mut(i)[..];
                node::init(b, blk, self.txn, level);
                node::append_all(b, &self.tmp[..]);
                node::append_all(b, &self.tmp2[..]);
                let j = self.nmut(parent, level + 1)?;
                let pb = &mut self.cache.buf_mut(j)[..];
                let sk = node::key(pb, si);
                node::set_key(pb, pi, sk);
                node::remove_at(pb, si);
            }
            self.free_node(sib, sgen)?;
            level += 1;
        }
        // Collapse single-child roots.
        while self.root_level > 0 {
            let i = self.nget(self.root, self.root_level, self.txn)?;
            let b = &self.cache.buf(i)[..];
            let n = node::nitems(b);
            if n == 0 {
                return Err(Error::Corrupt);
            }
            if n != 1 {
                break;
            }
            let (c, g) = (node::child(b, 0), node::txn(b));
            let old = self.root;
            self.root = c;
            self.root_level -= 1;
            self.free_node(old, g)?;
        }
        Ok(())
    }

    // ---- iteration -------------------------------------------------------------------------

    /// First item with key >= `k`.
    pub(crate) fn seek(&mut self, k: &Key) -> Result<Option<Path>> {
        let (p, _) = self.descend(k, false)?;
        self.normalize(p)
    }

    /// The item after `p`.
    pub(crate) fn path_next(&mut self, mut p: Path) -> Result<Option<Path>> {
        p.idx[0] += 1;
        self.normalize(p)
    }

    /// Moves a past-the-end leaf position to the next item in key order.
    fn normalize(&mut self, mut p: Path) -> Result<Option<Path>> {
        loop {
            let i = self.nget(p.blk[0], 0, self.txn)?;
            if p.idx[0] < node::nitems(&self.cache.buf(i)[..]) {
                return Ok(Some(p));
            }
            let mut l = 1;
            loop {
                if l > p.top {
                    return Ok(None);
                }
                let j = self.nget(p.blk[l], l, self.txn)?;
                p.idx[l] += 1;
                if p.idx[l] < node::nitems(&self.cache.buf(j)[..]) {
                    break;
                }
                l += 1;
            }
            while l > 0 {
                let j = self.nget(p.blk[l], l, self.txn)?;
                let c = node::child(&self.cache.buf(j)[..], p.idx[l]);
                l -= 1;
                p.blk[l] = c;
                p.idx[l] = 0;
            }
        }
    }

    /// Last item with key <= `k`.
    pub(crate) fn find_le(&mut self, k: &Key) -> Result<Option<Path>> {
        let (mut p, found) = self.descend(k, false)?;
        if found {
            return Ok(Some(p));
        }
        if p.idx[0] > 0 {
            p.idx[0] -= 1;
            return Ok(Some(p));
        }
        let mut l = 1;
        loop {
            if l > p.top {
                return Ok(None);
            }
            if p.idx[l] > 0 {
                p.idx[l] -= 1;
                break;
            }
            l += 1;
        }
        while l > 0 {
            let j = self.nget(p.blk[l], l, self.txn)?;
            let c = node::child(&self.cache.buf(j)[..], p.idx[l]);
            l -= 1;
            let k = self.nget(c, l, self.txn)?;
            let n = node::nitems(&self.cache.buf(k)[..]);
            if n == 0 {
                return Err(Error::Corrupt);
            }
            p.blk[l] = c;
            p.idx[l] = n - 1;
        }
        Ok(Some(p))
    }

    pub(crate) fn path_key(&mut self, p: &Path) -> Result<Key> {
        let i = self.nget(p.blk[0], 0, self.txn)?;
        Ok(node::key(&self.cache.buf(i)[..], p.idx[0]))
    }

    pub(crate) fn path_with<R>(&mut self, p: &Path, f: impl FnOnce(Key, &[u8]) -> R) -> Result<R> {
        let i = self.nget(p.blk[0], 0, self.txn)?;
        let b = &self.cache.buf(i)[..];
        Ok(f(node::key(b, p.idx[0]), node::val(b, p.idx[0])))
    }

    // ---- extents ---------------------------------------------------------------------------

    /// The extent at `p` if it belongs to `ino`; `Err(true)` if `p` is before `ino`'s extents,
    /// `Err(false)` if after.
    pub(crate) fn ext_at(&mut self, p: &Path, ino: Ino) -> Result<core::result::Result<Ext, bool>> {
        let (ds, total, txn) = (self.data_start, self.total, self.txn);
        let eo = obj(ino, T_EXTENT);
        self.path_with(p, |k, v| {
            if k.a < eo {
                Ok(Err(true))
            } else if k.a > eo {
                Ok(Err(false))
            } else {
                Ext::decode(k.b, v, ds, total, txn).map(Ok)
            }
        })?
    }

    pub(crate) fn first_extent(&mut self, ino: Ino) -> Result<Option<Ext>> {
        match self.seek(&k_ext(ino, 0))? {
            Some(p) => Ok(self.ext_at(&p, ino)?.ok()),
            None => Ok(None),
        }
    }
}
