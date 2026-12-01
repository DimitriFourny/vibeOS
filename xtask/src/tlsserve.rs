//! TLS for the image and for the tests.
//!
//! * [`image_roots`]: the system trust store `/etc/ssl/roots.bin`, built at image-build time
//!   from the build host's own CA bundle (`--ca-bundle FILE`, else `/etc/ssl/cert.pem` on
//!   macOS or the usual Linux paths) with `vibe_tls::roots::build_file`. Nothing is
//!   downloaded and no bundle is committed. No bundle: an image without roots (HTTPS then
//!   fails closed). The test configuration adds the throw-away test CA.
//! * [`test_certs`]: the throw-away CA and server certificates under `target/tls-test/`
//!   (made by `libs/tls/tests/x509/gen_corpus.py server` with the host's OpenSSL 3+).
//! * [`TlsServers`]: `openssl s_server -tls1_3` peers on 127.0.0.1 for `test` and `e2e`
//!   (hermetic like `netserve`); their ports reach the guest as `tlstest=...`. Skipped (with a
//!   message) when no suitable `openssl` exists.

use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// `--ca-bundle FILE`.
pub static CA_BUNDLE: OnceLock<String> = OnceLock::new();

const BUNDLES: [&str; 5] = [
    "/etc/ssl/cert.pem",
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/usr/local/etc/openssl/cert.pem",
];

/// The image's `etc/ssl/roots.bin`, or `None` (with a message) when there is nothing to trust.
pub fn image_roots(root: &Path) -> Result<Option<Vec<u8>>, String> {
    let bundle = match CA_BUNDLE.get() {
        Some(f) => Some(PathBuf::from(f)),
        None => BUNDLES.iter().map(PathBuf::from).find(|p| p.is_file()),
    };
    let mut certs = Vec::new();
    let mut from = String::new();
    if let Some(b) = &bundle {
        let text = std::fs::read(b).map_err(|e| format!("CA bundle {}: {e}", b.display()))?;
        certs = vibe_tls::pem::certificates(&text);
        from = format!("{} ({} certificates)", b.display(), certs.len());
    }
    if crate::selftest() {
        match test_certs(root) {
            Some(dir) => {
                let ca = std::fs::read(dir.join("ca.der")).map_err(|e| e.to_string())?;
                certs.push(ca);
                from.push_str(" + the throw-away test CA");
            }
            None => eprintln!("xtask: no test CA (HTTPS tests will be skipped)"),
        }
    }
    if certs.is_empty() {
        eprintln!(
            "xtask: no CA bundle found ({}; --ca-bundle FILE): the image has no trust anchors \
             and HTTPS will fail closed",
            BUNDLES.join(", ")
        );
        return Ok(None);
    }
    let (file, skipped) = vibe_tls::roots::build_file(&certs);
    eprintln!(
        "xtask: trust store: {} roots from {from}{} ({} KiB)",
        certs.len() - skipped.len(),
        if skipped.is_empty() {
            String::new()
        } else {
            format!(", {} skipped", skipped.len())
        },
        file.len().div_ceil(1024)
    );
    for (i, e) in skipped.iter().take(5) {
        eprintln!("xtask:   skipped certificate #{i}: {e}");
    }
    Ok(Some(file))
}

/// An OpenSSL 3 or later (`s_server -tls1_3`, Ed25519, `-stateless`); LibreSSL will not do.
pub fn openssl() -> Option<String> {
    let candidates = [
        std::env::var("OPENSSL").ok(),
        Some("/opt/homebrew/bin/openssl".into()),
        Some("/usr/local/opt/openssl/bin/openssl".into()),
        Some("openssl".into()),
    ];
    for c in candidates.into_iter().flatten() {
        let Ok(out) = Command::new(&c).arg("version").output() else {
            continue;
        };
        let v = String::from_utf8_lossy(&out.stdout);
        let major = v
            .strip_prefix("OpenSSL ")
            .and_then(|r| r.split('.').next())
            .and_then(|m| m.parse::<u32>().ok());
        if major.is_some_and(|m| m >= 3) {
            return Some(c);
        }
    }
    None
}

/// `target/tls-test/server/`, generated once (and again when older than 30 days: the
/// certificates are valid from yesterday for ten years, made fresh so that clocks agree).
pub fn test_certs(root: &Path) -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let out = root.join("target/tls-test");
        let dir = out.join("server");
        let fresh = std::fs::metadata(dir.join("ca.der"))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < Duration::from_secs(30 * 86400));
        if fresh && dir.join("untrusted.key").is_file() {
            return Some(dir);
        }
        let Some(ossl) = openssl() else {
            eprintln!("xtask: no OpenSSL 3+ found: no TLS test certificates");
            return None;
        };
        let st = Command::new("python3")
            .arg("-I")
            .arg(root.join("libs/tls/tests/x509/gen_corpus.py"))
            .arg("server")
            .arg(&out)
            .env("OPENSSL", &ossl)
            .stdout(Stdio::null())
            .status();
        match st {
            Ok(s) if s.success() => Some(dir),
            _ => {
                eprintln!("xtask: generating the TLS test certificates failed (python3/openssl)");
                None
            }
        }
    })
    .clone()
}

/// The order of the ports in `tlstest=`.
pub const KINDS: [&str; 9] = [
    "rsa2048",
    "p256",
    "p384",
    "ed25519",
    "expired",
    "wronghost",
    "untrusted",
    "tls12",
    "hrr",
];

/// Appended to the test image's `/etc/hosts`: the names the TLS tests use (the
/// certificates' SANs are `tls.test`, `*.wild.test`, `localhost`, 127.0.0.1 and 10.0.2.2;
/// `other.test` is the wrong-host case).
pub const TEST_HOSTS: &str = "10.0.2.2 tls.test x.wild.test other.test\n";

