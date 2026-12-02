//! sshd: the SSH server (remote shell). Off by default.
//!
//! ```text
//! sshd                  start if /data/etc/sshd.conf says `enabled = yes`
//! sshd --boot VALUE     init passes the kernel command line's `sshd=VALUE` (on, off, PORT)
//! sshd --port N         start on port N whatever the file says (tests)
//! sshd --report         startup handle 0 is init's status channel (`vibe_rt::initctl`)
//! ```
//!
//! The protocol is the pure library `vibe-ssh` (its docs hold the threat model and what is
//! deliberately absent); this program is the glue: one thread, one wait set over the
//! listener, the connections and their programs, no polling. It refuses to start without an
//! entropy source (fail closed: host and session keys need it) or without a writable
//! `/data` for a first host key.
//!
//! Files: `/data/etc/ssh/host_ed25519_key` (+ `.pub`), `/data/etc/ssh/authorized_keys`
//! (OpenSSH format, `ssh-ed25519` lines only; re-read at each connection, so adding a key
//! needs no restart). `authorized_keys` is read as bytes, each line on its own: a line that
//! is not valid UTF-8 anywhere, its comment included, is refused and logged (OpenSSH would
//! accept a Latin-1 comment); Settings lists it as refused. A client gets `/bin/sh`
//! (interactive with a pty, `sh -c COMMAND` for `exec`) without the root resource: no
//! `poweroff`, no `kill` of other users' programs from a remote shell.
//!
//! Limits: [`MAX_CONNECTIONS`] connections, at most [`MAX_UNAUTHENTICATED`] of them still
//! authenticating, 2 sessions per connection; a few connections accepted per loop turn.
//! When the slots are full, a newcomer pushes out a random connection of the lowest class
//! present (no identification line yet, else key exchange not finished), and is refused only
//! if every unauthenticated connection has its keys in place (`vibe_ssh::admit`), so silent
//! and banner-only connections cannot lock the owner out, however slow its login; each phase has a deadline from the connection's start (identification 5 s, key
//! exchange 10 s, login 30 s). `authorized_keys` is read when a connection first offers a
//! key, not at accept. Lines about connections that never authenticated are rate-limited
//! (`log`).
//! An authenticated client that sends nothing for `alive_interval` (sshd.conf, default 60 s)
//! gets a keep-alive probe; after `alive_count` (3) unanswered ones it is disconnected and
//! its programs killed.
//!
//! Exit codes: 0 (disabled), [`EXIT_CONFIG`], [`EXIT_REFUSED`] are clean refusals; init
//! restarts sshd after anything else (a crash), with a backoff.
//!
//! With `--report` (init passes it), sshd tells init, through a write-only channel, when it
//! listens, why it refuses to start, and how many logged-in connections are open: fixed
//! codes and numbers only (`vibe_rt::initctl::Report`), never text. Settings → Remote Login
//! shows them.

#![no_std]
#![no_main]

extern crate alloc;

mod conn;
mod hostkey;
mod log;

use alloc::rc::Rc;
use alloc::vec::Vec;

use vibe_rt::abi::{limits, signals};
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::initctl::{Reporter, reason};
use vibe_rt::net::{Ipv4Addr, SocketAddr, TcpListener};
use vibe_rt::random::{self, OsRng};
use vibe_rt::time::Instant;
use vibe_rt::{Error, fs, println, process};
use vibe_ssh::admit::{Admit, Slot, admit};
use vibe_ssh::conf::{self, SshdConf};
use vibe_ssh::keys::AuthorizedKeys;
use vibe_ssh::{Config, KeySource, Server};

use conn::Conn;

vibe_rt::entry!(main);

pub const AUTHORIZED_KEYS: &str = "/data/etc/ssh/authorized_keys";
const MAX_CONNECTIONS: usize = 6;
const MAX_UNAUTHENTICATED: usize = 3;
/// Connections accepted per loop turn: a flood cannot keep the loop from serving the
/// established sessions (the rest wait in the kernel's backlog until the next turn).
const ACCEPTS_PER_TURN: usize = 4;
/// Largest `authorized_keys` read (the limit Settings' editor uses too).
const AUTHORIZED_KEYS_MAX: usize = vibe_ssh::authorized::MAX_LEN;
/// Exit codes: a clean refusal (logged) that a restart would not fix — bad settings, and
/// no entropy, host key or port. init restarts sshd after any other exit but 0.
pub const EXIT_CONFIG: i32 = 2;
pub const EXIT_REFUSED: i32 = 3;

// Every item fits one wait: the listener, and per connection its socket and per channel
// the program, its output, its control channel and its input.
const WAIT_ITEMS: usize = 1 + MAX_CONNECTIONS * (1 + 2 * 4);
const _: () = assert!(WAIT_ITEMS <= limits::WAIT_MANY_MAX);

/// Why the settings were refused: the message logged, and the code reported to init.
struct Refusal {
    msg: alloc::string::String,
    reason: u8,
    arg: u32,
}

fn refusal(msg: alloc::string::String, reason: u8, arg: u32) -> Refusal {
    Refusal { msg, reason, arg }
}

