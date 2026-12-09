use vibe_apfs::btree::{
    BTNODE_FIXED_KV_SIZE, BTNODE_LEAF, BTNODE_ROOT, BTREE_INFO_SIZE, BTREE_NODE_HEADER_SIZE,
};
use vibe_apfs::container::{
    APFS_FS_UNENCRYPTED, APFS_INCOMPAT_CASE_INSENSITIVE, APFS_INCOMPAT_NORMALIZATION_INSENSITIVE,
    APFS_MAGIC, APFS_VOL_ROLE_DATA, APFS_VOL_ROLE_SYSTEM, NX_INCOMPAT_VERSION2, NX_MAGIC,
};
use vibe_apfs::fs::drec_name_hash;
use vibe_apfs::gpt::{APFS_PARTITION_TYPE_GUID, Gpt, Guid, crc32};
use vibe_apfs::obj::{
    OBJ_EPHEMERAL, OBJ_PHYSICAL, OBJ_VIRTUAL, OBJECT_TYPE_BTREE, OBJECT_TYPE_BTREE_NODE,
    OBJECT_TYPE_FS, OBJECT_TYPE_FSTREE, OBJECT_TYPE_NX_SUPERBLOCK, OBJECT_TYPE_OMAP, fletcher64,
};
use vibe_apfs::{Container, Error, FileKind, MemBlockSource, ROOT_INO};

const BS: usize = 4096;
const TOTAL_LBAS: u64 = 64;
const PART_FIRST_LBA: u64 = 4;
const PART_LAST_LBA: u64 = 59;
const PART_BLOCKS: u64 = PART_LAST_LBA - PART_FIRST_LBA + 1; // 56 blocks

const APFS_TYPE_INODE: u8 = 3;
const APFS_TYPE_XATTR: u8 = 4;
const APFS_TYPE_FILE_EXTENT: u8 = 8;
const APFS_TYPE_DIR_REC: u8 = 9;

const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;

const DT_DIR: u16 = 4;
const DT_REG: u16 = 8;
const DT_LNK: u16 = 10;

const UF_COMPRESSED: u32 = 0x0000_0020;
const XATTR_DATA_EMBEDDED: u16 = 0x0002;

fn put_u16(buf: &mut [u8], off: usize, val: u16) {
    buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn put_u64(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

fn seal_obj(blk: &mut [u8], oid: u64, xid: u64, otype: u32, osubtype: u32) {
    put_u64(blk, 8, oid);
    put_u64(blk, 16, xid);
    put_u32(blk, 24, otype);
    put_u32(blk, 28, osubtype);
    let cksum = fletcher64(blk).expect("valid block size");
    put_u64(blk, 0, cksum);
}

fn build_j_key(obj_id: u64, obj_type: u8) -> [u8; 8] {
    ((obj_id & 0x0FFF_FFFF_FFFF_FFFF) | (u64::from(obj_type) << 60)).to_le_bytes()
}

fn build_drec_key(dir_ino: u64, name: &str) -> Vec<u8> {
    let hash = drec_name_hash(name, true);
    let name_len = name.len() + 1;
    let len_and_hash = (hash << 10) | (name_len as u32 & 0x03FF);
    let mut k = Vec::with_capacity(12 + name_len);
    k.extend_from_slice(&build_j_key(dir_ino, APFS_TYPE_DIR_REC));
    k.extend_from_slice(&len_and_hash.to_le_bytes());
    k.extend_from_slice(name.as_bytes());
    k.push(0);
    k
}

fn build_drec_val(file_id: u64, kind: u16, date_added: u64) -> Vec<u8> {
    let mut v = vec![0u8; 18];
    put_u64(&mut v, 0, file_id);
    put_u64(&mut v, 8, date_added);
    put_u16(&mut v, 16, kind);
    v
}

fn build_xattr_key(ino: u64, name: &str) -> Vec<u8> {
    let name_len = name.len() + 1;
    let mut k = Vec::with_capacity(10 + name_len);
    k.extend_from_slice(&build_j_key(ino, APFS_TYPE_XATTR));
    k.extend_from_slice(&(name_len as u16).to_le_bytes());
    k.extend_from_slice(name.as_bytes());
    k.push(0);
    k
}

fn build_embedded_xattr_val(payload: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; 4 + payload.len()];
    put_u16(&mut v, 0, XATTR_DATA_EMBEDDED);
    put_u16(&mut v, 2, payload.len() as u16);
    v[4..].copy_from_slice(payload);
    v
}

fn build_extent_key(dstream_id: u64, logical_addr: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(16);
    k.extend_from_slice(&build_j_key(dstream_id, APFS_TYPE_FILE_EXTENT));
    k.extend_from_slice(&logical_addr.to_le_bytes());
    k
}

fn build_extent_val(len_bytes: u64, phys_block: u64, crypto_id: u64) -> Vec<u8> {
    let mut v = vec![0u8; 24];
    put_u64(&mut v, 0, len_bytes);
    put_u64(&mut v, 8, phys_block);
    put_u64(&mut v, 16, crypto_id);
    v
}

struct InodeSpec<'a> {
    parent_id: u64,
    private_id: u64,
    mode: u16,
    nlink_or_children: i32,
    default_protection_class: u32,
    bsd_flags: u32,
    name: Option<&'a str>,
    dstream: Option<(u64, u64, u64)>, // (size, alloced_size, default_crypto_id)
}

