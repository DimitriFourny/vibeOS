//! Flattened device tree (DTB): a zero-allocation reader ([`Fdt`], [`Node`]) and, with `alloc`,
//! an editable tree that serialises back to a blob ([`tree::Tree`]).
//!
//! Shared by the kernel (which reads the boot device tree), the UEFI loader (which patches the
//! firmware's tree before handing it to the kernel) and host tests. Pure code, no dependencies.
//! Everything is bounds-checked and **total**: a malformed or hostile blob ends iteration or
//! yields an error, never a panic.
//!
//! Typical reader use:
//! ```ignore
//! for node in fdt.find_compatible("virtio,mmio") {
//!     let (pa, len) = node.reg().next().unwrap();
//!     let irq = node.interrupts().next().unwrap(); // IrqSpec { intid, trigger }
//! }
//! ```
//! `reg` addresses are as written in the node (parent bus `ranges` are not applied — all QEMU
//! `virt` devices sit on the root bus with identity mapping).

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

#[cfg(test)]
mod tests;
pub mod tree;

pub const FDT_MAGIC: u32 = 0xd00d_feed;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;
const FDT_END: u32 = 9;
/// Header size of a version 17 blob.
pub const HEADER_SIZE: usize = 40;
/// Deepest node nesting the reader follows (deeper subtrees end iteration).
pub const MAX_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DtbError {
    BadMagic,
    Truncated,
    BadVersion,
    /// The structure block is not a well-formed tree (tree editing only).
    BadStructure,
    /// Nesting deeper than [`MAX_DEPTH`] (tree editing only).
    TooDeep,
}

/// A parsed device tree blob.
#[derive(Clone, Copy)]
pub struct Fdt<'d> {
    data: &'d [u8],
    structs: (usize, usize),
    strings: (usize, usize),
    rsvmap: usize,
    boot_cpuid: u32,
}

#[inline]
fn be32(d: &[u8], off: usize) -> Option<u32> {
    d.get(off..off.checked_add(4)?)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline]
fn be64(d: &[u8], off: usize) -> Option<u64> {
    Some(((be32(d, off)? as u64) << 32) | be32(d, off.checked_add(4)?)? as u64)
}

fn cstr(d: &[u8], off: usize) -> Option<&str> {
    let rest = d.get(off..)?;
    let end = rest.iter().position(|&c| c == 0)?;
    core::str::from_utf8(&rest[..end]).ok()
}

/// Reads a big-endian value made of `cells` 32-bit cells (0, 1 or 2).
fn read_cells(d: &[u8], off: usize, cells: u32) -> Option<u64> {
    match cells {
        0 => Some(0),
        1 => be32(d, off).map(|v| v as u64),
        2 => be64(d, off),
        _ => None,
    }
}

/// `totalsize` from a blob header (for callers that only have a pointer to the start).
pub fn total_size(header: &[u8]) -> Result<usize, DtbError> {
    if be32(header, 0) != Some(FDT_MAGIC) {
        return Err(DtbError::BadMagic);
    }
    be32(header, 4)
        .map(|v| v as usize)
        .ok_or(DtbError::Truncated)
}

impl<'d> Fdt<'d> {
    /// Validates the header of `data` (which may be longer than the blob's `totalsize`).
    pub fn new(data: &'d [u8]) -> Result<Fdt<'d>, DtbError> {
        let total = total_size(data)?;
        if total < HEADER_SIZE {
            return Err(DtbError::Truncated);
        }
        let data = data.get(..total).ok_or(DtbError::Truncated)?;
        let field = |i: usize| {
            be32(data, 4 * i)
                .map(|v| v as usize)
                .ok_or(DtbError::Truncated)
        };
        let (off_struct, off_strings, rsvmap) = (field(2)?, field(3)?, field(4)?);
        let version = field(5)?;
        let boot_cpuid = field(7)? as u32;
        let (size_strings, size_struct) = (field(8)?, field(9)?);
        if version < 17 {
            return Err(DtbError::BadVersion);
        }
        let fits = |off: usize, len: usize| off.checked_add(len).is_some_and(|e| e <= total);
        if !fits(off_struct, size_struct) || !fits(off_strings, size_strings) || rsvmap > total {
            return Err(DtbError::Truncated);
        }
        Ok(Fdt {
            data,
            structs: (off_struct, off_struct + size_struct),
            strings: (off_strings, off_strings + size_strings),
            rsvmap,
            boot_cpuid,
        })
    }

    pub fn total_size(&self) -> usize {
        self.data.len()
    }

    pub fn as_ptr(&self) -> *const u8 {
        self.data.as_ptr()
    }

    /// The whole blob.
    pub fn bytes(&self) -> &'d [u8] {
        self.data
    }

