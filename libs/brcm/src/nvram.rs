//! Broadcom NVRAM text parser, binary blob serializer, and file selector.
//!
//! Protocol facts (from Linux `brcmfmac/firmware.c`, ISC):
//! - Text NVRAM contains `key=value` lines (LF or CRLF), blank lines, and `#` comments.
//! - Duplicate keys resolve with last-wins semantics.
//! - Binary NVRAM layout expected at the end of chip RAM:
//!   `key1=val1\0key2=val2\0...\0` (double NUL terminator after the last pair),
//!   padded with NUL bytes to a 4-byte boundary, followed by a 32-bit little-endian
//!   length token word: `((!words & 0xffff) << 16) | (words & 0xffff)`, where
//!   `words = padded_len / 4`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::Error;

/// Serialized Broadcom NVRAM binary blob ready to place at the top of chip RAM.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NvramBlob {
    /// Binary bytes: NUL-separated `key=value` pairs, double NUL, 4-byte pad, 4-byte LE token.
    pub bytes: Vec<u8>,
    /// Number of unique NVRAM keys encoded in `bytes`.
    pub key_count: usize,
}

impl NvramBlob {
    /// Returns the trailing 32-bit little-endian length token word.
    pub fn token_word(&self) -> Result<u32, Error> {
        if self.bytes.len() < 4 || !self.bytes.len().is_multiple_of(4) {
            return Err(Error::InvalidLength);
        }
        let start = self.bytes.len() - 4;
        crate::read_u32_le(&self.bytes, start)
    }

    /// Computes the expected token word for a padded payload length (excluding the token word).
    pub const fn compute_token(padded_payload_len: usize) -> Result<u32, Error> {
        if padded_payload_len == 0 || !padded_payload_len.is_multiple_of(4) {
            return Err(Error::InvalidLength);
        }
        let words = (padded_payload_len / 4) as u32;
        if words > 0xFFFF {
            return Err(Error::InvalidLength);
        }
        Ok(((!words & 0xFFFF) << 16) | (words & 0xFFFF))
    }
}

/// Parses NVRAM text into a Broadcom binary NVRAM blob.
///
/// Handles LF and CRLF line endings, `#` comments (full-line and inline),
/// blank/whitespace-only lines, and duplicate keys (last occurrence wins).
pub fn parse_nvram(input: &[u8]) -> Result<NvramBlob, Error> {
    let text = core::str::from_utf8(input).map_err(|_| Error::InvalidFormat)?;
    let mut entries: Vec<(&str, &str)> = Vec::new();

    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        // Strip comments starting with '#'.
        let no_comment = match line.find('#') {
            Some(idx) => &line[..idx],
            None => line,
        };
        let trimmed = no_comment.trim();
        if trimmed.is_empty() {
            continue;
        }

        let Some((raw_key, raw_val)) = trimmed.split_once('=') else {
            return Err(Error::InvalidFormat);
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        if key.is_empty() || key.bytes().any(|b| b == 0) || val.bytes().any(|b| b == 0) {
            return Err(Error::InvalidFormat);
        }

        if let Some(pos) = entries.iter().position(|(k, _)| *k == key) {
            entries.remove(pos);
        }
        entries.push((key, val));
    }

    let key_count = entries.len();
    let mut bytes = Vec::new();

    if entries.is_empty() {
        bytes.extend_from_slice(&[0, 0, 0, 0]);
    } else {
        for (key, val) in &entries {
            bytes.extend_from_slice(key.as_bytes());
            bytes.push(b'=');
            bytes.extend_from_slice(val.as_bytes());
            bytes.push(0);
        }
        // Extra NUL creates the required double-NUL end marker.
        bytes.push(0);
        while !bytes.len().is_multiple_of(4) {
            bytes.push(0);
        }
    }

    let token = NvramBlob::compute_token(bytes.len())?;
    bytes.extend_from_slice(&token.to_le_bytes());

    Ok(NvramBlob { bytes, key_count })
}

