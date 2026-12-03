//! `cargo xtask e2e`, agent phase: the whole path with only a DeepSeek-format upstream,
//! as a person with only a DeepSeek key would use it — the desktop launcher's "Agent"
//! entry opens the terminal running `/bin/agent`, which asks the relay which provider it
//! serves (`/status`: DeepSeek only here, so no configuration names a provider), and the
//! relay forwards to the fake model server (`fakemodel`) through the host's curl.
//!
//! * the banner names deepseek / deepseek-flash and the relay;
//! * a typed prompt streams: the model's reasoning (dimmed) and text appear;
//! * the model asks to write a file: the approval prompt shows the call and the content,
//!   `y` approves it, the result line and the model's next answer (which saw the result)
//!   appear;
//! * a second prompt continues the same conversation: a free `read` (no question) returns
//!   what was written;
//! * `/exit` ends the program (the terminal window closes);
//! * on the disk afterwards: the file, the session log with both turns, `agent.conf` as
//!   written by the test (endpoint only).
//!
//! Then the direct path, through the fake model behind real TLS (`tlsfront`; skipped without
//! OpenSSL 3+), with the launcher's capability:
//!
//! * `/key set anthropic https://tls.test:PORT`: a confirmation for the custom origin, the key
//!   typed at a hidden prompt (never on the screen), stored; `/key status` shows its origin
//!   and fingerprint;
//! * with `agent.conf` (which names the relay) removed from the serial console, the Agent
//!   entry again: the banner names the origin and the stored key, a prompt is answered over
//!   TLS;
//! * from the serial console: a probe finds no way into the store (every handle number, the
//!   paths), and the terminal that ran the agent holds no more handles than a plain one (it
//!   moved the capability into the agent, kept no copy);
//! * afterwards, on the host: the key reached the TLS front in `x-api-key` and appears in no
//!   serial line, no screen dump and no file of the disk but its record.
//!
//! Screenshots: `target/e2e/agent-*.png`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use crate::e2e::{Report, shot};
use crate::e2e_net::{dump, has, type_line};
use crate::screenshot::Session;

/// The relay's port for this phase (set by `e2e::main` before the boot).
pub static RELAY_PORT: OnceLock<u16> = OnceLock::new();

/// The TLS front for the direct path (set by `e2e::main` when OpenSSL 3+ is there).
pub static FRONT: OnceLock<crate::tlsfront::TlsFront> = OnceLock::new();

/// The fake key typed in this run (letters, digits and dashes: typeable through QMP).
static FAKE_KEY: OnceLock<String> = OnceLock::new();

const DISK_MIB: u64 = 48;

fn disk_path(out: &Path) -> PathBuf {
    out.join("agent-disk.img")
}

