//! Syscall implementations (one function per call, in `vibe_abi::sys` order).

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::mem::size_of;

use vibe_abi::{
    CPU_ANY, DEADLINE_INFINITE, DirEntry, EXIT_KILLED, FileInfo, HandleInfo, ReadResult, SpawnArgs,
    SysInfo, VmoInfo, WaitItem, info, limits, rights, sys, vm as prot,
};

use super::SysResult;
use crate::fs::{self, File};
use crate::object::channel::{Channel, Message};
use crate::object::signal::{self, WaitOutcome};
use crate::object::timer::Timer;
use crate::object::vmo::Vmo;
use crate::object::{
    Error, HandleEntry, KResult, ObjRef, Resource, SignalState, downcast, downcast_ref, futex,
    service,
};
use crate::proc::usercopy::{
    check_range, copy_from_user, copy_to_user, copy_vec_from_user, load_user_u32, read_user,
    slice_bytes, slice_bytes_mut, write_user,
};
use crate::proc::{self, PROCESS_RIGHTS, Process, THREAD_RIGHTS, UserThread};
use crate::time::Instant;
use crate::{mm, percpu, sched, time};

/// Rights of a new anonymous VMO. No EXECUTE: writable memory never becomes executable
/// through a second mapping (W^X across aliases).
const VMO_RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE | rights::MAP;
/// Rights of a file's (immutable) VMO.
const FILE_VMO_RIGHTS: u32 = rights::BASIC | rights::READ | rights::MAP | rights::EXECUTE;
const TIMER_RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE;
const CHANNEL_RIGHTS: u32 = rights::BASIC | rights::READ | rights::WRITE;

pub fn call(nr: u64, a: &[u64; 6]) -> SysResult {
    match nr {
        sys::NOP => Ok(0),
        sys::DEBUG_WRITE => debug_write(a[0], a[1]),
        sys::CLOCK_GET => Ok(time::now_ns()),
        sys::HANDLE_CLOSE => handle_close(hv(a[0])?),
        sys::HANDLE_DUPLICATE => handle_duplicate(hv(a[0])?, a[1]),
        sys::OBJECT_INFO => object_info(hv(a[0])?, a[1], a[2], a[3]),
        sys::OBJECT_WAIT_MANY => object_wait_many(a[0], a[1], a[2]),
        sys::PROCESS_SPAWN => process_spawn(a[0]),
        sys::PROCESS_EXIT => process_exit(a[0] as i64),
        sys::PROCESS_KILL => process_kill(hv(a[0])?),
        sys::PROCESS_OPEN => process_open(hv(a[0])?, a[1], a[2]),
        sys::THREAD_CREATE => thread_create(a[0], a[1], a[2], a[3]),
        sys::THREAD_EXIT => thread_exit(a[0] as i64, a[1], a[2]),
        sys::THREAD_YIELD => {
            sched::yield_now();
            Ok(0)
        }
        sys::VMO_CREATE => vmo_create(a[0], a[1]),
        sys::VM_MAP => vm_map(hv(a[0])?, a[1], a[2], a[3], a[4]),
        sys::VM_UNMAP => vm_unmap(a[0], a[1]),
        sys::VM_PROTECT => vm_protect(a[0], a[1], a[2]),
        sys::CHANNEL_CREATE => channel_create(a[0]),
        sys::CHANNEL_WRITE => channel_write(hv(a[0])?, a[1], a[2], a[3], a[4]),
        sys::CHANNEL_READ => channel_read(hv(a[0])?, a[1], a[2], a[3], a[4], a[5]),
        sys::SERVICE_REGISTER => service_register(a[0], a[1]),
        sys::SERVICE_CONNECT => service_connect(a[0], a[1]),
        sys::FUTEX_WAIT => futex_wait(a[0], a[1], a[2]),
        sys::FUTEX_WAKE => futex_wake(a[0], a[1]),
        sys::TIMER_CREATE => timer_create(),
        sys::TIMER_SET => timer_set(hv(a[0])?, a[1]),
        sys::FS_OPEN => fs_open(a[0], a[1], a[2]),
        sys::FILE_READ => file_read(hv(a[0])?, a[1], a[2]),
        sys::FILE_WRITE => file_write(hv(a[0])?, a[1], a[2]),
        sys::FILE_SEEK => file_seek(hv(a[0])?, a[1] as i64, a[2]),
        sys::FILE_READDIR => file_readdir(hv(a[0])?, a[1], a[2]),
        sys::FILE_GET_VMO => file_get_vmo(hv(a[0])?),
        sys::SYS_INFO => sys_info(a[0], a[1], a[2]),
        sys::SYS_POWEROFF => sys_poweroff(hv(a[0])?, a[1]),
        sys::FS_FIRST..=sys::FS_LAST => super::fs::call(nr, a),
        sys::DISPLAY_INFO..=sys::RESERVED_DISPLAY_INPUT_LAST => super::gfx::call(nr, a),
        sys::NET_FIRST..=sys::NET_LAST => super::net::call(nr, a),
        sys::RANDOM => crate::random::fill_user(usize_arg(a[0]), usize_arg(a[1])).map(|()| a[1]),
        _ => Err(Error::NOSYS),
    }
}

