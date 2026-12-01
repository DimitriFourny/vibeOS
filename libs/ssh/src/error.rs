//! Why a connection ended. Every error is final: the [`crate::Server`] that returned it
//! accepts nothing more, and the glue drops the connection (after flushing a queued
//! `SSH_MSG_DISCONNECT`, when there is one).

use core::fmt;

/// RFC 4253 section 11.1 disconnect reason codes (the ones this crate sends or names).
pub mod reason {
    pub const PROTOCOL_ERROR: u32 = 2;
    pub const KEY_EXCHANGE_FAILED: u32 = 3;
    pub const MAC_ERROR: u32 = 5;
    pub const SERVICE_NOT_AVAILABLE: u32 = 7;
    pub const PROTOCOL_VERSION_NOT_SUPPORTED: u32 = 8;
    pub const HOST_KEY_NOT_VERIFIABLE: u32 = 9;
    pub const CONNECTION_LOST: u32 = 10;
    pub const BY_APPLICATION: u32 = 11;
    pub const TOO_MANY_CONNECTIONS: u32 = 12;
    pub const AUTH_CANCELLED_BY_USER: u32 = 13;
    pub const NO_MORE_AUTH_METHODS_AVAILABLE: u32 = 14;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The peer broke the protocol (or a limit). `reason` is the disconnect code sent to it,
    /// `what` a fixed description for the log (never peer data).
    Protocol { reason: u32, what: &'static str },
    /// A packet failed authentication: forged, corrupted or out of sequence. Nothing is sent
    /// back and nothing more is read.
    Mac,
    /// The peer sent `SSH_MSG_DISCONNECT` with this reason code.
    PeerDisconnected(u32),
    /// A phase took too long (`what`: which one).
    Timeout(&'static str),
    /// The server side gave up on its own (host key failure, closed by the glue).
    Closed(&'static str),
}

pub type Result<T> = core::result::Result<T, Error>;

impl Error {
    pub(crate) const fn proto(what: &'static str) -> Error {
        Error::Protocol {
            reason: reason::PROTOCOL_ERROR,
            what,
        }
    }

    pub(crate) const fn kex(what: &'static str) -> Error {
        Error::Protocol {
            reason: reason::KEY_EXCHANGE_FAILED,
            what,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Protocol { what, .. } => write!(f, "protocol error: {what}"),
            Error::Mac => f.write_str("packet authentication failed"),
            Error::PeerDisconnected(r) => write!(f, "peer disconnected (reason {r})"),
            Error::Timeout(what) => write!(f, "timeout: {what}"),
            Error::Closed(what) => write!(f, "closed: {what}"),
        }
    }
}