fn build_inode_val(spec: &InodeSpec<'_>) -> Vec<u8> {
    let mut base = vec![0u8; 92];
    put_u64(&mut base, 0, spec.parent_id);
    put_u64(&mut base, 8, spec.private_id);
    put_u64(&mut base, 16, 1_700_000_000_000_000_000);
    put_u64(&mut base, 24, 1_700_000_001_000_000_000);
    put_u64(&mut base, 32, 1_700_000_002_000_000_000);
    put_u64(&mut base, 40, 1_700_000_003_000_000_000);
    put_u32(&mut base, 56, spec.nlink_or_children as u32);
    put_u32(&mut base, 60, spec.default_protection_class);
    put_u32(&mut base, 68, spec.bsd_flags);
    put_u32(&mut base, 72, 501);
    put_u32(&mut base, 76, 20);
    put_u16(&mut base, 80, spec.mode);

    let mut exts: Vec<(u8, Vec<u8>)> = Vec::new();
    if let Some(name) = spec.name {
        let mut b = name.as_bytes().to_vec();
        b.push(0);
        exts.push((4, b));
    }
    if let Some((size, alloced, crypto)) = spec.dstream {
        let mut ds = vec![0u8; 40];
        put_u64(&mut ds, 0, size);
        put_u64(&mut ds, 8, alloced);
        put_u64(&mut ds, 16, crypto);
        exts.push((8, ds));
    }
    if exts.is_empty() {
        return base;
    }

    let mut padded_data = Vec::new();
    for (_, d) in &exts {
        padded_data.extend_from_slice(d);
        while !padded_data.len().is_multiple_of(8) {
            padded_data.push(0);
        }
    }
    base.extend_from_slice(&(exts.len() as u16).to_le_bytes());
    base.extend_from_slice(&(padded_data.len() as u16).to_le_bytes());
    for (xtype, d) in &exts {
        base.push(*xtype);
        base.push(0);
        base.extend_from_slice(&(d.len() as u16).to_le_bytes());
    }
    base.extend_from_slice(&padded_data);
    base
}

struct BTreeNodeSpec {
    oid: u64,
    xid: u64,
    otype: u32,
    osubtype: u32,
    flags: u16,
    level: u16,
    root_info: Option<(u32, u32, u64, u64)>, // (fixed_k, fixed_v, total_keys, total_nodes)
}

