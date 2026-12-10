//! On-disk encodings: superblock, bitmap blocks, tree keys and item values.
//! All integers are little-endian. See the crate docs for the overall layout.

use alloc::vec::Vec;

use crate::crc::crc32c;
use crate::node::Key;
use crate::{BS, Error, Kind, MAX_SNAPSHOTS, Result, SNAP_NAME_MAX, SnapshotInfo};

pub(crate) fn get16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
pub(crate) fn get32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
pub(crate) fn get64(b: &[u8], o: usize) -> u64 {
    let mut x = [0u8; 8];
    x.copy_from_slice(&b[o..o + 8]);
    u64::from_le_bytes(x)
}
pub(crate) fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
pub(crate) fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
pub(crate) fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

// ---- geometry --------------------------------------------------------------------------------

/// Superblock slots: blocks 0 and 1. Commit `seq` goes to slot `seq % 2`.
pub(crate) const SB_SLOTS: u64 = 2;
/// Payload bits of one bitmap block (the last 8 bytes are index + CRC).
pub(crate) const BM_BITS: u64 = ((BS - 8) * 8) as u64;
/// Smallest volume: 1 MiB.
pub(crate) const MIN_BLOCKS: u64 = 256;
/// Largest volume: 2^36 blocks = 256 TiB (the in-RAM bitmap costs 32 KiB per GiB).
pub(crate) const MAX_BLOCKS: u64 = 1 << 36;
/// Largest file size (keeps all byte/block arithmetic far from overflow).
pub(crate) const MAX_FILE_SIZE: u64 = 1 << 50;

pub(crate) fn bitmap_blocks(total: u64) -> u64 {
    total.div_ceil(BM_BITS)
}

// ---- superblock ------------------------------------------------------------------------------

pub(crate) const SB_MAGIC: [u8; 8] = *b"VIBEFS\0\x01";
pub(crate) const VERSION: u32 = 1;
/// Volume contains named copy-on-write snapshots pinning older blocks.
pub(crate) const RO_COMPAT_SNAPSHOTS: u32 = 1 << 0;
/// Feature bits this implementation understands. Unknown `incompat` bits refuse the mount,
/// unknown `ro_compat` bits force a read-only mount, unknown `compat` bits are ignored.
pub(crate) const INCOMPAT_KNOWN: u32 = 0;
pub(crate) const RO_COMPAT_KNOWN: u32 = RO_COMPAT_SNAPSHOTS;

pub(crate) const SNAP_TABLE_OFF: usize = 128;
pub(crate) const SNAP_ENTRY_LEN: usize = 72;
const _: () = assert!(SNAP_TABLE_OFF + 8 + MAX_SNAPSHOTS * SNAP_ENTRY_LEN <= BS - 4);

