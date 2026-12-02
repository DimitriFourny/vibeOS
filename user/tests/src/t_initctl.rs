//! Service control (`vibe_rt::initctl`): the manager init runs, driven here in-process with
//! fake servers (`tests child:fakesshd MODE`) for the hostile cases, and init's own instance
//! (the capability init gave this suite) against the real `/bin/sshd`.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_rt::abi::{obj, rights};
use vibe_rt::channel::Channel;
use vibe_rt::handle::wait_many;
use vibe_rt::initctl::manager::{self, Manager, Program};
use vibe_rt::initctl::{self, CONNECT_MAGIC, Client, Phase, Report, SshdState, reason};
use vibe_rt::net::TcpStream;
use vibe_rt::process::{self, Command};
use vibe_rt::session::Session;
use vibe_rt::sync::Mutex;
use vibe_rt::time::{Duration, Instant, sleep};
use vibe_rt::vmo::Vmo;
use vibe_rt::{Error, Handle, fs, println, random, sysinfo};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[
    Test {
        name: "initctl::capability_is_not_inherited",
        f: capability_is_not_inherited,
    },
    Test {
        name: "initctl::two_clients_same_snapshots",
        f: two_clients_same_snapshots,
    },
    Test {
        name: "initctl::flooding_status_is_cut_off",
        f: flooding_status_is_cut_off,
    },
    Test {
        name: "initctl::garbled_status_is_cut_off",
        f: garbled_status_is_cut_off,
    },
    Test {
        name: "initctl::start_that_hangs_settles",
        f: start_that_hangs_settles,
    },
    Test {
        name: "initctl::reload_during_stop_starts_once",
        f: reload_during_stop_starts_once,
    },
    Test {
        name: "initctl::stalled_client_is_dropped",
        f: stalled_client_is_dropped,
    },
    Test {
        name: "initctl::idle_client_gets_latest_state",
        f: idle_client_gets_latest_state,
    },
    Test {
        name: "initctl::reload_flood_is_folded",
        f: reload_flood_is_folded,
    },
    Test {
        name: "initctl::refusals_and_crashes",
        f: refusals_and_crashes,
    },
    Test {
        name: "initctl::bad_clients",
        f: bad_clients,
    },
    Test {
        name: "initctl::init_survives_malformed_control",
        f: init_survives_malformed_control,
    },
    Test {
        name: "initctl::init_runs_sshd",
        f: init_runs_sshd,
    },
];

/// The capability init gave this suite (taken once).
static CAP: Mutex<Option<Option<Handle>>> = Mutex::new(None);

fn with_cap<R>(f: impl FnOnce(Option<&Handle>) -> R) -> R {
    let mut g = CAP.lock();
    if g.is_none() {
        *g = Some(initctl::take_startup());
    }
    f(g.as_ref().unwrap().as_ref())
}

fn fake(mode: &[&str]) -> Program {
    let mut args = vec![String::from("child:fakesshd")];
    args.extend(mode.iter().map(|s| String::from(*s)));
    Program {
        path: "/bin/tests".into(),
        args,
        boot: None,
    }
}

/// Runs the manager's loop (as init does) until `done`; returns the number of wake-ups.
fn pump(m: &mut Manager, limit: Duration, mut done: impl FnMut(&Manager) -> bool) -> usize {
    let end = Instant::after(limit);
    let mut items = Vec::new();
    let mut turns = 0;
    while !done(m) {
        check!(Instant::now() < end, "timed out in state {:?}", m.state());
        items.clear();
        m.wait_items(&mut items);
        let d = m.deadline().map_or(end, |x| x.min(end));
        if let Err(e) = wait_many(&mut items, Some(d))
            && e != Error::TIMED_OUT
        {
            m.repair();
        }
        m.service();
        turns += 1;
    }
    turns
}

/// Runs the manager's loop for `d` (no condition); returns the number of wake-ups.
fn pump_for(m: &mut Manager, d: Duration) -> usize {
    let end = Instant::after(d);
    let mut items = Vec::new();
    let mut turns = 0;
    while Instant::now() < end {
        items.clear();
        m.wait_items(&mut items);
        let d = m.deadline().map_or(end, |x| x.min(end));
        if let Err(e) = wait_many(&mut items, Some(d))
            && e != Error::TIMED_OUT
        {
            m.repair();
        }
        m.service();
        turns += 1;
    }
    turns
}

