//! tar: creates (`-c`), lists (`-t`) and extracts (`-x`) tar archives (formats:
//! `vibe_archive::tar`), gzip-compressed with `-z` (detected by itself when reading).
//!
//! **Extracting** streams: one 64 KiB buffer whatever the archive's size, each file written
//! under a temporary name next to its target and renamed into place once complete (an existing
//! file is replaced; a truncated or corrupt archive, a full disk or Ctrl-C leaves no partial
//! file), with the member's modification time. A name that would leave the destination
//! (absolute, `..`), is empty, not UTF-8 or too long is refused with a message; links, devices,
//! FIFOs and other entry types are skipped with a message (vibeOS has no links: they are never
//! followed nor emulated). Any refusal or skip makes the status 1; the rest is still
//! extracted. Permissions and owners in the archive are ignored. A full disk stops the
//! extraction. Directory times are not restored (a directory cannot be opened for writing).
//!
//! **Creating** stores files and directories (recursively, sorted) as ustar, with pax headers
//! for long names and huge sizes; mode 0644/0755, owner 0, no user names. A leading `/` or
//! `../` is removed from names (with a notice). The archive file itself is never stored. With
//! `-f FILE` the archive is written under a temporary name and renamed into place at the end.
//! `-v` lists names, except when the archive goes to the output stream (the one stream carries
//! both).
//!
//! Status: 0 ok, 1 something was refused, skipped or failed, 2 usage.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use gzip::tool::{BUF, Fail, Src, Temp, Ui, describe};
use vibe_archive::path::{self, Refusal};
use vibe_archive::tar::{self, BLOCK, Entry, Event, Kind, WriteKind};
use vibe_flate::{Level, gzip as gz};
use vibe_rt::fs::{self, File};

use crate::args::{self, ArgError, Op, Opts};

/// tar's record size: archives are padded to a multiple of it (other tars expect it).
const RECORD: u64 = 20 * BLOCK as u64;
/// Longest name shown in a message or listing.
const SHOW: usize = 512;

pub fn main() -> i32 {
    let (mut ui, input) = Ui::take("tar");
    let argv: Vec<&str> = vibe_rt::process::args().skip(1).collect();
    let o = match args::parse(&argv) {
        Ok(o) => o,
        Err(ArgError::Help) => {
            ui.print(args::USAGE);
            return 0;
        }
        Err(ArgError::Bad(m)) => {
            ui.msg(format_args!("{m}"));
            ui.print(args::USAGE);
            return 2;
        }
    };
    let mut t = Tar {
        ui,
        found: vec![false; o.names.len()],
        o,
        status: 0,
        buf: vec![0; BUF],
    };
    let r = match t.o.op {
        Op::Create => t.create(),
        Op::Extract | Op::List => t.read(input),
    };
    match r {
        Ok(()) => {}
        Err(Fail::Closed) => t.status = t.status.max(1),
        Err(Fail::Interrupted) => t.status = 130,
        // What a Ctrl-C cut short is not an error of its own.
        Err(_) if t.ui.interrupted() => t.status = 130,
        Err(e) => {
            t.ui.msg(format_args!("{e}"));
            t.status = 1;
        }
    }
    t.ui.flush();
    t.status
}

struct Tar {
    ui: Ui,
    o: Opts,
    /// Which member names given on the command line matched something.
    found: Vec<bool>,
    status: i32,
    buf: Vec<u8>,
}

/// The archive's bytes when reading: the file or stream, through gzip when it starts with
/// gzip's magic.
struct Feed {
    src: Src,
    dec: Option<gz::Decoder>,
    raw: Vec<u8>,
    rpos: usize,
    rlen: usize,
    eof: bool,
    /// gzip: bytes other than padding followed the compressed data.
    trailing: bool,
}