fn build_btree_node(spec: BTreeNodeSpec, entries: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut blk = vec![0u8; BS];
    let is_root = spec.flags & BTNODE_ROOT != 0;
    let is_fixed = spec.flags & BTNODE_FIXED_KV_SIZE != 0;
    let entry_sz = if is_fixed { 4 } else { 8 };
    let toc_len = entries.len() * entry_sz;
    let key_area_base = BTREE_NODE_HEADER_SIZE + toc_len;
    let val_area_end = if is_root { BS - BTREE_INFO_SIZE } else { BS };

    put_u16(&mut blk, 32, spec.flags);
    put_u16(&mut blk, 34, spec.level);
    put_u32(&mut blk, 36, entries.len() as u32);
    put_u16(&mut blk, 40, 0);
    put_u16(&mut blk, 42, toc_len as u16);

    let mut k_cur = 0usize;
    let mut v_cur = 0usize;
    let mut max_k = 0u32;
    let mut max_v = 0u32;

    for (idx, (k, v)) in entries.iter().enumerate() {
        max_k = max_k.max(k.len() as u32);
        max_v = max_v.max(v.len() as u32);

        let k_off = k_cur;
        blk[key_area_base + k_off..key_area_base + k_off + k.len()].copy_from_slice(k);
        k_cur += k.len();

        v_cur += v.len();
        let v_off = v_cur;
        let v_start = val_area_end - v_off;
        blk[v_start..v_start + v.len()].copy_from_slice(v);

        let toc_pos = BTREE_NODE_HEADER_SIZE + idx * entry_sz;
        if is_fixed {
            put_u16(&mut blk, toc_pos, k_off as u16);
            put_u16(&mut blk, toc_pos + 2, v_off as u16);
        } else {
            put_u16(&mut blk, toc_pos, k_off as u16);
            put_u16(&mut blk, toc_pos + 2, k.len() as u16);
            put_u16(&mut blk, toc_pos + 4, v_off as u16);
            put_u16(&mut blk, toc_pos + 6, v.len() as u16);
        }
        assert!(key_area_base + k_cur <= val_area_end - v_cur);
    }

    if let Some((fk, fv, total_keys, total_nodes)) = spec.root_info {
        let info = &mut blk[BS - BTREE_INFO_SIZE..BS];
        put_u32(info, 0, 0);
        put_u32(info, 4, BS as u32);
        put_u32(info, 8, fk);
        put_u32(info, 12, fv);
        put_u32(info, 16, max_k);
        put_u32(info, 20, max_v);
        put_u64(info, 24, total_keys);
        put_u64(info, 32, total_nodes);
    }

    seal_obj(&mut blk, spec.oid, spec.xid, spec.otype, spec.osubtype);
    blk
}

fn build_omap_root(oid: u64, xid: u64, mappings: &[(u64, u64)]) -> Vec<u8> {
    let mut storage = Vec::with_capacity(mappings.len());
    for &(virt_oid, paddr) in mappings {
        let mut k = [0u8; 16];
        put_u64(&mut k, 0, virt_oid);
        put_u64(&mut k, 8, xid);
        let mut v = [0u8; 16];
        put_u32(&mut v, 0, 0);
        put_u32(&mut v, 4, BS as u32);
        put_u64(&mut v, 8, paddr);
        storage.push((k, v));
    }
    let refs: Vec<(&[u8], &[u8])> = storage.iter().map(|(k, v)| (&k[..], &v[..])).collect();
    build_btree_node(
        BTreeNodeSpec {
            oid,
            xid,
            otype: OBJECT_TYPE_BTREE | OBJ_PHYSICAL,
            osubtype: OBJECT_TYPE_OMAP,
            flags: BTNODE_ROOT | BTNODE_LEAF | BTNODE_FIXED_KV_SIZE,
            level: 0,
            root_info: Some((16, 16, mappings.len() as u64, 1)),
        },
        &refs,
    )
}

fn build_omap_phys(paddr: u64, xid: u64, root_paddr: u64) -> Vec<u8> {
    let mut blk = vec![0u8; BS];
    put_u32(&mut blk, 32, 0);
    put_u32(&mut blk, 36, 0);
    put_u32(&mut blk, 40, OBJECT_TYPE_BTREE | OBJ_PHYSICAL);
    put_u64(&mut blk, 48, root_paddr);
    seal_obj(&mut blk, paddr, xid, OBJECT_TYPE_OMAP | OBJ_PHYSICAL, 0);
    blk
}

