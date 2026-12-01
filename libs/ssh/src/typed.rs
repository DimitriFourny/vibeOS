//! Keys typed in a remote terminal (a `pty-req` channel), on their way to the program.
//!
//! vibeOS has no tty layer: a program in a terminal reads its input stream and a separate
//! control channel that carries INTERRUPT (`vibe_rt::tty`). Ctrl-C arrives from an SSH client
//! as the byte 0x03 inside the data, and becomes an interrupt (the Ctrl-C rule of
//! `vibe_rt::session`: delivered to a program that catches it, otherwise the program is
//! terminated).
//!
//! **The rule (a Unix tty's INTR):** an interrupt is never held back. Bytes typed before a
//! Ctrl-C that the program's input queue already accepted stay ahead of it; bytes not
//! delivered yet — held here because the queue was full, or in the session's backlog — are
//! **discarded** by the Ctrl-C, which is then delivered at once. So a program that does not
//! read (a busy loop, `sleep`) can always be interrupted, however much was typed ahead, and
//! the discarded bytes give their window back to the client.
//!
//! What the program does with input it has not read yet when the interrupt arrives is up to
//! it: the stream and the control channel are two queues. (The vibeOS shell, as under the GUI
//! terminal and the serial console, reads such a line after handling the interrupt.)
//!
//! One limit no server can lift: a client whose whole channel window is used by type-ahead
//! the program does not read cannot send the Ctrl-C byte at all until the window re-opens;
//! that takes 64 KiB of unread typing (a paste), as with any flow-controlled terminal.

use alloc::vec::Vec;

/// Where typed bytes go: a terminal session.
pub trait Sink {
    /// Queues bytes for the program (everything; a sink may keep a backlog).
    fn send(&mut self, bytes: &[u8]);
    /// A backlog is waiting for room in the program's input queue.
    fn blocked(&self) -> bool;
    /// Drops the backlog (bytes not yet in the program's queue).
    fn discard(&mut self);
    /// Ctrl-C.
    fn interrupt(&mut self);
}

/// Typed bytes not yet handed to the program (bounded by the channel window the glue
/// offers: the client cannot send more than it was allowed).
#[derive(Default, Debug)]
pub struct TypedInput {
    held: Vec<u8>,
}

impl TypedInput {
    /// Takes bytes from the client: what fits goes to the program, a Ctrl-C is applied at
    /// once (see the module docs), the rest waits for [`TypedInput::deliver`].
    pub fn push(&mut self, data: &[u8], sink: &mut impl Sink) {
        let mut rest = data;
        while let Some(i) = rest.iter().position(|&b| b == 0x03) {
            self.held.extend_from_slice(&rest[..i]);
            self.deliver(sink);
            // Whatever could not be delivered before the Ctrl-C is flushed by it.
            self.held.clear();
            if sink.blocked() {
                sink.discard();
            }
            sink.interrupt();
            rest = &rest[i + 1..];
        }
        self.held.extend_from_slice(rest);
        self.deliver(sink);
    }

    /// Hands held bytes to `sink` while it is not blocked; call again when it has room.
    pub fn deliver(&mut self, sink: &mut impl Sink) {
        if !self.held.is_empty() && !sink.blocked() {
            sink.send(&self.held);
            self.held.clear();
        }
        if self.held.is_empty() && self.held.capacity() > 4096 {
            self.held = Vec::new();
        }
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
    }

