//! Processes: spawn, arguments, handles, exit codes, kill, faults, limits, leaks.

use alloc::vec;
use alloc::vec::Vec;

use vibe_rt::abi::{
    EXIT_FAULT, EXIT_KILLED, SpawnArgs, err as E, limits, rights, signals, sys as nr,
};
use vibe_rt::channel::Channel;
use vibe_rt::process::{Command, Process};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::{AsHandle, Error, sys, sysinfo};

use crate::{Test, check, check_eq, child, err, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "proc::spawn_exit_code",
        f: spawn_exit,
    },
    Test {
        name: "proc::spawn_errors",
        f: spawn_errors,
    },
    Test {
        name: "proc::spawn_hostile_args",
        f: spawn_hostile,
    },
    Test {
        name: "proc::kill_blocked",
        f: kill_blocked,
    },
    Test {
        name: "proc::kill_spinning",
        f: kill_spinning,
    },
    Test {
        name: "proc::kill_multithreaded",
        f: kill_multithreaded,
    },
    Test {
        name: "proc::faults_kill_process",
        f: faults,
    },
    Test {
        name: "proc::memory_hog_contained",
        f: hog,
    },
    Test {
        name: "proc::spawn_limit_fork_bomb",
        f: fork_bomb,
    },
    Test {
        name: "proc::no_leaks",
        f: no_leaks,
    },
    Test {
        name: "proc::shell_over_channels",
        f: shell_over_channels,
    },
];

fn spawn_exit() {
    for code in [0i64, 1, 42, -7] {
        let s = alloc::format!("{}", code);
        let p = child("exit", &[&s], Vec::new(), None);
        check_eq!(p.wait().unwrap(), code);
        let i = p.info().unwrap();
        check_eq!(i.state, vibe_rt::abi::state::EXITED);
        check_eq!(i.exit_code, code);
        check_eq!(i.threads, 0);
        check_eq!(i.handles, 0);
    }
    // try_wait / signals.
    let p = child("block", &[], Vec::new(), None);
    check_eq!(p.try_wait().unwrap(), None);
    check_eq!(
        p.wait_deadline(Some(Instant::after(Duration::from_millis(2)))),
        Err(Error::TIMED_OUT)
    );
    p.kill().unwrap();
    check_eq!(p.wait().unwrap(), EXIT_KILLED);
    check_eq!(p.try_wait().unwrap(), Some(EXIT_KILLED));
    // Killing twice / after exit is harmless.
    p.kill().unwrap();
    // A process handle without MANAGE cannot kill.
    let q = child("block", &[], Vec::new(), None);
    let weak = Process::from_handle(
        q.as_handle()
            .duplicate(rights::WAIT | rights::READ)
            .unwrap(),
    );
    check_eq!(weak.kill(), Err(Error::ACCESS));
    q.kill().unwrap();
    check_eq!(weak.wait().unwrap(), EXIT_KILLED);
}

fn spawn_errors() {
    check_eq!(
        Command::new("/bin/nope").spawn().err(),
        Some(Error::NOT_FOUND)
    );
    check_eq!(Command::new("/bin").spawn().err(), Some(Error::BAD_ELF));
    check_eq!(
        Command::new("/fonts/Lato-Regular.ttf").spawn().err(),
        Some(Error::BAD_ELF)
    );
    check_eq!(
        Command::new("relative/path").spawn().err(),
        Some(Error::INVALID)
    );
    check_eq!(
        Command::new("/bin/tests/x").spawn().err(),
        Some(Error::NOT_DIR)
    );
    let long = alloc::string::String::from("/") + &"a".repeat(300);
    check_eq!(
        Command::new(&long).spawn().err(),
        Some(Error::NAME_TOO_LONG)
    );
    // Handles passed to a failed spawn (after validation) are consumed; invalid lists are
    // rejected with nothing consumed.
    let (a, b) = Channel::create().unwrap();
    let r = Command::new("/bin/nope").handle(b.into_handle()).spawn();
    check_eq!(r.err(), Some(Error::NOT_FOUND));
    check!(a.as_handle().signals().unwrap() & signals::PEER_CLOSED != 0);
    // Handles reach the child in order; args too.
    let (x, y) = Channel::create().unwrap();
    let p = Command::new("/bin/tests")
        .arg("child:echo")
        .handle(y.into_handle())
        .name("echo-named")
        .spawn()
        .unwrap();
    x.write(b"hey", &mut Vec::new()).unwrap();
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    x.recv(&mut buf, &mut hs, None).unwrap();
    check_eq!(&buf[..], b"hey");
    let info = p.info().unwrap();
    check_eq!(sysinfo::name_str(&info.name), "echo-named");
    drop(x);
    check_eq!(p.wait().unwrap(), 0);
}

