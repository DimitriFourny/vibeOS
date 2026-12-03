//! tar archives: 512-byte blocks; each member is a header block followed by its data rounded
//! up to whole blocks; the archive ends with zero blocks.
//!
//! **Reading** ([`Reader`]) goes block by block, so data streams to disk whatever its size:
//! the caller hands each block to [`Reader::block`] and gets an [`Event`]: a member's header
//! (an [`Entry`], with long names and sizes from pax or GNU extended headers already applied),
//! data (how many bytes of this block belong to the member), a block the reader used itself,
//! or the end. Formats: POSIX ustar (name + prefix), pax extended headers (`x`: `path`,
//! `linkpath`, `size`, `mtime`; other keys ignored; global `g` headers checked and ignored),
//! GNU long names and link names (`L`, `K`), GNU base-256 numbers, old v7 headers. Header
//! checksums are verified (the unsigned sum, or the signed one some old tars wrote).
//! Extended header data is bounded by [`MAX_EXTENDED`]. After the first zero block the rest
//! of the input is ignored (tar pads archives to a record size).
//!
//! **Writing** ([`write_header`], [`END`]): ustar headers with mode 0644/0755, owner 0, no
//! user or group names; a pax `x` header first when the name does not fit ustar's 100 + 155
//! bytes or the size does not fit 11 octal digits (8 GiB).

use alloc::string::String;
use alloc::vec::Vec;

use crate::Error;

pub const BLOCK: usize = 512;
/// Most bytes of one pax extended header or GNU long name accepted.
pub const MAX_EXTENDED: u64 = 256 * 1024;
/// The end-of-archive marker: two zero blocks.
pub const END: [u8; 2 * BLOCK] = [0; 2 * BLOCK];

/// What a member is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// Hard (`true`) or symbolic link to `Entry::link`.
    Link(bool),
    /// Character or block device, FIFO.
    Special,
    /// A type this reader does not extract (the typeflag byte): GNU sparse files, volume
    /// labels, vendor types...
    Other(u8),
}

/// A member's header, extended headers applied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The name as stored (bytes; see [`crate::path::sanitize`]).
    pub name: Vec<u8>,
    pub kind: Kind,
    /// Data bytes that follow the header.
    pub size: u64,
    /// Modification time, seconds since the Unix epoch (`None` if absent or before 1970).
    pub mtime: Option<u64>,
    /// Link target (links only).
    pub link: Vec<u8>,
}

/// What one block was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// A member's header; its data blocks follow (as `Data` events) when `size > 0`.
    Entry(Entry),
    /// Data of the current member: the first `n` bytes of the block.
    Data(usize),
    /// A block the reader consumed itself (extended header, data after the end).
    Skip,
    /// The end-of-archive marker.
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Header,
    Data(u64),
    /// Collecting an extended header's data: bytes left, typeflag.
    Extended(u64, u8),
    End,
}

/// A block-by-block tar reader (see the module documentation).
pub struct Reader {
    state: State,
    ext: Vec<u8>,
    long_name: Option<Vec<u8>>,
    long_link: Option<Vec<u8>>,
    pax_path: Option<Vec<u8>>,
    pax_link: Option<Vec<u8>>,
    pax_size: Option<u64>,
    pax_mtime: Option<Option<u64>>,
    members: u64,
}

impl Default for Reader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader {
    pub fn new() -> Reader {
        Reader {
            state: State::Header,
            ext: Vec::new(),
            long_name: None,
            long_link: None,
            pax_path: None,
            pax_link: None,
            pax_size: None,
            pax_mtime: None,
            members: 0,
        }
    }

    /// Members seen so far.
    pub fn members(&self) -> u64 {
        self.members
    }

    /// The end-of-archive marker was seen.
    pub fn ended(&self) -> bool {
        self.state == State::End
    }

    /// The input ended: `Truncated` inside a member's data or an extended header, `Ok` at a
    /// member boundary (even without the end marker, as other tars accept; see
    /// [`Reader::ended`]).
    pub fn finish(&self) -> Result<(), Error> {
        match self.state {
            State::Header | State::End => Ok(()),
            _ => Err(Error::Truncated),
        }
    }

