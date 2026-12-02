//! `chacha20-poly1305@openssh.com` against a real OpenSSH server, hermetically: the host's
//! `/usr/sbin/sshd` runs in inetd mode (`-i`, talking over its stdin/stdout — no port, no
//! network, no root) with a throwaway host key, and this test is the client. It performs a
//! real `curve25519-sha256` key exchange (RFC 8731: our X25519, the SHA-256 exchange hash,
//! our Ed25519 verification of OpenSSH's host-key signature, RFC 4253 key derivation), then
//! exchanges encrypted packets both ways: OpenSSH must accept ours (SERVICE_REQUEST,
//! USERAUTH_REQUEST) and we must open its replies (SERVICE_ACCEPT, USERAUTH_FAILURE). A packet
//! with a corrupted tag must make it drop the connection. Ignored by default (needs sshd):
//!
//! ```sh
//! cargo test -p vibe-crypto --test ssh_interop -- --ignored --nocapture
//! ```

mod common;

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use common::Rng;
use vibe_crypto::aead::ChaCha20Poly1305OpenSsh;
use vibe_crypto::ed25519::{Signature, VerifyingKey};
use vibe_crypto::hash::{Hash, Sha256};
use vibe_crypto::x25519::{PublicKey, SecretKey};

const SSHD: &str = "/usr/sbin/sshd";
const V_C: &[u8] = b"SSH-2.0-vibeos_crypto_test";

fn put_u32(o: &mut Vec<u8>, v: u32) {
    o.extend(v.to_be_bytes());
}

fn put_string(o: &mut Vec<u8>, s: &[u8]) {
    put_u32(o, s.len() as u32);
    o.extend(s);
}

/// RFC 4251 mpint of an unsigned big-endian number.
fn put_mpint(o: &mut Vec<u8>, be: &[u8]) {
    let mut b: &[u8] = be;
    while let [0, rest @ ..] = b {
        b = rest;
    }
    if b.first().is_some_and(|x| x & 0x80 != 0) {
        put_u32(o, b.len() as u32 + 1);
        o.push(0);
        o.extend(b);
    } else {
        put_string(o, b);
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn u32(&mut self) -> u32 {
        let v = u32::from_be_bytes(self.0[..4].try_into().unwrap());
        self.0 = &self.0[4..];
        v
    }
    fn string(&mut self) -> &'a [u8] {
        let n = self.u32() as usize;
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        a
    }
}

struct Conn {
    child: Child,
    seq_out: u32,
    seq_in: u32,
    enc: Option<ChaCha20Poly1305OpenSsh>,
    dec: Option<ChaCha20Poly1305OpenSsh>,
}

impl Conn {
    fn write(&mut self, b: &[u8]) {
        let w = self.child.stdin.as_mut().unwrap();
        w.write_all(b).unwrap();
        w.flush().unwrap();
    }

    fn read_exact(&mut self, n: usize) -> Option<Vec<u8>> {
        let mut v = vec![0u8; n];
        self.child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut v)
            .ok()?;
        Some(v)
    }

    /// A binary packet (RFC 4253 section 6); after NEWKEYS the length is excluded from the
    /// block alignment (OpenSSH's rule for this cipher).
    fn send(&mut self, payload: &[u8]) {
        let aligned = if self.enc.is_some() { 1 } else { 5 } + payload.len();
        let mut pad = 8 - aligned % 8;
        if pad < 4 {
            pad += 8;
        }
        let mut p = Vec::new();
        put_u32(&mut p, (1 + payload.len() + pad) as u32);
        p.push(pad as u8);
        p.extend(payload);
        p.extend(vec![0u8; pad]);
        if let Some(c) = &self.enc {
            let tag = c.seal_in_place(self.seq_out, &mut p).unwrap();
            p.extend(tag.as_bytes());
        }
        self.seq_out = self.seq_out.wrapping_add(1);
        self.write(&p);
    }

    fn send_corrupted(&mut self, payload: &[u8]) {
        let c = self.enc.as_ref().unwrap();
        let mut p = Vec::new();
        let pad = 8 - (1 + payload.len()) % 8 + 8;
        put_u32(&mut p, (1 + payload.len() + pad) as u32);
        p.push(pad as u8);
        p.extend(payload);
        p.extend(vec![0u8; pad]);
        let mut tag = c.seal_in_place(self.seq_out, &mut p).unwrap().into_bytes();
        tag[3] ^= 1;
        p.extend(tag);
        self.seq_out = self.seq_out.wrapping_add(1);
        self.write(&p);
    }

    fn recv(&mut self) -> Option<Vec<u8>> {
        let head = self.read_exact(4)?;
        let seq = self.seq_in;
        self.seq_in = self.seq_in.wrapping_add(1);
        let Some(c) = &self.dec else {
            let len = u32::from_be_bytes(head[..].try_into().unwrap()) as usize;
            let body = self.read_exact(len)?;
            let pad = body[0] as usize;
            return Some(body[1..len - pad].to_vec());
        };
        let len = c.decrypt_length(seq, head[..].try_into().unwrap()).unwrap() as usize;
        assert!(len < 35000, "absurd length {len}");
        let rest = self.read_exact(len + 16)?;
        let mut packet = head;
        packet.extend(&rest[..len]);
        let tag: [u8; 16] = rest[len..].try_into().unwrap();
        let c = self.dec.as_ref().unwrap();
        c.open_in_place(seq, &mut packet, &tag)
            .expect("OpenSSH's packet authenticates");
        assert_eq!(
            u32::from_be_bytes(packet[..4].try_into().unwrap()) as usize,
            len
        );
        let pad = packet[4] as usize;
        Some(packet[5..4 + len - pad].to_vec())
    }
}