fn settings(args: &[&str]) -> Result<SshdConf, Refusal> {
    use alloc::format;
    let mut c = SshdConf::default();
    if fs::exists(conf::PATH) {
        let unreadable = |what: &str| {
            refusal(
                format!("{}: {}", conf::PATH, what),
                reason::CONF_UNREADABLE,
                0,
            )
        };
        let b = read_capped(conf::PATH, conf::MAX_LEN)
            .ok_or_else(|| unreadable("unreadable or too large"))?;
        let text = core::str::from_utf8(&b).map_err(|_| unreadable("not UTF-8"))?;
        c.apply_file(text).map_err(|e| {
            refusal(
                format!("{}: {}", conf::PATH, e),
                reason::CONF_LINE,
                e.line as u32,
            )
        })?;
    }
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match *a {
            "--boot" => c
                .apply_boot(it.next().copied().unwrap_or(""))
                .map_err(|e| refusal(format!("{e}"), reason::BOOT_ARG, 0))?,
            "--port" => {
                let p = it
                    .next()
                    .and_then(|v| v.parse::<u16>().ok())
                    .filter(|&p| p != 0);
                c.port =
                    p.ok_or_else(|| refusal("--port needs 1..65535".into(), reason::ARGUMENTS, 0))?;
                c.enabled = true;
            }
            "--report" => {}
            other => {
                return Err(refusal(
                    format!("unknown argument '{other}'"),
                    reason::ARGUMENTS,
                    0,
                ));
            }
        }
    }
    Ok(c)
}

