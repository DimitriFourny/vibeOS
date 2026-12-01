//! Test-only helpers (std): hex, the RFC record files, a small JSON reader for the Wycheproof
//! files, a deterministic generator, and a deliberately naive big-integer type used as the
//! independent reference in the differential tests.

#![allow(dead_code)]

use std::cmp::Ordering;
use std::path::PathBuf;

pub fn vectors(rel: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/vectors")
        .join(rel)
}

pub fn read(rel: &str) -> String {
    std::fs::read_to_string(vectors(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

pub fn hex(s: &str) -> Vec<u8> {
    let s = s.trim();
    assert!(s.len().is_multiple_of(2), "odd hex length: {s}");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap_or_else(|_| panic!("bad hex {s}")))
        .collect()
}

pub fn hex_n<const N: usize>(s: &str) -> [u8; N] {
    hex(s)
        .try_into()
        .unwrap_or_else(|v: Vec<u8>| panic!("want {N} bytes, got {}", v.len()))
}

pub fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

// ---- RFC record files: "[name]" then "label = value" lines ----------------------------------

pub struct Record {
    pub name: String,
    pub fields: Vec<(String, String)>,
}

impl Record {
    pub fn get(&self, k: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }

    pub fn hex(&self, k: &str) -> Vec<u8> {
        hex(self
            .get(k)
            .unwrap_or_else(|| panic!("{}: no field {k}", self.name)))
    }
}

pub fn records(rel: &str) -> Vec<Record> {
    let mut out: Vec<Record> = Vec::new();
    for line in read(rel).lines() {
        let line = line.trim_end();
        if let Some(n) = line.strip_prefix('[') {
            out.push(Record {
                name: n.trim_end_matches(']').to_string(),
                fields: Vec::new(),
            });
        } else if let Some((k, v)) = line.split_once(" = ") {
            out.last_mut()
                .expect("field before record")
                .fields
                .push((k.trim().to_string(), v.trim().to_string()));
        } else if let Some(k) = line.strip_suffix(" =") {
            out.last_mut()
                .unwrap()
                .fields
                .push((k.trim().to_string(), String::new()));
        }
    }
    out
}

// ---- JSON (just enough for Wycheproof) ------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Json {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn parse(s: &str) -> Json {
        let mut p = Parser {
            b: s.as_bytes(),
            i: 0,
        };
        let v = p.value();
        p.ws();
        assert_eq!(p.i, p.b.len(), "trailing data in JSON");
        v
    }

    pub fn get(&self, k: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.iter().find(|(n, _)| n == k).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn at(&self, k: &str) -> &Json {
        self.get(k).unwrap_or_else(|| panic!("missing key {k}"))
    }

    pub fn str(&self) -> &str {
        match self {
            Json::Str(s) => s,
            other => panic!("not a string: {other:?}"),
        }
    }

    pub fn arr(&self) -> &[Json] {
        match self {
            Json::Arr(a) => a,
            other => panic!("not an array: {other:?}"),
        }
    }

    pub fn num(&self) -> i64 {
        match self {
            Json::Num(n) => n.parse().unwrap(),
            other => panic!("not a number: {other:?}"),
        }
    }

    pub fn hex(&self) -> Vec<u8> {
        hex(self.str())
    }

    pub fn flags(&self) -> Vec<String> {
        self.get("flags")
            .map(|f| f.arr().iter().map(|x| x.str().to_string()).collect())
            .unwrap_or_default()
    }
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) {
        self.ws();
        assert_eq!(
            self.b[self.i], c,
            "JSON: expected '{}' at {}",
            c as char, self.i
        );
        self.i += 1;
    }

    fn value(&mut self) -> Json {
        self.ws();
        match self.b[self.i] {
            b'{' => {
                self.i += 1;
                let mut m = Vec::new();
                self.ws();
                if self.b[self.i] == b'}' {
                    self.i += 1;
                    return Json::Obj(m);
                }
                loop {
                    self.ws();
                    let k = self.string();
                    self.eat(b':');
                    let v = self.value();
                    m.push((k, v));
                    self.ws();
                    match self.b[self.i] {
                        b',' => self.i += 1,
                        b'}' => {
                            self.i += 1;
                            return Json::Obj(m);
                        }
                        c => panic!("JSON: unexpected '{}'", c as char),
                    }
                }
            }
            b'[' => {
                self.i += 1;
                let mut a = Vec::new();
                self.ws();
                if self.b[self.i] == b']' {
                    self.i += 1;
                    return Json::Arr(a);
                }
                loop {
                    a.push(self.value());
                    self.ws();
                    match self.b[self.i] {
                        b',' => self.i += 1,
                        b']' => {
                            self.i += 1;
                            return Json::Arr(a);
                        }
                        c => panic!("JSON: unexpected '{}'", c as char),
                    }
                }
            }
            b'"' => Json::Str(self.string()),
            b't' => self.word("true", Json::Bool(true)),
            b'f' => self.word("false", Json::Bool(false)),
            b'n' => self.word("null", Json::Null),
            _ => {
                let s = self.i;
                while self.i < self.b.len() && b"+-0123456789.eE".contains(&self.b[self.i]) {
                    self.i += 1;
                }
                assert!(self.i > s, "JSON: bad value at {s}");
                Json::Num(String::from_utf8(self.b[s..self.i].to_vec()).unwrap())
            }
        }
    }

    fn word(&mut self, w: &str, v: Json) -> Json {
        assert!(self.b[self.i..].starts_with(w.as_bytes()));
        self.i += w.len();
        v
    }

    fn string(&mut self) -> String {
        self.eat(b'"');
        let mut out = String::new();
        loop {
            let c = self.b[self.i];
            self.i += 1;
            match c {
                b'"' => return out,
                b'\\' => {
                    let e = self.b[self.i];
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let h = std::str::from_utf8(&self.b[self.i..self.i + 4]).unwrap();
                            self.i += 4;
                            let cp = u32::from_str_radix(h, 16).unwrap();
                            out.push(char::from_u32(cp).unwrap_or('\u{fffd}'));
                        }
                        _ => panic!("JSON: bad escape"),
                    }
                }
                _ => {
                    // Copy the whole UTF-8 sequence.
                    let s = self.i - 1;
                    let mut e = self.i;
                    while e < self.b.len() && (self.b[e] & 0xc0) == 0x80 {
                        e += 1;
                    }
                    out.push_str(std::str::from_utf8(&self.b[s..e]).unwrap());
                    self.i = e;
                }
            }
        }
    }
}

