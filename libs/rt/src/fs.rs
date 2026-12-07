//! Files and directories: a small, `std::fs`-like API.
//!
//! Paths are UTF-8 strings (`/data/notes/todo.txt`); `.` and `..` are resolved lexically.
//! Relative paths (`notes/todo.txt`) resolve against the process working directory
//! ([`crate::env::current_dir`]) here, before the kernel sees them. `/` is the read-only
//! system image (programs, fonts, `/etc`); `/data` is the persistent disk (when one is
//! attached) — put user files and settings there. Names are up to [`NAME_MAX`] (255) bytes,
//! paths up to [`PATH_MAX`] bytes.
//!
//! ```ignore
//! use vibe_rt::fs::{self, File, OpenOptions, SeekFrom};
//!
//! fs::create_dir_all("/data/notes")?;
//! fs::write("/data/notes/todo.txt", "buy milk\n")?;
//! fs::append("/data/notes/todo.txt", "call mom\n")?;
//! let text = fs::read_to_string("/data/notes/todo.txt")?;
//!
//! let f = File::options().read(true).write(true).create(true).open("/data/log.bin")?;
//! f.seek(SeekFrom::End(0))?;
//! f.write_all(b"record")?;
//! f.sync_all()?;                      // durable now (otherwise within a few seconds)
//!
//! for e in fs::read_dir("/data/notes")? {
//!     let e = e?;
//!     println!("{} {} bytes", e.name, e.size);
//! }
//! let free = fs::statfs("/data")?.avail_bytes();
//! fs::rename("/data/notes/todo.txt", "/data/notes/done.txt")?;   // atomic, replaces
//! fs::remove_dir_all("/data/notes")?;
//! ```
//!
//! **Durability**: the kernel commits each disk filesystem a few seconds after the first
//! change, on [`File::sync_all`] / [`sync`], and before power off or reboot. A commit is
//! atomic: after a crash the disk shows exactly the state of the last commit. To replace a
//! file safely, write a temporary file, `sync_all` it, then [`rename`] it over the old one.
//!
//! **Errors** are [`Error`] codes: `NOT_FOUND`, `ALREADY_EXISTS`, `NOT_DIR`, `IS_DIR`,
//! `NOT_EMPTY`, `NO_SPACE` (nothing was changed), `READ_ONLY` (system image, or a disk that
//! hit an I/O error), `CROSS_DEVICE` (rename between filesystems), `NAME_TOO_LONG`,
//! `INVALID`, `IO`, and [`Error::EOF`] from [`File::read_exact`].
//!
//! Handles are not thread-safe cursors: threads sharing a [`File`] should use
//! [`File::read_at`] / [`File::write_at`]. Opening a file twice gives independent positions.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use vibe_abi::{Stat, StatFs, fs as vfs, sys as nr};

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle};
use crate::sys;
use crate::vmo::Vmo;

pub use vibe_abi::SnapInfo;
pub use vibe_abi::fs::{KIND_DEVICE, KIND_DIR, KIND_FILE};
pub use vibe_abi::limits::{NAME_MAX, PATH_MAX};

/// Raw filesystem syscalls (validated by the kernel; prefer the typed API).
pub mod raw {
    use super::*;

    fn ret(r: i64) -> Result<u64> {
        if r < 0 { Err(Error(-r)) } else { Ok(r as u64) }
    }
    fn call(n: u64, a: [u64; 6]) -> Result<u64> {
        ret(sys::syscall(n, a))
    }
    fn p(s: &str) -> (u64, u64) {
        (s.as_ptr() as u64, s.len() as u64)
    }
    use crate::env::absolute as abs;