/// Reads at most `max` bytes of `path` (one open, one bounded read loop): `None` if the
/// file is missing, unreadable or larger.
fn read_capped(path: &str, max: usize) -> Option<Vec<u8>> {
    let f = fs::File::open(path).ok()?;
    let mut v = alloc::vec![0u8; max + 1];
    let mut n = 0;
    while n < v.len() {
        match f.read(&mut v[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return None,
        }
    }
    if n > max {
        return None;
    }
    v.truncate(n);
    Some(v)
}

/// Problems with `authorized_keys`, each reported at most once per [`KEY_PROBLEM_INTERVAL`]
/// (the file is read at every connection's first key offer: a flood of attempts must not
/// repeat the same line). Never key material: which problem, and a line number.
#[derive(Default)]
struct KeyProblems {
    reported: Vec<(alloc::string::String, Instant)>,
}

const KEY_PROBLEM_INTERVAL: vibe_rt::time::Duration = vibe_rt::time::Duration::from_secs(60);
/// Refused lines reported per read (the rest summed up in one line).
const KEY_PROBLEM_LINES: usize = 5;

impl KeyProblems {
    fn report(&mut self, msg: alloc::string::String) {
        self.reported
            .retain(|(_, t)| t.elapsed() < KEY_PROBLEM_INTERVAL);
        if self.reported.iter().any(|(m, _)| *m == msg) || self.reported.len() >= 32 {
            return;
        }
        println!("sshd: {}", msg);
        self.reported.push((msg, Instant::now()));
    }
}

/// The keys allowed in: read when a connection first offers a key (bounded; problems
/// reported through `problems`, outside the rate limit of unauthenticated connections: the
/// owner needs to know why every login fails).
fn authorized_keys(problems: &mut KeyProblems) -> AuthorizedKeys {
    use alloc::format;
    let text = match read_capped(AUTHORIZED_KEYS, AUTHORIZED_KEYS_MAX) {
        Some(t) => t,
        None => {
            if fs::exists(AUTHORIZED_KEYS) {
                problems.report(format!(
                    "{} unreadable or larger than 64 KiB: no key accepted",
                    AUTHORIZED_KEYS
                ));
            }
            Vec::new()
        }
    };
    let (keys, skipped) = AuthorizedKeys::parse(&text);
    for (line, why) in skipped.iter().take(KEY_PROBLEM_LINES) {
        problems.report(format!(
            "{} line {}: ignored ({})",
            AUTHORIZED_KEYS, line, why
        ));
    }
    if skipped.len() > KEY_PROBLEM_LINES {
        problems.report(format!(
            "{}: {} more lines ignored",
            AUTHORIZED_KEYS,
            skipped.len() - KEY_PROBLEM_LINES
        ));
    }
    if keys.is_empty() {
        problems.report(format!(
            "no authorized keys in {}: nobody can log in",
            AUTHORIZED_KEYS
        ));
    }
    keys
}

fn main() -> i32 {
    let argv: Vec<&str> = process::args().skip(1).collect();
    let mut report = if argv.contains(&"--report") {
        Reporter::from_startup()
    } else {
        None
    };
    let mut refuse = |code: i32, why: u8, arg: u32| {
        if let Some(r) = report.as_mut() {
            r.failed(why, arg);
        }
        code
    };
    let cfg = match settings(&argv) {
        Ok(c) => c,
        Err(e) => {
            println!("sshd: {}; not started", e.msg);
            return refuse(EXIT_CONFIG, e.reason, e.arg);
        }
    };
    if !cfg.enabled {
        println!("sshd: disabled");
        return 0;
    }
    if !random::available() {
        println!(
            "sshd: no entropy source: refusing to start (host and session keys need random bytes)"
        );
        return refuse(EXIT_REFUSED, reason::NO_ENTROPY, 0);
    }
    let host = match hostkey::load_or_create() {
        Ok(k) => Rc::new(k),
        Err((e, why)) => {
            println!("sshd: {e}; not started");
            return refuse(EXIT_REFUSED, why, 0);
        }
    };
    let listener = match TcpListener::bind(SocketAddr::v4(Ipv4Addr::UNSPECIFIED, cfg.port)) {
        Ok(l) => l,
        Err(e) => {
            println!("sshd: cannot listen on port {}: {:?}", cfg.port, e);
            let why = if e == Error::ADDR_IN_USE {
                reason::PORT_IN_USE
            } else {
                reason::LISTEN_FAILED
            };
            return refuse(EXIT_REFUSED, why, cfg.port as u32);
        }
    };
    let problems = Rc::new(core::cell::RefCell::new(KeyProblems::default()));
    authorized_keys(&mut problems.borrow_mut());
    println!(
        "sshd: listening on port {}, host key {}",
        cfg.port,
        host.fingerprint()
    );
    if let Some(r) = report.as_mut() {
        // The key first: Settings shows the fingerprint of the key being served, not the
        // `.pub` file's.
        r.host_key(host.public());
        r.ready(cfg.port);
    }
    let mut logged_in = 0u16;

    let limits = cfg.limits();
    let mut conns: Vec<Conn> = Vec::new();
    let mut next_id = 1u32;
    let mut items = Vec::with_capacity(limits::WAIT_MANY_MAX);
    // Where each connection's items are in `items`.
    let mut spans: Vec<(usize, usize)> = Vec::with_capacity(MAX_CONNECTIONS);
    let mut log = log::Log::default();
    loop {
        log.tick();
        for c in conns.iter_mut() {
            c.step(&mut log);
        }
        conns.retain(|c| !c.is_dead());
        // Accept a few of what is queued; make room by the admission policy.
        for _ in 0..ACCEPTS_PER_TURN {
            match listener.accept_deadline(Some(Instant::from_nanos(0))) {
                Ok((sock, peer)) => {
                    let slots: Vec<Slot> = conns.iter().map(|c| c.slot()).collect();
                    match admit(&slots, MAX_CONNECTIONS, MAX_UNAUTHENTICATED, &mut OsRng) {
                        Admit::Accept => {}
                        Admit::Evict(i) => {
                            let mut old = conns.remove(i);
                            old.drop_for_newcomer(&mut log);
                        }
                        Admit::Refuse => {
                            log.preauth(format_args!(
                                "sshd: connection from {} refused: every slot is in use",
                                peer
                            ));
                            continue;
                        }
                    }
                    // `authorized_keys` is read when this connection first tries a key.
                    let sc = Config {
                        authorized_keys: KeySource::Load({
                            let problems = problems.clone();
                            alloc::boxed::Box::new(move || {
                                authorized_keys(&mut problems.borrow_mut())
                            })
                        }),
                        limits,
                    };
                    let srv = Server::new(host.clone(), sc, OsRng, conn::now_ms());
                    let mut c = Conn::new(next_id, sock, peer, srv, limits.max_channels);
                    next_id = next_id.wrapping_add(1);
                    c.step(&mut log);
                    conns.push(c);
                }
                Err(Error::SHOULD_WAIT) => break,
                Err(e) => {
                    println!("sshd: accept: {:?}", e);
                    break;
                }
            }
        }
        conns.retain(|c| !c.is_dead());
        if let Some(r) = report.as_mut() {
            let n = conns.iter().filter(|c| c.is_authenticated()).count() as u16;
            if n != logged_in {
                logged_in = n;
                r.conns(n);
            } else {
                r.flush();
            }
        }
        items.clear();
        spans.clear();
        items.push(wait_item(&listener, signals::READABLE));
        let mut deadline: Option<Instant> = log.deadline();
        for c in conns.iter_mut() {
            let at = items.len();
            c.wait_items(&mut items);
            spans.push((at, items.len()));
            if let Some(d) = c.deadline() {
                deadline = Some(deadline.map_or(d, |x| x.min(d)));
            }
        }
        match wait_many(&mut items, deadline) {
            Ok(_) | Err(Error::TIMED_OUT) => {}
            Err(e) => {
                // One bad handle fails the whole wait: find whose it is, and end only that
                // connection (the listener's is fatal: init restarts us).
                let now = Some(Instant::from_nanos(0));
                if !matches!(
                    wait_many(&mut items[..1], now),
                    Ok(_) | Err(Error::TIMED_OUT)
                ) {
                    println!("sshd: listener failed: {:?}", e);
                    return 1;
                }
                for (c, &(a, b)) in conns.iter_mut().zip(spans.iter()) {
                    if a < b
                        && !matches!(
                            wait_many(&mut items[a..b], now),
                            Ok(_) | Err(Error::TIMED_OUT)
                        )
                    {
                        c.fail("a wait on its handles failed", &mut log);
                    }
                }
            }
        }
    }
}
