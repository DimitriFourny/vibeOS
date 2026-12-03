//! Archives and compression end to end: `gzip`/`gunzip`/`zcat`, `tar` and `unzip` through
//! `sh -c` (round trips, naming and overwrite rules, statuses), hostile archives (names that
//! leave the destination, links, special files, overlapping or lying zip entries, corrupt and
//! truncated data: refused, no partial files), a decompression bomb decoded in bounded memory
//! (the process's private memory sampled while it runs), a full disk (a clean error, the
//! partial file removed, the space back), and `vibe-flate`'s throughput in the guest.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_flate::crc32::crc32;
use vibe_flate::{Level, gzip};
use vibe_rt::fs;
use vibe_rt::println;
use vibe_rt::process::Command;
use vibe_rt::session::{Capture, capture};
use vibe_rt::time::{Duration, Instant};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[
    Test {
        name: "archive::gzip_tools",
        f: gzip_tools,
    },
    Test {
        name: "archive::tar_round_trip",
        f: tar_round_trip,
    },
    Test {
        name: "archive::unzip_round_trip",
        f: unzip_round_trip,
    },
    Test {
        name: "archive::hostile_tar",
        f: hostile_tar,
    },
    Test {
        name: "archive::hostile_zip",
        f: hostile_zip,
    },
    Test {
        name: "archive::bomb_bounded_memory",
        f: bomb_bounded_memory,
    },
    Test {
        name: "archive::full_disk",
        f: full_disk,
    },
    Test {
        name: "archive::throughput",
        f: throughput,
    },
];

fn scratch(name: &str) -> String {
    let d = format!("/data/arctest-{name}");
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn sh(line: &str) -> Capture {
    let c = capture(
        Command::new("/bin/sh").arg("-c").arg(line),
        b"",
        1 << 20,
        Some(Instant::after(Duration::from_secs(60))),
    )
    .unwrap();
    check!(!c.timed_out, "sh -c {:?} timed out", line);
    c
}

fn text(c: &Capture) -> &str {
    core::str::from_utf8(&c.output).unwrap_or("<not utf-8>")
}

/// Runs `line`, checks its status, returns its output.
fn run(line: &str, code: i64) -> String {
    let c = sh(line);
    check!(
        c.code == code,
        "sh -c {:?}: status {} (want {}): {:?}",
        line,
        c.code,
        code,
        text(&c)
    );
    String::from(text(&c))
}

fn read(p: &str) -> Vec<u8> {
    match fs::read(p) {
        Ok(v) => v,
        Err(e) => crate::fail(file!(), line!(), format_args!("read {p}: {e:?}")),
    }
}

fn write(p: &str, d: &[u8]) {
    if let Err(e) = fs::write(p, d) {
        crate::fail(file!(), line!(), format_args!("write {p}: {e:?}"));
    }
}

/// No temporary `.part` file anywhere below `dir`.
fn no_parts(dir: &str) {
    for e in fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let p = format!("{dir}/{}", e.name);
        check!(!e.name.ends_with(".part"), "temporary file left: {}", p);
        if e.is_dir() {
            no_parts(&p);
        }
    }
}

/// Deterministic text-like data.
fn text_data(n: usize, seed: u32) -> Vec<u8> {
    const WORDS: [&str; 12] = [
        "the", "kernel", "maps", "a", "page", "of", "memory", "into", "each", "process", "archive",
        "stream",
    ];
    let mut x = seed | 1;
    let mut out = Vec::with_capacity(n + 16);
    while out.len() < n {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        out.extend_from_slice(WORDS[(x % 12) as usize].as_bytes());
        out.push(if x.is_multiple_of(9) { b'\n' } else { b' ' });
    }
    out.truncate(n);
    out
}

