//! Server names, subjectAltName matching and name constraints.
//!
//! **Host names** (RFC 6125 section 6, as webpki and the CA/Browser Forum Baseline
//! Requirements 7.1.4.2 apply it): only the subjectAltName is used — no fallback to the
//! subject's common name (deprecated by RFC 6125 6.4.4, removed from Chrome, Go 1.15+,
//! webpki). A DNS server name matches a `dNSName` entry case-insensitively (ASCII; IDNs are
//! compared in their A-label form), or a wildcard entry `*.rest` whose `*` is the whole
//! leftmost label and stands for exactly one non-empty label, where `rest` has at least two
//! labels (`*.com` never matches anything: without a public-suffix list, a one-label
//! remainder is the only suffix we can tell is public). No other wildcard form matches
//! (`f*.b.c`, `a.*.c`, `*`). An IPv4 server name matches only `iPAddress` entries of 4 bytes;
//! a DNS entry never matches an IP and a wildcard never matches one.
//!
//! **Name constraints** (RFC 5280 4.2.1.10): dNSName and iPAddress subtrees, permitted and
//! excluded, applied to the DNS and IP subjectAltName entries of every certificate below the
//! constraining CA, except self-issued intermediates (RFC 5280 4.2.1.10: a CA's own rollover
//! certificate; the leaf is always checked). Under a DNS constraint, a dNSName entry that is
//! not a host name (`.example.com`, `a..b`, `a_b`; `*.` + host name is the one wildcard form)
//! cannot be placed in or out of a subtree and fails closed (both found by x509-limbo). A
//! dNSName constraint `example.com` covers `example.com` and any name
//! formed by adding labels on the left; `.example.com` (a common extension, also Go's) covers
//! only proper subdomains; the empty constraint covers everything. A wildcard entry `*.x` is
//! permitted only where every name it could stand for is, and is excluded if any could be.
//! An iPAddress constraint is an address and a contiguous mask (8 bytes for IPv4, 32 for
//! IPv6). If the permitted subtrees name a form (DNS, IP), every entry of that form must fall
//! in one of them. A dNSName base must itself be a host name (LDH labels), optionally with a
//! leading dot, or empty; any other base (`*.example.com`, a trailing dot, `_`, a backslash)
//! would silently match nothing, so it fails closed with
//! [`CertError::UnsupportedNameConstraint`], in permitted and excluded subtrees alike.
//!
//! Forms not implemented (rfc822Name, URI, otherName, x400Address, ediPartyName,
//! registeredID): a constraint applies only to names of its own form (RFC 5280 4.2.1.10), so
//! such a constraint is satisfied when the certificate below carries no subjectAltName entry
//! of that form; if it carries one, the chain fails closed with
//! [`CertError::UnsupportedNameConstraint`] (we cannot place that name). (RFC 5280 also
//! applies rfc822Name constraints to an emailAddress attribute of the subject; for a TLS
//! server, whose identity is only its DNS/IP subjectAltNames, that attribute authenticates
//! nothing, so it does not matter here.) A directoryName constraint applies to every
//! subject, so it still fails closed whatever the certificates below say, as do
//! `minimum`/`maximum` fields.

use alloc::string::String;

use super::CertError;
use crate::der::{self, Reader};

const DNS: u8 = der::context_primitive(2);
const IP: u8 = der::context_primitive(7);
/// `[4] Name` (constructed).
const DIRECTORY_NAME: u8 = 0xa4;

/// The name a client expects the server to prove.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerName {
    /// Lower-case ASCII, without a trailing dot.
    Dns(String),
    Ip([u8; 4]),
}

fn valid_label(l: &[u8]) -> bool {
    !l.is_empty() && l.len() <= 63 && l.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'-')
}

/// A syntactically valid DNS name (LDH labels, 1..=253 bytes, no trailing dot).
fn valid_dns(n: &[u8]) -> bool {
    !n.is_empty() && n.len() <= 253 && n.split(|&c| c == b'.').all(valid_label)
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = s.split('.');
    for o in &mut out {
        let p = parts.next()?;
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        if p.len() > 1 && p.starts_with('0') {
            return None; // leading zeros read as octal by some resolvers: refuse
        }
        *o = p.parse::<u8>().ok()?;
    }
    parts.next().is_none().then_some(out)
}

