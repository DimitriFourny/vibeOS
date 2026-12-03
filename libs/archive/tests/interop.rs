//! Interoperability with the host's archivers, both directions (`#[ignore]`: run with
//! `cargo test -p vibe-archive --release -- --ignored`). Each test says `skipped` when its tool
//! is missing. Files are generated under `target/archive-interop/`; nothing is downloaded.
//!
//! * `tar` (bsdtar or GNU tar): its ustar, pax and GNU archives (long names, long link
//!   names, UTF-8, empty and larger files, gzip-compressed) read by us; ours (ustar, and pax for
//!   names past 255 bytes) listed and extracted by it.
//! * `zip` (Info-ZIP): stored, deflated and forced zip64 archives read by us (sizes, CRCs,
//!   names, directories, times).
//! * `python3 -I` (`zipfile`): zip64 archives of small files (`force_zip64`), UTF-8 names.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use vibe_archive::path::sanitize;
use vibe_archive::tar::{self, BLOCK, Event, Kind, WriteKind};
use vibe_archive::zip::{self, Entries};
use vibe_flate::crc32::crc32;
use vibe_flate::{gzip, inflate};

fn dir(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/archive-interop")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn have(tool: &str, arg: &str) -> bool {
    let ok = Command::new(tool)
        .arg(arg)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !ok {
        eprintln!("{tool} not installed: skipped");
    }
    ok
}

fn run(cmd: &mut Command) -> Vec<u8> {
    let o = cmd.output().unwrap();
    assert!(
        o.status.success(),
        "{cmd:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    o.stdout
}

/// A tree of files: relative name -> contents (`None`: a directory).
type Tree = BTreeMap<String, Option<Vec<u8>>>;

fn tree(long: bool) -> Tree {
    let mut t = Tree::new();
    let mut x = 7u32;
    let mut rnd = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    };
    t.insert("a.txt".into(), Some(b"hello\n".to_vec()));
    t.insert("empty".into(), Some(vec![]));
    t.insert("d".into(), None);
    t.insert("d/e".into(), None);
    t.insert("d/e/big.bin".into(), Some(rnd(300_000)));
    t.insert("d/ünïcødé €.txt".into(), Some("utf-8".into()));
    t.insert("d/exact512".into(), Some(rnd(512)));
    let n99 = "n".repeat(99);
    t.insert(format!("d/{n99}"), Some(b"99".to_vec()));
    if long {
        // Past ustar's 100-byte name (split into the prefix), and past 255 bytes (pax/GNU).
        t.insert(format!("d/{}", "p".repeat(90)), None);
        let mid = format!("d/{}/{}", "p".repeat(90), "q".repeat(90));
        t.insert(mid.clone(), None);
        t.insert(format!("{mid}/file"), Some(b"mid".to_vec()));
        let deep = format!("d/{}", "x".repeat(200));
        t.insert(deep.clone(), None);
        t.insert(format!("{deep}/{}", "y".repeat(150)), Some(rnd(1000)));
    }
    t
}

/// Compares trees by name, reporting names only (contents are large).
fn same(got: &Tree, want: &Tree, what: &str) {
    let mut diff = Vec::new();
    for k in got.keys().chain(want.keys()) {
        if got.get(k) != want.get(k) && !diff.contains(k) {
            let state = |t: &Tree| match t.get(k) {
                None => "absent".to_string(),
                Some(None) => "dir".to_string(),
                Some(Some(v)) => format!("{} bytes", v.len()),
            };
            diff.push(k.clone());
            eprintln!("{what}: {k:?}: got {}, want {}", state(got), state(want));
        }
    }
    assert!(diff.is_empty(), "{what}: {} names differ", diff.len());
}

fn write_tree(root: &Path, t: &Tree) {
    for (name, data) in t {
        let p = root.join(name);
        match data {
            None => std::fs::create_dir_all(&p).unwrap(),
            Some(d) => {
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, d).unwrap();
            }
        }
    }
}

fn read_tree(root: &Path) -> Tree {
    fn walk(root: &Path, p: &Path, t: &mut Tree) {
        for e in std::fs::read_dir(p).unwrap() {
            let e = e.unwrap();
            let rel = e
                .path()
                .strip_prefix(root)
                .unwrap()
                .to_str()
                .unwrap()
                .to_string();
            if e.file_type().unwrap().is_dir() {
                t.insert(rel, None);
                walk(root, &e.path(), t);
            } else {
                t.insert(rel, Some(std::fs::read(e.path()).unwrap()));
            }
        }
    }
    let mut t = Tree::new();
    walk(root, root, &mut t);
    t
}

