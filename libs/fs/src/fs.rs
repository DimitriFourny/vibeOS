//! The filesystem object: format, mount, transactions (commit), space checks, inode access.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use crate::cache::{Cache, Disk, IO_MAX};
use crate::layout::*;
use crate::node;
use crate::space::Space;
use crate::{BS, BlockDevice, Error, Ino, ROOT_INO, Result, Stat, StatFs};

/// Caller-supplied clock: nanoseconds from any fixed origin (used for timestamps only).
pub type Clock = Box<dyn Fn() -> u64 + Send + Sync>;

/// Options for [`format`].
#[derive(Clone, Debug, Default)]
pub struct FormatOptions {
    /// Volume size in 4 KiB blocks; `None` = the whole device.
    pub blocks: Option<u64>,
    /// Volume id (any value; e.g. from a random source).
    pub uuid: u64,
    /// Format time (the root directory's timestamps).
    pub time: u64,
}

/// Options for [`Fs::mount`].
pub struct MountOptions {
    /// Mount read-only (forced when the device is read-only or the volume has unknown
    /// read-only-compatible features). Nothing is ever written.
    pub read_only: bool,
    /// Block cache budget in bytes (default 4 MiB, minimum 128 KiB).
    pub cache_bytes: usize,
    /// Timestamp source; `None` = all timestamps 0.
    pub clock: Option<Clock>,
}

impl Default for MountOptions {
    fn default() -> Self {
        MountOptions { read_only: false, cache_bytes: 4 << 20, clock: None }
    }
}

/// Space class of an operation: deletions may use the reserve.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    Normal,
    Delete,
}

/// A mounted vibe-fs volume.
///
/// All methods take `&mut self`: the filesystem is not internally synchronized. Share it
/// between threads behind one lock (the kernel's `Mutex<Fs<..>>`); see the crate docs for
/// the bound on work done under that lock.
pub struct Fs<D: BlockDevice> {
    pub(crate) disk: Disk<D>,
    pub(crate) cache: Cache,
    pub(crate) space: Space,
    pub(crate) total: u64,
    pub(crate) data_start: u64,
    pub(crate) bm_start: [u64; 2],
    /// Last committed transaction.
    pub(crate) seq: u64,
    /// The open transaction (`seq + 1`): nodes and extents with this generation may be
    /// modified in place.
    pub(crate) txn: u64,
    pub(crate) root: u64,
    pub(crate) root_level: usize,
    /// Tree nodes in the current tree / in the last committed tree.
    pub(crate) nodes: u64,
    pub(crate) committed_nodes: u64,
    pub(crate) next_ino: u64,
    uuid: u64,
    format_time: u64,
    ro: bool,
    /// `mutations` at the last commit: the open transaction has changes iff they differ.
    clean_mark: u64,
    poisoned: Option<Error>,
    /// Bumped by every change to the in-memory state (detects partial operations).
    pub(crate) mutations: u64,
    pub(crate) open: BTreeMap<Ino, u32>,
    /// Named copy-on-write snapshots stored in the superblock.
    pub(crate) snaps: Vec<SnapEntry>,
    /// Bitset of blocks referenced by at least one snapshot (empty when `snaps` is empty).
    pub(crate) snap_pinned: Vec<u64>,
    /// Orphans whose reclaim ran out of space; retried at `sync`.
    pub(crate) stalled: bool,
    pub(crate) tmp: Box<[u8; BS]>,
    pub(crate) tmp2: Box<[u8; BS]>,
    pub(crate) stage: Vec<u8>,
    clock: Option<Clock>,
}

fn boxed_block() -> Box<[u8; BS]> {
    let v: Box<[u8]> = vec![0u8; BS].into_boxed_slice();
    match v.try_into() {
        Ok(b) => b,
        Err(_) => unreachable!(),
    }
}

fn geometry<D: BlockDevice>(dev: &D) -> Result<(u64, u64)> {
    let bs = dev.block_size();
    if !bs.is_power_of_two() || !(512..=BS).contains(&bs) {
        return Err(Error::Unsupported);
    }
    let spb = (BS / bs) as u64;
    Ok((spb, dev.num_blocks() / spb))
}

