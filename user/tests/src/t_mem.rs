//! Memory objects and mappings.

use alloc::vec::Vec;

use vibe_rt::abi::{err as E, limits, rights, sys as nr, vm};
use vibe_rt::vmo::{self, Vmo};
use vibe_rt::{AsHandle, Error, sys};

use crate::{Test, check, check_eq, err, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "mem::vmo_lazy_commit",
        f: lazy_commit,
    },
    Test {
        name: "mem::user_memory_until_exhaustion",
        f: user_memory_until_exhaustion,
    },
    Test {
        name: "mem::shared_mapping",
        f: shared_mapping,
    },
    Test {
        name: "mem::map_rights_wx",
        f: map_rights,
    },
    Test {
        name: "mem::map_args",
        f: map_args,
    },
    Test {
        name: "mem::fixed_mapping",
        f: fixed_mapping,
    },
    Test {
        name: "mem::unmap_partial",
        f: unmap_partial,
    },
    Test {
        name: "mem::protect",
        f: protect,
    },
    Test {
        name: "mem::vmo_lifetime",
        f: vmo_lifetime,
    },
    Test {
        name: "mem::large_alloc_returns_memory",
        f: large_alloc,
    },
];

fn lazy_commit() {
    let v = Vmo::create(1 << 20).unwrap();
    check_eq!(v.info().unwrap().committed, 0);
    let before = crate::free_ram();
    let m = v.map(0, 1 << 20, vmo::READ | vmo::WRITE).unwrap();
    // Mapping commits nothing; reading an untouched page gives zeros and commits one page.
    check_eq!(v.info().unwrap().committed, 0);
    // SAFETY: inside our RW mapping.
    unsafe {
        check_eq!(m.as_ptr().add(8192).read_volatile(), 0);
        m.as_mut_ptr().add(8192).write_volatile(0xab);
        m.as_mut_ptr().add(5 * 4096 + 7).write_volatile(0xcd);
        check_eq!(m.as_ptr().add(8192).read_volatile(), 0xab);
    }
    check_eq!(v.info().unwrap().committed, 2);
    check!(crate::free_ram() <= before);
    // Huge VMOs cost nothing until touched.
    let big = Vmo::create(limits::VMO_MAX).unwrap();
    let bm = big.map(0, limits::VMO_MAX, vmo::READ | vmo::WRITE).unwrap();
    // SAFETY: inside our RW mapping.
    unsafe { bm.as_mut_ptr().add(limits::VMO_MAX - 1).write_volatile(1) };
    check_eq!(big.info().unwrap().committed, 1);
    check_eq!(Vmo::create(limits::VMO_MAX + 1).err(), Some(Error::INVALID));
    check_eq!(Vmo::create(0).err(), Some(Error::INVALID));
    check_eq!(raw(nr::VMO_CREATE, [4096, 1, 0, 0, 0, 0]), err(E::INVALID));
}

fn shared_mapping() {
    let v = Vmo::create(4 * 4096).unwrap();
    let a = v.map(0, 4 * 4096, vmo::READ | vmo::WRITE).unwrap();
    let b = v.map(4096, 3 * 4096, vmo::READ).unwrap();
    check!(a.addr() != b.addr());
    // SAFETY: both mappings are live; plain byte accesses.
    unsafe {
        a.as_mut_ptr().add(4096 + 10).write_volatile(77);
        check_eq!(b.as_ptr().add(10).read_volatile(), 77);
    }
    // A duplicate handle maps the same memory.
    let d = Vmo::from_handle(v.as_handle().duplicate(rights::SAME).unwrap());
    let c = d.map(0, 4096 * 2, vmo::READ).unwrap();
    // SAFETY: as above.
    unsafe { check_eq!(c.as_ptr().add(4096 + 10).read_volatile(), 77) };
    // Guard gaps: kernel-picked mappings are never adjacent.
    check!(b.addr() >= a.addr() + a.len() + 4096 || a.addr() >= b.addr() + b.len() + 4096);
}

