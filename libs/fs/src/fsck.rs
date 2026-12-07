//! Full consistency check (tests, `vibefs fsck`). Walks the whole tree; memory grows with
//! the amount of metadata. Not needed at mount: the copy-on-write commit protocol keeps the
//! on-disk state consistent by construction.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::fs::Fs;
use crate::layout::*;
use crate::node::{self, Key};
use crate::{BS, BlockDevice, Error, Ino, ROOT_INO, Result};

/// What [`Fs::fsck`] found.
#[derive(Clone, Debug, Default)]
pub struct FsckReport {
    /// Every inconsistency found (empty = clean).
    pub errors: Vec<String>,
    /// Regular files (including orphans).
    pub files: u64,
    /// Directories.
    pub dirs: u64,
    /// Orphans (unlinked while open).
    pub orphans: u64,
    /// Tree nodes.
    pub nodes: u64,
    /// Tree height (levels).
    pub height: u64,
    /// Blocks referenced by extents.
    pub data_blocks: u64,
    /// Blocks marked used in the bitmap.
    pub used_blocks: u64,
    /// Volume size in blocks.
    pub total_blocks: u64,
}

impl FsckReport {
    /// No errors.
    pub fn is_clean(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Walk stack entry: block, level, key bounds, generation bound.
type Visit = (u64, usize, Option<Key>, Option<Key>, u64);

struct Dent {
    dir: Ino,
    child: Ino,
    kind: u16,
}

impl<D: BlockDevice> Fs<D> {
    /// Checks the whole filesystem (the current state, including uncommitted changes):
    /// every node valid, keys ordered and within their parent's bounds, every block either
    /// referenced exactly once (fixed area, tree nodes, extents) or free in the bitmap, the
    /// used count right, extents within file sizes and non-overlapping, inline data
    /// consistent, directory entry counts right, every inode named exactly once (or listed as
    /// an orphan) by a directory of the right kind, the tree reachable from the root and
    /// acyclic. Returns `Err` only for device errors.
    pub fn fsck(&mut self) -> Result<FsckReport> {
        let mut r = FsckReport { total_blocks: self.total, height: self.root_level as u64 + 1, ..Default::default() };
        let total = self.total;
        let mut refs = vec![0u64; total.div_ceil(64) as usize];
        let err = |r: &mut FsckReport, s: String| {
            if r.errors.len() < 1000 {
                r.errors.push(s);
            }
        };
        let mark = |refs: &mut Vec<u64>, b: u64| -> bool {
            let (w, m) = ((b / 64) as usize, 1u64 << (b % 64));
            let dup = refs[w] & m != 0;
            refs[w] |= m;
            !dup
        };
        for b in 0..self.data_start {
            mark(&mut refs, b);
        }

        let mut inodes: BTreeMap<Ino, Inode> = BTreeMap::new();
        let mut inline: BTreeMap<Ino, u64> = BTreeMap::new();
        let mut exts: BTreeMap<Ino, Vec<Ext>> = BTreeMap::new();
        let mut dents: Vec<Dent> = Vec::new();
        let mut orphans: BTreeSet<Ino> = BTreeSet::new();

        // (block, level, lower bound, upper bound, generation bound)
        let mut stack: Vec<Visit> = vec![(self.root, self.root_level, None, None, self.txn)];
        let mut item = Vec::new();
        while let Some((blk, level, lo, hi, bound)) = stack.pop() {
            if blk < self.data_start || blk >= total {
                err(&mut r, format!("node pointer {blk} out of range"));
                continue;
            }
            if !mark(&mut refs, blk) {
                err(&mut r, format!("block {blk} referenced twice (node)"));
                continue;
            }
            r.nodes += 1;
            let i = match self.nget(blk, level, bound) {
                Ok(i) => i,
                Err(Error::Corrupt) => {
                    err(&mut r, format!("node {blk} (level {level}) invalid"));
                    continue;
                }
                Err(e) => return Err(e),
            };
            self.tmp.copy_from_slice(&self.cache.buf(i)[..]);
            let b = &self.tmp[..];
            let n = node::nitems(b);
            if n == 0 && blk != self.root {
                err(&mut r, format!("empty non-root node {blk}"));
            }
            let g = node::txn(b);
            // Children are pushed in reverse so they pop (and items arrive) in key order.
            let order: Vec<usize> = if level > 0 { (0..n).rev().collect() } else { (0..n).collect() };
            for s in order {
                let k = node::key(b, s);
                let low_ok = lo.is_none_or(|lo| k >= lo) || (level > 0 && s == 0);
                if !low_ok || hi.is_some_and(|hi| k >= hi) {
                    err(&mut r, format!("node {blk}: key {k:?} outside parent bounds"));
                }
                if level > 0 {
                    let lo2 = if s == 0 { lo } else { Some(k) };
                    let hi2 = if s + 1 < n { Some(node::key(b, s + 1)) } else { hi };
                    stack.push((node::child(b, s), level - 1, lo2, hi2, g));
                    continue;
                }
                item.clear();
                item.extend_from_slice(node::val(b, s));
                let (ino, t) = (k.a >> 4, k.a & 15);
                match t {
                    T_INODE if k.b == 0 && ino > 0 => match Inode::decode(&item) {
                        Ok(x) => {
                            inodes.insert(ino, x);
                        }
                        Err(_) => err(&mut r, format!("inode {ino}: bad record")),
                    },
                    T_INLINE if k.b == 0 && ino > 0 => {
                        inline.insert(ino, item.len() as u64);
                    }
                    T_EXTENT if ino > 0 => match Ext::decode(k.b, &item, self.data_start, total, g) {
                        Ok(e) => {
                            for d in e.disk..e.disk + e.len {
                                if !mark(&mut refs, d) {
                                    err(&mut r, format!("block {d} referenced twice (extent of {ino})"));
                                }
                            }
                            r.data_blocks += e.len;
                            exts.entry(ino).or_default().push(e);
                        }
                        Err(_) => err(&mut r, format!("inode {ino}: bad extent at {}", k.b)),
                    },
                    T_DIRENT if ino > 0 => match decode_dirent(&item) {
                        Ok((child, kind, name)) => {
                            if core::str::from_utf8(name).is_err() {
                                err(&mut r, format!("dir {ino}: entry name not UTF-8"));
                            }
                            if name_hash(name) != k.b >> 16 {
                                err(&mut r, format!("dir {ino}: entry hash mismatch"));
                            }
                            dents.push(Dent { dir: ino, child, kind });
                        }
                        Err(_) => err(&mut r, format!("dir {ino}: bad entry")),
                    },
                    T_ORPHAN if ino == 0 && item.is_empty() => {
                        orphans.insert(k.b);
                    }
                    _ => err(&mut r, format!("unknown item {k:?}")),
                }
            }
        }

        if r.nodes != self.nodes {
            let found = r.nodes;
            err(&mut r, format!("node count {} recorded, {found} found", self.nodes));
        }

        // Snapshot trees and pinned block set.
        let mut expected_pinned = vec![0u64; total.div_ceil(64) as usize];
        let mut snap_ok = true;
        for s in self.snaps.clone() {
            if s.seq > self.seq {
                err(&mut r, format!("snapshot '{}' seq {} > live {}", s.to_info().name(), s.seq, self.seq));
                snap_ok = false;
                continue;
            }
            let mut snap_refs = vec![0u64; total.div_ceil(64) as usize];
            match self.walk_tree_refs(s.root, s.root_level as usize, s.seq, s.nodes, &mut snap_refs) {
                Ok(()) => {
                    for (dst, &src) in expected_pinned.iter_mut().zip(snap_refs.iter()) {
                        *dst |= src;
                    }
                    for (dst, &src) in refs.iter_mut().zip(snap_refs.iter()) {
                        *dst |= src;
                    }
                }
                Err(Error::Corrupt) => {
                    err(&mut r, format!("snapshot '{}' tree invalid", s.to_info().name()));
                    snap_ok = false;
                }
                Err(e) => return Err(e),
            }
        }
        if snap_ok {
            if self.snaps.is_empty() {
                if !self.snap_pinned.is_empty() {
                    err(&mut r, String::from("snap_pinned non-empty with no snapshots"));
                }
            } else if self.snap_pinned != expected_pinned {
                err(&mut r, String::from("snap_pinned does not match snapshot union"));
            }
        }

        // Space map.
        let pending: BTreeSet<u64> = self.space.pending.iter().flat_map(|&(s, l)| s..s + l).collect();
        let mut used = 0;
        for b in 0..total {
            let referenced = refs[(b / 64) as usize] & (1 << (b % 64)) != 0;
            let set = self.space.is_used(b);
            used += set as u64;
            if referenced && !set {
                err(&mut r, format!("block {b} in use but free in the bitmap"));
            } else if !referenced && set && !pending.contains(&b) {
                err(&mut r, format!("block {b} leaked (marked used, unreferenced)"));
            }
        }
        if used != self.space.used {
            err(&mut r, format!("used count {} != bitmap {}", self.space.used, used));
        }
        r.used_blocks = used;

        // Inodes.
        let mut named: BTreeMap<Ino, Vec<&Dent>> = BTreeMap::new();
        let mut entries: BTreeMap<Ino, u64> = BTreeMap::new();
        for d in &dents {
            named.entry(d.child).or_default().push(d);
            *entries.entry(d.dir).or_default() += 1;
            match inodes.get(&d.dir) {
                Some(x) if x.is_dir() => {}
                _ => err(&mut r, format!("entry in {} which is not a directory", d.dir)),
            }
            match inodes.get(&d.child) {
                Some(x) if x.kind == d.kind => {}
                Some(_) => err(&mut r, format!("entry for {} has the wrong kind", d.child)),
                None => err(&mut r, format!("entry in {} names missing inode {}", d.dir, d.child)),
            }
        }
        match inodes.get(&ROOT_INO) {
            Some(x) if x.is_dir() && x.parent == ROOT_INO => {}
            _ => err(&mut r, String::from("root directory missing or invalid")),
        }
        for (&ino, x) in &inodes {
            if ino >= self.next_ino {
                err(&mut r, format!("inode {ino} >= next_ino {}", self.next_ino));
            }
            let names = named.get(&ino).map_or(0, |v| v.len());
            if ino == ROOT_INO {
                if names != 0 {
                    err(&mut r, String::from("root has a directory entry"));
                }
            } else if x.nlink == 1 {
                if names != 1 {
                    err(&mut r, format!("inode {ino} has {names} names"));
                } else if named[&ino][0].dir != x.parent {
                    err(&mut r, format!("inode {ino}: parent {} but named in {}", x.parent, named[&ino][0].dir));
                }
                if orphans.contains(&ino) {
                    err(&mut r, format!("inode {ino} is linked and an orphan"));
                }
            } else if names != 0 || !orphans.contains(&ino) || x.is_dir() {
                err(&mut r, format!("inode {ino}: nlink 0 but not a proper orphan"));
            }
            if x.is_dir() {
                r.dirs += 1;
                if inline.contains_key(&ino) || exts.contains_key(&ino) {
                    err(&mut r, format!("directory {ino} has data"));
                }
                let n = entries.get(&ino).copied().unwrap_or(0);
                if n != x.nentries {
                    err(&mut r, format!("directory {ino}: {} entries recorded, {n} found", x.nentries));
                }
                continue;
            }
            r.files += 1;
            let has_inline = inline.get(&ino);
            if (x.flags & F_INLINE != 0) != has_inline.is_some() {
                err(&mut r, format!("file {ino}: inline flag mismatch"));
            }
            if let Some(&l) = has_inline
                && (l != x.size || exts.contains_key(&ino) || x.blocks != 0)
            {
                err(&mut r, format!("file {ino}: inline length {l} vs size {} / has extents", x.size));
            }
            let mut sum = 0;
            let mut prev_end = 0;
            let limit = x.size.div_ceil(BS as u64);
            for e in exts.get(&ino).map(|v| v.as_slice()).unwrap_or(&[]) {
                if e.fb < prev_end {
                    err(&mut r, format!("file {ino}: overlapping extents at {}", e.fb));
                }
                if e.end() > limit {
                    err(&mut r, format!("file {ino}: extent {}+{} beyond size {}", e.fb, e.len, x.size));
                }
                prev_end = e.end();
                sum += e.len;
            }
            if sum != x.blocks {
                err(&mut r, format!("file {ino}: {} blocks recorded, {sum} mapped", x.blocks));
            }
        }
        for &ino in exts.keys().chain(inline.keys()) {
            if !inodes.contains_key(&ino) {
                err(&mut r, format!("data for missing inode {ino}"));
            }
        }
        for &o in &orphans {
            if inodes.get(&o).is_none_or(|x| x.nlink != 0) {
                err(&mut r, format!("orphan {o} is not an unlinked inode"));
            }
        }
        r.orphans = orphans.len() as u64;

        // Reachability: every linked inode is reachable from the root exactly once.
        let mut children: BTreeMap<Ino, Vec<Ino>> = BTreeMap::new();
        for d in &dents {
            children.entry(d.dir).or_default().push(d.child);
        }
        let mut seen: BTreeSet<Ino> = BTreeSet::new();
        let mut q = VecDeque::from([ROOT_INO]);
        seen.insert(ROOT_INO);
        while let Some(x) = q.pop_front() {
            for &c in children.get(&x).map(|v| v.as_slice()).unwrap_or(&[]) {
                if seen.insert(c) {
                    q.push_back(c);
                } else {
                    err(&mut r, format!("inode {c} reached twice (cycle or hard link)"));
                }
            }
        }
        for (&ino, x) in &inodes {
            if x.nlink == 1 && !seen.contains(&ino) {
                err(&mut r, format!("inode {ino} unreachable from the root"));
            }
        }
        Ok(r)
    }
}