    pub fn len(&self) -> usize {
        self.held.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[derive(Debug, PartialEq, Eq)]
    enum Op {
        Bytes(Vec<u8>),
        Int,
    }

    /// A program whose input queue takes `room` more bytes, the rest kept as a backlog.
    struct Prog {
        ops: Vec<Op>,
        room: usize,
        backlog: Vec<u8>,
    }

    impl Sink for Prog {
        fn send(&mut self, b: &[u8]) {
            if !self.backlog.is_empty() {
                self.backlog.extend_from_slice(b);
                return;
            }
            let n = b.len().min(self.room);
            self.room -= n;
            if n > 0 {
                self.ops.push(Op::Bytes(b[..n].to_vec()));
            }
            self.backlog.extend_from_slice(&b[n..]);
        }
        fn blocked(&self) -> bool {
            !self.backlog.is_empty()
        }
        fn discard(&mut self) {
            self.backlog.clear();
        }
        fn interrupt(&mut self) {
            // Never behind bytes it would overtake: the backlog was delivered or dropped.
            assert!(self.backlog.is_empty(), "interrupt overtook a backlog");
            self.ops.push(Op::Int);
        }
    }

    impl Prog {
        fn new(room: usize) -> Prog {
            Prog {
                ops: vec![],
                room,
                backlog: vec![],
            }
        }

        /// The program read everything: the backlog moves into the queue.
        fn drain(&mut self, room: usize) {
            self.room = room;
            let b = core::mem::take(&mut self.backlog);
            self.send(&b);
        }
    }

    #[test]
    fn delivered_bytes_stay_ahead_of_ctrl_c() {
        let mut t = TypedInput::default();
        let mut p = Prog::new(1000);
        t.push(b"grep never\r\x03echo after\r\x03\x03", &mut p);
        assert_eq!(
            p.ops,
            [
                Op::Bytes(b"grep never\r".to_vec()),
                Op::Int,
                Op::Bytes(b"echo after\r".to_vec()),
                Op::Int,
                Op::Int
            ]
        );
        assert!(t.is_empty());
    }

    #[test]
    fn ctrl_c_flushes_what_was_not_delivered() {
        let mut t = TypedInput::default();
        let mut p = Prog::new(4);
        t.push(b"abcdefgh", &mut p);
        assert_eq!(p.ops, [Op::Bytes(b"abcd".to_vec())]);
        // "efgh" waits in the backlog; more typing waits here.
        t.push(b"ij", &mut p);
        assert_eq!(t.len(), 2);
        // Ctrl-C: "abcd" (in the queue) stays ahead; "efgh" and "ij" are dropped.
        t.push(b"\x03xy", &mut p);
        assert_eq!(p.ops, [Op::Bytes(b"abcd".to_vec()), Op::Int]);
        // The queue is still full: "xy" waits in the backlog, and goes when there is room.
        assert_eq!(p.backlog, b"xy");
        assert!(t.is_empty());
        p.drain(100);
        t.deliver(&mut p);
        assert_eq!(p.ops.last(), Some(&Op::Bytes(b"xy".to_vec())));
        assert!(t.is_empty());
    }

    /// The reviewer's case: a program that never reads, 65 keystrokes of type-ahead (one
    /// queue message each, 64 fit), then Ctrl-C: delivered at once, nothing kept, and later
    /// typing still works.
    #[test]
    fn ctrl_c_reaches_a_program_that_does_not_read() {
        struct Stuck {
            queued_msgs: usize,
            backlog: Vec<u8>,
            interrupts: usize,
        }
        impl Sink for Stuck {
            fn send(&mut self, b: &[u8]) {
                if self.backlog.is_empty() && self.queued_msgs < 64 {
                    self.queued_msgs += 1;
                } else {
                    self.backlog.extend_from_slice(b);
                }
            }
            fn blocked(&self) -> bool {
                !self.backlog.is_empty()
            }
            fn discard(&mut self) {
                self.backlog.clear();
            }
            fn interrupt(&mut self) {
                self.interrupts += 1;
            }
        }
        let mut t = TypedInput::default();
        let mut prog = Stuck {
            queued_msgs: 0,
            backlog: Vec::new(),
            interrupts: 0,
        };
        for _ in 0..65 {
            t.push(b"x", &mut prog);
        }
        for _ in 0..1000 {
            t.push(b"y", &mut prog);
        }
        assert!(prog.backlog.len() + t.len() <= 1001);
        t.push(&[0x03], &mut prog);
        assert_eq!(prog.interrupts, 1);
        assert!(
            t.is_empty() && prog.backlog.is_empty(),
            "type-ahead dropped"
        );
        t.push(b"z", &mut prog);
        t.push(&[0x03], &mut prog);
        assert_eq!(prog.interrupts, 2);
    }
}
