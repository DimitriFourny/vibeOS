//! `/bin/sshd` on loopback, driven by `vibe_ssh`'s test client (feature `client`, only in
//! this test binary): a real key exchange (the client checks the host key signature and
//! that the key is the one on disk), a refused stranger, then an authorized key running a
//! command (output, exit status) and a pty session with Ctrl-C. Without an entropy source
//! (`norng`), sshd must refuse to start.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::net::TcpStream;
use vibe_rt::process::{Command, Process};
use vibe_rt::random::OsRng;
use vibe_rt::time::{Duration, Instant, sleep};
use vibe_rt::{Error, fs, println, random};
use vibe_ssh::HostKey;
use vibe_ssh::client::{Client, ClientEvent};
use vibe_ssh::keys::{openssh_line, parse_public_line};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[Test {
    name: "ssh::sshd_loopback",
    f: sshd_loopback,
}];

const PORT: u16 = 2201;

fn user_key() -> HostKey {
    HostKey::from_seed(&[0x5c; 32])
}

fn stranger() -> HostKey {
    HostKey::from_seed(&[0x6d; 32])
}

fn spawn_sshd() -> Process {
    Command::new("/bin/sshd")
        .args(["--port", "2201"])
        .spawn()
        .expect("spawn /bin/sshd")
}

/// A connection to sshd with the test client on it.
struct Conn {
    sock: TcpStream,
    c: Client<OsRng>,
    events: Vec<ClientEvent>,
}

