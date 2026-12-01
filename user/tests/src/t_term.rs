//! Terminal support: the `vibe_rt::tty` control-channel convention, the shell's line editor
//! (pure logic, checked against a real `vibe_term::Terminal`), and `/bin/sh` driven like the
//! terminal app drives it (window size, Ctrl-C, foreground jobs with their own control
//! channel).

use alloc::string::String;
use alloc::vec::Vec;

use vibe_gfx::Font;
use vibe_rt::channel::Channel;
use vibe_rt::io::Stream;
use vibe_rt::process::{self, Command};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tty::{Control, Notice, WinSize};
use vibe_rt::{AsHandle, println};
use vibe_term::{Config, Terminal};

use crate::{Test, check, check_eq};

#[path = "../../sh/src/lineedit.rs"]
mod lineedit;

use lineedit::{Complete, Editor, Event, NoComplete};

pub static TESTS: &[Test] = &[
    Test {
        name: "term::tty_notice_codec",
        f: notice_codec,
    },
    Test {
        name: "term::tty_control_child",
        f: control_child,
    },
    Test {
        name: "term::lineedit_keys",
        f: lineedit_keys,
    },
    Test {
        name: "term::lineedit_history_kill",
        f: lineedit_history_kill,
    },
    Test {
        name: "term::lineedit_wrap_and_resize",
        f: lineedit_wrap_and_resize,
    },
    Test {
        name: "term::lineedit_utf8",
        f: lineedit_utf8,
    },
    Test {
        name: "term::lineedit_completion",
        f: lineedit_completion,
    },
    Test {
        name: "term::shell_in_terminal",
        f: shell_in_terminal,
    },
];

fn ws(cols: u16, rows: u16) -> WinSize {
    WinSize {
        cols,
        rows,
        width_px: cols * 9,
        height_px: rows * 19,
    }
}

fn notice_codec() {
    let mut b = [0u8; 9];
    for n in [
        Notice::WinSize(ws(80, 24)),
        Notice::Interrupt,
        Notice::CatchInterrupt(true),
        Notice::CatchInterrupt(false),
    ] {
        let e = n.encode(&mut b).to_vec();
        check_eq!(Notice::decode(&e), Some(n));
    }
    check_eq!(
        Notice::WinSize(ws(80, 24)).encode(&mut b),
        &[1u8, 80, 0, 24, 0, 0xd0, 2, 0xc8, 1][..]
    );
    check_eq!(Notice::Interrupt.encode(&mut b), &[2u8][..]);
    // Unknown ops and truncated messages are ignored; extra bytes are allowed.
    check_eq!(Notice::decode(&[0x55, 1, 2]), None);
    check_eq!(Notice::decode(&[1, 80, 0, 24]), None);
    check_eq!(Notice::decode(&[]), None);
    check_eq!(Notice::decode(&[2, 9, 9]), Some(Notice::Interrupt));
}

/// Reads a channel until the text contains `want` (5 s max).
fn read_until(ch: &Channel, acc: &mut String, want: &str) {
    let deadline = Some(Instant::after(Duration::from_secs(5)));
    let mut buf = Vec::new();
    let mut hs = Vec::new();
    while !acc.contains(want) {
        match ch.recv(&mut buf, &mut hs, deadline) {
            Ok(()) => acc.push_str(&String::from_utf8_lossy(&buf)),
            Err(e) => crate::fail(
                file!(),
                line!(),
                format_args!("waiting for {:?}: {:?}; got {:?}", want, e, acc),
            ),
        }
    }
}

fn recv_notice(c: &mut Control) -> Notice {
    let deadline = Some(Instant::after(Duration::from_secs(5)));
    loop {
        if let Some(n) = c.try_recv().expect("control channel") {
            return n;
        }
        check!(c.as_handle().wait(Control::SIGNALS, deadline).is_ok());
    }
}

