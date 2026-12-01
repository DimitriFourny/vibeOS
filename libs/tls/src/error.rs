//! Why a TLS connection failed. Every error is final: the [`crate::Client`] that returned it
//! latches it and returns it from every later call (after queueing the fatal alert it implies,
//! when the peer should hear one).

use core::fmt;

use crate::x509::CertError;

/// TLS alert descriptions (RFC 8446 section 6) this crate sends or names.
pub mod alert {
    pub const CLOSE_NOTIFY: u8 = 0;
    pub const UNEXPECTED_MESSAGE: u8 = 10;
    pub const BAD_RECORD_MAC: u8 = 20;
    pub const RECORD_OVERFLOW: u8 = 22;
    pub const HANDSHAKE_FAILURE: u8 = 40;
    pub const BAD_CERTIFICATE: u8 = 42;
    pub const UNSUPPORTED_CERTIFICATE: u8 = 43;
    pub const CERTIFICATE_REVOKED: u8 = 44;
    pub const CERTIFICATE_EXPIRED: u8 = 45;
    pub const CERTIFICATE_UNKNOWN: u8 = 46;
    pub const ILLEGAL_PARAMETER: u8 = 47;
    pub const UNKNOWN_CA: u8 = 48;
    pub const ACCESS_DENIED: u8 = 49;
    pub const DECODE_ERROR: u8 = 50;
    pub const DECRYPT_ERROR: u8 = 51;
    pub const PROTOCOL_VERSION: u8 = 70;
    pub const INSUFFICIENT_SECURITY: u8 = 71;
    pub const INTERNAL_ERROR: u8 = 80;
    pub const INAPPROPRIATE_FALLBACK: u8 = 86;
    pub const USER_CANCELED: u8 = 90;
    pub const MISSING_EXTENSION: u8 = 109;
    pub const UNSUPPORTED_EXTENSION: u8 = 110;
    pub const UNRECOGNIZED_NAME: u8 = 112;
    pub const BAD_CERTIFICATE_STATUS_RESPONSE: u8 = 113;
    pub const UNKNOWN_PSK_IDENTITY: u8 = 115;
    pub const CERTIFICATE_REQUIRED: u8 = 116;
    pub const NO_APPLICATION_PROTOCOL: u8 = 120;

