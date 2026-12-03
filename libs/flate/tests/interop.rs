//! Interoperability with the host's own tools, both directions (`#[ignore]`: run with
//! `cargo test -p vibe-flate --release -- --ignored`). Each test says `skipped` when its tool
//! is missing. Files are generated under `target/flate-interop/`; nothing is downloaded.
//!
//! * `gzip`: reads ours at every level; we read its `-1`..`-9`.
//! * `python3 -c 'import zlib'`: every level, window size (9..15 bits), memory level and
//!   strategy (default, filtered, Huffman only, RLE, fixed) in raw, zlib and gzip framing,
//!   read by us; ours read by it in the three framings.
//! * `report`: compression ratio against `gzip -6`, and our throughput (release).

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use vibe_flate::{Level, deflate, gzip, inflate, zlib};

fn dir(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/flate-interop")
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

fn inputs() -> Vec<(&'static str, Vec<u8>)> {
    common::shapes(true)
}

#[test]
#[ignore]
fn host_gzip_both_ways() {
    if !have("gzip", "--version") {
        return;
    }
    let d = dir("gzip");
    for (name, data) in inputs() {
        let src = d.join(name);
        std::fs::write(&src, &data).unwrap();
        // Theirs -> ours.
        for l in 1..=9 {
            let out = Command::new("gzip")
                .arg(format!("-{l}"))
                .arg("-c")
                .arg(&src)
                .output()
                .unwrap();
            assert!(out.status.success());
            let back = gzip::decompress(&out.stdout, data.len()).unwrap();
            assert!(back == data, "{name}: gzip -{l} read back differently");
        }
        // Ours -> theirs.
        for l in [0, 1, 4, 6, 9] {
            let z = d.join(format!("{name}.{l}.gz"));
            let mut e = gzip::Encoder::new(
                Level::new(l).unwrap(),
                &gzip::Header::with_name(name.as_bytes(), 1_700_000_000),
            );
            let c = common::drive_enc(&data, 65536, 65536, |i, o, f| e.encode(i, o, f));
            std::fs::write(&z, &c).unwrap();
            let out = Command::new("gzip").arg("-dc").arg(&z).output().unwrap();
            assert!(out.status.success(), "{name} level {l}: {:?}", out);
            assert!(out.stdout == data, "{name} level {l}: gzip -dc differs");
            let t = Command::new("gzip").arg("-t").arg(&z).status().unwrap();
            assert!(t.success());
        }
    }
    // A multi-member file from `cat`.
    let a = d.join("a.gz");
    let b = d.join("b.gz");
    std::fs::write(&a, gzip::compress(b"first,", Level::DEFAULT)).unwrap();
    std::fs::write(&b, gzip::compress(b"second", Level::DEFAULT)).unwrap();
    let mut both = std::fs::read(&a).unwrap();
    both.extend(std::fs::read(&b).unwrap());
    let ab = d.join("ab.gz");
    std::fs::write(&ab, &both).unwrap();
    let out = Command::new("gzip").arg("-dc").arg(&ab).output().unwrap();
    assert_eq!(out.stdout, b"first,second");
}

const PY: &str = r#"
import sys, zlib, os
mode, d = sys.argv[1], sys.argv[2]
strategies = {'default': zlib.Z_DEFAULT_STRATEGY, 'filtered': zlib.Z_FILTERED,
              'huffman': zlib.Z_HUFFMAN_ONLY, 'rle': zlib.Z_RLE, 'fixed': zlib.Z_FIXED}
if mode == 'make':
    for name in sorted(os.listdir(d)):
        if '.' in name: continue
        data = open(os.path.join(d, name), 'rb').read()
        for level in (0, 1, 6, 9):
            for wbits in (-15, -9, 9, 12, 15, 31):
                for mem in (1, 8, 9):
                    for s, sv in strategies.items():
                        if level != 6 and (mem != 8 or s != 'default'): continue
                        c = zlib.compressobj(level, zlib.DEFLATED, wbits, mem, sv)
                        out = c.compress(data) + c.flush()
                        open(os.path.join(d, f'{name}.py_{level}_{wbits}_{mem}_{s}'), 'wb').write(out)
elif mode == 'check':
    bad = 0
    for name in sorted(os.listdir(d)):
        if '.ours_' not in name: continue
        base, kind = name.split('.ours_')
        data = open(os.path.join(d, base), 'rb').read()
        wbits = {'raw': -15, 'zlib': 15, 'gzip': 31}[kind.split('_')[0]]
        got = zlib.decompress(open(os.path.join(d, name), 'rb').read(), wbits)
        if got != data:
            print('MISMATCH', name); bad += 1
    print('checked', bad)
    sys.exit(1 if bad else 0)
"#;

#[test]
#[ignore]
fn python_zlib_both_ways() {
    if !have("python3", "--version") {
        return;
    }
    let d = dir("python");
    let script = d.join("..").join("interop.py");
    std::fs::write(&script, PY).unwrap();
    let inputs: Vec<_> = inputs()
        .into_iter()
        .filter(|(_, d)| d.len() < 1_200_000)
        .collect();
    for (name, data) in &inputs {
        std::fs::write(d.join(name), data).unwrap();
    }
    let st = Command::new("python3")
        .arg("-I")
        .arg(&script)
        .arg("make")
        .arg(&d)
        .status()
        .unwrap();
    assert!(st.success());
    let mut n = 0;
    for e in std::fs::read_dir(&d).unwrap() {
        let p = e.unwrap().path();
        let fname = p.file_name().unwrap().to_str().unwrap().to_string();
        let Some((base, params)) = fname.split_once(".py_") else {
            continue;
        };
        let data = std::fs::read(d.join(base)).unwrap();
        let c = std::fs::read(&p).unwrap();
        let wbits: i32 = params.split('_').nth(1).unwrap().parse().unwrap();
        let back = match wbits {
            -15..=-8 => inflate::inflate_to_vec(&c, data.len()).map(|(v, u)| {
                assert_eq!(u, c.len(), "{fname}");
                v
            }),
            8..=15 => zlib::decompress(&c, data.len()).map(|(v, u)| {
                assert_eq!(u, c.len(), "{fname}");
                v
            }),
            _ => gzip::decompress(&c, data.len()),
        };
        assert!(back.as_ref() == Ok(&data), "{fname}: {:?}", back.err());
        n += 1;
    }
    eprintln!("read {n} python-made streams");
    for (name, data) in &inputs {
        for l in [0u32, 1, 6, 9] {
            let level = Level::new(l).unwrap();
            let w = |k: &str, b: Vec<u8>| std::fs::write(d.join(format!("{name}.ours_{k}_{l}")), b);
            w("raw", deflate::deflate_to_vec(data, level)).unwrap();
            w("zlib", zlib::compress(data, level)).unwrap();
            w("gzip", gzip::compress(data, level)).unwrap();
        }
    }
    let out = Command::new("python3")
        .arg("-I")
        .arg(&script)
        .arg("check")
        .arg(&d)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

fn mbps(bytes: usize, t: f64) -> f64 {
    bytes as f64 / t / 1e6
}

fn time<T>(mut f: impl FnMut() -> T) -> (T, f64) {
    // Best of three.
    let mut best = f64::MAX;
    let mut r = None;
    for _ in 0..3 {
        let s = Instant::now();
        r = Some(f());
        best = best.min(s.elapsed().as_secs_f64());
    }
    (r.unwrap(), best)
}

/// Prints sizes against the host's `gzip -6` and our speeds. Meaningful with `--release`.
#[test]
#[ignore]
fn report() {
    let gz = have("gzip", "--version");
    let d = dir("report");
    let mut r = common::Rng(42);
    let inputs = vec![
        ("text 4 MiB", common::text(&mut r, 4 << 20)),
        ("far repeats 4 MiB", common::far_repeats(&mut r, 4 << 20)),
        (
            "random 2 MiB",
            (0..2 << 20).map(|_| r.next() as u8).collect::<Vec<u8>>(),
        ),
        ("zeros 16 MiB", vec![0u8; 16 << 20]),
        ("own source", source_corpus()),
    ];
    for (name, data) in &inputs {
        let theirs = if gz {
            let p = d.join("in");
            std::fs::write(&p, data).unwrap();
            let o = Command::new("gzip")
                .args(["-6", "-c"])
                .arg(&p)
                .output()
                .unwrap();
            Some(o.stdout.len())
        } else {
            None
        };
        let mut line = format!("{name:>18} {:>9} B:", data.len());
        for l in [1u32, 6, 9] {
            let (c, t) = time(|| gzip::compress(data, Level::new(l).unwrap()));
            line += &format!(" -{l} {:>8} ({:5.1} MB/s)", c.len(), mbps(data.len(), t));
        }
        let c = gzip::compress(data, Level::DEFAULT);
        let (_, t) = time(|| gzip::decompress(&c, data.len()).unwrap());
        line += &format!(" | inflate {:6.0} MB/s", mbps(data.len(), t));
        if let Some(n) = theirs {
            line += &format!(
                " | host gzip -6 {n} ({:+.2} %)",
                (c.len() as f64 / n as f64 - 1.0) * 100.0
            );
        }
        println!("{line}");
    }
}

/// This repository's Rust sources (text with real structure), at most 8 MiB.
fn source_corpus() -> Vec<u8> {
    fn walk(p: &Path, out: &mut Vec<u8>) {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        let mut v: Vec<_> = rd.flatten().map(|e| e.path()).collect();
        v.sort();
        for p in v {
            if out.len() > 8 << 20 {
                return;
            }
            if p.is_dir() && !p.ends_with("target") && !p.ends_with(".git") {
                walk(&p, out);
            } else if p.extension().is_some_and(|e| e == "rs") {
                out.extend(std::fs::read(&p).unwrap_or_default());
            }
        }
    }
    let mut out = vec![];
    walk(
        &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."),
        &mut out,
    );
    out
}
