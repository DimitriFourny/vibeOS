//! APFS container superblock (`NXSB`), checkpoint descriptor scan, and volume discovery (`APSB`).
//!
//! Reference: Apple File System Reference, sections "Container" (`nx_superblock_t`, `NX_MAGIC`,
//! `NX_MAX_FILE_SYSTEMS`, `NX_INCOMPAT_*`) and "Volumes" (`apfs_superblock_t`, `APFS_MAGIC`,
//! `APFS_FS_*`, `APFS_VOL_ROLE_*`, `APFS_INCOMPAT_*`, `wrapped_meta_crypto_state_t`).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::block::{BlockSource, read_checked};
use crate::btree::{NodeReader, Omap};
use crate::fs::Volume;
use crate::obj::{
    OBJECT_TYPE_FS, OBJECT_TYPE_NX_SUPERBLOCK, ObjHeader, le16, le32, le64, verify_object,
};
use crate::{Error, Result};

/// Container superblock magic (`"NXSB"`).
pub const NX_MAGIC: [u8; 4] = *b"NXSB";
/// Volume superblock magic (`"APSB"`).
pub const APFS_MAGIC: [u8; 4] = *b"APSB";

/// Maximum file systems per container (`NX_MAX_FILE_SYSTEMS`).
pub const NX_MAX_FILE_SYSTEMS: usize = 100;
/// Maximum volume name length in bytes (`APFS_VOLNAME_LEN`).
pub const APFS_VOLNAME_LEN: usize = 256;

/// Minimum APFS container block size.
pub const MIN_APFS_BLOCK_SIZE: usize = 4096;
/// Maximum APFS container block size.
pub const MAX_APFS_BLOCK_SIZE: usize = 65_536;
/// Maximum checkpoint descriptor area blocks scanned.
pub const MAX_XP_DESC_BLOCKS: u32 = 4096;

/// Container incompatible feature: APFS version 1 (`NX_INCOMPAT_VERSION1`).
pub const NX_INCOMPAT_VERSION1: u64 = 0x0000_0001;
/// Container incompatible feature: APFS version 2 (`NX_INCOMPAT_VERSION2`).
pub const NX_INCOMPAT_VERSION2: u64 = 0x0000_0002;
/// Container incompatible feature: Fusion drive (`NX_INCOMPAT_FUSION`).
pub const NX_INCOMPAT_FUSION: u64 = 0x0000_0100;

const SUPPORTED_NX_INCOMPAT: u64 = NX_INCOMPAT_VERSION1 | NX_INCOMPAT_VERSION2;

/// Volume flag: volume is unencrypted (`APFS_FS_UNENCRYPTED`).
pub const APFS_FS_UNENCRYPTED: u64 = 0x0000_0001;
/// Volume flag: single-key encryption (`APFS_FS_ONEKEY`).
pub const APFS_FS_ONEKEY: u64 = 0x0000_0008;

/// Volume incompatible feature: case-insensitive (`APFS_INCOMPAT_CASE_INSENSITIVE`).
pub const APFS_INCOMPAT_CASE_INSENSITIVE: u64 = 0x0000_0001;
/// Volume incompatible feature: dataless snapshots (`APFS_INCOMPAT_DATALESS_SNAPS`).
pub const APFS_INCOMPAT_DATALESS_SNAPS: u64 = 0x0000_0002;
/// Volume incompatible feature: key rolling in progress (`APFS_INCOMPAT_ENC_ROLLED`).
pub const APFS_INCOMPAT_ENC_ROLLED: u64 = 0x0000_0004;
/// Volume incompatible feature: normalization-insensitive (`APFS_INCOMPAT_NORMALIZATION_INSENSITIVE`).
pub const APFS_INCOMPAT_NORMALIZATION_INSENSITIVE: u64 = 0x0000_0008;
/// Volume incompatible feature: incomplete restore (`APFS_INCOMPAT_INCOMPLETE_RESTORE`).
pub const APFS_INCOMPAT_INCOMPLETE_RESTORE: u64 = 0x0000_0010;
/// Volume incompatible feature: sealed volume (`APFS_INCOMPAT_SEALED_VOLUME`).
pub const APFS_INCOMPAT_SEALED_VOLUME: u64 = 0x0000_0020;

const SUPPORTED_APFS_INCOMPAT: u64 = APFS_INCOMPAT_CASE_INSENSITIVE
    | APFS_INCOMPAT_DATALESS_SNAPS
    | APFS_INCOMPAT_ENC_ROLLED
    | APFS_INCOMPAT_NORMALIZATION_INSENSITIVE
    | APFS_INCOMPAT_INCOMPLETE_RESTORE
    | APFS_INCOMPAT_SEALED_VOLUME;

