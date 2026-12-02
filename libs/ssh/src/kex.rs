//! Algorithm negotiation (RFC 4253 section 7.1) and `curve25519-sha256` (RFC 8731): the
//! KEXINIT messages, the exchange hash and the key derivation (RFC 4253 section 7.2, extended
//! to the 64 bytes `chacha20-poly1305@openssh.com` needs). Shared by both sides.
//!
//! There is exactly one acceptable suite; negotiation only checks that the peer offers it.
//! Each name-list is validated (non-empty names of printable ASCII, no empty elements).
//!
//! **Secrets in memory.** [`agree`] derives everything from the shared secret `K` inside
//! `x25519::SecretKey::agree`, whose dead stack vibe-crypto scrubs: `K`, its mpint encoding,
//! the hash states and both 64-byte direction keys exist only in that scope (erased when it
//! ends), and the keys leave it only by being written into the transport's boxed cipher slots
//! by the caller's `install`. Only the exchange hash (public) is returned. The caller runs the
//! whole exchange step (ephemeral key generation, agreement, signature) out of line and then
//! calls [`scrub_exchange`]: the ephemeral private key's moves and every other frame of the
//! step are below it.
//!
//! What this does **not** cover (by design): the host key's Ed25519 signing (vibe-crypto
//! scrubs it, `tests/stack_residue.rs` there checks it); the exchange hash and session id
//! (public: the hash is signed and sent); the long-term key material of
//! [`crate::HostKey`] in its own heap allocation; copies the OS makes (none today); the
//! randomness generator's own state (`vibe_crypto::rand`).

use alloc::vec::Vec;

use vibe_crypto::hash::{Hash, Sha256};
use vibe_crypto::zeroize::Zeroize;

use crate::error::{Error, Result};
use crate::msg::*;
use crate::wire::{Reader, list_has, put_bool, put_string, put_u32};

/// A parsed KEXINIT (borrowing the message).
pub struct KexInit<'a> {
    /// kex, host key, cipher c2s, cipher s2c, MAC c2s, MAC s2c, compression c2s and s2c,
    /// languages c2s and s2c.
    pub lists: [&'a [u8]; 10],
    pub first_kex_follows: bool,
}

fn valid_list(l: &[u8]) -> bool {
    l.is_empty()
        || l.split(|&b| b == b',')
            .all(|n| !n.is_empty() && n.len() <= 64 && n.iter().all(|&c| (0x21..0x7f).contains(&c)))
}

pub fn parse_kexinit(p: &[u8]) -> Result<KexInit<'_>> {
    let mut r = Reader::new(p);
    if r.u8()? != KEXINIT {
        return Err(Error::kex("not a KEXINIT"));
    }
    r.bytes(16)?;
    let mut lists = [&[][..]; 10];
    for l in &mut lists {
        *l = r.string()?;
        if !valid_list(l) {
            return Err(Error::kex("malformed name-list"));
        }
    }
    let first_kex_follows = r.bool()?;
    r.u32()?;
    r.finish()?;
    Ok(KexInit {
        lists,
        first_kex_follows,
    })
}

fn kexinit(cookie: &[u8; 16], kex: &[&str], host: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(256);
    v.push(KEXINIT);
    v.extend_from_slice(cookie);
    let mut list = Vec::new();
    for (i, n) in kex.iter().enumerate() {
        if i > 0 {
            list.push(b',');
        }
        list.extend_from_slice(n.as_bytes());
    }
    put_string(&mut v, &list);
    put_string(&mut v, host.as_bytes());
    put_string(&mut v, CIPHER.as_bytes());
    put_string(&mut v, CIPHER.as_bytes());
    // No MAC: the cipher authenticates (OpenSSH skips MAC negotiation for it).
    put_string(&mut v, b"");
    put_string(&mut v, b"");
    put_string(&mut v, COMPRESSION_NONE.as_bytes());
    put_string(&mut v, COMPRESSION_NONE.as_bytes());
    put_string(&mut v, b"");
    put_string(&mut v, b"");
    put_bool(&mut v, false);
    put_u32(&mut v, 0);
    v
}