/// The fake servers (`tests child:fakesshd MODE ... --report`).
pub fn fake_sshd(args: &[&str]) -> i32 {
    let block = || -> ! {
        loop {
            sleep(Duration::from_secs(3600));
        }
    };
    let reporter = initctl::Reporter::from_startup;
    match args.first().copied().unwrap_or("") {
        "ready" => {
            let port = args.get(1).and_then(|p| p.parse().ok()).unwrap_or(2222);
            if let Some(mut r) = reporter() {
                r.host_key(&[0x42; 32]);
                r.ready(port);
            }
            block()
        }
        "slow" => {
            sleep(Duration::from_millis(300));
            if let Some(mut r) = reporter() {
                r.ready(2222);
            }
            block()
        }
        "flood" => {
            // Valid reports, as fast as init takes them, forever (paced by the queue: a
            // write waits for room), until init closes the channel.
            if let Some(h) = process::take_startup_handle(0) {
                let ch = Channel::from_handle(h);
                let _ = ch.write_blocking(&Report::Ready(2222).encode(), &mut Vec::new());
                let mut i = 0u16;
                while ch
                    .write_blocking(&Report::Conns(i % 5).encode(), &mut Vec::new())
                    .is_ok()
                {
                    i = i.wrapping_add(1);
                }
                block()
            }
            2
        }
        "garble" => {
            // Malformed reports forever, 20 a second: under the flood budget, so only the
            // malformed-report cut-off can close the channel.
            if let Some(h) = process::take_startup_handle(0) {
                let ch = Channel::from_handle(h);
                let bad: [&[u8]; 6] = [
                    b"listening on port 22\n",
                    &[1, 0, 0, 0, 0, 0, 0, 0],
                    &[2, 200, 0, 0, 0, 0, 0, 0],
                    &[3, 0, 0, 0, 0xff, 0xff, 0, 0],
                    &[9; 8],
                    &[1, 0, 0, 0, 22, 0, 0, 0, 0],
                ];
                'out: loop {
                    for b in bad {
                        if ch.write_blocking(b, &mut Vec::new()).is_err() {
                            break 'out;
                        }
                        sleep(Duration::from_millis(50));
                    }
                }
                block()
            }
            2
        }
        // Takes the status channel and never reports.
        "silent" => {
            let _r = reporter();
            block()
        }
        // Ignores `--report`: handle 0 stays open in its table, untouched.
        "ignore" => block(),
        // Off (exit 0) when the file named exists, else listening.
        "toggle" => {
            if args.get(1).is_some_and(|f| fs::exists(f)) {
                return 0;
            }
            if let Some(mut r) = reporter() {
                r.ready(2222);
            }
            block()
        }
        "fail" => {
            let why: u8 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(0);
            let arg: u32 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
            let code: i32 = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(3);
            if let Some(mut r) = reporter() {
                r.failed(why, arg);
            }
            code
        }
        "exit" => args.get(1).and_then(|v| v.parse().ok()).unwrap_or(0),
        // A program that must not find a capability (also run from shells by the e2e).
        "nocap" => {
            let found =
                initctl::take_startup().is_some() || initctl::take_startup_for_launcher().is_some();
            // On the output stream (a terminal, an ssh session), else the console; taken after
            // the search so the search sees the streams as they were passed.
            let mut io = vibe_rt::cli::Io::take();
            let _ = core::fmt::Write::write_fmt(
                &mut io.out,
                format_args!("nocap: {}\n", if found { "FOUND" } else { "none" }),
            );
            io.out.flush();
            found as i32
        }
        "hascap" => initctl::take_startup().is_some() as i32 * 7,
        _ => 2,
    }
}

/// Whether init dropped this client (its queue drained).
fn closed(c: &Client) -> bool {
    for _ in 0..4 {
        match c.latest() {
            Err(Error::PEER_CLOSED) => return true,
            Ok(Some(_)) => continue,
            _ => return false,
        }
    }
    false
}

