//! Named copy-on-write snapshots stored in the superblock.
//!
//! Each snapshot records `(name, root, root_level, nodes, seq, created)` of a committed B+tree.
//! Blocks referenced by any snapshot are kept in `Fs::snap_pinned` so CoW overwrites and
//! deletes on the live tree never defer-free pinned blocks. Restoring switches the live tree
//! root to the snapshot's root, keeping `next_ino` monotonic and reclaiming unpinned blocks.

use alloc::vec;
use alloc::vec::Vec;

use crate::fs::Fs;
use crate::layout::{Ext, SnapEntry, T_EXTENT, valid_snap_name_bytes};
use crate::node;
use crate::{BS, BlockDevice, Error, MAX_SNAPSHOTS, Result, SNAP_NAME_MAX, SnapshotInfo};

#[inline]
pub(crate) fn bit_get(bits: &[u64], b: u64) -> bool {
    let w = (b / 64) as usize;
    w < bits.len() && (bits[w] & (1u64 << (b % 64))) != 0
}

#[inline]
pub(crate) fn bit_set(bits: &mut [u64], b: u64) {
    let w = (b / 64) as usize;
    if w < bits.len() {
        bits[w] |= 1u64 << (b % 64);
    }
}

fn validate_snap_name(name: &str) -> Result<()> {
    if name.len() > SNAP_NAME_MAX {
        return Err(Error::NameTooLong);
    }
    if !valid_snap_name_bytes(name.as_bytes()) {
        return Err(Error::InvalidName);
    }
    Ok(())
}

impl<D: BlockDevice> Fs<D> {
    pub(crate) fn is_snap_pinned(&self, b: u64) -> bool {
        bit_get(&self.snap_pinned, b)
    }

    pub(crate) fn bitmap_word_len(&self) -> usize {
        self.total.div_ceil(64) as usize
    }

