//! APFS file-system B-tree records, volumes, directories, files, sparse extents, xattrs,
//! and symlinks.
//!
//! Reference: Apple File System Reference, sections "File-System Objects" (`j_key_t`,
//! `j_inode_key_t`, `j_inode_val_t`, `j_drec_key_t`, `j_drec_hashed_key_t`, `j_drec_val_t`,
//! `j_file_extent_key_t`, `j_file_extent_val_t`, `j_xattr_key_t`, `j_xattr_val_t`,
//! `j_dstream_t`, `j_crypto_key_t`, `j_crypto_val_t`) and "Extended Fields" (`xf_blob_t`,
//! `x_field_t`).

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

use crate::block::BlockSource;
use crate::btree::{BTreeCursor, NodeReader, Omap, TreeResolver, lookup_le};
use crate::container::{
    APFS_INCOMPAT_CASE_INSENSITIVE, APFS_INCOMPAT_NORMALIZATION_INSENSITIVE, Container,
    PROTECTION_CLASS_DIR_NONE, PROTECTION_CLASS_F, VolumeInfo,
};
use crate::obj::{le16, le32, le64};
use crate::{Error, Result};

/// Inode number type.
pub type Ino = u64;

/// Root directory inode number (`ROOT_DIR_INO_NUM`).
pub const ROOT_INO: Ino = 2;

/// Maximum UTF-8 length in bytes of a single path component.
pub const MAX_NAME_LEN: usize = 255;
/// Maximum number of components in a path passed to [`Volume::lookup`].
pub const MAX_PATH_COMPONENTS: usize = 256;
/// Maximum directory entries returned by [`Volume::read_dir`].
pub const MAX_DIR_ENTRIES: usize = 65_536;
/// Maximum file extents traversed in a single [`Volume::read`] call.
pub const MAX_EXTENTS_PER_READ: usize = 65_536;
/// Maximum inline/stream xattr payload read by [`Volume::read_xattr`].
pub const MAX_XATTR_LEN: usize = 65_536;
/// Maximum symlink target length in bytes.
pub const MAX_SYMLINK_LEN: usize = 4096;

const OBJ_ID_MASK: u64 = 0x0FFF_FFFF_FFFF_FFFF;
const OBJ_TYPE_SHIFT: u32 = 60;

/// FS object types (`j_obj_types`).
const APFS_TYPE_INODE: u8 = 3;
const APFS_TYPE_XATTR: u8 = 4;
const APFS_TYPE_DSTREAM_ID: u8 = 6;
const APFS_TYPE_CRYPTO_STATE: u8 = 7;
const APFS_TYPE_FILE_EXTENT: u8 = 8;
const APFS_TYPE_DIR_REC: u8 = 9;

/// Inode mode bits (`S_IFMT`).
const S_IFMT: u16 = 0o170000;
const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;

/// Directory entry type values (`DT_*`).
const DREC_TYPE_MASK: u16 = 0x000F;
const DT_DIR: u16 = 4;
const DT_REG: u16 = 8;
const DT_LNK: u16 = 10;

/// Inode internal flags.
const INODE_IS_SPARSE: u64 = 0x0000_0100;
const INODE_HAS_COMPRESSION: u64 = 0x0000_2000;
/// BSD flag indicating `com.apple.decmpfs` compression (`UF_COMPRESSED`).
const UF_COMPRESSED: u32 = 0x0000_0020;

/// Inode extended field types (`INO_EXT_TYPE_*`).
const INO_EXT_TYPE_NAME: u8 = 4;
const INO_EXT_TYPE_DSTREAM: u8 = 8;
const INO_EXT_TYPE_SPARSE_BYTES: u8 = 13;

/// Directory record hashed key masks.
const J_DREC_LEN_MASK: u32 = 0x0000_03FF;
const J_DREC_HASH_SHIFT: u32 = 10;

/// File extent length/flag masks.
const J_FILE_EXTENT_LEN_MASK: u64 = 0x00FF_FFFF_FFFF_FFFF;

/// Extended attribute flags.
const XATTR_DATA_STREAM: u16 = 0x0001;
const XATTR_DATA_EMBEDDED: u16 = 0x0002;

/// Extended attribute name for Apple compressed files.
pub const XATTR_DECMPFS: &str = "com.apple.decmpfs";
/// Extended attribute name storing APFS symlink targets.
pub const XATTR_SYMLINK: &str = "com.apple.fs.symlink";

/// File type reported by [`Stat`] and [`DirEntry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// Regular file.
    File,
    /// Directory.
    Dir,
    /// Symbolic link (never followed by the library).
    Symlink,
    /// FIFO, socket, device node, or unknown type.
    Other,
}