/// Every test case of a Wycheproof file, with its group.
pub fn wycheproof(file: &str) -> Vec<(Json, Json)> {
    let root = Json::parse(&read(&format!("wycheproof/{file}")));
    let declared = root.at("numberOfTests").num() as usize;
    let mut out = Vec::new();
    for g in root.at("testGroups").arr() {
        for t in g.at("tests").arr() {
            out.push((g.clone(), t.clone()));
        }
    }
    assert_eq!(out.len(), declared, "{file}: numberOfTests");
    out
}

/// `[valid, invalid, acceptable, skipped]` of every Wycheproof file a runner uses, pinned in
/// code: a file's own `numberOfTests` cannot vouch for it (dropping a whole group and lowering
/// the count, or changing a group's parameters so that all its cases are skipped, would pass).
/// "valid"/"invalid"/"acceptable" count the cases run, by the file's verdict (whatever our
/// policy then does with them); "skipped" the cases not run (parameters outside what the
/// library implements, as each runner documents).
pub const WYCHEPROOF_COUNTS: &[(&str, [usize; 4])] = &[
    ("aes_gcm_test.json", [79, 54, 0, 183]),
    ("chacha20_counter_test.json", [36, 6, 0, 0]),
    ("chacha20_poly1305_test.json", [256, 69, 0, 0]),
    ("ecdsa_secp256r1_sha256_p1363_test.json", [173, 89, 0, 0]),
    ("ecdsa_secp256r1_sha256_test.json", [174, 310, 0, 0]),
    ("ecdsa_secp256r1_sha512_p1363_test.json", [242, 90, 0, 0]),
    ("ecdsa_secp256r1_sha512_test.json", [243, 311, 0, 0]),
    ("ecdsa_secp384r1_sha256_test.json", [162, 310, 0, 0]),
    ("ecdsa_secp384r1_sha384_p1363_test.json", [193, 87, 0, 0]),
    ("ecdsa_secp384r1_sha384_test.json", [194, 310, 0, 0]),
    ("ecdsa_secp384r1_sha512_p1363_test.json", [230, 88, 0, 0]),
    ("ecdsa_secp384r1_sha512_test.json", [231, 311, 0, 0]),
    ("ed25519_test.json", [117, 64, 29, 0]),
    ("hkdf_sha256_test.json", [83, 3, 0, 0]),
    ("hkdf_sha384_test.json", [80, 3, 0, 0]),
    ("hkdf_sha512_test.json", [80, 3, 0, 0]),
    ("hmac_sha256_test.json", [66, 108, 0, 0]),
    ("hmac_sha384_test.json", [66, 108, 0, 0]),
    ("hmac_sha512_test.json", [66, 108, 0, 0]),
    ("rsa_pss_2048_sha256_mgf1_0_test.json", [61, 42, 0, 0]),
    ("rsa_pss_2048_sha256_mgf1_32_test.json", [63, 45, 0, 0]),
    ("rsa_pss_2048_sha384_mgf1_48_test.json", [95, 46, 0, 0]),
    ("rsa_pss_3072_sha256_mgf1_32_test.json", [63, 45, 0, 0]),
    ("rsa_pss_4096_sha384_mgf1_48_test.json", [95, 46, 0, 0]),
    ("rsa_pss_4096_sha512_mgf1_64_test.json", [132, 47, 0, 0]),
    ("rsa_pss_misc_test.json", [90, 0, 0, 60]),
    ("rsa_signature_2048_sha256_test.json", [9, 249, 1, 0]),
    ("rsa_signature_2048_sha384_test.json", [7, 250, 1, 0]),
    ("rsa_signature_2048_sha512_test.json", [8, 250, 1, 0]),
    ("rsa_signature_3072_sha256_test.json", [8, 250, 1, 0]),
    ("rsa_signature_3072_sha384_test.json", [7, 251, 1, 0]),
    ("rsa_signature_3072_sha512_test.json", [8, 251, 1, 0]),
    ("rsa_signature_4096_sha256_test.json", [7, 250, 1, 0]),
    ("rsa_signature_4096_sha384_test.json", [7, 251, 1, 0]),
    ("rsa_signature_4096_sha512_test.json", [7, 251, 1, 0]),
    ("rsa_signature_8192_sha256_test.json", [7, 250, 1, 0]),
    ("rsa_signature_8192_sha384_test.json", [7, 251, 1, 0]),
    ("rsa_signature_8192_sha512_test.json", [7, 251, 1, 0]),
    ("x25519_test.json", [264, 0, 254, 0]),
];

