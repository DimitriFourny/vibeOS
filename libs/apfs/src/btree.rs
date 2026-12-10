//! APFS B-trees and Object Maps (`omap`).
//!
//! Reference: Apple File System Reference, sections "B-Trees" (`btree_node_phys_t`,
//! `btree_info_t`, `btree_info_fixed_t`, `nloc_t`, `kvloc_t`, `kvoff_t`) and "Object Maps"
//! (`omap_phys_t`, `omap_key_t`, `omap_val_t`).

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::obj::{
    OBJECT_TYPE_BTREE, OBJECT_TYPE_BTREE_NODE, OBJECT_TYPE_OMAP, ObjHeader, le16, le32, le64,
};
use crate::{Error, Result};

/// Maximum B-tree depth allowed before returning a cycle/corruption error.
pub const MAX_BTREE_DEPTH: usize = 16;
/// Maximum number of B-tree nodes visited during a single point lookup.
pub const MAX_NODES_PER_LOOKUP: usize = 1024;
/// Maximum number of B-tree nodes visited during a single forward cursor scan.
pub const MAX_NODES_PER_SCAN: usize = 8192;

/// `btree_node_phys_t` header size in bytes (32-byte `obj_phys_t` + 24-byte node header).
pub const BTREE_NODE_HEADER_SIZE: usize = 56;
/// `btree_info_t` trailer size in bytes on root nodes.
pub const BTREE_INFO_SIZE: usize = 40;

/// Root node flag (`BTNODE_ROOT`).
pub const BTNODE_ROOT: u16 = 0x0001;
/// Leaf node flag (`BTNODE_LEAF`).
pub const BTNODE_LEAF: u16 = 0x0002;
/// Fixed-size keys and values flag (`BTNODE_FIXED_KV_SIZE`).
pub const BTNODE_FIXED_KV_SIZE: u16 = 0x0004;
/// Hashed index values flag (`BTNODE_HASHED`).
pub const BTNODE_HASHED: u16 = 0x0008;
/// No object header flag (`BTNODE_NOHEADER`).
pub const BTNODE_NOHEADER: u16 = 0x0010;
/// Invalid offset sentinel (`BTOFF_INVALID`).
pub const BTOFF_INVALID: u16 = 0xFFFF;

/// Object map value flag: entry deleted (`OMAP_VAL_DELETED`).
pub const OMAP_VAL_DELETED: u32 = 0x0000_0001;
/// Object map value flag: encrypted (`OMAP_VAL_ENCRYPTED`).
pub const OMAP_VAL_ENCRYPTED: u32 = 0x0000_0004;
/// Object map value flag: no header (`OMAP_VAL_NOHEADER`).
pub const OMAP_VAL_NOHEADER: u32 = 0x0000_0008;

/// Abstraction for reading checksum-verified physical APFS blocks.
pub trait NodeReader {
    /// APFS container block size in bytes.
    fn block_size(&self) -> usize;

    /// Reads physical block `paddr`, verifies its Fletcher-64 checksum, and returns its header.
    fn read_physical_object(&self, paddr: u64, buf: &mut [u8]) -> Result<ObjHeader>;
}

/// Static B-tree metadata stored in the 40-byte footer of the root node (`btree_info_t`).
///
/// Reference: Apple File System Reference, section "B-Trees".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BTreeInfo {
    /// B-tree flags (`BTREE_*`).
    pub bt_flags: u32,
    /// Node size in bytes (equals container block size).
    pub bt_node_size: u32,
    /// Fixed key size in bytes (0 for variable-size B-trees).
    pub bt_key_size: u32,
    /// Fixed value size in bytes (0 for variable-size B-trees).
    pub bt_val_size: u32,
    /// Longest key observed in the tree.
    pub bt_longest_key: u32,
    /// Longest value observed in the tree.
    pub bt_longest_val: u32,
    /// Total number of keys in the tree.
    pub bt_key_count: u64,
    /// Total number of nodes in the tree.
    pub bt_node_count: u64,
}