/// File or directory metadata returned by [`Volume::stat`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stat {
    /// Inode number.
    pub ino: Ino,
    /// Parent directory inode number.
    pub parent_id: Ino,
    /// Private/dstream identifier (`private_id`).
    pub private_id: Ino,
    /// File type.
    pub kind: FileKind,
    /// POSIX mode bits (`mode`).
    pub mode: u16,
    /// Logical size in bytes (`dstream.size` for regular files; 0 for directories).
    pub size: u64,
    /// Allocated bytes on disk (`dstream.alloced_size`).
    pub alloced_size: u64,
    /// Sparse bytes reported in extended field (`INO_EXT_TYPE_SPARSE_BYTES`).
    pub sparse_bytes: u64,
    /// Link count (files) or child count (directories).
    pub nlink_or_children: i32,
    /// Owner UID.
    pub uid: u32,
    /// Group GID.
    pub gid: u32,
    /// Creation timestamp (nanoseconds since Unix epoch).
    pub create_time: u64,
    /// Modification timestamp (nanoseconds since Unix epoch).
    pub mod_time: u64,
    /// Status change timestamp (nanoseconds since Unix epoch).
    pub change_time: u64,
    /// Access timestamp (nanoseconds since Unix epoch).
    pub access_time: u64,
    /// BSD flags.
    pub bsd_flags: u32,
    /// APFS inode internal flags.
    pub internal_flags: u64,
    /// Default data protection class.
    pub default_protection_class: u32,
    /// `true` if per-file protection or crypto state indicates encryption.
    pub is_encrypted: bool,
    /// `true` if `com.apple.decmpfs` / compression flags are set.
    pub is_compressed: bool,
    /// `true` if `INODE_IS_SPARSE` or `sparse_bytes > 0`.
    pub is_sparse: bool,
    /// Optional name stored in `INO_EXT_TYPE_NAME`.
    pub name: Option<String>,
}

/// One entry returned by [`Volume::read_dir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    /// Target inode number (`file_id`).
    pub inode: Ino,
    /// Entry kind (`DT_*` decoded).
    pub kind: FileKind,
    /// Entry name (UTF-8).
    pub name: String,
    /// Timestamp when the entry was added (nanoseconds since Unix epoch).
    pub date_added: u64,
}

/// Data stream metadata (`j_dstream_t`, 40 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Dstream {
    size: u64,
    alloced_size: u64,
    default_crypto_id: u64,
}

#[derive(Clone, Debug)]
struct InodeRecord {
    stat: Stat,
    dstream: Option<Dstream>,
}

/// Handle to a single volume inside a [`Container`].
pub struct Volume<'a, S> {
    container: &'a Container<S>,
    info: &'a VolumeInfo,
}

impl<'a, S: BlockSource> Volume<'a, S> {
    pub(crate) fn new(container: &'a Container<S>, info: &'a VolumeInfo) -> Self {
        Self { container, info }
    }

    /// Volume metadata parsed from `APSB`.
    pub fn info(&self) -> &VolumeInfo {
        self.info
    }

    /// Volume name.
    pub fn name(&self) -> &str {
        &self.info.name
    }

    /// Volume role (`APFS_VOL_ROLE_*`).
    pub fn role(&self) -> u16 {
        self.info.role
    }

    /// Volume flags (`APFS_FS_*`).
    pub fn flags(&self) -> u64 {
        self.info.flags
    }

    /// Volume UUID.
    pub fn uuid(&self) -> [u8; 16] {
        self.info.uuid
    }

    /// Returns `true` if the volume superblock indicates encryption.
    pub fn is_encrypted(&self) -> bool {
        self.info.is_encrypted
    }

    /// Returns the volume's root directory inode number ([`ROOT_INO`] = 2).
    pub fn root(&self) -> Ino {
        ROOT_INO
    }

    fn open_omap(&self) -> Result<Omap> {
        if self.info.omap_oid == 0 || self.info.omap_oid >= self.container.superblock().block_count {
            return Err(Error::Corrupt("invalid volume apfs_omap_oid"));
        }
        Omap::open(self.container, self.info.omap_oid)
    }

    fn is_case_insensitive(&self) -> bool {
        self.info.incompatible_features & APFS_INCOMPAT_CASE_INSENSITIVE != 0
    }

    fn is_hashed_drec_volume(&self) -> bool {
        self.info.incompatible_features
            & (APFS_INCOMPAT_CASE_INSENSITIVE | APFS_INCOMPAT_NORMALIZATION_INSENSITIVE)
            != 0
    }

    /// Resolves a path from the root directory (`"/"` returns [`ROOT_INO`]).
    ///
    /// Symlinks in intermediate path components are **never followed** and fail with
    /// [`Error::NotDir`]; if the final component is a symlink, its own inode is returned.
    pub fn lookup(&self, path: &str) -> Result<Ino> {
        let mut cur = ROOT_INO;
        let mut components = 0usize;
        let omap = self.open_omap()?;

        // Verify root exists and is a directory when resolving "/".
        let root_ino = self.read_inode_with(&omap, ROOT_INO)?;
        if root_ino.stat.kind != FileKind::Dir {
            return Err(Error::Corrupt("root inode is not a directory"));
        }

        for part in path.split('/') {
            components += 1;
            if components > MAX_PATH_COMPONENTS {
                return Err(Error::InvalidName);
            }
            match part {
                "" | "." => {
                    let st = self.read_inode_with(&omap, cur)?;
                    if st.stat.kind != FileKind::Dir {
                        return Err(Error::NotDir);
                    }
                }
                ".." => {
                    let st = self.read_inode_with(&omap, cur)?;
                    if st.stat.kind != FileKind::Dir {
                        return Err(Error::NotDir);
                    }
                    if cur != ROOT_INO {
                        cur = st.stat.parent_id;
                    }
                }
                name => {
                    validate_component(name)?;
                    let st = self.read_inode_with(&omap, cur)?;
                    if st.stat.kind != FileKind::Dir {
                        return Err(Error::NotDir);
                    }
                    cur = self.lookup_dir_child(&omap, cur, name)?;
                }
            }
        }
        Ok(cur)
    }

