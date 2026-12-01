//! GPT partitions as block devices (late-init stage `partitions`, after `virtio`).
//!
//! Only partitions of vibeOS's own types are exposed — today the vibe-fs data volume
//! ([`VIBE_DATA_TYPE`], what `cargo xtask image` creates next to the ESP) — so firmware and
//! foreign partitions are never touched. Each one is registered as a block device named after
//! its disk and index (`vdd2`); `fs::disk::mount_data` then finds it like any data disk (a
//! blank one is formatted on first boot). The primary GPT is used, with both CRCs checked; a
//! damaged primary is ignored rather than repaired from the backup.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;

use super::block::{self, BlockDevice, BlockError};
use crate::info;

/// `6F8C3A52-9D4E-4B17-A3F0-766962656673` (vibeOS data), in on-disk byte order.
pub const VIBE_DATA_TYPE: [u8; 16] = [
    0x52, 0x3a, 0x8c, 0x6f, 0x4e, 0x9d, 0x17, 0x4b, 0xa3, 0xf0, 0x76, 0x69, 0x62, 0x65, 0x66, 0x73,
];

/// Largest entry array read (128 entries of 128 bytes is the norm).
const MAX_ARRAY: usize = 64 * 1024;

/// A slice of a disk.
pub struct Partition {
    disk: Arc<dyn BlockDevice>,
    name: String,
    /// First block on the disk, and length, in the disk's blocks.
    start: u64,
    blocks: u64,
}

impl BlockDevice for Partition {
    fn name(&self) -> &str {
        &self.name
    }
    fn block_size(&self) -> usize {
        self.disk.block_size()
    }
    fn num_blocks(&self) -> u64 {
        self.blocks
    }
    fn read_only(&self) -> bool {
        self.disk.read_only()
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        self.disk.read_blocks(self.start + lba, buf)
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        self.disk.write_blocks(self.start + lba, buf)
    }
    fn flush(&self) -> Result<(), BlockError> {
        self.disk.flush()
    }
}

/// CRC-32 (IEEE, reflected) as GPT uses it.
fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xedb8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn le64(b: &[u8], o: usize) -> u64 {
    le32(b, o) as u64 | (le32(b, o + 4) as u64) << 32
}

/// `(index from 1, first block, block count)` of the partitions of type `ty` on `disk`.
/// `None` if the disk has no valid GPT.
pub fn find(disk: &dyn BlockDevice, ty: &[u8; 16]) -> Option<vec::Vec<(usize, u64, u64)>> {
    let bs = disk.block_size();
    if !(512..=4096).contains(&bs) || disk.num_blocks() < 3 {
        return None;
    }
    let mut hdr = vec![0u8; bs];
    disk.read_blocks(1, &mut hdr).ok()?;
    if &hdr[0..8] != b"EFI PART" {
        return None;
    }
    let hsize = le32(&hdr, 12) as usize;
    if !(92..=bs).contains(&hsize) {
        return None;
    }
    let want = le32(&hdr, 16);
    hdr[16..20].fill(0);
    if crc32(&hdr[..hsize]) != want || le64(&hdr, 24) != 1 {
        return None;
    }
    let (first_usable, last_usable) = (le64(&hdr, 40), le64(&hdr, 48));
    let entries = le64(&hdr, 72);
    let (n, esz) = (le32(&hdr, 80) as usize, le32(&hdr, 84) as usize);
    if esz < 128 || !esz.is_power_of_two() || n == 0 || n.checked_mul(esz)? > MAX_ARRAY {
        return None;
    }
    let len = (n * esz).div_ceil(bs) * bs;
    if last_usable >= disk.num_blocks()
        || entries.checked_add((len / bs) as u64)? > disk.num_blocks()
    {
        return None;
    }
    let mut arr = vec![0u8; len];
    disk.read_blocks(entries, &mut arr).ok()?;
    if crc32(&arr[..n * esz]) != le32(&hdr, 88) {
        return None;
    }
    let mut out = vec::Vec::new();
    for (i, e) in arr[..n * esz].chunks(esz).enumerate() {
        if e[0..16] != *ty {
            continue;
        }
        let (first, last) = (le64(e, 32), le64(e, 40));
        if first < first_usable || last > last_usable || first > last {
            continue;
        }
        out.push((i + 1, first, last - first + 1));
    }
    Some(out)
}

