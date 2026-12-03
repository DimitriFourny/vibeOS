//! The client half, for tests only (feature `client`; `/bin/sshd` does not include it): enough
//! of SSH to drive a [`crate::Server`] through a real handshake, authentication and sessions,
//! and to misbehave on purpose ([`Client::send_raw`]). Sans-I/O like the server: feed it
//! bytes with [`Client::input`], take its bytes from [`Client::take_output`], read
//! [`Client::events`].
//!
//! It verifies the server's host-key signature over the exchange hash and requires strict
//! key exchange, so a test against a real server is a real check of both.

use alloc::vec;
use alloc::vec::Vec;

use alloc::boxed::Box;
use vibe_crypto::rand::CryptoRng;
use vibe_crypto::x25519;

use crate::error::{Error, Result};
use crate::kex::{self, Transcript};
use crate::keys::{self, HostKey};
use crate::msg::*;
use crate::transport::{MAX_PACKET, Receiver, Sender};
use crate::wire::{Reader, put_bool, put_string, put_u32};

pub const CLIENT_VERSION: &[u8] = b"SSH-2.0-vibeOS_testclient";

/// What the server said (owned: tests only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientEvent {
    /// A key exchange finished; the server's host key.
    KexDone([u8; 32]),
    ExtInfo,
    ServiceAccept,
    AuthFailure,
    PkOk,
    AuthSuccess,
    /// Our channel `local` was opened as `remote` on the server.
    Opened {
        local: u32,
        remote: u32,
    },
    OpenFailed {
        local: u32,
        code: u32,
    },
    Success(u32),
    Failure(u32),
    Data(u32, Vec<u8>),
    /// Extended data (channel, type code: 1 = stderr, bytes).
    ExtData(u32, u32, Vec<u8>),
    Eof(u32),
    Close(u32),
    ExitStatus(u32, u32),
    WindowAdjust(u32, u32),
    GlobalFailure,
    GlobalSuccess,
    /// The server asked something (a keep-alive); answered with REQUEST_FAILURE.
    GlobalRequest,
    Unimplemented(u32),
    Disconnect(u32),
}

enum Kex {
    Idle,
    /// Our KEXINIT and ECDH_INIT went out; our ephemeral key, boxed where it stays.
    Waiting(Box<x25519::SecretKey>),
    /// We sent NEWKEYS; the server's switches to the receive key staged in the transport.
    WaitNewKeys,
}

pub struct Client<R: CryptoRng> {
    rng: R,
    rx: Receiver,
    tx: Sender,
    v_s: Option<Vec<u8>>,
    our_kexinit: Vec<u8>,
    their_kexinit: Vec<u8>,
    kex: Kex,
    session_id: Option<[u8; 32]>,
    pub host_key: Option<[u8; 32]>,
    pub events: Vec<ClientEvent>,
    /// Data the server may still send us, per channel (we re-open it ourselves).
    next_channel: u32,
    /// Strict KEX marker in our first KEXINIT (tests turn it off).
    pub strict: bool,
}

impl<R: CryptoRng> Client<R> {
    pub fn new(rng: R) -> Client<R> {
        let mut c = Client {
            rng,
            rx: Receiver::new(),
            tx: Sender::new(),
            v_s: None,
            our_kexinit: Vec::new(),
            their_kexinit: Vec::new(),
            kex: Kex::Idle,
            session_id: None,
            host_key: None,
            events: Vec::new(),
            next_channel: 0,
            strict: true,
        };
        c.rx.set_max_len(MAX_PACKET);
        c.tx.raw(CLIENT_VERSION);
        c.tx.raw(b"\r\n");
        c
    }

    /// Starts a key exchange (the first one, or a re-key). Out of line, then the dead stack
    /// is scrubbed (the ephemeral key passed through it: `kex` module docs).
    pub fn start_kex(&mut self) -> Result<()> {
        let r = self.start_kex_inner();
        kex::scrub_exchange();
        r
    }

    #[inline(never)]
    fn start_kex_inner(&mut self) -> Result<()> {
        let mut cookie = [0u8; 16];
        self.rng.fill_bytes(&mut cookie);
        self.our_kexinit = kex::client_kexinit(&cookie);
        if !self.strict {
            self.our_kexinit = strip_strict(&self.our_kexinit);
        }
        let m = self.our_kexinit.clone();
        self.tx.send(&[&m])?;
        let eph = Box::new(x25519::SecretKey::generate(&mut self.rng));
        let mut init = vec![KEX_ECDH_INIT];
        put_string(&mut init, eph.public_key().as_bytes());
        self.tx.send(&[&init])?;
        self.kex = Kex::Waiting(eph);
        Ok(())
    }