    /// Reads one block.
    pub fn block(&mut self, b: &[u8; BLOCK]) -> Result<Event, Error> {
        match self.state {
            State::End => Ok(Event::Skip),
            State::Data(left) => {
                let n = left.min(BLOCK as u64);
                self.state = if left > n {
                    State::Data(left - n)
                } else {
                    State::Header
                };
                Ok(Event::Data(n as usize))
            }
            State::Extended(left, flag) => {
                let n = left.min(BLOCK as u64) as usize;
                self.ext.extend_from_slice(&b[..n]);
                if left > n as u64 {
                    self.state = State::Extended(left - n as u64, flag);
                } else {
                    self.state = State::Header;
                    self.extended_done(flag)?;
                }
                Ok(Event::Skip)
            }
            State::Header => self.header(b),
        }
    }

    fn extended_done(&mut self, flag: u8) -> Result<(), Error> {
        let data = core::mem::take(&mut self.ext);
        match flag {
            b'L' => self.long_name = Some(until_nul(&data).to_vec()),
            b'K' => self.long_link = Some(until_nul(&data).to_vec()),
            b'x' => {
                for (k, v) in pax_records(&data)? {
                    match k {
                        b"path" => self.pax_path = Some(v.to_vec()),
                        b"linkpath" => self.pax_link = Some(v.to_vec()),
                        b"size" => {
                            self.pax_size = Some(decimal(v).ok_or(Error::Invalid("bad pax size"))?)
                        }
                        b"mtime" => self.pax_mtime = Some(pax_time(v)?),
                        _ => {}
                    }
                }
            }
            _ => {
                // Global headers: checked, not applied.
                pax_records(&data)?;
            }
        }
        self.ext = data;
        self.ext.clear();
        if self.ext.capacity() > 4096 {
            self.ext = Vec::new();
        }
        Ok(())
    }

    fn header(&mut self, b: &[u8; BLOCK]) -> Result<Event, Error> {
        if b.iter().all(|&x| x == 0) {
            self.state = State::End;
            return Ok(Event::End);
        }
        let want = octal(&b[148..156]).ok_or(Error::Invalid("bad header checksum field"))?;
        let mut unsigned = 0u64;
        let mut signed = 0i64;
        for (i, &x) in b.iter().enumerate() {
            let x = if (148..156).contains(&i) { b' ' } else { x };
            unsigned += x as u64;
            signed += x as i8 as i64;
        }
        if want != unsigned && want as i64 != signed {
            return Err(Error::Invalid("header checksum mismatch"));
        }
        let flag = b[156];
        let size = number(&b[124..136])?;
        if matches!(flag, b'x' | b'g' | b'L' | b'K') {
            if size > MAX_EXTENDED {
                return Err(Error::TooLarge("extended header"));
            }
            if size == 0 {
                self.extended_done(flag)?;
            } else {
                self.state = State::Extended(size, flag);
            }
            return Ok(Event::Skip);
        }
        let ustar = &b[257..263] == b"ustar\0";
        let mut name = until_nul(&b[0..100]).to_vec();
        if ustar && b[345] != 0 {
            let mut p = until_nul(&b[345..500]).to_vec();
            p.push(b'/');
            p.extend_from_slice(&name);
            name = p;
        }
        let mut link = until_nul(&b[157..257]).to_vec();
        if let Some(n) = self.long_name.take() {
            name = n;
        }
        if let Some(l) = self.long_link.take() {
            link = l;
        }
        if let Some(n) = self.pax_path.take() {
            name = n;
        }
        if let Some(l) = self.pax_link.take() {
            link = l;
        }
        let size = self.pax_size.take().unwrap_or(size);
        let mtime = match self.pax_mtime.take() {
            Some(t) => t,
            None => Some(number(&b[136..148]).unwrap_or(0)).filter(|&t| t > 0),
        };
        let kind = match flag {
            b'0' | 0 | b'7' => {
                // Old tars mark directories only by a trailing slash.
                if flag == 0 && name.ends_with(b"/") {
                    Kind::Dir
                } else {
                    Kind::File
                }
            }
            b'5' | b'D' => Kind::Dir,
            b'1' => Kind::Link(true),
            b'2' => Kind::Link(false),
            b'3' | b'4' | b'6' => Kind::Special,
            f => Kind::Other(f),
        };
        // Whatever the type, `size` bytes of data follow (as other readers skip them).
        if size > 0 {
            self.state = State::Data(size);
        }
        if !matches!(kind, Kind::Link(_)) {
            link.clear();
        }
        self.members += 1;
        Ok(Event::Entry(Entry {
            name,
            kind,
            size,
            mtime,
            link,
        }))
    }
}