/// Data protection class: no class assigned (`PROTECTION_CLASS_DIR_NONE`).
pub const PROTECTION_CLASS_DIR_NONE: u32 = 0;
/// Data protection class F: unencrypted / no protection (`PROTECTION_CLASS_F`).
pub const PROTECTION_CLASS_F: u32 = 6;

/// Volume role: none (`APFS_VOL_ROLE_NONE`).
pub const APFS_VOL_ROLE_NONE: u16 = 0x0000;
/// Volume role: system (`APFS_VOL_ROLE_SYSTEM`).
pub const APFS_VOL_ROLE_SYSTEM: u16 = 0x0001;
/// Volume role: user (`APFS_VOL_ROLE_USER`).
pub const APFS_VOL_ROLE_USER: u16 = 0x0002;
/// Volume role: recovery (`APFS_VOL_ROLE_RECOVERY`).
pub const APFS_VOL_ROLE_RECOVERY: u16 = 0x0004;
/// Volume role: VM (`APFS_VOL_ROLE_VM`).
pub const APFS_VOL_ROLE_VM: u16 = 0x0008;
/// Volume role: preboot (`APFS_VOL_ROLE_PREBOOT`).
pub const APFS_VOL_ROLE_PREBOOT: u16 = 0x0010;
/// Volume role: installer (`APFS_VOL_ROLE_INSTALLER`).
pub const APFS_VOL_ROLE_INSTALLER: u16 = 0x0020;
/// Volume role: data (`APFS_VOL_ROLE_DATA`).
pub const APFS_VOL_ROLE_DATA: u16 = 0x0040;

/// Parsed APFS container superblock (`nx_superblock_t`).
///
/// Reference: Apple File System Reference, section "Container".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NxSuperblock {
    /// Transaction ID of this superblock (`o_xid`).
    pub xid: u64,
    /// APFS block size in bytes (`nx_block_size`).
    pub block_size: u32,
    /// Total blocks in the container (`nx_block_count`).
    pub block_count: u64,
    /// Compatible feature flags (`nx_features`).
    pub features: u64,
    /// Read-only compatible feature flags (`nx_readonly_compatible_features`).
    pub readonly_compatible_features: u64,
    /// Incompatible feature flags (`nx_incompatible_features`).
    pub incompatible_features: u64,
    /// Container UUID (`nx_uuid`).
    pub uuid: [u8; 16],
    /// Checkpoint descriptor area block count (`nx_xp_desc_blocks`).
    pub xp_desc_blocks: u32,
    /// Checkpoint data area block count (`nx_xp_data_blocks`).
    pub xp_data_blocks: u32,
    /// Checkpoint descriptor area base block (`nx_xp_desc_base`).
    pub xp_desc_base: u64,
    /// Checkpoint data area base block (`nx_xp_data_base`).
    pub xp_data_base: u64,
    /// Physical OID of the container object map (`nx_omap_oid`).
    pub omap_oid: u64,
    /// Container flags (`nx_flags`).
    pub flags: u64,
    /// Non-zero virtual volume OIDs (`nx_fs_oid`).
    pub fs_oids: Vec<u64>,
}

/// Wrapped metadata cryptography state (`wrapped_meta_crypto_state_t`).
///
/// Reference: Apple File System Reference, section "Encryption" / "Volumes".
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MetaCryptoState {
    /// Major version.
    pub major_version: u16,
    /// Minor version.
    pub minor_version: u16,
    /// Content protection flags (`cpflags`).
    pub cpflags: u32,
    /// Persistent protection class (`persistent_class`).
    pub persistent_class: u32,
    /// Key OS version.
    pub key_os_version: u32,
    /// Key revision.
    pub key_revision: u16,
}

impl MetaCryptoState {
    fn parse(b: &[u8]) -> Self {
        Self {
            major_version: le16(b, 0),
            minor_version: le16(b, 2),
            cpflags: le32(b, 4),
            persistent_class: le32(b, 8),
            key_os_version: le32(b, 12),
            key_revision: le16(b, 16),
        }
    }

    /// Returns `true` if `cpflags` or `persistent_class` indicates encryption.
    pub fn indicates_encryption(&self) -> bool {
        self.cpflags != 0
            || (self.persistent_class != PROTECTION_CLASS_DIR_NONE
                && self.persistent_class != PROTECTION_CLASS_F)
    }
}

