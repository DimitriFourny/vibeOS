//! vibeOS UEFI loader (`EFI/BOOT/BOOTAA64.EFI`): loads the kernel and the system image from
//! the EFI System Partition, hands the firmware's device tree over with what it learnt patched
//! in, and enters the kernel exactly as QEMU's `-kernel` does (arm64 Linux boot protocol: MMU
//! and D-cache off, `x0` = device tree, at whatever exception level the firmware runs us).
//!
//! Files on the ESP: `\vibeos\kernel` (the flat `kernel.bin` with its `Image` header),
//! `\vibeos\system.img` (the read-only root, passed as the initrd), `\vibeos\cmdline.txt`
//! (optional kernel command line). Everything the firmware knows goes into the device tree
//! (see `vibe_efi::patch`): `bootargs`, the initrd range, a `simple-framebuffer` from GOP, and
//! the UEFI memory map's non-free ranges as `/memreserve/` entries.
//!
//! Messages go to the UEFI console (which EDK2 mirrors on the serial port) until boot
//! services exit; failures print a reason and return to the firmware.

#![no_std]
#![no_main]

extern crate alloc;

mod efi;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::arch::{asm, global_asm};
use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use efi::{BootServices, Guid, Handle, Status, SystemTable};
use vibe_efi::{BootInfo, Framebuffer, ImageHeader, MemDesc, PAGE};

/// `EFI_MEMORY_TYPE` of everything the loader allocates.
const LOADER_DATA: u32 = vibe_efi::mem::LOADER_DATA;

static ST: AtomicPtr<SystemTable> = AtomicPtr::new(ptr::null_mut());
/// Boot services are gone: no console, no allocation.
static EXITED: AtomicBool = AtomicBool::new(false);

fn st() -> &'static SystemTable {
    // SAFETY: set once at entry to the firmware's system table, which outlives the loader.
    unsafe { &*ST.load(Ordering::Relaxed) }
}

fn bs() -> &'static BootServices {
    // SAFETY: boot services are valid until `ExitBootServices`; callers check `EXITED`.
    unsafe { &*st().boot_services }
}

// ---- console --------------------------------------------------------------------------------

fn print(s: &str) {
    if EXITED.load(Ordering::Relaxed) {
        return;
    }
    let out = st().con_out;
    if out.is_null() {
        return;
    }
    let mut buf = [0u16; 128];
    let mut n = 0;
    let flush = |buf: &mut [u16; 128], n: &mut usize| {
        buf[*n] = 0;
        // SAFETY: `out` is the firmware console; the buffer is NUL-terminated UCS-2.
        unsafe { ((*out).output_string)(out, buf.as_ptr()) };
        *n = 0;
    };
    for c in s.chars() {
        if c == '\n' {
            buf[n] = b'\r' as u16;
            n += 1;
        }
        buf[n] = if (c as u32) < 0x10000 {
            c as u16
        } else {
            b'?' as u16
        };
        n += 1;
        if n >= buf.len() - 3 {
            flush(&mut buf, &mut n);
        }
    }
    if n > 0 {
        flush(&mut buf, &mut n);
    }
}

/// Message builder without `core::fmt` (keeps the loader small).
struct Msg(String);

