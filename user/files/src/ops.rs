//! File operations on a worker thread: copy, move (rename on the same filesystem, copy then
//! delete across filesystems) and recursive delete, with progress, cancel and the first
//! error reported precisely. Trees are walked with explicit stacks (no recursion).

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use files_core::path::{file_name, join, parent};
use files_core::plan::{Mode, Step};
use vibe_rt::Result;
use vibe_rt::error::Error;
use vibe_rt::fs::{self, File};
use vibe_rt::time::Instant;

use crate::jobs::{Job, Notifier, Waker, spawn};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpKind {
    Copy,
    Move,
    Delete,
}

impl OpKind {
    /// "copy" in "Couldn't copy ...".
    pub fn verb(self) -> &'static str {
        match self {
            OpKind::Copy => "copy",
            OpKind::Move => "move",
            OpKind::Delete => "delete",
        }
    }

    /// "Copying" in the progress bar.
    pub fn progressive(self) -> &'static str {
        match self {
            OpKind::Copy => "Copying",
            OpKind::Move => "Moving",
            OpKind::Delete => "Deleting",
        }
    }
}

/// Progress of an operation, shared with the UI.
pub struct OpState {
    pub kind: OpKind,
    /// Counting what there is to do.
    pub preparing: bool,
    pub bytes_total: u64,
    pub bytes_done: u64,
    pub items_total: u64,
    pub items_done: u64,
    /// Name of the item being worked on.
    pub current: String,
    /// The first error and the path it happened on (the operation stopped there).
    pub error: Option<(Error, String)>,
    pub canceled: bool,
    pub done: bool,
    /// Top-level destinations completed (to select them afterwards).
    pub finished: Vec<String>,
    /// Top-level items in the request.
    pub top: usize,
    pub started_ns: u64,
    pub ended_ns: u64,
}

impl OpState {
    fn new(kind: OpKind, top: usize) -> OpState {
        OpState {
            kind,
            preparing: true,
            bytes_total: 0,
            bytes_done: 0,
            items_total: 0,
            items_done: 0,
            current: String::new(),
            error: None,
            canceled: false,
            done: false,
            finished: Vec::new(),
            top,
            started_ns: Instant::now().as_nanos(),
            ended_ns: 0,
        }
    }

    /// 0..=1 for the progress bar. Each item also counts as 4 KiB of work, so thousands of
    /// small files advance the bar as steadily as one big file.
    pub fn fraction(&self) -> f32 {
        const ITEM: u64 = 4096;
        let total = self.bytes_total + self.items_total * ITEM;
        if total == 0 {
            return 0.0;
        }
        ((self.bytes_done + self.items_done * ITEM) as f64 / total as f64) as f32
    }
}

/// Copy buffer size: large enough to amortise syscalls, small enough to cancel promptly.
const CHUNK: usize = 256 * 1024;

struct Ctx<'a> {
    job: &'a Job<OpState>,
    n: &'a Notifier,
    buf: Vec<u8>,
}

impl Ctx<'_> {
    fn update(&self, f: impl FnOnce(&mut OpState)) {
        f(&mut self.job.state.lock());
        self.n.tick();
    }

    fn check(&self) -> Result<()> {
        if self.job.canceled() {
            Err(Error::CANCELED)
        } else {
            Ok(())
        }
    }

    fn fail(&self, e: Error, path: &str) -> Error {
        if e != Error::CANCELED {
            let mut st = self.job.state.lock();
            if st.error.is_none() {
                st.error = Some((e, String::from(path)));
            }
        }
        e
    }
}