fn build_nx_superblock(xid: u64, omap_oid: u64, fs_oids: &[u64]) -> Vec<u8> {
    let mut blk = vec![0u8; BS];
    blk[0x20..0x24].copy_from_slice(&NX_MAGIC);
    put_u32(&mut blk, 0x24, BS as u32);
    put_u64(&mut blk, 0x28, PART_BLOCKS);
    put_u64(&mut blk, 0x40, NX_INCOMPAT_VERSION2);
    blk[0x48..0x58].copy_from_slice(&[0xA1; 16]);
    put_u32(&mut blk, 0x68, 2); // xp_desc_blocks = 2 (blocks 1..3)
    put_u32(&mut blk, 0x6C, 2); // xp_data_blocks = 2
    put_u64(&mut blk, 0x70, 1); // xp_desc_base
    put_u64(&mut blk, 0x78, 14); // xp_data_base
    put_u64(&mut blk, 0xA0, omap_oid);
    put_u32(&mut blk, 0xB4, fs_oids.len() as u32);
    for (i, &oid) in fs_oids.iter().enumerate() {
        put_u64(&mut blk, 0xB8 + i * 8, oid);
    }
    seal_obj(&mut blk, 1, xid, OBJECT_TYPE_NX_SUPERBLOCK | OBJ_EPHEMERAL, 0);
    blk
}

struct VolumeSpec<'a> {
    fs_oid: u64,
    xid: u64,
    fs_index: u32,
    name: &'a str,
    role: u16,
    unencrypted: bool,
    omap_oid: u64,
    root_tree_oid: u64,
}

fn build_volume_superblock(spec: VolumeSpec<'_>) -> Vec<u8> {
    let mut blk = vec![0u8; BS];
    blk[0x20..0x24].copy_from_slice(&APFS_MAGIC);
    put_u32(&mut blk, 0x24, spec.fs_index);
    put_u64(
        &mut blk,
        0x38,
        APFS_INCOMPAT_CASE_INSENSITIVE | APFS_INCOMPAT_NORMALIZATION_INSENSITIVE,
    );
    // meta_crypto at 0x60: version 5.0, cpflags = 0, persistent_class = 0
    put_u16(&mut blk, 0x60, 5);
    put_u64(&mut blk, 0x80, spec.omap_oid);
    put_u64(&mut blk, 0x88, spec.root_tree_oid);
    blk[0xF0..0x100].copy_from_slice(&[0xB0 + spec.fs_index as u8; 16]);
    put_u64(
        &mut blk,
        0x108,
        if spec.unencrypted { APFS_FS_UNENCRYPTED } else { 0 },
    );
    blk[0x2C0..0x2C0 + spec.name.len()].copy_from_slice(spec.name.as_bytes());
    put_u16(&mut blk, 0x3C4, spec.role);
    seal_obj(&mut blk, spec.fs_oid, spec.xid, OBJECT_TYPE_FS | OBJ_VIRTUAL, 0);
    blk
}

fn compare_fs_keys(a: &[u8], b: &[u8]) -> core::cmp::Ordering {
    let ra = u64::from_le_bytes(a[0..8].try_into().unwrap());
    let rb = u64::from_le_bytes(b[0..8].try_into().unwrap());
    let ida = ra & 0x0FFF_FFFF_FFFF_FFFF;
    let idb = rb & 0x0FFF_FFFF_FFFF_FFFF;
    let tya = ((ra >> 60) & 0xF) as u8;
    let tyb = ((rb >> 60) & 0xF) as u8;
    ida.cmp(&idb).then_with(|| tya.cmp(&tyb)).then_with(|| {
        match tya {
            APFS_TYPE_XATTR => a[10..].cmp(&b[10..]),
            APFS_TYPE_FILE_EXTENT => {
                let la = u64::from_le_bytes(a[8..16].try_into().unwrap());
                let lb = u64::from_le_bytes(b[8..16].try_into().unwrap());
                la.cmp(&lb)
            }
            APFS_TYPE_DIR_REC => {
                let ha = u32::from_le_bytes(a[8..12].try_into().unwrap()) >> 10;
                let hb = u32::from_le_bytes(b[8..12].try_into().unwrap()) >> 10;
                ha.cmp(&hb).then_with(|| {
                    let sa = core::str::from_utf8(&a[12..a.len() - 1]).unwrap();
                    let sb = core::str::from_utf8(&b[12..b.len() - 1]).unwrap();
                    sa.to_ascii_lowercase().cmp(&sb.to_ascii_lowercase())
                })
            }
            _ => a.cmp(b),
        }
    })
}