/// Creates an empty filesystem on `dev` (destroying its contents).
///
/// Writes the superblock slots, both bitmap regions' first copy and the root directory;
/// cost is one bitmap pass (32 KiB per GiB) plus a handful of blocks.
pub fn format<D: BlockDevice>(dev: &D, opts: &FormatOptions) -> Result<()> {
    let (spb, dev_blocks) = geometry(dev)?;
    if dev.read_only() {
        return Err(Error::ReadOnly);
    }
    let total = opts.blocks.unwrap_or(dev_blocks);
    if total > dev_blocks || total < MIN_BLOCKS {
        return Err(Error::Invalid);
    }
    if total > MAX_BLOCKS {
        return Err(Error::Unsupported);
    }
    let disk = Disk { dev, spb };
    let nbm = bitmap_blocks(total);
    let data_start = SB_SLOTS + 2 * nbm;
    let zero = vec![0u8; 2 * BS];
    // Invalidate any previous filesystem before anything else lands.
    disk.write(0, &zero)?;
    disk.flush()?;

    let root = data_start;
    let mut b = vec![0u8; BS];
    node::init(&mut b, root, 1, 0);
    let ri = Inode {
        kind: KIND_DIR,
        mode: 0o755,
        nlink: 1,
        parent: ROOT_INO,
        crtime: opts.time,
        mtime: opts.time,
        ..Inode::default()
    };
    node::push(&mut b, k_inode(ROOT_INO), &ri.encode());
    node::seal(&mut b);
    disk.write(root, &b)?;

    let mut space = Space::new(total, data_start);
    space.mark_used(root, 1)?;
    let region = SB_SLOTS + nbm; // seq 1 -> region 1
    let mut stage = vec![0u8; IO_MAX * BS];
    let mut g = 0;
    while g < nbm {
        let n = (nbm - g).min(IO_MAX as u64);
        for k in 0..n {
            let out = &mut stage[k as usize * BS..(k as usize + 1) * BS];
            space.encode_block(g + k, out);
            seal_bitmap(out, g + k);
        }
        disk.write(region + g, &stage[..n as usize * BS])?;
        g += n;
    }
    disk.flush()?;
    let sb = Super {
        total,
        seq: 1,
        root,
        root_level: 0,
        nodes: 1,
        next_ino: ROOT_INO + 1,
        used: space.used,
        bm_start: [SB_SLOTS, SB_SLOTS + nbm],
        bm_blocks: nbm,
        uuid: opts.uuid,
        format_time: opts.time,
        commit_time: opts.time,
        ..Super::default()
    };
    let mut sbb = boxed_block();
    sb.encode(&mut sbb);
    disk.write(1, &sbb[..])?;
    disk.flush()
}

/// What [`probe`] found on a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probe {
    /// Both superblock slots are all zeros: never formatted (safe to [`format`]).
    Blank,
    /// A vibe-fs superblock signature is present (mount it; if that fails, it is damaged).
    VibeFs,
    /// Something else is on the device (do not format it without asking).
    Other,
}

/// Looks at the superblock slots without mounting (two block reads).
pub fn probe<D: BlockDevice>(dev: &D) -> Result<Probe> {
    let (spb, blocks) = geometry(dev)?;
    if blocks < SB_SLOTS {
        return Err(Error::Unsupported);
    }
    let disk = Disk { dev, spb };
    let mut b = vec![0u8; 2 * BS];
    disk.read(0, &mut b)?;
    if b[..8] == SB_MAGIC || b[BS..BS + 8] == SB_MAGIC {
        Ok(Probe::VibeFs)
    } else if b.iter().all(|&x| x == 0) {
        Ok(Probe::Blank)
    } else {
        Ok(Probe::Other)
    }
}