/// Asserts a runner's counts for `file` against [`WYCHEPROOF_COUNTS`].
pub fn pin_wycheproof(file: &str, got: [usize; 4]) {
    let want = WYCHEPROOF_COUNTS
        .iter()
        .find(|(f, _)| *f == file)
        .unwrap_or_else(|| panic!("{file}: no pinned counts (got {got:?})"))
        .1;
    assert_eq!(got, want, "{file}: [valid, invalid, acceptable, skipped]");
}

// ---- deterministic generator (SplitMix64; never the clock) ----------------------------------

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    pub fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let mut b = [0u8; N];
        self.fill(&mut b);
        b
    }

    pub fn fill(&mut self, b: &mut [u8]) {
        for c in b.chunks_mut(8) {
            let v = self.next().to_le_bytes();
            c.copy_from_slice(&v[..c.len()]);
        }
    }

    pub fn vec(&mut self, n: usize) -> Vec<u8> {
        let mut v = vec![0; n];
        self.fill(&mut v);
        v
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

// ---- schoolbook big integers: slow and obviously correct -------------------------------------

/// Unsigned big integer, little-endian 32-bit limbs, no leading zero limbs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Big(Vec<u32>);

impl Big {
    pub fn zero() -> Big {
        Big(Vec::new())
    }

    pub fn from_u64(v: u64) -> Big {
        Big(vec![v as u32, (v >> 32) as u32]).norm()
    }

    fn norm(mut self) -> Big {
        while self.0.last() == Some(&0) {
            self.0.pop();
        }
        self
    }

    pub fn from_le(b: &[u8]) -> Big {
        let mut v = vec![0u32; b.len().div_ceil(4)];
        for (i, x) in b.iter().enumerate() {
            v[i / 4] |= (*x as u32) << (8 * (i % 4));
        }
        Big(v).norm()
    }

    pub fn to_le(&self, n: usize) -> Vec<u8> {
        let mut out = vec![0u8; n];
        for (i, o) in out.iter_mut().enumerate() {
            *o = self.0.get(i / 4).map_or(0, |l| (l >> (8 * (i % 4))) as u8);
        }
        assert!(self.bits() <= 8 * n, "value does not fit in {n} bytes");
        out
    }

    pub fn bits(&self) -> usize {
        match self.0.last() {
            None => 0,
            Some(&top) => 32 * (self.0.len() - 1) + (32 - top.leading_zeros() as usize),
        }
    }

    pub fn bit(&self, i: usize) -> bool {
        self.0.get(i / 32).is_some_and(|l| (l >> (i % 32)) & 1 == 1)
    }

    pub fn is_zero(&self) -> bool {
        self.0.is_empty()
    }

    pub fn add(&self, o: &Big) -> Big {
        let n = self.0.len().max(o.0.len());
        let mut r = Vec::with_capacity(n + 1);
        let mut c = 0u64;
        for i in 0..n {
            let s = *self.0.get(i).unwrap_or(&0) as u64 + *o.0.get(i).unwrap_or(&0) as u64 + c;
            r.push(s as u32);
            c = s >> 32;
        }
        r.push(c as u32);
        Big(r).norm()
    }

    /// `self - o`, which must not be negative.
    pub fn sub(&self, o: &Big) -> Big {
        assert!(*self >= *o, "negative subtraction");
        let mut r = Vec::with_capacity(self.0.len());
        let mut borrow = 0i64;
        for (i, x) in self.0.iter().enumerate() {
            let mut d = *x as i64 - *o.0.get(i).unwrap_or(&0) as i64 - borrow;
            borrow = 0;
            if d < 0 {
                d += 1 << 32;
                borrow = 1;
            }
            r.push(d as u32);
        }
        Big(r).norm()
    }

    pub fn mul(&self, o: &Big) -> Big {
        let mut r = vec![0u64; self.0.len() + o.0.len() + 1];
        for (i, a) in self.0.iter().enumerate() {
            let mut c = 0u64;
            for (j, b) in o.0.iter().enumerate() {
                let t = r[i + j] + *a as u64 * *b as u64 + c;
                r[i + j] = t & 0xffff_ffff;
                c = t >> 32;
            }
            let mut k = i + o.0.len();
            while c > 0 {
                let t = r[k] + c;
                r[k] = t & 0xffff_ffff;
                c = t >> 32;
                k += 1;
            }
        }
        Big(r.into_iter().map(|x| x as u32).collect()).norm()
    }

    pub fn shl1(&self) -> Big {
        self.add(self)
    }

    /// `self mod m` by binary long division: for each bit from the top, `r = 2r + bit`, then
    /// subtract `m` once if `r >= m`. In place on fixed-width limbs, no allocation per bit.
    pub fn rem(&self, m: &Big) -> Big {
        assert!(!m.is_zero());
        let n = m.0.len() + 1;
        let mut r = vec![0u32; n];
        let mut mm = m.0.clone();
        mm.resize(n, 0);
        for i in (0..self.bits()).rev() {
            // r = 2r + bit (r < m, so 2r + 1 < 2m fits in n limbs)
            let mut carry = self.bit(i) as u32;
            for x in r.iter_mut() {
                let v = (*x as u64) << 1 | carry as u64;
                *x = v as u32;
                carry = (v >> 32) as u32;
            }
            // if r >= m { r -= m }
            if r.iter().rev().cmp(mm.iter().rev()) != Ordering::Less {
                let mut borrow = 0i64;
                for (x, y) in r.iter_mut().zip(&mm) {
                    let mut d = *x as i64 - *y as i64 - borrow;
                    borrow = 0;
                    if d < 0 {
                        d += 1 << 32;
                        borrow = 1;
                    }
                    *x = d as u32;
                }
            }
        }
        Big(r).norm()
    }

    pub fn pow_mod(&self, e: &Big, m: &Big) -> Big {
        let mut r = Big::from_u64(1).rem(m);
        let base = self.rem(m);
        for i in (0..e.bits()).rev() {
            r = r.mul(&r).rem(m);
            if e.bit(i) {
                r = r.mul(&base).rem(m);
            }
        }
        r
    }

    pub fn pow2(k: usize) -> Big {
        let mut v = vec![0u32; k / 32 + 1];
        v[k / 32] = 1 << (k % 32);
        Big(v)
    }
}

impl PartialOrd for Big {
    fn partial_cmp(&self, o: &Big) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}

impl Ord for Big {
    fn cmp(&self, o: &Big) -> Ordering {
        self.0
            .len()
            .cmp(&o.0.len())
            .then_with(|| self.0.iter().rev().cmp(o.0.iter().rev()))
    }
}

/// p = 2^255 - 19.
pub fn p25519() -> Big {
    Big::pow2(255).sub(&Big::from_u64(19))
}

/// The Ed25519 group order L.
pub fn order_l() -> Big {
    Big::pow2(252).add(&Big::from_le(&hex(
        "edd3f55c1a631258d69cf7a2def9de14", // 27742317777372353535851937790883648493, LE
    )))
}
