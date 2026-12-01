//! Background work: directory loading and folder-size computation run on worker threads.
//!
//! Model: each job is an `Arc<Job<S>>` — a cancel flag plus its state `S` behind a mutex.
//! The worker updates the state and *wakes* the UI by writing one byte on a channel whose
//! other end the event loop watches (`Context::watch`). Wake-ups coalesce: when the channel
//! is full a message is already pending, so the write is simply dropped; the UI reads the
//! state, never the messages. Workers throttle their wake-ups (~10 per second) so a huge
//! folder or a long copy costs the UI a handful of repaints, not thousands.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::Cell;
use core::sync::atomic::{AtomicBool, Ordering};

use files_core::kinds::{self, FOLDER, OTHER};
use files_core::listing::Entry;
use files_core::path::{file_name, join};
use vibe_rt::Result;
use vibe_rt::channel::Channel;
use vibe_rt::error::Error;
use vibe_rt::fs::{self, KIND_DIR, KIND_FILE};
use vibe_rt::sync::Mutex;
use vibe_rt::time::Instant;

/// The worker side of the wake-up channel.
#[derive(Clone)]
pub struct Waker(Arc<Channel>);

impl Waker {
    pub fn wake(&self) {
        // SHOULD_WAIT (queue full) means a wake-up is already pending: fine.
        let _ = self.0.write(&[1], &mut Vec::new());
    }
}

/// The UI end (to watch) and the worker end of a wake-up channel.
pub fn wake_channel() -> Result<(Channel, Waker)> {
    let (rx, tx) = Channel::create()?;
    Ok((rx, Waker(Arc::new(tx))))
}

/// Empties the UI end after a wake-up (it is level-triggered).
pub fn drain(rx: &Channel) {
    let (mut buf, mut hs) = (Vec::new(), Vec::new());
    while rx.read(&mut buf, &mut hs).is_ok() {}
}

/// A background job: cancel flag + shared state.
pub struct Job<S> {
    cancel: AtomicBool,
    pub state: Mutex<S>,
}

impl<S> Job<S> {
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn canceled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// Throttled wake-ups from a worker.
pub struct Notifier {
    waker: Waker,
    last: Cell<u64>,
    period_ns: u64,
}

impl Notifier {
    fn new(waker: Waker, period_ms: u64) -> Notifier {
        Notifier {
            waker,
            last: Cell::new(Instant::now().as_nanos()),
            period_ns: period_ms * 1_000_000,
        }
    }

    /// True (and resets the clock) if a period passed since the last wake-up.
    pub fn due(&self) -> bool {
        let now = Instant::now().as_nanos();
        if now.saturating_sub(self.last.get()) >= self.period_ns {
            self.last.set(now);
            true
        } else {
            false
        }
    }

    /// Wakes the UI if a period passed.
    pub fn tick(&self) {
        if self.due() {
            self.waker.wake();
        }
    }

    pub fn now(&self) {
        self.last.set(Instant::now().as_nanos());
        self.waker.wake();
    }
}

/// Runs `work` on a new thread; the UI is woken once more when it returns.
pub fn spawn<S: Send + 'static>(
    state: S,
    waker: &Waker,
    period_ms: u64,
    work: impl FnOnce(&Job<S>, &Notifier) + Send + 'static,
) -> Result<Arc<Job<S>>> {
    let job = Arc::new(Job {
        cancel: AtomicBool::new(false),
        state: Mutex::new(state),
    });
    let j = job.clone();
    let w = waker.clone();
    vibe_rt::thread::Builder::new()
        .stack_size(128 * 1024)
        .spawn(move || {
            let n = Notifier::new(w.clone(), period_ms);
            work(&j, &n);
            w.wake();
        })?;
    Ok(job)
}

// ---- directory loading -----------------------------------------------------------------------

/// What a directory load has produced so far.
#[derive(Default)]
pub struct LoadState {
    /// Entries not yet taken by the UI.
    pub batch: Vec<Entry>,
    /// Entries read so far.
    pub count: usize,
    pub done: bool,
    pub error: Option<Error>,
}

/// The type index of a directory entry.
fn type_of(kind: u32, name: &str, in_bin: bool) -> u8 {
    match kind {
        KIND_DIR => FOLDER,
        KIND_FILE => kinds::of_file(name, in_bin),
        _ => OTHER,
    }
}

/// Reads `path` on a worker. The first ~200 entries are handed over at once (first paint),
/// the rest in batches at most every 100 ms.
pub fn load_dir(path: String, waker: &Waker) -> Result<Arc<Job<LoadState>>> {
    spawn(LoadState::default(), waker, 100, move |job, n| {
        let in_bin = file_name(&path) == "bin";
        let rd = match fs::read_dir(&path) {
            Ok(rd) => rd,
            Err(e) => {
                let mut st = job.state.lock();
                st.error = Some(e);
                st.done = true;
                return;
            }
        };
        let mut local: Vec<Entry> = Vec::with_capacity(256);
        let mut first = true;
        let mut count = 0;
        let mut error = None;
        for item in rd {
            if job.canceled() {
                return;
            }
            match item {
                Ok(d) => local.push(Entry::new(
                    &d.name,
                    d.size,
                    d.mtime,
                    type_of(d.kind, &d.name, in_bin),
                )),
                Err(e) => {
                    error = Some(e);
                    break;
                }
            }
            count += 1;
            if (first && local.len() >= 200) || (local.len() >= 256 && n.due()) {
                let mut st = job.state.lock();
                st.batch.append(&mut local);
                st.count = count;
                drop(st);
                n.now();
                first = false;
            }
        }
        let mut st = job.state.lock();
        st.batch.append(&mut local);
        st.count = count;
        st.error = error;
        st.done = true;
    })
}

// ---- folder sizes ------------------------------------------------------------------------------

/// Totals of a tree walk.
#[derive(Default, Clone, Copy)]
pub struct SizeState {
    pub bytes: u64,
    pub files: u64,
    pub dirs: u64,
    /// Folders that could not be read.
    pub unreadable: u64,
    pub done: bool,
}

/// Adds up `roots` (files count themselves; folders everything below them).
pub fn folder_size(roots: Vec<(String, bool)>, waker: &Waker) -> Result<Arc<Job<SizeState>>> {
    spawn(SizeState::default(), waker, 150, move |job, n| {
        let mut stack: Vec<String> = Vec::new();
        let mut acc = SizeState::default();
        for (p, is_dir) in roots {
            if is_dir {
                stack.push(p);
            } else if let Ok(m) = fs::metadata(&p) {
                acc.bytes += m.size;
                acc.files += 1;
            }
        }
        while let Some(dir) = stack.pop() {
            if job.canceled() {
                return;
            }
            match fs::read_dir(&dir) {
                Ok(rd) => {
                    for e in rd.flatten() {
                        if e.is_dir() {
                            acc.dirs += 1;
                            stack.push(join(&dir, &e.name));
                        } else {
                            acc.files += 1;
                            acc.bytes += e.size;
                        }
                    }
                }
                Err(_) => acc.unreadable += 1,
            }
            if n.due() {
                *job.state.lock() = acc;
                n.now();
            }
        }
        acc.done = true;
        *job.state.lock() = acc;
    })
}
