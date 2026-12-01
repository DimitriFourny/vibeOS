//! Interoperability with host tools, when installed. Ignored by default so the normal run
//! stays hermetic; run them with
//!
//! ```sh
//! cargo test -p vibe-crypto --test interop -- --ignored
//! ```
//!
//! * `python3`: `hashlib` (SHA-256/384/512) and `hmac` against ours on random inputs.
//! * `ssh-keygen -Y sign` / `-Y verify` (OpenSSH's SSHSIG format, RFC-style Ed25519 under
//!   `ssh-ed25519`), both directions: OpenSSH verifies our signatures; we verify OpenSSH's,
//!   derive the same public key from its private key file, and produce byte-identical
//!   signatures (Ed25519 is deterministic).
//!
//! Nothing touches the network; files go to a fresh directory under the system temp dir.

mod common;

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use common::{Rng, to_hex};
use vibe_crypto::ed25519::{Signature, SigningKey, VerifyingKey};
use vibe_crypto::hash::{Hash, Sha256, Sha384, Sha512};
use vibe_crypto::mac::{HmacSha256, HmacSha384, HmacSha512};

fn have(tool: &str, arg: &str) -> bool {
    Command::new(tool)
        .arg(arg)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("vibe-crypto-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
#[ignore]
fn python_hashlib_and_hmac() {
    if !have("python3", "--version") {
        eprintln!("python3 not installed: skipped");
        return;
    }
    let mut rng = Rng(3141);
    let mut cases = Vec::new();
    for i in 0..300 {
        let n = if i % 50 == 0 {
            100_000
        } else {
            rng.below(600) as usize
        };
        let kn = rng.below(200) as usize;
        let key = rng.vec(kn);
        cases.push((key, rng.vec(n)));
    }
    let script = "import sys, hashlib, hmac\n\
                  for line in sys.stdin:\n\
                  \x20   k, m = (bytes.fromhex(x[1:]) for x in line.split())\n\
                  \x20   print(' '.join([hashlib.sha256(m).hexdigest(), hashlib.sha384(m).hexdigest(),\n\
                  \x20       hashlib.sha512(m).hexdigest(), hmac.new(k, m, 'sha256').hexdigest(),\n\
                  \x20       hmac.new(k, m, 'sha384').hexdigest(), hmac.new(k, m, 'sha512').hexdigest()]))\n";
    let mut child = Command::new("python3")
        .args(["-I", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // Feed stdin from another thread: python answers line by line and would block on a
    // full stdout pipe while we are still writing.
    let input: String = cases
        .iter()
        // An "x" prefix keeps empty fields from vanishing in split().
        .map(|(k, m)| format!("x{} x{}\n", to_hex(k), to_hex(m)))
        .collect();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()).unwrap());
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), cases.len());
    for ((k, m), line) in cases.iter().zip(lines) {
        let mine = [
            to_hex(&Sha256::digest(m)),
            to_hex(&Sha384::digest(m)),
            to_hex(&Sha512::digest(m)),
            to_hex(HmacSha256::mac(k, m).as_bytes()),
            to_hex(HmacSha384::mac(k, m).as_bytes()),
            to_hex(HmacSha512::mac(k, m).as_bytes()),
        ]
        .join(" ");
        assert_eq!(mine, line, "len {}", m.len());
    }
}

// ---- SSH wire helpers ---------------------------------------------------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64(data: &[u8]) -> String {
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(B64[(n >> (18 - 6 * i)) as usize & 63] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

fn unb64(s: &str) -> Vec<u8> {
    let vals: Vec<u32> = s
        .bytes()
        .filter(|c| !c.is_ascii_whitespace() && *c != b'=')
        .map(|c| B64.iter().position(|&x| x == c).expect("base64") as u32)
        .collect();
    let mut out = Vec::new();
    for c in vals.chunks(4) {
        let mut n = 0u32;
        for (i, v) in c.iter().enumerate() {
            n |= v << (18 - 6 * i);
        }
        for i in 0..c.len() - 1 {
            out.push((n >> (16 - 8 * i)) as u8);
        }
    }
    out
}

fn put_string(out: &mut Vec<u8>, s: &[u8]) {
    out.extend((s.len() as u32).to_be_bytes());
    out.extend(s);
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn u32(&mut self) -> u32 {
        let v = u32::from_be_bytes(self.0[..4].try_into().unwrap());
        self.0 = &self.0[4..];
        v
    }

    fn bytes(&mut self, n: usize) -> &'a [u8] {
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        a
    }

    fn string(&mut self) -> &'a [u8] {
        let n = self.u32() as usize;
        self.bytes(n)
    }
}

