//! What a file is and how it opens: one small table keyed by extension, plus the two
//! special kinds (folder, program). Extending it is one line.

use vibe_ui::{Icon, Tone};

/// How the app opens an entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opener {
    /// Navigate into it.
    Folder,
    /// Run it as a program (ELF).
    Run,
    /// `/bin/editor <path>`.
    Text,
    /// Decide by looking at the first bytes (ELF -> run, UTF-8 text -> editor).
    Sniff,
    /// Nothing on vibeOS opens it.
    Nothing,
}

/// A row of the type table.
pub struct FileType {
    /// Extensions (lower-case, without the dot).
    pub exts: &'static [&'static str],
    /// The "Kind" column.
    pub kind: &'static str,
    pub icon: Icon,
    pub open: Opener,
}

/// Index of the folder type in [`TYPES`].
pub const FOLDER: u8 = 0;
/// A program (ELF executable; files in a `bin` directory without an extension).
pub const PROGRAM: u8 = 1;
/// Anything not in the table.
pub const FILE: u8 = 2;
/// Devices and other special entries.
pub const OTHER: u8 = 3;

/// The table. The first four rows are the special kinds above.
pub static TYPES: &[FileType] = &[
    FileType {
        exts: &[],
        kind: "Folder",
        icon: Icon::Folder,
        open: Opener::Folder,
    },
    FileType {
        exts: &["elf"],
        kind: "Program",
        icon: Icon::Terminal,
        open: Opener::Run,
    },
    FileType {
        exts: &[],
        kind: "File",
        icon: Icon::File,
        open: Opener::Sniff,
    },
    FileType {
        exts: &[],
        kind: "Special file",
        icon: Icon::Settings,
        open: Opener::Nothing,
    },
    FileType {
        exts: &["txt", "text", "log", "nfo"],
        kind: "Text document",
        icon: Icon::FileText,
        open: Opener::Text,
    },
    FileType {
        exts: &["md", "markdown", "rst"],
        kind: "Markdown document",
        icon: Icon::FileText,
        open: Opener::Text,
    },
    FileType {
        exts: &[
            "conf", "cfg", "ini", "toml", "json", "yaml", "yml", "csv", "tsv", "xml",
        ],
        kind: "Data / settings",
        icon: Icon::Note,
        open: Opener::Text,
    },
    FileType {
        exts: &[
            "rs", "c", "h", "cpp", "hpp", "py", "js", "ts", "go", "sh", "s", "asm", "ld", "html",
            "css", "lua",
        ],
        kind: "Source code",
        icon: Icon::FileText,
        open: Opener::Text,
    },
    FileType {
        exts: &[
            "png", "jpg", "jpeg", "gif", "bmp", "ppm", "pgm", "svg", "webp", "ico",
        ],
        kind: "Image",
        icon: Icon::Image,
        open: Opener::Nothing,
    },
    FileType {
        exts: &["ttf", "otf", "woff", "woff2"],
        kind: "Font",
        icon: Icon::File,
        open: Opener::Nothing,
    },
    FileType {
        exts: &["zip", "tar", "gz", "xz", "zst", "bz2", "7z"],
        kind: "Archive",
        icon: Icon::Download,
        open: Opener::Nothing,
    },
    FileType {
        exts: &["img", "iso", "bin", "dat", "raw"],
        kind: "Binary data",
        icon: Icon::Memory,
        open: Opener::Sniff,
    },
    FileType {
        exts: &["wav", "mp3", "ogg", "flac"],
        kind: "Audio",
        icon: Icon::Volume,
        open: Opener::Nothing,
    },
];

/// The type of a file named `name`, listed in directory `dir_is_bin` (a `bin` folder,
/// where extension-less files are programs).
pub fn of_file(name: &str, dir_is_bin: bool) -> u8 {
    let (_, ext) = crate::names::split_ext(name);
    if ext.is_empty() {
        return if dir_is_bin { PROGRAM } else { FILE };
    }
    if ext.len() <= 8 {
        for (k, t) in TYPES.iter().enumerate() {
            if t.exts.iter().any(|e| e.eq_ignore_ascii_case(ext)) {
                return k as u8;
            }
        }
    }
    FILE
}

/// The table row of a type index (unknown indices are plain files).
pub fn get(ty: u8) -> &'static FileType {
    TYPES.get(ty as usize).unwrap_or(&TYPES[FILE as usize])
}

/// Icon colour in the list.
pub fn tone(ty: u8) -> Tone {
    match ty {
        FOLDER => Tone::Accent,
        _ => Tone::Dim,
    }
}

/// What the first bytes of a file say about it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sniffed {
    Elf,
    Text,
    Binary,
}

/// Classifies a file from its first bytes (`head`; it may cut a UTF-8 sequence short).
pub fn sniff(head: &[u8]) -> Sniffed {
    if head.starts_with(b"\x7fELF") {
        return Sniffed::Elf;
    }
    if head.contains(&0) {
        return Sniffed::Binary;
    }
    match core::str::from_utf8(head) {
        Ok(_) => Sniffed::Text,
        // Only an incomplete sequence at the very end is acceptable.
        Err(e) if e.error_len().is_none() && head.len() - e.valid_up_to() < 4 => Sniffed::Text,
        Err(_) => Sniffed::Binary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table() {
        assert_eq!(get(of_file("notes.TXT", false)).kind, "Text document");
        assert_eq!(get(of_file("main.rs", false)).open, Opener::Text);
        assert_eq!(of_file("compositor", true), PROGRAM);
        assert_eq!(of_file("README", false), FILE);
        assert_eq!(get(of_file("photo.jpeg", false)).icon, Icon::Image);
        assert_eq!(of_file("x.unknownext", false), FILE);
        assert_eq!(of_file(".profile", false), FILE);
        assert_eq!(get(200).kind, "File");
        assert_eq!(tone(FOLDER), Tone::Accent);
        // Every special index points at its row.
        assert_eq!(get(FOLDER).open, Opener::Folder);
        assert_eq!(get(PROGRAM).open, Opener::Run);
        assert_eq!(get(OTHER).open, Opener::Nothing);
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff(b"\x7fELF\x02\x01"), Sniffed::Elf);
        assert_eq!(sniff(b"hello\nworld"), Sniffed::Text);
        assert_eq!(sniff(b""), Sniffed::Text);
        assert_eq!(sniff("caf\u{e9}".as_bytes()), Sniffed::Text);
        // A multi-byte char cut by the read size is still text.
        assert_eq!(sniff(&"\u{e9}t\u{e9}".as_bytes()[..4]), Sniffed::Text);
        assert_eq!(sniff(b"ab\0cd"), Sniffed::Binary);
        assert_eq!(sniff(b"\xff\xfe\x41"), Sniffed::Binary);
    }
}