    pub fn boot_cpuid(&self) -> u32 {
        self.boot_cpuid
    }

    fn st(&self) -> &'d [u8] {
        &self.data[self.structs.0..self.structs.1]
    }

    fn string(&self, off: usize) -> Option<&'d str> {
        cstr(&self.data[self.strings.0..self.strings.1], off)
    }

    /// Depth-first iterator over every node.
    pub fn nodes<'a>(&'a self) -> NodeIter<'a> {
        NodeIter::new(self, 0, 0, (2, 1), None)
    }

    pub fn root<'a>(&'a self) -> Option<Node<'a>> {
        self.nodes().next()
    }

    /// Nodes whose `compatible` list contains `compat`.
    pub fn find_compatible<'a>(&'a self, compat: &'a str) -> impl Iterator<Item = Node<'a>> + 'a {
        self.nodes().filter(move |n| n.is_compatible(compat))
    }

    /// Node by absolute path, e.g. `/chosen` or `/cpus/cpu@0`. A component without `@unit`
    /// matches a node with any unit address.
    pub fn find_path<'a>(&'a self, path: &str) -> Option<Node<'a>> {
        let mut node = self.root()?;
        for comp in path.split('/').filter(|c| !c.is_empty()) {
            node = node.children().find(|c| name_matches(c.name(), comp))?;
        }
        Some(node)
    }

    pub fn find_phandle<'a>(&'a self, phandle: u32) -> Option<Node<'a>> {
        self.nodes().find(|n| {
            n.prop_u32("phandle") == Some(phandle) || n.prop_u32("linux,phandle") == Some(phandle)
        })
    }

    pub fn chosen<'a>(&'a self) -> Option<Node<'a>> {
        self.find_path("/chosen")
    }

    /// Resolves an `/aliases` entry to a path.
    pub fn alias<'a>(&'a self, name: &str) -> Option<&'a str> {
        self.find_path("/aliases")?.prop_str(name)
    }

    /// Kernel command line (`/chosen/bootargs`), empty if absent.
    pub fn bootargs(&self) -> &str {
        self.chosen()
            .and_then(|c| c.prop_str("bootargs"))
            .unwrap_or("")
    }

    /// Initial ramdisk physical range `[start, end)` from `/chosen`.
    pub fn initrd(&self) -> Option<(u64, u64)> {
        let c = self.chosen()?;
        let read = |p: &str| {
            let v = c.prop(p)?;
            match v.len() {
                4 => be32(v, 0).map(|x| x as u64),
                8 => be64(v, 0),
                _ => None,
            }
        };
        let (s, e) = (read("linux,initrd-start")?, read("linux,initrd-end")?);
        (e > s).then_some((s, e))
    }

    /// `(base, size)` of every RAM range (`device_type = "memory"` nodes).
    pub fn memory_regions<'a>(&'a self) -> impl Iterator<Item = (u64, u64)> + 'a {
        self.nodes()
            .filter(|n| n.prop_str("device_type") == Some("memory"))
            .flat_map(|n| n.reg())
    }

    /// `/memreserve/` entries from the header's reservation block.
    pub fn mem_reservations(&self) -> impl Iterator<Item = (u64, u64)> + 'd {
        let data = self.data;
        let mut off = self.rsvmap;
        core::iter::from_fn(move || {
            let addr = be64(data, off)?;
            let size = be64(data, off + 8)?;
            off += 16;
            (addr != 0 || size != 0).then_some((addr, size))
        })
    }

    /// `reg` ranges of the children of `/reserved-memory`.
    pub fn reserved_memory<'a>(&'a self) -> impl Iterator<Item = (u64, u64)> + 'a {
        self.find_path("/reserved-memory")
            .into_iter()
            .flat_map(|n| n.children())
            .flat_map(|c| c.reg())
    }
}

