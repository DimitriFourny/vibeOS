//! Safe access to user memory from syscalls.
//!
//! The kernel dereferences user addresses only through the routines below. They validate that
//! the whole range lies in the user half, and their loads and stores are covered by an
//! exception fixup: a fault inside them is first offered to the process VM (lazily committed
//! pages get populated and the access retried); if that fails the routine returns `FAULT`
//! instead of the kernel panicking. Read-only user pages are read-only for the kernel too, so a
//! syscall cannot be tricked into writing into a process's text.
//!
//! User memory is accessed with the unprivileged `LDTR`/`STTR` instructions: they are checked
//! against EL0's permissions, so they work with PAN set and cannot touch kernel memory. On CPUs
//! with PAN (ARMv8.1+, e.g. the HVF host) the kernel runs with `PSTATE.PAN` set, so any *other*
//! access to user memory faults — at no cost on the syscall path (no PAN toggling).
//!
//! Never call these while holding the process VM lock (the fault path takes it).

use core::arch::global_asm;
use core::mem::{MaybeUninit, size_of};
use core::sync::atomic::{AtomicBool, Ordering};

use vibe_abi::limits::{USER_END, USER_MIN};

use crate::object::{Error, KResult};

global_asm!(
    r#"
.section .text
.balign 16
.global user_access_start
user_access_start:

// x0 = dst (kernel), x1 = src (user), x2 = len -> x0 = 0 (ok) / 1 (fault). Unaligned
// accesses are fine on Normal memory (SCTLR_EL1.A = 0).
.global user_copy_from_asm
user_copy_from_asm:
    cmp     x2, #8
    b.lo    2f
1:  ldtr    x3, [x1]
    add     x1, x1, #8
    str     x3, [x0], #8
    sub     x2, x2, #8
    cmp     x2, #8
    b.hs    1b
2:  cbz     x2, 4f
3:  ldtrb   w3, [x1]
    add     x1, x1, #1
    strb    w3, [x0], #1
    subs    x2, x2, #1
    b.ne    3b
4:  mov     x0, #0
    ret

// x0 = dst (user), x1 = src (kernel), x2 = len -> x0 = 0 (ok) / 1 (fault).
.global user_copy_to_asm
user_copy_to_asm:
    cmp     x2, #8
    b.lo    2f
1:  ldr     x3, [x1], #8
    sttr    x3, [x0]
    add     x0, x0, #8
    sub     x2, x2, #8
    cmp     x2, #8
    b.hs    1b
2:  cbz     x2, 4f
3:  ldrb    w3, [x1], #1
    sttrb   w3, [x0]
    add     x0, x0, #1
    subs    x2, x2, #1
    b.ne    3b
4:  mov     x0, #0
    ret

// x0 = address, w1 = value: a *privileged* store (self-test of PAN only).
.global pan_probe_store_asm
pan_probe_store_asm:
    str     w1, [x0]
    mov     x0, #0
    ret

// x0 = user address (4-byte aligned) -> x0 = value, x1 = 0 ok / 1 fault. An unprivileged load
// followed by a barrier: acquire ordering, like LDAR.
.global user_load_u32_asm
user_load_u32_asm:
    ldtr    w0, [x0]
    dmb     ish
    mov     x1, #0
    ret

.global user_access_end
user_access_end:

// Fault landing pads (outside the covered range).
.global user_copy_fault
user_copy_fault:
    mov     x0, #1
    ret
.global user_load_fault
user_load_fault:
    mov     x0, #0
    mov     x1, #1
    ret
"#
);

unsafe extern "C" {
    fn user_copy_from_asm(dst: *mut u8, src: *const u8, len: usize) -> u64;
    fn user_copy_to_asm(dst: *mut u8, src: *const u8, len: usize) -> u64;
    fn pan_probe_store_asm(addr: usize, v: u32) -> u64;
    fn user_load_u32_asm(addr: usize) -> U32Result;
    static user_access_start: u8;
    static user_access_end: u8;
}

#[repr(C)]
struct U32Result {
    value: u64,
    fault: u64,
}

fn addr_of(f: unsafe extern "C" fn()) -> usize {
    f as usize
}

unsafe extern "C" {
    fn user_copy_fault();
    fn user_load_fault();
}