/// Parsed APFS volume superblock metadata (`apfs_superblock_t`).
///
/// Reference: Apple File System Reference, section "Volumes".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VolumeInfo {
    /// Zero-based index within the container's mounted volumes.
    pub index: usize,
    /// Virtual OID of this volume superblock.
    pub fs_oid: u64,
    /// Volume index (`apfs_fs_index`).
    pub fs_index: u32,
    /// Volume name (`apfs_volname`, UTF-8).
    pub name: String,
    /// Volume role (`apfs_role`, `APFS_VOL_ROLE_*`).
    pub role: u16,
    /// Volume flags (`apfs_fs_flags`, `APFS_FS_*`).
    pub flags: u64,
    /// Compatible features (`apfs_features`).
    pub features: u64,
    /// Read-only compatible features (`apfs_readonly_compatible_features`).
    pub readonly_compatible_features: u64,
    /// Incompatible features (`apfs_incompatible_features`).
    pub incompatible_features: u64,
    /// Volume UUID (`apfs_vol_uuid`).
    pub uuid: [u8; 16],
    /// Physical OID of this volume's object map (`apfs_omap_oid`).
    pub omap_oid: u64,
    /// Virtual OID of this volume's file-system B-tree root (`apfs_root_tree_oid`).
    pub root_tree_oid: u64,
    /// Superblock transaction ID (`o_xid`).
    pub xid: u64,
    /// Volume metadata crypto state (`apfs_meta_crypto`).
    pub meta_crypto: MetaCryptoState,
    /// `true` if the volume is encrypted (`APFS_FS_UNENCRYPTED` absent, `ENC_ROLLED`, or crypto state set).
    pub is_encrypted: bool,
}

/// Opened APFS container providing volume enumeration and checksum-verified block reads.
pub struct Container<S> {
    src: S,
    superblock: NxSuperblock,
    omap: Omap,
    volumes: Vec<VolumeInfo>,
    sectors_per_block: u64,
}

impl<S: BlockSource> NodeReader for Container<S> {
    fn block_size(&self) -> usize {
        self.superblock.block_size as usize
    }

    fn read_physical_object(&self, paddr: u64, buf: &mut [u8]) -> Result<ObjHeader> {
        read_apfs_block(
            &self.src,
            self.superblock.block_size as usize,
            self.superblock.block_count,
            self.sectors_per_block,
            paddr,
            buf,
        )?;
        verify_object(buf)
    }
}

