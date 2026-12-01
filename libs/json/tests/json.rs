//! Accept/reject cases in the style of JSONTestSuite (`y_` must parse, `n_` must not), round
//! trips, limits, and seeded random fuzzing.

use vibe_json::{ErrorKind, Limits, Number, Object, Value, parse, parse_with};

const ACCEPT: &[&str] = &[
    "[]",
    "{}",
    " [ ] ",
    "\t\n\r [1]\r\n",
    "0",
    "-0",
    "1",
    "-1",
    "123456789012345678901234567890",
    "1.5",
    "-0.0",
    "1e5",
    "1E+5",
    "1e-5",
    "0.1e10",
    "1.0E-0010",
    "true",
    "false",
    "null",
    r#""""#,
    r#""abc""#,
    r#""\"\\\/\b\f\n\r\t""#,
    r#""\u0000""#,
    r#""\u00e9""#,
    r#""\uD834\uDD1E""#,
    r#""\ud834\udd1e""#,
    r#""\uFFFF""#,
    r#""é😀 日本""#,
    r#""\u2028\u2029""#,
    r#"{"a":1,"b":[true,false,null],"c":{"d":"e"}}"#,
    r#"[[[[[]]]]]"#,
    r#"{"":0}"#,
    r#"{"a":{"a":{"a":1}}}"#,
    r#"[1,-2,3.5,-4e2,"x",[],{}]"#,
    "\"\u{7f}\"",
];

const REJECT: &[(&str, ErrorKind)] = &[
    ("", ErrorKind::UnexpectedEnd),
    (" ", ErrorKind::UnexpectedEnd),
    ("[", ErrorKind::UnexpectedEnd),
    ("]", ErrorKind::UnexpectedByte),
    ("[1,]", ErrorKind::UnexpectedByte),
    ("[,1]", ErrorKind::UnexpectedByte),
    ("[1 2]", ErrorKind::UnexpectedByte),
    ("{\"a\":1,}", ErrorKind::UnexpectedByte),
    ("{\"a\" 1}", ErrorKind::UnexpectedByte),
    ("{a:1}", ErrorKind::UnexpectedByte),
    ("{'a':1}", ErrorKind::UnexpectedByte),
    ("{\"a\":1 \"b\":2}", ErrorKind::UnexpectedByte),
    ("{\"a\"", ErrorKind::UnexpectedEnd),
    ("{\"a\":", ErrorKind::UnexpectedEnd),
    ("{\"a\":1,\"a\":2}", ErrorKind::DuplicateKey),
    ("01", ErrorKind::InvalidNumber),
    ("-", ErrorKind::InvalidNumber),
    ("-01", ErrorKind::InvalidNumber),
    ("1.", ErrorKind::InvalidNumber),
    (".5", ErrorKind::UnexpectedByte),
    ("1e", ErrorKind::InvalidNumber),
    ("1e+", ErrorKind::InvalidNumber),
    ("+1", ErrorKind::UnexpectedByte),
    ("0x10", ErrorKind::TrailingData),
    ("NaN", ErrorKind::UnexpectedByte),
    ("Infinity", ErrorKind::UnexpectedByte),
    ("-Infinity", ErrorKind::InvalidNumber),
    ("1 2", ErrorKind::TrailingData),
    ("[] x", ErrorKind::TrailingData),
    ("tru", ErrorKind::UnexpectedEnd),
    ("trUe", ErrorKind::UnexpectedByte),
    ("nul", ErrorKind::UnexpectedEnd),
    ("True", ErrorKind::UnexpectedByte),
    ("\"abc", ErrorKind::UnexpectedEnd),
    ("\"a\nb\"", ErrorKind::ControlInString),
    ("\"a\tb\"", ErrorKind::ControlInString),
    ("\"\\x41\"", ErrorKind::InvalidEscape),
    ("\"\\'\"", ErrorKind::InvalidEscape),
    ("\"\\u12\"", ErrorKind::InvalidEscape),
    ("\"\\u12G4\"", ErrorKind::InvalidEscape),
    ("\"\\uD800\"", ErrorKind::LoneSurrogate),
    ("\"\\uDC00\"", ErrorKind::LoneSurrogate),
    ("\"\\uD800\\u0041\"", ErrorKind::LoneSurrogate),
    ("\"\\uD800x\"", ErrorKind::LoneSurrogate),
    ("\"\\", ErrorKind::UnexpectedEnd),
    ("/* c */ 1", ErrorKind::UnexpectedByte),
    ("[1] // c", ErrorKind::TrailingData),
    ("\u{feff}[]", ErrorKind::UnexpectedByte),
    ("[\u{a0}]", ErrorKind::UnexpectedByte),
    ("\u{c}[]", ErrorKind::UnexpectedByte),
    ("[1,2", ErrorKind::UnexpectedEnd),
];

