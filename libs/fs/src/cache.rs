//! Device access in filesystem blocks and the bounded write-back block cache.
//!
//! The cache is a fixed-capacity array of 4 KiB buffers with an intrusive hash index and an
//! intrusive LRU list, so lookups, hits and recycling never allocate. Dirty blocks are always
//! blocks of the open transaction (copy-on-write never dirties committed blocks), so they can
//! be written back at any time: when an eviction needs a clean slot, *all* dirty blocks are
//! written in block order, adjacent ones coalesced into multi-block requests.

use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;

use crate::{BS, BlockDevice, Result, node};

/// Blocks per coalesced device request (256 KiB).
pub(crate) const IO_MAX: usize = 64;

/// The device addressed in filesystem blocks.
pub(crate) struct Disk<D> {
    pub dev: D,
    /// Device sectors per filesystem block.
    pub spb: u64,
}

impl<D: BlockDevice> Disk<D> {
    pub fn read(&self, blk: u64, buf: &mut [u8]) -> Result<()> {
        debug_assert!(buf.len().is_multiple_of(BS));
        self.dev.read_blocks(blk * self.spb, buf)
    }
    pub fn write(&self, blk: u64, buf: &[u8]) -> Result<()> {
        debug_assert!(buf.len().is_multiple_of(BS));
        self.dev.write_blocks(blk * self.spb, buf)
    }
    pub fn flush(&self) -> Result<()> {
        self.dev.flush()
    }
}

const NIL: u32 = u32::MAX;

struct Ent {
    blk: u64,
    buf: Box<[u8; BS]>,
    dirty: bool,
    /// A tree node: sealed (CRC) before it is written.
    node: bool,
    /// Validated as a node since it was loaded.
    checked: bool,
    hnext: u32,
    prev: u32,
    next: u32,
}

pub(crate) struct Cache {
    ents: Vec<Ent>,
    table: Vec<u32>,
    shift: u32,
    /// LRU list: head = most recently used.
    head: u32,
    tail: u32,
    /// Unlinked entries whose buffers can be reused.
    spare: Vec<u32>,
    cap: usize,
    ndirty: usize,
    stage: Vec<u8>,
}

fn new_buf() -> Box<[u8; BS]> {
    let v: Box<[u8]> = vec![0u8; BS].into_boxed_slice();
    match v.try_into() {
        Ok(b) => b,
        Err(_) => unreachable!(),
    }
}

impl Cache {
    pub fn new(bytes: usize) -> Cache {
        let cap = (bytes / BS).max(32);
        let tsize = (cap * 2).next_power_of_two();
        Cache {
            ents: Vec::with_capacity(cap),
            table: vec![NIL; tsize],
            shift: 64 - tsize.trailing_zeros(),
            head: NIL,
            tail: NIL,
            spare: Vec::new(),
            cap,
            ndirty: 0,
            stage: Vec::new(),
        }
    }

    pub fn ndirty(&self) -> usize {
        self.ndirty
    }

    fn bucket(&self, blk: u64) -> usize {
        (blk.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> self.shift) as usize
    }

    pub fn find(&self, blk: u64) -> Option<u32> {
        let mut i = self.table[self.bucket(blk)];
        while i != NIL {
            let e = &self.ents[i as usize];
            if e.blk == blk {
                return Some(i);
            }
            i = e.hnext;
        }
        None
    }

    fn hash_insert(&mut self, i: u32) {
        let b = self.bucket(self.ents[i as usize].blk);
        self.ents[i as usize].hnext = self.table[b];
        self.table[b] = i;
    }

    fn hash_remove(&mut self, i: u32) {
        let b = self.bucket(self.ents[i as usize].blk);
        let next = self.ents[i as usize].hnext;
        if self.table[b] == i {
            self.table[b] = next;
            return;
        }
        let mut j = self.table[b];
        while j != NIL {
            if self.ents[j as usize].hnext == i {
                self.ents[j as usize].hnext = next;
                return;
            }
            j = self.ents[j as usize].hnext;
        }
    }

    fn lru_unlink(&mut self, i: u32) {
        let (p, n) = (self.ents[i as usize].prev, self.ents[i as usize].next);
        if p == NIL { self.head = n } else { self.ents[p as usize].next = n }
        if n == NIL { self.tail = p } else { self.ents[n as usize].prev = p }
    }

    fn lru_push_front(&mut self, i: u32) {
        self.ents[i as usize].prev = NIL;
        self.ents[i as usize].next = self.head;
        if self.head != NIL {
            self.ents[self.head as usize].prev = i;
        } else {
            self.tail = i;
        }
        self.head = i;
    }

    fn touch(&mut self, i: u32) {
        if self.head != i {
            self.lru_unlink(i);
            self.lru_push_front(i);
        }
    }

    /// A free, unlinked entry, evicting the LRU block if the cache is full.
    fn slot<D: BlockDevice>(&mut self, disk: &Disk<D>) -> Result<u32> {
        if let Some(i) = self.spare.pop() {
            return Ok(i);
        }
        if self.ents.len() < self.cap {
            self.ents.push(Ent {
                blk: u64::MAX,
                buf: new_buf(),
                dirty: false,
                node: false,
                checked: false,
                hnext: NIL,
                prev: NIL,
                next: NIL,
            });
            return Ok((self.ents.len() - 1) as u32);
        }
        let v = self.tail;
        if self.ents[v as usize].dirty {
            self.writeback(disk)?;
        }
        self.hash_remove(v);
        self.lru_unlink(v);
        Ok(v)
    }