fn pubkey_blob(pk: &[u8; 32]) -> Vec<u8> {
    let mut b = Vec::new();
    put_string(&mut b, b"ssh-ed25519");
    put_string(&mut b, pk);
    b
}

/// What SSHSIG signs (OpenSSH PROTOCOL.sshsig): magic, namespace, reserved, hash name and
/// the message hash.
fn sshsig_signed_data(namespace: &str, msg: &[u8]) -> Vec<u8> {
    let mut d = b"SSHSIG".to_vec();
    put_string(&mut d, namespace.as_bytes());
    put_string(&mut d, b"");
    put_string(&mut d, b"sha512");
    put_string(&mut d, &Sha512::digest(msg));
    d
}

fn sshsig_armor(pk: &[u8; 32], namespace: &str, sig: &[u8; 64]) -> String {
    let mut b = b"SSHSIG".to_vec();
    b.extend(1u32.to_be_bytes());
    put_string(&mut b, &pubkey_blob(pk));
    put_string(&mut b, namespace.as_bytes());
    put_string(&mut b, b"");
    put_string(&mut b, b"sha512");
    let mut s = Vec::new();
    put_string(&mut s, b"ssh-ed25519");
    put_string(&mut s, sig);
    put_string(&mut b, &s);
    let body = b64(&b);
    let mut out = String::from("-----BEGIN SSH SIGNATURE-----\n");
    for line in body.as_bytes().chunks(70) {
        out.push_str(std::str::from_utf8(line).unwrap());
        out.push('\n');
    }
    out.push_str("-----END SSH SIGNATURE-----\n");
    out
}

/// `(public key, signature)` from an armored SSHSIG.
fn sshsig_parse(armored: &str, namespace: &str) -> ([u8; 32], [u8; 64]) {
    let body: String = armored
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect();
    let raw = unb64(&body);
    let mut r = Reader(&raw);
    assert_eq!(r.bytes(6), b"SSHSIG");
    assert_eq!(r.u32(), 1);
    let mut pk = Reader(r.string());
    assert_eq!(pk.string(), b"ssh-ed25519");
    let pk: [u8; 32] = pk.string().try_into().unwrap();
    assert_eq!(r.string(), namespace.as_bytes());
    assert_eq!(r.string(), b"");
    assert_eq!(r.string(), b"sha512");
    let mut s = Reader(r.string());
    assert_eq!(s.string(), b"ssh-ed25519");
    (pk, s.string().try_into().unwrap())
}

/// The 32-byte seed and public key from an unencrypted `openssh-key-v1` private key file.
fn openssh_private_key(text: &str) -> ([u8; 32], [u8; 32]) {
    let body: String = text.lines().filter(|l| !l.starts_with("-----")).collect();
    let raw = unb64(&body);
    let mut r = Reader(&raw);
    assert_eq!(r.bytes(15), b"openssh-key-v1\0");
    assert_eq!(r.string(), b"none"); // cipher
    assert_eq!(r.string(), b"none"); // kdf
    r.string(); // kdf options
    assert_eq!(r.u32(), 1);
    r.string(); // public key blob
    let mut p = Reader(r.string());
    assert_eq!(p.u32(), p.u32()); // check ints
    assert_eq!(p.string(), b"ssh-ed25519");
    let pk: [u8; 32] = p.string().try_into().unwrap();
    let sk = p.string(); // seed || public key
    assert_eq!(&sk[32..], &pk);
    (sk[..32].try_into().unwrap(), pk)
}

