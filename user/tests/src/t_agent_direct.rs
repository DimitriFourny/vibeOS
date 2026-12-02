//! The agent's direct path: a key in the protected store, HTTPS straight to the origin it is
//! bound to (no relay), against the fake model behind real TLS 1.3 (`xtask/src/tlsfront.rs`,
//! its port as `agenttls=PORT`; the guest reaches it as `tls.test`, certified by the
//! throw-away test CA). xtask stores fake keys for both providers, bound to
//! `https://tls.test:PORT`, in the test disk before the boot; these tests read them back (the
//! suite holds the store's capability) to check where they go and where they never appear.
//! After the run xtask checks, on the host, that the front received exactly those keys and
//! that the plain fake model received none, and scans the serial log and every file of the
//! disk for them. Without the front (no OpenSSL 3+), without a NIC, or without entropy (the
//! last one checks the agent fails closed instead): `skipped`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::abi::{rights, signals};
use vibe_rt::channel::Channel;
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::process::{Command, Process};
use vibe_rt::secret::{LAUNCH_RIGHTS, SecretBuf, SecretKeeper};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tty::{Control, Notice, WinSize};
use vibe_rt::{Error, Handle, fs, net, println, sysinfo};

use crate::{Test, check, check_eq};

pub static TESTS: &[Test] = &[
    Test {
        name: "agent_direct::answers_over_tls",
        f: answers_over_tls,
    },
    Test {
        name: "agent_direct::cut_streams_fail",
        f: cut_streams_fail,
    },
    Test {
        name: "agent_direct::redirect_refused",
        f: redirect_refused,
    },
    Test {
        name: "agent_direct::key_goes_nowhere_else",
        f: key_goes_nowhere_else,
    },
    Test {
        name: "agent_direct::without_the_capability",
        f: without_capability,
    },
    Test {
        name: "agent_direct::key_commands",
        f: key_commands,
    },
    Test {
        name: "agent_direct::interactive_banner",
        f: interactive_banner,
    },
    Test {
        name: "agent_direct::killed_mid_request",
        f: killed_mid_request,
    },
    Test {
        name: "agent_direct::image_roots_only",
        f: image_roots_only,
    },
    Test {
        name: "agent_direct::server_echo_redacted",
        f: server_echo_redacted,
    },
    Test {
        name: "agent_direct::hidden_prompt_leftovers",
        f: hidden_prompt_leftovers,
    },
    Test {
        name: "agent_direct::fails_closed_without_entropy",
        f: no_entropy,
    },
];

const PROVIDERS: [&str; 2] = ["anthropic", "deepseek"];

fn cmdline_value(key: &str) -> Option<String> {
    let c = sysinfo::cmdline().ok()?;
    c.split_whitespace()
        .find_map(|t| t.strip_prefix(key))
        .map(String::from)
}

fn norng() -> bool {
    sysinfo::cmdline().is_ok_and(|c| c.split_whitespace().any(|t| t == "norng"))
}

/// The TLS front's port, if this run has it, a configured NIC and entropy.
fn front() -> Option<u16> {
    if norng() {
        println!("  skipped: no entropy source (see fails_closed_without_entropy)");
        return None;
    }
    let i = net::interface().ok()?;
    if !i.present || i.addr.is_none() {
        println!("  skipped: no configured network interface");
        return None;
    }
    let p = cmdline_value("agenttls=").and_then(|v| v.parse().ok());
    if p.is_none() {
        println!("  skipped: no TLS front (agenttls= not on the command line: no OpenSSL 3+?)");
    }
    p
}

fn plain_port() -> Option<u16> {
    cmdline_value("agenttest=").and_then(|v| v.parse().ok())
}

fn keeper() -> Option<SecretKeeper> {
    let res = crate::t_polish::resource()?;
    SecretKeeper::from_handle(res.duplicate(LAUNCH_RIGHTS).ok()?).ok()
}

/// What the launcher hands the agent: a resource with exactly `BASIC | SECRETS`.
fn capability() -> Handle {
    crate::t_polish::resource()
        .unwrap()
        .duplicate(LAUNCH_RIGHTS)
        .unwrap()
}

