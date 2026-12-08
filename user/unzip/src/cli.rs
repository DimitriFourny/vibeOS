//! unzip: lists (`-l`) and extracts zip archives (format: `vibe_archive::zip`): stored and
//! deflated entries, zip64, names in UTF-8 or CP437.
//!
//! Every file is streamed through a 64 KiB buffer to a temporary name next to its target,
//! checked (exactly its declared size — inflating stops one byte past it — and its CRC-32),
//! then renamed into place with the entry's time; a failure, a full disk or Ctrl-C leaves no
//! partial file. An existing file is kept (status 1) unless `-o`. Refused with a message
//! (status 1): names that would leave the destination (absolute, `..`), empty, not UTF-8 or too
//! long; encrypted entries, methods other than stored/deflated, symbolic links and special
//! files. Permissions in the archive are ignored. The whole archive is refused (status 2) when
//! it is not a zip file, its central directory is larger than
//! `vibe_archive::zip::MAX_CENTRAL_DIRECTORY` or inconsistent, or the entries to extract
//! overlap (the shape of the overlapping-entry zip bombs; also duplicates).
//!
//! Status: 0 ok, 1 entries skipped or failed, 2 not a usable zip file or bad usage.

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use gzip::tool::{BUF, Fail, Temp, Ui, describe};
use vibe_archive::path;
use vibe_archive::zip::{self, Directory, Entries, Entry};
use vibe_flate::Inflater;
use vibe_flate::crc32::Crc32;
use vibe_rt::fs::{self, File};

use crate::args::{self, ArgError, Opts};

/// Longest name shown in a message or listing.
const SHOW: usize = 512;

pub fn main() -> i32 {
    let (mut ui, _input) = Ui::take("unzip");
    let argv: Vec<&str> = vibe_rt::process::args().skip(1).collect();
    let o = match args::parse(&argv) {
        Ok(o) => o,
        Err(ArgError::Help) => {
            ui.print(args::USAGE);
            return 0;
        }
        Err(ArgError::Bad(m)) => {
            ui.msg_then(format_args!("{m}"), args::USAGE);
            return 2;
        }
    };
    let mut u = Unzip {
        ui,
        found: vec![false; o.members.len()],
        o,
        status: 0,
        full: false,
    };
    match u.run() {
        Ok(()) => {}
        Err(Fail::Interrupted) => u.status = 130,
        Err(Fail::Closed) => u.status = u.status.max(1),
        Err(e) => {
            u.ui.msg(format_args!("{}: {e}", u.o.archive));
            u.status = 2;
        }
    }
    u.ui.flush();
    u.status
}

struct Unzip {
    ui: Ui,
    o: Opts,
    found: Vec<bool>,
    status: i32,
    /// The disk is full: nothing more is extracted.
    full: bool,
}

/// What extracting an entry means.
enum Action {
    /// Not selected by the member names.
    Unselected,
    Dir(String),
    File(String),
    /// Refused or skipped, with the message.
    Refuse(String),
}

/// Reads exactly `buf.len()` bytes at `at`.
fn read_exact_at(f: &File, buf: &mut [u8], mut at: u64) -> Result<(), Fail> {
    let mut n = 0;
    while n < buf.len() {
        match f.read_at(&mut buf[n..], at)? {
            0 => return Err(Fail::Msg(String::from("unexpected end of file"))),
            k => {
                n += k;
                at += k as u64;
            }
        }
    }
    Ok(())
}

fn bad(e: vibe_archive::Error) -> Fail {
    Fail::Msg(format!("{e}"))
}

impl Unzip {
    fn refuse(&mut self, args: core::fmt::Arguments) {
        self.ui.msg(args);
        self.status = 1;
    }

