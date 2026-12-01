//! Processes: spawning, waiting, killing, exiting.

use alloc::vec::Vec;

use vibe_abi::{CPU_ANY, ProcInfo, SpawnArgs, info, signals};

use crate::error::Result;
use crate::handle::{AsHandle, Handle, object_info};
use crate::sys;
use crate::time::Instant;

pub use crate::start::{
    args, args_blob, pid, startup_handle_count, startup_handle_type, take_startup_handle,
    take_startup_handle_of_type,
};

/// Ends the calling process (all threads) with `code`.
pub fn exit(code: i64) -> ! {
    sys::process_exit(code)
}

/// A child process (handle with `MANAGE` rights).
#[derive(Debug)]
pub struct Process(Handle);

impl Process {
    pub fn from_handle(h: Handle) -> Self {
        Process(h)
    }

    pub fn info(&self) -> Result<ProcInfo> {
        object_info(self.0.raw(), info::PROCESS)
    }

    pub fn pid(&self) -> u64 {
        self.info().map_or(0, |i| i.pid)
    }

    /// Blocks until the process exits; returns its exit code.
    pub fn wait(&self) -> Result<i64> {
        self.wait_deadline(None)
    }

    pub fn wait_deadline(&self, deadline: Option<Instant>) -> Result<i64> {
        self.0.wait(signals::TERMINATED, deadline)?;
        Ok(self.info()?.exit_code)
    }

    /// Exit code if it has exited.
    pub fn try_wait(&self) -> Result<Option<i64>> {
        let s = self.0.signals()?;
        if s & signals::TERMINATED != 0 {
            Ok(Some(self.info()?.exit_code))
        } else {
            Ok(None)
        }
    }

    /// Terminates it (asynchronously; `wait` to know it is gone).
    pub fn kill(&self) -> Result<()> {
        sys::process_kill(self.0.raw()).map(|_| ())
    }

    /// Opens the live process `pid` with `rights` (`vibe_abi::rights::SAME`: all process
    /// rights). `resource` must be a resource handle with `rights::OPEN_PROCESS`.
    pub fn open(resource: &Handle, pid: u64, rights: u32) -> Result<Process> {
        let h = sys::process_open(resource.raw(), pid, rights)?;
        // SAFETY: a fresh handle the kernel just gave us.
        Ok(Process(unsafe { Handle::from_raw(h) }))
    }
}

impl AsHandle for Process {
    fn as_handle(&self) -> &Handle {
        &self.0
    }
}

/// Builder for spawning a program from the filesystem.
pub struct Command<'a> {
    path: &'a str,
    args: Vec<u8>,
    handles: Vec<Handle>,
    name: &'a str,
    cpu: u32,
}

impl<'a> Command<'a> {
    /// `argv[0]` is set to the last path component.
    pub fn new(path: &'a str) -> Self {
        let base = path.rsplit('/').next().unwrap_or(path);
        Self {
            path,
            args: Vec::from(base.as_bytes()),
            handles: Vec::new(),
            name: "",
            cpu: CPU_ANY,
        }
    }

    pub fn arg(mut self, a: &str) -> Self {
        self.args.push(0);
        self.args.extend_from_slice(a.as_bytes());
        self
    }

    pub fn args<'b>(mut self, it: impl IntoIterator<Item = &'b str>) -> Self {
        for a in it {
            self = self.arg(a);
        }
        self
    }

    /// Moves `h` into the child (its startup handle number = order of `handle` calls).
    pub fn handle(mut self, h: Handle) -> Self {
        self.handles.push(h);
        self
    }

    pub fn name(mut self, n: &'a str) -> Self {
        self.name = n;
        self
    }

    /// Pins the main thread to `cpu`.
    pub fn cpu(mut self, cpu: u32) -> Self {
        self.cpu = cpu;
        self
    }

    pub fn spawn(self) -> Result<Process> {
        let raw: Vec<u32> = self.handles.iter().map(|h| h.raw()).collect();
        let a = SpawnArgs {
            path: self.path.as_ptr() as u64,
            path_len: self.path.len() as u64,
            args: self.args.as_ptr() as u64,
            args_len: self.args.len() as u64,
            handles: raw.as_ptr() as u64,
            handle_count: raw.len() as u64,
            name: self.name.as_ptr() as u64,
            name_len: self.name.len() as u64,
            cpu: self.cpu,
            flags: 0,
        };
        let r = sys::process_spawn(&a);
        if r.is_ok() {
            for h in self.handles {
                let _ = h.into_raw();
            }
        }
        // On failure the kernel may or may not have consumed them; dropping closes the ones
        // still ours (a consumed handle's value is stale and the close fails harmlessly).
        // SAFETY: fresh process handle owned by us.
        r.map(|h| Process(unsafe { Handle::from_raw(h) }))
    }
}
