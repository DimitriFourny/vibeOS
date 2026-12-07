//! # vibe-fs — the persistent filesystem of vibeOS
//!
//! A small copy-on-write filesystem for a virtio-blk disk, as a pure library: `no_std` +
//! `alloc`, no globals, no clock (timestamps come from a caller-supplied [`Clock`]), generic
//! over a [`BlockDevice`] that mirrors the kernel's. The same code builds and checks disk
//! images on the host ([`host`], feature `std`, and the `vibefs` example).
//!
//! ```
//! use vibe_fs::{format, FormatOptions, Fs, Kind, MemDevice, MountOptions, ROOT_INO};
//!
//! let dev = MemDevice::new(8 << 20);
//! format(&dev, &FormatOptions::default()).unwrap();
//! let mut fs = Fs::mount(dev, MountOptions::default()).unwrap();
//! let docs = fs.mkdir(ROOT_INO, "docs").unwrap();
//! let f = fs.create(docs, "note.txt", Kind::File).unwrap();
//! fs.write_at(f, 0, b"hello").unwrap();
//! fs.sync().unwrap(); // durable from here on, whatever happens to the power
//!
//! let mut buf = [0u8; 16];
//! assert_eq!(fs.read_at(f, 0, &mut buf).unwrap(), 5);
//! assert_eq!(fs.resolve("/docs/note.txt").unwrap(), f);
//! fs.rename(docs, "note.txt", ROOT_INO, "readme").unwrap();
//! let names: Vec<_> = fs.read_dir(ROOT_INO).unwrap().iter().map(|e| e.name().to_string()).collect();
//! assert!(names.contains(&"readme".to_string()));
//! assert!(fs.fsck().unwrap().is_clean());
//! let dev = fs.unmount().unwrap(); // = sync + hand back the device
//! # let _ = dev;
//! ```
//!
//! ## On-disk layout
//!
//! 4 KiB blocks on any device with 512..4096-byte sectors. All integers little-endian.
//!
//! ```text
//!  block 0          1          2 .. 2+B          2+B .. 2+2B       2+2B ..
//! +----------+----------+-----------------+-----------------+------------------------------+
//! | super 0  | super 1  | bitmap region 0 | bitmap region 1 | tree nodes and file data,    |
//! | (even    | (odd     | (even commits)  | (odd commits)   | allocated anywhere           |
//! | commits) | commits) |                 |                 |                              |
//! +----------+----------+-----------------+-----------------+------------------------------+
//!   B = ceil(blocks / 32704): one bit per block, 4088 payload bytes + index + CRC per block
//! ```
//!
//! - **Superblock** (one block, CRC-32C): magic `VIBEFS\0\x01`, version, `incompat` /
//!   `ro_compat` / `compat` feature words, block size, volume size, commit sequence number,
//!   tree root and height, node count, next inode number, used-block count, uuid, times.
//!   Commit `seq` is written to slot `seq % 2`; mount takes the valid slot with the highest
//!   sequence. Unknown `incompat` bits refuse the mount, unknown `ro_compat` bits force
//!   read-only.
//! - **Metadata tree**: one copy-on-write B+tree of 4 KiB nodes (slotted pages: 32-byte header
//!   with magic, CRC-32C, own block number, generation, level; 20-byte slots; packed values).
//!   Keys are `(ino << 4 | type, offset)`:
//!
//!   | type | key offset | value |
//!   |------|------------|-------|
//!   | inode | 0 | 64 bytes: kind, mode, nlink, size, blocks, parent, crtime, mtime (ns), entry count, flags |
//!   | inline data | 0 | the file's bytes, for files of at most [`INLINE_MAX`] bytes |
//!   | extent | file block | disk block, length, generation (64-bit everything) |
//!   | dir entry | `hash48(name) << 16 \| collision` | child inode, kind, name (≤ 255 bytes UTF-8) |
//!   | orphan | inode (under inode 0) | — (unlinked while open; reclaimed at mount) |
//!
//!   Small files cost one tree item next to their inode (no data block); large files are a
//!   handful of extents (allocation keeps appends contiguous, so a file written sequentially
//!   is typically one extent); holes are unmapped ranges. A directory's entries are
//!   contiguous in key space and found with one descent by name hash, so directories with
//!   many thousands of entries stay O(log n).
//!
//! **Limits**: volumes 1 MiB to 256 TiB (2^36 blocks; the bitmap is kept in RAM at 32 KiB
//! per GiB), files up to 2^50 bytes, names up to 255 bytes, 2^60 inode numbers (never
//! reused), 65535 names per 48-bit hash value. No hard links or symlinks.
//!
//! ## Crash consistency
//!
//! **Power-loss model** (what the [`BlockDevice`] must provide): a write is durable once a
//! later `flush` has returned. Writes after the last completed flush may be lost, reordered,
//! or torn at sector granularity. Nothing is assumed about sector atomicity.
//!
//! **Mechanism: copy-on-write with an atomic superblock switch.** The disk always holds a
//! complete committed state (superblock *S*, the tree it points to, bitmap region *S % 2*),
//! and the open transaction never writes any block of it:
//!
//! - a tree node or file block from an older generation is never modified: it is copied to a
//!   newly allocated block first (path copying up to the root); nodes and extents written in
//!   the open transaction (generation *S + 1*) are modified in place;
//! - blocks the committed state references are freed *deferred*: they stay allocated until
//!   the next commit is durable, so they are never reused while still needed;
//! - the bitmap is written to the region the committed superblock does not use, the
//!   superblock to the other slot.
//!
//! [`Fs::sync`] commits: write every dirty block and the changed bitmap blocks (coalesced
//! into multi-block requests), **flush**, write superblock *S + 1*, **flush**. A crash before
//! the second flush completes leaves *S* intact and selected (a torn or lost new superblock
//! fails its CRC or has the lower sequence number); after it, *S + 1*. Either way mount sees
//! a consistent tree with no recovery scan, and everything completed before the last
//! successful `sync` is present. There are no partial operations on disk: each operation
//! (including `rename` replacing a target, and multi-extent writes) is entirely in or
//! entirely out of a commit. Commits happen only on `sync`/`unmount`, and, when space runs
//! short, at the *start* of an operation (to release deferred frees) or between the steps of
//! reclaiming an unlinked file (whose orphan record keeps every intermediate state
//! consistent). Durability is up to the last `sync`: callers decide when to pay for it.
//!
//! **Checksums**: every node, bitmap block and superblock carries a CRC-32C; nodes also record
//! their own block number and generation (a child may not be newer than its parent; nothing
//! may be newer than the open transaction), catching torn, misdirected and stale writes.
//! Every node is fully validated when read (bounds of every slot and value, no overlap, key
//! order), so damaged metadata yields [`Error::Corrupt`], never a panic or out-of-bounds
//! access; every loop over the tree advances monotonically, so damage cannot cause a hang.
//! File data is not checksummed.
//!
//! **Failures**: an I/O or corruption error in the middle of a modification poisons the
//! open transaction ([`Error::Poisoned`] for every later modification and `sync`); the disk
//! keeps the last commit. Remount to continue.
//!
//! ## Space management
//!
//! The free-space bitmap lives in RAM; allocation is first-fit from a hint (metadata near
//! the start of the volume; data continues right after the file's previous block when free,
//! else takes the first run long enough, else the largest), so large files are contiguous
//! whenever possible. Mount reads the bitmap of the current commit in a few large requests
//! and checks its used count; the first commit after a mount rewrites the whole region
//! (32 KiB per GiB), later commits only the bitmap blocks that changed in the last two
//! transactions. Blocks never leak across crashes: the bitmap is part of the commit.
//!
//! Before changing anything, each operation checks that the worst-case number of blocks it
//! can allocate is free (committing first if deferred frees would help), so it either fails
//! with [`Error::NoSpace`] having changed nothing, or completes. Copy-on-write copies each
//! committed node at most once per transaction, which bounds the worst case by the tree size.
//! Normal operations also leave a small reserve (a few dozen blocks) that only deletions
//! (`unlink`, `rmdir`, shrinking `truncate`) may use, so deleting is always possible on a
//! full disk; freeing a large file proceeds in steps, committing in between if needed.
//! Filling the disk and deleting everything returns exactly to the initial free count.
//!
//! ## Caching and I/O
//!
//! A bounded write-back block cache ([`MountOptions::cache_bytes`], default 4 MiB) with an
//! intrusive hash index and LRU list: cached reads, lookups, `stat` and `readdir` allocate
//! nothing. Dirty blocks are all new copies, so they may be written back at any time: when
//! an eviction needs a clean slot, all dirty blocks are written in block order, adjacent
//! blocks coalesced into requests of up to 256 KiB. Reads and writes of 16 or more aligned
//! blocks go straight between the caller's buffer and the device (one request per
//! contiguous run); smaller reads fill the cache with up to 128 KiB of read-ahead within the
//! extent. A `sync` after a small change writes a handful of blocks (changed leaf, its path
//! to the root, one or two bitmap blocks, superblock).
//!
//! ## Concurrency contract
//!
//! [`Fs`] has `&mut self` methods and no internal locking: share it behind **one lock**
//! (the kernel's `Mutex<Fs<..>>`, `std::sync::Mutex` on the host; `Fs` is `Send` when the
//! device is). The lock must be a sleeping lock (the device sleeps waiting for completion
//! interrupts). Work under the lock is bounded per call: a tree descent per touched item,
//! the data blocks of that call, plus possibly one cache write-back (at most the cache
//! budget, in large requests) or one commit (the dirty blocks of the open transaction).
//! Simple and enough for a desktop: the cache makes most operations memory-speed.
//!
//! ## Open files and deletion
//!
//! The filesystem tracks open handles ([`Fs::open`] / [`Fs::close`]). Unlinking (or replacing
//! by `rename`) a file that is open removes the name immediately; the inode stays readable
//! and writable by inode number and is freed at the last close. If the system goes down
//! first, the orphan record makes the next read-write mount free it (cheaply: orphans are
//! listed together). Directories are deleted immediately (`rmdir` requires them empty);
//! later operations on their inode number return [`Error::NotFound`].