/// A handle argument (handles are 31-bit values).
fn hv(v: u64) -> KResult<u32> {
    u32::try_from(v).map_err(|_| Error::BAD_HANDLE)
}

fn usize_arg(v: u64) -> usize {
    v as usize
}

fn deadline(d: u64) -> Option<Instant> {
    (d != DEADLINE_INFINITE).then(|| Instant::from_nanos(d))
}

fn same_object(a: &ObjRef, b: &ObjRef) -> bool {
    Arc::as_ptr(a) as *const () == Arc::as_ptr(b) as *const ()
}

fn add(p: &Process, obj: ObjRef, rights: u32) -> SysResult {
    p.add_handle(obj, rights).map(u64::from)
}

// ---- misc -------------------------------------------------------------------------------

fn debug_write(ptr: u64, len: u64) -> SysResult {
    let buf = copy_vec_from_user(usize_arg(ptr), usize_arg(len), limits::DEBUG_WRITE_MAX)?;
    Ok(crate::console::write_bytes(&buf) as u64)
}

// ---- handles and waiting ----------------------------------------------------------------

fn handle_close(h: u32) -> SysResult {
    proc::current().close_handle(h)?;
    Ok(0)
}

fn handle_duplicate(h: u32, r: u64) -> SysResult {
    let p = proc::current();
    let e = p.handle(h)?;
    e.require(rights::DUPLICATE)?;
    let new_rights = if r == rights::SAME as u64 {
        e.rights
    } else {
        let r = u32::try_from(r).map_err(|_| Error::INVALID)?;
        if r & !e.rights != 0 {
            return Err(Error::INVALID);
        }
        r
    };
    add(&p, e.obj.clone(), new_rights)
}

fn put_info<T: crate::proc::usercopy::Pod>(buf: u64, len: u64, v: &T) -> SysResult {
    if (len as usize) < size_of::<T>() {
        return Err(Error::BUFFER_TOO_SMALL);
    }
    write_user(usize_arg(buf), v)?;
    Ok(size_of::<T>() as u64)
}

fn object_info(h: u32, topic: u64, buf: u64, len: u64) -> SysResult {
    let p = proc::current();
    let e = p.handle(h)?;
    let topic = u32::try_from(topic).map_err(|_| Error::INVALID)?;
    match topic {
        info::HANDLE => put_info(
            buf,
            len,
            &HandleInfo {
                koid: e.obj.koid(),
                obj_type: e.obj.obj_type(),
                rights: e.rights,
            },
        ),
        info::PROCESS => {
            let pr = downcast_ref::<Process>(&e.obj).ok_or(Error::WRONG_TYPE)?;
            put_info(buf, len, &pr.info())
        }
        info::THREAD => {
            let t = downcast_ref::<UserThread>(&e.obj).ok_or(Error::WRONG_TYPE)?;
            put_info(buf, len, &t.info())
        }
        info::VMO => {
            let v = downcast_ref::<Vmo>(&e.obj).ok_or(Error::WRONG_TYPE)?;
            put_info(
                buf,
                len,
                &VmoInfo {
                    size: v.size() as u64,
                    committed: v.committed() as u64,
                    kind: if v.is_physical() { 2 } else { 1 },
                    _reserved: 0,
                },
            )
        }
        info::FILE => {
            let f = downcast_ref::<File>(&e.obj).ok_or(Error::WRONG_TYPE)?;
            put_info(
                buf,
                len,
                &FileInfo {
                    size: f.node().size(),
                    kind: f.node().kind(),
                    _reserved: 0,
                },
            )
        }
        _ => Err(Error::INVALID),
    }
}

