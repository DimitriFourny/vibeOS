//! System call dispatch.
//!
//! `svc #0` from EL0 lands in [`dispatch`] with the caller's registers in `tf` (number in x8,
//! arguments x0..x5; the result goes to x0, negative = -errno). IRQs are enabled; handlers may
//! block. Every argument is validated: pointers through `proc::usercopy`, handles through the
//! process handle table (type + rights). Numbers live in `vibe_abi::sys`.
//!
//! Handlers never exit the calling thread themselves: exits are requested and carried out in
//! `proc::return_to_user_hook`, so no handler frame holding references is abandoned.

mod fs;
mod gfx;
mod handlers;
pub mod net;

use crate::arch::TrapFrame;
use crate::object::Error;
use vibe_abi::sys;

pub type SysResult = Result<u64, Error>;

pub fn dispatch(tf: &mut TrapFrame) {
    let a = [tf.x[0], tf.x[1], tf.x[2], tf.x[3], tf.x[4], tf.x[5]];
    let r = handlers::call(tf.x[8], &a);
    tf.x[0] = match r {
        Ok(v) => v,
        Err(e) => (-e.0) as u64,
    };
    // Every reference the handler took is dropped: a good moment to free channel cycles
    // its closes or transfers may have left behind.
    crate::object::channel::collect_pending();
}

/// Name of a syscall number (diagnostics).
pub fn name(nr: u64) -> &'static str {
    match nr {
        sys::NOP => "nop",
        sys::DEBUG_WRITE => "debug_write",
        sys::CLOCK_GET => "clock_get",
        sys::HANDLE_CLOSE => "handle_close",
        sys::HANDLE_DUPLICATE => "handle_duplicate",
        sys::OBJECT_INFO => "object_info",
        sys::OBJECT_WAIT_MANY => "object_wait_many",
        sys::PROCESS_SPAWN => "process_spawn",
        sys::PROCESS_EXIT => "process_exit",
        sys::PROCESS_KILL => "process_kill",
        sys::PROCESS_OPEN => "process_open",
        sys::THREAD_CREATE => "thread_create",
        sys::THREAD_EXIT => "thread_exit",
        sys::THREAD_YIELD => "thread_yield",
        sys::VMO_CREATE => "vmo_create",
        sys::VM_MAP => "vm_map",
        sys::VM_UNMAP => "vm_unmap",
        sys::VM_PROTECT => "vm_protect",
        sys::CHANNEL_CREATE => "channel_create",
        sys::CHANNEL_WRITE => "channel_write",
        sys::CHANNEL_READ => "channel_read",
        sys::SERVICE_REGISTER => "service_register",
        sys::SERVICE_CONNECT => "service_connect",
        sys::FUTEX_WAIT => "futex_wait",
        sys::FUTEX_WAKE => "futex_wake",
        sys::TIMER_CREATE => "timer_create",
        sys::TIMER_SET => "timer_set",
        sys::FS_OPEN => "fs_open",
        sys::FILE_READ => "file_read",
        sys::FILE_WRITE => "file_write",
        sys::FILE_SEEK => "file_seek",
        sys::FILE_READDIR => "file_readdir",
        sys::FILE_GET_VMO => "file_get_vmo",
        sys::SYS_INFO => "sys_info",
        sys::SYS_POWEROFF => "sys_poweroff",
        sys::DISPLAY_INFO => "display_info",
        sys::DISPLAY_FRAMEBUFFER => "display_framebuffer",
        sys::DISPLAY_PRESENT => "display_present",
        sys::DISPLAY_SET_CURSOR => "display_set_cursor",
        sys::DISPLAY_MOVE_CURSOR => "display_move_cursor",
        sys::DISPLAY_HIDE_CURSOR => "display_hide_cursor",
        sys::DISPLAY_TRACK_CURSOR => "display_track_cursor",
        sys::DISPLAY_SET_MODE => "display_set_mode",
        sys::INPUT_READ => "input_read",
        sys::INPUT_DEVICES => "input_devices",
        sys::INPUT_INFO => "input_info",
        sys::CLOCK_WALL => "clock_wall",
        sys::FS_MKDIR => "fs_mkdir",
        sys::FS_UNLINK => "fs_unlink",
        sys::FS_RMDIR => "fs_rmdir",
        sys::FS_RENAME => "fs_rename",
        sys::FS_STAT => "fs_stat",
        sys::FS_STATFS => "fs_statfs",
        sys::FS_SYNC => "fs_sync",
        sys::FILE_STAT => "file_stat",
        sys::FILE_TRUNCATE => "file_truncate",
        sys::FILE_SYNC => "file_sync",
        sys::FILE_READ_AT => "file_read_at",
        sys::FILE_WRITE_AT => "file_write_at",
        sys::FILE_SET_TIMES => "file_set_times",
        sys::SECRET_READ => "secret_read",
        sys::SECRET_WRITE => "secret_write",
        sys::SECRET_REMOVE => "secret_remove",
        sys::FS_SNAP_CREATE => "fs_snap_create",
        sys::FS_SNAP_LIST => "fs_snap_list",
        sys::FS_SNAP_RESTORE => "fs_snap_restore",
        sys::FS_SNAP_DELETE => "fs_snap_delete",
        sys::SOCKET_CREATE => "socket_create",
        sys::SOCKET_BIND => "socket_bind",
        sys::SOCKET_CONNECT => "socket_connect",
        sys::SOCKET_LISTEN => "socket_listen",
        sys::SOCKET_ACCEPT => "socket_accept",
        sys::SOCKET_SEND => "socket_send",
        sys::SOCKET_RECV => "socket_recv",
        sys::SOCKET_SENDTO => "socket_sendto",
        sys::SOCKET_RECVFROM => "socket_recvfrom",
        sys::SOCKET_SHUTDOWN => "socket_shutdown",
        sys::SOCKET_INFO => "socket_info",
        sys::NET_INFO => "net_info",
        sys::NET_CONFIGURE => "net_configure",
        sys::NET_SOCKETS => "net_sockets",
        sys::NET_WATCH => "net_watch",
        sys::RANDOM => "random",
        _ => "?",
    }
}