impl ServerName {
    /// A host from a URL or the command line: a dotted IPv4 address (four decimal octets,
    /// no leading zeros) or a DNS name (LDH labels; one trailing dot removed; upper case
    /// folded). A name whose last label is numeric must be an IPv4 address.
    pub fn parse(host: &str) -> Result<ServerName, CertError> {
        let h = host.strip_suffix('.').unwrap_or(host);
        let last_numeric = h
            .rsplit('.')
            .next()
            .is_some_and(|l| !l.is_empty() && l.bytes().all(|c| c.is_ascii_digit()));
        if last_numeric {
            return parse_ipv4(host)
                .map(ServerName::Ip)
                .ok_or(CertError::BadServerName);
        }
        if !valid_dns(h.as_bytes()) {
            return Err(CertError::BadServerName);
        }
        Ok(ServerName::Dns(h.to_ascii_lowercase()))
    }
}

/// Longest text [`describe`] returns (before the ellipsis).
const DESCRIBE_MAX: usize = 256;

/// A DER `Name` (whole TLV) as text for logs: `CN=example, O=Org, C=US`, attributes in the
/// order they appear, well-known types by their short name, others as a dotted OID; string
/// values shown as they are when printable, other bytes as `\xNN`. Best effort and bounded
/// (about `DESCRIBE_MAX` characters); never fails: malformed input gives `<malformed
/// name>` (after what could be read).
pub fn describe(name: &[u8]) -> String {
    let mut out = String::new();
    let ok = describe_into(name, &mut out).is_some();
    if out.chars().count() > DESCRIBE_MAX {
        out = out.chars().take(DESCRIBE_MAX).collect();
        out.push_str("...");
    }
    if !ok {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str("<malformed name>");
    }
    out
}

fn describe_into(name: &[u8], out: &mut String) -> Option<()> {
    let mut top = Reader::new(name);
    let mut rdns = top.sequence().ok()?;
    top.finish().ok()?;
    while !rdns.is_empty() {
        let set = rdns.tlv(der::SET).ok()?;
        let mut atvs = Reader::new(set.value);
        while !atvs.is_empty() {
            let mut atv = atvs.sequence().ok()?;
            let oid = atv.read(der::OID).ok()?;
            let value = atv.any().ok()?;
            atv.finish().ok()?;
            if !out.is_empty() {
                out.push_str(", ");
            }
            push_attr_type(oid, out);
            out.push('=');
            push_value(value.tag, value.value, out);
            if out.len() > 4 * DESCRIBE_MAX {
                return Some(());
            }
        }
    }
    Some(())
}

fn push_attr_type(oid: &[u8], out: &mut String) {
    use core::fmt::Write;
    let short = match oid {
        [0x55, 0x04, 0x03] => "CN",
        [0x55, 0x04, 0x05] => "serialNumber",
        [0x55, 0x04, 0x06] => "C",
        [0x55, 0x04, 0x07] => "L",
        [0x55, 0x04, 0x08] => "ST",
        [0x55, 0x04, 0x0a] => "O",
        [0x55, 0x04, 0x0b] => "OU",
        [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x01] => "emailAddress",
        [0x09, 0x92, 0x26, 0x89, 0x93, 0xf2, 0x2c, 0x64, 0x01, 0x19] => "DC",
        _ => "",
    };
    if !short.is_empty() {
        out.push_str(short);
        return;
    }
    // Dotted form (base-128 arcs; the first byte holds the first two arcs).
    let mut first = true;
    let mut v: u64 = 0;
    for &b in oid {
        if v > (u64::MAX >> 7) {
            out.push('?');
            return;
        }
        v = (v << 7) | (b & 0x7f) as u64;
        if b & 0x80 == 0 {
            if first {
                let (a, b) = if v < 80 {
                    (v / 40, v % 40)
                } else {
                    (2, v - 80)
                };
                let _ = write!(out, "{a}.{b}");
                first = false;
            } else {
                let _ = write!(out, ".{v}");
            }
            v = 0;
        }
    }
    if first {
        out.push('?');
    }
}