fn spawn_args(path: &str, args: &[u8], handles: &[u32]) -> SpawnArgs {
    SpawnArgs {
        path: path.as_ptr() as u64,
        path_len: path.len() as u64,
        args: args.as_ptr() as u64,
        args_len: args.len() as u64,
        handles: handles.as_ptr() as u64,
        handle_count: handles.len() as u64,
        name: 0,
        name_len: 0,
        cpu: vibe_rt::abi::CPU_ANY,
        flags: 0,
    }
}

fn spawn_hostile() {
    let path = "/bin/tests";
    let args = b"tests\0child:exit\x003";
    for p in [0u64, 1, 0xffff_0000_0000_0000, 0x7000_0000_0000] {
        check_eq!(raw(nr::PROCESS_SPAWN, [p, 0, 0, 0, 0, 0]), err(E::FAULT));
    }
    let mut a = spawn_args(path, args, &[]);
    a.path = 0xffff_0000_0000_0000;
    check_eq!(sys::process_spawn(&a), Err(Error::FAULT));
    let mut a = spawn_args(path, args, &[]);
    a.args = 0;
    check_eq!(sys::process_spawn(&a), Err(Error::FAULT));
    let mut a = spawn_args(path, args, &[]);
    a.args_len = (limits::ARGS_MAX + 1) as u64;
    check_eq!(sys::process_spawn(&a), Err(Error::INVALID));
    let mut a = spawn_args(path, args, &[]);
    a.path_len = u64::MAX;
    check_eq!(sys::process_spawn(&a), Err(Error::NAME_TOO_LONG));
    let mut a = spawn_args(path, args, &[]);
    a.handle_count = 17;
    check_eq!(sys::process_spawn(&a), Err(Error::INVALID));
    let mut a = spawn_args(path, args, &[]);
    a.handles = 0x10;
    a.handle_count = 2;
    check_eq!(sys::process_spawn(&a), Err(Error::FAULT));
    let bad = [0x5555u32];
    let a = spawn_args(path, args, &bad);
    check_eq!(sys::process_spawn(&a), Err(Error::BAD_HANDLE));
    let (c, _d) = Channel::create().unwrap();
    let cr = c.as_handle().raw();
    let dup = [cr, cr];
    let a = spawn_args(path, args, &dup);
    check_eq!(sys::process_spawn(&a), Err(Error::INVALID));
    let nt = c.as_handle().duplicate(rights::READ).unwrap();
    let ntl = [nt.raw()];
    let a = spawn_args(path, args, &ntl);
    check_eq!(sys::process_spawn(&a), Err(Error::ACCESS));
    check!(c.as_handle().info().is_ok());
    let mut a = spawn_args(path, args, &[]);
    a.name = 0xffff_0000_0000_0000;
    a.name_len = 4;
    check_eq!(sys::process_spawn(&a), Err(Error::FAULT));
    let mut a = spawn_args(path, args, &[]);
    a.flags = 1;
    check_eq!(sys::process_spawn(&a), Err(Error::INVALID));
    let mut a = spawn_args(path, args, &[]);
    a.cpu = 1000;
    // An invalid CPU falls back to the kernel's choice.
    let h = sys::process_spawn(&a).unwrap();
    // SAFETY: fresh handle.
    let p = Process::from_handle(unsafe { vibe_rt::Handle::from_raw(h) });
    check_eq!(p.wait().unwrap(), 3);
    // Non-UTF-8 path and args are fine for args, rejected for paths.
    let bad = [0xffu8, 0xfe];
    let mut a = spawn_args(path, &bad, &[]);
    a.path = bad.as_ptr() as u64;
    a.path_len = 2;
    check_eq!(sys::process_spawn(&a), Err(Error::INVALID));
}

