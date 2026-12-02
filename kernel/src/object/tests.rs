//! Self-tests for handles, signals, channels, VMOs, timers and services.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use vibe_abi::{limits, rights, signals};

use super::channel::{Channel, Message};
use super::signal::{self, WaitOutcome};
use super::timer::Timer;
use super::vmo::{self, Vmo};
use super::{Error, HandleEntry, HandleTable, KernelObject, ObjRef, Resource, downcast, service};
use crate::ktest;
use crate::mm::frame;
use crate::sched;
use crate::time::Instant;

fn obj() -> ObjRef {
    Resource::new_root()
}

ktest!(
    fn handle_table_rights_generations() {
        let mut t = HandleTable::new(4);
        let o = obj();
        let h1 = t.insert(HandleEntry::new(o.clone(), rights::READ)).unwrap();
        assert!(h1 != 0 && h1 >> 31 == 0);
        assert_eq!(t.get(h1).unwrap().rights, rights::READ);
        assert_eq!(
            t.get(h1).unwrap().require(rights::WRITE),
            Err(Error::ACCESS)
        );
        // Stale after close, even when the slot is reused.
        t.remove(h1).unwrap();
        assert_eq!(t.get(h1).err(), Some(Error::BAD_HANDLE));
        let h2 = t
            .insert(HandleEntry::new(o.clone(), rights::WRITE))
            .unwrap();
        assert_ne!(h1, h2);
        assert_eq!(h1 & 0xffff, h2 & 0xffff, "slot reused");
        assert_eq!(t.get(h1).err(), Some(Error::BAD_HANDLE));
        for bad in [0, 1, 0xffff, 0x8000_0001, u32::MAX] {
            assert!(t.get(bad).is_err());
        }
        // Limit.
        for _ in 0..3 {
            t.insert(HandleEntry::new(o.clone(), 0)).unwrap();
        }
        assert!(!t.has_room(1));
        assert_eq!(t.insert(HandleEntry::new(o.clone(), 0)), Err(Error::LIMIT));
        let all = t.take_all();
        assert_eq!(all.len(), 4);
        assert!(t.is_empty());
        assert_eq!(t.insert(HandleEntry::new(o, 0)), Err(Error::LIMIT));
    }
);

ktest!(
    fn downcast_checks_type() {
        let o = obj();
        assert!(downcast::<Resource>(o.clone()).is_some());
        assert!(downcast::<Channel>(o.clone()).is_none());
        let (a, _b) = Channel::create();
        let ao: ObjRef = a;
        assert!(downcast::<Channel>(ao.clone()).is_some());
        assert!(downcast::<Vmo>(ao).is_none());
        assert!(o.signals().is_none());
    }
);

ktest!(
    fn channel_semantics() {
        let (a, b) = Channel::create();
        let sa = a.signals().unwrap();
        let sb = b.signals().unwrap();
        assert_eq!(sa.get(), signals::WRITABLE);
        assert_eq!(b.peek_sizes(), Err(Error::SHOULD_WAIT));
        a.write(Message::new(b"one".to_vec(), Vec::new(), None).unwrap())
            .map_err(|e| e.0)
            .unwrap();
        assert!(sb.get() & signals::READABLE != 0);
        assert_eq!(b.peek_sizes(), Ok((3, 0)));
        // `read_if` can refuse (buffer too small) and leave the message queued.
        assert_eq!(
            b.read_if(|_, _| Err(Error::BUFFER_TOO_SMALL)).err(),
            Some(Error::BUFFER_TOO_SMALL)
        );
        let m = b.read_if(|_, _| Ok(())).unwrap();
        assert_eq!(&m.data[..], b"one");
        assert_eq!(sb.get() & signals::READABLE, 0);
        // Fill to the limit: WRITABLE drops, comes back after a read.
        for _ in 0..limits::CHANNEL_QUEUE_MAX {
            a.write(Message::new(vec![1], Vec::new(), None).unwrap())
                .map_err(|e| e.0)
                .unwrap();
        }
        assert_eq!(sa.get() & signals::WRITABLE, 0);
        let (e, _) = a
            .write(Message::new(vec![1], Vec::new(), None).unwrap())
            .unwrap_err();
        assert_eq!(e, Error::SHOULD_WAIT);
        b.read_if(|_, _| Ok(())).unwrap();
        assert!(sa.get() & signals::WRITABLE != 0);
        // Closing `b` drops its queue (and the handles inside) and tells `a`.
        let v = Vmo::new_anon(4096).unwrap();
        let weak = Arc::downgrade(&v);
        let (c, d) = Channel::create();
        c.write(Message::new(Vec::new(), vec![HandleEntry::new(v, rights::BASIC)], None).unwrap())
            .map_err(|e| e.0)
            .unwrap();
        drop(d);
        assert!(
            weak.upgrade().is_none(),
            "handle in a dropped queue must be closed"
        );
        assert!(c.signals().unwrap().get() & signals::PEER_CLOSED != 0);
        assert!(c.peer_closed());
        let (e, _) = c
            .write(Message::new(vec![1], Vec::new(), None).unwrap())
            .unwrap_err();
        assert_eq!(e, Error::PEER_CLOSED);
        drop(b);
        assert!(a.signals().unwrap().get() & signals::PEER_CLOSED != 0);
    }
);