/// Selects the best-matching NVRAM filename from `available` given board prefix and OTP identity.
///
/// Apple Broadcom devices name per-module NVRAM files as:
/// `<prefix>-<module>-<vendor>-<rev>.txt` (for example,
/// `brcmfmac4345-pcie.apple,tempranillo-CORO-m-3.7.txt`), where:
/// - `prefix` is the board base name (e.g. `"brcmfmac4345-pcie.apple,tempranillo"`),
/// - `module` is the board/antenna module tag from DT or OTP (e.g. `"CORO"`),
/// - `vendor` is the single-letter module vendor code from OTP (`"m"` Murata, `"t"` TDK, `"u"` USI),
/// - `rev` is the module revision string from OTP (e.g. `"3.7"`).
///
/// Fallback rules (most specific to least specific):
/// 1. Exact match: `<prefix>-<module>-<vendor>-<rev>.txt`
/// 2. Same module and vendor without revision: `<prefix>-<module>-<vendor>.txt`
/// 3. Same module and vendor with another revision: picks the highest numeric revision
///    not exceeding `rev` if parseable, otherwise the lowest revision available for that
///    `<prefix>-<module>-<vendor>-*.txt` family.
/// 4. Same module only: `<prefix>-<module>.txt`
/// 5. Generic board file: `<prefix>.txt`
pub fn select_nvram_file<'a>(
    available: &[&'a str],
    prefix: &str,
    module: Option<&str>,
    vendor: Option<&str>,
    rev: Option<&str>,
) -> Option<&'a str> {
    if let (Some(m), Some(v), Some(r)) = (module, vendor, rev) {
        let exact = build_name(&[prefix, "-", m, "-", v, "-", r, ".txt"]);
        if let Some(found) = available.iter().copied().find(|&name| name == exact) {
            return Some(found);
        }
    }

    if let (Some(m), Some(v)) = (module, vendor) {
        let mod_vend = build_name(&[prefix, "-", m, "-", v, ".txt"]);
        if let Some(found) = available.iter().copied().find(|&name| name == mod_vend) {
            return Some(found);
        }

        // Fall back across available revisions for the same module+vendor.
        let family_prefix = build_name(&[prefix, "-", m, "-", v, "-"]);
        let mut candidates: Vec<(&'a str, &str)> = available
            .iter()
            .copied()
            .filter_map(|name| {
                name.strip_prefix(family_prefix.as_str())
                    .and_then(|rest| rest.strip_suffix(".txt"))
                    .map(|cand_rev| (name, cand_rev))
            })
            .collect();

        if !candidates.is_empty() {
            candidates.sort_by(|a, b| cmp_rev(a.1, b.1));
            if let Some(target_rev) = rev
                && let Some((best, _)) = candidates.iter().rev().find(|(_, cand_rev)| {
                    cmp_rev(cand_rev, target_rev) != core::cmp::Ordering::Greater
                })
            {
                return Some(*best);
            }
            return Some(candidates[0].0);
        }
    }

    if let Some(m) = module {
        let mod_only = build_name(&[prefix, "-", m, ".txt"]);
        if let Some(found) = available.iter().copied().find(|&name| name == mod_only) {
            return Some(found);
        }
    }

    let generic = build_name(&[prefix, ".txt"]);
    available.iter().copied().find(|&name| name == generic)
}

fn build_name(parts: &[&str]) -> String {
    let total: usize = parts.iter().map(|s| s.len()).sum();
    let mut s = String::with_capacity(total);
    for p in parts {
        s.push_str(p);
    }
    s
}