/// The server's KEXINIT payload. The strict-KEX marker is sent in every KEXINIT (it only
/// means something in the first).
pub fn server_kexinit(cookie: &[u8; 16]) -> Vec<u8> {
    kexinit(
        cookie,
        &[KEX_CURVE25519, KEX_CURVE25519_LIBSSH, KEX_STRICT_SERVER],
        HOST_KEY_ED25519,
    )
}

/// The client's KEXINIT payload (tests' client).
#[cfg(any(test, feature = "client"))]
pub fn client_kexinit(cookie: &[u8; 16]) -> Vec<u8> {
    kexinit(
        cookie,
        &[KEX_CURVE25519, EXT_INFO_CLIENT, KEX_STRICT_CLIENT],
        HOST_KEY_ED25519,
    )
}

/// What the server learned from the client's KEXINIT.
#[derive(Clone, Copy, Debug)]
pub struct Negotiated {
    /// The client offered `ext-info-c` (first exchange only).
    pub ext_info: bool,
}

/// Checks the client's KEXINIT against the one suite. `initial`: the first exchange, which
/// must be strict.
pub fn negotiate_server(c: &KexInit<'_>, initial: bool) -> Result<Negotiated> {
    let [
        kex,
        host,
        enc_cs,
        enc_sc,
        _mac_cs,
        _mac_sc,
        comp_cs,
        comp_sc,
        _,
        _,
    ] = c.lists;
    // The first of the client's real algorithms that we support. The only ones we support
    // are the two curve25519 names.
    let chosen = kex
        .split(|&b| b == b',')
        .find(|n| *n == KEX_CURVE25519.as_bytes() || *n == KEX_CURVE25519_LIBSSH.as_bytes())
        .ok_or(Error::kex(
            "no common key exchange (curve25519-sha256 required)",
        ))?;
    if !list_has(host, HOST_KEY_ED25519) {
        return Err(Error::kex(
            "no common host key algorithm (ssh-ed25519 required)",
        ));
    }
    if !list_has(enc_cs, CIPHER) || !list_has(enc_sc, CIPHER) {
        return Err(Error::kex(
            "no common cipher (chacha20-poly1305@openssh.com required)",
        ));
    }
    if !list_has(comp_cs, COMPRESSION_NONE) || !list_has(comp_sc, COMPRESSION_NONE) {
        return Err(Error::kex("no common compression"));
    }
    if initial && !list_has(kex, KEX_STRICT_CLIENT) {
        return Err(Error::kex(
            "strict key exchange required (OpenSSH 9.6 or later)",
        ));
    }
    if c.first_kex_follows {
        // A guessed packet follows. It is right only if both first choices are ours; a wrong
        // guess would have to be skipped. No common client guesses, so both are refused
        // unless the guess is exactly right (then the packet is the ECDH_INIT we expect).
        let first = |l: &[u8]| l.split(|&b| b == b',').next().unwrap_or(&[]).to_vec();
        if first(kex) != chosen || first(host) != HOST_KEY_ED25519.as_bytes() {
            return Err(Error::kex("wrong key exchange guess"));
        }
    }
    Ok(Negotiated {
        ext_info: initial && list_has(kex, EXT_INFO_CLIENT),
    })
}

/// Checks the server's KEXINIT (tests' client): it must offer the suite and strict KEX.
#[cfg(any(test, feature = "client"))]
pub fn check_server_kexinit(s: &KexInit<'_>, initial: bool) -> Result<()> {
    let [kex, host, enc_cs, enc_sc, ..] = s.lists;
    if !list_has(kex, KEX_CURVE25519)
        || !list_has(host, HOST_KEY_ED25519)
        || !list_has(enc_cs, CIPHER)
        || !list_has(enc_sc, CIPHER)
        || (initial && !list_has(kex, KEX_STRICT_SERVER))
    {
        return Err(Error::kex("server does not offer the suite"));
    }
    Ok(())
}