fn write_gpt_and_mbr(disk: &mut [u8]) {
    let lba = |idx: u64| -> usize { (idx as usize) * BS };
    // Protective MBR at LBA 0.
    let mbr = &mut disk[lba(0)..lba(1)];
    mbr[446 + 4] = 0xEE;
    put_u32(mbr, 446 + 8, 1);
    put_u32(mbr, 446 + 12, (TOTAL_LBAS - 1) as u32);
    mbr[510] = 0x55;
    mbr[511] = 0xAA;

    // Build partition entry array (16 * 128 = 2048 bytes).
    let mut entries = vec![0u8; 16 * 128];
    entries[0..16].copy_from_slice(&APFS_PARTITION_TYPE_GUID.0);
    let unique = Guid::from_fields(0x1122_3344, 0x5566, 0x7788, [0x99; 8]);
    entries[16..32].copy_from_slice(&unique.0);
    put_u64(&mut entries, 32, PART_FIRST_LBA);
    put_u64(&mut entries, 40, PART_LAST_LBA);
    put_u64(&mut entries, 48, 0);
    for (i, ch) in "VibeAPFS".encode_utf16().enumerate() {
        put_u16(&mut entries, 56 + i * 2, ch);
    }
    let array_crc = crc32(&entries);

    // Primary entry array at LBA 2; Backup entry array at LBA 61.
    disk[lba(2)..lba(2) + entries.len()].copy_from_slice(&entries);
    disk[lba(61)..lba(61) + entries.len()].copy_from_slice(&entries);

    let disk_guid = Guid::from_fields(0xDEAD_BEEF, 0xCAFE, 0xBABE, [0x42; 8]);
    let write_hdr = |buf: &mut [u8], my_lba: u64, alt_lba: u64, part_lba: u64| {
        buf[0..8].copy_from_slice(b"EFI PART");
        put_u32(buf, 8, 0x0001_0000);
        put_u32(buf, 12, 92);
        put_u64(buf, 24, my_lba);
        put_u64(buf, 32, alt_lba);
        put_u64(buf, 40, PART_FIRST_LBA);
        put_u64(buf, 48, PART_LAST_LBA);
        buf[56..72].copy_from_slice(&disk_guid.0);
        put_u64(buf, 72, part_lba);
        put_u32(buf, 80, 16);
        put_u32(buf, 84, 128);
        put_u32(buf, 88, array_crc);
        let hcrc = crc32(&buf[..92]);
        put_u32(buf, 16, hcrc);
    };
    write_hdr(&mut disk[lba(1)..lba(2)], 1, TOTAL_LBAS - 1, 2);
    write_hdr(&mut disk[lba(63)..lba(64)], TOTAL_LBAS - 1, 1, 61);
}

