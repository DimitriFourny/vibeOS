//! Round trips over generated data of many shapes, every level, many chunkings; and the
//! mutation test: corrupted streams give an error or (for the checked containers) the
//! original data, never a panic or unbounded output.

mod common;

use common::{Rng, drive, drive_enc, shapes};
use vibe_flate::{Deflater, Error, Inflater, Level, deflate, gzip, inflate, zlib};

fn levels() -> impl Iterator<Item = Level> {
    (0..=9).map(|l| Level::new(l).unwrap())
}

#[test]
fn every_level_every_shape() {
    for (name, data) in shapes(false) {
        let mut sizes = vec![];
        for level in levels() {
            let c = deflate::deflate_to_vec(&data, level);
            let (back, used) = inflate::inflate_to_vec(&c, data.len()).unwrap();
            assert!(back == data, "{name} level {}", level.get());
            assert_eq!(used, c.len());
            sizes.push(c.len());
        }
        // Stored output is bounded; compressed never much larger than stored.
        let stored = sizes[0];
        assert!(
            stored <= data.len() + 5 * (data.len() / 16384 + 1) + 5,
            "{name}"
        );
        for (l, &s) in sizes.iter().enumerate() {
            assert!(s <= stored + 8, "{name}: level {l} {s} > stored {stored}");
        }
    }
}

#[test]
fn chunkings() {
    let chunks = [1usize, 2, 3, 7, 64, 4096, usize::MAX];
    for (name, data) in shapes(false) {
        if data.len() > 40_000 {
            continue;
        }
        for level in [Level::new(1).unwrap(), Level::DEFAULT, Level::BEST] {
            let whole = deflate::deflate_to_vec(&data, level);
            for &ic in &chunks {
                for oc in [1usize, 5, 300] {
                    // The encoder's output does not depend on how input/output are cut.
                    let mut d = Deflater::new(level);
                    let c = drive_enc(&data, ic, oc, |i, o, f| d.deflate(i, o, f));
                    assert!(c == whole, "{name} level {} enc {ic}/{oc}", level.get());
                    let mut inf = Inflater::new();
                    let (back, used) = drive(&c, ic, oc, true, |i, o| inf.inflate(i, o)).unwrap();
                    assert!(back == data, "{name} level {} dec {ic}/{oc}", level.get());
                    assert_eq!(used, c.len());
                    assert!(inf.is_done());
                }
            }
        }
    }
}

#[test]
fn big_inputs() {
    for (name, data) in shapes(true)
        .into_iter()
        .filter(|(_, d)| d.len() >= 1_000_000)
    {
        for level in [Level::NONE, Level::FAST, Level::DEFAULT, Level::BEST] {
            let mut e = gzip::Encoder::new(level, &gzip::Header::default());
            let c = drive_enc(&data, 100_003, 65536, |i, o, f| e.encode(i, o, f));
            let mut d = gzip::Decoder::new();
            let (back, _) = drive(&c, 8191, 4096, false, |i, o| d.decode(i, o)).unwrap();
            d.finish().unwrap();
            assert!(back == data, "{name} level {}", level.get());
            if name.starts_with("zeros") && level.get() > 0 {
                assert!(
                    c.len() * 200 < data.len(),
                    "{name} level {}: {}",
                    level.get(),
                    c.len()
                );
            }
        }
    }
}

#[test]
fn containers_round_trip() {
    for (name, data) in shapes(false) {
        let g = gzip::compress(&data, Level::DEFAULT);
        assert_eq!(gzip::decompress(&g, data.len()).unwrap(), data, "{name}");
        if !data.is_empty() {
            assert_eq!(gzip::decompress(&g, data.len() - 1), Err(Error::TooLarge));
        }
        let z = zlib::compress(&data, Level::new(3).unwrap());
        assert_eq!(
            zlib::decompress(&z, data.len()).unwrap(),
            (data.clone(), z.len()),
            "{name}"
        );
        let mut d = zlib::Decoder::new();
        let (back, _) = drive(&z, 1, 1, true, |i, o| d.decode(i, o)).unwrap();
        d.finish().unwrap();
        assert_eq!(back, data);
    }
}

