//! The agent (`/bin/agent`) against the hermetic fake model server (`xtask/src/fakemodel.rs`,
//! its port on the command line as `agenttest=PORT`), straight to it (no relay), in both
//! wire formats: a text answer; a tool round trip that reads, writes, edits, lists and
//! searches a scratch workspace; escapes refused; permission refused in `-p` mode; every
//! error case; output truncation; a run timeout; cancellation of a stream and of a tool;
//! an interactive session with an approval; `--continue`. Without the server (or a NIC):
//! `skipped`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::abi::signals;
use vibe_rt::channel::Channel;
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::process::{Command, Process};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tty::{Control, Notice, WinSize};
use vibe_rt::{Error, fs, net, println, sysinfo};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[
    Test {
        name: "agent::text_answer",
        f: text_answer,
    },
    Test {
        name: "agent::tool_round_trip",
        f: tool_round_trip,
    },
    Test {
        name: "agent::escapes_refused",
        f: escapes_refused,
    },
    Test {
        name: "agent::permission_refused_non_interactive",
        f: permission_refused,
    },
    Test {
        name: "agent::errors",
        f: errors,
    },
    Test {
        name: "agent::output_truncation_and_timeout",
        f: truncation,
    },
    Test {
        name: "agent::cancellation",
        f: cancellation,
    },
    Test {
        name: "agent::interactive_approval_and_continue",
        f: interactive,
    },
];

const PROVIDERS: [&str; 2] = ["anthropic", "deepseek"];

/// The fake model server's port, if this run has it and a configured NIC.
fn server() -> Option<u16> {
    let i = net::interface().ok()?;
    if !i.present || i.addr.is_none() {
        println!("  skipped: no configured network interface");
        return None;
    }
    let c = sysinfo::cmdline().ok()?;
    let p = c
        .split_whitespace()
        .find_map(|t| t.strip_prefix("agenttest="))
        .and_then(|v| v.parse().ok());
    if p.is_none() {
        println!("  skipped: no fake model server (agenttest= not on the command line)");
    }
    p
}

/// A fresh scratch workspace under /data.
fn workspace(name: &str) -> Option<String> {
    if !fs::exists("/data") {
        println!("  skipped: no /data");
        return None;
    }
    let w = format!("/data/agenttest/{name}");
    let _ = fs::remove_dir_all(&w);
    fs::create_dir_all(&w).unwrap();
    Some(w)
}

/// A running agent with channels as its terminal.
struct Run {
    p: Process,
    input: Channel,
    out: Channel,
    ctl: Control,
    text: String,
}

fn spawn(args: &[&str]) -> Run {
    let (input, child_in) = Channel::create().unwrap();
    let (out, child_out) = Channel::create().unwrap();
    let (ctl, child_ctl) = Control::pair().unwrap();
    let _ = ctl.send(Notice::WinSize(WinSize {
        cols: 100,
        rows: 30,
        width_px: 0,
        height_px: 0,
    }));
    let p = Command::new("/bin/agent")
        .args(args.iter().copied())
        .handle(child_in.into_handle())
        .handle(child_out.into_handle())
        .handle(child_ctl)
        .spawn()
        .expect("spawn /bin/agent");
    Run {
        p,
        input,
        out,
        ctl,
        text: String::new(),
    }
}

impl Run {
    /// Reads output until it contains `want` (or the program exits, or `secs`).
    fn until(&mut self, want: &str, secs: u64) -> bool {
        let deadline = Some(Instant::after(Duration::from_secs(secs)));
        let mut buf = Vec::new();
        let mut hs = Vec::new();
        loop {
            while self.out.read(&mut buf, &mut hs).is_ok() {
                self.text.push_str(&String::from_utf8_lossy(&buf));
            }
            if self.text.contains(want) {
                return true;
            }
            let mut items = [
                wait_item(&self.out, signals::READABLE | signals::PEER_CLOSED),
                wait_item(&self.p, signals::TERMINATED),
            ];
            match wait_many(&mut items, deadline) {
                Err(Error::TIMED_OUT) => return false,
                Err(_) => return false,
                Ok(_) => {}
            }
            if items[0].observed & signals::READABLE == 0 && items[1].observed != 0 {
                // Exited and nothing more to read.
                while let Ok(()) = self.out.read(&mut buf, &mut hs) {
                    self.text.push_str(&String::from_utf8_lossy(&buf));
                }
                return self.text.contains(want);
            }
        }
    }