pub(crate) fn valid_snap_name_bytes(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= SNAP_NAME_MAX
        && name != b"."
        && name != b".."
        && name
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SnapEntry {
    pub name_len: u8,
    pub root_level: u8,
    pub root: u64,
    pub nodes: u64,
    pub seq: u64,
    pub created: u64,
    pub name: [u8; SNAP_NAME_MAX],
}

impl SnapEntry {
    pub fn name_bytes(&self) -> &[u8] {
        &self.name[..self.name_len as usize]
    }

    pub fn to_info(self) -> SnapshotInfo {
        SnapshotInfo::new(
            self.name_bytes(),
            self.seq,
            self.created,
            self.root,
            self.nodes,
        )
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Super {
    pub incompat: u32,
    pub ro_compat: u32,
    pub compat: u32,
    pub total: u64,
    pub seq: u64,
    pub root: u64,
    pub root_level: u32,
    /// Tree nodes (bounds copy-on-write space needs).
    pub nodes: u64,
    pub next_ino: u64,
    pub used: u64,
    pub bm_start: [u64; 2],
    pub bm_blocks: u64,
    pub uuid: u64,
    pub format_time: u64,
    pub commit_time: u64,
    pub snaps: Vec<SnapEntry>,
}

impl Super {
    pub fn encode(&self, b: &mut [u8; BS]) {
        b.fill(0);
        b[0..8].copy_from_slice(&SB_MAGIC);
        put32(b, 8, VERSION);
        put32(b, 12, self.incompat);
        put32(b, 16, self.ro_compat);
        put32(b, 20, self.compat);
        put32(b, 24, BS as u32);
        put32(b, 28, self.root_level);
        put64(b, 32, self.total);
        put64(b, 40, self.seq);
        put64(b, 48, self.root);
        put64(b, 56, self.next_ino);
        put64(b, 64, self.used);
        put64(b, 72, self.bm_start[0]);
        put64(b, 80, self.bm_start[1]);
        put64(b, 88, self.bm_blocks);
        put64(b, 96, self.uuid);
        put64(b, 104, self.format_time);
        put64(b, 112, self.commit_time);
        put64(b, 120, self.nodes);
        put32(b, SNAP_TABLE_OFF, self.snaps.len() as u32);
        put32(b, SNAP_TABLE_OFF + 4, 0);
        for (idx, s) in self.snaps.iter().take(MAX_SNAPSHOTS).enumerate() {
            let off = SNAP_TABLE_OFF + 8 + idx * SNAP_ENTRY_LEN;
            b[off] = s.name_len;
            b[off + 1] = s.root_level;
            put16(b, off + 2, 0);
            put32(b, off + 4, 0);
            put64(b, off + 8, s.root);
            put64(b, off + 16, s.nodes);
            put64(b, off + 24, s.seq);
            put64(b, off + 32, s.created);
            b[off + 40..off + 40 + SNAP_NAME_MAX].copy_from_slice(&s.name);
        }
        let c = crc32c(&b[..BS - 4]);
        put32(b, BS - 4, c);
    }

    /// Decodes and checks a superblock; `None` if it is not a valid one (torn, blank, foreign).
    pub fn decode(b: &[u8]) -> Option<Super> {
        if b[0..8] != SB_MAGIC || crc32c(&b[..BS - 4]) != get32(b, BS - 4) {
            return None;
        }
        if get32(b, 8) != VERSION || get32(b, 24) != BS as u32 {
            return None;
        }
        let snap_count = get32(b, SNAP_TABLE_OFF) as usize;
        if snap_count > MAX_SNAPSHOTS || get32(b, SNAP_TABLE_OFF + 4) != 0 {
            return None;
        }
        let mut snaps = Vec::with_capacity(snap_count);
        for idx in 0..snap_count {
            let off = SNAP_TABLE_OFF + 8 + idx * SNAP_ENTRY_LEN;
            let name_len = b[off];
            let root_level = b[off + 1];
            if name_len == 0
                || name_len as usize > SNAP_NAME_MAX
                || get16(b, off + 2) != 0
                || get32(b, off + 4) != 0
            {
                return None;
            }
            let mut name = [0u8; SNAP_NAME_MAX];
            name.copy_from_slice(&b[off + 40..off + 40 + SNAP_NAME_MAX]);
            if name[name_len as usize..].iter().any(|&x| x != 0)
                || !valid_snap_name_bytes(&name[..name_len as usize])
            {
                return None;
            }
            if snaps
                .iter()
                .any(|prev: &SnapEntry| prev.name_bytes() == &name[..name_len as usize])
            {
                return None;
            }
            snaps.push(SnapEntry {
                name_len,
                root_level,
                root: get64(b, off + 8),
                nodes: get64(b, off + 16),
                seq: get64(b, off + 24),
                created: get64(b, off + 32),
                name,
            });
        }
        Some(Super {
            incompat: get32(b, 12),
            ro_compat: get32(b, 16),
            compat: get32(b, 20),
            root_level: get32(b, 28),
            total: get64(b, 32),
            seq: get64(b, 40),
            root: get64(b, 48),
            next_ino: get64(b, 56),
            used: get64(b, 64),
            bm_start: [get64(b, 72), get64(b, 80)],
            bm_blocks: get64(b, 88),
            uuid: get64(b, 96),
            format_time: get64(b, 104),
            commit_time: get64(b, 112),
            nodes: get64(b, 120),
            snaps,
        })
    }

    /// Geometry sanity: everything the mount code indexes with is in range.
    pub fn sane(&self, dev_blocks: u64) -> bool {
        let nbm = bitmap_blocks(self.total);
        let data_start = SB_SLOTS + 2 * nbm;
        let live_ok = self.total >= MIN_BLOCKS
            && self.total <= MAX_BLOCKS
            && self.total <= dev_blocks
            && self.bm_blocks == nbm
            && self.bm_start[0] == SB_SLOTS
            && self.bm_start[1] == SB_SLOTS + nbm
            && self.root >= data_start
            && self.root < self.total
            && (self.root_level as usize) < crate::node::MAX_LEVELS
            && self.used <= self.total
            && self.nodes >= 1
            && self.nodes <= self.used
            && self.seq > 0
            && self.next_ino > crate::ROOT_INO;
        live_ok
            && self.snaps.iter().all(|s| {
                s.root >= data_start
                    && s.root < self.total
                    && (s.root_level as usize) < crate::node::MAX_LEVELS
                    && s.nodes >= 1
                    && s.nodes <= self.used
                    && s.seq > 0
                    && s.seq <= self.seq
            })
    }
}

// ---- tree keys -------------------------------------------------------------------------------

pub(crate) const T_INODE: u64 = 1;
pub(crate) const T_INLINE: u64 = 2;
pub(crate) const T_EXTENT: u64 = 3;
pub(crate) const T_DIRENT: u64 = 4;
pub(crate) const T_ORPHAN: u64 = 5;
pub(crate) const MAX_INO: u64 = (1 << 60) - 1;

pub(crate) fn obj(ino: u64, t: u64) -> u64 {
    (ino << 4) | t
}
pub(crate) fn k_inode(ino: u64) -> Key {
    Key { a: obj(ino, T_INODE), b: 0 }
}
pub(crate) fn k_inline(ino: u64) -> Key {
    Key { a: obj(ino, T_INLINE), b: 0 }
}
pub(crate) fn k_ext(ino: u64, fb: u64) -> Key {
    Key { a: obj(ino, T_EXTENT), b: fb }
}
pub(crate) fn k_dirent(dir: u64, h: u64) -> Key {
    Key { a: obj(dir, T_DIRENT), b: h }
}
pub(crate) fn k_orphan(ino: u64) -> Key {
    Key { a: obj(0, T_ORPHAN), b: ino }
}

/// 48-bit FNV-1a name hash; the dirent key offset is `hash << 16 | collision_index`.
pub(crate) fn name_hash(name: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &c in name {
        h ^= c as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    (h ^ (h >> 48)) & ((1 << 48) - 1)
}

// ---- inode -----------------------------------------------------------------------------------

pub(crate) const INODE_LEN: usize = 64;
pub(crate) const F_INLINE: u32 = 1;
const F_KNOWN: u32 = F_INLINE;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Inode {
    pub kind: u16,
    pub mode: u16,
    /// 1 while a directory entry names it, 0 for an orphan (unlinked but still open).
    pub nlink: u32,
    pub size: u64,
    /// Data blocks referenced by the inode's extents.
    pub blocks: u64,
    pub parent: u64,
    pub crtime: u64,
    pub mtime: u64,
    /// Directories: number of entries.
    pub nentries: u64,
    pub flags: u32,
}

pub(crate) const KIND_FILE: u16 = 1;
pub(crate) const KIND_DIR: u16 = 2;

impl Inode {
    pub fn encode(&self) -> [u8; INODE_LEN] {
        let mut b = [0u8; INODE_LEN];
        put16(&mut b, 0, self.kind);
        put16(&mut b, 2, self.mode);
        put32(&mut b, 4, self.nlink);
        put64(&mut b, 8, self.size);
        put64(&mut b, 16, self.blocks);
        put64(&mut b, 24, self.parent);
        put64(&mut b, 32, self.crtime);
        put64(&mut b, 40, self.mtime);
        put64(&mut b, 48, self.nentries);
        put32(&mut b, 56, self.flags);
        b
    }

    pub fn decode(b: &[u8]) -> Result<Inode> {
        if b.len() != INODE_LEN {
            return Err(Error::Corrupt);
        }
        let i = Inode {
            kind: get16(b, 0),
            mode: get16(b, 2),
            nlink: get32(b, 4),
            size: get64(b, 8),
            blocks: get64(b, 16),
            parent: get64(b, 24),
            crtime: get64(b, 32),
            mtime: get64(b, 40),
            nentries: get64(b, 48),
            flags: get32(b, 56),
        };
        let ok = match i.kind {
            KIND_FILE => i.size <= MAX_FILE_SIZE && (i.flags & F_INLINE == 0 || i.size <= crate::INLINE_MAX as u64),
            KIND_DIR => i.flags == 0 && i.size == 0 && i.blocks == 0,
            _ => false,
        };
        if !ok || i.flags & !F_KNOWN != 0 || i.nlink > 1 || i.parent > MAX_INO {
            return Err(Error::Corrupt);
        }
        Ok(i)
    }

    pub fn is_dir(&self) -> bool {
        self.kind == KIND_DIR
    }

    pub fn public_kind(&self) -> Kind {
        if self.is_dir() { Kind::Dir } else { Kind::File }
    }
}

// ---- extent ----------------------------------------------------------------------------------

pub(crate) const EXT_LEN: usize = 24;

/// `len` file blocks starting at file block `fb` live at disk blocks `disk..disk+len`. `txn` is
/// the transaction that wrote them: only extents of the open transaction may be overwritten in
/// place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Ext {
    pub fb: u64,
    pub disk: u64,
    pub len: u64,
    pub txn: u64,
}

impl Ext {
    pub fn encode(&self) -> [u8; EXT_LEN] {
        let mut b = [0u8; EXT_LEN];
        put64(&mut b, 0, self.disk);
        put64(&mut b, 8, self.len);
        put64(&mut b, 16, self.txn);
        b
    }

    /// Decodes and range-checks an extent against the volume (`data_start..total`).
    pub fn decode(fb: u64, b: &[u8], data_start: u64, total: u64, max_gen: u64) -> Result<Ext> {
        if b.len() != EXT_LEN {
            return Err(Error::Corrupt);
        }
        let e = Ext { fb, disk: get64(b, 0), len: get64(b, 8), txn: get64(b, 16) };
        let ok = e.len > 0
            && e.disk >= data_start
            && e.disk.checked_add(e.len).is_some_and(|x| x <= total)
            && fb.checked_add(e.len).is_some_and(|x| x <= MAX_FILE_SIZE / BS as u64 + 1)
            && e.txn <= max_gen;
        if ok { Ok(e) } else { Err(Error::Corrupt) }
    }

    pub fn end(&self) -> u64 {
        self.fb + self.len
    }
}

// ---- directory entry -------------------------------------------------------------------------

pub(crate) fn encode_dirent(child: u64, kind: u16, name: &[u8], out: &mut [u8]) -> usize {
    put64(out, 0, child);
    out[8] = kind as u8;
    out[9] = name.len() as u8;
    out[10..10 + name.len()].copy_from_slice(name);
    10 + name.len()
}

/// `(child, kind, name)` of an encoded entry.
pub(crate) fn decode_dirent(b: &[u8]) -> Result<(u64, u16, &[u8])> {
    if b.len() < 11 || b.len() != 10 + b[9] as usize {
        return Err(Error::Corrupt);
    }
    let kind = b[8] as u16;
    let child = get64(b, 0);
    if (kind != KIND_FILE && kind != KIND_DIR) || child <= crate::ROOT_INO || child > MAX_INO {
        return Err(Error::Corrupt);
    }
    Ok((child, kind, &b[10..]))
}

// ---- bitmap block ----------------------------------------------------------------------------

/// Bitmap block `idx`: `BM_BITS` bits, then `u32` index and `u32` CRC.
pub(crate) fn seal_bitmap(b: &mut [u8], idx: u64) {
    put32(b, BS - 8, idx as u32);
    let c = crc32c(&b[..BS - 4]);
    put32(b, BS - 4, c);
}

pub(crate) fn check_bitmap(b: &[u8], idx: u64) -> bool {
    get32(b, BS - 8) == idx as u32 && crc32c(&b[..BS - 4]) == get32(b, BS - 4)
}