    /// The RFC's name for an alert description (for messages).
    pub fn name(d: u8) -> &'static str {
        match d {
            CLOSE_NOTIFY => "close_notify",
            UNEXPECTED_MESSAGE => "unexpected_message",
            BAD_RECORD_MAC => "bad_record_mac",
            RECORD_OVERFLOW => "record_overflow",
            HANDSHAKE_FAILURE => "handshake_failure",
            BAD_CERTIFICATE => "bad_certificate",
            UNSUPPORTED_CERTIFICATE => "unsupported_certificate",
            CERTIFICATE_REVOKED => "certificate_revoked",
            CERTIFICATE_EXPIRED => "certificate_expired",
            CERTIFICATE_UNKNOWN => "certificate_unknown",
            ILLEGAL_PARAMETER => "illegal_parameter",
            UNKNOWN_CA => "unknown_ca",
            ACCESS_DENIED => "access_denied",
            DECODE_ERROR => "decode_error",
            DECRYPT_ERROR => "decrypt_error",
            PROTOCOL_VERSION => "protocol_version",
            INSUFFICIENT_SECURITY => "insufficient_security",
            INTERNAL_ERROR => "internal_error",
            INAPPROPRIATE_FALLBACK => "inappropriate_fallback",
            USER_CANCELED => "user_canceled",
            MISSING_EXTENSION => "missing_extension",
            UNSUPPORTED_EXTENSION => "unsupported_extension",
            UNRECOGNIZED_NAME => "unrecognized_name",
            BAD_CERTIFICATE_STATUS_RESPONSE => "bad_certificate_status_response",
            UNKNOWN_PSK_IDENTITY => "unknown_psk_identity",
            CERTIFICATE_REQUIRED => "certificate_required",
            NO_APPLICATION_PROTOCOL => "no_application_protocol",
            _ => "unknown alert",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The peer broke the protocol (or one of our limits). `alert` is what we sent it,
    /// `what` a fixed description (never peer data).
    Protocol { alert: u8, what: &'static str },
    /// The server's certificate chain or its CertificateVerify was refused.
    Certificate(CertError),
    /// The server does not speak TLS 1.3 (it chose an older version, or said
    /// `protocol_version`).
    ProtocolVersion,
    /// The ServerHello carried the TLS 1.2/1.1 downgrade sentinel (RFC 8446 section 4.1.3):
    /// someone in the middle removed TLS 1.3, or the server is broken.
    Downgrade,
    /// The server wants a key exchange group this client does not implement (it asked for
    /// it in a HelloRetryRequest; only x25519 is offered).
    UnsupportedGroup(u16),
    /// A record failed authentication (forged, corrupted, or out of order).
    BadRecordMac,
    /// The peer sent a fatal alert with this description.
    AlertReceived(u8),
    /// The connection ended without `close_notify`: the data may be truncated (a truncation
    /// attack, or a server that closes uncleanly). `in_handshake`: before it completed.
    Truncated { in_handshake: bool },
    /// The peer's first bytes are not a TLS record (e.g. a plain HTTP server).
    NotTls,
    /// Writing after [`crate::Client::close`].
    Closed,
    /// A limit of this implementation or a broken invariant (`what` says which).
    Internal(&'static str),
}

pub type Result<T> = core::result::Result<T, Error>;

impl Error {
    pub(crate) const fn proto(alert: u8, what: &'static str) -> Error {
        Error::Protocol { alert, what }
    }

    pub(crate) const fn decode(what: &'static str) -> Error {
        Error::Protocol {
            alert: alert::DECODE_ERROR,
            what,
        }
    }

    pub(crate) const fn unexpected(what: &'static str) -> Error {
        Error::Protocol {
            alert: alert::UNEXPECTED_MESSAGE,
            what,
        }
    }

    pub(crate) const fn illegal(what: &'static str) -> Error {
        Error::Protocol {
            alert: alert::ILLEGAL_PARAMETER,
            what,
        }
    }

    /// The fatal alert to send the peer for this error, if any (none when the peer ended the
    /// connection itself or the transport is gone).
    pub fn alert_to_send(&self) -> Option<u8> {
        match *self {
            Error::Protocol { alert, .. } => Some(alert),
            Error::Certificate(CertError::BadSignature) => Some(alert::DECRYPT_ERROR),
            Error::Certificate(c) => Some(c.alert()),
            Error::ProtocolVersion => Some(alert::PROTOCOL_VERSION),
            Error::Downgrade => Some(alert::ILLEGAL_PARAMETER),
            // A HelloRetryRequest for a group not in our supported_groups (4.1.4).
            Error::UnsupportedGroup(_) => Some(alert::ILLEGAL_PARAMETER),
            Error::BadRecordMac => Some(alert::BAD_RECORD_MAC),
            Error::Internal(_) => Some(alert::INTERNAL_ERROR),
            Error::AlertReceived(_) | Error::Truncated { .. } | Error::NotTls | Error::Closed => {
                None
            }
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Error::Protocol { alert: a, what } => {
                write!(f, "TLS protocol error: {what} ({})", alert::name(a))
            }
            Error::Certificate(c) => write!(f, "{c}"),
            Error::ProtocolVersion => f.write_str("the server does not support TLS 1.3"),
            Error::Downgrade => {
                f.write_str("TLS downgrade detected (the server hello asks for an older version)")
            }
            Error::UnsupportedGroup(g) => write!(
                f,
                "the server requires a key exchange group this client does not support (0x{g:04x}; only x25519)"
            ),
            Error::BadRecordMac => f.write_str("a TLS record failed authentication"),
            Error::AlertReceived(a) if a == alert::PROTOCOL_VERSION => {
                f.write_str("the server does not support TLS 1.3 (protocol_version alert)")
            }
            Error::AlertReceived(a) => {
                write!(
                    f,
                    "the server sent a fatal TLS alert: {} ({a})",
                    alert::name(a)
                )
            }
            Error::Truncated { in_handshake: true } => {
                f.write_str("the server closed the connection during the TLS handshake")
            }
            Error::Truncated {
                in_handshake: false,
            } => f.write_str(
                "the connection ended without a TLS close_notify (data may be truncated)",
            ),
            Error::NotTls => f.write_str("the server did not answer with TLS"),
            Error::Closed => f.write_str("the TLS connection is closed"),
            Error::Internal(what) => write!(f, "TLS internal error: {what}"),
        }
    }
}