fn random_data(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

fn gzip_tools() {
    let d = scratch("gzip");
    let a = text_data(300_000, 1);
    write(&format!("{d}/a.txt"), &a);
    let t0 = fs::metadata(&format!("{d}/a.txt")).unwrap().mtime;
    // gzip replaces the file; gunzip brings it back with its time.
    run(&format!("gzip {d}/a.txt"), 0);
    check!(!fs::exists(&format!("{d}/a.txt")));
    let gz = read(&format!("{d}/a.txt.gz"));
    check!(gz.len() < a.len() / 2, "ratio: {} of {}", gz.len(), a.len());
    // Already compressed: a warning, status 2, nothing changed.
    let out = run(&format!("gzip {d}/a.txt.gz"), 2);
    check!(out.contains("already has .gz suffix"), "{out:?}");
    run(&format!("gunzip -t {d}/a.txt.gz"), 0);
    run(&format!("gunzip {d}/a.txt.gz"), 0);
    check!(read(&format!("{d}/a.txt")) == a);
    check!(!fs::exists(&format!("{d}/a.txt.gz")));
    let t1 = fs::metadata(&format!("{d}/a.txt")).unwrap().mtime;
    check_eq!(t1 / 1_000_000_000, t0 / 1_000_000_000);
    // -k keeps the input; an existing output is not replaced without -f.
    run(&format!("gzip -k -9 {d}/a.txt"), 0);
    check!(fs::exists(&format!("{d}/a.txt")));
    let out = run(&format!("gzip -k {d}/a.txt"), 1);
    check!(out.contains("already exists"), "{out:?}");
    run(&format!("gzip -k -f -1 {d}/a.txt"), 0);
    // Streams: gzip | zcat, and the levels.
    for l in ["-1", "-6", "-9"] {
        run(&format!("gzip {l} < {d}/a.txt | zcat > {d}/b.txt"), 0);
        check!(read(&format!("{d}/b.txt")) == a, "level {}", l);
    }
    // Several members decode as one.
    let b = random_data(70_000, 2);
    write(&format!("{d}/b.bin"), &b);
    run(
        &format!("gzip -c {d}/a.txt > {d}/m.gz; gzip -c {d}/b.bin >> {d}/m.gz"),
        0,
    );
    run(&format!("zcat {d}/m.gz > {d}/m.out"), 0);
    check!(read(&format!("{d}/m.out")) == [&a[..], &b[..]].concat());
    // Trailing garbage: all the data, then a warning (status 2).
    let mut g = gzip::compress(b"hello\n", Level::DEFAULT);
    g.extend_from_slice(b"junk");
    write(&format!("{d}/t.gz"), &g);
    let out = run(&format!("zcat {d}/t.gz"), 2);
    check!(
        out.starts_with("hello\n") && out.contains("trailing garbage"),
        "{out:?}"
    );
    // Corrupt or truncated: an error, no output file, no temporary file.
    let mut bad = read(&format!("{d}/a.txt.gz"));
    let mid = bad.len() / 2;
    bad[mid] ^= 0x55;
    write(&format!("{d}/c.txt.gz"), &bad);
    run(&format!("gunzip -t {d}/c.txt.gz"), 1);
    run(&format!("gunzip {d}/c.txt.gz"), 1);
    check!(!fs::exists(&format!("{d}/c.txt")));
    check!(fs::exists(&format!("{d}/c.txt.gz")));
    let good = read(&format!("{d}/a.txt.gz"));
    write(&format!("{d}/u.txt.gz"), &good[..good.len() - 3]);
    let out = run(&format!("gunzip {d}/u.txt.gz"), 1);
    check!(out.contains("unexpected end"), "{out:?}");
    check!(!fs::exists(&format!("{d}/u.txt")));
    // Not gzip at all.
    let out = run(&format!("zcat {d}/b.bin"), 1);
    check!(out.contains("gzip"), "{out:?}");
    // A directory is skipped with a warning.
    fs::create_dir_all(&format!("{d}/sub")).unwrap();
    run(&format!("gzip {d}/sub"), 2);
    no_parts(&d);
    let _ = fs::remove_dir_all(&d);
}

fn same_file(a: &str, b: &str) {
    check!(read(a) == read(b), "{} differs from {}", a, b);
}

fn tar_round_trip() {
    let d = scratch("tar");
    let src = format!("{d}/src");
    fs::create_dir_all(&format!("{src}/sub/deeper")).unwrap();
    fs::create_dir_all(&format!("{src}/empty")).unwrap();
    write(&format!("{src}/a.txt"), &text_data(50_000, 3));
    write(&format!("{src}/sub/b.bin"), &random_data(200_000, 4));
    write(&format!("{src}/sub/deeper/zero"), &[]);
    let long = "n".repeat(120);
    write(&format!("{src}/sub/{long}"), b"long name");
    let files = ["a.txt", "sub/b.bin", "sub/deeper/zero"];
    // gzip-compressed, extracted with the compression detected.
    run(&format!("tar -czf {d}/t.tgz -C {d} src"), 0);
    let list = run(&format!("tar -tf {d}/t.tgz"), 0);
    for f in files {
        check!(list.contains(&format!("src/{f}\n")), "{f} in {list:?}");
    }
    check!(list.contains("src/empty/\n") && list.contains(&long));
    let vlist = run(&format!("tar -tvzf {d}/t.tgz src/sub/b.bin"), 0);
    check!(
        vlist.starts_with("- ") && vlist.contains(" 200000 ") && vlist.lines().count() == 1,
        "{vlist:?}"
    );
    fs::create_dir_all(&format!("{d}/out")).unwrap();
    run(&format!("tar -xf {d}/t.tgz -C {d}/out"), 0);
    for f in files {
        same_file(&format!("{src}/{f}"), &format!("{d}/out/src/{f}"));
    }
    same_file(
        &format!("{src}/sub/{long}"),
        &format!("{d}/out/src/sub/{long}"),
    );
    check!(
        fs::metadata(&format!("{d}/out/src/empty"))
            .unwrap()
            .is_dir()
    );
    // Times kept (to the second).
    let (m0, m1) = (
        fs::metadata(&format!("{src}/a.txt")).unwrap().mtime / 1_000_000_000,
        fs::metadata(&format!("{d}/out/src/a.txt")).unwrap().mtime / 1_000_000_000,
    );
    check_eq!(m0, m1);
    // Again over the same files: tar replaces them.
    run(&format!("tar -xzf {d}/t.tgz -C {d}/out"), 0);
    // Members by name and pattern, --strip-components.
    fs::create_dir_all(&format!("{d}/sel")).unwrap();
    let out = run(
        &format!("tar -xvf {d}/t.tgz -C {d}/sel --strip-components 1 src/sub '*.txt'"),
        0,
    );
    check!(
        out.contains("sub/b.bin\n") && out.contains("a.txt\n"),
        "{out:?}"
    );
    check!(fs::exists(&format!("{d}/sel/sub/b.bin")) && fs::exists(&format!("{d}/sel/a.txt")));
    check!(!fs::exists(&format!("{d}/sel/empty")));
    let out = run(&format!("tar -xf {d}/t.tgz -C {d}/sel nothere"), 1);
    check!(out.contains("nothere: not found"), "{out:?}");
    // Plain tar through a pipe, old-style options.
    fs::create_dir_all(&format!("{d}/pipe")).unwrap();
    run(&format!("tar cf - -C {src} . | tar xvf - -C {d}/pipe"), 0);
    for f in files {
        same_file(&format!("{src}/{f}"), &format!("{d}/pipe/{f}"));
    }
    // The archive never stores itself.
    let out = run(&format!("tar -cf {src}/self.tar -C {d} src"), 0);
    check!(out.contains("is the archive"), "{out:?}");
    let list = run(&format!("tar -tf {src}/self.tar"), 0);
    check!(!list.contains("self.tar"), "{list:?}");
    // Absolute names lose their leading '/'.
    let out = run(&format!("tar -cf {d}/abs.tar {src}/a.txt"), 0);
    check!(out.contains("removing leading"), "{out:?}");
    let list = run(&format!("tar -tf {d}/abs.tar"), 0);
    check_eq!(list, format!("{}/a.txt\n", &src[1..]));
    // `-z` on something that is not gzip.
    let out = run(&format!("tar -xzf {d}/abs.tar -C {d}/out"), 1);
    check!(out.contains("not in gzip format"), "{out:?}");
    no_parts(&d);
    let _ = fs::remove_dir_all(&d);
}

/// One zip entry to build.
struct Z<'a> {
    name: &'a [u8],
    data: &'a [u8],
    deflate: bool,
    flags: u16,
    /// Unix mode in the external attributes (0: none).
    mode: u32,
    method: Option<u16>,
    size: Option<u32>,
    crc: Option<u32>,
}

