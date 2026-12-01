//! C2SP x509-limbo (`tests/data/limbo/`, see its README): every testcase that applies to a
//! TLS server-authentication validator with this crate's features is run through
//! [`verify_server_chain`] and compared with the expected result. Skips and disagreements
//! are justified by the [`skip`] and [`disagreement`] tables; the summary counts are
//! asserted, so a regression (or a new disagreement) fails the test.
//!
//! Trust anchors are given system-root semantics: the testcase's `trusted_certs` go through
//! `roots::build_file` and `RootStore::from_vec`, exactly as the image's `/etc/ssl/roots.bin`
//! does (anchors are name + key, RFC 5280 6.1.1(d); an anchor whose basicConstraints says
//! cA=FALSE or whose keyUsage lacks keyCertSign is dropped). That is the path every HTTPS
//! connection takes; user-added certificates (pinned unless cA=TRUE) are covered by
//! `x509_trust.rs`.
//!
//! `LIMBO_JSON=/path/to/limbo.json cargo test -p vibe-tls --release --test x509_limbo --
//! --nocapture` runs the full upstream file instead of the committed subset (its summary is
//! printed, not asserted against the subset's counts).

use std::collections::BTreeMap;

use vibe_tls::roots::{RootStore, build_file};
use vibe_tls::x509::{CertError, ServerName, verify_server_chain};

// ---- a small JSON reader (std only) --------------------------------------------------------

#[derive(Debug, Clone)]
enum Json {
    Null,
    /// Booleans and numbers are read but not needed.
    Bool,
    Num,
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    fn get(&self, k: &str) -> Option<&Json> {
        match self {
            Json::Obj(m) => m.iter().find(|(n, _)| n == k).map(|(_, v)| v),
            _ => None,
        }
    }

    fn at(&self, k: &str) -> &Json {
        self.get(k).unwrap_or_else(|| panic!("missing key {k}"))
    }

    fn str(&self) -> &str {
        match self {
            Json::Str(s) => s,
            other => panic!("not a string: {other:?}"),
        }
    }

    fn arr(&self) -> &[Json] {
        match self {
            Json::Arr(a) => a,
            other => panic!("not an array: {other:?}"),
        }
    }

    fn is_null(&self) -> bool {
        matches!(self, Json::Null)
    }
}

struct Parser<'a> {
    b: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn parse(s: &str) -> Json {
        let mut p = Parser {
            b: s.as_bytes(),
            i: 0,
        };
        let v = p.value();
        p.ws();
        assert_eq!(p.i, p.b.len(), "trailing data in JSON");
        v
    }

    fn ws(&mut self) {
        while self.i < self.b.len() && self.b[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }

    fn eat(&mut self, c: u8) {
        self.ws();
        assert_eq!(self.b[self.i], c, "JSON: expected '{}'", c as char);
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
                    m.push((k, self.value()));
                    self.ws();
                    self.i += 1;
                    match self.b[self.i - 1] {
                        b',' => {}
                        b'}' => return Json::Obj(m),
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
                    self.i += 1;
                    match self.b[self.i - 1] {
                        b',' => {}
                        b']' => return Json::Arr(a),
                        c => panic!("JSON: unexpected '{}'", c as char),
                    }
                }
            }
            b'"' => Json::Str(self.string()),
            b't' => self.word("true", Json::Bool),
            b'f' => self.word("false", Json::Bool),
            b'n' => self.word("null", Json::Null),
            _ => {
                let s = self.i;
                while self.i < self.b.len() && b"+-0123456789.eE".contains(&self.b[self.i]) {
                    self.i += 1;
                }
                assert!(self.i > s, "JSON: bad value at {s}");
                Json::Num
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

// ---- helpers ---------------------------------------------------------------------------------

/// The DER of a PEM certificate (one block). Decoded here, without the 64 KiB cap of
/// `vibe_tls::pem`: servers send DER, and the X.509 parser's own size limit is what is under
/// test (the `pathological::nc-dos-*` certificates are 78 KB).
fn der(pem: &str) -> Vec<u8> {
    let b = pem.trim();
    assert!(b.starts_with("-----BEGIN CERTIFICATE-----"));
    let start = b.find('\n').expect("BEGIN line");
    let end = b.rfind("-----END").expect("END line");
    let mut out = Vec::new();
    let (mut acc, mut n) = (0u32, 0);
    for c in b[start..end].bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' => continue,
            _ => panic!("base64 character {c}"),
        };
        acc = acc << 6 | v as u32;
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((acc >> n) as u8);
        }
    }
    out
}

