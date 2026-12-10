//! The persistent filesystem: a [vibe-fs](vibe_fs) volume on a block device, behind the VFS
//! [`FileSystem`] / [`Node`] traits.
//!
//! # Mount policy (boot, [`mount_data`])
//! `data=<dev>` on the command line picks the device (`data=none`: no data disk); otherwise
//! every block device is considered in discovery order. A device holding a vibe-fs volume is
//! mounted (read-only if the device is); a **blank** writable device (both superblock slots
//! all zeros) is formatted first; anything else (foreign or damaged data) is logged and left
//! untouched. The first success is mounted at `/data`. No disk: no `/data`, boot goes on, unless
//! `ramdata=<MiB>` is given: then a volatile RAM disk of that size (clamped, see
//! [`crate::drivers::ramdisk`]) is created, formatted and mounted instead.
//!
//! `nbd=<ip>:<port>[/<export>]` comes before all of that: the NBD export it names (see
//! [`crate::drivers::nbd`]) is the only candidate, and boot waits until it is connected (or
//! [`crate::drivers::nbd::BOOT_TIMEOUT`], or `nbdwait=SECS`, passes: then there is no `/data`). `data=none` still
//! means no data disk at all.
//!
//! # Locking
//! One [`FairMutex`] per volume around the [`Fs`] (vibe-fs has no internal locking and sleeps
//! on device I/O under it). Every VFS call is one short critical section: large reads and
//! writes are split by the syscall layer, so a busy process delays others by at most one
//! chunk. No spinlock is held across I/O and nothing runs in IRQ context. User memory is never
//! touched under the lock (the syscall layer copies through kernel buffers).
//!
//! # Durability
//! Changes are committed by [`super::writeback`] [`SYNC_DELAY_NS`] after the first unsynced
//! change, by `FILE_SYNC` / `FS_SYNC`, and before power off / reboot.
//!
//! # Errors
//! An I/O or corruption error in the middle of a modification makes vibe-fs abandon the open
//! transaction ("poisoned"). The volume is then remounted **read-only** at its last commit
//! (uncommitted changes are lost, open files stay readable by inode number), `StatFs::flags`
//! reports `FLAG_ERRORS | FLAG_READ_ONLY`, and modifications fail with `READ_ONLY`. If even
//! that remount fails every call returns `IO`. A reboot mounts it read-write again. The
//! kernel never panics on disk contents.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use vibe_abi::{DirEntry, SnapInfo, Stat, StatFs, fs as vfs, limits};
use vibe_fs::{FormatOptions, Fs, Ino, Kind, MountOptions, Probe, ROOT_INO};

use super::fairlock::{FairGuard, FairMutex};
use super::{FileSystem, Node, dirent, put_name};
use crate::drivers::block::{self, BlockError};
use crate::object::vmo::Vmo;
use crate::object::{Error, KResult};
use crate::sync::SpinLock;
use crate::time::Instant;
use crate::{bootargs, info, time, warn};

/// Background commit delay after the first unsynced change.
pub const SYNC_DELAY_NS: u64 = 3_000_000_000;
/// Block cache per volume.
const CACHE_BYTES: usize = 8 << 20;
/// Bytes read per lock acquisition when snapshotting a file into a VMO.
const VMO_CHUNK: usize = 256 * 1024;

/// A kernel block device as seen by vibe-fs.
pub struct KDev(pub Arc<dyn block::BlockDevice>);

fn blk_err(e: BlockError) -> vibe_fs::Error {
    match e {
        BlockError::ReadOnly => vibe_fs::Error::ReadOnly,
        BlockError::Unsupported => vibe_fs::Error::Unsupported,
        _ => vibe_fs::Error::Io,
    }
}

