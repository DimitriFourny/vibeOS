//! The host's OpenSSL server (`openssl s_server -tls1_3`, 127.0.0.1 only) against this
//! client, over real TCP. Ignored by default (needs `/opt/homebrew/bin/openssl` or
//! `$OPENSSL`, OpenSSL 3 or later, and python3 for the throw-away certificates):
//!
//! ```sh
//! cargo test -p vibe-tls --release --test interop -- --ignored --nocapture --test-threads 1
//! ```
//!
//! Hermetic: certificates and keys are generated under `target/tls-interop/` by
//! `tests/x509/gen_corpus.py server`, servers listen on 127.0.0.1 ephemeral ports and are
//! killed when the test ends; nothing reaches the network.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use vibe_crypto::rand::Csprng;
use vibe_tls::error::alert;
use vibe_tls::roots::RootStore;
use vibe_tls::x509::CertError;
use vibe_tls::{CipherSuite, Client, Config, Error};

fn openssl() -> String {
    std::env::var("OPENSSL").unwrap_or_else(|_| "/opt/homebrew/bin/openssl".into())
}

fn dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/tls-interop")
}

fn certs() -> PathBuf {
    static GEN: Once = Once::new();
    GEN.call_once(|| {
        let st = Command::new("python3")
            .arg("-I")
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/x509/gen_corpus.py"))
            .arg("server")
            .arg(dir())
            .status()
            .expect("python3");
        assert!(st.success(), "certificate generation failed");
        // s_server wants the leaf and the rest of the chain in separate files.
        for kind in KINDS.iter().chain(&["expired", "wronghost", "untrusted"]) {
            let pem = std::fs::read_to_string(dir().join(format!("server/{kind}.pem"))).unwrap();
            let end = "-----END CERTIFICATE-----\n";
            let i = pem.find(end).unwrap() + end.len();
            std::fs::write(dir().join(format!("server/{kind}.leaf.pem")), &pem[..i]).unwrap();
            std::fs::write(dir().join(format!("server/{kind}.chain.pem")), &pem[i..]).unwrap();
        }
        // Files for -WWW.
        let www = dir().join("www");
        std::fs::create_dir_all(&www).unwrap();
        std::fs::write(www.join("hello.txt"), b"hello over TLS 1.3\n").unwrap();
        std::fs::write(www.join("big.bin"), big()).unwrap();
    });
    dir().join("server")
}

const KINDS: [&str; 4] = ["rsa2048", "p256", "p384", "ed25519"];
const BIG: usize = 4 * 1024 * 1024 + 777;

fn big() -> Vec<u8> {
    (0..BIG)
        .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 13) as u8 ^ i as u8)
        .collect()
}