impl Msg {
    fn new(s: &str) -> Msg {
        let mut m = Msg(String::from("vibeOS loader: "));
        m.0.push_str(s);
        m
    }
    fn s(mut self, s: &str) -> Msg {
        self.0.push_str(s);
        self
    }
    fn d(mut self, mut v: u64) -> Msg {
        let mut b = [0u8; 20];
        let mut i = b.len();
        loop {
            i -= 1;
            b[i] = b'0' + (v % 10) as u8;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        self.0
            .push_str(core::str::from_utf8(&b[i..]).unwrap_or("?"));
        self
    }
    fn x(mut self, v: u64) -> Msg {
        const D: &[u8; 16] = b"0123456789abcdef";
        self.0.push_str("0x");
        let digits = (64 - v.leading_zeros()).div_ceil(4).max(1);
        for i in (0..digits).rev() {
            self.0.push(D[((v >> (4 * i)) & 0xf) as usize] as char);
        }
        self
    }
    fn line(mut self) {
        self.0.push('\n');
        print(&self.0);
    }
}

fn fail(what: &str, s: Status) -> Status {
    Msg::new("error: ")
        .s(what)
        .s(" (")
        .s(efi::status_name(s))
        .s(")")
        .line();
    if s == efi::SUCCESS {
        efi::LOAD_ERROR
    } else {
        s
    }
}

// ---- memory ---------------------------------------------------------------------------------

/// Pool allocator over boot services (only until they exit).
struct Pool;

unsafe impl GlobalAlloc for Pool {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        if EXITED.load(Ordering::Relaxed) || l.align() > 4096 {
            return ptr::null_mut();
        }
        // Pool memory is 8-byte aligned; larger alignments over-allocate and keep the pool
        // pointer just below the returned block.
        let extra = if l.align() > 8 { l.align() } else { 0 };
        let mut p: *mut u8 = ptr::null_mut();
        // SAFETY: plain boot-services call with a valid out pointer.
        let s = unsafe { (bs().allocate_pool)(LOADER_DATA, l.size() + extra, &mut p) };
        if s != efi::SUCCESS || p.is_null() {
            return ptr::null_mut();
        }
        if extra == 0 {
            return p;
        }
        let a = (p as usize + extra) & !(l.align() - 1);
        // SAFETY: `a - 8 >= p` (a is at least 8 bytes past p) and inside the allocation.
        unsafe { ((a - 8) as *mut *mut u8).write(p) };
        a as *mut u8
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        if EXITED.load(Ordering::Relaxed) {
            return;
        }
        let base = if l.align() > 8 {
            // SAFETY: written by `alloc` just below the block.
            unsafe { ((p as usize - 8) as *const *mut u8).read() }
        } else {
            p
        };
        // SAFETY: `base` came from AllocatePool.
        unsafe { (bs().free_pool)(base) };
    }
}

#[global_allocator]
static ALLOC: Pool = Pool;

/// Pages from the firmware (`LoaderData`): anywhere, or at `at`.
fn alloc_pages(bytes: u64, at: Option<u64>) -> Result<u64, Status> {
    let pages = bytes.div_ceil(PAGE) as usize;
    let mut addr = at.unwrap_or(0);
    let ty = if at.is_some() {
        efi::ALLOCATE_ADDRESS
    } else {
        efi::ALLOCATE_ANY_PAGES
    };
    // SAFETY: boot-services call with a valid out pointer.
    let s = unsafe { (bs().allocate_pages)(ty, LOADER_DATA, pages, &mut addr) };
    if s == efi::SUCCESS { Ok(addr) } else { Err(s) }
}

/// A raw memory map in `buf`: `(bytes used, map key, descriptor size)`. Allocates only to
/// grow `buf` (then the map is fetched again), so the key is valid when this returns.
fn raw_map(buf: &mut Vec<u8>) -> Result<(usize, usize, usize), Status> {
    loop {
        let mut size = buf.len();
        let (mut key, mut dsize, mut ver) = (0usize, 0usize, 0u32);
        // SAFETY: `buf` is writable for `size` bytes; out pointers are valid.
        let s = unsafe {
            (bs().get_memory_map)(&mut size, buf.as_mut_ptr(), &mut key, &mut dsize, &mut ver)
        };
        if s == efi::BUFFER_TOO_SMALL {
            // Room for the descriptors this allocation itself (and later ones) may add.
            buf.resize(size + 32 * dsize.max(48), 0);
            continue;
        }
        if s != efi::SUCCESS {
            return Err(s);
        }
        if dsize < core::mem::size_of::<efi::MemoryDescriptor>() {
            return Err(efi::LOAD_ERROR);
        }
        return Ok((size, key, dsize));
    }
}