/// Our reader over a whole archive: names sanitized; links as `link:TARGET` contents.
fn read_tar(data: &[u8]) -> Tree {
    let mut r = tar::Reader::new();
    let mut t = Tree::new();
    let mut cur: Option<String> = None;
    assert_eq!(data.len() % BLOCK, 0, "archive not in whole blocks");
    for b in data.chunks(BLOCK) {
        match r.block(b.try_into().unwrap()).unwrap() {
            Event::Entry(e) => {
                let name = match sanitize(&e.name) {
                    Ok(n) => n,
                    Err(_) => {
                        cur = None;
                        continue; // "./"
                    }
                };
                match e.kind {
                    Kind::Dir => {
                        t.insert(name, None);
                        cur = None;
                    }
                    Kind::File => {
                        t.insert(name.clone(), Some(vec![]));
                        cur = Some(name);
                    }
                    Kind::Link(_) => {
                        let mut v = b"link:".to_vec();
                        v.extend_from_slice(&e.link);
                        t.insert(name, Some(v));
                        cur = None;
                    }
                    k => panic!("unexpected {k:?}"),
                }
            }
            Event::Data(n) => {
                let name = cur.as_ref().expect("data without a file");
                t.get_mut(name)
                    .unwrap()
                    .as_mut()
                    .unwrap()
                    .extend_from_slice(&b[..n]);
            }
            Event::Skip | Event::End => {}
        }
    }
    r.finish().unwrap();
    assert!(r.ended());
    t
}

fn write_tar(t: &Tree) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, data) in t {
        match data {
            None => tar::write_header(name, WriteKind::Dir, 1_700_000_000, &mut out).unwrap(),
            Some(d) => {
                tar::write_header(
                    name,
                    WriteKind::File(d.len() as u64),
                    1_700_000_000,
                    &mut out,
                )
                .unwrap();
                out.extend_from_slice(d);
                out.resize(out.len() + tar::padding(d.len() as u64), 0);
            }
        }
    }
    out.extend_from_slice(&tar::END);
    out
}

/// The host's tar: `tar` (bsdtar on macOS and the BSDs, GNU tar on Linux).
fn host_tar() -> Option<(&'static str, bool)> {
    for tool in ["bsdtar", "tar"] {
        if let Ok(o) = Command::new(tool).arg("--version").output()
            && o.status.success()
        {
            let bsd = String::from_utf8_lossy(&o.stdout).contains("bsdtar");
            return Some((tool, bsd));
        }
    }
    eprintln!("tar not installed: skipped");
    None
}

#[test]
#[ignore]
fn host_tar_to_ours() {
    let Some((tool, bsd)) = host_tar() else {
        return;
    };
    let d = dir("tar-theirs");
    let formats: &[(&str, bool)] = if bsd {
        &[("ustar", false), ("pax", true), ("gnutar", true)]
    } else {
        &[("ustar", false), ("posix", true), ("gnu", true)]
    };
    for &(fmt, long) in formats {
        let t = tree(long);
        let src = d.join(format!("src-{fmt}"));
        write_tree(&src, &t);
        let a = d.join(format!("{fmt}.tar"));
        run(Command::new(tool)
            .env("COPYFILE_DISABLE", "1")
            .arg("--format")
            .arg(fmt)
            .arg("-cf")
            .arg(&a)
            .arg("-C")
            .arg(&src)
            .arg("."));
        let got = read_tar(&std::fs::read(&a).unwrap());
        same(&got, &t, fmt);
        // gzip-compressed by the host tool, decoded by us.
        let z = d.join(format!("{fmt}.tgz"));
        run(Command::new(tool)
            .env("COPYFILE_DISABLE", "1")
            .arg("--format")
            .arg(fmt)
            .arg("-czf")
            .arg(&z)
            .arg("-C")
            .arg(&src)
            .arg("."));
        let raw = gzip::decompress(&std::fs::read(&z).unwrap(), 64 << 20).unwrap();
        same(&read_tar(&raw), &t, &format!("{fmt} gzip"));
        eprintln!("{tool} --format {fmt}: {} entries read", t.len());
    }
    // Long link targets (GNU `K` / pax `linkpath`) and plain symlinks.
    if cfg!(unix) {
        let src = d.join("links");
        std::fs::create_dir_all(&src).unwrap();
        let target = "t".repeat(150);
        std::os::unix::fs::symlink(&target, src.join("long-link")).unwrap();
        std::os::unix::fs::symlink("short", src.join("short-link")).unwrap();
        for fmt in if bsd {
            ["pax", "gnutar"]
        } else {
            ["posix", "gnu"]
        } {
            let a = d.join(format!("links-{fmt}.tar"));
            run(Command::new(tool)
                .env("COPYFILE_DISABLE", "1")
                .arg("--format")
                .arg(fmt)
                .arg("-cf")
                .arg(&a)
                .arg("-C")
                .arg(&src)
                .arg("."));
            let got = read_tar(&std::fs::read(&a).unwrap());
            assert_eq!(
                got.get("long-link").unwrap().as_deref(),
                Some(format!("link:{target}").as_bytes()),
                "{fmt}"
            );
            assert_eq!(
                got.get("short-link").unwrap().as_deref(),
                Some(&b"link:short"[..])
            );
        }
    }
}

