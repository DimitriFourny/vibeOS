//! Running a command line for the `run` tool: the one place that starts processes.
//!
//! The line goes to `/bin/sh -c` in the workspace directory, in a `vibe_rt::session` with a
//! control channel (so the shell catches Ctrl-C and stops its job, then exits 130) and
//! `TERM=dumb` (plain text). The input is closed at once; the output (one stream: errors
//! included) is kept bounded (first and last bytes, the middle counted) until the shell
//! exits, the deadline passes, or the user presses Ctrl-C. On a timeout or Ctrl-C the shell
//! gets an interrupt, then is killed if it has not exited within a grace period. Like
//! `vibe_rt::session::capture`, it does not wait for background processes (`&`) the line
//! started.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::Error;
use vibe_rt::abi::{WaitItem, signals};
use vibe_rt::handle::wait_item;
use vibe_rt::process::Command;
use vibe_rt::session::{READ_BUDGET, Session};
use vibe_rt::time::{Duration, Instant};
use vibe_rt::tty::{Control, WinSize};

use crate::term::{In, Wake};

/// How long a shell gets to stop after an interrupt before it is killed.
const GRACE: Duration = Duration::from_secs(2);

pub struct Captured {
    /// Exit status (`None`: it had to be killed).
    pub status: Option<i64>,
    /// Output (head and tail when it was too long).
    pub output: Vec<u8>,
    /// Bytes left out of `output`.
    pub omitted: u64,
    pub timed_out: bool,
    pub interrupted: bool,
}

/// Runs `line` with `/bin/sh -c` in `cwd` until it exits or `deadline`, keeping at most
/// `max` bytes of output.
pub fn capture(
    line: &str,
    cwd: &str,
    deadline: Instant,
    max: usize,
    input: &mut In,
) -> Result<Captured, String> {
    let cmd = Command::new("/bin/sh")
        .arg("-c")
        .arg(line)
        .current_dir(cwd)
        .env("TERM", "dumb");
    let size = WinSize {
        cols: 120,
        rows: 40,
        width_px: 0,
        height_px: 0,
    };
    let mut s = Session::spawn(cmd, Some(size)).map_err(|e| match e {
        Error::INVALID => String::from(
            "the command line is too long (arguments and environment share 4 KiB): write a script with the write tool and run `sh script`",
        ),
        Error::NOT_FOUND => String::from("/bin/sh is missing"),
        e => format!("cannot start /bin/sh: {e}"),
    })?;
    s.close_input();
    let mut keep = Keep::new(max);
    let mut c = Captured {
        status: None,
        output: Vec::new(),
        omitted: 0,
        timed_out: false,
        interrupted: false,
    };
    loop {
        s.read_output(READ_BUDGET, |b| keep.push(b));
        s.read_control();
        if let Some(code) = s.try_status() {
            // Exited: what it wrote is queued already (a background job may keep the
            // stream open: not waited for).
            s.read_output(usize::MAX, |b| keep.push(b));
            c.status = Some(code);
            break;
        }
        let mut items: [WaitItem; 3] = [WaitItem::default(); 3];
        items[0] = wait_item(s.process(), signals::TERMINATED);
        let mut n = 1;
        if !s.output_closed() {
            items[n] = wait_item(s.output(), signals::READABLE | signals::PEER_CLOSED);
            n += 1;
        }
        if let Some(ctl) = s.control().filter(|_| !s.control_closed()) {
            items[n] = wait_item(ctl, Control::SIGNALS);
            n += 1;
        }
        match input.wait(&items[..n], Some(deadline)) {
            Wake::Ready => {}
            Wake::Interrupt | Wake::Hangup => {
                c.interrupted = true;
                c.status = stop(&mut s, &mut keep);
                break;
            }
            Wake::Timeout => {
                c.timed_out = true;
                c.status = stop(&mut s, &mut keep);
                break;
            }
        }
    }
    let (output, omitted) = keep.finish();
    c.output = output;
    c.omitted = omitted;
    Ok(c)
}

/// Interrupt, a grace period, then kill. Returns the exit status if it stopped by itself.
fn stop(s: &mut Session, keep: &mut Keep) -> Option<i64> {
    s.interrupt();
    let end = Instant::after(GRACE);
    loop {
        s.read_output(READ_BUDGET, |b| keep.push(b));
        if let Some(code) = s.try_status() {
            s.read_output(usize::MAX, |b| keep.push(b));
            return Some(code);
        }
        let mut items = [
            wait_item(s.process(), signals::TERMINATED),
            WaitItem::default(),
        ];
        let mut n = 1;
        if !s.output_closed() {
            items[1] = wait_item(s.output(), signals::READABLE | signals::PEER_CLOSED);
            n = 2;
        }
        if vibe_rt::handle::wait_many(&mut items[..n], Some(end)).is_err() {
            s.kill();
            let _ = s.wait();
            s.read_output(usize::MAX, |b| keep.push(b));
            return None;
        }
    }
}

/// The first `max * 2 / 3` bytes and the last `max / 3`; the rest is counted.
struct Keep {
    head: Vec<u8>,
    tail: Vec<u8>,
    head_max: usize,
    tail_max: usize,
    omitted: u64,
}

impl Keep {
    fn new(max: usize) -> Keep {
        Keep {
            head: Vec::new(),
            tail: Vec::new(),
            head_max: max * 2 / 3,
            tail_max: max - max * 2 / 3,
            omitted: 0,
        }
    }

    fn push(&mut self, mut b: &[u8]) {
        if self.head.len() < self.head_max {
            let n = b.len().min(self.head_max - self.head.len());
            self.head.extend_from_slice(&b[..n]);
            b = &b[n..];
        }
        self.tail.extend_from_slice(b);
        if self.tail.len() > self.tail_max * 2 {
            let cut = self.tail.len() - self.tail_max;
            self.omitted += cut as u64;
            self.tail.drain(..cut);
        }
    }

    fn finish(mut self) -> (Vec<u8>, u64) {
        if self.tail.len() > self.tail_max {
            let cut = self.tail.len() - self.tail_max;
            self.omitted += cut as u64;
            self.tail.drain(..cut);
        }
        if self.omitted > 0 {
            self.head.extend_from_slice(
                format!("\n[... {} bytes omitted ...]\n", self.omitted).as_bytes(),
            );
        }
        self.head.extend_from_slice(&self.tail);
        (self.head, self.omitted)
    }
}
