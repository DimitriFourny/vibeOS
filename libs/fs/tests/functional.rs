//! Functional tests: every operation, error paths, boundary sizes, big directories, deep
//! trees, full-disk behaviour.

mod common;
use common::*;

use vibe_fs::*;

fn file(fs: &mut Fs<MemDevice>, path: &str) -> Ino {
    let (d, n) = fs.resolve_parent(path).unwrap();
    fs.create(d, n, Kind::File).unwrap()
}

fn read_all(fs: &mut Fs<MemDevice>, ino: Ino) -> Vec<u8> {
    let size = fs.stat(ino).unwrap().size as usize;
    let mut v = vec![0u8; size];
    assert_eq!(fs.read_at(ino, 0, &mut v).unwrap(), size);
    v
}

#[test]
fn format_and_mount() {
    let fs = new_fs(MIB);
    let s = fs.statfs();
    assert_eq!(s.block_size, 4096);
    assert_eq!(s.total_blocks, 256);
    assert!(s.free_blocks > 200 && s.avail_blocks < s.free_blocks);
    let mut fs = remount(fs);
    assert_fsck(&mut fs, "fresh");
    assert_eq!(fs.read_dir(ROOT_INO).unwrap().len(), 0);
    let st = fs.stat(ROOT_INO).unwrap();
    assert_eq!((st.kind, st.parent, st.crtime), (Kind::Dir, ROOT_INO, 1));
}

#[test]
fn probe_and_dirty_flag() {
    let dev = MemDevice::new(4 * MIB);
    assert_eq!(probe(&dev), Ok(Probe::Blank));
    dev.with_image(|v| v[100] = 1);
    assert_eq!(probe(&dev), Ok(Probe::Other));
    format(&dev, &FormatOptions::default()).unwrap();
    assert_eq!(probe(&dev), Ok(Probe::VibeFs));
    let mut fs = Fs::mount(dev, MountOptions::default()).unwrap();
    assert!(!fs.has_unsynced_changes());
    fs.stat(ROOT_INO).unwrap();
    assert!(!fs.has_unsynced_changes());
    fs.write_file("/x", b"1").unwrap();
    assert!(fs.has_unsynced_changes());
    fs.sync().unwrap();
    assert!(!fs.has_unsynced_changes());
    assert_eq!(fs.create(ROOT_INO, "x", Kind::File), Err(Error::Exists));
    assert!(!fs.has_unsynced_changes(), "a failed operation changed nothing");
}

#[test]
fn format_errors() {
    assert_eq!(format(&MemDevice::new(512 * 1024), &FormatOptions::default()), Err(Error::Invalid));
    let dev = MemDevice::new(8 * MIB);
    assert_eq!(format(&dev, &FormatOptions { blocks: Some(1 << 20), ..Default::default() }), Err(Error::Invalid));
    // Partial volume on a larger device.
    format(&dev, &FormatOptions { blocks: Some(300), ..Default::default() }).unwrap();
    let fs = Fs::mount(dev, MountOptions::default()).unwrap();
    assert_eq!(fs.statfs().total_blocks, 300);
    // Blank device.
    assert_eq!(Fs::mount(MemDevice::new(MIB), MountOptions::default()).err(), Some(Error::Corrupt));
    // Read-only device.
    let mut d = MemDevice::new(MIB);
    d.set_read_only(true);
    assert_eq!(format(&d, &FormatOptions::default()), Err(Error::ReadOnly));
}

#[test]
fn reformat_hides_old_filesystem() {
    let mut fs = new_fs(4 * MIB);
    for i in 0..20 {
        fs.write_file(&format!("/f{i}"), b"x").unwrap();
        fs.sync().unwrap();
    }
    let dev = fs.unmount().unwrap();
    format(&dev, &FormatOptions::default()).unwrap();
    let mut fs = Fs::mount(dev, MountOptions::default()).unwrap();
    assert!(fs.read_dir(ROOT_INO).unwrap().is_empty());
    assert_fsck(&mut fs, "reformat");
}