fn z<'a>(name: &'a str, data: &'a [u8]) -> Z<'a> {
    Z {
        name: name.as_bytes(),
        data,
        deflate: true,
        flags: 0,
        mode: 0,
        method: None,
        size: None,
        crc: None,
    }
}

/// A zip file; `dup` adds a central directory record pointing at an entry already listed
/// (overlapping entries).
fn zip_file(entries: &[Z], dup: Option<usize>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut offsets = Vec::new();
    let mut count = 0u16;
    for e in entries {
        let body = if e.deflate {
            vibe_flate::deflate::deflate_to_vec(e.data, Level::DEFAULT)
        } else {
            e.data.to_vec()
        };
        let method = e.method.unwrap_or(if e.deflate { 8 } else { 0 });
        let crc = e.crc.unwrap_or(crc32(e.data));
        let size = e.size.unwrap_or(e.data.len() as u32);
        let offset = out.len() as u32;
        offsets.push(offset);
        let mut common = Vec::new();
        common.extend_from_slice(&20u16.to_le_bytes());
        common.extend_from_slice(&e.flags.to_le_bytes());
        common.extend_from_slice(&method.to_le_bytes());
        common.extend_from_slice(&0x0000u16.to_le_bytes()); // time
        common.extend_from_slice(&0x5821u16.to_le_bytes()); // 2024-01-01
        common.extend_from_slice(&crc.to_le_bytes());
        common.extend_from_slice(&(body.len() as u32).to_le_bytes());
        common.extend_from_slice(&size.to_le_bytes());
        common.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
        common.extend_from_slice(&0u16.to_le_bytes()); // extra
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&common);
        out.extend_from_slice(e.name);
        out.extend_from_slice(&body);
        let mut rec = Vec::new();
        rec.extend_from_slice(b"PK\x01\x02");
        let made_by: u16 = if e.mode != 0 { 0x0314 } else { 0x0014 };
        rec.extend_from_slice(&made_by.to_le_bytes());
        rec.extend_from_slice(&common);
        rec.extend_from_slice(&0u16.to_le_bytes()); // comment
        rec.extend_from_slice(&0u16.to_le_bytes()); // disk
        rec.extend_from_slice(&0u16.to_le_bytes()); // internal
        rec.extend_from_slice(&(e.mode << 16).to_le_bytes());
        rec.extend_from_slice(&offset.to_le_bytes());
        rec.extend_from_slice(e.name);
        central.push(rec);
        count += 1;
    }
    if let Some(i) = dup {
        let mut r = central[i].clone();
        // Same data under another name.
        let n = r.len();
        r[n - 1] = b'2';
        central.push(r);
        count += 1;
    }
    let cd_start = out.len() as u32;
    for r in &central {
        out.extend_from_slice(r);
    }
    let cd_size = out.len() as u32 - cd_start;
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_start.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn unzip_round_trip() {
    let d = scratch("unzip");
    let a = text_data(100_000, 5);
    let b = random_data(30_000, 6);
    let mut stored = z("dir/stored.bin", &b);
    stored.deflate = false;
    let entries = [
        z("dir/", b""),
        z("dir/a.txt", &a),
        stored,
        z("empty.txt", b""),
        z("caf\u{e9}.txt", b"utf-8 name"),
    ];
    write(&format!("{d}/t.zip"), &zip_file(&entries, None));
    let list = run(&format!("unzip -l {d}/t.zip"), 0);
    check!(
        list.contains("   100000  2024-01-01 00:00   dir/a.txt\n") && list.contains("5 files"),
        "{list:?}"
    );
    let out = run(&format!("unzip {d}/t.zip -d {d}/out"), 0);
    check!(out.contains("inflating: dir/a.txt") && out.contains("extracting: dir/stored.bin"));
    check!(read(&format!("{d}/out/dir/a.txt")) == a);
    check!(read(&format!("{d}/out/dir/stored.bin")) == b);
    check!(read(&format!("{d}/out/empty.txt")).is_empty());
    check!(read(&format!("{d}/out/caf\u{e9}.txt")) == b"utf-8 name");
    let t = fs::metadata(&format!("{d}/out/dir/a.txt")).unwrap().mtime / 1_000_000_000;
    check_eq!(t, 1_704_067_200);
    // Existing files: kept without -o.
    write(&format!("{d}/out/empty.txt"), b"mine");
    let out = run(&format!("unzip -q {d}/t.zip -d {d}/out empty.txt"), 1);
    check!(out.contains("not overwritten"), "{out:?}");
    check!(read(&format!("{d}/out/empty.txt")) == b"mine");
    run(
        &format!("unzip -o -q {d}/t.zip -d {d}/out empty.txt 'dir/*.txt'"),
        0,
    );
    check!(read(&format!("{d}/out/empty.txt")).is_empty());
    let out = run(&format!("unzip -q {d}/t.zip -d {d}/out missing"), 1);
    check!(out.contains("missing: not found"), "{out:?}");
    // Not a zip.
    write(&format!("{d}/no.zip"), &text_data(1000, 7));
    run(&format!("unzip -l {d}/no.zip"), 2);
    no_parts(&d);
    let _ = fs::remove_dir_all(&d);
}