/// Waits on up to this many handles use stack buffers (no heap allocation).
const WAIT_INLINE: usize = 8;
/// Placeholder for unused inline slots.
static NO_SIGNALS: SignalState = SignalState::new(0);

fn object_wait_many(items_ptr: u64, count: u64, dl: u64) -> SysResult {
    let count = usize_arg(count);
    if count > limits::WAIT_MANY_MAX {
        return Err(Error::INVALID);
    }
    let mut items_inline = [WaitItem::default(); WAIT_INLINE];
    let mut items_heap = Vec::new();
    let items: &mut [WaitItem] = if count <= WAIT_INLINE {
        &mut items_inline[..count]
    } else {
        items_heap.resize(count, WaitItem::default());
        &mut items_heap
    };
    copy_from_user(slice_bytes_mut(items), usize_arg(items_ptr))?;
    let p = proc::current();
    let mut objs_inline: [Option<ObjRef>; WAIT_INLINE] = [const { None }; WAIT_INLINE];
    let mut objs_heap = Vec::new();
    let objs: &mut [Option<ObjRef>] = if count <= WAIT_INLINE {
        &mut objs_inline[..count]
    } else {
        objs_heap.resize(count, None);
        &mut objs_heap
    };
    p.with_handles(|t| {
        for (it, o) in items.iter().zip(objs.iter_mut()) {
            let e = t.get(it.handle)?;
            e.require(rights::WAIT)?;
            if e.obj.signals().is_none() {
                return Err(Error::WRONG_TYPE);
            }
            *o = Some(e.obj.clone());
        }
        Ok(())
    })?;
    let mut states_inline = [(&NO_SIGNALS, 0u32); WAIT_INLINE];
    let mut states_heap = Vec::new();
    let pairs = objs.iter().zip(items.iter()).map(|(o, it)| {
        let s = o.as_ref().and_then(|o| o.signals()).expect("waitable");
        (s, it.signals)
    });
    let states: &[(&SignalState, u32)] = if count <= WAIT_INLINE {
        for (slot, st) in states_inline.iter_mut().zip(pairs) {
            *slot = st;
        }
        &states_inline[..count]
    } else {
        states_heap.extend(pairs);
        &states_heap
    };
    let handles_changed = || {
        p.with_handles(|t| {
            objs.iter()
                .zip(items.iter())
                .any(|(o, it)| match (t.get(it.handle), o) {
                    (Ok(e), Some(o)) => !same_object(&e.obj, o),
                    _ => true,
                })
        })
    };
    let outcome = signal::wait(states, deadline(dl), || {
        proc::current_should_stop() || handles_changed()
    });
    let mut satisfied = 0;
    for (it, (s, m)) in items.iter_mut().zip(states) {
        it.observed = s.get();
        if it.observed & m != 0 {
            satisfied += 1;
        }
    }
    copy_to_user(usize_arg(items_ptr), slice_bytes(items))?;
    match outcome {
        WaitOutcome::Satisfied => Ok(satisfied),
        WaitOutcome::TimedOut => Err(Error::TIMED_OUT),
        WaitOutcome::Canceled => Err(Error::CANCELED),
    }
}

// ---- processes and threads --------------------------------------------------------------

/// Removes `values` from `p`'s table if all are valid, distinct and transferable.
fn take_handles(p: &Process, values: &[u32]) -> KResult<Vec<HandleEntry>> {
    p.with_handles(|t| {
        for (i, &v) in values.iter().enumerate() {
            if values[..i].contains(&v) {
                return Err(Error::INVALID);
            }
            t.get(v)?.require(rights::TRANSFER)?;
        }
        Ok(values
            .iter()
            .map(|&v| t.remove(v).expect("validated handle"))
            .collect())
    })
}

fn read_u32s(addr: u64, n: usize) -> KResult<Vec<u32>> {
    let mut v = vec![0u32; n];
    copy_from_user(slice_bytes_mut(&mut v), usize_arg(addr))?;
    Ok(v)
}