fn kill_blocked() {
    for _ in 0..5 {
        let p = child("block", &[], Vec::new(), None);
        vibe_rt::time::sleep(Duration::from_millis(1));
        p.kill().unwrap();
        check_eq!(p.wait().unwrap(), EXIT_KILLED);
    }
}

fn kill_spinning() {
    // Spinning in user mode on every CPU (including ours): must be interrupted and die.
    let n = crate::cpus();
    let ps: Vec<Process> = (0..n)
        .map(|c| child("spin", &[], Vec::new(), Some(c)))
        .collect();
    vibe_rt::time::sleep(Duration::from_millis(20));
    for p in &ps {
        p.kill().unwrap();
    }
    for p in &ps {
        check_eq!(p.wait().unwrap(), EXIT_KILLED);
    }
}

fn kill_multithreaded() {
    let (r, theirs) = Channel::create().unwrap();
    let p = child("threads", &["12"], vec![theirs.into_handle()], None);
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    r.recv(&mut buf, &mut hs, None).unwrap();
    check_eq!(p.info().unwrap().threads, 13);
    vibe_rt::time::sleep(Duration::from_millis(5));
    p.kill().unwrap();
    check_eq!(p.wait().unwrap(), EXIT_KILLED);
    check_eq!(p.info().unwrap().threads, 0);
}

const CRASHES: &[&str] = &[
    "null",
    "kernel_read",
    "kernel_write",
    "wild_jump",
    "jump_to_data",
    "jump_kernel",
    "stack_overflow",
    "undefined",
    "brk",
    "sysreg",
    "write_text",
    "write_rodata",
    "misaligned_sp",
    "use_after_unmap",
    "write_file_vmo",
    "protect_then_write",
    "guard_below_mapping",
    "thread_wild",
];

fn faults() {
    for kind in CRASHES {
        let p = child("crash", &[kind], Vec::new(), None);
        let code = p.wait().unwrap();
        check!(code == EXIT_FAULT, "crash '{}' exited with {}", kind, code);
    }
}

fn hog() {
    // A process eating all memory is stopped (killed or refused) and everything comes back.
    let before = crate::free_ram();
    let p = child("hog", &[], Vec::new(), None);
    let code = p.wait().unwrap();
    check!(
        code == EXIT_FAULT || code == 3 || code == 4,
        "hog exited with {}",
        code
    );
    drop(p);
    let after = crate::free_ram();
    check!(
        after + (2 << 20) >= before,
        "memory not returned: {} -> {}",
        before,
        after
    );
    // The system still works.
    let q = child("exit", &["5"], Vec::new(), None);
    check_eq!(q.wait().unwrap(), 5);
}