fn build_synthetic_gpt_apfs_disk() -> Vec<u8> {
    let mut disk = vec![0u8; (TOTAL_LBAS as usize) * BS];
    write_gpt_and_mbr(&mut disk);

    let put_part_blk = |disk: &mut [u8], paddr: u64, blk: &[u8]| {
        let off = ((PART_FIRST_LBA + paddr) as usize) * BS;
        disk[off..off + BS].copy_from_slice(blk);
    };

    // Stale NXSB at block 0 (xid=1) overridden by checkpoint descriptor block 1 (xid=2).
    put_part_blk(&mut disk, 0, &build_nx_superblock(1, 3, &[0x400]));
    put_part_blk(&mut disk, 1, &build_nx_superblock(2, 3, &[0x400, 0x401]));
    // Block 2 intentionally zeroed to verify checkpoint scan skips bad descriptor blocks.

    // Container Omap (paddr 3 -> root paddr 4) mapping Volume 0 (0x400->5) and Volume 1 (0x401->6).
    put_part_blk(&mut disk, 3, &build_omap_phys(3, 2, 4));
    put_part_blk(&mut disk, 4, &build_omap_root(4, 2, &[(0x400, 5), (0x401, 6)]));

    // Volume 0: Encrypted Data volume.
    put_part_blk(
        &mut disk,
        5,
        &build_volume_superblock(VolumeSpec {
            fs_oid: 0x400,
            xid: 2,
            fs_index: 0,
            name: "DataEnc",
            role: APFS_VOL_ROLE_DATA,
            unencrypted: false,
            omap_oid: 0,
            root_tree_oid: 0,
        }),
    );

    // Volume 1: Unencrypted System volume (omap=7->8, root_tree_oid=0x500).
    put_part_blk(
        &mut disk,
        6,
        &build_volume_superblock(VolumeSpec {
            fs_oid: 0x401,
            xid: 2,
            fs_index: 1,
            name: "System",
            role: APFS_VOL_ROLE_SYSTEM,
            unencrypted: true,
            omap_oid: 7,
            root_tree_oid: 0x500,
        }),
    );
    put_part_blk(&mut disk, 7, &build_omap_phys(7, 2, 8));
    put_part_blk(
        &mut disk,
        8,
        &build_omap_root(8, 2, &[(0x500, 9), (0x501, 10), (0x502, 11)]),
    );

    // File blocks for `etc/greeting.txt`:
    // Logical 0..4096 at paddr 12, logical 4096..8192 sparse gap, logical 8192..12288 at paddr 13.
    let mut blk12 = [0u8; BS];
    for (i, b) in blk12.iter_mut().enumerate() {
        *b = b'A' + (i % 26) as u8;
    }
    let mut blk13 = [0u8; BS];
    for (i, b) in blk13.iter_mut().enumerate() {
        *b = b'0' + (i % 10) as u8;
    }
    put_part_blk(&mut disk, 12, &blk12);
    put_part_blk(&mut disk, 13, &blk13);

    // Assemble Volume 1 FSTree records and sort in exact APFS key order.
    let mut recs: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (
            build_j_key(ROOT_INO, APFS_TYPE_INODE).to_vec(),
            build_inode_val(&InodeSpec {
                parent_id: 1,
                private_id: ROOT_INO,
                mode: S_IFDIR | 0o755,
                nlink_or_children: 4,
                default_protection_class: 0,
                bsd_flags: 0,
                name: Some("root"),
                dstream: None,
            }),
        ),
        (
            build_drec_key(ROOT_INO, "etc"),
            build_drec_val(16, DT_DIR, 100),
        ),
        (
            build_drec_key(ROOT_INO, "link"),
            build_drec_val(17, DT_LNK, 101),
        ),
        (
            build_drec_key(ROOT_INO, "comp.bin"),
            build_drec_val(18, DT_REG, 102),
        ),
        (
            build_drec_key(ROOT_INO, "secret.bin"),
            build_drec_val(19, DT_REG, 103),
        ),
        (
            build_j_key(16, APFS_TYPE_INODE).to_vec(),
            build_inode_val(&InodeSpec {
                parent_id: ROOT_INO,
                private_id: 16,
                mode: S_IFDIR | 0o755,
                nlink_or_children: 1,
                default_protection_class: 0,
                bsd_flags: 0,
                name: Some("etc"),
                dstream: None,
            }),
        ),
        (
            build_drec_key(16, "greeting.txt"),
            build_drec_val(20, DT_REG, 104),
        ),
        (
            build_j_key(17, APFS_TYPE_INODE).to_vec(),
            build_inode_val(&InodeSpec {
                parent_id: ROOT_INO,
                private_id: 17,
                mode: S_IFLNK | 0o777,
                nlink_or_children: 1,
                default_protection_class: 0,
                bsd_flags: 0,
                name: Some("link"),
                dstream: None,
            }),
        ),
        (
            build_xattr_key(17, "com.apple.fs.symlink"),
            build_embedded_xattr_val(b"etc/greeting.txt\0"),
        ),
        (
            build_j_key(18, APFS_TYPE_INODE).to_vec(),
            build_inode_val(&InodeSpec {
                parent_id: ROOT_INO,
                private_id: 18,
                mode: S_IFREG | 0o644,
                nlink_or_children: 1,
                default_protection_class: 0,
                bsd_flags: UF_COMPRESSED,
                name: Some("comp.bin"),
                dstream: Some((128, 0, 0)),
            }),
        ),
        (
            build_j_key(19, APFS_TYPE_INODE).to_vec(),
            build_inode_val(&InodeSpec {
                parent_id: ROOT_INO,
                private_id: 19,
                mode: S_IFREG | 0o600,
                nlink_or_children: 1,
                default_protection_class: 1, // protected class
                bsd_flags: 0,
                name: Some("secret.bin"),
                dstream: Some((16, 4096, 99)),
            }),
        ),
        (
            build_j_key(20, APFS_TYPE_INODE).to_vec(),
            build_inode_val(&InodeSpec {
                parent_id: 16,
                private_id: 20,
                mode: S_IFREG | 0o644,
                nlink_or_children: 1,
                default_protection_class: 0,
                bsd_flags: 0,
                name: Some("greeting.txt"),
                dstream: Some((3 * BS as u64, 2 * BS as u64, 0)),
            }),
        ),
        (build_extent_key(20, 0), build_extent_val(BS as u64, 12, 0)),
        (
            build_extent_key(20, 2 * BS as u64),
            build_extent_val(BS as u64, 13, 0),
        ),
    ];
    recs.sort_by(|a, b| compare_fs_keys(&a.0, &b.0));

    // Split inside ROOT_INO's DIR_REC entries (indices 1..=4) so read_dir traverses across
    // leaf1 -> leaf2 and tests internal-node equal-prefix separator descent in seek_ge.
    let split = 3usize;
    assert_eq!(
        u64::from_le_bytes(recs[split].0[0..8].try_into().unwrap()) & 0x0FFF_FFFF_FFFF_FFFF,
        ROOT_INO
    );
    let leaf1_refs: Vec<(&[u8], &[u8])> =
        recs[..split].iter().map(|(k, v)| (&k[..], &v[..])).collect();
    let leaf2_refs: Vec<(&[u8], &[u8])> =
        recs[split..].iter().map(|(k, v)| (&k[..], &v[..])).collect();

    put_part_blk(
        &mut disk,
        10,
        &build_btree_node(
            BTreeNodeSpec {
                oid: 0x501,
                xid: 2,
                otype: OBJECT_TYPE_BTREE_NODE | OBJ_VIRTUAL,
                osubtype: OBJECT_TYPE_FSTREE,
                flags: BTNODE_LEAF,
                level: 0,
                root_info: None,
            },
            &leaf1_refs,
        ),
    );
    put_part_blk(
        &mut disk,
        11,
        &build_btree_node(
            BTreeNodeSpec {
                oid: 0x502,
                xid: 2,
                otype: OBJECT_TYPE_BTREE_NODE | OBJ_VIRTUAL,
                osubtype: OBJECT_TYPE_FSTREE,
                flags: BTNODE_LEAF,
                level: 0,
                root_info: None,
            },
            &leaf2_refs,
        ),
    );

    let root_entries = [
        (&recs[0].0[..], &0x501u64.to_le_bytes()[..]),
        (&recs[split].0[..], &0x502u64.to_le_bytes()[..]),
    ];
    put_part_blk(
        &mut disk,
        9,
        &build_btree_node(
            BTreeNodeSpec {
                oid: 0x500,
                xid: 2,
                otype: OBJECT_TYPE_BTREE | OBJ_VIRTUAL,
                osubtype: OBJECT_TYPE_FSTREE,
                flags: BTNODE_ROOT,
                level: 1,
                root_info: Some((0, 0, recs.len() as u64, 3)),
            },
            &root_entries,
        ),
    );

    disk
}