/// If `pc` is inside a user-access routine, returns the address to resume at after an
/// unrecoverable fault.
pub fn fixup_target(pc: u64) -> Option<u64> {
    let start = &raw const user_access_start as u64;
    let end = &raw const user_access_end as u64;
    if !(start..end).contains(&pc) {
        return None;
    }
    let load = user_load_u32_asm as *const () as u64;
    if pc >= load {
        Some(addr_of(user_load_fault) as u64)
    } else {
        Some(addr_of(user_copy_fault) as u64)
    }
}

/// True if `pc` is inside a user-access routine (faults there may touch user memory).
pub fn in_user_access(pc: u64) -> bool {
    fixup_target(pc).is_some()
}

/// The kernel runs with PAN set (see the module docs); recorded once at boot by [`init`].
static PAN: AtomicBool = AtomicBool::new(false);

/// Records whether the boot code enabled PAN (it does whenever the CPU has it).
pub fn init() {
    PAN.store(crate::arch::cpu::has_pan(), Ordering::Relaxed);
}

/// Is PAN enforced (kernel accesses to user memory outside these routines fault)?
pub fn pan_enabled() -> bool {
    PAN.load(Ordering::Relaxed)
}

/// Validates that `[addr, addr+len)` lies in the user half. Zero-length ranges are always
/// valid (and never dereferenced).
pub fn check_range(addr: usize, len: usize) -> KResult<()> {
    if len == 0 {
        return Ok(());
    }
    match addr.checked_add(len) {
        Some(end) if addr >= USER_MIN && end <= USER_END => Ok(()),
        _ => Err(Error::FAULT),
    }
}

/// Copies `dst.len()` bytes from user address `src`.
pub fn copy_from_user(dst: &mut [u8], src: usize) -> KResult<()> {
    // SAFETY: `dst` is a valid, writable kernel buffer of `dst.len()` bytes.
    unsafe { copy_from_user_raw(dst.as_mut_ptr(), dst.len(), src) }
}

/// Copies `len` bytes from user address `src` to `dst` (which may be uninitialised).
///
/// # Safety
/// `dst` must be valid for writes of `len` bytes.
unsafe fn copy_from_user_raw(dst: *mut u8, len: usize, src: usize) -> KResult<()> {
    check_range(src, len)?;
    if len == 0 {
        return Ok(());
    }
    // SAFETY: `dst` is writable for `len` bytes (caller); the source range is in the user half
    // and every access to it is covered by the fault fixup.
    match unsafe { user_copy_from_asm(dst, src as *const u8, len) } {
        0 => Ok(()),
        _ => Err(Error::FAULT),
    }
}

/// Copies `src` to user address `dst`.
pub fn copy_to_user(dst: usize, src: &[u8]) -> KResult<()> {
    check_range(dst, src.len())?;
    if src.is_empty() {
        return Ok(());
    }
    // SAFETY: as in `copy_from_user`, with the roles swapped.
    match unsafe { user_copy_to_asm(dst as *mut u8, src.as_ptr(), src.len()) } {
        0 => Ok(()),
        _ => Err(Error::FAULT),
    }
}

/// Plain-old-data types that may be copied to/from userspace byte by byte.
///
/// # Safety
/// Every bit pattern must be a valid value and the type must contain no pointers the kernel
/// would trust.
pub unsafe trait Pod: Copy {}

