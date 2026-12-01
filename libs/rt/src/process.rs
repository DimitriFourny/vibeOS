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
///
/// The child inherits this process's environment (working directory and variables, see
/// [`crate::env`]) with the changes made by [`Command::current_dir`], [`Command::env`],
/// [`Command::env_remove`] and [`Command::env_clear`].
pub struct Command<'a> {
    path: &'a str,
    args: Vec<u8>,
    handles: Vec<Handle>,
    name: &'a str,
    cpu: u32,
    env: crate::env::Changes,
    /// An argument equal to the environment marker was given (refused at spawn).
    bad_arg: bool,
}

impl<'a> Command<'a> {
    /// `argv[0]` is set to the last path component. `path` must be absolute (resolve a
    /// relative one with [`crate::env::absolute`]).
    pub fn new(path: &'a str) -> Self {
        let base = path.rsplit('/').next().unwrap_or(path);
        Self {
            path,
            args: Vec::from(base.as_bytes()),
            handles: Vec::new(),
            name: "",
            cpu: CPU_ANY,
            env: crate::env::Changes::default(),
            bad_arg: false,
        }
    }

    pub fn arg(mut self, a: &str) -> Self {
        self.bad_arg |= a.as_bytes() == crate::env::MARK;
        self.args.push(0);
        self.args.extend_from_slice(a.as_bytes());
        self
    }

    /// The child's working directory (relative: against ours).
    pub fn current_dir(mut self, dir: &str) -> Self {
        self.env.cwd = Some(alloc::string::String::from(dir));
        self
    }

    /// Sets a variable in the child's environment.
    pub fn env(mut self, key: &str, value: &str) -> Self {
        self.env_op(key, Some(value));
        self
    }

    /// Removes a variable from the child's environment.
    pub fn env_remove(mut self, key: &str) -> Self {
        self.env_op(key, None);
        self
    }

    /// The child starts with no variables (except those set afterwards with [`Command::env`]);
    /// the working directory is still passed.
    pub fn env_clear(mut self) -> Self {
        self.env.clear = true;
        self.env.vars.clear();
        self
    }

    fn env_op(&mut self, key: &str, value: Option<&str>) {
        use alloc::string::String;
        self.env.vars.retain(|(k, _)| k != key);
        self.env
            .vars
            .push((String::from(key), value.map(String::from)));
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

    /// Starts the program. `INVALID` if an argument is the environment marker
    /// (`"\x1e"`), a variable name is empty or holds `=`/NUL, or arguments and environment
    /// exceed `limits::ARGS_MAX`.
    pub fn spawn(mut self) -> Result<Process> {
        let bad_env = self.env.vars.iter().any(|(k, v)| {
            k.is_empty() || k.contains(['=', '\0']) || v.as_ref().is_some_and(|v| v.contains('\0'))
        });
        if self.bad_arg || bad_env {
            return Err(crate::Error::INVALID);
        }
        crate::env::encode_for_child(&self.env, &mut self.args);
        if self.args.len() > vibe_abi::limits::ARGS_MAX {
            return Err(crate::Error::INVALID);
        }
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