    /// Waits for the exit (reading the rest of the output); returns the exit code.
    fn finish(&mut self, secs: u64) -> i64 {
        self.until("\u{0}never", secs);
        match self
            .p
            .wait_deadline(Some(Instant::after(Duration::from_secs(2))))
        {
            Ok(c) => c,
            Err(_) => {
                let _ = self.p.kill();
                crate::fail(
                    file!(),
                    line!(),
                    format_args!("agent did not exit; output:\n{}", self.text),
                );
            }
        }
    }

    fn send(&self, s: &str) {
        self.input.write(s.as_bytes(), &mut Vec::new()).unwrap();
    }
}

/// `agent -p PROMPT` against the fake server; returns (exit code, output).
fn print(
    port: u16,
    provider: &str,
    model: &str,
    ws: &str,
    prompt: &str,
    extra: &[&str],
) -> (i64, String) {
    let ep = format!("http://10.0.2.2:{port}");
    let mut args = alloc::vec![
        "-p",
        prompt,
        "--endpoint",
        &ep,
        "--provider",
        provider,
        "--model",
        model,
        "--workspace",
        ws
    ];
    args.extend_from_slice(extra);
    let mut r = spawn(&args);
    let code = r.finish(60);
    (code, core::mem::take(&mut r.text))
}

fn text_answer() {
    let Some(port) = server() else { return };
    let Some(ws) = workspace("text") else { return };
    for p in PROVIDERS {
        let (code, out) = print(
            port,
            p,
            "fake",
            &ws,
            "say Hello from the fake model.\\nSecond line.",
            &[],
        );
        check_eq!(code, 0);
        check!(
            out.contains("Hello from the fake model.\nSecond line."),
            "{}: {:?}",
            p,
            out
        );
        // No reasoning in -p output: only the answer.
        check!(!out.contains("reasoning for step"), "{}: {:?}", p, out);
    }
}

fn tool_round_trip() {
    let Some(port) = server() else { return };
    for p in PROVIDERS {
        let Some(ws) = workspace(p) else { return };
        fs::write(&format!("{ws}/in.txt"), "hello").unwrap();
        fs::create_dir_all(&format!("{ws}/sub/deeper")).unwrap();
        fs::write(
            &format!("{ws}/sub/deeper/notes.txt"),
            "one\nneedle here\nthree\n",
        )
        .unwrap();
        let script = concat!(
            r#"call read {"path":"in.txt"} ;; "#,
            r#"call write {"path":"out/out.txt","content":"copied: hello\nsecond line\n"} ;; "#,
            r#"call edit {"path":"out/out.txt","old_text":"copied","new_text":"edited"} ;; "#,
            r#"call list {} ;; "#,
            r#"call search {"pattern":"needle"} ;; "#,
            r#"echo + call run {"command":"echo one two three | wc -w && pwd && cat in.txt > copy.txt && cat copy.txt"} ;; "#,
            r#"echo + say Done."#
        );
        let (code, out) = print(port, p, "fake", &ws, script, &["--yes"]);
        check_eq!(code, 0);
        // The shell ran in the workspace: a pipeline, &&, a redirection.
        check!(
            out.contains(&format!("3\n{ws}\nhello\n[exit status 0]Done.")),
            "{}: shell: {:?}",
            p,
            out
        );
        let got = fs::read_to_string(&format!("{ws}/out/out.txt")).unwrap_or_default();
        check_eq!(got.as_str(), "edited: hello\nsecond line\n");
        for want in [
            "* read in.txt\n  -> hello\n",
            "* write out/out.txt (26 bytes)\n  -> created out/out.txt (26 bytes)\n",
            "* edit out/out.txt (-1 +1 lines)\n  -> edited out/out.txt (26 -> 26 bytes)\n",
            "* list .\n  -> in.txt  5 (+2 lines)\n",
            "* search 'needle' in .\n  -> sub/deeper/notes.txt:2: needle here\n",
            "result: sub/deeper/notes.txt:2: needle here\n",
            "* run echo one two three | wc -w && pwd && cat in.txt > copy.txt && cat copy.txt\n",
        ] {
            check!(out.contains(want), "{}: missing {:?} in {:?}", p, want, out);
        }
    }
}

fn escapes_refused() {
    let Some(port) = server() else { return };
    let Some(ws) = workspace("escapes") else {
        return;
    };
    for p in PROVIDERS {
        let script = concat!(
            r#"call read {"path":"../escapes-secret"} ;; "#,
            r#"call read {"path":"/etc/hosts"} ;; "#,
            r#"call write {"path":"/data/agent-escape.txt","content":"x"} ;; "#,
            r#"call list {"path":"a/../../.."} ;; "#,
            r#"echo"#
        );
        let (code, out) = print(port, p, "fake", &ws, script, &["--yes"]);
        check_eq!(code, 0);
        // Each refused call is shown, and the last error went back to the model (echoed).
        check_eq!(out.matches("path is outside the workspace").count(), 4 + 1);
        check!(!fs::exists("/data/agent-escape.txt"));
    }
}