/// Nothing hands the capability on by accident: a child without it, a child started in a
/// terminal session (streams and tty channel carry READ), a child given a readable channel;
/// a holder cannot read the connector nor duplicate the handle.
fn capability_is_not_inherited() {
    let run = |hs: Vec<Handle>| {
        crate::child("fakesshd", &["nocap"], hs, None)
            .wait()
            .unwrap()
    };
    check_eq!(run(Vec::new()), 0);
    let (a, _b) = Channel::create().unwrap();
    check_eq!(run(vec![a.into_handle()]), 0);
    let mut s = Session::spawn(
        Command::new("/bin/tests").args(["child:fakesshd", "nocap"]),
        Some(vibe_rt::tty::WinSize {
            cols: 80,
            rows: 24,
            width_px: 0,
            height_px: 0,
        }),
    )
    .unwrap();
    let end = Instant::after(Duration::from_secs(10));
    let code = loop {
        if let Some(c) = s.try_status() {
            break c;
        }
        check!(Instant::now() < end);
        let _ = s.read_output(4096, |_| {});
        sleep(Duration::from_millis(5));
    };
    check_eq!(code, 0);
    // With a manager's capability: found, and it is write-only.
    let m = Manager::new(fake(&["exit", "0"])).unwrap();
    let cap = m.capability(0).unwrap();
    let info = cap.info().unwrap();
    check_eq!(info.obj_type, obj::CHANNEL);
    check_eq!(info.rights, initctl::CAP_RIGHTS);
    check!(cap.duplicate(rights::SAME).is_err());
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    let as_chan = Channel::from_handle(cap);
    let r = as_chan.read(&mut buf, &mut hs);
    check!(
        r.is_err() && r != Err(Error::SHOULD_WAIT),
        "a capability holder read the connector: {r:?}"
    );
    let cap = as_chan.into_handle();
    check_eq!(
        crate::child("fakesshd", &["hascap"], vec![cap], None)
            .wait()
            .unwrap(),
        7
    );
    // A launcher's capability may be duplicated, an app's may not.
    let l = m.capability(rights::DUPLICATE).unwrap();
    check!(initctl::duplicate_for_app(&l).is_ok());
    // init gave this suite one (utest boots).
    with_cap(|c| check!(c.is_some(), "init gave the test suite no capability"));
}

fn two_clients_same_snapshots() {
    let mut m = Manager::new(fake(&["ready", "2201"])).unwrap();
    let cap = m.capability(0).unwrap();
    let a = Client::connect(&cap).unwrap();
    let b = Client::connect(&cap).unwrap();
    let mut seen_a = None;
    let mut seen_b = None;
    pump(&mut m, Duration::from_secs(5), |m| m.clients() == 2);
    m.start();
    pump(&mut m, Duration::from_secs(10), |m| {
        m.state().phase == Phase::Running
    });
    check_eq!(m.state().port, 2201);
    // The host key reported with Ready reaches the snapshot.
    check_eq!(m.state().host_key, Some([0x42; 32]));
    pump(&mut m, Duration::from_secs(5), |m| {
        if let Ok(Some(s)) = a.latest() {
            seen_a = Some(s);
        }
        if let Ok(Some(s)) = b.latest() {
            seen_b = Some(s);
        }
        seen_a.is_some_and(|s| s.seq == m.state().seq)
            && seen_b.is_some_and(|s| s.seq == m.state().seq)
    });
    check_eq!(seen_a, seen_b);
    check_eq!(seen_a.unwrap().phase, Phase::Running);
    // A reload from one: both see it stop and run again.
    b.reload_sshd().unwrap();
    let mut phases = Vec::new();
    pump(&mut m, Duration::from_secs(10), |m| {
        if let Ok(Some(s)) = a.latest() {
            phases.push(s.phase);
            seen_a = Some(s);
        }
        m.starts() == 2
            && m.state().phase == Phase::Running
            && seen_a.is_some_and(|s| s.seq == m.state().seq)
    });
    check!(phases.contains(&Phase::Running), "{phases:?}");
    check_eq!(
        b.next(Some(Instant::after(Duration::from_secs(1))))
            .unwrap()
            .seq,
        m.state().seq
    );
    m.shutdown();
}

