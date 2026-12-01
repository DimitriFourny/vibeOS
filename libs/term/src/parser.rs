//! The escape-sequence parser: Paul Williams' DEC-compatible state machine
//! (<https://vt100.net/emu/dec_ansi_parser>) plus incremental UTF-8 decoding.
//!
//! The parser owns no screen state; it turns bytes into calls on a [`Handler`]. Everything it
//! keeps is fixed-size except the OSC buffer, which is capped at [`MAX_OSC`] bytes, so memory
//! is bounded whatever the input. Bytes can be fed in arbitrary pieces: a sequence or a UTF-8
//! character split across [`Parser::advance`] calls produces exactly the same calls as when fed
//! whole.
//!
//! Deviations from the reference model, all matching xterm in UTF-8 mode:
//! - 8-bit C1 controls are not recognised (bytes `0x80..=0x9F` are UTF-8 continuation bytes);
//! - `:` is accepted as a sub-parameter separator (`CSI 38:2::255:0:0 m`);
//! - DCS, SOS, PM and APC strings are consumed and discarded.

use alloc::vec::Vec;

/// Maximum number of CSI parameters (including sub-parameters); extra ones are dropped.
pub(crate) const MAX_PARAMS: usize = 32;
/// Maximum OSC payload kept; longer strings are truncated (and still terminated correctly).
pub(crate) const MAX_OSC: usize = 4096;

/// CSI parameters. Missing parameters read as 0; values saturate at 65535.
#[derive(Clone, Debug, Default)]
pub(crate) struct Params {
    vals: [u16; MAX_PARAMS],
    /// Bit `i` set: parameter `i` is a sub-parameter of the previous one (preceded by `:`).
    sub: u32,
    len: usize,
}

impl Params {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Raw value of parameter `i` (0 if absent).
    #[inline]
    pub fn raw(&self, i: usize) -> u16 {
        if i < self.len { self.vals[i] } else { 0 }
    }

    /// Parameter `i`, with 0/absent replaced by `default`.
    #[inline]
    pub fn get(&self, i: usize, default: u16) -> u16 {
        match self.raw(i) {
            0 => default,
            v => v,
        }
    }

    /// True if parameter `i` is a `:` sub-parameter.
    #[inline]
    pub fn is_sub(&self, i: usize) -> bool {
        i < self.len && self.sub & (1 << i) != 0
    }

    /// Number of sub-parameters following parameter `i`.
    pub fn subs_after(&self, i: usize) -> usize {
        let mut n = 0;
        while self.is_sub(i + 1 + n) {
            n += 1;
        }
        n
    }

    fn clear(&mut self) {
        self.len = 0;
        self.sub = 0;
    }

    fn push(&mut self, v: u16, sub: bool) {
        if self.len < MAX_PARAMS {
            self.vals[self.len] = v;
            if sub {
                self.sub |= 1 << self.len;
            }
            self.len += 1;
        }
    }
}

/// Receiver of parsed actions.
pub(crate) trait Handler {
    /// A printable character (not ASCII-only).
    fn print(&mut self, c: char);
    /// A run of printable ASCII bytes (`0x20..=0x7E`), the hot path.
    fn print_ascii(&mut self, s: &[u8]);
    /// A C0 control.
    fn execute(&mut self, b: u8);
    /// A complete CSI sequence. `prefix` is the private marker (`?`, `>`, `<`, `=`) or 0.
    fn csi(&mut self, params: &Params, inter: &[u8], prefix: u8, fin: u8);
    /// A complete escape sequence.
    fn esc(&mut self, inter: &[u8], fin: u8);
    /// A complete OSC string (without the terminator).
    fn osc(&mut self, data: &[u8]);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    EscInter,
    CsiEntry,
    CsiParam,
    CsiInter,
    CsiIgnore,
    DcsEntry,
    DcsParam,
    DcsInter,
    DcsPass,
    DcsIgnore,
    Osc,
    String, // SOS / PM / APC: ignored until ST
}