fn permission_refused() {
    let Some(port) = server() else { return };
    let Some(ws) = workspace("perm") else { return };
    for p in PROVIDERS {
        let script = r#"call write {"path":"nope.txt","content":"x"} ;; call run {"command":"tests child:exit 0"} ;; echo"#;
        let (code, out) = print(port, p, "fake", &ws, script, &[]);
        check_eq!(code, 0);
        check!(!fs::exists(&format!("{ws}/nope.txt")));
        check!(
            out.contains("permission denied: write needs approval"),
            "{}: {:?}",
            p,
            out
        );
        check!(
            out.contains("permission denied: run needs approval"),
            "{}: {:?}",
            p,
            out
        );
    }
}

fn errors() {
    let Some(port) = server() else { return };
    let Some(ws) = workspace("errors") else {
        return;
    };
    for p in PROVIDERS {
        let (code, out) = print(port, p, "fake-429", &ws, "say after retries", &[]);
        check_eq!(code, 0);
        check!(
            out.contains("retrying in 1.0 s, attempt 1 of 4") && out.contains("after retries"),
            "{}: {:?}",
            p,
            out
        );
        let (code, out) = print(port, p, "fake-overload", &ws, "say ok", &[]);
        check_eq!(code, 0);
        check!(
            out.contains("overloaded") && out.contains("attempt 2 of 4"),
            "{}: {:?}",
            p,
            out
        );
        for (model, want) in [
            ("fake-429-always", "rate limited (HTTP 429)"),
            ("fake-spendcap", "spend limit reached (HTTP 429)"),
            ("fake-401", "authentication failed"),
            ("fake-500-noretry", "do not retry"),
            ("fake-malformed", "malformed"),
            ("fake-cut", "the stream was cut"),
            ("fake-error-event", "reported an error during the response"),
        ] {
            let (code, out) = print(port, p, model, &ws, "say never", &[]);
            check_eq!(code, 1);
            check!(out.contains(want), "{} {}: {:?}", p, model, out);
        }
    }
    // Nothing listens: a message that says what to do.
    let (code, out) = print(1, "deepseek", "fake", &ws, "say x", &[]);
    check_eq!(code, 1);
    check!(
        out.contains("cannot reach the relay at http://10.0.2.2:1")
            && out.contains("cargo xtask relay"),
        "{:?}",
        out
    );
    // No provider configured: the agent asks the server's /status.
    let ep = format!("http://10.0.2.2:{port}");
    let mut r = spawn(&[
        "-p",
        "say zero config",
        "--endpoint",
        &ep,
        "--workspace",
        &ws,
        "--model",
        "fake",
    ]);
    check_eq!(r.finish(30), 0);
    check!(r.text.contains("zero config"), "{:?}", r.text);
}

fn truncation() {
    let Some(port) = server() else { return };
    let Some(ws) = workspace("trunc") else { return };
    let big: String = (1..=5000).map(|i| format!("line {i}\n")).collect();
    fs::write(&format!("{ws}/big.txt"), &big).unwrap();
    for p in PROVIDERS {
        let script = concat!(
            r#"call run {"command":"tests child:yes 200000"} ;; "#,
            r#"echo + call read {"path":"big.txt"} ;; "#,
            r#"echo + call run {"command":"tests child:block","timeout":1} ;; "#,
            r#"echo + call run {"command":"nosuchprogram"} ;; "#,
            r#"echo"#
        );
        let (code, out) = print(port, p, "fake", &ws, script, &["--yes"]);
        check_eq!(code, 0);
        check!(
            out.contains("bytes omitted ...]") && out.contains("[exit status 0]"),
            "{}: run output not bounded: {:.300}",
            p,
            out
        );
        check!(out.len() < 120_000, "{}: {} bytes of output", p, out.len());
        check!(
            out.contains("[lines 1-2000 of 5000; continue with offset=2001]"),
            "{}: read not bounded",
            p
        );
        check!(
            out.contains("[stopped after the 1 s timeout]"),
            "{}: timeout",
            p
        );
        check!(out.contains("nosuchprogram: command not found"), "{}", p);
    }
}