impl<S: BlockSource> Container<S> {
    /// Opens an APFS container from `src`, scanning the checkpoint descriptor area for the
    /// latest valid `NXSB` superblock by `xid` and validating volume superblocks (`APSB`).
    pub fn open(src: S) -> Result<Self> {
        let sector_size = src.block_size();
        if !(512..=MAX_APFS_BLOCK_SIZE).contains(&sector_size) || !sector_size.is_power_of_two() {
            return Err(Error::Invalid);
        }

        // Read at least 4096 bytes at offset 0 to inspect block 0's nx_superblock_t.
        let probe_len = MIN_APFS_BLOCK_SIZE.max(sector_size);
        let probe_sectors = (probe_len / sector_size) as u64;
        if src.block_count() < probe_sectors {
            return Err(Error::OutOfRange);
        }
        let mut blk0 = vec![0u8; probe_len];
        read_checked(&src, 0, &mut blk0)?;

        if blk0[0x20..0x24] != NX_MAGIC {
            return Err(Error::Corrupt("missing NXSB magic"));
        }
        let bs_u32 = le32(&blk0, 0x24);
        let apfs_bs = usize::try_from(bs_u32).map_err(|_| Error::Corrupt("invalid block size"))?;
        if !(MIN_APFS_BLOCK_SIZE..=MAX_APFS_BLOCK_SIZE).contains(&apfs_bs)
            || !apfs_bs.is_power_of_two()
            || apfs_bs < sector_size
            || !apfs_bs.is_multiple_of(sector_size)
        {
            return Err(Error::Corrupt("invalid nx_block_size"));
        }

        if apfs_bs > blk0.len() {
            let sectors = (apfs_bs / sector_size) as u64;
            if src.block_count() < sectors {
                return Err(Error::OutOfRange);
            }
            blk0.resize(apfs_bs, 0);
            read_checked(&src, 0, &mut blk0)?;
        }

        let hdr0 = verify_object(&blk0)?;
        if hdr0.obj_type() != OBJECT_TYPE_NX_SUPERBLOCK {
            return Err(Error::Corrupt("block 0 is not OBJECT_TYPE_NX_SUPERBLOCK"));
        }
        let sb0 = parse_nx_superblock(&blk0, hdr0)?;

        let sectors_per_block = (apfs_bs / sector_size) as u64;
        let max_apfs_blocks = src.block_count() / sectors_per_block;
        if sb0.block_count == 0 || sb0.block_count > max_apfs_blocks {
            return Err(Error::OutOfRange);
        }

        // Scan the checkpoint descriptor area for the latest valid NXSB by xid.
        let mut best = sb0.clone();
        if sb0.xp_desc_blocks > 0 {
            if sb0.xp_desc_base & (1u64 << 63) != 0 {
                return Err(Error::Unsupported("indirect checkpoint descriptor tree"));
            }
            if sb0.xp_desc_blocks > MAX_XP_DESC_BLOCKS {
                return Err(Error::Corrupt("nx_xp_desc_blocks exceeds bound"));
            }
            let desc_end = sb0
                .xp_desc_base
                .checked_add(u64::from(sb0.xp_desc_blocks))
                .ok_or(Error::OutOfRange)?;
            if desc_end > sb0.block_count {
                return Err(Error::OutOfRange);
            }
            let mut scratch = vec![0u8; apfs_bs];
            for idx in 0..u64::from(sb0.xp_desc_blocks) {
                let paddr = sb0.xp_desc_base + idx;
                read_apfs_block(&src, apfs_bs, sb0.block_count, sectors_per_block, paddr, &mut scratch)?;
                let Ok(hdr) = verify_object(&scratch) else {
                    continue;
                };
                if hdr.obj_type() != OBJECT_TYPE_NX_SUPERBLOCK || scratch[0x20..0x24] != NX_MAGIC {
                    continue;
                }
                if le32(&scratch, 0x24) != bs_u32 {
                    continue;
                }
                let Ok(cand) = parse_nx_superblock(&scratch, hdr) else {
                    continue;
                };
                if cand.block_count == 0 || cand.block_count > max_apfs_blocks {
                    continue;
                }
                if cand.xid > best.xid {
                    best = cand;
                }
            }
        }

        if best.incompatible_features & !SUPPORTED_NX_INCOMPAT != 0 {
            if best.incompatible_features & NX_INCOMPAT_FUSION != 0 {
                return Err(Error::Unsupported("APFS Fusion containers are not supported"));
            }
            return Err(Error::Unsupported("unsupported container incompatible features"));
        }
        if best.omap_oid == 0 || best.omap_oid >= best.block_count {
            return Err(Error::Corrupt("invalid nx_omap_oid"));
        }

        // Bootstrap temporary reader to open container omap and volume superblocks.
        let mut container = Self {
            src,
            superblock: best,
            omap: Omap {
                phys: crate::btree::OmapPhys {
                    om_flags: 0,
                    om_snap_count: 0,
                    om_tree_type: 0,
                    om_tree_oid: 1,
                    om_most_recent_snap: 0,
                },
            },
            volumes: Vec::new(),
            sectors_per_block,
        };

        container.omap = Omap::open(&container, container.superblock.omap_oid)?;

        let mut vols = Vec::new();
        let mut apsb_buf = vec![0u8; apfs_bs];
        for &fs_oid in &container.superblock.fs_oids {
            let val = container.omap.lookup(&container, fs_oid, container.superblock.xid)?;
            if val.ov_size as usize != apfs_bs {
                return Err(Error::Corrupt("volume superblock ov_size mismatch"));
            }
            let hdr = container.read_physical_object(val.ov_paddr, &mut apsb_buf)?;
            if hdr.obj_type() != OBJECT_TYPE_FS {
                return Err(Error::Corrupt("expected OBJECT_TYPE_FS"));
            }
            if apsb_buf[0x20..0x24] != APFS_MAGIC {
                return Err(Error::Corrupt("missing APSB magic"));
            }
            let info = parse_volume_info(&apsb_buf, hdr, vols.len(), fs_oid)?;
            if info.incompatible_features & !SUPPORTED_APFS_INCOMPAT != 0 {
                return Err(Error::Unsupported("unsupported volume incompatible features"));
            }
            vols.push(info);
        }
        container.volumes = vols;

        Ok(container)
    }

    /// Returns the active [`NxSuperblock`].
    pub fn superblock(&self) -> &NxSuperblock {
        &self.superblock
    }

    /// Returns metadata for all volumes in the container.
    pub fn volume_infos(&self) -> &[VolumeInfo] {
        &self.volumes
    }

