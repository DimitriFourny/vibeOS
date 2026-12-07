//! The shell without a terminal: `sh -c` (pipes, redirections, statuses, variables), the
//! process environment (working directory and variables inherited across spawn), the
//! session library's `capture` (deadline, output bound, input), back-pressure in pipelines,
//! scripts run by naming them (`./s.sh`, `#!`) and their arguments (`$1`, `"$@"`,
//! `shift`), Ctrl-C and type-ahead in a session, and leak checks over hundreds of runs.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::abi::{EXIT_KILLED, signals};
use vibe_rt::io::Stream;
use vibe_rt::process::{self, Command};
use vibe_rt::session::{Capture, READ_BUDGET, Session, capture};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tty::WinSize;
use vibe_rt::{AsHandle, Error, env, fs, sysinfo};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[
    Test {
        name: "shell::c_basics",
        f: c_basics,
    },
    Test {
        name: "shell::c_status",
        f: c_status,
    },
    Test {
        name: "shell::c_variables",
        f: c_variables,
    },
    Test {
        name: "shell::c_redirections",
        f: c_redirections,
    },
    Test {
        name: "shell::builtins_in_pipelines",
        f: builtins_in_pipelines,
    },
    Test {
        name: "shell::script_file",
        f: script_file,
    },
    Test {
        name: "shell::scripts_by_name",
        f: scripts_by_name,
    },
    Test {
        name: "shell::positional_parameters",
        f: positional_parameters,
    },
    Test {
        name: "shell::ctrl_c_type_ahead",
        f: ctrl_c_type_ahead,
    },
    Test {
        name: "shell::plain_ctrl_c_keeps_what_follows",
        f: plain_ctrl_c_keeps_what_follows,
    },
    Test {
        name: "shell::env_api",
        f: env_api,
    },
    Test {
        name: "shell::env_inherited",
        f: env_inherited,
    },
    Test {
        name: "shell::capture_deadline",
        f: capture_deadline,
    },
    Test {
        name: "shell::capture_bound_and_input",
        f: capture_bound_and_input,
    },
    Test {
        name: "shell::pipeline_backpressure",
        f: pipeline_backpressure,
    },
    Test {
        name: "shell::consumer_exits_early",
        f: consumer_exits_early,
    },
    Test {
        name: "shell::session_drives_shell",
        f: session_drives_shell,
    },
    Test {
        name: "shell::no_leaks",
        f: no_leaks,
    },
    Test {
        name: "shell::globs",
        f: globs,
    },
    Test {
        name: "shell::tools",
        f: tools,
    },
    Test {
        name: "shell::dmesg_redirect",
        f: dmesg_redirect,
    },
];

/// `tests child:shell.<mode>`.
pub fn child(mode: &str, args: &[&str]) -> i32 {
    match mode {
        // Prints the working directory and the variables.
        "env" => {
            let Some(mut out) = process::take_startup_handle(1).and_then(|h| Stream::new(h).ok())
            else {
                return 3;
            };
            let mut s = format!("cwd={}\n", env::current_dir());
            for (k, v) in env::vars() {
                s.push_str(&format!("{k}={v}\n"));
            }
            if out.write(s.as_bytes()).is_err() {
                1
            } else {
                0
            }
        }
        // `write <relative path> <text>`.
        "write" => match (args.first(), args.get(1)) {
            (Some(p), Some(t)) => fs::write(p, t).map_or(1, |_| 0),
            _ => 2,
        },
        // Prints its arguments, one per line (to see expansion).
        "args" => {
            let Some(mut out) = process::take_startup_handle(1).and_then(|h| Stream::new(h).ok())
            else {
                return 3;
            };
            let mut s = String::new();
            for a in args {
                s.push_str(a);
                s.push('\n');
            }
            let _ = out.write(s.as_bytes());
            0
        }
        _ => 2,
    }
}

const SH: &str = "/bin/sh";

fn deadline(secs: u64) -> Option<Instant> {
    Some(Instant::after(Duration::from_secs(secs)))
}

/// Runs `sh -c line` with `input`; returns the capture.
fn sh_in(line: &str, input: &[u8]) -> Capture {
    let c = capture(
        Command::new(SH).arg("-c").arg(line),
        input,
        16 << 20,
        deadline(30),
    )
    .unwrap();
    check!(!c.timed_out, "sh -c {:?} timed out: {:?}", line, text(&c));
    c
}

fn sh(line: &str) -> Capture {
    sh_in(line, b"")
}

fn text(c: &Capture) -> &str {
    core::str::from_utf8(&c.output).unwrap_or("<not utf-8>")
}

/// `sh -c line` prints `want` and exits with `code`.
fn expect(line: &str, want: &str, code: i64) {
    let c = sh(line);
    check!(
        text(&c) == want && c.code == code,
        "sh -c {:?}: got {:?} (exit {}), want {:?} (exit {})",
        line,
        text(&c),
        c.code,
        want,
        code
    );
}