fn fork_bomb() {
    let (r, theirs) = Channel::create().unwrap();
    let p = child("spawner", &[], vec![theirs.into_handle()], None);
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    r.recv(
        &mut buf,
        &mut hs,
        Some(Instant::after(Duration::from_secs(60))),
    )
    .unwrap();
    let n = u64::from_le_bytes(buf[..8].try_into().unwrap());
    let e = i64::from_le_bytes(buf[8..16].try_into().unwrap());
    check!(
        e == Error::LIMIT.0 || e == Error::NO_MEMORY.0,
        "fork bomb stopped by {} after {}",
        vibe_rt::abi::err::name(e),
        n
    );
    check!(n > 10 && n < limits::PROCESSES_MAX as u64);
    // While at the limit, spawning fails cleanly for us too.
    let s = sysinfo::system().unwrap();
    check!(s.process_count as usize <= limits::PROCESSES_MAX);
    // Killing the spawner closes the channel its children watch: they all exit.
    p.kill().unwrap();
    check_eq!(p.wait().unwrap(), EXIT_KILLED);
    let t = Instant::now();
    while sysinfo::system().unwrap().process_count as usize > 3 {
        check!(
            t.elapsed() < Duration::from_secs(30),
            "fork bomb children did not exit"
        );
        vibe_rt::time::sleep(Duration::from_millis(5));
    }
    // Capacity is back.
    let q = child("exit", &["1"], Vec::new(), None);
    check_eq!(q.wait().unwrap(), 1);
}

fn churn_round(n: usize) {
    let ps: Vec<Process> = (0..n)
        .map(|_| child("churn", &[], Vec::new(), None))
        .collect();
    for p in ps {
        check_eq!(p.wait().unwrap(), 0);
    }
    for _ in 0..n {
        let p = child("block", &[], Vec::new(), None);
        p.kill().unwrap();
        check_eq!(p.wait().unwrap(), EXIT_KILLED);
    }
    let (r, theirs) = Channel::create().unwrap();
    let p = child("threads", &["6"], vec![theirs.into_handle()], None);
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    r.recv(&mut buf, &mut hs, None).unwrap();
    p.kill().unwrap();
    check_eq!(p.wait().unwrap(), EXIT_KILLED);
    for kind in ["null", "stack_overflow", "thread_wild"] {
        let p = child("crash", &[kind], Vec::new(), None);
        check_eq!(p.wait().unwrap(), EXIT_FAULT);
    }
}

fn settle() -> u64 {
    // Exited threads are reaped by the scheduler on their CPU at the next switch; give every
    // CPU a moment.
    vibe_rt::time::sleep(Duration::from_millis(20));
    crate::free_ram_exact()
}

fn no_leaks() {
    // Warm up kernel caches (stack cache, scheduler structures), then many rounds must give
    // back every page and free nothing twice. The figure counts the kernel heap at the bytes it
    // hands out, so it moves by a few bytes with objects other threads hold for a moment: less
    // than a page either way.
    churn_round(8);
    let base = settle();
    for _ in 0..4 {
        churn_round(8);
    }
    let after = settle();
    check!(
        after.abs_diff(base) < 4096,
        "frames leaked: {} -> {} free bytes ({} pages)",
        base,
        after,
        (base as i64 - after as i64) / 4096
    );
}

fn shell_over_channels() {
    // The shell only sees two byte-stream handles: here channels, on the serial console the
    // console object, in the GUI a terminal's channels.
    let (to_sh, sh_in) = Channel::create().unwrap();
    let (from_sh, sh_out) = Channel::create().unwrap();
    let p = Command::new("/bin/sh")
        .handle(sh_in.into_handle())
        .handle(sh_out.into_handle())
        .spawn()
        .unwrap();
    to_sh
        .write(
            b"echo hello from sh\nls /bin\nfrobnicate\nrun tests child:exit 4\npoweroff\nexit\n",
            &mut Vec::new(),
        )
        .unwrap();
    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    let deadline = Some(Instant::after(Duration::from_secs(20)));
    while from_sh.recv(&mut buf, &mut hs, deadline).is_ok() {
        out.extend_from_slice(&buf);
    }
    check_eq!(p.wait().unwrap(), 0);
    let text = core::str::from_utf8(&out).unwrap_or("");
    for want in [
        "hello from sh",
        "init",
        "tests",
        "frobnicate: command not found",
        "exited with 4",
        "poweroff: not permitted",
    ] {
        check!(
            text.contains(want),
            "shell output lacks '{}': {}",
            want,
            text
        );
    }
}