impl<D: BlockDevice> Fs<D> {
    /// Mounts the filesystem on `dev`.
    ///
    /// Reads both superblocks, the bitmap of the newest valid commit (32 KiB per GiB, in a few
    /// large requests) and the root node. A read-write mount then reclaims orphans (files
    /// unlinked while open when the system went down). No full-disk scan ever happens.
    pub fn mount(dev: D, opts: MountOptions) -> Result<Fs<D>> {
        let (spb, dev_blocks) = geometry(&dev)?;
        let disk = Disk { dev, spb };
        let mut b = boxed_block();
        let mut best: Option<Super> = None;
        let mut foreign = false;
        for slot in 0..SB_SLOTS {
            disk.read(slot, &mut b[..])?;
            if b[0..8] == SB_MAGIC[..] && crate::layout::get32(&b[..], 8) != VERSION {
                foreign = true;
            }
            if let Some(s) = Super::decode(&b[..])
                && s.seq % 2 == slot
                && best.as_ref().is_none_or(|x| s.seq > x.seq)
            {
                best = Some(s);
            }
        }
        let sb = match best {
            Some(s) => s,
            None if foreign => return Err(Error::Unsupported),
            None => return Err(Error::Corrupt),
        };
        if sb.incompat & !INCOMPAT_KNOWN != 0 {
            return Err(Error::Unsupported);
        }
        if !sb.sane(dev_blocks) {
            return Err(Error::Corrupt);
        }
        let ro = opts.read_only || disk.dev.read_only() || sb.ro_compat & !RO_COMPAT_KNOWN != 0;
        let nbm = sb.bm_blocks;
        let data_start = SB_SLOTS + 2 * nbm;
        let mut space = Space::new(sb.total, data_start);
        let region = sb.bm_start[(sb.seq % 2) as usize];
        let mut stage = vec![0u8; IO_MAX * BS];
        let mut g = 0;
        while g < nbm {
            let n = (nbm - g).min(IO_MAX as u64);
            disk.read(region + g, &mut stage[..n as usize * BS])?;
            for k in 0..n {
                let blk = &stage[k as usize * BS..(k as usize + 1) * BS];
                if !check_bitmap(blk, g + k) || !space.decode_block(g + k, blk) {
                    return Err(Error::Corrupt);
                }
            }
            g += n;
        }
        if space.recount() != sb.used || (0..data_start).any(|x| !space.is_used(x)) || !space.is_used(sb.root) {
            return Err(Error::Corrupt);
        }
        let mut fs = Fs {
            disk,
            cache: Cache::new(opts.cache_bytes.max(128 << 10)),
            space,
            total: sb.total,
            data_start,
            bm_start: sb.bm_start,
            seq: sb.seq,
            txn: sb.seq + 1,
            root: sb.root,
            root_level: sb.root_level as usize,
            nodes: sb.nodes,
            committed_nodes: sb.nodes,
            next_ino: sb.next_ino,
            uuid: sb.uuid,
            format_time: sb.format_time,
            ro,
            clean_mark: 0,
            poisoned: None,
            mutations: 0,
            open: BTreeMap::new(),
            snaps: sb.snaps,
            snap_pinned: Vec::new(),
            stalled: false,
            tmp: boxed_block(),
            tmp2: boxed_block(),
            stage,
            clock: opts.clock,
        };
        fs.nget(fs.root, fs.root_level, fs.seq)?;
        let ri = fs.inode(ROOT_INO)?;
        if !ri.is_dir() {
            return Err(Error::Corrupt);
        }
        if !fs.snaps.is_empty() {
            fs.rebuild_snap_pinned()?;
        }
        if !fs.ro {
            fs.op(|fs| fs.reclaim_orphans())?;
        }
        Ok(fs)
    }

    /// Commits and returns the device. Open handles are dropped; orphans they kept alive
    /// are reclaimed at the next mount.
    pub fn unmount(mut self) -> Result<D> {
        if !self.ro {
            self.sync()?;
        }
        Ok(self.disk.dev)
    }

    /// Returns the device without committing (simulates power loss; tests).
    pub fn into_device(self) -> D {
        self.disk.dev
    }

    /// The underlying device.
    pub fn device(&self) -> &D {
        &self.disk.dev
    }

    /// Mounted read-only.
    pub fn is_read_only(&self) -> bool {
        self.ro
    }

    /// An I/O or corruption error abandoned the open transaction: every modification and
    /// `sync` fails with [`Error::Poisoned`] until the volume is mounted again.
    pub fn is_poisoned(&self) -> bool {
        self.poisoned.is_some()
    }

    /// There are changes not yet committed (a periodic `sync` timer can skip idle volumes).
    pub fn has_unsynced_changes(&self) -> bool {
        self.mutations != self.clean_mark
    }

    pub(crate) fn now(&self) -> u64 {
        self.clock.as_ref().map_or(0, |c| c())
    }