/// `YYYY-MM-DDTHH:MM:SS[.fff]+00:00` (or `Z`) as Unix seconds, fractions dropped (the
/// validator takes whole seconds).
fn unix(t: &str) -> u64 {
    let b = t.as_bytes();
    let n = |a: usize, l: usize| t[a..a + l].parse::<i64>().unwrap();
    assert!(b.len() >= 19 && b[4] == b'-' && b[10] == b'T', "time {t}");
    let mut zone = &t[19..];
    if let Some(f) = zone.strip_prefix('.') {
        let digits = f.bytes().take_while(|c| c.is_ascii_digit()).count();
        zone = &f[digits..];
    }
    assert!(zone == "+00:00" || zone == "Z", "time zone {t}");
    let (y, m, d) = (n(0, 4), n(5, 2), n(8, 2));
    // Days from civil (Howard Hinnant's algorithm).
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    (days * 86400 + n(11, 2) * 3600 + n(14, 2) * 60 + n(17, 2)) as u64
}

/// "Now" for testcases without a validation time: the pinned commit's date.
const LIMBO_NOW: &str = "2026-11-17T00:00:00Z";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// The testcase needs something this crate does not implement.
    Feature,
    /// We refuse where limbo expects success, because of a documented strict choice.
    Stricter,
    /// We accept where limbo expects failure, because the rule broken is a certificate
    /// *profile* (issuance) rule this validator does not enforce. Each entry was analysed: none
    /// lets an unauthenticated key, an unauthorised issuer or a wrong name through.
    Profile,
}

/// Why a testcase is not run (`None`: it is run).
fn skip(t: &Json) -> Option<&'static str> {
    let features: Vec<&str> = t
        .get("features")
        .filter(|f| !f.is_null())
        .map(|f| f.arr().iter().map(|x| x.str()).collect())
        .unwrap_or_default();
    if t.at("validation_kind").str() != "SERVER" {
        return Some("client validation (only server authentication is implemented)");
    }
    let eku: Vec<&str> = t
        .at("extended_key_usage")
        .arr()
        .iter()
        .map(|x| x.str())
        .collect();
    if !(eku.is_empty() || eku == ["serverAuth"]) {
        return Some("an EKU other than serverAuth requested");
    }
    if t.at("expected_peer_name").is_null() {
        return Some("no peer name (this validator always checks one)");
    }
    let pn = t.at("expected_peer_name");
    if pn.at("kind").str() == "IP" && pn.at("value").str().contains(':') {
        return Some("IPv6 peer name (IPv4 only)");
    }
    if !t.at("expected_peer_names").arr().is_empty() {
        return Some("several peer names at once (one name per connection)");
    }
    if t.get("max_chain_depth").is_some_and(|d| !d.is_null()) {
        return Some("a caller-chosen maximum chain depth (fixed limits only)");
    }
    if !t.at("key_usage").arr().is_empty() || !t.at("signature_algorithms").arr().is_empty() {
        return Some("caller-chosen key usage or signature algorithm constraints");
    }
    if features.contains(&"has-crl") {
        return Some("revocation (CRLs are not implemented)");
    }
    if features.contains(&"has-mldsa") {
        return Some("ML-DSA keys (not implemented)");
    }
    None
}

const TOO_MANY: &str = "the server sends 36 certificates: over MAX_CHAIN_CERTS (10), refused as \
     ChainTooLong before any path search (a work bound, verify.rs; real servers send 2-4)";
const LEAF_KU: &str = "the leaf (a CA certificate) has keyUsage without digitalSignature: TLS 1.3 \
     signs with the leaf's key, so its keyUsage must allow it (RFC 8446 4.4.2.2, RFC 5280 \
     4.2.1.3)";
const PSL: &str = "no Public Suffix List: a wildcard needs two labels after it, which `*.co.uk` \
     and `*.s3.amazonaws.com` have";
const AKI: &str = "authority/subject key identifiers are path-building hints, not checked \
     (webpki, Go and OpenSSL do not require them)";
