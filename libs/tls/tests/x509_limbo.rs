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
//!
//! Refusals for a host-name mismatch are also re-run with each name of the leaf's own
//! subjectAltName (see `masked_cases`), so the rest of the validation is compared too: with
//! OpenSSL in the live test, with the recorded `masked-verdicts.txt` by default.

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
        "a system root's own EKU is not enforced (the store is the trust decision, as webpki and Mozilla's trust bits; round 3, verify.rs); a user-added CA's EKU is (roots.rs, round 4)",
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

// ---- name-masked refusals -------------------------------------------------------------------
//
// Limbo is compared by verdict only. Many agreeing refusals are host-name mismatches: the
// testcase's peer name is not in the leaf, so the validator never reaches what the case is
// about (most BetterTLS name-constraint cases). Re-running each of them with every name of
// the leaf's own subjectAltName exercises the rest of the validation; the live test compares
// those verdicts with OpenSSL's, and records ours for the default test.

/// One re-run: (testcase id, peer name taken from the leaf's SAN, our verdict).
struct Masked {
    id: String,
    name: String,
    ours: Result<(), CertError>,
    /// For the OpenSSL comparison.
    leaf: Vec<u8>,
    inter: Vec<Vec<u8>>,
    anchors: Vec<Vec<u8>>,
    now: u64,
}

/// The peer names of a leaf's own subjectAltName: dNSNames (a wildcard `*.rest` as
/// `x.rest`) and IPv4 iPAddresses; other forms (IPv6, ...) are not peer names here.
fn san_names(leaf: &[u8]) -> Vec<String> {
    let Ok(c) = vibe_tls::x509::cert::Cert::parse(leaf) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut r = vibe_tls::der::Reader::new(c.san.unwrap_or(&[]));
    while let Ok(t) = r.any() {
        let name = match t.tag {
            0x82 => {
                let s = String::from_utf8_lossy(t.value).into_owned();
                match s.strip_prefix("*.") {
                    Some(rest) => format!("x.{rest}"),
                    None => s,
                }
            }
            0x87 if t.value.len() == 4 => {
                let v = t.value;
                format!("{}.{}.{}.{}", v[0], v[1], v[2], v[3])
            }
            _ => continue,
        };
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

fn masked_cases(text: &str) -> Vec<Masked> {
    let root = Parser::parse(text);
    let mut out = Vec::new();
    for t in root.at("testcases").arr() {
        if skip(t).is_some() || t.at("expected_result").str() != "FAILURE" {
            continue;
        }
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
        let vt = t.at("validation_time");
        let now = if vt.is_null() {
            unix(LIMBO_NOW)
        } else {
            unix(vt.str())
        };
        let r = ServerName::parse(t.at("expected_peer_name").at("value").str())
            .and_then(|n| verify_server_chain(&chain, &n, now, &store));
        if !matches!(
            r,
            Err(CertError::HostnameMismatch) | Err(CertError::BadServerName)
        ) {
            continue;
        }
        for name in san_names(&leaf) {
            let Ok(n) = ServerName::parse(&name) else {
                continue; // not a name a client can ask for (e.g. `_`)
            };
            let ours = verify_server_chain(&chain, &n, now, &store).map(|_| ());
            out.push(Masked {
                id: t.at("id").str().to_string(),
                name,
                ours,
                leaf: leaf.clone(),
                inter: inter.clone(),
                anchors: anchors.clone(),
                now,
            });
        }
    }
    out
}

fn verdict_text(r: &Result<(), CertError>) -> String {
    match r {
        Ok(()) => "ok".to_string(),
        Err(e) => format!("{e:?}"),
    }
}

const MASKED_FILE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/data/limbo/masked-verdicts.txt"
);

fn subset_text() -> String {
    std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/limbo/limbo-subset.json"
    ))
    .unwrap()
}

/// Our verdicts on the committed subset's name-masked refusals, against the ones recorded
/// (and compared with OpenSSL) by `limbo_name_masked_vs_openssl`.
#[test]
fn limbo_name_masked_recorded() {
    let want = std::fs::read_to_string(MASKED_FILE).unwrap();
    let want: Vec<&str> = want.lines().filter(|l| !l.starts_with('#')).collect();
    let got: Vec<String> = masked_cases(&subset_text())
        .iter()
        .map(|m| format!("{} {} {}", m.id, m.name, verdict_text(&m.ours)))
        .collect();
    assert_eq!(got.len(), want.len(), "number of re-runs");
    for (g, w) in got.iter().zip(&want) {
        assert_eq!(g, w);
    }
    let refused_nc = got
        .iter()
        .filter(|g| g.ends_with("NameConstraintViolation"))
        .count();
    let ok = got.iter().filter(|g| g.ends_with(" ok")).count();
    eprintln!(
        "limbo name-masked re-runs: {} ({ok} accepted, {refused_nc} NameConstraintViolation)",
        got.len()
    );
    assert!(ok > 0 && refused_nc > 0);
}