impl BTreeInfo {
    fn parse(buf: &[u8]) -> Result<Self> {
        if buf.len() != BTREE_INFO_SIZE {
            return Err(Error::Corrupt("invalid btree_info size"));
        }
        Ok(Self {
            bt_flags: le32(buf, 0),
            bt_node_size: le32(buf, 4),
            bt_key_size: le32(buf, 8),
            bt_val_size: le32(buf, 12),
            bt_longest_key: le32(buf, 16),
            bt_longest_val: le32(buf, 20),
            bt_key_count: le64(buf, 24),
            bt_node_count: le64(buf, 32),
        })
    }
}

/// Parsed B-tree node backed by an owned verified block buffer (`btree_node_phys_t`).
///
/// Reference: Apple File System Reference, section "B-Trees".
#[derive(Clone, Debug)]
pub struct BTreeNode {
    paddr: u64,
    buf: Vec<u8>,
    flags: u16,
    level: u16,
    nkeys: usize,
    toc_start: usize,
    key_area_base: usize,
    val_area_end: usize,
    fixed_key_size: usize,
    fixed_val_size: usize,
    info: Option<BTreeInfo>,
}

impl BTreeNode {
    /// Reads and validates a B-tree node at physical block `paddr`.
    pub fn read<R: NodeReader + ?Sized>(
        reader: &R,
        paddr: u64,
        expect_root: bool,
        fixed_sizes: Option<(usize, usize)>,
    ) -> Result<Self> {
        let bs = reader.block_size();
        if bs < BTREE_NODE_HEADER_SIZE + BTREE_INFO_SIZE {
            return Err(Error::Corrupt("block size too small for B-tree node"));
        }
        let mut buf = vec![0u8; bs];
        let hdr = reader.read_physical_object(paddr, &mut buf)?;
        let otype = hdr.obj_type();
        if expect_root {
            if otype != OBJECT_TYPE_BTREE {
                return Err(Error::Corrupt("expected OBJECT_TYPE_BTREE root"));
            }
        } else if otype != OBJECT_TYPE_BTREE_NODE && otype != OBJECT_TYPE_BTREE {
            return Err(Error::Corrupt("unexpected B-tree node object type"));
        }

        let flags = le16(&buf, 32);
        if flags & BTNODE_NOHEADER != 0 {
            return Err(Error::Unsupported("BTNODE_NOHEADER"));
        }
        let is_root = flags & BTNODE_ROOT != 0;
        if expect_root != is_root {
            return Err(Error::Corrupt("BTNODE_ROOT flag mismatch"));
        }

        let level = le16(&buf, 34);
        let is_leaf = flags & BTNODE_LEAF != 0;
        if is_leaf && level != 0 {
            return Err(Error::Corrupt("leaf B-tree node has non-zero level"));
        }
        if !is_leaf && level == 0 {
            return Err(Error::Corrupt("non-leaf B-tree node has level 0"));
        }

        let nkeys_u32 = le32(&buf, 36);
        let nkeys = usize::try_from(nkeys_u32).map_err(|_| Error::Corrupt("nkeys overflow"))?;
        let toc_off = usize::from(le16(&buf, 40));
        let toc_len = usize::from(le16(&buf, 42));

        let val_area_end = if is_root { bs - BTREE_INFO_SIZE } else { bs };
        let info = if is_root {
            let parsed = BTreeInfo::parse(&buf[bs - BTREE_INFO_SIZE..bs])?;
            if parsed.bt_node_size as usize != bs {
                return Err(Error::Corrupt("bt_node_size mismatch"));
            }
            Some(parsed)
        } else {
            None
        };

        let toc_start = BTREE_NODE_HEADER_SIZE
            .checked_add(toc_off)
            .ok_or(Error::Corrupt("TOC offset overflow"))?;
        let key_area_base = toc_start
            .checked_add(toc_len)
            .ok_or(Error::Corrupt("TOC end overflow"))?;
        if key_area_base > val_area_end {
            return Err(Error::Corrupt("B-tree TOC exceeds node body"));
        }

        let is_fixed = flags & BTNODE_FIXED_KV_SIZE != 0;
        let entry_sz = if is_fixed { 4usize } else { 8usize };
        let needed_toc = nkeys
            .checked_mul(entry_sz)
            .ok_or(Error::Corrupt("TOC size overflow"))?;
        if needed_toc > toc_len {
            return Err(Error::Corrupt("B-tree TOC smaller than nkeys"));
        }

        let (fixed_key_size, fixed_val_size) = if is_fixed {
            if let Some(inf) = info {
                (inf.bt_key_size as usize, inf.bt_val_size as usize)
            } else if let Some((ks, vs)) = fixed_sizes {
                (ks, vs)
            } else {
                return Err(Error::Corrupt("missing fixed KV sizes for non-root node"));
            }
        } else {
            (0, 0)
        };

        if is_fixed && (fixed_key_size == 0 || fixed_val_size == 0 || fixed_key_size > bs || fixed_val_size > bs) {
            return Err(Error::Corrupt("invalid fixed KV sizes"));
        }

        let node = Self {
            paddr,
            buf,
            flags,
            level,
            nkeys,
            toc_start,
            key_area_base,
            val_area_end,
            fixed_key_size,
            fixed_val_size,
            info,
        };
        // Validate every TOC entry slice up front so accessors are guaranteed in-bounds.
        for i in 0..nkeys {
            let _ = node.entry(i)?;
        }
        Ok(node)
    }

