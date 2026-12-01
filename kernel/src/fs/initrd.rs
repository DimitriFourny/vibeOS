//! The system image filesystem (read-only), format in `vibe_abi::image`.
//!
//! The image stays where QEMU loaded it (its pages are reserved from the frame allocator).
//! File data is page-aligned inside the image, so [`Node::vmo`] hands out a physical VMO over
//! the file's own pages: mapping a program's text or a font is zero-copy and shared.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_abi::image::{ALIGN, ENTRY_SIZE, Entry, HEADER_SIZE, Header, MAGIC, VERSION};
use vibe_abi::{DirEntry, fs as vfs, limits};

use super::{FileSystem, Node, dirent};
use crate::arch::mmu::{MapFlags, PAGE_SIZE};
use crate::mm::PhysAddr;
use crate::object::vmo::Vmo;
use crate::object::{Error, KResult};
use crate::sync::SpinLock;

struct INode {
    name: String,
    dir: bool,
    data_off: usize,
    size: usize,
    children: Vec<usize>,
    vmo: SpinLock<Option<Arc<Vmo>>>,
}

struct Image {
    bytes: &'static [u8],
    /// Physical address of `bytes[0]` (page aligned) if file VMOs can be zero-copy.
    phys: Option<PhysAddr>,
    nodes: Vec<INode>,
}

pub struct InitrdFs {
    img: Arc<Image>,
}

struct InitrdNode {
    img: Arc<Image>,
    idx: usize,
}

fn rd<T: Copy + Default>(b: &[u8], off: usize) -> Option<T> {
    let sz = core::mem::size_of::<T>();
    let src = b.get(off..off.checked_add(sz)?)?;
    let mut v = T::default();
    // SAFETY: `T` is one of the image's repr(C) integer structs (any bit pattern is valid) and
    // `src` holds exactly `size_of::<T>()` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), &mut v as *mut T as *mut u8, sz);
    }
    Some(v)
}

fn new_node(name: &str, dir: bool) -> INode {
    INode {
        name: String::from(name),
        dir,
        data_off: 0,
        size: 0,
        children: Vec::new(),
        vmo: SpinLock::new(None),
    }
}

/// Parses and validates an image; returns its node tree (node 0 = root).
fn parse(b: &[u8]) -> Result<Vec<INode>, &'static str> {
    let h: Header = rd(b, 0).ok_or("truncated header")?;
    if h.magic != MAGIC {
        return Err("bad magic");
    }
    if h.version != VERSION {
        return Err("unsupported version");
    }
    if h.total_size as usize > b.len() {
        return Err("image truncated");
    }
    let total = h.total_size as usize;
    let count = h.entry_count as usize;
    let ents_end = (h.entries_off as usize)
        .checked_add(count.checked_mul(ENTRY_SIZE).ok_or("overflow")?)
        .ok_or("overflow")?;
    if (h.entries_off as usize) < HEADER_SIZE || ents_end > total {
        return Err("entry table out of bounds");
    }
    let names_end = (h.names_off as usize)
        .checked_add(h.names_len as usize)
        .ok_or("overflow")?;
    if names_end > total {
        return Err("name table out of bounds");
    }
    let names = &b[h.names_off as usize..names_end];
    let mut nodes = alloc::vec![new_node("", true)];
    for i in 0..count {
        let e: Entry = rd(b, h.entries_off as usize + i * ENTRY_SIZE).ok_or("entry")?;
        let ne = (e.name_off as usize)
            .checked_add(e.name_len as usize)
            .ok_or("overflow")?;
        let path = names
            .get(e.name_off as usize..ne)
            .ok_or("name out of bounds")?;
        let path = core::str::from_utf8(path).map_err(|_| "name not UTF-8")?;
        if path.is_empty() || path.len() > limits::PATH_MAX {
            return Err("bad path length");
        }
        if !e.data_off.is_multiple_of(ALIGN) {
            return Err("file data not page aligned");
        }
        let dend = e.data_off.checked_add(e.size).ok_or("overflow")?;
        if dend as usize > total {
            return Err("file data out of bounds");
        }
        let comps: Vec<&str> = path.split('/').collect();
        let mut cur = 0;
        for (k, c) in comps.iter().enumerate() {
            if c.is_empty() || *c == "." || *c == ".." || c.len() > limits::NAME_MAX {
                return Err("bad path component");
            }
            let last = k + 1 == comps.len();
            let found = nodes[cur]
                .children
                .iter()
                .copied()
                .find(|&ch| nodes[ch].name == *c);
            match (found, last) {
                (Some(_), true) => return Err("duplicate path"),
                (Some(ch), false) if !nodes[ch].dir => return Err("file used as directory"),
                (Some(ch), false) => cur = ch,
                (None, _) => {
                    let mut n = new_node(c, !last);
                    if last {
                        n.data_off = e.data_off as usize;
                        n.size = e.size as usize;
                    }
                    nodes.push(n);
                    let id = nodes.len() - 1;
                    nodes[cur].children.push(id);
                    cur = id;
                }
            }
        }
    }
    // Deterministic, sorted directory listings.
    for i in 0..nodes.len() {
        let mut ch = core::mem::take(&mut nodes[i].children);
        ch.sort_by(|&a, &b| nodes[a].name.cmp(&nodes[b].name));
        nodes[i].children = ch;
    }
    Ok(nodes)
}

