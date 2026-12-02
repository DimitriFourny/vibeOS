//! init: the first process.
//!
//! Receives the kernel command line as arguments and, as startup handles (identified by object
//! type), the root resource (allows power off), the serial console (if the kernel has one), the
//! display (if there is one) and the input queue. It is the only process the kernel gives the
//! display and input to; it keeps the originals and hands duplicates to the one program that
//! owns the screen.
//!
//! * `utest[=filter]`: run `/bin/tests` (the userspace test suite, with display + input and
//!   the service-control capability, served by init's loop while it runs), print the final
//!   `VIBEOS-TEST: PASS/FAIL` verdict, power off. sshd is not started at boot then.
//! * `run=/bin/prog`: run that program (with display + input), wait for it, power off.
//! * otherwise: start the graphical **session** chosen by [`SESSIONS`] (first flag present on
//!   the command line wins, else [`DEFAULT_SESSION`] — the desktop — unless `nogui`, or
//!   `gfxdemo` where the kernel owns the screen), plus `/bin/sh` on the console. A session
//!   that fails (non-zero exit, fault, kill) is restarted with fresh duplicates of the display
//!   and input handles (the kernel has already reset the cursor); a clean exit is not. The
//!   shell exiting powers off.
//!
//! Before anything but the test suite runs, init applies the saved network configuration
//! (`/data/etc/net.conf`, written by Settings → Network) unless the kernel command line
//! configures the network itself (`ip=`, `net=off`): defaults (DHCP, already running) < the
//! file < the command line. A missing file changes nothing; an unreadable or invalid one is
//! reported in one line and DHCP stays. It is one small read and, for a static
//! configuration, one syscall: the desktop's start does not wait for the network.
//!
//! The SSH server (`/bin/sshd`) is run by `vibe_rt::initctl::manager`, inside init's one
//! wait set. It is started at boot when the kernel command line says `sshd=...` or
//! `/data/etc/sshd.conf` exists; it decides from those whether to run (off by default,
//! defaults < the file < the command line) and exits at once when disabled. If it dies
//! otherwise than by a clean refusal (exit 0, 2: bad settings, 3: no entropy/host key/port,
//! each logged by sshd), init restarts it after 1, 2, 4, 8, 16 s; after 5 restarts with no
//! run of 10 minutes in between it gives up. A *killed* sshd is restarted too (init cannot
//! tell a kill from a crash): to stop it for good, set `enabled = no` in sshd.conf (or boot
//! with `sshd=off`) first; the restarted sshd then reads that and exits.
//!
//! **Service control** (`vibe_rt::initctl`): init owns a capability channel. The session gets
//! a write-only duplicate it may duplicate again (the compositor hands one to apps flagged
//! `services` in `apps.conf`: Settings), the test suite gets one, nothing else does. Through
//! it a client learns the server's state as it changes and asks init to apply the settings
//! now (`RELOAD_SSHD`: stop, start again, backoff reset). init never blocks on a client and
//! bounds the work each one can cause per wake-up (see the manager's docs).
//!
//! A session receives the display, the input queue and a duplicate of the root resource (so
//! the desktop's power menu can power off / reboot, and the launcher can hand reduced
//! duplicates to the apps `apps.conf` names: `secrets` for the Agent), and as arguments the values of its flag
//! (`flag=a,b` passes `a` and `b`) followed by the whole kernel command line, which is how
//! boot options such as `kbd=fr theme=dark tz=60` reach the compositor.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::vec::Vec;

use vibe_rt::abi::{obj, rights, signals};
use vibe_rt::handle::{self, wait_item};
use vibe_rt::initctl::manager::{Manager, Program};
use vibe_rt::process::{self, Command, Process};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{AsHandle, Handle, println, sysinfo};

vibe_rt::entry!(main);

/// A program that owns the display, started when `flag` is on the kernel command line.
struct Session {
    flag: &'static str,
    program: &'static str,
}

/// Graphical sessions, by boot flag (first match wins).
static SESSIONS: &[Session] = &[
    Session {
        flag: "ugfx",
        program: "/bin/gfxdemo",
    },
    Session {
        flag: "desktop",
        program: "/bin/compositor",
    },
];

/// The serial console shell's resource: the root's rights except the secret store.
const CONSOLE_ROOT_RIGHTS: u32 =
    rights::BASIC | rights::MANAGE | rights::OPEN_PROCESS | rights::NET_ADMIN;
const _: () = assert!(CONSOLE_ROOT_RIGHTS & rights::SECRETS == 0);