#[test]
fn gpt_and_apfs_end_to_end_read_only_and_security_guards() {
    let raw = build_synthetic_gpt_apfs_disk();
    let disk = MemBlockSource::new(raw, BS).unwrap();

    // 1. Parse GPT, discover APFS partition, and slice cleanly into Container.
    let gpt = Gpt::open(&disk).unwrap();
    assert!(!gpt.used_backup);
    let apfs_part = gpt.apfs_partitions().next().unwrap();
    assert_eq!(apfs_part.name, "VibeAPFS");
    let slice = apfs_part.slice(&disk).unwrap();

    let container = Container::open(slice).unwrap();
    // Checkpoint descriptor scan must pick xid=2 over stale block 0 xid=1.
    assert_eq!(container.superblock().xid, 2);
    assert_eq!(container.volumes().len(), 2);

    // 2. Encrypted volume fails cleanly with Error::Encrypted on read.
    let vol_enc = container.volume_by_name("DataEnc").unwrap();
    assert!(vol_enc.is_encrypted());
    let mut tmp = [0u8; 16];
    assert_eq!(vol_enc.read(ROOT_INO, 0, &mut tmp), Err(Error::Encrypted));

    // 3. Unencrypted volume: directory listing across multi-level B-tree, lookup, stat.
    let sys = container.volume_by_name("System").unwrap();
    assert!(!sys.is_encrypted());
    let mut entries = sys.read_dir(ROOT_INO).unwrap();
    entries.sort_by(|a, b| a.name.cmp(&b.name));
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["comp.bin", "etc", "link", "secret.bin"]);

    // Case-insensitive lookup works across B-tree leaves.
    let file_ino = sys.lookup("/ETC/GREETING.TXT").unwrap();
    let st = sys.stat(file_ino).unwrap();
    assert_eq!(st.kind, FileKind::File);
    assert_eq!(st.size, 3 * BS as u64);

    // Multi-block + unmapped sparse hole read across block boundaries.
    let mut span = vec![0u8; 8192];
    let n = sys.read(file_ino, 2048, &mut span).unwrap();
    assert_eq!(n, 8192);
    for (i, &b) in span[0..2048].iter().enumerate() {
        assert_eq!(b, b'A' + ((2048 + i) % 26) as u8);
    }
    assert!(span[2048..6144].iter().all(|&b| b == 0));
    for (i, &b) in span[6144..8192].iter().enumerate() {
        assert_eq!(b, b'0' + (i % 10) as u8);
    }

    // 4. Symlink never followed; compressed and encrypted files rejected cleanly.
    let sym_ino = sys.lookup("/link").unwrap();
    assert_eq!(sys.read_symlink(sym_ino).unwrap(), "etc/greeting.txt");
    assert_eq!(sys.read(sym_ino, 0, &mut tmp), Err(Error::IsSymlink));
    assert_eq!(sys.lookup("/link/greeting.txt"), Err(Error::NotDir));

    let comp_ino = sys.lookup("/comp.bin").unwrap();
    assert_eq!(
        sys.read(comp_ino, 0, &mut tmp),
        Err(Error::Unsupported("compressed file (com.apple.decmpfs)"))
    );

    let secret_ino = sys.lookup("/secret.bin").unwrap();
    assert_eq!(sys.read(secret_ino, 0, &mut tmp), Err(Error::Encrypted));
}

