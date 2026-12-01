//! Static ELF64 (AArch64, `ET_EXEC`) loader.
//!
//! Every `PT_LOAD` segment is validated (inside the file, inside the user image window, page
//! congruent, no overlap, never writable *and* executable) before anything is mapped.
//! Read-only segments of files that live in physical memory (the system image) are mapped
//! **zero-copy** straight from the file's VMO, so program text is shared by every process
//! running it; writable segments get a private anonymous VMO initialised from the file, with
//! the `.bss` tail left to lazy zero-fill.

use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_abi::{limits, vm as prot};

use super::vm::{MMAP_BASE, Vm};
use crate::arch::mmu::PAGE_SIZE;
use crate::object::vmo::Vmo;
use crate::object::{Error, KResult};

const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const EM_AARCH64: u16 = 183;
const ET_EXEC: u16 = 2;
const MAX_PHDRS: usize = 32;

/// The bytes of an executable plus, when available, a VMO over them for zero-copy mapping.
pub struct Image<'a> {
    pub data: &'a dyn Fn(usize, &mut [u8]) -> KResult<()>,
    pub size: usize,
    pub vmo: Option<Arc<Vmo>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Segment {
    pub vaddr: usize,
    pub offset: usize,
    pub filesz: usize,
    pub memsz: usize,
    pub flags: u32,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Parsed {
    pub entry: usize,
    pub segments: Vec<Segment>,
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().expect("4 bytes"))
}
fn u64_at(b: &[u8], o: usize) -> usize {
    u64::from_le_bytes(b[o..o + 8].try_into().expect("8 bytes")) as usize
}

/// Parses and validates the headers. Pure function of the file contents (unit-tested).
pub fn parse(read: &dyn Fn(usize, &mut [u8]) -> KResult<()>, size: usize) -> KResult<Parsed> {
    let bad = Error::BAD_ELF;
    if size < 64 {
        return Err(bad);
    }
    let mut eh = [0u8; 64];
    read(0, &mut eh)?;
    if &eh[0..4] != b"\x7fELF" || eh[4] != 2 || eh[5] != 1 || eh[6] != 1 {
        return Err(bad);
    }
    if u16_at(&eh, 0x10) != ET_EXEC || u16_at(&eh, 0x12) != EM_AARCH64 {
        return Err(bad);
    }
    let entry = u64_at(&eh, 0x18);
    let phoff = u64_at(&eh, 0x20);
    let phentsize = u16_at(&eh, 0x36) as usize;
    let phnum = u16_at(&eh, 0x38) as usize;
    if phentsize != 56 || phnum == 0 || phnum > MAX_PHDRS {
        return Err(bad);
    }
    let ph_end = phoff
        .checked_add(phnum * phentsize)
        .filter(|&e| e <= size)
        .ok_or(bad)?;
    let mut ph = alloc::vec![0u8; ph_end - phoff];
    read(phoff, &mut ph)?;

    let mut segs: Vec<Segment> = Vec::new();
    for i in 0..phnum {
        let p = &ph[i * phentsize..(i + 1) * phentsize];
        if u32_at(p, 0) != PT_LOAD {
            continue;
        }
        let s = Segment {
            flags: u32_at(p, 4),
            offset: u64_at(p, 8),
            vaddr: u64_at(p, 16),
            filesz: u64_at(p, 32),
            memsz: u64_at(p, 40),
        };
        if s.memsz == 0 {
            continue;
        }
        let file_end = s.offset.checked_add(s.filesz).ok_or(bad)?;
        let mem_end = s.vaddr.checked_add(s.memsz).ok_or(bad)?;
        if s.filesz > s.memsz
            || file_end > size
            || s.vaddr < limits::USER_MIN
            || mem_end > MMAP_BASE
            || s.vaddr % PAGE_SIZE != s.offset % PAGE_SIZE
            || (s.flags & PF_W != 0 && s.flags & PF_X != 0)
        {
            return Err(bad);
        }
        segs.push(s);
    }
    if segs.is_empty() {
        return Err(bad);
    }
    segs.sort_unstable_by_key(|s| s.vaddr);
    for w in segs.windows(2) {
        let a_end = (w[0].vaddr + w[0].memsz).next_multiple_of(PAGE_SIZE);
        if a_end > w[1].vaddr & !(PAGE_SIZE - 1) {
            return Err(bad);
        }
    }
    let in_exec = segs
        .iter()
        .any(|s| s.flags & PF_X != 0 && (s.vaddr..s.vaddr + s.memsz).contains(&entry));
    if !in_exec {
        return Err(bad);
    }
    Ok(Parsed {
        entry,
        segments: segs,
    })
}

fn seg_prot(flags: u32) -> u32 {
    let mut p = 0;
    if flags & (PF_R | PF_X | PF_W) != 0 {
        p |= prot::READ;
    }
    if flags & PF_W != 0 {
        p |= prot::WRITE;
    }
    if flags & PF_X != 0 {
        p |= prot::EXEC;
    }
    p
}

/// Loads `img` into `vm`; returns the entry point.
pub fn load(vm: &Vm, img: &Image) -> KResult<usize> {
    let parsed = parse(img.data, img.size)?;
    let mut need_icache_sync = false;
    for s in &parsed.segments {
        let p = seg_prot(s.flags);
        let page_off = s.vaddr % PAGE_SIZE;
        let va = s.vaddr - page_off;
        let len = (page_off + s.memsz).next_multiple_of(PAGE_SIZE);
        let file_pages_len = (page_off + s.filesz).next_multiple_of(PAGE_SIZE);
        // Segment protections are final: `vm_protect` may only remove rights from them.
        match &img.vmo {
            // Read-only segment fully backed by the file: share the file's pages.
            Some(file) if p & prot::WRITE == 0 && file_pages_len == len => {
                vm.map(
                    file.clone(),
                    s.offset - page_off,
                    len,
                    p,
                    p,
                    Some(va),
                    false,
                )?;
            }
            _ => {
                let vmo = Vmo::new_anon(len)?;
                let mut buf = alloc::vec![0u8; s.filesz.min(64 * 1024)];
                let mut done = 0;
                while done < s.filesz {
                    let n = buf.len().min(s.filesz - done);
                    (img.data)(s.offset + done, &mut buf[..n])?;
                    vmo.write(page_off + done, &buf[..n])?;
                    done += n;
                }
                if p & prot::EXEC != 0 {
                    // Code written through the data side must reach the point of
                    // unification before it is fetched.
                    for i in 0..len / PAGE_SIZE {
                        if let Some(pa) = vmo.page_if_committed(i) {
                            crate::arch::cpu::dcache_clean_pou(pa.to_virt().as_usize(), PAGE_SIZE);
                        }
                    }
                    need_icache_sync = true;
                }
                vm.map(vmo, 0, len, p, p, Some(va), false)?;
            }
        }
    }
    if need_icache_sync {
        crate::arch::cpu::icache_invalidate_all();
    }
    Ok(parsed.entry)
}
