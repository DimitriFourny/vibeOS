//! Kernel objects reachable from userspace through handles.
//!
//! * [`KernelObject`] — implemented by every object type (process, thread, VMO, channel, file,
//!   timer, resource, console, display ([`display`]), input queue ([`input_queue`])). Waitable objects return their
//!   [`SignalState`] from [`KernelObject::signals`] and so plug into `OBJECT_WAIT_MANY`.
//! * [`HandleTable`] — per-process `u32` handles with rights and generation numbers (stale
//!   handles are detected).
//! * [`Error`] — syscall error codes (from `vibe-abi`).
//!
//! # Adding an object type ([`display`] and [`input_queue`] are worked examples)
//!
//! 1. Define the struct and implement [`KernelObject`]: `obj_type()` returns its
//!    `vibe_abi::obj::*` constant, `koid()` a [`new_koid`] taken at creation.
//! 2. If it is waitable, embed a [`SignalState`] and return it from `signals()`. Call
//!    `signals.update(clear, set)` whenever the state changes — it is IRQ-safe, so an input
//!    interrupt handler can assert `vibe_abi::signals::READABLE` directly. That is all
//!    `OBJECT_WAIT_MANY` needs: waiting, deadlines, cancellation and kill all work unchanged.
//! 3. Memory userspace maps is a `vmo::Vmo::new_physical(base, size, MapFlags::UNCACHED or
//!    READ)` for one physical run, or `vmo::Vmo::new_source(pages, size, flags)` for pages
//!    an owner keeps (a framebuffer, possibly in several runs); hand it out as a handle with `rights::BASIC | READ |
//!    WRITE | MAP` and the process maps it with `VM_MAP`.
//! 4. Get the first handle to userspace: append it to the startup handles in
//!    `proc::start_init` (`kernel/src/proc/mod.rs`); init finds it with
//!    `vibe_rt::process::take_startup_handle_of_type(obj::DISPLAY)` and passes it on (e.g. to
//!    the compositor) through `Command::handle` or a channel message.
//! 5. Syscalls: document them in `libs/abi/src/lib.rs`, add match arms in
//!    `kernel/src/syscall/handlers.rs::call` (display/input/clock: `syscall/gfx.rs`, numbers
//!    100..=127) that resolve the handle with
//!    `proc::current().get::<YourType>(h, rights::...)` and validate every pointer with
//!    `proc::usercopy`, and add typed wrappers in `libs/rt`.

pub mod channel;
pub mod display;
pub mod futex;
pub mod handle;
pub mod input_queue;
pub mod service;
pub mod signal;
pub mod timer;
pub mod vmo;

#[cfg(feature = "selftest")]
mod gfx_tests;
#[cfg(feature = "selftest")]
mod tests;

use alloc::sync::Arc;
use core::any::Any;
use core::sync::atomic::{AtomicU64, Ordering};

pub use handle::{HandleEntry, HandleTable};
pub use signal::SignalState;

use vibe_abi::{err, obj};

/// A syscall error (positive `vibe_abi::err` code; returned to userspace negated).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Error(pub i64);