fn scratch(name: &str) -> String {
    let d = format!("/data/shtest-{name}");
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

fn c_basics() {
    expect("echo hello", "hello\n", 0);
    expect("echo a b | tests child:shell.args x", "x\n", 0);
    expect("echo 'a  b' \"c d\" e\\ f", "a  b c d e f\n", 0);
    expect("echo one; echo two", "one\ntwo\n", 0);
    expect("echo a # a comment", "a\n", 0);
    expect("# only a comment", "", 0);
    expect("tests child:shell.args 'x y' z", "x y\nz\n", 0);
    // Multi-line text (an agent's command block): newlines separate commands.
    expect("echo 1\n\necho 2 &&\n echo 3\n", "1\n2\n3\n", 0);
    // Syntax errors: a message, status 2, nothing runs.
    let c = sh("echo ran; echo |");
    check!(
        c.code == 2 && text(&c).starts_with("sh: syntax error") && !text(&c).contains("ran"),
        "{:?} {}",
        text(&c),
        c.code
    );
    let c = sh("echo 'open");
    check!(c.code == 2 && text(&c).contains("unterminated quote"));
    let c = sh("tests child:exit 0 3>/data/x");
    check!(c.code == 2 && text(&c).contains("the streams are 0 (input), 1 (output) and 2"));
}

fn c_status() {
    expect("tests child:exit 4", "", 4);
    expect("tests child:exit 4; echo $?", "4\n", 0);
    expect("nothere", "nothere: command not found\n", 127);
    expect("nothere; echo $?", "nothere: command not found\n127\n", 0);
    // A directory or a font is not a program.
    let c = sh("/fonts; echo $?");
    check!(text(&c).ends_with("\n126\n"), "{:?}", text(&c));
    let c = sh("/fonts/Lato-Regular.ttf");
    check_eq!(c.code, 126);
    expect("tests child:exit 1 && echo no || echo yes", "yes\n", 0);
    expect("tests child:exit 0 && echo yes || echo no", "yes\n", 0);
    expect("tests child:exit 3 || tests child:exit 5", "", 5);
    expect("echo a && tests child:exit 2 && echo b", "a\n", 2);
    // A pipeline's status is its last command's.
    expect("tests child:exit 3 | tests child:exit 0", "", 0);
    expect("echo x | tests child:exit 6; echo $?", "6\n", 0);
    // `exit`: its argument, or the last status.
    expect("exit 9; echo never", "", 9);
    expect("tests child:exit 7; exit", "", 7);
    // Killed (a crash would be 128 + 11).
    expect("tests child:exit -9; echo $?", "137\n", 0);
    // A builtin's error makes its status 1.
    let c = sh("cat /nope; echo $?");
    check!(text(&c).ends_with("\n1\n"), "{:?}", text(&c));
    expect("cd /; echo $?", "0\n", 0);
}

fn c_variables() {
    expect("X=1; echo $X ${X}2 \"$X\" '$X'", "1 12 1 $X\n", 0);
    expect("echo [$UNSET_VAR]", "[]\n", 0);
    // Unquoted empty expansions vanish; quoted ones stay.
    expect("E=; tests child:shell.args $E a \"$E\"", "a\n\n", 0);
    // Not split: a variable is one word.
    expect("S='a b'; tests child:shell.args $S", "a b\n", 0);
    // Shell variables stay in the shell; exported ones reach programs.
    let c = sh("A=1; export B=2; C=3; export C; tests child:shell.env");
    let t = text(&c);
    check!(
        !t.contains("A=1") && t.contains("B=2\n") && t.contains("C=3\n"),
        "{:?}",
        t
    );
    // `NAME=value cmd`: for that command only.
    let c = sh("D=4 tests child:shell.env; echo [$D]");
    check!(
        text(&c).contains("D=4\n") && text(&c).ends_with("[]\n"),
        "{:?}",
        text(&c)
    );
    let c = sh("export E=5; unset E; tests child:shell.env; echo [$E]");
    check!(
        !text(&c).contains("E=5") && text(&c).ends_with("[]\n"),
        "{:?}",
        text(&c)
    );
    // An exported variable stays exported when reassigned.
    let c = sh("export F=1; F=2; tests child:shell.env");
    check!(text(&c).contains("F=2\n"), "{:?}", text(&c));
    expect("export 1X=2", "export: 1X: not a valid name\n", 1);
    // Inherited from the program that started the shell.
    let c = capture(
        Command::new(SH)
            .arg("-c")
            .arg("echo $FROM_PARENT")
            .env("FROM_PARENT", "hi there"),
        b"",
        4096,
        deadline(10),
    )
    .unwrap();
    check_eq!(text(&c), "hi there\n");
}

fn c_redirections() {
    let d = scratch("redir");
    let c = sh(&format!(
        "cd {d}; echo x > f; echo y >> f; cat < f | cat; cat f > g; echo z >>g; tests child:shell.args <g >h q; cat h g"
    ));
    check_eq!(text(&c), "x\ny\nq\nx\ny\nz\n");
    check_eq!(fs::read_to_string(&format!("{d}/f")).unwrap(), "x\ny\n");
    // Glued, quoted names, a redirection alone (creates the file), the last one wins.
    let c = sh(&format!(
        "cd {d}; echo a >'sp ace'; >empty; echo b >one >two; cat 'sp ace' empty one two"
    ));
    check_eq!(text(&c), "a\nb\n");
    // A program's output (with its messages: one stream) goes to the file.
    let c = sh(&format!(
        "cd {d}; nothere > nf; cat /nope > m; cat m; echo $?"
    ));
    check!(
        text(&c).starts_with("nothere: command not found\ncat: /nope:")
            && text(&c).ends_with("\n0\n"),
        "{:?}",
        text(&c)
    );
    // A file that cannot be opened: a message, the command does not run.
    let c = sh(&format!(
        "cd {d}; echo no > /nodir/x; echo $?; cat < missing"
    ));
    check!(
        text(&c).contains("/nodir/x: ") && text(&c).contains("\n1\nsh: missing: "),
        "{:?}",
        text(&c)
    );
    check_eq!(c.code, 1);
    let _ = fs::remove_dir_all(&d);
}

fn dmesg_redirect() {
    let d = scratch("dmesg");
    let _ = fs::remove_file("/data/dmesg.log");

    let c = sh("dmesg > /data/dmesg.log");
    check!(c.code == 0 && text(&c).is_empty(), "{:?} {}", text(&c), c.code);
    let first = fs::read_to_string("/data/dmesg.log").unwrap();
    check!(
        !first.is_empty() && first.len() <= vibe_rt::abi::info::KLOG_MAX,
        "len={}",
        first.len()
    );
    check!(first.lines().count() >= 2, "too few klog lines");
    check!(
        first.contains("[klog] overwritten_lines="),
        "missing klog counters"
    );
    if first.contains("[klog] overwritten_lines=0 ") {
        check!(first.contains("vibeOS:"), "missing vibeOS banner");
        check!(
            first.contains("init: boot complete"),
            "missing boot complete line"
        );
    }

    let c = sh("dmesg > /data/dmesg.log");
    check!(c.code == 0 && text(&c).is_empty(), "{:?} {}", text(&c), c.code);
    let second = fs::read_to_string("/data/dmesg.log").unwrap();
    check!(
        second.len() <= vibe_rt::abi::info::KLOG_MAX
            && second.lines().count() >= 2
            && second.contains("[klog] overwritten_lines="),
        "len={}",
        second.len()
    );

    let c = sh("dmesg -w");
    check!(
        c.code != 0 && text(&c).contains("usage: dmesg"),
        "{:?} {}",
        text(&c),
        c.code
    );

    let c = sh(&format!("dmesg | cat > {d}/piped.log"));
    check!(c.code == 0 && text(&c).is_empty(), "{:?} {}", text(&c), c.code);
    let piped = fs::read_to_string(&format!("{d}/piped.log")).unwrap();
    check!(
        piped.lines().count() >= 2 && piped.contains("[klog] overwritten_lines="),
        "piped len={}",
        piped.len()
    );

    let _ = fs::remove_file("/data/dmesg.log");
    let _ = fs::remove_dir_all(&d);
}

fn builtins_in_pipelines() {
    let c = sh("ls /fonts | cat | cat");
    check!(text(&c).contains("Lato-Regular.ttf"), "{:?}", text(&c));
    expect("echo hi | cat | cat | cat", "hi\n", 0);
    // A builtin stage is its own process: `cd` there changes nothing here.
    expect("cd /bin; cd /fonts | cat; pwd | cat", "/bin\n", 0);
    // Deep pipeline (the longest allowed).
    let mut line = String::from("echo deep");
    for _ in 1..16 {
        line.push_str(" | cat");
    }
    expect(&line, "deep\n", 0);
    line.push_str(" | cat");
    let c = sh(&line);
    check!(c.code == 2 && text(&c).contains("pipeline longer"));
    // Background job: started, not waited for; status 0.
    expect("tests child:exit 3 & echo started", "started\n", 0);
}

fn script_file() {
    let d = scratch("script");
    let p = format!("{d}/s.sh");
    fs::write(
        &p,
        "# a script\nX=1\necho start $X\ncd /fonts\npwd\ntests child:exit 3\n",
    )
    .unwrap();
    let c = capture(Command::new(SH).arg(&p), b"", 4096, deadline(10)).unwrap();
    check_eq!(text(&c), "start 1\n/fonts\n");
    check_eq!(c.code, 3);
    // Relative to the working directory the shell inherits.
    let c = capture(
        Command::new(SH).arg("s.sh").current_dir(&d),
        b"",
        4096,
        deadline(10),
    )
    .unwrap();
    check_eq!(c.code, 3);
    let c = capture(Command::new(SH).arg("/nope.sh"), b"", 4096, deadline(10)).unwrap();
    check_eq!(c.code, 127);
    let _ = fs::remove_dir_all(&d);
}

/// A file the kernel refuses as not a program is run as a script: `#!` names its
/// interpreter, text without it is run by the shell, anything else stays refused (126).
fn scripts_by_name() {
    let d = scratch("byname");
    let w = |name: &str, text: &[u8]| fs::write(&format!("{d}/{name}"), text).unwrap();
    w("hello.sh", b"#!/bin/sh\necho hello $GREET\nexit 3\n");
    w("plain.sh", b"# no #! line\necho plain $GREET\n");
    // The interpreter gets its one argument, the script's path as named, then the arguments.
    w("args.sh", b"#!/bin/tests child:shell.args\n");
    w("cat.sh", b"cat\n");
    w("inner.sh", b"echo inner\nexit 5\n");
    w("outer.sh", b"./inner.sh; echo outer $?\n./plain.sh | cat\n");
    w("empty.sh", b"");
    w("junk", b"\x01\x02\0\0binary");
    w("noint.sh", b"#!/bin/nope\necho never\n");
    w("badline.sh", b"#!relative\necho never\n");
    w("viascript.sh", format!("#!{d}/plain.sh\n").as_bytes());
    w("input", b"from a file\n");
    let run = |line: &str| sh(&format!("cd {d}; {line}"));
    let c = run("./hello.sh; echo status $?");
    check_eq!(text(&c), "hello\nstatus 3\n");
    let c = run("./hello.sh");
    check_eq!(c.code, 3);
    // `NAME=value` reaches the script's commands; an absolute path works too.
    let c = run(&format!("GREET=you ./plain.sh; GREET=abs {d}/hello.sh"));
    check_eq!(text(&c), "plain you\nhello abs\n");
    let c = run("./args.sh a 'b c'");
    check_eq!(text(&c), "./args.sh\na\nb c\n");
    check_eq!(c.code, 0);
    // In a pipeline (any position), with redirections.
    let c = run("echo piped | ./cat.sh | ./cat.sh | cat; ./hello.sh | cat; echo $?");
    check_eq!(text(&c), "piped\nhello\n0\n");
    let c = run("./cat.sh < input; ./hello.sh > out; ./plain.sh >> out; cat out");
    check_eq!(text(&c), "from a file\nhello\nplain\n");
    // A script running scripts.
    let c = run("./outer.sh");
    check_eq!(text(&c), "inner\nouter 5\nplain\n");
    check_eq!(c.code, 0);
    let c = run("./empty.sh; echo $?");
    check_eq!(text(&c), "0\n");
    // Not scripts.
    let c = run("./junk; echo $?");
    check_eq!(text(&c), "./junk: not an executable\n126\n");
    let c = run("./noint.sh; echo $?");
    check_eq!(
        text(&c),
        "./noint.sh: bad interpreter /bin/nope: no such file or directory\n126\n"
    );
    let c = run("./badline.sh; echo $?");
    check_eq!(text(&c), "./badline.sh: bad #! line\n126\n");
    // No recursion: an interpreter that is itself a script is not a program.
    let c = run("./viascript.sh; echo $?");
    check_eq!(
        text(&c),
        format!("./viascript.sh: bad interpreter {d}/plain.sh: not an executable\n126\n")
    );
    // A bare name is looked up in /bin only (no search path).
    let c = run("hello.sh");
    check_eq!(c.code, 127);
    // In the background (not waited for).
    let c = run("./hello.sh | ./cat.sh > bg & ./inner.sh");
    check_eq!(text(&c), "inner\n");
    check_eq!(c.code, 5);
    let _ = fs::remove_dir_all(&d);
}

/// `$0`, `$1`..., `$#`, `$@`, `$*` and `shift` in scripts and `sh -c`.
fn positional_parameters() {
    let d = scratch("params");
    let w = |name: &str, text: &str| fs::write(&format!("{d}/{name}"), text).unwrap();
    w("greet.sh", "#!/bin/sh\necho hello $1\n");
    w("info.sh", "echo $0 $# [$1] [$2] [${10}]\n");
    w("pass.sh", "tests child:shell.args \"$@\"\n");
    w("joined.sh", "tests child:shell.args \"$*\" $1\n");
    w("count.sh", "echo $# \"$@\"\n");
    w(
        "outer.sh",
        "./greet.sh \"$2\"\n./count.sh\n./count.sh \"$@\" z\necho $1\n",
    );
    w(
        "shift.sh",
        "shift\necho $1 $#\nshift 2\necho $1 $#\nshift 5\necho $? $1\nshift x\nshift\necho $#\n",
    );
    let run = |line: &str| sh(&format!("cd {d}; {line}"));
    let c = run("./greet.sh world");
    check_eq!(text(&c), "hello world\n");
    // `$0` is the script as named; `$10` is `$1` then `0`, `${10}` the tenth.
    let c = run("./info.sh a 'b c'; sh info.sh x; ./info.sh 1 2 3 4 5 6 7 8 9 ten");
    check_eq!(
        text(&c),
        "./info.sh 2 [a] [b c] []\ninfo.sh 1 [x] [] []\n./info.sh 10 [1] [2] [ten]\n"
    );
    // `sh script args` from a program.
    let c = capture(
        Command::new(SH)
            .arg("info.sh")
            .arg("a")
            .arg("b")
            .current_dir(&d),
        b"",
        4096,
        deadline(10),
    )
    .unwrap();
    check_eq!(text(&c), "info.sh 2 [a] [b] []\n");
    // `sh -c commands name args`: `$0` is the name; without one it is `sh`.
    let c = capture(
        Command::new(SH)
            .arg("-c")
            .arg("echo $0 $1 $#")
            .arg("x")
            .arg("y"),
        b"",
        4096,
        deadline(10),
    )
    .unwrap();
    check_eq!(text(&c), "x y 1\n");
    expect("echo $0 $# [$1] [$@] [$*]", "sh 0 [] [] []\n", 0);
    // `"$@"`: each argument one word, as given (a space, an empty one, a `*` not matched);
    // `"$*"` one word; an unquoted `$1` holding a space is not split.
    let c = run("./pass.sh 'a b' '' '*' c");
    check_eq!(text(&c), "a b\n\n*\nc\n");
    let c = run("./joined.sh 'a b' '*' c");
    check_eq!(text(&c), "a b * c\na b\n");
    // A script calling scripts: arguments are passed explicitly, never inherited.
    let c = run("./outer.sh one 'two too'");
    check_eq!(text(&c), "hello two too\n0\n3 one two too z\none\n");
    // `shift [n]`; past `$#` it fails and changes nothing.
    let c = run("./shift.sh a b c d");
    check_eq!(
        text(&c),
        "b 3\nd 1\nshift: 5: more than the 1 arguments\n1 d\nshift: x: not a number\n0\n"
    );
    let _ = fs::remove_dir_all(&d);
}

/// Reads the session's output until `want` appears (only the tail is kept); the output
/// never holds `marker` (what the type-ahead tests must not run).
fn read_until(s: &mut Session, acc: &mut Vec<u8>, want: &str) {
    let end = Instant::after(Duration::from_secs(20));
    loop {
        s.read_output(READ_BUDGET, |b| acc.extend_from_slice(b));
        check!(
            !acc.windows(6).any(|w| w == b"marker"),
            "type-ahead ran: {:?}",
            String::from_utf8_lossy(acc)
        );
        if let Some(i) = acc.windows(want.len()).position(|w| w == want.as_bytes()) {
            acc.drain(..i + want.len());
            return;
        }
        if acc.len() > 64 * 1024 {
            acc.drain(..acc.len() - 4096);
        }
        check!(
            Instant::now() < end,
            "waiting for {:?}: {:?}",
            want,
            String::from_utf8_lossy(&acc[acc.len().saturating_sub(400)..])
        );
        let _ = s.output().as_handle().wait(
            signals::READABLE | signals::PEER_CLOSED,
            Some(Instant::after(Duration::from_millis(500))),
        );
    }
}

/// Nothing typed before a Ctrl-C runs after it (a tty's INTR), at the prompt and behind a
/// running command; what is typed after it runs.
fn ctrl_c_type_ahead() {
    let d = scratch("typeahead");
    // More output than the shell's output queue holds (64 messages of 64 KiB).
    expect(&format!("tests child:yes 2000000 > {d}/big"), "", 0);
    // Wide enough for the `cat` line not to wrap.
    let ws = WinSize {
        cols: 250,
        rows: 24,
        width_px: 0,
        height_px: 0,
    };
    let mut s = Session::spawn(Command::new(SH).env("TERM", "dumb"), Some(ws)).unwrap();
    let mut acc = Vec::new();
    read_until(&mut s, &mut acc, "$ ");
    check!(s.child_mut().catches_interrupt());

    // At the prompt: the shell is busy writing `cat`'s output, which it cannot finish until
    // it is read, so a line and a Ctrl-C are both queued when it comes back to the prompt.
    let big = format!("{d}/big");
    s.send(format!("cat {big} {big} {big} {big}\r").as_bytes());
    read_until(&mut s, &mut acc, "/big\n");
    s.send(b"echo marker-$TERM\r");
    check_eq!(s.interrupt(), vibe_rt::session::Interrupted::Delivered);
    read_until(&mut s, &mut acc, "^C");
    s.send(b"echo after-$TERM\r");
    read_until(&mut s, &mut acc, "after-dumb\n");

    // Behind a running command: it ends with 130 and the type-ahead goes with it.
    s.send(b"tests child:block\r");
    read_until(&mut s, &mut acc, "child:block\n");
    s.send(b"echo marker2-$TERM\r");
    check_eq!(s.interrupt(), vibe_rt::session::Interrupted::Delivered);
    read_until(&mut s, &mut acc, "^C\n");
    s.send(b"echo after2-$?\r");
    read_until(&mut s, &mut acc, "after2-130\n");
    s.close_input();
    check_eq!(s.wait().unwrap(), 0);
    let _ = fs::remove_dir_all(&d);
}

/// Without a control channel Ctrl-C is the byte 0x03 in the input: in order, so what was
/// typed after it is kept.
fn plain_ctrl_c_keeps_what_follows() {
    let mut s = Session::spawn(Command::new(SH), None).unwrap();
    let mut acc = Vec::new();
    read_until(&mut s, &mut acc, "$ ");
    s.send(b"tests child:block\r");
    read_until(&mut s, &mut acc, "child:block\n");
    s.send(b"\x03echo plain-$?\r");
    read_until(&mut s, &mut acc, "plain-130\n");
    s.close_input();
    check_eq!(s.wait().unwrap(), 0);
}

fn env_api() {
    // This process: the default working directory, then changes.
    let home = if fs::exists("/data") { "/data" } else { "/" };
    check_eq!(env::current_dir(), home);
    env::set_current_dir("/bin").unwrap();
    check_eq!(env::current_dir(), "/bin");
    check!(fs::metadata("init").unwrap().size > 0);
    check_eq!(env::absolute("../fonts/./x"), "/fonts/x");
    check_eq!(env::set_current_dir("init"), Err(Error::NOT_DIR));
    check_eq!(env::set_current_dir("/nope"), Err(Error::NOT_FOUND));
    env::set_current_dir("../fonts/").unwrap();
    check_eq!(env::current_dir(), "/fonts");
    env::set_current_dir(home).unwrap();
    // Variables.
    check_eq!(env::var("T_A"), None);
    env::set_var("T_A", "1").unwrap();
    env::set_var("T_B", "x=y").unwrap();
    env::set_var("T_A", "2").unwrap();
    check_eq!(env::var("T_A"), Some(String::from("2")));
    check!(env::vars().iter().any(|(k, v)| k == "T_B" && v == "x=y"));
    check_eq!(env::set_var("", "x"), Err(Error::INVALID));
    check_eq!(env::set_var("A=B", "x"), Err(Error::INVALID));
    check_eq!(env::set_var("A", "x\0y"), Err(Error::INVALID));
    env::remove_var("T_A");
    check_eq!(env::var("T_A"), None);
    env::remove_var("T_B");
    // The argument list is unchanged by an environment.
    let c = capture(
        Command::new("/bin/tests")
            .arg("child:shell.args")
            .arg("a")
            .arg("")
            .env("K", "v"),
        b"",
        4096,
        deadline(10),
    )
    .unwrap();
    check_eq!(text(&c), "a\n\n");
    // Refused: the marker as an argument, bad names, too much.
    check_eq!(
        Command::new("/bin/tests").arg("\x1e").spawn().err(),
        Some(Error::INVALID)
    );
    check_eq!(
        Command::new("/bin/tests").env("A=B", "x").spawn().err(),
        Some(Error::INVALID)
    );
    // Too long: `TOO_BIG` (`process::ARGS_ROOM`).
    let big = "v".repeat(5000);
    check_eq!(
        Command::new("/bin/tests").env("BIG", &big).spawn().err(),
        Some(Error::TOO_BIG)
    );
}

fn child_env(cmd: Command) -> String {
    let c = capture(cmd.arg("child:shell.env"), b"", 4096, deadline(10)).unwrap();
    String::from(text(&c))
}

fn env_inherited() {
    let d = scratch("env");
    // Command setters.
    env::set_var("T_INH", "parent").unwrap();
    let t = child_env(Command::new("/bin/tests"));
    check!(
        t.starts_with("cwd=/data\n") || t.starts_with("cwd=/\n"),
        "{:?}",
        t
    );
    check!(t.contains("T_INH=parent\n"), "{:?}", t);
    let t = child_env(
        Command::new("/bin/tests")
            .current_dir(&d)
            .env("T_NEW", "n")
            .env_remove("T_INH"),
    );
    check!(
        t.starts_with(&format!("cwd={d}\n")) && t.contains("T_NEW=n\n") && !t.contains("T_INH"),
        "{:?}",
        t
    );
    let t = child_env(Command::new("/bin/tests").env_clear().env("ONLY", "1"));
    check!(t.ends_with("\nONLY=1\n") && !t.contains("T_INH"), "{:?}", t);
    env::remove_var("T_INH");
    // Through the shell: `cd` reaches children, which write relative files there (the bug
    // this fixes: they used to land in /data whatever `cd` said).
    let c = sh(&format!(
        "cd {d}; mkdir sub; cd sub; tests child:shell.write rel.txt hello; tests child:shell.env; cat rel.txt"
    ));
    check!(
        text(&c).starts_with(&format!("cwd={d}/sub\n")) && text(&c).ends_with("hello"),
        "{:?}",
        text(&c)
    );
    check_eq!(
        fs::read_to_string(&format!("{d}/sub/rel.txt")).unwrap(),
        "hello"
    );
    check!(!fs::exists("/data/rel.txt"));
    // Nested shells inherit the working directory and exported variables.
    let c = sh(&format!(
        "cd {d}; export N=1; sh -c 'pwd; echo $N; cd /; sh -c pwd'; pwd"
    ));
    check_eq!(text(&c), format!("{d}\n1\n/\n{d}\n"));
    let _ = fs::remove_dir_all(&d);
}

fn capture_deadline() {
    let t = Instant::now();
    let c = capture(
        Command::new("/bin/tests").arg("child:block"),
        b"",
        4096,
        Some(Instant::after(Duration::from_millis(200))),
    )
    .unwrap();
    check!(c.timed_out && c.code == EXIT_KILLED, "{:?}", c);
    check!(t.elapsed() < Duration::from_secs(5));
    // A program that floods its output does not keep the deadline from firing.
    let t = Instant::now();
    let c = capture(
        Command::new("/bin/tests").arg("child:yes").arg("0"),
        b"",
        1024,
        Some(Instant::after(Duration::from_millis(300))),
    )
    .unwrap();
    check!(
        c.timed_out && c.truncated && c.output.len() == 1024,
        "{:?}",
        (c.timed_out, c.truncated, c.output.len())
    );
    check!(t.elapsed() < Duration::from_secs(5));
    // A program that finishes in time.
    let c = capture(
        Command::new(SH).arg("-c").arg("echo ok"),
        b"",
        64,
        deadline(10),
    )
    .unwrap();
    check!(!c.timed_out && c.code == 0 && text(&c) == "ok\n");
    // Spawn errors are errors.
    check_eq!(
        capture(Command::new("/bin/nope"), b"", 64, None).err(),
        Some(Error::NOT_FOUND)
    );
}

fn capture_bound_and_input() {
    let c = capture(
        Command::new("/bin/tests").arg("child:yes").arg("1000000"),
        b"",
        100_000,
        deadline(30),
    )
    .unwrap();
    check!(
        c.truncated && c.output.len() == 100_000 && c.code == 0 && !c.timed_out,
        "{:?}",
        (c.truncated, c.output.len(), c.code)
    );
    check!(c.output.starts_with(b"yes 0000001 "));
    // Exactly at the bound: not truncated.
    let c = capture(
        Command::new(SH).arg("-c").arg("echo 1234"),
        b"",
        5,
        deadline(10),
    )
    .unwrap();
    check!(!c.truncated && c.output == b"1234\n");
    // Input: small, then more than a channel queue holds (2 MiB), through a pipeline.
    let c = capture(
        Command::new(SH).arg("-c").arg("cat"),
        b"typed\n",
        64,
        deadline(10),
    )
    .unwrap();
    check_eq!(text(&c), "typed\n");
    let mut big = Vec::with_capacity(2 << 20);
    let mut x: u32 = 7;
    while big.len() < 2 << 20 {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        big.push(b'a' + (x % 26) as u8);
        if x.is_multiple_of(61) {
            big.push(b'\n');
        }
    }
    let c = sh_in("cat | cat", &big);
    check!(
        c.code == 0 && c.output == big,
        "{} bytes back",
        c.output.len()
    );
    // No input: end of stream at once.
    expect("cat", "", 0);
}

fn pipeline_backpressure() {
    // 8 MB through three processes: far more than the channel queues (64 messages each).
    const N: u64 = 8_000_000;
    let t = Instant::now();
    let c = sh(&format!("tests child:yes {N} | cat | cat"));
    check!(
        c.code == 0 && c.output.len() as u64 >= N && c.output.ends_with(b"0123456789\n"),
        "{} bytes, exit {}",
        c.output.len(),
        c.code
    );
    let lines = c.output.iter().filter(|&&b| b == b'\n').count();
    let last = format!("yes {:07} ", lines);
    check!(
        c.output
            .windows(last.len())
            .rev()
            .take(200)
            .any(|w| w == last.as_bytes()),
        "lines lost or reordered"
    );
    vibe_rt::println!(
        "shell: {} MB through a 3-stage pipeline in {} ms",
        N / 1_000_000,
        t.elapsed().as_millis()
    );
    // Into a file, then back.
    let d = scratch("bp");
    expect(
        &format!(
            "tests child:yes 3000000 | cat > {d}/big; cat {d}/big | cat | tests child:exit 0; echo $?"
        ),
        "0\n",
        0,
    );
    check!(fs::metadata(&format!("{d}/big")).unwrap().size >= 3_000_000);
    let _ = fs::remove_dir_all(&d);
}

fn consumer_exits_early() {
    // The producer fills the pipe and blocks; the consumer exits without reading. The
    // producer's write then fails (the reader is gone) instead of blocking forever.
    let t = Instant::now();
    expect("tests child:yes 0 | tests child:exit 3; echo $?", "3\n", 0);
    // A builtin producer (a stage process) too.
    expect(
        "cat /bin/tests /bin/tests | tests child:exit 0; echo done",
        "done\n",
        0,
    );
    // And in the middle of a pipeline.
    expect("tests child:yes 0 | cat | tests child:exit 4", "", 4);
    check!(t.elapsed() < Duration::from_secs(20));
}

/// The interactive shell in a session (what a remote shell server does): window size,
/// input, output, interrupt, end of input.
fn session_drives_shell() {
    let ws = WinSize {
        cols: 100,
        rows: 30,
        width_px: 0,
        height_px: 0,
    };
    let mut s = Session::spawn(Command::new(SH).env("TERM", "dumb"), Some(ws)).unwrap();
    let mut acc = Vec::new();
    let mut until = |s: &mut Session, want: &str| {
        let end = Instant::after(Duration::from_secs(10));
        loop {
            s.read_output(READ_BUDGET, |b| acc.extend_from_slice(b));
            if core::str::from_utf8(&acc).is_ok_and(|t| t.contains(want)) {
                return;
            }
            check!(
                Instant::now() < end,
                "waiting for {:?}: {:?}",
                want,
                String::from_utf8_lossy(&acc)
            );
            let _ = s.output().as_handle().wait(
                signals::READABLE | signals::PEER_CLOSED,
                Some(Instant::after(Duration::from_millis(100))),
            );
        }
    };
    until(&mut s, "$ ");
    check!(s.child_mut().catches_interrupt());
    let line = b"echo $TERM; tests child:block\r";
    check_eq!(s.send(line), line.len());
    until(&mut s, "dumb\n");
    vibe_rt::time::sleep(Duration::from_millis(50));
    check_eq!(s.interrupt(), vibe_rt::session::Interrupted::Delivered);
    until(&mut s, "^C\n");
    s.send(b"echo $?\r");
    until(&mut s, "130\n");
    s.close_input();
    check_eq!(s.wait().unwrap(), 0);
    let end = Instant::after(Duration::from_secs(5));
    while !s.output_closed() && Instant::now() < end {
        s.read_output(READ_BUDGET, |_| {});
    }
    check!(s.output_closed());
}

fn counts() -> (u32, u32) {
    let procs = sysinfo::system().map_or(0, |s| s.process_count);
    let handles = sysinfo::processes()
        .ok()
        .and_then(|ps| ps.into_iter().find(|p| p.pid == process::pid()))
        .map_or(0, |p| p.handles);
    (procs, handles)
}

fn no_leaks() {
    let d = scratch("leak");
    let base = counts();
    let t = Instant::now();
    for i in 0..200 {
        let c = match i % 4 {
            0 => sh("echo x | cat | cat"),
            1 => sh(&format!(
                "cd {d}; echo {i} > f; cat < f | tests child:exit 0"
            )),
            2 => capture(
                Command::new("/bin/tests").arg("child:block"),
                b"in",
                16,
                Some(Instant::after(Duration::from_millis(5))),
            )
            .unwrap(),
            _ => sh_in("nothere; cat", b"abc"),
        };
        check!(c.code >= 0 || c.timed_out, "{}: {:?}", i, c);
    }
    // Processes are gone once their last handle is: allow the kernel a moment.
    let end = Instant::after(Duration::from_secs(5));
    let mut now = counts();
    while now != base && Instant::now() < end {
        vibe_rt::time::sleep(Duration::from_millis(20));
        now = counts();
    }
    check!(
        now == base,
        "(processes, handles) {:?} -> {:?} after 200 runs",
        base,
        now
    );
    vibe_rt::println!("shell: 200 command lines in {} ms", t.elapsed().as_millis());
    let _ = fs::remove_dir_all(&d);
}

fn globs() {
    let d = scratch("glob");
    let pre = format!("cd {d}; touch b.rs a.rs c.txt .h.rs; mkdir -p sub; touch sub/d.rs; ");
    expect(&format!("{pre}echo *.rs"), "a.rs b.rs\n", 0);
    expect(&format!("{pre}echo ?.txt */*.rs"), "c.txt sub/d.rs\n", 0);
    expect(&format!("{pre}echo .*.rs"), ".h.rs\n", 0);
    expect(&format!("{pre}echo {d}/s*/"), &format!("{d}/sub/\n"), 0);
    // Quoted, escaped or matching nothing: the word as written.
    expect(
        &format!("{pre}echo '*.rs' \\*.rs *.none"),
        "*.rs *.rs *.none\n",
        0,
    );
    // A pattern in a redirection must name one file.
    let c = sh(&format!("{pre}echo x > *.rs"));
    check!(text(&c).contains("ambiguous"), "{:?}", text(&c));
    expect(&format!("{pre}echo x > *.txt; cat c.txt"), "x\n", 0);
    let _ = fs::remove_dir_all(&d);
}

fn tools() {
    let d = scratch("tools");
    let pre = format!(
        "cd {d}; echo hello world > f; echo Hello again >> f; echo bye >> f; mkdir -p s; echo hello deep > s/g; "
    );
    expect("true && false; echo $?", "1\n", 0);
    expect("false || true", "", 0);
    // grep
    expect(&format!("{pre}grep -n hello f"), "1:hello world\n", 0);
    expect(
        &format!("{pre}grep -i HELLO f"),
        "hello world\nHello again\n",
        0,
    );
    expect(&format!("{pre}grep -v -i hello f"), "bye\n", 0);
    expect(&format!("{pre}cat f | grep bye"), "bye\n", 0);
    expect(
        &format!("{pre}grep -r hello ."),
        "./f:hello world\n./s/g:hello deep\n",
        0,
    );
    expect(&format!("{pre}grep -rl hello"), "f\ns/g\n", 0);
    expect(
        &format!("{pre}grep hello f s/g"),
        "f:hello world\ns/g:hello deep\n",
        0,
    );
    expect(&format!("{pre}grep nothing f"), "", 1);
    let c = sh(&format!("{pre}grep x /nope s"));
    check!(
        c.code == 2 && text(&c).contains("is a directory"),
        "{:?}",
        text(&c)
    );
    // head, tail, wc
    expect(
        "tests child:yes 100000 | head -n 2 | wc -l; tests child:yes 100000 | head -2 | grep -v yes",
        "      2\n",
        1,
    );
    expect("tests child:yes 0 | head -1 | wc -l", "      1\n", 0);
    expect(&format!("{pre}tail -n 2 f"), "Hello again\nbye\n", 0);
    expect(&format!("{pre}cat f | tail -1"), "bye\n", 0);
    expect(
        &format!("{pre}head -1 f s/g"),
        "==> f <==\nhello world\n\n==> s/g <==\nhello deep\n",
        0,
    );
    expect(&format!("{pre}cat f | wc"), "      3       5      28\n", 0);
    expect(
        &format!("{pre}wc -l f s/g"),
        "      3 f\n      1 s/g\n      4 total\n",
        0,
    );
    // find
    expect(&format!("{pre}find . -name 'g*'"), "./s/g\n", 0);
    expect(&format!("{pre}find -type d"), ".\n./s\n", 0);
    expect(&format!("{pre}find {d}/s"), &format!("{d}/s\n{d}/s/g\n"), 0);
    // env
    expect("export ZZ=9; Y=1 env | grep ZZ=", "ZZ=9\n", 0);
    let _ = fs::remove_dir_all(&d);
}