/// Session started when no flag of [`SESSIONS`] is given (`nogui` and the kernel's own
/// `gfxdemo` suppress it).
const DEFAULT_SESSION: Option<&str> = Some("/bin/compositor");

/// A session restarted this many times within [`RESTART_WINDOW`] is given up.
const MAX_RESTARTS: u32 = 3;
const RESTART_WINDOW: Duration = Duration::from_secs(10);

fn value<'a>(args: &[&'a str], key: &str) -> Option<&'a str> {
    args.iter().find_map(|a| {
        if *a == key {
            Some("")
        } else {
            a.strip_prefix(key).and_then(|r| r.strip_prefix('='))
        }
    })
}

/// The handles init keeps and lends out.
struct Devices {
    display: Option<Handle>,
    input: Option<Handle>,
    /// The root resource (power off); lent to the session and the shell.
    root: Option<Handle>,
}

impl Devices {
    /// Adds duplicates of the display and input handles to `cmd`.
    fn lend<'a>(&self, mut cmd: Command<'a>) -> Command<'a> {
        for h in [&self.display, &self.input].into_iter().flatten() {
            if let Ok(d) = h.duplicate(rights::SAME) {
                cmd = cmd.handle(d);
            }
        }
        cmd
    }
}

fn poweroff(root: &Option<Handle>) -> ! {
    if let Some(r) = root {
        let _ = sysinfo::poweroff(r, false);
    }
    println!("init: cannot power off, idling");
    loop {
        vibe_rt::time::sleep(Duration::from_secs(3600));
    }
}

/// Applies `/data/etc/net.conf` (see the module docs).
fn apply_net_conf(args: &[&str], root: &Option<Handle>) {
    use vibe_rt::net;
    if value(args, "ip").is_some() || value(args, "net") == Some("off") {
        if vibe_rt::fs::exists(net::conf::PATH) {
            println!(
                "init: {} not applied: the kernel command line configures the network",
                net::conf::PATH
            );
        }
        return;
    }
    let t0 = Instant::now();
    let c = match net::load_conf() {
        Ok(Some(c)) => c,
        Ok(None) => return,
        Err(why) => {
            println!("init: {}: {}; using DHCP", net::conf::PATH, why);
            return;
        }
    };
    let (Some(r), net::conf::NetConf::Static(_)) = (root, &c) else {
        // DHCP is what the kernel started with.
        return;
    };
    match net::apply_conf(r, &c) {
        Ok(()) => println!(
            "init: network configured from {} ({} us)",
            net::conf::PATH,
            t0.elapsed().as_micros()
        ),
        Err(vibe_rt::Error::NET_DOWN) => {
            println!("init: {} not applied: no network adapter", net::conf::PATH)
        }
        Err(e) => println!(
            "init: {}: cannot apply ({:?}); using DHCP",
            net::conf::PATH,
            e
        ),
    }
}

/// The SSH server's manager (not started yet).
fn sshd_manager(args: &[&str]) -> Option<Manager> {
    let boot = value(args, "sshd");
    let program = Program {
        path: "/bin/sshd".into(),
        args: Vec::new(),
        boot: boot.map(Into::into),
    };
    match Manager::new(program) {
        Ok(m) => Some(m),
        Err(e) => {
            println!("init: no service control ({:?})", e);
            None
        }
    }
}

fn run_tests(root: &Option<Handle>, dev: &Devices, filter: &str, mut mgr: Option<Manager>) -> ! {
    let t0 = Instant::now();
    let mut cmd = Command::new("/bin/tests");
    if !filter.is_empty() {
        cmd = cmd.arg(filter);
    }
    // The suite may open processes by pid (`process_open` tests), change the network
    // configuration (`net` tests) and use the secret store (`secrets`, `agent` tests) but not
    // power off.
    if let Some(r) = root.as_ref().and_then(|r| {
        r.duplicate(rights::BASIC | rights::OPEN_PROCESS | rights::NET_ADMIN | rights::SECRETS)
            .ok()
    }) {
        cmd = cmd.handle(r);
    }
    // And manage services (`initctl` tests), served by the loop below while it runs.
    if let Some(c) = mgr.as_ref().and_then(|m| m.capability(0).ok()) {
        cmd = cmd.handle(c);
    }
    let verdict = match dev
        .lend(cmd)
        .spawn()
        .and_then(|p| wait_serving(&p, &mut mgr))
    {
        Ok(0) => None,
        Ok(code) => Some(code),
        Err(e) => {
            println!("init: cannot run /bin/tests: {:?}", e);
            Some(-1)
        }
    };
    match verdict {
        None => println!(
            "VIBEOS-TEST: PASS (userspace suite) in {} ms",
            t0.elapsed().as_millis()
        ),
        Some(code) => println!("VIBEOS-TEST: FAIL (userspace suite exited with {})", code),
    }
    poweroff(root)
}