    /// Looks up a single child entry `name` inside directory `dir_inode`.
    pub fn lookup_in(&self, dir_inode: Ino, name: &str) -> Result<Ino> {
        validate_component(name)?;
        let omap = self.open_omap()?;
        let st = self.read_inode_with(&omap, dir_inode)?;
        if st.stat.kind != FileKind::Dir {
            return Err(Error::NotDir);
        }
        self.lookup_dir_child(&omap, dir_inode, name)
    }

    /// Lists all directory entries inside `dir_inode`.
    pub fn read_dir(&self, dir_inode: Ino) -> Result<Vec<DirEntry>> {
        let omap = self.open_omap()?;
        let st = self.read_inode_with(&omap, dir_inode)?;
        if st.stat.kind != FileKind::Dir {
            return Err(Error::NotDir);
        }

        let resolver = TreeResolver::Virtual { omap: &omap, xid: self.info.xid };
        let mut cursor = BTreeCursor::seek_ge(
            self.container,
            resolver,
            self.info.root_tree_oid,
            |k| compare_key_prefix(k, dir_inode, APFS_TYPE_DIR_REC),
        )?;

        let mut entries = Vec::new();
        while let Some((k_bytes, v_bytes)) = cursor.current()? {
            let (obj_id, obj_type) = parse_j_key(k_bytes)?;
            if obj_id != dir_inode || obj_type != APFS_TYPE_DIR_REC {
                break;
            }
            if entries.len() >= MAX_DIR_ENTRIES {
                return Err(Error::Corrupt("directory entry count exceeds bound"));
            }
            let (_, name) = parse_drec_key(k_bytes, self.is_hashed_drec_volume())?;
            let (file_id, date_added, kind) = parse_drec_val(v_bytes)?;
            entries.push(DirEntry { inode: file_id, kind, name, date_added });
            cursor.advance()?;
        }
        Ok(entries)
    }

    /// Returns metadata ([`Stat`]) for `inode`.
    pub fn stat(&self, inode: Ino) -> Result<Stat> {
        let omap = self.open_omap()?;
        let mut rec = self.read_inode_with(&omap, inode)?;
        if rec.stat.kind == FileKind::File {
            if self.has_xattr_with(&omap, inode, XATTR_DECMPFS)? {
                rec.stat.is_compressed = true;
            }
            if !rec.stat.is_encrypted && self.dstream_has_encrypted_crypto(&omap, rec.stat.private_id)? {
                rec.stat.is_encrypted = true;
            }
        }
        Ok(rec.stat)
    }

    /// Reads up to `buf.len()` bytes of regular file `inode` starting at byte `offset`.
    ///
    /// Sparse extents (`phys_block_num == 0`) and unmapped holes read as zeros. Refuses
    /// encrypted volumes and encrypted files with [`Error::Encrypted`], compressed files
    /// (`com.apple.decmpfs`) with [`Error::Unsupported`], directories with [`Error::IsDir`],
    /// and symlinks with [`Error::IsSymlink`].
    pub fn read(&self, inode: Ino, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if self.info.is_encrypted {
            return Err(Error::Encrypted);
        }
        let omap = self.open_omap()?;
        let rec = self.read_inode_with(&omap, inode)?;
        match rec.stat.kind {
            FileKind::File => {}
            FileKind::Dir => return Err(Error::IsDir),
            FileKind::Symlink => return Err(Error::IsSymlink),
            FileKind::Other => return Err(Error::Unsupported("cannot read non-regular file")),
        }
        if rec.stat.is_encrypted {
            return Err(Error::Encrypted);
        }
        if self.dstream_has_encrypted_crypto(&omap, rec.stat.private_id)? {
            return Err(Error::Encrypted);
        }
        if rec.stat.is_compressed || self.has_xattr_with(&omap, inode, XATTR_DECMPFS)? {
            return Err(Error::Unsupported("compressed file (com.apple.decmpfs)"));
        }

        let Some(dstream) = rec.dstream else {
            return Ok(0);
        };
        if dstream.default_crypto_id != 0 {
            return Err(Error::Encrypted);
        }
        if buf.is_empty() || offset >= dstream.size {
            return Ok(0);
        }

        let remaining_in_file = dstream.size - offset;
        let to_read = usize::try_from(remaining_in_file.min(buf.len() as u64)).unwrap_or(buf.len());
        if to_read == 0 {
            return Ok(0);
        }

        let dstream_id = rec.stat.private_id;
        let resolver = TreeResolver::Virtual { omap: &omap, xid: self.info.xid };

        // Locate the last extent starting at or before `offset` so multi-block extents are not skipped.
        let seek_addr = match lookup_le(self.container, &resolver, self.info.root_tree_oid, |k| {
            compare_extent_key(k, dstream_id, offset)
        })? {
            Some((k_bytes, _)) => {
                let (id, ty) = parse_j_key(&k_bytes)?;
                if id == dstream_id && ty == APFS_TYPE_FILE_EXTENT && k_bytes.len() >= 16 {
                    le64(&k_bytes, 8)
                } else {
                    0
                }
            }
            None => 0,
        };

        let mut cursor = BTreeCursor::seek_ge(
            self.container,
            resolver,
            self.info.root_tree_oid,
            |k| compare_extent_key(k, dstream_id, seek_addr),
        )?;

        let bs_usize = self.container.block_size();
        let bs = bs_usize as u64;
        let total_container_blocks = self.container.superblock().block_count;
        let mut block_scratch = vec![0u8; bs_usize];

        let mut pos = 0usize;
        let mut extents_visited = 0usize;
        while pos < to_read {
            let cur_off = offset + pos as u64;
            let next_ext = match cursor.current()? {
                Some((k_bytes, v_bytes)) => {
                    let (id, ty) = parse_j_key(k_bytes)?;
                    if id == dstream_id && ty == APFS_TYPE_FILE_EXTENT {
                        Some(parse_file_extent(k_bytes, v_bytes, bs)?)
                    } else {
                        None
                    }
                }
                None => None,
            };

            let Some(ext) = next_ext else {
                // Remaining range up to `to_read` is unmapped -> sparse zeros.
                buf[pos..to_read].fill(0);
                break;
            };

            let ext_end = ext
                .logical_addr
                .checked_add(ext.length)
                .ok_or(Error::Corrupt("file extent end overflow"))?;
            if ext_end <= cur_off {
                extents_visited += 1;
                if extents_visited > MAX_EXTENTS_PER_READ {
                    return Err(Error::Corrupt("extent count exceeded during read"));
                }
                cursor.advance()?;
                continue;
            }

            if cur_off < ext.logical_addr {
                // Sparse gap before this extent.
                let gap = ext.logical_addr - cur_off;
                let n = usize::try_from(gap.min((to_read - pos) as u64)).unwrap_or(to_read - pos);
                buf[pos..pos + n].fill(0);
                pos += n;
                continue;
            }

            // Inside [ext.logical_addr .. ext_end).
            let avail_in_ext = ext_end - cur_off;
            let chunk = usize::try_from(avail_in_ext.min((to_read - pos) as u64)).unwrap_or(to_read - pos);

            if ext.phys_block_num == 0 {
                // Explicit sparse extent.
                buf[pos..pos + chunk].fill(0);
                pos += chunk;
                continue;
            }

            if ext.crypto_id != 0 {
                return Err(Error::Encrypted);
            }
            let ext_blocks = ext.length / bs;
            let phys_end = ext
                .phys_block_num
                .checked_add(ext_blocks)
                .ok_or(Error::OutOfRange)?;
            if phys_end > total_container_blocks {
                return Err(Error::OutOfRange);
            }

            let mut copied = 0usize;
            while copied < chunk {
                let abs_off = cur_off + copied as u64;
                let rel_off = abs_off - ext.logical_addr;
                let blk_idx = rel_off / bs;
                let in_blk = (rel_off % bs) as usize;
                let take = (bs_usize - in_blk).min(chunk - copied);

                self.container
                    .read_data_block(ext.phys_block_num + blk_idx, &mut block_scratch)?;
                buf[pos + copied..pos + copied + take]
                    .copy_from_slice(&block_scratch[in_blk..in_blk + take]);
                copied += take;
            }
            pos += chunk;
        }

        Ok(to_read)
    }