    fn link(&mut self, i: u32, blk: u64, dirty: bool) {
        let e = &mut self.ents[i as usize];
        e.blk = blk;
        e.dirty = dirty;
        e.node = false;
        e.checked = false;
        if dirty {
            self.ndirty += 1;
        }
        self.hash_insert(i);
        self.lru_push_front(i);
    }

    /// The cached block, read from the device on a miss.
    pub fn get<D: BlockDevice>(&mut self, disk: &Disk<D>, blk: u64) -> Result<u32> {
        if let Some(i) = self.find(blk) {
            self.touch(i);
            return Ok(i);
        }
        let i = self.slot(disk)?;
        if let Err(e) = disk.read(blk, &mut self.ents[i as usize].buf[..]) {
            self.spare.push(i);
            return Err(e);
        }
        self.link(i, blk, false);
        Ok(i)
    }

    /// An entry for `blk` whose contents the caller will overwrite entirely (no read). Dirty,
    /// and not (yet) a node: a reused block may still be cached under its previous role, and
    /// sealing user data as a node would stamp a CRC into it.
    pub fn put_new<D: BlockDevice>(&mut self, disk: &Disk<D>, blk: u64) -> Result<u32> {
        if let Some(i) = self.find(blk) {
            self.touch(i);
            self.mark_dirty(i);
            self.ents[i as usize].node = false;
            self.ents[i as usize].checked = false;
            return Ok(i);
        }
        let i = self.slot(disk)?;
        self.link(i, blk, true);
        Ok(i)
    }

    /// Inserts a clean copy read by the caller (read-ahead); keeps an existing entry.
    pub fn insert_clean<D: BlockDevice>(&mut self, disk: &Disk<D>, blk: u64, data: &[u8]) -> Result<()> {
        if self.find(blk).is_some() {
            return Ok(());
        }
        let i = self.slot(disk)?;
        self.ents[i as usize].buf.copy_from_slice(data);
        self.link(i, blk, false);
        Ok(())
    }

    /// Forgets `blk` (freed, or overwritten directly on the device).
    pub fn discard(&mut self, blk: u64) {
        if let Some(i) = self.find(blk) {
            self.hash_remove(i);
            self.lru_unlink(i);
            if self.ents[i as usize].dirty {
                self.ndirty -= 1;
            }
            self.ents[i as usize].dirty = false;
            self.ents[i as usize].blk = u64::MAX;
            self.spare.push(i);
        }
    }

    /// Discards every cached block in `start..start + len`.
    pub fn discard_range(&mut self, start: u64, len: u64) {
        if len as usize > self.ents.len() {
            let mut v = Vec::new();
            for e in &self.ents {
                if e.blk >= start && e.blk - start < len {
                    v.push(e.blk);
                }
            }
            for b in v {
                self.discard(b);
            }
        } else {
            for b in start..start + len {
                self.discard(b);
            }
        }
    }

    pub fn buf(&self, i: u32) -> &[u8; BS] {
        &self.ents[i as usize].buf
    }

    /// Mutable access; marks the block dirty.
    pub fn buf_mut(&mut self, i: u32) -> &mut [u8; BS] {
        self.mark_dirty(i);
        &mut self.ents[i as usize].buf
    }

    fn mark_dirty(&mut self, i: u32) {
        let e = &mut self.ents[i as usize];
        if !e.dirty {
            e.dirty = true;
            self.ndirty += 1;
        }
    }

    pub fn is_checked(&self, i: u32) -> bool {
        self.ents[i as usize].checked
    }

    pub fn set_node(&mut self, i: u32) {
        self.ents[i as usize].node = true;
        self.ents[i as usize].checked = true;
    }

    /// Writes every dirty block, in block order, coalescing runs of adjacent blocks.
    pub fn writeback<D: BlockDevice>(&mut self, disk: &Disk<D>) -> Result<()> {
        if self.ndirty == 0 {
            return Ok(());
        }
        let mut list: Vec<(u64, u32)> = Vec::with_capacity(self.ndirty);
        for (i, e) in self.ents.iter_mut().enumerate() {
            if e.dirty && e.blk != u64::MAX {
                if e.node {
                    node::seal(&mut e.buf[..]);
                }
                list.push((e.blk, i as u32));
            }
        }
        list.sort_unstable();
        if self.stage.is_empty() {
            self.stage = vec![0u8; IO_MAX * BS];
        }
        let mut s = 0;
        while s < list.len() {
            let mut t = s + 1;
            while t < list.len() && t - s < IO_MAX && list[t].0 == list[t - 1].0 + 1 {
                t += 1;
            }
            if t - s == 1 {
                disk.write(list[s].0, &self.ents[list[s].1 as usize].buf[..])?;
            } else {
                for (k, &(_, i)) in list[s..t].iter().enumerate() {
                    self.stage[k * BS..(k + 1) * BS].copy_from_slice(&self.ents[i as usize].buf[..]);
                }
                disk.write(list[s].0, &self.stage[..(t - s) * BS])?;
            }
            for &(_, i) in &list[s..t] {
                self.ents[i as usize].dirty = false;
                self.ndirty -= 1;
            }
            s = t;
        }
        Ok(())
    }

    /// Drops everything (after a failed transaction the cached state is not trusted).
    pub fn clear(&mut self) {
        for i in 0..self.ents.len() as u32 {
            if self.ents[i as usize].blk != u64::MAX {
                self.discard(self.ents[i as usize].blk);
            }
        }
    }
}