    /// Physical block address of this node.
    pub fn paddr(&self) -> u64 {
        self.paddr
    }

    /// Node flags (`BTNODE_*`).
    pub fn flags(&self) -> u16 {
        self.flags
    }

    /// Tree level (`0` for leaf nodes).
    pub fn level(&self) -> u16 {
        self.level
    }

    /// Number of keys in this node.
    pub fn nkeys(&self) -> usize {
        self.nkeys
    }

    /// `btree_info_t` if this is a root node.
    pub fn info(&self) -> Option<BTreeInfo> {
        self.info
    }

    /// Returns `(key_bytes, val_bytes)` for entry `index`.
    pub fn entry(&self, index: usize) -> Result<(&[u8], &[u8])> {
        if index >= self.nkeys {
            return Err(Error::Corrupt("B-tree entry index out of range"));
        }
        let is_fixed = self.flags & BTNODE_FIXED_KV_SIZE != 0;
        let (k_off, k_len, v_off, v_len) = if is_fixed {
            let off = self.toc_start + index * 4;
            let k_off = le16(&self.buf, off);
            let v_off = le16(&self.buf, off + 2);
            let v_len = if self.level == 0 {
                self.fixed_val_size
            } else if self.flags & BTNODE_HASHED != 0 {
                40
            } else {
                8
            };
            (k_off, self.fixed_key_size, v_off, v_len)
        } else {
            let off = self.toc_start + index * 8;
            let k_off = le16(&self.buf, off);
            let k_len = usize::from(le16(&self.buf, off + 2));
            let v_off = le16(&self.buf, off + 4);
            let v_len = usize::from(le16(&self.buf, off + 6));
            (k_off, k_len, v_off, v_len)
        };

        if k_off == BTOFF_INVALID || v_off == BTOFF_INVALID {
            return Err(Error::Corrupt("invalid B-tree offset sentinel"));
        }
        let k_start = self
            .key_area_base
            .checked_add(usize::from(k_off))
            .ok_or(Error::Corrupt("key offset overflow"))?;
        let k_end = k_start
            .checked_add(k_len)
            .ok_or(Error::Corrupt("key end overflow"))?;
        if k_end > self.val_area_end {
            return Err(Error::Corrupt("key extends past value area"));
        }

        let v_start = self
            .val_area_end
            .checked_sub(usize::from(v_off))
            .ok_or(Error::Corrupt("value offset underflow"))?;
        let v_end = v_start
            .checked_add(v_len)
            .ok_or(Error::Corrupt("value end overflow"))?;
        if v_start < self.key_area_base || v_end > self.val_area_end {
            return Err(Error::Corrupt("value out of node bounds"));
        }

        if self.level > 0 {
            let valid_child_val = v_len == 8 || (self.flags & BTNODE_HASHED != 0 && v_len >= 8);
            if !valid_child_val {
                return Err(Error::Corrupt("non-leaf B-tree value has invalid child size"));
            }
        }

        Ok((&self.buf[k_start..k_end], &self.buf[v_start..v_end]))
    }

