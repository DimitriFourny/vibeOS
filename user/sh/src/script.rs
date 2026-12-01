//! Running a file that is not a program: what the shell does when the kernel refuses a
//! command's file (`BAD_ELF`) — the decision only, on the file's first bytes.
//!
//! * `#!INTERPRETER [ARG]` on the first line: the script is run as
//!   `INTERPRETER [ARG] <script> <args...>`. The interpreter is an absolute path; what follows
//!   it on the line (trimmed) is one argument, as on Unix. The line must end within
//!   [`LINE_MAX`] bytes.
//! * No `#!`, and the start looks like text (no NUL byte, valid UTF-8): the shell runs it, as
//!   POSIX shells do for a file `execve` refuses. An empty file is an empty script (status 0).
//! * Anything else is not a program.
//!
//! vibe-fs has no permission bits: any text file can be run this way when named with a path.

/// Bytes of the file the shell reads to decide (one bounded read).
pub const PROBE: usize = 512;
/// The longest `#!` line (without its newline).
pub const LINE_MAX: usize = 255;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Script<'a> {
    /// `#!` line: the interpreter (absolute path) and its optional argument.
    Interpreter(&'a str, Option<&'a str>),
    /// Text without a `#!` line: run by `/bin/sh`.
    Shell,
    /// A `#!` line that is too long, not UTF-8, or names no absolute path.
    BadLine,
    /// Not text: the file stays refused.
    Binary,
}

/// Decides how to run a file from its first bytes `head` (at most [`PROBE`]; fewer only if
/// the file is that short).
pub fn classify(head: &[u8]) -> Script<'_> {
    let Some(rest) = head.strip_prefix(b"#!") else {
        return if looks_like_text(head) {
            Script::Shell
        } else {
            Script::Binary
        };
    };
    let line = match rest.iter().position(|&b| b == b'\n') {
        Some(i) if i <= LINE_MAX => &rest[..i],
        Some(_) => return Script::BadLine,
        // The whole file is the `#!` line (a script that does nothing).
        None if head.len() < PROBE && rest.len() <= LINE_MAX => rest,
        None => return Script::BadLine,
    };
    let Ok(line) = core::str::from_utf8(line) else {
        return Script::BadLine;
    };
    let line = line.trim_matches([' ', '\t', '\r']);
    let (interp, arg) = match line.find([' ', '\t']) {
        Some(i) => (&line[..i], Some(line[i..].trim_matches([' ', '\t']))),
        None => (line, None),
    };
    if !interp.starts_with('/') || interp.contains('\0') || arg.is_some_and(|a| a.contains('\0')) {
        return Script::BadLine;
    }
    Script::Interpreter(interp, arg)
}

/// No NUL byte and valid UTF-8 (a character cut by the end of the probe is fine).
fn looks_like_text(head: &[u8]) -> bool {
    if head.contains(&0) {
        return false;
    }
    match core::str::from_utf8(head) {
        Ok(_) => true,
        Err(e) => e.error_len().is_none() && head.len() >= PROBE,
    }
}