impl InitrdFs {
    /// Builds a filesystem over `bytes`; `phys` (page aligned) enables zero-copy VMOs.
    pub fn new(bytes: &'static [u8], phys: Option<PhysAddr>) -> Result<Arc<Self>, &'static str> {
        let nodes = parse(bytes)?;
        Ok(Arc::new(Self {
            img: Arc::new(Image { bytes, phys, nodes }),
        }))
    }

    /// The image QEMU loaded (`/chosen` `linux,initrd-*`), if any.
    pub fn from_boot() -> Result<Option<Arc<Self>>, &'static str> {
        let Some((start, end)) = crate::dtb::get().initrd() else {
            return Ok(None);
        };
        let (start, len) = (start as usize, (end - start) as usize);
        let pa = PhysAddr::new(start);
        let (base, phys) = if pa.is_aligned(PAGE_SIZE) {
            (pa, pa)
        } else {
            // Not page aligned: copy once into owned pages so files can still be mapped.
            let pages = crate::mm::frame::PhysPages::new(len.div_ceil(PAGE_SIZE))
                .ok_or("no memory to realign the image")?;
            // SAFETY: both ranges are direct-mapped RAM; the copy fits in the new pages.
            unsafe {
                core::ptr::copy_nonoverlapping(pa.to_virt().as_ptr::<u8>(), pages.as_mut_ptr(), len)
            };
            crate::warn!("fs: system image at {:#x} not page aligned, copied", start);
            let (p, _) = pages.leak();
            (p, p)
        };
        // SAFETY: the image range is reserved from the frame allocator (or a leaked copy),
        // direct-mapped, and never written or freed.
        let bytes: &'static [u8] =
            unsafe { core::slice::from_raw_parts(base.to_virt().as_ptr::<u8>(), len) };
        // Code is about to be executed from these pages: make sure no stale I-cache lines exist.
        crate::arch::cpu::icache_invalidate_all();
        let fs = Self::new(bytes, Some(phys))?;
        crate::info!(
            "fs: system image at {:#x}, {} KiB, {} entries",
            start,
            len / 1024,
            fs.img.nodes.len() - 1
        );
        Ok(Some(fs))
    }
}

impl FileSystem for InitrdFs {
    fn root(&self) -> Arc<dyn Node> {
        Arc::new(InitrdNode {
            img: self.img.clone(),
            idx: 0,
        })
    }
    fn name(&self) -> &str {
        "system image"
    }
    fn read_only(&self) -> bool {
        true
    }

    fn statfs(&self) -> KResult<vibe_abi::StatFs> {
        let blocks = self.img.bytes.len().div_ceil(PAGE_SIZE) as u64;
        let mut s = vibe_abi::StatFs {
            block_size: PAGE_SIZE as u32,
            flags: vfs::FLAG_READ_ONLY,
            total_blocks: blocks,
            ..Default::default()
        };
        super::put_name(&mut s.name, "system image");
        Ok(s)
    }
}

impl InitrdNode {
    fn n(&self) -> &INode {
        &self.img.nodes[self.idx]
    }
}

impl Node for InitrdNode {
    fn kind(&self) -> u32 {
        if self.n().dir {
            vfs::KIND_DIR
        } else {
            vfs::KIND_FILE
        }
    }

    fn size(&self) -> u64 {
        if self.n().dir {
            self.n().children.len() as u64
        } else {
            self.n().size as u64
        }
    }

