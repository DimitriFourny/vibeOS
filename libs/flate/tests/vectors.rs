//! Streams written bit by bit from RFC 1951/1952/1950 (independent of the encoder), valid
//! and invalid, and container edge cases.

mod common;

use vibe_flate::inflate::inflate_to_vec;
use vibe_flate::{Error, gzip, zlib};

/// LSB-first bit writer; Huffman codes are given MSB first, as RFC 1951 writes them.
struct Bits {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits {
    fn new() -> Self {
        Bits {
            out: vec![],
            acc: 0,
            n: 0,
        }
    }
    fn put(&mut self, v: u32, n: u32) {
        for i in 0..n {
            self.acc |= (((v >> i) & 1) as u64) << self.n;
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.acc as u8);
                self.acc = 0;
                self.n = 0;
            }
        }
    }
    fn code(&mut self, code: u32, len: u32) {
        for i in (0..len).rev() {
            self.put((code >> i) & 1, 1);
        }
    }
    fn align(&mut self) {
        if self.n > 0 {
            self.put(0, 8 - self.n);
        }
    }
    fn bytes(&mut self, b: &[u8]) {
        assert_eq!(self.n, 0);
        self.out.extend_from_slice(b);
    }
    fn done(mut self) -> Vec<u8> {
        self.align();
        self.out
    }
    /// A symbol of the fixed literal/length code.
    fn fixed_lit(&mut self, s: u32) {
        match s {
            0..=143 => self.code(0x30 + s, 8),
            144..=255 => self.code(0x190 + s - 144, 9),
            256..=279 => self.code(s - 256, 7),
            _ => self.code(0xc0 + s - 280, 8),
        }
    }
}

fn inflate(data: &[u8]) -> Result<Vec<u8>, Error> {
    inflate_to_vec(data, 1 << 24).map(|(v, _)| v)
}

/// Every chunking must agree with the one-shot result.
fn inflate_all_ways(data: &[u8]) -> Result<Vec<u8>, Error> {
    let whole = inflate(data);
    for (ic, oc) in [
        (1, 1),
        (1, 7),
        (3, 1000),
        (data.len().max(1), 1),
        (2, 65536),
    ] {
        let mut d = vibe_flate::Inflater::new();
        let r = common::drive(data, ic, oc, true, |i, o| d.inflate(i, o)).and_then(|(v, _)| {
            d.finish()?;
            Ok(v)
        });
        assert_eq!(r, whole, "chunking {ic}/{oc}");
    }
    whole
}

#[test]
fn stored_block() {
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(0, 2);
    b.align();
    b.bytes(&[5, 0, 0xfa, 0xff]);
    b.bytes(b"hello");
    assert_eq!(inflate_all_ways(&b.done()).unwrap(), b"hello");
    // Empty stored block, then a final empty fixed block.
    let data = [0x00, 0x00, 0x00, 0xff, 0xff, 0x03, 0x00];
    assert_eq!(inflate_all_ways(&data).unwrap(), b"");
}

#[test]
fn fixed_blocks() {
    // The empty final fixed block: 1, 01, then end-of-block (7 zero bits).
    assert_eq!(inflate_all_ways(&[0x03, 0x00]).unwrap(), b"");
    // "abc", then length 6 (code 260) at distance 3 (code 2): "abcabcabc".
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(1, 2);
    for c in b"abc" {
        b.fixed_lit(*c as u32);
    }
    b.fixed_lit(260);
    b.code(2, 5);
    b.fixed_lit(256);
    assert_eq!(inflate_all_ways(&b.done()).unwrap(), b"abcabcabc");
    // A run: 'z' then length 258 (code 285) at distance 1, twice; then length 13 (code 266,
    // one extra bit = 0... base 13) and length 18 (code 268, base 17 + 1) at distance 1.
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(1, 2);
    b.fixed_lit(b'z' as u32);
    for _ in 0..2 {
        b.fixed_lit(285);
        b.code(0, 5);
    }
    b.fixed_lit(266);
    b.put(0, 1);
    b.code(0, 5);
    b.fixed_lit(268);
    b.put(1, 1);
    b.code(0, 5);
    b.fixed_lit(256);
    assert_eq!(
        inflate_all_ways(&b.done()).unwrap(),
        vec![b'z'; 1 + 516 + 13 + 18]
    );
    // Distance with extra bits: 40 bytes, then length 10 at distance 37 (code 10: base 33,
    // four extra bits = 4).
    let src: Vec<u8> = (0..40u8).map(|i| b'A' + i % 26).collect();
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(1, 2);
    for &c in &src {
        b.fixed_lit(c as u32);
    }
    b.fixed_lit(264);
    b.code(10, 5);
    b.put(4, 4);
    b.fixed_lit(256);
    let mut want = src.clone();
    for i in 0..10 {
        want.push(want[40 - 37 + i]);
    }
    assert_eq!(inflate_all_ways(&b.done()).unwrap(), want);
}