/// A server that floods its status channel forever: cut off after the budget (the channel
/// closed, one log line), init's loop does a bounded number of turns, the clients stay
/// connected, and the state stops changing.
fn flooding_status_is_cut_off() {
    let mut m = Manager::new(fake(&["flood"])).unwrap();
    let cap = m.capability(0).unwrap();
    let a = Client::connect(&cap).unwrap();
    m.start();
    let turns = pump(&mut m, Duration::from_secs(10), |m| !m.status_open());
    check_eq!(m.state().phase, Phase::Running);
    check!(turns < 1000, "{turns} turns for a flood");
    check_eq!(m.clients(), 1);
    let s = a
        .next(Some(Instant::after(Duration::from_secs(2))))
        .unwrap();
    check!(s.conns < 5);
    // The flooder still runs (its writes now fail): no more state changes.
    let seq = m.state().seq;
    pump_for(&mut m, Duration::from_millis(300));
    check_eq!(m.state().seq, seq);
    check!(m.pid().is_some());
    m.shutdown();
}

/// Malformed reports forever: closed after a few, running without a port, nothing taken.
fn garbled_status_is_cut_off() {
    let mut m = Manager::new(fake(&["garble"])).unwrap();
    m.start();
    pump(&mut m, Duration::from_secs(10), |m| !m.status_open());
    let s = *m.state();
    check_eq!(s.phase, Phase::Running);
    check_eq!((s.port, s.conns, s.reason), (0, 0, reason::NONE));
    let seq = s.seq;
    pump_for(&mut m, Duration::from_millis(200));
    check_eq!(m.state().seq, seq);
    m.shutdown();
}

/// A start that never reports (status taken and silent, or `--report` ignored with the
/// handle left open): counted as started after the limit, and a reload asked meanwhile then
/// stops it and starts again, once.
fn start_that_hangs_settles() {
    for mode in ["silent", "ignore"] {
        let mut m = Manager::new(fake(&[mode])).unwrap();
        m.set_limits(Duration::from_millis(300), manager::CLIENT_STALL);
        let c = Client::connect(&m.capability(0).unwrap()).unwrap();
        m.start();
        pump(&mut m, Duration::from_secs(5), |m| m.clients() == 1);
        check_eq!(m.state().phase, Phase::Starting);
        c.reload_sshd().unwrap();
        c.reload_sshd().unwrap();
        pump_for(&mut m, Duration::from_millis(100));
        check_eq!(m.starts(), 1);
        // After the limit: settled, stopped, started again (and that one hangs too).
        pump(&mut m, Duration::from_secs(5), |m| m.starts() == 2);
        pump(&mut m, Duration::from_secs(5), |m| {
            m.state().phase == Phase::Running
        });
        check_eq!(m.state().port, 0);
        pump_for(&mut m, Duration::from_millis(400));
        check!(m.starts() == 2, "{mode}: {} starts", m.starts());
        m.shutdown();
    }
}

/// Reloads during a stop: one start follows the stop, not two; also when the settings now
/// say off (the new run exits 0).
fn reload_during_stop_starts_once() {
    let mut m = Manager::new(fake(&["ready", "2201"])).unwrap();
    let c = Client::connect(&m.capability(0).unwrap()).unwrap();
    m.start();
    pump(&mut m, Duration::from_secs(5), |m| {
        m.state().phase == Phase::Running
    });
    c.reload_sshd().unwrap();
    pump(&mut m, Duration::from_secs(5), |m| {
        m.state().phase == Phase::Stopping
    });
    c.reload_sshd().unwrap();
    c.reload_sshd().unwrap();
    pump(&mut m, Duration::from_secs(5), |m| {
        m.starts() == 2 && m.state().phase == Phase::Running
    });
    pump_for(&mut m, Duration::from_millis(300));
    check_eq!(m.starts(), 2);
    m.shutdown();
    if !fs::exists("/data") {
        println!("  conf-says-off case skipped: no /data");
        return;
    }
    let flag = "/data/initctl-toggle-off";
    let _ = fs::remove_file(flag);
    let mut m = Manager::new(fake(&["toggle", flag])).unwrap();
    let c = Client::connect(&m.capability(0).unwrap()).unwrap();
    m.start();
    pump(&mut m, Duration::from_secs(5), |m| {
        m.state().phase == Phase::Running
    });
    fs::write(flag, b"off").unwrap();
    c.reload_sshd().unwrap();
    pump(&mut m, Duration::from_secs(5), |m| {
        m.state().phase == Phase::Stopping
    });
    c.reload_sshd().unwrap();
    pump(&mut m, Duration::from_secs(5), |m| {
        m.starts() == 2 && m.state().phase == Phase::Off
    });
    pump_for(&mut m, Duration::from_millis(300));
    check_eq!((m.starts(), m.state().phase), (2, Phase::Off));
    let _ = fs::remove_file(flag);
}

