//! The paged byte ring against a simple model, and its behaviour when pages run out.

mod common;

use std::collections::VecDeque;

use common::Rng;
use vibe_net::ring::{PAGE, Ring};

/// Capacities around page edges.
const CAPS: [usize; 9] = [
    1,
    100,
    PAGE - 1,
    PAGE,
    PAGE + 1,
    2 * PAGE - 1,
    2 * PAGE + 1,
    3 * PAGE + 5,
    16 * PAGE,
];

fn byte(i: usize) -> u8 {
    (i * 131 + (i >> 8)) as u8
}

/// Pages a ring needs for `len` queued bytes from position `head` (plus `ahead`).
fn pages_spanned(cap: usize, head: usize, n: usize) -> usize {
    if n == 0 {
        return 0;
    }
    if n >= cap {
        return cap.div_ceil(PAGE);
    }
    (0..cap.div_ceil(PAGE))
        .filter(|&p| {
            let (a, plen) = (p * PAGE, PAGE.min(cap - p * PAGE));
            (a + cap - head) % cap < n || (head + cap - a) % cap < plen
        })
        .count()
}

/// Random pushes, pops, peeks, out-of-order writes and commits, checked byte for byte
/// against a model, and the pages held against what the data spans.
#[test]
fn ring_matches_a_model() {
    for (k, &cap) in CAPS.iter().enumerate() {
        let mut r = Rng(k as u64 * 977 + 3);
        let mut ring = Ring::new(cap);
        assert_eq!(ring.free(), 0, "no room before alloc");
        assert!(ring.alloc());
        let mut model: VecDeque<u8> = VecDeque::new();
        let mut head = 0usize; // model of the ring position of the front
        let mut next = 0usize; // stream position of the next byte pushed
        // Out-of-order data written past the tail: (offset, bytes).
        let mut ahead: Vec<(usize, Vec<u8>)> = Vec::new();
        for step in 0..4000 {
            let free = cap - model.len();
            match r.below(10) {
                0..=2 => {
                    // Push (out-of-order data, if any, is overwritten: it is not tracked
                    // by pushes, which only the send side uses).
                    ahead.clear();
                    ring.discard_ahead();
                    let n = r.below(free as u64 + 1) as usize;
                    let data: Vec<u8> = (next..next + n).map(byte).collect();
                    assert_eq!(ring.push(&data), n);
                    model.extend(&data);
                    next += n;
                }
                3..=4 => {
                    let n = r.below(model.len() as u64 + 1) as usize;
                    let mut out = vec![0u8; n];
                    assert_eq!(ring.pop(&mut out), n);
                    let want: Vec<u8> = model.drain(..n).collect();
                    assert_eq!(out, want, "cap {cap} step {step}: pop");
                    head = (head + n) % cap;
                }
                5 => {
                    let off = r.below(model.len() as u64 + 1) as usize;
                    let n = r.below((model.len() - off) as u64 + 2) as usize;
                    let mut out = vec![0u8; n];
                    let got = ring.peek_at(off, &mut out);
                    assert_eq!(got, n.min(model.len() - off));
                    let want: Vec<u8> = model.iter().skip(off).take(got).copied().collect();
                    assert_eq!(&out[..got], &want[..], "cap {cap} step {step}: peek");
                }
                6..=7 if free > 0 => {
                    // Out of order at an offset, then maybe the gap filled and committed.
                    let off = r.below(free as u64) as usize;
                    let n = r.below((free - off) as u64 + 1) as usize;
                    let data: Vec<u8> = (next + off..next + off + n).map(byte).collect();
                    assert!(ring.write_at(off, &data));
                    ahead.push((off, data));
                    if r.chance(500) {
                        // Fill the gap from 0 and commit everything contiguous.
                        let end = ahead.iter().map(|(o, d)| o + d.len()).max().unwrap();
                        let fill: Vec<u8> = (next..next + end).map(byte).collect();
                        assert!(ring.write_at(0, &fill));
                        ring.commit(end);
                        model.extend(&fill);
                        next += end;
                        ahead.clear();
                    }
                }
                8 => {
                    ring.discard_ahead();
                    ahead.clear();
                }
                _ => {
                    let n = r.below(model.len() as u64 + 1) as usize;
                    ring.consume(n);
                    model.drain(..n);
                    head = (head + n) % cap;
                }
            }
            assert_eq!(ring.len(), model.len());
            assert_eq!(ring.free(), cap - model.len());
            assert!(
                ring.pages_consistent(),
                "cap {cap} step {step}: page bookkeeping"
            );
            let ahead_end = ahead.iter().map(|(o, d)| o + d.len()).max().unwrap_or(0);
            let spanned = pages_spanned(cap, head, (model.len() + ahead_end).min(cap));
            assert!(
                ring.resident_bytes() <= spanned * PAGE,
                "cap {cap} step {step}: {} bytes held, data spans {spanned} pages",
                ring.resident_bytes()
            );
            if ahead.is_empty() {
                assert_eq!(
                    ring.resident_bytes(),
                    spanned * PAGE,
                    "cap {cap} step {step}"
                );
            }
        }
        // Drained: nothing held but the page table.
        let mut out = vec![0u8; model.len()];
        ring.pop(&mut out);
        ring.discard_ahead();
        assert_eq!(ring.resident_bytes(), 0);
        ring.free_storage();
        assert_eq!((ring.allocated_bytes(), ring.free()), (0, 0));
    }
}