fn cancellation() {
    let Some(port) = server() else { return };
    let Some(ws) = workspace("cancel") else {
        return;
    };
    let ep = format!("http://10.0.2.2:{port}");
    for p in PROVIDERS {
        // During a slow stream.
        let long =
            "say one two three four five six seven eight nine ten eleven twelve thirteen fourteen";
        let mut r = spawn(&[
            "-p",
            long,
            "--endpoint",
            &ep,
            "--provider",
            p,
            "--model",
            "fake-slow",
            "--workspace",
            &ws,
        ]);
        check!(r.until("one", 20), "{}: no streamed text: {:?}", p, r.text);
        r.ctl.send(Notice::Interrupt).unwrap();
        check_eq!(r.finish(10), 130);
        check!(
            r.text.contains("agent: cancelled") && !r.text.contains("fourteen"),
            "{}: {:?}",
            p,
            r.text
        );
        // During a tool: the program is killed, the agent stops.
        let mut r = spawn(&[
            "-p",
            r#"call run {"command":"tests child:block"} ;; say never"#,
            "--endpoint",
            &ep,
            "--provider",
            p,
            "--model",
            "fake",
            "--workspace",
            &ws,
            "--yes",
        ]);
        check!(
            r.until("* run tests child:block", 20),
            "{}: {:?}",
            p,
            r.text
        );
        vibe_rt::time::sleep(Duration::from_millis(200));
        let t0 = Instant::now();
        r.ctl.send(Notice::Interrupt).unwrap();
        check_eq!(r.finish(10), 130);
        check!(t0.elapsed() < Duration::from_secs(3), "slow to cancel");
        check!(
            r.text.contains("interrupted by the user") && !r.text.contains("never"),
            "{}: {:?}",
            p,
            r.text
        );
        // A server that hangs: Ctrl-C still answers at once.
        let mut r = spawn(&[
            "-p",
            "say x",
            "--endpoint",
            &ep,
            "--provider",
            p,
            "--model",
            "fake-hang",
            "--workspace",
            &ws,
        ]);
        vibe_rt::time::sleep(Duration::from_millis(800));
        r.ctl.send(Notice::Interrupt).unwrap();
        check_eq!(r.finish(10), 130);
    }
}

fn interactive() {
    let Some(port) = server() else { return };
    let ep = format!("http://10.0.2.2:{port}");
    for p in PROVIDERS {
        let Some(ws) = workspace(&format!("interactive-{p}")) else {
            return;
        };
        let mut r = spawn(&[
            "--endpoint",
            &ep,
            "--provider",
            p,
            "--model",
            "fake",
            "--workspace",
            &ws,
        ]);
        check!(r.until("32m>", 20), "{}: no prompt: {:?}", p, r.text);
        check_eq!(
            r.ctl.try_recv().ok().flatten(),
            Some(Notice::CatchInterrupt(true))
        );
        r.send(r#"call write {"path":"i.txt","content":"typed"} ;; echo ;; say second turn ;; say resumed"#);
        r.send("\r");
        check!(
            r.until("[y]es / [a]lways / [n]o, then Enter: ", 20),
            "{}: no approval question: {:?}",
            p,
            r.text
        );
        // DeepSeek streams its reasoning text; Anthropic thinking is omitted by default.
        check!(
            r.text.contains("reasoning for step 0") == (p == "deepseek"),
            "{}: reasoning not shown: {:?}",
            p,
            r.text
        );
        r.send("a\r");
        check!(
            r.until("result: created i.txt (5 bytes)", 20),
            "{}: {:?}",
            p,
            r.text
        );
        let written = fs::read_to_string(&format!("{ws}/i.txt")).unwrap_or_default();
        check_eq!(written.as_str(), "typed");
        // Ctrl-C at the prompt: the line is cancelled, the program stays.
        check!(r.until(" out]", 10));
        r.send("half a line");
        r.ctl.send(Notice::Interrupt).unwrap();
        check!(r.until("^C", 10));
        r.send("next\r");
        check!(r.until("second turn", 20), "{}: {:?}", p, r.text);
        r.send("/usage\r");
        check!(r.until("3 requests:", 10), "{}: {:?}", p, r.text);
        r.send("\x04");
        check_eq!(r.finish(10), 0);
        check!(r.text.contains("agent --continue resumes it"));
        // --continue: the same conversation, one step further.
        let (code, out) = print(port, p, "fake", &ws, "and now?", &["--continue"]);
        check_eq!(code, 0);
        check!(
            out.contains("continuing /data/agent/sessions/") && out.contains("resumed"),
            "{}: {:?}",
            p,
            out
        );
    }
}
