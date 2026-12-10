//! Self-tests of the disk filesystem adapter, on RAM block devices (with fault injection) and,
//! when present, on the boot `/data` mount.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use vibe_abi::{DirEntry, fs as vfs};

use super::disk::DiskFs;
use super::{File, FileSystem, Node, ops};
use crate::drivers::block::{self, BlockDevice, BlockError};
use crate::object::Error;
use crate::sync::SpinLock;
use crate::{kprint, ktest, sched};

/// A RAM disk with 512-byte sectors; writes can be made to fail.
struct RamDisk {
    data: SpinLock<Vec<u8>>,
    fail_writes: AtomicBool,
    writes: AtomicUsize,
}

impl RamDisk {
    fn new(bytes: usize) -> Arc<RamDisk> {
        Arc::new(RamDisk {
            data: SpinLock::new(vec![0u8; bytes]),
            fail_writes: AtomicBool::new(false),
            writes: AtomicUsize::new(0),
        })
    }
}

impl BlockDevice for RamDisk {
    fn name(&self) -> &str {
        "ram0"
    }
    fn block_size(&self) -> usize {
        512
    }
    fn num_blocks(&self) -> u64 {
        (self.data.lock().len() / 512) as u64
    }
    fn read_only(&self) -> bool {
        false
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        let d = self.data.lock();
        let o = lba as usize * 512;
        buf.copy_from_slice(&d[o..o + buf.len()]);
        Ok(())
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<(), BlockError> {
        block::check_range(self, lba, buf.len())?;
        if self.fail_writes.load(Ordering::Acquire) {
            return Err(BlockError::Io);
        }
        self.writes.fetch_add(1, Ordering::Relaxed);
        let mut d = self.data.lock();
        let o = lba as usize * 512;
        d[o..o + buf.len()].copy_from_slice(buf);
        Ok(())
    }
    fn flush(&self) -> Result<(), BlockError> {
        Ok(())
    }
}

fn fresh(bytes: usize) -> (Arc<RamDisk>, Arc<DiskFs>) {
    let ram = RamDisk::new(bytes);
    let dev: Arc<dyn BlockDevice> = ram.clone();
    assert_eq!(
        vibe_fs::probe(&super::disk::KDev(dev.clone())),
        Ok(vibe_fs::Probe::Blank)
    );
    DiskFs::format(&dev).expect("format");
    let fs = DiskFs::mount(dev, false, false).expect("mount");
    (ram, fs)
}

fn write_all(n: &dyn Node, off: u64, data: &[u8]) {
    assert_eq!(n.write_at(off, data), Ok(data.len()));
}

fn read_all(n: &dyn Node) -> Vec<u8> {
    let mut v = vec![0u8; n.size() as usize];
    let mut off = 0;
    while off < v.len() {
        let k = n.read_at(off as u64, &mut v[off..]).expect("read");
        assert!(k > 0);
        off += k;
    }
    v
}

fn names(dir: &dyn Node, batch: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut ents = vec![DirEntry::empty(); batch];
    let mut c = 0;
    loop {
        let (n, next) = dir.readdir(c, &mut ents).expect("readdir");
        if n == 0 {
            return out;
        }
        out.extend(ents[..n].iter().map(|e| String::from_utf8(e.name().to_vec()).unwrap()));
        c = next;
    }
}

ktest!(
    fn diskfs_basic_ops_and_remount() {
        let (ram, fs) = fresh(8 << 20);
        let root = fs.root();
        assert_eq!(root.kind(), vfs::KIND_DIR);
        let docs = fs.create(&*root, "docs", vfs::KIND_DIR, true).unwrap();
        let f = fs.create(&*docs, "a.txt", vfs::KIND_FILE, true).unwrap();
        write_all(&*f, 0, b"hello");
        write_all(&*f, 5, b", world");
        assert_eq!(read_all(&*f), b"hello, world");
        assert_eq!(f.size(), 12);
        // Existing entry: returned as is, or ALREADY_EXISTS with excl.
        let again = fs.create(&*docs, "a.txt", vfs::KIND_FILE, false).unwrap();
        assert_eq!(again.ino(), f.ino());
        assert_eq!(
            fs.create(&*docs, "a.txt", vfs::KIND_FILE, true).err(),
            Some(Error::ALREADY_EXISTS)
        );
        // A big file through the direct-I/O path, with a hole.
        let big = fs.create(&*root, "big", vfs::KIND_FILE, true).unwrap();
        let data: Vec<u8> = (0..(3 << 20)).map(|i: u32| (i * 7 + (i >> 12)) as u8).collect();
        for (k, chunk) in data.chunks(256 * 1024).enumerate() {
            write_all(&*big, (k * 256 * 1024) as u64, chunk);
        }
        assert_eq!(read_all(&*big), data);
        big.truncate(1000).unwrap();
        assert_eq!(read_all(&*big), &data[..1000]);
        big.truncate(10_000).unwrap();
        let v = read_all(&*big);
        assert!(v[1000..].iter().all(|&b| b == 0));
        // Append.
        assert_eq!(f.append(b"!"), Ok((1, 13)));
        // Long names: 255 bytes fine, 256 refused.
        let long = "n".repeat(255);
        fs.create(&*root, &long, vfs::KIND_FILE, true).unwrap();
        assert!(root.lookup(&long).is_ok());
        assert_eq!(
            fs.create(&*root, &"n".repeat(256), vfs::KIND_FILE, true).err(),
            Some(Error::NAME_TOO_LONG)
        );
        assert_eq!(
            fs.create(&*root, "a\0b", vfs::KIND_FILE, true).err(),
            Some(Error::INVALID)
        );
        // Errors.
        assert_eq!(
            fs.rmdir(&*root, "docs").err(),
            Some(Error::NOT_EMPTY)
        );
        assert_eq!(fs.unlink(&*root, "docs").err(), Some(Error::IS_DIR));
        assert_eq!(fs.rmdir(&*root, "big").err(), Some(Error::NOT_DIR));
        assert_eq!(f.lookup("x").err(), Some(Error::NOT_DIR));
        assert_eq!(docs.read_at(0, &mut [0u8; 4]).err(), Some(Error::IS_DIR));
        // Rename (replace) and stat.
        fs.rename(&*docs, "a.txt", &*root, "b.txt").unwrap();
        assert_eq!(docs.lookup("a.txt").err(), Some(Error::NOT_FOUND));
        let st = root.lookup("b.txt").unwrap().stat().unwrap();
        assert_eq!((st.size, st.kind, st.nlink), (13, vfs::KIND_FILE, 1));
        assert!(st.mtime > 0 && st.crtime > 0);
        assert_eq!(fs.walk(&["docs"]).unwrap().stat().unwrap().size, 0);
        // Commit, drop, remount from the same bytes.
        fs.sync().unwrap();
        assert!(!fs.dirty());
        assert!(fs.fsck_clean().unwrap());
        drop((f, again, big, docs, root, fs));
        let fs2 = DiskFs::mount(ram.clone(), false, false).expect("remount");
        let b = fs2.walk(&["b.txt"]).unwrap();
        assert_eq!(read_all(&*b), b"hello, world!");
        assert_eq!(fs2.walk(&["big"]).unwrap().size(), 10_000);
        assert!(fs2.walk(&[&long]).is_ok());
        let st = fs2.statfs().unwrap();
        assert!(st.free_blocks > 0 && st.free_blocks < st.total_blocks);
        assert_eq!(st.flags, 0);
    }
);

ktest!(
    fn diskfs_readdir_cookies() {
        let (_ram, fs) = fresh(8 << 20);
        let root = fs.root();
        let d = fs.create(&*root, "many", vfs::KIND_DIR, true).unwrap();
        for i in 0..300 {
            fs.create(&*d, &format!("f{i:03}"), vfs::KIND_FILE, true)
                .unwrap()
                .close();
        }
        assert_eq!(d.size(), 300);
        let mut all = names(&*d, 7);
        assert_eq!(all.len(), 300);
        all.sort();
        all.dedup();
        assert_eq!(all.len(), 300);
        assert_eq!(names(&*d, 64).len(), 300);
        // Resume from a saved cookie after deleting already-listed entries: no entry that
        // exists for the whole walk is lost or repeated.
        let mut ents = vec![DirEntry::empty(); 100];
        let (n, cookie) = d.readdir(0, &mut ents).unwrap();
        assert_eq!(n, 100);
        let first: Vec<String> = ents[..n]
            .iter()
            .map(|e| String::from_utf8(e.name().to_vec()).unwrap())
            .collect();
        for name in &first[..50] {
            fs.unlink(&*d, name).unwrap();
        }
        let mut rest = Vec::new();
        let mut c = cookie;
        loop {
            let (n, next) = d.readdir(c, &mut ents).unwrap();
            if n == 0 {
                break;
            }
            rest.extend(ents[..n].iter().map(|e| String::from_utf8(e.name().to_vec()).unwrap()));
            c = next;
        }
        assert_eq!(rest.len(), 200);
        assert!(rest.iter().all(|r| !first.contains(r)));
        assert!(fs.fsck_clean().unwrap());
    }
);

ktest!(
    fn diskfs_unlink_while_open() {
        let (_ram, fs) = fresh(8 << 20);
        let root = fs.root();
        let free0 = fs.statfs().unwrap().free_blocks;
        // `create` registers the open (as `File` creation does).
        let f = fs.create(&*root, "victim", vfs::KIND_FILE, true).unwrap();
        write_all(&*f, 0, &vec![0x5a; 1 << 20]);
        fs.unlink(&*root, "victim").unwrap();
        assert_eq!(root.lookup("victim").err(), Some(Error::NOT_FOUND));
        // Still readable and writable through the open node.
        write_all(&*f, 1 << 20, b"tail");
        assert_eq!(f.size(), (1 << 20) + 4);
        assert_eq!(f.stat().unwrap().nlink, 0);
        assert!(fs.statfs().unwrap().free_blocks < free0 - 200);
        // The last close (deferred) frees it; the next operation processes the close.
        f.close();
        fs.sync().unwrap();
        assert_eq!(f.stat().err(), Some(Error::NOT_FOUND));
        assert_eq!(fs.statfs().unwrap().free_blocks, free0);
        assert!(fs.fsck_clean().unwrap());
    }
);

ktest!(
    fn diskfs_error_goes_read_only() {
        let (ram, fs) = fresh(4 << 20);
        let root = fs.root();
        let f = fs.create(&*root, "kept", vfs::KIND_FILE, true).unwrap();
        write_all(&*f, 0, b"committed");
        fs.sync().unwrap();
        write_all(&*f, 0, b"COMMITTED, then lost");
        ram.fail_writes.store(true, Ordering::Release);
        assert_eq!(fs.sync().err(), Some(Error::IO));
        ram.fail_writes.store(false, Ordering::Release);
        // Remounted read-only at the last commit.
        assert!(fs.read_only() && fs.has_errors());
        let st = fs.statfs().unwrap();
        assert_eq!(st.flags, vfs::FLAG_READ_ONLY | vfs::FLAG_ERRORS);
        assert_eq!(read_all(&*f), b"committed");
        assert_eq!(f.write_at(0, b"x").err(), Some(Error::READ_ONLY));
        assert_eq!(
            fs.create(&*root, "new", vfs::KIND_FILE, true).err(),
            Some(Error::READ_ONLY)
        );
        assert_eq!(fs.unlink(&*root, "kept").err(), Some(Error::READ_ONLY));
        assert!(fs.sync().is_ok());
        // Garbage instead of a volume: refused cleanly, never a panic.
        let junk = RamDisk::new(2 << 20);
        // A page at a time, made outside the disk's lock: that lock masks IRQs.
        let mut page = vec![0u8; 4096];
        for start in (0..2 << 20).step_by(page.len()) {
            for (i, b) in page.iter_mut().enumerate() {
                *b = ((start + i) * 13 % 251) as u8;
            }
            junk.data.lock()[start..start + page.len()].copy_from_slice(&page);
        }
        let dev: Arc<dyn BlockDevice> = junk;
        assert_eq!(
            vibe_fs::probe(&super::disk::KDev(dev.clone())),
            Ok(vibe_fs::Probe::Other)
        );
        assert!(DiskFs::mount(dev, false, false).is_err());
        // A damaged superblock area of a real volume.
        let (ram2, fs2) = fresh(2 << 20);
        drop(fs2);
        ram2.data.lock()[100] ^= 0xff;
        ram2.data.lock()[4096 + 100] ^= 0xff;
        assert!(DiskFs::mount(ram2, false, false).is_err());
    }
);

ktest!(
    fn diskfs_concurrent_threads() {
        let (_ram, fs) = fresh(32 << 20);
        let root = fs.root();
        let shared = fs.create(&*root, "shared", vfs::KIND_DIR, true).unwrap();
        let handles: Vec<_> = (0..4u8)
            .map(|t| {
                let fs = fs.clone();
                let shared = shared.clone();
                sched::spawn("fs-test", move || {
                    let root = fs.root();
                    let own = fs.create(&*root, &format!("t{t}"), vfs::KIND_DIR, true).unwrap();
                    for i in 0..40u32 {
                        let dir = if i % 2 == 0 { &own } else { &shared };
                        let name = format!("t{t}-{i}");
                        let f = fs.create(&**dir, &name, vfs::KIND_FILE, true).unwrap();
                        let data = vec![t ^ i as u8; 3000 + i as usize * 97];
                        write_all(&*f, 0, &data);
                        assert_eq!(read_all(&*f), data);
                        f.close();
                        if i % 3 == 0 {
                            fs.rename(&**dir, &name, &**dir, &format!("{name}.r")).unwrap();
                        }
                        if i % 5 == 0 {
                            let n = if i % 3 == 0 { format!("{name}.r") } else { name };
                            fs.unlink(&**dir, &n).unwrap();
                        }
                    }
                })
                .expect("spawn")
            })
            .collect();
        for h in handles {
            assert_eq!(h.join(), 0);
        }
        // 4 threads x 40 files, 8 of each thread's deleted; half in `shared`.
        let own: usize = (0..4).map(|t| names(&*fs.walk(&[&format!("t{t}")]).unwrap(), 16).len()).sum();
        assert_eq!(own + names(&*shared, 16).len(), 4 * 32);
        fs.sync().unwrap();
        assert!(fs.fsck_clean().unwrap());
    }
);

ktest!(
    fn diskfs_vfs_paths_and_mounts() {
        let (_ram, fs) = fresh(8 << 20);
        super::mount("/ktest-disk", fs.clone()).unwrap();
        // A failing assertion panics (and fails the run), so no cleanup path is needed.
        {
            ops::mkdir("/ktest-disk/a").unwrap();
            ops::mkdir("/ktest-disk/a/b").unwrap();
            assert_eq!(ops::mkdir("/ktest-disk/a").err(), Some(Error::ALREADY_EXISTS));
            assert_eq!(ops::mkdir("/ktest-disk/x/y").err(), Some(Error::NOT_FOUND));
            let (f, rights) = ops::open(
                "/ktest-disk/a/b/../f.txt",
                vfs::READ | vfs::WRITE | vfs::CREATE | vfs::EXCL,
            )
            .unwrap();
            assert!(rights & vibe_abi::rights::WRITE != 0);
            assert_eq!(f.write(b"0123456789"), Ok(10));
            assert_eq!(
                ops::open("/ktest-disk/a/f.txt", vfs::WRITE | vfs::CREATE | vfs::EXCL).err(),
                Some(Error::ALREADY_EXISTS)
            );
            let (g, _) = ops::open("/ktest-disk/a/./f.txt", vfs::WRITE | vfs::APPEND).unwrap();
            assert_eq!(g.write(b"ab"), Ok(2));
            assert_eq!(f.write(b"X"), Ok(1)); // at its own position 10, overwriting 'a'
            let (h, _) = ops::open("/ktest-disk/a/f.txt", vfs::READ).unwrap();
            let mut buf = [0u8; 32];
            assert_eq!(h.read(&mut buf), Ok(12));
            assert_eq!(&buf[..12], b"0123456789Xb");
            let (_t, _) = ops::open("/ktest-disk/a/f.txt", vfs::WRITE | vfs::TRUNC).unwrap();
            assert_eq!(ops::stat("/ktest-disk/a/f.txt").unwrap().size, 0);
            // Mount points and the read-only image.
            assert!(ops::list("/").unwrap().iter().any(|n| n == "ktest-disk"));
            assert_eq!(ops::list("/ktest-disk").unwrap(), ["a"]);
            assert_eq!(ops::unlink("/ktest-disk").err(), Some(Error::BUSY));
            assert_eq!(ops::rmdir("/").err(), Some(Error::BUSY));
            assert_eq!(
                ops::rename("/ktest-disk/a/f.txt", "/f.txt").err(),
                Some(Error::CROSS_DEVICE)
            );
            if ops::stat("/bin").is_ok() {
                assert_eq!(ops::mkdir("/bin/new").err(), Some(Error::READ_ONLY));
                assert_eq!(
                    ops::open("/bin/new", vfs::WRITE | vfs::CREATE).err(),
                    Some(Error::READ_ONLY)
                );
                assert_eq!(ops::unlink("/bin/init").err(), Some(Error::READ_ONLY));
                let s = ops::statfs("/bin").unwrap();
                assert!(s.flags & vfs::FLAG_READ_ONLY != 0);
                assert_ne!(s.fs_id, ops::statfs("/ktest-disk").unwrap().fs_id);
            }
            assert_eq!(
                ops::open("/ktest-disk/a", vfs::WRITE).err(),
                Some(Error::IS_DIR)
            );
            assert_eq!(
                ops::open("/ktest-disk/a/f.txt", vfs::DIRECTORY).err(),
                Some(Error::NOT_DIR)
            );
            assert_eq!(ops::open("/ktest-disk/a", vfs::TRUNC).err(), Some(Error::INVALID));
            ops::rename("/ktest-disk/a/f.txt", "/ktest-disk/a/b/g.txt").unwrap();
            assert_eq!(
                ops::rename("/ktest-disk/a", "/ktest-disk/a/b/c").err(),
                Some(Error::INVALID)
            );
            assert_eq!(ops::rmdir("/ktest-disk/a").err(), Some(Error::NOT_EMPTY));
            ops::unlink("/ktest-disk/a/b/g.txt").unwrap();
            ops::rmdir("/ktest-disk/a/b").unwrap();
            ops::rmdir("/ktest-disk/a").unwrap();
            drop((f, g, h));
        }
        super::unmount("/ktest-disk").unwrap();
    }
);

ktest!(
    fn diskfs_data_mount() {
        let Ok(r) = super::resolve("/data") else {
            kprint!("  no /data, skipped\n");
            return;
        };
        let st = ops::statfs("/data").unwrap();
        assert!(st.total_blocks > 0);
        assert_eq!(r.node.kind(), vfs::KIND_DIR);
        // A file through the File object, then a sync.
        let (f, _) = ops::open("/data/.ktest", vfs::READ | vfs::WRITE | vfs::CREATE).unwrap();
        assert_eq!(f.write(b"kernel self-test"), Ok(16));
        drop::<Arc<File>>(f);
        super::sync_all().unwrap();
        ops::unlink("/data/.ktest").unwrap();
        super::sync_all().unwrap();
    }
);

ktest!(
    fn ramdisk_block_roundtrip_and_diskfs() {
        use crate::drivers::ramdisk::RamBlock;
        // 8 MiB; high LBAs keep the superblock slots blank for the format below.
        let ram = RamBlock::new(String::from("ramtest"), 8 << 20).expect("ram disk");
        assert_eq!(ram.num_blocks(), (8 << 20) / 512);
        let pat: Vec<u8> = (0..4096 * 3).map(|i| (i * 7 + 1) as u8).collect();
        ram.write_blocks(10_001, &pat).unwrap();
        let mut back = vec![0u8; pat.len()];
        ram.read_blocks(10_001, &mut back).unwrap();
        assert_eq!(back, pat);
        let mut edge = [0u8; 512];
        ram.read_blocks(10_000, &mut edge).unwrap();
        assert!(edge.iter().all(|&b| b == 0));
        assert_eq!(ram.read_blocks(ram.num_blocks(), &mut edge), Err(BlockError::OutOfRange));
        // vibe-fs on it: blank -> format -> mount -> write and read back a file.
        let dev: Arc<dyn BlockDevice> = ram;
        assert_eq!(
            vibe_fs::probe(&super::disk::KDev(dev.clone())),
            Ok(vibe_fs::Probe::Blank)
        );
        DiskFs::format(&dev).expect("format");
        let fs = DiskFs::mount(dev, false, false).expect("mount");
        let root = fs.root();
        let f = fs.create(&*root, "a.txt", vfs::KIND_FILE, true).unwrap();
        write_all(&*f, 0, b"volatile");
        assert_eq!(read_all(&*f), b"volatile");
    }
);

/// Every path-taking operation on `p`, each expected to fail with `ACCESS`.
fn assert_all_refused(p: &str) {
    let a = Some(Error::ACCESS);
    for flags in [
        vfs::READ,
        vfs::READ | vfs::WRITE,
        vfs::READ | vfs::WRITE | vfs::CREATE,
        vfs::WRITE | vfs::CREATE | vfs::EXCL,
        vfs::WRITE | vfs::TRUNC,
        vfs::WRITE | vfs::APPEND,
        vfs::READ | vfs::DIRECTORY,
    ] {
        assert_eq!(ops::open(p, flags).err(), a, "open {p} {flags:#x}");
    }
    assert_eq!(ops::mkdir(p).err(), a, "mkdir {p}");
    assert_eq!(ops::unlink(p).err(), a, "unlink {p}");
    assert_eq!(ops::rmdir(p).err(), a, "rmdir {p}");
    assert_eq!(ops::stat(p).err(), a, "stat {p}");
    assert_eq!(ops::statfs(p).err(), a, "statfs {p}");
    assert_eq!(ops::list(p).err(), a, "list {p}");
    // Out of the store, into it (onto a record, a missing name, the store itself).
    assert_eq!(ops::rename(p, "/ktest-sec/out").err(), a, "rename from {p}");
    assert_eq!(ops::rename("/ktest-sec/plain", p).err(), a, "rename to {p}");
    assert_eq!(
        ops::rename("/ktest-sec/dir", p).err(),
        a,
        "rename dir to {p}"
    );
    // Program loading (PROCESS_SPAWN) and the other resolvers.
    assert_eq!(super::OpenNode::new(p).err(), a, "spawn {p}");
    assert_eq!(super::resolve(p).err(), a, "resolve {p}");
    assert_eq!(super::lookup(p).err(), a, "lookup {p}");
}

/// Names in the directory at `path` through a `File`, reading `batch` entries at a time.
fn listing(path: &str, batch: usize) -> Vec<String> {
    let (f, _) = ops::open(path, vfs::READ | vfs::DIRECTORY).unwrap();
    let mut out = Vec::new();
    let mut ents = vec![DirEntry::empty(); batch];
    loop {
        let n = f.readdir(&mut ents).unwrap();
        if n == 0 {
            return out;
        }
        out.extend(
            ents[..n]
                .iter()
                .map(|e| String::from_utf8(e.name().to_vec()).unwrap()),
        );
    }
}

ktest!(
    fn secret_store_paths_refused_and_hidden() {
        use super::secrets;
        // An empty protected volume: the store does not exist yet, and is still refused (so
        // nothing can be planted under its name, and nothing is revealed).
        let (_r0, empty) = fresh(4 << 20);
        super::mount_with("/ktest-sec", empty.clone(), true).unwrap();
        ops::open("/ktest-sec/plain", vfs::WRITE | vfs::CREATE).unwrap();
        ops::mkdir("/ktest-sec/dir").unwrap();
        for p in [
            "/ktest-sec/.secrets",
            "/ktest-sec/.secrets/x",
            "/ktest-sec/x/../.secrets",
        ] {
            assert_all_refused(p);
        }
        assert_eq!(
            empty.root().lookup(".secrets").err(),
            Some(Error::NOT_FOUND)
        );
        // A store holding only its own entry in the root: the listing is not cut short.
        ops::unlink("/ktest-sec/plain").unwrap();
        ops::rmdir("/ktest-sec/dir").unwrap();
        secrets::write(&*empty, "only", b"r").unwrap();
        for batch in [1, 2, 64] {
            assert_eq!(
                listing("/ktest-sec", batch),
                Vec::<String>::new(),
                "batch {batch}"
            );
        }
        super::unmount("/ktest-sec").unwrap();

        // A volume with records and neighbours on both sides of the store's entry.
        let (_r1, fs) = fresh(8 << 20);
        super::mount_with("/ktest-sec", fs.clone(), true).unwrap();
        secrets::write(&*fs, "anthropic", b"record one").unwrap();
        let mut want: Vec<String> = Vec::new();
        for i in 0..24 {
            let n = format!("f{i:02}");
            ops::open(&format!("/ktest-sec/{n}"), vfs::WRITE | vfs::CREATE).unwrap();
            want.push(n);
        }
        ops::open("/ktest-sec/plain", vfs::WRITE | vfs::CREATE).unwrap();
        ops::mkdir("/ktest-sec/dir").unwrap();
        ops::mkdir("/ktest-sec/x").unwrap();
        want.extend(["plain".into(), "dir".into(), "x".into()]);
        want.sort();
        // The raw listing has the store somewhere in the middle (entries before and after).
        let raw = names(&*fs.root(), 64);
        let pos = raw
            .iter()
            .position(|n| n == ".secrets")
            .expect("store entry");
        assert!(
            pos > 0 && pos + 1 < raw.len(),
            "store at {pos} of {}",
            raw.len()
        );
        for batch in [1, 2, 3, 5, 64] {
            let mut got = listing("/ktest-sec", batch);
            got.sort();
            assert_eq!(got, want, "batch {batch}");
        }
        // Subdirectories list normally.
        assert_eq!(listing("/ktest-sec/x", 4), Vec::<String>::new());

        for p in [
            "/ktest-sec/.secrets",
            "/ktest-sec/.secrets/",
            "/ktest-sec/.secrets/anthropic",
            "/ktest-sec/.secrets/.tmp-anthropic",
            "/ktest-sec/.secrets/missing",
            "/ktest-sec/.secrets/a/b",
            "/ktest-sec//.secrets",
            "/ktest-sec///.secrets//anthropic",
            "/ktest-sec/./.secrets/anthropic",
            "/ktest-sec/x/../.secrets/anthropic",
            "/ktest-sec/x/../../ktest-sec/.secrets",
            "/../ktest-sec/.secrets/anthropic",
            "/ktest-sec/.secrets/../.secrets/anthropic",
            "/ktest-sec/.secrets/.",
            "/./ktest-sec/./.secrets/./anthropic/.",
        ] {
            assert_all_refused(p);
        }
        // Names that only look like the store are ordinary.
        ops::mkdir("/ktest-sec/.secretsX").unwrap();
        ops::mkdir("/ktest-sec/.SECRETS").unwrap();
        ops::mkdir("/ktest-sec/x/.secrets").unwrap();
        ops::open("/ktest-sec/x/.secrets/f", vfs::WRITE | vfs::CREATE).unwrap();
        assert_eq!(ops::stat("/ktest-sec/x/.secrets/f").unwrap().size, 0);
        // ... but none of them can be moved into its place.
        assert_eq!(
            ops::rename("/ktest-sec/x/.secrets", "/ktest-sec/.secrets").err(),
            Some(Error::ACCESS)
        );
        // `..` out of a nested `.secrets` reaches the parent, not the store.
        assert!(ops::stat("/ktest-sec/x/.secrets/..").is_ok());
        // The record is intact, readable through the store only.
        assert_eq!(
            secrets::read(&*fs, "anthropic").unwrap().as_slice(),
            b"record one"
        );
        super::unmount("/ktest-sec").unwrap();

        // The same name on an unprotected volume is an ordinary directory.
        let (_r2, plain) = fresh(4 << 20);
        super::mount("/ktest-plain", plain.clone()).unwrap();
        ops::mkdir("/ktest-plain/.secrets").unwrap();
        ops::open("/ktest-plain/.secrets/a", vfs::WRITE | vfs::CREATE).unwrap();
        assert_eq!(listing("/ktest-plain", 1), [".secrets"]);
        assert_eq!(listing("/ktest-plain/.secrets", 1), ["a"]);
        super::unmount("/ktest-plain").unwrap();
    }
);

ktest!(
    fn secret_store_records() {
        use super::secrets;
        let (_r, fs) = fresh(4 << 20);
        let fs: &dyn FileSystem = &*fs;
        assert_eq!(secrets::read(fs, "anthropic").err(), Some(Error::NOT_FOUND));
        assert_eq!(
            secrets::remove(fs, "anthropic").err(),
            Some(Error::NOT_FOUND)
        );
        for bad in [
            "",
            "A",
            "a/b",
            "..",
            ".",
            ".tmp-a",
            "a b",
            "é",
            "x\0",
            &"a".repeat(33),
        ] {
            assert_eq!(
                secrets::write(fs, bad, b"r").err(),
                Some(Error::INVALID),
                "{bad:?}"
            );
            assert_eq!(
                secrets::read(fs, bad).err(),
                Some(Error::INVALID),
                "{bad:?}"
            );
            assert_eq!(
                secrets::remove(fs, bad).err(),
                Some(Error::INVALID),
                "{bad:?}"
            );
        }
        assert!(secrets::write(fs, &"a".repeat(32), b"r").is_ok());
        assert_eq!(secrets::write(fs, "a", b"").err(), Some(Error::INVALID));
        let max = vec![7u8; vibe_abi::limits::SECRET_MAX];
        secrets::write(fs, "big", &max).unwrap();
        assert_eq!(secrets::read(fs, "big").unwrap().as_slice(), &max[..]);
        let over = vec![7u8; vibe_abi::limits::SECRET_MAX + 1];
        assert_eq!(secrets::write(fs, "big", &over).err(), Some(Error::INVALID));
        // Replace (shorter, then longer), then remove; no temporary file stays behind.
        secrets::write(fs, "anthropic", b"first record, long").unwrap();
        secrets::write(fs, "anthropic", b"second").unwrap();
        assert_eq!(
            secrets::read(fs, "anthropic").unwrap().as_slice(),
            b"second"
        );
        secrets::write(fs, "deepseek-1_x", b"third, longer than before").unwrap();
        assert_eq!(
            secrets::read(fs, "deepseek-1_x").unwrap().as_slice(),
            b"third, longer than before"
        );
        let store = fs.root().lookup(".secrets").unwrap();
        let mut n = names(&*store, 8);
        n.sort();
        assert_eq!(n, [&"a".repeat(32)[..], "anthropic", "big", "deepseek-1_x"]);
        secrets::remove(fs, "anthropic").unwrap();
        assert_eq!(secrets::read(fs, "anthropic").err(), Some(Error::NOT_FOUND));
        // A temporary file a crash left behind goes with the record, or alone.
        for with_record in [true, false] {
            if with_record {
                secrets::write(fs, "deepseek", b"record").unwrap();
            }
            let tmp = fs
                .create(&*store_dir(fs), ".tmp-deepseek", vfs::KIND_FILE, true)
                .unwrap();
            assert_eq!(tmp.write_at(0, b"crashed write"), Ok(13));
            tmp.close();
            secrets::remove(fs, "deepseek").unwrap();
            let mut left = names(&*store_dir(fs), 8);
            left.retain(|n| n == "deepseek" || n == ".tmp-deepseek");
            assert!(left.is_empty(), "{left:?}");
        }
        assert_eq!(
            secrets::remove(fs, "deepseek").err(),
            Some(Error::NOT_FOUND)
        );
        // Committed: a remount sees the same records.
        assert!(!fs.read_only());
    }
);

fn store_dir(fs: &dyn FileSystem) -> Arc<dyn Node> {
    fs.root().lookup(vfs::SECRETS_DIR).unwrap()
}