/// The parser state.
pub(crate) struct Parser {
    state: State,
    params: Params,
    cur: u32,
    /// A digit or separator has been seen for the parameter being accumulated.
    started: bool,
    next_sub: bool,
    inter: [u8; 2],
    ninter: u8,
    inter_overflow: bool,
    prefix: u8,
    osc: Vec<u8>,
    /// Pending UTF-8 sequence: accumulated code point, bytes still needed, valid range of the
    /// next continuation byte.
    utf8_cp: u32,
    utf8_need: u8,
    utf8_lo: u8,
    utf8_hi: u8,
}

impl Default for Parser {
    fn default() -> Self {
        Parser::new()
    }
}

const REPLACEMENT: char = '\u{FFFD}';

impl Parser {
    pub fn new() -> Parser {
        Parser {
            state: State::Ground,
            params: Params::default(),
            cur: 0,
            started: false,
            next_sub: false,
            inter: [0; 2],
            ninter: 0,
            inter_overflow: false,
            prefix: 0,
            osc: Vec::new(),
            utf8_cp: 0,
            utf8_need: 0,
            utf8_lo: 0x80,
            utf8_hi: 0xBF,
        }
    }

    /// Bytes of memory held beyond the fixed-size struct.
    #[cfg(test)]
    pub fn heap_bytes(&self) -> usize {
        self.osc.capacity()
    }

    /// Parses `bytes`, calling `h` for every complete action.
    pub fn advance<H: Handler>(&mut self, h: &mut H, bytes: &[u8]) {
        let mut i = 0;
        let n = bytes.len();
        while i < n {
            if self.state == State::Ground && self.utf8_need == 0 {
                let start = i;
                while i < n && (0x20..0x7F).contains(&bytes[i]) {
                    i += 1;
                }
                if i > start {
                    h.print_ascii(&bytes[start..i]);
                    continue;
                }
            }
            let b = bytes[i];
            i += 1;
            self.byte(h, b);
        }
    }

    fn clear(&mut self) {
        self.params.clear();
        self.cur = 0;
        self.started = false;
        self.next_sub = false;
        self.ninter = 0;
        self.inter_overflow = false;
        self.prefix = 0;
    }

    fn collect(&mut self, b: u8) {
        if (self.ninter as usize) < self.inter.len() {
            self.inter[self.ninter as usize] = b;
            self.ninter += 1;
        } else {
            self.inter_overflow = true;
        }
    }

    fn param_byte(&mut self, b: u8) {
        self.started = true;
        match b {
            b'0'..=b'9' => self.cur = (self.cur * 10 + (b - b'0') as u32).min(u16::MAX as u32),
            _ => {
                self.params.push(self.cur as u16, self.next_sub);
                self.cur = 0;
                self.next_sub = b == b':';
            }
        }
    }

    fn finish_params(&mut self) {
        if self.started {
            self.params.push(self.cur as u16, self.next_sub);
        }
    }

    fn csi_dispatch<H: Handler>(&mut self, h: &mut H, fin: u8) {
        self.state = State::Ground;
        if self.inter_overflow {
            return;
        }
        self.finish_params();
        h.csi(
            &self.params,
            &self.inter[..self.ninter as usize],
            self.prefix,
            fin,
        );
    }

    fn osc_end<H: Handler>(&mut self, h: &mut H) {
        h.osc(&self.osc);
        self.osc.clear();
        if self.osc.capacity() > 512 {
            // A long string (e.g. a clipboard payload) should not pin memory forever.
            self.osc.shrink_to(512);
        }
    }

    fn ground_byte<H: Handler>(&mut self, h: &mut H, b: u8) {
        if self.utf8_need > 0 {
            if (self.utf8_lo..=self.utf8_hi).contains(&b) {
                self.utf8_cp = (self.utf8_cp << 6) | (b & 0x3F) as u32;
                self.utf8_need -= 1;
                self.utf8_lo = 0x80;
                self.utf8_hi = 0xBF;
                if self.utf8_need == 0 {
                    h.print(char::from_u32(self.utf8_cp).unwrap_or(REPLACEMENT));
                }
                return;
            }
            // Truncated sequence: emit a replacement and reprocess this byte.
            self.utf8_need = 0;
            h.print(REPLACEMENT);
        }
        match b {
            0x1B => {
                self.clear();
                self.state = State::Escape;
            }
            0x00..=0x1F => h.execute(b),
            0x20..=0x7E => h.print_ascii(&[b]),
            0x7F => {}
            0xC2..=0xDF => self.utf8_start(b & 0x1F, 1, 0x80, 0xBF),
            0xE0 => self.utf8_start(0, 2, 0xA0, 0xBF),
            0xED => self.utf8_start(0x0D, 2, 0x80, 0x9F), // excludes surrogates
            0xE1..=0xEF => self.utf8_start(b & 0x0F, 2, 0x80, 0xBF),
            0xF0 => self.utf8_start(0, 3, 0x90, 0xBF),
            0xF1..=0xF3 => self.utf8_start(b & 0x07, 3, 0x80, 0xBF),
            0xF4 => self.utf8_start(4, 3, 0x80, 0x8F),
            _ => h.print(REPLACEMENT),
        }
    }