    pub fn mkdir(path: &str) -> Result<()> {
        let path = abs(path);
        let (a, l) = p(&path);
        call(nr::FS_MKDIR, [a, l, 0, 0, 0, 0]).map(drop)
    }
    pub fn unlink(path: &str) -> Result<()> {
        let path = abs(path);
        let (a, l) = p(&path);
        call(nr::FS_UNLINK, [a, l, 0, 0, 0, 0]).map(drop)
    }
    pub fn rmdir(path: &str) -> Result<()> {
        let path = abs(path);
        let (a, l) = p(&path);
        call(nr::FS_RMDIR, [a, l, 0, 0, 0, 0]).map(drop)
    }
    pub fn rename(from: &str, to: &str) -> Result<()> {
        let (from, to) = (abs(from), abs(to));
        let ((a, l), (b, m)) = (p(&from), p(&to));
        call(nr::FS_RENAME, [a, l, b, m, 0, 0]).map(drop)
    }
    pub fn stat(path: &str) -> Result<Stat> {
        let path = abs(path);
        let (a, l) = p(&path);
        let mut s = Stat::default();
        let out = &mut s as *mut Stat as u64;
        call(nr::FS_STAT, [a, l, out, core::mem::size_of::<Stat>() as u64, 0, 0])?;
        Ok(s)
    }
    pub fn statfs(path: &str) -> Result<StatFs> {
        let path = abs(path);
        let (a, l) = p(&path);
        let mut s = StatFs::default();
        let out = &mut s as *mut StatFs as u64;
        call(nr::FS_STATFS, [a, l, out, core::mem::size_of::<StatFs>() as u64, 0, 0])?;
        Ok(s)
    }
    pub fn sync() -> Result<()> {
        call(nr::FS_SYNC, [0; 6]).map(drop)
    }
    pub fn file_stat(h: u32) -> Result<Stat> {
        let mut s = Stat::default();
        let out = &mut s as *mut Stat as u64;
        call(nr::FILE_STAT, [h as u64, out, core::mem::size_of::<Stat>() as u64, 0, 0, 0])?;
        Ok(s)
    }
    pub fn file_truncate(h: u32, size: u64) -> Result<()> {
        call(nr::FILE_TRUNCATE, [h as u64, size, 0, 0, 0, 0]).map(drop)
    }
    pub fn file_sync(h: u32) -> Result<()> {
        call(nr::FILE_SYNC, [h as u64, 0, 0, 0, 0, 0]).map(drop)
    }
    pub fn file_read_at(h: u32, buf: &mut [u8], off: u64) -> Result<usize> {
        let a = [h as u64, buf.as_mut_ptr() as u64, buf.len() as u64, off, 0, 0];
        call(nr::FILE_READ_AT, a).map(|v| v as usize)
    }
    pub fn file_write_at(h: u32, buf: &[u8], off: u64) -> Result<usize> {
        let a = [h as u64, buf.as_ptr() as u64, buf.len() as u64, off, 0, 0];
        call(nr::FILE_WRITE_AT, a).map(|v| v as usize)
    }
    /// `vibe_abi::fs::TIME_OMIT` / `TIME_NOW` are accepted.
    pub fn file_set_times(h: u32, crtime: u64, mtime: u64) -> Result<()> {
        call(nr::FILE_SET_TIMES, [h as u64, crtime, mtime, 0, 0, 0]).map(drop)
    }
}

/// Where [`File::seek`] moves to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeekFrom {
    Start(u64),
    End(i64),
    Current(i64),
}

/// File attributes ([`metadata`], [`File::metadata`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Metadata {
    /// `KIND_FILE`, `KIND_DIR`.
    pub kind: u32,
    /// Bytes; number of entries for a directory.
    pub size: u64,
    /// Disk space used, bytes.
    pub alloc_bytes: u64,
    /// ns since the Unix epoch (0 = unknown: the system image has no times).
    pub crtime: u64,
    pub mtime: u64,
    pub mode: u32,
    pub ino: u64,
    pub nlink: u32,
    /// Filesystem id: equal ids are on the same filesystem (so [`rename`] works).
    pub fs_id: u64,
    read_only: bool,
}

impl Metadata {
    fn from_raw(s: &Stat) -> Self {
        Self {
            kind: s.kind,
            size: s.size,
            alloc_bytes: s.alloc_bytes,
            crtime: s.crtime,
            mtime: s.mtime,
            mode: s.mode,
            ino: s.ino,
            nlink: s.nlink,
            fs_id: s.fs_id,
            read_only: s.flags & vfs::FLAG_READ_ONLY != 0,
        }
    }
    pub fn is_dir(&self) -> bool {
        self.kind == KIND_DIR
    }
    pub fn is_file(&self) -> bool {
        self.kind == KIND_FILE
    }
    pub fn len(&self) -> u64 {
        self.size
    }
    pub fn is_empty(&self) -> bool {
        self.size == 0
    }
    /// Modification time, ns since the Unix epoch (0 = unknown).
    pub fn modified(&self) -> u64 {
        self.mtime
    }
    pub fn created(&self) -> u64 {
        self.crtime
    }
    /// On a read-only filesystem.
    pub fn read_only(&self) -> bool {
        self.read_only
    }
}