    pub fn session_id(&self) -> Option<&[u8; 32]> {
        self.session_id.as_ref()
    }

    /// Bytes queued for the server.
    pub fn output_len(&self) -> usize {
        self.tx.pending_len()
    }

    pub fn take_output(&mut self) -> Vec<u8> {
        let v = self.tx.pending().to_vec();
        self.tx.sent(v.len());
        v
    }

    /// Feeds bytes from the server.
    pub fn input(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let space = self.rx.space();
            if space.is_empty() {
                self.process()?;
                if self.rx.space().is_empty() {
                    return Err(Error::proto("client buffer stuck"));
                }
                continue;
            }
            let n = space.len().min(data.len());
            space[..n].copy_from_slice(&data[..n]);
            self.rx.filled(n);
            data = &data[n..];
            self.process()?;
        }
        self.process()
    }

    fn process(&mut self) -> Result<()> {
        if self.v_s.is_none() {
            let Some(r) = self.rx.line()? else {
                return Ok(());
            };
            let l = self.rx.buf[r].to_vec();
            if !l.starts_with(b"SSH-2.0-") {
                return Err(Error::proto("not an SSH server"));
            }
            self.v_s = Some(l);
        }
        while let Some(r) = self.rx.next_packet()? {
            let p = self.rx.buf[r].to_vec();
            self.packet(&p)?;
        }
        Ok(())
    }

    /// The exchange step, out of line (the caller scrubs its dead stack): agreement, keys
    /// staged straight into the transport, the host's signature checked, NEWKEYS sent.
    #[inline(never)]
    fn on_ecdh_reply(&mut self, p: &[u8]) -> Result<()> {
        let mut r = Reader::new(&p[1..]);
        let Kex::Waiting(eph) = core::mem::replace(&mut self.kex, Kex::Idle) else {
            return Err(Error::kex("unexpected ECDH reply"));
        };
        let k_s = r.string()?;
        let q_s = *r.fixed::<32>()?;
        let sig = r.string()?;
        r.finish()?;
        let host = keys::parse_public_blob(k_s).ok_or(Error::kex("bad host key"))?;
        let q_c = *eph.public_key().as_bytes();
        let t = Transcript {
            v_c: CLIENT_VERSION,
            v_s: self.v_s.as_deref().unwrap_or(&[]),
            i_c: &self.our_kexinit,
            i_s: &self.their_kexinit,
            k_s,
            q_c: &q_c,
            q_s: &q_s,
        };
        let (tx, rx) = (&mut self.tx, &mut self.rx);
        let h = kex::agree(&eph, &q_s, &t, self.session_id.as_ref(), |c2s, s2c| {
            tx.stage_key(c2s);
            rx.stage_key(s2c);
        })?;
        drop(eph);
        let sig = keys::parse_signature_blob(sig).ok_or(Error::kex("bad signature"))?;
        if !keys::verify(&host, &h, &sig) {
            return Err(Error::kex("host key signature does not verify"));
        }
        if self.host_key.is_some_and(|h| h != host) {
            return Err(Error::kex("host key changed during a re-key"));
        }
        self.host_key = Some(host);
        self.session_id.get_or_insert(h);
        self.tx.send(&[&[NEWKEYS]])?;
        self.tx.switch_key()?;
        self.kex = Kex::WaitNewKeys;
        Ok(())
    }

    fn packet(&mut self, p: &[u8]) -> Result<()> {
        let mut r = Reader::new(&p[1..]);
        match p[0] {
            KEXINIT => {
                let k = kex::parse_kexinit(p)?;
                kex::check_server_kexinit(&k, self.session_id.is_none())?;
                self.their_kexinit = p.to_vec();
                if let Kex::Idle = self.kex {
                    self.start_kex()?;
                }
            }
            KEX_ECDH_REPLY => {
                let res = self.on_ecdh_reply(p);
                kex::scrub_exchange();
                res?;
            }
            NEWKEYS => {
                let Kex::WaitNewKeys = core::mem::replace(&mut self.kex, Kex::Idle) else {
                    return Err(Error::kex("unexpected NEWKEYS"));
                };
                self.rx.switch_key()?;
                self.events
                    .push(ClientEvent::KexDone(self.host_key.unwrap()));
            }
            EXT_INFO => self.events.push(ClientEvent::ExtInfo),
            SERVICE_ACCEPT => self.events.push(ClientEvent::ServiceAccept),
            USERAUTH_FAILURE => self.events.push(ClientEvent::AuthFailure),
            USERAUTH_PK_OK => self.events.push(ClientEvent::PkOk),
            USERAUTH_SUCCESS => self.events.push(ClientEvent::AuthSuccess),
            CHANNEL_OPEN_CONFIRMATION => {
                let local = r.u32()?;
                let remote = r.u32()?;
                self.events.push(ClientEvent::Opened { local, remote });
            }
            CHANNEL_OPEN_FAILURE => {
                let local = r.u32()?;
                let code = r.u32()?;
                self.events.push(ClientEvent::OpenFailed { local, code });
            }
            CHANNEL_SUCCESS => self.events.push(ClientEvent::Success(r.u32()?)),
            CHANNEL_FAILURE => self.events.push(ClientEvent::Failure(r.u32()?)),
            CHANNEL_DATA => {
                let ch = r.u32()?;
                let d = r.string()?.to_vec();
                self.events.push(ClientEvent::Data(ch, d));
            }
            CHANNEL_EXTENDED_DATA => {
                let ch = r.u32()?;
                let code = r.u32()?;
                let d = r.string()?.to_vec();
                self.events.push(ClientEvent::ExtData(ch, code, d));
            }
            CHANNEL_EOF => self.events.push(ClientEvent::Eof(r.u32()?)),
            CHANNEL_CLOSE => self.events.push(ClientEvent::Close(r.u32()?)),
            CHANNEL_WINDOW_ADJUST => {
                let ch = r.u32()?;
                let n = r.u32()?;
                self.events.push(ClientEvent::WindowAdjust(ch, n));
            }
            CHANNEL_REQUEST => {
                let ch = r.u32()?;
                if r.string()? == b"exit-status" {
                    r.bool()?;
                    let st = r.u32()?;
                    self.events.push(ClientEvent::ExitStatus(ch, st));
                }
            }
            REQUEST_FAILURE => self.events.push(ClientEvent::GlobalFailure),
            GLOBAL_REQUEST => {
                // Like OpenSSH: nothing is granted, but a reply is owed (keep-alives).
                r.string()?;
                if r.bool()? {
                    self.tx.send(&[&[REQUEST_FAILURE]])?;
                }
                self.events.push(ClientEvent::GlobalRequest);
            }
            REQUEST_SUCCESS => self.events.push(ClientEvent::GlobalSuccess),
            UNIMPLEMENTED => self.events.push(ClientEvent::Unimplemented(r.u32()?)),
            DISCONNECT => self.events.push(ClientEvent::Disconnect(r.u32()?)),
            _ => {}
        }
        Ok(())
    }

    // ---- requests ---------------------------------------------------------------------

    /// Any payload, as is (for misbehaving on purpose).
    pub fn send_raw(&mut self, payload: &[u8]) -> Result<()> {
        self.tx.send(&[payload])
    }

    /// Raw bytes on the wire (before encryption starts, or garbage).
    pub fn send_bytes(&mut self, b: &[u8]) {
        self.tx.raw(b);
    }

    pub fn service_request(&mut self, name: &[u8]) -> Result<()> {
        let mut m = vec![SERVICE_REQUEST];
        put_string(&mut m, name);
        self.send_raw(&m)
    }

    /// The `publickey` request for `key`: a query without signature, or signed.
    pub fn userauth_request(&mut self, user: &str, key: &HostKey, sign: bool) -> Result<()> {
        let blob = key.public_blob();
        let mut body = Vec::new();
        put_string(&mut body, user.as_bytes());
        put_string(&mut body, b"ssh-connection");
        put_string(&mut body, b"publickey");
        put_bool(&mut body, sign);
        put_string(&mut body, HOST_KEY_ED25519.as_bytes());
        put_string(&mut body, &blob);
        let mut m = vec![USERAUTH_REQUEST];
        m.extend_from_slice(&body);
        if sign {
            let sid = self.session_id.ok_or(Error::proto("no session yet"))?;
            let mut data = Vec::new();
            put_string(&mut data, &sid);
            data.push(USERAUTH_REQUEST);
            data.extend_from_slice(&body);
            let sig = keys::signature_blob(&key.sign(&data));
            put_string(&mut m, &sig);
        }
        self.send_raw(&m)
    }

    pub fn userauth_method(&mut self, user: &str, method: &str, rest: &[u8]) -> Result<()> {
        let mut m = vec![USERAUTH_REQUEST];
        put_string(&mut m, user.as_bytes());
        put_string(&mut m, b"ssh-connection");
        put_string(&mut m, method.as_bytes());
        m.extend_from_slice(rest);
        self.send_raw(&m)
    }

    /// Opens a session channel; returns our id for it.
    pub fn open_session(&mut self, window: u32, max_packet: u32) -> Result<u32> {
        self.open_channel(b"session", window, max_packet, &[])
    }

    pub fn open_channel(
        &mut self,
        ty: &[u8],
        window: u32,
        max_packet: u32,
        extra: &[u8],
    ) -> Result<u32> {
        let id = self.next_channel;
        self.next_channel += 1;
        let mut m = vec![CHANNEL_OPEN];
        put_string(&mut m, ty);
        put_u32(&mut m, id);
        put_u32(&mut m, window);
        put_u32(&mut m, max_packet);
        m.extend_from_slice(extra);
        self.send_raw(&m)?;
        Ok(id)
    }

    /// A channel request; `body` follows `want_reply`.
    pub fn request(
        &mut self,
        remote: u32,
        kind: &str,
        want_reply: bool,
        body: &[u8],
    ) -> Result<()> {
        let mut m = vec![CHANNEL_REQUEST];
        put_u32(&mut m, remote);
        put_string(&mut m, kind.as_bytes());
        put_bool(&mut m, want_reply);
        m.extend_from_slice(body);
        self.send_raw(&m)
    }

    pub fn pty(&mut self, remote: u32, term: &str, cols: u32, rows: u32) -> Result<()> {
        let mut b = Vec::new();
        put_string(&mut b, term.as_bytes());
        for v in [cols, rows, 0, 0] {
            put_u32(&mut b, v);
        }
        put_string(&mut b, &[0]);
        self.request(remote, "pty-req", true, &b)
    }

    pub fn exec(&mut self, remote: u32, cmd: &str) -> Result<()> {
        let mut b = Vec::new();
        put_string(&mut b, cmd.as_bytes());
        self.request(remote, "exec", true, &b)
    }

    pub fn data(&mut self, remote: u32, d: &[u8]) -> Result<()> {
        let mut m = vec![CHANNEL_DATA];
        put_u32(&mut m, remote);
        put_string(&mut m, d);
        self.send_raw(&m)
    }

    pub fn window_adjust(&mut self, remote: u32, n: u32) -> Result<()> {
        let mut m = vec![CHANNEL_WINDOW_ADJUST];
        put_u32(&mut m, remote);
        put_u32(&mut m, n);
        self.send_raw(&m)
    }

    pub fn eof(&mut self, remote: u32) -> Result<()> {
        let mut m = vec![CHANNEL_EOF];
        put_u32(&mut m, remote);
        self.send_raw(&m)
    }

    pub fn close(&mut self, remote: u32) -> Result<()> {
        let mut m = vec![CHANNEL_CLOSE];
        put_u32(&mut m, remote);
        self.send_raw(&m)
    }

    pub fn global_request(&mut self, name: &str, want_reply: bool) -> Result<()> {
        let mut m = vec![GLOBAL_REQUEST];
        put_string(&mut m, name.as_bytes());
        put_bool(&mut m, want_reply);
        self.send_raw(&m)
    }

    /// Takes the events so far.
    pub fn take_events(&mut self) -> Vec<ClientEvent> {
        core::mem::take(&mut self.events)
    }

    /// Whether a key exchange is in progress (connection messages must wait).
    pub fn in_kex(&self) -> bool {
        !matches!(self.kex, Kex::Idle)
    }
}

/// Our KEXINIT without the strict-KEX marker (to test that the server requires it).
fn strip_strict(k: &[u8]) -> Vec<u8> {
    let p = kex::parse_kexinit(k).unwrap();
    let mut v = vec![KEXINIT];
    v.extend_from_slice(&k[1..17]);
    for (i, l) in p.lists.iter().enumerate() {
        if i == 0 {
            let names: Vec<&[u8]> = l
                .split(|&b| b == b',')
                .filter(|n| *n != KEX_STRICT_CLIENT.as_bytes())
                .collect();
            put_string(&mut v, &names.join(&b','));
        } else {
            put_string(&mut v, l);
        }
    }
    put_bool(&mut v, false);
    put_u32(&mut v, 0);
    v
}
