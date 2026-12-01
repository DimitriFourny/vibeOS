//! The pure half of the vibeOS UEFI loader: everything that can be decided without calling the
//! firmware, so it is tested on the host.
//!
//! * [`ImageHeader`] — the arm64 Linux `Image` header of `kernel.bin` (size with `.bss`,
//!   placement rules);
//! * [`reserved_ranges`] — UEFI memory map → physical ranges the kernel must leave alone
//!   (runtime services, ACPI, reserved, ...), merged;
//! * [`place_kernel`] — a 2 MiB aligned address for the kernel plus room for its early
//!   allocator, inside one 1 GiB block (what the kernel's boot page tables can map);
//! * [`cmdline`] — the ESP's `vibeos/cmdline.txt` → `bootargs`;
//! * [`patch`] — the firmware's device tree + what the loader knows → the tree handed to the
//!   kernel (`/chosen` bootargs and initrd, `simple-framebuffer` from GOP, `/memreserve/`).

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

use alloc::string::String;
use alloc::vec::Vec;

use vibe_fdt::DtbError;
use vibe_fdt::tree::{Tree, reg};

#[cfg(test)]
mod tests;

pub const PAGE: u64 = 4096;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// Room the kernel's early (bump) allocator gets right after its image: page tables for the
/// direct map and one byte of frame metadata per page of RAM (16 MiB covers 64 GiB).
pub const EARLY_SLACK: u64 = 16 * MIB;

/// The arm64 Linux `Image` header (first 64 bytes of `kernel.bin`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageHeader {
    /// Bytes from the load address to the end of the image in memory (with `.bss`).
    pub image_size: u64,
    pub text_offset: u64,
    pub flags: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageError {
    TooShort,
    BadMagic,
    /// `image_size` 0 or smaller than the file.
    BadSize,
    BigEndian,
}

impl ImageHeader {
    pub fn parse(img: &[u8]) -> Result<ImageHeader, ImageError> {
        let u64_at = |o: usize| u64::from_le_bytes(img[o..o + 8].try_into().unwrap());
        if img.len() < 64 {
            return Err(ImageError::TooShort);
        }
        if &img[56..60] != b"ARM\x64" {
            return Err(ImageError::BadMagic);
        }
        let h = ImageHeader {
            text_offset: u64_at(8),
            image_size: u64_at(16),
            flags: u64_at(24),
        };
        if h.flags & 1 != 0 {
            return Err(ImageError::BigEndian);
        }
        if h.image_size == 0 || h.image_size < img.len() as u64 {
            return Err(ImageError::BadSize);
        }
        Ok(h)
    }
}

/// UEFI memory types (`EFI_MEMORY_TYPE`).
pub mod mem {
    pub const RESERVED: u32 = 0;
    pub const LOADER_CODE: u32 = 1;
    pub const LOADER_DATA: u32 = 2;
    pub const BOOT_SERVICES_CODE: u32 = 3;
    pub const BOOT_SERVICES_DATA: u32 = 4;
    pub const RUNTIME_SERVICES_CODE: u32 = 5;
    pub const RUNTIME_SERVICES_DATA: u32 = 6;
    pub const CONVENTIONAL: u32 = 7;
    pub const UNUSABLE: u32 = 8;
    pub const ACPI_RECLAIM: u32 = 9;
    pub const ACPI_NVS: u32 = 10;
    pub const MMIO: u32 = 11;
    pub const MMIO_PORT_SPACE: u32 = 12;
    pub const PAL_CODE: u32 = 13;
    pub const PERSISTENT: u32 = 14;
    pub const UNACCEPTED: u32 = 15;
}

/// One memory map entry (the fields of `EFI_MEMORY_DESCRIPTOR` the loader uses).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemDesc {
    pub ty: u32,
    pub start: u64,
    pub pages: u64,
}

impl MemDesc {
    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.pages.saturating_mul(PAGE))
    }

    /// RAM the kernel may use once boot services are gone.
    pub fn is_free_after_exit(&self) -> bool {
        matches!(
            self.ty,
            mem::LOADER_CODE
                | mem::LOADER_DATA
                | mem::BOOT_SERVICES_CODE
                | mem::BOOT_SERVICES_DATA
                | mem::CONVENTIONAL
        )
    }

    /// Memory that must stay untouched (firmware runtime, ACPI tables and NVS, reserved,
    /// unusable...). MMIO ranges are not RAM and are left to the device tree.
    pub fn must_reserve(&self) -> bool {
        !self.is_free_after_exit() && !matches!(self.ty, mem::MMIO | mem::MMIO_PORT_SPACE)
    }
}

/// Sorted, merged `[start, end)` ranges of everything [`MemDesc::must_reserve`] says.
pub fn reserved_ranges(map: &[MemDesc]) -> Vec<(u64, u64)> {
    let mut v: Vec<(u64, u64)> = map
        .iter()
        .filter(|d| d.must_reserve() && d.pages > 0)
        .map(|d| (d.start, d.end()))
        .collect();
    merge(&mut v);
    v
}