/// Late-init stage: registers the vibeOS partitions of every disk.
pub fn init() {
    for disk in block::devices() {
        let Some(parts) = find(&*disk, &VIBE_DATA_TYPE) else {
            continue;
        };
        for (idx, start, blocks) in parts {
            let name = alloc::format!("{}{}", disk.name(), idx);
            info!(
                "partition: {} = vibeOS data, {} MiB at block {}",
                name,
                (blocks * disk.block_size() as u64) >> 20,
                start
            );
            block::register(Arc::new(Partition {
                disk: disk.clone(),
                name,
                start,
                blocks,
            }));
        }
    }
}

#[cfg(feature = "selftest")]
mod tests {
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    use super::*;
    use crate::sync::SpinLock;

    struct Ram(SpinLock<Vec<u8>>);

    impl BlockDevice for Ram {
        fn name(&self) -> &str {
            "ram"
        }
        fn block_size(&self) -> usize {
            512
        }
        fn num_blocks(&self) -> u64 {
            (self.0.lock().len() / 512) as u64
        }
        fn read_only(&self) -> bool {
            false
        }
        fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            block::check_range(self, lba, buf.len())?;
            let o = lba as usize * 512;
            buf.copy_from_slice(&self.0.lock()[o..o + buf.len()]);
            Ok(())
        }
        fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
            block::check_range(self, lba, buf.len())?;
            let o = lba as usize * 512;
            self.0.lock()[o..o + buf.len()].copy_from_slice(buf);
            Ok(())
        }
        fn flush(&self) -> Result<(), BlockError> {
            Ok(())
        }
    }

    /// A 1 MiB disk: partition 1 (another type) at 34..=99, partition 2 (vibeOS data) at
    /// 100..=1999.
    fn disk() -> Vec<u8> {
        let mut d = vec![0u8; 2048 * 512];
        let mut arr = vec![0u8; 128 * 128];
        arr[0] = 0x28; // some other type
        arr[32..40].copy_from_slice(&34u64.to_le_bytes());
        arr[40..48].copy_from_slice(&99u64.to_le_bytes());
        arr[128..144].copy_from_slice(&VIBE_DATA_TYPE);
        arr[160..168].copy_from_slice(&100u64.to_le_bytes());
        arr[168..176].copy_from_slice(&1999u64.to_le_bytes());
        let h = &mut d[512..1024];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&1u64.to_le_bytes());
        h[32..40].copy_from_slice(&2047u64.to_le_bytes());
        h[40..48].copy_from_slice(&34u64.to_le_bytes());
        h[48..56].copy_from_slice(&2014u64.to_le_bytes());
        h[72..80].copy_from_slice(&2u64.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&crc32(&arr).to_le_bytes());
        let c = crc32(&h[..92]);
        h[16..20].copy_from_slice(&c.to_le_bytes());
        d[1024..1024 + arr.len()].copy_from_slice(&arr);
        d
    }

    crate::ktest!(
        fn gpt_partition_reader() {
            assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
            let r = Ram(SpinLock::new(disk()));
            assert_eq!(find(&r, &VIBE_DATA_TYPE), Some(alloc::vec![(2, 100, 1900)]));
            // The partition device is a window: block 0 is disk block 100, and it ends there.
            let r: Arc<dyn BlockDevice> = Arc::new(r);
            let p = Partition {
                disk: r.clone(),
                name: String::from("ram2"),
                start: 100,
                blocks: 1900,
            };
            p.write_blocks(0, &[0xab; 512]).unwrap();
            let mut b = [0u8; 512];
            r.read_blocks(100, &mut b).unwrap();
            assert_eq!(b, [0xab; 512]);
            assert_eq!(p.read_blocks(1900, &mut b), Err(BlockError::OutOfRange));
            assert_eq!(
                p.write_blocks(1899, &[0; 1024]),
                Err(BlockError::OutOfRange)
            );
            // Damage: header CRC, entry CRC, out-of-range entries, foreign disks.
            for (off, v) in [(512 + 40, 0x35u8), (1024 + 130, 1), (0, 0)] {
                let mut d = disk();
                d[off] ^= v | 1;
                let r = Ram(SpinLock::new(d));
                let got = find(&r, &VIBE_DATA_TYPE);
                assert!(
                    got.is_none() || off == 0,
                    "damage at {} accepted: {:?}",
                    off,
                    got
                );
            }
            assert_eq!(
                find(&Ram(SpinLock::new(vec![0; 4096])), &VIBE_DATA_TYPE),
                None
            );
        }
    );
}