/// A ustar header block (+ data, padded) for hostile archives the library would not write.
fn tar_member(name: &str, flag: u8, link: &str, data: &[u8]) -> Vec<u8> {
    let mut b = [0u8; 512];
    b[..name.len()].copy_from_slice(name.as_bytes());
    b[100..107].copy_from_slice(b"0000644");
    b[108..115].copy_from_slice(b"0000000");
    b[116..123].copy_from_slice(b"0000000");
    let size = format!("{:011o}", data.len());
    b[124..135].copy_from_slice(size.as_bytes());
    b[136..147].copy_from_slice(b"14500000000");
    b[156] = flag;
    b[157..157 + link.len()].copy_from_slice(link.as_bytes());
    b[257..263].copy_from_slice(b"ustar\0");
    b[263..265].copy_from_slice(b"00");
    b[148..156].fill(b' ');
    let sum: u32 = b.iter().map(|&x| x as u32).sum();
    b[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
    let mut v = b.to_vec();
    v.extend_from_slice(data);
    v.resize(v.len().div_ceil(512) * 512, 0);
    v
}

fn hostile_tar() {
    let d = scratch("htar");
    let out_dir = format!("{d}/a/b/out");
    fs::create_dir_all(&out_dir).unwrap();
    let mut t = Vec::new();
    t.extend(tar_member("../escape1", b'0', "", b"x"));
    t.extend(tar_member("ok/../../escape2", b'0', "", b"x"));
    t.extend(tar_member("/data/arctest-htar/escape3", b'0', "", b"x"));
    t.extend(tar_member("..", b'5', "", b""));
    t.extend(tar_member("link", b'2', "/data", b""));
    t.extend(tar_member("hard", b'1', "../../escape4", b""));
    t.extend(tar_member("fifo", b'6', "", b""));
    t.extend(tar_member("dev", b'3', "", b""));
    t.extend(tar_member("sparse", b'S', "", b"abc"));
    t.extend(tar_member("ok.txt", b'0', "", b"fine"));
    t.extend(tar_member("./", b'5', "", b""));
    t.extend(tar_member("link/through", b'0', "", b"not via a link"));
    t.extend([0u8; 1024]);
    write(&format!("{d}/h.tar"), &t);
    let out = run(&format!("tar -xf {d}/h.tar -C {out_dir}"), 1);
    for want in [
        "../escape1: refused: path contains '..'",
        "ok/../../escape2: refused",
        "/data/arctest-htar/escape3: refused: absolute path",
        "link: symbolic link to /data not extracted",
        "hard: hard link to ../../escape4 not extracted",
        "fifo: special file not extracted",
        "sparse: entry type 'S' not extracted",
    ] {
        check!(out.contains(want), "{want:?} in {out:?}");
    }
    // Only ok.txt and the plain directory `link/` (a name, not a link) were written.
    check!(read(&format!("{out_dir}/ok.txt")) == b"fine");
    check!(read(&format!("{out_dir}/link/through")) == b"not via a link");
    for p in ["a/b/escape1", "a/escape2", "escape3", "a/escape4"] {
        check!(!fs::exists(&format!("{d}/{p}")), "{} written", p);
    }
    let names: Vec<String> = fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().name)
        .collect();
    check_eq!(names.len(), 2, "{names:?}");
    // A truncated archive: the file being written is removed, the status says so.
    let mut t = tar_member("big.bin", b'0', "", &random_data(100_000, 8));
    t.truncate(60_000);
    write(&format!("{d}/cut.tar"), &t);
    let out = run(&format!("tar -xf {d}/cut.tar -C {out_dir}"), 1);
    check!(out.contains("unexpected end"), "{out:?}");
    check!(!fs::exists(&format!("{out_dir}/big.bin")));
    // A corrupt header checksum stops the extraction.
    let mut t = tar_member("x", b'0', "", b"x");
    t[0] = b'y';
    write(&format!("{d}/sum.tar"), &t);
    let out = run(&format!("tar -tf {d}/sum.tar"), 1);
    check!(out.contains("checksum"), "{out:?}");
    // A corrupt gzip stream: same rule, nothing left behind.
    let mut g = gzip::compress(
        &tar_member("g.bin", b'0', "", &text_data(200_000, 9)),
        Level::DEFAULT,
    );
    let n = g.len();
    g[n - 6] ^= 1; // the CRC
    write(&format!("{d}/crc.tgz"), &g);
    let out = run(&format!("tar -xf {d}/crc.tgz -C {out_dir}"), 1);
    check!(out.contains("CRC"), "{out:?}");
    no_parts(&d);
    let _ = fs::remove_dir_all(&d);
}