    /// Validates every node and extent reachable from `(root, root_level)` and marks those
    /// blocks in `out_refs`.
    pub(crate) fn walk_tree_refs(
        &mut self,
        root: u64,
        root_level: usize,
        max_gen: u64,
        expected_nodes: u64,
        out_refs: &mut [u64],
    ) -> Result<()> {
        let words = self.bitmap_word_len();
        let mut seen = vec![0u64; words];
        let mut buf = vec![0u8; BS];
        let mut stack: Vec<(u64, usize, u64)> = vec![(root, root_level, max_gen)];
        let mut nodes_found = 0u64;
        while let Some((blk, level, bound)) = stack.pop() {
            if blk < self.data_start || blk >= self.total || !self.space.is_used(blk) {
                return Err(Error::Corrupt);
            }
            if bit_get(&seen, blk) {
                return Err(Error::Corrupt);
            }
            bit_set(&mut seen, blk);
            bit_set(out_refs, blk);
            nodes_found += 1;

            let i = self.nget(blk, level, bound)?;
            buf.copy_from_slice(&self.cache.buf(i)[..]);
            let n = node::nitems(&buf);
            let g = node::txn(&buf);
            if level > 0 {
                for s in (0..n).rev() {
                    stack.push((node::child(&buf, s), level - 1, g));
                }
                continue;
            }
            for s in 0..n {
                let k = node::key(&buf, s);
                if (k.a & 15) == T_EXTENT && (k.a >> 4) > 0 {
                    let e = Ext::decode(k.b, node::val(&buf, s), self.data_start, self.total, g)?;
                    for d in e.disk..e.disk + e.len {
                        if !self.space.is_used(d) || bit_get(&seen, d) {
                            return Err(Error::Corrupt);
                        }
                        bit_set(&mut seen, d);
                        bit_set(out_refs, d);
                    }
                }
            }
        }
        if nodes_found != expected_nodes {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    pub(crate) fn rebuild_snap_pinned(&mut self) -> Result<()> {
        if self.snaps.is_empty() {
            self.snap_pinned.clear();
            return Ok(());
        }
        let snaps = self.snaps.clone();
        let mut pinned = vec![0u64; self.bitmap_word_len()];
        for s in snaps {
            self.walk_tree_refs(s.root, s.root_level as usize, s.seq, s.nodes, &mut pinned)?;
        }
        self.snap_pinned = pinned;
        Ok(())
    }

    /// Queues contiguous runs of `data_start..total` blocks for deferred free when `pred(b)` holds.
    fn queue_deferred_where(&mut self, mut pred: impl FnMut(&Self, u64) -> bool) -> Result<()> {
        let mut run_start = 0u64;
        let mut run_len = 0u64;
        for b in self.data_start..self.total {
            if self.space.is_used(b) && pred(self, b) {
                if run_len == 0 {
                    run_start = b;
                    run_len = 1;
                } else {
                    run_len += 1;
                }
            } else if run_len > 0 {
                self.space.free_deferred(run_start, run_len)?;
                run_len = 0;
            }
        }
        if run_len > 0 {
            self.space.free_deferred(run_start, run_len)?;
        }
        Ok(())
    }

    /// Creates a named copy-on-write snapshot of the current volume state.
    pub fn snapshot_create(&mut self, name: &str) -> Result<SnapshotInfo> {
        self.writable()?;
        validate_snap_name(name)?;
        if self.snaps.iter().any(|s| s.name_bytes() == name.as_bytes()) {
            return Err(Error::Exists);
        }
        if self.snaps.len() >= MAX_SNAPSHOTS {
            return Err(Error::NoSpace);
        }
        self.sync()?;

        let mut raw_name = [0u8; SNAP_NAME_MAX];
        raw_name[..name.len()].copy_from_slice(name.as_bytes());
        let entry = SnapEntry {
            name_len: name.len() as u8,
            root_level: self.root_level as u8,
            root: self.root,
            nodes: self.nodes,
            seq: self.seq,
            created: self.now(),
            name: raw_name,
        };

        // After `sync()`, `space.pending` is empty, so all used data-region blocks belong to
        // the live tree or an existing snapshot; mark all of them pinned.
        let words = self.bitmap_word_len();
        if self.snap_pinned.len() != words {
            self.snap_pinned.resize(words, 0);
        }
        let used_words = self.space.words();
        for (dst, &src) in self.snap_pinned.iter_mut().zip(used_words.iter()) {
            *dst |= src;
        }
        for b in 0..self.data_start {
            let w = (b / 64) as usize;
            if w < self.snap_pinned.len() {
                self.snap_pinned[w] &= !(1u64 << (b % 64));
            }
        }

        self.snaps.push(entry);
        self.mutations += 1;
        if let Err(e) = self.commit() {
            self.poison(e);
            return Err(e);
        }
        Ok(entry.to_info())
    }

    /// Lists all snapshots stored in the volume superblock.
    pub fn snapshot_list(&self) -> Vec<SnapshotInfo> {
        self.snaps.iter().map(|s| s.to_info()).collect()
    }

    /// Restores the live tree atomically to the named snapshot and frees unpinned blocks.
    pub fn snapshot_restore(&mut self, name: &str) -> Result<()> {
        self.writable()?;
        validate_snap_name(name)?;
        let snap = *self
            .snaps
            .iter()
            .find(|s| s.name_bytes() == name.as_bytes())
            .ok_or(Error::NotFound)?;
        self.sync()?;

        self.root = snap.root;
        self.root_level = snap.root_level as usize;
        self.nodes = snap.nodes;
        self.cache.clear();
        self.queue_deferred_where(|fs, b| !fs.is_snap_pinned(b))?;
        self.mutations += 1;
        if let Err(e) = self.commit() {
            self.poison(e);
            return Err(e);
        }
        self.op(|fs| fs.reclaim_orphans())?;
        self.sync()?;
        Ok(())
    }

    /// Deletes a named snapshot and reclaims blocks no longer referenced by live or other snapshots.
    pub fn snapshot_delete(&mut self, name: &str) -> Result<()> {
        self.writable()?;
        validate_snap_name(name)?;
        let idx = self
            .snaps
            .iter()
            .position(|s| s.name_bytes() == name.as_bytes())
            .ok_or(Error::NotFound)?;
        self.sync()?;

        let words = self.bitmap_word_len();
        let new_pinned = if self.snaps.len() == 1 {
            Vec::new()
        } else {
            let mut p = vec![0u64; words];
            let snaps = self.snaps.clone();
            for (i, s) in snaps.into_iter().enumerate() {
                if i != idx {
                    self.walk_tree_refs(s.root, s.root_level as usize, s.seq, s.nodes, &mut p)?;
                }
            }
            p
        };
        let mut live_refs = vec![0u64; words];
        self.walk_tree_refs(self.root, self.root_level, self.seq, self.nodes, &mut live_refs)?;

        self.snaps.remove(idx);
        self.snap_pinned = new_pinned;
        self.queue_deferred_where(|fs, b| !bit_get(&live_refs, b) && !fs.is_snap_pinned(b))?;
        self.mutations += 1;
        if let Err(e) = self.commit() {
            self.poison(e);
            return Err(e);
        }
        Ok(())
    }
}