/// Characters a terminal or log viewer would not show as themselves: controls (C0, DEL, C1),
/// the backslash (the escape character), and the format characters that hide, reorder or
/// fake text — soft hyphen, Arabic letter mark, Mongolian vowel separator, zero-width and
/// directional marks, line/paragraph separators and bidi embeddings/overrides
/// (U+200B..U+200F, U+2028..U+202E), word joiner and invisible operators, bidi isolates
/// (U+2060..U+206F), the BOM, interlinear annotation marks and the tag characters. An explicit
/// table (no Unicode database): the characters Unicode classes as Cf that matter for display.
fn must_escape(c: char) -> bool {
    c.is_control()
        || c == '\\'
        || matches!(
            c as u32,
            0xad | 0x61c
                | 0x180e
                | 0x200b..=0x200f
                | 0x2028..=0x202e
                | 0x2060..=0x206f
                | 0xfeff
                | 0xfff9..=0xfffb
                | 0xe0000..=0xe007f
        )
}

/// `c`, or its escape: `\xNN` below U+0100, else `\u{XXXX}`.
fn push_escaped(c: char, out: &mut String) {
    use core::fmt::Write;
    if !must_escape(c) {
        out.push(c);
    } else if (c as u32) < 0x100 {
        let _ = write!(out, "\\x{:02x}", c as u32);
    } else {
        let _ = write!(out, "\\u{{{:04x}}}", c as u32);
    }
}

/// Untrusted text (a file name, a certificate's subject) made safe to print in a log line:
/// valid UTF-8 is kept except the characters [`must_escape`] lists (controls, `\`, format,
/// bidi and zero-width characters), which are escaped (`\xNN`, `\u{XXXX}`); invalid bytes
/// are `\xNN`. At most `max_chars` characters of output, then `...`.
pub fn escape_for_log(text: &[u8], max_chars: usize) -> String {
    use core::fmt::Write;
    let mut out = String::new();
    for chunk in text.utf8_chunks() {
        for c in chunk.valid().chars() {
            push_escaped(c, &mut out);
        }
        for b in chunk.invalid() {
            let _ = write!(out, "\\x{b:02x}");
        }
        if out.len() > 4 * max_chars + 16 {
            break; // enough to cut below; bounds the work on huge input
        }
    }
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars).collect();
        out.push_str("...");
    }
    out
}

fn push_value(tag: u8, v: &[u8], out: &mut String) {
    use core::fmt::Write;
    const UTF8: u8 = 0x0c;
    const BMP: u8 = 0x1e;
    match tag {
        UTF8 => {
            for chunk in v.utf8_chunks() {
                chunk.valid().chars().for_each(|c| push_escaped(c, out));
                for b in chunk.invalid() {
                    let _ = write!(out, "\\x{b:02x}");
                }
            }
        }
        BMP if v.len().is_multiple_of(2) => {
            for u in char::decode_utf16(v.chunks(2).map(|p| u16::from_be_bytes([p[0], p[1]]))) {
                push_escaped(u.unwrap_or(char::REPLACEMENT_CHARACTER), out);
            }
        }
        _ => v.iter().for_each(|&b| {
            if (0x20..0x7f).contains(&b) && b != b'\\' {
                out.push(b as char);
            } else {
                let _ = write!(out, "\\x{b:02x}");
            }
        }),
    }
}

/// Validates a GeneralNames list: well-formed TLVs, each with the exact tag of a GeneralName
/// alternative (RFC 5280 4.2.1.6; implicit tagging keeps the underlying type's form:
/// otherName [0], x400Address [3], directoryName [4] (a CHOICE, so EXPLICIT) and
/// ediPartyName [5] are constructed; rfc822Name [1], dNSName [2], URI [6], iPAddress [7] and
/// registeredID [8] primitive — anything else is not a GeneralName, as OpenSSL also says);
/// DNS entries printable ASCII without spaces; IP entries 4 or 16 bytes.
pub fn check_general_names(names: &[u8]) -> Result<(), CertError> {
    let mut r = Reader::new(names);
    while !r.is_empty() {
        let t = r.any().map_err(|_| CertError::BadEncoding)?;
        let ok = match t.tag {
            DNS => !t.value.is_empty() && t.value.iter().all(|&c| (0x21..0x7f).contains(&c)),
            IP => t.value.len() == 4 || t.value.len() == 16,
            0xa0 | 0xa3 | 0xa4 | 0xa5 | 0x81 | 0x86 | 0x88 => true,
            _ => false,
        };
        if !ok {
            return Err(CertError::BadEncoding);
        }
    }
    Ok(())
}