fn hostile_zip() {
    let d = scratch("hzip");
    let out_dir = format!("{d}/a/b/out");
    fs::create_dir_all(&out_dir).unwrap();
    let data = text_data(20_000, 10);
    let mut enc = z("secret.txt", b"x");
    enc.flags = 1;
    let mut bz = z("bzip2.txt", b"x");
    bz.method = Some(12);
    let mut ln = z("link", b"/data");
    ln.mode = 0o120777;
    ln.deflate = false;
    let mut fifo = z("fifo", b"");
    fifo.mode = 0o010644;
    let mut lie = z("lie.txt", &data);
    lie.size = Some(1000);
    let mut crc = z("crc.txt", &data);
    crc.crc = Some(0x1234_5678);
    let entries = [
        z("../escape1", b"x"),
        z("/abs", b"x"),
        z("ok/../../escape2", b"x"),
        enc,
        bz,
        ln,
        fifo,
        lie,
        crc,
        z("ok.txt", b"fine"),
    ];
    write(&format!("{d}/h.zip"), &zip_file(&entries, None));
    let out = run(&format!("unzip -q {d}/h.zip -d {out_dir}"), 1);
    for want in [
        "../escape1: refused: path contains '..'",
        "/abs: refused: absolute path",
        "ok/../../escape2: refused",
        "secret.txt: encrypted",
        "bzip2.txt: compression method 12 not supported",
        "link: symbolic link not extracted",
        "fifo: special file not extracted",
        "lie.txt: more data than its declared size",
        "crc.txt: CRC mismatch",
    ] {
        check!(out.contains(want), "{want:?} in {out:?}");
    }
    let names: Vec<String> = fs::read_dir(&out_dir)
        .unwrap()
        .map(|e| e.unwrap().name)
        .collect();
    check_eq!(names, ["ok.txt"]);
    check!(!fs::exists(&format!("{d}/a/b/escape1")) && !fs::exists(&format!("{d}/a/escape2")));
    // Overlapping entries (two names for the same data): the archive is refused whole.
    write(
        &format!("{d}/dup.zip"),
        &zip_file(&[z("one.txt", &data), z("two.txt", b"x")], Some(0)),
    );
    let out = run(&format!("unzip -q {d}/dup.zip -d {d}/dup"), 2);
    check!(out.contains("overlap"), "{out:?}");
    check!(!fs::exists(&format!("{d}/dup/one.txt")));
    // A central directory that claims more entries than it holds.
    let mut zf = zip_file(&[z("x", b"x")], None);
    let n = zf.len();
    zf[n - 12..n - 10].copy_from_slice(&500u16.to_le_bytes());
    zf[n - 14..n - 12].copy_from_slice(&500u16.to_le_bytes());
    write(&format!("{d}/count.zip"), &zf);
    run(&format!("unzip -l {d}/count.zip"), 2);
    no_parts(&d);
    let _ = fs::remove_dir_all(&d);
}