/// The transcript the exchange hash covers (RFC 8731 section 3.1: every field a `string`,
/// the shared secret an `mpint`).
pub struct Transcript<'a> {
    pub v_c: &'a [u8],
    pub v_s: &'a [u8],
    pub i_c: &'a [u8],
    pub i_s: &'a [u8],
    pub k_s: &'a [u8],
    pub q_c: &'a [u8; 32],
    pub q_s: &'a [u8; 32],
}

impl Transcript<'_> {
    /// `H = SHA-256(V_C || V_S || I_C || I_S || K_S || Q_C || Q_S || K)`; `k_mpint` is the
    /// mpint encoding of the shared secret (length included).
    pub fn hash(&self, k_mpint: &[u8]) -> [u8; 32] {
        let mut h = Sha256::new();
        for s in [
            self.v_c, self.v_s, self.i_c, self.i_s, self.k_s, self.q_c, self.q_s,
        ] {
            h.update(&(s.len() as u32).to_be_bytes());
            h.update(s);
        }
        h.update(k_mpint);
        h.finalize()
    }
}

/// RFC 4253 section 7.2: `K1 = HASH(K || H || letter || session_id)`, `K2 = HASH(K || H ||
/// K1)`; the 64-byte key `K1 || K2` is written into `out` (a returned value would leave
/// copies in the frames it is moved through).
pub fn derive(k_mpint: &[u8], h: &[u8; 32], letter: u8, session_id: &[u8; 32], out: &mut [u8; 64]) {
    let mut a = Sha256::new();
    a.update(k_mpint);
    a.update(h);
    a.update(&[letter]);
    a.update(session_id);
    let mut k1 = a.finalize();
    let mut b = Sha256::new();
    b.update(k_mpint);
    b.update(h);
    b.update(&k1);
    let mut k2 = b.finalize();
    out[..32].copy_from_slice(&k1);
    out[32..].copy_from_slice(&k2);
    k1.zeroize();
    k2.zeroize();
    #[cfg(any(test, feature = "testing"))]
    crate::testing::note_erased(&[&k1[..], &k2[..]]);
}

/// Runs the X25519 agreement and derives everything from the shared secret inside
/// `x25519::SecretKey::agree`, so the secret, its mpint encoding and the derived keys never
/// leave that scrubbed scope: `install(c2s, s2c)` (client to server "C", server to client "D")
/// gets them there and must copy them straight to where they stay (the transport's
/// [`stage_key`](crate::transport::Sender::stage_key)); they are erased when it returns.
/// Returns the exchange hash. Fails on an all-zero shared secret (RFC 8731 section 3:
/// abort), without calling `install`.
pub fn agree(
    ours: &vibe_crypto::x25519::SecretKey,
    theirs: &[u8; 32],
    t: &Transcript<'_>,
    session_id: Option<&[u8; 32]>,
    install: impl FnOnce(&[u8; 64], &[u8; 64]),
) -> Result<[u8; 32]> {
    ours.agree(&vibe_crypto::x25519::PublicKey(*theirs), |k| {
        let mut buf = [0u8; 37];
        let km = crate::wire::mpint32(k, &mut buf);
        let h = t.hash(km);
        let sid = session_id.unwrap_or(&h);
        let (mut c2s, mut s2c) = ([0u8; 64], [0u8; 64]);
        derive(km, &h, b'C', sid, &mut c2s);
        derive(km, &h, b'D', sid, &mut s2c);
        buf.zeroize();
        install(&c2s, &s2c);
        c2s.zeroize();
        s2c.zeroize();
        #[cfg(any(test, feature = "testing"))]
        crate::testing::note_erased(&[&c2s[..], &s2c[..], &buf[..]]);
        h
    })
    .map_err(|_| Error::kex("all-zero shared secret"))
}