    /// Reads the child OID (first 8 bytes of value) for a non-leaf entry `index`.
    pub fn child_oid(&self, index: usize) -> Result<u64> {
        if self.level == 0 {
            return Err(Error::Corrupt("leaf node has no children"));
        }
        let (_, val) = self.entry(index)?;
        Ok(le64(val, 0))
    }

    /// Binary search for the largest index `i` with `cmp(key[i]) <= Ordering::Equal`
    /// (i.e. `key[i] <= target`). Returns `None` if `nkeys == 0` or `key[0] > target`.
    pub fn lower_bound_le<F>(&self, mut cmp: F) -> Result<Option<usize>>
    where
        F: FnMut(&[u8]) -> Result<Ordering>,
    {
        if self.nkeys == 0 {
            return Ok(None);
        }
        let mut lo = 0usize;
        let mut hi = self.nkeys;
        let mut best: Option<usize> = None;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (k, _) = self.entry(mid)?;
            match cmp(k)? {
                Ordering::Less | Ordering::Equal => {
                    best = Some(mid);
                    lo = mid + 1;
                }
                Ordering::Greater => {
                    hi = mid;
                }
            }
        }
        Ok(best)
    }

    /// Binary search for the smallest index `i` in `0..=nkeys` with `cmp(key[i]) != Ordering::Less`
    /// (i.e. the first key `>= target`, or `nkeys` if all keys are `< target`).
    pub fn first_ge<F>(&self, mut cmp: F) -> Result<usize>
    where
        F: FnMut(&[u8]) -> Result<Ordering>,
    {
        let mut lo = 0usize;
        let mut hi = self.nkeys;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (k, _) = self.entry(mid)?;
            if cmp(k)? == Ordering::Less {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }
}

/// Object Map physical header (`omap_phys_t`).
///
/// Reference: Apple File System Reference, section "Object Maps".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OmapPhys {
    /// Object map flags (`om_flags`).
    pub om_flags: u32,
    /// Snapshot count (`om_snap_count`).
    pub om_snap_count: u32,
    /// Object type of the omap B-tree (`om_tree_type`).
    pub om_tree_type: u32,
    /// Physical OID of the omap B-tree root (`om_tree_oid`).
    pub om_tree_oid: u64,
    /// Most recent snapshot XID (`om_most_recent_snap`).
    pub om_most_recent_snap: u64,
}

/// Object Map key (`omap_key_t`, 16 bytes).
///
/// Reference: Apple File System Reference, section "Object Maps".
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct OmapKey {
    /// Virtual object ID (`ok_oid`).
    pub ok_oid: u64,
    /// Transaction ID (`ok_xid`).
    pub ok_xid: u64,
}

impl OmapKey {
    /// Parses a 16-byte `omap_key_t`.
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < 16 {
            return Err(Error::Corrupt("omap key too small"));
        }
        Ok(Self { ok_oid: le64(b, 0), ok_xid: le64(b, 8) })
    }
}

/// Object Map value (`omap_val_t`, 16 bytes).
///
/// Reference: Apple File System Reference, section "Object Maps".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OmapVal {
    /// Value flags (`OMAP_VAL_*`).
    pub ov_flags: u32,
    /// Size in bytes of the mapped object (`ov_size`).
    pub ov_size: u32,
    /// Physical block address (`ov_paddr`).
    pub ov_paddr: u64,
}

impl OmapVal {
    /// Parses a 16-byte `omap_val_t`.
    pub fn parse(b: &[u8]) -> Result<Self> {
        if b.len() < 16 {
            return Err(Error::Corrupt("omap value too small"));
        }
        Ok(Self {
            ov_flags: le32(b, 0),
            ov_size: le32(b, 4),
            ov_paddr: le64(b, 8),
        })
    }
}

/// Reader for an APFS Object Map (`omap_phys_t` + its physical B-tree).
#[derive(Clone, Copy, Debug)]
pub struct Omap {
    /// Parsed `omap_phys_t` header.
    pub phys: OmapPhys,
}