/// Waits for `p` to exit while serving service control.
fn wait_serving(p: &Process, mgr: &mut Option<Manager>) -> vibe_rt::Result<i64> {
    let Some(m) = mgr.as_mut() else {
        return p.wait();
    };
    let mut items = Vec::new();
    loop {
        items.clear();
        items.push(wait_item(p, signals::TERMINATED));
        m.wait_items(&mut items);
        match handle::wait_many(&mut items, m.deadline()) {
            Ok(_) | Err(vibe_rt::Error::TIMED_OUT) => {}
            Err(e) => {
                println!("init: wait failed ({:?})", e);
                m.repair();
                vibe_rt::time::sleep(Duration::from_millis(100));
            }
        }
        if let Some(code) = p.try_wait()? {
            return Ok(code);
        }
        m.service();
    }
}

/// The graphical session to run, with its arguments.
fn pick_session<'a>(args: &[&'a str]) -> Option<(&'static str, Vec<&'a str>)> {
    for s in SESSIONS {
        if let Some(v) = value(args, s.flag) {
            let a = v.split(',').filter(|x| !x.is_empty()).collect();
            return Some((s.program, a));
        }
    }
    if value(args, "nogui").is_some() || value(args, "gfxdemo").is_some() {
        return None;
    }
    DEFAULT_SESSION.map(|p| (p, Vec::new()))
}

struct Running {
    program: &'static str,
    args: Vec<alloc::string::String>,
    proc: Option<Process>,
    restarts: Vec<Instant>,
}

impl Running {
    fn start(&mut self, dev: &Devices, mgr: &Option<Manager>) {
        let mut cmd = Command::new(self.program).args(self.args.iter().map(|s| s.as_str()));
        cmd = dev.lend(cmd);
        if let Some(r) = dev
            .root
            .as_ref()
            .and_then(|r| r.duplicate(rights::SAME).ok())
        {
            cmd = cmd.handle(r);
        }
        // Service control, which the session may hand on (the launcher, to `services` apps).
        if let Some(c) = mgr
            .as_ref()
            .and_then(|m| m.capability(rights::DUPLICATE).ok())
        {
            cmd = cmd.handle(c);
        }
        match cmd.spawn() {
            Ok(p) => self.proc = Some(p),
            Err(e) => {
                println!("init: cannot start {}: {:?}", self.program, e);
                self.proc = None;
            }
        }
    }

    /// Called when the session exited: restarts it if it failed (non-zero exit, killed,
    /// faulted) unless it keeps dying.
    fn exited(&mut self, dev: &Devices, mgr: &Option<Manager>) {
        let code = self
            .proc
            .take()
            .and_then(|p| p.try_wait().ok().flatten())
            .unwrap_or(0);
        if code == 0 {
            println!("init: {} finished", self.program);
            return;
        }
        let now = Instant::now();
        self.restarts.retain(|t| now - *t < RESTART_WINDOW);
        if self.restarts.len() as u32 >= MAX_RESTARTS {
            println!(
                "init: {} exited with {} ({} restarts in {} s), giving up",
                self.program,
                code,
                MAX_RESTARTS,
                RESTART_WINDOW.as_secs()
            );
            return;
        }
        println!("init: {} exited with {}, restarting", self.program, code);
        self.restarts.push(now);
        self.start(dev, mgr);
    }
}

