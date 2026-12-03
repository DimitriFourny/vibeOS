//! Output names: `FILE` -> `FILE.gz`; `FILE.gz` -> `FILE`, `FILE.tgz` -> `FILE.tar`,
//! `FILE.z` -> `FILE` (gzip's suffixes; case matters, as in GNU gzip).

use alloc::format;
use alloc::string::String;

/// Why a name cannot be turned into the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameError {
    /// Compressing a file that already has a gzip suffix.
    AlreadyCompressed(&'static str),
    /// Decompressing a file without one.
    UnknownSuffix,
}

const SUFFIXES: [(&str, &str); 3] = [(".gz", ""), (".tgz", ".tar"), (".z", "")];

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn compressed_name(path: &str) -> Result<String, NameError> {
    for (s, _) in SUFFIXES {
        if base(path).len() > s.len() && path.ends_with(s) {
            return Err(NameError::AlreadyCompressed(s));
        }
    }
    Ok(format!("{path}.gz"))
}

pub fn decompressed_name(path: &str) -> Result<String, NameError> {
    for (s, r) in SUFFIXES {
        if base(path).len() > s.len() && path.ends_with(s) {
            return Ok(format!("{}{}", &path[..path.len() - s.len()], r));
        }
    }
    Err(NameError::UnknownSuffix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn naming() {
        assert_eq!(compressed_name("a.txt").unwrap(), "a.txt.gz");
        assert_eq!(compressed_name("/data/x").unwrap(), "/data/x.gz");
        assert_eq!(
            compressed_name("a.gz"),
            Err(NameError::AlreadyCompressed(".gz"))
        );
        assert_eq!(
            compressed_name("b.tgz"),
            Err(NameError::AlreadyCompressed(".tgz"))
        );
        assert_eq!(compressed_name("dir/.gz").unwrap(), "dir/.gz.gz");
        assert_eq!(decompressed_name("a.txt.gz").unwrap(), "a.txt");
        assert_eq!(decompressed_name("d/x.tgz").unwrap(), "d/x.tar");
        assert_eq!(decompressed_name("x.z").unwrap(), "x");
        assert_eq!(decompressed_name("x.GZ"), Err(NameError::UnknownSuffix));
        assert_eq!(decompressed_name("d/.gz"), Err(NameError::UnknownSuffix));
        assert_eq!(decompressed_name("plain"), Err(NameError::UnknownSuffix));
    }
}