#[test]
fn names() {
    let mut fs = new_fs(4 * MIB);
    let long = "x".repeat(255);
    fs.create(ROOT_INO, &long, Kind::File).unwrap();
    assert!(fs.lookup(ROOT_INO, &long).is_ok());
    assert_eq!(fs.create(ROOT_INO, &"x".repeat(256), Kind::File), Err(Error::NameTooLong));
    for bad in ["", ".", "..", "a/b", "a\0b"] {
        assert_eq!(fs.create(ROOT_INO, bad, Kind::File), Err(Error::InvalidName), "{bad:?}");
    }
    let uni = "ünïcödé — 日本語 🎉";
    fs.create(ROOT_INO, uni, Kind::File).unwrap();
    let names: Vec<String> = fs.read_dir(ROOT_INO).unwrap().iter().map(|e| e.name().to_string()).collect();
    assert!(names.contains(&uni.to_string()) && names.contains(&long));
    assert_eq!(fs.create(ROOT_INO, uni, Kind::Dir), Err(Error::Exists));
    let mut fs = remount(fs);
    assert!(fs.lookup(ROOT_INO, uni).is_ok());
}

#[test]
fn lookup_and_paths() {
    let mut fs = new_fs(4 * MIB);
    let a = fs.mkdir_all("/a/b/c").unwrap();
    let f = fs.write_file("/a/b/c/f", b"data").unwrap();
    assert_eq!(fs.resolve("/a/b/c").unwrap(), a);
    assert_eq!(fs.resolve("a//b/./c/../c/f").unwrap(), f);
    assert_eq!(fs.resolve("/").unwrap(), ROOT_INO);
    assert_eq!(fs.resolve("/..").unwrap(), ROOT_INO);
    assert_eq!(fs.resolve("/a/x"), Err(Error::NotFound));
    assert_eq!(fs.resolve("/a/b/c/f/g"), Err(Error::NotDir));
    assert_eq!(fs.lookup(f, "x"), Err(Error::NotDir));
    assert_eq!(fs.create(f, "x", Kind::File), Err(Error::NotDir));
    assert_eq!(fs.read_at(a, 0, &mut [0; 4]), Err(Error::IsDir));
    assert_eq!(fs.write_at(a, 0, b"x"), Err(Error::IsDir));
    assert_eq!(fs.truncate(a, 0), Err(Error::IsDir));
    assert_eq!(fs.stat(9999), Err(Error::NotFound));
    assert_eq!(fs.stat(0), Err(Error::NotFound));
    assert_eq!(fs.read_dir(f).err(), Some(Error::NotDir));
    let st = fs.stat(f).unwrap();
    assert_eq!((st.kind, st.size, st.parent, st.nlink), (Kind::File, 4, a, 1));
}

/// Writes at every interesting boundary, comparing with a plain Vec.
#[test]
fn boundary_sizes() {
    const B: usize = 4096;
    let sizes = [0, 1, 100, 1023, 1024, 1025, B - 1, B, B + 1, 2 * B - 1, 2 * B, 2 * B + 1, 16 * B, 16 * B + 7, 64 * B + 1];
    let mut fs = new_fs(64 * MIB);
    for (k, &n) in sizes.iter().enumerate() {
        for &first in &[0usize, 1, 1024, B - 1, B] {
            let p = format!("/f{k}_{first}");
            let ino = file(&mut fs, &p);
            let mut model = Vec::new();
            // Two writes: a prefix then the rest, crossing inline/extent boundaries.
            let data: Vec<u8> = (0..n).map(|i| (i * 13 + k) as u8).collect();
            let cut = first.min(n);
            fs.write_at(ino, 0, &data[..cut]).unwrap();
            fs.write_at(ino, cut as u64, &data[cut..]).unwrap();
            model.extend_from_slice(&data);
            assert_eq!(read_all(&mut fs, ino), model, "{p}");
            // Overwrite a window in the middle.
            if n > 2 {
                let w: Vec<u8> = vec![0xEE; n / 2];
                fs.write_at(ino, (n / 4) as u64, &w).unwrap();
                model[n / 4..n / 4 + n / 2].copy_from_slice(&w);
                assert_eq!(read_all(&mut fs, ino), model, "{p} overwrite");
            }
        }
    }
    fs.sync().unwrap();
    assert_fsck(&mut fs, "boundaries");
    let mut fs = remount(fs);
    assert_fsck(&mut fs, "boundaries remount");
}