    fn run(&mut self) -> Result<(), Fail> {
        let f = File::open(&self.o.archive)?;
        let len = f.metadata()?.size;
        let tail_len = (len.min(zip::TAIL as u64)) as usize;
        let mut tail = vec![0u8; tail_len];
        read_exact_at(&f, &mut tail, len - tail_len as u64)?;
        let mut dir = zip::find_directory(&tail, len).map_err(bad)?;
        drop(tail);
        if let Some(at) = dir.zip64_record {
            let mut rec = [0u8; zip::ZIP64_RECORD];
            read_exact_at(&f, &mut rec, at)?;
            dir = zip::parse_zip64_record(&rec, at).map_err(bad)?;
        }
        let mut cd = vec![0u8; dir.size as usize];
        read_exact_at(&f, &mut cd, dir.offset)?;
        self.ui.catch_interrupts();
        if self.o.list {
            self.list(&cd, &dir)?;
        } else {
            self.extract(&f, &cd, &dir)?;
        }
        for i in 0..self.o.members.len() {
            if !self.found[i] {
                let m = path::printable(self.o.members[i].as_bytes(), SHOW);
                self.refuse(format_args!("{m}: not found in archive"));
            }
        }
        Ok(())
    }

    fn selected(&mut self, key: &str) -> bool {
        if self.o.members.is_empty() {
            return true;
        }
        let mut any = false;
        for (i, p) in self.o.members.iter().enumerate() {
            if path::matches(p, key) {
                self.found[i] = true;
                any = true;
            }
        }
        any
    }

    fn list(&mut self, cd: &[u8], dir: &Directory) -> Result<(), Fail> {
        self.ui
            .print("   Length      Date    Time    Name\n---------  ---------- -----   ----\n");
        let (mut total, mut count) = (0u64, 0u64);
        for e in Entries::new(cd, dir.entries) {
            let e = e.map_err(bad)?;
            let name = e
                .name_text()
                .unwrap_or_else(|| String::from_utf8_lossy(e.name).into_owned());
            if !self.selected(&name) {
                continue;
            }
            let (y, mo, d, h, mi) = civil(e.mtime().unwrap_or(0));
            let show = path::printable(name.as_bytes(), SHOW);
            self.ui.printf(format_args!(
                "{:>9}  {y:04}-{mo:02}-{d:02} {h:02}:{mi:02}   {show}\n",
                e.size
            ));
            total = total.saturating_add(e.size);
            count += 1;
        }
        let s = if count == 1 { "" } else { "s" };
        self.ui.printf(format_args!(
            "---------                     -------\n{total:>9}                     {count} file{s}\n"
        ));
        Ok(())
    }

    fn classify(&mut self, e: &Entry) -> Action {
        let shown = path::printable(e.name, SHOW);
        let Some(name) = e.name_text() else {
            return if self.o.members.is_empty() {
                Action::Refuse(format!("{shown}: refused: name is not UTF-8"))
            } else {
                Action::Unselected
            };
        };
        let clean = path::sanitize(name.as_bytes());
        let key = clean.as_deref().unwrap_or(&name);
        if !self.selected(key) {
            return Action::Unselected;
        }
        let show = path::printable(name.as_bytes(), SHOW);
        let rel = match clean {
            Ok(p) => p,
            Err(r) => return Action::Refuse(format!("{show}: refused: {r}")),
        };
        if e.encrypted() {
            return Action::Refuse(format!("{show}: encrypted; not extracted"));
        }
        if e.is_symlink() {
            return Action::Refuse(format!("{show}: symbolic link not extracted"));
        }
        if e.is_special() {
            return Action::Refuse(format!("{show}: special file not extracted"));
        }
        if e.is_dir() {
            return Action::Dir(rel);
        }
        match e.method {
            zip::METHOD_STORED if e.compressed != e.size => {
                Action::Refuse(format!("{show}: stored sizes differ; not extracted"))
            }
            zip::METHOD_STORED | zip::METHOD_DEFLATED => Action::File(rel),
            m => Action::Refuse(format!(
                "{show}: compression method {m} not supported; not extracted"
            )),
        }
    }