/// Runs `cmd` to completion, sampling its private memory; returns (status, peak bytes).
fn peak_memory(cmd: Command) -> (i64, u64) {
    let p = cmd.spawn().unwrap();
    let mut peak = 0;
    let limit = Instant::after(Duration::from_secs(120));
    loop {
        if let Ok(i) = p.info() {
            peak = peak.max(i.private_bytes);
        }
        let next = Instant::after(Duration::from_millis(2));
        match p.wait_deadline(Some(next)) {
            Ok(code) => return (code, peak),
            Err(_) => check!(Instant::now() < limit, "{} still running", "bomb"),
        }
    }
}

/// `mib` MiB of zeros, gzip-compressed (streamed: the test never holds the expansion).
fn zero_bomb(mib: usize, inner: Option<&str>) -> Vec<u8> {
    let zeros = vec![0u8; 64 * 1024];
    let mut enc = gzip::Encoder::new(Level::BEST, &gzip::Header::default());
    let mut out = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    let mut feed = |data: &[u8], finish: bool, out: &mut Vec<u8>| {
        let mut pos = 0;
        loop {
            let p = enc.encode(&data[pos..], &mut chunk, finish).unwrap();
            pos += p.consumed;
            out.extend_from_slice(&chunk[..p.produced]);
            if p.done || (!finish && pos == data.len()) {
                break;
            }
        }
    };
    let size = mib << 20;
    if let Some(name) = inner {
        let h = tar_member(name, b'0', "", b"");
        let mut h = h[..512].to_vec();
        let s = format!("{size:011o}");
        h[124..135].copy_from_slice(s.as_bytes());
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|&x| x as u32).sum();
        h[148..155].copy_from_slice(format!("{sum:06o}\0").as_bytes());
        feed(&h, false, &mut out);
    }
    for _ in 0..size / zeros.len() {
        feed(&zeros, false, &mut out);
    }
    if inner.is_some() {
        feed(&[0u8; 1024], false, &mut out);
    }
    feed(&[], true, &mut out);
    out
}