const ROOT_AKI: &str = "the contents of an anchor's authorityKeyIdentifier are not checked \
     (CABF issuance rule)";
const EE_NC: &str = "NameConstraints on an end-entity certificate are ignored: nothing is \
     issued below a leaf";
const SAN_CRIT: &str = "the criticality of subjectAltName is not checked (its contents are)";
const CN: &str = "the subject CN is ignored entirely (subjectAltName only, no CN fallback), so \
     its contents cannot matter";
const RSA8: &str = "RSA moduli of 2048..=8192 bits are accepted, not only multiples of 8 (CABF \
     issuance rule)";

/// Justified disagreements by exact testcase id (a new disagreement fails the test, and an
/// entry that no longer disagrees is stale and fails it too).
const DISAGREEMENTS: &[(&str, Kind, &str)] = &[
    ("bettertls::pathbuilding::tc61", Kind::Stricter, TOO_MANY),
    ("bettertls::pathbuilding::tc62", Kind::Stricter, TOO_MANY),
    ("bettertls::pathbuilding::tc63", Kind::Stricter, TOO_MANY),
    ("bettertls::pathbuilding::tc64", Kind::Stricter, TOO_MANY),
    ("bettertls::pathbuilding::tc65", Kind::Stricter, TOO_MANY),
    ("bettertls::pathbuilding::tc66", Kind::Stricter, TOO_MANY),
    ("bettertls::pathbuilding::tc67", Kind::Stricter, TOO_MANY),
    ("bettertls::pathbuilding::tc68", Kind::Stricter, TOO_MANY),
    (
        "pathlen::validation-ignores-pathlen-in-leaf",
        Kind::Stricter,
        LEAF_KU,
    ),
    ("rfc5280::ca-as-leaf", Kind::Stricter, LEAF_KU),
    (
        "webpki::san::public-suffix-multi-label-wildcard-san",
        Kind::Feature,
        PSL,
    ),
    (
        "webpki::san::public-suffix-private-namespace-wildcard-san",
        Kind::Feature,
        PSL,
    ),
    ("rfc5280::aki::leaf-missing-aki", Kind::Profile, AKI),
    ("rfc5280::aki::intermediate-missing-aki", Kind::Profile, AKI),
    (
        "rfc5280::aki::cross-signed-root-missing-aki",
        Kind::Profile,
        AKI,
    ),
    ("rfc5280::ski::root-missing-ski", Kind::Profile, AKI),
    ("rfc5280::ski::intermediate-missing-ski", Kind::Profile, AKI),
    (
        "webpki::aki::root-with-aki-missing-keyidentifier",
        Kind::Profile,
        ROOT_AKI,
    ),
    (
        "webpki::aki::root-with-aki-authoritycertissuer",
        Kind::Profile,
        ROOT_AKI,
    ),
    (
        "webpki::aki::root-with-aki-authoritycertserialnumber",
        Kind::Profile,
        ROOT_AKI,
    ),
    (
        "webpki::aki::root-with-aki-all-fields",
        Kind::Profile,
        ROOT_AKI,
    ),
    (
        "webpki::aki::root-with-aki-ski-mismatch",
        Kind::Profile,
        ROOT_AKI,
    ),
    (
        "rfc5280::nc::permitted-dns-match-noncritical",
        Kind::Profile,
        "a non-critical NameConstraints extension is applied anyway (stronger than ignoring it); its criticality is not checked",
    ),
    (
        "rfc5280::nc::invalid-dnsname-leading-period",
        Kind::Profile,
        "a dNSName constraint base with a leading dot is read as 'proper subdomains' (Go and OpenSSL do the same; review item 3 kept it); the constraint is still applied",
    ),
    (
        "rfc5280::nc::not-allowed-in-ee-noncritical",
        Kind::Profile,
        EE_NC,
    ),
    (
        "rfc5280::nc::not-allowed-in-ee-critical",
        Kind::Profile,
        EE_NC,
    ),
    (
        "rfc5280::pc::ica-noncritical-pc",
        Kind::Profile,
        "policy extensions are not processed; a non-critical one is ignored like any unknown non-critical extension",
    ),
    (
        "rfc5280::san::noncritical-with-empty-subject",
        Kind::Profile,
        SAN_CRIT,
    ),
    (
        "webpki::san::san-critical-with-nonempty-subject",
        Kind::Profile,
        SAN_CRIT,
    ),
    (
        "rfc5280::serial::zero",
        Kind::Profile,
        "the serial number's value is not checked (a CA issuance rule)",
    ),
    (
        "rfc5280::ca-empty-subject",
        Kind::Profile,
        "DELIBERATE (owner's decision, round 2): an empty CA subject is not refused, as Go and OpenSSL; names are compared as DER bytes, so its children must carry the same empty issuer and its signature -- nothing is authenticated by the subject itself",
    ),
    (
        "rfc5280::root-missing-basic-constraints",
        Kind::Profile,
        "system-root semantics: an anchor without basicConstraints is a name + key anchor (RFC 5280 6.1.1(d); v1 roots in old bundles; round-2 decision, roots.rs). User-added certificates without cA=TRUE are pinned instead (x509_trust.rs)",
    ),
    (
        "rfc5280::root-non-critical-basic-constraints",
        Kind::Profile,
        "the criticality of basicConstraints is not checked (its contents are)",
    ),
    (
        "rfc5280::leaf-ku-keycertsign",
        Kind::Profile,
        "a leaf with keyCertSign but cA=FALSE: it cannot issue here anyway (issuers need cA=TRUE)",
    ),
    ("webpki::cn::ipv4-hex-mismatch", Kind::Profile, CN),
    ("webpki::cn::ipv4-leading-zeros-mismatch", Kind::Profile, CN),
    ("webpki::cn::punycode-not-in-san", Kind::Profile, CN),
    ("webpki::cn::utf8-vs-punycode-mismatch", Kind::Profile, CN),
    ("webpki::cn::not-in-san", Kind::Profile, CN),
    ("webpki::cn::case-mismatch", Kind::Profile, CN),
    (
        "webpki::eku::ee-anyeku",
        Kind::Profile,
        "the leaf's EKU lists serverAuth (beside anyExtendedKeyUsage): serverAuth is what is checked",
    ),
    (
        "webpki::eku::ee-critical-eku",
        Kind::Profile,
        "the criticality of extKeyUsage is not checked (its contents are)",
    ),
    (
        "webpki::eku::ee-without-eku",
        Kind::Profile,
        "an absent EKU means unrestricted (RFC 5280 4.2.1.12); CABF requires CAs to include it, validators such as Go and OpenSSL accept its absence",
    ),
    (
        "webpki::eku::root-has-eku",
        Kind::Profile,
        "an anchor's EKU is accepted when it includes serverAuth (EKU chaining applies to anchors too)",
    ),
    (
        "webpki::malformed-aia",
        Kind::Profile,
        "authorityInfoAccess is not used (non-critical, ignored)",
    ),
    (
        "webpki::forbidden-rsa-not-divisible-by-8-in-root",
        Kind::Profile,
        RSA8,
    ),
    (
        "webpki::forbidden-rsa-key-not-divisible-by-8-in-leaf",
        Kind::Profile,
        RSA8,
    ),
];