fn until_nul(b: &[u8]) -> &[u8] {
    &b[..b.iter().position(|&x| x == 0).unwrap_or(b.len())]
}

/// An octal field: optional leading spaces, digits, then NUL/space or the end.
fn octal(f: &[u8]) -> Option<u64> {
    let mut v: u64 = 0;
    let mut i = 0;
    while i < f.len() && f[i] == b' ' {
        i += 1;
    }
    while i < f.len() && (b'0'..=b'7').contains(&f[i]) {
        v = v.checked_mul(8)?.checked_add((f[i] - b'0') as u64)?;
        i += 1;
    }
    if f[i..].iter().any(|&c| c != 0 && c != b' ') {
        return None;
    }
    Some(v)
}

/// A numeric field: octal, or GNU base-256 (high bit of the first byte set; negative refused).
fn number(f: &[u8]) -> Result<u64, Error> {
    if f[0] & 0x80 != 0 {
        if f[0] & 0x40 != 0 {
            return Err(Error::Invalid("negative number in header"));
        }
        let mut v: u64 = (f[0] & 0x3f) as u64;
        for &x in &f[1..] {
            v = v
                .checked_mul(256)
                .and_then(|v| v.checked_add(x as u64))
                .ok_or(Error::TooLarge("number in header"))?;
        }
        return Ok(v);
    }
    octal(f).ok_or(Error::Invalid("bad number in header"))
}

fn decimal(v: &[u8]) -> Option<u64> {
    if v.is_empty() || v.len() > 20 {
        return None;
    }
    let mut n: u64 = 0;
    for &c in v {
        if !c.is_ascii_digit() {
            return None;
        }
        n = n.checked_mul(10)?.checked_add((c - b'0') as u64)?;
    }
    Some(n)
}

/// A pax time: `[-]SECONDS[.FRACTION]`; times before 1970 become `None`.
fn pax_time(v: &[u8]) -> Result<Option<u64>, Error> {
    let bad = Error::Invalid("bad pax time");
    let (neg, v) = match v.strip_prefix(b"-") {
        Some(r) => (true, r),
        None => (false, v),
    };
    let (secs, frac) = match v.iter().position(|&c| c == b'.') {
        Some(i) => (&v[..i], &v[i + 1..]),
        None => (v, &b""[..]),
    };
    let s = decimal(secs).ok_or(bad)?;
    if !frac.iter().all(u8::is_ascii_digit) {
        return Err(bad);
    }
    Ok(if neg { None } else { Some(s) })
}

/// A pax record: key, value.
type Record<'a> = (&'a [u8], &'a [u8]);

/// The `LEN KEY=VALUE\n` records of a pax header.
fn pax_records(mut d: &[u8]) -> Result<Vec<Record<'_>>, Error> {
    let bad = Error::Invalid("malformed pax header");
    let mut out = Vec::new();
    // A pax header may be padded with NULs.
    while !d.is_empty() && d[0] != 0 {
        let sp = d.iter().take(21).position(|&c| c == b' ').ok_or(bad)?;
        let len = decimal(&d[..sp]).ok_or(bad)? as usize;
        if len <= sp + 1 || len > d.len() || d[len - 1] != b'\n' {
            return Err(bad);
        }
        let rec = &d[sp + 1..len - 1];
        let eq = rec.iter().position(|&c| c == b'=').ok_or(bad)?;
        if eq == 0 {
            return Err(bad);
        }
        out.push((&rec[..eq], &rec[eq + 1..]));
        d = &d[len..];
    }
    Ok(out)
}

/// What [`write_header`] describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteKind {
    File(u64),
    Dir,
}

const OCTAL11_MAX: u64 = 0o77777777777;