/// Filesystem usage ([`statfs`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FsStats {
    pub block_size: u32,
    pub total_blocks: u64,
    pub free_blocks: u64,
    /// Blocks usable for new data (a small reserve is kept so deletions always work).
    pub avail_blocks: u64,
    pub fs_id: u64,
    /// e.g. `vibefs vda`, `system image`.
    pub name: String,
    flags: u32,
}

impl FsStats {
    pub fn total_bytes(&self) -> u64 {
        self.total_blocks * self.block_size as u64
    }
    pub fn free_bytes(&self) -> u64 {
        self.free_blocks * self.block_size as u64
    }
    pub fn avail_bytes(&self) -> u64 {
        self.avail_blocks * self.block_size as u64
    }
    pub fn read_only(&self) -> bool {
        self.flags & vfs::FLAG_READ_ONLY != 0
    }
    /// The filesystem hit an I/O or corruption error and went read-only.
    pub fn has_errors(&self) -> bool {
        self.flags & vfs::FLAG_ERRORS != 0
    }
}

/// How to open a file ([`File::options`]); like `std::fs::OpenOptions`.
#[derive(Clone, Debug, Default)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
}

impl OpenOptions {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn read(&mut self, v: bool) -> &mut Self {
        self.read = v;
        self
    }
    pub fn write(&mut self, v: bool) -> &mut Self {
        self.write = v;
        self
    }
    /// Every write goes to the end of the file (implies write).
    pub fn append(&mut self, v: bool) -> &mut Self {
        self.append = v;
        self
    }
    /// Truncate to 0 bytes (needs write).
    pub fn truncate(&mut self, v: bool) -> &mut Self {
        self.truncate = v;
        self
    }
    /// Create the file if missing (the parent directory must exist).
    pub fn create(&mut self, v: bool) -> &mut Self {
        self.create = v;
        self
    }
    /// Create the file, failing with `ALREADY_EXISTS` if it exists.
    pub fn create_new(&mut self, v: bool) -> &mut Self {
        self.create_new = v;
        self
    }
    /// The `FS_OPEN` flags these options stand for.
    pub fn flags(&self) -> u32 {
        let mut f = 0;
        if self.read || !(self.write || self.append) {
            f |= vfs::READ;
        }
        if self.write || self.append {
            f |= vfs::WRITE;
        }
        if self.append {
            f |= vfs::APPEND;
        }
        if self.truncate {
            f |= vfs::TRUNC;
        }
        if self.create || self.create_new {
            f |= vfs::CREATE;
        }
        if self.create_new {
            f |= vfs::EXCL;
        }
        f
    }
    pub fn open(&self, path: &str) -> Result<File> {
        File::open_flags(path, self.flags())
    }
}

/// An open file or directory. Closed when dropped.
#[derive(Debug)]
pub struct File(Handle);

impl File {
    /// Opens for reading.
    pub fn open(path: &str) -> Result<File> {
        Self::open_flags(path, vfs::READ)
    }

    /// Opens for writing, creating or truncating it.
    pub fn create(path: &str) -> Result<File> {
        Self::open_flags(path, vfs::READ | vfs::WRITE | vfs::CREATE | vfs::TRUNC)
    }

    /// Creates a new file for writing (`ALREADY_EXISTS` if it exists).
    pub fn create_new(path: &str) -> Result<File> {
        Self::open_flags(path, vfs::READ | vfs::WRITE | vfs::CREATE | vfs::EXCL)
    }

    pub fn options() -> OpenOptions {
        OpenOptions::new()
    }

    /// Opens with raw `vibe_abi::fs` flags.
    pub fn open_flags(path: &str, flags: u32) -> Result<File> {
        // SAFETY: fresh handle owned by us.
        sys::fs_open(&crate::env::absolute(path), flags)
            .map(|h| File(unsafe { Handle::from_raw(h) }))
    }

    pub fn from_handle(h: Handle) -> Self {
        File(h)
    }

