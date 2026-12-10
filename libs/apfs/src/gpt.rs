//! GUID Partition Table (UEFI Specification 2.x, Chapter 5).
//!
//! Supports protective MBR validation, primary GPT header & entry array CRC-32 verification,
//! automatic fallback to the backup GPT header when the primary header or entry array is
//! damaged, bounded entry count and entry size, mixed-endian GUID parsing, UTF-16LE partition
//! names, and APFS partition discovery (`7C3457EF-0000-11AA-AA11-00306543ECAC`).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::block::{BlockSource, SubSource, read_checked};
use crate::{Error, Result};

/// Maximum GPT header size accepted (UEFI 2.x, Section 5.3.2: >= 92 and <= LBA size).
pub const MAX_HEADER_SIZE: usize = 4096;
/// Minimum GPT header size (UEFI 2.x, Section 5.3.2, Table 5-5).
pub const MIN_HEADER_SIZE: usize = 92;
/// Minimum GPT partition entry size (UEFI 2.x, Section 5.3.3).
pub const MIN_ENTRY_SIZE: usize = 128;
/// Maximum GPT partition entry size accepted.
pub const MAX_ENTRY_SIZE: usize = 4096;
/// Maximum number of GPT partition entries accepted.
pub const MAX_ENTRIES: usize = 4096;
/// Maximum total size in bytes of the GPT partition entry array (1 MiB).
pub const MAX_ENTRY_ARRAY_BYTES: usize = 1024 * 1024;

const GPT_SIGNATURE: &[u8; 8] = b"EFI PART";
const MBR_SIGNATURE: [u8; 2] = [0x55, 0xAA];
const MBR_PART_OFFSET: usize = 446;
const MBR_OS_TYPE_GPT_PROTECTIVE: u8 = 0xEE;

/// UEFI GUID in mixed-endian on-disk byte representation (UEFI Specification, Appendix A).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Guid(pub [u8; 16]);

impl Guid {
    /// Zero/unused GUID (`00000000-0000-0000-0000-000000000000`).
    pub const ZERO: Guid = Guid([0u8; 16]);

    /// Constructs a [`Guid`] from standard RFC 4122 / UEFI fields in mixed-endian disk order.
    pub const fn from_fields(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Self {
        let b1 = d1.to_le_bytes();
        let b2 = d2.to_le_bytes();
        let b3 = d3.to_le_bytes();
        Guid([
            b1[0], b1[1], b1[2], b1[3],
            b2[0], b2[1],
            b3[0], b3[1],
            d4[0], d4[1], d4[2], d4[3], d4[4], d4[5], d4[6], d4[7],
        ])
    }

    /// Reads a GUID from 16 bytes in on-disk order.
    pub fn from_slice(b: &[u8]) -> Result<Self> {
        let arr: [u8; 16] = b.try_into().map_err(|_| Error::InvalidGpt)?;
        Ok(Guid(arr))
    }

    /// Returns `true` if all 16 bytes are zero.
    pub fn is_zero(self) -> bool {
        self.0 == [0u8; 16]
    }
}

impl fmt::Debug for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let d1 = u32::from_le_bytes([self.0[0], self.0[1], self.0[2], self.0[3]]);
        let d2 = u16::from_le_bytes([self.0[4], self.0[5]]);
        let d3 = u16::from_le_bytes([self.0[6], self.0[7]]);
        write!(
            f,
            "{d1:08X}-{d2:04X}-{d3:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
            self.0[8],
            self.0[9],
            self.0[10],
            self.0[11],
            self.0[12],
            self.0[13],
            self.0[14],
            self.0[15]
        )
    }
}

/// APFS container GPT partition type GUID (`7C3457EF-0000-11AA-AA11-00306543ECAC`).
///
/// Reference: Apple File System Reference, "Partitioning" / UEFI GPT partition type.
pub const APFS_PARTITION_TYPE_GUID: Guid = Guid::from_fields(
    0x7C34_57EF,
    0x0000,
    0x11AA,
    [0xAA, 0x11, 0x00, 0x30, 0x65, 0x43, 0xEC, 0xAC],
);

/// Standard IEEE 802.3 CRC-32 (reflected polynomial `0xEDB88320`) used by GPT (UEFI 2.x, 5.3.2).
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

/// Validated GPT Header (UEFI Specification 2.x, Section 5.3.2, Table 5-5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GptHeader {
    /// GPT revision (typically `0x0001_0000`).
    pub revision: u32,
    /// Size of header in bytes (`>= 92`).
    pub header_size: u32,
    /// LBA of this header (`1` for primary, `block_count - 1` for backup).
    pub my_lba: u64,
    /// LBA of the alternate header.
    pub alternate_lba: u64,
    /// First usable LBA for partitions.
    pub first_usable_lba: u64,
    /// Last usable LBA for partitions (inclusive).
    pub last_usable_lba: u64,
    /// Unique disk GUID.
    pub disk_guid: Guid,
    /// Starting LBA of the partition entry array.
    pub partition_entry_lba: u64,
    /// Number of partition entries in the array.
    pub num_entries: u32,
    /// Size in bytes of each partition entry (`>= 128`, power of two).
    pub entry_size: u32,
}