/// Appends the header block(s) for a member: a pax header first when `name` (a sanitized
/// relative path without trailing slash) or the size does not fit ustar. `mtime`: seconds since
/// the Unix epoch. The data (for a file) and its padding ([`padding`]) are the caller's.
pub fn write_header(
    name: &str,
    kind: WriteKind,
    mtime: u64,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    if name.is_empty() || name.contains('\0') {
        return Err(Error::Invalid("empty name or NUL in name"));
    }
    let mut full = String::from(name);
    let size = match kind {
        WriteKind::File(s) => s,
        WriteKind::Dir => {
            full.push('/');
            0
        }
    };
    let split = ustar_split(full.as_bytes());
    let mut pax = Vec::new();
    if split.is_none() {
        pax_record(&mut pax, "path", full.as_bytes());
    }
    if size > OCTAL11_MAX {
        let mut digits = [0u8; 20];
        pax_record(&mut pax, "size", fmt_decimal(size, &mut digits));
    }
    let mtime = mtime.min(OCTAL11_MAX);
    if !pax.is_empty() {
        let base = full.trim_end_matches('/').rsplit('/').next().unwrap_or("x");
        let mut pname = String::from("PaxHeader/");
        for ch in base.chars() {
            if pname.len() + ch.len_utf8() > 99 {
                break;
            }
            pname.push(ch);
        }
        let h = ustar_block(
            (b"", pname.as_bytes()),
            b'x',
            pax.len() as u64,
            mtime,
            0o644,
        );
        out.extend_from_slice(&h);
        out.extend_from_slice(&pax);
        out.resize(out.len() + padding(pax.len() as u64), 0);
    }
    let (prefix, short) = split.unwrap_or((b"", truncate_name(full.as_bytes())));
    let (flag, mode) = match kind {
        WriteKind::File(_) => (b'0', 0o644),
        WriteKind::Dir => (b'5', 0o755),
    };
    out.extend_from_slice(&ustar_block((prefix, short), flag, size, mtime, mode));
    Ok(())
}

/// Zero bytes after `size` data bytes up to the next block.
pub fn padding(size: u64) -> usize {
    ((BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64) as usize
}

/// `(prefix, name)` with `name` <= 100 bytes and `prefix` <= 155 bytes split at a slash.
fn ustar_split(p: &[u8]) -> Option<(&[u8], &[u8])> {
    if p.len() <= 100 {
        return Some((b"", p));
    }
    // The prefix is everything before some '/', the name what follows it.
    for i in (0..p.len()).rev() {
        if p[i] == b'/' && i <= 155 && p.len() - i - 1 <= 100 && i > 0 && p.len() - i - 1 > 0 {
            return Some((&p[..i], &p[i + 1..]));
        }
    }
    None
}

/// The first 100 bytes of a name too long for ustar (the pax header holds the real one).
fn truncate_name(p: &[u8]) -> &[u8] {
    let mut n = p.len().min(100);
    // Cut at a character boundary.
    while n > 0 && n < p.len() && (p[n] & 0xc0) == 0x80 {
        n -= 1;
    }
    &p[..n]
}

fn ustar_block(name: (&[u8], &[u8]), flag: u8, size: u64, mtime: u64, mode: u32) -> [u8; BLOCK] {
    let mut b = [0u8; BLOCK];
    b[..name.1.len()].copy_from_slice(name.1);
    put_octal(&mut b[100..108], mode as u64);
    put_octal(&mut b[108..116], 0);
    put_octal(&mut b[116..124], 0);
    if size <= OCTAL11_MAX {
        put_octal(&mut b[124..136], size);
    } else {
        // GNU base-256, for readers that ignore the pax size.
        b[124] = 0x80;
        b[128..136].copy_from_slice(&size.to_be_bytes());
    }
    put_octal(&mut b[136..148], mtime);
    b[156] = flag;
    b[257..263].copy_from_slice(b"ustar\0");
    b[263..265].copy_from_slice(b"00");
    put_octal(&mut b[329..337], 0);
    put_octal(&mut b[337..345], 0);
    b[345..345 + name.0.len()].copy_from_slice(name.0);
    b[148..156].fill(b' ');
    let sum: u32 = b.iter().map(|&x| x as u32).sum();
    // Six digits, NUL, space.
    put_octal(&mut b[148..155], sum as u64);
    b[155] = b' ';
    b
}

/// `f.len() - 1` octal digits, zero-padded, then NUL.
fn put_octal(f: &mut [u8], mut v: u64) {
    let n = f.len() - 1;
    for i in (0..n).rev() {
        f[i] = b'0' + (v & 7) as u8;
        v >>= 3;
    }
    f[n] = 0;
}

fn fmt_decimal(mut v: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = 20;
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            return &buf[i..];
        }
    }
}