fn map_rights() {
    let v = Vmo::create(4096).unwrap();
    // W+X never; anonymous memory is never executable.
    check_eq!(
        v.map(0, 4096, vmo::READ | vmo::WRITE | vmo::EXEC).err(),
        Some(Error::ACCESS)
    );
    check_eq!(
        v.map(0, 4096, vmo::READ | vmo::EXEC).err(),
        Some(Error::ACCESS)
    );
    // A read-only handle cannot map writable.
    let ro = Vmo::from_handle(v.as_handle().duplicate(rights::READ | rights::MAP).unwrap());
    check_eq!(
        ro.map(0, 4096, vmo::READ | vmo::WRITE).err(),
        Some(Error::ACCESS)
    );
    check!(ro.map(0, 4096, vmo::READ).is_ok());
    // No MAP right.
    let nomap = Vmo::from_handle(v.as_handle().duplicate(rights::READ).unwrap());
    check_eq!(nomap.map(0, 4096, vmo::READ).err(), Some(Error::ACCESS));
    // Mapping a non-VMO.
    let (c, _d) = vibe_rt::channel::Channel::create().unwrap();
    check_eq!(
        sys::vm_map(c.as_handle().raw(), 0, 4096, vm::READ, 0),
        Err(Error::WRONG_TYPE)
    );
}

fn map_args() {
    let v = Vmo::create(8192).unwrap();
    let h = v.as_handle().raw();
    check_eq!(sys::vm_map(h, 0, 0, vm::READ, 0), Err(Error::INVALID));
    check_eq!(sys::vm_map(h, 1, 4096, vm::READ, 0), Err(Error::INVALID));
    check_eq!(
        sys::vm_map(h, 4096, 8192, vm::READ, 0),
        Err(Error::OUT_OF_RANGE)
    );
    check_eq!(
        sys::vm_map(h, 0, usize::MAX, vm::READ, 0),
        Err(Error::INVALID)
    );
    check_eq!(
        sys::vm_map(h, usize::MAX & !4095, 4096, vm::READ, 0),
        Err(Error::OUT_OF_RANGE)
    );
    check_eq!(sys::vm_map(h, 0, 4096, 1 << 20, 0), Err(Error::INVALID));
    check_eq!(
        raw(nr::VM_MAP, [h as u64, 0, 4096, 1 << 40, 0, 0]),
        err(E::INVALID)
    );
    // Unmap/protect argument checks.
    check_eq!(sys::vm_unmap(0x1001, 4096), Err(Error::INVALID));
    check_eq!(sys::vm_unmap(0x10000, 4096), Err(Error::INVALID));
    check_eq!(
        sys::vm_unmap(0xffff_0000_0000_0000, 4096),
        Err(Error::INVALID)
    );
    check_eq!(sys::vm_unmap(0x4000_0000, 0), Err(Error::INVALID));
    check_eq!(sys::vm_unmap(0x4000_0000, usize::MAX), Err(Error::INVALID));
    check_eq!(
        sys::vm_protect(0x4000_0000_0000, 4096, vm::READ),
        Err(Error::NOT_FOUND)
    );
    check_eq!(
        sys::vm_protect(0x4000_0000_0000, 4096, 0xff),
        Err(Error::INVALID)
    );
    // Unmapping a hole is fine.
    check!(sys::vm_unmap(0x5000_0000_0000, 1 << 20).is_ok());
}

