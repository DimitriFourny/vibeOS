//! zip archives (PKWARE APPNOTE): reading only.
//!
//! The central directory at the end of the file is the index: [`find_directory`] locates it
//! from the last bytes of the file (the end-of-central-directory record, possibly behind a
//! comment, and the zip64 locator when the 32-bit fields overflow; then
//! [`parse_zip64_record`]); [`Entries`] iterates over its records. Each entry's data starts
//! after its local header ([`local_data_start`]); sizes and CRC come from the central record
//! (local headers may defer them to a data descriptor). Multi-disk archives are refused.
//! Names are UTF-8 when flagged (or plain ASCII, or valid UTF-8 anyway), else CP437.
//!
//! What the caller must still check (it has the file): the directory lies inside the file and
//! is at most [`MAX_CENTRAL_DIRECTORY`] bytes; each entry's data lies inside the file, before
//! the directory, and does not overlap another entry's (overlapping entries are how "zip
//! bombs" multiply a small file); the decompressed size equals the declared one; the CRC.

use alloc::string::String;

use crate::Error;

/// Bytes at the end of a file that can hold the end record: its 22 bytes, a comment of up
/// to 65535 bytes, and the 20-byte zip64 locator before it.
pub const TAIL: usize = 20 + 22 + 65535;
/// Largest central directory read.
pub const MAX_CENTRAL_DIRECTORY: u64 = 16 << 20;
/// Size of the zip64 end-of-central-directory record read by [`parse_zip64_record`].
pub const ZIP64_RECORD: usize = 56;
/// Size of a local header's fixed part.
pub const LOCAL_HEADER: usize = 30;

pub const METHOD_STORED: u16 = 0;
pub const METHOD_DEFLATED: u16 = 8;

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Where the central directory is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Directory {
    pub offset: u64,
    pub size: u64,
    pub entries: u64,
    /// The values are in a zip64 record at this offset: read [`ZIP64_RECORD`] bytes there
    /// and call [`parse_zip64_record`].
    pub zip64_record: Option<u64>,
    /// Offset of the end record itself (data and directory lie before it).
    pub end: u64,
}

/// Finds the end record in `tail`, the last bytes of a file of `file_len` bytes (at most
/// [`TAIL`]).
pub fn find_directory(tail: &[u8], file_len: u64) -> Result<Directory, Error> {
    if tail.len() < 22 {
        return Err(Error::Invalid("not a zip file (too short)"));
    }
    let base = file_len - tail.len() as u64;
    let mut i = tail.len() - 22;
    loop {
        if tail[i..i + 4] == *b"PK\x05\x06" && i + 22 + u16le(tail, i + 20) as usize <= tail.len() {
            break;
        }
        if i == 0 {
            return Err(Error::Invalid(
                "not a zip file (no end of central directory)",
            ));
        }
        i -= 1;
    }
    let e = &tail[i..i + 22];
    let (disk, cd_disk) = (u16le(e, 4), u16le(e, 6));
    let (here, entries) = (u16le(e, 8), u16le(e, 10));
    let (size, offset) = (u32le(e, 12), u32le(e, 16));
    let end = base + i as u64;
    if here == 0xffff || entries == 0xffff || size == 0xffff_ffff || offset == 0xffff_ffff {
        if i < 20 || tail[i - 20..i - 16] != *b"PK\x06\x07" {
            return Err(Error::Invalid("zip64 locator missing"));
        }
        let l = &tail[i - 20..i];
        if u32le(l, 4) != 0 || u32le(l, 16) > 1 {
            return Err(Error::Unsupported("multi-disk zip"));
        }
        let at = u64le(l, 8);
        if at > end.saturating_sub(20 + ZIP64_RECORD as u64) {
            return Err(Error::Invalid("zip64 record outside the file"));
        }
        return Ok(Directory {
            offset: 0,
            size: 0,
            entries: 0,
            zip64_record: Some(at),
            end: at,
        });
    }
    if disk != 0 || cd_disk != 0 || here != entries {
        return Err(Error::Unsupported("multi-disk zip"));
    }
    let d = Directory {
        offset: offset as u64,
        size: size as u64,
        entries: entries as u64,
        zip64_record: None,
        end,
    };
    check_directory(&d)?;
    Ok(d)
}

/// The zip64 end record (`rec`: [`ZIP64_RECORD`] bytes read at `Directory::zip64_record`).
pub fn parse_zip64_record(rec: &[u8], at: u64) -> Result<Directory, Error> {
    if rec.len() < ZIP64_RECORD || rec[..4] != *b"PK\x06\x06" {
        return Err(Error::Invalid("bad zip64 end record"));
    }
    if u32le(rec, 16) != 0 || u32le(rec, 20) != 0 || u64le(rec, 24) != u64le(rec, 32) {
        return Err(Error::Unsupported("multi-disk zip"));
    }
    let d = Directory {
        offset: u64le(rec, 48),
        size: u64le(rec, 40),
        entries: u64le(rec, 32),
        zip64_record: None,
        end: at,
    };
    check_directory(&d)?;
    Ok(d)
}

