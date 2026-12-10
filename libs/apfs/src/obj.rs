//! APFS physical object headers and Fletcher-64 checksums.
//!
//! Reference: Apple File System Reference, section "Objects" (`obj_phys_t`, `MAX_CKSUM_SIZE`,
//! `OBJECT_TYPE_*`, `OBJ_*`, Fletcher-64 checksum algorithm).

use crate::{Error, Result};

/// Size in bytes of [`ObjHeader`] (`obj_phys_t`).
pub const OBJ_HEADER_SIZE: usize = 32;
/// Byte offset where Fletcher-64 checksummed payload begins (`MAX_CKSUM_SIZE = 8`).
pub const MAX_CKSUM_SIZE: usize = 8;

/// Mask for the object type in `o_type` (`OBJECT_TYPE_MASK`).
pub const OBJECT_TYPE_MASK: u32 = 0x0000_FFFF;
/// Mask for the storage/flags bits in `o_type` (`OBJECT_TYPE_FLAGS_MASK`).
pub const OBJECT_TYPE_FLAGS_MASK: u32 = 0xFFFF_0000;

/// Storage class mask (`OBJ_STORAGETYPE_MASK`).
pub const OBJ_STORAGETYPE_MASK: u32 = 0xC000_0000;
/// Virtual object (`OBJ_VIRTUAL`).
pub const OBJ_VIRTUAL: u32 = 0x0000_0000;
/// Ephemeral object (`OBJ_EPHEMERAL`).
pub const OBJ_EPHEMERAL: u32 = 0x8000_0000;
/// Physical object (`OBJ_PHYSICAL`).
pub const OBJ_PHYSICAL: u32 = 0x4000_0000;
/// Object without header (`OBJ_NOHEADER`).
pub const OBJ_NOHEADER: u32 = 0x2000_0000;
/// Encrypted object (`OBJ_ENCRYPTED`).
pub const OBJ_ENCRYPTED: u32 = 0x1000_0000;
/// Nonpersistent object (`OBJ_NONPERSISTENT`).
pub const OBJ_NONPERSISTENT: u32 = 0x0800_0000;

/// Container superblock (`OBJECT_TYPE_NX_SUPERBLOCK`).
pub const OBJECT_TYPE_NX_SUPERBLOCK: u32 = 0x0001;
/// B-tree root node (`OBJECT_TYPE_BTREE`).
pub const OBJECT_TYPE_BTREE: u32 = 0x0002;
/// B-tree non-root node (`OBJECT_TYPE_BTREE_NODE`).
pub const OBJECT_TYPE_BTREE_NODE: u32 = 0x0003;
/// Object map (`OBJECT_TYPE_OMAP`).
pub const OBJECT_TYPE_OMAP: u32 = 0x000B;
/// Checkpoint mapping (`OBJECT_TYPE_CHECKPOINT_MAP`).
pub const OBJECT_TYPE_CHECKPOINT_MAP: u32 = 0x000C;
/// Volume superblock (`OBJECT_TYPE_FS`).
pub const OBJECT_TYPE_FS: u32 = 0x000D;
/// File-system tree subtype (`OBJECT_TYPE_FSTREE`).
pub const OBJECT_TYPE_FSTREE: u32 = 0x000E;

/// Common header present at offset 0 of every on-disk APFS object (`obj_phys_t`).
///
/// Reference: Apple File System Reference, section "Objects".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ObjHeader {
    /// Fletcher-64 checksum covering bytes `8..block_size`.
    pub o_cksum: u64,
    /// Object identifier (`oid_t`).
    pub o_oid: u64,
    /// Transaction identifier (`xid_t`).
    pub o_xid: u64,
    /// Object type (low 16 bits) and flags (high 16 bits).
    pub o_type: u32,
    /// Object subtype.
    pub o_subtype: u32,
}

impl ObjHeader {
    /// Parses `obj_phys_t` from the first 32 bytes of `buf` without checking the checksum.
    pub fn parse_raw(buf: &[u8]) -> Result<Self> {
        if buf.len() < OBJ_HEADER_SIZE {
            return Err(Error::Corrupt("object smaller than header"));
        }
        Ok(Self {
            o_cksum: le64(buf, 0),
            o_oid: le64(buf, 8),
            o_xid: le64(buf, 16),
            o_type: le32(buf, 24),
            o_subtype: le32(buf, 28),
        })
    }