    /// Returns handles to all volumes in the container.
    pub fn volumes(&self) -> Vec<Volume<'_, S>> {
        self.volumes
            .iter()
            .map(|info| Volume::new(self, info))
            .collect()
    }

    /// Opens the volume at `index` (`0..self.volume_infos().len()`).
    pub fn volume(&self, index: usize) -> Result<Volume<'_, S>> {
        let info = self.volumes.get(index).ok_or(Error::NotFound)?;
        Ok(Volume::new(self, info))
    }

    /// Opens the first volume whose name matches `name`.
    pub fn volume_by_name(&self, name: &str) -> Result<Volume<'_, S>> {
        let info = self
            .volumes
            .iter()
            .find(|v| v.name == name)
            .ok_or(Error::NotFound)?;
        Ok(Volume::new(self, info))
    }

    /// Reads an unverified raw data block (e.g. file extent payload) at physical block `paddr`.
    pub(crate) fn read_data_block(&self, paddr: u64, buf: &mut [u8]) -> Result<()> {
        read_apfs_block(
            &self.src,
            self.superblock.block_size as usize,
            self.superblock.block_count,
            self.sectors_per_block,
            paddr,
            buf,
        )
    }

    /// Consumes the container and returns the underlying [`BlockSource`].
    pub fn into_inner(self) -> S {
        self.src
    }
}

fn read_apfs_block<S: BlockSource + ?Sized>(
    src: &S,
    apfs_bs: usize,
    container_blocks: u64,
    sectors_per_block: u64,
    paddr: u64,
    buf: &mut [u8],
) -> Result<()> {
    if buf.len() != apfs_bs {
        return Err(Error::Invalid);
    }
    if paddr >= container_blocks {
        return Err(Error::OutOfRange);
    }
    let lba = paddr.checked_mul(sectors_per_block).ok_or(Error::OutOfRange)?;
    read_checked(src, lba, buf)
}

fn parse_nx_superblock(buf: &[u8], hdr: ObjHeader) -> Result<NxSuperblock> {
    if buf.len() < 0x500 {
        return Err(Error::Corrupt("NXSB block smaller than superblock layout"));
    }
    let max_fs = le32(buf, 0xB4) as usize;
    let fs_count = max_fs.min(NX_MAX_FILE_SYSTEMS);
    let mut fs_oids = Vec::new();
    for i in 0..fs_count {
        let oid = le64(buf, 0xB8 + i * 8);
        if oid != 0 {
            fs_oids.push(oid);
        }
    }
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&buf[0x48..0x58]);
    Ok(NxSuperblock {
        xid: hdr.o_xid,
        block_size: le32(buf, 0x24),
        block_count: le64(buf, 0x28),
        features: le64(buf, 0x30),
        readonly_compatible_features: le64(buf, 0x38),
        incompatible_features: le64(buf, 0x40),
        uuid,
        xp_desc_blocks: le32(buf, 0x68),
        xp_data_blocks: le32(buf, 0x6C),
        xp_desc_base: le64(buf, 0x70),
        xp_data_base: le64(buf, 0x78),
        omap_oid: le64(buf, 0xA0),
        flags: le64(buf, 0x4F0),
        fs_oids,
    })
}

fn parse_volume_info(buf: &[u8], hdr: ObjHeader, index: usize, fs_oid: u64) -> Result<VolumeInfo> {
    if buf.len() < 0x3D0 {
        return Err(Error::Corrupt("APSB block smaller than volume superblock layout"));
    }
    let fs_index = le32(buf, 0x24);
    let features = le64(buf, 0x28);
    let readonly_compatible_features = le64(buf, 0x30);
    let incompatible_features = le64(buf, 0x38);
    let meta_crypto = MetaCryptoState::parse(&buf[0x60..0x74]);
    let omap_oid = le64(buf, 0x80);
    let root_tree_oid = le64(buf, 0x88);
    let mut uuid = [0u8; 16];
    uuid.copy_from_slice(&buf[0xF0..0x100]);
    let flags = le64(buf, 0x108);

    let raw_name = &buf[0x2C0..0x2C0 + APFS_VOLNAME_LEN];
    let nul_pos = raw_name.iter().position(|&b| b == 0).unwrap_or(raw_name.len());
    let name = core::str::from_utf8(&raw_name[..nul_pos])
        .map_err(|_| Error::Corrupt("invalid UTF-8 volume name"))?;
    let role = le16(buf, 0x3C4);

    let is_encrypted = (flags & APFS_FS_UNENCRYPTED == 0)
        || (incompatible_features & APFS_INCOMPAT_ENC_ROLLED != 0)
        || meta_crypto.indicates_encryption();

    Ok(VolumeInfo {
        index,
        fs_oid,
        fs_index,
        name: String::from(name),
        role,
        flags,
        features,
        readonly_compatible_features,
        incompatible_features,
        uuid,
        omap_oid,
        root_tree_oid,
        xid: hdr.o_xid,
        meta_crypto,
        is_encrypted,
    })
}