    /// Reads the target path of symbolic link `inode` without following it.
    pub fn read_symlink(&self, inode: Ino) -> Result<String> {
        let omap = self.open_omap()?;
        let rec = self.read_inode_with(&omap, inode)?;
        if rec.stat.kind != FileKind::Symlink {
            return Err(Error::NotSymlink);
        }
        let raw = self.read_xattr_with(&omap, inode, XATTR_SYMLINK, MAX_SYMLINK_LEN)?;
        let len = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
        let s = core::str::from_utf8(&raw[..len])
            .map_err(|_| Error::Corrupt("symlink target is not valid UTF-8"))?;
        Ok(String::from(s))
    }

    /// Reads the raw bytes of extended attribute `name` on `inode`.
    pub fn read_xattr(&self, inode: Ino, name: &str) -> Result<Vec<u8>> {
        validate_component(name)?;
        let omap = self.open_omap()?;
        let _ = self.read_inode_with(&omap, inode)?;
        self.read_xattr_with(&omap, inode, name, MAX_XATTR_LEN)
    }

    fn read_inode_with(&self, omap: &Omap, inode: Ino) -> Result<InodeRecord> {
        let resolver = TreeResolver::Virtual { omap, xid: self.info.xid };
        let Some((k_bytes, v_bytes)) = lookup_le(
            self.container,
            &resolver,
            self.info.root_tree_oid,
            |k| compare_key_prefix(k, inode, APFS_TYPE_INODE),
        )?
        else {
            return Err(Error::NotFound);
        };
        let (obj_id, obj_type) = parse_j_key(&k_bytes)?;
        if obj_id != inode || obj_type != APFS_TYPE_INODE {
            return Err(Error::NotFound);
        }
        parse_inode_val(inode, &v_bytes)
    }