#[test]
fn accepts_valid_documents() {
    for s in ACCEPT {
        let v = parse(s.as_bytes()).unwrap_or_else(|e| panic!("{s:?} rejected: {e}"));
        // Round trip through the serializer.
        let out = v.to_string();
        assert_eq!(
            parse(out.as_bytes()).unwrap(),
            v,
            "round trip of {s:?} via {out:?}"
        );
    }
}

#[test]
fn rejects_invalid_documents() {
    for (s, kind) in REJECT {
        match parse(s.as_bytes()) {
            Ok(v) => panic!("{s:?} accepted as {v:?}"),
            Err(e) => assert_eq!(e.kind, *kind, "{s:?}: {e}"),
        }
    }
}

#[test]
fn rejects_invalid_utf8() {
    for bad in [
        &b"\"\xff\""[..],
        b"\"\xc3\"",
        b"\"\xc3(\"",
        b"\"\xed\xa0\x80\"", // UTF-8-encoded surrogate
        b"\"\xf8\x88\x80\x80\x80\"",
        b"\"\xc0\xaf\"", // overlong
        b"[\"a\",\"\xe2\x82\"]",
        b"\xef\xbb\xbf[]",
    ] {
        let e = parse(bad).unwrap_err();
        assert!(
            matches!(e.kind, ErrorKind::InvalidUtf8 | ErrorKind::UnexpectedByte),
            "{bad:?}: {e}"
        );
    }
}