/// Where OpenSSL's verdict on a re-run differs from ours, by testcase id, with the reason.
const MASKED_DIFFERS: &[(&str, &str)] = &[];

/// The live comparison (`--ignored`; OpenSSL 3+ at `$OPENSSL` or /opt/homebrew/bin/openssl):
/// every re-run through `openssl verify -x509_strict -purpose sslserver -verify_hostname`
/// (or `-verify_ip`) at the testcase's time. `LIMBO_JSON` runs the full upstream file;
/// `RECORD_LIMBO=1` (committed subset only) rewrites `masked-verdicts.txt`.
#[test]
#[ignore]
fn limbo_name_masked_vs_openssl() {
    let openssl = std::env::var("OPENSSL").unwrap_or_else(|_| "/opt/homebrew/bin/openssl".into());
    let full = std::env::var("LIMBO_JSON").ok();
    let text = match &full {
        Some(p) => std::fs::read_to_string(p).unwrap(),
        None => subset_text(),
    };
    let cases = masked_cases(&text);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/limbo-masked");
    std::fs::create_dir_all(&dir).unwrap();
    let pem = |certs: &[&Vec<u8>]| {
        let mut s = String::new();
        for c in certs {
            s.push_str("-----BEGIN CERTIFICATE-----\n");
            let b = b64(c);
            for l in b.as_bytes().chunks(64) {
                s.push_str(std::str::from_utf8(l).unwrap());
                s.push('\n');
            }
            s.push_str("-----END CERTIFICATE-----\n");
        }
        s
    };
    let (mut agree, mut differ, mut refused_nc, mut ok) = (0, Vec::new(), 0, 0);
    for m in &cases {
        let leaf = dir.join("leaf.pem");
        let anchors = dir.join("anchors.pem");
        let inter = dir.join("inter.pem");
        std::fs::write(&leaf, pem(&[&m.leaf])).unwrap();
        std::fs::write(&anchors, pem(&m.anchors.iter().collect::<Vec<_>>())).unwrap();
        let mut cmd = std::process::Command::new(&openssl);
        cmd.args(["verify", "-x509_strict", "-purpose", "sslserver", "-attime"])
            .arg(m.now.to_string());
        if m.name.parse::<std::net::Ipv4Addr>().is_ok() {
            cmd.args(["-verify_ip", &m.name]);
        } else {
            cmd.args(["-verify_hostname", &m.name]);
        }
        cmd.arg("-CAfile").arg(&anchors);
        if !m.inter.is_empty() {
            std::fs::write(&inter, pem(&m.inter.iter().collect::<Vec<_>>())).unwrap();
            cmd.arg("-untrusted").arg(&inter);
        }
        let out = cmd.arg(&leaf).output().expect("openssl");
        let theirs = out.status.success();
        ok += m.ours.is_ok() as usize;
        refused_nc += (m.ours == Err(CertError::NameConstraintViolation)) as usize;
        if theirs == m.ours.is_ok() {
            agree += 1;
            continue;
        }
        let why = MASKED_DIFFERS
            .iter()
            .find(|(id, _)| *id == m.id)
            .map(|(_, w)| *w);
        differ.push(format!(
            "{} as {}: ours {}, OpenSSL {} -- {}",
            m.id,
            m.name,
            verdict_text(&m.ours),
            if theirs {
                "ok".to_string()
            } else {
                String::from_utf8_lossy(&out.stdout).replace('\n', " ")
            },
            why.unwrap_or("UNEXPLAINED")
        ));
    }
    for d in &differ {
        eprintln!("limbo masked: {d}");
    }
    eprintln!(
        "limbo name-masked re-runs: {} ({ok} accepted, {refused_nc} NameConstraintViolation); OpenSSL agrees on {agree}, differs on {}",
        cases.len(),
        differ.len()
    );
    assert!(
        differ.iter().all(|d| !d.ends_with("UNEXPLAINED")),
        "unexplained differences with OpenSSL"
    );
    if full.is_none() && std::env::var("RECORD_LIMBO").is_ok() {
        let mut f = String::from(
            "# Our verdicts on the committed limbo subset's name-masked refusals, each re-run with\n\
             # a name of the leaf's own subjectAltName (x509_limbo.rs, limbo_name_masked_vs_openssl,\n\
             # RECORD_LIMBO=1; compared with OpenSSL when written). Format: id name verdict\n",
        );
        for m in &cases {
            f.push_str(&format!("{} {} {}\n", m.id, m.name, verdict_text(&m.ours)));
        }
        std::fs::write(MASKED_FILE, f).unwrap();
        eprintln!("wrote {MASKED_FILE}");
    }
}

fn b64(d: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in d.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}