    fn lookup_dir_child(&self, omap: &Omap, dir_inode: Ino, name: &str) -> Result<Ino> {
        let resolver = TreeResolver::Virtual { omap, xid: self.info.xid };
        let ci = self.is_case_insensitive();
        let hashed_vol = self.is_hashed_drec_volume();
        let target_hash = drec_name_hash(name, ci);

        // Seek directly by (dir_inode, APFS_TYPE_DIR_REC, hash, name) in O(log N).
        let mut cursor = BTreeCursor::seek_ge(
            self.container,
            resolver,
            self.info.root_tree_oid,
            |k| compare_drec_lookup_key(k, dir_inode, target_hash, name.as_bytes(), ci, hashed_vol),
        )?;

        while let Some((k_bytes, v_bytes)) = cursor.current()? {
            let (obj_id, obj_type) = parse_j_key(k_bytes)?;
            if obj_id != dir_inode || obj_type != APFS_TYPE_DIR_REC {
                break;
            }
            let (entry_hash, entry_name) = parse_drec_key(k_bytes, hashed_vol)?;
            if let Some(h) = entry_hash
                && h != target_hash
            {
                break;
            }
            if drec_names_equal(&entry_name, name, ci) {
                let (file_id, _, _) = parse_drec_val(v_bytes)?;
                return Ok(file_id);
            }
            if entry_hash.is_none() && entry_name.as_str() > name {
                break;
            }
            cursor.advance()?;
        }

        // Fallback scan for non-ASCII case-insensitive / NFD-normalized names on external images.
        if !name.is_ascii() && hashed_vol {
            let resolver2 = TreeResolver::Virtual { omap, xid: self.info.xid };
            let mut scan = BTreeCursor::seek_ge(
                self.container,
                resolver2,
                self.info.root_tree_oid,
                |k| compare_key_prefix(k, dir_inode, APFS_TYPE_DIR_REC),
            )?;
            let mut count = 0usize;
            while let Some((k_bytes, v_bytes)) = scan.current()? {
                let (obj_id, obj_type) = parse_j_key(k_bytes)?;
                if obj_id != dir_inode || obj_type != APFS_TYPE_DIR_REC {
                    break;
                }
                count += 1;
                if count > MAX_DIR_ENTRIES {
                    return Err(Error::Corrupt("directory scan limit exceeded"));
                }
                let (_, entry_name) = parse_drec_key(k_bytes, hashed_vol)?;
                if drec_names_equal(&entry_name, name, ci) {
                    let (file_id, _, _) = parse_drec_val(v_bytes)?;
                    return Ok(file_id);
                }
                scan.advance()?;
            }
        }

        Err(Error::NotFound)
    }

    fn has_xattr_with(&self, omap: &Omap, inode: Ino, name: &str) -> Result<bool> {
        let resolver = TreeResolver::Virtual { omap, xid: self.info.xid };
        let Some((k_bytes, _)) = lookup_le(
            self.container,
            &resolver,
            self.info.root_tree_oid,
            |k| compare_xattr_key(k, inode, name.as_bytes()),
        )?
        else {
            return Ok(false);
        };
        let (obj_id, obj_type) = parse_j_key(&k_bytes)?;
        if obj_id != inode || obj_type != APFS_TYPE_XATTR {
            return Ok(false);
        }
        let k_name = parse_xattr_key_name(&k_bytes)?;
        Ok(k_name == name.as_bytes())
    }

    fn read_xattr_with(&self, omap: &Omap, inode: Ino, name: &str, max_len: usize) -> Result<Vec<u8>> {
        let resolver = TreeResolver::Virtual { omap, xid: self.info.xid };
        let Some((k_bytes, v_bytes)) = lookup_le(
            self.container,
            &resolver,
            self.info.root_tree_oid,
            |k| compare_xattr_key(k, inode, name.as_bytes()),
        )?
        else {
            return Err(Error::NotFound);
        };
        let (obj_id, obj_type) = parse_j_key(&k_bytes)?;
        if obj_id != inode || obj_type != APFS_TYPE_XATTR {
            return Err(Error::NotFound);
        }
        if parse_xattr_key_name(&k_bytes)? != name.as_bytes() {
            return Err(Error::NotFound);
        }
        if v_bytes.len() < 4 {
            return Err(Error::Corrupt("j_xattr_val_t too small"));
        }
        let flags = le16(&v_bytes, 0);
        let xdata_len = usize::from(le16(&v_bytes, 2));
        if v_bytes.len() < 4 + xdata_len {
            return Err(Error::Corrupt("j_xattr_val_t truncated"));
        }
        let payload = &v_bytes[4..4 + xdata_len];
        if flags & XATTR_DATA_EMBEDDED != 0 {
            if payload.len() > max_len {
                return Err(Error::Corrupt("embedded xattr exceeds bound"));
            }
            return Ok(payload.to_vec());
        }
        if flags & XATTR_DATA_STREAM != 0 {
            if self.info.is_encrypted {
                return Err(Error::Encrypted);
            }
            if payload.len() < 48 {
                return Err(Error::Corrupt("j_xattr_dstream_t truncated"));
            }
            let xattr_oid = le64(payload, 0);
            let ds = Dstream {
                size: le64(payload, 8),
                alloced_size: le64(payload, 16),
                default_crypto_id: le64(payload, 24),
            };
            if ds.default_crypto_id != 0 {
                return Err(Error::Encrypted);
            }
            let len = usize::try_from(ds.size).map_err(|_| Error::Corrupt("xattr size overflow"))?;
            if len > max_len {
                return Err(Error::Corrupt("stream xattr exceeds bound"));
            }
            return self.read_raw_dstream(omap, xattr_oid, len);
        }
        Err(Error::Unsupported("unknown xattr storage flags"))
    }

