//! gzip, gunzip, zcat: compress or decompress files in the gzip format (`vibe_flate::gzip`).
//!
//! ```text
//! gzip [-d] [-c] [-k] [-f] [-t] [-n] [-v] [-q] [-1..-9] [FILE...]
//! gunzip [...] = gzip -d       zcat [FILE...] = gzip -dc
//! ```
//!
//! `FILE` becomes `FILE.gz` (and back: `.gz`, `.tgz` -> `.tar`, `.z`); the original is removed
//! unless `-k` or `-c`. An existing output is not overwritten without `-f`. The output is
//! written under a temporary name and renamed into place once complete (a failure, a full
//! disk or Ctrl-C leaves no partial file); it gets the input's modification time. `-c` writes
//! to the output stream (several files: several members, which decompress as one); `-t`
//! checks integrity only. Without files (or with `-`) the input stream goes to the output
//! stream. Compressing stores the file's name and time unless `-n`.
//!
//! Decompressing reads every member of a file; zero bytes after the last one are padding;
//! other trailing bytes are reported ("trailing garbage ignored", status 2) after all the data
//! was written and verified. A corrupt or truncated file is an error and its output removed.
//! Status: 0 ok, 1 error, 2 warning (nothing else went wrong).
//!
//! The output stream is not checked for being a terminal: on vibeOS a pipe and the terminal
//! are both channels, so there is no reliable test.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_flate::{Level, gzip};
use vibe_rt::fs::{self, File};

use crate::args::{self, ArgError, Mode, Opts};
use crate::names::{self, NameError};
use crate::tool::{BUF, Fail, Src, Temp, Ui, describe};

/// Where decoded or encoded bytes go.
enum Dst<'a> {
    File(&'a mut File),
    Out,
    Null,
}

/// The compressor, passed in only by `gzip` so `gunzip` and `zcat` do not link the encoder.
type Compress = fn(&mut Run, &mut Src, Dst, &gzip::Header) -> Result<(u64, u64), Fail>;

struct Run {
    ui: Ui,
    input: Option<vibe_rt::io::Stream>,
    o: Opts,
    compress: Option<Compress>,
    status: i32,
    inbuf: Vec<u8>,
    outbuf: Vec<u8>,
}

/// `gzip`.
pub fn main() -> i32 {
    run(Mode::Gzip, Some(compress))
}

/// `gunzip` or `zcat`: decompression only.
pub fn main_decompress(mode: Mode) -> i32 {
    run(mode, None)
}

fn run(mode: Mode, compress: Option<Compress>) -> i32 {
    let prog = match mode {
        Mode::Gzip => "gzip",
        Mode::Gunzip => "gunzip",
        Mode::Zcat => "zcat",
    };
    let (mut ui, input) = Ui::take(prog);
    let argv: Vec<&str> = vibe_rt::process::args().skip(1).collect();
    let o = match args::parse(mode, &argv) {
        Ok(o) => o,
        Err(ArgError::Help) => {
            ui.print(args::usage(mode));
            return 0;
        }
        Err(ArgError::Bad(m)) => {
            ui.msg(format_args!("{m}"));
            ui.print(args::usage(mode));
            return 1;
        }
    };
    let mut r = Run {
        ui,
        input,
        o,
        compress,
        status: 0,
        inbuf: vec![0; BUF],
        outbuf: vec![0; BUF],
    };
    let files = core::mem::take(&mut r.o.files);
    if files.is_empty() {
        r.stream();
    }
    for f in &files {
        if f == "-" {
            r.stream();
        } else {
            r.file(f);
        }
        if r.status == 130 {
            break;
        }
    }
    r.ui.flush();
    r.status
}

impl Run {
    fn error(&mut self, what: &str, e: &Fail) {
        match e {
            Fail::Closed => {}
            Fail::Interrupted => self.status = 130,
            e => self.ui.msg(format_args!("{what}: {e}")),
        }
        if self.status != 130 {
            self.status = 1;
        }
    }

    fn warn(&mut self, args: core::fmt::Arguments) {
        if !self.o.quiet {
            self.ui.msg(args);
        }
        if self.status == 0 {
            self.status = 2;
        }
    }

    /// The input stream to the output stream (or nowhere with `-t`).
    fn stream(&mut self) {
        let Some(input) = self.input.take() else {
            self.error("stdin", &Fail::Msg(String::from("no input stream")));
            return;
        };
        let mut src = Src::Stream(input);
        let dst = if self.o.test { Dst::Null } else { Dst::Out };
        let r = if self.o.decompress {
            self.decompress(&mut src, dst)
        } else {
            self.encode(&mut src, dst, &anonymous())
        };
        match r {
            Ok(_) => {}
            Err(Fail::Flate(vibe_flate::Error::TrailingData)) => self.warn(format_args!(
                "stdin: decompression OK, trailing garbage ignored"
            )),
            Err(e) => self.error("stdin", &e),
        }
    }

