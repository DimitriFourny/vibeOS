//! What the user sees: streamed text, dimmed reasoning, one line per tool call and its
//! result, retries, errors, token counts. Plain text on the serial console and in `-p`
//! mode; colours in a terminal. Also appends to the session log.

use alloc::format;
use alloc::string::String;

use vibe_agent::{Event, Usage, session};
use vibe_rt::fs::File;

use crate::term::Out;

const DIM: &str = "\x1b[2m";
const CYAN: &str = "\x1b[36m";
const RED: &str = "\x1b[31m";
const YELLOW: &str = "\x1b[33m";
const RESET: &str = "\x1b[0m";

pub struct Ui {
    pub out: Out,
    pub color: bool,
    /// Show the model's reasoning text (interactive mode).
    pub show_reasoning: bool,
    in_reasoning: bool,
    /// Tokens of the current turn.
    pub turn: Usage,
    log: Option<File>,
    pub log_path: Option<String>,
    log_failed: bool,
}

impl Ui {
    pub fn new(out: Out, color: bool, show_reasoning: bool) -> Ui {
        Ui {
            out,
            color,
            show_reasoning,
            in_reasoning: false,
            turn: Usage::default(),
            log: None,
            log_path: None,
            log_failed: false,
        }
    }

    pub fn set_log(&mut self, f: File, path: String) {
        self.log = Some(f);
        self.log_path = Some(path);
    }

    pub fn log_line(&mut self, line: &str) {
        if let Some(f) = &self.log
            && f.write_all(line.as_bytes()).is_err()
            && !self.log_failed
        {
            self.log_failed = true;
            self.warn("cannot write the session log (disk full?); continuing without it");
        }
    }

    pub fn sync_log(&mut self) {
        if let Some(f) = &self.log {
            let _ = f.sync_all();
        }
    }

    pub fn flush(&mut self) {
        self.out.flush();
    }

    fn paint(&mut self, color: &str, s: &str) {
        if !self.color {
            return self.out.str(s);
        }
        // The reset goes before a final line break, so the next line starts clean.
        let (body, nl) = match s.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (s, ""),
        };
        self.out.esc(color);
        self.out.str(body);
        self.out.esc(RESET);
        self.out.str(nl);
    }

    fn end_reasoning(&mut self) {
        if self.in_reasoning {
            self.in_reasoning = false;
            if self.color {
                self.out.esc(RESET);
            }
            self.out.line_break();
        }
    }

    pub fn event(&mut self, e: Event) {
        match e {
            Event::Text(t) => {
                self.end_reasoning();
                self.out.str(t);
            }
            Event::Reasoning(t) if self.show_reasoning => {
                if !self.in_reasoning {
                    self.out.line_break();
                    self.in_reasoning = true;
                    if self.color {
                        self.out.esc(DIM);
                    }
                }
                self.out.str(t);
            }
            Event::Reasoning(_) | Event::ToolStart(_) => {}
            Event::Retrying {
                attempt,
                delay_ms,
                reason,
            } => {
                self.end_reasoning();
                self.out.line_break();
                let s = format!(
                    "[{reason}; retrying in {}.{} s, attempt {} of {}]\n",
                    delay_ms / 1000,
                    delay_ms % 1000 / 100,
                    attempt,
                    vibe_agent::agent::MAX_RETRIES
                );
                self.paint(YELLOW, &s);
            }
            Event::Usage(u) => self.turn.add(u),
            Event::Fallback { from, to, sticky } => {
                self.end_reasoning();
                self.out.line_break();
                let s = if sticky {
                    format!("[answered by {to}, the fallback for {from}]\n")
                } else {
                    format!("[{from} declined; {to} continues]\n")
                };
                self.paint(YELLOW, &s);
            }
            Event::Log(m) => {
                let l = session::message_line(m);
                self.log_line(&l);
            }
        }
    }

    /// `* read notes.txt`
    pub fn tool_call(&mut self, summary: &str) {
        self.end_reasoning();
        self.out.line_break();
        // Room for a fetch summary: an origin (up to 267 characters) is never cut; the tool
        // shortens the path itself and says so.
        let s = format!("* {}\n", one_line(summary, 420));
        self.paint(CYAN, &s);
        self.flush();
    }

    /// `  -> 12 lines` / `  -> error: ...`
    pub fn tool_result(&mut self, content: &str, is_error: bool) {
        // The first line, or the tool's closing note (`[exit status 1]`, `[lines 1-2000 of
        // 5000; ...]`), which says more.
        let last = content.lines().next_back().unwrap_or("");
        let first = if last.starts_with('[') && last.ends_with(']') {
            last
        } else {
            content.lines().find(|l| !l.trim().is_empty()).unwrap_or("")
        };
        let n = content.lines().count();
        let more = if n > 1 {
            format!(" (+{} lines)", n - 1)
        } else {
            String::new()
        };
        let s = format!(
            "  -> {}{}{more}\n",
            if is_error { "error: " } else { "" },
            one_line(first, 100)
        );
        self.paint(if is_error { RED } else { DIM }, &s);
        self.flush();
    }

    /// An approval question (the answer is read by the caller).
    pub fn ask(&mut self, preview: &str, question: &str) {
        for l in preview.lines() {
            let s = format!("  | {}\n", one_line(l, 150));
            self.paint(DIM, &s);
        }
        let s = format!("  {question} {CHOICES}");
        self.paint(YELLOW, &s);
        self.flush();
    }

    pub fn warn(&mut self, msg: &str) {
        self.end_reasoning();
        self.out.line_break();
        let s = format!("agent: {msg}\n");
        if !self.out.err_msg(&s) {
            self.paint(YELLOW, &s);
        }
    }

    pub fn error(&mut self, msg: &str) {
        self.end_reasoning();
        self.out.line_break();
        let s = format!("agent: error: {msg}\n");
        if !self.out.err_msg(&s) {
            self.paint(RED, &s);
        }
    }

    pub fn note(&mut self, msg: &str) {
        self.end_reasoning();
        self.out.line_break();
        let s = format!("{msg}\n");
        self.paint(DIM, &s);
    }

    /// Ends the turn's output on a fresh line.
    pub fn end_turn(&mut self) {
        self.end_reasoning();
        self.out.line_break();
    }
}

/// `s` cut to `max` characters, control characters made visible.
/// The end of every approval question: the answer is a line.
pub const CHOICES: &str = "[y]es / [a]lways / [n]o, then Enter: ";

pub fn one_line(s: &str, max: usize) -> String {
    let mut o = String::new();
    for (i, c) in s.chars().enumerate() {
        if i >= max {
            o.push_str("...");
            break;
        }
        o.push(if c.is_control() { ' ' } else { c });
    }
    o
}

/// `1234` -> `1.2k`.
pub fn tokens(n: u64) -> String {
    if n >= 10_000 {
        format!("{}k", n / 1000)
    } else if n >= 1000 {
        format!("{}.{}k", n / 1000, n % 1000 / 100)
    } else {
        format!("{n}")
    }
}