fn main() {
    let args: Vec<&str> = process::args().collect();
    let console = process::take_startup_handle_of_type(obj::CONSOLE);
    let dev = Devices {
        display: process::take_startup_handle_of_type(obj::DISPLAY),
        input: process::take_startup_handle_of_type(obj::INPUT_QUEUE),
        root: process::take_startup_handle_of_type(obj::RESOURCE),
    };
    let root = &dev.root;
    println!(
        "init: pid {}, {} args, console {}, display {}, input {}",
        process::pid(),
        args.len(),
        yes(console.is_some()),
        yes(dev.display.is_some()),
        yes(dev.input.is_some())
    );

    if let Some(filter) = value(&args, "utest") {
        run_tests(root, &dev, filter, sshd_manager(&args));
    }
    apply_net_conf(&args, root);
    if let Some(prog) = value(&args, "run").filter(|p| !p.is_empty()) {
        match dev.lend(Command::new(prog)).spawn().and_then(|p| p.wait()) {
            Ok(code) => println!("init: {} exited with {}", prog, code),
            Err(e) => println!("init: cannot run {}: {:?}", prog, e),
        }
        poweroff(root);
    }

    let mut session = pick_session(&args)
        .filter(|_| dev.display.is_some())
        .map(|(program, a)| Running {
            program,
            // The flag's values, then the kernel command line (boot options).
            args: a
                .iter()
                .chain(args.iter().skip(1))
                .map(|s| alloc::string::String::from(*s))
                .collect(),
            proc: None,
            restarts: Vec::new(),
        });
    let mut sshd = sshd_manager(&args);
    if let Some(s) = session.as_mut() {
        s.start(&dev, &sshd);
    }
    // After the desktop: sshd if it may have something to do (see the module docs).
    if let Some(m) = sshd.as_mut()
        && (value(&args, "sshd").is_some() || vibe_rt::fs::exists("/data/etc/sshd.conf"))
    {
        m.start();
    }

    let shell = match console {
        Some(c) if vibe_rt::fs::stat("/bin/sh").is_ok() => {
            let out = c.duplicate(rights::SAME);
            let mut cmd = Command::new("/bin/sh").handle(c);
            if let Ok(o) = out {
                cmd = cmd.handle(o);
            }
            // Power off and opening processes, never the secret store (what the shell runs
            // could otherwise reach it).
            if let Some(r) = root
                .as_ref()
                .and_then(|r| r.duplicate(CONSOLE_ROOT_RIGHTS).ok())
            {
                cmd = cmd.handle(r);
            }
            cmd.spawn().ok()
        }
        _ => None,
    };
    if shell.is_none() && session.as_ref().is_none_or(|s| s.proc.is_none()) {
        println!("init: nothing to run; idle");
    }
    // Reap: the shell ending powers off; a session ending is restarted; sshd is served.
    let mut items = Vec::new();
    loop {
        items.clear();
        if let Some(sh) = &shell {
            items.push(wait_item(sh, signals::TERMINATED));
        }
        if let Some(p) = session.as_ref().and_then(|s| s.proc.as_ref()) {
            items.push(wait_item(p, signals::TERMINATED));
        }
        if let Some(m) = &sshd {
            m.wait_items(&mut items);
        }
        if items.is_empty() {
            vibe_rt::time::sleep(Duration::from_secs(3600));
            continue;
        }
        let deadline = sshd.as_ref().and_then(|m| m.deadline());
        match handle::wait_many(&mut items, deadline) {
            Ok(_) | Err(vibe_rt::Error::TIMED_OUT) => {}
            Err(e) => {
                // A handle that cannot be waited on would make this loop spin: find it and
                // stop watching it (each is checked alone, without blocking).
                let now = Some(Instant::from_nanos(0));
                let bad = |p: &Process| {
                    let mut it = [wait_item(p, signals::TERMINATED)];
                    !matches!(
                        handle::wait_many(&mut it, now),
                        Ok(_) | Err(vibe_rt::Error::TIMED_OUT)
                    )
                };
                println!("init: wait failed ({:?})", e);
                if let Some(m) = sshd.as_mut() {
                    m.repair();
                }
                if let Some(s) = session.as_mut()
                    && s.proc.as_ref().is_some_and(bad)
                {
                    s.proc = None;
                }
                if shell.as_ref().is_some_and(bad) {
                    println!("init: lost the shell, powering off");
                    poweroff(root);
                }
                // Whatever it was, never retry faster than this.
                vibe_rt::time::sleep(Duration::from_millis(100));
                continue;
            }
        }
        if let Some(sh) = &shell
            && items[0].observed & signals::TERMINATED != 0
        {
            let code = sh.try_wait().ok().flatten().unwrap_or(0);
            println!("init: shell exited with {}, powering off", code);
            poweroff(root);
        }
        if let Some(s) = session.as_mut()
            && let Some(p) = &s.proc
            && items
                .iter()
                .any(|it| it.handle == p.raw() && it.observed & signals::TERMINATED != 0)
        {
            s.exited(&dev, &sshd);
        }
        if let Some(m) = sshd.as_mut() {
            m.service();
        }
    }
}

fn yes(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}