    fn read_raw_dstream(&self, omap: &Omap, dstream_id: u64, len: usize) -> Result<Vec<u8>> {
        let mut out = vec![0u8; len];
        if len == 0 {
            return Ok(out);
        }
        let resolver = TreeResolver::Virtual { omap, xid: self.info.xid };
        let mut cursor = BTreeCursor::seek_ge(
            self.container,
            resolver,
            self.info.root_tree_oid,
            |k| compare_extent_key(k, dstream_id, 0),
        )?;
        let bs_usize = self.container.block_size();
        let bs = bs_usize as u64;
        let total_blocks = self.container.superblock().block_count;
        let mut scratch = vec![0u8; bs_usize];
        let mut pos = 0usize;
        let mut visits = 0usize;

        while pos < len {
            let cur_off = pos as u64;
            let Some((k_bytes, v_bytes)) = cursor.current()? else {
                break;
            };
            let (id, ty) = parse_j_key(k_bytes)?;
            if id != dstream_id || ty != APFS_TYPE_FILE_EXTENT {
                break;
            }
            let ext = parse_file_extent(k_bytes, v_bytes, bs)?;
            let ext_end = ext
                .logical_addr
                .checked_add(ext.length)
                .ok_or(Error::Corrupt("extent end overflow"))?;
            if ext_end <= cur_off {
                visits += 1;
                if visits > MAX_EXTENTS_PER_READ {
                    return Err(Error::Corrupt("extent limit exceeded"));
                }
                cursor.advance()?;
                continue;
            }
            if cur_off < ext.logical_addr {
                let n = usize::try_from((ext.logical_addr - cur_off).min((len - pos) as u64))
                    .unwrap_or(len - pos);
                pos += n;
                continue;
            }
            let chunk = usize::try_from((ext_end - cur_off).min((len - pos) as u64))
                .unwrap_or(len - pos);
            if ext.phys_block_num != 0 {
                if ext.crypto_id != 0 {
                    return Err(Error::Encrypted);
                }
                let ext_blocks = ext.length / bs;
                if ext.phys_block_num.checked_add(ext_blocks).ok_or(Error::OutOfRange)? > total_blocks {
                    return Err(Error::OutOfRange);
                }
                let mut copied = 0usize;
                while copied < chunk {
                    let rel = cur_off + copied as u64 - ext.logical_addr;
                    let blk_idx = rel / bs;
                    let in_blk = (rel % bs) as usize;
                    let take = (bs_usize - in_blk).min(chunk - copied);
                    self.container
                        .read_data_block(ext.phys_block_num + blk_idx, &mut scratch)?;
                    out[pos + copied..pos + copied + take]
                        .copy_from_slice(&scratch[in_blk..in_blk + take]);
                    copied += take;
                }
            }
            pos += chunk;
        }
        Ok(out)
    }

    fn dstream_has_encrypted_crypto(&self, omap: &Omap, crypto_or_dstream_id: u64) -> Result<bool> {
        let resolver = TreeResolver::Virtual { omap, xid: self.info.xid };
        // Check direct APFS_TYPE_CRYPTO_STATE record keyed by crypto_id (often equals private_id).
        if let Some((k_bytes, v_bytes)) = lookup_le(
            self.container,
            &resolver,
            self.info.root_tree_oid,
            |k| compare_key_prefix(k, crypto_or_dstream_id, APFS_TYPE_CRYPTO_STATE),
        )? {
            let (id, ty) = parse_j_key(&k_bytes)?;
            if id == crypto_or_dstream_id && ty == APFS_TYPE_CRYPTO_STATE {
                if v_bytes.len() < 24 {
                    return Err(Error::Corrupt("j_crypto_val_t too small"));
                }
                let cpflags = le32(&v_bytes, 8);
                let persistent_class = le32(&v_bytes, 12);
                let key_len = le16(&v_bytes, 22);
                if cpflags != 0
                    || key_len != 0
                    || (persistent_class != PROTECTION_CLASS_DIR_NONE
                        && persistent_class != PROTECTION_CLASS_F)
                {
                    return Ok(true);
                }
            }
        }
        let _ = APFS_TYPE_DSTREAM_ID;
        Ok(false)
    }
}

/// Computes the 22-bit directory record name hash (`j_drec_hashed_key_t`).
///
/// Reference: Apple File System Reference, section "Directory Records": UTF-32LE code points
/// hashed with CRC-32C (`0x82F63B78`, initial `0xFFFFFFFF`, no final XOR), masked to 22 bits.
pub fn drec_name_hash(name: &str, case_insensitive: bool) -> u32 {
    const POLY: u32 = 0x82F6_3B78;
    let mut crc = 0xFFFF_FFFFu32;
    for mut ch in name.chars() {
        if case_insensitive {
            ch = ch.to_ascii_lowercase();
        }
        for b in (ch as u32).to_le_bytes() {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ POLY } else { crc >> 1 };
            }
        }
    }
    crc & 0x003F_FFFF
}

fn validate_component(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > MAX_NAME_LEN || name.as_bytes().contains(&0) {
        return Err(Error::InvalidName);
    }
    Ok(())
}

fn drec_names_equal(entry_name: &str, query: &str, case_insensitive: bool) -> bool {
    if case_insensitive {
        entry_name.eq_ignore_ascii_case(query)
    } else {
        entry_name == query
    }
}

fn parse_j_key(k: &[u8]) -> Result<(u64, u8)> {
    if k.len() < 8 {
        return Err(Error::Corrupt("j_key_t smaller than 8 bytes"));
    }
    let raw = le64(k, 0);
    let obj_id = raw & OBJ_ID_MASK;
    let obj_type = ((raw >> OBJ_TYPE_SHIFT) & 0xF) as u8;
    Ok((obj_id, obj_type))
}

fn compare_key_prefix(k: &[u8], target_id: u64, target_type: u8) -> Result<Ordering> {
    let (id, ty) = parse_j_key(k)?;
    Ok(id.cmp(&target_id).then_with(|| ty.cmp(&target_type)))
}

fn compare_extent_key(k: &[u8], dstream_id: u64, target_logical_addr: u64) -> Result<Ordering> {
    let prefix = compare_key_prefix(k, dstream_id, APFS_TYPE_FILE_EXTENT)?;
    if prefix != Ordering::Equal {
        return Ok(prefix);
    }
    if k.len() < 16 {
        return Err(Error::Corrupt("j_file_extent_key_t smaller than 16 bytes"));
    }
    Ok(le64(k, 8).cmp(&target_logical_addr))
}