/// A client whose queue stays full past the stall limit is dropped; the others are not.
fn stalled_client_is_dropped() {
    let mut m = Manager::new(fake(&["exit", "0"])).unwrap();
    m.set_limits(manager::START_LIMIT, Duration::from_millis(300));
    let cap = m.capability(0).unwrap();
    let idle = Client::connect(&cap).unwrap();
    let driver = Client::connect(&cap).unwrap();
    pump(&mut m, Duration::from_secs(5), |m| m.clients() == 2);
    // More changes than a queue holds (64), the driver reading, the idle one not.
    let seq0 = m.state().seq;
    while m.state().seq.wrapping_sub(seq0) < 100 {
        let starts = m.starts();
        driver.reload_sshd().unwrap();
        pump(&mut m, Duration::from_secs(5), |m| {
            m.starts() > starts && m.state().phase == Phase::Off
        });
        let _ = driver.latest();
    }
    pump(&mut m, Duration::from_secs(5), |m| m.clients() == 1);
    check!(closed(&idle));
    check!(driver.latest().is_ok());
}

/// A client that does not read while the state changes ~1000 times stays connected and,
/// when it reads, ends up with the newest state (no backlog of every change).
fn idle_client_gets_latest_state() {
    let mut m = Manager::new(fake(&["exit", "0"])).unwrap();
    let cap = m.capability(0).unwrap();
    let idle = Client::connect(&cap).unwrap();
    let driver = Client::connect(&cap).unwrap();
    pump(&mut m, Duration::from_secs(5), |m| m.clients() == 2);
    let seq0 = m.state().seq;
    let t0 = Instant::now();
    // ~1000 changes; bounded in time below init's stall limit (slow under TCG).
    while m.state().seq.wrapping_sub(seq0) < 1000 && t0.elapsed() < Duration::from_secs(20) {
        let starts = m.starts();
        driver.reload_sshd().unwrap();
        let _ = driver.latest();
        pump(&mut m, Duration::from_secs(5), |m| {
            m.starts() > starts && m.state().phase == Phase::Off
        });
        let _ = driver.latest();
    }
    let changes = m.state().seq.wrapping_sub(seq0);
    check!(changes >= 200, "only {changes} changes in 20 s");
    check_eq!(m.clients(), 2);
    // Now read: drain, let init deliver the newest, drain again.
    let mut last: Option<SshdState> = None;
    pump(&mut m, Duration::from_secs(5), |m| {
        if let Ok(Some(s)) = idle.latest() {
            last = Some(s);
        }
        last.is_some_and(|s| s.seq == m.state().seq)
    });
    check_eq!(last.unwrap(), *m.state());
    println!("  {} changes while idle", m.state().seq - seq0);
}

fn reload_flood_is_folded() {
    let mut m = Manager::new(fake(&["slow"])).unwrap();
    let cap = m.capability(0).unwrap();
    let c = Client::connect(&cap).unwrap();
    m.start();
    pump(&mut m, Duration::from_secs(5), |m| m.clients() == 1);
    // 50 reloads while it is starting: one more start once it has settled.
    for _ in 0..50 {
        c.reload_sshd().unwrap();
    }
    pump(&mut m, Duration::from_secs(10), |m| {
        m.starts() == 2 && m.state().phase == Phase::Running
    });
    pump_for(&mut m, Duration::from_millis(300));
    check_eq!(m.starts(), 2);
    m.shutdown();
}