    fn h(&self) -> u32 {
        self.0.raw()
    }

    /// Reads at the current position; `Ok(0)` at the end.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize> {
        sys::file_read(self.h(), buf)
    }

    /// Fills `buf` completely, or fails with [`Error::EOF`].
    pub fn read_exact(&self, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            match self.read(buf)? {
                0 => return Err(Error::EOF),
                n => buf = &mut buf[n..],
            }
        }
        Ok(())
    }

    /// Appends the rest of the file to `out`; returns the bytes read.
    pub fn read_to_end(&self, out: &mut Vec<u8>) -> Result<usize> {
        let start = out.len();
        let hint = self.metadata().map_or(0, |m| m.size as usize);
        let mut chunk = hint.clamp(4096, 1 << 20);
        loop {
            if out.capacity() - out.len() < chunk {
                out.reserve_exact(chunk);
            }
            let len = out.len();
            out.resize(len + chunk, 0);
            match self.read(&mut out[len..]) {
                Ok(0) => {
                    out.truncate(len);
                    return Ok(out.len() - start);
                }
                Ok(n) => out.truncate(len + n),
                Err(e) => {
                    out.truncate(len);
                    return Err(e);
                }
            }
            // Once the expected size is in, a small read finds the end: no extra megabyte
            // zeroed and no doubled capacity for a file read whole.
            chunk = if out.len() - start >= hint && hint > 0 {
                256
            } else {
                (chunk * 2).min(1 << 20)
            };
        }
    }

    /// Appends the rest of the file to `out` (`INVALID` if it is not UTF-8).
    pub fn read_to_string(&self, out: &mut String) -> Result<usize> {
        let mut v = Vec::new();
        let n = self.read_to_end(&mut v)?;
        out.push_str(core::str::from_utf8(&v).map_err(|_| Error::INVALID)?);
        Ok(n)
    }

    /// Writes at the current position (or the end, with append); returns the bytes written.
    pub fn write(&self, buf: &[u8]) -> Result<usize> {
        sys::file_write(self.h(), buf)
    }

    pub fn write_all(&self, mut buf: &[u8]) -> Result<()> {
        while !buf.is_empty() {
            match self.write(buf)? {
                0 => return Err(Error::IO),
                n => buf = &buf[n..],
            }
        }
        Ok(())
    }

    /// Reads at `offset` without moving the position.
    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        raw::file_read_at(self.h(), buf, offset)
    }

    /// Writes at `offset` without moving the position.
    pub fn write_at(&self, buf: &[u8], offset: u64) -> Result<usize> {
        raw::file_write_at(self.h(), buf, offset)
    }

    pub fn write_all_at(&self, mut buf: &[u8], mut offset: u64) -> Result<()> {
        while !buf.is_empty() {
            match self.write_at(buf, offset)? {
                0 => return Err(Error::IO),
                n => {
                    buf = &buf[n..];
                    offset += n as u64;
                }
            }
        }
        Ok(())
    }

    /// Moves the position; returns the new one. On a directory only `Start(cookie)` and
    /// `Current(0)` are valid (the position is an opaque readdir cookie).
    pub fn seek(&self, pos: SeekFrom) -> Result<u64> {
        let (off, whence) = match pos {
            SeekFrom::Start(o) => (o as i64, vfs::SEEK_SET),
            SeekFrom::End(o) => (o, vfs::SEEK_END),
            SeekFrom::Current(o) => (o, vfs::SEEK_CUR),
        };
        sys::file_seek(self.h(), off, whence)
    }

    pub fn stream_position(&self) -> Result<u64> {
        self.seek(SeekFrom::Current(0))
    }

    pub fn rewind(&self) -> Result<()> {
        self.seek(SeekFrom::Start(0)).map(drop)
    }

    /// Truncates or extends (with zeros) to `size` bytes. Needs write access.
    pub fn set_len(&self, size: u64) -> Result<()> {
        raw::file_truncate(self.h(), size)
    }

    /// Makes every completed change of this file's filesystem durable (blocks).
    pub fn sync_all(&self) -> Result<()> {
        raw::file_sync(self.h())
    }

    /// Same as [`File::sync_all`] (a commit covers data and metadata).
    pub fn sync_data(&self) -> Result<()> {
        self.sync_all()
    }

    pub fn metadata(&self) -> Result<Metadata> {
        raw::file_stat(self.h()).map(|s| Metadata::from_raw(&s))
    }

    /// Alias of [`File::metadata`].
    pub fn stat(&self) -> Result<Metadata> {
        self.metadata()
    }

    /// Sets the modification time (ns since the Unix epoch). Needs write access.
    pub fn set_modified(&self, mtime: u64) -> Result<()> {
        raw::file_set_times(self.h(), vfs::TIME_OMIT, mtime)
    }

    /// Sets the modification time to now ("touch").
    pub fn touch(&self) -> Result<()> {
        raw::file_set_times(self.h(), vfs::TIME_OMIT, vfs::TIME_NOW)
    }

    /// A VMO with the file's contents: zero-copy on the system image, a private snapshot
    /// copy on a disk (map it read-only or read+exec).
    pub fn vmo(&self) -> Result<Vmo> {
        // SAFETY: fresh handle owned by us.
        sys::file_get_vmo(self.h()).map(|h| Vmo::from_handle(unsafe { Handle::from_raw(h) }))
    }
}