    /// Low 16-bit object type (`o_type & OBJECT_TYPE_MASK`).
    pub fn obj_type(&self) -> u32 {
        self.o_type & OBJECT_TYPE_MASK
    }

    /// High 16-bit flags (`o_type & OBJECT_TYPE_FLAGS_MASK`).
    pub fn obj_flags(&self) -> u32 {
        self.o_type & OBJECT_TYPE_FLAGS_MASK
    }
}

/// Computes the APFS Fletcher-64 checksum over an object block (including its 8-byte checksum
/// field at offset 0, which is skipped during summation).
///
/// Reference: Apple File System Reference, section "Objects" -> "Fletcher-64 Checksum".
pub fn fletcher64(block: &[u8]) -> Result<u64> {
    if block.len() < OBJ_HEADER_SIZE || !block.len().is_multiple_of(4) {
        return Err(Error::Corrupt("invalid object block length for checksum"));
    }
    const MOD: u64 = 0xFFFF_FFFF;
    let mut sum1: u64 = 0;
    let mut sum2: u64 = 0;
    for &chunk in block[MAX_CKSUM_SIZE..].as_chunks::<4>().0 {
        let word = u64::from(u32::from_le_bytes(chunk));
        sum1 = (sum1 + word) % MOD;
        sum2 = (sum2 + sum1) % MOD;
    }
    let ck_low = MOD - ((sum1 + sum2) % MOD);
    let ck_high = MOD - ((sum1 + ck_low) % MOD);
    Ok((ck_high << 32) | ck_low)
}

/// Verifies the Fletcher-64 checksum of `block` and returns its parsed [`ObjHeader`].
///
/// Any checksum failure returns [`Error::BadChecksum`]; objects marked [`OBJ_ENCRYPTED`] or
/// [`OBJ_NOHEADER`] are rejected cleanly.
pub fn verify_object(block: &[u8]) -> Result<ObjHeader> {
    let hdr = ObjHeader::parse_raw(block)?;
    if hdr.o_type & OBJ_NOHEADER != 0 {
        return Err(Error::Unsupported("object without header (OBJ_NOHEADER)"));
    }
    let expected = fletcher64(block)?;
    if hdr.o_cksum != expected {
        return Err(Error::BadChecksum);
    }
    if hdr.o_type & OBJ_ENCRYPTED != 0 {
        return Err(Error::Encrypted);
    }
    Ok(hdr)
}

/// Sets the Fletcher-64 checksum in-place at `block[0..8]` (used only in tests/builders).
#[cfg(test)]
pub(crate) fn write_fletcher64(block: &mut [u8]) -> Result<()> {
    let cksum = fletcher64(block)?;
    block[0..8].copy_from_slice(&cksum.to_le_bytes());
    Ok(())
}

#[inline]
pub(crate) fn le16(b: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
pub(crate) fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
pub(crate) fn le64(b: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        b[off],
        b[off + 1],
        b[off + 2],
        b[off + 3],
        b[off + 4],
        b[off + 5],
        b[off + 6],
        b[off + 7],
    ])
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    #[test]
    fn fletcher64_verify_and_corrupt() {
        let mut blk = vec![0u8; 4096];
        blk[8..12].copy_from_slice(&1u32.to_le_bytes());
        blk[24..28].copy_from_slice(&(OBJECT_TYPE_NX_SUPERBLOCK | OBJ_EPHEMERAL).to_le_bytes());
        write_fletcher64(&mut blk).unwrap();

        let hdr = verify_object(&blk).unwrap();
        assert_eq!(hdr.obj_type(), OBJECT_TYPE_NX_SUPERBLOCK);

        // Zero block must fail checksum.
        let zeros = vec![0u8; 4096];
        assert_eq!(verify_object(&zeros), Err(Error::BadChecksum));

        // Flip one bit -> BadChecksum.
        blk[100] ^= 1;
        assert_eq!(verify_object(&blk), Err(Error::BadChecksum));
    }
}