fn refusals_and_crashes() {
    // Refusal with a reason: Failed, not restarted.
    let mut m = Manager::new(fake(&["fail", "8", "2299", "3"])).unwrap();
    m.start();
    pump(&mut m, Duration::from_secs(10), |m| {
        m.state().phase == Phase::Failed
    });
    let s = *m.state();
    check_eq!(
        (s.reason, s.reason_arg, s.exit_code),
        (reason::PORT_IN_USE, 2299, 3)
    );
    // Out-of-range report: dropped, the exit code alone.
    let mut m = Manager::new(fake(&["fail", "4", "77", "3"])).unwrap();
    m.start();
    pump(&mut m, Duration::from_secs(10), |m| {
        m.state().phase == Phase::Failed
    });
    check_eq!(m.state().reason, reason::NONE);
    // Exit 0: off.
    let mut m = Manager::new(fake(&["exit", "0"])).unwrap();
    m.start();
    pump(&mut m, Duration::from_secs(10), |m| {
        m.starts() == 1 && m.state().phase == Phase::Off
    });
    // A crash: restarting after 1 s, then again.
    let mut m = Manager::new(fake(&["exit", "7"])).unwrap();
    m.start();
    pump(&mut m, Duration::from_secs(10), |m| {
        m.state().phase == Phase::Restarting
    });
    check_eq!((m.state().exit_code, m.state().retry_secs), (7, 1));
    pump(&mut m, Duration::from_secs(10), |m| m.starts() == 2);
    let c = Client::connect(&m.capability(0).unwrap()).unwrap();
    // A reload resets the backoff and starts at once.
    pump(&mut m, Duration::from_secs(10), |m| {
        m.state().phase == Phase::Restarting && m.state().retry_secs == 2
    });
    c.reload_sshd().unwrap();
    pump(&mut m, Duration::from_secs(10), |m| m.starts() == 3);
    m.shutdown();
    // Decoding is strict on both sides.
    check_eq!(Report::decode(b"ready 22"), None);
    check_eq!(SshdState::decode(&[0; 10]), None);
}

/// Malformed clients are dropped for their own behaviour only; the manager keeps serving.
fn bad_clients() {
    let mut m = Manager::new(fake(&["exit", "0"])).unwrap();
    let cap = m.capability(0).unwrap();
    let good = Client::connect(&cap).unwrap();
    let bad = Client::connect(&cap).unwrap();
    pump(&mut m, Duration::from_secs(5), |m| m.clients() == 2);
    // Oversized messages and handles: strikes, then dropped.
    let big = vec![0u8; vibe_rt::abi::limits::MSG_BYTES_MAX];
    for i in 0..manager::CLIENT_STRIKES {
        if i % 2 == 0 {
            let _ = bad.channel().write(&big, &mut Vec::new());
        } else {
            let v = Vmo::create(4096).unwrap();
            let _ = bad
                .channel()
                .write(&[initctl::RELOAD_SSHD], &mut vec![v.into_handle()]);
        }
    }
    // Unknown operations are ignored, not strikes.
    let _ = good.channel().write(&[200], &mut Vec::new());
    pump(&mut m, Duration::from_secs(5), |m| m.clients() == 1);
    check!(closed(&bad));
    // Connector garbage: bad magic, no handle, two handles, a non-channel, a read-only end.
    let w = |data: &[u8], hs: Vec<Handle>| {
        let mut hs = hs;
        let raw: Vec<u32> = hs.iter().map(|h| h.raw()).collect();
        if vibe_rt::sys::channel_write(cap.raw(), data, &raw).is_ok() {
            for h in hs.drain(..) {
                let _ = h.into_raw();
            }
        }
    };
    let pair = || Channel::create().unwrap();
    let (p1, q1) = pair();
    w(b"XXXX", vec![q1.into_handle()]);
    w(CONNECT_MAGIC, Vec::new());
    let (p2, q2) = pair();
    let (_p3, q3) = pair();
    w(CONNECT_MAGIC, vec![q2.into_handle(), q3.into_handle()]);
    w(
        CONNECT_MAGIC,
        vec![Vmo::create(4096).unwrap().into_handle()],
    );
    let (p4, q4) = pair();
    w(
        CONNECT_MAGIC,
        vec![
            q4.into_handle()
                .duplicate(rights::TRANSFER | rights::WRITE)
                .unwrap(),
        ],
    );
    pump_for(&mut m, Duration::from_millis(300));
    check_eq!(m.clients(), 1);
    for p in [&p1, &p2, &p4] {
        check_eq!(
            p.read(&mut Vec::new(), &mut Vec::new()).err(),
            Some(Error::PEER_CLOSED)
        );
    }
    // Full: a ninth client is refused.
    let mut more = Vec::new();
    for _ in 0..manager::MAX_CLIENTS {
        more.push(Client::connect(&cap).unwrap());
    }
    pump_for(&mut m, Duration::from_millis(300));
    check_eq!(m.clients(), manager::MAX_CLIENTS);
    let refused = more.iter().filter(|c| closed(c)).count();
    check_eq!(refused, 1);
    // The good client still gets snapshots.
    good.reload_sshd().unwrap();
    pump(&mut m, Duration::from_secs(5), |m| {
        m.starts() == 1 && m.state().phase == Phase::Off
    });
    check!(
        good.next(Some(Instant::after(Duration::from_secs(2))))
            .is_ok()
    );
}