impl Omap {
    /// Reads and validates an `omap_phys_t` at physical block `omap_paddr`.
    pub fn open<R: NodeReader + ?Sized>(reader: &R, omap_paddr: u64) -> Result<Self> {
        let bs = reader.block_size();
        if bs < 88 {
            return Err(Error::Corrupt("block too small for omap_phys_t"));
        }
        let mut buf = vec![0u8; bs];
        let hdr = reader.read_physical_object(omap_paddr, &mut buf)?;
        if hdr.obj_type() != OBJECT_TYPE_OMAP {
            return Err(Error::Corrupt("expected OBJECT_TYPE_OMAP"));
        }
        let phys = OmapPhys {
            om_flags: le32(&buf, 32),
            om_snap_count: le32(&buf, 36),
            om_tree_type: le32(&buf, 40),
            om_tree_oid: le64(&buf, 48),
            om_most_recent_snap: le64(&buf, 64),
        };
        if phys.om_tree_oid == 0 {
            return Err(Error::Corrupt("omap tree root oid is zero"));
        }
        Ok(Self { phys })
    }

    /// Resolves `(oid, max_xid)` to its physical [`OmapVal`] (largest `ok_xid <= max_xid`).
    ///
    /// Enforces [`MAX_BTREE_DEPTH`] and detects physical node cycles cleanly.
    pub fn lookup<R: NodeReader + ?Sized>(
        &self,
        reader: &R,
        oid: u64,
        max_xid: u64,
    ) -> Result<OmapVal> {
        let target = OmapKey { ok_oid: oid, ok_xid: max_xid };
        let mut visited: Vec<u64> = Vec::new();
        let mut cur_paddr = self.phys.om_tree_oid;
        let mut expected_root = true;
        let mut fixed_sizes: Option<(usize, usize)> = None;
        let mut prev_level: Option<u16> = None;

        for _depth in 0..MAX_BTREE_DEPTH {
            if visited.len() >= MAX_NODES_PER_LOOKUP || visited.contains(&cur_paddr) {
                return Err(Error::Corrupt("cycle or node limit exceeded in omap B-tree"));
            }
            visited.push(cur_paddr);

            let node = BTreeNode::read(reader, cur_paddr, expected_root, fixed_sizes)?;
            if node.flags() & BTNODE_FIXED_KV_SIZE == 0 {
                return Err(Error::Corrupt("omap B-tree must use BTNODE_FIXED_KV_SIZE"));
            }
            if let Some(inf) = node.info() {
                if inf.bt_key_size != 16 || inf.bt_val_size != 16 {
                    return Err(Error::Corrupt("omap fixed KV sizes must be 16/16"));
                }
                fixed_sizes = Some((16, 16));
            }
            if let Some(pl) = prev_level
                && node.level() + 1 != pl
            {
                return Err(Error::Corrupt("omap B-tree level did not decrease by 1"));
            }
            prev_level = Some(node.level());

            let idx = node
                .lower_bound_le(|k| Ok(OmapKey::parse(k)?.cmp(&target)))?
                .ok_or(Error::NotFound)?;

            if node.level() == 0 {
                let (k_bytes, v_bytes) = node.entry(idx)?;
                let key = OmapKey::parse(k_bytes)?;
                if key.ok_oid != oid || key.ok_xid > max_xid {
                    return Err(Error::NotFound);
                }
                let val = OmapVal::parse(v_bytes)?;
                if val.ov_flags & OMAP_VAL_DELETED != 0 {
                    return Err(Error::NotFound);
                }
                if val.ov_flags & OMAP_VAL_ENCRYPTED != 0 {
                    return Err(Error::Encrypted);
                }
                if val.ov_flags & OMAP_VAL_NOHEADER != 0 {
                    return Err(Error::Unsupported("OMAP_VAL_NOHEADER"));
                }
                return Ok(val);
            }

            cur_paddr = node.child_oid(idx)?;
            expected_root = false;
        }

        Err(Error::Corrupt("omap B-tree depth exceeds maximum"))
    }
}

