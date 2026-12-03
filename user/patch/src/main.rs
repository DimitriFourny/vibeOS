//! patch: applies a unified diff (from `diff -u`, `git diff`, a model...) to files.
//!
//! `patch [-p N] [-R] [--dry-run] [-i PATCHFILE] [FILE] [< PATCHFILE]`: `-p N` strips N
//! leading components from the names in the diff (without `-p`: only the base name is kept),
//! `-R` reverses the patch, `--dry-run` checks without writing, `-i` reads the patch from a
//! file instead of the input, FILE applies every hunk to that file instead of the named ones.
//! Several files per diff; created (`--- /dev/null`) and deleted (`+++ /dev/null`) files.
//!
//! Hunks must match exactly (no fuzz); one that is not where its header says is searched for
//! nearby ("succeeded at L (offset N lines)"). A file whose hunks do not all apply is left
//! untouched; others are still patched. **Names from the diff are refused** if absolute or
//! containing `..` (after `-p`): nothing is written outside the working directory. Files are
//! written to a temporary file beside them, then renamed over them (atomic). Patch and files
//! are read whole, at most 32 MiB each. Status: 0 all applied, 1 some file failed or was
//! refused, 2 trouble (bad usage, malformed patch, unreadable input).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::fs::{self, File, path};
use vibe_rt::io::Read;
use vibe_rt::process;
use vibe_text::patch::{self, FilePatch};

vibe_rt::entry!(main);

const USAGE: &str = "usage: patch [-p N] [-R] [--dry-run] [-i PATCHFILE] [FILE]\n";
const MAX_SIZE: usize = 32 << 20;

struct Opts {
    strip: Option<usize>,
    reverse: bool,
    dry: bool,
}

fn read_limited(r: &mut dyn Read) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    loop {
        if buf.len() > MAX_SIZE {
            return Err(String::from("larger than 32 MiB: refused"));
        }
        if buf.capacity() - buf.len() < 64 * 1024
            && buf
                .try_reserve(buf.len().clamp(64 * 1024, 8 << 20))
                .is_err()
        {
            return Err(String::from("out of memory"));
        }
        let len = buf.len();
        let room = (buf.capacity() - len).min(256 * 1024);
        buf.resize(len + room, 0);
        match r.read(&mut buf[len..]) {
            Ok(0) => {
                buf.truncate(len);
                return Ok(buf);
            }
            Ok(n) => buf.truncate(len + n),
            Err(e) => return Err(format!("{e}")),
        }
    }
}

fn main() -> i32 {
    let mut io = Io::take();
    let mut o = Opts {
        strip: None,
        reverse: false,
        dry: false,
    };
    let mut patch_file: Option<&str> = None;
    let mut ops: Vec<&str> = Vec::new();
    let mut args = process::args().skip(1);
    while let Some(a) = args.next() {
        match a {
            "--dry-run" => o.dry = true,
            "-R" | "--reverse" => o.reverse = true,
            "-p" | "-i" => {
                let Some(v) = args.next() else {
                    let _ = io.err().write_str(USAGE);
                    return 2;
                };
                if a == "-i" {
                    patch_file = Some(v);
                } else {
                    let Ok(n) = v.parse() else {
                        let _ = io.err().write_str(USAGE);
                        return 2;
                    };
                    o.strip = Some(n);
                }
            }
            _ if a.starts_with("-p") => {
                let Ok(n) = a[2..].parse() else {
                    let _ = io.err().write_str(USAGE);
                    return 2;
                };
                o.strip = Some(n);
            }
            _ if a.starts_with("-i") && a.len() > 2 => patch_file = Some(&a[2..]),
            _ if a.starts_with('-') && a.len() > 1 => {
                let _ = write!(io.err(), "patch: unknown option {a}\n{USAGE}");
                return 2;
            }
            _ => ops.push(a),
        }
    }
    if ops.len() > 1 {
        let _ = io.err().write_str(USAGE);
        return 2;
    }
    let text = match patch_file {
        Some(p) => File::open(p)
            .map_err(|e| format!("{e}"))
            .and_then(|mut f| read_limited(&mut f)),
        None => match io.input.as_mut() {
            Some(i) => read_limited(i),
            None => Ok(Vec::new()),
        },
    };
    let text = match text {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(io.err(), "patch: reading the patch: {e}");
            return 2;
        }
    };
    let patches = match patch::parse(&text) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(io.err(), "patch: malformed patch at {e}");
            return 2;
        }
    };
    if patches.is_empty() {
        let _ = writeln!(io.err(), "patch: no unified diff found in the input");
        return 2;
    }
    drop(text);
    let mut failed = false;
    // Dry runs remember their results so later file patches see earlier ones.
    let mut staged: Vec<(String, Option<Vec<u8>>)> = Vec::new();
    for fp in &patches {
        if !one_file(fp, ops.first().copied(), &o, &mut staged, &mut io) {
            failed = true;
        }
    }
    failed as i32
}

fn name_of(n: &[u8]) -> String {
    String::from_utf8_lossy(n).into_owned()
}