/// `comp` names node `name`: equal, or `comp` has no `@unit` and matches the base name.
pub(crate) fn name_matches(name: &str, comp: &str) -> bool {
    name == comp || (!comp.contains('@') && name.split('@').next() == Some(comp))
}

/// A device tree node. Cheap to copy.
#[derive(Clone, Copy)]
pub struct Node<'a> {
    fdt: &'a Fdt<'a>,
    name: &'a str,
    /// Offset (in the struct block) of the first token after the node name.
    body: usize,
    depth: usize,
    /// `#address-cells` / `#size-cells` of the parent (they describe this node's `reg`).
    parent_cells: (u32, u32),
}

impl<'a> Node<'a> {
    /// Full node name including unit address (`pl011@9000000`); empty for the root.
    pub fn name(&self) -> &'a str {
        self.name
    }

    pub fn depth(&self) -> usize {
        self.depth
    }

    /// `#address-cells`/`#size-cells` that describe this node's `reg`.
    pub fn parent_cells(&self) -> (u32, u32) {
        self.parent_cells
    }

    pub fn props(&self) -> PropIter<'a> {
        PropIter {
            fdt: self.fdt,
            pos: self.body,
        }
    }

    pub fn prop(&self, name: &str) -> Option<&'a [u8]> {
        self.props().find(|p| p.name == name).map(|p| p.value)
    }

    pub fn prop_u32(&self, name: &str) -> Option<u32> {
        be32(self.prop(name)?, 0)
    }

    /// A 64-bit property, or a 32-bit one widened.
    pub fn prop_u64(&self, name: &str) -> Option<u64> {
        let v = self.prop(name)?;
        if v.len() >= 8 {
            be64(v, 0)
        } else {
            be32(v, 0).map(|x| x as u64)
        }
    }

    /// First string of a string(-list) property.
    pub fn prop_str(&self, name: &str) -> Option<&'a str> {
        cstr(self.prop(name)?, 0)
    }

    /// All strings of a string-list property.
    pub fn prop_strs(&self, name: &str) -> impl Iterator<Item = &'a str> + use<'a> {
        self.prop(name)
            .unwrap_or(&[])
            .split(|&c| c == 0)
            .filter(|s| !s.is_empty())
            .filter_map(|s| core::str::from_utf8(s).ok())
    }

    pub fn is_compatible(&self, compat: &str) -> bool {
        self.prop_strs("compatible").any(|c| c == compat)
    }

    /// `#address-cells`/`#size-cells` this node declares for its children.
    pub fn child_cells(&self) -> (u32, u32) {
        (
            self.prop_u32("#address-cells").unwrap_or(2),
            self.prop_u32("#size-cells").unwrap_or(1),
        )
    }

    /// `(address, size)` pairs of the `reg` property.
    pub fn reg(&self) -> impl Iterator<Item = (u64, u64)> + use<'a> {
        let (ac, sc) = self.parent_cells;
        let data = self.prop("reg").unwrap_or(&[]);
        let stride = 4 * (ac as usize + sc as usize);
        let mut off = 0;
        core::iter::from_fn(move || {
            if stride == 0 || ac > 2 || sc > 2 || off + stride > data.len() {
                return None;
            }
            let a = read_cells(data, off, ac)?;
            let s = read_cells(data, off + 4 * ac as usize, sc)?;
            off += stride;
            Some((a, s))
        })
    }

    /// Decoded `interrupts` (assumes a GIC parent with 3 cells, as on every arm64 platform we
    /// target).
    pub fn interrupts(&self) -> impl Iterator<Item = IrqSpec> + use<'a> {
        let data = self.prop("interrupts").unwrap_or(&[]);
        let mut off = 0;
        core::iter::from_fn(move || {
            let kind = be32(data, off)?;
            let num = be32(data, off + 4)?;
            let flags = be32(data, off + 8)?;
            off += 12;
            let intid = match kind {
                0 => num.wrapping_add(32),
                1 => num.wrapping_add(16),
                _ => num,
            };
            let trigger = if flags & 0x3 != 0 {
                Trigger::Edge
            } else {
                Trigger::Level
            };
            Some(IrqSpec { intid, trigger })
        })
    }

    /// Direct children.
    pub fn children(&self) -> NodeIter<'a> {
        NodeIter::new(
            self.fdt,
            self.body,
            self.depth + 1,
            self.child_cells(),
            Some(self.depth + 1),
        )
    }

    pub fn phandle(&self) -> Option<u32> {
        self.prop_u32("phandle")
    }
}