/// The descriptors of a raw map (no allocation).
fn descs(buf: &[u8], size: usize, dsize: usize) -> impl Iterator<Item = MemDesc> + '_ {
    (0..size).step_by(dsize).map(move |off| {
        // SAFETY: inside the map the firmware wrote (`off + dsize <= size <= buf.len()`);
        // descriptors may be unaligned.
        let d: efi::MemoryDescriptor =
            unsafe { ptr::read_unaligned(buf.as_ptr().add(off) as *const _) };
        MemDesc {
            ty: d.ty,
            start: d.physical_start,
            pages: d.number_of_pages,
        }
    })
}

/// The current memory map as descriptors (allocates).
fn memory_map(buf: &mut Vec<u8>) -> Result<Vec<MemDesc>, Status> {
    let (size, _, dsize) = raw_map(buf)?;
    Ok(descs(buf, size, dsize).collect())
}

// ---- files ----------------------------------------------------------------------------------

fn ucs2(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(core::iter::once(0)).collect()
}

struct File(*mut efi::File);

impl File {
    fn open(root: *mut efi::File, path: &str) -> Result<File, Status> {
        let name = ucs2(path);
        let mut f: *mut efi::File = ptr::null_mut();
        // SAFETY: `root` is an open directory; the name is NUL-terminated UCS-2.
        let s = unsafe { ((*root).open)(root, &mut f, name.as_ptr(), efi::FILE_MODE_READ, 0) };
        if s == efi::SUCCESS {
            Ok(File(f))
        } else {
            Err(s)
        }
    }

    fn size(&self) -> Result<u64, Status> {
        // EFI_FILE_INFO: Size, FileSize, ... then the name.
        let mut buf = [0u64; 64];
        let mut n = core::mem::size_of_val(&buf);
        // SAFETY: `buf` is writable for `n` bytes.
        let s = unsafe {
            ((*self.0).get_info)(
                self.0,
                &efi::FILE_INFO_GUID,
                &mut n,
                buf.as_mut_ptr() as *mut u8,
            )
        };
        if s == efi::SUCCESS {
            Ok(buf[1])
        } else {
            Err(s)
        }
    }

    /// Reads exactly `len` bytes into `dst`.
    fn read(&self, dst: *mut u8, len: usize) -> Result<(), Status> {
        let mut done = 0;
        while done < len {
            let mut n = len - done;
            // SAFETY: `dst` is writable for `len` bytes (the caller's buffer).
            let s = unsafe { ((*self.0).read)(self.0, &mut n, dst.add(done)) };
            if s != efi::SUCCESS {
                return Err(s);
            }
            if n == 0 {
                return Err(efi::LOAD_ERROR);
            }
            done += n;
        }
        Ok(())
    }
}

impl Drop for File {
    fn drop(&mut self) {
        // SAFETY: an open file handle.
        unsafe { ((*self.0).close)(self.0) };
    }
}

fn protocol<T>(h: Handle, guid: &Guid) -> Result<*mut T, Status> {
    let mut p: *mut c_void = ptr::null_mut();
    // SAFETY: boot-services call with valid pointers.
    let s = unsafe { (bs().handle_protocol)(h, guid, &mut p) };
    if s == efi::SUCCESS && !p.is_null() {
        Ok(p as *mut T)
    } else {
        Err(if s == efi::SUCCESS { efi::NOT_FOUND } else { s })
    }
}

fn config_table(guid: &Guid) -> Option<*mut c_void> {
    let t = st();
    (0..t.number_of_table_entries).find_map(|i| {
        // SAFETY: the firmware's configuration table has `number_of_table_entries` entries.
        let e = unsafe { &*t.configuration_table.add(i) };
        (e.vendor_guid == *guid).then_some(e.vendor_table)
    })
}

// ---- graphics -------------------------------------------------------------------------------

