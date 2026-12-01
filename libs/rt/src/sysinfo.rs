//! System information: memory, CPUs, uptime, processes and threads (for a system monitor),
//! plus timers and power off.

use alloc::vec::Vec;
use core::mem::{MaybeUninit, size_of};

use vibe_abi::{ProcInfo, SysInfo, ThreadInfo, info};

use crate::error::Result;
use crate::handle::{AsHandle, Handle};
use crate::sys;
use crate::time::Instant;

pub fn system() -> Result<SysInfo> {
    let mut v = MaybeUninit::<SysInfo>::uninit();
    sys::sys_info(
        info::SYSTEM,
        v.as_mut_ptr() as *mut u8,
        size_of::<SysInfo>(),
    )?;
    // SAFETY: the kernel filled the whole struct (plain integers).
    Ok(unsafe { v.assume_init() })
}

fn list<T: Copy>(topic: u32, empty: T) -> Result<Vec<T>> {
    let mut cap = 32;
    loop {
        let mut v = alloc::vec![empty; cap];
        let total = sys::sys_info(topic, v.as_mut_ptr() as *mut u8, cap * size_of::<T>())? as usize;
        if total <= cap {
            v.truncate(total);
            return Ok(v);
        }
        cap = total + 8;
    }
}

pub fn processes() -> Result<Vec<ProcInfo>> {
    list(
        info::PROCESSES,
        ProcInfo {
            pid: 0,
            parent: 0,
            name: [0; 32],
            state: 0,
            threads: 0,
            exit_code: 0,
            cpu_ns: 0,
            mem_bytes: 0,
            handles: 0,
            _reserved: 0,
            start_ns: 0,
            private_bytes: 0,
            shared_bytes: 0,
            pss_bytes: 0,
        },
    )
}

pub fn threads() -> Result<Vec<ThreadInfo>> {
    list(
        info::THREADS,
        ThreadInfo {
            tid: 0,
            pid: 0,
            name: [0; 32],
            state: 0,
            cpu: 0,
            cpu_ns: 0,
            exit_code: 0,
        },
    )
}

/// The kernel command line (`-append` in QEMU), e.g. `"kbd=fr theme=dark"`.
pub fn cmdline() -> Result<alloc::string::String> {
    let mut v = alloc::vec![0u8; 256];
    loop {
        let total = sys::sys_info(info::CMDLINE, v.as_mut_ptr(), v.len())? as usize;
        if total <= v.len() {
            v.truncate(total);
            return Ok(alloc::string::String::from_utf8_lossy(&v).into_owned());
        }
        v.resize(total, 0);
    }
}

/// A NUL-padded name field as a string.
pub fn name_str(name: &[u8]) -> &str {
    let n = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    core::str::from_utf8(&name[..n]).unwrap_or("?")
}

/// Powers the machine off (needs the root resource handle init received). `reboot`: reset.
pub fn poweroff(resource: &Handle, reboot: bool) -> Result<()> {
    sys::sys_poweroff(resource.raw(), reboot as u32).map(|_| ())
}

/// A one-shot timer object: wait for `vibe_abi::signals::SIGNALED`.
#[derive(Debug)]
pub struct Timer(Handle);

impl Timer {
    pub fn create() -> Result<Timer> {
        // SAFETY: fresh handle owned by us.
        sys::timer_create().map(|h| Timer(unsafe { Handle::from_raw(h) }))
    }

    /// Arms the timer (clears `SIGNALED`); `None` disarms.
    pub fn set(&self, deadline: Option<Instant>) -> Result<()> {
        let d = deadline.map_or(vibe_abi::DEADLINE_INFINITE, |d| d.as_nanos());
        sys::timer_set(self.0.raw(), d).map(|_| ())
    }
}

impl AsHandle for Timer {
    fn as_handle(&self) -> &Handle {
        &self.0
    }
}
