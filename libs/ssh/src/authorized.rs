//! `authorized_keys` as a list to show and edit (Settings → Remote Login), on the very same
//! per-line rule `sshd` uses ([`keys::parse_public_line`], at most [`AuthorizedKeys::MAX`]
//! keys): [`AuthorizedKeys::parse`] is built on [`entries`], so the page and the server can
//! never disagree about which lines grant a login.
//!
//! The file is bytes: each line is judged on its own. A line that is not valid UTF-8 anywhere,
//! its comment included, grants nothing ([`Skipped::NotText`]): `sshd` logs it, Settings
//! lists it as refused (and removable); the other lines are judged as usual. (OpenSSH would
//! accept such a line with a Latin-1 comment: deliberately stricter.) A comment line (`#`) is
//! a comment whatever bytes follow.
//!
//! Edits are bytes in, bytes out: [`add`] appends one checked line, [`remove`] drops one line
//! named by its number *and* its exact bytes (a file changed underneath is refused, never
//! edited at the wrong place). Every other byte stays: comments, blank lines, refused lines,
//! line endings. Files over [`MAX_LEN`] are refused as a whole (`sshd` reads no key from them).
//!
//! What a user pastes is checked by [`check_new`]: one `ssh-ed25519` key without options. A
//! private key pasted by mistake (with or without its marker lines) is recognised and refused
//! ([`AddError::PrivateKey`]); nothing here keeps, returns or formats its text.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::keys::{self, AuthorizedKeys, Skipped};
use crate::wire::base64_decode;

/// Largest `authorized_keys` read (`sshd` reads no key from a larger file).
pub const MAX_LEN: usize = 64 * 1024;
/// Longest line [`check_new`] accepts (an Ed25519 line is about 100 bytes plus its comment).
pub const MAX_LINE: usize = 1024;

/// One line of the file that is neither blank nor a comment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    /// 1-based line number.
    pub line: usize,
    /// The line's bytes as in the file, without its line ending.
    pub raw: &'a [u8],
    /// The key it grants, or why it grants nothing.
    pub key: Result<[u8; 32], Skipped>,
}

impl<'a> Entry<'a> {
    /// The line as text (`None`: not valid UTF-8).
    pub fn text(&self) -> Option<&'a str> {
        core::str::from_utf8(self.raw).ok()
    }

    /// The first word (`ssh-ed25519`, `ssh-rsa`, or an option list); empty if not text.
    pub fn key_type(&self) -> &'a str {
        self.text()
            .and_then(|t| t.split_ascii_whitespace().next())
            .unwrap_or("")
    }

    /// The comment after the key (empty if none or not text).
    pub fn comment(&self) -> &'a str {
        let Some(t) = self.text() else { return "" };
        let mut rest = t.trim();
        for _ in 0..2 {
            rest = rest.trim_start();
            rest = &rest[rest
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(rest.len())..];
        }
        rest.trim()
    }

    /// OpenSSH's fingerprint of the key (`SHA256:...`), for a usable line.
    pub fn fingerprint(&self) -> Option<String> {
        self.key.as_ref().ok().map(keys::fingerprint)
    }
}

/// The lines (bytes, `\n`-separated, `\r\n` accepted) of `file`, with their line ending.
fn lines(file: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    file.split_inclusive(|&b| b == b'\n').map(|l| {
        let body = l.strip_suffix(b"\n").unwrap_or(l);
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        (body, &l[body.len()..])
    })
}

/// The lines that are not blank or comments, as `sshd` sees them.
pub fn entries<T: AsRef<[u8]> + ?Sized>(file: &T) -> Vec<Entry<'_>> {
    let mut out = Vec::new();
    let mut usable = 0;
    for (i, (raw, _)) in lines(file.as_ref()).enumerate() {
        let t = raw.trim_ascii();
        if t.is_empty() || t[0] == b'#' {
            continue;
        }
        let key = match core::str::from_utf8(t) {
            Err(_) => Err(Skipped::NotText),
            Ok(s) if s.trim().is_empty() => continue,
            Ok(s) => match keys::parse_public_line(s.trim()) {
                Ok(_) if usable >= AuthorizedKeys::MAX => Err(Skipped::TooMany),
                Ok(k) => {
                    usable += 1;
                    Ok(k)
                }
                Err(e) => Err(e),
            },
        };
        out.push(Entry {
            line: i + 1,
            raw,
            key,
        });
    }
    out
}

