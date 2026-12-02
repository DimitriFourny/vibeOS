//! Processes and user threads.
//!
//! A [`Process`] owns an address space ([`vm::Vm`]), a handle table and its threads. A user
//! thread is a scheduler [`Thread`] carrying a [`UserThread`]: its user registers live in a
//! `TrapFrame` at the top of its kernel stack, its FP/SIMD state is switched by the scheduler.
//!
//! Life cycle:
//! * [`spawn::spawn`] loads an ELF, builds the startup block and starts the main thread.
//! * A thread leaves the kernel for EL0 only through [`return_to_user_hook`]; that is the single
//!   place where a thread whose process was killed (or which asked to exit) actually exits —
//!   so no syscall frame holding references is ever abandoned.
//! * Each exiting thread first switches its CPU to the kernel-only TTBR0, then unlinks itself;
//!   the **last** one tears the process down (closes every handle, drops every mapping, frees
//!   the page table and ASID) and asserts `TERMINATED` on the process.
//! * Faults from EL0 that are not lazy-commit page faults kill the whole process with a log line
//!   (`EXIT_FAULT`); the kernel is never affected.

pub mod elf;
pub mod spawn;
pub mod usercopy;
pub mod vm;

#[cfg(feature = "selftest")]
mod tests;

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};

use vibe_abi::{EXIT_FAULT, limits, obj, rights, signals, state};

use crate::arch::TrapFrame;
use crate::arch::exceptions::{FaultInfo, TRAP_FRAME_SIZE, ec, ec_name};
use crate::arch::{cpu, exceptions};
use crate::object::channel::Charge;
use crate::object::{
    Error, HandleEntry, HandleTable, KResult, KernelObject, ObjRef, SignalState, downcast, new_koid,
};
use crate::sched::{self, State, Thread};
use crate::sync::SpinLock;
use crate::{info, warn};

pub use vm::Vm;

/// Processes alive (not yet terminated).
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// Every process object still referenced (for `sys_info`), by pid.
static ALL: SpinLock<BTreeMap<u64, Weak<Process>>> = SpinLock::new(BTreeMap::new());
/// User threads alive.
static LIVE_THREADS: AtomicUsize = AtomicUsize::new(0);
/// System-wide cap on user threads (each costs a 32 KiB kernel stack).
pub const MAX_USER_THREADS: usize = 1024;

pub fn live_processes() -> usize {
    LIVE.load(Ordering::Relaxed)
}

pub fn live_threads() -> usize {
    LIVE_THREADS.load(Ordering::Relaxed)
}

/// Snapshot of every process object still referenced.
pub fn all_processes() -> Vec<Arc<Process>> {
    ALL.lock().values().filter_map(Weak::upgrade).collect()
}

/// The process object with `pid`, if still referenced (it may have terminated).
pub fn find(pid: u64) -> Option<Arc<Process>> {
    let w = ALL.lock().get(&pid).cloned()?;
    w.upgrade()
}

struct ExitState {
    code: Option<i64>,
    terminated: bool,
}

pub struct Process {
    pid: u64,
    parent: u64,
    name: [u8; limits::PROCESS_NAME_MAX],
    name_len: usize,
    pub vm: Vm,
    handles: SpinLock<HandleTable>,
    threads: SpinLock<Vec<Arc<UserThread>>>,
    exit: SpinLock<ExitState>,
    /// Set once the process is exiting: threads leave at their next kernel exit.
    killed: AtomicBool,
    signals: SignalState,
    dead_cpu_ns: AtomicU64,
    threads_created: AtomicUsize,
    /// Unread channel bytes written by this process.
    pub charge: Arc<Charge>,
    /// Creation time (ns since boot), for `ProcInfo::start_ns`.
    start_ns: u64,
}