/// One active GPT Partition Entry (UEFI Specification 2.x, Section 5.3.3, Table 5-6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GptPartition {
    /// Zero-based entry index in the GPT entry array.
    pub index: usize,
    /// Partition type GUID.
    pub type_guid: Guid,
    /// Unique partition GUID.
    pub unique_guid: Guid,
    /// First LBA of the partition (inclusive).
    pub first_lba: u64,
    /// Last LBA of the partition (inclusive).
    pub last_lba: u64,
    /// Partition attribute flags.
    pub attributes: u64,
    /// Decoded UTF-16LE partition name.
    pub name: String,
}

impl GptPartition {
    /// Number of blocks in this partition (`last_lba - first_lba + 1`).
    pub fn block_count(&self) -> u64 {
        self.last_lba - self.first_lba + 1
    }

    /// Returns `true` if this partition's type GUID is [`APFS_PARTITION_TYPE_GUID`].
    pub fn is_apfs(&self) -> bool {
        self.type_guid == APFS_PARTITION_TYPE_GUID
    }

    /// Wraps `src` in a bounded [`SubSource`] spanning this partition's LBA range.
    pub fn slice<'a, S: BlockSource>(&self, src: &'a S) -> Result<SubSource<&'a S>> {
        SubSource::new(src, self.first_lba, self.block_count())
    }
}

/// Parsed and CRC-verified GUID Partition Table.
#[derive(Clone, Debug)]
pub struct Gpt {
    /// Header that passed verification (primary, or backup if primary failed).
    pub header: GptHeader,
    /// `true` if the primary GPT failed and the backup GPT was used.
    pub used_backup: bool,
    /// Active (non-zero type GUID) partitions.
    pub partitions: Vec<GptPartition>,
}

impl Gpt {
    /// Reads and verifies the protective MBR and GPT from `src`.
    ///
    /// If the primary GPT header or primary partition entry array fails CRC/validation, falls
    /// back to the backup GPT header at `src.block_count() - 1`.
    pub fn open<S: BlockSource + ?Sized>(src: &S) -> Result<Self> {
        let bs = src.block_size();
        let total_blocks = src.block_count();
        if total_blocks < 3 || bs < 512 {
            return Err(Error::InvalidGpt);
        }

        validate_protective_mbr(src, bs)?;

        match read_gpt_at(src, 1, total_blocks, bs) {
            Ok((header, partitions)) => Ok(Self { header, used_backup: false, partitions }),
            Err(primary_err) => {
                let backup_lba = total_blocks - 1;
                if backup_lba <= 1 {
                    return Err(primary_err);
                }
                let (header, partitions) = read_gpt_at(src, backup_lba, total_blocks, bs)
                    .map_err(|_| primary_err)?;
                Ok(Self { header, used_backup: true, partitions })
            }
        }
    }

    /// Returns all partitions whose type GUID equals [`APFS_PARTITION_TYPE_GUID`].
    pub fn apfs_partitions(&self) -> impl Iterator<Item = &GptPartition> {
        self.partitions.iter().filter(|p| p.is_apfs())
    }
}

/// Validates the Protective MBR at LBA 0 (UEFI Specification 2.x, Section 5.2.3).
fn validate_protective_mbr<S: BlockSource + ?Sized>(src: &S, bs: usize) -> Result<()> {
    let mut mbr = vec![0u8; bs];
    read_checked(src, 0, &mut mbr)?;
    if mbr[510..512] != MBR_SIGNATURE {
        return Err(Error::InvalidGpt);
    }
    let mut found_protective = false;
    for i in 0..4 {
        let off = MBR_PART_OFFSET + i * 16;
        let os_type = mbr[off + 4];
        let start_lba = u32::from_le_bytes([mbr[off + 8], mbr[off + 9], mbr[off + 10], mbr[off + 11]]);
        let size_lba = u32::from_le_bytes([mbr[off + 12], mbr[off + 13], mbr[off + 14], mbr[off + 15]]);
        if os_type == MBR_OS_TYPE_GPT_PROTECTIVE && start_lba == 1 && size_lba > 0 {
            found_protective = true;
            break;
        }
    }
    if !found_protective {
        return Err(Error::InvalidGpt);
    }
    Ok(())
}

