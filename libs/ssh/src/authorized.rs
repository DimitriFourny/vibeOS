//! `authorized_keys` as a list to show and edit (Settings → Remote Login), on the very same
//! per-line rule `sshd` uses ([`keys::parse_public_line`], at most [`AuthorizedKeys::MAX`]
//! keys): [`AuthorizedKeys::parse`] is built on [`entries`], so the page and the server can
//! never disagree about which lines grant a login.
//!
//! Edits are text in, text out: [`add`] appends one checked line, [`remove`] drops one line
//! named by its number *and* its exact text (a file changed underneath is refused, never
//! edited at the wrong place). Every other byte stays: comments, blank lines, refused lines,
//! line endings. Files over [`MAX_LEN`] are refused as a whole (`sshd` reads no key from them).
//!
//! What a user pastes is checked by [`check_new`]: one `ssh-ed25519` line without options. A
//! private key pasted by mistake is recognised and refused ([`AddError::PrivateKey`]); nothing
//! here keeps, returns or formats its text.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::keys::{self, AuthorizedKeys, Skipped};

/// Largest `authorized_keys` read (`sshd` reads no key from a larger file).
pub const MAX_LEN: usize = 64 * 1024;
/// Longest line [`check_new`] accepts (an Ed25519 line is about 100 bytes plus its comment).
pub const MAX_LINE: usize = 1024;

/// One line of the file that is neither blank nor a comment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    /// 1-based line number.
    pub line: usize,
    /// The line as in the file, without its line ending.
    pub raw: &'a str,
    /// The key it grants, or why it grants nothing.
    pub key: Result<[u8; 32], Skipped>,
}

impl<'a> Entry<'a> {
    /// The first word (`ssh-ed25519`, `ssh-rsa`, or an option list).
    pub fn key_type(&self) -> &'a str {
        self.raw.split_ascii_whitespace().next().unwrap_or("")
    }

    /// The comment after the key (empty if none), for a line that has the key form.
    pub fn comment(&self) -> &'a str {
        let t = self.raw.trim();
        let mut rest = t;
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