/// Resolves B-tree node OIDs to physical addresses (either physical or virtual via [`Omap`]).
pub enum TreeResolver<'a> {
    /// Physical B-tree (child OIDs are physical block addresses).
    Physical,
    /// Virtual B-tree (child OIDs are virtual and resolved via `omap` at `xid`).
    Virtual {
        /// Object map for resolving virtual OIDs.
        omap: &'a Omap,
        /// Maximum transaction ID for omap lookups.
        xid: u64,
    },
}

impl<'a> TreeResolver<'a> {
    fn resolve<R: NodeReader + ?Sized>(&self, reader: &R, oid: u64) -> Result<u64> {
        match self {
            TreeResolver::Physical => Ok(oid),
            TreeResolver::Virtual { omap, xid } => {
                let val = omap.lookup(reader, oid, *xid)?;
                if val.ov_size as usize != reader.block_size() {
                    return Err(Error::Corrupt("virtual B-tree node ov_size != block_size"));
                }
                Ok(val.ov_paddr)
            }
        }
    }
}

/// Forward cursor over a B-tree using an explicit root-to-leaf stack (no sibling pointers).
pub struct BTreeCursor<'a, R: NodeReader + ?Sized> {
    reader: &'a R,
    resolver: TreeResolver<'a>,
    stack: Vec<(BTreeNode, usize)>,
    visited: Vec<u64>,
    fixed_sizes: Option<(usize, usize)>,
}

impl<'a, R: NodeReader + ?Sized> BTreeCursor<'a, R> {
    /// Seeks to the first entry with key `>= target` (defined by `cmp(key) -> key.cmp(target)`),
    /// or to the end if all entries are `< target`.
    pub fn seek_ge<F>(
        reader: &'a R,
        resolver: TreeResolver<'a>,
        root_oid: u64,
        mut cmp: F,
    ) -> Result<Self>
    where
        F: FnMut(&[u8]) -> Result<Ordering>,
    {
        let mut cursor = Self {
            reader,
            resolver,
            stack: Vec::new(),
            visited: Vec::new(),
            fixed_sizes: None,
        };

        let mut cur_oid = root_oid;
        let mut expected_root = true;
        let mut prev_level: Option<u16> = None;

        for _depth in 0..MAX_BTREE_DEPTH {
            let paddr = cursor.resolver.resolve(cursor.reader, cur_oid)?;
            if cursor.visited.len() >= MAX_NODES_PER_SCAN || cursor.visited.contains(&paddr) {
                return Err(Error::Corrupt("cycle or scan limit exceeded in B-tree"));
            }
            cursor.visited.push(paddr);

            let node = BTreeNode::read(cursor.reader, paddr, expected_root, cursor.fixed_sizes)?;
            if let Some(inf) = node.info()
                && node.flags() & BTNODE_FIXED_KV_SIZE != 0
            {
                cursor.fixed_sizes = Some((inf.bt_key_size as usize, inf.bt_val_size as usize));
            }
            if let Some(pl) = prev_level
                && node.level() + 1 != pl
            {
                return Err(Error::Corrupt("B-tree level did not decrease by 1"));
            }
            prev_level = Some(node.level());

            if node.nkeys() == 0 {
                if node.level() == 0 {
                    cursor.stack.push((node, 0));
                    cursor.normalize()?;
                    return Ok(cursor);
                }
                return Err(Error::Corrupt("empty non-leaf B-tree node"));
            }

            if node.level() == 0 {
                // Find first index i with key[i] >= target (i.e. cmp(key[i]) != Less).
                let idx = node.first_ge(&mut cmp)?;
                cursor.stack.push((node, idx));
                cursor.normalize()?;
                return Ok(cursor);
            }

            // Internal node: descend into the last child whose separator < target (or 0 if
            // separator[0] >= target), so preceding equal-prefix entries are not skipped.
            let idx = node.first_ge(&mut cmp)?.saturating_sub(1);
            let child_oid = node.child_oid(idx)?;
            cursor.stack.push((node, idx));
            cur_oid = child_oid;
            expected_root = false;
        }

        Err(Error::Corrupt("B-tree depth exceeds maximum"))
    }