impl Feed {
    fn open(mut src: Src, want_gzip: bool) -> Result<Feed, Fail> {
        let mut raw = vec![0u8; BUF];
        let rlen = src.read_full(&mut raw[..2])?;
        let gzip = rlen == 2 && raw[..2] == [0x1f, 0x8b];
        if want_gzip && !gzip {
            return Err(Fail::Msg(String::from("archive is not in gzip format")));
        }
        Ok(Feed {
            src,
            dec: gzip.then(gz::Decoder::new),
            raw,
            rpos: 0,
            rlen,
            eof: false,
            trailing: false,
        })
    }

    /// Archive bytes into `out`; 0 at the end.
    fn read(&mut self, out: &mut [u8]) -> Result<usize, Fail> {
        loop {
            if self.rpos == self.rlen && !self.eof {
                self.rpos = 0;
                self.rlen = self.src.read(&mut self.raw)?;
                self.eof = self.rlen == 0;
            }
            let Some(dec) = &mut self.dec else {
                let n = out.len().min(self.rlen - self.rpos);
                out[..n].copy_from_slice(&self.raw[self.rpos..self.rpos + n]);
                self.rpos += n;
                return Ok(n);
            };
            if self.eof {
                return match dec.finish() {
                    Ok(()) => Ok(0),
                    Err(vibe_flate::Error::TrailingData) => {
                        self.trailing = true;
                        Ok(0)
                    }
                    Err(e) => Err(Fail::Flate(e)),
                };
            }
            match dec.decode(&self.raw[self.rpos..self.rlen], out) {
                Ok(p) => {
                    self.rpos += p.consumed;
                    if p.produced > 0 {
                        return Ok(p.produced);
                    }
                    if p.consumed == 0 && self.rpos < self.rlen {
                        return Err(Fail::Msg(String::from("gzip decoder stalled")));
                    }
                }
                Err(vibe_flate::Error::TrailingData) => {
                    // Everything before was decoded and checked; the rest is not read.
                    self.trailing = true;
                    self.eof = true;
                    self.rpos = self.rlen;
                    return Ok(0);
                }
                Err(e) => return Err(Fail::Flate(e)),
            }
        }
    }
}

/// What happens to the current member's data.
enum Target {
    Skip,
    File {
        tmp: Temp,
        path: String,
        mtime: Option<u64>,
        left: u64,
    },
}

impl Tar {
    fn refuse(&mut self, args: core::fmt::Arguments) {
        self.ui.msg(args);
        self.status = 1;
    }

    fn dest(&self, rel: &str) -> String {
        match self.o.dir.as_deref() {
            Some(d) => format!("{}/{rel}", d.trim_end_matches('/')),
            None => String::from(rel),
        }
    }

    // ---- reading -------------------------------------------------------------------------

    fn read(&mut self, input: Option<vibe_rt::io::Stream>) -> Result<(), Fail> {
        let src = match self.o.file.clone() {
            Some(f) => {
                let file =
                    File::open(&f).map_err(|e| Fail::Msg(format!("{f}: {}", describe(e))))?;
                Src::File(file)
            }
            None => Src::Stream(input.ok_or_else(|| Fail::Msg(String::from("no input stream")))?),
        };
        // Extracting leaves temporary files: Ctrl-C is caught so they are removed (from a
        // pipeline, the producer ends and the read returns).
        if self.o.op == Op::Extract {
            self.ui.catch_interrupts();
        }
        if self.o.op == Op::Extract
            && let Some(d) = self.o.dir.as_deref()
            && !fs::metadata(d).is_ok_and(|m| m.is_dir())
        {
            return Err(Fail::Msg(format!("{d}: not a directory")));
        }
        let mut feed = Feed::open(src, self.o.gzip)?;
        let mut reader = tar::Reader::new();
        let mut target = Target::Skip;
        let mut buf = core::mem::take(&mut self.buf);
        let r = self.read_loop(&mut feed, &mut reader, &mut target, &mut buf);
        self.buf = buf;
        // A member cut short: its temporary file goes with `target`.
        drop(target);
        r?;
        reader.finish().map_err(|e| Fail::Msg(format!("{e}")))?;
        if feed.trailing {
            self.ui.msg(format_args!(
                "ignoring trailing garbage after the gzip data"
            ));
        }
        for (i, n) in self.o.names.iter().enumerate() {
            if !self.found[i] {
                let n = path::printable(n.as_bytes(), SHOW);
                self.ui.msg(format_args!("{n}: not found in archive"));
                self.status = 1;
            }
        }
        Ok(())
    }