impl core::fmt::Debug for Node<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Node({})", self.name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Level,
    Edge,
}

/// One decoded interrupt: GIC INTID and trigger mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IrqSpec {
    pub intid: u32,
    pub trigger: Trigger,
}

pub struct Prop<'a> {
    pub name: &'a str,
    pub value: &'a [u8],
}

pub struct PropIter<'a> {
    fdt: &'a Fdt<'a>,
    pos: usize,
}

impl<'a> Iterator for PropIter<'a> {
    type Item = Prop<'a>;
    fn next(&mut self) -> Option<Prop<'a>> {
        let st = self.fdt.st();
        loop {
            match be32(st, self.pos)? {
                FDT_NOP => self.pos += 4,
                FDT_PROP => {
                    let len = be32(st, self.pos + 4)? as usize;
                    let nameoff = be32(st, self.pos + 8)? as usize;
                    let start = self.pos + 12;
                    let value = st.get(start..start.checked_add(len)?)?;
                    self.pos = (start + len + 3) & !3;
                    let name = self.fdt.string(nameoff)?;
                    return Some(Prop { name, value });
                }
                _ => return None,
            }
        }
    }
}

/// Depth-first node iterator. With `only_depth`, yields only nodes at that depth and stops when
/// leaving the subtree it started in.
pub struct NodeIter<'a> {
    fdt: &'a Fdt<'a>,
    pos: usize,
    /// Depth of the next BEGIN_NODE encountered.
    depth: usize,
    start_depth: usize,
    only_depth: Option<usize>,
    /// cells[d] = cells declared by the open node at depth d-1 (for nodes at depth d).
    cells: [(u32, u32); MAX_DEPTH + 1],
    done: bool,
}

impl<'a> NodeIter<'a> {
    fn new(
        fdt: &'a Fdt<'a>,
        pos: usize,
        depth: usize,
        cells: (u32, u32),
        only_depth: Option<usize>,
    ) -> Self {
        let mut c = [(2, 1); MAX_DEPTH + 1];
        if depth <= MAX_DEPTH {
            c[depth] = cells;
        }
        Self {
            fdt,
            pos,
            depth,
            start_depth: depth,
            only_depth,
            cells: c,
            done: false,
        }
    }

    fn skip_props(&self, mut pos: usize) -> Option<usize> {
        let st = self.fdt.st();
        loop {
            match be32(st, pos)? {
                FDT_NOP => pos += 4,
                FDT_PROP => {
                    let len = be32(st, pos + 4)? as usize;
                    pos = (pos.checked_add(12 + 3)?.checked_add(len)?) & !3;
                }
                _ => return Some(pos),
            }
        }
    }
}

impl<'a> Iterator for NodeIter<'a> {
    type Item = Node<'a>;
    fn next(&mut self) -> Option<Node<'a>> {
        if self.done {
            return None;
        }
        let st = self.fdt.st();
        loop {
            let pos = match self.skip_props(self.pos) {
                Some(p) => p,
                None => {
                    self.done = true;
                    return None;
                }
            };
            match be32(st, pos) {
                Some(FDT_BEGIN_NODE) => {
                    let name = cstr(st, pos + 4).unwrap_or("");
                    let body = (pos + 4 + name.len() + 1 + 3) & !3;
                    let depth = self.depth;
                    if depth >= MAX_DEPTH {
                        self.done = true;
                        return None;
                    }
                    let node = Node {
                        fdt: self.fdt,
                        name,
                        body,
                        depth,
                        parent_cells: self.cells[depth],
                    };
                    self.cells[depth + 1] = node.child_cells();
                    self.pos = body;
                    self.depth += 1;
                    if self.only_depth.is_none_or(|d| d == depth) {
                        return Some(node);
                    }
                }
                Some(FDT_END_NODE) => {
                    self.pos = pos + 4;
                    if self.depth == 0 || self.depth <= self.start_depth {
                        self.done = true;
                        return None;
                    }
                    self.depth -= 1;
                }
                _ => {
                    // FDT_END or garbage.
                    self.done = true;
                    return None;
                }
            }
        }
    }
}