impl vibe_fs::BlockDevice for KDev {
    fn block_size(&self) -> usize {
        self.0.block_size()
    }
    fn num_blocks(&self) -> u64 {
        self.0.num_blocks()
    }
    fn read_only(&self) -> bool {
        self.0.read_only()
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> vibe_fs::Result<()> {
        self.0.read_blocks(lba, buf).map_err(blk_err)
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> vibe_fs::Result<()> {
        self.0.write_blocks(lba, buf).map_err(blk_err)
    }
    fn flush(&self) -> vibe_fs::Result<()> {
        self.0.flush().map_err(blk_err)
    }
}

/// vibe-fs error -> syscall error.
pub fn map_err(e: vibe_fs::Error) -> Error {
    use vibe_fs::Error as E;
    match e {
        E::NotFound => Error::NOT_FOUND,
        E::Exists => Error::ALREADY_EXISTS,
        E::NotDir => Error::NOT_DIR,
        E::IsDir => Error::IS_DIR,
        E::NotEmpty => Error::NOT_EMPTY,
        E::NoSpace => Error::NO_SPACE,
        E::NameTooLong => Error::NAME_TOO_LONG,
        E::InvalidName | E::Invalid => Error::INVALID,
        E::FileTooLarge => Error::OUT_OF_RANGE,
        E::ReadOnly => Error::READ_ONLY,
        E::Unsupported => Error::UNSUPPORTED,
        E::Corrupt | E::Io | E::Poisoned => Error::IO,
    }
}

fn kind_of(k: Kind) -> u32 {
    match k {
        Kind::File => vfs::KIND_FILE,
        Kind::Dir => vfs::KIND_DIR,
    }
}

/// Timestamps: wall clock (ns since the Unix epoch) when there is an RTC, else monotonic.
fn clock_ns() -> u64 {
    crate::drivers::rtc::wall_ns().unwrap_or_else(time::now_ns)
}

fn mount_options(read_only: bool) -> MountOptions {
    MountOptions {
        read_only,
        cache_bytes: CACHE_BYTES,
        clock: Some(Box::new(clock_ns)),
    }
}

/// Counters (diagnostics and benchmarks).
#[derive(Default)]
pub struct DiskStats {
    pub commits: AtomicU64,
    pub last_commit_us: AtomicU64,
    pub background_commits: AtomicU64,
}

struct Inner {
    /// `None` once a failed volume could not even be remounted read-only.
    fs: Option<Fs<KDev>>,
}

/// A mounted vibe-fs volume.
pub struct DiskFs {
    me: Weak<DiskFs>,
    label: String,
    inner: FairMutex<Inner>,
    /// Inodes whose last `File` was dropped; closed under the lock by the next operation (or
    /// the write-back thread), because `Drop` must not block.
    closes: SpinLock<Vec<Ino>>,
    /// Monotonic deadline of the next background commit; 0 = clean / not scheduled.
    due: AtomicU64,
    ro: AtomicBool,
    errors: AtomicBool,
    pub stats: DiskStats,
}

impl DiskFs {
    /// Mounts the vibe-fs volume on `dev`. `background`: commit in the background and take
    /// part in `sync_all` (the boot mount; self-tests pass `false`).
    pub fn mount(
        dev: Arc<dyn block::BlockDevice>,
        read_only: bool,
        background: bool,
    ) -> Result<Arc<DiskFs>, vibe_fs::Error> {
        let label = format!("vibefs {}", dev.name());
        let fs = Fs::mount(KDev(dev), mount_options(read_only))?;
        let ro = fs.is_read_only();
        let d = Arc::new_cyclic(|me| DiskFs {
            me: me.clone(),
            label,
            inner: FairMutex::new(Inner { fs: Some(fs) }),
            closes: SpinLock::new(Vec::new()),
            due: AtomicU64::new(0),
            ro: AtomicBool::new(ro),
            errors: AtomicBool::new(false),
            stats: DiskStats::default(),
        });
        if background {
            super::writeback::register(&d);
        }
        Ok(d)
    }

    /// Formats `dev` (destroying its contents).
    pub fn format(dev: &Arc<dyn block::BlockDevice>) -> Result<(), vibe_fs::Error> {
        let mut uuid = [0u8; 8];
        // Not a secret, only unique: without an entropy source the clock alone is enough.
        if crate::random::fill(&mut uuid).is_err() {
            uuid = [0; 8];
        }
        let uuid = u64::from_le_bytes(uuid) ^ time::now_ns();
        vibe_fs::format(
            &KDev(dev.clone()),
            &FormatOptions {
                blocks: None,
                uuid,
                time: clock_ns(),
            },
        )
    }

    fn arc(&self) -> Arc<DiskFs> {
        self.me.upgrade().expect("DiskFs alive while used")
    }

    fn node(&self, ino: Ino, kind: u32) -> Arc<dyn Node> {
        Arc::new(DiskNode {
            fs: self.arc(),
            ino,
            kind,
        })
    }

    /// Takes the lock and processes deferred closes.
    fn lock(&self) -> FairGuard<'_, Inner> {
        let mut g = self.inner.lock();
        self.drain_closes(&mut g);
        g
    }

    fn drain_closes(&self, g: &mut Inner) {
        let list = core::mem::take(&mut *self.closes.lock());
        if let Some(fs) = g.fs.as_mut() {
            for ino in list {
                let _ = fs.close(ino);
            }
        }
    }

    /// Runs one filesystem operation under the lock; handles poisoning and schedules the
    /// background commit.
    fn op<R>(&self, f: impl FnOnce(&mut Fs<KDev>) -> vibe_fs::Result<R>) -> KResult<R> {
        let mut g = self.lock();
        let Some(fs) = g.fs.as_mut() else {
            return Err(Error::IO);
        };
        let r = f(fs);
        self.after(&mut g);
        r.map_err(map_err)
    }

    /// Like [`op`](Self::op) for modifications: refused up front on a read-only volume.
    fn op_mut<R>(&self, f: impl FnOnce(&mut Fs<KDev>) -> vibe_fs::Result<R>) -> KResult<R> {
        if self.ro.load(Ordering::Acquire) {
            return Err(if self.errors.load(Ordering::Acquire) && self.dead() {
                Error::IO
            } else {
                Error::READ_ONLY
            });
        }
        self.op(f)
    }

    fn dead(&self) -> bool {
        self.inner.lock().fs.is_none()
    }

    fn after(&self, g: &mut Inner) {
        let Some(fs) = g.fs.as_ref() else { return };
        if fs.is_poisoned() {
            self.degrade(g);
        } else if fs.has_unsynced_changes() && self.due.load(Ordering::Acquire) == 0 {
            self.due
                .store(time::now_ns() + SYNC_DELAY_NS, Ordering::Release);
            super::writeback::kick();
        }
    }

    /// The open transaction was abandoned: continue read-only from the last commit.
    fn degrade(&self, g: &mut Inner) {
        let Some(fs) = g.fs.take() else { return };
        self.errors.store(true, Ordering::Release);
        self.ro.store(true, Ordering::Release);
        self.due.store(0, Ordering::Release);
        warn!(
            "fs: {}: I/O or corruption error; changes since the last commit are lost, \
             remounting read-only",
            self.label
        );
        match Fs::mount(fs.into_device(), mount_options(true)) {
            Ok(f) => g.fs = Some(f),
            Err(e) => warn!("fs: {}: read-only remount failed ({}); unusable", self.label, e),
        }
    }

    /// The background commit deadline (0 = none).
    pub fn due(&self) -> u64 {
        self.due.load(Ordering::Acquire)
    }

    pub fn has_pending_closes(&self) -> bool {
        !self.closes.lock().is_empty()
    }

    /// Processes deferred closes now (write-back thread).
    pub fn drain(&self) {
        let mut g = self.lock();
        self.after(&mut g);
    }

    /// Commits now (`background`: the write-back thread's commit).
    pub fn commit(&self, background: bool) -> KResult<()> {
        let mut g = self.lock();
        self.due.store(0, Ordering::Release);
        let Some(fs) = g.fs.as_mut() else {
            return Err(Error::IO);
        };
        if fs.is_read_only() || !fs.has_unsynced_changes() {
            return Ok(());
        }
        let t = Instant::now();
        let r = fs.sync();
        let us = t.elapsed().as_micros() as u64;
        self.stats.commits.fetch_add(1, Ordering::Relaxed);
        self.stats.last_commit_us.store(us, Ordering::Relaxed);
        if background {
            self.stats.background_commits.fetch_add(1, Ordering::Relaxed);
        }
        self.after(&mut g);
        r.map_err(map_err)
    }

    /// Full consistency check (self-tests; reads the whole metadata tree under the lock).
    #[cfg(feature = "selftest")]
    pub fn fsck_clean(&self) -> KResult<bool> {
        self.op(|fs| fs.fsck().map(|r| r.is_clean()))
    }

    /// Whether the open transaction has uncommitted changes.
    pub fn dirty(&self) -> bool {
        self.inner
            .lock()
            .fs
            .as_ref()
            .is_some_and(|f| f.has_unsynced_changes())
    }

    pub fn has_errors(&self) -> bool {
        self.errors.load(Ordering::Acquire)
    }

    fn ino_of(n: &dyn Node) -> Ino {
        n.ino()
    }
}

impl FileSystem for DiskFs {
    fn root(&self) -> Arc<dyn Node> {
        self.node(ROOT_INO, vfs::KIND_DIR)
    }

