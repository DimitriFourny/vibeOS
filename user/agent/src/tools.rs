//! The built-in tools: read, write, edit, list, search, run.
//!
//! File tools reach the filesystem only through [`Workspace`], which confines every path to
//! the workspace root (`vibe_agent::workspace::resolve`). It is the seam where a kernel
//! directory handle can replace the path check later (open relative to a capability
//! instead of checking prefixes), with no change to the tools.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_agent::text;
use vibe_agent::tool::{Kind, Param, Permission, Registry, Tool, ToolOutput, ToolSpec};
use vibe_agent::workspace;
use vibe_json::Value;
use vibe_rt::fs;
use vibe_rt::time::{Duration, Instant};

use crate::exec;
use crate::term::In;

/// Largest file `read`, `edit` and `search` load.
const FILE_MAX: u64 = 8 << 20;
/// Largest text `read` returns.
const READ_OUT_MAX: usize = 48 * 1024;
const READ_LINES: usize = 2000;
const WRITE_MAX: usize = 4 << 20;
const LIST_MAX: usize = 500;
const SEARCH_MATCHES: usize = 100;
const SEARCH_FILES: usize = 2000;
const SEARCH_DEPTH: usize = 12;
const SEARCH_FILE_MAX: u64 = 1 << 20;
const RUN_DEFAULT_S: u64 = 30;
const RUN_MAX_S: u64 = 600;
/// Output `run` keeps (head and tail).
pub const RUN_OUT_MAX: usize = 32 * 1024;

/// The directory the agent works in.
pub struct Workspace {
    pub root: String,
}

impl Workspace {
    /// The absolute path for a path the model gave, if it stays inside.
    pub fn path(&self, p: &str) -> Result<String, String> {
        workspace::resolve(&self.root, p).map_err(|e| format!("{p}: {e} ({})", self.root))
    }

    pub fn show<'a>(&self, abs: &'a str) -> &'a str {
        workspace::display(&self.root, abs)
    }

    pub fn read(&self, abs: &str, max: u64) -> Result<Vec<u8>, String> {
        let m = fs::metadata(abs).map_err(|e| format!("{}: {e}", self.show(abs)))?;
        if m.is_dir() {
            return Err(format!("{} is a directory (use list)", self.show(abs)));
        }
        if m.len() > max {
            return Err(format!(
                "{} is too large ({} bytes, limit {max})",
                self.show(abs),
                m.len()
            ));
        }
        fs::read(abs).map_err(|e| format!("{}: {e}", self.show(abs)))
    }

    pub fn write(&self, abs: &str, data: &[u8]) -> Result<(), String> {
        if let Some(dir) = fs::path::parent(abs)
            && !fs::exists(dir)
        {
            fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", self.show(dir)))?;
        }
        fs::write_atomic(abs, data).map_err(|e| format!("{}: {e}", self.show(abs)))
    }

    pub fn list(&self, abs: &str) -> Result<Vec<fs::DirEntry>, String> {
        let rd = fs::read_dir(abs).map_err(|e| format!("{}: {e}", self.show(abs)))?;
        let mut v: Vec<fs::DirEntry> = rd.flatten().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(v)
    }
}

/// What the tools work with.
pub struct Ctx {
    pub ws: Workspace,
    pub input: In,
}

fn str_arg<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn int_arg(v: &Value, k: &str) -> Option<i64> {
    v.get(k).and_then(Value::as_i64)
}

const P_PATH: Param = Param {
    name: "path",
    kind: Kind::String,
    required: true,
    description: "file path, relative to the workspace",
};

// ---- read --------------------------------------------------------------------------------

static READ: ToolSpec = ToolSpec {
    name: "read",
    description: "Read a text file in the workspace. Returns at most 2000 lines / 48 KiB; for more, call again with offset (1-based line number) and limit.",
    params: &[
        P_PATH,
        Param {
            name: "offset",
            kind: Kind::Integer,
            required: false,
            description: "first line to return (1-based, default 1)",
        },
        Param {
            name: "limit",
            kind: Kind::Integer,
            required: false,
            description: "number of lines (default 2000)",
        },
    ],
    permission: Permission::Free,
};

struct Read;