/// Through init's own capability: garbage on the connector and on a client channel, then a
/// fresh client still gets a snapshot (init alive and serving).
fn init_survives_malformed_control() {
    with_cap(|cap| {
        let Some(cap) = cap else {
            println!("  skipped: no capability");
            return;
        };
        let raw = |data: &[u8], h: Option<Handle>| {
            let hs: Vec<u32> = h.iter().map(|h| h.raw()).collect();
            if vibe_rt::sys::channel_write(cap.raw(), data, &hs).is_ok() {
                let _ = h.map(Handle::into_raw);
            }
        };
        raw(&vec![0x41; vibe_rt::abi::limits::MSG_BYTES_MAX], None);
        raw(b"VSC1", Some(Vmo::create(4096).unwrap().into_handle()));
        raw(b"VSC", None);
        let c = Client::connect(cap).unwrap();
        check!(c.next(Some(Instant::after(Duration::from_secs(5)))).is_ok());
        let big = vec![0u8; vibe_rt::abi::limits::MSG_BYTES_MAX];
        for _ in 0..20 {
            let _ = c.channel().write(&big, &mut Vec::new());
        }
        let fresh = Client::connect(cap).unwrap();
        let s = fresh.next(Some(Instant::after(Duration::from_secs(5))));
        check!(s.is_ok(), "init stopped answering: {:?}", s.err());
    });
}

const PORT_A: u16 = 2231;
const HOST_PUB: &str = "/data/etc/ssh/host_ed25519_key.pub";
const PORT_B: u16 = 2232;

fn accepts(port: u16) -> bool {
    TcpStream::connect_deadline(
        ("127.0.0.1", port),
        Some(Instant::after(Duration::from_secs(2))),
    )
    .is_ok()
}

/// init's sshd processes (children of init, our parent, named `sshd`).
fn init_sshds() -> usize {
    let Ok(ps) = sysinfo::processes() else {
        return 0;
    };
    let me = process::pid();
    let init = ps.iter().find(|p| p.pid == me).map_or(1, |p| p.parent);
    ps.iter()
        .filter(|p| {
            p.parent == init
                && sysinfo::name_str(&p.name) == "sshd"
                && p.state != vibe_rt::abi::state::EXITED
        })
        .count()
}

/// Waits (blocking on the channel, no polling) for a snapshot satisfying `ok`.
fn wait_state(c: &Client, ok: impl Fn(&SshdState) -> bool) -> SshdState {
    let end = Instant::after(Duration::from_secs(20));
    loop {
        match c.next(Some(end)) {
            Ok(s) if ok(&s) => return s,
            Ok(_) => {}
            Err(e) => crate::fail(file!(), line!(), format_args!("no such state: {e:?}")),
        }
    }
}

