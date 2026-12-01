//! Virtual file system: a mount table of [`FileSystem`]s, path resolution, and the [`File`]
//! kernel object (an open node + position).
//!
//! The system image (`-initrd`) is mounted read-only at `/` ([`initrd`]). The first suitable
//! virtio-blk disk is mounted read-write at `/data` ([`disk`]: vibe-fs, formatted on first
//! use if blank). Path operations (open with flags, mkdir, unlink, rename, stat, ...) live in
//! [`ops`]; background write-back and `sync` in [`writeback`].
//!
//! Locking: [`File`] positions are sleeping mutexes and disk filesystems use one fair
//! sleeping lock each, so every file operation may block. Nothing here may run in IRQ
//! context; dropping a [`File`] never blocks (disk closes are deferred, see
//! [`Node::close`]).

pub mod console;
pub mod disk;
pub mod fairlock;
pub mod initrd;
pub mod ops;
pub mod writeback;

#[cfg(feature = "selftest")]
mod disk_tests;
#[cfg(feature = "selftest")]
mod tests;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_abi::{DirEntry, Stat, StatFs, fs as vfs, limits, obj};

use crate::object::vmo::Vmo;
use crate::object::{Error, KResult, KernelObject, new_koid};
use crate::sync::{Mutex, SpinLock};
use crate::{info, warn};

/// A file, directory or device inside a filesystem.
pub trait Node: Send + Sync {
    /// `vibe_abi::fs::KIND_*`.
    fn kind(&self) -> u32;
    /// Bytes; number of entries for a directory.
    fn size(&self) -> u64;
    /// Inode number (unique within the filesystem).
    fn ino(&self) -> u64 {
        0
    }
    /// Attributes (`fs_id` and the read-only flag are filled in by the VFS).
    fn stat(&self) -> KResult<Stat> {
        let dir = self.kind() == vfs::KIND_DIR;
        Ok(Stat {
            ino: self.ino(),
            size: self.size(),
            kind: self.kind(),
            mode: if dir { 0o555 } else { 0o444 },
            nlink: 1,
            ..Stat::default()
        })
    }
    /// Child named `name` (one path component).
    fn lookup(&self, _name: &str) -> KResult<Arc<dyn Node>> {
        Err(Error::NOT_DIR)
    }
    fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> KResult<usize> {
        Err(if self.kind() == vfs::KIND_DIR {
            Error::IS_DIR
        } else {
            Error::UNSUPPORTED
        })
    }
    fn write_at(&self, _offset: u64, _buf: &[u8]) -> KResult<usize> {
        Err(Error::READ_ONLY)
    }
    /// Writes at the end of the file atomically; returns the bytes written and the new end.
    fn append(&self, _buf: &[u8]) -> KResult<(usize, u64)> {
        Err(Error::READ_ONLY)
    }
    fn truncate(&self, _size: u64) -> KResult<()> {
        Err(Error::READ_ONLY)
    }
    /// `None` leaves a time unchanged.
    fn set_times(&self, _crtime: Option<u64>, _mtime: Option<u64>) -> KResult<()> {
        Err(Error::READ_ONLY)
    }
    /// Fills `out` with directory entries starting at `cookie` (0 = first); returns how many
    /// and the cookie of the next one. 0 entries = end of directory.
    fn readdir(&self, _cookie: u64, _out: &mut [DirEntry]) -> KResult<(usize, u64)> {
        Err(Error::NOT_DIR)
    }
    /// A VMO with the file contents (zero-copy where the filesystem can).
    fn vmo(&self) -> KResult<Arc<Vmo>> {
        Err(if self.kind() == vfs::KIND_DIR {
            Error::IS_DIR
        } else {
            Error::UNSUPPORTED
        })
    }
    /// [`Node::vmo`] is cheap and shares physical pages (programs are mapped from it).
    fn zero_copy(&self) -> bool {
        false
    }
    /// Registers an open of this node (paired with exactly one [`Node::close`]). Prefer
    /// [`FileSystem::walk_open`], which resolves and registers atomically.
    fn open(&self) -> KResult<()> {
        Ok(())
    }
    /// The [`File`] went away. Called from `Drop`: must not block.
    fn close(&self) {}
}

