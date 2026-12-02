//! # vibe-ssh — the SSH-2 server protocol as a pure library
//!
//! `no_std` + `alloc`, no syscalls: bytes, time (milliseconds) and randomness (a
//! [`CryptoRng`](vibe_crypto::rand::CryptoRng)) in; bytes and [`Event`]s out. `/bin/sshd`
//! does the I/O (sockets, programs, files); everything here is tested on the host, against
//! the host's OpenSSH client too.
//!
//! | module | what |
//! |---|---|
//! | [`server`] | the [`Server`] state machine: identification, key exchange and re-keys, public-key authentication, `session` channels |
//! | [`transport`] | binary packets under `chacha20-poly1305@openssh.com`, sequence numbers, bounded buffers |
//! | [`kex`] | KEXINIT, negotiation, `curve25519-sha256` exchange hash and key derivation |
//! | [`keys`] | the host key and its file, key and signature blobs, `authorized_keys`, fingerprints |
//! | [`wire`] | RFC 4251 data types (bounds-checked reader), mpint, base64 |
//! | [`msg`] | message numbers and algorithm names |
//! | [`authorized`] | `authorized_keys` as a list to show and edit (add/remove lines, keep the rest), on `sshd`'s own line rule |
//! | [`conf`] | `sshd`'s settings (`/data/etc/sshd.conf`, the `sshd=` boot argument) and the rewrite Settings uses |
//! | [`admit`] | which connections to keep when a new one arrives (unauthenticated ones are dropped oldest first) |
//! | [`typed`] | keys typed in a remote terminal: Ctrl-C after the bytes typed before it |
//! | `client` | (feature `client`, tests only) the client half: drives a server in tests |
//!
//! ## One suite, nothing negotiable downwards
//!
//! Key exchange `curve25519-sha256` (or its `@libssh.org` alias), host key `ssh-ed25519`,
//! cipher `chacha20-poly1305@openssh.com` (its own MAC), no compression, **strict key
//! exchange required** (`kex-strict-c-v00@openssh.com`: OpenSSH 9.6 and later; the Terrapin
//! countermeasure). `ext-info-c` gets `server-sig-algs = ssh-ed25519`. Re-keys answer the
//! client's and start our own after [`Limits`]' bytes, packets or time.
//!
//! Authentication is `publickey` with `ssh-ed25519` keys from `authorized_keys` only (no
//! passwords, keyboard-interactive, host-based or `none`); the signature covers the session
//! identifier as RFC 4252 section 7 says. Any user name is accepted: vibeOS has one user and
//! the key is the credential.
//!
//! Channels: `session` only (at most [`Limits::max_channels`]), with `pty-req`, `env`
//! (`LANG`, `LC_*`, `TERM`), `shell`, `exec`, `window-change`, `signal`, EOF, close and
//! `exit-status` from the glue. Refused: port forwarding (`direct-tcpip`, `tcpip-forward`),
//! agent and X11 forwarding, subsystems (no SFTP/scp), every other global request (keep-alives
//! get the REQUEST_FAILURE they expect).
//!
//! ## Threat model
//!
//! The peer is hostile until it has signed the session identifier with an authorized key:
//! it may send any bytes, in any order, at any speed, or nothing at all. Against that:
//! every length is checked before anything is sliced or allocated; packets are bounded
//! (16 KiB before authentication, 35000 bytes after) and the receive buffer holds one;
//! replies stop being produced while the client does not read ([`server::OUTPUT_LIMIT`]);
//! every phase has a deadline counted from the connection's start, which nothing the peer
//! sends extends (identification 5 s, key exchange 10 s, login 30 s), and no re-key is
//! allowed before authentication; silent connections are pushed out by newcomers
//! ([`admit`]); a client that stops answering keep-alive probes is disconnected; a forged or
//! corrupted packet ends the connection without a reply; a failed send is final (no nonce
//! is ever used twice) and every error of the glue's calls ends the connection; nothing
//! panics on input (the mutation tests check it). Signatures are verified
//! only for keys that are authorized (so strangers cannot make us do Ed25519 work beyond the
//! cheap checks); `authorized_keys` comparisons are constant time; secrets (ephemeral
//! X25519 key, shared secret, session keys, host key) live in types that erase themselves.
//! Logs never get key material or packet contents.
//!
//! **Secrets and the stack.** Guaranteed, in dev and release builds, on the host and on the
//! target (`tests/residue.rs` and `user/tests`' `ssh::session_residue` read the dead stack
//! after every phase of a session; `tests/erasure_layers.rs` counts each layer): after a key
//! exchange (initial or re-key) and after sealing and opening packets, dead stack holds no copy
//! of either direction's 64-byte key, of the X25519 shared secret or of our ephemeral X25519
//! private key. How: the shared secret and the direction keys exist only inside
//! `x25519::SecretKey::agree`'s scrubbed scope and the keys are written from there straight
//! into the transport's boxed cipher slots ([`kex::agree`], [`transport`]); each side's
//! exchange step runs out of line and is followed by [`kex::scrub_exchange`]; every packet
//! seal, open and length decryption scrubs its own frames (vibe-crypto). Not covered: the
//! host key's Ed25519 signing (vibe-crypto scrubs it and checks that itself); the exchange
//! hash and session id (public); key material in live memory (the boxed slots, the
//! [`HostKey`]) and in the heap the allocator reuses (slots are erased when replaced or
//! dropped); the randomness generator's state; callee-saved registers; whatever the OS copies.
//!
//! After authentication the client is the owner: it runs programs with the rights `sshd`
//! gives them. What this does not protect against: an attacker who can read the host key
//! file or write `authorized_keys` (vibeOS has no file permissions yet: any local program
//! can); traffic analysis (packet sizes and timing are visible); denial of service by
//! someone who can open many TCP connections quickly (bounded by `sshd`, not prevented:
//! evicting a real login takes several connections during its sub-second handshake);
//! a compromised client machine. As in OpenSSH, the signature-less `publickey` query tells a
//! client whether a key it already holds is authorized (an oracle on public data), and a
//! client offering more than 6 wrong keys is disconnected before trying the right one
//! (`ssh -i KEY -o IdentitiesOnly=yes`).
//!
//! Ending a session kills the program `sshd` started (`/bin/sh`), not the programs *it*
//! started: those keep running after a disconnect until they exit (vibeOS has no process
//! groups or jobs to kill a tree; the GUI terminal has the same property).
//!
//! Deliberately absent: every other algorithm, certificates, passwords, port/agent/X11
//! forwarding, SFTP/scp, compression, the `none` cipher, host key rotation
//! (`hostkeys-00@openssh.com`), `ping@openssh.com`.

#![no_std]

extern crate alloc;
#[cfg(test)]
extern crate std;

pub mod admit;
pub mod authorized;
pub mod conf;
pub mod error;
pub mod kex;
pub mod keys;
pub mod msg;
pub mod server;
pub mod transport;
pub mod typed;
pub mod wire;

#[cfg(any(test, feature = "client"))]
pub mod client;

#[cfg(any(test, feature = "testing"))]
#[doc(hidden)]
pub mod testing;

#[cfg(test)]
mod tests;

pub use error::{Error, Result};
pub use keys::{AuthorizedKeys, HostKey};
pub use server::{Config, Event, KeySource, Limits, Pty, Server, Signal, WinSize};