    fn name(&self) -> &str {
        &self.label
    }

    fn read_only(&self) -> bool {
        self.ro.load(Ordering::Acquire)
    }

    fn walk(&self, comps: &[&str]) -> KResult<Arc<dyn Node>> {
        let (ino, kind) = self.op(|fs| {
            let ino = lookup_path(fs, comps)?;
            Ok((ino, kind_of(fs.stat(ino)?.kind)))
        })?;
        Ok(self.node(ino, kind))
    }

    /// Lookup and open registration under one lock acquisition.
    fn walk_open(&self, comps: &[&str]) -> KResult<Arc<dyn Node>> {
        let (ino, kind) = self.op(|fs| {
            let ino = lookup_path(fs, comps)?;
            let kind = fs.stat(ino)?.kind;
            if kind == Kind::File {
                fs.open(ino)?;
            }
            Ok((ino, kind_of(kind)))
        })?;
        Ok(self.node(ino, kind))
    }

    fn stat_path(&self, comps: &[&str]) -> KResult<Stat> {
        self.op(|fs| {
            let ino = lookup_path(fs, comps)?;
            fs.stat(ino)
        })
        .map(|s| to_stat(&s))
    }

    fn create(&self, dir: &dyn Node, name: &str, kind: u32, excl: bool) -> KResult<Arc<dyn Node>> {
        let d = Self::ino_of(dir);
        let k = if kind == vfs::KIND_DIR {
            Kind::Dir
        } else {
            Kind::File
        };
        let lookup_first = |fs: &mut Fs<KDev>| match fs.lookup(d, name) {
            Ok(i) if excl => {
                let _ = i;
                Err(vibe_fs::Error::Exists)
            }
            Ok(i) => Ok(Some((i, kind_of(fs.stat(i)?.kind)))),
            Err(vibe_fs::Error::NotFound) => Ok(None),
            Err(e) => Err(e),
        };
        if self.read_only() {
            // Opening an existing file with CREATE is still fine on a read-only volume.
            let found = self.op(|fs| {
                let r = lookup_first(fs)?;
                if let Some((i, vfs::KIND_FILE)) = r {
                    fs.open(i)?;
                }
                Ok(r)
            })?;
            return match found {
                Some((i, k)) => Ok(self.node(i, k)),
                None => Err(Error::READ_ONLY),
            };
        }
        let (ino, kind) = self.op_mut(|fs| {
            let (ino, kind) = match lookup_first(fs)? {
                Some(x) => x,
                None => (fs.create(d, name, k)?, kind_of(k)),
            };
            // Registered open in the same step (see `FileSystem::create`).
            if kind == vfs::KIND_FILE {
                fs.open(ino)?;
            }
            Ok((ino, kind))
        })?;
        Ok(self.node(ino, kind))
    }