    fn read_loop(
        &mut self,
        feed: &mut Feed,
        reader: &mut tar::Reader,
        target: &mut Target,
        buf: &mut [u8],
    ) -> Result<(), Fail> {
        let mut have = 0;
        loop {
            let n = feed.read(&mut buf[have..])?;
            if n == 0 {
                if have > 0 {
                    return Err(Fail::Msg(String::from("unexpected end of archive")));
                }
                return Ok(());
            }
            have += n;
            let whole = have / BLOCK * BLOCK;
            // A run of data blocks of the current member, written in one call.
            let mut run = (0, 0);
            let mut at = 0;
            while at < whole {
                let b: &[u8; BLOCK] = buf[at..at + BLOCK].try_into().unwrap();
                let ev = reader.block(b).map_err(|e| Fail::Msg(format!("{e}")))?;
                match ev {
                    Event::Data(n) => {
                        if run.1 == 0 {
                            run.0 = at;
                        }
                        run.1 += n;
                    }
                    ev => {
                        self.data(target, &buf[run.0..run.0 + run.1])?;
                        run = (0, 0);
                        if let Event::Entry(e) = ev {
                            *target = Target::Skip;
                            self.entry(e, target)?;
                        }
                    }
                }
                at += BLOCK;
            }
            self.data(target, &buf[run.0..run.0 + run.1])?;
            buf.copy_within(whole..have, 0);
            have -= whole;
            self.ui.check()?;
        }
    }

    fn data(&mut self, target: &mut Target, d: &[u8]) -> Result<(), Fail> {
        let Target::File {
            tmp,
            path,
            mtime,
            left,
        } = target
        else {
            return Ok(());
        };
        if !d.is_empty() {
            if let Err(e) = tmp.file().write_all(d) {
                let show = path::printable(path.as_bytes(), SHOW);
                *target = Target::Skip;
                if e == vibe_rt::Error::NO_SPACE {
                    return Err(Fail::Msg(format!("{show}: {}: stopping", describe(e))));
                }
                self.refuse(format_args!("{show}: {}", describe(e)));
                return Ok(());
            }
            *left -= d.len() as u64;
        }
        if *left == 0 {
            let (path, mtime) = (core::mem::take(path), *mtime);
            if let Target::File { tmp, .. } = core::mem::replace(target, Target::Skip)
                && let Err(e) = tmp.commit(&path, mtime)
            {
                let show = path::printable(path.as_bytes(), SHOW);
                self.refuse(format_args!("{show}: {}", describe(e)));
            }
        }
        Ok(())
    }

    fn selected(&mut self, key: &str) -> bool {
        if self.o.names.is_empty() {
            return true;
        }
        let mut any = false;
        for (i, p) in self.o.names.iter().enumerate() {
            if path::matches(p, key) {
                self.found[i] = true;
                any = true;
            }
        }
        any
    }