fn compare_xattr_key(k: &[u8], inode: u64, target_name: &[u8]) -> Result<Ordering> {
    let prefix = compare_key_prefix(k, inode, APFS_TYPE_XATTR)?;
    if prefix != Ordering::Equal {
        return Ok(prefix);
    }
    let name = parse_xattr_key_name(k)?;
    Ok(name.cmp(target_name))
}

fn parse_xattr_key_name(k: &[u8]) -> Result<&[u8]> {
    if k.len() < 10 {
        return Err(Error::Corrupt("j_xattr_key_t too small"));
    }
    let name_len = usize::from(le16(k, 8));
    if name_len == 0 || k.len() < 10 + name_len {
        return Err(Error::Corrupt("j_xattr_key_t invalid name_len"));
    }
    let raw = &k[10..10 + name_len];
    let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
    Ok(trimmed)
}

fn compare_drec_lookup_key(
    k: &[u8],
    dir_inode: u64,
    target_hash: u32,
    target_name: &[u8],
    case_insensitive: bool,
    hashed_vol: bool,
) -> Result<Ordering> {
    let prefix = compare_key_prefix(k, dir_inode, APFS_TYPE_DIR_REC)?;
    if prefix != Ordering::Equal {
        return Ok(prefix);
    }
    let (entry_hash, entry_name) = parse_drec_key(k, hashed_vol)?;
    if let Some(h) = entry_hash {
        let ord = h.cmp(&target_hash);
        if ord != Ordering::Equal {
            return Ok(ord);
        }
    }
    if case_insensitive {
        let q = core::str::from_utf8(target_name).map_err(|_| Error::InvalidName)?;
        Ok(cmp_ascii_ci(&entry_name, q))
    } else {
        Ok(entry_name.as_bytes().cmp(target_name))
    }
}

fn cmp_ascii_ci(a: &str, b: &str) -> Ordering {
    let mut ia = a.bytes().map(|c| c.to_ascii_lowercase());
    let mut ib = b.bytes().map(|c| c.to_ascii_lowercase());
    loop {
        match (ia.next(), ib.next()) {
            (Some(x), Some(y)) => {
                let o = x.cmp(&y);
                if o != Ordering::Equal {
                    return o;
                }
            }
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        }
    }
}

fn parse_drec_key(k: &[u8], prefer_hashed: bool) -> Result<(Option<u32>, String)> {
    // Check hashed variant (j_drec_hashed_key_t: 8-byte hdr + 4-byte name_len_and_hash + name).
    if prefer_hashed && k.len() >= 12 {
        let len_and_hash = le32(k, 8);
        let name_len = (len_and_hash & J_DREC_LEN_MASK) as usize;
        if name_len > 0 && 12 + name_len == k.len() {
            let hash = len_and_hash >> J_DREC_HASH_SHIFT;
            let raw = &k[12..12 + name_len];
            let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
            let s = core::str::from_utf8(trimmed)
                .map_err(|_| Error::Corrupt("invalid UTF-8 directory entry name"))?;
            return Ok((Some(hash), String::from(s)));
        }
    }
    // Check unhashed variant (j_drec_key_t: 8-byte hdr + 2-byte name_len + name).
    if !prefer_hashed && k.len() >= 10 {
        let name_len = usize::from(le16(k, 8));
        if name_len > 0 && 10 + name_len == k.len() {
            let raw = &k[10..10 + name_len];
            let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
            let s = core::str::from_utf8(trimmed)
                .map_err(|_| Error::Corrupt("invalid UTF-8 directory entry name"))?;
            return Ok((None, String::from(s)));
        }
    }
    // Fallback if volume flags didn't set NORMALIZATION_INSENSITIVE yet keys are hashed.
    if k.len() >= 12 {
        let len_and_hash = le32(k, 8);
        let name_len = (len_and_hash & J_DREC_LEN_MASK) as usize;
        if name_len > 0 && 12 + name_len == k.len() {
            let hash = len_and_hash >> J_DREC_HASH_SHIFT;
            let raw = &k[12..12 + name_len];
            let trimmed = raw.strip_suffix(&[0]).unwrap_or(raw);
            let s = core::str::from_utf8(trimmed)
                .map_err(|_| Error::Corrupt("invalid UTF-8 directory entry name"))?;
            return Ok((Some(hash), String::from(s)));
        }
    }
    Err(Error::Corrupt("malformed directory record key"))
}

fn parse_drec_val(v: &[u8]) -> Result<(Ino, u64, FileKind)> {
    if v.len() < 18 {
        return Err(Error::Corrupt("j_drec_val_t smaller than 18 bytes"));
    }
    let file_id = le64(v, 0);
    let date_added = le64(v, 8);
    let flags = le16(v, 16);
    let kind = match flags & DREC_TYPE_MASK {
        DT_DIR => FileKind::Dir,
        DT_REG => FileKind::File,
        DT_LNK => FileKind::Symlink,
        _ => FileKind::Other,
    };
    Ok((file_id, date_added, kind))
}