fn process_spawn(args_ptr: u64) -> SysResult {
    let a: SpawnArgs = read_user(usize_arg(args_ptr))?;
    if a.flags != 0 {
        return Err(Error::INVALID);
    }
    let path_len = usize_arg(a.path_len);
    if path_len > limits::PATH_MAX {
        return Err(Error::NAME_TOO_LONG);
    }
    let path = copy_vec_from_user(usize_arg(a.path), path_len, limits::PATH_MAX)?;
    let path = core::str::from_utf8(&path).map_err(|_| Error::INVALID)?;
    let args = copy_vec_from_user(usize_arg(a.args), usize_arg(a.args_len), limits::ARGS_MAX)?;
    let name = copy_vec_from_user(
        usize_arg(a.name),
        usize_arg(a.name_len),
        limits::PROCESS_NAME_MAX,
    )?;
    let nh = usize_arg(a.handle_count);
    if nh > limits::SPAWN_HANDLES_MAX {
        return Err(Error::INVALID);
    }
    let values = read_u32s(a.handles, nh)?;
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let handles = take_handles(&p, &values)?;
    let child = proc::spawn::spawn(proc::spawn::Request {
        path,
        args: &args,
        handles,
        name: Some(&name),
        parent: p.pid(),
        cpu: (a.cpu != CPU_ANY).then_some(a.cpu as usize),
    })?;
    match p.add_handle(child.clone(), PROCESS_RIGHTS) {
        Ok(h) => Ok(h as u64),
        Err(e) => {
            child.kill(EXIT_KILLED);
            Err(e)
        }
    }
}

fn process_exit(code: i64) -> SysResult {
    proc::current().kill(code);
    Ok(0)
}

fn process_kill(h: u32) -> SysResult {
    let p = proc::current();
    p.get::<Process>(h, rights::MANAGE)?.kill(EXIT_KILLED);
    Ok(0)
}

fn process_open(res: u32, pid: u64, r: u64) -> SysResult {
    let p = proc::current();
    p.get::<Resource>(res, rights::OPEN_PROCESS)?;
    let r = if r == rights::SAME as u64 {
        PROCESS_RIGHTS
    } else {
        let r = u32::try_from(r).map_err(|_| Error::INVALID)?;
        if r & !PROCESS_RIGHTS != 0 {
            return Err(Error::INVALID);
        }
        r
    };
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let target = proc::find(pid)
        .filter(|t| !t.is_terminated())
        .ok_or(Error::NOT_FOUND)?;
    add(&p, target, r)
}

fn thread_create(entry: u64, sp: u64, arg: u64, cpu: u64) -> SysResult {
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let cpu = match cpu {
        c if c == CPU_ANY as u64 => None,
        c => Some(usize_arg(c)),
    };
    let ut = p.create_thread(entry, sp, arg, cpu)?;
    add(&p, ut, THREAD_RIGHTS)
}

fn thread_exit(code: i64, addr: u64, len: u64) -> SysResult {
    let ut = proc::current_thread().ok_or(Error::BAD_STATE)?;
    if len != 0 {
        let _ = ut.process.vm.unmap(usize_arg(addr), usize_arg(len));
    }
    ut.request_exit(code);
    Ok(0)
}

// ---- memory -----------------------------------------------------------------------------

fn vmo_create(size: u64, flags: u64) -> SysResult {
    if flags != 0 {
        return Err(Error::INVALID);
    }
    let v = Vmo::new_anon(usize_arg(size))?;
    add(&proc::current(), v, VMO_RIGHTS)
}

fn vm_map(h: u32, offset: u64, len: u64, flags: u64, addr: u64) -> SysResult {
    let flags = u32::try_from(flags).map_err(|_| Error::INVALID)?;
    if flags & !(prot::READ | prot::WRITE | prot::EXEC | prot::FIXED) != 0 {
        return Err(Error::INVALID);
    }
    let p = proc::current();
    let e = p.handle(h)?;
    let v = downcast::<Vmo>(e.obj.clone()).ok_or(Error::WRONG_TYPE)?;
    e.require(rights::MAP | rights::READ)?;
    let pr = flags & (prot::READ | prot::WRITE | prot::EXEC);
    let mut max = prot::READ;
    if e.rights & rights::WRITE != 0 {
        max |= prot::WRITE;
    }
    if e.rights & rights::EXECUTE != 0 {
        max |= prot::EXEC;
    }
    let fixed = (flags & prot::FIXED != 0).then_some(usize_arg(addr));
    let a =
        p.vm.map(v, usize_arg(offset), usize_arg(len), pr, max, fixed, false)?;
    Ok(a as u64)
}

