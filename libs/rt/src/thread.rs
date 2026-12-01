//! Threads.

use alloc::boxed::Box;
use alloc::sync::Arc;

use vibe_abi::{CPU_ANY, ThreadInfo, info, signals, vm};

use crate::error::{Error, Result};
use crate::handle::{AsHandle, Handle, object_info};
use crate::sync::Mutex;
use crate::sys;

pub use crate::time::sleep;

/// Default stack size of spawned threads (committed lazily).
pub const DEFAULT_STACK: usize = 256 * 1024;

struct Packet<T> {
    result: Mutex<Option<T>>,
}

/// Owned permission to join a thread.
pub struct JoinHandle<T> {
    handle: Handle,
    packet: Arc<Packet<T>>,
}

impl<T> JoinHandle<T> {
    /// Waits for the thread to finish and returns its result.
    pub fn join(self) -> Result<T> {
        self.handle.wait(signals::TERMINATED, None)?;
        self.packet.result.lock().take().ok_or(Error::BAD_STATE)
    }

    pub fn info(&self) -> Result<ThreadInfo> {
        object_info(self.handle.raw(), info::THREAD)
    }

    pub fn tid(&self) -> u64 {
        self.info().map_or(0, |i| i.tid)
    }
}

impl<T> AsHandle for JoinHandle<T> {
    fn as_handle(&self) -> &Handle {
        &self.handle
    }
}

/// Thread configuration.
pub struct Builder {
    stack_size: usize,
    cpu: u32,
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    pub fn new() -> Self {
        Self {
            stack_size: DEFAULT_STACK,
            cpu: CPU_ANY,
        }
    }

    pub fn stack_size(mut self, s: usize) -> Self {
        self.stack_size = s.next_multiple_of(vm::PAGE_SIZE).max(vm::PAGE_SIZE * 4);
        self
    }

    /// Pins the thread to `cpu` (`CPU_ANY`, the default: the scheduler places it and may move
    /// it between CPUs).
    pub fn cpu(mut self, cpu: u32) -> Self {
        self.cpu = cpu;
        self
    }

    pub fn spawn<F, T>(self, f: F) -> Result<JoinHandle<T>>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let size = self.stack_size;
        let vmo = sys::vmo_create(size)?;
        let stack = sys::vm_map(vmo, 0, size, vm::READ | vm::WRITE, 0);
        let _ = sys::handle_close(vmo);
        let stack = stack?;
        let packet = Arc::new(Packet {
            result: Mutex::new(None),
        });
        let start: Box<Start<F, T>> = Box::new(Start {
            f,
            packet: packet.clone(),
            stack,
            size,
        });
        let arg = Box::into_raw(start);
        match sys::thread_create(
            trampoline::<F, T> as *const () as u64,
            (stack + size) as u64,
            arg as u64,
            self.cpu,
        ) {
            // SAFETY: fresh thread handle owned by us.
            Ok(h) => Ok(JoinHandle {
                handle: unsafe { Handle::from_raw(h) },
                packet,
            }),
            Err(e) => {
                // SAFETY: the thread was not created, so we still own the box.
                drop(unsafe { Box::from_raw(arg) });
                let _ = sys::vm_unmap(stack, size);
                Err(e)
            }
        }
    }
}

struct Start<F, T> {
    f: F,
    packet: Arc<Packet<T>>,
    stack: usize,
    size: usize,
}

extern "C" fn trampoline<F, T>(arg: *mut Start<F, T>) -> !
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    // SAFETY: `arg` is the box leaked by `Builder::spawn` for this thread only.
    let start = unsafe { Box::from_raw(arg) };
    let Start {
        f,
        packet,
        stack,
        size,
    } = *start;
    let r = f();
    *packet.result.lock() = Some(r);
    drop(packet);
    // The kernel unmaps our stack once we are off it.
    sys::thread_exit(0, stack, size)
}

/// Spawns a thread running `f`.
pub fn spawn<F, T>(f: F) -> Result<JoinHandle<T>>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    Builder::new().spawn(f)
}

/// Gives up the CPU.
pub fn yield_now() {
    sys::thread_yield()
}