    fn unlink(&self, dir: &dyn Node, name: &str) -> KResult<()> {
        let d = Self::ino_of(dir);
        self.op_mut(|fs| fs.unlink(d, name))
    }

    fn rmdir(&self, dir: &dyn Node, name: &str) -> KResult<()> {
        let d = Self::ino_of(dir);
        self.op_mut(|fs| fs.rmdir(d, name))
    }

    fn rename(&self, sdir: &dyn Node, sname: &str, ddir: &dyn Node, dname: &str) -> KResult<()> {
        let (s, d) = (Self::ino_of(sdir), Self::ino_of(ddir));
        self.op_mut(|fs| fs.rename(s, sname, d, dname))
    }

    fn sync(&self) -> KResult<()> {
        self.commit(false)
    }

    fn statfs(&self) -> KResult<StatFs> {
        let st = self.op(|fs| Ok(fs.statfs()))?;
        let mut flags = 0;
        if self.read_only() {
            flags |= vfs::FLAG_READ_ONLY;
        }
        if self.has_errors() {
            flags |= vfs::FLAG_ERRORS;
        }
        let mut s = StatFs {
            block_size: st.block_size,
            flags,
            total_blocks: st.total_blocks,
            free_blocks: st.free_blocks,
            avail_blocks: st.avail_blocks,
            fs_id: 0,
            name: [0; 32],
        };
        put_name(&mut s.name, &self.label);
        Ok(s)
    }

    fn snap_create(&self, name: &str) -> KResult<SnapInfo> {
        let s = self.op_mut(|fs| fs.snapshot_create(name))?;
        self.due.store(0, Ordering::Release);
        info!("fs: {}: created snapshot '{}'", self.label, name);
        Ok(to_snap_info(&s))
    }

    fn snap_list(&self) -> KResult<Vec<SnapInfo>> {
        self.op(|fs| Ok(fs.snapshot_list().iter().map(to_snap_info).collect()))
    }

