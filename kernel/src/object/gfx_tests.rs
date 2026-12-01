//! Self-tests for the `Display` and `InputQueue` objects.

use core::time::Duration;

use vibe_abi::{display as dabi, input as iabi, signals};

use super::Error;
use super::display::Display;
use super::input_queue::InputQueueObj;
use super::signal::{self, WaitOutcome};
use crate::drivers::display::{self, CURSOR_SIZE, Rect};
use crate::drivers::input::{self, InputEvent};
use crate::time::Instant;
use crate::{kprint, ktest};

fn ev(kind: u8, ty: u16, code: u16, value: i32) -> InputEvent {
    InputEvent {
        time_ns: 1,
        device: 0,
        kind,
        ev_type: ty,
        code,
        _reserved: 0,
        value,
        raw: value,
    }
}

fn wait_for(s: &super::SignalState, mask: u32, ms: u64) -> WaitOutcome {
    let dl = Instant::now() + Duration::from_millis(ms);
    signal::wait(&[(s, mask)], Some(dl), || false)
}

ktest!(
    fn input_queue_object_signals() {
        let q = InputQueueObj::new();
        let s = super::KernelObject::signals(&*q).unwrap();
        assert_eq!(s.get() & signals::READABLE, 0);
        let mut out = [InputEvent::default(); 8];
        assert_eq!(q.read(&mut out), Err(Error::SHOULD_WAIT));
        // A publisher on another thread wakes a waiter.
        let pubr = crate::sched::spawn("iq-pub", || {
            crate::sched::sleep(Duration::from_millis(2));
            input::publish(&[
                ev(1, iabi::EV_KEY, 30, 1),
                ev(1, iabi::EV_SYN, iabi::SYN_REPORT, 0),
            ]);
        })
        .expect("spawn");
        assert_eq!(wait_for(s, signals::READABLE, 1000), WaitOutcome::Satisfied);
        assert_eq!(pubr.join(), 0);
        assert_eq!(q.read(&mut out[..1]), Ok(1));
        assert_ne!(s.get() & signals::READABLE, 0, "one event left");
        assert_eq!(q.read(&mut out), Ok(1));
        assert_eq!(s.get() & signals::READABLE, 0);
        assert_eq!(
            (out[0].ev_type, out[0].code),
            (iabi::EV_SYN, iabi::SYN_REPORT)
        );
        let info = q.info();
        assert_eq!((info.queued, info.dropped), (0, 0));
        assert!(info.devices as usize == input::devices().len());
        // Dropping unsubscribes: later publishes do not touch the freed object.
        drop(q);
        input::publish(&[ev(1, iabi::EV_KEY, 30, 0)]);
    }
);

