//! Bytes on disk ⇄ text in the editor, losslessly.
//!
//! * **Encoding**: UTF-8, with or without a byte-order mark (kept as found). Anything else
//!   (invalid UTF-8, UTF-16, binary) is shown with U+FFFD replacement characters and the
//!   document is **read-only**: saving it over the original would corrupt it.
//! * **Line endings**: a file whose every line break is CRLF is edited with `\n` and written
//!   back with CRLF; LF files stay LF; anything else (mixed, lone CR) is kept **verbatim**
//!   (the `\r` bytes stay in the text, new lines get `\n`). So `encode(decode(b)) == b` for
//!   every valid UTF-8 file.
//! * **Size**: files up to [`MAX_BYTES`] open; larger ones are refused politely.

use alloc::string::String;
use alloc::vec::Vec;

/// Largest file the editor opens (8 MiB): the text, its row index and the undo history stay
/// a few times the file size in memory, and opening stays well under a second even under
/// software emulation.
pub const MAX_BYTES: usize = 8 << 20;

const BOM: &[u8] = b"\xEF\xBB\xBF";

/// How line breaks are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineEnding {
    /// `\n` (also: no line break at all).
    Lf,
    /// `\r\n` everywhere (edited as `\n`).
    Crlf,
    /// Mixed or lone `\r`: kept byte for byte.
    Mixed,
}

impl LineEnding {
    /// Status bar name.
    pub fn name(self) -> &'static str {
        match self {
            LineEnding::Lf => "LF",
            LineEnding::Crlf => "CRLF",
            LineEnding::Mixed => "Mixed EOL",
        }
    }
}

/// A file decoded for editing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Decoded {
    pub text: String,
    pub ending: LineEnding,
    /// The file started with a UTF-8 byte-order mark.
    pub bom: bool,
    /// Not valid UTF-8: replacement characters were substituted; never save over the file.
    pub lossy: bool,
}

/// Classifies the line breaks of `b`.
pub fn detect_ending(b: &[u8]) -> LineEnding {
    let (mut crlf, mut lf, mut cr) = (0usize, 0usize, 0usize);
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\r' if b.get(i + 1) == Some(&b'\n') => {
                crlf += 1;
                i += 1;
            }
            b'\r' => cr += 1,
            b'\n' => lf += 1,
            _ => {}
        }
        i += 1;
    }
    match (crlf, lf, cr) {
        (0, _, 0) => LineEnding::Lf,
        (_, 0, 0) => LineEnding::Crlf,
        _ => LineEnding::Mixed,
    }
}

/// Decodes a file's bytes (see the module docs).
pub fn decode(mut bytes: Vec<u8>) -> Decoded {
    let bom = bytes.starts_with(BOM);
    if bom {
        bytes.drain(..BOM.len());
    }
    let ending = detect_ending(&bytes);
    let (text, lossy) = match String::from_utf8(bytes) {
        Ok(s) => (s, false),
        Err(e) => (String::from_utf8_lossy(e.as_bytes()).into_owned(), true),
    };
    let text = if ending == LineEnding::Crlf {
        let mut out = String::with_capacity(text.capacity());
        let mut rest = text.as_str();
        while let Some(i) = rest.find("\r\n") {
            out.push_str(&rest[..i]);
            out.push('\n');
            rest = &rest[i + 2..];
        }
        out.push_str(rest);
        out
    } else {
        text
    };
    Decoded {
        text,
        ending,
        bom,
        lossy,
    }
}

/// The bytes to write for `text`.
pub fn encode(text: &str, ending: LineEnding, bom: bool) -> Vec<u8> {
    let extra = if ending == LineEnding::Crlf {
        text.bytes().filter(|&c| c == b'\n').count()
    } else {
        0
    };
    let mut out = Vec::with_capacity(text.len() + extra + if bom { 3 } else { 0 });
    if bom {
        out.extend_from_slice(BOM);
    }
    if ending == LineEnding::Crlf {
        for part in text.split_inclusive('\n') {
            match part.strip_suffix('\n') {
                Some(p) => {
                    out.extend_from_slice(p.as_bytes());
                    out.extend_from_slice(b"\r\n");
                }
                None => out.extend_from_slice(part.as_bytes()),
            }
        }
    } else {
        out.extend_from_slice(text.as_bytes());
    }
    out
}