    /// Makes every completed operation durable: one atomic commit (writes the dirty blocks,
    /// the changed bitmap blocks and a superblock, with two device flushes). No-op when
    /// nothing changed.
    pub fn sync(&mut self) -> Result<()> {
        if self.ro {
            return Ok(());
        }
        self.writable()?;
        if self.stalled {
            self.stalled = false;
            self.op(|fs| fs.reclaim_orphans())?;
        }
        self.commit()
    }

    /// Volume usage.
    pub fn statfs(&self) -> StatFs {
        let free = self.space.free() + self.space.pending_n;
        StatFs {
            block_size: BS as u32,
            total_blocks: self.total,
            free_blocks: free,
            avail_blocks: free.saturating_sub(self.reserve()),
            uuid: self.uuid,
            seq: self.seq,
        }
    }

    /// Format time recorded in the superblock.
    pub fn format_time(&self) -> u64 {
        self.format_time
    }

    // ---- transactions ----------------------------------------------------------------------

    pub(crate) fn writable(&self) -> Result<()> {
        if self.ro {
            return Err(Error::ReadOnly);
        }
        if self.poisoned.is_some() {
            return Err(Error::Poisoned);
        }
        Ok(())
    }

    /// Runs a modifying operation. If it fails with an I/O or corruption error after having
    /// changed state, the open transaction is abandoned (poisoned).
    pub(crate) fn op<R>(&mut self, f: impl FnOnce(&mut Self) -> Result<R>) -> Result<R> {
        self.writable()?;
        let before = self.mutations;
        let r = f(self);
        if self.mutations != before
            && let Err(e) = r
            && matches!(e, Error::Io | Error::Corrupt | Error::Poisoned)
        {
            self.poison(e);
        }
        r
    }

    pub(crate) fn poison(&mut self, e: Error) {
        if self.poisoned.is_none() {
            self.poisoned = Some(e);
            // The cached state belongs to the abandoned transaction.
            self.cache.clear();
        }
    }

    /// Atomically commits the open transaction.
    ///
    /// Order: (1) deferred frees are released in the in-memory bitmap, (2) every dirty block
    /// (all of them new copies, never referenced by the committed tree) and the changed
    /// bitmap blocks (into the region the *previous* commit did not use) are written,
    /// (3) flush, (4) the superblock goes to the slot the previous commit did not use,
    /// (5) flush. Power loss before (5) completes leaves the previous commit intact and
    /// selected; after it, the new one.
    pub(crate) fn commit(&mut self) -> Result<()> {
        if self.mutations == self.clean_mark {
            return Ok(());
        }
        self.writable()?;
        let r = self.commit_inner();
        if let Err(e) = r {
            self.poison(e);
        }
        r
    }

    fn commit_inner(&mut self) -> Result<()> {
        let s = self.txn;
        self.space.release_pending()?;
        self.cache.writeback(&self.disk)?;
        let region = self.bm_start[(s % 2) as usize];
        let nbm = self.space.nbm();
        let mut g = 0;
        while g < nbm {
            if !self.space.needs_write(g) {
                g += 1;
                continue;
            }
            let mut n = 1;
            while g + n < nbm && n < IO_MAX as u64 && self.space.needs_write(g + n) {
                n += 1;
            }
            for k in 0..n {
                let out = &mut self.stage[k as usize * BS..(k as usize + 1) * BS];
                self.space.encode_block(g + k, out);
                seal_bitmap(out, g + k);
            }
            self.disk.write(region + g, &self.stage[..n as usize * BS])?;
            g += n;
        }
        self.disk.flush()?;
        let sb = Super {
            ro_compat: if self.snaps.is_empty() { 0 } else { RO_COMPAT_SNAPSHOTS },
            total: self.total,
            seq: s,
            root: self.root,
            root_level: self.root_level as u32,
            nodes: self.nodes,
            next_ino: self.next_ino,
            used: self.space.used,
            bm_start: self.bm_start,
            bm_blocks: nbm,
            uuid: self.uuid,
            format_time: self.format_time,
            commit_time: self.now(),
            snaps: self.snaps.clone(),
            ..Super::default()
        };
        sb.encode(&mut self.tmp);
        self.disk.write(s % 2, &self.tmp[..])?;
        self.disk.flush()?;
        self.seq = s;
        self.txn = s + 1;
        self.space.committed();
        self.committed_nodes = self.nodes;
        self.clean_mark = self.mutations;
        Ok(())
    }