    fn entry(&mut self, e: Entry, target: &mut Target) -> Result<(), Fail> {
        let clean = path::sanitize(&e.name);
        let key = match &clean {
            Ok(p) => p.clone(),
            Err(_) => String::from_utf8_lossy(&e.name).into_owned(),
        };
        if !self.selected(&key) {
            return Ok(());
        }
        let show = path::printable(&e.name, SHOW);
        if self.o.op == Op::List {
            self.list(&e, &show);
            return Ok(());
        }
        let rel = match clean {
            Ok(p) => p,
            // "./" itself: the destination.
            Err(Refusal::Empty) if e.kind == Kind::Dir => return Ok(()),
            Err(r) => {
                self.refuse(format_args!("{show}: refused: {r}"));
                return Ok(());
            }
        };
        let Some(rel) = path::strip_components(&rel, self.o.strip) else {
            return Ok(());
        };
        let rel = String::from(rel);
        match e.kind {
            Kind::File => {}
            Kind::Dir => {
                if self.o.verbose {
                    self.ui
                        .printf(format_args!("{}/\n", path::printable(rel.as_bytes(), SHOW)));
                }
                if let Err(err) = fs::create_dir_all(&self.dest(&rel)) {
                    self.refuse(format_args!("{show}: {}", describe(err)));
                }
                return Ok(());
            }
            Kind::Link(hard) => {
                let to = path::printable(&e.link, SHOW);
                let what = if hard { "hard link" } else { "symbolic link" };
                self.refuse(format_args!("{show}: {what} to {to} not extracted"));
                return Ok(());
            }
            Kind::Special => {
                self.refuse(format_args!("{show}: special file not extracted"));
                return Ok(());
            }
            Kind::Other(t) => {
                let t = path::printable(&[t], 4);
                self.refuse(format_args!("{show}: entry type '{t}' not extracted"));
                return Ok(());
            }
        }
        if self.o.verbose {
            self.ui
                .printf(format_args!("{}\n", path::printable(rel.as_bytes(), SHOW)));
        }
        let dest = self.dest(&rel);
        if let Some((parent, _)) = dest.rsplit_once('/')
            && !parent.is_empty()
            && let Err(err) = fs::create_dir_all(parent)
        {
            self.refuse(format_args!("{show}: {}", describe(err)));
            return Ok(());
        }
        if fs::metadata(&dest).is_ok_and(|m| m.is_dir()) {
            self.refuse(format_args!(
                "{show}: a directory is in the way; not replaced"
            ));
            return Ok(());
        }
        let tmp = match Temp::beside(&dest) {
            Ok(t) => t,
            Err(err) => {
                if err == vibe_rt::Error::NO_SPACE {
                    return Err(Fail::Msg(format!("{show}: {}: stopping", describe(err))));
                }
                self.refuse(format_args!("{show}: {}", describe(err)));
                return Ok(());
            }
        };
        *target = Target::File {
            tmp,
            path: dest,
            mtime: e.mtime,
            left: e.size,
        };
        // An empty file is complete now.
        self.data(target, &[])
    }

    fn list(&mut self, e: &Entry, show: &str) {
        if !self.o.verbose {
            self.ui.printf(format_args!("{show}\n"));
            return;
        }
        let t = match e.kind {
            Kind::File => '-',
            Kind::Dir => 'd',
            Kind::Link(true) => 'h',
            Kind::Link(false) => 'l',
            Kind::Special => 'c',
            Kind::Other(_) => '?',
        };
        let (y, mo, d, h, mi) = civil(e.mtime.unwrap_or(0));
        self.ui.printf(format_args!(
            "{t} {:>12} {y:04}-{mo:02}-{d:02} {h:02}:{mi:02} {show}",
            e.size
        ));
        if let Kind::Link(_) = e.kind {
            let to = path::printable(&e.link, SHOW);
            self.ui.printf(format_args!(" -> {to}"));
        }
        self.ui.print("\n");
    }

    // ---- creating ------------------------------------------------------------------------