fn fixed_mapping() {
    let v = Vmo::create(3 * 4096).unwrap();
    let addr = 0x3000_0000_0000;
    let m = v
        .map_fixed(addr, 0, 3 * 4096, vmo::READ | vmo::WRITE)
        .unwrap();
    check_eq!(m.addr(), addr);
    // Overlap, misaligned, too low, kernel space, wrap-around.
    check_eq!(
        v.map_fixed(addr + 4096, 0, 4096, vmo::READ).err(),
        Some(Error::ALREADY_EXISTS)
    );
    check_eq!(
        v.map_fixed(addr + 1, 0, 4096, vmo::READ).err(),
        Some(Error::INVALID)
    );
    check_eq!(
        v.map_fixed(0x1000, 0, 4096, vmo::READ).err(),
        Some(Error::INVALID)
    );
    check_eq!(
        v.map_fixed(0, 0, 4096, vmo::READ).err(),
        Some(Error::INVALID)
    );
    check_eq!(
        v.map_fixed(0xffff_0000_0000_0000, 0, 4096, vmo::READ).err(),
        Some(Error::INVALID)
    );
    check_eq!(
        v.map_fixed(limits::USER_END - 4096, 0, 8192, vmo::READ)
            .err(),
        Some(Error::INVALID)
    );
    // Our own text is occupied.
    let text = (fixed_mapping as *const () as usize) & !4095;
    check_eq!(
        v.map_fixed(text, 0, 4096, vmo::READ).err(),
        Some(Error::ALREADY_EXISTS)
    );
}

fn unmap_partial() {
    let v = Vmo::create(4 * 4096).unwrap();
    let m = v.map(0, 4 * 4096, vmo::READ | vmo::WRITE).unwrap();
    // SAFETY: inside our mapping.
    unsafe {
        for i in 0..4 {
            m.as_mut_ptr().add(i * 4096).write_volatile(i as u8 + 1);
        }
    }
    // Punch a hole in the middle: the outer pages stay mapped with their contents.
    check!(sys::vm_unmap(m.addr() + 4096, 2 * 4096).is_ok());
    // SAFETY: pages 0 and 3 are still mapped.
    unsafe {
        check_eq!(m.as_ptr().read_volatile(), 1);
        check_eq!(m.as_ptr().add(3 * 4096).read_volatile(), 4);
    }
    // The VMO still has its data; remap the hole.
    let m2 = v.map(4096, 4096, vmo::READ).unwrap();
    // SAFETY: fresh mapping.
    unsafe { check_eq!(m2.as_ptr().read_volatile(), 2) };
}

fn protect() {
    let v = Vmo::create(2 * 4096).unwrap();
    let m = v.map(0, 2 * 4096, vmo::READ | vmo::WRITE).unwrap();
    // SAFETY: inside our mapping.
    unsafe { m.as_mut_ptr().write_volatile(9) };
    check!(m.protect(vmo::READ).is_ok());
    // SAFETY: still readable.
    unsafe { check_eq!(m.as_ptr().read_volatile(), 9) };
    check!(m.protect(vmo::READ | vmo::WRITE).is_ok());
    // SAFETY: writable again.
    unsafe { m.as_mut_ptr().add(4096).write_volatile(3) };
    check_eq!(m.protect(vmo::READ | vmo::EXEC).err(), Some(Error::ACCESS));
    check_eq!(
        m.protect(vmo::READ | vmo::WRITE | vmo::EXEC).err(),
        Some(Error::ACCESS)
    );
    // A mapping made through a read-only handle can never become writable.
    let ro = Vmo::from_handle(v.as_handle().duplicate(rights::READ | rights::MAP).unwrap());
    let r = ro.map(0, 4096, vmo::READ).unwrap();
    check_eq!(r.protect(vmo::READ | vmo::WRITE).err(), Some(Error::ACCESS));
    // Our own text cannot be made writable.
    let text = (protect as *const () as usize) & !4095;
    check_eq!(
        sys::vm_protect(text, 4096, vm::READ | vm::WRITE),
        Err(Error::ACCESS)
    );
    // PROT_NONE then back.
    check!(m.protect(0).is_ok());
    check!(m.protect(vmo::READ).is_ok());
    // SAFETY: readable again, contents preserved.
    unsafe { check_eq!(m.as_ptr().read_volatile(), 9) };
    // Sparse large mapping: protecting skips unmapped subtrees without hanging IRQs.
    let sparse = Vmo::create(256 << 20).unwrap();
    let sm = sparse.map(0, 256 << 20, vmo::READ | vmo::WRITE).unwrap();
    // SAFETY: first page of our mapping.
    unsafe { sm.as_mut_ptr().write_volatile(42) };
    check!(sm.protect(vmo::READ).is_ok());
    // SAFETY: still readable after protect.
    unsafe { check_eq!(sm.as_ptr().read_volatile(), 42) };
}