#![no_std]
#![warn(missing_docs)]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

mod cache;
mod crc;
mod dir;
mod file;
mod fs;
mod fsck;
mod layout;
mod mem;
mod node;
mod snap;
mod space;
mod tree;

#[cfg(feature = "std")]
pub mod host;

pub use fs::{Clock, FormatOptions, Fs, MountOptions, Probe, format, probe};

const _: () = {
    const fn assert_send<T: Send>() {}
    assert_send::<Fs<MemDevice>>();
};
pub use fsck::FsckReport;
pub use mem::{IoCounts, MemDevice};

/// Filesystem block size in bytes.
pub const BLOCK_SIZE: usize = 4096;
pub(crate) const BS: usize = BLOCK_SIZE;
/// Longest file name in bytes (UTF-8).
pub const NAME_MAX: usize = 255;
/// Maximum snapshot name length in bytes.
pub const SNAP_NAME_MAX: usize = 32;
/// Maximum number of named snapshots stored in the superblock.
pub const MAX_SNAPSHOTS: usize = 32;
/// Files of at most this many bytes are stored inline in the metadata tree.
pub const INLINE_MAX: usize = 1024;
/// Inode number of the root directory.
pub const ROOT_INO: Ino = 1;

/// Metadata of one named copy-on-write snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotInfo {
    /// Commit sequence number captured by the snapshot.
    pub seq: u64,
    /// Creation time (caller's clock, nanoseconds).
    pub created: u64,
    /// Metadata tree root block of the snapshot.
    pub root: u64,
    /// Number of metadata tree nodes in the snapshot.
    pub nodes: u64,
    name_len: u8,
    name: [u8; SNAP_NAME_MAX],
}