ktest!(
    fn channel_deep_nesting_no_recursion() {
        // 20000 channels nested in each other's queues: dropping the head must not overflow
        // the 32 KiB kernel stack.
        let live0 = super::channel::live_endpoints();
        let (first_w, first_r) = Channel::create();
        let mut w = first_w;
        for _ in 0..20_000 {
            let (nw, nr) = Channel::create();
            w.write(
                Message::new(Vec::new(), vec![HandleEntry::new(nr, rights::BASIC)], None).unwrap(),
            )
            .map_err(|e| e.0)
            .unwrap();
            w = nw;
        }
        drop(w);
        drop(first_r);
        assert_eq!(super::channel::live_endpoints(), live0);
    }
);

ktest!(
    fn channel_charge_limits() {
        let charge = Arc::new(super::channel::Charge::new());
        let (a, b) = Channel::create();
        let big = || vec![0u8; limits::MSG_BYTES_MAX];
        let mut n = 0;
        loop {
            match Message::new(big(), Vec::new(), Some(charge.clone())) {
                Ok(m) => {
                    if a.write(m).is_err() {
                        break;
                    }
                    n += 1;
                }
                Err(e) => {
                    assert_eq!(e, Error::LIMIT);
                    break;
                }
            }
        }
        assert_eq!(n, limits::CHANNEL_BYTES_PER_PROCESS / limits::MSG_BYTES_MAX);
        assert_eq!(charge.bytes(), limits::CHANNEL_BYTES_PER_PROCESS);
        drop(b);
        assert_eq!(
            charge.bytes(),
            0,
            "dropping queued messages releases the charge"
        );
    }
);

ktest!(
    fn vmo_accounting_returns_every_frame() {
        let _ = Vmo::new_anon(4096).unwrap().page(0); // warm up heap slabs
        let base = crate::test::free_bytes_exact();
        let base_committed = vmo::committed_pages();
        {
            let v = Vmo::new_anon(64 << 20).unwrap();
            assert_eq!(v.committed(), 0);
            for i in (0..v.pages()).step_by(97) {
                v.page(i).unwrap();
            }
            let n = v.pages().div_ceil(97);
            assert_eq!(v.committed(), n);
            assert_eq!(vmo::committed_pages(), base_committed + n);
            // Committed pages are zeroed and stable.
            let pa = v.page(97).unwrap();
            assert_eq!(v.page(97).unwrap(), pa);
            let mut buf = [1u8; 16];
            v.read(97 * 4096, &mut buf).unwrap();
            assert_eq!(buf, [0; 16]);
            v.write(97 * 4096 + 4090, b"0123456789").unwrap();
            v.read(97 * 4096 + 4090, &mut buf[..10]).unwrap();
            assert_eq!(&buf[..10], b"0123456789");
            assert_eq!(v.committed(), n + 1, "the write spilled into the next page");
            assert_eq!(v.page(v.pages()), Err(Error::OUT_OF_RANGE));
            assert_eq!(v.write(v.size() - 1, b"xx"), Err(Error::OUT_OF_RANGE));
            assert_eq!(v.write(usize::MAX, b"x"), Err(Error::OUT_OF_RANGE));
        }
        assert_eq!(vmo::committed_pages(), base_committed);
        assert_eq!(
            crate::test::free_bytes_exact(),
            base,
            "VMO drop must free pages and radix nodes"
        );
        assert_eq!(Vmo::new_anon(0).err(), Some(Error::INVALID));
        assert_eq!(
            Vmo::new_anon(limits::VMO_MAX + 1).err(),
            Some(Error::INVALID)
        );
        // Physical VMOs never free what they do not own.
        let pages = frame::PhysPages::zeroed(2).unwrap();
        let before = frame::stats().free_pages;
        let p = Vmo::new_physical(pages.pa(), 8192, crate::arch::mmu::MapFlags::READ);
        assert_eq!(p.page(1).unwrap(), pages.pa().add(4096));
        assert_eq!(p.write(0, b"x"), Err(Error::ACCESS));
        drop(p);
        assert_eq!(frame::stats().free_pages, before);
    }
);