/// Counts bytes and items below `path` (itself included).
fn measure(cx: &Ctx<'_>, path: &str, is_dir: bool) -> Result<(u64, u64)> {
    if !is_dir {
        let m = fs::metadata(path).map_err(|e| cx.fail(e, path))?;
        return Ok((m.size, 1));
    }
    let (mut bytes, mut items) = (0, 1);
    let mut stack = vec![String::from(path)];
    while let Some(d) = stack.pop() {
        cx.check()?;
        for e in fs::read_dir(&d).map_err(|e| cx.fail(e, &d))? {
            let e = e.map_err(|e| cx.fail(e, &d))?;
            items += 1;
            if e.is_dir() {
                stack.push(join(&d, &e.name));
            } else {
                bytes += e.size;
            }
        }
    }
    Ok((bytes, items))
}

fn copy_file(cx: &mut Ctx<'_>, src: &str, dst: &str) -> Result<()> {
    let s = File::open(src).map_err(|e| cx.fail(e, src))?;
    let mtime = s.metadata().map(|m| m.mtime).unwrap_or(0);
    // Never clobber: a replaced destination was removed beforehand.
    let d = File::create_new(dst).map_err(|e| cx.fail(e, dst))?;
    cx.update(|st| st.current = String::from(file_name(src)));
    let r = (|| -> Result<()> {
        loop {
            cx.check()?;
            let n = s.read(&mut cx.buf).map_err(|e| cx.fail(e, src))?;
            if n == 0 {
                break;
            }
            d.write_all(&cx.buf[..n]).map_err(|e| cx.fail(e, dst))?;
            cx.update(|st| st.bytes_done += n as u64);
        }
        if mtime != 0 {
            let _ = d.set_modified(mtime);
        }
        Ok(())
    })();
    if r.is_err() {
        // No half-copied files left behind.
        drop(d);
        let _ = fs::remove_file(dst);
    }
    cx.update(|st| st.items_done += 1);
    r
}

/// Copies a file or a whole tree to `dst` (which must not exist).
fn copy_tree(cx: &mut Ctx<'_>, src: &str, dst: &str, is_dir: bool) -> Result<()> {
    if !is_dir {
        return copy_file(cx, src, dst);
    }
    let mut stack = vec![(String::from(src), String::from(dst))];
    while let Some((s, d)) = stack.pop() {
        cx.check()?;
        fs::create_dir(&d).map_err(|e| cx.fail(e, &d))?;
        cx.update(|st| st.items_done += 1);
        let entries: Vec<fs::DirEntry> = fs::read_dir(&s)
            .map_err(|e| cx.fail(e, &s))?
            .collect::<Result<_>>()
            .map_err(|e| cx.fail(e, &s))?;
        for e in entries {
            let (sp, dp) = (join(&s, &e.name), join(&d, &e.name));
            if e.is_dir() {
                stack.push((sp, dp));
            } else {
                copy_file(cx, &sp, &dp)?;
            }
        }
    }
    Ok(())
}

/// Removes a file or a whole tree.
fn remove_tree(cx: &Ctx<'_>, path: &str, is_dir: bool) -> Result<()> {
    if !is_dir {
        fs::remove_file(path).map_err(|e| cx.fail(e, path))?;
        cx.update(|st| st.items_done += 1);
        return Ok(());
    }
    // Depth-first: a directory is removed once everything below it is gone.
    let mut stack: Vec<(String, bool)> = vec![(String::from(path), false)];
    while let Some((d, emptied)) = stack.pop() {
        cx.check()?;
        if emptied {
            fs::remove_dir(&d).map_err(|e| cx.fail(e, &d))?;
            cx.update(|st| {
                st.items_done += 1;
                st.current = String::from(file_name(&d));
            });
            continue;
        }
        stack.push((d.clone(), true));
        let entries: Vec<fs::DirEntry> = fs::read_dir(&d)
            .map_err(|e| cx.fail(e, &d))?
            .collect::<Result<_>>()
            .map_err(|e| cx.fail(e, &d))?;
        for e in entries {
            let p = join(&d, &e.name);
            if e.is_dir() {
                stack.push((p, false));
            } else {
                cx.check()?;
                fs::remove_file(&p).map_err(|e| cx.fail(e, &p))?;
                cx.update(|st| st.items_done += 1);
            }
        }
    }
    Ok(())
}