/// `tests child:tty`: reports its control notices on its output (handle 1); catches
/// interrupts and exits at the first one.
pub fn tty_child() -> i32 {
    let Some(mut c) = Control::from_startup() else {
        return 2;
    };
    let Some(mut out) = process::take_startup_handle(1).and_then(|h| Stream::new(h).ok()) else {
        return 3;
    };
    let _ = c.send(Notice::CatchInterrupt(true));
    loop {
        match c.try_recv() {
            Ok(Some(Notice::WinSize(w))) => {
                let _ = out.write(alloc::format!("tty winsize {}x{}\n", w.cols, w.rows).as_bytes());
            }
            Ok(Some(Notice::Interrupt)) => {
                let _ = out.write(b"tty interrupt\n");
                return 0;
            }
            Ok(_) => {
                let _ = c.as_handle().wait(Control::SIGNALS, None);
            }
            Err(_) => return 1,
        }
    }
}

/// `tests child:yes <bytes>`: writes text lines to its output (handle 1) — `0` = until
/// killed — then logs the rate.
pub fn yes(args: &[&str]) -> i32 {
    let total: u64 = args.first().and_then(|a| a.parse().ok()).unwrap_or(0);
    let Some(mut out) = process::take_startup_handle(1).and_then(|h| Stream::new(h).ok()) else {
        return 3;
    };
    let mut chunk = Vec::with_capacity(16 * 1024 + 128);
    let t0 = Instant::now();
    let mut sent = 0u64;
    let mut n = 0u64;
    while total == 0 || sent < total {
        chunk.clear();
        while chunk.len() < 16 * 1024 {
            n += 1;
            chunk.extend_from_slice(
                alloc::format!(
                    "yes {:07} \x1b[32mthe quick brown fox\x1b[0m jumps over the lazy dog 0123456789\n",
                    n
                )
                .as_bytes(),
            );
        }
        if out.write(&chunk).is_err() {
            return 1;
        }
        sent += chunk.len() as u64;
    }
    let us = (t0.elapsed().as_micros() as u64).max(1);
    println!(
        "yes: {} bytes in {} ms ({} KB/s)",
        sent,
        us / 1000,
        sent * 1_000_000 / us / 1024
    );
    0
}

fn control_child() {
    // A program finds its control channel after its two streams, by type.
    let (_to, child_in) = Channel::create().unwrap();
    let (from, child_out) = Channel::create().unwrap();
    let (mut ctl, child_ctl) = Control::pair().unwrap();
    ctl.send(Notice::WinSize(ws(80, 24))).unwrap();
    let p = Command::new("/bin/tests")
        .arg("child:tty")
        .handle(child_in.into_handle())
        .handle(child_out.into_handle())
        .handle(child_ctl)
        .spawn()
        .unwrap();
    check_eq!(recv_notice(&mut ctl), Notice::CatchInterrupt(true));
    let mut acc = String::new();
    read_until(&from, &mut acc, "tty winsize 80x24\n");
    ctl.send(Notice::WinSize(ws(132, 43))).unwrap();
    read_until(&from, &mut acc, "tty winsize 132x43\n");
    ctl.send(Notice::Interrupt).unwrap();
    read_until(&from, &mut acc, "tty interrupt\n");
    check_eq!(p.wait().unwrap(), 0);
    // Hang-up: the peer closing is reported as an error once the queue is empty.
    let (mut a, h) = Control::pair().unwrap();
    drop(h);
    check!(a.try_recv().is_err());
}

// ---- line editor against a real terminal ------------------------------------------------

struct Rig {
    term: Terminal,
    ed: Editor,
    out: Vec<u8>,
}

fn mono() -> Font<'static> {
    let b = vibe_rt::fs::map_static("/fonts/SourceCodePro-Regular.ttf").unwrap();
    Font::from_bytes(b).ok().unwrap()
}

impl Rig {
    fn new(cols: u16, rows: u16, prompt: &str) -> Rig {
        let mut r = Rig {
            term: Terminal::with_fonts(cols, rows, Config::default(), mono(), None),
            ed: Editor::new(cols as usize),
            out: Vec::new(),
        };
        r.ed.start(prompt, &mut r.out);
        r.show();
        r
    }

    /// Feeds the editor's output to the terminal (with the `\n` → `\r\n` translation of
    /// the terminal app).
    fn show(&mut self) {
        let mut t = Vec::new();
        for &b in &self.out {
            if b == b'\n' {
                t.push(b'\r');
            }
            t.push(b);
        }
        self.term.feed(&t);
        self.out.clear();
    }