fn check_directory(d: &Directory) -> Result<(), Error> {
    if d.size > MAX_CENTRAL_DIRECTORY {
        return Err(Error::TooLarge("central directory"));
    }
    if d.offset.checked_add(d.size).is_none_or(|e| e > d.end) {
        return Err(Error::Invalid("central directory outside the file"));
    }
    // Every record is at least 46 bytes.
    if d.entries > d.size / 46 {
        return Err(Error::Invalid(
            "more entries than the central directory holds",
        ));
    }
    Ok(())
}

/// One central directory record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry<'a> {
    pub name: &'a [u8],
    pub made_by: u16,
    pub flags: u16,
    pub method: u16,
    pub dos_time: u32,
    pub crc: u32,
    pub compressed: u64,
    pub size: u64,
    pub offset: u64,
    pub external: u32,
    /// Modification time from the "UT" extra field (seconds since the epoch, UTC).
    pub unix_mtime: Option<u64>,
}

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const HOST_UNIX: u16 = 3;

impl Entry<'_> {
    pub fn encrypted(&self) -> bool {
        self.flags & 1 != 0
    }

    pub fn is_dir(&self) -> bool {
        self.name.ends_with(b"/")
            || (self.made_by >> 8 == HOST_UNIX && (self.external >> 16) & S_IFMT == S_IFDIR)
            || (self.made_by >> 8 == 0 && self.external & 0x10 != 0)
    }

    /// Not a plain file or directory: a symbolic link, device, FIFO or socket recorded by a
    /// Unix zip.
    pub fn is_special(&self) -> bool {
        let t = (self.external >> 16) & S_IFMT;
        self.made_by >> 8 == HOST_UNIX && t != 0 && t != S_IFREG && t != S_IFDIR
    }

    pub fn is_symlink(&self) -> bool {
        self.made_by >> 8 == HOST_UNIX && (self.external >> 16) & S_IFMT == 0o120000
    }

    /// The name as text (see [`decode_name`]).
    pub fn name_text(&self) -> Option<String> {
        decode_name(self.name, self.flags & 0x800 != 0)
    }

    /// Modification time, seconds since the epoch: the "UT" field, else the DOS time (local
    /// time of whoever made the archive; taken as UTC).
    pub fn mtime(&self) -> Option<u64> {
        self.unix_mtime.or_else(|| dos_to_unix(self.dos_time))
    }
}

/// Iterates over the records of a central directory read whole.
pub struct Entries<'a> {
    data: &'a [u8],
    left: u64,
}

impl<'a> Entries<'a> {
    /// `data`: the directory's bytes; `count`: its declared number of entries.
    pub fn new(data: &'a [u8], count: u64) -> Self {
        Entries { data, left: count }
    }
}

impl<'a> Iterator for Entries<'a> {
    type Item = Result<Entry<'a>, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        self.left -= 1;
        let r = parse_entry(self.data);
        match r {
            Ok((e, used)) => {
                self.data = &self.data[used..];
                Some(Ok(e))
            }
            Err(e) => {
                self.left = 0;
                Some(Err(e))
            }
        }
    }
}

fn parse_entry(d: &[u8]) -> Result<(Entry<'_>, usize), Error> {
    let short = Error::Invalid("central directory shorter than its entry count");
    if d.len() < 46 {
        return Err(short);
    }
    if d[..4] != *b"PK\x01\x02" {
        return Err(Error::Invalid("bad central directory record"));
    }
    let (nlen, xlen, clen) = (
        u16le(d, 28) as usize,
        u16le(d, 30) as usize,
        u16le(d, 32) as usize,
    );
    let total = 46 + nlen + xlen + clen;
    if d.len() < total {
        return Err(short);
    }
    if u16le(d, 34) != 0 {
        return Err(Error::Unsupported("multi-disk zip"));
    }
    let mut e = Entry {
        name: &d[46..46 + nlen],
        made_by: u16le(d, 4),
        flags: u16le(d, 8),
        method: u16le(d, 10),
        dos_time: u32le(d, 12),
        crc: u32le(d, 16),
        compressed: u32le(d, 20) as u64,
        size: u32le(d, 24) as u64,
        offset: u32le(d, 42) as u64,
        external: u32le(d, 38),
        unix_mtime: None,
    };
    let mut x = &d[46 + nlen..46 + nlen + xlen];
    while x.len() >= 4 {
        let (id, len) = (u16le(x, 0), u16le(x, 2) as usize);
        if x.len() < 4 + len {
            return Err(Error::Invalid("bad extra field"));
        }
        let f = &x[4..4 + len];
        match id {
            0x0001 => {
                // Only the fields whose 32-bit value overflowed, in this order.
                let mut p = 0;
                let mut take = |v: &mut u64| -> Result<(), Error> {
                    if *v == 0xffff_ffff {
                        if f.len() < p + 8 {
                            return Err(Error::Invalid("bad zip64 extra field"));
                        }
                        *v = u64le(f, p);
                        p += 8;
                    }
                    Ok(())
                };
                take(&mut e.size)?;
                take(&mut e.compressed)?;
                take(&mut e.offset)?;
            }
            0x5455 if len >= 5 && f[0] & 1 != 0 => {
                let t = u32le(f, 1) as i32;
                e.unix_mtime = (t > 0).then_some(t as u64);
            }
            _ => {}
        }
        x = &x[4 + len..];
    }
    Ok((e, total))
}