fn namelist(o: &mut Vec<u8>, s: &str) {
    put_string(o, s.as_bytes());
}

fn sshd_available() -> bool {
    Path::new(SSHD).exists()
        && Command::new("ssh-keygen")
            .arg("-?")
            .stderr(Stdio::null())
            .status()
            .is_ok()
}

fn setup(dir: &Path) -> PathBuf {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let st = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"])
        .arg(dir.join("hostkey"))
        .status()
        .unwrap();
    assert!(st.success());
    let cfg = dir.join("sshd_config");
    std::fs::write(
        &cfg,
        format!(
            "HostKey {}\nPidFile none\nUsePAM no\nStrictModes no\nKexAlgorithms curve25519-sha256\n\
             Ciphers chacha20-poly1305@openssh.com\nHostKeyAlgorithms ssh-ed25519\n\
             AuthorizedKeysFile none\nLogLevel DEBUG1\n",
            dir.join("hostkey").display()
        ),
    )
    .unwrap();
    cfg
}

fn start(cfg: &Path, log: &Path) -> Conn {
    let child = Command::new(SSHD)
        .args(["-i", "-e", "-f"])
        .arg(cfg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(std::fs::File::create(log).unwrap())
        .spawn()
        .expect("spawn sshd");
    // A hung server must not hang the test.
    let pid = child.id();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(20));
        let _ = Command::new("kill").arg(pid.to_string()).status();
    });
    Conn {
        child,
        seq_out: 0,
        seq_in: 0,
        enc: None,
        dec: None,
    }
}

/// Version exchange, KEXINIT, curve25519-sha256, NEWKEYS. Returns the server's host key.
fn handshake(c: &mut Conn, rng: &mut Rng) -> [u8; 32] {
    let mut v = V_C.to_vec();
    v.extend(b"\r\n");
    c.write(&v);
    let mut line = Vec::new();
    let v_s = loop {
        let b = c.read_exact(1).expect("server version")[0];
        if b == b'\n' {
            let l = line.strip_suffix(b"\r").unwrap_or(&line).to_vec();
            if l.starts_with(b"SSH-2.0-") {
                break l;
            }
            line.clear();
        } else {
            line.push(b);
        }
    };
    eprintln!("server: {}", String::from_utf8_lossy(&v_s));

    let mut i_c = vec![20u8];
    i_c.extend(rng.bytes::<16>());
    namelist(&mut i_c, "curve25519-sha256");
    namelist(&mut i_c, "ssh-ed25519");
    namelist(&mut i_c, "chacha20-poly1305@openssh.com");
    namelist(&mut i_c, "chacha20-poly1305@openssh.com");
    namelist(&mut i_c, "hmac-sha2-256");
    namelist(&mut i_c, "hmac-sha2-256");
    namelist(&mut i_c, "none");
    namelist(&mut i_c, "none");
    namelist(&mut i_c, "");
    namelist(&mut i_c, "");
    i_c.push(0);
    put_u32(&mut i_c, 0);
    c.send(&i_c);
    let i_s = c.recv().expect("server KEXINIT");
    assert_eq!(i_s[0], 20);

    let sk = SecretKey::from_bytes(&rng.bytes());
    let q_c = *sk.public_key().as_bytes();
    let mut init = vec![30u8];
    put_string(&mut init, &q_c);
    c.send(&init);
    let reply = c.recv().expect("ECDH reply");
    assert_eq!(reply[0], 31, "expected KEX_ECDH_REPLY");
    let mut r = Reader(&reply[1..]);
    let k_s = r.string().to_vec();
    let q_s: [u8; 32] = r.string().try_into().unwrap();
    let sig_blob = r.string().to_vec();
    let mut kr = Reader(&k_s);
    assert_eq!(kr.string(), b"ssh-ed25519");
    let host: [u8; 32] = kr.string().try_into().unwrap();

    let shared = sk.diffie_hellman(&PublicKey(q_s)).unwrap();
    let mut k = Vec::new();
    put_mpint(&mut k, shared.as_bytes());
    let mut h = Sha256::new();
    for s in [
        V_C,
        &v_s[..],
        &i_c[..],
        &i_s[..],
        &k_s[..],
        &q_c[..],
        &q_s[..],
    ] {
        let mut e = Vec::new();
        put_string(&mut e, s);
        h.update(&e);
    }
    h.update(&k);
    let exchange_hash = h.finalize();

    let mut sr = Reader(&sig_blob);
    assert_eq!(sr.string(), b"ssh-ed25519");
    let sig: [u8; 64] = sr.string().try_into().unwrap();
    VerifyingKey::from_bytes(&host)
        .unwrap()
        .verify_vartime(&exchange_hash, &Signature(sig))
        .expect("OpenSSH's host-key signature verifies");

    c.send(&[21]);
    assert_eq!(c.recv().expect("NEWKEYS"), vec![21]);

    // RFC 4253 section 7.2: K1 = HASH(K || H || X || session_id), K2 = HASH(K || H || K1).
    let derive = |letter: u8| -> [u8; 64] {
        let mut a = Sha256::new();
        a.update(&k);
        a.update(&exchange_hash);
        a.update(&[letter]);
        a.update(&exchange_hash);
        let k1 = a.finalize();
        let mut b = Sha256::new();
        b.update(&k);
        b.update(&exchange_hash);
        b.update(&k1);
        let k2 = b.finalize();
        let mut out = [0u8; 64];
        out[..32].copy_from_slice(&k1);
        out[32..].copy_from_slice(&k2);
        out
    };
    c.enc = Some(ChaCha20Poly1305OpenSsh::new(&derive(b'C')));
    c.dec = Some(ChaCha20Poly1305OpenSsh::new(&derive(b'D')));
    host
}