    fn keys_with(&mut self, k: &[u8], c: &mut dyn Complete) -> Event {
        let mut last = Event::Pending;
        let mut rest = k;
        while !rest.is_empty() {
            let (e, used) = self.ed.feed_bytes(rest, &mut self.out, c);
            rest = &rest[used..];
            if last == Event::Pending {
                last = e;
            }
        }
        self.show();
        last
    }

    fn keys(&mut self, k: &[u8]) -> Event {
        self.keys_with(k, &mut NoComplete)
    }

    fn row(&self, r: u16) -> String {
        self.term.line_text(r)
    }

    fn cursor(&self) -> (u16, u16) {
        self.term.cursor()
    }
}

fn lineedit_keys() {
    let mut r = Rig::new(40, 6, "\x1b[1;32mvibe\x1b[0m:/$ ");
    check_eq!(r.row(0), "vibe:/$");
    check_eq!(r.cursor(), (8, 0));
    r.keys(b"hello\x1b[D\x1b[DX\x01<\x05>");
    check_eq!(r.ed.line(), "<helXlo>");
    check_eq!(r.row(0), "vibe:/$ <helXlo>");
    check_eq!(r.cursor(), (16, 0));
    // Word moves (Ctrl+Left, Alt-f), SS3 Home, Delete, Ctrl-B/F, Backspace.
    r.keys(b"\x15one two three\x1b[1;5D\x1b[1;5D");
    check_eq!(r.ed.cursor(), 4);
    r.keys(b"\x1bf\x1bf");
    check_eq!(r.ed.cursor(), 13);
    r.keys(b"\x1bOH\x1b[3~\x06\x06\x7f");
    check_eq!(r.ed.line(), "n two three");
    check_eq!(r.row(0), "vibe:/$ n two three");
    check_eq!(r.cursor(), (9, 0));
    // Enter ends the line on its own row; the next output starts below.
    check_eq!(r.keys(b"\r"), Event::Line(String::from("n two three")));
    check_eq!(r.cursor(), (0, 1));
    // CR LF counts once.
    r.ed.start("$ ", &mut r.out);
    check_eq!(r.keys(b"x\r\n"), Event::Line(String::from("x")));
    r.ed.start("$ ", &mut r.out);
    check_eq!(r.keys(b"abc\x03"), Event::Interrupt);
    check_eq!(r.row(2), "$ abc^C");
    r.ed.start("$ ", &mut r.out);
    check_eq!(r.keys(b"\x04"), Event::Eof);
    // Ctrl-L clears the screen and redraws the line at the top.
    r.ed.start("$ ", &mut r.out);
    r.keys(b"ls\x0c");
    check_eq!(r.row(0), "$ ls");
    check_eq!(r.row(1), "");
}

fn lineedit_history_kill() {
    let mut r = Rig::new(40, 10, "$ ");
    for l in ["first", "second", "second", "  "] {
        r.ed.start("$ ", &mut r.out);
        r.keys(l.as_bytes());
        r.keys(b"\r");
    }
    check_eq!(r.ed.history().len(), 2);
    r.ed.start("$ ", &mut r.out);
    r.keys(b"draft\x1b[A");
    check_eq!(r.ed.line(), "second");
    r.keys(b"\x10");
    check_eq!(r.ed.line(), "first");
    r.keys(b"\x1b[A");
    check_eq!(r.ed.line(), "first");
    r.keys(b"\x1b[B\x0e");
    check_eq!(r.ed.line(), "draft");
    check_eq!(r.row(4), "$ draft");
    // Kill and yank.
    r.keys(b"\x15one two  three");
    r.keys(b"\x17");
    check_eq!(r.ed.line(), "one two  ");
    r.keys(b"\x1b\x7f");
    check_eq!(r.ed.line(), "one ");
    r.keys(b"\x19");
    check_eq!(r.ed.line(), "one two  ");
    r.keys(b"\x01\x0b");
    check_eq!(r.ed.line(), "");
    r.keys(b"\x19\x01\x1bd");
    check_eq!(r.ed.line(), " two  ");
    check_eq!(r.row(4), "$  two");
}

/// The visible text of rows `a..b` joined (each row exactly `cols` wide but the last).
fn joined(r: &Rig, a: u16, b: u16, cols: usize) -> String {
    let mut s = String::new();
    for k in a..b {
        let mut t = r.row(k);
        if k + 1 < b {
            while t.chars().count() < cols {
                t.push(' ');
            }
        }
        s.push_str(&t);
    }
    s
}

