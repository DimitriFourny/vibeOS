//! gzip's command line.

use alloc::string::String;
use alloc::vec::Vec;

/// Which program was run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Gzip,
    /// `gzip -d`
    Gunzip,
    /// `gzip -dc`
    Zcat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opts {
    pub decompress: bool,
    pub stdout: bool,
    pub keep: bool,
    pub force: bool,
    pub test: bool,
    pub level: u32,
    pub verbose: bool,
    pub quiet: bool,
    /// Do not store the file's name and time in the header (`-n`).
    pub no_name: bool,
    /// Files; empty (or `-`) means the input stream.
    pub files: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArgError {
    Help,
    Bad(String),
}

pub fn usage(mode: Mode) -> &'static str {
    match mode {
        Mode::Gzip => {
            "usage: gzip [-d] [-c] [-k] [-f] [-t] [-n] [-v] [-q] [-1..-9] [FILE...]\n\
             \x20 -d decompress   -c write to the output, keep files   -k keep input files\n\
             \x20 -f overwrite, compress names with .gz again   -t test integrity\n\
             \x20 -1 fastest .. -9 best (default 6)   -n do not store name and time\n\
             \x20 without FILE: the input stream to the output\n"
        }
        Mode::Gunzip => "usage: gunzip [-c] [-k] [-f] [-t] [-v] [-q] [FILE...]\n",
        Mode::Zcat => "usage: zcat [FILE...]\n",
    }
}

pub fn parse(mode: Mode, args: &[&str]) -> Result<Opts, ArgError> {
    let mut o = Opts {
        decompress: mode != Mode::Gzip,
        stdout: mode == Mode::Zcat,
        keep: false,
        force: false,
        test: false,
        level: 6,
        verbose: false,
        quiet: false,
        no_name: false,
        files: Vec::new(),
    };
    let mut opts_done = false;
    for &a in args {
        if opts_done || a == "-" || !a.starts_with('-') {
            o.files.push(String::from(a));
            continue;
        }
        if a == "--" {
            opts_done = true;
            continue;
        }
        if let Some(long) = a.strip_prefix("--") {
            match long {
                "decompress" | "uncompress" => o.decompress = true,
                "stdout" | "to-stdout" => o.stdout = true,
                "keep" => o.keep = true,
                "force" => o.force = true,
                "test" => o.test = true,
                "fast" => o.level = 1,
                "best" => o.level = 9,
                "verbose" => o.verbose = true,
                "quiet" => o.quiet = true,
                "no-name" => o.no_name = true,
                "help" => return Err(ArgError::Help),
                _ => return Err(ArgError::Bad(alloc::format!("unknown option '{a}'"))),
            }
            continue;
        }
        for c in a[1..].chars() {
            match c {
                'd' => o.decompress = true,
                'c' => o.stdout = true,
                'k' => o.keep = true,
                'f' => o.force = true,
                't' => o.test = true,
                'v' => o.verbose = true,
                'q' => o.quiet = true,
                'n' => o.no_name = true,
                'N' => o.no_name = false,
                'h' => return Err(ArgError::Help),
                '1'..='9' => o.level = c as u32 - '0' as u32,
                _ => return Err(ArgError::Bad(alloc::format!("unknown option '-{c}'"))),
            }
        }
    }
    if o.test {
        o.decompress = true;
    }
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options() {
        let o = parse(Mode::Gzip, &["-9ck", "a", "--", "-b"]).unwrap();
        assert!(o.stdout && o.keep && !o.decompress);
        assert_eq!(o.level, 9);
        assert_eq!(o.files, ["a", "-b"]);
        let o = parse(Mode::Gzip, &["-d", "-"]).unwrap();
        assert!(o.decompress);
        assert_eq!(o.files, ["-"]);
        assert!(parse(Mode::Gzip, &["-t"]).unwrap().decompress);
        assert!(parse(Mode::Gunzip, &[]).unwrap().decompress);
        let z = parse(Mode::Zcat, &["x.gz"]).unwrap();
        assert!(z.decompress && z.stdout);
        assert_eq!(parse(Mode::Gzip, &["--best"]).unwrap().level, 9);
        assert_eq!(
            parse(Mode::Gzip, &["-x"]),
            Err(ArgError::Bad("unknown option '-x'".into()))
        );
        assert_eq!(parse(Mode::Gzip, &["--help"]), Err(ArgError::Help));
    }
}
