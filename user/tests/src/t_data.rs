//! The persistent filesystem at `/data` (`cargo xtask test` attaches a blank 64 MiB disk and
//! boots with `data=vdc`). Every test skips when `/data` is not mounted.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_rt::abi::{Stat, StatFs, err as E, fs as vfs, limits, rights, sys as nr};
use vibe_rt::fs::{self, BufReader, BufWriter, File, OpenOptions, SeekFrom, path};
use vibe_rt::process::Process;
use vibe_rt::time::{Instant, wall_clock_ns};
use vibe_rt::{AsHandle, Error, println, sys, thread, vmo};

use crate::{Test, check, check_eq, child, err, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "data::files",
        f: files,
    },
    Test {
        name: "data::dirs_and_mounts",
        f: dirs_and_mounts,
    },
    Test {
        name: "data::long_names",
        f: long_names,
    },
    Test {
        name: "data::hostile",
        f: hostile,
    },
    Test {
        name: "data::unlink_while_open",
        f: unlink_while_open,
    },
    Test {
        name: "data::rename_atomic",
        f: rename_atomic,
    },
    Test {
        name: "data::concurrency",
        f: concurrency,
    },
    Test {
        name: "data::big_file",
        f: big_file,
    },
    Test {
        name: "data::many_small_files",
        f: many_small,
    },
    Test {
        name: "data::fill_disk",
        f: fill_disk,
    },
    Test {
        name: "data::exec_and_vmo",
        f: exec_and_vmo,
    },
    Test {
        name: "data::buffered_io",
        f: buffered,
    },
    Test {
        name: "data::fairness",
        f: fairness,
    },
    Test {
        name: "data::snapshots",
        f: snapshots,
    },
];

/// A fresh, empty test directory `/data/t-<name>`, or `None` without `/data`.
pub fn test_dir(name: &str) -> Option<String> {
    if !fs::exists("/data") {
        println!("  no /data, skipped");
        return None;
    }
    let d = format!("/data/t-{name}");
    if fs::exists(&d) {
        fs::remove_dir_all(&d).unwrap();
    }
    fs::create_dir(&d).unwrap();
    Some(d)
}