fn vm_unmap(addr: u64, len: u64) -> SysResult {
    proc::current().vm.unmap(usize_arg(addr), usize_arg(len))?;
    Ok(0)
}

fn vm_protect(addr: u64, len: u64, flags: u64) -> SysResult {
    let flags = u32::try_from(flags).map_err(|_| Error::INVALID)?;
    proc::current()
        .vm
        .protect(usize_arg(addr), usize_arg(len), flags)?;
    Ok(0)
}

// ---- channels and services --------------------------------------------------------------

fn channel_create(out: u64) -> SysResult {
    let p = proc::current();
    check_range(usize_arg(out), 8)?;
    let (a, b) = Channel::create();
    let (ha, hb) = p.with_handles(|t| {
        if !t.has_room(2) {
            return Err(Error::LIMIT);
        }
        let ha = t.insert(HandleEntry::new(a, CHANNEL_RIGHTS))?;
        let hb = t.insert(HandleEntry::new(b, CHANNEL_RIGHTS))?;
        Ok((ha, hb))
    })?;
    if let Err(e) = copy_to_user(usize_arg(out), slice_bytes(&[ha, hb])) {
        let _ = p.close_handle(ha);
        let _ = p.close_handle(hb);
        return Err(e);
    }
    Ok(0)
}

fn channel_write(h: u32, bytes: u64, nbytes: u64, handles: u64, nhandles: u64) -> SysResult {
    let (nb, nh) = (usize_arg(nbytes), usize_arg(nhandles));
    if nb > limits::MSG_BYTES_MAX || nh > limits::MSG_HANDLES_MAX {
        return Err(Error::INVALID);
    }
    let p = proc::current();
    let ch = p.get::<Channel>(h, rights::WRITE)?;
    let data = copy_vec_from_user(usize_arg(bytes), nb, limits::MSG_BYTES_MAX)?;
    let values = read_u32s(handles, nh)?;
    let mut msg = Message::new(data, Vec::new(), Some(p.charge.clone()))?;
    msg.charge_handles(nh)?;
    // Validation, enqueue and handle removal happen under the handle-table lock, so the
    // message either goes out with all its handles or nothing changes.
    let moved = p.with_handles(|t| {
        let mut entries = Vec::with_capacity(nh);
        for (i, &v) in values.iter().enumerate() {
            if values[..i].contains(&v) {
                return Err(Error::INVALID);
            }
            let e = t.get(v)?;
            e.require(rights::TRANSFER)?;
            if let Some(c) = downcast_ref::<Channel>(&e.obj)
                && c.same_pair(&ch)
            {
                return Err(Error::INVALID);
            }
            entries.push(e.clone());
        }
        msg.handles = entries;
        ch.write(msg).map_err(|(e, _)| e)?;
        Ok(values
            .iter()
            .map(|&v| t.remove(v).expect("validated handle"))
            .collect::<Vec<_>>())
    })?;
    for e in &moved {
        if let Some(s) = e.obj.signals() {
            s.poke();
        }
    }
    drop(moved);
    Ok(0)
}

