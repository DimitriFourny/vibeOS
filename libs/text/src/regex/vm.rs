//! The Pike VM: every thread advances in lock step over the haystack, one unit at a time,
//! so a search costs O(haystack x program) steps whatever the pattern, and its memory is
//! bounded by the program (one entry per instruction per list).
//!
//! Thread order is priority order (the order a backtracking matcher would try paths); a
//! thread reaching an instruction another thread already reached at the same position is
//! dropped. Seeds for later start positions go last, so the list is also ordered by start.

use alloc::vec;
use alloc::vec::Vec;

use super::compile::{Inst, Prog};
use super::parse::Look;
use crate::classes::is_word;
use crate::utf8::{self, NONE};

/// Slot value for "not set".
pub const UNSET: u32 = u32::MAX;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Stop at the first match found (no positions needed).
    Exists,
    /// Leftmost start, then the longest match from it.
    Longest,
}

struct List {
    /// Instructions reached at this position (sparse set over pcs).
    dense: Vec<u32>,
    sparse: Vec<u32>,
    len: usize,
    /// Threads: pc and `ns` slots each.
    pcs: Vec<u32>,
    slots: Vec<u32>,
}

impl List {
    fn new(n: usize) -> List {
        List {
            dense: vec![0; n],
            sparse: vec![0; n],
            len: 0,
            pcs: Vec::new(),
            slots: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.pcs.clear();
        self.slots.clear();
    }

    #[inline]
    fn insert(&mut self, pc: u32) -> bool {
        let s = self.sparse[pc as usize] as usize;
        if s < self.len && self.dense[s] == pc {
            return false;
        }
        self.sparse[pc as usize] = self.len as u32;
        self.dense[self.len] = pc;
        self.len += 1;
        true
    }
}

enum Frame {
    Explore(u32),
    Restore(u32, u32),
}

pub struct Cache {
    clist: List,
    nlist: List,
    stack: Vec<Frame>,
    scratch: Vec<u32>,
    pub steps: u64,
}

impl Cache {
    pub fn new(prog: &Prog) -> Cache {
        let n = prog.insts.len();
        Cache {
            clist: List::new(n),
            nlist: List::new(n),
            stack: Vec::new(),
            scratch: Vec::new(),
            steps: 0,
        }
    }
}

/// What the assertions look at: the units around a position.
#[derive(Clone, Copy)]
struct Ctx {
    prev: u32,
    next: u32,
    at: u32,
}

impl Ctx {
    fn holds(&self, l: Look) -> bool {
        let (p, n) = (
            self.prev != NONE && is_word(self.prev),
            self.next != NONE && is_word(self.next),
        );
        match l {
            Look::Start => self.prev == NONE,
            Look::End => self.next == NONE,
            Look::Word => p != n,
            Look::NotWord => p == n,
            Look::WordStart => !p && n,
            Look::WordEnd => p && !n,
        }
    }
}

/// Follows the epsilon closure from `pc0` with `scratch` as the slots, adding the consuming
/// instructions (and `Match`) reached to `list`.
fn add(
    prog: &Prog,
    list: &mut List,
    stack: &mut Vec<Frame>,
    scratch: &mut [u32],
    steps: &mut u64,
    pc0: u32,
    ctx: Ctx,
) {
    let ns = scratch.len() as u32;
    stack.push(Frame::Explore(pc0));
    while let Some(f) = stack.pop() {
        let mut pc = match f {
            Frame::Restore(s, v) => {
                scratch[s as usize] = v;
                continue;
            }
            Frame::Explore(pc) => pc,
        };
        loop {
            if !list.insert(pc) {
                break;
            }
            *steps += 1;
            match prog.insts[pc as usize] {
                Inst::Jmp(t) => pc = t,
                Inst::Split(a, b) => {
                    stack.push(Frame::Explore(b));
                    pc = a;
                }
                Inst::Save(s) => {
                    if s < ns {
                        stack.push(Frame::Restore(s, scratch[s as usize]));
                        scratch[s as usize] = ctx.at;
                    }
                    pc += 1;
                }
                Inst::Look(l) => {
                    if !ctx.holds(l) {
                        break;
                    }
                    pc += 1;
                }
                Inst::Unit(_) | Inst::Set(_) | Inst::Any | Inst::Match => {
                    list.pcs.push(pc);
                    list.slots.extend_from_slice(scratch);
                    break;
                }
            }
        }
    }
}

/// Searches `hay` from `start`; on success `out` (of `ns` slots, a multiple of 2) holds the
/// match's slots. Haystacks of 4 GiB or more never match (slots are 32-bit).
pub fn search(
    prog: &Prog,
    cache: &mut Cache,
    hay: &[u8],
    start: usize,
    mode: Mode,
    out: &mut [u32],
) -> bool {
    cache.steps = 0;
    if hay.len() >= UNSET as usize || start > hay.len() {
        return false;
    }
    let ns = out.len();
    let Cache {
        clist,
        nlist,
        stack,
        scratch,
        steps,
    } = cache;
    clist.clear();
    nlist.clear();
    scratch.clear();
    scratch.resize(ns, UNSET);
    let mut matched = false;
    let mut pos = start;
    let mut prev = utf8::before(hay, start);
    let (mut cur, mut clen) = unit_at(hay, pos);
    loop {
        if !matched && (pos == start || !prog.anchored) {
            if clist.pcs.is_empty() {
                // Instructions that only failed assertions here: forget them (we may move).
                clist.clear();
                if prog.anchored && pos != start {
                    break;
                }
                if let Some(first) = &prog.first {
                    // Nothing alive: skip to the next byte a match can start with.
                    let Some(k) = hay[pos..].iter().position(|&b| first[b as usize]) else {
                        break;
                    };
                    if k > 0 {
                        pos += k;
                        prev = utf8::before(hay, pos);
                        (cur, clen) = unit_at(hay, pos);
                    }
                }
            }
            scratch.fill(UNSET);
            let ctx = Ctx {
                prev,
                next: cur,
                at: pos as u32,
            };
            add(prog, clist, stack, scratch, steps, 0, ctx);
        }
        if clist.pcs.is_empty() {
            if matched || prog.anchored || pos >= hay.len() {
                break;
            }
            clist.clear();
            prev = cur;
            pos += clen;
            (cur, clen) = unit_at(hay, pos);
            continue;
        }
        let next_pos = pos + clen;
        let (next_unit, next_len) = unit_at(hay, next_pos);
        let nctx = Ctx {
            prev: cur,
            next: next_unit,
            at: next_pos as u32,
        };
        nlist.clear();
        for i in 0..clist.pcs.len() {
            let pc = clist.pcs[i];
            let ts = &clist.slots[i * ns..(i + 1) * ns];
            if matched && ns > 0 && ts[0] > out[0] {
                continue;
            }
            *steps += 1;
            let ok = match prog.insts[pc as usize] {
                Inst::Match => {
                    if mode == Mode::Exists {
                        out.copy_from_slice(ts);
                        return true;
                    }
                    if !matched || ts[0] < out[0] || (ts[0] == out[0] && ts[1] > out[1]) {
                        out.copy_from_slice(ts);
                        matched = true;
                    }
                    false
                }
                Inst::Unit(u) => cur == u,
                Inst::Set(k) => cur != NONE && prog.sets[k as usize].contains(cur, prog.icase),
                Inst::Any => cur != NONE && cur != '\n' as u32,
                _ => false,
            };
            if ok {
                scratch.copy_from_slice(ts);
                add(prog, nlist, stack, scratch, steps, pc + 1, nctx);
            }
        }
        if pos >= hay.len() {
            break;
        }
        core::mem::swap(clist, nlist);
        prev = cur;
        pos = next_pos;
        cur = next_unit;
        clen = next_len;
    }
    matched
}

#[inline]
fn unit_at(hay: &[u8], i: usize) -> (u32, usize) {
    if i < hay.len() {
        utf8::decode(hay, i)
    } else {
        (NONE, 0)
    }
}