/// GOP's linear framebuffer, after switching to `res=WxH` if the firmware offers it.
fn framebuffer(bootargs: &str) -> Option<Framebuffer> {
    let mut p: *mut c_void = ptr::null_mut();
    // SAFETY: boot-services call with valid pointers.
    let s = unsafe { (bs().locate_protocol)(&efi::GOP_GUID, ptr::null_mut(), &mut p) };
    if s != efi::SUCCESS || p.is_null() {
        Msg::new("no graphics output (GOP): booting without a firmware framebuffer").line();
        return None;
    }
    let gop = p as *mut efi::Gop;
    // SAFETY: a GOP instance; `mode` and `info` are firmware-owned and valid while it lives.
    unsafe {
        // Every mode the firmware offers (linear 32-bit ones only), then pick one.
        let mut modes = Vec::new();
        for m in 0..(*(*gop).mode).max_mode {
            let mut size = 0usize;
            let mut info: *const efi::GopModeInfo = ptr::null();
            if ((*gop).query_mode)(gop, m, &mut size, &mut info) == efi::SUCCESS
                && !info.is_null()
                && matches!((*info).pixel_format, vibe_efi::gop::BGR_RESERVED_8)
            {
                modes.push((
                    m,
                    (*info).horizontal_resolution,
                    (*info).vertical_resolution,
                ));
            }
        }
        let cur = (*(*gop).mode).mode;
        let wanted = vibe_efi::wanted_res(bootargs);
        match vibe_efi::pick_mode(&modes, cur, wanted) {
            Some(m) if m != cur => {
                let s = ((*gop).set_mode)(gop, m);
                Msg::new("GOP mode ")
                    .d(m as u64)
                    .s(if s == efi::SUCCESS {
                        " set"
                    } else {
                        " refused"
                    })
                    .line();
            }
            _ => {}
        }
        if let Some((w, h)) = wanted {
            let i = &*(*(*gop).mode).info;
            if (i.horizontal_resolution, i.vertical_resolution) != (w, h) {
                Msg::new("GOP offers no ")
                    .d(w as u64)
                    .s("x")
                    .d(h as u64)
                    .s(" mode")
                    .line();
            }
        }
        let mode = &*(*gop).mode;
        let i = &*mode.info;
        let fmt = vibe_efi::gop_format(i.pixel_format, [i.red_mask, i.green_mask, i.blue_mask]);
        let Some(format) = fmt.filter(|_| mode.frame_buffer_base != 0) else {
            Msg::new("GOP has no linear framebuffer (pixel format ")
                .d(i.pixel_format as u64)
                .s(")")
                .line();
            return None;
        };
        let bpp = if format == "r5g6b5" { 2 } else { 4 };
        let fb = Framebuffer {
            base: mode.frame_buffer_base,
            size: mode.frame_buffer_size as u64,
            width: i.horizontal_resolution,
            height: i.vertical_resolution,
            stride: i.pixels_per_scan_line * bpp,
            format,
        };
        Msg::new("GOP framebuffer ")
            .d(fb.width as u64)
            .s("x")
            .d(fb.height as u64)
            .s(" ")
            .s(format)
            .s(" at ")
            .x(fb.base)
            .line();
        Some(fb)
    }
}

// ---- entry ----------------------------------------------------------------------------------

fn counter() -> u64 {
    let v: u64;
    // SAFETY: reads the virtual counter (always accessible at EL1/EL2).
    unsafe { asm!("isb", "mrs {0}, cntvct_el0", out(reg) v, options(nomem, nostack)) };
    v
}

fn counter_hz() -> u64 {
    let v: u64;
    // SAFETY: read-only ID-like register.
    unsafe { asm!("mrs {0}, cntfrq_el0", out(reg) v, options(nomem, nostack)) };
    v.max(1)
}

fn current_el() -> u64 {
    let v: u64;
    // SAFETY: read-only register.
    unsafe { asm!("mrs {0}, CurrentEL", out(reg) v, options(nomem, nostack)) };
    (v >> 2) & 3
}

