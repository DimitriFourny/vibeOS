//! Protocol tests: a scripted TLS 1.3 server (this module) drives the client through every
//! path, valid or not. [`pki`] builds a throw-away Ed25519 CA and leaf in memory (nothing on
//! disk); [`Srv`] answers a ClientHello with a flight whose every message and record can be
//! edited by the test.
//!
//! The server reuses this crate's key schedule, so a bug shared by both sides would cancel
//! out here: the interoperability tests against OpenSSL (`tests/interop.rs`) and the recorded
//! OpenSSL session (`kat.rs`) are what pin the arithmetic.

mod fuzz;
mod kat;
mod paths;
mod record_out;
#[cfg(target_arch = "aarch64")]
mod residue;
mod rfc8448;

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use vibe_crypto::ed25519::SigningKey;
use vibe_crypto::rand::{CryptoRng, Csprng};
use vibe_crypto::x25519::{self, PublicKey, SecretKey};

use crate::client::{Client, Config, HRR_RANDOM};
use crate::codec::{Reader, begin, end, put_u16, put_u24};
use crate::error::{Error, Result};
use crate::record::{ALERT, APPLICATION_DATA, CHANGE_CIPHER_SPEC, HANDSHAKE, RecordOut};
use crate::roots::RootStore;
use crate::suite::{
    CipherSuite, Opener, Sealer, Secret, Transcript, derive_secret, extract, finished_value,
    handshake_salt, master_secret, next_traffic_secret,
};

/// 2030-01-01T00:00:00Z: inside the test certificates' validity.
pub const NOW: u64 = 1_893_456_000;
pub const HOST: &str = "test.example";

// ---- a throw-away PKI ---------------------------------------------------------------------

fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut v = vec![tag];
    let n = content.len();
    if n < 128 {
        v.push(n as u8);
    } else if n < 256 {
        v.extend_from_slice(&[0x81, n as u8]);
    } else {
        v.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]);
    }
    v.extend_from_slice(content);
    v
}

fn seq(parts: &[&[u8]]) -> Vec<u8> {
    tlv(0x30, &parts.concat())
}

fn name(cn: &str) -> Vec<u8> {
    let atv = seq(&[&[0x06, 0x03, 0x55, 0x04, 0x03], &tlv(0x0c, cn.as_bytes())]);
    seq(&[&tlv(0x31, &atv)])
}

const ED25519_ALG: [u8; 7] = [0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70];

/// An Ed25519-signed v3 certificate.
fn cert(
    serial: u8,
    issuer: &str,
    subject: &str,
    key: &[u8; 32],
    ext: &[u8],
    signer: &SigningKey,
) -> Vec<u8> {
    let mut bits = vec![0u8];
    bits.extend_from_slice(key);
    let spki = seq(&[&ED25519_ALG, &tlv(0x03, &bits)]);
    let validity = seq(&[&tlv(0x17, b"200101000000Z"), &tlv(0x17, b"391231235959Z")]);
    let tbs = seq(&[
        &[0xa0, 0x03, 0x02, 0x01, 0x02],
        &[0x02, 0x01, serial],
        &ED25519_ALG,
        &name(issuer),
        &validity,
        &name(subject),
        &spki,
        &tlv(0xa3, &seq(&[ext])),
    ]);
    let sig = signer.sign(&tbs).to_bytes();
    let mut sbits = vec![0u8];
    sbits.extend_from_slice(&sig);
    seq(&[&tbs, &ED25519_ALG, &tlv(0x03, &sbits)])
}

pub struct Pki {
    pub roots: Arc<RootStore>,
    pub chain: Vec<Vec<u8>>,
    pub leaf_key: SigningKey,
}

