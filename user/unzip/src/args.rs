//! unzip's command line: `unzip [-l] [-o] [-q] [-d DIR] ARCHIVE.zip [MEMBER...]`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opts {
    /// List instead of extracting.
    pub list: bool,
    /// Replace existing files.
    pub overwrite: bool,
    pub quiet: bool,
    /// Where to extract (default: the working directory).
    pub dir: Option<String>,
    pub archive: String,
    /// Members to list or extract (patterns: see `vibe_archive::path::matches`); empty: all.
    pub members: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgError {
    Help,
    Bad(String),
}

pub const USAGE: &str = "usage: unzip [-l] [-o] [-q] [-d DIR] ARCHIVE.zip [MEMBER...]\n\
\x20 -l list   -o overwrite existing files   -q quiet   -d DIR extract into DIR\n\
\x20 MEMBER: names to list or extract ('*' and '?' match)\n";

pub fn parse(args: &[&str]) -> Result<Opts, ArgError> {
    let mut o = Opts {
        list: false,
        overwrite: false,
        quiet: false,
        dir: None,
        archive: String::new(),
        members: Vec::new(),
    };
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    let mut opts_done = false;
    while i < args.len() {
        let a = args[i];
        i += 1;
        if opts_done || a == "-" || !a.starts_with('-') {
            rest.push(String::from(a));
            continue;
        }
        if a == "--" {
            opts_done = true;
            continue;
        }
        if a == "--help" {
            return Err(ArgError::Help);
        }
        for (k, c) in a[1..].char_indices() {
            match c {
                'l' => o.list = true,
                'o' => o.overwrite = true,
                'q' => o.quiet = true,
                'h' => return Err(ArgError::Help),
                'd' => {
                    let tail = &a[1 + k + 1..];
                    o.dir = Some(if !tail.is_empty() {
                        String::from(tail)
                    } else {
                        let v = args.get(i).ok_or_else(|| {
                            ArgError::Bad(String::from("option '-d' needs a value"))
                        })?;
                        i += 1;
                        String::from(*v)
                    });
                    break;
                }
                _ => return Err(ArgError::Bad(format!("unknown option '-{c}'"))),
            }
        }
    }
    let mut rest = rest.into_iter();
    o.archive = rest
        .next()
        .ok_or_else(|| ArgError::Bad(String::from("no archive given")))?;
    o.members = rest.collect();
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forms() {
        let o = parse(&["-o", "a.zip", "x", "-d", "out", "y"]).unwrap();
        assert!(o.overwrite && !o.list);
        assert_eq!(o.archive, "a.zip");
        assert_eq!(o.members, ["x", "y"]);
        assert_eq!(o.dir.as_deref(), Some("out"));
        let o = parse(&["-lq", "a.zip"]).unwrap();
        assert!(o.list && o.quiet);
        let o = parse(&["-dout", "a.zip", "--", "-m"]).unwrap();
        assert_eq!(o.dir.as_deref(), Some("out"));
        assert_eq!(o.members, ["-m"]);
        assert!(matches!(parse(&[]), Err(ArgError::Bad(_))));
        assert!(matches!(parse(&["-d"]), Err(ArgError::Bad(_))));
        assert!(matches!(parse(&["-z", "a"]), Err(ArgError::Bad(_))));
        assert_eq!(parse(&["-h"]), Err(ArgError::Help));
    }
}