pub trait FileSystem: Send + Sync {
    fn root(&self) -> Arc<dyn Node>;
    fn name(&self) -> &str;
    fn read_only(&self) -> bool;
    /// Resolves `comps` (no `.`/`..`) below the root.
    fn walk(&self, comps: &[&str]) -> KResult<Arc<dyn Node>> {
        let mut node = self.root();
        for c in comps {
            node = node.lookup(c)?;
        }
        Ok(node)
    }
    /// Resolves `comps` and registers an open of the result ([`Node::open`]) in one step, so
    /// a concurrent rename or unlink cannot free the node in between. The caller pairs it
    /// with [`Node::close`] (a [`File`] does).
    fn walk_open(&self, comps: &[&str]) -> KResult<Arc<dyn Node>> {
        let node = self.walk(comps)?;
        node.open()?;
        Ok(node)
    }
    /// Attributes of the node at `comps`, in one step (no race with a rename replacing it).
    fn stat_path(&self, comps: &[&str]) -> KResult<Stat> {
        self.walk(comps)?.stat()
    }
    /// Creates `name` in `dir` (`kind`: `KIND_FILE` / `KIND_DIR`). An existing entry is
    /// returned as is unless `excl` (then `ALREADY_EXISTS`). A returned regular file is
    /// registered as open, like [`FileSystem::walk_open`].
    fn create(
        &self,
        _dir: &dyn Node,
        _name: &str,
        _kind: u32,
        _excl: bool,
    ) -> KResult<Arc<dyn Node>> {
        Err(Error::READ_ONLY)
    }
    fn unlink(&self, _dir: &dyn Node, _name: &str) -> KResult<()> {
        Err(Error::READ_ONLY)
    }
    fn rmdir(&self, _dir: &dyn Node, _name: &str) -> KResult<()> {
        Err(Error::READ_ONLY)
    }
    fn rename(&self, _sdir: &dyn Node, _sname: &str, _ddir: &dyn Node, _dname: &str) -> KResult<()> {
        Err(Error::READ_ONLY)
    }
    /// Makes every completed change durable.
    fn sync(&self) -> KResult<()> {
        Ok(())
    }
    /// Usage (`fs_id` is filled in by the VFS).
    fn statfs(&self) -> KResult<StatFs> {
        let mut s = StatFs {
            block_size: 4096,
            flags: if self.read_only() { vfs::FLAG_READ_ONLY } else { 0 },
            ..StatFs::default()
        };
        put_name(&mut s.name, self.name());
        Ok(s)
    }
}

/// Copies a string into a NUL-padded fixed buffer (truncated at a char boundary).
pub fn put_name(out: &mut [u8], s: &str) {
    let mut n = s.len().min(out.len());
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    out[..n].copy_from_slice(&s.as_bytes()[..n]);
    out[n..].fill(0);
}

struct Mount {
    /// Normalised absolute path ("/" or "/data").
    path: String,
    comps: Vec<String>,
    fs: Arc<dyn FileSystem>,
    id: u64,
}

static MOUNTS: SpinLock<Vec<Mount>> = SpinLock::new(Vec::new());

/// Mounts `fs` at `path` (normalised absolute path).
pub fn mount(path: &str, fs: Arc<dyn FileSystem>) -> KResult<()> {
    let comps = normalize(path)?;
    let mut p = String::from("/");
    p.push_str(&comps.join("/"));
    let comps = comps.iter().map(|c| String::from(*c)).collect();
    let mut m = MOUNTS.lock();
    if m.iter().any(|x| x.path == p) {
        return Err(Error::ALREADY_EXISTS);
    }
    info!("fs: mounted {} at {}", fs.name(), p);
    m.push(Mount {
        path: p,
        comps,
        fs,
        id: new_koid(),
    });
    Ok(())
}

/// Removes the mount at `path` (open files keep their filesystem alive). Self-tests only.
pub fn unmount(path: &str) -> KResult<Arc<dyn FileSystem>> {
    let comps = normalize(path)?;
    let mut m = MOUNTS.lock();
    let i = m
        .iter()
        .position(|x| x.comps.len() == comps.len() && x.comps.iter().zip(&comps).all(|(a, b)| a == b))
        .ok_or(Error::NOT_FOUND)?;
    Ok(m.remove(i).fs)
}

/// Splits an absolute path into components, resolving `.` and `..` lexically.
pub fn normalize(path: &str) -> KResult<Vec<&str>> {
    if path.len() > limits::PATH_MAX {
        return Err(Error::NAME_TOO_LONG);
    }
    if !path.starts_with('/') {
        return Err(Error::INVALID);
    }
    let mut out: Vec<&str> = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            c if c.len() > limits::NAME_MAX => return Err(Error::NAME_TOO_LONG),
            c => out.push(c),
        }
    }
    Ok(out)
}

/// A resolved path: the node, its filesystem and the mount's id.
pub struct Resolved {
    pub node: Arc<dyn Node>,
    pub fs: Arc<dyn FileSystem>,
    pub fs_id: u64,
}