ktest!(
    fn display_object_pacing_cursor_tracking() {
        let Some(dev) = display::get() else {
            kprint!("  no display, skipped\n");
            return;
        };
        dev.wait_presented();
        let d = Display::new(dev);
        d.observe(true);
        let s = d.signal_state();
        assert_ne!(s.get() & signals::PRESENT_DONE, 0, "idle display is done");
        let m = d.mode();
        // Pacing: each present clears PRESENT_DONE until it completed.
        for i in 0..20u32 {
            let seq = d
                .present(&[Rect::new(i * 8, 0, 64, 64)], 0)
                .expect("present");
            assert_eq!(
                wait_for(s, signals::PRESENT_DONE, 2000),
                WaitOutcome::Satisfied
            );
            assert!(dev.presented_seq() >= seq);
            let info = d.info();
            assert!(info.submitted_seq >= seq && info.presented_seq >= seq);
        }
        // Framebuffer VMO: physical, covering the framebuffer, keeps its pages.
        let v = d.framebuffer_vmo(dabi::CACHE_DEFAULT).expect("fb vmo");
        assert!(v.is_physical());
        assert_eq!(v.size(), dev.framebuffer().page_count() * 4096);
        assert_eq!(
            v.page(0).unwrap(),
            dev.framebuffer().phys_base(),
            "same pages"
        );
        assert!(d.framebuffer_vmo(3).is_err());
        if dev.has_hw_cursor() {
            // Cursor.
            let img = alloc::vec![0xff00_ff00u32; (CURSOR_SIZE * CURSOR_SIZE) as usize];
            assert_eq!(d.set_cursor(&img[1..], 0, 0, 0), Err(Error::INVALID));
            assert_eq!(d.set_cursor(&img, 0, 64, 0), Err(Error::INVALID));
            d.set_cursor(&img, 1, 1, 7).expect("set_cursor");
            assert!(d.cursor_visible());
            assert_eq!(d.controller(), 7);
            d.move_cursor(-5, 1 << 40, 7).expect("move");
            assert_eq!(d.cursor_pos(), (0, m.height as i32 - 1), "clamped");
            // Tracking: tablet packets and clamped mouse deltas move the cursor in the IRQ path.
            assert!(!d.track(true, 7).unwrap());
            assert!(d.is_tracking());
            input::publish(&[
                ev(2, iabi::EV_ABS, iabi::ABS_X, 100),
                ev(2, iabi::EV_ABS, iabi::ABS_Y, 50),
            ]);
            assert_eq!(
                d.cursor_pos(),
                (0, m.height as i32 - 1),
                "moves on SYN only"
            );
            input::publish(&[ev(2, iabi::EV_SYN, iabi::SYN_REPORT, 0)]);
            assert_eq!(d.cursor_pos(), (100, 50));
            input::publish(&[
                ev(3, iabi::EV_REL, iabi::REL_X, -500),
                ev(3, iabi::EV_REL, iabi::REL_Y, 25),
                ev(3, iabi::EV_SYN, iabi::SYN_REPORT, 0),
                ev(1, iabi::EV_KEY, 30, 1),
                ev(1, iabi::EV_SYN, iabi::SYN_REPORT, 0),
            ]);
            assert_eq!(d.cursor_pos(), (0, 75));
            let info = d.info();
            assert_eq!(
                info.flags & (dabi::FLAG_CURSOR_VISIBLE | dabi::FLAG_CURSOR_TRACKING),
                dabi::FLAG_CURSOR_VISIBLE | dabi::FLAG_CURSOR_TRACKING
            );
            assert_eq!((info.cursor_x, info.cursor_y), (0, 75));
            assert!(d.track(false, 7).unwrap());
            input::publish(&[
                ev(2, iabi::EV_ABS, iabi::ABS_X, 300),
                ev(2, iabi::EV_SYN, iabi::SYN_REPORT, 0),
            ]);
            assert_eq!(d.cursor_pos(), (0, 75), "not tracking any more");
            d.hide_cursor(7).expect("hide");
            assert_eq!(d.info().flags & dabi::FLAG_CURSOR_VISIBLE, 0);
        } else {
            kprint!(
                "  no hardware cursor ({}): cursor part skipped\n",
                dev.name()
            );
        }
        if !dev.fixed_mode() {
            // Mode change: signalled, serial bumped, the old VMO keeps its pages.
            let old = d.framebuffer_vmo(dabi::CACHE_DEFAULT).expect("fb vmo");
            let old_base = old.page(0).unwrap();
            let serial = d.info().mode_serial;
            assert_eq!(s.get() & signals::MODE_CHANGED, 0);
            d.set_mode(640, 480).expect("set_mode");
            assert_ne!(s.get() & signals::MODE_CHANGED, 0);
            let info = d.info();
            assert_eq!(s.get() & signals::MODE_CHANGED, 0, "info clears it");
            assert_eq!((info.width, info.height, info.stride), (640, 480, 2560));
            assert_eq!(info.mode_serial, serial + 1);
            assert_eq!(old.page(0).unwrap(), old_base);
            assert_eq!(d.set_mode(0, 1), Err(Error::INVALID));
            d.set_mode(m.width, m.height).expect("restore mode");
        } else {
            assert_eq!(d.set_mode(640, 480).err(), Some(Error::UNSUPPORTED));
        }
        drop(d);
    }
);

ktest!(
    fn framebuffer_vmo_memory_types() {
        use crate::arch::mmu::MapFlags;
        use vibe_abi::vm as prot;
        let Some(dev) = display::get() else {
            kprint!("  no display, skipped\n");
            return;
        };
        let d = Display::new(dev);
        let vm = crate::proc::Vm::new().expect("vm");
        let rw = prot::READ | prot::WRITE;
        for (cache, want) in [
            (dabi::CACHE_DEFAULT, None),
            (dabi::CACHE_WRITE_COMBINE, Some(MapFlags::UNCACHED)),
            (dabi::CACHE_DEVICE, Some(MapFlags::DEVICE)),
        ] {
            let v = d.framebuffer_vmo(cache).expect("fb vmo");
            let size = v.size();
            let base = v.page(0).unwrap();
            let a = vm.map(v, 0, size, rw, rw, None, false).expect("map");
            for off in [0, size - 4096] {
                let (pa, f) = vm.translate(a + off).expect("mapped eagerly");
                assert_eq!(pa.as_usize(), base.as_usize() + off);
                assert!(f.contains(MapFlags::WRITE | MapFlags::USER));
                match want {
                    None => {
                        assert!(!f.contains(MapFlags::UNCACHED) && !f.contains(MapFlags::DEVICE))
                    }
                    Some(w) => assert!(f.contains(w), "cache mode {} not applied", cache),
                }
            }
        }
        vm.teardown();
    }
);
