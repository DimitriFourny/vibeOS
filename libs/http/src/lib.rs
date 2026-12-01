//! # vibe-http — network wire formats for userspace
//!
//! A pure library (`no_std` + `alloc`, no syscalls, no globals) holding the protocol logic
//! the network tools share, so it is tested on the host against hostile input:
//!
//! * [`url`] — URL parsing and redirect resolution.
//! * [`dns`] — DNS queries/answers (A records, CNAME chains, compression), `/etc/hosts`.
//! * [`netconf`] — the saved network configuration (`/data/etc/net.conf`): parsing, writing
//!   and the field checks the Settings page shows.
//! * [`http`] — an HTTP/1.1 client generic over a byte stream ([`http::Conn`]) and a way to
//!   open one ([`http::Connector`]): request encoding, response heads, `Content-Length`,
//!   chunked and until-close bodies, redirects (with loop and count limits, across `http`
//!   and `https`). The connector decides how to reach each scheme (`vibe_rt::tls` brings
//!   TLS).
//! * [`push`] — the same response framing driven by the caller (bytes in as they arrive), for
//!   event loops and long streamed responses.
//! * [`sse`] — server-sent events (`text/event-stream`), decoded incrementally.
//!
//! `vibe-rt` uses [`dns`] for its resolver; `curl` and `wget` use [`http`] over
//! `vibe_rt::tls::HttpsConnector` (TCP, or TLS for `https://`).

#![no_std]

extern crate alloc;

pub mod dns;
pub mod http;
pub mod netconf;
pub mod push;
pub mod sse;
pub mod url;