/// Every length from 0 to the capacity, from fronts on both sides of page edges.
#[test]
fn ring_every_length_around_page_edges() {
    for cap in [PAGE + 1, 2 * PAGE + 3] {
        let mut ring = Ring::new(cap);
        assert!(ring.alloc());
        let mut pos = 0; // ring position of the front
        for head in [0, 1, PAGE - 1, PAGE, PAGE + 1, cap - 1] {
            for len in 0..=cap {
                // Move the front to `head`.
                let skip = (head + cap - pos) % cap;
                assert_eq!(ring.push(&vec![0u8; skip]), skip);
                ring.consume(skip);
                let data: Vec<u8> = (0..len).map(|i| byte(i + head)).collect();
                assert_eq!(ring.push(&data), len, "cap {cap} head {head} len {len}");
                assert_eq!(ring.resident_bytes(), pages_spanned(cap, head, len) * PAGE);
                let mut out = vec![0u8; len];
                assert_eq!(ring.peek_at(0, &mut out), len);
                assert!(out == data, "cap {cap} head {head} len {len}: peek");
                assert_eq!(ring.pop(&mut out), len);
                assert!(out == data, "cap {cap} head {head} len {len}: pop");
                assert_eq!(ring.resident_bytes(), 0);
                pos = (head + len) % cap;
            }
        }
    }
}

/// Pages running out: a push stores what fits in the pages it could get, an out-of-order
/// write stores nothing and keeps no page for it; when pages come back, work resumes.
#[test]
fn ring_without_pages() {
    let mut ring = Ring::new(4 * PAGE);
    assert!(ring.alloc());
    ring.set_page_limit(1);
    let data: Vec<u8> = (0..3 * PAGE).map(byte).collect();
    assert_eq!(ring.push(&data), PAGE, "one page's worth");
    assert_eq!(ring.push(&data[PAGE..]), 0, "room, but no page");
    assert_eq!(ring.free(), 3 * PAGE);
    // Out of order across two more pages: refused whole, nothing kept.
    assert!(!ring.write_at(100, &data[..PAGE + 10]));
    assert_eq!(ring.resident_bytes(), PAGE);
    assert!(ring.pages_consistent());
    // Within the page already held: fine (none needed).
    ring.consume(PAGE - 10);
    assert_eq!(ring.resident_bytes(), PAGE, "10 bytes left in it");
    let mut out = [0u8; 10];
    assert_eq!(ring.pop(&mut out), 10);
    assert_eq!(&out, &data[PAGE - 10..PAGE]);
    assert_eq!(ring.resident_bytes(), 0);
    // More pages allowed: the rest goes in.
    ring.set_page_limit(usize::MAX);
    assert_eq!(ring.push(&data[PAGE..]), 2 * PAGE);
    let mut out = vec![0u8; 2 * PAGE];
    assert_eq!(ring.pop(&mut out), 2 * PAGE);
    assert!(out[..] == data[PAGE..]);
    assert!(ring.pages_consistent());
    // A failed write at offset 0 leaves the queued data and the ring as they were.
    ring.set_page_limit(0);
    assert!(!ring.write_at(0, b"x"));
    assert_eq!((ring.len(), ring.resident_bytes()), (0, 0));
    assert!(ring.write_at(0, b""));
}