/// Calls `f(tag, value)` for each DNS and IP entry of a (checked) GeneralNames list.
fn for_each_name(
    names: &[u8],
    mut f: impl FnMut(u8, &[u8]) -> Result<(), CertError>,
) -> Result<(), CertError> {
    let mut r = Reader::new(names);
    while !r.is_empty() {
        let t = r.any().map_err(|_| CertError::BadEncoding)?;
        if t.tag == DNS || t.tag == IP {
            f(t.tag, t.value)?;
        }
    }
    Ok(())
}

/// RFC 6125 matching of one dNSName entry against a DNS server name (lower case).
fn dns_matches(entry: &[u8], host: &[u8]) -> bool {
    if let Some(rest) = entry.strip_prefix(b"*.") {
        if !valid_dns(rest) || !rest.contains(&b'.') {
            return false;
        }
        match host.iter().position(|&c| c == b'.') {
            Some(i) if i > 0 => host[i + 1..].eq_ignore_ascii_case(rest),
            _ => false,
        }
    } else {
        valid_dns(entry) && entry.eq_ignore_ascii_case(host)
    }
}

/// Whether the subjectAltName list `san` covers `name`.
pub fn san_matches(san: Option<&[u8]>, name: &ServerName) -> Result<bool, CertError> {
    let Some(san) = san else {
        return Ok(false);
    };
    let mut found = false;
    for_each_name(san, |tag, v| {
        found |= match (tag, name) {
            (DNS, ServerName::Dns(h)) => dns_matches(v, h.as_bytes()),
            (IP, ServerName::Ip(a)) => v == a,
            _ => false,
        };
        Ok(())
    })?;
    Ok(found)
}

/// `name` within the dNSName subtree `c` (RFC 5280: zero or more labels added on the left).
/// A wildcard label in `name` is compared as a literal label.
fn dns_within(name: &[u8], c: &[u8]) -> bool {
    if c.is_empty() {
        return true;
    }
    if let Some(sub) = c.strip_prefix(b".") {
        return name.len() > sub.len() + 1
            && name[name.len() - sub.len()..].eq_ignore_ascii_case(sub)
            && name[name.len() - sub.len() - 1] == b'.';
    }
    if name.eq_ignore_ascii_case(c) {
        return true;
    }
    name.len() > c.len()
        && name[name.len() - c.len()..].eq_ignore_ascii_case(c)
        && name[name.len() - c.len() - 1] == b'.'
}

/// Could the wildcard entry `*.rest` stand for a name in subtree `c`?
fn wildcard_may_hit(rest: &[u8], c: &[u8]) -> bool {
    // A name `x.rest` is in the subtree if `rest` (with one label added) is, or if `c` is
    // itself `label.rest` (exactly one label more than `rest`).
    let probe_ok = {
        let mut probe = alloc::vec::Vec::with_capacity(rest.len() + 2);
        probe.extend_from_slice(b"a.");
        probe.extend_from_slice(rest);
        dns_within(&probe, c)
    };
    let c = c.strip_prefix(b".").unwrap_or(c);
    probe_ok
        || matches!(c.iter().position(|&b| b == b'.'),
            Some(i) if i > 0 && c[i + 1..].eq_ignore_ascii_case(rest))
}

fn ip_within(addr: &[u8], c: &[u8]) -> bool {
    let n = addr.len();
    c.len() == 2 * n && (0..n).all(|i| addr[i] & c[n + i] == c[i] & c[n + i])
}

fn valid_mask(m: &[u8]) -> bool {
    let mut ended = false;
    for &b in m {
        if ended && b != 0 {
            return false;
        }
        if b != 0xff {
            if b.leading_ones() + b.trailing_zeros() != 8 {
                return false;
            }
            ended = true;
        }
    }
    true
}

/// A dNSName constraint base this module can apply: empty (every name), or LDH labels
/// (1..=63 bytes each, 253 in all) with an optional leading dot (proper subdomains only).
fn valid_dns_base(b: &[u8]) -> bool {
    b.is_empty() || valid_dns(b.strip_prefix(b".").unwrap_or(b))
}