fn ssh_keygen(dir: &PathBuf, args: &[&str], stdin: Option<&[u8]>) -> std::process::Output {
    let mut c = Command::new("ssh-keygen")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut i = c.stdin.take().unwrap();
        if let Some(d) = stdin {
            i.write_all(d).unwrap();
        }
    }
    c.wait_with_output().unwrap()
}

#[test]
#[ignore]
fn openssh_verifies_our_signatures() {
    if !have("ssh-keygen", "-?") {
        eprintln!("ssh-keygen not installed: skipped");
        return;
    }
    let dir = scratch("ours");
    let mut rng = Rng(22);
    for i in 0..8 {
        let sk = SigningKey::from_seed(&rng.bytes());
        let pk = *sk.verifying_key().as_bytes();
        let n = rng.below(3000) as usize;
        let msg = rng.vec(n);
        let ns = "vibeos-test";
        let sig = sk.sign(&sshsig_signed_data(ns, &msg));
        std::fs::write(dir.join("msg.sig"), sshsig_armor(&pk, ns, &sig.to_bytes())).unwrap();
        std::fs::write(
            dir.join("allowed"),
            format!("tester ssh-ed25519 {}\n", b64(&pubkey_blob(&pk))),
        )
        .unwrap();
        let out = ssh_keygen(
            &dir,
            &[
                "-Y", "verify", "-f", "allowed", "-I", "tester", "-n", ns, "-s", "msg.sig",
            ],
            Some(&msg),
        );
        assert!(
            out.status.success(),
            "case {i}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        // A tampered message must fail there too.
        let mut bad = msg.clone();
        bad.push(1);
        let out = ssh_keygen(
            &dir,
            &[
                "-Y", "verify", "-f", "allowed", "-I", "tester", "-n", ns, "-s", "msg.sig",
            ],
            Some(&bad),
        );
        assert!(!out.status.success(), "case {i}: tampered message verified");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[ignore]
fn we_verify_openssh_signatures() {
    if !have("ssh-keygen", "-?") {
        eprintln!("ssh-keygen not installed: skipped");
        return;
    }
    let dir = scratch("theirs");
    let mut rng = Rng(23);
    for i in 0..4 {
        let _ = std::fs::remove_file(dir.join("key"));
        let _ = std::fs::remove_file(dir.join("key.pub"));
        let out = ssh_keygen(
            &dir,
            &["-q", "-t", "ed25519", "-N", "", "-C", "t", "-f", "key"],
            None,
        );
        assert!(
            out.status.success(),
            "keygen: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (seed, pk) = openssh_private_key(&std::fs::read_to_string(dir.join("key")).unwrap());
        let ours = SigningKey::from_seed(&seed);
        assert_eq!(
            ours.verifying_key().as_bytes(),
            &pk,
            "same public key from the seed"
        );
        let n = rng.below(5000) as usize;
        let msg = rng.vec(n);
        std::fs::write(dir.join("msg"), &msg).unwrap();
        let _ = std::fs::remove_file(dir.join("msg.sig"));
        let ns = "file";
        let out = ssh_keygen(&dir, &["-Y", "sign", "-f", "key", "-n", ns, "msg"], None);
        assert!(
            out.status.success(),
            "sign: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (spk, sig) = sshsig_parse(&std::fs::read_to_string(dir.join("msg.sig")).unwrap(), ns);
        assert_eq!(spk, pk);
        let data = sshsig_signed_data(ns, &msg);
        let vk = VerifyingKey::from_bytes(&pk).unwrap();
        vk.verify_vartime(&data, &Signature(sig))
            .unwrap_or_else(|_| panic!("case {i}"));
        // Deterministic signatures: ours are byte-identical.
        assert_eq!(ours.sign(&data).to_bytes(), sig, "case {i}");
        let mut bad = data.clone();
        bad[10] ^= 1;
        assert!(vk.verify_vartime(&bad, &Signature(sig)).is_err());
    }
    let _ = std::fs::remove_dir_all(&dir);
}