#[test]
fn string_escapes_decode() {
    let v = parse(br#""a\u00e9\uD83D\uDE00\n\"\/""#).unwrap();
    assert_eq!(v.as_str(), Some("aé😀\n\"/"));
    // Serializer escapes controls and quotes, nothing else.
    let s = Value::from("q\"\\\u{1}\u{1f}\n\té😀/").to_string();
    assert_eq!(s, r#""q\"\\\u0001\u001f\n\té😀/""#);
}

#[test]
fn numbers_are_exact() {
    let v = parse(
        b"[123456789012345678901234567890,-9223372036854775808,1.25e-3,18446744073709551615]",
    )
    .unwrap();
    let a = v.as_array().unwrap();
    assert_eq!(a[0].to_string(), "123456789012345678901234567890");
    assert_eq!(a[0].as_i64(), None);
    assert_eq!(a[1].as_i64(), Some(i64::MIN));
    assert_eq!(a[2].as_number().unwrap().as_f64(), Some(0.00125));
    assert_eq!(a[2].as_i64(), None);
    assert_eq!(a[3].as_u64(), Some(u64::MAX));
    assert_eq!(Value::from(-42i64).to_string(), "-42");
    assert_eq!(Number::from_f64(f64::NAN), None);
    assert_eq!(Number::from_f64(0.5).unwrap().as_str(), "0.5");
    assert!(Number::from_text("01").is_none());
    assert!(Number::from_text("1e9").is_some());
}

#[test]
fn objects_keep_order_and_reject_duplicates_at_any_size() {
    let v = parse(br#"{"z":1,"a":2,"m":3}"#).unwrap();
    let keys: Vec<&str> = v.as_object().unwrap().keys().collect();
    assert_eq!(keys, ["z", "a", "m"]);
    assert_eq!(v.to_string(), r#"{"z":1,"a":2,"m":3}"#);
    // Many keys: the sorted check.
    let mut s = String::from("{");
    for i in 0..100 {
        s.push_str(&format!("\"k{i}\":{i},"));
    }
    s.push_str("\"k57\":0}");
    assert_eq!(
        parse(s.as_bytes()).unwrap_err().kind,
        ErrorKind::DuplicateKey
    );
    let ok = s.replace("\"k57\":0}", "\"k100\":0}");
    assert_eq!(
        parse(ok.as_bytes()).unwrap().as_object().unwrap().len(),
        101
    );
    // Escaped spellings of the same key are the same key.
    assert_eq!(
        parse(br#"{"a":1,"\u0061":2}"#).unwrap_err().kind,
        ErrorKind::DuplicateKey
    );
    let mut o = Object::new();
    o.insert("x", 1i64);
    o.insert("y", "two");
    o.insert("x", 3i64);
    assert_eq!(Value::Object(o).to_string(), r#"{"x":3,"y":"two"}"#);
}

#[test]
fn limits() {
    let deep = "[".repeat(100_000);
    assert_eq!(parse(deep.as_bytes()).unwrap_err().kind, ErrorKind::TooDeep);
    let ok = format!("{}{}", "[".repeat(128), "]".repeat(128));
    assert!(parse(ok.as_bytes()).is_ok());
    let over = format!("{}{}", "[".repeat(129), "]".repeat(129));
    assert_eq!(parse(over.as_bytes()).unwrap_err().kind, ErrorKind::TooDeep);
    let objs = format!("{}1{}", "{\"a\":".repeat(200), "}".repeat(200));
    assert_eq!(parse(objs.as_bytes()).unwrap_err().kind, ErrorKind::TooDeep);
    let l = Limits {
        max_size: 4,
        max_depth: 2,
    };
    assert_eq!(
        parse_with(b"[1,2]", l).unwrap_err().kind,
        ErrorKind::TooLarge
    );
    assert_eq!(
        parse_with(
            b"[[[]]]",
            Limits {
                max_size: 99,
                max_depth: 2
            }
        )
        .unwrap_err()
        .kind,
        ErrorKind::TooDeep
    );
}

// ---- fuzzing -------------------------------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn random_string(r: &mut Rng) -> String {
    let pool = [
        'a', 'Z', ' ', '"', '\\', '/', '\n', '\u{1}', 'é', '😀', '\u{2028}', '\u{ffff}', '0',
    ];
    (0..r.below(8))
        .map(|_| pool[r.below(pool.len() as u64) as usize])
        .collect()
}

fn random_value(r: &mut Rng, depth: u32) -> Value {
    match r.below(if depth > 5 { 4 } else { 6 }) {
        0 => Value::Null,
        1 => Value::Bool(r.below(2) == 1),
        2 => match r.below(3) {
            0 => Value::from(r.next() as i64),
            1 => Value::Number(Number::from_f64((r.next() as i64) as f64 / 1024.0).unwrap()),
            _ => Value::Number(Number::from_text("-1.5e-300").unwrap()),
        },
        3 => Value::String(random_string(r)),
        4 => Value::Array(
            (0..r.below(5))
                .map(|_| random_value(r, depth + 1))
                .collect(),
        ),
        _ => {
            let mut o = Object::new();
            for _ in 0..r.below(5) {
                o.insert(random_string(r), random_value(r, depth + 1));
            }
            Value::Object(o)
        }
    }
}

#[test]
fn fuzz_round_trip_random_values() {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    for _ in 0..20_000 {
        let v = random_value(&mut r, 0);
        let s = v.to_string();
        assert_eq!(parse(s.as_bytes()).unwrap(), v, "{s}");
    }
}

#[test]
fn fuzz_mutated_documents_never_panic() {
    let mut r = Rng(0xdead_beef_1234_5678);
    let alphabet = b"[]{}\",:\\u0123456789abcdefABCDEF-+.eEtrufalsn \t\n\r\x00\x1f\x7f\xc3\xa9\xed\xa0\xf0\x9f\x98\x80";
    let mut accepted = 0;
    for _ in 0..100_000 {
        let base = random_value(&mut r, 0).to_string().into_bytes();
        let mut doc = base.clone();
        for _ in 0..1 + r.below(4) {
            let pos = r.below(doc.len() as u64 + 1) as usize;
            let c = alphabet[r.below(alphabet.len() as u64) as usize];
            match r.below(3) {
                0 if !doc.is_empty() && pos < doc.len() => doc[pos] = c,
                1 if pos < doc.len() => {
                    doc.remove(pos);
                }
                _ => doc.insert(pos, c),
            }
        }
        // Must not panic; whatever it accepts must be stable under a round trip.
        if let Ok(v) = parse(&doc) {
            accepted += 1;
            let again = v.to_string();
            assert_eq!(parse(again.as_bytes()).unwrap(), v);
            assert!(
                std::str::from_utf8(&doc).is_ok(),
                "accepted invalid UTF-8 {doc:?}"
            );
        }
    }
    assert!(accepted > 1000, "mutations too destructive: {accepted}");
}

#[test]
fn fuzz_random_bytes_never_panic() {
    let mut r = Rng(42);
    for _ in 0..200_000 {
        let n = r.below(24) as usize;
        let doc: Vec<u8> = (0..n)
            .map(|_| b"[]{}\"\\:,0-1e.tfn u"[r.below(18) as usize])
            .collect();
        let _ = parse(&doc);
    }
}