/// The fake key stored for `p` (read through the store).
fn stored_key(k: &SecretKeeper, p: &str) -> Option<SecretBuf> {
    let rec = k.read(p).ok()?;
    let r = vibe_agent::keystore::parse(rec.as_slice(), p).ok()?;
    let mut key = SecretBuf::with_capacity(r.key.len());
    let _ = key.push(r.key);
    Some(key)
}

fn workspace(name: &str) -> Option<String> {
    if !fs::exists("/data") {
        println!("  skipped: no /data");
        return None;
    }
    let w = format!("/data/agenttest/direct-{name}");
    let _ = fs::remove_dir_all(&w);
    fs::create_dir_all(&w).unwrap();
    Some(w)
}

struct Run {
    p: Process,
    input: Channel,
    out: Channel,
    ctl: Control,
    text: String,
}

/// `/bin/agent` with a terminal's channels and, when `cap`, the store's capability after
/// them (as the terminal passes it).
fn spawn(args: &[&str], cap: bool) -> Run {
    let (input, child_in) = Channel::create().unwrap();
    let (out, child_out) = Channel::create().unwrap();
    let (ctl, child_ctl) = Control::pair().unwrap();
    let _ = ctl.send(Notice::WinSize(WinSize {
        cols: 100,
        rows: 30,
        width_px: 0,
        height_px: 0,
    }));
    let mut cmd = Command::new("/bin/agent")
        .args(args.iter().copied())
        .handle(child_in.into_handle())
        .handle(child_out.into_handle())
        .handle(child_ctl);
    if cap {
        cmd = cmd.handle(capability());
    }
    let p = cmd.spawn().expect("spawn /bin/agent");
    Run {
        p,
        input,
        out,
        ctl,
        text: String::new(),
    }
}

impl Run {
    fn until(&mut self, want: &str, secs: u64) -> bool {
        self.until_after(0, want, secs)
    }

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

    /// Like [`Run::until`], looking only at the output after byte `from`.
    fn until_after(&mut self, from: usize, want: &str, secs: u64) -> bool {
        let deadline = Some(Instant::after(Duration::from_secs(secs)));
        let mut buf = Vec::new();
        let mut hs = Vec::new();
        let seen = |t: &str| t.get(from..).is_some_and(|t| t.contains(want));
        loop {
            while self.out.read(&mut buf, &mut hs).is_ok() {
                self.text.push_str(&String::from_utf8_lossy(&buf));
            }
            if seen(&self.text) {
                return true;
            }
            let mut items = [
                wait_item(&self.out, signals::READABLE | signals::PEER_CLOSED),
                wait_item(&self.p, signals::TERMINATED),
            ];
            if wait_many(&mut items, deadline).is_err() {
                return false;
            }
            if items[0].observed & signals::READABLE == 0 && items[1].observed != 0 {
                while let Ok(()) = self.out.read(&mut buf, &mut hs) {
                    self.text.push_str(&String::from_utf8_lossy(&buf));
                }
                return seen(&self.text);
            }
        }
    }

    fn send(&self, s: &str) {
        self.input.write(s.as_bytes(), &mut Vec::new()).unwrap();
    }
}

/// `agent -p PROMPT --provider P --model M --workspace WS [extra]` with the capability.
fn print(p: &str, model: &str, ws: &str, prompt: &str, extra: &[&str]) -> (i64, String) {
    let mut args = alloc::vec![
        "-p",
        prompt,
        "--provider",
        p,
        "--model",
        model,
        "--workspace",
        ws
    ];
    args.extend_from_slice(extra);
    let mut r = spawn(&args, true);
    let code = r.finish(90);
    (code, core::mem::take(&mut r.text))
}