impl AsHandle for File {
    fn as_handle(&self) -> &Handle {
        &self.0
    }
}

impl fmt::Write for File {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_all(s.as_bytes()).map_err(|_| fmt::Error)
    }
}

/// Reads a whole file.
pub fn read(path: &str) -> Result<Vec<u8>> {
    let f = File::open(path)?;
    let mut v = Vec::new();
    f.read_to_end(&mut v)?;
    Ok(v)
}

/// Reads a whole UTF-8 file.
pub fn read_to_string(path: &str) -> Result<String> {
    let mut s = String::new();
    File::open(path)?.read_to_string(&mut s)?;
    Ok(s)
}

/// Creates or replaces a file with `data`.
pub fn write(path: &str, data: impl AsRef<[u8]>) -> Result<()> {
    File::create(path)?.write_all(data.as_ref())
}

/// Replaces a small file atomically and durably (settings files): writes `PATH.tmp`, renames
/// it over `path` (creating the parent directories), then commits the volume, so a reader
/// or a power cut sees the old contents or the new ones, never a mix.
pub fn write_atomic(path: &str, data: impl AsRef<[u8]>) -> Result<()> {
    if let Some((dir, _)) = path.rsplit_once('/')
        && !dir.is_empty()
    {
        create_dir_all(dir)?;
    }
    let tmp = alloc::format!("{path}.tmp");
    let f = File::create(&tmp)?;
    f.write_all(data.as_ref())?;
    drop(f);
    rename(&tmp, path)?;
    sync()
}

/// Appends `data` to a file (created if missing).
pub fn append(path: &str, data: impl AsRef<[u8]>) -> Result<()> {
    File::options()
        .append(true)
        .create(true)
        .open(path)?
        .write_all(data.as_ref())
}

/// Copies a file's contents (creating or replacing `to`); returns the bytes copied.
pub fn copy(from: &str, to: &str) -> Result<u64> {
    let src = File::open(from)?;
    if src.metadata()?.is_dir() {
        return Err(Error::IS_DIR);
    }
    let dst = File::create(to)?;
    let mut buf = alloc::vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = src.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        dst.write_all(&buf[..n])?;
        total += n as u64;
    }
}

pub fn create_dir(path: &str) -> Result<()> {
    raw::mkdir(path)
}

/// Creates a directory and every missing parent (existing directories are fine).
pub fn create_dir_all(path: &str) -> Result<()> {
    let path = &*crate::env::absolute(path);
    match raw::mkdir(path) {
        Ok(()) => return Ok(()),
        Err(Error::ALREADY_EXISTS) if metadata(path)?.is_dir() => return Ok(()),
        Err(Error::NOT_FOUND) => {}
        Err(e) => return Err(e),
    }
    let p = path::parent(path).ok_or(Error::INVALID)?;
    create_dir_all(p)?;
    match raw::mkdir(path) {
        Err(Error::ALREADY_EXISTS) if metadata(path)?.is_dir() => Ok(()),
        r => r,
    }
}

pub fn remove_file(path: &str) -> Result<()> {
    raw::unlink(path)
}

