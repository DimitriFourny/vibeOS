//! Syntax tree -> program for the Pike VM, bounded in size.

use alloc::boxed::Box;
use alloc::vec::Vec;

use super::parse::{Look, Node, Parsed, Set};
use super::{Error, ErrorKind, MAX_INSTS};
use crate::classes::Named;
use crate::utf8::{self, INVALID};

#[derive(Clone, Copy, Debug)]
pub enum Inst {
    Unit(u32),
    Set(u32),
    Any,
    /// Try the first branch, then the second.
    Split(u32, u32),
    Jmp(u32),
    Save(u32),
    Look(Look),
    Match,
}

pub struct Prog {
    pub insts: Vec<Inst>,
    pub sets: Vec<Set>,
    pub icase: bool,
    pub groups: u32,
    /// Bytes a match can start with (`None`: any, or the empty string matches).
    pub first: Option<Box<[bool; 256]>>,
    /// Every match starts at the haystack's start (`^...`).
    pub anchored: bool,
}

pub fn compile(p: Parsed, icase: bool) -> Result<Prog, Error> {
    let mut c = Compiler {
        insts: Vec::new(),
        sets: p.sets,
        icase,
    };
    c.emit(Inst::Save(0))?;
    c.node(&p.root)?;
    c.emit(Inst::Save(1))?;
    c.emit(Inst::Match)?;
    let mut prog = Prog {
        insts: c.insts,
        sets: c.sets,
        icase,
        groups: p.groups,
        first: None,
        anchored: false,
    };
    prog.anchored = anchored(&prog);
    prog.first = first_bytes(&prog);
    Ok(prog)
}

struct Compiler {
    insts: Vec<Inst>,
    sets: Vec<Set>,
    icase: bool,
}

impl Compiler {
    fn emit(&mut self, i: Inst) -> Result<u32, Error> {
        if self.insts.len() >= MAX_INSTS {
            return Err(Error {
                kind: ErrorKind::TooLarge,
                offset: 0,
            });
        }
        self.insts.push(i);
        Ok(self.insts.len() as u32 - 1)
    }

    fn here(&self) -> u32 {
        self.insts.len() as u32
    }