/// Cleans and invalidates `[addr, addr+len)` to the point of coherency (the kernel starts with
/// its MMU and caches off and must see what we wrote).
fn dcache_flush(addr: u64, len: u64) {
    let ctr: u64;
    // SAFETY: read-only ID register.
    unsafe { asm!("mrs {0}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
    let line = 4u64 << ((ctr >> 16) & 0xf);
    let mut p = addr & !(line - 1);
    while p < addr + len {
        // SAFETY: cache maintenance on identity-mapped RAM we own.
        unsafe { asm!("dc civac, {0}", in(reg) p, options(nostack)) };
        p += line;
    }
    // SAFETY: barrier only.
    unsafe { asm!("dsb sy", options(nostack)) };
}

unsafe extern "C" {
    /// Turns the MMU and D-cache off at the current EL and branches to `entry` with `x0` = DTB.
    fn vibe_efi_jump(dtb: u64, entry: u64) -> !;
}

global_asm!(
    r#"
.section .text.vibe_efi_jump, "ax"
.global vibe_efi_jump
.p2align 2
vibe_efi_jump:
    msr     daifset, #0xf
    mov     x19, x0
    mov     x20, x1
    mrs     x9, CurrentEL
    lsr     x9, x9, #2
    cmp     x9, #2
    b.ne    1f
    mrs     x9, sctlr_el2
    bic     x9, x9, #1              // M: MMU off (we run identity mapped)
    bic     x9, x9, #4              // C: data cache off
    msr     sctlr_el2, x9
    b       2f
1:  mrs     x9, sctlr_el1
    bic     x9, x9, #1
    bic     x9, x9, #4
    msr     sctlr_el1, x9
2:  isb
    ic      iallu
    dsb     sy
    isb
    mov     x0, x19
    mov     x1, xzr
    mov     x2, xzr
    mov     x3, xzr
    br      x20
"#
);

#[unsafe(export_name = "efi_main")]
extern "efiapi" fn efi_main(image: Handle, system_table: *mut SystemTable) -> Status {
    let t0 = counter();
    ST.store(system_table, Ordering::Relaxed);
    match boot(image, t0) {
        Ok(never) => match never {},
        Err(s) => s,
    }
}

enum Never {}

fn boot(image: Handle, t0: u64) -> Result<Never, Status> {
    // The boot manager's 5-minute watchdog would reset a slow boot; the kernel takes over.
    // SAFETY: boot-services call.
    unsafe { (bs().set_watchdog_timer)(0, 0, 0, ptr::null()) };
    let mut vendor = String::new();
    // SAFETY: a NUL-terminated UCS-2 string owned by the firmware.
    unsafe {
        let mut p = st().firmware_vendor;
        while !p.is_null() && *p != 0 && vendor.len() < 64 {
            vendor.push(char::from_u32(*p as u32).unwrap_or('?'));
            p = p.add(1);
        }
    }
    Msg::new("firmware ")
        .s(&vendor)
        .s(" rev ")
        .x(st().firmware_revision as u64)
        .s(", EL")
        .d(current_el())
        .line();

    // The device tree: we never parse ACPI.
    let Some(dtb) = config_table(&efi::DTB_TABLE_GUID) else {
        let acpi = config_table(&efi::ACPI_20_TABLE_GUID).is_some();
        Msg::new("error: the firmware provides no device tree")
            .s(if acpi { " (ACPI only)" } else { "" })
            .s(".\n  vibeOS needs one. QEMU/EDK2: start QEMU with -machine virt,acpi=off (EDK2 then installs QEMU's device tree).")
            .line();
        return Err(efi::UNSUPPORTED);
    };
    // SAFETY: the firmware's DTB: read the header, then `totalsize` bytes.
    let fdt = unsafe {
        let hdr = core::slice::from_raw_parts(dtb as *const u8, vibe_fdt::HEADER_SIZE);
        let total = vibe_fdt::total_size(hdr).map_err(|_| fail("bad device tree header", 0))?;
        core::slice::from_raw_parts(dtb as *const u8, total)
    };
    let mut tree =
        vibe_fdt::tree::Tree::from_blob(fdt).map_err(|_| fail("malformed device tree", 0))?;

    // The volume we were loaded from.
    let li: *mut efi::LoadedImage =
        protocol(image, &efi::LOADED_IMAGE_GUID).map_err(|s| fail("no loaded image", s))?;
    // SAFETY: the firmware's loaded-image protocol for our image.
    let dev = unsafe { (*li).device_handle };
    let sfs: *mut efi::SimpleFileSystem = protocol(dev, &efi::SIMPLE_FILE_SYSTEM_GUID)
        .map_err(|s| fail("the boot device has no file system", s))?;
    let mut root: *mut efi::File = ptr::null_mut();
    // SAFETY: protocol call with a valid out pointer.
    let s = unsafe { ((*sfs).open_volume)(sfs, &mut root) };
    if s != efi::SUCCESS {
        return Err(fail("cannot open the boot volume", s));
    }

    let bootargs = match File::open(root, "\\vibeos\\cmdline.txt") {
        Ok(f) => {
            let n = f.size().unwrap_or(0).min(4096) as usize;
            let mut b = vec![0u8; n];
            f.read(b.as_mut_ptr(), n)
                .map_err(|s| fail("cannot read \\vibeos\\cmdline.txt", s))?;
            vibe_efi::cmdline(&b)
        }
        Err(_) => String::new(),
    };

    let fb = framebuffer(&bootargs);

    // Kernel: header first (it says how much memory the image needs with .bss), then the rest
    // straight into place.
    let kf = File::open(root, "\\vibeos\\kernel").map_err(|s| fail("no \\vibeos\\kernel", s))?;
    let ksize = kf.size().map_err(|s| fail("kernel size", s))?;
    let mut hdr = [0u8; 64];
    kf.read(hdr.as_mut_ptr(), 64)
        .map_err(|s| fail("cannot read the kernel", s))?;
    let mut probe = vec![0u8; (ksize as usize).max(64)];
    probe[..64].copy_from_slice(&hdr);
    let h = ImageHeader::parse(&probe[..])
        .map_err(|_| fail("\\vibeos\\kernel is not an arm64 Image", 0))?;
    drop(probe);
    let mut mapbuf: Vec<u8> = Vec::new();
    let map = memory_map(&mut mapbuf).map_err(|s| fail("memory map", s))?;
    let need = h.text_offset + h.image_size + vibe_efi::EARLY_SLACK;
    let base =
        vibe_efi::place_kernel(&map, need).ok_or_else(|| fail("no room for the kernel", 0))?;
    alloc_pages(need, Some(base)).map_err(|s| fail("cannot allocate the kernel", s))?;
    let kpa = base + h.text_offset;
    // SAFETY: `need` bytes at `base` were just allocated for us (identity mapped).
    unsafe {
        ptr::copy_nonoverlapping(hdr.as_ptr(), kpa as *mut u8, 64);
        ptr::write_bytes((kpa + ksize) as *mut u8, 0, (h.image_size - ksize) as usize);
    }
    kf.read((kpa + 64) as *mut u8, ksize as usize - 64)
        .map_err(|s| fail("cannot read the kernel", s))?;
    drop(kf);

    // System image, page aligned (the kernel maps its files zero-copy).
    let sf =
        File::open(root, "\\vibeos\\system.img").map_err(|s| fail("no \\vibeos\\system.img", s))?;
    let isize = sf.size().map_err(|s| fail("system image size", s))?;
    let ipa =
        alloc_pages(isize.max(1), None).map_err(|s| fail("no memory for the system image", s))?;
    sf.read(ipa as *mut u8, isize as usize)
        .map_err(|s| fail("cannot read the system image", s))?;
    drop(sf);
    // SAFETY: an open directory handle from OpenVolume.
    unsafe { ((*root).close)(root) };
    Msg::new("kernel ")
        .d(ksize / 1024)
        .s(" KiB at ")
        .x(kpa)
        .s(", system image ")
        .d(isize / 1024)
        .s(" KiB at ")
        .x(ipa)
        .s(", bootargs \"")
        .s(&bootargs)
        .s("\"")
        .line();

    let mut info = BootInfo {
        bootargs,
        initrd: Some((ipa, ipa + isize)),
        framebuffer: fb,
        reserved: Vec::new(),
        ram: Vec::new(),
        loader_ticks: t0,
    };
    // The patched tree depends on the memory map, which our own allocations change: patch,
    // re-read the map, and only exit once the reservations in the tree match the final map.
    // Between the last GetMemoryMap and ExitBootServices nothing may allocate (or print).
    let mut dtb_pa = 0u64;
    let mut dtb_cap = 0u64;
    let mut dtb_len = 0u64;
    let mut patched: Vec<(u64, u64)> = Vec::new();
    let mut scratch = [(0u64, 0u64); 128];
    let mut printed = false;
    let mut exits = 0;
    for round in 0.. {
        let (size, key, dsize) = raw_map(&mut mapbuf).map_err(|s| fail("memory map", s))?;
        let n = vibe_efi::reserved_ranges_into(descs(&mapbuf, size, dsize), &mut scratch)
            .ok_or_else(|| fail("too many reserved memory ranges", 0))?;
        if round == 0 || scratch[..n] != patched[..] {
            // After a failed ExitBootServices only GetMemoryMap may be called: no re-patching.
            if round > 8 || exits > 0 {
                return Err(fail("the memory map does not settle", 0));
            }
            let map: Vec<MemDesc> = descs(&mapbuf, size, dsize).collect();
            patched = scratch[..n].to_vec();
            info.reserved = patched.clone();
            info.ram = vibe_efi::ram_ranges(&map);
            vibe_efi::patch(&mut tree, &info);
            let blob = tree.to_blob();
            if blob.len() as u64 > dtb_cap {
                dtb_cap = (blob.len() as u64 + 2 * PAGE).next_multiple_of(PAGE);
                dtb_pa =
                    alloc_pages(dtb_cap, None).map_err(|s| fail("no memory for the DTB", s))?;
            }
            // SAFETY: `dtb_cap >= blob.len()` bytes at `dtb_pa` are ours.
            unsafe { ptr::copy_nonoverlapping(blob.as_ptr(), dtb_pa as *mut u8, blob.len()) };
            dtb_len = blob.len() as u64;
            continue;
        }
        if !printed {
            // Last words: the console may allocate, so print before the final map.
            printed = true;
            let ms = (counter() - t0) * 1000 / counter_hz();
            Msg::new("")
                .d(n as u64)
                .s(" reserved ranges, device tree ")
                .d(dtb_len)
                .s(" bytes at ")
                .x(dtb_pa)
                .s("; starting the kernel after ")
                .d(ms)
                .s(" ms in the loader")
                .line();
            continue;
        }
        // SAFETY: boot-services call; on success only the kernel runs after this.
        let s = unsafe { (bs().exit_boot_services)(image, key) };
        if s == efi::SUCCESS {
            break;
        }
        // The map changed under us (an event fired): the spec allows GetMemoryMap + retry.
        exits += 1;
        if exits > 2 {
            return Err(fail("ExitBootServices", s));
        }
    }
    EXITED.store(true, Ordering::Relaxed);
    dcache_flush(kpa, h.image_size);
    dcache_flush(dtb_pa, dtb_len);
    // SAFETY: the kernel image is in place and cleaned to PoC, the DTB too; boot services
    // are gone, nothing of ours is needed any more.
    unsafe { vibe_efi_jump(dtb_pa, kpa) }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    if let Some(l) = info.location() {
        Msg::new("internal error at ")
            .s(l.file())
            .s(":")
            .d(l.line() as u64)
            .line();
    }
    loop {
        // SAFETY: wait for an event that will not come; nothing else to do.
        unsafe { asm!("wfe", options(nomem, nostack)) };
    }
}
