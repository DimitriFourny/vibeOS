//! tar's command line: `tar -c|-x|-t [-z] [-v] [-f FILE] [-C DIR] [--strip-components N]
//! [NAME...]`, the options also bundled (`-czf FILE`, `-fFILE`) or in the old style without a
//! dash (`tar xzf FILE`), and the long forms (`--file=FILE`, `--directory DIR`...).

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    Create,
    Extract,
    List,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opts {
    pub op: Op,
    /// The archive; `None` or `-`: the input stream (`-x`, `-t`) or the output stream (`-c`).
    pub file: Option<String>,
    /// Compress with gzip (`-c`); reading detects gzip by itself, `-z` then requires it.
    pub gzip: bool,
    pub verbose: bool,
    /// `-C`: where to extract, or what names are relative to when creating.
    pub dir: Option<String>,
    /// Leading components removed from names when extracting.
    pub strip: usize,
    /// Files to archive, or members to list or extract (patterns: see
    /// `vibe_archive::path::matches`).
    pub names: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgError {
    Help,
    Bad(String),
}

pub const USAGE: &str = "usage: tar -c|-x|-t [-z] [-v] [-f FILE] [-C DIR] [--strip-components N] [NAME...]\n\
\x20 -c create  -x extract  -t list   -f FILE archive (default or '-': the streams)\n\
\x20 -z gzip (detected when reading)   -v verbose   -C DIR extract into / create from DIR\n\
\x20 --strip-components N  drop N leading parts of names when extracting\n\
\x20 NAME: files to archive, or members to extract or list ('*' and '?' match)\n";

fn bad(m: String) -> ArgError {
    ArgError::Bad(m)
}

pub fn parse(args: &[&str]) -> Result<Opts, ArgError> {
    let mut op = None;
    let mut o = Opts {
        op: Op::List,
        file: None,
        gzip: false,
        verbose: false,
        dir: None,
        strip: 0,
        names: Vec::new(),
    };
    let set_op = |op: &mut Option<Op>, v: Op| -> Result<(), ArgError> {
        match *op {
            Some(p) if p != v => Err(bad(String::from("only one of -c, -x and -t may be given"))),
            _ => {
                *op = Some(v);
                Ok(())
            }
        }
    };
    let mut i = 0;
    let mut opts_done = false;
    while i < args.len() {
        let a = args[i];
        i += 1;
        if opts_done || a == "-" || (!a.starts_with('-') && (i > 1 || a.is_empty())) {
            o.names.push(String::from(a));
            continue;
        }
        if a == "--" {
            opts_done = true;
            continue;
        }
        if let Some(long) = a.strip_prefix("--") {
            let (key, inline) = match long.split_once('=') {
                Some((k, v)) => (k, Some(v)),
                None => (long, None),
            };
            let mut value = |name: &str| -> Result<String, ArgError> {
                if let Some(v) = inline {
                    return Ok(String::from(v));
                }
                let v = args
                    .get(i)
                    .ok_or_else(|| bad(format!("option '--{name}' needs a value")))?;
                i += 1;
                Ok(String::from(*v))
            };
            match key {
                "create" => set_op(&mut op, Op::Create)?,
                "extract" | "get" => set_op(&mut op, Op::Extract)?,
                "list" => set_op(&mut op, Op::List)?,
                "gzip" | "gunzip" | "ungzip" => o.gzip = true,
                "verbose" => o.verbose = true,
                "file" => o.file = Some(value(key)?),
                "directory" => o.dir = Some(value(key)?),
                "strip-components" => o.strip = count(&value(key)?)?,
                "help" => return Err(ArgError::Help),
                _ => return Err(bad(format!("unknown option '{a}'"))),
            }
            if inline.is_some() && !matches!(key, "file" | "directory" | "strip-components") {
                return Err(bad(format!("option '--{key}' takes no value")));
            }
            continue;
        }
        // A bundle of letters: `-czf` (a value is the rest of the bundle, else the next
        // argument) or, as the first argument, the old style `czf` (values from the next
        // arguments, in order).
        let old = !a.starts_with('-');
        let letters = if old { a } else { &a[1..] };
        for (k, c) in letters.char_indices() {
            let takes = matches!(c, 'f' | 'C');
            let value = if !takes {
                None
            } else if !old && k + 1 < letters.len() {
                Some(String::from(&letters[k + 1..]))
            } else {
                let v = args
                    .get(i)
                    .ok_or_else(|| bad(format!("option '-{c}' needs a value")))?;
                i += 1;
                Some(String::from(*v))
            };
            match c {
                'c' => set_op(&mut op, Op::Create)?,
                'x' => set_op(&mut op, Op::Extract)?,
                't' => set_op(&mut op, Op::List)?,
                'z' => o.gzip = true,
                'v' => o.verbose = true,
                'f' => o.file = value,
                'C' => o.dir = value,
                'h' => return Err(ArgError::Help),
                _ => return Err(bad(format!("unknown option '-{c}'"))),
            }
            if takes && !old {
                break;
            }
        }
    }
    o.op = op.ok_or_else(|| bad(String::from("one of -c, -x and -t is needed")))?;
    if o.op == Op::Create && o.names.is_empty() {
        return Err(bad(String::from("refusing to create an empty archive")));
    }
    if o.file.as_deref() == Some("-") {
        o.file = None;
    }
    Ok(o)
}

fn count(v: &str) -> Result<usize, ArgError> {
    v.parse::<usize>()
        .ok()
        .filter(|&n| n <= 4096)
        .ok_or_else(|| bad(format!("bad number '{v}'")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(a: &[&str]) -> Opts {
        parse(a).unwrap()
    }

    #[test]
    fn forms() {
        let o = p(&["-czf", "a.tgz", "d", "e"]);
        assert_eq!(o.op, Op::Create);
        assert!(o.gzip);
        assert_eq!(o.file.as_deref(), Some("a.tgz"));
        assert_eq!(o.names, ["d", "e"]);
        let o = p(&["xzvf", "a.tgz", "-C", "out", "m"]);
        assert_eq!(o.op, Op::Extract);
        assert!(o.gzip && o.verbose);
        assert_eq!(o.dir.as_deref(), Some("out"));
        assert_eq!(o.names, ["m"]);
        let o = p(&["xfC", "a.tar", "dest"]);
        assert_eq!(o.file.as_deref(), Some("a.tar"));
        assert_eq!(o.dir.as_deref(), Some("dest"));
        let o = p(&["-tfa.tar"]);
        assert_eq!((o.op, o.file.as_deref()), (Op::List, Some("a.tar")));
        let o = p(&["-x", "-f", "-", "--strip-components=2", "--directory", "d"]);
        assert_eq!(o.file, None);
        assert_eq!(o.strip, 2);
        assert_eq!(o.dir.as_deref(), Some("d"));
        let o = p(&[
            "--extract",
            "--file=x.tar",
            "--strip-components",
            "1",
            "--",
            "-odd",
        ]);
        assert_eq!(o.file.as_deref(), Some("x.tar"));
        assert_eq!(o.names, ["-odd"]);
        let o = p(&["-t"]);
        assert_eq!(o.file, None);
    }

    #[test]
    fn errors() {
        assert!(matches!(parse(&["-cx", "a"]), Err(ArgError::Bad(_))));
        assert!(matches!(parse(&["-v"]), Err(ArgError::Bad(_))));
        assert!(matches!(parse(&["-cf", "a.tar"]), Err(ArgError::Bad(_))));
        assert!(matches!(parse(&["-xf"]), Err(ArgError::Bad(_))));
        assert!(matches!(parse(&["-xq"]), Err(ArgError::Bad(_))));
        assert!(matches!(
            parse(&["-x", "--strip-components=x"]),
            Err(ArgError::Bad(_))
        ));
        assert!(matches!(
            parse(&["-x", "--verbose=1"]),
            Err(ArgError::Bad(_))
        ));
        assert_eq!(parse(&["--help"]), Err(ArgError::Help));
    }
}