/// The mount covering `comps` (longest prefix) and how many components it consumes.
pub(crate) fn mount_for(comps: &[&str]) -> KResult<(Arc<dyn FileSystem>, u64, usize)> {
    let m = MOUNTS.lock();
    let mut best: Option<&Mount> = None;
    for mnt in m.iter() {
        if mnt.comps.len() <= comps.len()
            && mnt.comps.iter().zip(comps).all(|(a, b)| a == b)
            && best.is_none_or(|b| mnt.comps.len() > b.comps.len())
        {
            best = Some(mnt);
        }
    }
    let b = best.ok_or(Error::NOT_FOUND)?;
    Ok((b.fs.clone(), b.id, b.comps.len()))
}

/// Resolves normalised components.
pub fn resolve_comps(comps: &[&str]) -> KResult<Resolved> {
    let (fs, fs_id, skip) = mount_for(comps)?;
    let node = fs.walk(&comps[skip..])?;
    Ok(Resolved { node, fs, fs_id })
}

/// Resolves normalised components and registers an open of the node
/// ([`FileSystem::walk_open`]); hand the result to [`File::open`] or wrap it in [`OpenNode`].
pub fn resolve_comps_open(comps: &[&str]) -> KResult<Resolved> {
    let (fs, fs_id, skip) = mount_for(comps)?;
    let node = fs.walk_open(&comps[skip..])?;
    Ok(Resolved { node, fs, fs_id })
}

/// Resolves an absolute path.
pub fn resolve(path: &str) -> KResult<Resolved> {
    resolve_comps(&normalize(path)?)
}

/// A node kept open (registered with its filesystem) for as long as this lives: an unlink
/// or rename-replace meanwhile does not free it. Used to load programs.
pub struct OpenNode(Arc<dyn Node>);

impl OpenNode {
    pub fn new(path: &str) -> KResult<OpenNode> {
        Ok(OpenNode(resolve_comps_open(&normalize(path)?)?.node))
    }
}

impl core::ops::Deref for OpenNode {
    type Target = Arc<dyn Node>;
    fn deref(&self) -> &Arc<dyn Node> {
        &self.0
    }
}

impl Drop for OpenNode {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Resolves an absolute path to a node. Also reports whether its filesystem is read-only.
pub fn lookup(path: &str) -> KResult<(Arc<dyn Node>, bool)> {
    let r = resolve(path)?;
    let ro = r.fs.read_only();
    Ok((r.node, ro))
}

/// Whether `comps` is exactly a mount point.
fn is_mount_point(comps: &[&str]) -> bool {
    MOUNTS
        .lock()
        .iter()
        .any(|m| m.comps.len() == comps.len() && m.comps.iter().zip(comps).all(|(a, b)| a == b))
}

/// Names of mount points directly below the directory `comps`.
fn child_mounts(comps: &[&str]) -> Vec<String> {
    MOUNTS
        .lock()
        .iter()
        .filter(|m| {
            m.comps.len() == comps.len() + 1 && m.comps.iter().zip(comps).all(|(a, b)| a == b)
        })
        .map(|m| m.comps[comps.len()].clone())
        .collect()
}

/// Every mounted filesystem.
pub fn mounted() -> Vec<(String, Arc<dyn FileSystem>)> {
    MOUNTS
        .lock()
        .iter()
        .map(|m| (m.path.clone(), m.fs.clone()))
        .collect()
}

/// Commits every filesystem (power off, `FS_SYNC`). Returns the first error.
pub fn sync_all() -> KResult<()> {
    let mut r = Ok(());
    for (path, fs) in mounted() {
        if let Err(e) = fs.sync() {
            warn!("fs: sync of {} failed: {:?}", path, e);
            r = r.and(Err(e));
        }
    }
    r
}

struct FileState {
    /// Byte offset, or the readdir cookie of a directory.
    pos: u64,
    /// Directories: the filesystem's own entries are exhausted; `extra` indexes `mounts`.
    fs_done: bool,
    extra: usize,
}

/// An open file or directory.
pub struct File {
    koid: u64,
    node: Arc<dyn Node>,
    fs: Option<Arc<dyn FileSystem>>,
    fs_id: u64,
    append: bool,
    tracked: bool,
    /// Directories: mount points directly below (listed after the directory's entries).
    mounts: Vec<String>,
    state: Mutex<FileState>,
}

impl File {
    /// A file object not tied to a mount (no open tracking).
    pub fn new(node: Arc<dyn Node>) -> Arc<Self> {
        Arc::new(Self {
            koid: new_koid(),
            node,
            fs: None,
            fs_id: 0,
            append: false,
            tracked: false,
            mounts: Vec::new(),
            state: Mutex::new(FileState {
                pos: 0,
                fs_done: false,
                extra: 0,
            }),
        })
    }