/// One GeneralSubtree list (`[0]` permitted or `[1]` excluded contents): calls `f(tag, base)`
/// for each subtree, refusing forms and fields we do not implement.
fn subtrees(list: &[u8], mut f: impl FnMut(u8, &[u8])) -> Result<(), CertError> {
    let mut r = Reader::new(list);
    if r.is_empty() {
        return Err(CertError::BadEncoding); // SIZE (1..MAX)
    }
    while !r.is_empty() {
        let mut st = r.sequence().map_err(|_| CertError::BadEncoding)?;
        let base = st.any().map_err(|_| CertError::BadEncoding)?;
        if !st.is_empty() {
            return Err(CertError::UnsupportedNameConstraint); // minimum / maximum
        }
        match base.tag {
            DNS if valid_dns_base(base.value) => f(DNS, base.value),
            // A base that is not a host name (`*.x`, `x.`, `x\`, `_x`, ...) would match
            // nothing, silently: fail closed instead.
            DNS => return Err(CertError::UnsupportedNameConstraint),
            IP if (base.value.len() == 8 && valid_mask(&base.value[4..]))
                || (base.value.len() == 32 && valid_mask(&base.value[16..])) =>
            {
                f(IP, base.value)
            }
            IP => return Err(CertError::BadEncoding),
            // directoryName ([4]): applies to subjects, not implemented: fail closed.
            DIRECTORY_NAME => return Err(CertError::UnsupportedNameConstraint),
            // The other forms, with their exact tags (otherName, rfc822Name, x400Address,
            // ediPartyName, URI, registeredID): reported by tag number, checked against the
            // SAN entries. Anything else is not a GeneralName.
            t @ (0xa0 | 0x81 | 0xa3 | 0xa5 | 0x86 | 0x88) => f(t & 0x1f, base.value),
            _ => return Err(CertError::BadEncoding),
        }
    }
    Ok(())
}