/// A dynamic block coding "aaa": literal 'a' and end-of-block with one-bit codes, a single
/// one-bit distance code, the code lengths run-length coded with symbol 18.
fn dynamic_aaa(hclen_extra_order: bool) -> Vec<u8> {
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(2, 2);
    b.put(0, 5); // HLIT 257
    b.put(0, 5); // HDIST 1
    b.put(18 - 4, 4); // HCLEN 18
    let order = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    for &s in &order[..18] {
        b.put(if s == 1 || s == 18 { 1 } else { 0 }, 3);
    }
    let _ = hclen_extra_order;
    // Code-length codes: symbol 1 -> "0", symbol 18 -> "1".
    b.code(1, 1);
    b.put(97 - 11, 7); // 97 zeros
    b.code(0, 1); // 'a' has length 1
    b.code(1, 1);
    b.put(138 - 11, 7);
    b.code(1, 1);
    b.put(20 - 11, 7); // 158 zeros
    b.code(0, 1); // 256 has length 1
    b.code(0, 1); // distance 0 has length 1
    // Data: 'a' = "0", EOB = "1".
    for _ in 0..3 {
        b.code(0, 1);
    }
    b.code(1, 1);
    b.done()
}

#[test]
fn dynamic_block() {
    assert_eq!(inflate_all_ways(&dynamic_aaa(false)).unwrap(), b"aaa");
}

fn invalid(data: &[u8]) {
    match inflate_all_ways(data) {
        Err(Error::Invalid(_)) => {}
        other => panic!("{data:02x?}: {other:?}"),
    }
}