#[test]
fn inline_extent_transitions() {
    let mut fs = new_fs(8 * MIB);
    let ino = file(&mut fs, "/t");
    fs.write_at(ino, 0, &[1; INLINE_MAX]).unwrap();
    assert_eq!(fs.stat(ino).unwrap().blocks, 0, "inline");
    fs.write_at(ino, INLINE_MAX as u64, &[2]).unwrap();
    assert_eq!(fs.stat(ino).unwrap().blocks, 1, "converted");
    let mut exp = vec![1u8; INLINE_MAX];
    exp.push(2);
    assert_eq!(read_all(&mut fs, ino), exp);
    // Shrinking keeps extents; growing again reads zeros past the old end.
    fs.truncate(ino, 10).unwrap();
    fs.truncate(ino, 5000).unwrap();
    let mut exp = vec![1u8; 10];
    exp.resize(5000, 0);
    assert_eq!(read_all(&mut fs, ino), exp);
    // Truncate to 0 then small write → inline again.
    fs.truncate(ino, 0).unwrap();
    assert_eq!(fs.stat(ino).unwrap().blocks, 0);
    fs.write_at(ino, 0, b"tiny").unwrap();
    assert_eq!(fs.stat(ino).unwrap().blocks, 0);
    // Inline grows by truncate, within and beyond the inline limit.
    fs.truncate(ino, 1000).unwrap();
    assert_eq!(fs.stat(ino).unwrap().blocks, 0);
    fs.truncate(ino, 100_000).unwrap();
    let st = fs.stat(ino).unwrap();
    assert_eq!((st.size, st.blocks), (100_000, 1));
    let mut exp = b"tiny".to_vec();
    exp.resize(100_000, 0);
    assert_eq!(read_all(&mut fs, ino), exp);
    // Small write far away from an empty file: sparse, not inline.
    let s = file(&mut fs, "/s");
    fs.write_at(s, 10_000, b"z").unwrap();
    let st = fs.stat(s).unwrap();
    assert_eq!((st.size, st.blocks), (10_001, 1));
    fs.sync().unwrap();
    assert_fsck(&mut fs, "transitions");
}

#[test]
fn sparse_multi_gib() {
    let mut fs = new_fs(16 * MIB);
    let ino = file(&mut fs, "/sparse");
    let far = 5u64 << 30;
    fs.write_at(ino, far, b"end").unwrap();
    fs.write_at(ino, 3 << 30, b"middle").unwrap();
    fs.write_at(ino, 0, b"start").unwrap();
    let st = fs.stat(ino).unwrap();
    assert_eq!(st.size, far + 3);
    assert_eq!(st.blocks, 3);
    let mut b = [0xffu8; 16];
    assert_eq!(fs.read_at(ino, far - 8, &mut b).unwrap(), 11);
    assert_eq!(&b[..11], b"\0\0\0\0\0\0\0\0end");
    fs.read_at(ino, (3 << 30) - 2, &mut b).unwrap();
    assert_eq!(&b[..8], b"\0\0middle");
    let mut big = vec![0xffu8; 1 << 20];
    fs.read_at(ino, 1 << 30, &mut big).unwrap();
    assert!(big.iter().all(|&x| x == 0));
    fs.truncate(ino, 4 << 30).unwrap();
    assert_eq!(fs.stat(ino).unwrap().blocks, 2);
    assert_eq!(fs.write_at(ino, 1 << 50, b"x"), Err(Error::FileTooLarge));
    assert_eq!(fs.truncate(ino, (1 << 50) + 1), Err(Error::FileTooLarge));
    fs.sync().unwrap();
    assert_fsck(&mut fs, "sparse");
}

#[test]
fn large_file_contiguous() {
    let mut fs = new_fs(128 * MIB);
    let ino = file(&mut fs, "/big");
    let data: Vec<u8> = (0..40u32 << 20).map(|i| (i ^ (i >> 13)) as u8).step_by(1).take(40 << 20).collect();
    // Many medium appends (like a write(2) loop) still produce one extent.
    for c in data.chunks(64 * 1024) {
        let off = fs.stat(ino).unwrap().size;
        fs.write_at(ino, off, c).unwrap();
    }
    fs.sync().unwrap();
    assert_eq!(read_all(&mut fs, ino), data);
    let r = fs.fsck().unwrap();
    assert!(r.is_clean());
    assert!(r.nodes <= 3, "extents should merge: {} nodes", r.nodes);
    let mut fs = remount(fs);
    assert_eq!(read_all(&mut fs, ino), data);
}

