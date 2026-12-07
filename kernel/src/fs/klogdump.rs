//! Periodic kernel log dump (`klogdump=1`): writes the retained kernel log ring to
//! `/data/dmesg.log` on boot and every [`DUMP_INTERVAL`] thereafter, so host tools can fetch
//! it over NBD or SSH without typing on the device screen.
//!
//! Runs strictly in thread context (`init_thread_main` for the initial dump, then a dedicated
//! `klog-dump` kernel thread sleeping on timer events — never in IRQ context, never polling).

use core::time::Duration;

use vibe_abi::fs as vfs;

use super::{FileSystem, OpenNode};
use crate::object::{Error, KResult};
use crate::{console, info, sched, warn};

const DUMP_INTERVAL: Duration = Duration::from_secs(10);
const LOG_NAME: &str = "dmesg.log";
const TMP_NAME: &str = ".dmesg.log.tmp";

fn enabled(val: Option<&str>) -> bool {
    val == Some("1")
}

struct DumpState {
    last_seq: Option<u64>,
    warned: bool,
}

impl DumpState {
    const fn new() -> Self {
        Self {
            last_seq: None,
            warned: false,
        }
    }

    fn warn_once(&mut self, msg: &str) {
        if !self.warned {
            self.warned = true;
            warn!("{msg}");
        }
    }

    fn try_dump(&mut self) {
        let Some(fs) = super::data_volume() else {
            self.warn_once("klogdump: /data not mounted; skipping dump");
            return;
        };
        if fs.read_only() {
            self.warn_once("klogdump: /data is read-only; skipping dump");
            return;
        }
        let root = fs.root();
        let seq_now = console::klog_seq();
        if self.last_seq == Some(seq_now) && root.lookup(LOG_NAME).is_ok() {
            return;
        }
        let (data, seq) = console::klog_snapshot_with_seq();
        match write_snapshot(&*fs, &*root, &data) {
            Ok(()) => {
                // Do not emit `info!` here: logging would bump `KLOG_SEQ` and trigger another
                // disk commit on the next interval even when nothing else happened.
                self.last_seq = Some(seq);
                self.warned = false;
            }
            Err(e) => {
                if !self.warned {
                    self.warned = true;
                    warn!("klogdump: failed to write /data/{LOG_NAME}: {:?}", e);
                }
            }
        }
    }
}

fn write_snapshot(fs: &dyn FileSystem, root: &dyn super::Node, data: &[u8]) -> KResult<()> {
    let _ = fs.unlink(root, TMP_NAME);
    let node = OpenNode::from_registered(fs.create(root, TMP_NAME, vfs::KIND_FILE, true)?);
    let written = (|| {
        let mut done = 0;
        while done < data.len() {
            let n = node.write_at(done as u64, &data[done..])?;
            if n == 0 {
                return Err(Error::IO);
            }
            done += n;
        }
        Ok(())
    })();
    drop(node);
    if let Err(e) = written.and_then(|()| fs.rename(root, TMP_NAME, root, LOG_NAME)) {
        let _ = fs.unlink(root, TMP_NAME);
        return Err(e);
    }
    fs.sync()
}

fn worker(mut state: DumpState) {
    loop {
        sched::sleep(DUMP_INTERVAL);
        state.try_dump();
    }
}

/// Starts periodic `/data/dmesg.log` dumps when `klogdump=1` is present in bootargs.
/// Thread context only (called after `/data` is mounted).
pub fn init() {
    if !enabled(crate::bootargs::value("klogdump")) {
        return;
    }
    info!(
        "klogdump: writing kernel log to /data/{LOG_NAME} every {} s",
        DUMP_INTERVAL.as_secs()
    );
    let mut state = DumpState::new();
    state.try_dump();
    if sched::spawn("klog-dump", move || worker(state)).is_err() {
        warn!("klogdump: failed to spawn periodic dump thread");
    }
}

crate::ktest!(
    fn klogdump_bootarg_parsing() {
        assert!(enabled(Some("1")));
        assert!(!enabled(Some("0")));
        assert!(!enabled(Some("true")));
        assert!(!enabled(Some("")));
        assert!(!enabled(None));
    }
);