/// A CA ("Test CA <seed>") and a leaf for `host` (SAN dNSName), both Ed25519, keys from
/// `seed`.
pub fn pki(host: &str, seed: u8) -> Pki {
    let ca_name = alloc::format!("Test CA {seed}");
    let ca_name = ca_name.as_str();
    let ca_key = SigningKey::from_seed(&[seed; 32]);
    let leaf_key = SigningKey::from_seed(&[seed ^ 0x55; 32]);
    let bc = seq(&[
        &[0x06, 0x03, 0x55, 0x1d, 0x13],
        &[0x01, 0x01, 0xff],
        &tlv(0x04, &seq(&[&[0x01, 0x01, 0xff]])),
    ]);
    let ca = cert(
        1,
        ca_name,
        ca_name,
        ca_key.verifying_key().as_bytes(),
        &bc,
        &ca_key,
    );
    let san = seq(&[
        &[0x06, 0x03, 0x55, 0x1d, 0x11],
        &tlv(0x04, &seq(&[&tlv(0x82, host.as_bytes())])),
    ]);
    let leaf = cert(
        2,
        ca_name,
        "leaf",
        leaf_key.verifying_key().as_bytes(),
        &san,
        &ca_key,
    );
    let mut roots = RootStore::new();
    roots.add_der(ca).expect("test CA parses");
    Pki {
        roots: Arc::new(roots),
        chain: vec![leaf],
        leaf_key,
    }
}

// ---- deterministic randomness -----------------------------------------------------------

pub fn rng(seed: u8) -> Csprng {
    Csprng::new(&[seed; 32])
}

/// A small non-cryptographic generator for choosing mutations.
pub struct TestRng(pub u64);