/// Applies one file's hunks; false if it failed or was refused.
fn one_file(
    fp: &FilePatch,
    explicit: Option<&str>,
    o: &Opts,
    staged: &mut Vec<(String, Option<Vec<u8>>)>,
    io: &mut Io,
) -> bool {
    // Created/deleted as seen in the direction we apply.
    let (creates, deletes) = if o.reverse {
        (fp.deletes(), fp.creates())
    } else {
        (fp.creates(), fp.deletes())
    };
    let target = match explicit {
        Some(f) => String::from(f),
        None => {
            let mut cands: Vec<String> = Vec::new();
            for n in [&fp.old, &fp.new] {
                if n == patch::DEV_NULL {
                    continue;
                }
                match patch::target_path(n, o.strip) {
                    Ok(p) => cands.push(p),
                    Err(e) => {
                        let _ = writeln!(io.err(), "patch: refusing {}: {e}", name_of(n));
                        return false;
                    }
                }
            }
            let exists = |p: &String| {
                staged
                    .iter()
                    .rev()
                    .find(|s| &s.0 == p)
                    .map_or_else(|| fs::metadata(p).is_ok(), |s| s.1.is_some())
            };
            let pick = if creates {
                cands.last().cloned()
            } else if deletes {
                cands.first().cloned()
            } else {
                // The existing one; both existing: fewer components, then shorter.
                let mut ex: Vec<&String> = cands.iter().filter(|c| exists(c)).collect();
                ex.sort_by_key(|c| (c.matches('/').count(), path::file_name(c).len(), c.len()));
                ex.first()
                    .map(|s| (*s).clone())
                    .or_else(|| cands.last().cloned())
            };
            match pick {
                Some(p) => p,
                None => {
                    let _ = writeln!(
                        io.err(),
                        "patch: no file name in the header at line {}",
                        fp.line
                    );
                    return false;
                }
            }
        }
    };
    let verb = if o.dry { "checking" } else { "patching" };
    let _ = writeln!(io.out, "{verb} file {target}");
    let current: Option<Vec<u8>> = match staged.iter().rev().find(|s| s.0 == target) {
        Some(s) => s.1.clone(),
        None => match fs::metadata(&target) {
            Ok(m) if m.is_dir() => {
                let _ = writeln!(io.err(), "patch: {target} is a directory: not patched");
                return false;
            }
            Ok(m) if m.len() as usize > MAX_SIZE => {
                let _ = writeln!(io.err(), "patch: {target}: larger than 32 MiB: refused");
                return false;
            }
            Ok(_) => match File::open(&target)
                .map_err(|e| format!("{e}"))
                .and_then(|mut f| read_limited(&mut f))
            {
                Ok(d) => Some(d),
                Err(e) => {
                    let _ = writeln!(io.err(), "patch: {target}: {e}");
                    return false;
                }
            },
            Err(_) => None,
        },
    };
    let content = match (&current, creates) {
        (Some(c), true) if !c.is_empty() => {
            let _ = writeln!(
                io.err(),
                "patch: {target} already exists but the patch creates it: not patched"
            );
            return false;
        }
        (Some(c), _) => &c[..],
        (None, true) => &[][..],
        (None, false) => {
            let _ = writeln!(io.err(), "patch: {target}: no such file to patch");
            return false;
        }
    };
    let (result, placed) = match patch::apply(content, &fp.hunks, o.reverse) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(io.err(), "patch: {target}: {e}; file not changed");
            return false;
        }
    };
    for p in &placed {
        if p.offset != 0 {
            let s = if p.offset.unsigned_abs() == 1 {
                ""
            } else {
                "s"
            };
            let _ = writeln!(
                io.out,
                "Hunk #{} succeeded at {} (offset {} line{s}).",
                p.hunk, p.at, p.offset
            );
        }
    }
    let remove = deletes && result.is_empty();
    if deletes && !result.is_empty() {
        let _ = writeln!(
            io.err(),
            "patch: {target}: not deleted: content remains after patching"
        );
    }
    if o.dry {
        staged.push((target, if remove { None } else { Some(result) }));
        return true;
    }
    if remove {
        return match fs::remove_file(&target) {
            Ok(()) => true,
            Err(e) => {
                let _ = writeln!(io.err(), "patch: removing {target}: {e}");
                false
            }
        };
    }
    match write_atomic(&target, &result) {
        Ok(()) => true,
        Err(e) => {
            let _ = writeln!(io.err(), "patch: writing {target}: {e}; file not changed");
            false
        }
    }
}

/// Writes a temporary file beside `path`, then renames it over `path`.
fn write_atomic(target: &str, data: &[u8]) -> vibe_rt::Result<()> {
    if let Some(dir) = path::parent(target)
        && !dir.is_empty()
    {
        fs::create_dir_all(dir)?;
    }
    let mut n = 0;
    let (tmp, f) = loop {
        let t = format!("{target}.patch{n}~");
        match File::create_new(&t) {
            Ok(f) => break (t, f),
            Err(vibe_rt::Error::ALREADY_EXISTS) if n < 100 => n += 1,
            Err(e) => return Err(e),
        }
    };
    let r = f.write_all(data).and_then(|_| f.sync_all());
    drop(f);
    if let Err(e) = r.and_then(|_| fs::rename(&tmp, target)) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}