#[test]
fn truncate_cases() {
    let mut fs = new_fs(16 * MIB);
    let ino = file(&mut fs, "/t");
    let data: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
    fs.write_at(ino, 0, &data).unwrap();
    fs.sync().unwrap();
    let mut model = data.clone();
    for &n in &[99_999u64, 50_000, 4097, 4096, 4095, 1, 0, 0, 3, 70_000, 8192] {
        fs.truncate(ino, n).unwrap();
        model.resize(n as usize, 0);
        assert_eq!(read_all(&mut fs, ino), model, "truncate {n}");
        if n % 3 == 0 {
            fs.sync().unwrap();
        }
    }
    // Grow over a stale tail written before a shrink.
    fs.write_at(ino, 0, &[7u8; 6000]).unwrap();
    fs.truncate(ino, 4500).unwrap();
    fs.write_at(ino, 9000, b"x").unwrap();
    let mut exp = vec![7u8; 4500];
    exp.resize(9001, 0);
    exp[9000] = b'x';
    assert_eq!(read_all(&mut fs, ino), exp);
    fs.sync().unwrap();
    assert_fsck(&mut fs, "truncate");
}

#[test]
fn unlink_rmdir_errors() {
    let mut fs = new_fs(4 * MIB);
    let d = fs.mkdir(ROOT_INO, "d").unwrap();
    fs.create(d, "f", Kind::File).unwrap();
    assert_eq!(fs.rmdir(ROOT_INO, "d"), Err(Error::NotEmpty));
    assert_eq!(fs.unlink(ROOT_INO, "d"), Err(Error::IsDir));
    assert_eq!(fs.rmdir(d, "f"), Err(Error::NotDir));
    assert_eq!(fs.unlink(d, "nope"), Err(Error::NotFound));
    assert_eq!(fs.rmdir(ROOT_INO, "nope"), Err(Error::NotFound));
    fs.unlink(d, "f").unwrap();
    fs.rmdir(ROOT_INO, "d").unwrap();
    assert_eq!(fs.stat(d), Err(Error::NotFound));
    assert_eq!(fs.read_dir(ROOT_INO).unwrap().len(), 0);
    assert_eq!(fs.stat(ROOT_INO).unwrap().entries, 0);
    fs.sync().unwrap();
    assert_fsck(&mut fs, "unlink");
}

#[test]
fn rename_cases() {
    let mut fs = new_fs(8 * MIB);
    fs.mkdir_all("/a/b/c").unwrap();
    fs.mkdir_all("/x").unwrap();
    fs.write_file("/a/f", b"one").unwrap();
    fs.write_file("/x/g", b"two").unwrap();
    let f = fs.resolve("/a/f").unwrap();
    // File across directories.
    fs.rename_path("/a/f", "/x/f").unwrap();
    assert_eq!(fs.read_file("/x/f").unwrap(), b"one");
    assert_eq!(fs.stat(f).unwrap().parent, fs.resolve("/x").unwrap());
    // Atomic replace of an existing file (the old one is freed).
    let g = fs.resolve("/x/g").unwrap();
    fs.rename_path("/x/f", "/x/g").unwrap();
    assert_eq!(fs.read_file("/x/g").unwrap(), b"one");
    assert_eq!(fs.stat(g), Err(Error::NotFound));
    assert_eq!(fs.resolve("/x/f"), Err(Error::NotFound));
    // Directories.
    assert_eq!(fs.rename_path("/a", "/a/b/c/z"), Err(Error::Invalid));
    assert_eq!(fs.rename_path("/a", "/a/b"), Err(Error::Invalid));
    fs.write_file("/a/b/c/zz", b"z").unwrap();
    assert_eq!(fs.rename_path("/a/b/c/zz", "/a/b/c"), Err(Error::IsDir));
    fs.remove("/a/b/c/zz").unwrap();
    fs.mkdir_all("/q/a").unwrap();
    fs.write_file("/q/a/x", b"x").unwrap();
    assert_eq!(fs.rename_path("/a", "/q/a"), Err(Error::NotEmpty));
    assert_eq!(fs.rename_path("/a/b", "/a/b/q"), Err(Error::Invalid));
    assert_eq!(fs.rename_path("/x/g", "/a"), Err(Error::IsDir));
    assert_eq!(fs.rename_path("/a", "/x/g"), Err(Error::NotDir));
    assert_eq!(fs.rename_path("/nope", "/y"), Err(Error::NotFound));
    fs.mkdir_all("/empty").unwrap();
    fs.rename_path("/a/b", "/empty").unwrap();
    assert!(fs.resolve("/empty/c").is_ok());
    let (c, e) = (fs.resolve("/empty/c").unwrap(), fs.resolve("/empty").unwrap());
    assert_eq!(fs.stat(c).unwrap().parent, e);
    fs.rename_path("/x/g", "/x/g").unwrap();
    // Same directory rename.
    fs.rename_path("/x/g", "/x/h").unwrap();
    assert_eq!(fs.read_file("/x/h").unwrap(), b"one");
    let x = fs.resolve("/x").unwrap();
    assert_eq!(fs.stat(x).unwrap().entries, 1);
    fs.sync().unwrap();
    assert_fsck(&mut fs, "rename");
}