fn parse_inode_val(ino: Ino, v: &[u8]) -> Result<InodeRecord> {
    if v.len() < 92 {
        return Err(Error::Corrupt("j_inode_val_t smaller than 92 bytes"));
    }
    let parent_id = le64(v, 0);
    let private_id = le64(v, 8);
    let create_time = le64(v, 16);
    let mod_time = le64(v, 24);
    let change_time = le64(v, 32);
    let access_time = le64(v, 40);
    let internal_flags = le64(v, 48);
    let nlink_or_children = le32(v, 56) as i32;
    let default_protection_class = le32(v, 60);
    let bsd_flags = le32(v, 68);
    let uid = le32(v, 72);
    let gid = le32(v, 76);
    let mode = le16(v, 80);

    let kind = match mode & S_IFMT {
        S_IFDIR => FileKind::Dir,
        S_IFREG => FileKind::File,
        S_IFLNK => FileKind::Symlink,
        _ => FileKind::Other,
    };

    let mut dstream: Option<Dstream> = None;
    let mut sparse_bytes = 0u64;
    let mut name: Option<String> = None;

    if v.len() > 92 {
        for (x_type, x_data) in parse_xfields(&v[92..])? {
            match x_type {
                INO_EXT_TYPE_DSTREAM => {
                    if x_data.len() < 40 {
                        return Err(Error::Corrupt("INO_EXT_TYPE_DSTREAM smaller than 40 bytes"));
                    }
                    dstream = Some(Dstream {
                        size: le64(x_data, 0),
                        alloced_size: le64(x_data, 8),
                        default_crypto_id: le64(x_data, 16),
                    });
                }
                INO_EXT_TYPE_SPARSE_BYTES => {
                    if x_data.len() < 8 {
                        return Err(Error::Corrupt("INO_EXT_TYPE_SPARSE_BYTES too small"));
                    }
                    sparse_bytes = le64(x_data, 0);
                }
                INO_EXT_TYPE_NAME => {
                    let nul = x_data.iter().position(|&b| b == 0).unwrap_or(x_data.len());
                    if let Ok(s) = core::str::from_utf8(&x_data[..nul]) {
                        name = Some(String::from(s));
                    }
                }
                _ => {}
            }
        }
    }

    let is_encrypted = (default_protection_class != PROTECTION_CLASS_DIR_NONE
        && default_protection_class != PROTECTION_CLASS_F)
        || dstream.is_some_and(|d| d.default_crypto_id != 0);
    let is_compressed =
        (internal_flags & INODE_HAS_COMPRESSION != 0) || (bsd_flags & UF_COMPRESSED != 0);
    let is_sparse = (internal_flags & INODE_IS_SPARSE != 0) || sparse_bytes > 0;

    let size = dstream.map_or(0, |d| d.size);
    let alloced_size = dstream.map_or(0, |d| d.alloced_size);

    Ok(InodeRecord {
        stat: Stat {
            ino,
            parent_id,
            private_id,
            kind,
            mode,
            size,
            alloced_size,
            sparse_bytes,
            nlink_or_children,
            uid,
            gid,
            create_time,
            mod_time,
            change_time,
            access_time,
            bsd_flags,
            internal_flags,
            default_protection_class,
            is_encrypted,
            is_compressed,
            is_sparse,
            name,
        },
        dstream,
    })
}

fn parse_xfields(tail: &[u8]) -> Result<Vec<(u8, &[u8])>> {
    if tail.len() < 4 {
        return Err(Error::Corrupt("xf_blob_t smaller than 4 bytes"));
    }
    let num_exts = usize::from(le16(tail, 0));
    let used_data = usize::from(le16(tail, 2));
    let header_bytes = 4usize
        .checked_add(num_exts.checked_mul(4).ok_or(Error::Corrupt("xf_num_exts overflow"))?)
        .ok_or(Error::Corrupt("xf header overflow"))?;
    let total_needed = header_bytes
        .checked_add(used_data)
        .ok_or(Error::Corrupt("xf_used_data overflow"))?;
    if total_needed > tail.len() {
        return Err(Error::Corrupt("xf_blob_t exceeds value bounds"));
    }

    let mut out = Vec::with_capacity(num_exts);
    let mut data_off = header_bytes;
    for i in 0..num_exts {
        let meta = 4 + i * 4;
        let x_type = tail[meta];
        let x_size = usize::from(le16(tail, meta + 2));
        let end = data_off
            .checked_add(x_size)
            .ok_or(Error::Corrupt("x_field data overflow"))?;
        if end > tail.len() {
            return Err(Error::Corrupt("x_field data out of bounds"));
        }
        out.push((x_type, &tail[data_off..end]));
        let padded = (x_size + 7) & !7;
        data_off = data_off
            .checked_add(padded)
            .ok_or(Error::Corrupt("x_field aligned offset overflow"))?;
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug)]
struct FileExtent {
    logical_addr: u64,
    length: u64,
    phys_block_num: u64,
    crypto_id: u64,
}

fn parse_file_extent(k: &[u8], v: &[u8], bs: u64) -> Result<FileExtent> {
    if k.len() < 16 || v.len() < 24 {
        return Err(Error::Corrupt("file extent key/val too small"));
    }
    let logical_addr = le64(k, 8);
    let len_and_flags = le64(v, 0);
    let length = len_and_flags & J_FILE_EXTENT_LEN_MASK;
    let phys_block_num = le64(v, 8);
    let crypto_id = le64(v, 16);
    if length == 0 || !length.is_multiple_of(bs) || !logical_addr.is_multiple_of(bs) {
        return Err(Error::Corrupt("unaligned or empty file extent"));
    }
    Ok(FileExtent { logical_addr, length, phys_block_num, crypto_id })
}