#[test]
fn reset_reuses_coders() {
    let mut e = Deflater::new(Level::DEFAULT);
    let mut d = Inflater::new();
    let mut r = Rng(9);
    for n in [10_000, 0, 77_777, 1] {
        let data = common::text(&mut r, n);
        let c = drive_enc(&data, 1000, 1000, |i, o, f| e.deflate(i, o, f));
        assert_eq!(c, deflate::deflate_to_vec(&data, Level::DEFAULT));
        let (back, _) = drive(&c, 999, 999, true, |i, o| d.inflate(i, o)).unwrap();
        assert_eq!(back, data);
        e.reset();
        d.reset();
    }
}

/// One corruption of `s`, chosen by `r`.
fn mutate(r: &mut Rng, s: &[u8]) -> Vec<u8> {
    let mut m = s.to_vec();
    if m.is_empty() {
        return vec![r.next() as u8];
    }
    let rounds = 1 + r.below(3);
    for _ in 0..rounds {
        let i = r.below(m.len() as u64) as usize;
        match r.below(6) {
            0 | 1 => m[i] ^= 1 << r.below(8),
            2 => m[i] = r.next() as u8,
            3 => m.truncate(i),
            4 => {
                m.insert(i, r.next() as u8);
            }
            _ => {
                m.remove(i);
            }
        }
        if m.is_empty() {
            break;
        }
    }
    m
}

fn mutation_run(iterations: u64, seed: u64) {
    let mut r = Rng(seed);
    let inputs: Vec<Vec<u8>> = vec![
        b"".to_vec(),
        b"a".to_vec(),
        common::text(&mut r, 3000),
        common::far_repeats(&mut r, 6000),
        (0..2000).map(|_| r.next() as u8).collect(),
        vec![7; 5000],
    ];
    let mut streams = vec![];
    for d in &inputs {
        for level in [Level::NONE, Level::FAST, Level::DEFAULT, Level::BEST] {
            streams.push((d.clone(), gzip::compress(d, level)));
        }
    }
    let (mut errors, mut same) = (0u64, 0u64);
    for it in 0..iterations {
        let (orig, s) = &streams[(it % streams.len() as u64) as usize];
        let m = mutate(&mut r, s);
        // gzip: an error, or exactly the original (the change hit a field the checks do
        // not cover, e.g. the time, or was undone by the trailer check passing).
        match gzip::decompress(&m, 1 << 20) {
            Err(_) => errors += 1,
            Ok(v) => {
                assert!(v == *orig, "mutation {it} decoded to different data");
                same += 1;
            }
        }
        // Raw DEFLATE body: any result but a panic, output bounded by the limit.
        let body = &m[10.min(m.len())..];
        let _ = inflate::inflate_to_vec(body, 1 << 20);
        // Streaming with tiny pieces must agree with one shot on the error/success.
        if it % 16 == 0 {
            let mut d = gzip::Decoder::new();
            let r2 = drive(
                &m,
                1 + (it % 7) as usize,
                1 + (it % 5) as usize,
                false,
                |i, o| d.decode(i, o),
            )
            .and_then(|(v, _)| d.finish().map(|_| v));
            assert_eq!(
                r2.is_ok(),
                gzip::decompress(&m, 1 << 20).is_ok(),
                "mutation {it}"
            );
        }
        // zlib.
        let z = zlib::compress(orig, Level::FAST);
        let mz = mutate(&mut r, &z);
        if let Ok((v, _)) = zlib::decompress(&mz, 1 << 20) {
            assert!(v == *orig, "zlib mutation {it}");
        }
    }
    assert!(errors > iterations / 2, "errors {errors} same {same}");
}

#[test]
fn mutations() {
    mutation_run(20_000, 0xdead_beef);
}

#[test]
#[ignore]
fn mutations_long() {
    mutation_run(2_000_000, 0x5eed_0001);
}

#[test]
fn random_garbage() {
    let mut r = Rng(77);
    for n in 0..3000u64 {
        let len = r.below(400) as usize;
        let g: Vec<u8> = (0..len).map(|_| r.next() as u8).collect();
        let _ = inflate::inflate_to_vec(&g, 1 << 20);
        // Valid-looking dynamic headers: block type 2 forced.
        let mut h = g.clone();
        if !h.is_empty() {
            h[0] = (h[0] & !6) | 4;
            let _ = inflate::inflate_to_vec(&h, 1 << 20);
        }
        let _ = gzip::decompress(&g, 1 << 16);
        let _ = n;
    }
}