impl TestRng {
    pub fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

// ---- the client side --------------------------------------------------------------------

pub fn config(pki: &Pki) -> Config {
    Config::new(pki.roots.clone())
}

pub fn client(cfg: Config, seed: u8) -> Client {
    Client::new(Arc::new(cfg), HOST, NOW, &mut rng(seed)).expect("client")
}

/// Everything the client wants to send.
pub fn take(c: &mut Client) -> Vec<u8> {
    let v = c.output().to_vec();
    c.consume_output(v.len());
    v
}

std::thread_local! {
    /// Application data `feed_chunked` had to read to make room; `read_all` returns it first.
    static DRAINED: core::cell::RefCell<Vec<u8>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// Feeds `data` to the client through its input buffer, `chunk` bytes at a time.
pub fn feed_chunked(c: &mut Client, mut data: &[u8], chunk: usize) -> Result<()> {
    while !data.is_empty() {
        // Make room the way the glue does: read what is readable.
        if c.input_space().is_empty() && c.error().is_none() && !c.peer_closed() {
            let mut b = [0u8; 4096];
            loop {
                let n = c.read(&mut b)?;
                if n == 0 {
                    break;
                }
                DRAINED.with(|d| d.borrow_mut().extend_from_slice(&b[..n]));
            }
        }
        let space = c.input_space();
        if space.is_empty() {
            return c
                .error()
                .map_or(Err(Error::Internal("no input space")), Err);
        }
        let n = data.len().min(space.len()).min(chunk);
        space[..n].copy_from_slice(&data[..n]);
        c.input_filled(n)?;
        data = &data[n..];
    }
    Ok(())
}

pub fn feed(c: &mut Client, data: &[u8]) -> Result<()> {
    feed_chunked(c, data, usize::MAX)
}

/// Reads all decrypted application data now available.
pub fn read_all(c: &mut Client) -> Result<Vec<u8>> {
    let mut v = DRAINED.with(|d| core::mem::take(&mut *d.borrow_mut()));
    let mut b = [0u8; 1000];
    loop {
        let n = c.read(&mut b)?;
        if n == 0 {
            return Ok(v);
        }
        v.extend_from_slice(&b[..n]);
    }
}

// ---- the scripted server ----------------------------------------------------------------

/// Splits records: (type, version, body).
pub fn records(b: &[u8]) -> Vec<(u8, u16, Vec<u8>)> {
    let mut r = Reader::new(b);
    let mut v = Vec::new();
    while !r.is_empty() {
        let t = r.u8().unwrap();
        let ver = r.u16().unwrap();
        v.push((t, ver, r.vec16().unwrap().to_vec()));
    }
    v
}

/// What the ClientHello said that the server needs.
pub struct Hello {
    pub msg: Vec<u8>,
    pub session_id: Vec<u8>,
    pub key_share: [u8; 32],
    pub suites: Vec<u16>,
    pub exts: Vec<(u16, Vec<u8>)>,
}

pub fn parse_client_hello(msg: &[u8]) -> Hello {
    assert_eq!(msg[0], 1);
    let mut r = Reader::new(&msg[4..]);
    assert_eq!(r.u16().unwrap(), 0x0303);
    r.take(32).unwrap();
    let session_id = r.vec8().unwrap().to_vec();
    let mut sr = Reader::new(r.vec16().unwrap());
    let mut suites = Vec::new();
    while !sr.is_empty() {
        suites.push(sr.u16().unwrap());
    }
    assert_eq!(r.vec8().unwrap(), &[0]);
    let mut er = Reader::new(r.vec16().unwrap());
    r.finish().unwrap();
    let mut exts = Vec::new();
    let mut key_share = [0u8; 32];
    while !er.is_empty() {
        let t = er.u16().unwrap();
        let b = er.vec16().unwrap();
        if t == 51 {
            let mut k = Reader::new(b);
            let mut l = Reader::new(k.vec16().unwrap());
            // An empty list (the HelloRetryRequest probe) leaves the share zero.
            if !l.is_empty() {
                assert_eq!(l.u16().unwrap(), 0x001d);
                key_share.copy_from_slice(l.vec16().unwrap());
            }
        }
        exts.push((t, b.to_vec()));
    }
    Hello {
        msg: msg.to_vec(),
        session_id,
        key_share,
        suites,
        exts,
    }
}

/// The ServerHello's fields; tests change them before it is built.
#[derive(Clone)]
pub struct Sh {
    pub legacy_version: u16,
    pub random: [u8; 32],
    pub session_id: Option<Vec<u8>>,
    pub suite: u16,
    pub compression: u8,
    /// `None`: no supported_versions extension.
    pub version: Option<u16>,
    pub group: u16,
    /// `None`: the real key share.
    pub share: Option<Vec<u8>>,
    pub no_key_share: bool,
    pub extra: Vec<(u16, Vec<u8>)>,
    /// No extensions block at all (TLS 1.2 style).
    pub no_extensions: bool,
}

/// One message of the server's encrypted flight.
#[derive(Clone)]
pub enum M {
    Ee(Vec<(u16, Vec<u8>)>),
    Cert {
        chain: Vec<Vec<u8>>,
        entry_ext: Vec<u8>,
    },
    CertReq,
    /// CertificateVerify over the transcript so far. `scheme` 0x0807 signs for real; any
    /// other scheme keeps the Ed25519 signature (a mismatch the client must catch).
    Cv {
        scheme: u16,
        corrupt: bool,
        context: &'static [u8],
    },
    /// Finished over the transcript so far.
    Fin {
        corrupt: bool,
    },
    /// Any bytes, as a handshake message of this type.
    Raw(u8, Vec<u8>),
}

pub struct Srv {
    pub suite: CipherSuite,
    key: SecretKey,
    pub pki_key: SigningKey,
    pub chain: Vec<Vec<u8>>,
    pub t: Option<Transcript>,
    c_hs: Option<Secret>,
    s_hs: Option<Secret>,
    hs_secret: Option<Secret>,
    pub c_ap: Option<Secret>,
    pub s_ap: Option<Secret>,
    pub out: RecordOut,
    pub opener: Option<Opener>,
    pub hello: Option<Hello>,
    /// Encrypted flight records carry at most this many plaintext bytes.
    pub frag: usize,
    /// All handshake messages of the flight in one record (if they fit).
    pub coalesce: bool,
}

impl Srv {
    pub fn new(pki: &Pki, suite: CipherSuite) -> Srv {
        let mut out = RecordOut::new();
        out.plain_version = 0x0303;
        Srv {
            suite,
            key: SecretKey::from_bytes(&[0x42; 32]),
            pki_key: SigningKey::from_seed(pki.leaf_key.seed()),
            chain: pki.chain.clone(),
            t: None,
            c_hs: None,
            s_hs: None,
            hs_secret: None,
            c_ap: None,
            s_ap: None,
            out,
            opener: None,
            hello: None,
            frag: 1 << 14,
            coalesce: false,
        }
    }

    /// Reads the client's first flight (plaintext records only).
    pub fn read_client_hello(&mut self, bytes: &[u8]) -> Hello {
        let mut hs = Vec::new();
        for (t, _, b) in records(bytes) {
            if t == HANDSHAKE {
                hs.extend_from_slice(&b);
            }
        }
        parse_client_hello(&hs)
    }

    pub fn default_sh(&self, hello: &Hello) -> Sh {
        Sh {
            legacy_version: 0x0303,
            random: [7; 32],
            session_id: Some(hello.session_id.clone()),
            suite: self.suite.code(),
            compression: 0,
            version: Some(0x0304),
            group: 0x001d,
            share: None,
            no_key_share: false,
            extra: Vec::new(),
            no_extensions: false,
        }
    }

    pub fn server_hello_msg(&self, sh: &Sh) -> Vec<u8> {
        let mut m = vec![2];
        let b = begin(&mut m, 3);
        put_u16(&mut m, sh.legacy_version);
        m.extend_from_slice(&sh.random);
        let sid = sh.session_id.clone().unwrap_or_default();
        m.push(sid.len() as u8);
        m.extend_from_slice(&sid);
        put_u16(&mut m, sh.suite);
        m.push(sh.compression);
        if !sh.no_extensions {
            let e = begin(&mut m, 2);
            if let Some(v) = sh.version {
                put_u16(&mut m, 43);
                m.extend_from_slice(&[0, 2]);
                put_u16(&mut m, v);
            }
            if !sh.no_key_share {
                put_u16(&mut m, 51);
                let k = begin(&mut m, 2);
                put_u16(&mut m, sh.group);
                let share = sh
                    .share
                    .clone()
                    .unwrap_or_else(|| self.key.public_key().as_bytes().to_vec());
                let s = begin(&mut m, 2);
                m.extend_from_slice(&share);
                end(&mut m, s, 2);
                end(&mut m, k, 2);
            }
            for (t, v) in &sh.extra {
                put_u16(&mut m, *t);
                let x = begin(&mut m, 2);
                m.extend_from_slice(v);
                end(&mut m, x, 2);
            }
            end(&mut m, e, 2);
        }
        end(&mut m, b, 3);
        m
    }

    /// A HelloRetryRequest with these extensions (supported_versions is added).
    pub fn hrr_msg(&self, hello: &Hello, exts: &[(u16, Vec<u8>)]) -> Vec<u8> {
        let mut sh = self.default_sh(hello);
        sh.random = HRR_RANDOM;
        sh.no_key_share = true;
        sh.extra = exts.to_vec();
        self.server_hello_msg(&sh)
    }

    /// Sends a HelloRetryRequest and restarts the transcript the way RFC 8446 4.4.1 says.
    pub fn send_hrr(&mut self, hello: &Hello, exts: &[(u16, Vec<u8>)]) {
        let m = self.hrr_msg(hello, exts);
        let mut t = Transcript::restart_with_message_hash(self.suite.hash(), &hello.msg);
        t.update(&m);
        self.t = Some(t);
        self.out.push(HANDSHAKE, &m).unwrap();
    }

    /// Answers `hello` with `sh` (keys derived from the real shares whatever `sh` says).
    pub fn send_server_hello(&mut self, hello: Hello, sh: &Sh) {
        let alg = self.suite.hash();
        let m = self.server_hello_msg(sh);
        let mut t = self.t.take().unwrap_or_else(|| Transcript::new(alg));
        t.update(&hello.msg);
        t.update(&m);
        let salt = handshake_salt(alg);
        let hs = self
            .key
            .agree(&PublicKey(hello.key_share), |s| {
                extract(alg, salt.as_bytes(), s)
            })
            // No share from the client (the probe): any keys, the client must refuse first.
            .unwrap_or_else(|_| extract(alg, salt.as_bytes(), &[1; 32]));
        let th = t.current();
        let c_hs = derive_secret(alg, &hs, b"c hs traffic", th.as_bytes());
        let s_hs = derive_secret(alg, &hs, b"s hs traffic", th.as_bytes());
        self.out.push(HANDSHAKE, &m).unwrap();
        self.out.key = Some(Sealer::new(self.suite, &s_hs));
        self.opener = Some(Opener::new(self.suite, &c_hs));
        self.c_hs = Some(c_hs);
        self.s_hs = Some(s_hs);
        self.hs_secret = Some(hs);
        self.t = Some(t);
        self.hello = Some(hello);
    }

    fn message(&mut self, m: &M) -> Vec<u8> {
        let alg = self.suite.hash();
        let t = self.t.as_ref().unwrap();
        let (typ, body) = match m {
            M::Ee(exts) => {
                let mut b = Vec::new();
                let e = begin(&mut b, 2);
                for (t, v) in exts {
                    put_u16(&mut b, *t);
                    let x = begin(&mut b, 2);
                    b.extend_from_slice(v);
                    end(&mut b, x, 2);
                }
                end(&mut b, e, 2);
                (8, b)
            }
            M::Cert { chain, entry_ext } => {
                let mut b = vec![0];
                let l = begin(&mut b, 3);
                for c in chain {
                    put_u24(&mut b, c.len());
                    b.extend_from_slice(c);
                    put_u16(&mut b, entry_ext.len() as u16);
                    b.extend_from_slice(entry_ext);
                }
                end(&mut b, l, 3);
                (11, b)
            }
            M::CertReq => (13, vec![0, 0, 8, 0, 13, 0, 4, 0, 2, 0x08, 0x07]),
            M::Cv {
                scheme,
                corrupt,
                context,
            } => {
                let mut content = vec![0x20u8; 64];
                content.extend_from_slice(context);
                content.push(0);
                content.extend_from_slice(t.current().as_bytes());
                let mut sig = self.pki_key.sign(&content).to_bytes();
                if *corrupt {
                    sig[10] ^= 1;
                }
                let mut b = Vec::new();
                put_u16(&mut b, *scheme);
                put_u16(&mut b, 64);
                b.extend_from_slice(&sig);
                (15, b)
            }
            M::Fin { corrupt } => {
                let s_hs = self.s_hs.as_ref().unwrap();
                let mut f = finished_value(alg, s_hs, t.current().as_bytes())
                    .as_bytes()
                    .to_vec();
                if *corrupt {
                    f[0] ^= 0x80;
                }
                (20, f)
            }
            M::Raw(t, b) => (*t, b.clone()),
        };
        let mut msg = vec![typ];
        put_u24(&mut msg, body.len());
        msg.extend_from_slice(&body);
        msg
    }

    /// The encrypted flight; after a `Fin`, the application keys are derived (from the
    /// transcript through it).
    pub fn send_flight(&mut self, msgs: &[M]) {
        let mut all = Vec::new();
        for m in msgs {
            let b = self.message(m);
            self.t.as_mut().unwrap().update(&b);
            if matches!(m, M::Fin { .. }) {
                self.derive_app();
            }
            all.push(b);
        }
        if self.coalesce {
            self.out.push(HANDSHAKE, &all.concat()).unwrap();
        } else {
            for b in all {
                for c in b.chunks(self.frag) {
                    self.out.push(HANDSHAKE, c).unwrap();
                }
            }
        }
    }

    fn derive_app(&mut self) {
        let alg = self.suite.hash();
        let th = self.t.as_ref().unwrap().current();
        let master = master_secret(alg, self.hs_secret.as_ref().unwrap());
        self.c_ap = Some(derive_secret(alg, &master, b"c ap traffic", th.as_bytes()));
        self.s_ap = Some(derive_secret(alg, &master, b"s ap traffic", th.as_bytes()));
    }

    /// Switches the server's sending key to the application key (after its Finished).
    pub fn start_app_keys(&mut self) {
        self.out.key = Some(Sealer::new(self.suite, self.s_ap.as_ref().unwrap()));
    }

    /// The default good flight for `pki` (EE, Certificate, CertificateVerify, Finished).
    pub fn good_flight(&self) -> Vec<M> {
        vec![
            M::Ee(vec![]),
            M::Cert {
                chain: self.chain.clone(),
                entry_ext: vec![],
            },
            M::Cv {
                scheme: 0x0807,
                corrupt: false,
                context: b"TLS 1.3, server CertificateVerify",
            },
            M::Fin { corrupt: false },
        ]
    }

    pub fn take(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.out.out)
    }

    /// Reads the client's second flight (CCS, [Certificate], Finished) and checks its
    /// Finished; returns the handshake messages it saw. Then switches to the application
    /// keys in both directions.
    pub fn read_client_finished(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let alg = self.suite.hash();
        let mut msgs = Vec::new();
        let mut rest = Vec::new();
        for (typ, ver, mut body) in records(bytes) {
            if typ == CHANGE_CIPHER_SPEC {
                assert_eq!(body, [1]);
                continue;
            }
            if self.c_ap.is_some() && msgs.iter().any(|m: &Vec<u8>| m[0] == 20) {
                // After the Finished: application records, kept for the caller.
                let mut r = vec![typ];
                r.extend_from_slice(&ver.to_be_bytes());
                r.extend_from_slice(&(body.len() as u16).to_be_bytes());
                r.extend_from_slice(&body);
                rest.push(r);
                continue;
            }
            assert_eq!(typ, APPLICATION_DATA);
            let n = body.len();
            let mut aad = [23, 3, 3, 0, 0];
            aad[3..].copy_from_slice(&(n as u16).to_be_bytes());
            let tag: [u8; 16] = body[n - 16..].try_into().unwrap();
            self.opener
                .as_mut()
                .unwrap()
                .open(&aad, &mut body[..n - 16], &tag)
                .expect("client record decrypts");
            body.truncate(n - 16);
            while body.last() == Some(&0) {
                body.pop();
            }
            assert_eq!(body.pop(), Some(HANDSHAKE));
            let mut r = Reader::new(&body);
            while !r.is_empty() {
                let t = r.u8().unwrap();
                let b = r.vec24().unwrap();
                let mut m = vec![t];
                put_u24(&mut m, b.len());
                m.extend_from_slice(b);
                if t == 20 {
                    let th = self.t.as_ref().unwrap().current();
                    let want = finished_value(alg, self.c_hs.as_ref().unwrap(), th.as_bytes());
                    assert_eq!(b, want.as_bytes(), "client Finished");
                }
                self.t.as_mut().unwrap().update(&m);
                msgs.push(m);
            }
        }
        self.opener = Some(Opener::new(self.suite, self.c_ap.as_ref().unwrap()));
        assert!(rest.is_empty(), "client sent data before we read it");
        msgs
    }

    /// Decrypts client application records: (inner type, plaintext) each.
    pub fn open_app(&mut self, bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut v = Vec::new();
        for (typ, _, mut body) in records(bytes) {
            assert_eq!(typ, APPLICATION_DATA);
            let n = body.len();
            let mut aad = [23, 3, 3, 0, 0];
            aad[3..].copy_from_slice(&(n as u16).to_be_bytes());
            let tag: [u8; 16] = body[n - 16..].try_into().unwrap();
            self.opener
                .as_mut()
                .unwrap()
                .open(&aad, &mut body[..n - 16], &tag)
                .expect("client record decrypts");
            body.truncate(n - 16);
            while body.last() == Some(&0) {
                body.pop();
            }
            let t = body.pop().unwrap();
            if t == HANDSHAKE && body.first() == Some(&24) {
                // The client's KeyUpdate: its next records use the next key.
                let next = next_traffic_secret(self.suite.hash(), self.c_ap.as_ref().unwrap());
                self.opener = Some(Opener::new(self.suite, &next));
                self.c_ap = Some(next);
            }
            v.push((t, body));
        }
        v
    }

    /// Sends a KeyUpdate and switches the server's sending key.
    pub fn key_update(&mut self, request: bool) {
        self.out
            .push(HANDSHAKE, &[24, 0, 0, 1, request as u8])
            .unwrap();
        let next = next_traffic_secret(self.suite.hash(), self.s_ap.as_ref().unwrap());
        self.out.key = Some(Sealer::new(self.suite, &next));
        self.s_ap = Some(next);
    }

    pub fn alert(&mut self, level: u8, desc: u8) {
        self.out.push(ALERT, &[level, desc]).unwrap();
    }
}

/// A connected pair: the client has finished the handshake and the server has read its
/// Finished and switched to the application keys.
pub fn connected(suite: CipherSuite) -> (Client, Srv) {
    let pki = pki(HOST, 1);
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, suite);
    let hello = s.read_client_hello(&take(&mut c));
    let sh = s.default_sh(&hello);
    s.send_server_hello(hello, &sh);
    let flight = s.good_flight();
    s.send_flight(&flight);
    s.start_app_keys();
    feed(&mut c, &s.take()).expect("handshake");
    assert!(!c.is_handshaking());
    s.read_client_finished(&take(&mut c));
    (c, s)
}