    fn utf8_start(&mut self, cp: u8, need: u8, lo: u8, hi: u8) {
        self.utf8_cp = cp as u32;
        self.utf8_need = need;
        self.utf8_lo = lo;
        self.utf8_hi = hi;
    }

    fn byte<H: Handler>(&mut self, h: &mut H, b: u8) {
        use State::*;
        if self.state == Ground {
            self.ground_byte(h, b);
            return;
        }
        // "Anywhere" transitions.
        match b {
            0x18 | 0x1A => {
                // CAN / SUB abort the sequence (an OSC is discarded, not dispatched).
                self.osc.clear();
                self.state = Ground;
                return;
            }
            0x1B => {
                if self.state == Osc {
                    self.osc_end(h);
                }
                self.clear();
                self.state = Escape;
                return;
            }
            _ => {}
        }
        let c0 = b < 0x20;
        match self.state {
            Ground => {}
            Escape => match b {
                _ if c0 => h.execute(b),
                0x20..=0x2F => {
                    self.collect(b);
                    self.state = EscInter;
                }
                b'[' => {
                    self.clear();
                    self.state = CsiEntry;
                }
                b']' => {
                    self.osc.clear();
                    self.state = Osc;
                }
                b'P' => {
                    self.clear();
                    self.state = DcsEntry;
                }
                b'X' | b'^' | b'_' => self.state = String,
                0x30..=0x7E => {
                    self.state = Ground;
                    h.esc(&[], b);
                }
                _ => {} // DEL and 8-bit bytes are ignored
            },
            EscInter => match b {
                _ if c0 => h.execute(b),
                0x20..=0x2F => self.collect(b),
                0x30..=0x7E => {
                    self.state = Ground;
                    if !self.inter_overflow {
                        h.esc(&self.inter[..self.ninter as usize], b);
                    }
                }
                _ => {}
            },
            CsiEntry | CsiParam => match b {
                _ if c0 => h.execute(b),
                b'0'..=b'9' | b';' | b':' => {
                    self.param_byte(b);
                    self.state = CsiParam;
                }
                0x3C..=0x3F => {
                    if self.state == CsiEntry {
                        self.prefix = b;
                        self.state = CsiParam;
                    } else {
                        self.state = CsiIgnore;
                    }
                }
                0x20..=0x2F => {
                    self.collect(b);
                    self.state = CsiInter;
                }
                0x40..=0x7E => self.csi_dispatch(h, b),
                _ => {}
            },
            CsiInter => match b {
                _ if c0 => h.execute(b),
                0x20..=0x2F => self.collect(b),
                0x30..=0x3F => self.state = CsiIgnore,
                0x40..=0x7E => self.csi_dispatch(h, b),
                _ => {}
            },
            CsiIgnore => match b {
                _ if c0 => h.execute(b),
                0x40..=0x7E => self.state = Ground,
                _ => {}
            },
            DcsEntry | DcsParam => match b {
                _ if c0 => {}
                b'0'..=b'9' | b';' | b':' => self.state = DcsParam,
                0x3C..=0x3F => {
                    self.state = if self.state == DcsEntry {
                        DcsParam
                    } else {
                        DcsIgnore
                    }
                }
                0x20..=0x2F => self.state = DcsInter,
                0x40..=0x7E => self.state = DcsPass,
                _ => {}
            },
            DcsInter => match b {
                0x30..=0x3F => self.state = DcsIgnore,
                0x40..=0x7E => self.state = DcsPass,
                _ => {}
            },
            DcsPass | DcsIgnore | String => {}
            Osc => match b {
                0x07 => {
                    self.osc_end(h);
                    self.state = Ground;
                }
                _ if c0 => {}
                _ => {
                    if self.osc.len() < MAX_OSC {
                        self.osc.push(b);
                    }
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::format;
    use alloc::string::String;
    use alloc::vec;

    /// Records every action as text.
    #[derive(Default)]
    struct Log(Vec<String>);

    impl Handler for Log {
        fn print(&mut self, c: char) {
            self.0.push(format!("p{c}"));
        }
        fn print_ascii(&mut self, s: &[u8]) {
            for &b in s {
                self.0.push(format!("p{}", b as char));
            }
        }
        fn execute(&mut self, b: u8) {
            self.0.push(format!("x{b}"));
        }
        fn csi(&mut self, p: &Params, inter: &[u8], prefix: u8, fin: u8) {
            let ps: Vec<String> = (0..p.len())
                .map(|i| format!("{}{}", if p.is_sub(i) { ":" } else { "" }, p.raw(i)))
                .collect();
            let pre = if prefix == 0 {
                String::new()
            } else {
                format!("{}", prefix as char)
            };
            self.0
                .push(format!("csi{pre}{:?}{:?}{}", ps, inter, fin as char));
        }
        fn esc(&mut self, inter: &[u8], fin: u8) {
            self.0.push(format!("esc{:?}{}", inter, fin as char));
        }
        fn osc(&mut self, data: &[u8]) {
            self.0.push(format!("osc{}", String::from_utf8_lossy(data)));
        }
    }

    fn run(chunks: &[&[u8]]) -> Vec<String> {
        let mut p = Parser::new();
        let mut log = Log::default();
        for c in chunks {
            p.advance(&mut log, c);
        }
        log.0
    }

    const SAMPLE: &[u8] = b"a\xc3\xa9\xe4\xb8\xad\xf0\x9f\x98\x80\x1b[1;38:2::255:0:10m\x1b[?1049h\x1b]0;t\xc3\xadtle\x07\
        \x1b]2;x\x1b\\\x1bP1$qm\x1b\\\x1b_apc\x1b\\\x1b(0q\x1b#8\r\n\x1b[>c\x1b[ q\x1b[99999999A\xff\xc3(\x1b[1\x18Z";

    #[test]
    fn actions() {
        let log = run(&[SAMPLE]);
        let expect = [
            "pa",
            "pé",
            "p中",
            "p😀",
            "csi[\"1\", \"38\", \":2\", \":0\", \":255\", \":0\", \":10\"][]m",
            "csi?[\"1049\"][]h",
            "osc0;títle",
            "osc2;x",
            "esc[]\\",
            "esc[]\\",
            "esc[]\\",
            "esc[40]0",
            "pq",
            "esc[35]8",
            "x13",
            "x10",
            "csi>[][]c",
            "csi[][32]q",
            "csi[\"65535\"][]A",
            "p\u{FFFD}",
            "p\u{FFFD}",
            "p(",
            "pZ",
        ];
        assert_eq!(log, expect);
    }

    #[test]
    fn split_at_every_boundary_is_identical() {
        let whole = run(&[SAMPLE]);
        for k in 0..=SAMPLE.len() {
            assert_eq!(run(&[&SAMPLE[..k], &SAMPLE[k..]]), whole, "split at {k}");
        }
        // Byte at a time.
        let singles: Vec<&[u8]> = SAMPLE.chunks(1).collect();
        assert_eq!(run(&singles), whole);
    }

    #[test]
    fn bounded_memory() {
        let mut p = Parser::new();
        let mut log = Log::default();
        let mut big = vec![b'x'; 100_000];
        big.splice(0..0, *b"\x1b]0;");
        p.advance(&mut log, &big);
        assert!(p.heap_bytes() <= MAX_OSC * 2);
        p.advance(&mut log, b"\x07");
        assert_eq!(log.0.len(), 1);
        assert_eq!(log.0[0].len(), 3 + MAX_OSC);
        // Too many parameters are dropped, not stored.
        let mut s = String::from("\x1b[");
        for _ in 0..100 {
            s.push_str("1;");
        }
        s.push('m');
        let l = run(&[s.as_bytes()]);
        assert_eq!(l.len(), 1);
    }
}