    // ---- space -----------------------------------------------------------------------------

    /// Upper bound on the metadata blocks allocated by an operation making `edits` tree
    /// edits, `inserts` of which add an item. Copy-on-write copies each committed node at
    /// most once per transaction, so copies are at most `min(edits * levels, committed
    /// nodes)`; only inserts split nodes (at most once per level each), plus new roots.
    /// (`levels` allows for the tree growing by one level per 64 inserts.)
    pub(crate) fn meta_bound(&self, edits: u64, inserts: u64) -> u64 {
        let h = (self.root_level as u64 + 2 + inserts / 64).min(node::MAX_LEVELS as u64);
        edits.saturating_mul(h).min(self.committed_nodes) + inserts.saturating_mul(h) + h
    }

    /// Blocks kept free for deletions.
    pub(crate) fn reserve(&self) -> u64 {
        self.meta_bound(8, 4)
    }

    /// Guarantees `need` allocatable blocks (plus the reserve for normal operations),
    /// committing first to release deferred frees if that helps. Must only be called before
    /// an operation changes anything (a commit here lands on an operation boundary).
    pub(crate) fn ensure_space(&mut self, need: u64, class: Class) -> Result<()> {
        let want = need + if class == Class::Normal { self.reserve() } else { 0 };
        if self.space.free() >= want {
            return Ok(());
        }
        if self.space.pending_n > 0 {
            self.commit()?;
        }
        if self.space.free() >= want { Ok(()) } else { Err(Error::NoSpace) }
    }

    pub(crate) fn alloc_meta(&mut self) -> Result<u64> {
        self.mutations += 1;
        match self.space.alloc_meta() {
            Some(b) => {
                self.nodes += 1;
                Ok(b)
            }
            None => {
                // The space checks bound metadata use; getting here means a bug or a
                // corrupt volume. The operation is half done: abandon the transaction.
                self.poison(Error::NoSpace);
                Err(Error::Poisoned)
            }
        }
    }

    /// Frees a tree node.
    pub(crate) fn free_node(&mut self, blk: u64, txn: u64) -> Result<()> {
        self.nodes = self.nodes.checked_sub(1).ok_or(Error::Corrupt)?;
        self.free_blocks(blk, 1, txn)
    }

    /// Frees blocks according to their generation.
    pub(crate) fn free_blocks(&mut self, start: u64, len: u64, txn: u64) -> Result<()> {
        self.mutations += 1;
        if txn == self.txn {
            self.cache.discard_range(start, len);
            self.space.free_now(start, len)
        } else if self.snap_pinned.is_empty() {
            self.space.free_deferred(start, len)
        } else {
            let mut run_start = 0u64;
            let mut run_len = 0u64;
            for b in start..start + len {
                if self.is_snap_pinned(b) {
                    if run_len > 0 {
                        self.space.free_deferred(run_start, run_len)?;
                        run_len = 0;
                    }
                } else if run_len == 0 {
                    run_start = b;
                    run_len = 1;
                } else {
                    run_len += 1;
                }
            }
            if run_len > 0 {
                self.space.free_deferred(run_start, run_len)?;
            }
            Ok(())
        }
    }

    // ---- inodes ----------------------------------------------------------------------------

    pub(crate) fn inode(&mut self, ino: Ino) -> Result<Inode> {
        if ino == 0 || ino > MAX_INO {
            return Err(Error::NotFound);
        }
        match self.tree_with(&k_inode(ino), Inode::decode)? {
            Some(r) => r,
            None => Err(Error::NotFound),
        }
    }