fn cmp_rev(a: &str, b: &str) -> core::cmp::Ordering {
    let mut ia = a.split('.');
    let mut ib = b.split('.');
    loop {
        match (ia.next(), ib.next()) {
            (None, None) => return core::cmp::Ordering::Equal,
            (Some(pa), Some(pb)) => {
                let ord = match (pa.parse::<u32>(), pb.parse::<u32>()) {
                    (Ok(na), Ok(nb)) => na.cmp(&nb),
                    _ => pa.cmp(pb),
                };
                if ord != core::cmp::Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), None) => return core::cmp::Ordering::Greater,
            (None, Some(_)) => return core::cmp::Ordering::Less,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_comments_crlf_duplicates_and_token() {
        let input = b"# header comment\r\n\
            \r\n\
            foo=1 # inline comment\r\n\
            bar=old\r\n\
            baz=abc\n\
            bar=new\r\n";

        let blob = parse_nvram(input).expect("valid nvram");
        assert_eq!(blob.key_count, 3);

        // Expected payload: "foo=1\0baz=abc\0bar=new\0\0" = 6 + 8 + 8 + 1 = 23 bytes -> padded to 24.
        let expected_payload = b"foo=1\0baz=abc\0bar=new\0\0\0";
        assert_eq!(expected_payload.len(), 24);
        let words: u32 = 24 / 4; // 6
        let expected_token: u32 = ((!words & 0xFFFF) << 16) | (words & 0xFFFF);
        assert_eq!(expected_token, 0xFFF9_0006);

        let mut expected = Vec::from(&expected_payload[..]);
        expected.extend_from_slice(&expected_token.to_le_bytes());
        assert_eq!(blob.bytes, expected);
        assert_eq!(blob.token_word().unwrap(), expected_token);
    }

    #[test]
    fn parse_rejects_line_without_equals() {
        let err = parse_nvram(b"broken_line\n").unwrap_err();
        assert_eq!(err, Error::InvalidFormat);
    }

    #[test]
    fn select_nvram_hierarchy() {
        let files = [
            "brcmfmac4345-pcie.apple,tempranillo.txt",
            "brcmfmac4345-pcie.apple,tempranillo-CORO.txt",
            "brcmfmac4345-pcie.apple,tempranillo-CORO-m-3.7.txt",
            "brcmfmac4345-pcie.apple,tempranillo-CORO-m-3.10.txt",
            "brcmfmac4345-pcie.apple,tempranillo-CORO-t-3.7.txt",
        ];
        let prefix = "brcmfmac4345-pcie.apple,tempranillo";

        // 1. Exact match
        assert_eq!(
            select_nvram_file(&files, prefix, Some("CORO"), Some("m"), Some("3.10")),
            Some("brcmfmac4345-pcie.apple,tempranillo-CORO-m-3.10.txt")
        );
        // 2. Fallback to highest rev <= requested (3.9 -> 3.7, not 3.10)
        assert_eq!(
            select_nvram_file(&files, prefix, Some("CORO"), Some("m"), Some("3.9")),
            Some("brcmfmac4345-pcie.apple,tempranillo-CORO-m-3.7.txt")
        );
        // 3. Fallback when requested rev is older than all available -> lowest rev
        assert_eq!(
            select_nvram_file(&files, prefix, Some("CORO"), Some("m"), Some("3.1")),
            Some("brcmfmac4345-pcie.apple,tempranillo-CORO-m-3.7.txt")
        );
        // 4. Fallback to module only when vendor absent
        assert_eq!(
            select_nvram_file(&files, prefix, Some("CORO"), Some("u"), Some("3.7")),
            Some("brcmfmac4345-pcie.apple,tempranillo-CORO.txt")
        );
        // 5. Fallback to generic board file
        assert_eq!(
            select_nvram_file(&files, prefix, Some("OTHER"), Some("u"), Some("1.0")),
            Some("brcmfmac4345-pcie.apple,tempranillo.txt")
        );
    }

    #[test]
    fn parse_real_nvram_files_when_env_set() {
        let Ok(dir) = std::env::var("VIBE_BRCM_FW_DIR") else {
            return;
        };
        let entries = std::fs::read_dir(&dir).expect("read VIBE_BRCM_FW_DIR");
        let mut txt_count = 0usize;
        for entry in entries {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("txt") {
                txt_count += 1;
                let data = std::fs::read(&path).expect("read nvram file");
                let blob = parse_nvram(&data).expect("parse real nvram file");
                assert!(blob.key_count > 50, "expected >50 keys in {:?}", path);
                assert_eq!(blob.bytes.len() % 4, 0);
                let payload_len = blob.bytes.len() - 4;
                let expected_tok = NvramBlob::compute_token(payload_len).unwrap();
                assert_eq!(blob.token_word().unwrap(), expected_tok);
                // Double NUL before padding.
                assert!(blob.bytes[..payload_len].ends_with(&[0, 0]));
            }
        }
        assert!(txt_count > 0, "expected .txt files in {}", dir);
    }
}