    fn create(&mut self) -> Result<(), Fail> {
        let mut sink = Sink {
            enc: self.o.gzip.then(|| {
                gz::Encoder::new(
                    Level::DEFAULT,
                    &gz::Header {
                        os: gz::OS_UNKNOWN,
                        ..gz::Header::default()
                    },
                )
            }),
            tmp: None,
            pending: Vec::with_capacity(BUF + 2 * BLOCK),
            out: vec![0; BUF],
            total: 0,
        };
        // The archive itself is never stored: its file and what it replaces.
        let mut skip: Vec<(u64, u64)> = Vec::new();
        let target = self.o.file.clone();
        if let Some(f) = &target {
            if let Ok(m) = fs::metadata(f) {
                if m.is_dir() {
                    return Err(Fail::Msg(format!("{f}: is a directory")));
                }
                skip.push((m.fs_id, m.ino));
            }
            let mut tmp =
                Temp::beside(f).map_err(|e| Fail::Msg(format!("{f}: {}", describe(e))))?;
            if let Ok(m) = tmp.file().metadata() {
                skip.push((m.fs_id, m.ino));
            }
            sink.tmp = Some(tmp);
            self.ui.catch_interrupts();
        }
        let verbose = self.o.verbose && target.is_some();
        let mut noted = false;
        let names = core::mem::take(&mut self.o.names);
        for arg in &names {
            let fs_path = match self.o.dir.as_deref() {
                Some(d) if !arg.starts_with('/') => format!("{}/{arg}", d.trim_end_matches('/')),
                _ => arg.clone(),
            };
            let (name, removed) = path::member_name(arg).unwrap_or((String::new(), true));
            let leading = arg.starts_with('/') || arg.split('/').any(|c| c == "..");
            if removed && leading && !noted {
                self.ui.msg(format_args!(
                    "removing leading '/' and '../' from member names"
                ));
                noted = true;
            }
            self.add_tree(&mut sink, fs_path, name, &skip, verbose)?;
        }
        sink.push(&tar::END);
        let pad = (RECORD - (sink.total + sink.pending.len() as u64) % RECORD) % RECORD;
        sink.pending.resize(sink.pending.len() + pad as usize, 0);
        sink.drain(&mut self.ui, true)?;
        if let (Some(tmp), Some(f)) = (sink.tmp.take(), &target) {
            tmp.commit(f, None)
                .map_err(|e| Fail::Msg(format!("{f}: {}", describe(e))))?;
        }
        Ok(())
    }