fn vmo_lifetime() {
    // Pages live while either a handle or a mapping does; all freed after both go.
    let base = crate::free_ram();
    let v = Vmo::create(64 * 4096).unwrap();
    let m = v.map(0, 64 * 4096, vmo::READ | vmo::WRITE).unwrap();
    // SAFETY: inside our mapping.
    unsafe {
        for i in 0..64 {
            m.as_mut_ptr().add(i * 4096).write_volatile(1);
        }
    }
    drop(v);
    // SAFETY: the mapping keeps the VMO alive.
    unsafe { check_eq!(m.as_ptr().add(63 * 4096).read_volatile(), 1) };
    let used = base.saturating_sub(crate::free_ram());
    check!(used >= 64 * 4096, "only {} bytes used", used);
    drop(m);
    let after = crate::free_ram();
    check!(
        after + 16 * 4096 >= base,
        "pages not freed: {} -> {}",
        base,
        after
    );
}

fn large_alloc() {
    let before = crate::free_ram();
    let mut v: Vec<u8> = core::hint::black_box(alloc::vec![0x5a; 8 << 20]);
    v[(8 << 20) - 1] = 1;
    core::hint::black_box(&mut v);
    check_eq!(v[12345], 0x5a);
    let during = crate::free_ram();
    check!(before - during >= 8 << 20);
    drop(v);
    let after = crate::free_ram();
    check!(
        after + (1 << 20) >= before,
        "large free not returned: {} -> {}",
        before,
        after
    );
}

/// `child:eatcount`: touches pages of a 1 GiB mapping one by one, counting them in the shared
/// page (startup handle 0) after each, until a fault for lack of memory kills it.
pub fn eat_count_child() -> i32 {
    let counter = Vmo::from_handle(vibe_rt::process::take_startup_handle(0).expect("counter"));
    let c = counter
        .map(0, 4096, vmo::READ | vmo::WRITE)
        .expect("map counter");
    let v = Vmo::create(limits::VMO_MAX).expect("vmo");
    let m = v
        .map(0, limits::VMO_MAX, vmo::READ | vmo::WRITE)
        .expect("map");
    for p in 0..limits::VMO_MAX / 4096 {
        // SAFETY: inside our RW mappings.
        unsafe {
            m.as_mut_ptr().add(p * 4096).write_volatile(1);
            (c.as_mut_ptr() as *mut u64).write_volatile(p as u64 + 1);
        }
    }
    0
}

fn user_memory_until_exhaustion() {
    // How much an application gets before the kernel says no, against what was reported free:
    // the gap is the user reserve, page tables, and what the kernel keeps in its arenas.
    let free = vibe_rt::sysinfo::system().unwrap().free_ram;
    if free > (limits::VMO_MAX as u64) * 9 / 10 {
        vibe_rt::println!(
            "  {} MiB free: more than one VMO can take, skipped",
            free >> 20
        );
        return;
    }
    let counter = Vmo::create(4096).unwrap();
    let c = counter.map(0, 4096, vmo::READ).unwrap();
    let h = counter.as_handle().duplicate(rights::SAME).unwrap();
    let p = crate::child("eatcount", &[], alloc::vec![h], None);
    let code = p.wait().unwrap();
    // SAFETY: inside our mapping of the shared page.
    let pages = unsafe { (c.as_ptr() as *const u64).read_volatile() };
    let got = pages * 4096;
    vibe_rt::println!(
        "  user memory: obtained {} KiB of {} KiB free ({} KiB short), child exit {}",
        got >> 10,
        free >> 10,
        free.saturating_sub(got) >> 10,
        code
    );
    // The user reserve is 4 MiB; page tables of the mapping take 2 MiB more.
    check!(
        got + (16 << 20) >= free,
        "only {} KiB of {} KiB free could be committed",
        got >> 10,
        free >> 10
    );
}