#[test]
fn invalid_streams() {
    // Block type 3.
    invalid(&[0x07]);
    // Stored length complement wrong.
    invalid(&[0x01, 5, 0, 0xfa, 0xfe, b'h', b'e', b'l', b'l', b'o']);
    // Distance beyond the output so far: 'a', length 3 at distance 2.
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(1, 2);
    b.fixed_lit(b'a' as u32);
    b.fixed_lit(257);
    b.code(1, 5);
    b.fixed_lit(256);
    invalid(&b.done());
    // A match first thing.
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(1, 2);
    b.fixed_lit(257);
    b.code(0, 5);
    invalid(&b.done());
    // Literal/length symbols 286 and 287, distance codes 30 and 31.
    for s in [286, 287] {
        let mut b = Bits::new();
        b.put(1, 1);
        b.put(1, 2);
        b.fixed_lit(s);
        b.fixed_lit(256);
        invalid(&b.done());
    }
    for d in [30, 31] {
        let mut b = Bits::new();
        b.put(1, 1);
        b.put(1, 2);
        b.fixed_lit(b'a' as u32);
        b.fixed_lit(257);
        b.code(d, 5);
        b.fixed_lit(256);
        invalid(&b.done());
    }
    // HLIT 287.
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(2, 2);
    b.put(30, 5);
    b.put(0, 5);
    b.put(0, 4);
    b.put(0, 32);
    invalid(&b.done());
    // HDIST 31.
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(2, 2);
    b.put(0, 5);
    b.put(30, 5);
    b.put(0, 4);
    b.put(0, 32);
    invalid(&b.done());
    // Over-subscribed code-length code: three codes of one bit.
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(2, 2);
    b.put(0, 5);
    b.put(0, 5);
    b.put(0, 4);
    for _ in 0..3 {
        b.put(1, 3);
    }
    b.put(0, 3);
    b.put(0, 32);
    invalid(&b.done());
    // Incomplete code-length code: a single code.
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(2, 2);
    b.put(0, 5);
    b.put(0, 5);
    b.put(0, 4);
    b.put(0, 3);
    b.put(0, 3);
    b.put(1, 3); // symbol 18 only
    b.put(0, 3);
    b.put(0, 32);
    invalid(&b.done());
    // Repeat (16) with no previous length: code lengths 16 -> "0", 18 -> "1".
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(2, 2);
    b.put(0, 5);
    b.put(0, 5);
    b.put(0, 4);
    b.put(1, 3);
    b.put(0, 3);
    b.put(1, 3);
    b.put(0, 3);
    b.code(0, 1);
    b.put(0, 2);
    b.put(0, 32);
    invalid(&b.done());
    // Code lengths running past HLIT + HDIST: 18 x 138 twice (276) > 258.
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(2, 2);
    b.put(0, 5);
    b.put(0, 5);
    b.put(0, 4);
    b.put(1, 3);
    b.put(0, 3);
    b.put(1, 3);
    b.put(0, 3);
    for _ in 0..2 {
        b.code(1, 1);
        b.put(127, 7);
    }
    b.put(0, 32);
    invalid(&b.done());
    // No end-of-block code: everything zero except a distance code (code lengths 0 -> "0"
    // via 18 runs, 1 -> "1"): 257 zero literal lengths and one distance length.
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(2, 2);
    b.put(0, 5);
    b.put(0, 5);
    b.put(18 - 4, 4);
    let order = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
    for &s in &order[..18] {
        b.put(if s == 1 || s == 18 { 1 } else { 0 }, 3);
    }
    b.code(1, 1);
    b.put(127, 7); // 138 zeros
    b.code(1, 1);
    b.put(119 - 11, 7); // 119 zeros: 257 in all
    b.code(0, 1); // distance length 1
    b.put(0, 16);
    invalid(&b.done());
}

#[test]
fn truncated_streams_need_more_input() {
    let full = vibe_flate::deflate::deflate_to_vec(
        &common::text(&mut common::Rng(5), 5000),
        Default::default(),
    );
    for cut in [0, 1, 2, full.len() / 2, full.len() - 1] {
        let mut d = vibe_flate::Inflater::new();
        let (_, used) = common::drive(&full[..cut], 1, 100, true, |i, o| d.inflate(i, o)).unwrap();
        assert_eq!(used, cut);
        assert_eq!(d.finish(), Err(Error::Truncated), "cut {cut}");
        assert!(!d.is_done());
    }
}

#[test]
fn consumed_stops_at_the_end_of_the_stream() {
    let mut s = vibe_flate::deflate::deflate_to_vec(b"hello hello hello", Default::default());
    let n = s.len();
    s.extend_from_slice(b"TRAILER!");
    for ic in [1, 3, 8, 64] {
        let mut d = vibe_flate::Inflater::new();
        let (out, used) = common::drive(&s, ic, 5, true, |i, o| d.inflate(i, o)).unwrap();
        assert_eq!(out, b"hello hello hello");
        assert_eq!(used, n, "in chunk {ic}");
        assert_eq!(d.total_in(), n as u64);
    }
}