/// Word-wise 64-bit hash (fast enough under TCG).
pub fn hash(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let (words, rest) = data.as_chunks::<8>();
    for c in words {
        h = (h ^ u64::from_le_bytes(*c)).wrapping_mul(0x100_0000_01b3);
        h ^= h >> 29;
    }
    for &b in rest {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// Deterministic pseudo-random content: byte `i` of stream `seed` (8 bytes at a time).
pub fn fill(buf: &mut [u8], seed: u64, offset: u64) {
    debug_assert!(offset.is_multiple_of(8));
    for (k, c) in (offset / 8..).zip(buf.chunks_mut(8)) {
        let mut x = (k ^ seed.rotate_left(17)).wrapping_add(0x9e37_79b9_7f4a_7c15);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        x ^= x >> 31;
        let b = x.to_le_bytes();
        c.copy_from_slice(&b[..c.len()]);
    }
}

pub fn pattern(len: usize, seed: u64) -> Vec<u8> {
    let mut v = vec![0u8; len];
    fill(&mut v, seed, 0);
    v
}

fn raw_path(n: u64, p: &str) -> i64 {
    raw(n, [p.as_ptr() as u64, p.len() as u64, 0, 0, 0, 0])
}

fn files() {
    let Some(d) = test_dir("files") else { return };
    let p = path::join(&d, "a.txt");
    let t0 = wall_clock_ns().unwrap_or(0);
    fs::write(&p, "hello").unwrap();
    check_eq!(fs::read_to_string(&p).unwrap(), "hello");
    fs::append(&p, ", world").unwrap();
    check_eq!(fs::read(&p).unwrap(), b"hello, world");
    let m = fs::metadata(&p).unwrap();
    check!(m.is_file() && !m.is_dir() && !m.read_only());
    check_eq!((m.size, m.nlink, m.mode), (12, 1, 0o644));
    check!(m.crtime <= m.mtime && m.mtime > 0);
    if t0 > 0 {
        // Wall-clock timestamps (seconds resolution RTC).
        check!(m.mtime + 5_000_000_000 > t0 && m.mtime < t0 + 60_000_000_000);
    }
    check_eq!(m.fs_id, fs::metadata("/data").unwrap().fs_id);
    check!(m.fs_id != fs::metadata("/bin").unwrap().fs_id);

    // Read/write/seek through one handle.
    let f = File::options().read(true).write(true).open(&p).unwrap();
    check_eq!(f.seek(SeekFrom::Start(7)).unwrap(), 7);
    f.write_all(b"W").unwrap();
    check_eq!(f.stream_position().unwrap(), 8);
    let mut s = String::new();
    f.rewind().unwrap();
    f.read_to_string(&mut s).unwrap();
    check_eq!(s, "hello, World");
    // Extending past the end leaves a hole of zeros.
    check_eq!(f.seek(SeekFrom::End(4)).unwrap(), 16);
    f.write_all(b"!").unwrap();
    let mut buf = [0xffu8; 17];
    check_eq!(f.read_at(&mut buf, 0).unwrap(), 17);
    check_eq!(&buf[..], b"hello, World\0\0\0\0!");
    check_eq!(f.stream_position().unwrap(), 17);
    // Positional write does not move the position.
    f.write_all_at(b"H", 0).unwrap();
    check_eq!(f.stream_position().unwrap(), 17);
    f.set_len(5).unwrap();
    check_eq!(f.metadata().unwrap().size, 5);
    let mut b5 = [0u8; 5];
    f.read_exact_at(&mut b5);
    check_eq!(&b5, b"Hello");
    f.set_len(4096 * 3 + 1).unwrap();
    check_eq!(fs::read(&p).unwrap().len(), 4096 * 3 + 1);
    f.seek(SeekFrom::End(-1)).unwrap();
    check_eq!(f.read_exact(&mut [0u8; 2]), Err(Error::EOF));
    // Modification time moves forward; set explicitly.
    let before = f.metadata().unwrap().mtime;
    f.write_all_at(b"x", 0).unwrap();
    check!(f.metadata().unwrap().mtime >= before);
    f.set_modified(1_000_000_000).unwrap();
    check_eq!(fs::metadata(&p).unwrap().mtime, 1_000_000_000);
    f.touch().unwrap();
    check!(fs::metadata(&p).unwrap().mtime > 1_000_000_000);
    f.sync_all().unwrap();
    drop(f);

    // Open flags.
    let q = path::join(&d, "b");
    check_eq!(File::open(&q).err(), Some(Error::NOT_FOUND));
    let f = File::create_new(&q).unwrap();
    check_eq!(File::create_new(&q).err(), Some(Error::ALREADY_EXISTS));
    f.write_all(b"12345").unwrap();
    let g = OpenOptions::new().append(true).open(&q).unwrap();
    g.write_all(b"67").unwrap();
    f.write_all(b"ab").unwrap(); // at f's own position 5: overwrites "67"
    g.write_all(b"89").unwrap(); // at the end
    check_eq!(fs::read(&q).unwrap(), b"12345ab89");
    let t = OpenOptions::new().write(true).truncate(true).open(&q).unwrap();
    check_eq!(t.metadata().unwrap().size, 0);
    drop((f, g, t));
    // Create without write: allowed, the handle is read-only.
    let r = File::options().create(true).open(&path::join(&d, "c")).unwrap();
    check_eq!(r.write(b"x"), Err(Error::ACCESS));
    check_eq!(r.set_len(0), Err(Error::ACCESS));
    check_eq!(r.set_modified(5), Err(Error::ACCESS));
    check_eq!(r.write_at(b"x", 0), Err(Error::ACCESS));
    // A duplicate without WRITE cannot be used to modify.
    let w = File::create(&path::join(&d, "e")).unwrap();
    let ro = File::from_handle(
        w.as_handle()
            .duplicate(rights::BASIC | rights::READ)
            .unwrap(),
    );
    check_eq!(ro.write(b"x"), Err(Error::ACCESS));
    check_eq!(ro.set_len(10), Err(Error::ACCESS));
    check!(ro.sync_all().is_ok());
    // Bad flag combinations.
    for flags in [
        0x1000,
        vfs::READ | vfs::TRUNC,
        vfs::READ | vfs::APPEND,
        vfs::READ | vfs::EXCL,
        vfs::DIRECTORY | vfs::WRITE,
        vfs::DIRECTORY | vfs::CREATE,
    ] {
        let r = sys::fs_open(&q, flags);
        check!(r == Err(Error::INVALID), "flags {:#x}: {:?}", flags, r);
    }
    check_eq!(
        File::open_flags(&q, vfs::READ | vfs::DIRECTORY).err(),
        Some(Error::NOT_DIR)
    );
    check_eq!(fs::copy(&p, &path::join(&d, "copy")).unwrap(), 4096 * 3 + 1);
    check_eq!(fs::read(&path::join(&d, "copy")).unwrap(), fs::read(&p).unwrap());
    fs::remove_dir_all(&d).unwrap();
    check!(!fs::exists(&d));
}

trait ReadExactAt {
    fn read_exact_at(&self, buf: &mut [u8]);
}
impl ReadExactAt for File {
    fn read_exact_at(&self, buf: &mut [u8]) {
        check_eq!(self.read_at(buf, 0).unwrap(), buf.len());
    }
}

fn dirs_and_mounts() {
    let Some(d) = test_dir("dirs") else { return };
    // The data mount is listed in `/`, `..` leaves it.
    check!(fs::read_dir("/").unwrap().any(|e| e.unwrap().name == "data"));
    check!(fs::metadata("/data/..").unwrap().fs_id == fs::metadata("/").unwrap().fs_id);
    check!(File::open("/data/../bin/init").is_ok());
    check!(fs::metadata(&format!("{d}/../../bin/../data")).unwrap().is_dir());
    fs::create_dir_all(&format!("{d}/a/b/c")).unwrap();
    fs::create_dir_all(&format!("{d}/a/b/c")).unwrap();
    check_eq!(fs::create_dir(&format!("{d}/a")), Err(Error::ALREADY_EXISTS));
    check_eq!(fs::create_dir(&format!("{d}/x/y")), Err(Error::NOT_FOUND));
    fs::write(&format!("{d}/a/f"), "f").unwrap();
    check_eq!(fs::create_dir(&format!("{d}/a/f/g")), Err(Error::NOT_DIR));
    check_eq!(fs::create_dir_all(&format!("{d}/a/f/g")), Err(Error::NOT_DIR));
    check_eq!(fs::remove_dir(&format!("{d}/a")), Err(Error::NOT_EMPTY));
    check_eq!(fs::remove_dir(&format!("{d}/a/f")), Err(Error::NOT_DIR));
    check_eq!(fs::remove_file(&format!("{d}/a/b")), Err(Error::IS_DIR));
    check_eq!(fs::remove_file(&format!("{d}/a/nope")), Err(Error::NOT_FOUND));
    // Mount points and the root are busy; the system image is read-only.
    check_eq!(fs::remove_dir("/data"), Err(Error::BUSY));
    check_eq!(fs::remove_file("/data"), Err(Error::BUSY));
    check_eq!(fs::rename("/data", "/data2"), Err(Error::BUSY));
    check_eq!(fs::rename(&format!("{d}/a/f"), "/data"), Err(Error::BUSY));
    check_eq!(fs::remove_dir("/"), Err(Error::BUSY));
    check_eq!(fs::create_dir("/data"), Err(Error::ALREADY_EXISTS));
    check_eq!(fs::create_dir("/newdir"), Err(Error::READ_ONLY));
    check_eq!(fs::create_dir("/bin/x"), Err(Error::READ_ONLY));
    check_eq!(fs::remove_file("/bin/init"), Err(Error::READ_ONLY));
    check_eq!(fs::remove_dir("/fonts"), Err(Error::READ_ONLY));
    check_eq!(fs::rename("/bin/init", "/bin/init2"), Err(Error::READ_ONLY));
    check_eq!(fs::write("/bin/new", "x"), Err(Error::READ_ONLY));
    check_eq!(fs::write("/bin/init", "x"), Err(Error::READ_ONLY));
    check!(File::options().create(true).open("/bin/init").is_ok());
    check_eq!(File::options().create(true).open("/data").err(), Some(Error::IS_DIR));
    check_eq!(File::options().create(true).open(&format!("{d}/a")).err(), Some(Error::IS_DIR));
    check_eq!(File::options().create(true).open("/bin").err(), Some(Error::IS_DIR));
    check_eq!(
        fs::rename(&format!("{d}/a/f"), "/bin/f"),
        Err(Error::CROSS_DEVICE)
    );
    check_eq!(fs::rename("/bin/init", &format!("{d}/init")), Err(Error::CROSS_DEVICE));
    check_eq!(fs::copy("/bin/init", &format!("{d}/init")).is_ok(), true);
    let root = fs::statfs("/").unwrap();
    check!(root.read_only() && !root.has_errors());
    let data = fs::statfs(&d).unwrap();
    check!(!data.read_only() && data.name.starts_with("vibefs"));
    check!(data.avail_blocks <= data.free_blocks && data.free_blocks < data.total_blocks);
    check_eq!(data.block_size, 4096);
    check!(data.fs_id != root.fs_id);
    // Directory renames: into itself refused, moves work, replace an empty dir.
    check_eq!(
        fs::rename(&format!("{d}/a"), &format!("{d}/a/b/c/a")),
        Err(Error::INVALID)
    );
    fs::create_dir(&format!("{d}/empty")).unwrap();
    fs::rename(&format!("{d}/a/b"), &format!("{d}/empty")).unwrap();
    check!(fs::metadata(&format!("{d}/empty/c")).unwrap().is_dir());
    check_eq!(
        fs::rename(&format!("{d}/a/f"), &format!("{d}/empty")),
        Err(Error::IS_DIR)
    );
    check_eq!(
        fs::rename(&format!("{d}/empty"), &format!("{d}/a/f")),
        Err(Error::NOT_DIR)
    );
    fs::create_dir(&format!("{d}/full")).unwrap();
    fs::write(&format!("{d}/full/x"), "").unwrap();
    check_eq!(
        fs::rename(&format!("{d}/empty"), &format!("{d}/full")),
        Err(Error::NOT_EMPTY)
    );
    // Readdir: sizes, kinds, times; cookies resume.
    let big = format!("{d}/list");
    fs::create_dir(&big).unwrap();
    for i in 0..100 {
        fs::write(&format!("{big}/n{i}"), vec![b'x'; i]).unwrap();
    }
    fs::create_dir(&format!("{big}/sub")).unwrap();
    let all: Vec<fs::DirEntry> = fs::read_dir(&big).unwrap().map(|e| e.unwrap()).collect();
    check_eq!(all.len(), 101);
    for e in &all {
        if e.is_dir() {
            check_eq!((e.name.as_str(), e.size), ("sub", 0));
        } else {
            check_eq!(e.size as usize, e.name[1..].parse::<usize>().unwrap());
            check!(e.mtime > 0);
        }
    }
    check_eq!(fs::metadata(&big).unwrap().size, 101);
    let dirf = File::open(&big).unwrap();
    let mut ents = [vibe_rt::abi::DirEntry::empty(); 10];
    check_eq!(sys::file_readdir(dirf.as_handle().raw(), &mut ents).unwrap(), 10);
    let cookie = dirf.stream_position().unwrap();
    let mut rest = 0;
    loop {
        let n = sys::file_readdir(dirf.as_handle().raw(), &mut ents).unwrap();
        if n == 0 {
            break;
        }
        rest += n;
    }
    check_eq!(rest, 91);
    dirf.seek(SeekFrom::Start(cookie)).unwrap();
    let again = sys::file_readdir(dirf.as_handle().raw(), &mut ents).unwrap();
    check_eq!(again, 10);
    dirf.rewind().unwrap();
    check_eq!(sys::file_readdir(dirf.as_handle().raw(), &mut ents).unwrap(), 10);
    check_eq!(dirf.seek(SeekFrom::End(0)), Err(Error::INVALID));
    check_eq!(dirf.read(&mut [0u8; 4]), Err(Error::IS_DIR));
    check_eq!(dirf.set_len(0), Err(Error::ACCESS));
    check_eq!(sys::fs_open(&big, vfs::READ | vfs::WRITE), Err(Error::IS_DIR));
    check_eq!(sys::file_readdir(dirf.as_handle().raw(), &mut []).unwrap(), 0);
    drop(dirf);
    fs::remove_dir_all(&d).unwrap();
}

fn long_names() {
    let Some(d) = test_dir("names") else { return };
    let n255 = "n".repeat(limits::NAME_MAX);
    let p = path::join(&d, &n255);
    fs::write(&p, "long").unwrap();
    check_eq!(fs::read(&p).unwrap(), b"long");
    // Multi-byte UTF-8: 127 x "é" = 254 bytes.
    let accents = "é".repeat(127);
    fs::create_dir(&path::join(&d, &accents)).unwrap();
    let names: Vec<String> = fs::read_dir(&d).unwrap().map(|e| e.unwrap().name).collect();
    check!(names.contains(&n255) && names.contains(&accents));
    check_eq!(names.len(), 2);
    let n256 = "m".repeat(limits::NAME_MAX + 1);
    check_eq!(fs::write(&path::join(&d, &n256), "x"), Err(Error::NAME_TOO_LONG));
    check_eq!(fs::create_dir(&path::join(&d, &n256)), Err(Error::NAME_TOO_LONG));
    check_eq!(fs::rename(&p, &path::join(&d, &n256)), Err(Error::NAME_TOO_LONG));
    // Deep path close to PATH_MAX.
    let mut deep = d.clone();
    while deep.len() + 201 < limits::PATH_MAX {
        deep = path::join(&deep, &"d".repeat(200));
        fs::create_dir(&deep).unwrap();
    }
    fs::write(&path::join(&deep, "leaf"), "deep").unwrap();
    check_eq!(fs::read(&path::join(&deep, "leaf")).unwrap(), b"deep");
    let too_long = format!("{deep}/{}", "z".repeat(limits::PATH_MAX - deep.len()));
    check!(too_long.len() > limits::PATH_MAX);
    check_eq!(File::open(&too_long).err(), Some(Error::NAME_TOO_LONG));
    // Invalid names and paths.
    check_eq!(fs::write(&path::join(&d, "a\0b"), "x"), Err(Error::INVALID));
    // The kernel refuses relative paths (vibe_rt resolves them against the working
    // directory before they get there).
    let rel = b"relative/x";
    check_eq!(
        raw(nr::FS_MKDIR, [rel.as_ptr() as u64, rel.len() as u64, 0, 0, 0, 0]),
        err(E::INVALID)
    );
    check_eq!(fs::create_dir(""), Err(Error::INVALID));
    let bad: &[u8] = b"/data/\xff\xfe";
    check_eq!(
        raw(nr::FS_MKDIR, [bad.as_ptr() as u64, bad.len() as u64, 0, 0, 0, 0]),
        err(E::INVALID)
    );
    check_eq!(
        raw(nr::FS_OPEN, [bad.as_ptr() as u64, bad.len() as u64, (vfs::WRITE | vfs::CREATE) as u64, 0, 0, 0]),
        err(E::INVALID)
    );
    fs::remove_dir_all(&d).unwrap();
}

fn hostile() {
    let Some(d) = test_dir("hostile") else { return };
    let f = File::create(&path::join(&d, "f")).unwrap();
    f.write_all(&[7u8; 10000]).unwrap();
    let h = f.as_handle().raw() as u64;
    let text = (hostile as *const () as usize & !4095) as u64;
    let bad_ptrs = [0u64, 1, 0xffff_0000_0000_0000, 0x7000_0000_0000, u64::MAX - 8];
    for p in bad_ptrs {
        for n in [nr::FS_MKDIR, nr::FS_UNLINK, nr::FS_RMDIR, nr::FS_STAT, nr::FS_STATFS] {
            let r = raw(n, [p, 8, 0, 0, 0, 0]);
            check!(r == err(E::FAULT), "nr {} ptr {:#x}: {}", n, p, r);
        }
        let ok = "/data";
        check_eq!(
            raw(nr::FS_RENAME, [p, 8, ok.as_ptr() as u64, 5, 0, 0]),
            err(E::FAULT)
        );
        check_eq!(
            raw(nr::FS_RENAME, [ok.as_ptr() as u64, 5, p, 8, 0, 0]),
            err(E::FAULT)
        );
        check_eq!(raw(nr::FS_STAT, [ok.as_ptr() as u64, 5, p, 64, 0, 0]), err(E::FAULT));
        check_eq!(raw(nr::FS_STATFS, [ok.as_ptr() as u64, 5, p, 72, 0, 0]), err(E::FAULT));
        check_eq!(raw(nr::FILE_STAT, [h, p, 64, 0, 0, 0]), err(E::FAULT));
        check_eq!(raw(nr::FILE_READ_AT, [h, p, 64, 0, 0, 0]), err(E::FAULT));
        check_eq!(raw(nr::FILE_WRITE_AT, [h, p, 64, 0, 0, 0]), err(E::FAULT));
        check_eq!(raw(nr::FILE_WRITE, [h, p, 64, 0, 0, 0]), err(E::FAULT));
    }
    // Output into our own read-only text: refused, nothing corrupted.
    let ok = "/data";
    check_eq!(raw(nr::FS_STAT, [ok.as_ptr() as u64, 5, text, 64, 0, 0]), err(E::FAULT));
    check_eq!(raw(nr::FILE_READ_AT, [h, text, 64, 0, 0, 0]), err(E::FAULT));
    // Huge lengths.
    for n in [nr::FS_MKDIR, nr::FS_UNLINK, nr::FS_STAT, nr::FS_OPEN] {
        check_eq!(
            raw(n, [ok.as_ptr() as u64, u64::MAX, 0, 0, 0, 0]),
            err(E::NAME_TOO_LONG)
        );
        check_eq!(
            raw(n, [ok.as_ptr() as u64, limits::PATH_MAX as u64 + 1, 0, 0, 0, 0]),
            err(E::NAME_TOO_LONG)
        );
    }
    check_eq!(raw(nr::FILE_READ_AT, [h, 0x1000_0000, u64::MAX, 0, 0, 0]), err(E::FAULT));
    check_eq!(raw(nr::FILE_WRITE_AT, [h, 0x1000_0000, u64::MAX, 0, 0, 0]), err(E::FAULT));
    // Short output buffers.
    let mut st = Stat::default();
    let sp = &mut st as *mut Stat as u64;
    check_eq!(raw(nr::FS_STAT, [ok.as_ptr() as u64, 5, sp, 63, 0, 0]), err(E::BUFFER_TOO_SMALL));
    check_eq!(raw(nr::FILE_STAT, [h, sp, 0, 0, 0, 0]), err(E::BUFFER_TOO_SMALL));
    let mut sf = StatFs::default();
    let sfp = &mut sf as *mut StatFs as u64;
    check_eq!(raw(nr::FS_STATFS, [ok.as_ptr() as u64, 5, sfp, 71, 0, 0]), err(E::BUFFER_TOO_SMALL));
    check_eq!(raw(nr::FS_STATFS, [ok.as_ptr() as u64, 5, sfp, 72, 0, 0]), 72);
    // Offsets and sizes beyond the maximum file size.
    check_eq!(raw(nr::FILE_TRUNCATE, [h, u64::MAX, 0, 0, 0, 0]), err(E::OUT_OF_RANGE));
    let byte = [1u8];
    check_eq!(
        raw(nr::FILE_WRITE_AT, [h, byte.as_ptr() as u64, 1, u64::MAX, 0, 0]),
        err(E::OUT_OF_RANGE)
    );
    check_eq!(
        raw(nr::FILE_WRITE_AT, [h, byte.as_ptr() as u64, 1, 1 << 62, 0, 0]),
        err(E::OUT_OF_RANGE)
    );
    let mut b = [0u8; 8];
    check_eq!(raw(nr::FILE_READ_AT, [h, b.as_mut_ptr() as u64, 8, u64::MAX, 0, 0]), 0);
    check_eq!(f.metadata().unwrap().size, 10000);
    // Bad and wrong-type handles; rights.
    let v = vmo::Vmo::create(4096).unwrap();
    let vh = v.as_handle().raw() as u64;
    for n in [nr::FILE_STAT, nr::FILE_TRUNCATE, nr::FILE_SYNC, nr::FILE_SET_TIMES] {
        check_eq!(raw(n, [vh, sp, 64, 0, 0, 0]), err(E::WRONG_TYPE));
        check_eq!(raw(n, [0xdead, sp, 64, 0, 0, 0]), err(E::BAD_HANDLE));
        check_eq!(raw(n, [u64::MAX, sp, 64, 0, 0, 0]), err(E::BAD_HANDLE));
    }
    check_eq!(raw(nr::FILE_READ_AT, [vh, b.as_mut_ptr() as u64, 8, 0, 0, 0]), err(E::WRONG_TYPE));
    let ro = File::open(&path::join(&d, "f")).unwrap();
    let rh = ro.as_handle().raw() as u64;
    check_eq!(raw(nr::FILE_TRUNCATE, [rh, 0, 0, 0, 0, 0]), err(E::ACCESS));
    check_eq!(raw(nr::FILE_WRITE_AT, [rh, byte.as_ptr() as u64, 1, 0, 0, 0]), err(E::ACCESS));
    check_eq!(raw(nr::FILE_SET_TIMES, [rh, 0, 0, 0, 0, 0]), err(E::ACCESS));
    // Unused numbers of the range (the secret store's calls follow FILE_SET_TIMES).
    check_eq!(nr::SECRET_READ, nr::FILE_SET_TIMES + 1);
    for n in [nr::FS_SNAP_DELETE + 1, nr::FS_LAST] {
        check_eq!(raw(n, [0; 6]), err(E::NOSYS));
    }
    for n in [nr::SECRET_READ, nr::SECRET_WRITE, nr::SECRET_REMOVE] {
        check_eq!(raw(n, [0; 6]), err(E::BAD_HANDLE));
    }
    for n in [nr::FS_SNAP_CREATE, nr::FS_SNAP_RESTORE, nr::FS_SNAP_DELETE] {
        check_eq!(raw(n, [0; 6]), err(E::INVALID));
        check_eq!(raw_path(n, "bad/name"), err(E::INVALID));
        check_eq!(raw(n, [1, 4, 0, 0, 0, 0]), err(E::FAULT));
    }
    check_eq!(raw(nr::FS_SNAP_LIST, [1, 64, 0, 0, 0, 0]), err(E::FAULT));
    // Path traversal never escapes: `..` above `/` stays at `/`.
    check!(File::open("/data/../../../../bin/init").is_ok());
    check_eq!(
        sys::fs_open("/data/../../bin/init", vfs::READ | vfs::WRITE),
        Err(Error::READ_ONLY)
    );
    check_eq!(
        fs::write(&format!("{d}/../../../bin/sh"), "pwned"),
        Err(Error::READ_ONLY)
    );
    // Wrong kinds.
    check_eq!(raw_path(nr::FS_RMDIR, &path::join(&d, "f")), err(E::NOT_DIR));
    check_eq!(raw_path(nr::FS_UNLINK, &d), err(E::IS_DIR));
    drop((f, ro));
    fs::remove_dir_all(&d).unwrap();
}

fn unlink_while_open() {
    let Some(d) = test_dir("unlink") else { return };
    fs::sync().unwrap();
    let base = fs::statfs(&d).unwrap().free_blocks;
    let p = path::join(&d, "victim");
    let f = File::options().read(true).write(true).create(true).open(&p).unwrap();
    let data = pattern(2 << 20, 1);
    f.write_all(&data).unwrap();
    let g = File::open(&p).unwrap();
    fs::remove_file(&p).unwrap();
    check!(!fs::exists(&p));
    check!(fs::read_dir(&d).unwrap().next().is_none());
    // Both handles still work.
    let mut back = vec![0u8; data.len()];
    g.read_exact(&mut back).unwrap();
    check!(back == data);
    f.write_all(b"more").unwrap();
    check_eq!(g.metadata().unwrap().size, data.len() as u64 + 4);
    check_eq!(g.metadata().unwrap().nlink, 0);
    // A new file with the same name is a different file.
    fs::write(&p, "new").unwrap();
    check_eq!(fs::read(&p).unwrap(), b"new");
    check_eq!(g.metadata().unwrap().size, data.len() as u64 + 4);
    check!(fs::statfs(&d).unwrap().free_blocks < base - 500);
    drop(f);
    check!(fs::statfs(&d).unwrap().free_blocks < base - 500, "one handle still open");
    drop(g);
    fs::remove_file(&p).unwrap();
    fs::sync().unwrap();
    let after = fs::statfs(&d).unwrap().free_blocks;
    check!(after + 4 >= base, "space not reclaimed: {} -> {}", base, after);
    // Rename replacing an open file: the handle keeps the old contents.
    fs::write(&p, "old contents").unwrap();
    let old = File::open(&p).unwrap();
    fs::write(&path::join(&d, "tmp"), "replacement").unwrap();
    fs::rename(&path::join(&d, "tmp"), &p).unwrap();
    let mut s = String::new();
    old.read_to_string(&mut s).unwrap();
    check_eq!(s, "old contents");
    check_eq!(fs::read_to_string(&p).unwrap(), "replacement");
    drop(old);
    fs::remove_dir_all(&d).unwrap();
}

/// Version `v` of the rename target: a header with the version and the hash of the body.
fn version(v: u64) -> Vec<u8> {
    let body = pattern(1000 + (v as usize * 37) % 9000, v);
    let mut out = Vec::new();
    out.extend_from_slice(&v.to_le_bytes());
    out.extend_from_slice(&hash(&body).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

fn check_version(data: &[u8]) -> Option<u64> {
    if data.len() < 16 {
        return None;
    }
    let v = u64::from_le_bytes(data[..8].try_into().unwrap());
    (data == version(v)).then_some(v)
}

fn rename_atomic() {
    let Some(d) = test_dir("rename") else { return };
    let target = path::join(&d, "current");
    fs::write(&target, version(0)).unwrap();
    let n = 150u64;
    let t2 = target.clone();
    let reader = thread::spawn(move || {
        let mut seen = 0u64;
        let mut reads = 0u32;
        loop {
            // The target always exists and is always one complete version, never torn.
            let data = match fs::read(&t2) {
                Ok(v) => v,
                Err(e) => return Err(format!("read failed: {e:?}")),
            };
            let Some(v) = check_version(&data) else {
                return Err(format!("torn or foreign contents ({} bytes)", data.len()));
            };
            if v < seen {
                return Err(format!("went back from {seen} to {v}"));
            }
            seen = v;
            reads += 1;
            if v == n {
                return Ok(reads);
            }
        }
    })
    .unwrap();
    for v in 1..=n {
        let tmp = path::join(&d, &format!("tmp{v}"));
        fs::write(&tmp, version(v)).unwrap();
        fs::rename(&tmp, &target).unwrap();
    }
    match reader.join().unwrap() {
        Ok(reads) => check!(reads > 0),
        Err(e) => check!(false, "{}", e),
    }
    let names: Vec<String> = fs::read_dir(&d).unwrap().map(|e| e.unwrap().name).collect();
    check_eq!(names, ["current"]);
    fs::remove_dir_all(&d).unwrap();
}

/// Worker body shared by child processes and threads: creates, verifies, renames and deletes
/// files `w<id>-<i>` in `dir` (shared) and `dir/own<id>` (private).
pub fn worker(dir: &str, id: u32, iters: u32) -> Result<(), String> {
    let own = format!("{dir}/own{id}");
    fs::create_dir(&own).map_err(|e| format!("mkdir {own}: {e:?}"))?;
    for i in 0..iters {
        let base = if i % 2 == 0 { dir } else { own.as_str() };
        let name = format!("{base}/w{id}-{i}");
        let seed = (id as u64) << 32 | i as u64;
        let data = pattern(500 + ((i as usize * 7919) % 20000), seed);
        let f = File::create_new(&name).map_err(|e| format!("create {name}: {e:?}"))?;
        for c in data.chunks(4096) {
            f.write_all(c).map_err(|e| format!("write {name}: {e:?}"))?;
        }
        drop(f);
        let back = fs::read(&name).map_err(|e| format!("read {name}: {e:?}"))?;
        if back != data {
            return Err(format!("{name}: contents differ"));
        }
        if i % 3 == 0 {
            fs::rename(&name, &format!("{name}.done")).map_err(|e| format!("rename {name}: {e:?}"))?;
        } else if i % 4 == 1 {
            fs::remove_file(&name).map_err(|e| format!("unlink {name}: {e:?}"))?;
        }
    }
    Ok(())
}

/// Names `worker(dir, id, iters)` leaves behind, and their seeds.
fn expected(id: u32, iters: u32) -> Vec<(bool, String, u64)> {
    let mut v = Vec::new();
    for i in 0..iters {
        let seed = (id as u64) << 32 | i as u64;
        let shared = i % 2 == 0;
        if i % 3 == 0 {
            v.push((shared, format!("w{id}-{i}.done"), seed));
        } else if i % 4 != 1 {
            v.push((shared, format!("w{id}-{i}"), seed));
        }
    }
    v
}

fn concurrency() {
    let Some(d) = test_dir("conc") else { return };
    let iters = 30u32;
    let cpus = crate::cpus();
    // 4 processes + 2 threads of this process write; one thread reads meanwhile.
    let mut kids: Vec<Process> = Vec::new();
    let its = format!("{iters}");
    for id in 0..4u32 {
        let ids = format!("{id}");
        kids.push(child("fsworker", &[&d, &ids, &its], Vec::new(), Some(id % cpus)));
    }
    let mut threads = Vec::new();
    for id in 4..6u32 {
        let dd = d.clone();
        threads.push(thread::spawn(move || worker(&dd, id, iters)).unwrap());
    }
    let dd = d.clone();
    let stop = alloc::sync::Arc::new(core::sync::atomic::AtomicBool::new(false));
    let st = stop.clone();
    let reader = thread::spawn(move || -> Result<u32, String> {
        let mut checked = 0;
        while !st.load(core::sync::atomic::Ordering::Acquire) {
            let Ok(rd) = fs::read_dir(&dd) else {
                return Err("read_dir failed".into());
            };
            for e in rd {
                let e = e.map_err(|e| format!("readdir: {e:?}"))?;
                // `.done` files are complete when renamed; verify them while others write.
                if let Some(stem) = e.name.strip_suffix(".done") {
                    let mut it = stem[1..].split('-');
                    let id: u64 = it.next().unwrap().parse().unwrap();
                    let i: u64 = it.next().unwrap().parse().unwrap();
                    match fs::read(&format!("{dd}/{}", e.name)) {
                        Ok(data) => {
                            let want = pattern(500 + ((i as usize * 7919) % 20000), id << 32 | i);
                            if data != want {
                                return Err(format!("{}: torn", e.name));
                            }
                            checked += 1;
                        }
                        Err(Error::NOT_FOUND) => {}
                        Err(e) => return Err(format!("read: {e:?}")),
                    }
                }
            }
        }
        Ok(checked)
    })
    .unwrap();
    for k in kids {
        check_eq!(k.wait().unwrap(), 0);
    }
    for t in threads {
        if let Err(e) = t.join().unwrap() {
            check!(false, "worker thread: {}", e);
        }
    }
    stop.store(true, core::sync::atomic::Ordering::Release);
    match reader.join().unwrap() {
        Ok(_) => {}
        Err(e) => check!(false, "reader: {}", e),
    }
    // Exactly the expected names, with the expected contents.
    let mut want_shared: Vec<String> = Vec::new();
    for id in 0..6u32 {
        let mut want_own: Vec<String> = Vec::new();
        for (shared, name, seed) in expected(id, iters) {
            let i = seed as u32;
            let p = if shared {
                want_shared.push(name.clone());
                format!("{d}/{name}")
            } else {
                want_own.push(name.clone());
                format!("{d}/own{id}/{name}")
            };
            let data = fs::read(&p).unwrap();
            check!(data == pattern(500 + ((i as usize * 7919) % 20000), seed), "{}", p);
        }
        let mut got: Vec<String> = fs::read_dir(&format!("{d}/own{id}"))
            .unwrap()
            .map(|e| e.unwrap().name)
            .collect();
        got.sort();
        want_own.sort();
        check_eq!(got, want_own);
        want_shared.push(format!("own{id}"));
    }
    let mut got: Vec<String> = fs::read_dir(&d).unwrap().map(|e| e.unwrap().name).collect();
    got.sort();
    want_shared.sort();
    check_eq!(got, want_shared);
    fs::remove_dir_all(&d).unwrap();
}

fn big_file() {
    let Some(d) = test_dir("big") else { return };
    let p = path::join(&d, "big");
    let size = 32usize << 20;
    let chunk = 1 << 20;
    let mut buf = vec![0u8; chunk];
    let f = File::create(&p).unwrap();
    let mut wh = 0u64;
    let t = Instant::now();
    for k in 0..size / chunk {
        fill(&mut buf, 42, (k * chunk) as u64);
        wh = wh.wrapping_add(hash(&buf));
        f.write_all(&buf).unwrap();
    }
    f.sync_all().unwrap();
    let wus = t.elapsed().as_micros().max(1);
    drop(f);
    check_eq!(fs::metadata(&p).unwrap().size, size as u64);
    let f = File::open(&p).unwrap();
    let mut rh = 0u64;
    let t = Instant::now();
    let mut total = 0;
    loop {
        let n = f.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        check_eq!(n, chunk);
        rh = rh.wrapping_add(hash(&buf[..n]));
        total += n;
    }
    let rus = t.elapsed().as_micros().max(1);
    check_eq!(total, size);
    check_eq!(rh, wh);
    // Random positional reads match the pattern.
    let mut x = 12345u64;
    let mut small = [0u8; 4096];
    let mut want = [0u8; 4096];
    for _ in 0..64 {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let off = ((x >> 20) % (size as u64 - 4096)) & !7;
        check_eq!(f.read_at(&mut small, off).unwrap(), 4096);
        fill(&mut want, 42, off);
        check!(small == want, "offset {}", off);
    }
    println!(
        "  32 MiB: write+sync {} MiB/s, read {} MiB/s (incl. pattern + hash)",
        32_000_000 / wus as u64,
        32_000_000 / rus as u64
    );
    drop(f);
    fs::remove_dir_all(&d).unwrap();
}

fn many_small() {
    let Some(d) = test_dir("small") else { return };
    let n = 1000;
    let t = Instant::now();
    for i in 0..n {
        let f = File::create_new(&format!("{d}/f{i}")).unwrap();
        f.write_all(format!("file number {i}\n").as_bytes()).unwrap();
    }
    let create_us = t.elapsed().as_micros();
    let t = Instant::now();
    fs::sync().unwrap();
    let sync_us = t.elapsed().as_micros();
    let names: Vec<String> = fs::read_dir(&d).unwrap().map(|e| e.unwrap().name).collect();
    check_eq!(names.len(), n);
    for i in (0..n).step_by(37) {
        check_eq!(fs::read_to_string(&format!("{d}/f{i}")).unwrap(), format!("file number {i}\n"));
    }
    // A small change then sync: latency of a small commit.
    fs::write(&format!("{d}/f0"), "changed").unwrap();
    let t = Instant::now();
    fs::sync().unwrap();
    let small_sync_us = t.elapsed().as_micros();
    let t = Instant::now();
    for i in 0..n {
        fs::remove_file(&format!("{d}/f{i}")).unwrap();
    }
    let rm_us = t.elapsed().as_micros();
    println!(
        "  {} files: create+write+close {} us ({} us/file), sync {} us, small sync {} us, delete {} us",
        n,
        create_us,
        create_us / n as u128,
        sync_us,
        small_sync_us,
        rm_us
    );
    fs::remove_dir_all(&d).unwrap();
}

fn fill_disk() {
    let Some(d) = test_dir("fill") else { return };
    fs::sync().unwrap();
    let base = fs::statfs(&d).unwrap();
    // Big file until full.
    let f = File::create(&path::join(&d, "big")).unwrap();
    let buf = vec![0xa5u8; 1 << 20];
    let mut written = 0u64;
    loop {
        match f.write(&buf) {
            Ok(n) => {
                written += n as u64;
                if n < buf.len() {
                    // A short write: the next one must fail.
                    check_eq!(f.write(&buf), Err(Error::NO_SPACE));
                    break;
                }
            }
            Err(Error::NO_SPACE) => break,
            Err(e) => check!(false, "write: {:?}", e),
        }
        check!(written < base.total_bytes(), "never full");
    }
    check!(written > base.avail_bytes() / 2, "only {} written", written);
    // Then small files and directories until nothing fits.
    let mut small = 0;
    loop {
        match fs::write(&format!("{d}/s{small}"), vec![1u8; 3000]) {
            Ok(()) => small += 1,
            Err(Error::NO_SPACE) => break,
            Err(e) => check!(false, "small write: {:?}", e),
        }
        check!(small < 100_000);
    }
    check_eq!(fs::create_dir(&format!("{d}/dir")).err().unwrap_or(Error::NO_SPACE), Error::NO_SPACE);
    // Reading still works; the full file has the right size and contents.
    let st = f.metadata().unwrap();
    check_eq!(st.size, written);
    let mut b = [0u8; 4096];
    check_eq!(f.read_at(&mut b, (written / 2) & !4095).unwrap(), 4096);
    check!(b.iter().all(|&x| x == 0xa5));
    check!(fs::statfs(&d).unwrap().avail_blocks < 256);
    // Deleting always works on a full disk, and gives everything back.
    drop(f);
    fs::remove_file(&path::join(&d, "big")).unwrap();
    for i in 0..small {
        fs::remove_file(&format!("{d}/s{i}")).unwrap();
    }
    fs::sync().unwrap();
    let after = fs::statfs(&d).unwrap();
    check!(
        after.free_blocks + 4 >= base.free_blocks,
        "free {} -> {}",
        base.free_blocks,
        after.free_blocks
    );
    // And writing works again.
    fs::write(&path::join(&d, "again"), vec![3u8; 1 << 20]).unwrap();
    check_eq!(fs::read(&path::join(&d, "again")).unwrap().len(), 1 << 20);
    println!("  filled with {} MiB + {} small files", written >> 20, small);
    fs::remove_dir_all(&d).unwrap();
    fs::sync().unwrap();
}

fn exec_and_vmo() {
    let Some(d) = test_dir("exec") else { return };
    fs::create_dir(&path::join(&d, "bin")).unwrap();
    let prog = format!("{d}/bin/tests2");
    let n = fs::copy("/bin/tests", &prog).unwrap();
    check_eq!(n, fs::metadata("/bin/tests").unwrap().size);
    let p = vibe_rt::process::Command::new(&prog)
        .arg("child:exit")
        .arg("7")
        .spawn()
        .unwrap();
    check_eq!(p.wait().unwrap(), 7);
    // A truncated program is rejected cleanly.
    let bad = format!("{d}/bin/bad");
    fs::write(&bad, &fs::read(&prog).unwrap()[..3000]).unwrap();
    check!(vibe_rt::process::Command::new(&bad).spawn().is_err());
    check_eq!(
        vibe_rt::process::Command::new(&format!("{d}/bin")).spawn().err(),
        Some(Error::BAD_ELF)
    );
    // File VMOs on the disk: a private snapshot, never writable.
    let fp = path::join(&d, "data");
    let content = pattern(3 * 4096 + 100, 9);
    fs::write(&fp, &content).unwrap();
    let f = File::options().read(true).write(true).open(&fp).unwrap();
    let v = f.vmo().unwrap();
    check_eq!(v.info().unwrap().kind, 1);
    let m = v.map(0, content.len(), vmo::READ).unwrap();
    // SAFETY: a read-only mapping of at least `content.len()` bytes that nothing writes.
    let mapped = unsafe { core::slice::from_raw_parts(m.as_ptr(), content.len()) };
    check!(mapped == &content[..]);
    f.write_all_at(b"CHANGED", 0).unwrap();
    check!(mapped == &content[..], "snapshot changed");
    check_eq!(v.map(0, 4096, vmo::READ | vmo::WRITE).err(), Some(Error::ACCESS));
    check!(f.vmo().is_ok());
    let e = File::create(&path::join(&d, "empty")).unwrap();
    check_eq!(e.vmo().err(), Some(Error::INVALID));
    check_eq!(File::open(&d).unwrap().vmo().err(), Some(Error::IS_DIR));
    drop((m, v, f, e));
    fs::remove_dir_all(&d).unwrap();
}

fn buffered() {
    let Some(d) = test_dir("buf") else { return };
    let p = path::join(&d, "lines.txt");
    {
        let mut w = BufWriter::with_capacity(100, File::create(&p).unwrap());
        for i in 0..500 {
            use core::fmt::Write;
            write!(w, "line {i}\r\n").unwrap();
        }
        w.write(&[b'x'; 300]).unwrap(); // larger than the buffer
        w.write(b"\nlast").unwrap();
        w.into_inner().unwrap();
    }
    let r = BufReader::with_capacity(64, File::open(&p).unwrap());
    let lines: Vec<String> = r.lines().map(|l| l.unwrap()).collect();
    check_eq!(lines.len(), 502);
    check_eq!(lines[0], "line 0");
    check_eq!(lines[499], "line 499");
    check_eq!(lines[500].len(), 300);
    check_eq!(lines[501], "last");
    let mut r = BufReader::new(File::open(&p).unwrap());
    let mut first = [0u8; 4];
    check_eq!(r.read(&mut first).unwrap(), 4);
    check_eq!(&first, b"line");
    // Path helpers.
    check_eq!(path::join("/a/", "/b"), "/a/b");
    check_eq!(path::parent("/a/b/"), Some("/a"));
    check_eq!(path::parent("/a"), Some("/"));
    check_eq!(path::parent("/"), None);
    check_eq!(path::file_name("/a/b.txt"), "b.txt");
    check_eq!(path::resolve("/data/x", "../y/./z"), "/data/y/z");
    check_eq!(path::resolve("/data", "/bin/../etc"), "/etc");
    check_eq!(path::resolve("/", ".."), "/");
    fs::remove_dir_all(&d).unwrap();
}

/// Child `fswriter <file> <stopfile>`: rewrites 8 MiB in 1 MiB calls until `stopfile` exists
/// (at most 3 s).
pub fn stream_writer(p: &str, stop: &str) -> i32 {
    let Ok(f) = File::create(p) else { return 1 };
    let buf = pattern(1 << 20, 5);
    let t0 = Instant::now();
    let mut off = 0u64;
    while !fs::exists(stop) && t0.elapsed().as_millis() < 3000 {
        if f.write_all_at(&buf, off).is_err() {
            return 1;
        }
        off = (off + (1 << 20)) % (8 << 20);
    }
    0
}

/// A process streaming large writes must not starve others: each waits for at most one
/// filesystem operation (a 256 KiB chunk) per thread queued ahead of it.
fn fairness() {
    let Some(d) = test_dir("fair") else { return };
    let (p, stop) = (path::join(&d, "stream"), path::join(&d, "stop"));
    let kid = child("fswriter", &[&p, &stop], Vec::new(), Some(0));
    let t0 = Instant::now();
    while fs::metadata(&p).map_or(0, |m| m.size) < 2 << 20 {
        check!(t0.elapsed().as_millis() < 5000, "writer did not start");
        vibe_rt::time::sleep(vibe_rt::time::Duration::from_millis(1));
    }
    let end = Instant::now() + vibe_rt::time::Duration::from_millis(300);
    let (mut worst, mut n) = (0u128, 0u32);
    while Instant::now() < end {
        let t = Instant::now();
        fs::metadata(&d).unwrap();
        worst = worst.max(t.elapsed().as_micros());
        n += 1;
    }
    fs::write(&stop, "").unwrap();
    check_eq!(kid.wait().unwrap(), 0);
    println!(
        "  stat while another process streams 1 MiB writes: worst {} us over {} calls",
        worst, n
    );
    check!(worst < 150_000, "starved for {} us", worst);
    fs::remove_dir_all(&d).unwrap();
}

fn run_snap(args: &[&str]) -> (i64, String) {
    let mut cmd = vibe_rt::process::Command::new("/bin/snap");
    for a in args {
        cmd = cmd.arg(a);
    }
    let c = vibe_rt::session::capture(
        cmd,
        b"",
        64 * 1024,
        Some(Instant::after(vibe_rt::time::Duration::from_secs(30))),
    )
    .unwrap();
    check!(!c.timed_out, "snap {:?} timed out", args);
    let out = String::from_utf8_lossy(&c.output).into_owned();
    (c.code, out)
}

fn snapshots() {
    let Some(d) = test_dir("snap") else { return };
    let f_inline = path::join(&d, "note.txt");
    let f_big = path::join(&d, "big.bin");
    let f_del = path::join(&d, "gone.txt");
    let f_extra = path::join(&d, "extra.txt");

    let big_orig = pattern(24 * 1024, 7);
    fs::write(&f_inline, b"original inline").unwrap();
    fs::write(&f_big, &big_orig).unwrap();
    fs::write(&f_del, b"keep in snap").unwrap();

    let (code, out) = run_snap(&["create", "t-snap-1"]);
    check_eq!(code, 0, "snap create failed: {}", out);

    let (code, out) = run_snap(&["list"]);
    check_eq!(code, 0, "snap list failed: {}", out);
    check!(out.contains("t-snap-1\t"), "missing snapshot in list: {}", out);

    // Mutate, delete, and add post-snapshot files.
    fs::write(&f_inline, b"mutated").unwrap();
    fs::write(&f_big, b"shortened").unwrap();
    fs::remove_file(&f_del).unwrap();
    fs::write(&f_extra, b"should vanish").unwrap();
    fs::sync().unwrap();

    // Restore via /bin/snap and verify original contents.
    let (code, out) = run_snap(&["restore", "t-snap-1"]);
    check_eq!(code, 0, "snap restore failed: {}", out);

    check_eq!(fs::read(&f_inline).unwrap(), b"original inline");
    check_eq!(fs::read(&f_big).unwrap(), big_orig);
    check_eq!(fs::read(&f_del).unwrap(), b"keep in snap");
    check!(!fs::exists(&f_extra), "extra file survived restore");

    let (code, out) = run_snap(&["delete", "t-snap-1"]);
    check_eq!(code, 0, "snap delete failed: {}", out);
    let (code, out) = run_snap(&["list"]);
    check_eq!(code, 0);
    check!(!out.contains("t-snap-1\t"), "deleted snapshot still listed: {}", out);

    fs::remove_dir_all(&d).unwrap();
    fs::sync().unwrap();
}