fn channel_read(h: u32, buf: u64, cap: u64, hbuf: u64, hcap: u64, actual: u64) -> SysResult {
    let (cap, hcap) = (usize_arg(cap), usize_arg(hcap));
    check_range(usize_arg(buf), cap)?;
    check_range(usize_arg(hbuf), hcap.checked_mul(4).ok_or(Error::FAULT)?)?;
    if actual != 0 {
        check_range(usize_arg(actual), size_of::<ReadResult>())?;
    }
    let p = proc::current();
    let ch = p.get::<Channel>(h, rights::READ)?;
    let r = p.with_handles(|t| {
        let mut msg = ch.read_if(|nb, nh| {
            if nb > cap || nh > hcap {
                Err(Error::BUFFER_TOO_SMALL)
            } else if !t.has_room(nh) {
                Err(Error::LIMIT)
            } else {
                Ok(())
            }
        })?;
        let mut values = Vec::with_capacity(msg.handles.len());
        for e in core::mem::take(&mut msg.handles) {
            values.push(t.insert(e).expect("room checked"));
        }
        Ok((msg, values))
    });
    let (msg, values) = match r {
        Ok(v) => v,
        Err(Error::BUFFER_TOO_SMALL) => {
            if actual != 0
                && let Ok((nb, nh)) = ch.peek_sizes()
            {
                write_user(
                    usize_arg(actual),
                    &ReadResult {
                        bytes: nb as u32,
                        handles: nh as u32,
                    },
                )?;
            }
            return Err(Error::BUFFER_TOO_SMALL);
        }
        Err(e) => return Err(e),
    };
    copy_to_user(usize_arg(buf), &msg.data)?;
    copy_to_user(usize_arg(hbuf), slice_bytes(&values))?;
    if actual != 0 {
        write_user(
            usize_arg(actual),
            &ReadResult {
                bytes: msg.data.len() as u32,
                handles: values.len() as u32,
            },
        )?;
    }
    Ok(0)
}

fn service_name(ptr: u64, len: u64) -> KResult<Vec<u8>> {
    let len = usize_arg(len);
    if len == 0 || len > limits::SERVICE_NAME_MAX {
        return Err(Error::INVALID);
    }
    copy_vec_from_user(usize_arg(ptr), len, limits::SERVICE_NAME_MAX)
}

fn service_register(ptr: u64, len: u64) -> SysResult {
    let name = service_name(ptr, len)?;
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let l = service::register(&name)?;
    add(&p, l, service::LISTENER_RIGHTS)
}

fn service_connect(ptr: u64, len: u64) -> SysResult {
    let name = service_name(ptr, len)?;
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let c = service::connect(&name, p.pid())?;
    add(&p, c, service::CHANNEL_RIGHTS)
}

// ---- futex ------------------------------------------------------------------------------

fn futex_wait(addr: u64, expected: u64, dl: u64) -> SysResult {
    let addr = usize_arg(addr);
    if !addr.is_multiple_of(4) {
        return Err(Error::INVALID);
    }
    check_range(addr, 4)?;
    let pid = proc::current().pid();
    futex::wait(
        pid,
        addr,
        expected as u32,
        || load_user_u32(addr),
        deadline(dl),
        proc::current_should_stop,
    )?;
    Ok(0)
}

fn futex_wake(addr: u64, count: u64) -> SysResult {
    let addr = usize_arg(addr);
    if !addr.is_multiple_of(4) {
        return Err(Error::INVALID);
    }
    check_range(addr, 4)?;
    let pid = proc::current().pid();
    Ok(futex::wake(pid, addr, usize_arg(count)) as u64)
}

// ---- timers -----------------------------------------------------------------------------

fn timer_create() -> SysResult {
    add(&proc::current(), Timer::new(), TIMER_RIGHTS)
}

fn timer_set(h: u32, dl: u64) -> SysResult {
    let t = proc::current().get::<Timer>(h, rights::WRITE)?;
    t.set(deadline(dl));
    Ok(0)
}

// ---- files ------------------------------------------------------------------------------

fn fs_open(ptr: u64, len: u64, flags: u64) -> SysResult {
    let flags = u32::try_from(flags).map_err(|_| Error::INVALID)?;
    let path = super::fs::path(ptr, len)?;
    let p = proc::current();
    if !p.with_handles(|t| t.has_room(1)) {
        return Err(Error::LIMIT);
    }
    let (f, r) = fs::ops::open(&path, flags)?;
    add(&p, f, r)
}

/// Console reads and file I/O go through a kernel buffer of at most this size per step.
const IO_CHUNK: usize = super::fs::IO_CHUNK;

