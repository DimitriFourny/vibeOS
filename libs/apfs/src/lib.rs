//! # vibe-apfs — read-only GPT and APFS reader
//!
//! A pure library (`no_std` + `alloc`, zero third-party dependencies, `#![forbid(unsafe_code)]`)
//! that turns blocks from a [`BlockSource`] into GUID partitions ([`gpt`]), APFS containers
//! ([`Container`]), volumes ([`Volume`]), directories, file metadata, and file bytes.
//!
//! There is **no write path** anywhere in this crate. Encrypted volumes and per-file encrypted
//! files are detected and refused with [`Error::Encrypted`]; compressed files
//! (`com.apple.decmpfs`) are detected and refused with [`Error::Unsupported`]; symlinks are
//! returned as targets ([`Volume::read_symlink`]) and never followed.

#![no_std]
#![warn(missing_docs)]
#![forbid(unsafe_code)]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod block;
pub mod btree;
pub mod container;
pub mod fs;
pub mod gpt;
pub mod obj;

pub use block::{BlockSource, MemBlockSource, SubSource};
pub use container::{Container, NxSuperblock, VolumeInfo};
pub use fs::{DirEntry, FileKind, Ino, ROOT_INO, Stat, Volume};
pub use gpt::{APFS_PARTITION_TYPE_GUID, Gpt, GptHeader, GptPartition, Guid};

/// Errors returned by `vibe-apfs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Underlying block source reported an I/O error.
    Io,
    /// Block address or byte range is out of bounds / source is truncated.
    OutOfRange,
    /// Protective MBR or GPT header/entries failed validation.
    InvalidGpt,
    /// Fletcher-64 (APFS) or CRC-32 (GPT) checksum mismatch.
    BadChecksum,
    /// On-disk metadata is malformed, out of bounds, or contains a cycle.
    Corrupt(&'static str),
    /// Volume or file is encrypted; decryption is out of scope and refused.
    Encrypted,
    /// Valid structure using an unsupported feature (e.g. `com.apple.decmpfs`, Fusion).
    Unsupported(&'static str),
    /// File, directory, volume, or extended attribute was not found.
    NotFound,
    /// Path traversal encountered a non-directory (including symlinks, never followed).
    NotDir,
    /// Attempted to read file bytes of a directory.
    IsDir,
    /// Attempted to read file bytes of a symlink (use `read_symlink`).
    IsSymlink,
    /// Attempted `read_symlink` on a non-symlink inode.
    NotSymlink,
    /// Path component or file name is invalid (too long or contains NUL).
    InvalidName,
    /// Invalid caller argument or geometry.
    Invalid,
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Error::Io => f.write_str("block source I/O error"),
            Error::OutOfRange => f.write_str("block or byte range out of bounds"),
            Error::InvalidGpt => f.write_str("invalid GPT"),
            Error::BadChecksum => f.write_str("checksum verification failed"),
            Error::Corrupt(msg) => write!(f, "corrupt APFS metadata: {msg}"),
            Error::Encrypted => f.write_str("encrypted volume or file refused"),
            Error::Unsupported(msg) => write!(f, "unsupported APFS feature: {msg}"),
            Error::NotFound => f.write_str("not found"),
            Error::NotDir => f.write_str("not a directory"),
            Error::IsDir => f.write_str("is a directory"),
            Error::IsSymlink => f.write_str("is a symlink"),
            Error::NotSymlink => f.write_str("not a symlink"),
            Error::InvalidName => f.write_str("invalid file name"),
            Error::Invalid => f.write_str("invalid argument"),
        }
    }
}

/// Crate result alias.
pub type Result<T> = core::result::Result<T, Error>;