#[test]
fn corrupted_metadata_checksum_and_backup_gpt_fallback() {
    // Flip 1 bit in Volume 1's root FS B-tree node (paddr 9 in partition) -> BadChecksum.
    let mut bad_meta = build_synthetic_gpt_apfs_disk();
    bad_meta[((PART_FIRST_LBA + 9) as usize) * BS + 100] ^= 0x01;
    let disk_bad = MemBlockSource::new(bad_meta, BS).unwrap();
    let gpt_bad = Gpt::open(&disk_bad).unwrap();
    let part_bad = gpt_bad.apfs_partitions().next().unwrap();
    let container_bad = Container::open(part_bad.slice(&disk_bad).unwrap()).unwrap();
    let sys_bad = container_bad.volume_by_name("System").unwrap();
    assert_eq!(sys_bad.read_dir(ROOT_INO), Err(Error::BadChecksum));

    // Corrupt primary GPT header (LBA 1) -> Gpt::open falls back cleanly to backup GPT (LBA 63).
    let mut bad_gpt = build_synthetic_gpt_apfs_disk();
    bad_gpt[BS + 24] ^= 0xFF;
    let disk_bk = MemBlockSource::new(bad_gpt, BS).unwrap();
    let gpt_bk = Gpt::open(&disk_bk).unwrap();
    assert!(gpt_bk.used_backup);
    let part_bk = gpt_bk.apfs_partitions().next().unwrap();
    let container_bk = Container::open(part_bk.slice(&disk_bk).unwrap()).unwrap();
    let sys_bk = container_bk.volume_by_name("System").unwrap();
    assert!(sys_bk.lookup("/etc/greeting.txt").is_ok());
}