ktest!(
    fn signal_wait_timeout_and_wakeup() {
        let (a, b) = Channel::create();
        let sb = b.signals().unwrap();
        let t0 = Instant::now();
        let r = signal::wait(
            &[(sb, signals::READABLE)],
            Some(Instant::now() + Duration::from_millis(3)),
            || false,
        );
        assert_eq!(r, WaitOutcome::TimedOut);
        assert!(t0.elapsed() >= Duration::from_millis(3));
        let a2 = a.clone();
        let h = sched::spawn("sig-writer", move || {
            sched::sleep(Duration::from_millis(2));
            a2.write(Message::new(vec![7], Vec::new(), None).unwrap())
                .map_err(|e| e.0)
                .unwrap();
        })
        .unwrap();
        let r = signal::wait(&[(sb, signals::READABLE)], None, || false);
        assert_eq!(r, WaitOutcome::Satisfied);
        h.join();
        assert_eq!(sb.observer_count(), 0);
        // Cancellation is re-evaluated on wakeups.
        let r = signal::wait(&[(sb, signals::PEER_CLOSED)], None, || true);
        assert_eq!(r, WaitOutcome::Canceled);
        // Empty set: a plain sleep.
        let t0 = Instant::now();
        assert_eq!(
            signal::wait(&[], Some(Instant::now() + Duration::from_millis(1)), || {
                false
            }),
            WaitOutcome::TimedOut
        );
        assert!(t0.elapsed() >= Duration::from_millis(1));
    }
);

ktest!(
    fn timer_object_fires_and_rearms() {
        let t = Timer::new();
        let s = t.signals().unwrap();
        t.set(Some(Instant::now() + Duration::from_millis(2)));
        assert_eq!(s.get(), 0);
        let r = signal::wait(
            &[(s, signals::SIGNALED)],
            Some(Instant::now() + Duration::from_secs(2)),
            || false,
        );
        assert_eq!(r, WaitOutcome::Satisfied);
        // Re-arming far away clears the signal; disarm; drop while armed.
        t.set(Some(Instant::now() + Duration::from_secs(60)));
        assert_eq!(s.get(), 0);
        t.set(None);
        for _ in 0..100 {
            t.set(Some(Instant::now() + Duration::from_micros(50)));
        }
        let r = signal::wait(
            &[(s, signals::SIGNALED)],
            Some(Instant::now() + Duration::from_secs(2)),
            || false,
        );
        assert_eq!(r, WaitOutcome::Satisfied);
        t.set(Some(Instant::now() + Duration::from_secs(60)));
        let weak = Arc::downgrade(&t);
        drop(t);
        assert!(
            weak.upgrade().is_none(),
            "an armed timer must not keep its object alive"
        );
    }
);

ktest!(
    fn service_registry() {
        let l = service::register(b"ktest.svc").unwrap();
        assert_eq!(
            service::register(b"ktest.svc").err(),
            Some(Error::ALREADY_EXISTS)
        );
        let c = service::connect(b"ktest.svc", 77).unwrap();
        let m = l.read_if(|_, _| Ok(())).unwrap();
        assert_eq!(u64::from_le_bytes(m.data[..8].try_into().unwrap()), 77);
        assert_eq!(m.handles.len(), 1);
        let s = downcast::<Channel>(m.handles[0].obj.clone()).unwrap();
        assert!(s.same_pair(&c));
        drop(m);
        drop(s);
        assert!(c.peer_closed());
        drop(l);
        assert_eq!(
            service::connect(b"ktest.svc", 1).err(),
            Some(Error::NOT_FOUND)
        );
        assert!(service::register(b"ktest.svc").is_ok());
        for bad in [&b""[..], b"a b", b"x/y", &[b'a'; 33]] {
            assert_eq!(service::register(bad).err(), Some(Error::INVALID));
        }
    }
);