/// Where an entry's data starts, from its local header (`local`: [`LOCAL_HEADER`] bytes read
/// at `Entry::offset`).
pub fn local_data_start(local: &[u8], offset: u64) -> Result<u64, Error> {
    if local.len() < LOCAL_HEADER || local[..4] != *b"PK\x03\x04" {
        return Err(Error::Invalid("bad local header"));
    }
    offset
        .checked_add(LOCAL_HEADER as u64)
        .and_then(|v| v.checked_add(u16le(local, 26) as u64))
        .and_then(|v| v.checked_add(u16le(local, 28) as u64))
        .ok_or(Error::Invalid("local header offset overflow"))
}

/// A name as text: UTF-8 when flagged (`None` if it is not), otherwise ASCII or valid UTF-8
/// as is, else CP437 (what DOS and Windows zips used).
pub fn decode_name(name: &[u8], utf8: bool) -> Option<String> {
    if let Ok(s) = core::str::from_utf8(name) {
        return Some(String::from(s));
    }
    if utf8 {
        return None;
    }
    Some(
        name.iter()
            .map(|&b| {
                if b < 0x80 {
                    b as char
                } else {
                    CP437[(b - 0x80) as usize]
                }
            })
            .collect(),
    )
}

const CP437: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', 'É', 'æ', 'Æ',
    'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', 'á', 'í', 'ó', 'ú', 'ñ', 'Ñ',
    'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕',
    '╣', '║', '╗', '╝', '╜', '╛', '┐', '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦',
    '╠', '═', '╬', '╧', '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐',
    '▀', 'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', '≡', '±',
    '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{a0}',
];

/// A DOS date and time (date in the high 16 bits) as seconds since the epoch, taken as UTC.
pub fn dos_to_unix(dos: u32) -> Option<u64> {
    let (date, time) = (dos >> 16, dos & 0xffff);
    let year = 1980 + (date >> 9) as i64;
    let month = ((date >> 5) & 15) as i64;
    let day = (date & 31) as i64;
    let (h, m, s) = (
        (time >> 11) as u64,
        ((time >> 5) & 63) as u64,
        ((time & 31) * 2) as u64,
    );
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || h > 23 || m > 59 || s > 59 {
        return None;
    }
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days as u64 * 86_400 + h * 3600 + m * 60 + s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    #[test]
    fn dos_times() {
        // 2024-02-29 13:45:58
        let date = ((2024 - 1980) << 9) | (2 << 5) | 29;
        let time = (13 << 11) | (45 << 5) | 29;
        assert_eq!(dos_to_unix((date << 16) | time), Some(1_709_214_358));
        assert_eq!(dos_to_unix((1 << 5 | 1) << 16), Some(315_532_800));
        assert_eq!(dos_to_unix(0), None);
    }

    #[test]
    fn names() {
        assert_eq!(decode_name(b"plain", false).unwrap(), "plain");
        assert_eq!(decode_name("é".as_bytes(), true).unwrap(), "é");
        assert_eq!(decode_name(b"\x82t\x82", false).unwrap(), "été");
        assert_eq!(decode_name(b"\x82", true), None);
    }

    fn eocd(entries: u16, size: u32, offset: u32, comment: &[u8]) -> Vec<u8> {
        let mut v = b"PK\x05\x06".to_vec();
        v.extend_from_slice(&[0, 0, 0, 0]);
        v.extend_from_slice(&entries.to_le_bytes());
        v.extend_from_slice(&entries.to_le_bytes());
        v.extend_from_slice(&size.to_le_bytes());
        v.extend_from_slice(&offset.to_le_bytes());
        v.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        v.extend_from_slice(comment);
        v
    }

    #[test]
    fn end_record() {
        let mut f = vec![0u8; 100];
        f.extend(eocd(1, 46, 54, b"a comment PK\x05\x06 inside"));
        let d = find_directory(&f, f.len() as u64).unwrap();
        assert_eq!((d.offset, d.size, d.entries, d.end), (54, 46, 1, 100));
        assert!(find_directory(b"PK\x03\x04 not really", 17).is_err());
        // Directory beyond the end record, too large, or with too many entries.
        let f = [vec![0u8; 10], eocd(1, 46, 0, b"")].concat();
        assert!(find_directory(&f, f.len() as u64).is_err());
        let f = [vec![0u8; 100], eocd(3, 100, 0, b"")].concat();
        assert_eq!(
            find_directory(&f, f.len() as u64),
            Err(Error::Invalid(
                "more entries than the central directory holds"
            ))
        );
    }

    #[test]
    fn local_data_start_overflow() {
        let mut local = [0u8; LOCAL_HEADER];
        local[..4].copy_from_slice(b"PK\x03\x04");
        local[26..28].copy_from_slice(&100u16.to_le_bytes());
        assert!(local_data_start(&local, u64::MAX - 50).is_err());
    }
}