    /// Wraps a resolved node whose open is already registered ([`resolve_comps_open`],
    /// [`FileSystem::create`]); the file's drop closes it.
    pub fn open(r: Resolved, comps: &[&str], append: bool) -> Arc<Self> {
        let mounts = if r.node.kind() == vfs::KIND_DIR {
            child_mounts(comps)
        } else {
            Vec::new()
        };
        Arc::new(Self {
            koid: new_koid(),
            node: r.node,
            fs: Some(r.fs),
            fs_id: r.fs_id,
            append,
            tracked: true,
            mounts,
            state: Mutex::new(FileState {
                pos: 0,
                fs_done: false,
                extra: 0,
            }),
        })
    }

    pub fn node(&self) -> &Arc<dyn Node> {
        &self.node
    }

    pub fn filesystem(&self) -> Option<&Arc<dyn FileSystem>> {
        self.fs.as_ref()
    }

    /// Reads at the current position, advancing it.
    pub fn read(&self, buf: &mut [u8]) -> KResult<usize> {
        let mut st = self.state.lock();
        let n = self.node.read_at(st.pos, buf)?;
        st.pos += n as u64;
        Ok(n)
    }

    pub fn write(&self, buf: &[u8]) -> KResult<usize> {
        let mut st = self.state.lock();
        if self.append {
            let (n, end) = self.node.append(buf)?;
            st.pos = end;
            return Ok(n);
        }
        let n = self.node.write_at(st.pos, buf)?;
        st.pos += n as u64;
        Ok(n)
    }

    pub fn seek(&self, offset: i64, whence: u32) -> KResult<u64> {
        let mut st = self.state.lock();
        let dir = self.node.kind() == vfs::KIND_DIR;
        if dir {
            // A directory position is an opaque cookie: only absolute positions make sense.
            match whence {
                vfs::SEEK_SET => {
                    st.pos = offset as u64;
                    st.fs_done = false;
                    st.extra = 0;
                }
                vfs::SEEK_CUR if offset == 0 => {}
                vfs::SEEK_CUR | vfs::SEEK_END => return Err(Error::INVALID),
                _ => return Err(Error::INVALID),
            }
            return Ok(st.pos);
        }
        let base: i128 = match whence {
            vfs::SEEK_SET => 0,
            vfs::SEEK_CUR => st.pos as i128,
            vfs::SEEK_END => self.node.size() as i128,
            _ => return Err(Error::INVALID),
        };
        let new = base + offset as i128;
        if !(0..=i64::MAX as i128).contains(&new) {
            return Err(Error::INVALID);
        }
        st.pos = new as u64;
        Ok(st.pos)
    }

    /// Reads up to `out.len()` directory entries from the current position.
    pub fn readdir(&self, out: &mut [DirEntry]) -> KResult<usize> {
        let mut st = self.state.lock();
        if out.is_empty() {
            return Ok(0);
        }
        if !st.fs_done {
            let (n, next) = self.node.readdir(st.pos, out)?;
            if n > 0 {
                st.pos = next;
                return Ok(n);
            }
            st.fs_done = true;
        }
        let mut n = 0;
        while n < out.len() && st.extra < self.mounts.len() {
            let name = &self.mounts[st.extra];
            st.extra += 1;
            if self.node.lookup(name).is_ok() {
                continue; // the directory has its own entry of that name
            }
            out[n] = dirent(name, vfs::KIND_DIR, 0, 0);
            n += 1;
        }
        Ok(n)
    }

    /// Attributes with the VFS fields filled in.
    pub fn stat(&self) -> KResult<Stat> {
        let mut s = self.node.stat()?;
        s.fs_id = self.fs_id;
        if self.fs.as_ref().is_some_and(|f| f.read_only()) {
            s.flags |= vfs::FLAG_READ_ONLY;
        }
        Ok(s)
    }
}

impl Drop for File {
    fn drop(&mut self) {
        if self.tracked {
            self.node.close();
        }
    }
}

impl KernelObject for File {
    fn obj_type(&self) -> u32 {
        obj::FILE
    }
    fn koid(&self) -> u64 {
        self.koid
    }
}

/// Builds a `DirEntry` (names longer than `NAME_MAX` are truncated; filesystems never
/// produce them).
pub fn dirent(name: &str, kind: u32, size: u64, mtime: u64) -> DirEntry {
    let mut e = DirEntry::empty();
    let n = name.len().min(limits::NAME_MAX);
    e.name[..n].copy_from_slice(&name.as_bytes()[..n]);
    e.name_len = n as u32;
    e.kind = kind;
    e.size = size;
    e.mtime = mtime;
    e
}

/// Mounts the system image at `/` and the data disk at `/data` (`LATE_INIT` stage `proc`).
pub fn init() {
    match initrd::InitrdFs::from_boot() {
        Ok(Some(fs)) => {
            let _ = mount("/", fs);
        }
        Ok(None) => warn!("fs: no system image (QEMU -initrd); userspace unavailable"),
        Err(e) => warn!("fs: invalid system image: {}", e),
    }
    console::init();
    disk::mount_data();
}