    fn dest(&self, rel: &str) -> String {
        match self.o.dir.as_deref() {
            Some(d) => format!("{}/{rel}", d.trim_end_matches('/')),
            None => String::from(rel),
        }
    }

    fn extract(&mut self, f: &File, cd: &[u8], dir: &Directory) -> Result<(), Fail> {
        if let Some(d) = self.o.dir.clone() {
            fs::create_dir_all(&d).map_err(|e| Fail::Msg(format!("{d}: {}", describe(e))))?;
        }
        // Pass 1: where each file to extract lies; they must not overlap one another nor the
        // central directory.
        let mut spans: Vec<(u64, u64, u64)> = Vec::new(); // (header, data start, data end)
        let mut local = [0u8; zip::LOCAL_HEADER];
        for e in Entries::new(cd, dir.entries) {
            let e = e.map_err(bad)?;
            if !matches!(self.classify(&e), Action::File(_)) {
                continue;
            }
            read_exact_at(f, &mut local, e.offset)?;
            let start = zip::local_data_start(&local, e.offset).map_err(bad)?;
            let end = start
                .checked_add(e.compressed)
                .filter(|&end| end <= dir.offset)
                .ok_or_else(|| Fail::Msg(String::from("entry data outside the archive")))?;
            spans.push((e.offset, start, end));
        }
        let mut sorted: Vec<(u64, u64)> = spans.iter().map(|s| (s.0, s.2)).collect();
        sorted.sort_unstable();
        if sorted.windows(2).any(|w| w[1].0 < w[0].1) {
            return Err(Fail::Msg(String::from(
                "entries overlap (a zip bomb?): nothing extracted",
            )));
        }
        drop(sorted);
        self.found.fill(false);
        if !self.o.quiet {
            let a = path::printable(self.o.archive.as_bytes(), SHOW);
            self.ui.printf(format_args!("Archive:  {a}\n"));
        }
        // Pass 2.
        let mut spans = spans.into_iter();
        let mut inbuf = vec![0u8; BUF];
        let mut outbuf = vec![0u8; BUF];
        let mut inflater: Option<alloc::boxed::Box<Inflater>> = None;
        for e in Entries::new(cd, dir.entries) {
            let e = e.map_err(bad)?;
            match self.classify(&e) {
                Action::Unselected => {}
                Action::Refuse(m) => self.refuse(format_args!("{m}")),
                Action::Dir(rel) => {
                    if !self.o.quiet {
                        let show = path::printable(rel.as_bytes(), SHOW);
                        self.ui.printf(format_args!("   creating: {show}/\n"));
                    }
                    let d = self.dest(&rel);
                    if let Err(err) = fs::create_dir_all(&d) {
                        let show = path::printable(rel.as_bytes(), SHOW);
                        self.refuse(format_args!("{show}: {}", describe(err)));
                    }
                }
                Action::File(rel) => {
                    let (_, start, _) = spans.next().expect("one span per file");
                    let deflated = e.method == zip::METHOD_DEFLATED;
                    let inf = if deflated {
                        let i =
                            inflater.get_or_insert_with(|| alloc::boxed::Box::new(Inflater::new()));
                        i.reset();
                        Some(&mut **i)
                    } else {
                        None
                    };
                    self.file(f, &e, &rel, start, inf, &mut inbuf, &mut outbuf)?;
                }
            }
            if self.full {
                break;
            }
            self.ui.check()?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn file(
        &mut self,
        f: &File,
        e: &Entry,
        rel: &str,
        start: u64,
        inflater: Option<&mut Inflater>,
        inbuf: &mut [u8],
        outbuf: &mut [u8],
    ) -> Result<(), Fail> {
        let show = path::printable(rel.as_bytes(), SHOW);
        let dest = self.dest(rel);
        if let Some((parent, _)) = dest.rsplit_once('/')
            && !parent.is_empty()
            && let Err(err) = fs::create_dir_all(parent)
        {
            self.refuse(format_args!("{show}: {}", describe(err)));
            return Ok(());
        }
        match fs::metadata(&dest) {
            Ok(m) if m.is_dir() => {
                self.refuse(format_args!(
                    "{show}: a directory is in the way; not replaced"
                ));
                return Ok(());
            }
            Ok(_) if !self.o.overwrite => {
                self.refuse(format_args!("{show}: exists; not overwritten (use -o)"));
                return Ok(());
            }
            _ => {}
        }
        if !self.o.quiet {
            let verb = if inflater.is_some() {
                "  inflating"
            } else {
                " extracting"
            };
            self.ui.printf(format_args!("{verb}: {show}\n"));
        }
        let mut tmp = match Temp::beside(&dest) {
            Ok(t) => t,
            Err(err) => return self.write_failed(&show, err),
        };
        let mut crc = Crc32::new();
        let mut produced: u64 = 0;
        let mut at = start;
        let end = start + e.compressed;
        match inflater {
            None => {
                while at < end {
                    let n = ((end - at).min(inbuf.len() as u64)) as usize;
                    read_exact_at(f, &mut inbuf[..n], at)?;
                    at += n as u64;
                    crc.update(&inbuf[..n]);
                    if let Err(err) = tmp.file().write_all(&inbuf[..n]) {
                        return self.write_failed(&show, err);
                    }
                    produced += n as u64;
                    self.ui.check()?;
                }
            }
            Some(inf) => {
                let mut n = 0;
                let mut pos = 0;
                loop {
                    if pos == n && at < end {
                        n = ((end - at).min(inbuf.len() as u64)) as usize;
                        read_exact_at(f, &mut inbuf[..n], at)?;
                        at += n as u64;
                        pos = 0;
                    }
                    // One byte past the declared size is enough to know it lies.
                    let room = e
                        .size
                        .saturating_sub(produced)
                        .saturating_add(1)
                        .min(outbuf.len() as u64) as usize;
                    let p = match inf.inflate(&inbuf[pos..n], &mut outbuf[..room]) {
                        Ok(p) => p,
                        Err(err) => {
                            self.refuse(format_args!("{show}: corrupt data: {err}"));
                            return Ok(());
                        }
                    };
                    pos += p.consumed;
                    produced += p.produced as u64;
                    if produced > e.size {
                        self.refuse(format_args!(
                            "{show}: more data than its declared size; not extracted"
                        ));
                        return Ok(());
                    }
                    crc.update(&outbuf[..p.produced]);
                    if let Err(err) = tmp.file().write_all(&outbuf[..p.produced]) {
                        return self.write_failed(&show, err);
                    }
                    if p.done {
                        break;
                    }
                    if p.consumed == 0 && p.produced == 0 && !(pos == n && at < end) {
                        self.refuse(format_args!("{show}: compressed data cut short"));
                        return Ok(());
                    }
                    self.ui.check()?;
                }
            }
        }
        if produced != e.size {
            self.refuse(format_args!("{show}: size differs from the archive's"));
            return Ok(());
        }
        if crc.value() != e.crc {
            self.refuse(format_args!("{show}: CRC mismatch; not extracted"));
            return Ok(());
        }
        if let Err(err) = tmp.commit(&dest, e.mtime()) {
            self.refuse(format_args!("{show}: {}", describe(err)));
        }
        Ok(())
    }

    /// A write failed: a full disk ends the extraction, anything else skips the file.
    fn write_failed(&mut self, show: &str, err: vibe_rt::Error) -> Result<(), Fail> {
        self.refuse(format_args!("{show}: {}", describe(err)));
        if err == vibe_rt::Error::NO_SPACE {
            self.ui.msg(format_args!("stopping: the disk is full"));
            self.full = true;
        }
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
