//! Deterministic mutation tests: valid tar and zip archives with bytes flipped, inserted,
//! removed or truncated. The readers must never panic, loop or read out of bounds, whatever
//! the input; 20 000 cases by default, 1 000 000 with `--ignored` (`mutations_long`).

use vibe_archive::path::sanitize;
use vibe_archive::tar::{self, BLOCK, Event, WriteKind};
use vibe_archive::zip::{self, Entries};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn sample_tar() -> Vec<u8> {
    let mut out = Vec::new();
    let long = format!("{}/{}", "a".repeat(120), "b".repeat(200));
    for (name, data) in [
        ("x.txt", &b"hello world"[..]),
        (long.as_str(), &[7u8; 700][..]),
        ("d/e/f", &b""[..]),
    ] {
        tar::write_header(name, WriteKind::File(data.len() as u64), 123, &mut out).unwrap();
        out.extend_from_slice(data);
        out.resize(out.len() + tar::padding(data.len() as u64), 0);
    }
    tar::write_header("dir", WriteKind::Dir, 0, &mut out).unwrap();
    out.extend_from_slice(&tar::END);
    out
}

/// A small zip by hand: a deflated-looking entry, a stored one, a directory, a zip64 extra
/// and a UT time extra.
fn sample_zip() -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    // (name, data, method, extra field)
    type Sample<'a> = (&'a [u8], &'a [u8], u16, &'a [u8]);
    let entries: [Sample; 3] = [
        (b"a.txt", b"stored data", 0, b""),
        (
            b"dir/",
            b"",
            0,
            &[0x55, 0x54, 5, 0, 1, 0x10, 0x20, 0x30, 0x40],
        ),
        (
            b"z64",
            b"\x03\x00",
            8,
            &[1, 0, 16, 0, 2, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0],
        ),
    ];
    for (name, data, method, extra) in entries {
        let off = out.len() as u32;
        let z64 = !extra.is_empty() && extra[0] == 1;
        let size = if z64 { u32::MAX } else { data.len() as u32 };
        let mut common = Vec::new();
        common.extend_from_slice(&20u16.to_le_bytes());
        common.extend_from_slice(&0u16.to_le_bytes());
        common.extend_from_slice(&method.to_le_bytes());
        common.extend_from_slice(&[0, 0, 0x21, 0x58]);
        common.extend_from_slice(&0u32.to_le_bytes());
        common.extend_from_slice(&size.to_le_bytes());
        common.extend_from_slice(&size.to_le_bytes());
        common.extend_from_slice(&(name.len() as u16).to_le_bytes());
        common.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&common);
        out.extend_from_slice(name);
        out.extend_from_slice(extra);
        out.extend_from_slice(data);
        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&0x0314u16.to_le_bytes());
        cd.extend_from_slice(&common);
        cd.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        cd.extend_from_slice(&(0o100644u32 << 16).to_le_bytes());
        cd.extend_from_slice(&off.to_le_bytes());
        cd.extend_from_slice(name);
        cd.extend_from_slice(extra);
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&3u16.to_le_bytes());
    out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn mutate(rng: &mut Rng, base: &[u8]) -> Vec<u8> {
    let mut v = base.to_vec();
    for _ in 0..1 + rng.below(6) {
        match rng.below(6) {
            0..=2 if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] = rng.next() as u8;
            }
            3 => {
                let i = rng.below(v.len() + 1);
                v.insert(i, rng.next() as u8);
            }
            4 if !v.is_empty() => {
                let i = rng.below(v.len());
                v.remove(i);
            }
            _ => {
                let n = rng.below(v.len() + 1);
                v.truncate(n);
            }
        }
    }
    v
}

fn tar_survives(data: &[u8]) {
    let mut r = tar::Reader::new();
    for b in data.as_chunks::<BLOCK>().0 {
        match r.block(b) {
            Ok(Event::Entry(e)) => {
                let _ = sanitize(&e.name);
                let _ = vibe_archive::path::printable(&e.name, 100);
            }
            Ok(Event::Data(n)) => assert!(n <= BLOCK),
            Ok(_) => {}
            Err(_) => return,
        }
    }
    let _ = r.finish();
}

fn zip_survives(data: &[u8]) {
    let tail = &data[data.len().saturating_sub(zip::TAIL)..];
    let Ok(mut d) = zip::find_directory(tail, data.len() as u64) else {
        return;
    };
    if let Some(at) = d.zip64_record {
        let Some(rec) = data.get(at as usize..) else {
            return;
        };
        match zip::parse_zip64_record(rec, at) {
            Ok(x) => d = x,
            Err(_) => return,
        }
    }
    assert!(d.size <= zip::MAX_CENTRAL_DIRECTORY);
    assert!(d.offset + d.size <= data.len() as u64);
    let cd = &data[d.offset as usize..(d.offset + d.size) as usize];
    for e in Entries::new(cd, d.entries) {
        let Ok(e) = e else {
            return;
        };
        let _ = e.name_text();
        let _ = e.mtime();
        let _ = (e.is_dir(), e.is_special(), e.is_symlink());
        if let Some(local) = data.get(e.offset as usize..) {
            let _ = zip::local_data_start(local, e.offset);
        }
    }
}

fn mutations(n: u64) {
    let (t, z) = (sample_tar(), sample_zip());
    // The samples themselves are valid.
    zip_survives(&z);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..n {
        tar_survives(&mutate(&mut rng, &t));
        zip_survives(&mutate(&mut rng, &z));
    }
}

#[test]
fn mutations_short() {
    mutations(20_000);
}

#[test]
#[ignore]
fn mutations_long() {
    mutations(1_000_000);
}

#[test]
fn random_garbage() {
    let mut rng = Rng(42);
    for _ in 0..2000 {
        let n = rng.below(4096);
        let v: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        tar_survives(&v);
        zip_survives(&v);
        // An end record at the end of garbage.
        let mut w = v.clone();
        w.extend_from_slice(b"PK\x05\x06");
        w.extend((0..18).map(|_| rng.next() as u8));
        zip_survives(&w);
    }
}

#[test]
fn sample_zip_reads() {
    let z = sample_zip();
    let d = zip::find_directory(&z, z.len() as u64).unwrap();
    let cd = &z[d.offset as usize..(d.offset + d.size) as usize];
    let es: Vec<_> = Entries::new(cd, d.entries).map(|e| e.unwrap()).collect();
    assert_eq!(es.len(), 3);
    assert_eq!(es[0].name, b"a.txt");
    assert!(es[1].is_dir());
    assert_eq!(es[1].mtime(), Some(0x4030_2010));
    assert_eq!((es[2].size, es[2].compressed), (2, 2));
    assert_eq!(es[0].mtime(), Some(1_704_067_200));
}