impl Tool<Ctx> for Read {
    fn spec(&self) -> &ToolSpec {
        &READ
    }
    fn summary(&self, v: &Value) -> String {
        match int_arg(v, "offset") {
            Some(o) => format!("read {} (from line {o})", str_arg(v, "path")),
            None => format!("read {}", str_arg(v, "path")),
        }
    }
    fn run(&mut self, v: &Value, cx: &mut Ctx) -> ToolOutput {
        let r: Result<String, String> = (|| {
            let abs = cx.ws.path(str_arg(v, "path"))?;
            let data = cx.ws.read(&abs, FILE_MAX)?;
            if text::is_binary(&data) {
                return Err(format!(
                    "{} is a binary file ({} bytes)",
                    cx.ws.show(&abs),
                    data.len()
                ));
            }
            let t = core::str::from_utf8(&data).unwrap_or("");
            let off = int_arg(v, "offset").unwrap_or(1).max(1) as usize;
            let lim = int_arg(v, "limit")
                .unwrap_or(READ_LINES as i64)
                .clamp(1, READ_LINES as i64) as usize;
            Ok(text::line_window(t, off, lim, READ_OUT_MAX))
        })();
        r.map_or_else(ToolOutput::err, ToolOutput::ok)
    }
}

// ---- write -------------------------------------------------------------------------------

static WRITE: ToolSpec = ToolSpec {
    name: "write",
    description: "Create or overwrite a file in the workspace with the given content (parent directories are created). For a change to an existing file prefer edit.",
    params: &[
        P_PATH,
        Param {
            name: "content",
            kind: Kind::String,
            required: true,
            description: "the complete new content",
        },
    ],
    permission: Permission::Ask,
};

struct Write;

impl Tool<Ctx> for Write {
    fn spec(&self) -> &ToolSpec {
        &WRITE
    }
    fn summary(&self, v: &Value) -> String {
        format!(
            "write {} ({} bytes)",
            str_arg(v, "path"),
            str_arg(v, "content").len()
        )
    }
    fn run(&mut self, v: &Value, cx: &mut Ctx) -> ToolOutput {
        let r: Result<String, String> = (|| {
            let abs = cx.ws.path(str_arg(v, "path"))?;
            let c = str_arg(v, "content");
            if c.len() > WRITE_MAX {
                return Err(format!(
                    "content too large ({} bytes, limit {WRITE_MAX})",
                    c.len()
                ));
            }
            let existed = fs::exists(&abs);
            cx.ws.write(&abs, c.as_bytes())?;
            Ok(format!(
                "{} {} ({} bytes)",
                if existed { "overwrote" } else { "created" },
                cx.ws.show(&abs),
                c.len()
            ))
        })();
        r.map_or_else(ToolOutput::err, ToolOutput::ok)
    }
}

// ---- edit --------------------------------------------------------------------------------

static EDIT: ToolSpec = ToolSpec {
    name: "edit",
    description: "Replace one exact occurrence of old_text with new_text in a workspace file. old_text must occur exactly once, whitespace included: add surrounding lines to make it unique.",
    params: &[
        P_PATH,
        Param {
            name: "old_text",
            kind: Kind::String,
            required: true,
            description: "the exact text to replace",
        },
        Param {
            name: "new_text",
            kind: Kind::String,
            required: true,
            description: "the replacement",
        },
    ],
    permission: Permission::Ask,
};

struct Edit;

impl Tool<Ctx> for Edit {
    fn spec(&self) -> &ToolSpec {
        &EDIT
    }
    fn summary(&self, v: &Value) -> String {
        format!(
            "edit {} (-{} +{} lines)",
            str_arg(v, "path"),
            str_arg(v, "old_text").lines().count(),
            str_arg(v, "new_text").lines().count()
        )
    }
    fn run(&mut self, v: &Value, cx: &mut Ctx) -> ToolOutput {
        let r: Result<String, String> = (|| {
            let abs = cx.ws.path(str_arg(v, "path"))?;
            let data = cx.ws.read(&abs, FILE_MAX)?;
            let t = core::str::from_utf8(&data)
                .map_err(|_| format!("{} is not UTF-8 text", cx.ws.show(&abs)))?;
            let new = text::replace_unique(t, str_arg(v, "old_text"), str_arg(v, "new_text"))
                .map_err(|e| format!("{}: {e}", cx.ws.show(&abs)))?;
            cx.ws.write(&abs, new.as_bytes())?;
            Ok(format!(
                "edited {} ({} -> {} bytes)",
                cx.ws.show(&abs),
                t.len(),
                new.len()
            ))
        })();
        r.map_or_else(ToolOutput::err, ToolOutput::ok)
    }
}