impl Process {
    pub fn new(name: &[u8], parent: u64) -> KResult<Arc<Self>> {
        if crate::mm::frame::stats().free_pages < crate::object::vmo::RESERVE_PAGES + 64 {
            return Err(Error::NO_MEMORY);
        }
        if LIVE.fetch_add(1, Ordering::AcqRel) >= limits::PROCESSES_MAX {
            LIVE.fetch_sub(1, Ordering::AcqRel);
            return Err(Error::LIMIT);
        }
        let vm = match Vm::new() {
            Ok(v) => v,
            Err(e) => {
                LIVE.fetch_sub(1, Ordering::AcqRel);
                return Err(e);
            }
        };
        let mut n = [0u8; limits::PROCESS_NAME_MAX];
        let len = name.len().min(n.len());
        n[..len].copy_from_slice(&name[..len]);
        let p = Arc::new(Self {
            pid: new_koid(),
            parent,
            name: n,
            name_len: len,
            vm,
            handles: SpinLock::new(HandleTable::new(limits::HANDLES_PER_PROCESS)),
            threads: SpinLock::new(Vec::new()),
            exit: SpinLock::new(ExitState {
                code: None,
                terminated: false,
            }),
            killed: AtomicBool::new(false),
            signals: SignalState::new(0),
            dead_cpu_ns: AtomicU64::new(0),
            threads_created: AtomicUsize::new(0),
            charge: Arc::new(Charge::new()),
            start_ns: crate::time::now_ns(),
        });
        ALL.lock().insert(p.pid, Arc::downgrade(&p));
        Ok(p)
    }