#[test]
fn many_files_in_one_directory() {
    let mut fs = new_fs(64 * MIB);
    let d = fs.mkdir(ROOT_INO, "big").unwrap();
    let n = 5000;
    for i in 0..n {
        let ino = fs.create(d, &format!("file-{i:05}.txt"), Kind::File).unwrap();
        fs.write_at(ino, 0, format!("contents {i}").as_bytes()).unwrap();
    }
    fs.sync().unwrap();
    assert_eq!(fs.stat(d).unwrap().entries, n);
    let ents = fs.read_dir(d).unwrap();
    assert_eq!(ents.len(), n as usize);
    let mut names: Vec<String> = ents.iter().map(|e| e.name().to_string()).collect();
    names.sort();
    names.dedup();
    assert_eq!(names.len(), n as usize);
    for i in (0..n).step_by(97) {
        let ino = fs.lookup(d, &format!("file-{i:05}.txt")).unwrap();
        assert_eq!(read_all(&mut fs, ino), format!("contents {i}").as_bytes());
    }
    assert_fsck(&mut fs, "5000 files");
    // Readdir cursor stability under concurrent deletion and insertion.
    let mut seen = std::collections::BTreeSet::new();
    let mut cur = 0;
    let mut k = 0;
    while let Some((e, next)) = fs.readdir(d, cur).unwrap() {
        assert!(seen.insert(e.name().to_string()), "duplicate {}", e.name());
        if k % 2 == 0 {
            // Delete some other entry and add a new one.
            let victim = format!("file-{:05}.txt", (k * 7919) % n);
            if !seen.contains(&victim) {
                let _ = fs.unlink(d, &victim);
            }
            fs.create(d, &format!("new-{k}"), Kind::File).unwrap();
        }
        k += 1;
        cur = next;
    }
    // Every original entry that was never deleted was returned.
    for i in 0..n {
        let name = format!("file-{i:05}.txt");
        if fs.lookup(d, &name).is_ok() {
            assert!(seen.contains(&name), "{name} skipped");
        }
    }
    fs.sync().unwrap();
    assert_fsck(&mut fs, "after churn");
    // Delete all.
    for e in fs.read_dir(d).unwrap() {
        fs.unlink(d, e.name()).unwrap();
    }
    fs.rmdir(ROOT_INO, "big").unwrap();
    fs.sync().unwrap();
    let r = fs.fsck().unwrap();
    assert!(r.is_clean(), "{:?}", r.errors);
    assert_eq!(r.nodes, 1, "tree should shrink back to the root leaf");
    assert_eq!(fs.statfs().free_blocks, new_fs(64 * MIB).statfs().free_blocks);
}