impl Error {
    pub const NOSYS: Self = Self(err::NOSYS);
    pub const INVALID: Self = Self(err::INVALID);
    pub const BAD_HANDLE: Self = Self(err::BAD_HANDLE);
    pub const WRONG_TYPE: Self = Self(err::WRONG_TYPE);
    pub const ACCESS: Self = Self(err::ACCESS);
    pub const NO_MEMORY: Self = Self(err::NO_MEMORY);
    pub const FAULT: Self = Self(err::FAULT);
    pub const SHOULD_WAIT: Self = Self(err::SHOULD_WAIT);
    pub const PEER_CLOSED: Self = Self(err::PEER_CLOSED);
    pub const TIMED_OUT: Self = Self(err::TIMED_OUT);
    pub const NOT_FOUND: Self = Self(err::NOT_FOUND);
    pub const ALREADY_EXISTS: Self = Self(err::ALREADY_EXISTS);
    pub const BUFFER_TOO_SMALL: Self = Self(err::BUFFER_TOO_SMALL);
    pub const LIMIT: Self = Self(err::LIMIT);
    pub const BUSY: Self = Self(err::BUSY);
    pub const NOT_DIR: Self = Self(err::NOT_DIR);
    pub const IS_DIR: Self = Self(err::IS_DIR);
    pub const BAD_ELF: Self = Self(err::BAD_ELF);
    pub const IO: Self = Self(err::IO);
    pub const UNSUPPORTED: Self = Self(err::UNSUPPORTED);
    pub const NAME_TOO_LONG: Self = Self(err::NAME_TOO_LONG);
    pub const CANCELED: Self = Self(err::CANCELED);
    pub const OUT_OF_RANGE: Self = Self(err::OUT_OF_RANGE);
    pub const BAD_STATE: Self = Self(err::BAD_STATE);
    pub const NOT_EMPTY: Self = Self(err::NOT_EMPTY);
    pub const NO_SPACE: Self = Self(err::NO_SPACE);
    pub const READ_ONLY: Self = Self(err::READ_ONLY);
    pub const CROSS_DEVICE: Self = Self(err::CROSS_DEVICE);
    pub const CONN_REFUSED: Self = Self(err::CONN_REFUSED);
    pub const CONN_RESET: Self = Self(err::CONN_RESET);
    pub const UNREACHABLE: Self = Self(err::UNREACHABLE);
    pub const ADDR_IN_USE: Self = Self(err::ADDR_IN_USE);
    pub const NOT_CONNECTED: Self = Self(err::NOT_CONNECTED);
    pub const NET_DOWN: Self = Self(err::NET_DOWN);
    pub const TOO_BIG: Self = Self(err::TOO_BIG);

    pub fn name(self) -> &'static str {
        err::name(self.0)
    }
}

pub type KResult<T> = Result<T, Error>;

static NEXT_KOID: AtomicU64 = AtomicU64::new(1);

/// A fresh kernel object id.
pub fn new_koid() -> u64 {
    NEXT_KOID.fetch_add(1, Ordering::Relaxed)
}

/// Implemented by every object userspace can hold a handle to.
pub trait KernelObject: Any + Send + Sync {
    /// `vibe_abi::obj::*`.
    fn obj_type(&self) -> u32;
    fn koid(&self) -> u64;
    /// Waitable objects return their signal state.
    fn signals(&self) -> Option<&SignalState> {
        None
    }
}

pub type ObjRef = Arc<dyn KernelObject>;

/// Downcasts a generic object reference to its concrete type.
pub fn downcast<T: KernelObject>(o: ObjRef) -> Option<Arc<T>> {
    if !(&*o as &dyn Any).is::<T>() {
        return None;
    }
    let raw = Arc::into_raw(o) as *const T;
    // SAFETY: the type check above proves the allocation holds a `T`; dropping the vtable
    // metadata turns the fat pointer into the thin pointer `Arc::<T>::into_raw` would give.
    Some(unsafe { Arc::from_raw(raw) })
}

pub fn downcast_ref<T: KernelObject>(o: &ObjRef) -> Option<&T> {
    (&**o as &dyn Any).downcast_ref::<T>()
}

/// Privilege token. The root resource (handed to init) allows powering the machine off
/// (`MANAGE`), opening any process by pid (`OPEN_PROCESS`), reconfiguring the network
/// (`NET_ADMIN`, also implied by `MANAGE`) and using the secret store (`SECRETS`, never
/// implied); duplicates can drop any of them.
pub struct Resource {
    koid: u64,
}

impl Resource {
    pub fn new_root() -> Arc<Self> {
        Arc::new(Self { koid: new_koid() })
    }
}

impl KernelObject for Resource {
    fn obj_type(&self) -> u32 {
        obj::RESOURCE
    }
    fn koid(&self) -> u64 {
        self.koid
    }
}
