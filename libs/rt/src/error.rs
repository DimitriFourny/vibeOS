//! Error type of every fallible `vibe-rt` call: a `vibe_abi::err` code.

use core::fmt;

use vibe_abi::err;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Error(pub i64);

pub type Result<T> = core::result::Result<T, Error>;

impl Error {
    pub const NOSYS: Self = Self(err::NOSYS);
    pub const INVALID: Self = Self(err::INVALID);
    pub const BAD_HANDLE: Self = Self(err::BAD_HANDLE);
    pub const WRONG_TYPE: Self = Self(err::WRONG_TYPE);
    pub const ACCESS: Self = Self(err::ACCESS);
    pub const NO_MEMORY: Self = Self(err::NO_MEMORY);
    pub const FAULT: Self = Self(err::FAULT);
    pub const SHOULD_WAIT: Self = Self(err::SHOULD_WAIT);
    pub const PEER_CLOSED: Self = Self(err::PEER_CLOSED);
    pub const TIMED_OUT: Self = Self(err::TIMED_OUT);
    pub const NOT_FOUND: Self = Self(err::NOT_FOUND);
    pub const ALREADY_EXISTS: Self = Self(err::ALREADY_EXISTS);
    pub const BUFFER_TOO_SMALL: Self = Self(err::BUFFER_TOO_SMALL);
    pub const LIMIT: Self = Self(err::LIMIT);
    pub const BUSY: Self = Self(err::BUSY);
    pub const NOT_DIR: Self = Self(err::NOT_DIR);
    pub const IS_DIR: Self = Self(err::IS_DIR);
    pub const BAD_ELF: Self = Self(err::BAD_ELF);
    pub const IO: Self = Self(err::IO);
    pub const UNSUPPORTED: Self = Self(err::UNSUPPORTED);
    pub const NAME_TOO_LONG: Self = Self(err::NAME_TOO_LONG);
    pub const CANCELED: Self = Self(err::CANCELED);
    pub const OUT_OF_RANGE: Self = Self(err::OUT_OF_RANGE);
    pub const BAD_STATE: Self = Self(err::BAD_STATE);
    pub const NOT_EMPTY: Self = Self(err::NOT_EMPTY);
    pub const NO_SPACE: Self = Self(err::NO_SPACE);
    pub const READ_ONLY: Self = Self(err::READ_ONLY);
    pub const CROSS_DEVICE: Self = Self(err::CROSS_DEVICE);
    pub const CONN_REFUSED: Self = Self(err::CONN_REFUSED);
    pub const CONN_RESET: Self = Self(err::CONN_RESET);
    pub const UNREACHABLE: Self = Self(err::UNREACHABLE);
    pub const ADDR_IN_USE: Self = Self(err::ADDR_IN_USE);
    pub const NOT_CONNECTED: Self = Self(err::NOT_CONNECTED);
    pub const NET_DOWN: Self = Self(err::NET_DOWN);
    pub const TOO_BIG: Self = Self(err::TOO_BIG);
    /// Decoding a message failed (not a kernel code).
    pub const DECODE: Self = Self(1000);
    /// End of file before the requested bytes (`File::read_exact`; not a kernel code).
    pub const EOF: Self = Self(1001);

    pub fn name(self) -> &'static str {
        if self == Self::DECODE {
            "DECODE"
        } else if self == Self::EOF {
            "EOF"
        } else {
            err::name(self.0)
        }
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}