    fn node(&mut self, n: &Node) -> Result<(), Error> {
        match n {
            Node::Empty => {}
            Node::Unit(u) => {
                let (l, up) = (utf8::lower(*u), utf8::upper(*u));
                if self.icase && (l != *u || up != *u) {
                    // A cased letter: the set of its cases (matching tests both ways).
                    let mut r: Vec<(u32, u32)> = [*u, l, up].iter().map(|&c| (c, c)).collect();
                    r.sort_unstable();
                    r.dedup();
                    let set = Set {
                        ranges: r,
                        ..Set::default()
                    };
                    self.sets.push(set);
                    self.emit(Inst::Set(self.sets.len() as u32 - 1))?;
                } else {
                    self.emit(Inst::Unit(*u))?;
                }
            }
            Node::Any => {
                self.emit(Inst::Any)?;
            }
            Node::Set(k) => {
                self.emit(Inst::Set(*k))?;
            }
            Node::Look(l) => {
                self.emit(Inst::Look(*l))?;
            }
            Node::Group(inner, g) => {
                self.emit(Inst::Save(2 * g))?;
                self.node(inner)?;
                self.emit(Inst::Save(2 * g + 1))?;
            }
            Node::Concat(v) => {
                for x in v {
                    self.node(x)?;
                }
            }
            Node::Alt(v) => {
                let mut jumps = Vec::new();
                for (i, x) in v.iter().enumerate() {
                    if i + 1 < v.len() {
                        let split = self.emit(Inst::Split(0, 0))?;
                        self.node(x)?;
                        jumps.push(self.emit(Inst::Jmp(0))?);
                        self.insts[split as usize] = Inst::Split(split + 1, self.here());
                    } else {
                        self.node(x)?;
                    }
                }
                let end = self.here();
                for j in jumps {
                    self.insts[j as usize] = Inst::Jmp(end);
                }
            }
            Node::Repeat(x, min, max) => {
                for _ in 0..*min {
                    self.node(x)?;
                }
                match max {
                    None => {
                        let split = self.emit(Inst::Split(0, 0))?;
                        self.node(x)?;
                        self.emit(Inst::Jmp(split))?;
                        self.insts[split as usize] = Inst::Split(split + 1, self.here());
                    }
                    Some(max) => {
                        let mut holes = Vec::new();
                        for _ in *min..*max {
                            holes.push(self.emit(Inst::Split(0, 0))?);
                            self.node(x)?;
                        }
                        let end = self.here();
                        for h in holes {
                            self.insts[h as usize] = Inst::Split(h + 1, end);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Walks the epsilon closure of the start, calling `f` on each consuming instruction or
/// `Match` reached; `stop_at_start` treats `^` as a dead end.
fn closure(prog: &Prog, stop_at_start: bool, mut f: impl FnMut(&Inst)) {
    let mut seen = alloc::vec![false; prog.insts.len()];
    let mut stack = Vec::from([0u32]);
    while let Some(pc) = stack.pop() {
        let pc = pc as usize;
        if seen[pc] {
            continue;
        }
        seen[pc] = true;
        match prog.insts[pc] {
            Inst::Split(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            Inst::Jmp(t) => stack.push(t),
            Inst::Save(_) => stack.push(pc as u32 + 1),
            Inst::Look(Look::Start) if stop_at_start => {}
            Inst::Look(_) => stack.push(pc as u32 + 1),
            ref i => f(i),
        }
    }
}

fn anchored(prog: &Prog) -> bool {
    let mut reached = false;
    closure(prog, true, |_| reached = true);
    !reached
}

/// The bytes a match can start with, when that is a useful filter.
fn first_bytes(prog: &Prog) -> Option<Box<[bool; 256]>> {
    let mut set = Box::new([false; 256]);
    let mut ok = true;
    closure(prog, false, |i| match *i {
        Inst::Unit(u) => add_unit(&mut set, u, &mut ok),
        Inst::Set(k) => add_set(&mut set, &prog.sets[k as usize], prog.icase, &mut ok),
        _ => ok = false, // Any, or Match (the empty string matches)
    });
    // Continuation bytes would land inside characters when skipping ahead.
    if !ok || set[0x80..0xC0].iter().any(|&b| b) {
        return None;
    }
    if set.iter().filter(|&&b| b).count() > 200 {
        return None;
    }
    Some(set)
}

fn add_unit(set: &mut [bool; 256], u: u32, ok: &mut bool) {
    if u >= INVALID {
        set[(u - INVALID) as usize] = true;
    } else {
        let mut v = Vec::new();
        utf8::push(&mut v, u);
        match v.first() {
            Some(&b) => set[b as usize] = true,
            None => *ok = false,
        }
    }
}

fn add_set(set: &mut [bool; 256], s: &Set, icase: bool, ok: &mut bool) {
    if s.negate || s.not_named != 0 {
        *ok = false;
        return;
    }
    let mut non_ascii = icase;
    for &(lo, hi) in &s.ranges {
        for b in lo..=hi.min(0x7F) {
            set[b as usize] = true;
            if icase {
                set[(b as u8).to_ascii_lowercase() as usize] = true;
                set[(b as u8).to_ascii_uppercase() as usize] = true;
            }
        }
        if hi >= 0x80 && lo < INVALID {
            non_ascii = true;
        }
        if hi >= INVALID {
            for b in lo.max(INVALID)..=hi {
                set[(b - INVALID) as usize] = true;
            }
        }
    }
    for n in Named::from_bits(s.named) {
        for b in 0..0x80u32 {
            if n.matches(b, true) {
                set[b as usize] = true;
                if icase {
                    set[(b as u8).to_ascii_lowercase() as usize] = true;
                    set[(b as u8).to_ascii_uppercase() as usize] = true;
                }
            }
        }
        non_ascii |= n.has_non_ascii();
    }
    if non_ascii {
        // Any lead byte: case variants and class members can start with any of them.
        for b in 0xC2..=0xF4 {
            set[b] = true;
        }
    }
}