#[test]
fn deep_tree() {
    let mut fs = new_fs(16 * MIB);
    let mut path = String::new();
    for i in 0..200 {
        path.push_str(&format!("/d{i}"));
    }
    let leaf = fs.mkdir_all(&path).unwrap();
    fs.write_file(&format!("{path}/f"), b"deep").unwrap();
    assert_eq!(fs.resolve(&path).unwrap(), leaf);
    assert_eq!(fs.read_file(&format!("{path}/f")).unwrap(), b"deep");
    // Moving the top into the bottom is refused.
    assert_eq!(fs.rename_path("/d0", &format!("{path}/x")), Err(Error::Invalid));
    let mut fs = remount(fs);
    assert_fsck(&mut fs, "deep");
    assert_eq!(fs.read_file(&format!("{path}/f")).unwrap(), b"deep");
}

#[test]
fn unlink_while_open() {
    let mut fs = new_fs(16 * MIB);
    let ino = fs.write_file("/o", &vec![5u8; 200_000]).unwrap();
    let free0 = fs.statfs().free_blocks;
    fs.open(ino).unwrap();
    fs.open(ino).unwrap();
    fs.unlink(ROOT_INO, "o").unwrap();
    assert_eq!(fs.resolve("/o"), Err(Error::NotFound));
    assert_eq!(fs.stat(ino).unwrap().nlink, 0);
    fs.write_at(ino, 200_000, b"more").unwrap();
    assert_eq!(fs.stat(ino).unwrap().size, 200_004);
    fs.sync().unwrap();
    let r = fs.fsck().unwrap();
    assert!(r.is_clean() && r.orphans == 1, "{r:?}");
    fs.close(ino).unwrap();
    assert!(fs.stat(ino).is_ok(), "still open once");
    fs.close(ino).unwrap();
    assert_eq!(fs.stat(ino), Err(Error::NotFound));
    assert_eq!(fs.close(ino), Err(Error::Invalid));
    fs.sync().unwrap();
    assert!(fs.statfs().free_blocks > free0);
    assert_fsck(&mut fs, "after close");

    // Power loss while the orphan is open: reclaimed at mount.
    let ino = fs.write_file("/p", &vec![1u8; 100_000]).unwrap();
    fs.sync().unwrap();
    let free1 = fs.statfs().free_blocks;
    fs.open(ino).unwrap();
    fs.unlink(ROOT_INO, "p").unwrap();
    fs.sync().unwrap();
    let mut fs = crash_remount(fs);
    assert_eq!(fs.stat(ino), Err(Error::NotFound));
    fs.sync().unwrap();
    let r = fs.fsck().unwrap();
    assert!(r.is_clean() && r.orphans == 0);
    assert!(fs.statfs().free_blocks >= free1 + 24);
}

#[test]
fn replace_open_file_by_rename() {
    let mut fs = new_fs(8 * MIB);
    let old = fs.write_file("/settings", b"old").unwrap();
    fs.open(old).unwrap();
    fs.write_file("/settings.tmp", b"new").unwrap();
    fs.rename_path("/settings.tmp", "/settings").unwrap();
    assert_eq!(fs.read_file("/settings").unwrap(), b"new");
    let mut b = [0u8; 3];
    fs.read_at(old, 0, &mut b).unwrap();
    assert_eq!(&b, b"old");
    fs.close(old).unwrap();
    fs.sync().unwrap();
    assert_fsck(&mut fs, "replace");
}

#[test]
fn times_and_mode() {
    let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1000));
    let c2 = clock.clone();
    let dev = MemDevice::new(4 * MIB);
    format(&dev, &FormatOptions::default()).unwrap();
    let opts = MountOptions { clock: Some(Box::new(move || c2.load(std::sync::atomic::Ordering::Relaxed))), ..Default::default() };
    let mut fs = Fs::mount(dev, opts).unwrap();
    let f = fs.create(ROOT_INO, "f", Kind::File).unwrap();
    let st = fs.stat(f).unwrap();
    assert_eq!((st.crtime, st.mtime), (1000, 1000));
    clock.store(2000, std::sync::atomic::Ordering::Relaxed);
    fs.write_at(f, 0, b"x").unwrap();
    let st = fs.stat(f).unwrap();
    assert_eq!((st.crtime, st.mtime), (1000, 2000));
    assert_eq!(fs.stat(ROOT_INO).unwrap().mtime, 1000);
    fs.set_times(f, Some(5), Some(6)).unwrap();
    fs.set_mode(f, 0o600).unwrap();
    let mut fs = remount(fs);
    let st = fs.stat(f).unwrap();
    assert_eq!((st.crtime, st.mtime, st.mode), (5, 6, 0o600));
}

