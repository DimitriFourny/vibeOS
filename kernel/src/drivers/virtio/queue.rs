//! Split virtqueues (virtio 1.x, section 2.7).
//!
//! One `Virtqueue` = descriptor table + available ring + used ring in one zeroed DMA allocation,
//! plus driver-side shadow state under an IRQ-safe spinlock (so any CPU and IRQ handlers may use
//! it). Two completion styles share the same queue code:
//!
//! * **Request/response** (blk, gpu control): `add` a chain, `kick`, then `wait(head)` sleeps
//!   until the device used it. The driver's IRQ handler calls [`Virtqueue::complete_irq`], which
//!   records completions per head and wakes the waiters; the waiter frees its own chain (so a
//!   head is never reused before its owner saw the result). [`Virtqueue::request`] does all
//!   three.
//! * **Stream** (input events, rng, cursor commands): the driver pops completions itself with
//!   [`Virtqueue::pop_used`] (which frees the chain and returns the caller's token), re-adds
//!   buffers, and re-arms with [`Virtqueue::enable_irq`] (which reports a race with the device so
//!   the caller drains again instead of sleeping on a lost interrupt).
//!
//! Notification suppression: with `VIRTIO_F_EVENT_IDX` the driver notifies only when the
//! device asked (`avail_event`), and the device interrupts only when it crosses `used_event`.
//! [`Virtqueue::defer_irq_to_last`] moves `used_event` to the last submitted chain so a batch of
//! N commands costs one interrupt.

use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

use crate::mm::PhysAddr;
use crate::mm::mmio::MmioRegion;
use crate::sync::{SpinLock, WaitQueue};

use super::dma::DmaBuf;

const DESC_F_NEXT: u16 = 1;
const DESC_F_WRITE: u16 = 2;
const DESC_F_INDIRECT: u16 = 4;
const AVAIL_F_NO_INTERRUPT: u16 = 1;
const USED_F_NO_NOTIFY: u16 = 1;

const DESC_SIZE: usize = 16;
/// `done[]` value of a head whose chain is not (yet) used.
const NOT_DONE: u32 = u32::MAX;

/// One buffer of a descriptor chain.
#[derive(Clone, Copy, Debug)]
pub struct Buf {
    pub pa: PhysAddr,
    pub len: u32,
    /// Device-writable (response/data-in) rather than device-readable.
    pub writable: bool,
}

impl Buf {
    /// Device-readable buffer (driver -> device).
    pub const fn out(pa: PhysAddr, len: u32) -> Self {
        Self {
            pa,
            len,
            writable: false,
        }
    }

