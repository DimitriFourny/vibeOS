//! Self-tests for the channel cycle collector.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use vibe_abi::rights;

use super::{Channel, Charge, Message, collect_pending, global_bytes, live_endpoints};
use crate::ktest;
use crate::object::HandleEntry;

fn entry(c: &Arc<Channel>) -> HandleEntry {
    HandleEntry::new(c.clone(), rights::BASIC)
}

/// Sends a copy of `h` through `via` (into its peer's queue) and drops `h`, like
/// `CHANNEL_WRITE` moving a handle out of a table.
fn send(via: &Channel, h: HandleEntry, charge: &Arc<Charge>) {
    let mut m = Message::new(vec![1, 2, 3], vec![h.clone()], Some(charge.clone())).unwrap();
    m.charge_handles(1).unwrap();
    via.write(m).map_err(|e| e.0).unwrap();
    drop(h);
}

/// `n` channels in a ring: endpoint `1` of channel `i` is queued towards endpoint `1` of
/// channel `i + 1` (through its endpoint `0`), then every handle is dropped.
fn ring(n: usize, charge: &Arc<Charge>) {
    let pairs: Vec<(Arc<Channel>, Arc<Channel>)> = (0..n).map(|_| Channel::create()).collect();
    let ends: Vec<HandleEntry> = pairs.iter().map(|(_, b)| entry(b)).collect();
    let writers: Vec<Arc<Channel>> = pairs.into_iter().map(|(a, _)| a).collect();
    for (i, h) in ends.into_iter().enumerate() {
        send(&writers[(i + 1) % n], h, charge);
    }
}

ktest!(
    fn channel_cycles_are_collected() {
        collect_pending();
        let live0 = live_endpoints();
        let bytes0 = global_bytes();
        let charge = Arc::new(Charge::new());
        for n in [1, 2, 3, 7] {
            ring(n, &charge);
            collect_pending();
            assert_eq!(live_endpoints(), live0, "ring of {}", n);
            assert_eq!(global_bytes(), bytes0, "ring of {}", n);
        }
        assert_eq!(charge.bytes(), 0);
    }
);

ktest!(
    fn channel_reachable_endpoints_survive_collection() {
        collect_pending();
        let live0 = live_endpoints();
        let charge = Arc::new(Charge::new());
        // a1 <-> b1 queued in each other, but a handle to b1 remains.
        let (a0, a1) = Channel::create();
        let (b0, b1) = Channel::create();
        let hb1 = entry(&b1);
        drop(b1);
        send(&a0, hb1.clone(), &charge);
        send(&b0, entry(&a1), &charge);
        drop(a1);
        drop((a0, b0));
        collect_pending();
        // b1 still has a handle: it and a1 (in its queue) must stay, with their messages.
        assert_eq!(live_endpoints(), live0 + 2);
        let b1 = hb1_chan(&hb1);
        let m = b1.read_if(|_, _| Ok(())).unwrap();
        assert_eq!(m.handles.len(), 1);
        drop(m);
        drop(b1);
        drop(hb1);
        collect_pending();
        assert_eq!(live_endpoints(), live0);
        assert_eq!(charge.bytes(), 0);
    }
);

fn hb1_chan(h: &HandleEntry) -> Arc<Channel> {
    crate::object::downcast::<Channel>(h.obj.clone()).unwrap()
}

ktest!(
    fn channel_cycle_hanging_off_a_live_queue_survives() {
        collect_pending();
        let live0 = live_endpoints();
        let charge = Arc::new(Charge::new());
        // A 2-cycle (x1 <-> y1) whose member x1 is also queued towards `keep` (held).
        let (k0, keep) = Channel::create();
        let hkeep = entry(&keep);
        drop(keep);
        let (x0, x1) = Channel::create();
        let (y0, y1) = Channel::create();
        let hx1 = entry(&x1);
        drop(x1);
        send(&k0, hx1.clone(), &charge);
        send(&y0, hx1, &charge);
        send(&x0, entry(&y1), &charge);
        drop(y1);
        drop((x0, y0));
        collect_pending();
        assert_eq!(live_endpoints(), live0 + 4, "k0, keep, x1, y1");
        // Reading x1 out of `keep` and closing it makes the cycle garbage.
        let keep = hb1_chan(&hkeep);
        let m = keep.read_if(|_, _| Ok(())).unwrap();
        drop(m);
        collect_pending();
        assert_eq!(live_endpoints(), live0 + 2, "k0, keep");
        drop((keep, hkeep, k0));
        assert_eq!(live_endpoints(), live0);
        assert_eq!(charge.bytes(), 0);
    }
);

ktest!(
    fn channel_budget_full_of_garbage_is_reclaimed_on_write() {
        // No syscall exits here, so nothing collects in the background: the budget fills
        // with garbage until a write needs it back.
        collect_pending();
        let live0 = live_endpoints();
        let charge = Arc::new(Charge::new());
        let per_ring = 2 * (super::HANDLE_CHARGE + super::MSG_MIN_CHARGE);
        let mut rings = 0;
        while charge.bytes() + per_ring <= vibe_abi::limits::CHANNEL_BYTES_PER_PROCESS {
            ring(2, &charge);
            rings += 1;
        }
        // Each ring leaves its two reading ends behind, queued in each other.
        assert!(
            live_endpoints() >= live0 + 2 * rings,
            "garbage was collected early"
        );
        // Over the budget unless the garbage is reclaimed (`send` unwraps).
        for _ in 0..8 {
            ring(2, &charge);
        }
        collect_pending();
        assert_eq!(live_endpoints(), live0);
        assert_eq!(charge.bytes(), 0);
    }
);