fn answers_over_tls() {
    let Some(_) = front() else { return };
    let Some(k) = keeper() else {
        check!(false, "no SECRETS");
        return;
    };
    for p in PROVIDERS {
        check!(stored_key(&k, p).is_some(), "xtask stored no {} key", p);
        let Some(ws) = workspace(p) else { return };
        fs::write(&format!("{ws}/in.txt"), "hello").unwrap();
        // A text answer, a tool round trip, and a probe the model runs: the agent's children
        // hold no capability and no path reaches the store.
        let script = concat!(
            r#"call read {"path":"in.txt"} ;; "#,
            r#"echo + call run {"command":"tests child:secretprobe; env"} ;; "#,
            r#"echo + say Direct answer over TLS."#
        );
        let (code, out) = print(p, "fake", &ws, script, &["--yes"]);
        check_eq!(code, 0, "{}: {}", p, out);
        check!(out.contains("Direct answer over TLS."), "{}: {:?}", p, out);
        check!(out.contains("-> hello"), "{}: {:?}", p, out);
        check!(
            out.contains("secretprobe: no access") && !out.contains("reaches the store"),
            "{}: {:?}",
            p,
            out
        );
        // The key is in none of the outputs, nor in the child's environment (`env` above).
        let key = stored_key(&k, p).unwrap();
        check!(
            !contains(out.as_bytes(), key.as_slice()),
            "{}: key in output",
            p
        );
    }
    // Session files: never the key.
    scan_sessions(&k);
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

fn scan_sessions(k: &SecretKeeper) {
    let Ok(rd) = fs::read_dir("/data/agent/sessions") else {
        return;
    };
    for e in rd.flatten() {
        let path = format!("/data/agent/sessions/{}", e.name);
        let data = fs::read(&path).unwrap_or_default();
        for p in PROVIDERS {
            if let Some(key) = stored_key(k, p) {
                check!(!contains(&data, key.as_slice()), "{} key in {}", p, path);
            }
        }
    }
}

fn cut_streams_fail() {
    let Some(_) = front() else { return };
    let Some(ws) = workspace("cut") else { return };
    for p in PROVIDERS {
        for (model, want) in [
            // close_notify in the middle of the stream: a clean TLS end is not a finished
            // answer.
            ("fake-cut", "the stream was cut"),
            // The TCP connection cut in the middle, no close_notify.
            (
                "fake-cut-abrupt",
                "the connection broke in the middle of the response",
            ),
            // The HTTP body properly ended, but before the provider's end event.
            ("fake-cut-framed", "the stream was cut"),
        ] {
            let long = "say one two three four five six seven eight nine ten eleven twelve";
            let (code, out) = print(p, model, &ws, long, &[]);
            check_eq!(code, 1, "{} {}: {}", p, model, out);
            check!(out.contains(want), "{} {}: {:?}", p, model, out);
            check!(!out.contains("twelve"), "{} {}: {:?}", p, model, out);
        }
    }
}

fn redirect_refused() {
    let Some(_) = front() else { return };
    let Some(ws) = workspace("redirect") else {
        return;
    };
    for p in PROVIDERS {
        let (code, out) = print(p, "fake-redirect", &ws, "say never", &[]);
        check_eq!(code, 1, "{}: {}", p, out);
        check!(
            out.contains("redirect (HTTP 307)") && out.contains("not followed"),
            "{}: {:?}",
            p,
            out
        );
    }
}

fn key_goes_nowhere_else() {
    let Some(port) = front() else { return };
    let Some(k) = keeper() else { return };
    let Some(ws) = workspace("elsewhere") else {
        return;
    };
    // An explicit relay endpoint: the plain fake model answers, the key is not used (xtask
    // checks afterwards that the plain server received no credential at all).
    if let Some(plain) = plain_port() {
        let ep = format!("http://10.0.2.2:{plain}");
        for p in PROVIDERS {
            let (code, out) = print(p, "fake", &ws, "say via the relay", &["--endpoint", &ep]);
            check_eq!(code, 0, "{}: {}", p, out);
            check!(out.contains("via the relay"), "{}: {:?}", p, out);
        }
    }
    // An https endpoint is never configuration.
    let (code, out) = print(
        "anthropic",
        "fake",
        &ws,
        "say x",
        &["--endpoint", &format!("https://tls.test:{port}")],
    );
    check_eq!(code, 2, "{}", out);
    // A key bound to another origin (other.test: same server, a certificate for other names):
    // the handshake refuses it, so the key is never sent (the front checks no request
    // arrived with it).
    let saved = k.read("anthropic").unwrap();
    let key = stored_key(&k, "anthropic").unwrap();
    let origin =
        vibe_agent::keystore::Origin::parse(&format!("https://other.test:{port}")).unwrap();
    let mut rec = SecretBuf::with_capacity(vibe_agent::keystore::record_len(
        vibe_agent::ProviderId::Anthropic,
        &origin,
        key.as_slice(),
    ));
    vibe_agent::keystore::encode(
        vibe_agent::ProviderId::Anthropic,
        &origin,
        key.as_slice(),
        rec.vec_mut(),
    )
    .unwrap();
    k.write("anthropic", rec.as_slice()).unwrap();
    let (code, out) = print("anthropic", "fake", &ws, "say never", &[]);
    check_eq!(code, 1, "{}", out);
    check!(
        out.contains("certificate presented for other.test is for another name")
            && out.contains("the key was not sent"),
        "{:?}",
        out
    );
    k.write("anthropic", saved.as_slice()).unwrap();
    // Restored: direct again.
    let (code, out) = print("anthropic", "fake", &ws, "say back again", &[]);
    check_eq!(code, 0, "{}", out);
}

fn without_capability() {
    if !fs::exists("/data") {
        return;
    }
    // `agent key` refuses; the store stays unreachable to it.
    for args in [
        &["key", "status"][..],
        &["key", "remove", "anthropic", "--yes"][..],
    ] {
        let mut r = spawn(args, false);
        check_eq!(r.finish(20), 1, "{:?}", r.text);
        check!(
            r.text.contains("no access to the key store"),
            "{:?}",
            r.text
        );
    }
    // A capability-less run uses the relay; nothing listens at port 1: the message says so and
    // where a stored key can be used.
    let Some(ws) = workspace("nocap") else { return };
    let net_up = net::interface().is_ok_and(|i| i.present && i.addr.is_some());
    let mut r = spawn(
        &[
            "-p",
            "say x",
            "--endpoint",
            "http://10.0.2.2:1",
            "--provider",
            "anthropic",
            "--model",
            "fake",
            "--workspace",
            &ws,
        ],
        false,
    );
    check_eq!(r.finish(90), 1);
    check!(
        !net_up || r.text.contains("cannot reach the relay"),
        "{:?}",
        r.text
    );
    // A resource without SECRETS is not taken for the capability.
    let res = crate::t_polish::resource().unwrap();
    let other = res.duplicate(rights::BASIC | rights::OPEN_PROCESS).unwrap();
    let (input, child_in) = Channel::create().unwrap();
    let (out, child_out) = Channel::create().unwrap();
    let p = Command::new("/bin/agent")
        .args(["key", "status"])
        .handle(child_in.into_handle())
        .handle(child_out.into_handle())
        .handle(other)
        .spawn()
        .unwrap();
    drop(input);
    check_eq!(
        p.wait_deadline(Some(Instant::after(Duration::from_secs(20)))),
        Ok(1)
    );
    drop(out);
}

fn key_commands() {
    let Some(port) = front() else { return };
    let Some(k) = keeper() else { return };
    let saved = k.read("deepseek").unwrap();
    let old = stored_key(&k, "deepseek").unwrap();
    // status: provider, origin, fingerprint; never the key.
    let mut r = spawn(&["key", "status"], true);
    check_eq!(r.finish(20), 0, "{}", r.text);
    let fp = vibe_agent::keystore::fingerprint(old.as_slice());
    check!(
        r.text.contains(&format!(
            "deepseek: key stored, sent only to https://tls.test:{port}, SHA-256 {fp}"
        )),
        "{:?}",
        r.text
    );
    check!(!contains(r.text.as_bytes(), old.as_slice()));
    // set: typed at the hidden prompt (backspace edits it), never echoed.
    let new_key = "sk-fake-typed-key-0123456789";
    let mut r = spawn(
        &[
            "key",
            "set",
            "deepseek",
            &format!("https://tls.test:{port}"),
            "--yes",
        ],
        true,
    );
    check!(r.until("typing is hidden", 20), "{:?}", r.text);
    r.send("sk-fake-typed-key-0123456789X\x7f\r");
    check_eq!(r.finish(20), 0, "{}", r.text);
    check!(r.text.contains("stored the deepseek key"), "{:?}", r.text);
    check!(!r.text.contains("typed-key"), "echoed: {:?}", r.text);
    let got = stored_key(&k, "deepseek").unwrap();
    check_eq!(got.as_slice().to_vec(), new_key.as_bytes().to_vec());
    // A bad key (with a space) is refused without printing it.
    let mut r = spawn(&["key", "set", "deepseek", "--yes"], true);
    check!(r.until("typing is hidden", 20));
    r.send("bad key with spaces\r");
    check_eq!(r.finish(20), 1, "{}", r.text);
    check!(
        r.text.contains("not stored") && !r.text.contains("with spaces"),
        "{:?}",
        r.text
    );
    // Ctrl-C at the prompt: nothing stored.
    let mut r = spawn(&["key", "set", "deepseek", "--yes"], true);
    check!(r.until("typing is hidden", 20));
    r.send("sk-partial");
    r.ctl.send(Notice::Interrupt).unwrap();
    check_eq!(r.finish(20), 0, "{}", r.text);
    check!(r.text.contains("nothing stored"), "{:?}", r.text);
    check_eq!(
        stored_key(&k, "deepseek").unwrap().as_slice().to_vec(),
        new_key.as_bytes().to_vec()
    );
    // remove, then status says so.
    let mut r = spawn(&["key", "remove", "deepseek", "--yes"], true);
    check_eq!(r.finish(20), 0, "{}", r.text);
    check_eq!(k.read("deepseek").map(|_| ()), Err(Error::NOT_FOUND));
    let mut r = spawn(&["key", "status"], true);
    check_eq!(r.finish(20), 0);
    check!(r.text.contains("deepseek: no key stored"), "{:?}", r.text);
    // Back as xtask stored it.
    k.write("deepseek", saved.as_slice()).unwrap();
}

fn interactive_banner() {
    let Some(port) = front() else { return };
    let Some(ws) = workspace("banner") else {
        return;
    };
    let mut r = spawn(
        &[
            "--provider",
            "anthropic",
            "--model",
            "fake",
            "--workspace",
            &ws,
        ],
        true,
    );
    check!(
        r.until(&format!("via https://tls.test:{port} (stored key)"), 20),
        "{:?}",
        r.text
    );
    check!(r.until("32m>", 10));
    r.send("/key status\r");
    check!(r.until("anthropic: key stored", 10), "{:?}", r.text);
    r.send("say interactive direct\r");
    check!(r.until("interactive direct", 30), "{:?}", r.text);
    r.send("\x04");
    check_eq!(r.finish(10), 0);
    // agent.conf naming the relay: used, and the banner says the stored key is not.
    if let Some(plain) = plain_port() {
        let _ = fs::create_dir_all("/data/etc");
        let had = fs::read("/data/etc/agent.conf").ok();
        fs::write(
            "/data/etc/agent.conf",
            format!("endpoint = http://10.0.2.2:{plain}\n").as_bytes(),
        )
        .unwrap();
        let mut r = spawn(
            &[
                "--provider",
                "anthropic",
                "--model",
                "fake",
                "--workspace",
                &ws,
            ],
            true,
        );
        check!(
            r.until("the stored anthropic key is NOT used", 20),
            "{:?}",
            r.text
        );
        check!(r.text.contains(&format!("http://10.0.2.2:{plain}")));
        r.send("\x04");
        check_eq!(r.finish(10), 0);
        match had {
            Some(b) => fs::write("/data/etc/agent.conf", &b).unwrap(),
            None => fs::remove_file("/data/etc/agent.conf").unwrap(),
        }
    }
}

fn killed_mid_request() {
    let Some(_) = front() else { return };
    let Some(ws) = workspace("killed") else {
        return;
    };
    // The key is in the agent's memory while the request runs: killing it there must not
    // put it anywhere (xtask scans the serial log and the disk afterwards).
    for p in PROVIDERS {
        let r = spawn(
            &[
                "-p",
                "say x",
                "--provider",
                p,
                "--model",
                "fake-hang",
                "--workspace",
                &ws,
            ],
            true,
        );
        vibe_rt::time::sleep(Duration::from_millis(700));
        r.p.kill().unwrap();
        check_eq!(
            r.p.wait_deadline(Some(Instant::after(Duration::from_secs(10)))),
            Ok(vibe_rt::abi::EXIT_KILLED)
        );
    }
}

fn no_entropy() {
    if !norng() {
        println!("  skipped: this machine has an entropy source");
        return;
    }
    let Some(ws) = workspace("norng") else { return };
    let t0 = Instant::now();
    let (code, out) = print("anthropic", "fake", &ws, "say x", &[]);
    check_eq!(code, 1, "{}", out);
    check!(out.contains("no entropy source"), "{:?}", out);
    check!(t0.elapsed() < Duration::from_secs(30), "slow to fail");
}

/// The marker of input that must never reach the model, the output or a session file (xtask
/// also fails the run if a request to the fake model or the TLS front carries it).
const LEAK: &str = "LEAKMARK";

/// After the hidden key prompt, nothing typed or pasted is taken as a prompt: a leading line
/// break, a second pasted line, a Ctrl-C in a paste (byte or notice), a paste split across
/// messages; a bracketed paste is taken whole.
fn hidden_prompt_leftovers() {
    let Some(_) = front() else { return };
    let Some(k) = keeper() else { return };
    let Some(ws) = workspace("leftover") else {
        return;
    };
    let saved = k.read("deepseek").unwrap();
    let quiet = || vibe_rt::time::sleep(Duration::from_millis(400));
    let mut r = spawn(
        &[
            "--provider",
            "deepseek",
            "--model",
            "fake",
            "--workspace",
            &ws,
        ],
        true,
    );
    check!(r.until("32m>", 20), "{:?}", r.text);
    let ask = |r: &mut Run| -> usize {
        let at = r.text.len();
        r.send("/key set deepseek\r");
        check!(r.until_after(at, "typing is hidden", 10), "{:?}", r.text);
        r.text.len()
    };
    // 1. A leading line break (the review's probe): an empty key, the paste's rest dropped.
    let at = ask(&mut r);
    r.send("\rsk-fake-LEAKMARK1-0123456789\r");
    check!(r.until_after(at, "not stored", 10), "{:?}", r.text);
    quiet();
    // 2. Two lines in one paste: the first is the key, the second is dropped.
    let at = ask(&mut r);
    r.send("sk-fake-firstline-0123456789\nsk-fake-LEAKMARK2-0123456789\n");
    check!(
        r.until_after(at, "stored the deepseek key", 10),
        "{:?}",
        r.text
    );
    check_eq!(
        stored_key(&k, "deepseek").unwrap().as_slice().to_vec(),
        b"sk-fake-firstline-0123456789".to_vec()
    );
    quiet();
    // 3. Ctrl-C inside a paste, as a byte and as the terminal's notice.
    let at = ask(&mut r);
    r.send("sk-fake-part\x03sk-fake-LEAKMARK3-0123456789\r");
    check!(r.until_after(at, "nothing stored", 10), "{:?}", r.text);
    quiet();
    let at = ask(&mut r);
    r.send("sk-fake-part");
    r.ctl.send(Notice::Interrupt).unwrap();
    r.send("sk-fake-LEAKMARK3b-0123456789\r");
    check!(r.until_after(at, "nothing stored", 10), "{:?}", r.text);
    quiet();
    // 4. A paste split across messages: the line break, then the rest a little later.
    let at = ask(&mut r);
    r.send("\r");
    vibe_rt::time::sleep(Duration::from_millis(100));
    r.send("sk-fake-LEAKMARK4-0123456789\r");
    check!(r.until_after(at, "not stored", 10), "{:?}", r.text);
    quiet();
    // 5. A bracketed paste with line breaks around the key: taken whole.
    let at = ask(&mut r);
    r.send("\x1b[200~\r\nsk-fake-bracketed-0123456789\r\n\x1b[201~\r");
    check!(
        r.until_after(at, "stored the deepseek key", 10),
        "{:?}",
        r.text
    );
    check_eq!(
        stored_key(&k, "deepseek").unwrap().as_slice().to_vec(),
        b"sk-fake-bracketed-0123456789".to_vec()
    );
    quiet();
    // 6. Two lines in a bracketed paste: not a key.
    let at = ask(&mut r);
    r.send("\x1b[200~sk-fake-aaaa-0123456789\nsk-fake-LEAKMARK6-0123\x1b[201~\r");
    check!(r.until_after(at, "not stored", 10), "{:?}", r.text);
    quiet();
    // Input is taken again once it has been quiet (with the key xtask stored back).
    k.write("deepseek", saved.as_slice()).unwrap();
    let at = r.text.len();
    r.send("say input taken again\r");
    check!(r.until_after(at, "input taken again", 30), "{:?}", r.text);
    r.send("\x04");
    check_eq!(r.finish(10), 0);
    check!(
        !r.text.contains(LEAK),
        "a leftover reached the output: {:?}",
        r.text
    );
    // The command-line form behaves the same.
    let mut c = spawn(&["key", "set", "deepseek", "--yes"], true);
    check!(c.until("typing is hidden", 10));
    c.send("\rsk-fake-LEAKMARK7-0123456789\r");
    check_eq!(c.finish(20), 1, "{}", c.text);
    check!(!c.text.contains(LEAK), "{:?}", c.text);
    // No session file holds a leftover.
    if let Ok(rd) = fs::read_dir("/data/agent/sessions") {
        for e in rd.flatten() {
            let d = fs::read(&format!("/data/agent/sessions/{}", e.name)).unwrap_or_default();
            check!(!contains(&d, LEAK.as_bytes()), "leftover in {}", e.name);
        }
    }
}

/// Rewrites the record of `p` with the same key bound to `origin`; returns the old record.
fn rebind(k: &SecretKeeper, p: &str, origin: &str) -> SecretBuf {
    let saved = k.read(p).unwrap();
    let key = stored_key(k, p).unwrap();
    let pid = vibe_agent::ProviderId::parse(p).unwrap();
    let origin = vibe_agent::keystore::Origin::parse(origin).unwrap();
    let mut rec = SecretBuf::with_capacity(vibe_agent::keystore::record_len(
        pid,
        &origin,
        key.as_slice(),
    ));
    vibe_agent::keystore::encode(pid, &origin, key.as_slice(), rec.vec_mut()).unwrap();
    k.write(p, rec.as_slice()).unwrap();
    saved
}

/// A keyed request trusts the image's roots only: a server certified by a CA that is only
/// among the user's certificates (`/data/etc/ssl/certs`, which any program can write) is
/// refused, the key not sent (xtask checks that server received no credential).
fn image_roots_only() {
    let Some(_) = front() else { return };
    let Some(port2) = cmdline_value("agenttls2=").and_then(|v| v.parse::<u16>().ok()) else {
        println!("  skipped: no second TLS front (agenttls2=)");
        return;
    };
    let Some(k) = keeper() else { return };
    let Some(ws) = workspace("userca") else {
        return;
    };
    let pem = fs::read("/data/agenttest-ca2.pem").expect("xtask put the second CA on the disk");
    let _ = fs::create_dir_all("/data/etc/ssl/certs");
    let ca = "/data/etc/ssl/certs/agenttest-ca2.pem";
    fs::write(ca, &pem).unwrap();
    // The user CA is in effect for ordinary HTTPS (a new process loads it): curl gets an
    // answer from that server...
    let p = Command::new("/bin/curl")
        .args(["-s", "-o"])
        .arg(&format!("{ws}/curl.out"))
        .arg(&format!("https://tls.test:{port2}/status"))
        .spawn()
        .unwrap();
    let curl = p.wait_deadline(Some(Instant::after(Duration::from_secs(30))));
    // ...but the agent's keyed request does not trust it.
    let saved = rebind(&k, "anthropic", &format!("https://tls.test:{port2}"));
    let (code, out) = print("anthropic", "fake", &ws, "say never", &[]);
    k.write("anthropic", saved.as_slice()).unwrap();
    fs::remove_file(ca).unwrap();
    check_eq!(curl, Ok(0), "curl with the user CA installed");
    check_eq!(code, 1, "{}", out);
    check!(
        out.contains("is not trusted by the system trust store")
            && out.contains("the key was not sent"),
        "{:?}",
        out
    );
}

/// A server that echoes the credential in an error body (final or retried): the key is
/// replaced by `[key]` in every message, never shown nor logged.
fn server_echo_redacted() {
    let Some(_) = front() else { return };
    let Some(k) = keeper() else { return };
    let Some(ws) = workspace("echo") else { return };
    for p in PROVIDERS {
        let key = stored_key(&k, p).unwrap();
        for model in ["fake-echo-key", "fake-echo-key-5xx"] {
            let (code, out) = print(p, model, &ws, "say never", &[]);
            check_eq!(code, 1, "{} {}: {}", p, model, out);
            check!(
                !contains(out.as_bytes(), key.as_slice()),
                "{} {}: the key is in the output",
                p,
                model
            );
            check!(out.contains("[key]"), "{} {}: {:?}", p, model, out);
        }
    }
    scan_sessions(&k);
}