#[test]
#[ignore]
fn ours_to_host_tar() {
    let Some((tool, _)) = host_tar() else {
        return;
    };
    let d = dir("tar-ours");
    let t = tree(true);
    let a = d.join("ours.tar");
    std::fs::write(&a, write_tar(&t)).unwrap();
    let list = String::from_utf8(run(Command::new(tool).arg("-tf").arg(&a))).unwrap();
    assert_eq!(list.lines().count(), t.len(), "{list}");
    let out = d.join("out");
    std::fs::create_dir_all(&out).unwrap();
    run(Command::new(tool).arg("-xf").arg(&a).arg("-C").arg(&out));
    same(&read_tree(&out), &t, "extracted by the host");
    // The time we wrote.
    let m = std::fs::metadata(out.join("a.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(
        m.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
        1_700_000_000
    );
    // gzip-compressed by us.
    let z = d.join("ours.tgz");
    std::fs::write(
        &z,
        gzip::compress(&write_tar(&t), vibe_flate::Level::DEFAULT),
    )
    .unwrap();
    let out2 = d.join("out2");
    std::fs::create_dir_all(&out2).unwrap();
    run(Command::new(tool).arg("-xzf").arg(&z).arg("-C").arg(&out2));
    same(&read_tree(&out2), &t, "tgz extracted by the host");
    eprintln!("{tool}: listed and extracted {} entries of ours", t.len());
}

/// Our zip reader over a whole file: names -> contents (directories `None`), each file's data
/// inflated and its CRC checked.
fn read_zip(data: &[u8]) -> Tree {
    let tail = &data[data.len().saturating_sub(zip::TAIL)..];
    let mut d = zip::find_directory(tail, data.len() as u64).unwrap();
    if let Some(at) = d.zip64_record {
        d = zip::parse_zip64_record(&data[at as usize..], at).unwrap();
    }
    let cd = &data[d.offset as usize..(d.offset + d.size) as usize];
    let mut t = Tree::new();
    for e in Entries::new(cd, d.entries) {
        let e = e.unwrap();
        assert!(!e.encrypted());
        let name = sanitize(e.name_text().unwrap().as_bytes()).unwrap();
        if e.is_dir() {
            t.insert(name, None);
            continue;
        }
        let o = e.offset as usize;
        let start = zip::local_data_start(&data[o..], e.offset).unwrap() as usize;
        let body = &data[start..start + e.compressed as usize];
        let v = match e.method {
            zip::METHOD_STORED => body.to_vec(),
            zip::METHOD_DEFLATED => inflate::inflate_to_vec(body, 64 << 20).unwrap().0,
            m => panic!("method {m}"),
        };
        assert_eq!(v.len() as u64, e.size, "{name}");
        assert_eq!(crc32(&v), e.crc, "{name}");
        assert!(e.mtime().is_some(), "{name}");
        t.insert(name, Some(v));
    }
    t
}

#[test]
#[ignore]
fn host_zip_to_ours() {
    if !have("zip", "-v") {
        return;
    }
    let d = dir("zip");
    let t = tree(true);
    let src = d.join("src");
    write_tree(&src, &t);
    for (case, flags) in [
        ("deflated", &["-r", "-9"][..]),
        ("stored", &["-r", "-0"]),
        ("zip64", &["-r", "-fz"]),
    ] {
        let a = d.join(format!("{case}.zip"));
        run(Command::new("zip")
            .arg("-q")
            .args(flags)
            .arg(&a)
            .arg(".")
            .current_dir(&src));
        let data = std::fs::read(&a).unwrap();
        let got = read_zip(&data);
        same(&got, &t, case);
        eprintln!("zip {case}: {} entries read", t.len());
    }
}

#[test]
#[ignore]
fn python_zip64_to_ours() {
    if !have("python3", "--version") {
        return;
    }
    let d = dir("pyzip");
    let a = d.join("py64.zip");
    let script = r#"
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w", zipfile.ZIP_DEFLATED) as z:
    for i in range(40):
        with z.open("f%02d/ünï-%d.txt" % (i, i), "w", force_zip64=True) as f:
            f.write(("line %d\n" % i).encode() * (i * 50))
    z.writestr("stored.bin", bytes(range(256)) * 10, compress_type=zipfile.ZIP_STORED)
"#;
    run(Command::new("python3")
        .arg("-I")
        .arg("-c")
        .arg(script)
        .arg(&a));
    let got = read_zip(&std::fs::read(&a).unwrap());
    assert_eq!(got.len(), 41);
    for i in 0..40 {
        let want = format!("line {i}\n").repeat(i * 50);
        assert_eq!(
            got[&format!("f{i:02}/ünï-{i}.txt")].as_deref(),
            Some(want.as_bytes())
        );
    }
    let stored: Vec<u8> = (0..10).flat_map(|_| 0..=255u8).collect();
    assert_eq!(got["stored.bin"].as_deref(), Some(&stored[..]));
    eprintln!("python3 zipfile zip64: {} entries read", got.len());
}