fn host_key_from_file(dir: &Path) -> [u8; 32] {
    let pubtext = std::fs::read_to_string(dir.join("hostkey.pub")).unwrap();
    let b64 = pubtext.split_whitespace().nth(1).unwrap();
    let blob = common_b64(b64);
    let mut r = Reader(&blob);
    assert_eq!(r.string(), b"ssh-ed25519");
    r.string().try_into().unwrap()
}

fn common_b64(s: &str) -> Vec<u8> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let v: Vec<u32> = s
        .bytes()
        .filter(|c| *c != b'=')
        .map(|c| T.iter().position(|&x| x == c).unwrap() as u32)
        .collect();
    let mut out = Vec::new();
    for c in v.chunks(4) {
        let mut n = 0u32;
        for (i, x) in c.iter().enumerate() {
            n |= x << (18 - 6 * i);
        }
        for i in 0..c.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    out
}

#[test]
#[ignore]
fn chacha20_poly1305_openssh_against_sshd() {
    if !sshd_available() {
        eprintln!("sshd or ssh-keygen not installed: skipped");
        return;
    }
    let dir = std::env::temp_dir().join(format!("vibe-crypto-sshd-{}", std::process::id()));
    let cfg = setup(&dir);
    let log = dir.join("sshd.log");
    let mut rng = Rng(0x55d);

    let mut c = start(&cfg, &log);
    let host = handshake(&mut c, &mut rng);
    assert_eq!(host, host_key_from_file(&dir));
    // Our packets must authenticate at OpenSSH, and its replies at ours.
    let mut req = vec![5u8];
    put_string(&mut req, b"ssh-userauth");
    c.send(&req);
    let accept = c.recv().expect("SERVICE_ACCEPT");
    assert_eq!(accept[0], 6, "{accept:?}");
    assert_eq!(Reader(&accept[1..]).string(), b"ssh-userauth");
    let mut ua = vec![50u8];
    put_string(&mut ua, b"nobody");
    put_string(&mut ua, b"ssh-connection");
    put_string(&mut ua, b"none");
    c.send(&ua);
    let fail = loop {
        let m = c.recv().expect("userauth reply");
        if m[0] != 53 {
            break m; // skip a USERAUTH_BANNER
        }
    };
    assert_eq!(fail[0], 51, "expected USERAUTH_FAILURE, got {fail:?}");
    eprintln!(
        "OpenSSH accepted {} encrypted packets and we opened {} of its replies",
        c.seq_out - 3,
        c.seq_in - 3
    );
    let _ = c.child.kill();
    let _ = c.child.wait();

    // A corrupted tag: OpenSSH must drop the connection.
    let mut c = start(&cfg, &log);
    handshake(&mut c, &mut rng);
    let mut req = vec![5u8];
    put_string(&mut req, b"ssh-userauth");
    c.send_corrupted(&req);
    assert!(c.recv().is_none(), "OpenSSH answered a forged packet");
    let _ = c.child.wait();
    let text = std::fs::read_to_string(&log).unwrap_or_default();
    eprintln!(
        "sshd on the forged packet: {}",
        text.lines()
            .rev()
            .find(|l| l.contains("orrupt")
                || l.contains("MAC")
                || l.contains("message authentication"))
            .unwrap_or("(connection closed)")
    );
    let _ = std::fs::remove_dir_all(&dir);
}