/// Removes an empty directory.
pub fn remove_dir(path: &str) -> Result<()> {
    raw::rmdir(path)
}

/// Removes a directory and everything in it (or a file).
pub fn remove_dir_all(path: &str) -> Result<()> {
    let path = &*crate::env::absolute(path);
    if !metadata(path)?.is_dir() {
        return remove_file(path);
    }
    // Collect first: deleting while iterating is allowed but this keeps it simple.
    let entries: Vec<DirEntry> = read_dir(path)?.collect::<Result<_>>()?;
    for e in entries {
        let p = path::join(path, &e.name);
        if e.is_dir() {
            remove_dir_all(&p)?;
        } else {
            remove_file(&p)?;
        }
    }
    remove_dir(path)
}

/// Renames or moves, atomically replacing an existing target (same filesystem only:
/// `CROSS_DEVICE` otherwise).
pub fn rename(from: &str, to: &str) -> Result<()> {
    raw::rename(from, to)
}

pub fn metadata(path: &str) -> Result<Metadata> {
    raw::stat(path).map(|s| Metadata::from_raw(&s))
}

/// Alias of [`metadata`].
pub fn stat(path: &str) -> Result<Metadata> {
    metadata(path)
}

pub fn exists(path: &str) -> bool {
    metadata(path).is_ok()
}

/// Usage of the filesystem holding `path`.
pub fn statfs(path: &str) -> Result<FsStats> {
    let s = raw::statfs(path)?;
    let n = s.name.iter().position(|&b| b == 0).unwrap_or(s.name.len());
    Ok(FsStats {
        block_size: s.block_size,
        total_blocks: s.total_blocks,
        free_blocks: s.free_blocks,
        avail_blocks: s.avail_blocks,
        fs_id: s.fs_id,
        name: String::from_utf8_lossy(&s.name[..n]).into_owned(),
        flags: s.flags,
    })
}

/// Commits every filesystem (blocks until durable).
pub fn sync() -> Result<()> {
    raw::sync()
}

/// Creates a named copy-on-write snapshot of `/data`; requires a resource with `MANAGE`.
pub fn snap_create(resource: &Handle, name: &str) -> Result<()> {
    sys::fs_snap_create(resource.raw(), name).map(drop)
}

/// Lists snapshot names, creation times and sequences on `/data` without a capability.
pub fn snap_list() -> Result<Vec<SnapInfo>> {
    let mut buf = alloc::vec![SnapInfo::empty(); vibe_abi::limits::SNAP_MAX];
    let total = sys::fs_snap_list(&mut buf)? as usize;
    if total > buf.len() {
        buf.resize(total, SnapInfo::empty());
        let total2 = sys::fs_snap_list(&mut buf)? as usize;
        buf.truncate(total2.min(buf.len()));
    } else {
        buf.truncate(total);
    }
    Ok(buf)
}

/// Restores all of `/data`, including settings and secrets; requires a resource with `MANAGE`.
pub fn snap_restore(resource: &Handle, name: &str) -> Result<()> {
    sys::fs_snap_restore(resource.raw(), name).map(drop)
}

/// Deletes the named snapshot on `/data`; requires a resource with `MANAGE`.
pub fn snap_delete(resource: &Handle, name: &str) -> Result<()> {
    sys::fs_snap_delete(resource.raw(), name).map(drop)
}

/// Maps a whole file read-only for the rest of the process and returns its bytes: zero-copy
/// on the system image (fonts, images, data tables). The mapping is never unmapped.
pub fn map_static(path: &str) -> Result<&'static [u8]> {
    let f = File::open(path)?;
    let size = f.metadata()?.size as usize;
    if size == 0 {
        return Ok(&[]);
    }
    let (addr, _) = f.vmo()?.map(0, size, crate::vmo::READ)?.leak();
    // SAFETY: a leaked (never unmapped) read-only mapping of at least `size` bytes of a VMO
    // nobody can write (file VMOs never carry the WRITE right), so nothing writes these bytes
    // while the slice lives.
    Ok(unsafe { core::slice::from_raw_parts(addr as *const u8, size) })
}

/// A directory entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: u32,
    /// File size in bytes; number of entries for a directory.
    pub size: u64,
    /// ns since the Unix epoch (0 = unknown).
    pub mtime: u64,
}