    pub fn pid(&self) -> u64 {
        self.pid
    }

    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.name_len]).unwrap_or("?")
    }

    pub fn is_killed(&self) -> bool {
        self.killed.load(Ordering::Acquire)
    }

    pub fn is_terminated(&self) -> bool {
        self.exit.lock().terminated
    }

    pub fn exit_code(&self) -> Option<i64> {
        let e = self.exit.lock();
        if e.terminated { e.code } else { None }
    }

    // ---- handles ------------------------------------------------------------------------

    pub fn add_handle(&self, obj: ObjRef, rights: u32) -> KResult<u32> {
        self.handles.lock().insert(HandleEntry::new(obj, rights))
    }

    pub fn add_handle_entry(&self, e: HandleEntry) -> KResult<u32> {
        self.handles.lock().insert(e)
    }

    /// The entry behind `h` (cloned out of the table).
    pub fn handle(&self, h: u32) -> KResult<HandleEntry> {
        self.handles.lock().get(h).cloned()
    }

    /// The object behind `h` as a `T`, checking `rights`.
    pub fn get<T: KernelObject>(&self, h: u32, rights: u32) -> KResult<Arc<T>> {
        let obj = {
            let t = self.handles.lock();
            let e = t.get(h)?;
            if !(&*e.obj as &dyn core::any::Any).is::<T>() {
                return Err(Error::WRONG_TYPE);
            }
            e.require(rights)?;
            e.obj.clone()
        };
        Ok(downcast::<T>(obj).expect("type checked"))
    }

    /// Runs `f` with the handle table locked.
    pub fn with_handles<R>(&self, f: impl FnOnce(&mut HandleTable) -> R) -> R {
        f(&mut self.handles.lock())
    }

    pub fn close_handle(&self, h: u32) -> KResult<()> {
        let e = self.handles.lock().remove(h)?;
        // Threads of this process waiting on it must notice.
        if let Some(s) = e.obj.signals() {
            s.poke();
        }
        drop(e);
        Ok(())
    }

    pub fn handle_count(&self) -> usize {
        self.handles.lock().len()
    }

    // ---- threads ------------------------------------------------------------------------

    pub fn thread_count(&self) -> usize {
        self.threads.lock().len()
    }

    pub fn threads(&self) -> Vec<Arc<UserThread>> {
        self.threads.lock().clone()
    }

    /// Creates and starts a thread at `entry` with stack `sp` and `x0 = arg`.
    pub fn create_thread(
        self: &Arc<Self>,
        entry: u64,
        sp: u64,
        arg: u64,
        cpu: Option<usize>,
    ) -> KResult<Arc<UserThread>> {
        if LIVE_THREADS.load(Ordering::Relaxed) >= MAX_USER_THREADS {
            return Err(Error::LIMIT);
        }
        // A kernel stack is 8 pages; keep the kernel's reserve intact.
        if crate::mm::frame::stats().free_pages < crate::object::vmo::RESERVE_PAGES + 64 {
            return Err(Error::NO_MEMORY);
        }
        let n = self.threads_created.fetch_add(1, Ordering::Relaxed);
        let ut = Arc::new(UserThread {
            koid: new_koid(),
            process: self.clone(),
            thread: SpinLock::new(Weak::new()),
            signals: SignalState::new(0),
            exit_code: AtomicI64::new(0),
            exit_requested: AtomicBool::new(false),
            start: SpinLock::new(Some((entry, sp, arg))),
            cpu: core::sync::atomic::AtomicU32::new(0),
            final_cpu_ns: AtomicU64::new(0),
        });
        let mut name = [0u8; 24];
        let mut w = Cursor {
            buf: &mut name,
            len: 0,
        };
        let _ = if n == 0 {
            core::fmt::write(&mut w, format_args!("{}", self.name()))
        } else {
            core::fmt::write(&mut w, format_args!("{}:{}", self.name(), n))
        };
        let len = w.len;
        let tname = core::str::from_utf8(&name[..len]).unwrap_or("user");
        let t = sched::create_user(cpu, tname, ut.clone(), self.vm.ttbr0(), move || {
            prepare_first_entry()
        })
        .map_err(|_| Error::NO_MEMORY)?;
        ut.cpu.store(t.cpu() as u32, Ordering::Relaxed);
        *ut.thread.lock() = Arc::downgrade(&t);
        {
            let mut th = self.threads.lock();
            if self.is_killed() {
                return Err(Error::BAD_STATE);
            }
            if th.len() >= limits::THREADS_PER_PROCESS {
                return Err(Error::LIMIT);
            }
            th.try_reserve(1).map_err(|_| Error::NO_MEMORY)?;
            th.push(ut.clone());
        }
        LIVE_THREADS.fetch_add(1, Ordering::Relaxed);
        sched::wake(&t);
        Ok(ut)
    }

    /// Starts terminating the process with `code` (first code wins). Threads leave at their
    /// next kernel exit; blocked ones are woken, running ones interrupted.
    pub fn kill(&self, code: i64) {
        {
            let mut e = self.exit.lock();
            if e.code.is_none() {
                e.code = Some(code);
            }
        }
        self.killed.store(true, Ordering::Release);
        let threads = self.threads.lock().clone();
        if threads.is_empty() {
            self.terminate();
            return;
        }
        for ut in threads {
            if let Some(t) = ut.thread.lock().upgrade() {
                sched::kick(&t);
            }
        }
    }

    fn thread_exited(&self, ut: &Arc<UserThread>, cpu_ns: u64, code: i64) {
        self.dead_cpu_ns.fetch_add(cpu_ns, Ordering::Relaxed);
        let last = {
            let mut th = self.threads.lock();
            if let Some(i) = th.iter().position(|x| Arc::ptr_eq(x, ut)) {
                th.swap_remove(i);
            }
            th.is_empty()
        };
        if last {
            {
                let mut e = self.exit.lock();
                if e.code.is_none() {
                    e.code = Some(code);
                }
            }
            self.killed.store(true, Ordering::Release);
            self.terminate();
        }
    }

    /// Final teardown: close all handles, drop the address space, signal `TERMINATED`.
    fn terminate(&self) {
        {
            let mut e = self.exit.lock();
            if e.terminated {
                return;
            }
            e.terminated = true;
        }
        let handles = self.handles.lock().take_all();
        for h in &handles {
            if let Some(s) = h.obj.signals() {
                s.poke();
            }
        }
        drop(handles);
        crate::object::channel::collect_pending();
        crate::object::display::process_exited(self.pid);
        self.vm.teardown();
        LIVE.fetch_sub(1, Ordering::AcqRel);
        crate::debug!(
            "proc: pid {} '{}' exited with {}",
            self.pid,
            self.name(),
            self.exit.lock().code.unwrap_or(0)
        );
        self.signals.update(0, signals::TERMINATED);
    }

    pub fn info(&self) -> vibe_abi::ProcInfo {
        let threads = self.threads();
        let mut cpu = self.dead_cpu_ns.load(Ordering::Relaxed);
        let mut st = state::BLOCKED;
        for ut in &threads {
            if let Some(t) = ut.thread.lock().upgrade() {
                cpu += t.cpu_time_ns();
                match t.state() {
                    State::Running => st = state::RUNNING,
                    State::Runnable if st != state::RUNNING => st = state::READY,
                    _ => {}
                }
            }
        }
        let (exit_code, terminated) = {
            let e = self.exit.lock();
            (e.code.unwrap_or(0), e.terminated)
        };
        if terminated {
            st = state::EXITED;
        }
        let mem = self.vm.mem_stats();
        let mut name = [0u8; 32];
        name[..self.name_len].copy_from_slice(&self.name[..self.name_len]);
        vibe_abi::ProcInfo {
            pid: self.pid,
            parent: self.parent,
            name,
            state: st,
            threads: threads.len() as u32,
            exit_code: if terminated { exit_code } else { 0 },
            cpu_ns: cpu,
            mem_bytes: (self.vm.resident_pages() * crate::mm::PAGE_SIZE) as u64,
            handles: self.handle_count() as u32,
            _reserved: 0,
            start_ns: self.start_ns,
            private_bytes: mem.private,
            shared_bytes: mem.shared,
            pss_bytes: mem.proportional,
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        ALL.lock().remove(&self.pid);
        let e = self.exit.lock();
        if !e.terminated {
            // Never started (spawn failed half-way).
            LIVE.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

impl KernelObject for Process {
    fn obj_type(&self) -> u32 {
        obj::PROCESS
    }
    fn koid(&self) -> u64 {
        self.pid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}

/// Rights of a process handle returned by spawn.
pub const PROCESS_RIGHTS: u32 = rights::BASIC | rights::READ | rights::MANAGE;
/// Rights of a thread handle.
pub const THREAD_RIGHTS: u32 = rights::BASIC | rights::READ;

/// Process-layer state of a user thread; also the `Thread` kernel object.
pub struct UserThread {
    koid: u64,
    pub process: Arc<Process>,
    thread: SpinLock<Weak<Thread>>,
    signals: SignalState,
    exit_code: AtomicI64,
    exit_requested: AtomicBool,
    /// Initial (entry, sp, arg), consumed when the thread first enters EL0.
    start: SpinLock<Option<(u64, u64, u64)>>,
    /// CPU it was created on / last ran on (reported once the scheduler thread is gone).
    cpu: core::sync::atomic::AtomicU32,
    /// CPU time at exit (the scheduler thread may be gone by the time anyone asks).
    final_cpu_ns: AtomicU64,
}

impl UserThread {
    pub fn tid(&self) -> u64 {
        self.koid
    }

    pub fn has_exited(&self) -> bool {
        self.signals.get() & signals::TERMINATED != 0
    }

    /// Asks the thread to exit with `code` at its next kernel exit.
    pub fn request_exit(&self, code: i64) {
        self.exit_code.store(code, Ordering::Relaxed);
        self.exit_requested.store(true, Ordering::Release);
    }

    pub fn info(&self) -> vibe_abi::ThreadInfo {
        let t = self.thread.lock().upgrade();
        let mut name = [0u8; 32];
        let (st, cpu, cpu_ns) = match &t {
            Some(t) => {
                let n = t.name().as_bytes();
                name[..n.len().min(32)].copy_from_slice(&n[..n.len().min(32)]);
                let st = match t.state() {
                    State::Running => state::RUNNING,
                    State::Runnable => state::READY,
                    State::Blocked => state::BLOCKED,
                    State::Exited => state::EXITED,
                };
                (st, t.cpu() as u32, t.cpu_time_ns())
            }
            None => (
                state::EXITED,
                self.cpu.load(Ordering::Relaxed),
                self.final_cpu_ns.load(Ordering::Relaxed),
            ),
        };
        let exited = self.has_exited();
        vibe_abi::ThreadInfo {
            tid: self.koid,
            pid: self.process.pid,
            name,
            state: if exited { state::EXITED } else { st },
            cpu,
            cpu_ns,
            exit_code: if exited {
                self.exit_code.load(Ordering::Relaxed)
            } else {
                0
            },
        }
    }
}

impl KernelObject for UserThread {
    fn obj_type(&self) -> u32 {
        obj::THREAD
    }
    fn koid(&self) -> u64 {
        self.koid
    }
    fn signals(&self) -> Option<&SignalState> {
        Some(&self.signals)
    }
}

struct Cursor<'a> {
    buf: &'a mut [u8],
    len: usize,
}

impl core::fmt::Write for Cursor<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.buf.len() - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
        self.len += n;
        Ok(())
    }
}

/// The current thread's process-layer state.
pub fn current_thread() -> Option<Arc<UserThread>> {
    sched::current().user().cloned()
}

/// The current thread's process. Only valid in syscall / user-fault context.
pub fn current() -> Arc<Process> {
    current_thread().expect("not a user thread").process.clone()
}

fn trap_frame_of(t: &Thread) -> *mut TrapFrame {
    let top = t
        .kernel_stack_top()
        .expect("user thread without kernel stack");
    (top - TRAP_FRAME_SIZE) as *mut TrapFrame
}

/// Body of a new user thread's kernel side (runs in `thread_start`): writes its initial user
/// registers. Returns normally; `thread_start` then calls [`enter_user`].
fn prepare_first_entry() {
    let t = sched::current();
    let ut = t.user().expect("user thread");
    let (entry, sp, arg) = ut.start.lock().take().unwrap_or((0, 0, 0));
    let tf = TrapFrame::new_user(entry, sp, arg);
    // SAFETY: the slot at the top of this thread's kernel stack is reserved for its user
    // TrapFrame (the thread's kernel code started below it) and nothing else uses it.
    unsafe { trap_frame_of(&t).write(tf) };
}

/// Final step of a new user thread: leave for EL0 (or exit right away if the process is
/// already dying). Called by the scheduler's `thread_start`; holds no references.
pub fn enter_user() -> ! {
    cpu::irq_disable();
    let tf = {
        let t = sched::current();
        let tf = trap_frame_of(&t);
        crate::arch::mmu::set_ttbr0(t.ttbr0.load(Ordering::Relaxed));
        tf
    };
    // SAFETY: `tf` is at the top of the current kernel stack and holds a valid EL0 context.
    return_to_user_hook(unsafe { &mut *tf });
    // SAFETY: as above.
    unsafe { exceptions::return_to_user(tf) }
}

/// Exits the current user thread (and the process if it is the last). Never returns.
fn exit_current_thread() -> ! {
    cpu::irq_enable();
    let code = {
        let t = sched::current();
        let ut = t.user().expect("user thread").clone();
        let p = ut.process.clone();
        let code = if ut.exit_requested.load(Ordering::Acquire) && !p.is_killed() {
            ut.exit_code.load(Ordering::Relaxed)
        } else {
            p.exit.lock().code.unwrap_or(0)
        };
        // Leave the address space before anyone can tear it down.
        {
            let _irq = crate::sync::IrqGuard::new();
            t.ttbr0.store(0, Ordering::Relaxed);
            crate::mm::vm::activate_kernel_only();
        }
        ut.exit_code.store(code, Ordering::Relaxed);
        ut.final_cpu_ns.store(t.cpu_time_ns(), Ordering::Relaxed);
        ut.cpu.store(t.cpu() as u32, Ordering::Relaxed);
        LIVE_THREADS.fetch_sub(1, Ordering::Relaxed);
        p.thread_exited(&ut, t.cpu_time_ns(), code);
        // Only once the thread no longer counts against the process limits: a joiner woken
        // by this may run (and spawn) before this thread runs again.
        ut.signals.update(0, signals::TERMINATED);
        code
        // Every reference is dropped here: `sched::exit` never returns.
    };
    sched::exit(code)
}

/// Last call before `eret` to EL0 (IRQs masked): a thread whose process is dying, or that
/// asked to exit, exits here instead.
pub fn return_to_user_hook(_tf: &mut TrapFrame) {
    // SAFETY-free fast path: the current thread is alive while it runs.
    let t = sched::current();
    let Some(ut) = t.user() else { return };
    let leave = ut.process.is_killed() || ut.exit_requested.load(Ordering::Acquire);
    drop(t);
    if leave {
        exit_current_thread();
    }
}

/// True if the current thread's process is being killed (blocking syscalls give up).
pub fn current_should_stop() -> bool {
    let t = sched::current();
    t.user()
        .is_some_and(|ut| ut.process.is_killed() || ut.exit_requested.load(Ordering::Acquire))
}

/// Fault reports logged per second at most: a process spawning crashing children in a loop
/// must not flood the console (and the CPUs writing it).
const FAULT_LOGS_PER_SEC: u64 = 16;
static FAULT_LOG_WINDOW: AtomicU64 = AtomicU64::new(0);
static FAULT_LOGS: AtomicU64 = AtomicU64::new(0);
static FAULT_LOGS_DROPPED: AtomicU64 = AtomicU64::new(0);

/// May this fault be reported? Reports how many were not, once a new window starts.
fn fault_log_allowed() -> bool {
    let now = crate::time::now_ns() / 1_000_000_000;
    let w = FAULT_LOG_WINDOW.load(Ordering::Relaxed);
    if now != w
        && FAULT_LOG_WINDOW
            .compare_exchange(w, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        FAULT_LOGS.store(0, Ordering::Relaxed);
        let dropped = FAULT_LOGS_DROPPED.swap(0, Ordering::Relaxed);
        if dropped != 0 {
            warn!("proc: {} more user faults not reported", dropped);
        }
    }
    if FAULT_LOGS.fetch_add(1, Ordering::Relaxed) < FAULT_LOGS_PER_SEC {
        true
    } else {
        FAULT_LOGS_DROPPED.fetch_add(1, Ordering::Relaxed);
        false
    }
}

/// A synchronous exception from EL0 that is not a syscall. IRQs are masked.
pub fn user_fault(tf: &mut TrapFrame, info: &FaultInfo) {
    let p = current();
    let is_abort = info.ec == ec::DABT_LOWER || info.ec == ec::IABT_LOWER;
    let translation = info.status >> 2 == 0b0001;
    if is_abort && translation {
        let exec = info.ec == ec::IABT_LOWER;
        match p.vm.fault(info.addr as usize, info.write, exec) {
            Ok(()) => return,
            Err(_) if !fault_log_allowed() => {}
            Err(kind) => {
                warn!(
                    "proc: pid {} '{}' killed: {} at {:#x} ({}, pc {:#x})",
                    p.pid,
                    p.name(),
                    kind.describe(),
                    info.addr,
                    if exec {
                        "exec"
                    } else if info.write {
                        "write"
                    } else {
                        "read"
                    },
                    tf.elr
                );
            }
        }
    } else if !fault_log_allowed() {
    } else if is_abort {
        warn!(
            "proc: pid {} '{}' killed: {} fault ({}) at {:#x}, pc {:#x}",
            p.pid,
            p.name(),
            info.kind(),
            if info.ec == ec::IABT_LOWER {
                "exec"
            } else if info.write {
                "write"
            } else {
                "read"
            },
            info.addr,
            tf.elr
        );
    } else {
        warn!(
            "proc: pid {} '{}' killed: {} (ESR {:#x}) at pc {:#x}",
            p.pid,
            p.name(),
            ec_name(info.ec),
            tf.esr,
            tf.elr
        );
    }
    p.kill(EXIT_FAULT);
    // The thread exits in `return_to_user_hook`, right after this returns.
}

/// An SError taken from EL0 (containable): the process that was running is killed.
pub fn user_serror(tf: &mut TrapFrame) {
    let p = current();
    if fault_log_allowed() {
        warn!(
            "proc: pid {} '{}' killed: SError (ESR {:#x}) at pc {:#x}",
            p.pid,
            p.name(),
            tf.esr,
            tf.elr
        );
    }
    p.kill(EXIT_FAULT);
}

/// Kernel-mode data/instruction abort. Faults inside the user-copy routines are resolved
/// (lazy commit) and retried, or redirected to the routine's error exit.
pub fn kernel_fault_fixup(tf: &mut TrapFrame, info: &FaultInfo) -> bool {
    let Some(target) = usercopy::fixup_target(tf.elr) else {
        return false;
    };
    let addr = info.addr as usize;
    if addr < limits::USER_END && info.status >> 2 == 0b0001 && info.ec == ec::DABT_SAME {
        let t = sched::current();
        if let Some(ut) = t.user()
            && ut.process.vm.fault(addr, info.write, false).is_ok()
        {
            return true;
        }
    }
    tf.elr = target;
    true
}

/// Starts the first user process (`/bin/init`), passing it the kernel command line and the
/// root resource.
pub fn start_init() {
    let args = crate::bootargs::get();
    let mut blob: Vec<u8> = b"init".to_vec();
    for a in args.split_whitespace() {
        blob.push(0);
        blob.extend_from_slice(a.as_bytes());
    }
    let mut handles = alloc::vec![HandleEntry::new(
        crate::object::Resource::new_root(),
        rights::BASIC | rights::MANAGE | rights::OPEN_PROCESS | rights::NET_ADMIN | rights::SECRETS
    )];
    if let Some(c) = crate::fs::console::get() {
        handles.push(HandleEntry::new(c, crate::fs::console::RIGHTS));
    }
    // The display and the input stream exist once, for init's process tree only.
    if let Some(d) = crate::object::display::get() {
        handles.push(HandleEntry::new(d, crate::object::display::RIGHTS));
    }
    handles.push(HandleEntry::new(
        crate::object::input_queue::InputQueueObj::new(),
        crate::object::input_queue::RIGHTS,
    ));
    match spawn::spawn(spawn::Request {
        path: "/bin/init",
        args: &blob,
        handles,
        name: None,
        parent: 0,
        cpu: None,
    }) {
        Ok(p) => info!("proc: started /bin/init (pid {})", p.pid()),
        Err(e) => warn!(
            "proc: cannot start /bin/init: {} (no system image?)",
            e.name()
        ),
    }
}

/// `LATE_INIT` stage.
pub fn init() {
    crate::fs::init();
}

impl From<Error> for i64 {
    fn from(e: Error) -> i64 {
        -e.0
    }
}

/// Kills every process (used before power off so nothing runs during shutdown messages).
pub fn kill_all() {
    for p in all_processes() {
        p.kill(vibe_abi::EXIT_KILLED);
    }
}

#[allow(unused)]
fn _assert_send_sync() {
    fn f<T: Send + Sync>() {}
    f::<Process>();
    f::<UserThread>();
}