    /// Ensures the top of `stack` points to a valid leaf entry (or empties `stack` at EOF).
    fn normalize(&mut self) -> Result<()> {
        loop {
            let Some((node, idx)) = self.stack.last() else {
                return Ok(());
            };
            if *idx < node.nkeys() {
                if node.level() == 0 {
                    return Ok(());
                }
                // Descend leftmost path of child at `idx`.
                let child_oid = node.child_oid(*idx)?;
                let parent_level = node.level();
                if self.stack.len() >= MAX_BTREE_DEPTH {
                    return Err(Error::Corrupt("B-tree depth exceeds maximum"));
                }
                let paddr = self.resolver.resolve(self.reader, child_oid)?;
                if self.visited.len() >= MAX_NODES_PER_SCAN || self.visited.contains(&paddr) {
                    return Err(Error::Corrupt("cycle or scan limit exceeded in B-tree"));
                }
                self.visited.push(paddr);
                let child = BTreeNode::read(self.reader, paddr, false, self.fixed_sizes)?;
                if child.level() + 1 != parent_level {
                    return Err(Error::Corrupt("B-tree level did not decrease by 1"));
                }
                if child.nkeys() == 0 && child.level() > 0 {
                    return Err(Error::Corrupt("empty non-leaf B-tree node"));
                }
                self.stack.push((child, 0));
            } else {
                self.stack.pop();
                if let Some((_, parent_idx)) = self.stack.last_mut() {
                    *parent_idx += 1;
                }
            }
        }
    }

    /// Returns the current `(key, value)` entry if not at end of tree.
    pub fn current(&self) -> Result<Option<(&[u8], &[u8])>> {
        let Some((node, idx)) = self.stack.last() else {
            return Ok(None);
        };
        if node.level() != 0 || *idx >= node.nkeys() {
            return Ok(None);
        }
        Ok(Some(node.entry(*idx)?))
    }

    /// Advances the cursor to the next entry in key order.
    pub fn advance(&mut self) -> Result<()> {
        if let Some((_, idx)) = self.stack.last_mut() {
            *idx += 1;
        }
        self.normalize()
    }
}

/// Performs a point lookup for the largest key `<= target` in a B-tree.
pub fn lookup_le<R: NodeReader + ?Sized, F>(
    reader: &R,
    resolver: &TreeResolver<'_>,
    root_oid: u64,
    mut cmp: F,
) -> Result<Option<(Vec<u8>, Vec<u8>)>>
where
    F: FnMut(&[u8]) -> Result<Ordering>,
{
    let mut visited: Vec<u64> = Vec::new();
    let mut cur_oid = root_oid;
    let mut expected_root = true;
    let mut fixed_sizes: Option<(usize, usize)> = None;
    let mut prev_level: Option<u16> = None;

    for _depth in 0..MAX_BTREE_DEPTH {
        let paddr = resolver.resolve(reader, cur_oid)?;
        if visited.len() >= MAX_NODES_PER_LOOKUP || visited.contains(&paddr) {
            return Err(Error::Corrupt("cycle or node limit exceeded in B-tree"));
        }
        visited.push(paddr);

        let node = BTreeNode::read(reader, paddr, expected_root, fixed_sizes)?;
        if let Some(inf) = node.info()
            && node.flags() & BTNODE_FIXED_KV_SIZE != 0
        {
            fixed_sizes = Some((inf.bt_key_size as usize, inf.bt_val_size as usize));
        }
        if let Some(pl) = prev_level
            && node.level() + 1 != pl
        {
            return Err(Error::Corrupt("B-tree level did not decrease by 1"));
        }
        prev_level = Some(node.level());

        let Some(idx) = node.lower_bound_le(&mut cmp)? else {
            return Ok(None);
        };
        if node.level() == 0 {
            let (k, v) = node.entry(idx)?;
            return Ok(Some((k.to_vec(), v.to_vec())));
        }
        cur_oid = node.child_oid(idx)?;
        expected_root = false;
    }

    Err(Error::Corrupt("B-tree depth exceeds maximum"))
}