impl SnapshotInfo {
    pub(crate) fn new(name: &[u8], seq: u64, created: u64, root: u64, nodes: u64) -> SnapshotInfo {
        let mut out = SnapshotInfo {
            seq,
            created,
            root,
            nodes,
            name_len: name.len() as u8,
            name: [0; SNAP_NAME_MAX],
        };
        out.name[..name.len()].copy_from_slice(name);
        out
    }

    /// Snapshot name (validated ASCII).
    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len as usize]).unwrap_or("")
    }
}

/// Inode number. Never reused within a volume.
pub type Ino = u64;

/// Errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// No such file or directory (or the inode was deleted).
    NotFound,
    /// The name already exists.
    Exists,
    /// A path component or the target is not a directory.
    NotDir,
    /// The target is a directory.
    IsDir,
    /// Directory not empty.
    NotEmpty,
    /// Not enough free space. Nothing was changed.
    NoSpace,
    /// A name is longer than [`NAME_MAX`] bytes.
    NameTooLong,
    /// A name is empty, `.`, `..`, or contains `/` or NUL.
    InvalidName,
    /// Invalid argument (e.g. moving a directory into itself, bad format options).
    Invalid,
    /// The offset or size is beyond the maximum file size.
    FileTooLarge,
    /// On-disk metadata failed validation (checksum, bounds, structure).
    Corrupt,
    /// The filesystem is mounted read-only (or the device is read-only).
    ReadOnly,
    /// The block device reported an error.
    Io,
    /// Unknown on-disk version or incompatible features, or unsupported device geometry.
    Unsupported,
    /// An earlier I/O or corruption error interrupted a modification; the uncommitted changes
    /// are abandoned and every further modification fails. The disk still holds the last
    /// committed state: remount.
    Poisoned,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(self, f)
    }
}