/// Scrubs the dead stack of a key-exchange step (`vibe_crypto::zeroize::scrub_stack`): called
/// by the server and the client right after the out-of-line function that generated the
/// ephemeral key, agreed and installed the keys returns. Counted in testing builds
/// ([`crate::testing::EXCHANGE_SCRUBS`]).
pub fn scrub_exchange() {
    vibe_crypto::zeroize::scrub_stack();
    #[cfg(any(test, feature = "testing"))]
    crate::testing::EXCHANGE_SCRUBS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kexinit_round_trip_and_negotiation() {
        let s = server_kexinit(&[7; 16]);
        let p = parse_kexinit(&s).unwrap();
        check_server_kexinit(&p, true).unwrap();
        let c = client_kexinit(&[9; 16]);
        let p = parse_kexinit(&c).unwrap();
        assert!(negotiate_server(&p, true).unwrap().ext_info);
        assert!(!negotiate_server(&p, false).unwrap().ext_info);
    }

    fn client_with(lists: [&str; 10], follows: bool) -> Vec<u8> {
        let mut v = alloc::vec![KEXINIT];
        v.extend_from_slice(&[0; 16]);
        for l in lists {
            put_string(&mut v, l.as_bytes());
        }
        put_bool(&mut v, follows);
        put_u32(&mut v, 0);
        v
    }

    const OPENSSH: [&str; 10] = [
        "mlkem768x25519-sha256,sntrup761x25519-sha512,curve25519-sha256,ext-info-c,kex-strict-c-v00@openssh.com",
        "ssh-ed25519-cert-v01@openssh.com,ssh-ed25519,rsa-sha2-512",
        "chacha20-poly1305@openssh.com,aes128-gcm@openssh.com",
        "chacha20-poly1305@openssh.com,aes128-gcm@openssh.com",
        "umac-64-etm@openssh.com",
        "umac-64-etm@openssh.com",
        "none,zlib@openssh.com",
        "none,zlib@openssh.com",
        "",
        "",
    ];

    #[test]
    fn negotiation_refuses_anything_else() {
        let ok = client_with(OPENSSH, false);
        negotiate_server(&parse_kexinit(&ok).unwrap(), true).unwrap();
        for (i, bad) in [
            (
                0,
                "diffie-hellman-group14-sha256,kex-strict-c-v00@openssh.com",
            ),
            (0, "curve25519-sha256"), // not strict
            (1, "rsa-sha2-512"),
            (2, "aes128-ctr"),
            (3, "aes256-gcm@openssh.com"),
            (6, "zlib"),
            (7, "zlib@openssh.com"),
        ] {
            let mut l = OPENSSH;
            l[i] = bad;
            let m = client_with(l, false);
            assert!(
                negotiate_server(&parse_kexinit(&m).unwrap(), true).is_err(),
                "{i} {bad}"
            );
        }
        // Not strict is fine on a rekey.
        let mut l = OPENSSH;
        l[0] = "curve25519-sha256";
        negotiate_server(&parse_kexinit(&client_with(l, false)).unwrap(), false).unwrap();
        // Malformed lists.
        for bad in [
            ",curve25519-sha256",
            "curve25519-sha256,,x",
            "a b",
            "curve25519-sha256,",
        ] {
            let mut l = OPENSSH;
            l[0] = bad;
            assert!(parse_kexinit(&client_with(l, false)).is_err(), "{bad}");
        }
        // Guesses: wrong ones refused, a right one accepted.
        assert!(
            negotiate_server(&parse_kexinit(&client_with(OPENSSH, true)).unwrap(), true).is_err()
        );
        let mut l = OPENSSH;
        l[0] = "curve25519-sha256,kex-strict-c-v00@openssh.com";
        l[1] = "ssh-ed25519";
        negotiate_server(&parse_kexinit(&client_with(l, true)).unwrap(), true).unwrap();
        // Trailing bytes.
        let mut m = ok.clone();
        m.push(0);
        assert!(parse_kexinit(&m).is_err());
    }

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Exchange hash and key derivation against an independent computation (Python's
    /// hashlib over the RFC 4251 encodings), for a secret with its top bit set (mpint gets a
    /// zero byte) and one with two leading zero bytes (stripped).
    #[test]
    fn exchange_hash_and_derivation_known_answers() {
        let ic: Vec<u8> = core::iter::once(KEXINIT).chain(0..16).collect();
        let is: Vec<u8> = core::iter::once(KEXINIT).chain(16..32).collect();
        let t = Transcript {
            v_c: b"SSH-2.0-client",
            v_s: b"SSH-2.0-server",
            i_c: &ic,
            i_s: &is,
            k_s: b"hostkeyblob",
            q_c: &[1; 32],
            q_s: &[2; 32],
        };
        let mut k1 = [3u8; 32];
        k1[0] = 0x80;
        let mut k2 = [5u8; 32];
        k2[..3].copy_from_slice(&[0, 0, 0x7f]);
        let want = [
            (
                "42426daf5a1ccac53cf52a11434b5e2acc60cd8d3aef35d23d840b0749d7b561",
                "bea1f4a09419f8ce8278b2d45c57df3af9460c1e9b3033b8486cf9c334118a6eb1d71108f446a83c7feeb436621e92cb917d14626c671ae9652fa47fec33e27f",
                "b980e8c67af48c3052ce748eb618efb877c9e2f68af6f3c99bd9bf169795a9a87fa7cb2dcefa2a5e220dc0a9585ff03a04ef7b89ac49f1ec84368833eb480236",
            ),
            (
                "b05b422e497358985f439f76d86f2b55c76d321f397a3c789518cdf256f19660",
                "f47048845ee232f7ebfe056ac66fcc542e45341cf048851d4886ae6ada5f57bb32aa159bd7bb26ba2dcef775b3cfc6b9e957ed6781fcecded889e85658777de0",
                "eea9718d2771fbe4d5b234eb6fb6c5407b2842d1da9b858c98f88ad4de362078142764c34c5be69dfdce87ab93dfe753249cd29c7d286fb1dbde8f88fb2b1bb8",
            ),
        ];
        for (k, (h, c, d)) in [k1, k2].iter().zip(want) {
            let mut buf = [0u8; 37];
            let km = crate::wire::mpint32(k, &mut buf);
            let hh = t.hash(km);
            assert_eq!(hh.to_vec(), hex(h));
            let mut out = [0u8; 64];
            derive(km, &hh, b'C', &[9; 32], &mut out);
            assert_eq!(out.to_vec(), hex(c));
            derive(km, &hh, b'D', &[9; 32], &mut out);
            assert_eq!(out.to_vec(), hex(d));
        }
    }

    #[test]
    fn small_order_peer_key_aborts() {
        let ours = vibe_crypto::x25519::SecretKey::from_bytes(&[5; 32]);
        let t = Transcript {
            v_c: b"a",
            v_s: b"b",
            i_c: b"c",
            i_s: b"d",
            k_s: b"e",
            q_c: &[0; 32],
            q_s: &[1; 32],
        };
        for bad in [[0u8; 32], {
            let mut one = [0u8; 32];
            one[0] = 1;
            one
        }] {
            assert!(agree(&ours, &bad, &t, None, |_, _| panic!("installed")).is_err());
        }
        let mut keys = None;
        let h = agree(&ours, &vibe_crypto::x25519::BASEPOINT, &t, None, |c, s| {
            keys = Some((*c, *s))
        })
        .unwrap();
        let (c, s) = keys.unwrap();
        assert_ne!(c, s);
        assert_ne!(c, [0; 64]);
        assert_ne!(h, [0; 32]);
    }
}