    fn lookup(&self, name: &str) -> KResult<Arc<dyn Node>> {
        let n = self.n();
        if !n.dir {
            return Err(Error::NOT_DIR);
        }
        let idx = n
            .children
            .iter()
            .copied()
            .find(|&c| self.img.nodes[c].name == name)
            .ok_or(Error::NOT_FOUND)?;
        Ok(Arc::new(InitrdNode {
            img: self.img.clone(),
            idx,
        }))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<usize> {
        let n = self.n();
        if n.dir {
            return Err(Error::IS_DIR);
        }
        if offset >= n.size as u64 {
            return Ok(0);
        }
        let off = offset as usize;
        let len = buf.len().min(n.size - off);
        let src = &self.img.bytes[n.data_off + off..n.data_off + off + len];
        buf[..len].copy_from_slice(src);
        Ok(len)
    }

    fn ino(&self) -> u64 {
        self.idx as u64 + 1
    }

    /// The cookie is the index of the next child (names are sorted).
    fn readdir(&self, cookie: u64, out: &mut [DirEntry]) -> KResult<(usize, u64)> {
        let n = self.n();
        if !n.dir {
            return Err(Error::NOT_DIR);
        }
        let start = (cookie as usize).min(n.children.len());
        let mut k = 0;
        for &c in n.children[start..].iter().take(out.len()) {
            let ch = &self.img.nodes[c];
            out[k] = if ch.dir {
                dirent(&ch.name, vfs::KIND_DIR, ch.children.len() as u64, 0)
            } else {
                dirent(&ch.name, vfs::KIND_FILE, ch.size as u64, 0)
            };
            k += 1;
        }
        Ok((k, (start + k) as u64))
    }

    fn zero_copy(&self) -> bool {
        self.img.phys.is_some()
    }

    fn vmo(&self) -> KResult<Arc<Vmo>> {
        let n = self.n();
        if n.dir {
            return Err(Error::IS_DIR);
        }
        if n.size == 0 {
            return Err(Error::INVALID);
        }
        let mut cached = n.vmo.lock();
        if let Some(v) = cached.as_ref() {
            return Ok(v.clone());
        }
        let v = match self.img.phys {
            Some(base) => Vmo::new_physical(base.add(n.data_off), n.size, MapFlags::READ),
            None => {
                let v = Vmo::new_anon(n.size)?;
                v.write(0, &self.img.bytes[n.data_off..n.data_off + n.size])?;
                v
            }
        };
        *cached = Some(v.clone());
        Ok(v)
    }
}

/// Packs `files` into an image (kernel self-tests use it to exercise the parser).
pub fn pack_for_test(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut names = Vec::new();
    let mut ents = Vec::new();
    let table_off = PAGE_SIZE;
    let names_off = table_off + files.len() * ENTRY_SIZE;
    let names_len: usize = files.iter().map(|f| f.0.len()).sum();
    let mut data_off = (names_off + names_len).next_multiple_of(PAGE_SIZE);
    let mut data = Vec::new();
    for (name, content) in files {
        ents.push(Entry {
            name_off: names.len() as u32,
            name_len: name.len() as u32,
            data_off: data_off as u64,
            size: content.len() as u64,
            _reserved: 0,
        });
        names.extend_from_slice(name.as_bytes());
        data.push((data_off, *content));
        data_off = (data_off + content.len()).next_multiple_of(PAGE_SIZE);
    }
    let total = data_off;
    let mut out = alloc::vec![0u8; total];
    let h = Header {
        magic: MAGIC,
        version: VERSION,
        entry_count: files.len() as u32,
        total_size: total as u64,
        entries_off: table_off as u64,
        names_off: names_off as u64,
        names_len: names_len as u64,
    };
    let put = |out: &mut Vec<u8>, off: usize, bytes: &[u8]| {
        out[off..off + bytes.len()].copy_from_slice(bytes)
    };
    // SAFETY: plain repr(C) integer structs viewed as bytes.
    let hb = unsafe { core::slice::from_raw_parts(&h as *const Header as *const u8, HEADER_SIZE) };
    put(&mut out, 0, hb);
    for (i, e) in ents.iter().enumerate() {
        // SAFETY: as above.
        let eb = unsafe { core::slice::from_raw_parts(e as *const Entry as *const u8, ENTRY_SIZE) };
        put(&mut out, table_off + i * ENTRY_SIZE, eb);
    }
    put(&mut out, names_off, &names);
    for (off, content) in data {
        put(&mut out, off, content);
    }
    out
}

/// Parses an image held in a heap buffer (tests). Leaks the buffer.
pub fn mount_test_image(bytes: Vec<u8>) -> Result<Arc<InitrdFs>, &'static str> {
    let leaked: &'static [u8] = alloc::boxed::Box::leak(bytes.into_boxed_slice());
    InitrdFs::new(leaked, None)
}

/// Validates an image (tests: garbage must be rejected).
pub fn validate(bytes: &[u8]) -> Result<usize, &'static str> {
    parse(bytes).map(|n| n.len())
}
