//! Message numbers (RFC 4250 section 4.1, RFC 8308, RFC 8731) and the fixed algorithm names.

pub const DISCONNECT: u8 = 1;
pub const IGNORE: u8 = 2;
pub const UNIMPLEMENTED: u8 = 3;
pub const DEBUG: u8 = 4;
pub const SERVICE_REQUEST: u8 = 5;
pub const SERVICE_ACCEPT: u8 = 6;
pub const EXT_INFO: u8 = 7;
pub const KEXINIT: u8 = 20;
pub const NEWKEYS: u8 = 21;
pub const KEX_ECDH_INIT: u8 = 30;
pub const KEX_ECDH_REPLY: u8 = 31;
pub const USERAUTH_REQUEST: u8 = 50;
pub const USERAUTH_FAILURE: u8 = 51;
pub const USERAUTH_SUCCESS: u8 = 52;
pub const USERAUTH_BANNER: u8 = 53;
pub const USERAUTH_PK_OK: u8 = 60;
pub const GLOBAL_REQUEST: u8 = 80;
pub const REQUEST_SUCCESS: u8 = 81;
pub const REQUEST_FAILURE: u8 = 82;
pub const CHANNEL_OPEN: u8 = 90;
pub const CHANNEL_OPEN_CONFIRMATION: u8 = 91;
pub const CHANNEL_OPEN_FAILURE: u8 = 92;
pub const CHANNEL_WINDOW_ADJUST: u8 = 93;
pub const CHANNEL_DATA: u8 = 94;
pub const CHANNEL_EXTENDED_DATA: u8 = 95;
pub const CHANNEL_EOF: u8 = 96;
pub const CHANNEL_CLOSE: u8 = 97;
pub const CHANNEL_REQUEST: u8 = 98;
pub const CHANNEL_SUCCESS: u8 = 99;
pub const CHANNEL_FAILURE: u8 = 100;

/// `SSH_MSG_CHANNEL_OPEN_FAILURE` reason codes (RFC 4254 section 5.1).
pub const OPEN_ADMINISTRATIVELY_PROHIBITED: u32 = 1;
pub const OPEN_UNKNOWN_CHANNEL_TYPE: u32 = 3;
pub const OPEN_RESOURCE_SHORTAGE: u32 = 4;

/// The one key exchange (RFC 8731) under its two names.
pub const KEX_CURVE25519: &str = "curve25519-sha256";
pub const KEX_CURVE25519_LIBSSH: &str = "curve25519-sha256@libssh.org";
/// Strict key exchange markers (OpenSSH `PROTOCOL`, the Terrapin countermeasure).
pub const KEX_STRICT_SERVER: &str = "kex-strict-s-v00@openssh.com";
pub const KEX_STRICT_CLIENT: &str = "kex-strict-c-v00@openssh.com";
/// RFC 8308 extension negotiation markers.
pub const EXT_INFO_CLIENT: &str = "ext-info-c";
pub const HOST_KEY_ED25519: &str = "ssh-ed25519";
pub const CIPHER: &str = "chacha20-poly1305@openssh.com";
pub const COMPRESSION_NONE: &str = "none";

/// What this server says in its identification line (RFC 4253 section 4.2, no CR LF).
pub const SERVER_VERSION: &[u8] = b"SSH-2.0-vibeOS_sshd_1";