/// Result alias.
pub type Result<T> = core::result::Result<T, Error>;

/// The block device the filesystem lives on. Mirrors the kernel's `BlockDevice` (minus the
/// name), so the kernel adapter is a direct forwarding impl.
///
/// Requests are synchronous. `lba` and buffer lengths are in device blocks (`block_size()`
/// bytes, a power of two between 512 and 4096); the filesystem only issues requests aligned
/// to 4 KiB. Power-loss model: a write is durable once a later `flush` has returned; writes
/// not yet flushed may be lost, reordered or torn at sector granularity.
pub trait BlockDevice {
    /// Logical block (sector) size in bytes.
    fn block_size(&self) -> usize;
    /// Device size in blocks.
    fn num_blocks(&self) -> u64;
    /// Writes are refused.
    fn read_only(&self) -> bool;
    /// Reads `buf.len() / block_size()` blocks starting at `lba`.
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()>;
    /// Writes `buf.len() / block_size()` blocks starting at `lba`.
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<()>;
    /// Makes every completed write durable.
    fn flush(&self) -> Result<()>;
}

macro_rules! forward_dev {
    ($($t:ty),*) => {$(
        impl<T: BlockDevice + ?Sized> BlockDevice for $t {
            fn block_size(&self) -> usize { (**self).block_size() }
            fn num_blocks(&self) -> u64 { (**self).num_blocks() }
            fn read_only(&self) -> bool { (**self).read_only() }
            fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()> { (**self).read_blocks(lba, buf) }
            fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<()> { (**self).write_blocks(lba, buf) }
            fn flush(&self) -> Result<()> { (**self).flush() }
        }
    )*};
}
forward_dev!(&T, alloc::boxed::Box<T>, alloc::sync::Arc<T>, alloc::rc::Rc<T>);

/// File type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Regular file.
    File,
    /// Directory.
    Dir,
}

/// Inode attributes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stat {
    /// Inode number.
    pub ino: Ino,
    /// File or directory.
    pub kind: Kind,
    /// Size in bytes (directories: 0).
    pub size: u64,
    /// Data blocks allocated (sparse files and inline files use fewer than `size` implies).
    pub blocks: u64,
    /// Free-form mode/flags word (permissions etc.; not interpreted by the filesystem).
    pub mode: u16,
    /// Creation time (caller's clock, nanoseconds).
    pub crtime: u64,
    /// Last modification time (caller's clock, nanoseconds).
    pub mtime: u64,
    /// Directories: number of entries.
    pub entries: u64,
    /// Containing directory (the root is its own parent).
    pub parent: Ino,
    /// 0 once unlinked (the inode lives on while open).
    pub nlink: u32,
}

/// Volume usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StatFs {
    /// Filesystem block size.
    pub block_size: u32,
    /// Blocks in the volume (including the fixed metadata area).
    pub total_blocks: u64,
    /// Free blocks (including blocks freed by the open transaction, reusable once it commits).
    pub free_blocks: u64,
    /// Blocks available for new data: free minus the reserve kept so deletions always work.
    pub avail_blocks: u64,
    /// Volume id chosen at format time.
    pub uuid: u64,
    /// Last committed transaction number.
    pub seq: u64,
}

/// One directory entry (`readdir`).
#[derive(Clone, Copy)]
pub struct DirEntry {
    /// Inode number.
    pub ino: Ino,
    /// File or directory.
    pub kind: Kind,
    name_len: u8,
    name: [u8; NAME_MAX],
}

impl DirEntry {
    pub(crate) fn new(ino: Ino, kind: Kind, name: &[u8]) -> DirEntry {
        let mut e = DirEntry { ino, kind, name_len: name.len() as u8, name: [0; NAME_MAX] };
        e.name[..name.len()].copy_from_slice(name);
        e
    }

    /// The name (validated UTF-8).
    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len as usize]).unwrap_or("")
    }
}

impl core::fmt::Debug for DirEntry {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("DirEntry").field("ino", &self.ino).field("kind", &self.kind).field("name", &self.name()).finish()
    }
}