    fn snap_restore(&self, name: &str) -> KResult<()> {
        self.op_mut(|fs| fs.snapshot_restore(name))?;
        self.due.store(0, Ordering::Release);
        info!("fs: {}: restored snapshot '{}'", self.label, name);
        Ok(())
    }

    fn snap_delete(&self, name: &str) -> KResult<()> {
        self.op_mut(|fs| fs.snapshot_delete(name))?;
        self.due.store(0, Ordering::Release);
        info!("fs: {}: deleted snapshot '{}'", self.label, name);
        Ok(())
    }
}

fn to_snap_info(s: &vibe_fs::SnapshotInfo) -> SnapInfo {
    let mut out = SnapInfo::empty();
    out.seq = s.seq;
    out.created = s.created;
    out.nodes = s.nodes;
    let bytes = s.name().as_bytes();
    let n = bytes.len().min(limits::SNAP_NAME_MAX);
    out.name_len = n as u32;
    out.name[..n].copy_from_slice(&bytes[..n]);
    out
}

fn lookup_path(fs: &mut Fs<KDev>, comps: &[&str]) -> vibe_fs::Result<Ino> {
    let mut ino = ROOT_INO;
    for c in comps {
        ino = fs.lookup(ino, c)?;
    }
    Ok(ino)
}

/// A file or directory of a [`DiskFs`], by inode number (inode numbers are never reused, so a
/// node of a deleted file just reports `NOT_FOUND`).
pub struct DiskNode {
    fs: Arc<DiskFs>,
    ino: Ino,
    kind: u32,
}

impl DiskNode {
    fn is_file(&self) -> bool {
        self.kind == vfs::KIND_FILE
    }
}

fn to_stat(s: &vibe_fs::Stat) -> Stat {
    let dir = s.kind == Kind::Dir;
    Stat {
        ino: s.ino,
        size: if dir { s.entries } else { s.size },
        alloc_bytes: s.blocks * vibe_fs::BLOCK_SIZE as u64,
        crtime: s.crtime,
        mtime: s.mtime,
        kind: kind_of(s.kind),
        mode: s.mode as u32,
        nlink: s.nlink,
        flags: 0,
        fs_id: 0,
    }
}

impl Node for DiskNode {
    fn kind(&self) -> u32 {
        self.kind
    }

    fn size(&self) -> u64 {
        self.stat().map_or(0, |s| s.size)
    }

    fn ino(&self) -> u64 {
        self.ino
    }

    fn stat(&self) -> KResult<Stat> {
        let ino = self.ino;
        self.fs.op(|fs| fs.stat(ino)).map(|s| to_stat(&s))
    }