#[test]
fn errors_are_sticky_and_come_after_the_output_before_them() {
    // 'a' x 100 as literals, then an invalid symbol.
    let mut b = Bits::new();
    b.put(1, 1);
    b.put(1, 2);
    for _ in 0..100 {
        b.fixed_lit(b'a' as u32);
    }
    b.fixed_lit(286);
    let data = b.done();
    let mut d = vibe_flate::Inflater::new();
    let mut out = [0u8; 1000];
    let p = d.inflate(&data, &mut out).unwrap();
    assert_eq!(p.produced, 100);
    assert!(matches!(
        d.inflate(&data[p.consumed..], &mut out),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(d.inflate(&[], &mut out), Err(Error::Invalid(_))));
    assert!(matches!(d.finish(), Err(Error::Invalid(_))));
}

// --- gzip ---

/// `gzip -n < /dev/null`.
const GZIP_EMPTY: [u8; 20] = [
    0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

fn gunzip(data: &[u8]) -> Result<Vec<u8>, Error> {
    gzip::decompress(data, 1 << 26)
}

fn member(flags: u8, fields: &[u8], body: &[u8]) -> Vec<u8> {
    let mut m = vec![0x1f, 0x8b, 8, flags, 0x78, 0x56, 0x34, 0x12, 0, 3];
    m.extend_from_slice(fields);
    let raw = vibe_flate::deflate::deflate_to_vec(body, Default::default());
    m.extend_from_slice(&raw);
    m.extend_from_slice(&vibe_flate::crc32::crc32(body).to_le_bytes());
    m.extend_from_slice(&(body.len() as u32).to_le_bytes());
    m
}

#[test]
fn gzip_empty_and_header_fields() {
    assert_eq!(gunzip(&GZIP_EMPTY).unwrap(), b"");
    // FEXTRA + FNAME + FCOMMENT + FHCRC.
    let mut fields = vec![4, 0, b'A', b'B', 2, 0];
    fields.extend_from_slice(b"file.txt\0a comment\0");
    let mut hdr = vec![0x1f, 0x8b, 8, 2 | 4 | 8 | 16, 0x78, 0x56, 0x34, 0x12, 0, 3];
    hdr.extend_from_slice(&fields);
    let hcrc = vibe_flate::crc32::crc32(&hdr) as u16;
    fields.extend_from_slice(&hcrc.to_le_bytes());
    let m = member(2 | 4 | 8 | 16, &fields, b"payload");
    let mut d = gzip::Decoder::new();
    let (out, _) = common::drive(&m, 1, 3, false, |i, o| d.decode(i, o)).unwrap();
    d.finish().unwrap();
    assert_eq!(out, b"payload");
    let h = d.header().unwrap();
    assert_eq!(h.mtime, 0x1234_5678);
    assert_eq!(h.name.as_deref(), Some(&b"file.txt"[..]));
    assert_eq!(h.comment.as_deref(), Some(&b"a comment"[..]));
    assert!(h.extra);
    // A wrong header CRC.
    let mut bad = m.clone();
    let at = 10 + 6 + 19;
    bad[at] ^= 1;
    assert_eq!(
        gunzip(&bad),
        Err(Error::Checksum("gzip header CRC mismatch"))
    );
    // An empty name is a name.
    let m = member(8, b"\0", b"x");
    let mut d = gzip::Decoder::new();
    let _ = common::drive(&m, 100, 100, false, |i, o| d.decode(i, o)).unwrap();
    assert_eq!(d.header().unwrap().name.as_deref(), Some(&b""[..]));
}

#[test]
fn gzip_bad_headers() {
    assert!(matches!(
        gunzip(b"\x1f\x8c\x08\x00"),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(gunzip(b"PK\x03\x04"), Err(Error::Invalid(_))));
    assert!(matches!(
        gunzip(&member(0x20, b"", b"x")),
        Err(Error::Invalid(_))
    ));
    let mut m = member(0, b"", b"x");
    m[2] = 7;
    assert!(matches!(gunzip(&m), Err(Error::Unsupported(_))));
    assert!(matches!(gunzip(b""), Err(Error::Invalid(_))));
    for cut in [1, 5, 10] {
        assert_eq!(gunzip(&GZIP_EMPTY[..cut]), Err(Error::Truncated));
    }
    // A name longer than the bound is refused, whatever follows.
    let mut long = vec![b'n'; gzip::MAX_FIELD + 1];
    long.push(0);
    assert!(matches!(
        gunzip(&member(8, &long, b"x")),
        Err(Error::Invalid(_))
    ));
    // At the bound it is accepted and kept in part.
    let mut ok = vec![b'n'; gzip::MAX_FIELD];
    ok.push(0);
    let m = member(8, &ok, b"x");
    let mut d = gzip::Decoder::new();
    let _ = common::drive(&m, 4096, 100, false, |i, o| d.decode(i, o)).unwrap();
    d.finish().unwrap();
    assert_eq!(
        d.header().unwrap().name.as_ref().unwrap().len(),
        gzip::KEEP_FIELD
    );
}

#[test]
fn gzip_trailer_checks() {
    let m = member(0, b"", b"some data");
    let n = m.len();
    for (at, what) in [
        (n - 8, "gzip CRC-32 mismatch"),
        (n - 4, "gzip length mismatch"),
    ] {
        let mut bad = m.clone();
        bad[at] ^= 0x40;
        assert_eq!(gunzip(&bad), Err(Error::Checksum(what)));
    }
    for cut in [n - 1, n - 5, n - 8] {
        assert_eq!(gunzip(&m[..cut]), Err(Error::Truncated));
    }
}

#[test]
fn gzip_members_padding_and_trailing_garbage() {
    let mut s = member(0, b"", b"first ");
    s.extend(member(8, b"b\0", b"second"));
    s.extend_from_slice(&GZIP_EMPTY);
    s.extend(member(0, b"", b" third"));
    assert_eq!(gunzip(&s).unwrap(), b"first second third");
    let mut d = gzip::Decoder::new();
    let (out, _) = common::drive(&s, 1, 1, false, |i, o| d.decode(i, o)).unwrap();
    assert_eq!(out, b"first second third");
    assert_eq!(d.members(), 4);
    // Zero padding after the last member is fine.
    let mut p = s.clone();
    p.extend_from_slice(&[0; 1000]);
    assert_eq!(gunzip(&p).unwrap(), b"first second third");
    // Anything else: the whole output first, then TrailingData.
    for tail in [&b"garbage"[..], b"\x1f", b"\x1fX", b"\0\0x"] {
        let mut g = s.clone();
        g.extend_from_slice(tail);
        let mut d = gzip::Decoder::new();
        let mut out = vec![];
        let mut buf = [0u8; 7];
        let mut pos = 0;
        let err = loop {
            match d.decode(&g[pos..], &mut buf) {
                Ok(p) => {
                    pos += p.consumed;
                    out.extend_from_slice(&buf[..p.produced]);
                    if p.consumed == 0 && p.produced == 0 {
                        break d.finish().unwrap_err();
                    }
                }
                Err(e) => break e,
            }
        };
        assert_eq!(err, Error::TrailingData, "{tail:?}");
        assert_eq!(out, b"first second third");
    }
    // A second magic followed by a broken member is a real error.
    let mut g = s.clone();
    g.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0]);
    assert_eq!(gunzip(&g), Err(Error::Truncated));
}

#[test]
fn gzip_encoder_header() {
    let h = gzip::Header::with_name(b"notes.txt", 1_700_000_000);
    let mut e = gzip::Encoder::new(vibe_flate::Level::BEST, &h);
    let out = common::drive_enc(b"abc", 1, 1, |i, o, f| e.encode(i, o, f));
    assert_eq!(&out[..4], &[0x1f, 0x8b, 8, 8]);
    assert_eq!(
        u32::from_le_bytes(out[4..8].try_into().unwrap()),
        1_700_000_000
    );
    assert_eq!(out[8], 2);
    assert_eq!(&out[10..20], b"notes.txt\0");
    let mut d = gzip::Decoder::new();
    let (data, _) = common::drive(&out, 3, 3, false, |i, o| d.decode(i, o)).unwrap();
    d.finish().unwrap();
    assert_eq!(data, b"abc");
    assert_eq!(d.header().unwrap().name.as_deref(), Some(&b"notes.txt"[..]));
}

// --- zlib ---

#[test]
fn zlib_vectors() {
    // zlib.compress(b"")
    let empty = [0x78, 0x9c, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01];
    assert_eq!(zlib::decompress(&empty, 100).unwrap(), (vec![], 8));
    assert_eq!(&zlib::compress(b"", vibe_flate::Level::DEFAULT), &empty);
    // Trailing bytes are not consumed.
    let mut s = zlib::compress(b"png data", vibe_flate::Level::BEST);
    let n = s.len();
    assert_eq!(&s[..2], &[0x78, 0xda]);
    s.extend_from_slice(b"IEND");
    assert_eq!(
        zlib::decompress(&s, 100).unwrap(),
        (b"png data".to_vec(), n)
    );
    assert_eq!(
        &zlib::compress(b"x", vibe_flate::Level::FAST)[..2],
        &[0x78, 0x01]
    );
    // Header checks.
    assert!(matches!(
        zlib::decompress(&[0x78, 0x9d, 3, 0], 10),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        zlib::decompress(&[0x77, 0x9c, 3, 0], 10),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        zlib::decompress(&[0x88, 0x98, 3, 0], 10),
        Err(Error::Invalid(_))
    ));
    // FDICT: 0x78 0xbb passes the check.
    assert_eq!(0x78bb % 31, 0);
    assert!(matches!(
        zlib::decompress(&[0x78, 0xbb, 0, 0, 0, 0], 10),
        Err(Error::Unsupported(_))
    ));
    // Adler-32 mismatch and truncation.
    let mut bad = zlib::compress(b"hello", vibe_flate::Level::DEFAULT);
    let k = bad.len() - 1;
    bad[k] ^= 1;
    assert!(matches!(
        zlib::decompress(&bad, 100),
        Err(Error::Checksum(_))
    ));
    assert_eq!(zlib::decompress(&bad[..k], 100), Err(Error::Truncated));
}

#[test]
fn limits_refuse_bombs() {
    let zeros = vec![0u8; 4 << 20];
    let z = gzip::compress(&zeros, vibe_flate::Level::BEST);
    assert!(z.len() < 8 * 1024, "{}", z.len());
    assert_eq!(gzip::decompress(&z, 1 << 20), Err(Error::TooLarge));
    assert_eq!(gzip::decompress(&z, 4 << 20).unwrap().len(), 4 << 20);
    // A decoder's footprint does not depend on the data.
    assert!(core::mem::size_of::<gzip::Decoder>() < 16 * 1024);
}

/// A call that stops with a full window after the fast loop read past the end of the
/// DEFLATE data, then a call that finds the end in the bits already held: the bytes read
/// ahead must still reach the trailer, and zlib's byte count must stay exact.
#[test]
fn read_ahead_across_calls_is_accounted() {
    let mut r = common::Rng(3);
    let mut surplus_seen = 0;
    for n in (64_800..66_200).step_by(13) {
        let mut data = vec![b'q'; n];
        data[r.below(n as u64) as usize] = b'!';
        let g = gzip::compress(&data, vibe_flate::Level::DEFAULT);
        let mut z = zlib::compress(&data, vibe_flate::Level::DEFAULT);
        let zlen = z.len();
        z.extend_from_slice(b"after the stream");
        for first in [0usize, 1, 100, 65_000] {
            let mut d = gzip::Decoder::new();
            let mut out = vec![0u8; first];
            let p = d.decode(&g, &mut out).unwrap();
            let mut got = out[..p.produced].to_vec();
            let (rest, _) = common::drive(&g[p.consumed..], 1 << 20, 70_000, false, |i, o| {
                d.decode(i, o)
            })
            .unwrap();
            d.finish().unwrap();
            got.extend(rest);
            assert!(got == data, "gzip n {n} first {first}");

            let mut d = zlib::Decoder::new();
            let p = d.decode(&z, &mut out).unwrap();
            let (_, used) = common::drive(&z[p.consumed..], 1 << 20, 70_000, true, |i, o| {
                d.decode(i, o)
            })
            .unwrap();
            d.finish().unwrap();
            assert_eq!(
                p.consumed + used - d.surplus().len(),
                zlen,
                "zlib n {n} first {first}"
            );

            let raw = &g[10..];
            let mut d = vibe_flate::Inflater::new();
            let p = d.inflate(raw, &mut out).unwrap();
            let (_, used) = common::drive(&raw[p.consumed..], 1 << 20, 70_000, true, |i, o| {
                d.inflate(i, o)
            })
            .unwrap();
            let s = d.surplus();
            surplus_seen += !s.is_empty() as u32;
            let end = p.consumed + used;
            assert_eq!(&raw[end - s.len()..end + 8 - s.len()], &g[g.len() - 8..]);
        }
    }
    assert!(surplus_seen > 0, "the read-ahead case never happened");
}