/// The `/hello` body of the TLS servers.
pub const HELLO: &[u8] = b"hello over TLS 1.3\n";

pub struct TlsServers {
    pub ports: Vec<u16>,
    children: Vec<Child>,
}

impl TlsServers {
    /// Starts one `s_server` per kind (or `None` when OpenSSL or the certificates are
    /// missing). The `rsa2048` one serves `-HTTP` files: `/hello`, `/big.bin` (the netserve
    /// `/big` body), `/to-http` (a 302 to `http://10.0.2.2:<http_port>/hello`); the others
    /// serve `-WWW` (`/hello`).
    pub fn start(root: &Path, http_port: u16) -> Result<Option<TlsServers>, String> {
        let Some(ossl) = openssl() else {
            eprintln!("xtask: TLS test servers skipped (no OpenSSL 3+)");
            return Ok(None);
        };
        let Some(certs) = test_certs(root) else {
            return Ok(None);
        };
        let www = root.join("target/tls-test/www");
        let http = root.join("target/tls-test/http");
        std::fs::create_dir_all(&www).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&http).map_err(|e| e.to_string())?;
        let w = |p: PathBuf, b: &[u8]| std::fs::write(p, b).map_err(|e| e.to_string());
        w(www.join("hello"), HELLO)?;
        let head = |status: &str, extra: &str, len: usize| {
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {len}\r\n{extra}\r\n"
            )
        };
        let mut f = head("200 OK", "", HELLO.len()).into_bytes();
        f.extend_from_slice(HELLO);
        w(http.join("hello"), &f)?;
        let big = crate::netserve::big_body();
        let mut f = head("200 OK", "", big.len()).into_bytes();
        f.extend_from_slice(&big);
        w(http.join("big.bin"), &f)?;
        let f = head(
            "302 Found",
            &format!("Location: http://10.0.2.2:{http_port}/hello\r\n"),
            0,
        );
        w(http.join("to-http"), f.as_bytes())?;
        // s_server wants the leaf and the chain in separate files.
        for kind in [
            "rsa2048",
            "p256",
            "p384",
            "ed25519",
            "expired",
            "wronghost",
            "untrusted",
        ] {
            let pem = std::fs::read_to_string(certs.join(format!("{kind}.pem")))
                .map_err(|e| e.to_string())?;
            let end = "-----END CERTIFICATE-----\n";
            let i = pem.find(end).ok_or("bad PEM")? + end.len();
            w(certs.join(format!("{kind}.leaf.pem")), &pem.as_bytes()[..i])?;
            w(
                certs.join(format!("{kind}.chain.pem")),
                &pem.as_bytes()[i..],
            )?;
        }
        let mut s = TlsServers {
            ports: Vec::new(),
            children: Vec::new(),
        };
        for kind in KINDS {
            let (cert, mut extra): (&str, Vec<&str>) = match kind {
                "rsa2048" => ("rsa2048", vec!["-HTTP", "-http_server_binmode", "-tls1_3"]),
                "tls12" => ("rsa2048", vec!["-WWW", "-tls1_2"]),
                "hrr" => ("p256", vec!["-WWW", "-stateless", "-tls1_3"]),
                k => (k, vec!["-WWW", "-tls1_3"]),
            };
            extra.extend(["-alpn", "http/1.1"]);
            let dir = if kind == "rsa2048" { &http } else { &www };
            let (child, port) = spawn(&ossl, &certs, cert, &extra, dir)?;
            s.children.push(child);
            s.ports.push(port);
        }
        eprintln!("xtask: TLS test servers on 127.0.0.1: {}", s.cmdline());
        Ok(Some(s))
    }

    /// The kernel command-line token (ports in [`KINDS`] order).
    pub fn cmdline(&self) -> String {
        let p: Vec<String> = self.ports.iter().map(|p| p.to_string()).collect();
        format!("tlstest={}", p.join(","))
    }

    pub fn port(&self, kind: &str) -> u16 {
        let i = KINDS.iter().position(|k| *k == kind).expect("kind");
        self.ports[i]
    }
}

impl Drop for TlsServers {
    fn drop(&mut self) {
        for c in &mut self.children {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn spawn(
    ossl: &str,
    certs: &Path,
    cert: &str,
    extra: &[&str],
    dir: &Path,
) -> Result<(Child, u16), String> {
    // Find a free port, then let s_server take it (a short race nothing else here joins).
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map_err(|e| e.to_string())?
        .port();
    let mut child = Command::new(ossl)
        .current_dir(dir)
        .arg("s_server")
        .arg("-accept")
        .arg(format!("127.0.0.1:{port}"))
        .arg("-cert")
        .arg(certs.join(format!("{cert}.leaf.pem")))
        .arg("-cert_chain")
        .arg(certs.join(format!("{cert}.chain.pem")))
        .arg("-key")
        .arg(certs.join(format!("{cert}.key")))
        .args(extra)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{ossl}: {e}"))?;
    let mut out = BufReader::new(child.stdout.take().ok_or("stdout")?);
    let t = Instant::now();
    let mut line = String::new();
    loop {
        line.clear();
        if out.read_line(&mut line).unwrap_or(0) == 0 {
            let _ = child.kill();
            return Err(format!("s_server ({cert}) did not start"));
        }
        if line.starts_with("ACCEPT") {
            break;
        }
        if t.elapsed() > Duration::from_secs(10) {
            let _ = child.kill();
            return Err(format!("s_server ({cert}) did not start"));
        }
    }
    std::thread::spawn(move || {
        let mut sink = [0u8; 4096];
        while matches!(out.read(&mut sink), Ok(n) if n > 0) {}
    });
    Ok((child, port))
}