fn bomb_bounded_memory() {
    let d = scratch("bomb");
    let mib = 64;
    let bomb = zero_bomb(mib, None);
    write(&format!("{d}/zeros.gz"), &bomb);
    let t = Instant::now();
    let (code, peak) = peak_memory(
        Command::new("/bin/gzip")
            .arg("-t")
            .arg(&format!("{d}/zeros.gz")),
    );
    let ms = t.elapsed().as_millis().max(1);
    check_eq!(code, 0);
    println!(
        "  bomb: gzip -t of {} KiB -> {} MiB: peak private memory {} KiB, {} ms",
        bomb.len() / 1024,
        mib,
        peak / 1024,
        ms
    );
    // Two 64 KiB buffers and the 64 KiB window, whatever the expansion.
    check!(peak < 1 << 20, "peak {} bytes", peak);
    // A tar.gz bomb to disk, also bounded.
    let tb = zero_bomb(16, Some("zeros.bin"));
    write(&format!("{d}/z.tgz"), &tb);
    let (code, peak) = peak_memory(
        Command::new("/bin/tar")
            .arg("-xf")
            .arg(&format!("{d}/z.tgz"))
            .arg("-C")
            .arg(d.as_str()),
    );
    check_eq!(code, 0);
    check_eq!(
        fs::metadata(&format!("{d}/zeros.bin")).unwrap().size,
        16 << 20
    );
    println!(
        "  bomb: tar -xf of {} KiB -> 16 MiB file: peak private memory {} KiB",
        tb.len() / 1024,
        peak / 1024
    );
    check!(peak < 1 << 20, "peak {} bytes", peak);
    let _ = fs::remove_dir_all(&d);
}

fn full_disk() {
    let d = scratch("full");
    let before = fs::statfs("/data").unwrap().avail_bytes();
    // More zeros than the disk holds.
    let mib = (before >> 20) as usize + 8;
    write(&format!("{d}/big.tgz"), &zero_bomb(mib, Some("big.bin")));
    write(&format!("{d}/after.txt"), b"x");
    let out = run(&format!("tar -xf {d}/big.tgz -C {d}"), 1);
    check!(out.contains("no space left"), "{out:?}");
    check!(!fs::exists(&format!("{d}/big.bin")));
    no_parts(&d);
    let _ = fs::remove_dir_all(&d);
    let _ = fs::sync();
    let after = fs::statfs("/data").unwrap().avail_bytes();
    println!(
        "  full disk: {} MiB of zeros into {} MiB free: refused, {} KiB free after",
        mib,
        before >> 20,
        after / 1024
    );
    check!(
        after + (1 << 20) >= before,
        "space not back: {} < {}",
        after,
        before
    );
}

fn throughput() {
    let data = text_data(4 << 20, 11);
    for level in [1u32, 6, 9] {
        let l = Level::new(level).unwrap();
        let t = Instant::now();
        let z = gzip::compress(&data, l);
        let c_us = (t.elapsed().as_micros() as u64).max(1);
        let t = Instant::now();
        let back = gzip::decompress(&z, data.len()).unwrap();
        let d_us = (t.elapsed().as_micros() as u64).max(1);
        check!(back == data);
        println!(
            "  flate: {} KiB text, level {}: {} KiB ({} %), deflate {} MB/s, inflate {} MB/s",
            data.len() / 1024,
            level,
            z.len() / 1024,
            z.len() * 100 / data.len(),
            data.len() as u64 / c_us,
            data.len() as u64 / d_us
        );
    }
}
