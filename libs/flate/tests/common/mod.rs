//! Shared test helpers: deterministic data generators and chunked drivers.
#![allow(dead_code)]

use vibe_flate::{Error, Progress};

/// xorshift64*: deterministic, seedable.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Named inputs of many shapes.
pub fn shapes(big: bool) -> Vec<(&'static str, Vec<u8>)> {
    let mut r = Rng(0x1234_5678_9abc_def1);
    let mut v: Vec<(&'static str, Vec<u8>)> = vec![
        ("empty", vec![]),
        ("one", vec![b'x']),
        ("two", vec![0, 255]),
        ("zeros-300", vec![0; 300]),
        ("run-70000", vec![b'a'; 70_000]),
        ("random-5000", (0..5000).map(|_| r.next() as u8).collect()),
        ("text-20k", text(&mut r, 20_000)),
        (
            "pattern-period-3",
            (0..40_000u32).map(|i| (i % 3) as u8).collect(),
        ),
        (
            "counter-u32",
            (0..10_000u32).flat_map(|i| i.to_le_bytes()).collect(),
        ),
        ("repeat-far", far_repeats(&mut r, 100_000)),
        (
            "low-entropy",
            (0..50_000).map(|_| (r.below(4) * 60) as u8).collect(),
        ),
        ("stored-then-text", {
            let mut d: Vec<u8> = (0..70_000).map(|_| r.next() as u8).collect();
            d.extend(text(&mut r, 30_000));
            d
        }),
    ];
    if big {
        v.push(("text-1.5M", text(&mut r, 1_500_000)));
        v.push((
            "random-1.1M",
            (0..1_100_000).map(|_| r.next() as u8).collect(),
        ));
        v.push(("zeros-3M", vec![0; 3_000_000]));
    }
    v
}

const WORDS: &[&str] = &[
    "the",
    "of",
    "and",
    "to",
    "in",
    "a",
    "is",
    "that",
    "for",
    "it",
    "as",
    "was",
    "with",
    "be",
    "by",
    "on",
    "not",
    "he",
    "this",
    "are",
    "or",
    "his",
    "from",
    "at",
    "which",
    "but",
    "have",
    "an",
    "had",
    "they",
    "you",
    "were",
    "their",
    "one",
    "all",
    "we",
    "can",
    "her",
    "has",
    "there",
    "been",
    "if",
    "more",
    "when",
    "will",
    "would",
    "who",
    "so",
    "no",
    "kernel",
    "scheduler",
    "compositor",
    "filesystem",
    "deflate",
    "window",
    "match",
    "literal",
    "fn",
    "let",
    "mut",
    "impl",
    "struct",
    "return",
    "Result<(), Error>",
    "{",
    "}",
    "(",
    ");",
];

/// Text-like bytes: words, punctuation, line breaks, some numbers.
pub fn text(r: &mut Rng, n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n + 32);
    while out.len() < n {
        let w = WORDS[r.below(WORDS.len() as u64) as usize];
        out.extend_from_slice(w.as_bytes());
        match r.below(16) {
            0 => out.extend_from_slice(b".\n"),
            1 => out.extend_from_slice(b", "),
            2 => out.extend_from_slice(format!(" {} ", r.below(100_000)).as_bytes()),
            3 => out.extend_from_slice(b"\n    "),
            _ => out.push(b' '),
        }
    }
    out.truncate(n);
    out
}

/// Random blocks that recur at long distances (exercises the whole window).
pub fn far_repeats(r: &mut Rng, n: usize) -> Vec<u8> {
    let blocks: Vec<Vec<u8>> = (0..8)
        .map(|_| (0..1000).map(|_| r.next() as u8).collect())
        .collect();
    let mut out = Vec::new();
    while out.len() < n {
        let b = &blocks[r.below(8) as usize];
        let s = r.below(500) as usize;
        out.extend_from_slice(&b[s..s + 200 + r.below(300) as usize]);
        if r.below(3) == 0 {
            out.push(r.next() as u8);
        }
    }
    out.truncate(n);
    out
}

/// Drives a decoder: input revealed `in_chunk` bytes at a time, output in `out_chunk`-byte
/// buffers; the output so far and the input consumed; stops at `done` (when `stop_at_done`)
/// or when no progress is possible with all input shown.
pub fn drive(
    data: &[u8],
    in_chunk: usize,
    out_chunk: usize,
    stop_at_done: bool,
    mut step: impl FnMut(&[u8], &mut [u8]) -> Result<Progress, Error>,
) -> Result<(Vec<u8>, usize), Error> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; out_chunk];
    let mut pos = 0;
    let mut fed = data.len().min(in_chunk);
    loop {
        let p = step(&data[pos..fed], &mut buf)?;
        assert!(p.consumed <= fed - pos && p.produced <= out_chunk);
        pos += p.consumed;
        out.extend_from_slice(&buf[..p.produced]);
        if p.done && stop_at_done {
            return Ok((out, pos));
        }
        if p.consumed == 0 && p.produced == 0 {
            if fed == data.len() {
                return Ok((out, pos));
            }
            fed = data.len().min(fed + in_chunk);
        } else if pos == fed && fed < data.len() {
            fed = data.len().min(fed + in_chunk);
        }
        if out.len() > 64 << 20 {
            panic!("runaway output");
        }
    }
}

/// Drives an encoder the same way (`finish` once all input is shown).
pub fn drive_enc(
    data: &[u8],
    in_chunk: usize,
    out_chunk: usize,
    mut step: impl FnMut(&[u8], &mut [u8], bool) -> Result<Progress, Error>,
) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = vec![0u8; out_chunk];
    let mut pos = 0;
    let mut fed = data.len().min(in_chunk);
    loop {
        let fin = fed == data.len();
        let p = step(&data[pos..fed], &mut buf, fin).unwrap();
        pos += p.consumed;
        out.extend_from_slice(&buf[..p.produced]);
        if p.done {
            assert_eq!(pos, data.len());
            return out;
        }
        if pos == fed && fed < data.len() {
            fed = data.len().min(fed + in_chunk);
        } else if p.consumed == 0 && p.produced == 0 {
            panic!("encoder made no progress");
        }
    }
}
