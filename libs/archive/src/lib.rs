//! # vibe-archive — tar and zip formats
//!
//! A pure library (`no_std` + `alloc`, no syscalls): the formats only. The tools (`/bin/tar`,
//! `/bin/unzip`) do the I/O and apply the extraction rules this crate states.
//!
//! | module | what |
//! |---|---|
//! | [`tar`] | reading (ustar, pax `x`/`g` extended headers, GNU long names `L`/`K`, base-256 numbers; checksums verified) block by block, and writing (ustar, pax headers when a name or size does not fit) |
//! | [`zip`] | reading: end of central directory (zip64 too), central directory entries, local headers, names (UTF-8 or CP437), times |
//! | [`path`] | turning a member name into a safe relative path: absolute paths, `..` components and empty names refused; `--strip-components`; printable names |
//!
//! Every input bound is a constant here: [`tar::MAX_EXTENDED`] (pax records and GNU long
//! names), [`zip::MAX_CENTRAL_DIRECTORY`] (the central directory is read whole), so a few
//! bytes of a hostile archive cannot make a reader allocate without limit.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod path;
pub mod tar;
pub mod zip;

/// Why an archive could not be read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a valid archive: what is wrong.
    Invalid(&'static str),
    /// The archive ends inside an entry.
    Truncated,
    /// Valid, but uses something not implemented.
    Unsupported(&'static str),
    /// A header field exceeds a bound of this crate.
    TooLarge(&'static str),
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Invalid(w) => write!(f, "invalid archive: {w}"),
            Error::Truncated => f.write_str("unexpected end of archive"),
            Error::Unsupported(w) => write!(f, "unsupported: {w}"),
            Error::TooLarge(w) => write!(f, "too large: {w}"),
        }
    }
}