fn same_fs(a: &str, b_dir: &str) -> bool {
    match (fs::metadata(a), fs::metadata(b_dir)) {
        (Ok(x), Ok(y)) => x.fs_id == y.fs_id,
        _ => false,
    }
}

fn finish(job: &Job<OpState>, r: Result<()>) {
    let mut st = job.state.lock();
    st.canceled = r == Err(Error::CANCELED);
    st.done = true;
    st.ended_ns = Instant::now().as_nanos();
}

/// Copies or moves the planned `steps` (conflicts already resolved).
pub fn paste(steps: Vec<Step>, mode: Mode, waker: &Waker) -> Result<Arc<Job<OpState>>> {
    let kind = if mode == Mode::Copy {
        OpKind::Copy
    } else {
        OpKind::Move
    };
    let top = steps.len();
    spawn(OpState::new(kind, top), waker, 80, move |job, n| {
        let mut cx = Ctx {
            job,
            n,
            buf: Vec::new(),
        };
        let r = (|| -> Result<()> {
            // Moves within one filesystem are renames: nothing to measure or copy.
            let renames: Vec<bool> = steps
                .iter()
                .map(|s| mode == Mode::Move && same_fs(&s.src, parent(&s.dst).unwrap_or("/")))
                .collect();
            let (mut bytes, mut items) = (0, 0);
            for (s, &rn) in steps.iter().zip(&renames) {
                if rn {
                    items += 1;
                } else {
                    let (b, i) = measure(&cx, &s.src, s.is_dir)?;
                    bytes += b;
                    items += i;
                }
            }
            cx.update(|st| {
                st.preparing = false;
                st.bytes_total = bytes;
                st.items_total = items;
            });
            if bytes > 0 {
                cx.buf = vec![0; CHUNK];
            }
            for (s, &rn) in steps.iter().zip(&renames) {
                cx.check()?;
                cx.update(|st| st.current = String::from(file_name(&s.src)));
                if s.replace
                    && let Ok(m) = fs::metadata(&s.dst)
                {
                    remove_tree(&cx, &s.dst, m.is_dir())?;
                }
                if rn {
                    match fs::rename(&s.src, &s.dst) {
                        Ok(()) => cx.update(|st| st.items_done += 1),
                        Err(e) => return Err(cx.fail(e, &s.src)),
                    }
                } else {
                    copy_tree(&mut cx, &s.src, &s.dst, s.is_dir)?;
                    if mode == Mode::Move {
                        // The copy is complete: only now does the source go.
                        let before = cx.job.state.lock().items_done;
                        remove_tree(&cx, &s.src, s.is_dir)?;
                        cx.job.state.lock().items_done = before;
                    }
                }
                cx.update(|st| st.finished.push(s.dst.clone()));
            }
            Ok(())
        })();
        finish(job, r);
    })
}

/// Deletes `paths` (files or whole trees) permanently.
pub fn delete(paths: Vec<(String, bool)>, waker: &Waker) -> Result<Arc<Job<OpState>>> {
    let top = paths.len();
    spawn(
        OpState::new(OpKind::Delete, top),
        waker,
        80,
        move |job, n| {
            let cx = Ctx {
                job,
                n,
                buf: Vec::new(),
            };
            let r = (|| -> Result<()> {
                let mut items = 0;
                for (p, d) in &paths {
                    items += if *d { measure(&cx, p, true)?.1 } else { 1 };
                }
                cx.update(|st| {
                    st.preparing = false;
                    st.items_total = items;
                });
                for (p, d) in &paths {
                    cx.update(|st| st.current = String::from(file_name(p)));
                    remove_tree(&cx, p, *d)?;
                    cx.update(|st| st.finished.push(p.clone()));
                }
                Ok(())
            })();
            finish(job, r);
        },
    )
}