/// Runs a handshake where the test edits the ServerHello and the flight. Returns the
/// client's result after the server's flight.
pub fn handshake_with(
    suite: CipherSuite,
    edit_sh: impl FnOnce(&mut Sh),
    edit_flight: impl FnOnce(&mut Vec<M>),
) -> (Client, Result<()>) {
    let pki = pki(HOST, 1);
    let mut c = client(config(&pki), 9);
    let mut s = Srv::new(&pki, suite);
    let hello = s.read_client_hello(&take(&mut c));
    let mut sh = s.default_sh(&hello);
    edit_sh(&mut sh);
    s.send_server_hello(hello, &sh);
    let mut flight = s.good_flight();
    edit_flight(&mut flight);
    s.send_flight(&flight);
    let r = feed(&mut c, &s.take());
    (c, r)
}

/// `CryptoRng` that must never be used (proves a path draws no randomness).
pub struct NoRng;

impl CryptoRng for NoRng {
    fn fill_bytes(&mut self, _: &mut [u8]) {
        panic!("randomness used");
    }
}

#[test]
fn hrr_random_is_sha256_of_its_name() {
    use vibe_crypto::hash::{Hash, Sha256};
    assert_eq!(Sha256::digest(b"HelloRetryRequest"), HRR_RANDOM);
}

#[test]
fn x25519_module_is_the_one_used() {
    // The server's share is x25519(0x42.., basepoint): a sanity check on the test setup.
    let k = SecretKey::from_bytes(&[0x42; 32]);
    assert_eq!(
        k.public_key().as_bytes(),
        &x25519::x25519_unchecked(&[0x42; 32], &x25519::BASEPOINT)
    );
}
