//! Per-process handle table.
//!
//! A handle value is `(generation << 16) | (slot + 1)`: never 0, always positive as an `i32`,
//! and a closed-then-reused slot gets a new generation, so stale handles fail with
//! `BAD_HANDLE` instead of silently reaching another object.

use alloc::vec::Vec;

use super::{Error, KResult, ObjRef};

/// What a handle refers to: an object and the rights this handle grants.
///
/// Entries referring to channel endpoints are counted by the endpoint (creation, clone, drop)
/// for the channel cycle collector (`channel::gc`).
pub struct HandleEntry {
    pub obj: ObjRef,
    pub rights: u32,
}

impl Clone for HandleEntry {
    fn clone(&self) -> Self {
        super::channel::entry_created(&self.obj);
        Self {
            obj: self.obj.clone(),
            rights: self.rights,
        }
    }
}

impl Drop for HandleEntry {
    fn drop(&mut self) {
        super::channel::entry_dropped(&self.obj);
    }
}

impl HandleEntry {
    pub fn new(obj: ObjRef, rights: u32) -> Self {
        super::channel::entry_created(&obj);
        Self { obj, rights }
    }

    /// Fails with `ACCESS` unless all of `rights` are granted.
    pub fn require(&self, rights: u32) -> KResult<()> {
        if self.rights & rights == rights {
            Ok(())
        } else {
            Err(Error::ACCESS)
        }
    }
}

struct Slot {
    generation: u16,
    entry: Option<HandleEntry>,
}

pub struct HandleTable {
    slots: Vec<Slot>,
    free: Vec<u16>,
    count: usize,
    limit: usize,
}

const GEN_MASK: u32 = 0x7fff;

impl HandleTable {
    pub const fn new(limit: usize) -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            count: 0,
            limit,
        }
    }

    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Room for `n` more handles?
    pub fn has_room(&self, n: usize) -> bool {
        self.count + n <= self.limit
    }

    /// Checks the handle limit and reserves backing slot capacity for `n` more handles so
    /// subsequent `insert` calls cannot fail with `NO_MEMORY`.
    pub fn try_reserve(&mut self, n: usize) -> KResult<()> {
        if !self.has_room(n) {
            return Err(Error::LIMIT);
        }
        let need = n.saturating_sub(self.free.len());
        if need > 0 && self.slots.try_reserve(need).is_err() {
            return Err(Error::NO_MEMORY);
        }
        Ok(())
    }

    fn value(index: usize, generation: u16) -> u32 {
        ((generation as u32 & GEN_MASK) << 16) | (index as u32 + 1)
    }

    fn index(&self, h: u32) -> KResult<usize> {
        let idx = (h & 0xffff) as usize;
        if idx == 0 || idx > self.slots.len() || h >> 31 != 0 {
            return Err(Error::BAD_HANDLE);
        }
        let slot = &self.slots[idx - 1];
        if slot.entry.is_none() || slot.generation as u32 != (h >> 16) & GEN_MASK {
            return Err(Error::BAD_HANDLE);
        }
        Ok(idx - 1)
    }

    pub fn insert(&mut self, e: HandleEntry) -> KResult<u32> {
        if self.count >= self.limit {
            return Err(Error::LIMIT);
        }
        let idx = match self.free.pop() {
            Some(i) => i as usize,
            None => {
                if self.slots.try_reserve(1).is_err() {
                    return Err(Error::NO_MEMORY);
                }
                self.slots.push(Slot {
                    generation: 1,
                    entry: None,
                });
                self.slots.len() - 1
            }
        };
        let slot = &mut self.slots[idx];
        slot.entry = Some(e);
        self.count += 1;
        Ok(Self::value(idx, slot.generation))
    }

    pub fn get(&self, h: u32) -> KResult<&HandleEntry> {
        let i = self.index(h)?;
        Ok(self.slots[i].entry.as_ref().expect("validated slot"))
    }

    pub fn remove(&mut self, h: u32) -> KResult<HandleEntry> {
        let i = self.index(h)?;
        let slot = &mut self.slots[i];
        let e = slot.entry.take().expect("validated slot");
        slot.generation = match (slot.generation as u32 + 1) & GEN_MASK {
            0 => 1,
            g => g as u16,
        };
        self.count -= 1;
        // `free` can only need as many entries as there are slots; reserved on push below.
        if self.free.try_reserve(1).is_ok() {
            self.free.push(i as u16);
        }
        Ok(e)
    }

    /// Removes every handle and refuses new ones (process teardown). The caller drops the
    /// entries outside its lock: dropping objects can cascade (channel peers, processes...).
    pub fn take_all(&mut self) -> Vec<HandleEntry> {
        let out: Vec<HandleEntry> = self.slots.drain(..).filter_map(|s| s.entry).collect();
        self.free = Vec::new();
        self.count = 0;
        self.limit = 0;
        out
    }

    /// Iterates over live entries.
    pub fn iter(&self) -> impl Iterator<Item = &HandleEntry> {
        self.slots.iter().filter_map(|s| s.entry.as_ref())
    }
}