impl DirEntry {
    pub fn is_dir(&self) -> bool {
        self.kind == KIND_DIR
    }
    pub fn is_file(&self) -> bool {
        self.kind == KIND_FILE
    }
}

/// Iterator over a directory's entries (unspecified order; the system image lists sorted).
pub struct ReadDir {
    dir: File,
    buf: Vec<vibe_abi::DirEntry>,
    pos: usize,
    done: bool,
}

impl ReadDir {
    /// The directory handle (e.g. to save `stream_position()` as a resume cookie).
    pub fn file(&self) -> &File {
        &self.dir
    }
}

impl Iterator for ReadDir {
    type Item = Result<DirEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos >= self.buf.len() {
            if self.done {
                return None;
            }
            self.buf.resize(16, vibe_abi::DirEntry::empty());
            match sys::file_readdir(self.dir.h(), &mut self.buf) {
                Ok(0) => {
                    self.done = true;
                    self.buf.clear();
                    return None;
                }
                Ok(n) => {
                    self.buf.truncate(n);
                    self.pos = 0;
                }
                Err(e) => {
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
        let e = &self.buf[self.pos];
        self.pos += 1;
        Some(Ok(DirEntry {
            name: String::from_utf8_lossy(e.name()).into_owned(),
            kind: e.kind,
            size: e.size,
            mtime: e.mtime,
        }))
    }
}

pub fn read_dir(path: &str) -> Result<ReadDir> {
    Ok(ReadDir {
        dir: File::open_flags(path, vfs::READ | vfs::DIRECTORY)?,
        buf: Vec::new(),
        pos: 0,
        done: false,
    })
}

/// Buffered reading (line by line, or small reads without a syscall each).
pub struct BufReader {
    file: File,
    buf: Vec<u8>,
    pos: usize,
    cap: usize,
}

impl BufReader {
    pub fn new(file: File) -> Self {
        Self::with_capacity(64 * 1024, file)
    }
    pub fn with_capacity(cap: usize, file: File) -> Self {
        Self {
            file,
            buf: alloc::vec![0; cap.max(16)],
            pos: 0,
            cap: 0,
        }
    }
    fn fill(&mut self) -> Result<&[u8]> {
        if self.pos >= self.cap {
            self.cap = self.file.read(&mut self.buf)?;
            self.pos = 0;
        }
        Ok(&self.buf[self.pos..self.cap])
    }
    pub fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        if self.pos >= self.cap && out.len() >= self.buf.len() {
            return self.file.read(out);
        }
        let avail = self.fill()?;
        let n = avail.len().min(out.len());
        out[..n].copy_from_slice(&avail[..n]);
        self.pos += n;
        Ok(n)
    }
    /// Appends one line including its `\n` (the last line may lack it) to `line`; returns the
    /// bytes read, 0 at the end. `INVALID` if the line is not UTF-8.
    pub fn read_line(&mut self, line: &mut String) -> Result<usize> {
        let mut bytes = Vec::new();
        loop {
            let avail = self.fill()?;
            if avail.is_empty() {
                break;
            }
            match avail.iter().position(|&b| b == b'\n') {
                Some(i) => {
                    bytes.extend_from_slice(&avail[..=i]);
                    self.pos += i + 1;
                    break;
                }
                None => {
                    bytes.extend_from_slice(avail);
                    self.pos = self.cap;
                }
            }
        }
        line.push_str(core::str::from_utf8(&bytes).map_err(|_| Error::INVALID)?);
        Ok(bytes.len())
    }
    /// Lines without their `\n` (or `\r\n`).
    pub fn lines(self) -> Lines {
        Lines { r: self }
    }
    pub fn into_inner(self) -> File {
        self.file
    }
}

pub struct Lines {
    r: BufReader,
}

impl Iterator for Lines {
    type Item = Result<String>;
    fn next(&mut self) -> Option<Result<String>> {
        let mut s = String::new();
        match self.r.read_line(&mut s) {
            Ok(0) => None,
            Ok(_) => {
                if s.ends_with('\n') {
                    s.pop();
                    if s.ends_with('\r') {
                        s.pop();
                    }
                }
                Some(Ok(s))
            }
            Err(e) => Some(Err(e)),
        }
    }
}

/// Buffered writing: small writes are collected and written in large chunks. Flushed on
/// drop (errors then are lost: call [`BufWriter::flush`] to see them).
pub struct BufWriter {
    file: Option<File>,
    buf: Vec<u8>,
    cap: usize,
}

impl BufWriter {
    pub fn new(file: File) -> Self {
        Self::with_capacity(64 * 1024, file)
    }
    pub fn with_capacity(cap: usize, file: File) -> Self {
        Self {
            file: Some(file),
            buf: Vec::with_capacity(cap),
            cap: cap.max(16),
        }
    }
    pub fn write(&mut self, data: &[u8]) -> Result<()> {
        if self.buf.len() + data.len() > self.cap {
            self.flush()?;
        }
        if data.len() >= self.cap {
            return self.file.as_ref().ok_or(Error::BAD_STATE)?.write_all(data);
        }
        self.buf.extend_from_slice(data);
        Ok(())
    }
    pub fn flush(&mut self) -> Result<()> {
        if !self.buf.is_empty() {
            let r = self.file.as_ref().ok_or(Error::BAD_STATE)?.write_all(&self.buf);
            self.buf.clear();
            r?;
        }
        Ok(())
    }
    /// Flushes and returns the file.
    pub fn into_inner(mut self) -> Result<File> {
        self.flush()?;
        self.file.take().ok_or(Error::BAD_STATE)
    }
}

impl fmt::Write for BufWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write(s.as_bytes()).map_err(|_| fmt::Error)
    }
}