    /// Stores `fs_path` as `name` (empty: only its contents, for `.` and `/`), recursively.
    fn add_tree(
        &mut self,
        sink: &mut Sink,
        fs_path: String,
        name: String,
        skip: &[(u64, u64)],
        verbose: bool,
    ) -> Result<(), Fail> {
        let mut stack = vec![(fs_path, name)];
        while let Some((p, name)) = stack.pop() {
            self.ui.check()?;
            if sink.pending.len() >= BUF {
                sink.drain(&mut self.ui, false)?;
            }
            let show = path::printable(p.as_bytes(), SHOW);
            let meta = match fs::metadata(&p) {
                Ok(m) => m,
                Err(e) => {
                    self.refuse(format_args!("{show}: {}", describe(e)));
                    continue;
                }
            };
            if skip.contains(&(meta.fs_id, meta.ino)) {
                self.ui
                    .msg(format_args!("{show}: is the archive; not stored"));
                continue;
            }
            let mtime = meta.mtime / 1_000_000_000;
            if meta.is_dir() {
                if !name.is_empty() {
                    if verbose {
                        self.ui.printf(format_args!(
                            "{}/\n",
                            path::printable(name.as_bytes(), SHOW)
                        ));
                    }
                    let mut h = Vec::new();
                    tar::write_header(&name, WriteKind::Dir, mtime, &mut h)
                        .map_err(|e| Fail::Msg(format!("{show}: {e}")))?;
                    sink.push(&h);
                }
                let mut children: Vec<String> = Vec::new();
                match fs::read_dir(&p) {
                    Ok(rd) => {
                        for c in rd {
                            match c {
                                Ok(c) => children.push(c.name),
                                Err(e) => {
                                    self.refuse(format_args!("{show}: {}", describe(e)));
                                    break;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        self.refuse(format_args!("{show}: {}", describe(e)));
                        continue;
                    }
                }
                children.sort_unstable();
                let base = p.trim_end_matches('/');
                for c in children.into_iter().rev() {
                    let cp = format!("{base}/{c}");
                    let cn = if name.is_empty() {
                        c
                    } else {
                        format!("{name}/{c}")
                    };
                    stack.push((cp, cn));
                }
                continue;
            }
            if name.is_empty() {
                self.refuse(format_args!("{show}: no name to store it under"));
                continue;
            }
            let file = match File::open(&p) {
                Ok(f) => f,
                Err(e) => {
                    self.refuse(format_args!("{show}: {}", describe(e)));
                    continue;
                }
            };
            let size = file.metadata().map(|m| m.size).unwrap_or(meta.size);
            if verbose {
                self.ui
                    .printf(format_args!("{}\n", path::printable(name.as_bytes(), SHOW)));
            }
            let mut h = Vec::new();
            tar::write_header(&name, WriteKind::File(size), mtime, &mut h)
                .map_err(|e| Fail::Msg(format!("{show}: {e}")))?;
            sink.push(&h);
            let mut left = size;
            let mut buf = core::mem::take(&mut self.buf);
            let mut changed = false;
            while left > 0 {
                let want = (left.min(buf.len() as u64)) as usize;
                let n = match file.read(&mut buf[..want]) {
                    Ok(n) => n,
                    Err(e) => {
                        self.refuse(format_args!("{show}: {}", describe(e)));
                        0
                    }
                };
                if n == 0 {
                    // Shrank (or failed) while being read: the header's size still holds.
                    changed = true;
                    buf[..want].fill(0);
                    sink.push(&buf[..want]);
                    left -= want as u64;
                    continue;
                }
                sink.push(&buf[..n]);
                left -= n as u64;
                if sink.pending.len() >= BUF {
                    sink.drain(&mut self.ui, false)?;
                    self.ui.check()?;
                }
            }
            self.buf = buf;
            if changed || file.read(&mut [0u8; 1]).is_ok_and(|n| n > 0) {
                self.refuse(format_args!("{show}: file changed as it was read"));
            }
            sink.push(&[0u8; BLOCK][..tar::padding(size)]);
            if sink.pending.len() >= BUF {
                sink.drain(&mut self.ui, false)?;
            }
        }
        Ok(())
    }
}

/// The archive being written: tar bytes, through gzip with `-z`, to the temporary file or the
/// output stream.
struct Sink {
    enc: Option<gz::Encoder>,
    tmp: Option<Temp>,
    pending: Vec<u8>,
    out: Vec<u8>,
    /// Tar bytes drained so far.
    total: u64,
}

impl Sink {
    fn push(&mut self, b: &[u8]) {
        self.pending.extend_from_slice(b);
    }

    fn write(tmp: &mut Option<Temp>, ui: &mut Ui, d: &[u8]) -> Result<(), Fail> {
        match tmp {
            Some(t) => t.file().write_all(d).map_err(Fail::from),
            None => ui.data(d),
        }
    }

    fn drain(&mut self, ui: &mut Ui, finish: bool) -> Result<(), Fail> {
        self.total += self.pending.len() as u64;
        match &mut self.enc {
            None => Self::write(&mut self.tmp, ui, &self.pending)?,
            Some(enc) => {
                let mut pos = 0;
                loop {
                    let p = enc.encode(&self.pending[pos..], &mut self.out, finish)?;
                    pos += p.consumed;
                    Self::write(&mut self.tmp, ui, &self.out[..p.produced])?;
                    if p.done
                        || (!finish && pos == self.pending.len() && p.produced < self.out.len())
                    {
                        break;
                    }
                }
            }
        }
        self.pending.clear();
        Ok(())
    }
}

/// Year, month, day, hour, minute (UTC) of a time in seconds since the epoch.
fn civil(t: u64) -> (u64, u64, u64, u64, u64) {
    let days = (t / 86_400) as i64;
    let rem = t % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y as u64, m as u64, d as u64, rem / 3600, rem % 3600 / 60)
}