/// Why a pasted or chosen key was not added.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddError {
    Empty,
    /// The text is (or contains) a private key. Refused, and never kept or shown.
    PrivateKey,
    /// More than one line (a whole `authorized_keys` file, a key split by the paste...).
    SeveralLines,
    /// Several keys on one line (pasted lines joined by the single-line field): the comment
    /// of the first holds another key.
    SeveralKeys,
    /// The line starts with options (`from=`, `command=`...): `sshd` refuses those lines.
    Options,
    /// Another key type (RSA, ECDSA, security keys, certificates).
    UnsupportedType,
    /// Not a valid `ssh-ed25519` public key line (or a control character in it).
    Malformed,
    /// That key is already in the file.
    Duplicate,
    /// The file already has [`AuthorizedKeys::MAX`] usable keys.
    TooMany,
    /// The file is larger than [`MAX_LEN`] (or would be): edit it by hand.
    FileTooLarge,
}

impl fmt::Display for AddError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            AddError::Empty => "Paste a public key first.",
            AddError::PrivateKey => {
                "This is a private key: it was not added. Keep it secret; add the matching public key (the .pub file) instead."
            }
            AddError::SeveralLines | AddError::SeveralKeys => {
                "This text holds several keys: add them one at a time."
            }
            AddError::Options => {
                "Key options (from=, command=...) are not supported: paste the key line without them."
            }
            AddError::UnsupportedType => {
                "Only ssh-ed25519 keys are supported (make one with ssh-keygen -t ed25519)."
            }
            AddError::Malformed => "This is not a valid ssh-ed25519 public key line.",
            AddError::Duplicate => "This key is already in the list.",
            AddError::TooMany => "The list is full (64 keys): remove one first.",
            AddError::FileTooLarge => {
                "authorized_keys is too large to edit here (64 KiB at most)."
            }
        })
    }
}

/// The base64 of `openssh-key-v1\0`, how every OpenSSH private key file's body starts.
const OPENSSH_PRIVATE_BODY: &str = "b3BlbnNzaC1rZXktdjE";

/// Whether `text` holds private key material: PEM/OpenSSH/PuTTY private key markers, or an
/// OpenSSH private key body pasted without its marker lines.
pub fn looks_private(text: &str) -> bool {
    text.contains("PRIVATE KEY")
        || text.contains("PuTTY-User-Key-File")
        || text.contains(OPENSSH_PRIVATE_BODY)
}

/// Whether `w` names an SSH key type (as the first word of a public key line).
fn key_type_word(w: &str) -> bool {
    w.starts_with("ssh-") || w.starts_with("ecdsa-") || w.starts_with("sk-")
}

/// Whether a comment holds another key (`TYPE BASE64` with a plausible blob).
fn holds_key(comment: &str) -> bool {
    let words: Vec<&str> = comment.split_ascii_whitespace().collect();
    words
        .windows(2)
        .any(|w| key_type_word(w[0]) && base64_decode(w[1]).is_some_and(|b| b.len() >= 16))
}

/// Checks one key line given by the user: the key, and the line to store (trimmed).
pub fn check_new(input: &str) -> Result<([u8; 32], &str), AddError> {
    if looks_private(input) {
        return Err(AddError::PrivateKey);
    }
    let t = input.trim();
    if t.is_empty() {
        return Err(AddError::Empty);
    }
    if t.contains('\n') || t.contains('\r') {
        return Err(AddError::SeveralLines);
    }
    if t.len() > MAX_LINE || t.chars().any(|c| c.is_control() && c != '\t') {
        return Err(AddError::Malformed);
    }
    let k = match keys::parse_public_line(t) {
        Ok(k) => k,
        Err(Skipped::Options) => return Err(AddError::Options),
        Err(Skipped::UnsupportedType) => return Err(AddError::UnsupportedType),
        Err(_) => return Err(AddError::Malformed),
    };
    let e = Entry {
        line: 1,
        raw: t.as_bytes(),
        key: Ok(k),
    };
    if holds_key(e.comment()) {
        return Err(AddError::SeveralKeys);
    }
    Ok((k, t))
}