fn lineedit_wrap_and_resize() {
    let mut r = Rig::new(20, 8, "$ ");
    let text = "abcdefghijklmnopqrstuvwxyz0123456789ABCD"; // 40 chars: 3 rows
    r.keys(text.as_bytes());
    check_eq!(joined(&r, 0, 3, 20), alloc::format!("$ {text}"));
    check_eq!(r.cursor(), (2, 2));
    // Insert at the start: everything shifts across the wraps.
    r.keys(b"\x01Z");
    check_eq!(joined(&r, 0, 3, 20), alloc::format!("$ Z{text}"));
    check_eq!(r.cursor(), (3, 0));
    // Delete it again from the middle of row 2.
    r.keys(b"\x7f\x1b[F");
    check_eq!(joined(&r, 0, 3, 20), alloc::format!("$ {text}"));
    // Narrower: the terminal re-wraps, the editor redraws for 15 columns.
    r.term.resize(15, 8);
    r.ed.set_cols(15, &mut r.out);
    r.show();
    check_eq!(joined(&r, 0, 3, 15), alloc::format!("$ {text}"));
    check_eq!(r.row(3), "");
    check_eq!(r.cursor(), (12, 2));
    // Wider.
    r.term.resize(30, 8);
    r.ed.set_cols(30, &mut r.out);
    r.show();
    check_eq!(joined(&r, 0, 2, 30), alloc::format!("$ {text}"));
    check_eq!(r.row(2), "");
    check_eq!(r.cursor(), (12, 1));
    // A line ending exactly at the margin: Enter must not leave an empty row.
    let mut r = Rig::new(20, 8, "$ ");
    r.keys(b"0123456789abcdefgh"); // 2 + 18 = 20
    check_eq!(r.row(0), "$ 0123456789abcdefgh");
    check_eq!(r.cursor(), (0, 1));
    r.keys(b"\x02\x06");
    check_eq!(r.cursor(), (0, 1));
    r.keys(b"\r");
    check_eq!(r.cursor(), (0, 1));
    r.term.feed(b"next");
    check_eq!(r.row(1), "next");
}

fn lineedit_utf8() {
    let mut r = Rig::new(20, 4, "$ ");
    r.keys("é日本x".as_bytes());
    check_eq!(r.ed.line(), "é日本x");
    check_eq!(r.cursor(), (8, 0));
    r.keys(b"\x1b[D\x7f");
    check_eq!(r.ed.line(), "é日x");
    check_eq!(r.cursor(), (5, 0));
    check_eq!(r.row(0), "$ é日x");
    // A wide character never straddles the margin.
    let mut r = Rig::new(10, 4, "$ ");
    r.keys("1234567日".as_bytes());
    check_eq!(r.row(0), "$ 1234567");
    check_eq!(r.row(1), "日");
    check_eq!(r.cursor(), (2, 1));
    // Broken UTF-8 is dropped.
    r.keys(&[0xe6, b'a']);
    check_eq!(r.ed.line(), "1234567日a");
}

struct Words(&'static [&'static str]);

impl Complete for Words {
    fn complete(&mut self, before: &str, word: &str) -> Vec<String> {
        let pre = if before.is_empty() { "" } else { "/bin/" };
        self.0
            .iter()
            .map(|w| alloc::format!("{pre}{w}"))
            .filter(|w| w.starts_with(word))
            .collect()
    }
}