#[test]
fn read_only_mount() {
    let mut fs = new_fs(4 * MIB);
    fs.write_file("/f", b"abc").unwrap();
    let dev = fs.unmount().unwrap();
    let before = dev.image();
    let mut fs = Fs::mount(dev, MountOptions { read_only: true, ..Default::default() }).unwrap();
    assert!(fs.is_read_only());
    assert_eq!(fs.read_file("/f").unwrap(), b"abc");
    assert_eq!(fs.write_file("/g", b"x"), Err(Error::ReadOnly));
    assert_eq!(fs.create(ROOT_INO, "g", Kind::File), Err(Error::ReadOnly));
    assert_eq!(fs.unlink(ROOT_INO, "f"), Err(Error::ReadOnly));
    assert_eq!(fs.rename(ROOT_INO, "f", ROOT_INO, "g"), Err(Error::ReadOnly));
    assert_eq!(fs.truncate(2, 0), Err(Error::ReadOnly));
    fs.sync().unwrap();
    let dev = fs.unmount().unwrap();
    assert!(dev.image() == before, "read-only mount wrote");
    // Read-only device forces a read-only mount.
    let mut dev = dev;
    dev.set_read_only(true);
    let fs = Fs::mount(dev, MountOptions::default()).unwrap();
    assert!(fs.is_read_only());
}

/// Fill the disk, then delete everything; repeat. Free count returns exactly.
#[test]
fn fill_then_delete_cycles() {
    for &vol in &[MIB, 3 * MIB, 16 * MIB] {
        let mut fs = new_fs(vol);
        let initial = fs.statfs().free_blocks;
        let mut rng = Rng::new(vol);
        for cycle in 0..4 {
            let mut n = 0;
            let mut sizes = vec![];
            loop {
                let size = match rng.below(4) {
                    0 => rng.below(1024) as usize,
                    1 => rng.below(20_000) as usize,
                    2 => 4096 * (1 + rng.below(8)) as usize,
                    _ => rng.below(300_000) as usize,
                };
                let r = (|| {
                    let ino = fs.create(ROOT_INO, &format!("f{n}"), Kind::File)?;
                    sizes.push(size);
                    n += 1;
                    fs.write_at(ino, 0, &vec![n as u8; size])
                })();
                match r {
                    Ok(_) => {}
                    Err(Error::NoSpace) => break,
                    Err(e) => panic!("{e}"),
                }
                if n % 50 == 0 && cycle % 2 == 1 {
                    fs.sync().unwrap();
                }
            }
            assert!(fs.statfs().avail_blocks < 64 + 2 * 75, "vol {vol} cycle {cycle}: not full: {:?}", fs.statfs());
            // Small metadata operations near full still behave (NoSpace or success).
            let _ = fs.mkdir(ROOT_INO, "late");
            fs.sync().unwrap();
            assert_fsck(&mut fs, "full");
            // Contents intact.
            for i in (0..n).step_by(7) {
                if let Ok(ino) = fs.lookup(ROOT_INO, &format!("f{i}")) {
                    let v = read_all(&mut fs, ino);
                    assert!(v.len() == sizes[i] || v.is_empty());
                    assert!(v.iter().all(|&b| b == (i + 1) as u8));
                }
            }
            // Deleting always works on a full disk (no sync in between).
            for e in fs.read_dir(ROOT_INO).unwrap() {
                fs.remove(&format!("/{}", e.name())).unwrap();
            }
            fs.sync().unwrap();
            assert_fsck(&mut fs, "emptied");
            assert_eq!(fs.statfs().free_blocks, initial, "vol {vol} cycle {cycle}");
            fs = remount(fs);
            assert_eq!(fs.statfs().free_blocks, initial);
        }
    }
}