/// `file` with the key line `input` appended (see [`check_new`]). The new line uses the
/// file's line ending; a missing final line ending is added first.
pub fn add(file: &[u8], input: &str) -> Result<Vec<u8>, AddError> {
    let (key, line) = check_new(input)?;
    if file.len() > MAX_LEN {
        return Err(AddError::FileTooLarge);
    }
    let list = entries(file);
    if list.iter().any(|e| e.key == Ok(key)) {
        return Err(AddError::Duplicate);
    }
    if list.iter().filter(|e| e.key.is_ok()).count() >= AuthorizedKeys::MAX {
        return Err(AddError::TooMany);
    }
    let crlf = lines(file).next().is_some_and(|(_, eol)| eol == b"\r\n");
    let eol: &[u8] = if crlf { b"\r\n" } else { b"\n" };
    let mut out = Vec::with_capacity(file.len() + line.len() + 2);
    out.extend_from_slice(file);
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.extend_from_slice(eol);
    }
    out.extend_from_slice(line.as_bytes());
    out.extend_from_slice(eol);
    if out.len() > MAX_LEN {
        return Err(AddError::FileTooLarge);
    }
    Ok(out)
}

/// `file` without line `line` (1-based), if that line is still exactly `raw`; `None` if the
/// file changed (the caller re-reads and shows it again).
pub fn remove(file: &[u8], line: usize, raw: &[u8]) -> Option<Vec<u8>> {
    if raw.trim_ascii().is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(file.len());
    let mut found = false;
    for (i, (body, eol)) in lines(file).enumerate() {
        if i + 1 == line && body == raw {
            found = true;
        } else {
            out.extend_from_slice(body);
            out.extend_from_slice(eol);
        }
    }
    found.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HostKey;
    use crate::keys::openssh_line;
    use alloc::format;

    fn key(n: u8) -> HostKey {
        HostKey::from_seed(&[n; 32])
    }

    fn line(n: u8, comment: &str) -> String {
        openssh_line(key(n).public(), comment)
    }

    fn s(v: Result<Vec<u8>, AddError>) -> Result<String, AddError> {
        v.map(|b| String::from_utf8(b).unwrap())
    }

    #[test]
    fn entries_match_sshd() {
        let text = format!(
            "# keys\r\n\r\n{}\r\nno-pty {}\r\nssh-rsa AAAAB3NzaC1yc2E= old\r\n  {}  \r\nssh-ed25519 AAAA!!",
            line(1, "laptop"),
            line(2, "x"),
            line(3, "")
        );
        let e = entries(&text);
        assert_eq!(e.len(), 5);
        assert_eq!(
            (e[0].line, e[0].key_type(), e[0].comment()),
            (3, "ssh-ed25519", "laptop")
        );
        assert_eq!(e[0].key, Ok(*key(1).public()));
        assert_eq!(e[0].fingerprint().unwrap(), key(1).fingerprint());
        assert_eq!(e[1].key, Err(Skipped::Options));
        assert_eq!(
            (e[2].key, e[2].comment()),
            (Err(Skipped::UnsupportedType), "old")
        );
        assert_eq!((e[3].line, e[3].comment()), (6, ""));
        assert_eq!(e[4].key, Err(Skipped::Malformed));
        // The usable keys are exactly what sshd accepts.
        let (k, skipped) = AuthorizedKeys::parse(&text);
        assert_eq!(k.len(), e.iter().filter(|e| e.key.is_ok()).count());
        let refused: Vec<(usize, Skipped)> = e
            .iter()
            .filter_map(|e| e.key.err().map(|s| (e.line, s)))
            .collect();
        assert_eq!(skipped, refused);
    }

    /// Bytes that are not UTF-8: only the lines holding them are refused; a comment stays a
    /// comment; the server's parser and the page's list agree on every byte string.
    #[test]
    fn non_utf8_lines_are_refused_alone() {
        let mut f = Vec::new();
        f.extend_from_slice(line(1, "good").as_bytes());
        f.extend_from_slice(b"\n# caf\xe9\n");
        f.extend_from_slice(line(2, "caf").as_bytes());
        f.extend_from_slice(b"\xe9\n\xff\xfe\n");
        f.extend_from_slice(line(3, "last").as_bytes());
        let e = entries(&f);
        assert_eq!(e.len(), 4);
        assert_eq!(e[0].key, Ok(*key(1).public()));
        assert_eq!((e[1].line, e[1].key), (3, Err(Skipped::NotText)));
        assert_eq!((e[1].key_type(), e[1].comment()), ("", ""));
        assert_eq!((e[2].line, e[2].key), (4, Err(Skipped::NotText)));
        assert_eq!(e[3].key, Ok(*key(3).public()));
        let (k, skipped) = AuthorizedKeys::parse(&f);
        assert_eq!(k.len(), 2);
        assert!(k.contains(key(1).public()) && k.contains(key(3).public()));
        assert!(!k.contains(key(2).public()));
        assert_eq!(skipped, [(3, Skipped::NotText), (4, Skipped::NotText)]);
        // A refused line can be removed, by its bytes.
        let out = remove(&f, e[1].line, e[1].raw).unwrap();
        assert_eq!(entries(&out).len(), 3);
        // Adding keeps the other bytes.
        let out = add(&f, &line(4, "")).unwrap();
        assert!(out.starts_with(&f));
        // Agreement on many byte strings (pseudo-random lines from a fixed pool).
        let pool: Vec<Vec<u8>> = alloc::vec![
            line(5, "a").into_bytes(),
            line(6, "").into_bytes(),
            b"# \xc3\x28 comment".to_vec(),
            b"\xc3\x28".to_vec(),
            [line(7, "x").as_bytes(), b"\x80"].concat(),
            b"   ".to_vec(),
            b"ssh-rsa AAAA x".to_vec(),
            b"\r".to_vec(),
            b"no-pty ssh-ed25519 AAAA".to_vec(),
            line(5, "dup").into_bytes(),
            "\u{a0}".as_bytes().to_vec(),
        ];
        let mut x = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..2000 {
            let mut f = Vec::new();
            for _ in 0..(x % 9) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                f.extend_from_slice(&pool[(x % pool.len() as u64) as usize]);
                f.extend_from_slice(if x & 64 == 0 { b"\n" } else { b"\r\n" });
            }
            let (k, skipped) = AuthorizedKeys::parse(&f);
            let e = entries(&f);
            let ok: Vec<[u8; 32]> = e.iter().filter_map(|e| e.key.ok()).collect();
            assert_eq!(ok.len(), k.len());
            assert!(ok.iter().all(|key| k.contains(key)));
            assert_eq!(skipped.len(), e.len() - ok.len());
        }
    }

    #[test]
    fn comments_with_spaces_and_tabs() {
        let l = format!("{}\tmy key  two", line(4, ""));
        let e = entries(&l);
        assert_eq!(e[0].comment(), "my key  two");
    }

    #[test]
    fn add_checks_and_appends() {
        let f = format!("# mine\n{}\n", line(1, "a"));
        let out = s(add(f.as_bytes(), &format!("  {}  \n", line(2, "b@host")))).unwrap();
        assert_eq!(out, format!("{f}{}\n", line(2, "b@host")));
        assert_eq!(
            add(out.as_bytes(), &line(2, "other comment")),
            Err(AddError::Duplicate)
        );
        assert_eq!(
            s(add(b"", &line(5, ""))).unwrap(),
            format!("{}\n", line(5, ""))
        );
        // No final newline, CRLF kept.
        let f = format!("# x\r\n{}", line(1, ""));
        assert_eq!(
            s(add(f.as_bytes(), &line(2, ""))).unwrap(),
            format!("# x\r\n{}\r\n{}\r\n", line(1, ""), line(2, ""))
        );
    }

    #[test]
    fn add_refusals() {
        assert_eq!(add(b"", "   "), Err(AddError::Empty));
        assert_eq!(
            add(b"", &format!("from=\"10.0.0.1\" {}", line(1, ""))),
            Err(AddError::Options)
        );
        assert_eq!(
            add(b"", "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ me"),
            Err(AddError::UnsupportedType)
        );
        assert_eq!(
            add(b"", "ecdsa-sha2-nistp256 AAAAE2VjZHNh me"),
            Err(AddError::UnsupportedType)
        );
        assert_eq!(add(b"", "hello world"), Err(AddError::Options));
        assert_eq!(add(b"", "ssh-ed25519 AAAA!!"), Err(AddError::Malformed));
        assert_eq!(
            add(b"", &format!("{}\n{}", line(1, ""), line(2, ""))),
            Err(AddError::SeveralLines)
        );
        // Two lines joined by a single-line field: the second key is not taken as a comment.
        for joined in [
            format!("{} {}", line(1, "a@x"), line(2, "b@y")),
            format!("{} {}", line(1, ""), line(2, "")),
            format!(
                "{} ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQC7 me",
                line(1, "a")
            ),
        ] {
            assert_eq!(add(b"", &joined), Err(AddError::SeveralKeys), "{joined}");
        }
        // A comment that only mentions a key type is fine.
        assert!(add(b"", &format!("{} my ssh-ed25519 key", line(1, ""))).is_ok());
        assert_eq!(
            add(b"", &format!("{} bell\u{7}", line(1, ""))),
            Err(AddError::Malformed)
        );
        // Private keys, in every usual wrapping, and the bare OpenSSH body.
        for p in [
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\n",
            "-----BEGIN OPENSSH PRIVATE KEY----- b3BlbnNzaC1rZXktdjEAAAAA -----END OPENSSH PRIVATE KEY-----",
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----BEGIN PRIVATE KEY-----",
            "PuTTY-User-Key-File-3: ssh-ed25519",
            "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW",
            "b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW QyNTUxOQAAACD",
        ] {
            assert_eq!(add(b"", p), Err(AddError::PrivateKey), "{p}");
            assert_eq!(check_new(p).unwrap_err(), AddError::PrivateKey);
        }
        // Too many keys.
        let mut f = String::new();
        for i in 0..AuthorizedKeys::MAX {
            f.push_str(&line(i as u8 + 1, ""));
            f.push('\n');
        }
        assert_eq!(add(f.as_bytes(), &line(200, "")), Err(AddError::TooMany));
        // Too large.
        let big = "#".repeat(MAX_LEN) + "\n";
        assert_eq!(
            add(big.as_bytes(), &line(1, "")),
            Err(AddError::FileTooLarge)
        );
        let near = "#".repeat(MAX_LEN - 20) + "\n";
        assert_eq!(
            add(near.as_bytes(), &line(1, "")),
            Err(AddError::FileTooLarge)
        );
    }

    #[test]
    fn remove_exact_line_only() {
        let f = format!(
            "# keep me\n{}\r\nssh-rsa AAAA old\n{}\n# end",
            line(1, "a"),
            line(2, "b")
        );
        let e = entries(&f);
        let out = remove(f.as_bytes(), e[1].line, e[1].raw).unwrap();
        assert_eq!(
            out,
            format!("# keep me\n{}\r\n{}\n# end", line(1, "a"), line(2, "b")).into_bytes()
        );
        let e = entries(&out);
        let (l0, raw0) = (e[0].line, e[0].raw.to_vec());
        let out2 = remove(&out, l0, &raw0).unwrap();
        assert_eq!(
            out2,
            format!("# keep me\n{}\n# end", line(2, "b")).into_bytes()
        );
        // Stale: the line moved or changed.
        assert_eq!(remove(&out2, l0, &raw0), None);
        assert_eq!(remove(&out2, 99, b"x"), None);
        assert_eq!(remove(b"\n\n", 1, b""), None);
        // A line inserted above the confirmed one: nothing removed.
        let f = format!("{}\n{}\n", line(1, "a"), line(2, "b"));
        let e = entries(&f);
        let (l, raw) = (e[1].line, e[1].raw.to_vec());
        let moved = format!("{}\n{}\n{}\n", line(3, "new"), line(1, "a"), line(2, "b"));
        assert_eq!(remove(moved.as_bytes(), l, &raw), None);
    }

    #[test]
    fn huge_file_is_bounded() {
        // A file of junk lines: listing is linear and every line is refused.
        let mut f = String::new();
        while f.len() < MAX_LEN {
            f.push_str("garbage line\n");
        }
        let e = entries(&f);
        assert!(e.iter().all(|e| e.key.is_err()));
        assert_eq!(add(f.as_bytes(), &line(1, "")), Err(AddError::FileTooLarge));
    }
}