impl Conn {
    fn open() -> Conn {
        let deadline = Instant::after(Duration::from_secs(10));
        let sock = loop {
            match TcpStream::connect_deadline(("127.0.0.1", PORT), Some(deadline)) {
                Ok(s) => break s,
                Err(Error::CONN_REFUSED) if Instant::now() < deadline => {
                    // sshd is still starting (first start makes the host key).
                    sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("connect to sshd: {e:?}"),
            }
        };
        let mut sock = sock;
        sock.set_read_timeout(Some(Duration::from_millis(100)));
        Conn {
            sock,
            c: Client::new(OsRng),
            events: Vec::new(),
        }
    }

    /// Moves bytes until `done(events)` or 10 s; false on timeout or a closed connection.
    fn drive(&mut self, done: impl Fn(&[ClientEvent]) -> bool) -> bool {
        let deadline = Instant::after(Duration::from_secs(10));
        let mut buf = [0u8; 4096];
        loop {
            let out = self.c.take_output();
            if !out.is_empty() && self.sock.write_all(&out).is_err() {
                return false;
            }
            self.events.extend(self.c.take_events());
            if done(&self.events) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            match self.sock.read(&mut buf) {
                Ok(0) => {
                    self.events.extend(self.c.take_events());
                    return done(&self.events);
                }
                Ok(n) => {
                    if self.c.input(&buf[..n]).is_err() {
                        return false;
                    }
                }
                Err(Error::TIMED_OUT) => {}
                Err(_) => return false,
            }
        }
    }

    fn take(&mut self) -> Vec<ClientEvent> {
        core::mem::take(&mut self.events)
    }

    /// Key exchange + `ssh-userauth`; returns the host key.
    fn handshake(&mut self) -> [u8; 32] {
        check!(self.drive(|e| e.iter().any(|x| matches!(x, ClientEvent::KexDone(_)))));
        self.c.service_request(b"ssh-userauth").unwrap();
        check!(self.drive(|e| e.contains(&ClientEvent::ServiceAccept)));
        self.take();
        self.c.host_key.unwrap()
    }

    /// Opens a session; returns (our id, the server's id).
    fn session(&mut self) -> (u32, u32) {
        let local = self.c.open_session(1 << 20, 32768).unwrap();
        check!(self.drive(|e| e.iter().any(|x| matches!(x, ClientEvent::Opened { .. }))));
        let ids = self.take().iter().find_map(|x| match x {
            ClientEvent::Opened { local: l, remote } if *l == local => Some((local, *remote)),
            _ => None,
        });
        ids.expect("session opened")
    }

    /// Output of channel `local` and its exit status, until the server closes it.
    fn collect(&mut self, local: u32) -> (String, Option<u32>) {
        check!(self.drive(|e| e.contains(&ClientEvent::Close(local))));
        let mut text = String::new();
        let mut status = None;
        for e in self.take() {
            match e {
                ClientEvent::Data(l, d) if l == local => {
                    text.push_str(&String::from_utf8_lossy(&d))
                }
                ClientEvent::ExitStatus(l, s) if l == local => status = Some(s),
                _ => {}
            }
        }
        (text, status)
    }
}

fn sshd_loopback() {
    if !random::available() {
        // Fail closed: no entropy, no server.
        let p = spawn_sshd();
        let code = p.wait_deadline(Some(Instant::after(Duration::from_secs(10))));
        check_eq!(code, Ok(3)); // sshd's EXIT_REFUSED: a clean refusal, not restarted
        check!(TcpStream::connect(("127.0.0.1", PORT)).is_err());
        println!("  no entropy source: sshd refused to start");
        return;
    }
    if !fs::exists("/data") {
        println!("  skipped: no /data");
        return;
    }
    fs::create_dir_all("/data/etc/ssh").unwrap();
    let line = format!("{}\n", openssh_line(user_key().public(), "utest"));
    fs::write("/data/etc/ssh/authorized_keys", line.as_bytes()).unwrap();
    let p = spawn_sshd();

    // A stranger is refused (and the host key is the one sshd wrote to disk).
    let mut c = Conn::open();
    let host = c.handshake();
    let pub_line = fs::read_to_string("/data/etc/ssh/host_ed25519_key.pub").unwrap();
    check_eq!(parse_public_line(pub_line.trim()), Ok(host));
    c.c.userauth_request("vibe", &stranger(), true).unwrap();
    check!(c.drive(|e| e.contains(&ClientEvent::AuthFailure)));
    check!(!c.take().contains(&ClientEvent::AuthSuccess));

    // The authorized key: a command with output and an exit status.
    let mut c = Conn::open();
    check_eq!(c.handshake(), host);
    c.c.userauth_request("vibe", &user_key(), true).unwrap();
    check!(c.drive(|e| e.contains(&ClientEvent::AuthSuccess)));
    let (l, r) = c.session();
    c.c.exec(r, "echo guest-$TERM; echo two | wc -l; exit 3")
        .unwrap();
    let (text, status) = c.collect(l);
    check!(text.starts_with("guest-dumb\n"), "{:?}", text);
    check!(text.trim_end().ends_with('1'), "{:?}", text);
    check_eq!(status, Some(3));
    c.c.close(r).unwrap();

    // A pty shell on the same connection: a typed command, then Ctrl-C on a running grep
    // (the shell reports 130), then exit.
    let (l, r) = c.session();
    c.c.pty(r, "xterm", 80, 24).unwrap();
    c.c.request(r, "shell", true, &[]).unwrap();
    check!(c.drive(|e| {
        e.iter()
            .filter(|x| matches!(x, ClientEvent::Success(_)))
            .count()
            == 2
    }));
    c.c.data(r, b"echo pty-$TERM\r").unwrap();
    check!(c.drive(|e| text_of(e).contains("pty-xterm\r\n")));
    // Each step waits for the shell's answer to the previous one (the client sends only
    // inside `drive`): the echoed line ends with CR LF once the shell accepted it, and the
    // next thing it reads from its control channel is in its wait for `grep`, so the Ctrl-C
    // reaches grep, not the prompt.
    c.c.data(r, b"grep never\r").unwrap();
    check!(c.drive(|e| text_of(e).contains("grep never\r\n")));
    let before = text_of(&c.events).len();
    c.c.data(r, &[3]).unwrap();
    check!(
        c.drive(|e| text_of(e)[before..].contains("^C")),
        "{:?}",
        text_of(&c.events)
    );
    c.c.data(r, b"echo after-$?\r").unwrap();
    check!(
        c.drive(|e| text_of(e).contains("after-130")),
        "{:?}",
        text_of(&c.events)
    );
    c.c.data(r, b"exit\r").unwrap();
    let (_, status) = c.collect(l);
    check_eq!(status, Some(0));

    let _ = p.kill();
    let _ = p.wait();
}

fn text_of(e: &[ClientEvent]) -> String {
    let mut t = String::new();
    for x in e {
        if let ClientEvent::Data(_, d) = x {
            t.push_str(&String::from_utf8_lossy(d));
        }
    }
    t
}