fn read_gpt_at<S: BlockSource + ?Sized>(
    src: &S,
    header_lba: u64,
    total_blocks: u64,
    bs: usize,
) -> Result<(GptHeader, Vec<GptPartition>)> {
    let mut hdr_buf = vec![0u8; bs];
    read_checked(src, header_lba, &mut hdr_buf)?;

    if &hdr_buf[0..8] != GPT_SIGNATURE {
        return Err(Error::InvalidGpt);
    }
    let revision = le32(&hdr_buf, 8);
    if (revision >> 16) != 1 {
        return Err(Error::InvalidGpt);
    }
    let header_size = le32(&hdr_buf, 12) as usize;
    if !(MIN_HEADER_SIZE..=bs.min(MAX_HEADER_SIZE)).contains(&header_size) {
        return Err(Error::InvalidGpt);
    }

    let expected_hdr_crc = le32(&hdr_buf, 16);
    hdr_buf[16..20].fill(0);
    if crc32(&hdr_buf[..header_size]) != expected_hdr_crc {
        return Err(Error::BadChecksum);
    }

    let my_lba = le64(&hdr_buf, 24);
    if my_lba != header_lba {
        return Err(Error::InvalidGpt);
    }
    let alternate_lba = le64(&hdr_buf, 32);
    let first_usable_lba = le64(&hdr_buf, 40);
    let last_usable_lba = le64(&hdr_buf, 48);
    if first_usable_lba > last_usable_lba || last_usable_lba >= total_blocks {
        return Err(Error::InvalidGpt);
    }
    let disk_guid = Guid::from_slice(&hdr_buf[56..72])?;
    let partition_entry_lba = le64(&hdr_buf, 72);
    let num_entries = le32(&hdr_buf, 80);
    let entry_size = le32(&hdr_buf, 84);
    let expected_array_crc = le32(&hdr_buf, 88);

    let n = usize::try_from(num_entries).map_err(|_| Error::InvalidGpt)?;
    let esz = usize::try_from(entry_size).map_err(|_| Error::InvalidGpt)?;
    if n == 0 || n > MAX_ENTRIES {
        return Err(Error::InvalidGpt);
    }
    if !(MIN_ENTRY_SIZE..=MAX_ENTRY_SIZE).contains(&esz) || !esz.is_power_of_two() {
        return Err(Error::InvalidGpt);
    }
    let array_bytes = n.checked_mul(esz).ok_or(Error::InvalidGpt)?;
    if array_bytes > MAX_ENTRY_ARRAY_BYTES {
        return Err(Error::InvalidGpt);
    }

    let array_blocks = array_bytes.div_ceil(bs) as u64;
    if partition_entry_lba == 0 {
        return Err(Error::InvalidGpt);
    }
    let array_end_lba = partition_entry_lba.checked_add(array_blocks).ok_or(Error::OutOfRange)?;
    if array_end_lba > total_blocks {
        return Err(Error::OutOfRange);
    }
    // Entry array must not overlap the header block itself.
    if header_lba >= partition_entry_lba && header_lba < array_end_lba {
        return Err(Error::InvalidGpt);
    }

    let buf_len = (array_blocks as usize).checked_mul(bs).ok_or(Error::InvalidGpt)?;
    let mut array_buf = vec![0u8; buf_len];
    read_checked(src, partition_entry_lba, &mut array_buf)?;

    if crc32(&array_buf[..array_bytes]) != expected_array_crc {
        return Err(Error::BadChecksum);
    }

    let mut partitions = Vec::new();
    for (index, raw) in array_buf[..array_bytes].chunks_exact(esz).enumerate() {
        let type_guid = Guid::from_slice(&raw[0..16])?;
        if type_guid.is_zero() {
            continue;
        }
        let unique_guid = Guid::from_slice(&raw[16..32])?;
        let first_lba = le64(raw, 32);
        let last_lba = le64(raw, 40);
        if first_lba < first_usable_lba || last_lba > last_usable_lba || first_lba > last_lba {
            return Err(Error::InvalidGpt);
        }
        let attributes = le64(raw, 48);
        let name = decode_utf16le_name(&raw[56..128]);
        partitions.push(GptPartition {
            index,
            type_guid,
            unique_guid,
            first_lba,
            last_lba,
            attributes,
            name,
        });
    }

    let header = GptHeader {
        revision,
        header_size: header_size as u32,
        my_lba,
        alternate_lba,
        first_usable_lba,
        last_usable_lba,
        disk_guid,
        partition_entry_lba,
        num_entries,
        entry_size,
    };
    Ok((header, partitions))
}

fn decode_utf16le_name(bytes: &[u8]) -> String {
    let mut units = [0u16; 36];
    let mut count = 0;
    for &chunk in bytes.as_chunks::<2>().0.iter().take(36) {
        let u = u16::from_le_bytes(chunk);
        if u == 0 {
            break;
        }
        units[count] = u;
        count += 1;
    }
    let mut out = String::new();
    for ch in core::char::decode_utf16(units[..count].iter().copied()) {
        out.push(ch.unwrap_or('\u{FFFD}'));
    }
    out
}

fn le32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn le64(b: &[u8], off: usize) -> u64 {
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
    use super::*;

    #[test]
    fn apfs_guid_bytes() {
        let expected = [
            0xEF, 0x57, 0x34, 0x7C, 0x00, 0x00, 0xAA, 0x11, 0xAA, 0x11, 0x00, 0x30, 0x65, 0x43,
            0xEC, 0xAC,
        ];
        assert_eq!(APFS_PARTITION_TYPE_GUID.0, expected);
        assert_eq!(
            alloc::format!("{}", APFS_PARTITION_TYPE_GUID),
            "7C3457EF-0000-11AA-AA11-00306543ECAC"
        );
    }

    #[test]
    fn crc32_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