/// Appends `LEN key=value\n`, LEN counting itself.
fn pax_record(out: &mut Vec<u8>, key: &str, value: &[u8]) {
    let body = key.len() + value.len() + 3; // ' ', '=', '\n'
    let mut len = body + 1;
    loop {
        let digits = {
            let mut d = 1;
            let mut x = len;
            while x >= 10 {
                x /= 10;
                d += 1;
            }
            d
        };
        if body + digits == len {
            break;
        }
        len = body + digits;
    }
    let mut buf = [0u8; 20];
    out.extend_from_slice(fmt_decimal(len as u64, &mut buf));
    out.push(b' ');
    out.extend_from_slice(key.as_bytes());
    out.push(b'=');
    out.extend_from_slice(value);
    out.push(b'\n');
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn read_all(data: &[u8]) -> Result<Vec<(Entry, Vec<u8>)>, Error> {
        let mut r = Reader::new();
        let mut out: Vec<(Entry, Vec<u8>)> = vec![];
        for b in data.chunks(BLOCK) {
            let b: &[u8; BLOCK] = b.try_into().map_err(|_| Error::Truncated)?;
            match r.block(b)? {
                Event::Entry(e) => out.push((e, vec![])),
                Event::Data(n) => out.last_mut().unwrap().1.extend_from_slice(&b[..n]),
                Event::Skip => {}
                Event::End => {}
            }
        }
        r.finish()?;
        Ok(out)
    }

    fn archive(members: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
        let mut out = vec![];
        for (name, data) in members {
            match data {
                Some(d) => {
                    write_header(
                        name,
                        WriteKind::File(d.len() as u64),
                        1_700_000_000,
                        &mut out,
                    )
                    .unwrap();
                    out.extend_from_slice(d);
                    out.resize(out.len() + padding(d.len() as u64), 0);
                }
                None => write_header(name, WriteKind::Dir, 1_700_000_000, &mut out).unwrap(),
            }
        }
        out.extend_from_slice(&END);
        out
    }

    #[test]
    fn write_then_read() {
        let long: String = (0..30)
            .map(|i| alloc::format!("dir{i:02}/"))
            .collect::<String>()
            + "file.txt";
        let very_long = "x".repeat(300);
        let a = archive(&[
            ("a.txt", Some(b"hello")),
            ("d", None),
            ("d/empty", Some(b"")),
            (&long, Some(&[7u8; 1000])),
            (&very_long, Some(b"v")),
            ("ü/€.txt", Some(b"utf8")),
        ]);
        let got = read_all(&a).unwrap();
        let names: Vec<&[u8]> = got.iter().map(|(e, _)| &e.name[..]).collect();
        assert_eq!(
            names,
            vec![
                &b"a.txt"[..],
                b"d/",
                b"d/empty",
                long.as_bytes(),
                very_long.as_bytes(),
                "ü/€.txt".as_bytes()
            ]
        );
        assert_eq!(got[0].1, b"hello");
        assert_eq!(got[1].0.kind, Kind::Dir);
        assert_eq!(got[3].1, vec![7u8; 1000]);
        assert_eq!(got[4].1, b"v");
        assert!(got.iter().all(|(e, _)| e.mtime == Some(1_700_000_000)));
        // The long-but-splittable name used the prefix field, not pax.
        assert!(long.len() > 100 && long.len() <= 255);
        assert_eq!(a.len() % BLOCK, 0);
    }

    #[test]
    fn huge_size_uses_pax_and_base256() {
        let mut out = vec![];
        let size = 9u64 << 30;
        write_header("big", WriteKind::File(size), 0, &mut out).unwrap();
        let mut r = Reader::new();
        let mut entry = None;
        for b in out.chunks(BLOCK) {
            if let Event::Entry(e) = r.block(b.try_into().unwrap()).unwrap() {
                entry = Some(e);
            }
        }
        let e = entry.unwrap();
        assert_eq!(e.size, size);
        assert_eq!(e.mtime, None);
        // Without the pax header, the base-256 field gives the same size.
        let last: &[u8; BLOCK] = out[out.len() - BLOCK..].try_into().unwrap();
        match Reader::new().block(last).unwrap() {
            Event::Entry(e) => assert_eq!(e.size, size),
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn checksum_and_fields_checked() {
        let a = archive(&[("a", Some(b"x"))]);
        let mut bad = a.clone();
        bad[0] = b'b';
        assert_eq!(
            read_all(&bad).unwrap_err(),
            Error::Invalid("header checksum mismatch")
        );
        let mut bad = a.clone();
        bad[150] = b'9';
        assert!(read_all(&bad).is_err());
        // Truncated inside the data.
        assert_eq!(read_all(&a[..BLOCK]).unwrap_err(), Error::Truncated);
        // Missing end marker is accepted (at a member boundary).
        assert_eq!(read_all(&a[..2 * BLOCK]).unwrap().len(), 1);
    }

    fn raw_header(name: &[u8], flag: u8, size: u64) -> [u8; BLOCK] {
        let mut b = ustar_block((b"", b""), flag, size, 0, 0o644);
        b[..name.len()].copy_from_slice(name);
        b[148..156].fill(b' ');
        let sum: u32 = b.iter().map(|&x| x as u32).sum();
        put_octal(&mut b[148..155], sum as u64);
        b
    }

    fn with_data(h: [u8; BLOCK], data: &[u8]) -> Vec<u8> {
        let mut v = h.to_vec();
        v.extend_from_slice(data);
        v.resize(v.len() + padding(data.len() as u64), 0);
        v
    }

    #[test]
    fn gnu_long_names_and_links() {
        let long = "n".repeat(700);
        let mut a = with_data(
            raw_header(b"././@LongLink", b'L', long.len() as u64 + 1),
            &[long.as_bytes(), b"\0"].concat(),
        );
        a.extend(with_data(raw_header(b"././@LongLink", b'K', 6), b"target"));
        a.extend(raw_header(b"short", b'2', 0));
        a.extend(raw_header(b"hard", b'1', 0));
        a.extend(raw_header(b"fifo", b'6', 0));
        a.extend(with_data(raw_header(b"sparse", b'S', 3), b"abc"));
        a.extend_from_slice(&END);
        let got = read_all(&a).unwrap();
        assert_eq!(got[0].0.name, long.as_bytes());
        assert_eq!(got[0].0.kind, Kind::Link(false));
        assert_eq!(got[0].0.link, b"target");
        assert_eq!(got[1].0.kind, Kind::Link(true));
        assert_eq!(got[2].0.kind, Kind::Special);
        assert_eq!(got[3].0.kind, Kind::Other(b'S'));
        assert_eq!(got[3].1, b"abc");
    }

    #[test]
    fn pax_records_parsed_and_bounded() {
        let mut rec = vec![];
        pax_record(&mut rec, "path", b"from/pax");
        pax_record(&mut rec, "mtime", b"1234567890.5");
        pax_record(&mut rec, "SCHILY.xattr.x", b"ignored");
        pax_record(&mut rec, "size", b"3");
        assert!(rec.starts_with(b"17 path=from/pax\n"));
        let mut a = with_data(raw_header(b"PaxHeader/x", b'x', rec.len() as u64), &rec);
        a.extend(with_data(raw_header(b"x", b'0', 999), b"abc"));
        a.extend_from_slice(&END);
        let got = read_all(&a).unwrap();
        assert_eq!(got[0].0.name, b"from/pax");
        assert_eq!(got[0].0.mtime, Some(1_234_567_890));
        assert_eq!(got[0].1, b"abc");
        // Malformed records.
        for bad in [
            &b"5 a=b\n"[..],
            b"10 a=b\n",
            b"x a=b\n",
            b"7 =bc\n\n",
            b"6 abc\n",
        ] {
            let mut a = with_data(raw_header(b"p", b'x', bad.len() as u64), bad);
            a.extend(raw_header(b"x", b'0', 0));
            assert_eq!(
                read_all(&a).unwrap_err(),
                Error::Invalid("malformed pax header"),
                "{bad:?}"
            );
        }
        // Too large: refused at the header, before any data is collected.
        let a = raw_header(b"p", b'x', MAX_EXTENDED + 1);
        assert_eq!(
            Reader::new().block(&a).unwrap_err(),
            Error::TooLarge("extended header")
        );
        // Negative base-256.
        let mut h = raw_header(b"n", b'0', 0);
        h[124] = 0xff;
        h[148..156].fill(b' ');
        let sum: u32 = h.iter().map(|&x| x as u32).sum();
        put_octal(&mut h[148..155], sum as u64);
        assert!(Reader::new().block(&h).is_err());
    }

    #[test]
    fn pax_record_lengths() {
        for n in 0..2000 {
            let v = vec![b'a'; n];
            let mut r = vec![];
            pax_record(&mut r, "path", &v);
            let recs = pax_records(&r).unwrap();
            assert_eq!(recs, vec![(&b"path"[..], &v[..])]);
        }
    }
}