/// The indent unit a text uses: `0` for tabs, else 2 or 4 spaces (4 when unsure).
pub fn detect_indent(text: &str) -> u8 {
    let (mut tabs, mut spaces, mut two) = (0, 0, 0);
    for line in text.lines().take(2000) {
        let b = line.as_bytes();
        match b.first() {
            Some(b'\t') => tabs += 1,
            Some(b' ') => {
                let n = b.iter().take_while(|&&c| c == b' ').count();
                if n < line.len() {
                    spaces += 1;
                    if n % 4 == 2 {
                        two += 1;
                    }
                }
            }
            _ => {}
        }
    }
    if tabs > spaces {
        0
    } else if two * 3 > spaces && two > 0 {
        2
    } else {
        4
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn round_trip(b: &[u8]) {
        let d = decode(b.to_vec());
        if !d.lossy {
            assert_eq!(
                encode(&d.text, d.ending, d.bom),
                b,
                "{:?}",
                core::str::from_utf8(b)
            );
        }
    }

    #[test]
    fn endings() {
        let d = decode(b"a\r\nb\r\n".to_vec());
        assert_eq!((d.text.as_str(), d.ending), ("a\nb\n", LineEnding::Crlf));
        assert_eq!(encode("a\nb\nc", LineEnding::Crlf, false), b"a\r\nb\r\nc");
        let d = decode(b"a\nb\r\nc\rd".to_vec());
        assert_eq!(
            (d.text.as_str(), d.ending),
            ("a\nb\r\nc\rd", LineEnding::Mixed)
        );
        assert_eq!(decode(b"no break".to_vec()).ending, LineEnding::Lf);
        assert_eq!(decode(b"x\r\r\n".to_vec()).ending, LineEnding::Mixed);
        for b in [
            &b""[..],
            b"\r\n",
            b"\n\n",
            b"a\r\nb",
            b"\r",
            b"\xEF\xBB\xBFhi\r\n",
            b"t\x00\x0c\x1b[0m",
        ] {
            round_trip(b);
        }
    }

    #[test]
    fn encodings() {
        let d = decode(b"\xEF\xBB\xBFh\xC3\xA9".to_vec());
        assert!(d.bom && !d.lossy);
        assert_eq!(d.text, "hé");
        let d = decode(vec![b'a', 0xFF, b'b', 0xC3]);
        assert!(d.lossy);
        assert_eq!(d.text, "a\u{FFFD}b\u{FFFD}");
        let d = decode(b"\xFF\xFEh\x00".to_vec());
        assert!(d.lossy, "UTF-16 is not editable as UTF-8");
    }

    #[test]
    fn fuzz_round_trip() {
        let alphabet: [&[u8]; 7] = [
            b"a",
            b"\r",
            b"\n",
            "é".as_bytes(),
            "😀".as_bytes(),
            b"\t",
            b"\r\n",
        ];
        let mut s = 1u64;
        for _ in 0..3000 {
            let mut b = Vec::new();
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let n = (s >> 58) as usize;
            for _ in 0..n {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                b.extend_from_slice(alphabet[(s >> 33) as usize % alphabet.len()]);
            }
            if s & 1 == 0 {
                b.splice(0..0, BOM.iter().copied());
            }
            round_trip(&b);
            // Edits in CRLF mode come back as CRLF only.
            let d = decode(b.clone());
            if d.ending == LineEnding::Crlf {
                let mut t = d.text.clone();
                t.push_str("new\nline");
                let out = encode(&t, d.ending, d.bom);
                assert_eq!(detect_ending(&out), LineEnding::Crlf);
            }
        }
    }

    #[test]
    fn indent_detection() {
        assert_eq!(detect_indent("a\n\tb\n\tc\n  d"), 0);
        assert_eq!(detect_indent("a\n  b\n    c\n  d"), 2);
        assert_eq!(detect_indent("a\n    b\n        c"), 4);
        assert_eq!(detect_indent("plain"), 4);
    }
}