/// [`reserved_ranges`] without allocating (between the last `GetMemoryMap` and
/// `ExitBootServices` nothing may allocate): into `out`, returns how many, or `None` if
/// `out` is too small.
pub fn reserved_ranges_into(
    map: impl Iterator<Item = MemDesc>,
    out: &mut [(u64, u64)],
) -> Option<usize> {
    let mut n = 0;
    for d in map.filter(|d| d.must_reserve() && d.pages > 0) {
        *out.get_mut(n)? = (d.start, d.end());
        n += 1;
    }
    let v = &mut out[..n];
    v.sort_unstable();
    let mut k = 0;
    for i in 0..n {
        if k > 0 && v[i].0 <= v[k - 1].1 {
            v[k - 1].1 = v[k - 1].1.max(v[i].1);
        } else {
            v[k] = v[i];
            k += 1;
        }
    }
    Some(k)
}

/// Sorted, merged ranges of RAM (everything except MMIO), for a tree without memory nodes.
pub fn ram_ranges(map: &[MemDesc]) -> Vec<(u64, u64)> {
    let mut v: Vec<(u64, u64)> = map
        .iter()
        .filter(|d| !matches!(d.ty, mem::MMIO | mem::MMIO_PORT_SPACE) && d.pages > 0)
        .map(|d| (d.start, d.end()))
        .collect();
    merge(&mut v);
    v
}

fn merge(v: &mut Vec<(u64, u64)>) {
    v.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(v.len());
    for &(s, e) in v.iter() {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    *v = out;
}

/// Lowest address where `size` bytes (2 MiB aligned start) fit in one free region of the map
/// without crossing a 1 GiB boundary (the kernel's boot page tables map the kernel's 1 GiB
/// block only, and its early allocator works inside it).
pub fn place_kernel(map: &[MemDesc], size: u64) -> Option<u64> {
    const ALIGN: u64 = 2 * MIB;
    let mut free: Vec<(u64, u64)> = map
        .iter()
        .filter(|d| d.ty == mem::CONVENTIONAL)
        .map(|d| (d.start, d.end()))
        .collect();
    merge(&mut free);
    for (s, e) in free {
        let mut a = s.checked_add(ALIGN - 1)? & !(ALIGN - 1);
        while a.checked_add(size)? <= e {
            let last = a + size - 1;
            if a / GIB == last / GIB {
                return Some(a);
            }
            // Next 1 GiB block.
            a = (a / GIB + 1) * GIB;
        }
    }
    None
}

/// `bootargs` from the ESP's command-line file: `#` comments and blank lines dropped, lines
/// joined with spaces, whitespace collapsed. Non-UTF-8 bytes are skipped.
pub fn cmdline(file: &[u8]) -> String {
    let text = String::from_utf8_lossy(file);
    let mut out = String::new();
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("");
        for w in line.split_whitespace() {
            if w.contains('\u{fffd}') {
                continue;
            }
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(w);
        }
    }
    out
}

/// `res=WxH` in a command line.
pub fn wanted_res(bootargs: &str) -> Option<(u32, u32)> {
    let v = bootargs
        .split_whitespace()
        .find_map(|t| t.strip_prefix("res="))?;
    let (w, h) = v.split_once(['x', 'X'])?;
    Some((w.parse().ok()?, h.parse().ok()?))
}

/// The largest screen the loader picks on its own (the desktop's comfortable maximum).
pub const AUTO_MAX: (u32, u32) = (1920, 1200);

/// Which GOP mode to use, from `(mode number, width, height)` of the usable modes: exactly
/// `wanted` (`res=WxH`) if offered; else the largest within [`AUTO_MAX`] (firmware defaults
/// are conservative: EDK2 starts ramfb at 800x600); else the current one (`None` = keep).
pub fn pick_mode(
    modes: &[(u32, u32, u32)],
    current: u32,
    wanted: Option<(u32, u32)>,
) -> Option<u32> {
    if let Some((w, h)) = wanted
        && let Some(m) = modes.iter().find(|m| (m.1, m.2) == (w, h))
    {
        return Some(m.0);
    }
    modes
        .iter()
        .filter(|m| m.1 <= AUTO_MAX.0 && m.2 <= AUTO_MAX.1)
        .max_by_key(|m| (m.1 as u64 * m.2 as u64, m.1, m.0 == current))
        .map(|m| m.0)
        .or(Some(current))
}

/// A linear framebuffer from GOP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Framebuffer {
    pub base: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    /// `simple-framebuffer` format name (`x8r8g8b8`, `x8b8g8r8`).
    pub format: &'static str,
}