fn file_read(h: u32, buf: u64, len: u64) -> SysResult {
    let (buf, len) = (usize_arg(buf), usize_arg(len));
    check_range(buf, len)?;
    let p = proc::current();
    let e = p.handle(h)?;
    if let Some(c) = downcast_ref::<fs::console::Console>(&e.obj) {
        e.require(rights::READ)?;
        let mut tmp = vec![0u8; len.min(IO_CHUNK)];
        let n = c.read(&mut tmp)?;
        copy_to_user(buf, &tmp[..n])?;
        return Ok(n as u64);
    }
    let f = downcast_ref::<File>(&e.obj).ok_or(Error::WRONG_TYPE)?;
    e.require(rights::READ)?;
    let mut tmp = vec![0u8; len.min(IO_CHUNK)];
    let mut done = 0;
    while done < len {
        let want = (len - done).min(tmp.len());
        let n = match f.read(&mut tmp[..want]) {
            Ok(n) => n,
            Err(_) if done > 0 => break,
            Err(e) => return Err(e),
        };
        if n == 0 {
            break;
        }
        copy_to_user(buf + done, &tmp[..n])?;
        done += n;
        if n < want {
            break;
        }
    }
    Ok(done as u64)
}

fn file_write(h: u32, buf: u64, len: u64) -> SysResult {
    let (buf, len) = (usize_arg(buf), usize_arg(len));
    check_range(buf, len)?;
    let p = proc::current();
    let e = p.handle(h)?;
    e.require(rights::WRITE)?;
    let mut tmp = vec![0u8; len.min(IO_CHUNK)];
    let mut done = 0;
    while done < len {
        let n = (len - done).min(tmp.len());
        copy_from_user(&mut tmp[..n], buf + done)?;
        let w = if let Some(c) = downcast_ref::<fs::console::Console>(&e.obj) {
            c.write(&tmp[..n])?
        } else if let Some(f) = downcast_ref::<File>(&e.obj) {
            match f.write(&tmp[..n]) {
                Ok(w) => w,
                Err(_) if done > 0 => break, // report the bytes written
                Err(e) => return Err(e),
            }
        } else {
            return Err(Error::WRONG_TYPE);
        };
        done += w;
        if w < n {
            break;
        }
    }
    Ok(done as u64)
}

fn file_seek(h: u32, off: i64, whence: u64) -> SysResult {
    let f = proc::current().get::<File>(h, rights::READ)?;
    let whence = u32::try_from(whence).map_err(|_| Error::INVALID)?;
    f.seek(off, whence)
}

fn file_readdir(h: u32, buf: u64, count: u64) -> SysResult {
    let count = usize_arg(count).min(64);
    if count == 0 {
        proc::current().get::<File>(h, rights::READ)?;
        return Ok(0);
    }
    check_range(usize_arg(buf), count * size_of::<DirEntry>())?;
    let f = proc::current().get::<File>(h, rights::READ)?;
    let mut ents = vec![DirEntry::empty(); count];
    let n = f.readdir(&mut ents)?;
    copy_to_user(usize_arg(buf), slice_bytes(&ents[..n]))?;
    Ok(n as u64)
}

fn file_get_vmo(h: u32) -> SysResult {
    let p = proc::current();
    let f = p.get::<File>(h, rights::READ)?;
    let v = f.node().vmo()?;
    add(&p, v, FILE_VMO_RIGHTS)
}

// ---- system -----------------------------------------------------------------------------

