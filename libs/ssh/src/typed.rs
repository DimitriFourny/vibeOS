//! Keys typed in a remote terminal (a `pty-req` channel), on their way to the program.
//!
//! vibeOS has no tty layer: a program in a terminal reads its input stream and a separate
//! control channel that carries INTERRUPT (`vibe_rt::tty`). Ctrl-C arrives from an SSH client
//! as the byte 0x03 inside the data, and becomes an interrupt (the Ctrl-C rule of
//! `vibe_rt::session`: delivered to a program that catches it, otherwise the program is
//! terminated).
//!
//! **Order.** Bytes typed before a Ctrl-C are handed to the program's input stream *before*
//! the interrupt is sent: [`TypedInput::deliver`] splits at each 0x03, and sends the interrupt
//! only once the sink took everything before it (if the program's input queue is full, the
//! rest and the interrupt wait together until it has room). What the program does with
//! input it has not read yet when the interrupt arrives is up to it: the stream and the
//! control channel are two queues. (A Unix tty would discard such type-ahead; the vibeOS
//! shell, like under the GUI terminal and the serial console, reads it after handling the
//! interrupt.)

use alloc::vec::Vec;

/// Where typed bytes go: a terminal session.
pub trait Sink {
    /// Queues bytes for the program (everything; a sink may keep a backlog).
    fn send(&mut self, bytes: &[u8]);
    /// A backlog is waiting for room in the program's input queue.
    fn blocked(&self) -> bool;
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
    pub fn push(&mut self, data: &[u8]) {
        self.held.extend_from_slice(data);
    }

    /// Hands what it can to `sink`, in order (see the module docs). Call again when the sink
    /// is no longer blocked. Returns the number of typed bytes processed (0x03 included).
    pub fn deliver(&mut self, sink: &mut impl Sink) -> usize {
        let mut done = 0;
        while done < self.held.len() && !sink.blocked() {
            let rest = &self.held[done..];
            match rest.iter().position(|&b| b == 0x03) {
                None => {
                    sink.send(rest);
                    done = self.held.len();
                }
                // Everything before it went to the program and no backlog remains.
                Some(0) => {
                    sink.interrupt();
                    done += 1;
                }
                Some(i) => {
                    sink.send(&rest[..i]);
                    done += i;
                }
            }
        }
        self.held.drain(..done);
        if self.held.is_empty() && self.held.capacity() > 4096 {
            self.held = Vec::new();
        }
        done
    }

    pub fn is_empty(&self) -> bool {
        self.held.is_empty()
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
        fn interrupt(&mut self) {
            assert!(self.backlog.is_empty(), "interrupt overtook typed bytes");
            self.ops.push(Op::Int);
        }
    }

    impl Prog {
        /// The program read everything: the backlog moves into the queue.
        fn drain(&mut self, room: usize) {
            self.room = room;
            let b = core::mem::take(&mut self.backlog);
            self.send(&b);
        }
    }

    #[test]
    fn bytes_before_ctrl_c_go_first() {
        let mut t = TypedInput::default();
        let mut p = Prog {
            ops: vec![],
            room: 1000,
            backlog: vec![],
        };
        t.push(b"grep never\r\x03echo after\r\x03\x03");
        assert_eq!(t.deliver(&mut p), 25);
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
    fn interrupt_waits_for_a_full_queue() {
        let mut t = TypedInput::default();
        let mut p = Prog {
            ops: vec![],
            room: 4,
            backlog: vec![],
        };
        t.push(b"abcdefgh\x03xy");
        t.deliver(&mut p);
        // Four bytes in the queue, four in the backlog: the interrupt and "xy" wait.
        assert_eq!(p.ops, [Op::Bytes(b"abcd".to_vec())]);
        assert!(!t.is_empty());
        t.push(b"z");
        assert_eq!(t.deliver(&mut p), 0);
        p.drain(100);
        t.deliver(&mut p);
        assert_eq!(
            p.ops,
            [
                Op::Bytes(b"abcd".to_vec()),
                Op::Bytes(b"efgh".to_vec()),
                Op::Int,
                Op::Bytes(b"xyz".to_vec())
            ]
        );
        assert!(t.is_empty());
    }
}