#[test]
fn concurrent_access_behind_a_lock() {
    use std::sync::{Arc, Mutex};
    let fs = Arc::new(Mutex::new(new_fs(32 * MIB)));
    let mut threads = vec![];
    for t in 0..4 {
        let fs = fs.clone();
        threads.push(std::thread::spawn(move || {
            let dir = fs.lock().unwrap().mkdir(ROOT_INO, &format!("t{t}")).unwrap();
            for i in 0..200 {
                let mut g = fs.lock().unwrap();
                let ino = g.create(dir, &format!("f{i}"), Kind::File).unwrap();
                g.write_at(ino, 0, &vec![t as u8; 100 * i]).unwrap();
                drop(g);
                if i % 50 == 0 {
                    fs.lock().unwrap().sync().unwrap();
                }
            }
        }));
    }
    for t in threads {
        t.join().unwrap();
    }
    let mut fs = Arc::try_unwrap(fs).ok().unwrap().into_inner().unwrap();
    fs.sync().unwrap();
    assert_fsck(&mut fs, "threads");
    assert_eq!(fs.read_file("/t3/f199").unwrap(), vec![3u8; 19900]);
}

#[test]
fn sync_is_cheap_and_idempotent() {
    let mut fs = new_fs(256 * MIB);
    for i in 0..3000 {
        fs.write_file(&format!("/f{i}"), &vec![1u8; (i % 5) * 1000]).unwrap();
    }
    fs.sync().unwrap();
    let c0 = fs.device().counts();
    fs.sync().unwrap();
    assert_eq!(fs.device().counts(), c0, "empty sync must not touch the device");
    let ino = fs.resolve("/f1234").unwrap();
    fs.write_at(ino, 0, b"changed").unwrap();
    fs.sync().unwrap();
    let c1 = fs.device().counts();
    let blocks = (c1.written_bytes - c0.written_bytes) / 4096;
    assert!(blocks <= 12, "small change wrote {blocks} blocks");
    assert!(c1.writes - c0.writes <= 8, "{} requests", c1.writes - c0.writes);
}

#[test]
fn statfs_tracks_usage() {
    let mut fs = new_fs(16 * MIB);
    let s0 = fs.statfs();
    let ino = fs.write_file("/f", &vec![0u8; 1 << 20]).unwrap();
    fs.sync().unwrap();
    let s1 = fs.statfs();
    assert!(s0.free_blocks - s1.free_blocks >= 256 && s0.free_blocks - s1.free_blocks < 270);
    assert_eq!(fs.stat(ino).unwrap().blocks, 256);
    fs.remove("/f").unwrap();
    assert_eq!(fs.statfs().free_blocks, s0.free_blocks, "free count includes pending frees");
    fs.sync().unwrap();
    assert_eq!(fs.statfs().free_blocks, s0.free_blocks);
    assert!(fs.statfs().seq > s0.seq);
}

/// Rewriting or truncating a heavily fragmented file must not hit a spurious NoSpace.
#[test]
fn fragmented_file_rewrite_and_truncate() {
    let mut fs = new_fs(64 * MIB);
    let size = 16 * MIB as usize;
    let ino = fs.write_file("/frag", &vec![1u8; size]).unwrap();
    fs.sync().unwrap();
    // Every other block rewritten in a separate transaction pattern: thousands of extents.
    let mut rng = Rng::new(1);
    for i in 0..3000u64 {
        let b = (i * 2 + rng.below(2)) % (size as u64 / 4096);
        fs.write_at(ino, b * 4096, &[2u8; 4096]).unwrap();
        if i % 500 == 0 {
            fs.sync().unwrap();
        }
    }
    fs.sync().unwrap();
    let nodes_before = fs.fsck().unwrap().nodes;
    assert!(nodes_before > 20, "{nodes_before} nodes: not fragmented");
    // Whole-file overwrite in one call.
    fs.write_at(ino, 0, &vec![3u8; size]).unwrap();
    fs.sync().unwrap();
    assert!(fs.read_file("/frag").unwrap().iter().all(|&b| b == 3));
    assert_fsck(&mut fs, "rewrite");
    // Fragment again and truncate to zero in one call.
    for i in 0..3000u64 {
        fs.write_at(ino, (i * 2 % (size as u64 / 4096)) * 4096, &[4u8; 4096]).unwrap();
        if i % 700 == 0 {
            fs.sync().unwrap();
        }
    }
    fs.sync().unwrap();
    fs.truncate(ino, 0).unwrap();
    fs.sync().unwrap();
    assert_fsck(&mut fs, "truncate fragmented");
}
