//! The serial console's terminal. A console object is a raw byte stream: it has no control
//! channel, and a program reading it directly would see Ctrl-C as the byte `0x03`. So a shell
//! started on the console (by init) does what the GUI terminal does: it runs the real shell
//! in a `vibe_rt::session` (channels plus a control channel, `TERM=dumb` so the serial log
//! stays plain text) and relays bytes both ways, turning `0x03` into an interrupt. Ctrl-C
//! then follows the same rule everywhere: delivered to a program that catches it, otherwise
//! the program is terminated.
//!
//! The relay exits with the shell's exit code (init powers off then). It costs one small
//! process and takes no wake-up while nothing happens.

use alloc::vec::Vec;

use vibe_rt::Handle;
use vibe_rt::abi::WaitItem;
use vibe_rt::abi::{limits, signals};
use vibe_rt::handle::{wait_item, wait_many};
use vibe_rt::io::Stream;
use vibe_rt::process::Command;
use vibe_rt::session::{READ_BUDGET, Session};
use vibe_rt::tty::{Control, WinSize};

/// The size assumed for the serial line (it cannot tell).
const SIZE: WinSize = WinSize {
    cols: 80,
    rows: 24,
    width_px: 0,
    height_px: 0,
};

pub fn relay(mut console: Stream, mut out: Stream, root: Option<Handle>) -> i32 {
    let cmd = Command::new("/bin/sh").env("TERM", "dumb");
    let mut s = match Session::spawn_with(cmd, Some(SIZE), root.into_iter().collect()) {
        Ok(s) => s,
        Err(e) => {
            vibe_rt::println!("sh: cannot start the console shell: {}", e);
            return 2;
        }
    };
    let mut buf = [0u8; 512];
    let mut input_open = true;
    let mut items: Vec<WaitItem> = Vec::with_capacity(5);
    loop {
        s.read_output(READ_BUDGET, |b| {
            let _ = out.write(b);
        });
        if let Some(code) = s.try_status() {
            // Whatever it wrote last (bounded: a background job may still be writing).
            s.read_output(limits::CHANNEL_QUEUE_MAX * limits::MSG_BYTES_MAX, |b| {
                let _ = out.write(b);
            });
            return code as i32;
        }
        items.clear();
        items.push(wait_item(s.process(), signals::TERMINATED));
        if !s.output_closed() {
            items.push(wait_item(
                s.output(),
                signals::READABLE | signals::PEER_CLOSED,
            ));
        }
        let at = |items: &mut Vec<WaitItem>, it: WaitItem| {
            items.push(it);
            Some(items.len() - 1)
        };
        let in_i = if input_open {
            at(
                &mut items,
                wait_item(&console, signals::READABLE | signals::PEER_CLOSED),
            )
        } else {
            None
        };
        let ctl_i = match s.control() {
            Some(c) if !s.control_closed() => at(&mut items, wait_item(c, Control::SIGNALS)),
            _ => None,
        };
        let wr_i = match s.input() {
            Some(i) if s.input_blocked() => at(
                &mut items,
                wait_item(i, signals::WRITABLE | signals::PEER_CLOSED),
            ),
            _ => None,
        };
        if wait_many(&mut items, None).is_err() {
            continue;
        }
        let fired = |i: Option<usize>| i.is_some_and(|i| items[i].observed != 0);
        if fired(ctl_i) {
            s.read_control();
        }
        if fired(wr_i) {
            s.flush();
        }
        if fired(in_i) {
            match console.try_read(&mut buf) {
                Ok(0) => {
                    // Nobody will type any more.
                    input_open = false;
                    s.close_input();
                }
                Ok(k) => forward(&mut s, &buf[..k]),
                Err(vibe_rt::Error::SHOULD_WAIT) => {}
                Err(_) => {
                    input_open = false;
                    s.close_input();
                }
            }
        }
    }
}

/// Sends typed bytes to the shell; each `0x03` becomes an interrupt (in order), never held
/// back: bytes the shell's queue took stay ahead of it, the backlog still waiting for room
/// is dropped (a tty's INTR, as the GUI terminal and sshd do).
fn forward(s: &mut Session, mut bytes: &[u8]) {
    while let Some(i) = bytes.iter().position(|&b| b == 0x03) {
        s.send(&bytes[..i]);
        s.discard_pending_input();
        let _ = s.interrupt();
        bytes = &bytes[i + 1..];
    }
    s.send(bytes);
}