/// A data disk whose `/etc/agent.conf` points the agent at the test relay (no provider:
/// the agent asks the relay).
pub fn prepare_disk(out: &Path, relay_port: u16) -> Result<String, String> {
    let p = disk_path(out);
    let mut fs = vibe_fs::host::create_image(&p, DISK_MIB << 20)?;
    let e = |x: vibe_fs::Error| x.to_string();
    let etc = fs.mkdir_all("/etc").map_err(e)?;
    let conf = fs
        .create(etc, "agent.conf", vibe_fs::Kind::File)
        .map_err(e)?;
    let text = format!("# written by cargo xtask e2e\nendpoint = http://10.0.2.2:{relay_port}\n");
    fs.write_at(conf, 0, text.as_bytes()).map_err(e)?;
    fs.sync().map_err(e)?;
    Ok(p.display().to_string())
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Dumps the screen until a row contains `text` (or `secs` pass).
fn wait_rows(s: &mut Session, text: &str, secs: u64) -> Result<Vec<String>, String> {
    let t0 = std::time::Instant::now();
    loop {
        let rows = dump(s)?;
        if has(&rows, text) || t0.elapsed() > Duration::from_secs(secs) {
            return Ok(rows);
        }
        sleep(250);
    }
}

const PROMPT: &str = r#"say Writing it. + call write {"path":"hello.txt","content":"hi from the agent"} ;; echo ;; call read {"path":"hello.txt"} ;; echo + say Read back."#;

pub fn run(s: &mut Session, out: &Path) -> Result<Report, String> {
    let mut r = Report::default();
    let port = *RELAY_PORT.get().ok_or("relay not started")?;
    sleep(300);
    // The launcher's Agent entry: the terminal running /bin/agent.
    s.chord(&["alt", "f1"])?;
    sleep(300);
    s.type_text("agent")?;
    s.chord(&["ret"])?;
    s.wait_serial("terminal: window shown", Duration::from_secs(10))?;
    let rows = wait_rows(s, "Ctrl-C cancels", 20)?;
    r.check(
        rows.iter().any(|l| {
            *l == format!("vibeOS agent: deepseek / deepseek-flash via http://10.0.2.2:{port}")
        }) && has(&rows, "workspace /data. Ctrl-C cancels"),
        || format!("banner (provider from the relay's /status): {rows:?}"),
    );
    shot(s, "agent-01-start", out)?;

    // 1. A prompt: streamed reasoning and text, then an approval question.
    type_line(s, PROMPT)?;
    let rows = wait_rows(s, "[n]o, then Enter", 30)?;
    r.check(has(&rows, "reasoning for step 0"), || {
        format!("reasoning shown: {rows:?}")
    });
    r.check(has(&rows, "Writing it."), || {
        format!("streamed text: {rows:?}")
    });
    r.check(has(&rows, "* write hello.txt (17 bytes)"), || {
        format!("tool call line: {rows:?}")
    });
    r.check(has(&rows, "  | hi from the agent"), || {
        format!("content preview: {rows:?}")
    });
    r.check(
        has(
            &rows,
            "allow write hello.txt (17 bytes)? [y]es / [a]lways / [n]o, then Enter:",
        ),
        || format!("approval prompt: {rows:?}"),
    );
    shot(s, "agent-02-approval", out)?;

    // 2. Approve: the result, then the model's answer that saw it.
    type_line(s, "y")?;
    let rows = wait_rows(s, "result: created hello.txt (17 bytes)", 30)?;
    r.check(has(&rows, "  -> created hello.txt (17 bytes)"), || {
        format!("tool result line: {rows:?}")
    });
    r.check(has(&rows, "result: created hello.txt (17 bytes)"), || {
        format!("answer after the tool: {rows:?}")
    });
    let rows = wait_rows(s, " out]", 10)?;
    r.check(
        rows.iter()
            .any(|l| l.starts_with('[') && l.contains(" in (") && l.ends_with(" out]")),
        || format!("token line: {rows:?}"),
    );
    shot(s, "agent-03-answer", out)?;

    // 3. The same conversation: a free read (no question), the content comes back.
    type_line(s, "clear")?; // not a command: just text; the script continues anyway
    let rows = wait_rows(s, "result: hi from the agent", 30)?;
    r.check(has(&rows, "* read hello.txt"), || {
        format!("read call: {rows:?}")
    });
    r.check(!has(&rows, "allow read"), || {
        format!("read asked for approval: {rows:?}")
    });
    r.check(has(&rows, "result: hi from the agent"), || {
        format!("read result reached the model: {rows:?}")
    });
    shot(s, "agent-04-read", out)?;

    // 4. /exit: the program ends with 0, the terminal closes.
    type_line(s, "/exit")?;
    let l = s.wait_serial("terminal: program exited with", Duration::from_secs(10));
    r.check(
        l.as_deref().is_ok_and(|l| l.ends_with("exited with 0")),
        || format!("agent exit: {l:?}"),
    );

    match FRONT.get() {
        Some(f) => direct(s, out, &mut r, f.port)?,
        None => eprintln!("xtask: e2e agent: direct path skipped (no TLS front: OpenSSL 3+)"),
    }

    let log = s.serial_lines();
    let bad: Vec<&String> = log
        .iter()
        .filter(|l| l.contains("panic in pid") || l.contains("VIBEOS-PANIC"))
        .collect();
    r.check(bad.is_empty(), || format!("bad log lines: {bad:?}"));
    Ok(r)
}

fn launch_agent(s: &mut Session) -> Result<(), String> {
    s.chord(&["alt", "f1"])?;
    sleep(300);
    s.type_text("agent")?;
    s.chord(&["ret"])?;
    Ok(())
}

/// The direct path (see the module docs).
fn direct(s: &mut Session, out: &Path, r: &mut Report, port: u16) -> Result<(), String> {
    let (key, _) = crate::tlsfront::fake_keys()?;
    let key = FAKE_KEY.get_or_init(|| key).clone();
    let fp = vibe_agent::keystore::fingerprint(key.as_bytes());
    let origin = format!("https://tls.test:{port}");

    // 5. Store a key from the session (the relay is still configured).
    let before = s.serial_lines().len();
    launch_agent(s)?;
    s.wait_serial("terminal: window shown", Duration::from_secs(10))?;
    wait_rows(s, "Ctrl-C cancels", 20)?;
    type_line(s, &format!("/key set anthropic {origin}"))?;
    let rows = wait_rows(s, "[n]o, then Enter", 10)?;
    r.check(has(&rows, &format!("to be sent only to {origin}")), || {
        format!("custom origin confirmation: {rows:?}")
    });
    type_line(s, "y")?;
    let rows = wait_rows(s, "typing is hidden", 10)?;
    r.check(has(&rows, "anthropic API key"), || {
        format!("hidden prompt: {rows:?}")
    });
    s.type_text(&key)?;
    let rows = dump(s)?;
    r.check(!has(&rows, &key) && !has(&rows, &key[8..]), || {
        format!("the typed key is on the screen: {rows:?}")
    });
    shot(s, "agent-05-key-typed", out)?;
    s.chord(&["ret"])?;
    let rows = wait_rows(s, "stored the anthropic key", 20)?;
    r.check(
        has(
            &rows,
            &format!("stored the anthropic key (SHA-256 {fp}), sent only to {origin}"),
        ),
        || format!("stored: {rows:?}"),
    );
    type_line(s, "/key status")?;
    let rows = wait_rows(s, "anthropic: key stored", 10)?;
    r.check(
        has(
            &rows,
            &format!("anthropic: key stored, sent only to {origin}, SHA-256 {fp}"),
        ),
        || format!("/key status: {rows:?}"),
    );
    shot(s, "agent-06-key-status", out)?;
    type_line(s, "/exit")?;
    s.wait_serial("terminal: program exited with", Duration::from_secs(10))?;
    let _ = before;

    // 6. Without the relay in agent.conf: the Agent entry calls the provider directly.
    s.serial_line("rm /data/etc/agent.conf; /bin/tests child:secretprobe")?;
    let probe = s.wait_serial("secretprobe: ", Duration::from_secs(20));
    r.check(
        probe
            .as_deref()
            .is_ok_and(|l| l.ends_with("secretprobe: no access")),
        || format!("probe from the serial console: {probe:?}"),
    );
    launch_agent(s)?;
    s.wait_serial("terminal: window shown", Duration::from_secs(10))?;
    let rows = wait_rows(s, "Ctrl-C cancels", 20)?;
    // The banner may wrap at the terminal's width.
    let joined = rows.concat();
    r.check(
        joined.contains(&format!("via {origin} (stored key)"))
            && has(&rows, "vibeOS agent: anthropic /"),
        || format!("direct banner: {rows:?}"),
    );
    type_line(s, "say Answered over TLS from the launcher.")?;
    let rows = wait_rows(s, "Answered over TLS from the launcher.", 30)?;
    r.check(has(&rows, "Answered over TLS from the launcher."), || {
        format!("direct answer: {rows:?}")
    });
    shot(s, "agent-07-direct", out)?;

    // 7. A plain Terminal next to it: the agent's terminal holds no more handles.
    s.chord(&["alt", "f1"])?;
    sleep(300);
    s.type_text("terminal")?;
    s.chord(&["ret"])?;
    sleep(1500);
    let mark = s.serial_lines().len();
    s.serial_line("/bin/tests child:termhandles")?;
    s.wait_serial("termhandles: done", Duration::from_secs(10))?;
    let counts: Vec<(String, u32)> = s.serial_lines()[mark..]
        .iter()
        .filter_map(|l| {
            let rest = l.split("termhandles: pid ").nth(1)?;
            let mut it = rest.split_whitespace();
            let pid = it.next()?.to_string();
            let h = it.nth(1)?.parse().ok()?;
            Some((pid, h))
        })
        .collect();
    r.check(counts.len() == 2 && counts[0].1 == counts[1].1, || {
        format!("terminal handle counts (agent's and a plain one): {counts:?}")
    });
    Ok(())
}

/// After the boot: where the key went (the front) and where it never appears.
pub fn check_keys(out: &Path, log: &[String], r: &mut Report) -> Result<(), String> {
    let (Some(f), Some(key)) = (FRONT.get(), FAKE_KEY.get()) else {
        return Ok(());
    };
    let seen = f.auth_seen();
    r.check(
        !seen.is_empty()
            && seen
                .iter()
                .all(|(h, p)| *h == format!("x-api-key: {key}") && p == "/v1/messages"),
        || {
            format!(
                "the front received {} credential(s), not just the stored key",
                seen.len()
            )
        },
    );
    let leaks = crate::tlsfront::scan_for_keys(log, Some(&disk_path(out)), &[key.as_str()]);
    r.check(leaks.is_empty(), || {
        format!("the key appears in: {leaks:?}")
    });
    let files = crate::agentkey::all_files(&disk_path(out))?;
    r.check(
        files.iter().any(|(p, b)| {
            p == "/.secrets/anthropic" && b.windows(key.len()).any(|w| w == key.as_bytes())
        }),
        || "the key's record is not in the store".to_string(),
    );
    Ok(())
}

/// After the boot: the file and the session on the disk.
pub fn check_disk(out: &Path, r: &mut Report) -> Result<(), String> {
    let mut fs = vibe_fs::host::open_image(&disk_path(out), true)?;
    let read = |fs: &mut vibe_fs::Fs<_>, p: &str| -> Result<Vec<u8>, String> {
        let ino = fs.resolve(p).map_err(|e| format!("{p}: {e}"))?;
        let size = fs.stat(ino).map_err(|e| e.to_string())?.size as usize;
        let mut b = vec![0u8; size];
        let n = fs.read_at(ino, 0, &mut b).map_err(|e| e.to_string())?;
        b.truncate(n);
        Ok(b)
    };
    let hello = read(&mut fs, "/hello.txt");
    r.check(hello.as_deref() == Ok(b"hi from the agent"), || {
        format!("/hello.txt on the disk: {hello:?}")
    });
    let dir = fs.resolve("/agent/sessions").and_then(|d| fs.read_dir(d));
    let mut names: Vec<String> = dir
        .map(|v| v.iter().map(|e| e.name().to_string()).collect())
        .unwrap_or_default();
    // The relay session, then (with the TLS front) the direct one and the /key one.
    names.sort();
    let want = if FRONT.get().is_some() { 3 } else { 1 };
    r.check(
        names.len() == want && names.iter().all(|n| n.ends_with(".jsonl")),
        || format!("sessions on the disk: {names:?}"),
    );
    if let Some(n) = names.first() {
        let text = read(&mut fs, &format!("/agent/sessions/{n}"))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        r.check(
            text.starts_with("{\"type\":\"session\",\"version\":1,\"provider\":\"deepseek\""),
            || format!("session header: {text:.200}"),
        );
        let messages = text
            .lines()
            .filter(|l| l.contains("\"type\":\"message\""))
            .count();
        r.check(messages >= 8, || {
            format!("session has {messages} message lines")
        });
        match vibe_agent::session::load(&text) {
            Ok(l) => r.check(
                l.conversation.messages.len() == 8 && l.dropped_lines == 0,
                || {
                    format!(
                        "session reloads to {} messages ({} dropped lines)",
                        l.conversation.messages.len(),
                        l.dropped_lines
                    )
                },
            ),
            Err(e) => r.check(false, || format!("session does not load: {e}")),
        }
    }
    let f = fs.fsck().map_err(|e| e.to_string())?;
    r.check(f.errors.is_empty(), || format!("fsck: {:?}", f.errors));
    Ok(())
}