// ---- list --------------------------------------------------------------------------------

static LIST: ToolSpec = ToolSpec {
    name: "list",
    description: "List a directory of the workspace (default: its root): one entry per line, '/' after directories, file sizes in bytes.",
    params: &[Param {
        name: "path",
        kind: Kind::String,
        required: false,
        description: "directory, relative to the workspace (default '.')",
    }],
    permission: Permission::Free,
};

struct List;

impl Tool<Ctx> for List {
    fn spec(&self) -> &ToolSpec {
        &LIST
    }
    fn summary(&self, v: &Value) -> String {
        let p = str_arg(v, "path");
        format!("list {}", if p.is_empty() { "." } else { p })
    }
    fn run(&mut self, v: &Value, cx: &mut Ctx) -> ToolOutput {
        let r: Result<String, String> = (|| {
            let abs = cx.ws.path(str_arg(v, "path"))?;
            let entries = cx.ws.list(&abs)?;
            if entries.is_empty() {
                return Ok(format!("{} is empty", cx.ws.show(&abs)));
            }
            let mut out = String::new();
            for e in entries.iter().take(LIST_MAX) {
                if e.is_dir() {
                    out.push_str(&format!("{}/\n", e.name));
                } else {
                    out.push_str(&format!("{}  {}\n", e.name, e.size));
                }
            }
            if entries.len() > LIST_MAX {
                out.push_str(&format!(
                    "[{} more entries not shown]\n",
                    entries.len() - LIST_MAX
                ));
            }
            Ok(out)
        })();
        r.map_or_else(ToolOutput::err, ToolOutput::ok)
    }
}

// ---- search ------------------------------------------------------------------------------

static SEARCH: ToolSpec = ToolSpec {
    name: "search",
    description: "Find lines containing a text (exact, case-sensitive) in the files under a directory of the workspace (default: all of it). Returns 'path:line: text', at most 100 matches.",
    params: &[
        Param {
            name: "pattern",
            kind: Kind::String,
            required: true,
            description: "the text to find",
        },
        Param {
            name: "path",
            kind: Kind::String,
            required: false,
            description: "directory or file to search (default '.')",
        },
    ],
    permission: Permission::Free,
};

struct Search;

impl Tool<Ctx> for Search {
    fn spec(&self) -> &ToolSpec {
        &SEARCH
    }
    fn summary(&self, v: &Value) -> String {
        let p = str_arg(v, "path");
        format!(
            "search '{}' in {}",
            str_arg(v, "pattern"),
            if p.is_empty() { "." } else { p }
        )
    }
    fn run(&mut self, v: &Value, cx: &mut Ctx) -> ToolOutput {
        let pat = str_arg(v, "pattern");
        if pat.is_empty() {
            return ToolOutput::err("pattern is empty");
        }
        let abs = match cx.ws.path(str_arg(v, "path")) {
            Ok(a) => a,
            Err(e) => return ToolOutput::err(e),
        };
        let mut s = Walk {
            out: String::new(),
            matches: 0,
            files: 0,
            truncated: false,
        };
        s.walk(&cx.ws, &abs, pat, 0);
        if s.matches == 0 {
            return ToolOutput::ok(format!("no match for '{pat}' ({} files searched)", s.files));
        }
        if s.truncated {
            s.out
                .push_str("[search stopped at its limit: narrow the path or the pattern]\n");
        }
        ToolOutput::ok(s.out)
    }
}

struct Walk {
    out: String,
    matches: usize,
    files: usize,
    truncated: bool,
}