impl Drop for BufWriter {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// Path string helpers (absolute, `/`-separated paths).
pub mod path {
    use alloc::string::String;
    use alloc::vec::Vec;

    /// `dir` + `/` + `name` (no doubled slash).
    pub fn join(dir: &str, name: &str) -> String {
        let mut s = String::from(dir.trim_end_matches('/'));
        s.push('/');
        s.push_str(name.trim_start_matches('/'));
        s
    }

    /// The parent directory (`None` for `/`).
    pub fn parent(path: &str) -> Option<&str> {
        let t = path.trim_end_matches('/');
        if t.is_empty() {
            return None;
        }
        match t.rfind('/') {
            Some(0) => Some("/"),
            Some(i) => Some(&t[..i]),
            None => None,
        }
    }

    /// The last component (`""` for `/`).
    pub fn file_name(path: &str) -> &str {
        let t = path.trim_end_matches('/');
        t.rsplit('/').next().unwrap_or("")
    }

    /// Resolves `rel` against the absolute directory `cwd` (`.`/`..` handled, result
    /// normalised). An absolute `rel` ignores `cwd`.
    pub fn resolve(cwd: &str, rel: &str) -> String {
        let mut parts: Vec<&str> = Vec::new();
        let full = if rel.starts_with('/') { [rel, ""] } else { [cwd, rel] };
        for c in full.iter().flat_map(|p| p.split('/')) {
            match c {
                "" | "." => {}
                ".." => {
                    parts.pop();
                }
                c => parts.push(c),
            }
        }
        let mut s = String::new();
        for p in &parts {
            s.push('/');
            s.push_str(p);
        }
        if s.is_empty() {
            s.push('/');
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::path::*;

    #[test]
    fn resolve_normalises() {
        assert_eq!(resolve("/data", "x"), "/data/x");
        assert_eq!(resolve("/data", "./x/../y"), "/data/y");
        assert_eq!(resolve("/data/a", ".."), "/data");
        assert_eq!(resolve("/data", "../../../.."), "/");
        assert_eq!(resolve("/", ""), "/");
        assert_eq!(resolve("/data", ""), "/data");
        assert_eq!(resolve("/data", "/abs//p/"), "/abs/p");
        assert_eq!(resolve("/data/", "a//b/./c/"), "/data/a/b/c");
        assert_eq!(resolve("/x", "..."), "/x/...");
    }

    #[test]
    fn components() {
        assert_eq!(join("/", "a"), "/a");
        assert_eq!(join("/data/", "/a"), "/data/a");
        assert_eq!(parent("/a/b/"), Some("/a"));
        assert_eq!(parent("/a"), Some("/"));
        assert_eq!(parent("/"), None);
        assert_eq!(file_name("/a/b/"), "b");
        assert_eq!(file_name("/"), "");
    }
}