/// Checks the subjectAltName entries `san` of a certificate below a CA whose
/// NameConstraints contents are `nc`.
pub fn check_name_constraints(nc: &[u8], san: Option<&[u8]>) -> Result<(), CertError> {
    let mut r = Reader::new(nc);
    let permitted = r
        .optional(der::context(0))
        .map_err(|_| CertError::BadEncoding)?;
    let excluded = r
        .optional(der::context(1))
        .map_err(|_| CertError::BadEncoding)?;
    r.finish().map_err(|_| CertError::BadEncoding)?;
    if permitted.is_none() && excluded.is_none() {
        return Err(CertError::BadEncoding); // RFC 5280: at least one MUST be present
    }
    // Validate both lists first, so a malformed or directoryName constraint fails even for
    // a leaf without SANs. `other`: the tag numbers of the unimplemented forms constrained.
    let (mut perm_dns, mut perm_ip) = (false, false);
    let mut other = 0u32;
    if let Some(p) = permitted {
        subtrees(p, |t, _| {
            perm_dns |= t == DNS;
            perm_ip |= t == IP;
            if t != DNS && t != IP {
                other |= 1 << t;
            }
        })?;
    }
    if let Some(e) = excluded {
        subtrees(e, |t, _| {
            if t != DNS && t != IP {
                other |= 1 << t;
            }
        })?;
    }
    let Some(san) = san else {
        return Ok(());
    };
    // An entry of a constrained form we cannot check: fail closed (module docs).
    if other != 0 {
        let mut r = Reader::new(san);
        while !r.is_empty() {
            let t = r.any().map_err(|_| CertError::BadEncoding)?;
            if t.tag != DNS && t.tag != IP && other & (1 << (t.tag & 0x1f)) != 0 {
                return Err(CertError::UnsupportedNameConstraint);
            }
        }
    }
    let mut excl_dns = false;
    if let Some(e) = excluded {
        subtrees(e, |t, _| excl_dns |= t == DNS)?;
    }
    for_each_name(san, |tag, v| {
        let wildcard = if tag == DNS {
            v.strip_prefix(b"*.")
        } else {
            None
        };
        // A dNSName that is not a host name (`.example.com`, `a..b`, `x_y`) cannot be
        // placed in or out of a DNS subtree: under DNS constraints it fails closed (RFC 5280
        // 4.2.1.10: every name of the form must lie within the permitted subtrees).
        if tag == DNS && (perm_dns || excl_dns) && !valid_dns(wildcard.unwrap_or(v)) {
            return Err(CertError::NameConstraintViolation);
        }
        if let Some(e) = excluded {
            let mut hit = false;
            subtrees(e, |t, c| {
                if t == tag {
                    hit |= match (tag, wildcard) {
                        (DNS, Some(rest)) => wildcard_may_hit(rest, c) || dns_within(v, c),
                        (DNS, None) => dns_within(v, c),
                        _ => ip_within(v, c),
                    };
                }
            })?;
            if hit {
                return Err(CertError::NameConstraintViolation);
            }
        }
        if let Some(p) = permitted
            && ((tag == DNS && perm_dns) || (tag == IP && perm_ip))
        {
            let mut ok = false;
            subtrees(p, |t, c| {
                if t == tag {
                    ok |= if tag == DNS {
                        dns_within(v, c)
                    } else {
                        ip_within(v, c)
                    };
                }
            })?;
            if !ok {
                return Err(CertError::NameConstraintViolation);
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dns(s: &str) -> ServerName {
        ServerName::parse(s).unwrap()
    }

    #[test]
    fn server_names() {
        assert_eq!(dns("Example.COM."), ServerName::Dns("example.com".into()));
        assert_eq!(dns("10.0.2.2"), ServerName::Ip([10, 0, 2, 2]));
        assert_eq!(
            dns("xn--bcher-kva.example"),
            ServerName::Dns("xn--bcher-kva.example".into())
        );
        for bad in [
            "",
            ".",
            "a..b",
            "a.b..",
            "010.0.0.1",
            "1.2.3",
            "1.2.3.4.5",
            "256.1.1.1",
            "a_b.c",
            "a b",
            "*.example.com",
            "ex\u{e9}.com",
            "1.2.3.4.",
            "a.123",
        ] {
            assert!(ServerName::parse(bad).is_err(), "{bad:?}");
        }
        let long = "a".repeat(64);
        assert!(ServerName::parse(&long).is_err());
    }

    #[test]
    fn wildcards() {
        let m = |e: &str, h: &str| dns_matches(e.as_bytes(), h.as_bytes());
        assert!(m("example.com", "example.com"));
        assert!(m("EXAMPLE.com", "example.com"));
        assert!(m("*.example.com", "www.example.com"));
        assert!(!m("*.example.com", "example.com"));
        assert!(!m("*.example.com", "a.b.example.com"));
        assert!(!m("*.com", "example.com"));
        assert!(!m("*", "example"));
        assert!(!m("f*.example.com", "foo.example.com"));
        assert!(!m("*o.example.com", "foo.example.com"));
        assert!(!m("a.*.example.com", "a.b.example.com"));
        assert!(!m("*.*.example.com", "a.b.example.com"));
        assert!(!m("xn--*.example.com", "xn--abc.example.com"));
        assert!(m("*.xn--bcher-kva.example", "www.xn--bcher-kva.example"));
        assert!(!m("example.com.", "example.com"));
        assert!(!m("*.example.com", ".example.com"));
        assert!(!m("ex ample.com", "ex ample.com"));
    }

    #[test]
    fn constraint_matching() {
        assert!(dns_within(b"a.example.com", b"example.com"));
        assert!(dns_within(b"example.com", b"example.com"));
        assert!(!dns_within(b"badexample.com", b"example.com"));
        assert!(!dns_within(b"example.com", b".example.com"));
        assert!(dns_within(b"a.example.com", b".example.com"));
        assert!(dns_within(b"anything", b""));
        assert!(wildcard_may_hit(b"example.com", b"www.example.com"));
        assert!(wildcard_may_hit(b"example.com", b"example.com"));
        assert!(!wildcard_may_hit(b"example.com", b"a.b.example.com"));
        assert!(!wildcard_may_hit(b"example.com", b"other.com"));
        assert!(ip_within(&[10, 1, 2, 3], &[10, 0, 0, 0, 255, 0, 0, 0]));
        assert!(!ip_within(&[11, 1, 2, 3], &[10, 0, 0, 0, 255, 0, 0, 0]));
        assert!(valid_mask(&[255, 255, 240, 0]));
        assert!(!valid_mask(&[255, 0, 255, 0]));
        assert!(!valid_mask(&[255, 0b1011_0000, 0, 0]));
    }

    fn tlv(tag: u8, v: &[u8]) -> alloc::vec::Vec<u8> {
        let mut o = alloc::vec![tag, v.len() as u8];
        o.extend_from_slice(v);
        o
    }

    fn subtree(base: &[u8]) -> alloc::vec::Vec<u8> {
        tlv(der::SEQUENCE, base)
    }

    fn nc(permitted: &[&[u8]], excluded: &[&[u8]]) -> alloc::vec::Vec<u8> {
        let mut o = alloc::vec::Vec::new();
        if !permitted.is_empty() {
            o.extend(tlv(der::context(0), &permitted.concat()));
        }
        if !excluded.is_empty() {
            o.extend(tlv(der::context(1), &excluded.concat()));
        }
        o
    }

    #[test]
    fn name_constraints() {
        let dns = |s: &str| tlv(DNS, s.as_bytes());
        let ip = |b: &[u8]| tlv(IP, b);
        let san = |parts: &[&[u8]]| parts.concat();
        let p_test = subtree(&dns("test"));
        let p_net = subtree(&ip(&[10, 0, 0, 0, 255, 0, 0, 0]));
        let leaf = san(&[&dns("a.test"), &ip(&[10, 1, 2, 3])]);
        let check = |n: &[u8], s: &[u8]| check_name_constraints(n, Some(s));
        assert_eq!(check(&nc(&[&p_test, &p_net], &[]), &leaf), Ok(()));
        // Permitted DNS only: IP entries are unconstrained, and vice versa.
        assert_eq!(check(&nc(&[&p_test], &[]), &leaf), Ok(()));
        assert_eq!(check(&nc(&[&p_net], &[]), &leaf), Ok(()));
        assert_eq!(
            check(&nc(&[&subtree(&dns("other"))], &[]), &leaf),
            Err(CertError::NameConstraintViolation)
        );
        assert_eq!(
            check(
                &nc(&[&subtree(&ip(&[11, 0, 0, 0, 255, 0, 0, 0]))], &[]),
                &leaf
            ),
            Err(CertError::NameConstraintViolation)
        );
        assert_eq!(
            check(
                &nc(&[], &[&subtree(&ip(&[10, 1, 0, 0, 255, 255, 0, 0]))]),
                &leaf
            ),
            Err(CertError::NameConstraintViolation)
        );
        assert_eq!(
            check(&nc(&[], &[&subtree(&dns(".test"))]), &leaf),
            Err(CertError::NameConstraintViolation)
        );
        assert_eq!(check(&nc(&[], &[&subtree(&dns("b.test"))]), &leaf), Ok(()));
        // An IPv6 constraint does not cover an IPv4 entry, so a permitted list with only
        // IPv6 refuses it.
        let v6 = subtree(&ip(&[0u8; 32]));
        assert_eq!(
            check(&nc(&[&v6], &[]), &leaf),
            Err(CertError::NameConstraintViolation)
        );
        // No SAN at all: nothing to check (the host name check needs one anyway).
        assert_eq!(check_name_constraints(&nc(&[&p_test], &[]), None), Ok(()));
        // Malformed or unsupported constraints fail even without names to check.
        assert_eq!(
            check_name_constraints(&[], None),
            Err(CertError::BadEncoding)
        );
        let with_min = tlv(
            der::SEQUENCE,
            &[dns("test"), tlv(der::context_primitive(0), &[0])].concat(),
        );
        assert_eq!(
            check_name_constraints(&nc(&[&with_min], &[]), None),
            Err(CertError::UnsupportedNameConstraint)
        );
        // Unimplemented forms: satisfied without an entry of that form below, fail closed
        // with one (RFC 5280 4.2.1.10: a constraint applies to names of its own form).
        let email = subtree(&tlv(der::context_primitive(1), b"a@test"));
        let uri = subtree(&tlv(der::context_primitive(6), b"test"));
        let other_name = subtree(&tlv(0xa0, &[0x06, 0x01, 0x2a, 0xa0, 0x02, 0x0c, 0x00]));
        let dns_san = dns("a.test");
        let email_san = tlv(der::context_primitive(1), b"x@a.test");
        let uri_san = tlv(der::context_primitive(6), b"https://a.test/");
        for (c, bad_san) in [(&email, &email_san), (&uri, &uri_san)] {
            for list in [nc(&[c], &[]), nc(&[], &[c])] {
                assert_eq!(check_name_constraints(&list, None), Ok(()));
                assert_eq!(check_name_constraints(&list, Some(&dns_san)), Ok(()));
                assert_eq!(
                    check_name_constraints(
                        &list,
                        Some(&[dns_san.clone(), bad_san.clone()].concat())
                    ),
                    Err(CertError::UnsupportedNameConstraint)
                );
            }
        }
        assert_eq!(
            check_name_constraints(&nc(&[&other_name], &[]), Some(&dns_san)),
            Ok(())
        );
        // An email constraint says nothing about a URI entry, and the reverse.
        assert_eq!(
            check_name_constraints(&nc(&[], &[&email]), Some(&uri_san)),
            Ok(())
        );
        assert_eq!(
            check_name_constraints(&nc(&[&uri], &[]), Some(&email_san)),
            Ok(())
        );
        // DNS constraints next to an email one still apply.
        let p_dns = subtree(&dns("b.test"));
        assert_eq!(
            check_name_constraints(&nc(&[&p_dns, &email], &[]), Some(&dns_san)),
            Err(CertError::NameConstraintViolation)
        );
        // A base that is no GeneralName (a constructed dNSName tag) is malformed.
        let constructed_dns = subtree(&tlv(0xa2, b""));
        assert_eq!(
            check_name_constraints(&nc(&[&constructed_dns], &[]), Some(&dns_san)),
            Err(CertError::BadEncoding)
        );
        // directoryName constraints still fail closed, names or not.
        let dir = subtree(&tlv(0xa4, &[0x30, 0x00]));
        for list in [nc(&[&dir], &[]), nc(&[], &[&dir])] {
            assert_eq!(
                check_name_constraints(&list, None),
                Err(CertError::UnsupportedNameConstraint)
            );
        }
        let bad_mask = subtree(&ip(&[10, 0, 0, 0, 255, 0, 255, 0]));
        assert_eq!(
            check_name_constraints(&nc(&[&bad_mask], &[]), None),
            Err(CertError::BadEncoding)
        );
        let mut v6 = [0u8; 32];
        v6[16] = 0xff;
        v6[18] = 0xff;
        assert_eq!(
            check_name_constraints(&nc(&[&subtree(&ip(&v6))], &[]), None),
            Err(CertError::BadEncoding)
        );
        let bad_len = subtree(&ip(&[10, 0, 0, 0]));
        assert_eq!(
            check_name_constraints(&nc(&[&bad_len], &[]), None),
            Err(CertError::BadEncoding)
        );
        assert_eq!(
            check_name_constraints(&tlv(der::context(0), &[]), None),
            Err(CertError::BadEncoding)
        );
    }

    #[test]
    fn general_names() {
        let ok = [
            tlv(DNS, b"a.test"),
            tlv(IP, &[1, 2, 3, 4]),
            tlv(0x86, b"https://x"),
        ]
        .concat();
        assert_eq!(check_general_names(&ok), Ok(()));
        for bad in [
            tlv(DNS, b""),
            tlv(DNS, b"a test"),
            tlv(DNS, &[0x61, 0xc3, 0xa9]),
            tlv(IP, &[1, 2, 3]),
            alloc::vec![0x82, 0x05, b'a'],
        ] {
            assert_eq!(check_general_names(&bad), Err(CertError::BadEncoding));
        }
        let host = ServerName::parse("a.test").unwrap();
        assert_eq!(san_matches(Some(&ok), &host), Ok(true));
        assert_eq!(san_matches(None, &host), Ok(false));
        assert_eq!(
            san_matches(Some(&ok), &ServerName::Ip([1, 2, 3, 4])),
            Ok(true)
        );
        assert_eq!(
            san_matches(Some(&ok), &ServerName::Ip([1, 2, 3, 5])),
            Ok(false)
        );
    }
}