fn disagreement(id: &str) -> Option<(Kind, &'static str, &'static str)> {
    DISAGREEMENTS
        .iter()
        .find(|(p, _, _)| id == *p)
        .map(|(p, k, r)| (*k, *r, *p))
}

#[derive(Default, Debug)]
struct Summary {
    total: usize,
    run: usize,
    agree: usize,
    /// Of `agree`: limbo expected SUCCESS (and we accepted).
    agree_success: usize,
    stricter: usize,
    profile: usize,
    feature_disagree: usize,
    skipped: usize,
}

fn run_file(text: &str, strict_table: bool) -> Summary {
    let root = Parser::parse(text);
    let mut s = Summary::default();
    let mut skips: BTreeMap<&str, usize> = BTreeMap::new();
    let mut used: BTreeMap<&str, usize> = BTreeMap::new();
    let mut unexplained = Vec::new();
    for t in root.at("testcases").arr() {
        s.total += 1;
        let id = t.at("id").str();
        if let Some(why) = skip(t) {
            *skips.entry(why).or_default() += 1;
            s.skipped += 1;
            continue;
        }
        s.run += 1;
        let want = match t.at("expected_result").str() {
            "SUCCESS" => true,
            "FAILURE" => false,
            r => panic!("{id}: result {r}"),
        };
        let leaf = der(t.at("peer_certificate").str());
        let inter: Vec<Vec<u8>> = t
            .at("untrusted_intermediates")
            .arr()
            .iter()
            .map(|p| der(p.str()))
            .collect();
        let anchors: Vec<Vec<u8>> = t
            .at("trusted_certs")
            .arr()
            .iter()
            .map(|p| der(p.str()))
            .collect();
        let (file, _) = build_file(&anchors);
        let store = RootStore::from_vec(file).expect("root store");
        let mut chain: Vec<&[u8]> = vec![&leaf];
        chain.extend(inter.iter().map(|c| c.as_slice()));
        // No validation time means "now" to limbo; a fixed "now" keeps this test
        // deterministic: the date of the pinned upstream commit (its certificates were valid
        // then).
        let vt = t.at("validation_time");
        let now = if vt.is_null() {
            unix(LIMBO_NOW)
        } else {
            unix(vt.str())
        };
        let r = ServerName::parse(t.at("expected_peer_name").at("value").str())
            .and_then(|n| verify_server_chain(&chain, &n, now, &store));
        let got = r.is_ok();
        if got == want {
            s.agree += 1;
            s.agree_success += want as usize;
            continue;
        }
        let err = r.err();
        match disagreement(id) {
            Some((kind, _, p)) => {
                *used.entry(p).or_default() += 1;
                // Accepting what limbo refuses is never "stricter", refusing is never "profile".
                assert!(
                    !(got && kind == Kind::Stricter),
                    "{id}: accepted, expected FAILURE"
                );
                assert!(
                    !(!got && kind == Kind::Profile),
                    "{id}: refused, expected SUCCESS"
                );
                match kind {
                    Kind::Stricter => s.stricter += 1,
                    Kind::Profile => s.profile += 1,
                    Kind::Feature => s.feature_disagree += 1,
                }
            }
            None => unexplained.push(format!(
                "{id}: expected {}, got {err:?} -- {}",
                if want { "SUCCESS" } else { "FAILURE" },
                t.at("description").str().replace('\n', " ")
            )),
        }
    }
    for (why, n) in &skips {
        eprintln!("limbo: skipped {n:5}: {why}");
    }
    for u in &unexplained {
        eprintln!("limbo: UNEXPLAINED {u}");
    }
    if strict_table {
        assert!(
            unexplained.is_empty(),
            "{} unexplained disagreements",
            unexplained.len()
        );
        for (p, _, _) in DISAGREEMENTS {
            assert!(used.contains_key(p), "stale disagreement entry {p}");
        }
    }
    eprintln!(
        "limbo: {} testcases: run {} / agree {} ({} accepted, {} refused) / stricter by policy {} / profile rule not enforced {} / not implemented {} / skipped by feature {}",
        s.total,
        s.run,
        s.agree,
        s.agree_success,
        s.agree - s.agree_success,
        s.stricter,
        s.profile,
        s.feature_disagree,
        s.skipped
    );
    s
}

#[test]
fn limbo() {
    if let Ok(path) = std::env::var("LIMBO_JSON") {
        let text = std::fs::read_to_string(&path).unwrap();
        let s = run_file(&text, false);
        assert!(s.run >= s.agree + s.stricter + s.profile + s.feature_disagree);
        return;
    }
    let text = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/limbo/limbo-subset.json"
    ))
    .unwrap();
    let s = run_file(&text, true);
    // The committed subset's counts: a change in any of them is a regression or a fix (then
    // update the table and these numbers together).
    assert_eq!(
        (
            s.total,
            s.run,
            s.agree,
            s.stricter,
            s.profile,
            s.feature_disagree,
            s.skipped
        ),
        // Round 3: rfc5280::nc::nc-forbids-othername-noop moved from "stricter" to "agree"
        // (an otherName constraint with no otherName below it is satisfied).
        (910, 857, 810, 10, 35, 2, 53)
    );
}

#[test]
fn times() {
    assert_eq!(unix("1970-01-01T00:00:00+00:00"), 0);
    assert_eq!(unix("2024-01-01T00:00:00+00:00"), 1_704_067_200);
    assert_eq!(unix("2000-03-01T12:34:56Z"), 951_914_096);
    let _ = CertError::BadEncoding;
}