fn sys_info(topic: u64, buf: u64, len: u64) -> SysResult {
    let topic = u32::try_from(topic).map_err(|_| Error::INVALID)?;
    let (buf, len) = (usize_arg(buf), usize_arg(len));
    match topic {
        info::SYSTEM => {
            let f = mm::frame::stats();
            let hs = mm::heap::stats();
            let mut idle = [0u64; 8];
            let mut run_queue = [0u32; 8];
            let (mut switches, mut migrations, mut irqs, mut ipis) = (0, 0, 0, 0);
            for c in percpu::online_cpus() {
                let st = sched::cpu_stats(c.id());
                if c.id() < idle.len() {
                    idle[c.id()] = st.idle_ns;
                    run_queue[c.id()] = st.load;
                }
                switches += st.switches;
                migrations += st.migrations;
                irqs += st.irqs;
                ipis += st.ipis;
            }
            let si = SysInfo {
                total_ram: (f.managed_pages * mm::PAGE_SIZE) as u64,
                free_ram: (f.free_pages * mm::PAGE_SIZE) as u64,
                uptime_ns: time::now_ns(),
                cpu_count: percpu::online_count() as u32,
                process_count: proc::live_processes() as u32,
                thread_count: proc::live_threads() as u32,
                _reserved: 0,
                kernel_heap: hs.footprint() as u64,
                context_switches: switches,
                idle_ns: idle,
                channel_bytes: crate::object::channel::global_bytes() as u64,
                channel_endpoints: crate::object::channel::live_endpoints() as u64,
                run_queue,
                migrations,
                irqs,
                ipis,
            };
            put_info(buf as u64, len as u64, &si)
        }
        info::MEMORY => {
            let (hist, _) = mm::frame::fragmentation();
            const _: () = assert!(
                mm::frame::MAX_ORDER < 16,
                "MemInfo::free_blocks holds 16 orders"
            );
            let (buddy_free, arena_free) = mm::kpage::free_pages();
            let k = mm::kpage::stats();
            let hs = mm::heap::stats();
            let u = |x: mm::kpage::Use| k.by_use[x as usize] as u32;
            let mut free_blocks = [0u32; 16];
            free_blocks[..hist.len()].copy_from_slice(&hist);
            let mi = vibe_abi::MemInfo {
                total_ram: (mm::frame::stats().managed_pages * mm::PAGE_SIZE) as u64,
                free_ram: (buddy_free * mm::PAGE_SIZE) as u64,
                arena_free: (arena_free * mm::PAGE_SIZE) as u64,
                free_blocks,
                arenas: k.arenas as u32,
                fallback_pages: k.fallback_pages as u32,
                slab_pages: u(mm::kpage::Use::Slab),
                heap_pages: u(mm::kpage::Use::HeapPage),
                page_table_pages: u(mm::kpage::Use::PageTable),
                stack_pages: u(mm::kpage::Use::Stack),
                vmo_node_pages: u(mm::kpage::Use::VmoNode),
                _reserved: 0,
                heap_footprint: hs.footprint() as u64,
                heap_in_use: hs.in_use as u64,
                slabs_made: hs.slabs_made,
                slabs_freed: hs.slabs_freed,
                arenas_taken: k.arenas_taken,
                arenas_returned: k.arenas_returned,
                fallback_taken: k.fallback_taken,
            };
            put_info(buf as u64, len as u64, &mi)
        }
        info::PROCESSES => {
            let all = proc::all_processes();
            let cap = len / size_of::<vibe_abi::ProcInfo>();
            check_range(buf, cap.min(all.len()) * size_of::<vibe_abi::ProcInfo>())?;
            let infos: Vec<vibe_abi::ProcInfo> = all.iter().take(cap).map(|p| p.info()).collect();
            copy_to_user(buf, slice_bytes(&infos))?;
            Ok(all.len() as u64)
        }
        info::THREADS => {
            let threads: Vec<Arc<UserThread>> = proc::all_processes()
                .iter()
                .flat_map(|p| p.threads())
                .collect();
            let cap = len / size_of::<vibe_abi::ThreadInfo>();
            let infos: Vec<vibe_abi::ThreadInfo> =
                threads.iter().take(cap).map(|t| t.info()).collect();
            copy_to_user(buf, slice_bytes(&infos))?;
            Ok(threads.len() as u64)
        }
        info::CMDLINE => {
            let s = crate::bootargs::get().as_bytes();
            copy_to_user(buf, &s[..s.len().min(len)])?;
            Ok(s.len() as u64)
        }
        info::CPU_FEATURES => put_info(buf as u64, len as u64, &crate::arch::cpu::cpu_features()),
        info::IRQ_STATS => put_info(buf as u64, len as u64, &crate::irq::snapshot()),
        info::KLOG => {
            check_range(buf, len.min(info::KLOG_MAX))?;
            let snapshot = crate::console::klog_snapshot();
            copy_to_user(buf, &snapshot[..snapshot.len().min(len)])?;
            Ok(snapshot.len() as u64)
        }
        _ => Err(Error::INVALID),
    }
}

fn sys_poweroff(h: u32, mode: u64) -> SysResult {
    let p = proc::current();
    p.get::<Resource>(h, rights::MANAGE)?;
    crate::info!(
        "proc: {} requested by pid {} '{}'",
        if mode == 1 { "reboot" } else { "power off" },
        p.pid(),
        p.name()
    );
    drop(p);
    // Make every filesystem durable before the power goes.
    let _ = crate::fs::sync_all();
    if mode == 1 {
        crate::arch::psci::system_reset()
    } else {
        crate::arch::psci::system_off()
    }
}