    fn lookup(&self, name: &str) -> KResult<Arc<dyn Node>> {
        if self.kind != vfs::KIND_DIR {
            return Err(Error::NOT_DIR);
        }
        let d = self.ino;
        let (ino, kind) = self.fs.op(|fs| {
            let i = fs.lookup(d, name)?;
            Ok((i, kind_of(fs.stat(i)?.kind)))
        })?;
        Ok(self.fs.node(ino, kind))
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> KResult<usize> {
        let ino = self.ino;
        self.fs.op(|fs| fs.read_at(ino, offset, buf))
    }

    fn write_at(&self, offset: u64, buf: &[u8]) -> KResult<usize> {
        let ino = self.ino;
        self.fs.op_mut(|fs| fs.write_at(ino, offset, buf))
    }

    fn append(&self, buf: &[u8]) -> KResult<(usize, u64)> {
        let ino = self.ino;
        self.fs.op_mut(|fs| {
            let end = fs.stat(ino)?.size;
            let n = fs.write_at(ino, end, buf)?;
            Ok((n, end + n as u64))
        })
    }

    fn truncate(&self, size: u64) -> KResult<()> {
        let ino = self.ino;
        self.fs.op_mut(|fs| fs.truncate(ino, size))
    }

    fn set_times(&self, crtime: Option<u64>, mtime: Option<u64>) -> KResult<()> {
        let ino = self.ino;
        self.fs.op_mut(|fs| fs.set_times(ino, crtime, mtime))
    }

    fn readdir(&self, cookie: u64, out: &mut [DirEntry]) -> KResult<(usize, u64)> {
        let d = self.ino;
        self.fs.op(|fs| {
            let mut c = cookie;
            let mut n = 0;
            while n < out.len() {
                let Some((e, next)) = fs.readdir(d, c)? else {
                    break;
                };
                // The entry may vanish between `readdir` and `stat` only through corruption.
                let st = fs.stat(e.ino)?;
                let size = if st.kind == Kind::Dir {
                    st.entries
                } else {
                    st.size
                };
                debug_assert!(e.name().len() <= limits::NAME_MAX);
                out[n] = dirent(e.name(), kind_of(e.kind), size, st.mtime);
                n += 1;
                c = next;
            }
            Ok((n, c))
        })
    }

    /// A private snapshot copy (see `FILE_GET_VMO`).
    fn vmo(&self) -> KResult<Arc<Vmo>> {
        if !self.is_file() {
            return Err(Error::IS_DIR);
        }
        let size = self.stat()?.size;
        if size == 0 {
            return Err(Error::INVALID);
        }
        if size > limits::VMO_MAX as u64 {
            return Err(Error::NO_MEMORY);
        }
        let size = size as usize;
        let v = Vmo::new_anon(size)?;
        let mut buf = vec![0u8; size.min(VMO_CHUNK)];
        let mut off = 0;
        while off < size {
            let want = (size - off).min(buf.len());
            let n = self.read_at(off as u64, &mut buf[..want])?;
            if n == 0 {
                break; // truncated meanwhile: the rest stays zero
            }
            v.write(off, &buf[..n])?;
            off += n;
        }
        Ok(v)
    }

    fn open(&self) -> KResult<()> {
        if !self.is_file() {
            return Ok(());
        }
        let ino = self.ino;
        self.fs.op(|fs| fs.open(ino))
    }

    fn close(&self) {
        if !self.is_file() {
            return;
        }
        self.fs.closes.lock().push(self.ino);
        super::writeback::kick();
    }
}

/// Boot: finds the data disk and mounts it at `/data` (see the module docs).
pub fn mount_data() {
    let want = bootargs::value("data");
    if want == Some("none") {
        info!("fs: data=none, no data disk");
        return;
    }
    // `nbd=<ip>:<port>[/<export>]`: that export is the only candidate.
    let devs: Vec<_> = if let Some(spec) = bootargs::value("nbd") {
        if let Some(name) = want {
            warn!("fs: data={name}: ignored, nbd= is given");
        }
        match crate::drivers::nbd::create_from_bootargs(spec) {
            Some(d) => {
                block::register(d.clone());
                vec![d]
            }
            None => {
                info!("fs: no nbd device, no /data");
                return;
            }
        }
    } else {
        // `ramdata=<MiB>`: a volatile RAM disk, only when there is no other block device.
        if want.is_none() && block::devices().is_empty() {
            crate::drivers::ramdisk::create_from_bootargs();
        }
        match want {
            Some(name) => match block::find(name) {
                Some(d) => vec![d],
                None => {
                    warn!("fs: data={}: no such block device", name);
                    return;
                }
            },
            None => block::devices(),
        }
    };
    if devs.is_empty() {
        info!("fs: no block device, no /data");
        return;
    }
    for dev in devs {
        let t = Instant::now();
        let name = String::from(dev.name());
        let probe = vibe_fs::probe(&KDev(dev.clone()));
        let fresh = match probe {
            Ok(Probe::VibeFs) => false,
            Ok(Probe::Blank) if !dev.read_only() => {
                if let Err(e) = DiskFs::format(&dev) {
                    warn!("fs: {}: format failed: {}", name, e);
                    continue;
                }
                true
            }
            Ok(Probe::Blank) => {
                info!("fs: {}: blank and read-only, skipped", name);
                continue;
            }
            Ok(Probe::Other) => {
                info!("fs: {}: not a vibe-fs volume, left untouched", name);
                continue;
            }
            Err(e) => {
                warn!("fs: {}: probe failed: {}", name, e);
                continue;
            }
        };
        let fs = match DiskFs::mount(dev.clone(), dev.read_only(), true) {
            Ok(f) => f,
            Err(e) => {
                warn!("fs: {}: vibe-fs volume does not mount ({}), left untouched", name, e);
                continue;
            }
        };
        let st = fs.statfs().unwrap_or_default();
        if super::mount_with("/data", fs.clone(), true).is_err() {
            return;
        }
        info!(
            "fs: /data: {} MiB on {}{}{}, {} MiB free, mounted in {} us",
            (st.total_blocks * 4096) >> 20,
            name,
            if fresh { " (formatted)" } else { "" },
            if fs.read_only() { " read-only" } else { "" },
            (st.avail_blocks * 4096) >> 20,
            t.elapsed().as_micros()
        );
        return;
    }
    info!("fs: no usable data disk, no /data");
}