fn lineedit_completion() {
    let mut r = Rig::new(40, 8, "$ ");
    let mut w = Words(&["cat", "cd", "clear", "help", "sh/", "my file", "my files/"]);
    r.keys_with(b"he\t", &mut w);
    check_eq!(r.ed.line(), "help ");
    r.keys_with(b"/bin/s\t", &mut w);
    check_eq!(r.ed.line(), "help /bin/sh/");
    r.keys(b"\x15");
    // Ambiguous: bell, then the list and the line again.
    r.keys_with(b"c\t", &mut w);
    check_eq!(r.ed.line(), "c");
    check!(r.row(1).is_empty());
    r.keys_with(b"\t", &mut w);
    check_eq!(r.row(0), "$ c");
    check_eq!(r.row(1), "cat    cd     clear");
    check_eq!(r.row(2), "$ c");
    check_eq!(r.cursor(), (3, 2));
    // A common prefix is inserted.
    r.keys_with(b"l\t", &mut w);
    check_eq!(r.ed.line(), "clear ");
    // Quotes and escapes, as the shell's tokenizer reads them.
    r.keys(b"\x15");
    r.keys_with(b"cat /bin/my\t", &mut w);
    check_eq!(r.ed.line(), "cat /bin/my\\ file");
    r.keys_with(b"s\t", &mut w);
    check_eq!(r.ed.line(), "cat /bin/my\\ files/");
    r.keys(b"\x15");
    r.keys_with(b"cat '/bin/my f\t", &mut w);
    check_eq!(r.ed.line(), "cat '/bin/my file");
    r.keys(b"\x15");
    r.keys_with(b"cat \"/bin/he\t", &mut w);
    check_eq!(r.ed.line(), "cat \"/bin/help\" ");
}

// ---- the shell in a terminal ---------------------------------------------------------------

fn shell_in_terminal() {
    let (to_sh, sh_in) = Channel::create().unwrap();
    let (from_sh, sh_out) = Channel::create().unwrap();
    let (mut ctl, sh_ctl) = Control::pair().unwrap();
    ctl.send(Notice::WinSize(ws(100, 30))).unwrap();
    let p = Command::new("/bin/sh")
        .handle(sh_in.into_handle())
        .handle(sh_out.into_handle())
        .handle(sh_ctl)
        .spawn()
        .unwrap();
    // The shell catches Ctrl-C (it cancels the line instead of dying).
    check_eq!(recv_notice(&mut ctl), Notice::CatchInterrupt(true));
    let mut acc = String::new();
    let send = |s: &[u8]| to_sh.write(s, &mut Vec::new()).unwrap();
    read_until(&from_sh, &mut acc, "$ ");
    check!(acc.contains("\x1b]0;sh: /"), "no title in {:?}", acc);
    // Edited line: typed, cursor moved, character inserted.
    send(b"eco hi\x1b[D\x1b[D\x1b[D\x1b[Dh\r");
    read_until(&from_sh, &mut acc, "hi\n");
    // Ctrl-C at the prompt cancels the line.
    acc.clear();
    send(b"never run this");
    read_until(&from_sh, &mut acc, "this");
    ctl.send(Notice::Interrupt).unwrap();
    read_until(&from_sh, &mut acc, "^C\n");
    // A foreground job gets a control channel of its own: size updates are forwarded, and
    // it catches Ctrl-C, so the interrupt is delivered instead of killing it.
    send(b"tests child:tty\r");
    read_until(&from_sh, &mut acc, "tty winsize 100x30\n");
    ctl.send(Notice::WinSize(ws(90, 20))).unwrap();
    read_until(&from_sh, &mut acc, "tty winsize 90x20\n");
    ctl.send(Notice::Interrupt).unwrap();
    read_until(&from_sh, &mut acc, "tty interrupt\n");
    // A job that does not catch it is terminated.
    acc.clear();
    send(b"tests child:block\r");
    read_until(&from_sh, &mut acc, "child:block\n");
    vibe_rt::time::sleep(Duration::from_millis(50));
    ctl.send(Notice::Interrupt).unwrap();
    read_until(&from_sh, &mut acc, "^C\n");
    // Job output reaches the terminal; history and completion work through the streams.
    acc.clear();
    send(b"tests child:yes 1\r");
    read_until(&from_sh, &mut acc, "the quick brown fox");
    acc.clear();
    send(b"\x1b[A\x15ec\t-n done\r");
    read_until(&from_sh, &mut acc, "echo -n done");
    read_until(&from_sh, &mut acc, "done");
    acc.clear();
    send(b"cd /bi\t\rpwd\r");
    read_until(&from_sh, &mut acc, "/bin\n");
    send(b"ls\r");
    read_until(&from_sh, &mut acc, "terminal");
    check!(acc.contains("\x1b[1;32msh\x1b[0m"), "ls colours: {:?}", acc);
    send(b"exit\r");
    check_eq!(
        p.wait_deadline(Some(Instant::after(Duration::from_secs(5))))
            .unwrap(),
        0
    );
}