    /// Device-writable buffer (device -> driver).
    pub const fn inp(pa: PhysAddr, len: u32) -> Self {
        Self {
            pa,
            len,
            writable: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VqError {
    /// Not enough free descriptors right now.
    Full,
    /// Chain empty or longer than the queue.
    BadChain,
}

/// Wrapping "should the other side be told" test from the virtio spec (`vring_need_event`):
/// true if `event` lies in `[old, new)`.
#[inline]
pub fn need_event(event: u16, new: u16, old: u16) -> bool {
    new.wrapping_sub(event).wrapping_sub(1) < new.wrapping_sub(old)
}

struct State {
    free_head: u16,
    num_free: u16,
    /// Free-list / chain links (shadow of `desc.next`, never read back from device memory).
    next: Vec<u16>,
    /// Chain length per head.
    chain: Vec<u16>,
    /// Caller token per head (returned by `pop_used`).
    token: Vec<usize>,
    /// Used length per head once the device returned it (request/response style).
    done: Vec<u32>,
    /// Next free slot in the available ring (free-running).
    avail_idx: u16,
    /// Next used-ring entry to consume (free-running).
    last_used: u16,
    /// `avail_idx` at the last notification decision.
    kicked: u16,
    /// Requested interrupt point (a used-ring position), see `defer_irq_to_last`.
    irq_at: Option<u16>,
    irq_off: bool,
}

/// Where a queue's available-buffer notification goes: the one register the transport gave
/// it (virtio-mmio: `QueueNotify`, 32-bit; virtio-pci: the queue's slot in the notify
/// structure, 16-bit). The hot path is one store, whatever the transport.
#[derive(Clone, Copy, Debug)]
pub struct Notify {
    reg: MmioRegion,
    wide: bool,
}

impl Notify {
    /// `reg` holds the register at offset 0; `wide`: 32-bit store, else 16-bit.
    pub(crate) fn new(reg: MmioRegion, wide: bool) -> Notify {
        Notify { reg, wide }
    }

    #[inline]
    fn send(&self, queue: u16) {
        if self.wide {
            self.reg.write32(0, queue as u32);
        } else {
            self.reg.write16(0, queue);
        }
    }
}

pub struct Virtqueue {
    index: u16,
    size: u16,
    event_idx: bool,
    notify: Option<Notify>,
    mem: DmaBuf,
    avail_off: usize,
    used_off: usize,
    st: SpinLock<State>,
    done_wq: WaitQueue,
    space_wq: WaitQueue,
}

impl Virtqueue {
    /// Allocates a queue of `size` (power of two) entries. `notify` is the transport's
    /// notification register (`None` only for loopback self-tests where the test plays the
    /// device).
    pub(crate) fn new(
        index: u16,
        size: u16,
        event_idx: bool,
        notify: Option<Notify>,
    ) -> Option<Self> {
        assert!(
            size.is_power_of_two(),
            "virtqueue size must be a power of two"
        );
        let n = size as usize;
        let avail_off = DESC_SIZE * n;
        let used_off = (avail_off + 6 + 2 * n).next_multiple_of(4);
        let total = used_off + 6 + 8 * n;
        let mem = DmaBuf::new(total)?;
        let next = (0..size).map(|i| i.wrapping_add(1)).collect();
        Some(Self {
            index,
            size,
            event_idx,
            notify,
            mem,
            avail_off,
            used_off,
            st: SpinLock::new(State {
                free_head: 0,
                num_free: size,
                next,
                chain: vec![0; n],
                token: vec![0; n],
                done: vec![NOT_DONE; n],
                avail_idx: 0,
                last_used: 0,
                kicked: 0,
                irq_at: None,
                irq_off: false,
            }),
            done_wq: WaitQueue::new(),
            space_wq: WaitQueue::new(),
        })
    }

    pub fn index(&self) -> u16 {
        self.index
    }

    pub fn size(&self) -> u16 {
        self.size
    }

    pub fn num_free(&self) -> u16 {
        self.st.lock().num_free
    }

    pub(crate) fn desc_pa(&self) -> u64 {
        self.mem.pa(0).as_u64()
    }

    pub(crate) fn avail_pa(&self) -> u64 {
        self.mem.pa(self.avail_off).as_u64()
    }

    pub(crate) fn used_pa(&self) -> u64 {
        self.mem.pa(self.used_off).as_u64()
    }

    /// Ring memory, for loopback self-tests that play the device side.
    pub(crate) fn ring_mem(&self) -> (&DmaBuf, usize, usize) {
        (&self.mem, self.avail_off, self.used_off)
    }

    // --- ring field accessors -------------------------------------------------------------

    fn avail_ring_off(&self, slot: u16) -> usize {
        self.avail_off + 4 + 2 * (slot & (self.size - 1)) as usize
    }

    fn used_event_off(&self) -> usize {
        self.avail_off + 4 + 2 * self.size as usize
    }

    fn used_idx(&self) -> u16 {
        self.mem.read::<u16>(self.used_off + 2)
    }

    fn avail_event(&self) -> u16 {
        self.mem
            .read::<u16>(self.used_off + 4 + 8 * self.size as usize)
    }

    fn used_elem(&self, pos: u16) -> (u32, u32) {
        let off = self.used_off + 4 + 8 * (pos & (self.size - 1)) as usize;
        (self.mem.read::<u32>(off), self.mem.read::<u32>(off + 4))
    }

    // --- submission ------------------------------------------------------------------------

    /// Publishes a chain (device-readable buffers first, then device-writable ones, as the
    /// spec requires) without notifying. Returns the head descriptor index, which identifies
    /// the request in [`wait`](Self::wait)/[`try_take`](Self::try_take).
    pub fn add(&self, bufs: &[Buf], token: usize) -> Result<u16, VqError> {
        self.add_inner(bufs, token, 0)
    }

    /// Publishes `bufs` as an indirect chain (`VIRTIO_F_RING_INDIRECT_DESC`): the descriptor
    /// table is written to `table[off..off + 16 * bufs.len()]`, which must stay untouched until
    /// the chain is used; the ring itself spends a single descriptor.
    pub fn add_indirect(
        &self,
        table: &DmaBuf,
        off: usize,
        bufs: &[Buf],
        token: usize,
    ) -> Result<u16, VqError> {
        let n = bufs.len();
        if n == 0 {
            return Err(VqError::BadChain);
        }
        for (i, b) in bufs.iter().enumerate() {
            let d = off + DESC_SIZE * i;
            let mut flags = if b.writable { DESC_F_WRITE } else { 0 };
            if i + 1 < n {
                flags |= DESC_F_NEXT;
            }
            table.write::<u64>(d, b.pa.as_u64());
            table.write::<u32>(d + 8, b.len);
            table.write::<u16>(d + 12, flags);
            table.write::<u16>(d + 14, if i + 1 < n { i as u16 + 1 } else { 0 });
        }
        let ind = [Buf::out(table.pa(off), (DESC_SIZE * n) as u32)];
        self.add_inner(&ind, token, DESC_F_INDIRECT)
    }

    fn add_inner(&self, bufs: &[Buf], token: usize, extra_flags: u16) -> Result<u16, VqError> {
        let n = bufs.len();
        if n == 0 || n > self.size as usize {
            return Err(VqError::BadChain);
        }
        let mut st = self.st.lock();
        if (st.num_free as usize) < n {
            return Err(VqError::Full);
        }
        let head = st.free_head;
        let mut idx = head;
        for (i, b) in bufs.iter().enumerate() {
            let last = i + 1 == n;
            let mut flags = extra_flags;
            if b.writable {
                flags |= DESC_F_WRITE;
            }
            if !last {
                flags |= DESC_F_NEXT;
            }
            let nxt = st.next[idx as usize];
            let d = DESC_SIZE * idx as usize;
            self.mem.write::<u64>(d, b.pa.as_u64());
            self.mem.write::<u32>(d + 8, b.len);
            self.mem.write::<u16>(d + 12, flags);
            self.mem.write::<u16>(d + 14, if last { 0 } else { nxt });
            idx = nxt;
        }
        st.free_head = idx;
        st.num_free -= n as u16;
        let h = head as usize;
        st.chain[h] = n as u16;
        st.token[h] = token;
        st.done[h] = NOT_DONE;
        let slot = st.avail_idx;
        self.mem.write::<u16>(self.avail_ring_off(slot), head);
        // Descriptors and ring entry before the index that publishes them.
        fence(Ordering::Release);
        st.avail_idx = slot.wrapping_add(1);
        self.mem.write::<u16>(self.avail_off + 2, st.avail_idx);
        Ok(head)
    }

    /// Like [`add`](Self::add), but sleeps while the queue is full (thread context only).
    pub fn add_blocking(&self, bufs: &[Buf], token: usize) -> Result<u16, VqError> {
        loop {
            match self.add(bufs, token) {
                Err(VqError::Full) => {
                    let n = bufs.len() as u16;
                    self.space_wq.wait_until(|| self.st.lock().num_free >= n);
                }
                r => return r,
            }
        }
    }

    /// Notifies the device about newly added chains, unless it said it does not need it.
    /// Returns whether a notification (one register write) was sent.
    pub fn kick(&self) -> bool {
        let need = {
            let mut st = self.st.lock();
            let (new, old) = (st.avail_idx, st.kicked);
            st.kicked = new;
            // The avail index store must be visible before we read the device's suppression
            // state, or both sides could decide not to act.
            fence(Ordering::SeqCst);
            if new == old {
                false
            } else if self.event_idx {
                need_event(self.avail_event(), new, old)
            } else {
                self.mem.read::<u16>(self.used_off) & USED_F_NO_NOTIFY == 0
            }
        };
        if need && let Some(n) = &self.notify {
            n.send(self.index);
        }
        need
    }

    /// Asks for the next interrupt only once the last chain added so far is used (one
    /// interrupt per batch). Earlier chains of the batch complete silently and are picked up by
    /// that interrupt. Only meaningful with `EVENT_IDX`; harmless otherwise.
    pub fn defer_irq_to_last(&self) {
        if !self.event_idx {
            return;
        }
        let mut st = self.st.lock();
        let last = st.avail_idx.wrapping_sub(1);
        // The device may process chains as soon as they are published, and `complete_irq` on
        // another CPU may already have consumed the whole batch (and re-armed for the next
        // entry). Moving `used_event` back to an index the device has passed would suppress
        // every later interrupt: the next request would never be seen to complete.
        if (last.wrapping_sub(st.last_used) as i16) < 0 {
            return;
        }
        st.irq_at = Some(last);
        if !st.irq_off {
            self.mem.write::<u16>(self.used_event_off(), last);
        }
    }

    // --- request/response completion -------------------------------------------------------

    /// IRQ-side completion for request/response queues: records every used chain and wakes
    /// the waiters. Returns the number of completions.
    pub fn complete_irq(&self) -> usize {
        let mut n = 0;
        {
            let mut st = self.st.lock();
            loop {
                let used = self.used_idx();
                fence(Ordering::Acquire);
                while st.last_used != used {
                    let (id, len) = self.used_elem(st.last_used);
                    st.last_used = st.last_used.wrapping_add(1);
                    match st.done.get_mut(id as usize) {
                        Some(d) => *d = len.min(NOT_DONE - 1),
                        None => crate::warn!("virtio: q{} bogus used id {}", self.index, id),
                    }
                    n += 1;
                }
                if self.rearm(&mut st) {
                    break;
                }
            }
        }
        if n > 0 {
            self.done_wq.wake_all();
        }
        n
    }

    /// Collects the result of chain `head` if the device is done with it, freeing the chain.
    pub fn try_take(&self, head: u16) -> Option<u32> {
        let r = {
            let mut st = self.st.lock();
            let d = st.done[head as usize];
            if d == NOT_DONE {
                return None;
            }
            st.done[head as usize] = NOT_DONE;
            Self::free_chain(&mut st, head);
            d
        };
        self.wake_space();
        Some(r)
    }

    /// Whether chain `head` has been used (its result is ready for `try_take`). IRQ-safe.
    pub fn is_done(&self, head: u16) -> bool {
        self.st.lock().done[head as usize] != NOT_DONE
    }

    /// Sleeps until chain `head` is used, without collecting it.
    pub fn wait_done(&self, head: u16) {
        self.done_wq.wait_until(|| self.is_done(head));
    }

    /// Sleeps until chain `head` is used; returns the used length. The buffers of the chain
    /// must stay alive until this returns (the device may write them until then).
    pub fn wait(&self, head: u16) -> u32 {
        let mut r = None;
        self.done_wq.wait_until(|| {
            r = self.try_take(head);
            r.is_some()
        });
        r.unwrap_or(0)
    }

    /// `add_blocking` + `kick` + `wait`: one synchronous request.
    pub fn request(&self, bufs: &[Buf]) -> Result<u32, VqError> {
        let head = self.add_blocking(bufs, 0)?;
        self.kick();
        Ok(self.wait(head))
    }

    // --- stream completion -----------------------------------------------------------------

    /// Pops one used chain, frees its descriptors and returns `(token, used length)`.
    pub fn pop_used(&self) -> Option<(usize, u32)> {
        let r = {
            let mut st = self.st.lock();
            let mut r = None;
            while r.is_none() {
                if self.used_idx() == st.last_used {
                    break;
                }
                fence(Ordering::Acquire);
                let (id, len) = self.used_elem(st.last_used);
                st.last_used = st.last_used.wrapping_add(1);
                if id >= self.size as u32 {
                    crate::warn!("virtio: q{} bogus used id {}", self.index, id);
                    continue;
                }
                let token = st.token[id as usize];
                Self::free_chain(&mut st, id as u16);
                r = Some((token, len));
            }
            if st.irq_off && self.event_idx {
                // Keep `used_event` just behind us so the device never crosses it.
                let v = st.last_used.wrapping_sub(1);
                self.mem.write::<u16>(self.used_event_off(), v);
            }
            r
        };
        if r.is_some() {
            self.wake_space();
        }
        r
    }

    /// Whether used chains are waiting to be popped.
    pub fn has_used(&self) -> bool {
        let st = self.st.lock();
        self.used_idx() != st.last_used
    }

    /// Suppresses used-buffer interrupts for this queue (best effort: the device may still
    /// raise one that was already in flight).
    pub fn disable_irq(&self) {
        let mut st = self.st.lock();
        st.irq_off = true;
        if self.event_idx {
            let v = st.last_used.wrapping_sub(1);
            self.mem.write::<u16>(self.used_event_off(), v);
        } else {
            self.mem.write::<u16>(self.avail_off, AVAIL_F_NO_INTERRUPT);
        }
    }

    /// Re-enables interrupts on the next used chain. Returns `false` if chains were used in the
    /// meantime: the caller must drain again (no interrupt is guaranteed for those).
    pub fn enable_irq(&self) -> bool {
        let mut st = self.st.lock();
        st.irq_off = false;
        self.rearm(&mut st)
    }

    // --- internals -------------------------------------------------------------------------

    /// Publishes where we want the next interrupt and checks for a race with the device.
    /// Returns true when nothing new was used (safe to wait for the interrupt).
    fn rearm(&self, st: &mut State) -> bool {
        if self.event_idx {
            let target = match st.irq_at {
                // Still ahead of us: keep batching.
                Some(t) if (t.wrapping_sub(st.last_used) as i16) >= 0 => t,
                _ => {
                    st.irq_at = None;
                    st.last_used
                }
            };
            let v = if st.irq_off {
                st.last_used.wrapping_sub(1)
            } else {
                target
            };
            self.mem.write::<u16>(self.used_event_off(), v);
        } else {
            self.mem.write::<u16>(
                self.avail_off,
                if st.irq_off { AVAIL_F_NO_INTERRUPT } else { 0 },
            );
        }
        // The `used_event` store must be visible before we re-read the used index.
        fence(Ordering::SeqCst);
        self.used_idx() == st.last_used
    }

    fn free_chain(st: &mut State, head: u16) {
        let n = st.chain[head as usize];
        if n == 0 {
            crate::warn!("virtio: freeing a chain that is not in flight ({})", head);
            return;
        }
        let mut tail = head;
        for _ in 1..n {
            tail = st.next[tail as usize];
        }
        st.next[tail as usize] = st.free_head;
        st.free_head = head;
        st.num_free += n;
        st.chain[head as usize] = 0;
    }

    fn wake_space(&self) {
        if self.space_wq.has_waiters() {
            self.space_wq.wake_all();
        }
    }
}