impl Walk {
    fn walk(&mut self, ws: &Workspace, abs: &str, pat: &str, depth: usize) {
        if self.truncated {
            return;
        }
        let Ok(m) = fs::metadata(abs) else { return };
        if !m.is_dir() {
            self.file(ws, abs, m.len(), pat);
            return;
        }
        if depth > SEARCH_DEPTH {
            self.truncated = true;
            return;
        }
        let Ok(entries) = ws.list(abs) else { return };
        for e in entries {
            let p = fs::path::join(abs, &e.name);
            if e.is_dir() {
                self.walk(ws, &p, pat, depth + 1);
            } else {
                self.file(ws, &p, e.size, pat);
            }
            if self.truncated {
                return;
            }
        }
    }

    fn file(&mut self, ws: &Workspace, abs: &str, size: u64, pat: &str) {
        self.files += 1;
        if self.files > SEARCH_FILES || self.matches >= SEARCH_MATCHES {
            self.truncated = true;
            return;
        }
        if size > SEARCH_FILE_MAX {
            return;
        }
        let Ok(data) = fs::read(abs) else { return };
        if text::is_binary(&data) {
            return;
        }
        let t = core::str::from_utf8(&data).unwrap_or("");
        for (n, l) in text::matching_lines(t, pat, SEARCH_MATCHES - self.matches, 200) {
            self.out.push_str(&format!("{}:{n}: {l}\n", ws.show(abs)));
            self.matches += 1;
        }
        if self.matches >= SEARCH_MATCHES {
            self.truncated = true;
        }
    }
}

// ---- run ---------------------------------------------------------------------------------

static RUN: ToolSpec = ToolSpec {
    name: "run",
    description: "Run a command line with /bin/sh -c in the workspace directory, e.g. \"grep -rn TODO src | head -n 20\". The shell has pipes, ; && ||, > >> < redirections, $VAR and * ? patterns; no if/for/while, no $(...), no here-documents, no 2> (errors share the output). Returns the output (the first and last 32 KiB at most) and the exit status. Ctrl-C or the timeout stops it.",
    params: &[
        Param {
            name: "command",
            kind: Kind::String,
            required: true,
            description: "the command line",
        },
        Param {
            name: "timeout",
            kind: Kind::Integer,
            required: false,
            description: "seconds before it is stopped (default 30, at most 600)",
        },
    ],
    permission: Permission::Ask,
};

struct Run;

impl Tool<Ctx> for Run {
    fn spec(&self) -> &ToolSpec {
        &RUN
    }
    fn summary(&self, v: &Value) -> String {
        format!("run {}", str_arg(v, "command"))
    }
    fn run(&mut self, v: &Value, cx: &mut Ctx) -> ToolOutput {
        let line = str_arg(v, "command");
        if line.trim().is_empty() {
            return ToolOutput::err("empty command");
        }
        let secs =
            int_arg(v, "timeout").map_or(RUN_DEFAULT_S, |s| s.clamp(1, RUN_MAX_S as i64) as u64);
        let deadline = Instant::after(Duration::from_secs(secs));
        match exec::capture(line, &cx.ws.root, deadline, RUN_OUT_MAX, &mut cx.input) {
            Err(e) => ToolOutput::err(e),
            Ok(c) => {
                let mut s = String::from_utf8_lossy(&c.output).into_owned();
                if !s.is_empty() && !s.ends_with('\n') {
                    s.push('\n');
                }
                let (end, err) = match (c.status, c.timed_out, c.interrupted) {
                    (_, true, _) => (format!("[stopped after the {secs} s timeout]"), true),
                    (_, _, true) => (String::from("[interrupted by the user (Ctrl-C)]"), true),
                    (Some(0), ..) => (String::from("[exit status 0]"), false),
                    (Some(127), ..) => (String::from("[exit status 127: command not found]"), true),
                    (Some(n), ..) => (format!("[exit status {n}]"), true),
                    (None, ..) => (String::from("[killed]"), true),
                };
                s.push_str(&end);
                ToolOutput {
                    content: s,
                    is_error: err,
                }
            }
        }
    }
}

pub fn registry() -> Registry<Ctx> {
    let mut r: Registry<Ctx> = Registry::new();
    r.add(Box::new(Read));
    r.add(Box::new(Write));
    r.add(Box::new(Edit));
    r.add(Box::new(List));
    r.add(Box::new(Search));
    r.add(Box::new(Run));
    r
}