    pub(crate) fn put_inode(&mut self, ino: Ino, i: &Inode) -> Result<()> {
        let v = i.encode();
        if !self.tree_update(&k_inode(ino), |b| b.copy_from_slice(&v))? {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Attributes of `ino`.
    pub fn stat(&mut self, ino: Ino) -> Result<Stat> {
        let i = self.inode(ino)?;
        Ok(Stat {
            ino,
            kind: i.public_kind(),
            size: i.size,
            blocks: i.blocks,
            mode: i.mode,
            crtime: i.crtime,
            mtime: i.mtime,
            entries: i.nentries,
            parent: i.parent,
            nlink: i.nlink,
        })
    }

    /// Sets the creation and/or modification time.
    pub fn set_times(&mut self, ino: Ino, crtime: Option<u64>, mtime: Option<u64>) -> Result<()> {
        self.writable()?;
        let mut i = self.inode(ino)?;
        self.ensure_space(self.meta_bound(1, 0), Class::Normal)?;
        self.op(|fs| {
            if let Some(t) = crtime {
                i.crtime = t;
            }
            if let Some(t) = mtime {
                i.mtime = t;
            }
            fs.put_inode(ino, &i)
        })
    }

    /// Sets the free-form mode word.
    pub fn set_mode(&mut self, ino: Ino, mode: u16) -> Result<()> {
        self.writable()?;
        let mut i = self.inode(ino)?;
        self.ensure_space(self.meta_bound(1, 0), Class::Normal)?;
        self.op(|fs| {
            i.mode = mode;
            fs.put_inode(ino, &i)
        })
    }

    // ---- open files ------------------------------------------------------------------------

    /// Registers an open handle on `ino`: an open file that gets unlinked keeps its data
    /// (readable and writable by inode number) until the last [`Fs::close`].
    pub fn open(&mut self, ino: Ino) -> Result<()> {
        self.inode(ino)?;
        *self.open.entry(ino).or_insert(0) += 1;
        Ok(())
    }

    /// Drops a handle taken with [`Fs::open`]; the last close of an unlinked file frees it.
    pub fn close(&mut self, ino: Ino) -> Result<()> {
        let Some(c) = self.open.get_mut(&ino) else {
            return Err(Error::Invalid);
        };
        *c -= 1;
        if *c > 0 {
            return Ok(());
        }
        self.open.remove(&ino);
        if self.ro || self.poisoned.is_some() {
            return Ok(());
        }
        match self.inode(ino) {
            Ok(i) if i.nlink == 0 => self.op(|fs| fs.reclaim(ino, true)),
            _ => Ok(()),
        }
    }

    pub(crate) fn is_open(&self, ino: Ino) -> bool {
        self.open.contains_key(&ino)
    }

    // ---- orphans ---------------------------------------------------------------------------

    /// Frees every orphan that is not open.
    pub(crate) fn reclaim_orphans(&mut self) -> Result<()> {
        let mut list = Vec::new();
        let mut cur = self.seek(&k_orphan(0))?;
        while let Some(p) = cur {
            let k = self.path_key(&p)?;
            if k.a != obj(0, T_ORPHAN) {
                break;
            }
            list.push(k.b);
            cur = self.path_next(p)?;
        }
        for ino in list {
            if !self.is_open(ino) {
                self.reclaim(ino, true)?;
            }
        }
        Ok(())
    }

    /// Deletes inode `ino` and its data. With `orphan` (an orphan item exists), commits may
    /// happen between steps when space is short: every intermediate state is consistent
    /// because the orphan item keeps the inode accounted for. Without it the caller
    /// guaranteed enough space for the whole removal.
    pub(crate) fn reclaim(&mut self, ino: Ino, orphan: bool) -> Result<()> {
        while let Some(e) = self.first_extent(ino)? {
            if orphan && self.space.free() < self.meta_bound(2, 0) {
                if self.space.pending_n == 0 {
                    self.stalled = true;
                    return Ok(());
                }
                self.commit()?;
            }
            if !self.tree_del(&k_ext(ino, e.fb))? {
                return Err(Error::Corrupt);
            }
            self.free_blocks(e.disk, e.len, e.txn)?;
        }
        if orphan && self.space.free() < self.meta_bound(3, 0) {
            if self.space.pending_n == 0 {
                self.stalled = true;
                return Ok(());
            }
            self.commit()?;
        }
        self.tree_del(&k_inline(ino))?;
        self.tree_del(&k_inode(ino))?;
        if orphan {
            self.tree_del(&k_orphan(ino))?;
        }
        Ok(())
    }

    // ---- misc ------------------------------------------------------------------------------

    pub(crate) fn check_ptr(&self, blk: u64) -> Result<()> {
        if blk < self.data_start || blk >= self.total { Err(Error::Corrupt) } else { Ok(()) }
    }

    /// Number of dirty blocks in the cache (diagnostics).
    pub fn dirty_blocks(&self) -> usize {
        self.cache.ndirty()
    }
}