/// GOP pixel formats (`EFI_GRAPHICS_PIXEL_FORMAT`).
pub mod gop {
    pub const RGB_RESERVED_8: u32 = 0;
    pub const BGR_RESERVED_8: u32 = 1;
    pub const BIT_MASK: u32 = 2;
    pub const BLT_ONLY: u32 = 3;
}

/// The `simple-framebuffer` format of a GOP mode (`None`: no linear framebuffer, or a layout
/// simplefb cannot describe). Masks are `[red, green, blue]` for `BIT_MASK`.
pub fn gop_format(pixel_format: u32, masks: [u32; 3]) -> Option<&'static str> {
    match pixel_format {
        // Memory B, G, R, X: a little-endian 0xXXRRGGBB.
        gop::BGR_RESERVED_8 => Some("x8r8g8b8"),
        gop::RGB_RESERVED_8 => Some("x8b8g8r8"),
        gop::BIT_MASK => match masks {
            [0x00ff_0000, 0x0000_ff00, 0x0000_00ff] => Some("x8r8g8b8"),
            [0x0000_00ff, 0x0000_ff00, 0x00ff_0000] => Some("x8b8g8r8"),
            [0xf800, 0x07e0, 0x001f] => Some("r5g6b5"),
            _ => None,
        },
        _ => None,
    }
}

/// What the loader hands the kernel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BootInfo {
    pub bootargs: String,
    /// System image `[start, end)`.
    pub initrd: Option<(u64, u64)>,
    pub framebuffer: Option<Framebuffer>,
    /// From the UEFI memory map ([`reserved_ranges`]).
    pub reserved: Vec<(u64, u64)>,
    /// RAM from the memory map, used only if the tree has no memory node.
    pub ram: Vec<(u64, u64)>,
    /// Counter value (`CNTVCT_EL0`) when the loader started (`/chosen/vibeos,loader-ticks`).
    pub loader_ticks: u64,
}

/// Applies `info` to the firmware's tree (see the module docs). Existing `/chosen` initrd,
/// bootargs and `simple-framebuffer` nodes are replaced: the loader's are the truth.
pub fn patch(tree: &mut Tree, info: &BootInfo) {
    let (ac, sc) = tree.root.child_cells();
    let has_memory = tree.root.children.iter().any(|n| {
        n.prop("device_type")
            .is_some_and(|v| v.split(|&c| c == 0).next() == Some(b"memory".as_slice()))
    });
    if !has_memory && !info.ram.is_empty() {
        let base = info.ram[0].0;
        let mut name = String::from("memory@");
        push_hex(&mut name, base);
        let m = tree.root.child_or_insert(&name);
        m.set_str("device_type", "memory");
        let regs: Vec<(u64, u64)> = info.ram.iter().map(|&(s, e)| (s, e - s)).collect();
        m.set_prop("reg", &reg(ac, sc, &regs));
    }
    let ch = tree.ensure("/chosen");
    ch.remove_children("framebuffer");
    // A `reg` below /chosen is read with /chosen's cells: make them the root's.
    ch.set_u32("#address-cells", ac);
    ch.set_u32("#size-cells", sc);
    ch.set_prop("ranges", &[]);
    ch.set_str("bootargs", &info.bootargs);
    match info.initrd {
        Some((s, e)) => {
            ch.set_u64("linux,initrd-start", s);
            ch.set_u64("linux,initrd-end", e);
        }
        None => {
            ch.remove_prop("linux,initrd-start");
            ch.remove_prop("linux,initrd-end");
        }
    }
    ch.set_u64("vibeos,loader-ticks", info.loader_ticks);
    if let Some(fb) = info.framebuffer {
        let mut name = String::from("framebuffer@");
        push_hex(&mut name, fb.base);
        let n = ch.child_or_insert(&name);
        n.set_str("compatible", "simple-framebuffer");
        n.set_prop("reg", &reg(ac, sc, &[(fb.base, fb.size)]));
        n.set_u32("width", fb.width);
        n.set_u32("height", fb.height);
        n.set_u32("stride", fb.stride);
        n.set_str("format", fb.format);
        n.set_str("status", "okay");
    }
    for &(s, e) in &info.reserved {
        let r = (s, e - s);
        if !tree.reservations.contains(&r) {
            tree.reservations.push(r);
        }
    }
}

/// Parses, patches and serialises: the blob the kernel receives.
pub fn patch_blob(dtb: &[u8], info: &BootInfo) -> Result<Vec<u8>, DtbError> {
    let mut t = Tree::from_blob(dtb)?;
    patch(&mut t, info);
    Ok(t.to_blob())
}

fn push_hex(s: &mut String, v: u64) {
    const D: &[u8; 16] = b"0123456789abcdef";
    let digits = (64 - v.leading_zeros()).div_ceil(4).max(1);
    for i in (0..digits).rev() {
        s.push(D[((v >> (4 * i)) & 0xf) as usize] as char);
    }
}