// SAFETY: integers and the ABI's repr(C) integer-only structs accept any bit pattern.
unsafe impl Pod for u32 {}
// SAFETY: as above.
unsafe impl Pod for u64 {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::WaitItem {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::ReadResult {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::SpawnArgs {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::StartupInfo {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::HandleInfo {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::ProcInfo {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::ThreadInfo {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::SysInfo {}
// SAFETY: plain `repr(C)` integers and arrays of them, no padding.
unsafe impl Pod for vibe_abi::MemInfo {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::VmoInfo {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::FileInfo {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::DirEntry {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::DisplayRect {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::DisplayInfo {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::InputEvent {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::InputDeviceInfo {}
// SAFETY: as above.
unsafe impl Pod for vibe_abi::InputQueueInfo {}
// SAFETY: plain `repr(C)` integers and arrays of them, no padding.
unsafe impl Pod for vibe_abi::IrqStats {}

/// Byte view of a POD value.
pub fn bytes_of<T: Pod>(v: &T) -> &[u8] {
    // SAFETY: `T: Pod` is plain data; the slice covers exactly the value.
    unsafe { core::slice::from_raw_parts(v as *const T as *const u8, size_of::<T>()) }
}

/// Byte view of a POD slice.
pub fn slice_bytes<T: Pod>(v: &[T]) -> &[u8] {
    // SAFETY: as in `bytes_of`, for `v.len()` contiguous values.
    unsafe { core::slice::from_raw_parts(v.as_ptr() as *const u8, size_of_val(v)) }
}

/// Mutable byte view of a POD slice.
pub fn slice_bytes_mut<T: Pod>(v: &mut [T]) -> &mut [u8] {
    // SAFETY: `T: Pod` accepts any bit pattern, so arbitrary bytes may be written.
    unsafe { core::slice::from_raw_parts_mut(v.as_mut_ptr() as *mut u8, size_of_val(v)) }
}

/// Reads a `T` from user memory (any alignment).
pub fn read_user<T: Pod>(addr: usize) -> KResult<T> {
    let mut v = MaybeUninit::<T>::uninit();
    // SAFETY: `v` is writable for `size_of::<T>()` bytes; no reference to its (uninitialised)
    // contents is created.
    unsafe { copy_from_user_raw(v.as_mut_ptr() as *mut u8, size_of::<T>(), addr)? };
    // SAFETY: fully initialised by the copy, and `T: Pod` accepts any bytes.
    Ok(unsafe { v.assume_init() })
}

/// Writes a `T` to user memory (any alignment).
pub fn write_user<T: Pod>(addr: usize, v: &T) -> KResult<()> {
    copy_to_user(addr, bytes_of(v))
}

/// Atomically loads an aligned user `u32` (futex word).
pub fn load_user_u32(addr: usize) -> KResult<u32> {
    if !addr.is_multiple_of(4) {
        return Err(Error::INVALID);
    }
    check_range(addr, 4)?;
    // SAFETY: aligned address in the user half; faults are fixed up.
    let r = unsafe { user_load_u32_asm(addr) };
    if r.fault != 0 {
        Err(Error::FAULT)
    } else {
        Ok(r.value as u32)
    }
}

/// Copies a user byte string of at most `max` bytes into a kernel vector.
pub fn copy_vec_from_user(addr: usize, len: usize, max: usize) -> KResult<alloc::vec::Vec<u8>> {
    if len > max {
        return Err(Error::INVALID);
    }
    check_range(addr, len)?;
    let mut v = alloc::vec::Vec::new();
    v.try_reserve_exact(len).map_err(|_| Error::NO_MEMORY)?;
    v.resize(len, 0);
    copy_from_user(&mut v, addr)?;
    Ok(v)
}

crate::ktest!(
    fn pan_blocks_kernel_access_to_user_memory() {
        use crate::mm::{AddressSpace, MapFlags, PAGE_SIZE, VirtAddr, frame::PhysPages, vm};
        if !PAN.load(Ordering::Relaxed) {
            crate::kprint!("  no PAN on this CPU, skipped\n");
            return;
        }
        let mut asp = AddressSpace::new().expect("address space");
        let page = PhysPages::zeroed(1).expect("frame");
        let va = 0x4000_0000usize;
        asp.map(
            VirtAddr::new(va),
            page.pa(),
            PAGE_SIZE,
            MapFlags::RW | MapFlags::USER,
        )
        .expect("map");
        let _irq = crate::sync::IrqGuard::new(); // keep our TTBR0 installed
        asp.activate();
        let src = 0x1234_5678u32.to_le_bytes();
        // A privileged store faults (PAN) and the fixup reports it.
        // SAFETY: the store is covered by the fault fixup.
        let raw = unsafe { pan_probe_store_asm(va, 0xdead) };
        // The unprivileged user-access routines are unaffected.
        let ok = copy_to_user(va, &src);
        vm::activate_kernel_only();
        assert_eq!(raw, 1, "kernel wrote user memory with PAN set");
        assert_eq!(ok, Ok(()));
        // SAFETY: our own frame through the direct map.
        let seen = unsafe { (page.as_mut_ptr() as *const u32).read_volatile() };
        assert_eq!(seen, 0x1234_5678);
    }
);