/// init's own manager and the real sshd: on → the port accepts; port change; off → refused
/// and the process gone. The settings files are restored afterwards.
fn init_runs_sshd() {
    if !random::available() {
        println!("  skipped: no entropy source (sshd refuses to start)");
        return;
    }
    if !fs::exists("/data") {
        println!("  skipped: no /data");
        return;
    }
    with_cap(|cap| {
        let Some(cap) = cap else {
            println!("  skipped: no capability");
            return;
        };
        let saved = fs::read(vibe_ssh::conf::PATH).ok();
        let c = Client::connect(cap).unwrap();
        let first = c
            .next(Some(Instant::after(Duration::from_secs(5))))
            .unwrap();
        check!(!first.boot.present, "a test boot has no sshd= argument");
        let write = |text: &str| fs::write_atomic(vibe_ssh::conf::PATH, text.as_bytes()).unwrap();
        write(&alloc::format!(
            "# initctl test\nenabled = yes\nport = {PORT_A}\nalive_count = 2\n"
        ));
        c.reload_sshd().unwrap();
        let s = wait_state(&c, |s| s.phase == Phase::Running && s.port == PORT_A);
        check_eq!(s.conns, 0);
        check!(accepts(PORT_A));
        check_eq!(init_sshds(), 1);
        // The served key is reported, and the .pub file names it; a deleted or forged .pub
        // is rewritten at the next start.
        let pub_key = || {
            fs::read_to_string(HOST_PUB).ok().and_then(|t| {
                vibe_ssh::keys::parse_public_line(t.lines().next().unwrap_or("").trim()).ok()
            })
        };
        let served = s.host_key;
        check!(served.is_some());
        check_eq!(pub_key(), served);
        for forge in [false, true] {
            if forge {
                let other = vibe_ssh::HostKey::from_seed(&[0x77; 32]);
                let line = vibe_ssh::keys::openssh_line(other.public(), "forged") + "\n";
                fs::write(HOST_PUB, line.as_bytes()).unwrap();
            } else {
                fs::remove_file(HOST_PUB).unwrap();
            }
            c.reload_sshd().unwrap();
            let s2 = wait_state(&c, |s| s.phase == Phase::Running && s.port == PORT_A);
            check_eq!(s2.host_key, served);
            check_eq!(pub_key(), served);
        }
        // Port change: restarts on the new port only.
        let text = vibe_ssh::conf::edit(
            &fs::read_to_string(vibe_ssh::conf::PATH).unwrap(),
            vibe_ssh::conf::Edit {
                enabled: None,
                port: Some(PORT_B),
            },
        )
        .unwrap();
        check!(text.contains("# initctl test") && text.contains("alive_count = 2"));
        write(&text);
        c.reload_sshd().unwrap();
        wait_state(&c, |s| s.phase == Phase::Running && s.port == PORT_B);
        check!(accepts(PORT_B));
        check!(!accepts(PORT_A));
        check_eq!(init_sshds(), 1);
        // Off: refused, gone.
        let text = vibe_ssh::conf::edit(
            &text,
            vibe_ssh::conf::Edit {
                enabled: Some(false),
                port: None,
            },
        )
        .unwrap();
        write(&text);
        c.reload_sshd().unwrap();
        wait_state(&c, |s| s.phase == Phase::Off);
        check!(!accepts(PORT_B));
        check_eq!(init_sshds(), 0);
        // A bad file: refused with the line, not restarted.
        write("enabled = yes\nport = 22\nPermitRootLogin = yes\n");
        c.reload_sshd().unwrap();
        let s = wait_state(&c, |s| s.phase == Phase::Failed);
        check_eq!(
            (s.reason, s.reason_arg, s.exit_code),
            (reason::CONF_LINE, 3, 2)
        );
        match saved {
            Some(b) => fs::write_atomic(vibe_ssh::conf::PATH, &b).unwrap(),
            None => fs::remove_file(vibe_ssh::conf::PATH).unwrap(),
        }
        c.reload_sshd().unwrap();
        let restored = wait_state(&c, |s| {
            !matches!(s.phase, Phase::Failed | Phase::Starting | Phase::Stopping)
        });
        println!("  restored: {:?}", restored.phase);
    });
}