/// The lines that are not blank or comments, as `sshd` sees them.
pub fn entries(text: &str) -> Vec<Entry<'_>> {
    let mut out = Vec::new();
    let mut usable = 0;
    for (i, line) in text.split('\n').enumerate() {
        let raw = line.strip_suffix('\r').unwrap_or(line);
        let t = raw.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let key = match keys::parse_public_line(t) {
            Ok(_) if usable >= AuthorizedKeys::MAX => Err(Skipped::TooMany),
            Ok(k) => {
                usable += 1;
                Ok(k)
            }
            Err(e) => Err(e),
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
            AddError::SeveralLines => "Add one key at a time: this text has several lines.",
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

/// Whether `text` holds private key material (PEM/OpenSSH/PuTTY private key markers).
pub fn looks_private(text: &str) -> bool {
    text.contains("PRIVATE KEY") || text.contains("PuTTY-User-Key-File")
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
    match keys::parse_public_line(t) {
        Ok(k) => Ok((k, t)),
        Err(Skipped::Options) => Err(AddError::Options),
        Err(Skipped::UnsupportedType) => Err(AddError::UnsupportedType),
        Err(_) => Err(AddError::Malformed),
    }
}

/// `file` with the key line `input` appended (see [`check_new`]). The new line uses the
/// file's line ending; a missing final line ending is added first.
pub fn add(file: &str, input: &str) -> Result<String, AddError> {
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
    let crlf = file
        .split_once('\n')
        .is_some_and(|(l, _)| l.ends_with('\r'));
    let eol = if crlf { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(file.len() + line.len() + 2);
    out.push_str(file);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(eol);
    }
    out.push_str(line);
    out.push_str(eol);
    if out.len() > MAX_LEN {
        return Err(AddError::FileTooLarge);
    }
    Ok(out)
}

/// `file` without line `line` (1-based), if that line is still exactly `raw`; `None` if the
/// file changed (the caller re-reads and shows it again).
pub fn remove(file: &str, line: usize, raw: &str) -> Option<String> {
    let mut out = String::with_capacity(file.len());
    let mut found = false;
    for (i, l) in file.split_inclusive('\n').enumerate() {
        let body = l.strip_suffix('\n').unwrap_or(l);
        let body = body.strip_suffix('\r').unwrap_or(body);
        if i + 1 == line && body == raw && !raw.trim().is_empty() {
            found = true;
        } else {
            out.push_str(l);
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

    #[test]
    fn comments_with_spaces_and_tabs() {
        let l = format!("{}\tmy key  two", line(4, ""));
        let e = entries(&l);
        assert_eq!(e[0].comment(), "my key  two");
    }

    #[test]
    fn add_checks_and_appends() {
        let f = format!("# mine\n{}\n", line(1, "a"));
        let out = add(&f, &format!("  {}  \n", line(2, "b@host"))).unwrap();
        assert_eq!(out, format!("{f}{}\n", line(2, "b@host")));
        assert_eq!(
            add(&out, &line(2, "other comment")),
            Err(AddError::Duplicate)
        );
        assert_eq!(add("", &line(5, "")).unwrap(), format!("{}\n", line(5, "")));
        // No final newline, CRLF kept.
        let f = format!("# x\r\n{}", line(1, ""));
        assert_eq!(
            add(&f, &line(2, "")).unwrap(),
            format!("# x\r\n{}\r\n{}\r\n", line(1, ""), line(2, ""))
        );
    }

    #[test]
    fn add_refusals() {
        assert_eq!(add("", "   "), Err(AddError::Empty));
        assert_eq!(
            add("", &format!("from=\"10.0.0.1\" {}", line(1, ""))),
            Err(AddError::Options)
        );
        assert_eq!(
            add("", "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ me"),
            Err(AddError::UnsupportedType)
        );
        assert_eq!(
            add("", "ecdsa-sha2-nistp256 AAAAE2VjZHNh me"),
            Err(AddError::UnsupportedType)
        );
        assert_eq!(add("", "hello world"), Err(AddError::Options));
        assert_eq!(add("", "ssh-ed25519 AAAA!!"), Err(AddError::Malformed));
        assert_eq!(
            add("", &format!("{}\n{}", line(1, ""), line(2, ""))),
            Err(AddError::SeveralLines)
        );
        assert_eq!(
            add("", &format!("{} bell\u{7}", line(1, ""))),
            Err(AddError::Malformed)
        );
        // Private keys, in every usual wrapping.
        for p in [
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n-----END OPENSSH PRIVATE KEY-----\n",
            "-----BEGIN OPENSSH PRIVATE KEY----- b3BlbnNzaC1rZXktdjEAAAAA -----END OPENSSH PRIVATE KEY-----",
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----BEGIN PRIVATE KEY-----",
            "PuTTY-User-Key-File-3: ssh-ed25519",
        ] {
            assert_eq!(add("", p), Err(AddError::PrivateKey), "{p}");
            assert_eq!(check_new(p).unwrap_err(), AddError::PrivateKey);
        }
        // Too many keys.
        let mut f = String::new();
        for i in 0..AuthorizedKeys::MAX {
            f.push_str(&line(i as u8 + 1, ""));
            f.push('\n');
        }
        assert_eq!(add(&f, &line(200, "")), Err(AddError::TooMany));
        // Too large.
        let big = "#".repeat(MAX_LEN) + "\n";
        assert_eq!(add(&big, &line(1, "")), Err(AddError::FileTooLarge));
        let near = "#".repeat(MAX_LEN - 20) + "\n";
        assert_eq!(add(&near, &line(1, "")), Err(AddError::FileTooLarge));
    }

    #[test]
    fn remove_exact_line_only() {
        let f = format!(
            "# keep me\n{}\r\nssh-rsa AAAA old\n{}\n# end",
            line(1, "a"),
            line(2, "b")
        );
        let e = entries(&f);
        let out = remove(&f, e[1].line, e[1].raw).unwrap();
        assert_eq!(
            out,
            format!("# keep me\n{}\r\n{}\n# end", line(1, "a"), line(2, "b"))
        );
        let e = entries(&out);
        let out2 = remove(&out, e[0].line, e[0].raw).unwrap();
        assert_eq!(out2, format!("# keep me\n{}\n# end", line(2, "b")));
        // Stale: the line moved or changed.
        assert_eq!(remove(&out2, e[0].line, e[0].raw), None);
        assert_eq!(remove(&out2, 99, "x"), None);
        assert_eq!(remove("\n\n", 1, ""), None);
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
        assert_eq!(add(&f, &line(1, "")), Err(AddError::FileTooLarge));
    }
}