fn roots() -> Arc<RootStore> {
    let mut r = RootStore::new();
    r.add_der(std::fs::read(certs().join("ca.der")).unwrap())
        .unwrap();
    Arc::new(r)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn rng() -> Csprng {
    let mut seed = [0u8; 32];
    let t = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    seed[..16].copy_from_slice(&t.to_le_bytes());
    Csprng::new(&seed)
}

/// A running `openssl s_server`, killed on drop.
struct Server {
    child: Child,
    port: u16,
    stdin: Option<ChildStdin>,
}

impl Server {
    fn start(kind: &str, extra: &[&str]) -> Server {
        let c = certs();
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut cmd = Command::new(openssl());
        cmd.current_dir(dir().join("www"))
            .arg("s_server")
            .arg("-accept")
            .arg(format!("127.0.0.1:{port}"))
            .arg("-cert")
            .arg(c.join(format!("{kind}.leaf.pem")))
            .arg("-cert_chain")
            .arg(c.join(format!("{kind}.chain.pem")))
            .arg("-key")
            .arg(c.join(format!("{kind}.key")))
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if !extra.iter().any(|a| matches!(*a, "-tls1_2" | "-no_tls1_3")) {
            cmd.arg("-tls1_3");
        }
        let mut child = cmd.spawn().expect("openssl");
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        let t = Instant::now();
        loop {
            line.clear();
            if out.read_line(&mut line).unwrap_or(0) == 0 {
                panic!("s_server did not start");
            }
            if line.starts_with("ACCEPT") {
                break;
            }
            assert!(t.elapsed() < Duration::from_secs(10));
        }
        // Keep draining its output so it never blocks on a full pipe.
        std::thread::spawn(move || {
            let mut sink = [0u8; 4096];
            while matches!(out.read(&mut sink), Ok(n) if n > 0) {}
        });
        let stdin = child.stdin.take();
        Server { child, port, stdin }
    }

    fn command(&mut self, line: &str) {
        let s = self.stdin.as_mut().unwrap();
        s.write_all(line.as_bytes()).unwrap();
        s.flush().unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A client over a TCP stream, driven the way the vibeOS glue drives it.
#[derive(Debug)]
struct Conn {
    c: Client,
    s: TcpStream,
}

impl Conn {
    fn connect(port: u16, name: &str, cfg: Config) -> Result<Conn, Error> {
        let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.set_nodelay(true).unwrap();
        let c = Client::new(Arc::new(cfg), name, now(), &mut rng())?;
        let mut conn = Conn { c, s };
        conn.handshake()?;
        Ok(conn)
    }

    fn flush(&mut self) {
        let out = self.c.output();
        if !out.is_empty() {
            // A server that already gave up may have closed: its alert is what matters.
            let n = out.len();
            let _ = self.s.write_all(out);
            self.c.consume_output(n);
        }
    }

    /// One read from the socket into the client. Ok(false) at end of stream.
    fn fill(&mut self) -> Result<bool, Error> {
        let space = self.c.input_space();
        assert!(!space.is_empty(), "no input space");
        let n = match self.s.read(space) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => 0,
            Err(e) => panic!("read: {e}"),
        };
        if n == 0 {
            self.c.input_eof()?;
            return Ok(false);
        }
        self.c.input_filled(n)?;
        Ok(true)
    }

    fn handshake(&mut self) -> Result<(), Error> {
        loop {
            self.flush();
            if !self.c.is_handshaking() {
                return Ok(());
            }
            let r = self.fill();
            self.flush();
            if !r? {
                return Err(Error::Truncated { in_handshake: true });
            }
        }
    }

    fn write_all(&mut self, mut data: &[u8]) -> Result<(), Error> {
        while !data.is_empty() {
            let n = self.c.write(data)?;
            data = &data[n..];
            self.flush();
        }
        Ok(())
    }

    /// Reads until `n` bytes, or the end of the stream (`close_notify`).
    fn read_n(&mut self, n: usize) -> Result<Vec<u8>, Error> {
        let mut v = Vec::new();
        let mut buf = vec![0u8; 20000];
        while v.len() < n {
            let k = self.c.read(&mut buf)?;
            self.flush();
            if k > 0 {
                v.extend_from_slice(&buf[..k]);
                continue;
            }
            if self.c.peer_closed() || !self.fill()? {
                break;
            }
        }
        Ok(v)
    }
}

fn cfg() -> Config {
    Config::new(roots())
}

fn cfg_suite(s: CipherSuite) -> Config {
    let mut c = cfg();
    c.suites = vec![s];
    c
}

/// `GET /path` against `s_server -WWW`: the HTTP/1.0 response, body after the head.
fn www_get(conn: &mut Conn, path: &str) -> Vec<u8> {
    conn.write_all(format!("GET /{path} HTTP/1.0\r\n\r\n").as_bytes())
        .unwrap();
    let all = conn.read_n(usize::MAX).unwrap();
    let i = all
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response head");
    all[i + 4..].to_vec()
}

#[test]
#[ignore]
fn every_suite_and_key_type() {
    for kind in KINDS {
        for suite in CipherSuite::ALL {
            let server = Server::start(kind, &["-WWW", "-naccept", "1"]);
            let t = Instant::now();
            let mut conn = Conn::connect(server.port, "localhost", cfg_suite(suite))
                .unwrap_or_else(|e| panic!("{kind} {suite:?}: {e}"));
            let hs = t.elapsed();
            assert_eq!(conn.c.cipher_suite(), Some(suite));
            assert_eq!(www_get(&mut conn, "hello.txt"), b"hello over TLS 1.3\n");
            assert!(conn.c.peer_closed(), "s_server -WWW ends with close_notify");
            eprintln!(
                "{kind:8} {:30} server key {:?}: handshake {hs:?}",
                suite.name(),
                conn.c.server_key().unwrap()
            );
        }
    }
}

#[test]
#[ignore]
fn names_and_addresses() {
    for name in ["localhost", "tls.test", "x.wild.test", "127.0.0.1"] {
        let server = Server::start("p256", &["-WWW", "-naccept", "1"]);
        let mut conn = Conn::connect(server.port, name, cfg()).unwrap();
        assert_eq!(www_get(&mut conn, "hello.txt"), b"hello over TLS 1.3\n");
    }
}

#[test]
#[ignore]
fn large_download() {
    let want = big();
    for suite in CipherSuite::ALL {
        let server = Server::start(
            "rsa2048",
            &["-WWW", "-http_server_binmode", "-naccept", "1"],
        );
        let mut conn = Conn::connect(server.port, "localhost", cfg_suite(suite)).unwrap();
        let t = Instant::now();
        let got = www_get(&mut conn, "big.bin");
        let el = t.elapsed();
        assert!(got == want, "{suite:?}: {} bytes", got.len());
        eprintln!(
            "{}: {} MiB in {el:?} ({:.0} MB/s)",
            suite.name(),
            BIG >> 20,
            BIG as f64 / el.as_secs_f64() / 1e6
        );
    }
}

/// `s_server -rev` sends every line back reversed: a large upload and download at once.
/// `per_line`: one write (so one record) per line.
fn rev_roundtrip(
    conn: &mut Conn,
    lines: usize,
    per_line: bool,
    mut every: impl FnMut(&mut Conn, usize),
) {
    let mut sent = Vec::new();
    let mut expect = Vec::new();
    for i in 0..lines {
        let line: Vec<u8> = format!("line {i} {}", "abcdefghij".repeat(i % 97)).into_bytes();
        sent.extend_from_slice(&line);
        sent.push(b'\n');
        expect.extend(line.iter().rev());
        expect.push(b'\n');
    }
    let mut got = Vec::new();
    // Chunks end at line ends: s_server -rev reads lines, and a KeyUpdate in the middle of
    // one makes it echo the halves separately.
    let mut chunks = Vec::new();
    let mut at = 0;
    while at < sent.len() {
        let mut e = (at + if per_line { 1 } else { 32 * 1024 }).min(sent.len());
        while sent[e - 1] != b'\n' {
            e += 1;
        }
        chunks.push(&sent[at..e]);
        at = e;
    }
    for (i, chunk) in chunks.into_iter().enumerate() {
        conn.write_all(chunk).unwrap();
        every(conn, i);
        // Read what is there so neither side's buffers fill up.
        conn.s.set_nonblocking(true).unwrap();
        let mut buf = vec![0u8; 65536];
        loop {
            let k = conn.c.read(&mut buf).unwrap();
            if k > 0 {
                got.extend_from_slice(&buf[..k]);
                continue;
            }
            let space = conn.c.input_space();
            match conn.s.read(space) {
                Ok(0) => break,
                Ok(n) => conn.c.input_filled(n).unwrap(),
                Err(_) => break,
            }
            conn.flush();
        }
        conn.s.set_nonblocking(false).unwrap();
    }
    let rest = conn.read_n(expect.len() - got.len()).unwrap();
    got.extend_from_slice(&rest);
    if got != expect {
        let i = got
            .iter()
            .zip(&expect)
            .position(|(a, b)| a != b)
            .unwrap_or(got.len().min(expect.len()));
        let show = |v: &[u8]| {
            String::from_utf8_lossy(&v[i.saturating_sub(40)..(i + 80).min(v.len())]).into_owned()
        };
        panic!(
            "{} of {} bytes, first difference at {i}:\n got {:?}\nwant {:?}",
            got.len(),
            expect.len(),
            show(&got),
            show(&expect)
        );
    }
}

#[test]
#[ignore]
fn large_upload_echo() {
    for suite in CipherSuite::ALL {
        let server = Server::start("p384", &["-rev", "-naccept", "1"]);
        let mut conn = Conn::connect(server.port, "localhost", cfg_suite(suite)).unwrap();
        let t = Instant::now();
        rev_roundtrip(&mut conn, 30_000, false, |_, _| {});
        eprintln!("{}: -rev round trip {:?}", suite.name(), t.elapsed());
    }
}

#[test]
#[ignore]
fn key_update_from_client() {
    let server = Server::start("ed25519", &["-rev", "-naccept", "1"]);
    let mut conn = Conn::connect(server.port, "localhost", cfg()).unwrap();
    rev_roundtrip(&mut conn, 20_000, false, |c, i| {
        if i % 5 == 0 {
            c.c.key_update(i % 10 == 0).unwrap();
        }
    });
    assert!(conn.c.key_updates_sent >= 10, "{}", conn.c.key_updates_sent);
    // Every update_requested we sent was answered.
    assert!(
        conn.c.key_updates_received >= 5,
        "{}",
        conn.c.key_updates_received
    );
}

#[test]
#[ignore]
fn automatic_key_updates() {
    for suite in [
        CipherSuite::Aes128GcmSha256,
        CipherSuite::ChaCha20Poly1305Sha256,
    ] {
        let server = Server::start("p256", &["-rev", "-naccept", "1"]);
        let mut cfg = cfg_suite(suite);
        cfg.limits.key_update_after = Some(10);
        let mut conn = Conn::connect(server.port, "localhost", cfg).unwrap();
        // One record per line: s_server -rev echoes a line split by a KeyUpdate in halves.
        rev_roundtrip(&mut conn, 1_000, true, |_, _| {});
        eprintln!(
            "{}: {} updates sent, {} received",
            suite.name(),
            conn.c.key_updates_sent,
            conn.c.key_updates_received
        );
        // We replace our key every 10 records (one per line), and ask the server to
        // replace its own after 10 of its records (it echoes through a buffer, in few
        // large records; each request was answered).
        assert!(conn.c.key_updates_sent > 90);
        assert!(conn.c.key_updates_received >= 1);
    }
}

#[test]
#[ignore]
fn key_update_from_server() {
    let mut server = Server::start("rsa2048", &["-naccept", "1"]);
    let mut conn = Conn::connect(server.port, "localhost", cfg()).unwrap();
    // s_server reads its commands from stdin in separate reads: pace them.
    let pause = || std::thread::sleep(Duration::from_millis(300));
    for (i, cmd) in ["k\n", "K\n", "K\n", "k\n"].iter().enumerate() {
        pause();
        server.command(cmd);
        pause();
        server.command(&format!("ping {i}\n"));
        let got = conn.read_n(7).unwrap();
        assert_eq!(got, format!("ping {i}\n").as_bytes());
        conn.write_all(format!("pong {i}\n").as_bytes()).unwrap();
    }
    assert_eq!(conn.c.key_updates_received, 4);
    // Two of them asked for ours.
    assert_eq!(conn.c.key_updates_sent, 2);
}

#[test]
#[ignore]
fn hello_retry_request() {
    // The client offers no key share (test-only probe), so OpenSSL must answer with a
    // HelloRetryRequest selecting x25519; `-stateless` adds a cookie to it. (Offering an
    // x25519 share, as the client normally does, gets a plain ServerHello even from a
    // `-stateless` server: no HelloRetryRequest happens.)
    for extra in [&[][..], &["-stateless"]] {
        let mut args = vec!["-WWW", "-naccept", "1"];
        args.extend_from_slice(extra);
        let server = Server::start("p256", &args);
        let mut c = cfg();
        c.probe_hello_retry = true;
        let mut conn = Conn::connect(server.port, "localhost", c).unwrap();
        assert!(
            conn.c.saw_hello_retry_request(),
            "{extra:?}: no HelloRetryRequest"
        );
        assert_eq!(www_get(&mut conn, "hello.txt"), b"hello over TLS 1.3\n");
    }
    // Without the probe: a ServerHello at once.
    let server = Server::start("p256", &["-WWW", "-stateless", "-naccept", "1"]);
    let mut conn = Conn::connect(server.port, "localhost", cfg()).unwrap();
    assert!(!conn.c.saw_hello_retry_request());
    assert_eq!(www_get(&mut conn, "hello.txt"), b"hello over TLS 1.3\n");
}

#[test]
#[ignore]
fn no_common_group() {
    let server = Server::start("p256", &["-WWW", "-groups", "P-256", "-naccept", "1"]);
    let e = Conn::connect(server.port, "localhost", cfg()).unwrap_err();
    eprintln!("no common group: {e}");
    assert_eq!(e, Error::AlertReceived(alert::HANDSHAKE_FAILURE));
}

#[test]
#[ignore]
fn tls12_only_server_is_refused() {
    for flag in ["-tls1_2", "-no_tls1_3"] {
        let server = Server::start("rsa2048", &["-WWW", flag, "-naccept", "1"]);
        let e = Conn::connect(server.port, "localhost", cfg()).unwrap_err();
        eprintln!("{flag}: {e}");
        assert!(
            matches!(
                e,
                Error::AlertReceived(alert::PROTOCOL_VERSION) | Error::ProtocolVersion
            ),
            "{e:?}"
        );
    }
}

#[test]
#[ignore]
fn bad_chains_are_refused() {
    let cases = [
        ("expired", "localhost", CertError::Expired),
        ("wronghost", "localhost", CertError::HostnameMismatch),
        ("untrusted", "localhost", CertError::UnknownIssuer),
        ("p256", "other.test", CertError::HostnameMismatch),
        ("p256", "10.0.2.3", CertError::HostnameMismatch),
    ];
    for (kind, name, want) in cases {
        let server = Server::start(kind, &["-WWW", "-naccept", "1"]);
        let e = Conn::connect(server.port, name, cfg()).unwrap_err();
        eprintln!("{kind} as {name}: {e}");
        assert_eq!(e, Error::Certificate(want));
    }
    // No trust anchors at all.
    let server = Server::start("p256", &["-WWW", "-naccept", "1"]);
    let e = Conn::connect(
        server.port,
        "localhost",
        Config::new(Arc::new(RootStore::new())),
    )
    .unwrap_err();
    assert_eq!(e, Error::Certificate(CertError::UnknownIssuer));
}

#[test]
#[ignore]
fn alpn() {
    let server = Server::start("p256", &["-WWW", "-alpn", "h2,http/1.1", "-naccept", "1"]);
    let mut c = cfg();
    c.alpn = vec![b"http/1.1".to_vec()];
    let mut conn = Conn::connect(server.port, "localhost", c).unwrap();
    assert_eq!(conn.c.alpn_protocol(), Some(&b"http/1.1"[..]));
    assert_eq!(www_get(&mut conn, "hello.txt"), b"hello over TLS 1.3\n");
}

#[test]
#[ignore]
fn client_certificate_requested() {
    // Optional client authentication: we answer with an empty Certificate and go on.
    let ca = certs().join("ca.pem");
    let ca = ca.to_str().unwrap();
    let server = Server::start(
        "p256",
        &["-WWW", "-verify", "1", "-CAfile", ca, "-naccept", "1"],
    );
    let mut conn = Conn::connect(server.port, "localhost", cfg()).unwrap();
    assert_eq!(www_get(&mut conn, "hello.txt"), b"hello over TLS 1.3\n");
    // Required: the server refuses us after our Finished.
    let server = Server::start(
        "p256",
        &["-WWW", "-Verify", "1", "-CAfile", ca, "-naccept", "1"],
    );
    let r = Conn::connect(server.port, "localhost", cfg()).and_then(|mut conn| {
        conn.write_all(b"GET /hello.txt HTTP/1.0\r\n\r\n")?;
        conn.read_n(usize::MAX)
    });
    eprintln!("client certificate required: {r:?}");
    assert_eq!(
        r.unwrap_err(),
        Error::AlertReceived(alert::CERTIFICATE_REQUIRED)
    );
}

/// Drives a client over TCP and records everything for an exact offline replay
/// (`src/tests/kat.rs`, format `VTLSREC2`).
struct Recorder {
    c: Client,
    s: TcpStream,
    sent: Vec<u8>,
    got: Vec<u8>,
    data: Vec<u8>,
    events: Vec<u8>,
    n_events: u32,
}

impl Recorder {
    fn out(&mut self) {
        let o = self.c.output().to_vec();
        self.c.consume_output(o.len());
        self.s.write_all(&o).unwrap();
        self.sent.extend_from_slice(&o);
    }

    /// One socket read, fed to the client; false at end of stream.
    fn read_once(&mut self) -> bool {
        let mut tmp = vec![0u8; self.c.input_space().len()];
        let n = self.s.read(&mut tmp).unwrap();
        if n == 0 {
            return false;
        }
        self.got.extend_from_slice(&tmp[..n]);
        self.c.input_space()[..n].copy_from_slice(&tmp[..n]);
        self.c.input_filled(n).unwrap();
        let mut b = [0u8; 4096];
        loop {
            let k = self.c.read(&mut b).unwrap();
            if k == 0 {
                break;
            }
            self.data.extend_from_slice(&b[..k]);
        }
        self.out();
        true
    }

    fn event(&mut self, kind: u8) {
        self.events
            .extend_from_slice(&(self.got.len() as u32).to_be_bytes());
        self.events.push(kind);
        self.n_events += 1;
    }

    fn write(&mut self, b: &[u8]) {
        self.event(1);
        self.events
            .extend_from_slice(&(b.len() as u32).to_be_bytes());
        self.events.extend_from_slice(b);
        assert_eq!(self.c.write(b).unwrap(), b.len());
        self.out();
    }

    fn key_update(&mut self, request: bool) {
        self.event(2);
        self.events.push(request as u8);
        self.c.key_update(request).unwrap();
        self.out();
    }

    fn handshake(&mut self) {
        self.out();
        while self.c.is_handshaking() {
            assert!(self.read_once(), "closed during the handshake");
        }
    }

    fn read_until(&mut self, done: impl Fn(&Recorder) -> bool) {
        while !done(self) && !self.c.peer_closed() {
            if !self.read_once() {
                break;
            }
        }
    }
}

/// Records the three sessions the offline known-answer and fuzz tests replay
/// (`tests/data/kat/{basic,hrr,keyupdate}.bin`): fixed client randomness, the real time.
/// Rewrites the committed files only with `RECORD_KAT=1`; otherwise records into target/.
///
/// * basic: a P-256 server (`-WWW`), `GET`, the response, close_notify;
/// * hrr: the same, but the client offers no key share, so OpenSSL must send a real
///   HelloRetryRequest selecting x25519 (asserted);
/// * keyupdate: `TLS_AES_256_GCM_SHA384` with a P-384 server in interactive mode: the client
///   updates its key and asks for the server's, sends a line; the server (`K` on its
///   stdin) updates and asks for ours, sends a line; the client answers with its next write.
#[test]
#[ignore]
fn record_openssl_sessions() {
    let anchor = std::fs::read(certs().join("ca.der")).unwrap();
    let record = |name: &str,
                  seed: u8,
                  suites: Vec<CipherSuite>,
                  probe: bool,
                  server: &mut Server,
                  script: &mut dyn FnMut(&mut Recorder, &mut Server)| {
        let now = now();
        let mut cfg = cfg();
        cfg.alpn = vec![b"http/1.1".to_vec()];
        if !suites.is_empty() {
            cfg.suites = suites.clone();
        }
        cfg.probe_hello_retry = probe;
        let s = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.set_nodelay(true).unwrap();
        let c = Client::new(
            Arc::new(cfg),
            "localhost",
            now,
            &mut Csprng::new(&[seed; 32]),
        )
        .unwrap();
        let mut r = Recorder {
            c,
            s,
            sent: Vec::new(),
            got: Vec::new(),
            data: Vec::new(),
            events: Vec::new(),
            n_events: 0,
        };
        r.handshake();
        script(&mut r, server);
        assert!(r.c.error().is_none(), "{name}: {:?}", r.c.error());
        let mut f = b"VTLSREC2".to_vec();
        f.extend_from_slice(&now.to_be_bytes());
        f.push(seed);
        f.push(probe as u8);
        f.push(suites.len() as u8);
        for s in &suites {
            f.extend_from_slice(&s.code().to_be_bytes());
        }
        for sec in [
            &b"localhost"[..],
            &anchor,
            b"http/1.1",
            &r.sent,
            &r.got,
            &r.data,
        ] {
            f.extend_from_slice(&(sec.len() as u32).to_be_bytes());
            f.extend_from_slice(sec);
        }
        f.extend_from_slice(&r.n_events.to_be_bytes());
        f.extend_from_slice(&r.events);
        f.extend_from_slice(&(r.c.key_updates_received as u32).to_be_bytes());
        f.extend_from_slice(&(r.c.key_updates_sent as u32).to_be_bytes());
        f.push(r.c.peer_closed() as u8);
        f.push(r.c.saw_hello_retry_request() as u8);
        eprintln!(
            "{name}: {} bytes, suite {:?}, HRR {}, key updates received {} sent {}, response {:?}",
            f.len(),
            r.c.cipher_suite(),
            r.c.saw_hello_retry_request(),
            r.c.key_updates_received,
            r.c.key_updates_sent,
            String::from_utf8_lossy(&r.data)
        );
        let path = if std::env::var("RECORD_KAT").is_ok() {
            Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/data/kat/{name}.bin"))
        } else {
            dir().join(format!("{name}.bin"))
        };
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &f).unwrap();
        r
    };
    let get = &mut |r: &mut Recorder, _: &mut Server| {
        r.write(b"GET /hello.txt HTTP/1.0\r\n\r\n");
        r.read_until(|r| r.c.peer_closed());
        assert!(r.c.peer_closed());
    };
    let mut server = Server::start("p256", &["-WWW", "-alpn", "http/1.1", "-naccept", "1"]);
    let r = record("basic", 0x5a, vec![], false, &mut server, get);
    assert!(!r.c.saw_hello_retry_request());
    let mut server = Server::start("p256", &["-WWW", "-alpn", "http/1.1", "-naccept", "1"]);
    let r = record("hrr", 0x5b, vec![], true, &mut server, get);
    assert!(
        r.c.saw_hello_retry_request(),
        "OpenSSL sent no HelloRetryRequest"
    );
    let mut server = Server::start(
        "p384",
        &[
            "-alpn",
            "http/1.1",
            "-ciphersuites",
            "TLS_AES_256_GCM_SHA384",
            "-naccept",
            "1",
        ],
    );
    let pause = || std::thread::sleep(Duration::from_millis(300));
    let r = record(
        "keyupdate",
        0x5c,
        vec![CipherSuite::Aes256GcmSha384],
        false,
        &mut server,
        &mut |r, srv| {
            r.key_update(true);
            r.write(b"ping\n");
            pause();
            srv.command("K\n");
            pause();
            srv.command("pong\n");
            r.read_until(|r| r.data.ends_with(b"pong\n"));
            assert!(r.c.key_update_owed());
            r.write(b"bye\n");
            pause();
        },
    );
    assert_eq!(r.c.cipher_suite(), Some(CipherSuite::Aes256GcmSha384));
    assert!(r.c.key_updates_received >= 1 && r.c.key_updates_sent >= 2);
}