    fn file(&mut self, name: &str) {
        let meta = match fs::metadata(name) {
            Ok(m) => m,
            Err(e) => return self.error(name, &Fail::Sys(e)),
        };
        if meta.is_dir() {
            return self.warn(format_args!("{name} is a directory -- ignored"));
        }
        let f = match File::open(name) {
            Ok(f) => f,
            Err(e) => return self.error(name, &Fail::Sys(e)),
        };
        let mtime = (meta.mtime > 0).then_some(meta.mtime / 1_000_000_000);
        let mut src = Src::File(f);
        let header = || {
            let base = name.rsplit('/').next().unwrap_or(name);
            gzip::Header::with_name(
                base.as_bytes(),
                mtime.unwrap_or(0).min(u32::MAX as u64) as u32,
            )
        };
        if self.o.stdout || self.o.test {
            let dst = if self.o.test { Dst::Null } else { Dst::Out };
            let r = if self.o.decompress {
                self.decompress(&mut src, dst)
            } else {
                let h = if self.o.no_name {
                    anonymous()
                } else {
                    header()
                };
                self.encode(&mut src, dst, &h)
            };
            match r {
                Ok(_) => {
                    if self.o.test && self.o.verbose {
                        self.ui.msg(format_args!("{name}: OK"));
                    }
                }
                Err(Fail::Flate(vibe_flate::Error::TrailingData)) => self.warn(format_args!(
                    "{name}: decompression OK, trailing garbage ignored"
                )),
                Err(e) => self.error(name, &e),
            }
            return;
        }
        let target = if self.o.decompress {
            names::decompressed_name(name)
        } else {
            names::compressed_name(name)
        };
        let target = match target {
            Ok(t) => t,
            Err(NameError::AlreadyCompressed(s)) if !self.o.force => {
                return self.warn(format_args!("{name} already has {s} suffix -- unchanged"));
            }
            Err(NameError::AlreadyCompressed(_)) => alloc::format!("{name}.gz"),
            Err(NameError::UnknownSuffix) => {
                return self.warn(format_args!("{name}: unknown suffix -- ignored"));
            }
        };
        if !self.o.force && fs::exists(&target) {
            return self.error(
                &target,
                &Fail::Msg(String::from("already exists; not overwritten (use -f)")),
            );
        }
        let mut tmp = match Temp::beside(&target) {
            Ok(t) => t,
            Err(e) => return self.error(&target, &Fail::Sys(e)),
        };
        self.ui.catch_interrupts();
        let r = if self.o.decompress {
            self.decompress(&mut src, Dst::File(tmp.file()))
        } else {
            let h = if self.o.no_name {
                anonymous()
            } else {
                header()
            };
            self.encode(&mut src, Dst::File(tmp.file()), &h)
        };
        let (inn, out) = match r {
            Ok(v) => v,
            Err(Fail::Flate(vibe_flate::Error::TrailingData)) => {
                self.warn(format_args!(
                    "{name}: decompression OK, trailing garbage ignored"
                ));
                (0, 0)
            }
            Err(e) => {
                drop(tmp);
                return self.error(name, &e);
            }
        };
        if let Err(e) = tmp.commit(&target, mtime) {
            return self.error(&target, &Fail::Sys(e));
        }
        if !self.o.keep
            && let Err(e) = fs::remove_file(name)
        {
            self.ui
                .msg(format_args!("{name}: not removed: {}", describe(e)));
        }
        if self.o.verbose && inn > 0 {
            let (big, small) = if self.o.decompress {
                (out, inn)
            } else {
                (inn, out)
            };
            let pct = if big == 0 {
                0
            } else {
                (1000 * (big as i128 - small as i128) / big as i128) as i64
            };
            self.ui.msg(format_args!(
                "{name}: {}.{}% -- replaced with {target}",
                pct / 10,
                (pct % 10).abs()
            ));
        }
    }

    fn put(&mut self, dst: &mut Dst, n: usize) -> Result<(), Fail> {
        match dst {
            Dst::File(f) => f.write_all(&self.outbuf[..n]).map_err(Fail::from),
            Dst::Out => self.ui.data(&self.outbuf[..n]),
            Dst::Null => Ok(()),
        }
    }

    fn encode(&mut self, src: &mut Src, dst: Dst, h: &gzip::Header) -> Result<(u64, u64), Fail> {
        match self.compress {
            Some(f) => f(self, src, dst, h),
            None => Err(Fail::Msg(String::from("cannot compress"))),
        }
    }

    fn decompress(&mut self, src: &mut Src, mut dst: Dst) -> Result<(u64, u64), Fail> {
        let mut dec = gzip::Decoder::new();
        let (mut total_in, mut total_out) = (0u64, 0u64);
        loop {
            let n = src.read(&mut self.inbuf)?;
            if n == 0 {
                dec.finish()?;
                return Ok((total_in, total_out));
            }
            total_in += n as u64;
            let mut pos = 0;
            loop {
                let p = dec.decode(&self.inbuf[pos..n], &mut self.outbuf)?;
                pos += p.consumed;
                self.put(&mut dst, p.produced)?;
                total_out += p.produced as u64;
                if p.consumed == 0 && p.produced == 0 {
                    break;
                }
            }
            self.ui.check()?;
        }
    }
}

/// A header without name or time (`-n`, the input stream).
fn anonymous() -> gzip::Header {
    gzip::Header {
        os: gzip::OS_UNKNOWN,
        ..gzip::Header::default()
    }
}

/// Returns (bytes in, bytes out).
fn compress(
    r: &mut Run,
    src: &mut Src,
    mut dst: Dst,
    h: &gzip::Header,
) -> Result<(u64, u64), Fail> {
    let level = Level::new(r.o.level).unwrap_or(Level::DEFAULT);
    let mut enc = gzip::Encoder::new(level, h);
    let (mut total_in, mut total_out) = (0u64, 0u64);
    let mut eof = false;
    loop {
        let n = if eof { 0 } else { src.read(&mut r.inbuf)? };
        eof = n == 0;
        total_in += n as u64;
        let mut pos = 0;
        loop {
            let p = enc.encode(&r.inbuf[pos..n], &mut r.outbuf, eof)?;
            pos += p.consumed;
            r.put(&mut dst, p.produced)?;
            total_out += p.produced as u64;
            if p.done {
                return Ok((total_in, total_out));
            }
            if pos == n && p.produced < r.outbuf.len() {
                break;
            }
        }
        r.ui.check()?;
    }
}
