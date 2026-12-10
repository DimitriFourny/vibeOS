//! vibeOS kernel <-> userspace ABI. The single source of truth for syscall numbers, error codes,
//! signal bits, rights, shared `#[repr(C)]` structs, limits and the system-image format.
//!
//! # Calling convention
//! `svc #0`; syscall number in `x8`; arguments in `x0..x5`; result in `x0`. A negative result is
//! `-(error code)` (see [`err`]); everything else is success. Registers other than `x0` are
//! preserved. Pointers are user virtual addresses; every pointer/length pair is validated by the
//! kernel (bad pointers give [`err::FAULT`], never a crash).
//!
//! # Objects, handles, rights, signals
//! Kernel objects ([`obj`]) are reached through per-process `u32` handles (never 0, see
//! [`INVALID_HANDLE`]). Each handle carries [`rights`]; operations check them ([`err::ACCESS`]).
//! Waitable objects expose [`signals`] that [`sys::OBJECT_WAIT_MANY`] blocks on.
//!
//! # Time
//! All times are nanoseconds of the monotonic clock ([`sys::CLOCK_GET`]); deadlines are absolute.
//! [`DEADLINE_INFINITE`] never expires, `0` means "poll". Wall-clock (UTC) time, for display
//! only, comes from [`sys::CLOCK_WALL`].
//!
//! # Display and input
//! [`display`] documents the frame protocol a compositor follows; [`input`] the event codes.

#![no_std]

/// Never a valid handle.
pub const INVALID_HANDLE: u32 = 0;
/// Deadline that never expires.
pub const DEADLINE_INFINITE: u64 = u64::MAX;

/// Syscall numbers (`x8`). Each entry documents arguments (`x0..`), result and errors.
/// Errors common to all calls taking handles: `BAD_HANDLE`, `WRONG_TYPE`, `ACCESS`; to all
/// calls taking pointers: `FAULT`. Unless stated otherwise a call never blocks.
pub mod sys {
    // ---- misc -------------------------------------------------------------------------------
    /// `nop() -> 0`. Does nothing (syscall round-trip benchmark).
    pub const NOP: u64 = 0;
    /// `debug_write(ptr, len) -> len`. Writes bytes to the kernel console (serial), unbuffered
    /// and unprefixed. `len <= limits::DEBUG_WRITE_MAX` (`INVALID` otherwise).
    pub const DEBUG_WRITE: u64 = 1;
    /// `clock_get() -> ns`. Monotonic time in nanoseconds since boot.
    pub const CLOCK_GET: u64 = 2;

    // ---- handles and waiting ----------------------------------------------------------------
    /// `handle_close(h) -> 0`. Closes a handle. Threads of this process blocked in
    /// `OBJECT_WAIT_MANY` on it return `CANCELED`.
    pub const HANDLE_CLOSE: u64 = 3;
    /// `handle_duplicate(h, rights) -> new_h`. Needs `DUPLICATE`; `rights` must be a subset of
    /// the original's (`rights::SAME` keeps them). Errors: `INVALID`, `LIMIT` (table full).
    pub const HANDLE_DUPLICATE: u64 = 4;
    /// `object_info(h, topic, buf, len) -> bytes written`. Fills a struct chosen by `topic`
    /// ([`super::info`]); `BUFFER_TOO_SMALL` if `len` is short, `WRONG_TYPE` if the topic does
    /// not apply to the object.
    pub const OBJECT_INFO: u64 = 5;
    /// `object_wait_many(items: *mut WaitItem, count, deadline) -> n`. **Blocks** until at least
    /// one item's handle has any of its `signals` asserted, then writes every item's current
    /// signals to `observed` and returns how many items are satisfied. `count <=
    /// limits::WAIT_MANY_MAX`; `count == 0` just sleeps until `deadline`. Needs `WAIT` on each
    /// handle. Errors: `TIMED_OUT` (observed is still written), `CANCELED` (a waited handle
    /// was closed, or the process is being killed), `INVALID`.
    pub const OBJECT_WAIT_MANY: u64 = 6;

    // ---- processes and threads --------------------------------------------------------------
    /// `process_spawn(args: *const SpawnArgs) -> process_h`. Loads the static ELF at
    /// `args.path`, moves `args.handles` (each needs `TRANSFER`) into the child, passes the
    /// argument blob, starts the main thread. Once the handle list has been validated the
    /// handles are consumed, even if loading fails later. Errors:
    /// `NOT_FOUND`, `BAD_ELF`, `LIMIT` (process/thread limits), `NO_MEMORY`, `INVALID`.
    /// May take a while (loading) but does not wait for the child.
    pub const PROCESS_SPAWN: u64 = 10;
    /// `process_exit(code) -> !`. Terminates the calling process (all threads).
    pub const PROCESS_EXIT: u64 = 11;
    /// `process_kill(h) -> 0`. Needs `MANAGE`. Terminates the process with
    /// `EXIT_KILLED`; threads blocked in syscalls are interrupted. Asynchronous: wait for
    /// `TERMINATED` to know it is gone.
    pub const PROCESS_KILL: u64 = 12;
    /// `thread_create(entry, sp, arg, cpu) -> thread_h`. New thread in the calling process,
    /// starting at `entry` with `x0 = arg` and stack pointer `sp` (16-byte aligned). `cpu` is
    /// the CPU to pin it to (`CPU_ANY` = kernel's choice). Errors: `LIMIT`, `INVALID`.
    pub const THREAD_CREATE: u64 = 13;
    /// `thread_exit(code, unmap_addr, unmap_len) -> !`. Ends the calling thread; if
    /// `unmap_len != 0` first unmaps that range (its own stack). The last thread to exit ends
    /// the process with `code`.
    pub const THREAD_EXIT: u64 = 14;
    /// `thread_yield() -> 0`. Gives up the CPU to other runnable threads on it.
    pub const THREAD_YIELD: u64 = 15;
    /// `process_open(resource_h, pid, rights) -> process_h`. A handle to the live process
    /// `pid`, with `rights` (a subset of `BASIC | READ | MANAGE`; `rights::SAME` = all of
    /// them). Needs a resource handle with `rights::OPEN_PROCESS` (the root resource has it;
    /// the launcher hands a reduced duplicate to apps flagged `process` in `apps.conf`). Pids
    /// are never reused, so a stale pid cannot reach another process. Errors: `ACCESS` (no
    /// `OPEN_PROCESS`), `WRONG_TYPE`, `NOT_FOUND` (no such live process), `INVALID`, `LIMIT`.
    pub const PROCESS_OPEN: u64 = 17;

    // ---- memory -----------------------------------------------------------------------------
    /// `vmo_create(size, flags) -> vmo_h`. Anonymous memory object of `size` bytes (rounded up
    /// to pages, `<= limits::VMO_MAX`), zero-filled and committed lazily on first touch.
    /// `flags` must be 0. Errors: `INVALID`, `NO_MEMORY`.
    pub const VMO_CREATE: u64 = 20;
    /// `vm_map(vmo_h, offset, len, flags, addr) -> addr`. Maps `[offset, offset+len)` of the
    /// VMO. `flags`: `vm::READ|WRITE|EXEC` (W and X together are refused) plus `vm::FIXED`
    /// (map exactly at `addr`, which must be free) — otherwise `addr` is ignored and the kernel
    /// picks a range with unmapped guard pages around it. Needs `MAP` plus `READ`/`WRITE`/
    /// `EXECUTE` matching the protection. `offset`/`addr` page aligned, `len` rounded up.
    /// Errors: `INVALID`, `OUT_OF_RANGE`, `NO_MEMORY`, `LIMIT`, `ALREADY_EXISTS` (fixed range
    /// overlaps).
    pub const VM_MAP: u64 = 22;
    /// `vm_unmap(addr, len) -> 0`. Unmaps every mapping page in the range (holes are fine);
    /// may split mappings. Errors: `INVALID` (misaligned/out of user space).
    pub const VM_UNMAP: u64 = 23;
    /// `vm_protect(addr, len, flags) -> 0`. Changes the protection of a fully mapped range,
    /// within the rights the mapping was created with. Errors: `INVALID`, `NOT_FOUND` (hole),
    /// `ACCESS`.
    pub const VM_PROTECT: u64 = 24;

    // ---- channels and services --------------------------------------------------------------
    /// `channel_create(out: *mut [u32; 2]) -> 0`. Creates a connected pair of endpoints.
    pub const CHANNEL_CREATE: u64 = 30;
    /// `channel_write(h, bytes, nbytes, handles: *const u32, nhandles) -> 0`. Queues one
    /// message on the peer. Needs `WRITE`; each moved handle needs `TRANSFER` (an endpoint can
    /// not be sent through itself or its peer). Atomic: on error nothing is sent or moved.
    /// Limits: `limits::MSG_BYTES_MAX`, `limits::MSG_HANDLES_MAX`. Errors: `SHOULD_WAIT`
    /// (peer's queue full: wait for `WRITABLE`), `PEER_CLOSED`, `LIMIT` (too much unread data
    /// charged to this process), `INVALID`.
    pub const CHANNEL_WRITE: u64 = 31;
    /// `channel_read(h, bytes, cap, handles: *mut u32, hcap, actual: *mut ReadResult) -> 0`.
    /// Dequeues one message. Needs `READ`. Errors: `SHOULD_WAIT` (empty; wait for `READABLE`),
    /// `PEER_CLOSED` (empty and peer gone), `BUFFER_TOO_SMALL` (message left queued; `actual`
    /// receives the needed sizes), `LIMIT` (handle table full).
    pub const CHANNEL_READ: u64 = 32;
    /// `service_register(name, len) -> listener_h`. Registers a named service. The listener is
    /// a read-only channel endpoint: each connection arrives as a message with 8 bytes (client
    /// pid, LE) and one handle (the server end of the new channel). Closing the listener
    /// unregisters the name. Errors: `ALREADY_EXISTS`, `INVALID` (name: 1..=
    /// `limits::SERVICE_NAME_MAX` bytes of `[a-zA-Z0-9._-]`).
    pub const SERVICE_REGISTER: u64 = 35;
    /// `service_connect(name, len) -> channel_h`. Connects to a registered service. Errors:
    /// `NOT_FOUND`, `SHOULD_WAIT` (listener backlog full).
    pub const SERVICE_CONNECT: u64 = 36;

    // ---- futex ------------------------------------------------------------------------------
    /// `futex_wait(addr, expected, deadline) -> 0`. **Blocks** while `*addr == expected` until
    /// woken by `FUTEX_WAKE` on the same address (process-private). `addr` 4-byte aligned.
    /// Errors: `SHOULD_WAIT` (value differed), `TIMED_OUT`, `CANCELED` (killed), `INVALID`.
    pub const FUTEX_WAIT: u64 = 40;
    /// `futex_wake(addr, count) -> woken`. Wakes up to `count` waiters on `addr`.
    pub const FUTEX_WAKE: u64 = 41;

    // ---- timers -----------------------------------------------------------------------------
    /// `timer_create() -> timer_h`. One-shot timer object, initially disarmed.
    pub const TIMER_CREATE: u64 = 45;
    /// `timer_set(h, deadline) -> 0`. Needs `WRITE`. Clears `SIGNALED` and arms the timer for
    /// `deadline`; `SIGNALED` is asserted when it passes. `DEADLINE_INFINITE` disarms.
    pub const TIMER_SET: u64 = 46;

    // ---- files ------------------------------------------------------------------------------
    /// `fs_open(path, len, flags) -> file_h`. Opens a file or directory by absolute path
    /// (UTF-8, `<= limits::PATH_MAX` bytes, components `<= limits::NAME_MAX`; `.` and `..` are
    /// resolved lexically, mount points are crossed). `flags` ([`super::fs`]): `READ`, `WRITE`
    /// (handle gets the `WRITE` right), `CREATE` (create a missing regular file; the parent
    /// must exist), `EXCL` (with `CREATE`: fail with `ALREADY_EXISTS` if it exists), `TRUNC`
    /// (needs `WRITE`: size 0), `APPEND` (needs `WRITE`: every write goes to the end,
    /// atomically), `DIRECTORY` (fail with `NOT_DIR` unless a directory). Directories cannot
    /// be opened with `WRITE` (`IS_DIR`). Errors: `NOT_FOUND`, `NOT_DIR`, `IS_DIR`,
    /// `NAME_TOO_LONG`, `ALREADY_EXISTS`, `READ_ONLY` (write access on a read-only filesystem
    /// such as the system image), `NO_SPACE`, `INVALID` (unknown flags, bad combination,
    /// relative path, not UTF-8, invalid name).
    pub const FS_OPEN: u64 = 50;
    /// `file_read(h, buf, len) -> n`. Reads at the current position and advances it; `0` at
    /// end of file. On a console: returns available bytes, `SHOULD_WAIT` if none (wait for
    /// `READABLE`). Errors: `IS_DIR`.
    pub const FILE_READ: u64 = 51;
    /// `file_write(h, buf, len) -> n`. Writes at the current position (console: to the
    /// terminal). Needs `WRITE`. Errors: `ACCESS`, `UNSUPPORTED`.
    pub const FILE_WRITE: u64 = 52;
    /// `file_seek(h, offset: i64, whence) -> new_position`. `whence`: `fs::SEEK_SET/CUR/END`.
    pub const FILE_SEEK: u64 = 53;
    /// `file_readdir(h, buf: *mut DirEntry, count) -> n`. Reads up to `count` (at most 64 per
    /// call) entries of a directory from the current position (advancing it); `0` at the end.
    /// The position of a directory is an opaque **cookie**: `FILE_SEEK(h, 0, SEEK_CUR)` reads
    /// it, `FILE_SEEK(h, cookie, SEEK_SET)` resumes there (`0` = start). Cookies stay valid
    /// while the directory changes: entries present for the whole walk are returned exactly
    /// once, entries added or removed meanwhile may or may not appear. Order is unspecified
    /// (the system image lists names sorted). Mount points are listed in their parent
    /// directory after its own entries. Errors: `NOT_DIR`.
    pub const FILE_READDIR: u64 = 54;
    /// `file_get_vmo(h) -> vmo_h`. A VMO with the file's contents, rights `READ | MAP |
    /// EXECUTE` (never writable). On the system image this is zero-copy (the image's physical
    /// pages, shared by every mapper). On a disk filesystem it is a private **snapshot**: the
    /// contents at the time of the call, copied into anonymous memory (later writes to the
    /// file are not reflected; map it again to see them). Errors: `IS_DIR`, `INVALID` (empty
    /// file), `NO_MEMORY`, `IO`.
    pub const FILE_GET_VMO: u64 = 55;

    // ---- filesystem operations (70..=89) -----------------------------------------------------
    // Paths are validated like `FS_OPEN`'s. Modifying calls on a read-only filesystem fail
    // with `READ_ONLY`; on a full one with `NO_SPACE` (nothing changed). A disk filesystem
    // commits changes in the background a few seconds after the first one; `FILE_SYNC` /
    // `FS_SYNC` make them durable now (power off and reboot sync too).
    /// `fs_mkdir(path, len) -> 0`. Creates a directory (the parent must exist). Errors:
    /// `ALREADY_EXISTS`, `NOT_FOUND` (parent), `NOT_DIR`, `NO_SPACE`, `READ_ONLY`, `INVALID`.
    pub const FS_MKDIR: u64 = 70;
    /// `fs_unlink(path, len) -> 0`. Removes a file name. An open file stays readable and
    /// writable through its handles; its space is freed at the last close. Errors:
    /// `NOT_FOUND`, `IS_DIR` (use `FS_RMDIR`), `BUSY` (a mount point), `READ_ONLY`.
    pub const FS_UNLINK: u64 = 71;
    /// `fs_rmdir(path, len) -> 0`. Removes an empty directory. Errors: `NOT_EMPTY`,
    /// `NOT_DIR`, `NOT_FOUND`, `BUSY` (a mount point or `/`), `READ_ONLY`.
    pub const FS_RMDIR: u64 = 72;
    /// `fs_rename(from, from_len, to, to_len) -> 0`. Renames or moves, atomically replacing
    /// an existing target (a file by a file, an empty directory by a directory). Errors:
    /// `CROSS_DEVICE` (different filesystems), `INVALID` (a directory into its own subtree),
    /// `IS_DIR` / `NOT_DIR` (kind mismatch with the target), `NOT_EMPTY`, `NOT_FOUND`,
    /// `BUSY` (a mount point), `NO_SPACE`, `READ_ONLY`.
    pub const FS_RENAME: u64 = 73;
    /// `fs_stat(path, len, out: *mut Stat, out_len) -> size`. Errors: `BUFFER_TOO_SMALL`.
    pub const FS_STAT: u64 = 74;
    /// `fs_statfs(path, len, out: *mut StatFs, out_len) -> size`. Usage of the filesystem
    /// containing `path`. Errors: `BUFFER_TOO_SMALL`.
    pub const FS_STATFS: u64 = 75;
    /// `fs_sync() -> 0`. **Blocks** until every filesystem has committed its changes.
    /// Errors: `IO`.
    pub const FS_SYNC: u64 = 76;
    /// `file_stat(h, out: *mut Stat, out_len) -> size`. Errors: `BUFFER_TOO_SMALL`.
    pub const FILE_STAT: u64 = 77;
    /// `file_truncate(h, size) -> 0`. Needs `WRITE`. Shrinks (freeing blocks) or extends (a
    /// hole, reads as zeros). Errors: `IS_DIR`, `OUT_OF_RANGE` (beyond the maximum file
    /// size), `NO_SPACE`, `READ_ONLY`.
    pub const FILE_TRUNCATE: u64 = 78;
    /// `file_sync(h) -> 0`. **Blocks** until the file's filesystem has committed every
    /// completed change (a commit is filesystem-wide). Errors: `IO`.
    pub const FILE_SYNC: u64 = 79;
    /// `file_read_at(h, buf, len, offset) -> n`. Like `FILE_READ` at `offset`, without using
    /// or moving the position (threads may share a handle). Needs `READ`.
    pub const FILE_READ_AT: u64 = 80;
    /// `file_write_at(h, buf, len, offset) -> n`. Like `FILE_WRITE` at `offset`, without
    /// using or moving the position (ignores `APPEND`). Needs `WRITE`. Errors: `OUT_OF_RANGE`.
    pub const FILE_WRITE_AT: u64 = 81;
    /// `file_set_times(h, crtime, mtime) -> 0`. Needs `WRITE`. Sets creation / modification
    /// time (ns since the Unix epoch); `fs::TIME_OMIT` leaves one unchanged, `fs::TIME_NOW`
    /// uses the current time. Errors: `READ_ONLY`, `UNSUPPORTED`.
    pub const FILE_SET_TIMES: u64 = 82;

    // ---- the protected secret store (on the data volume, see [`super::fs::SECRETS_DIR`]) ----
    // Records live in the directory `SECRETS_DIR` at the root of the data volume (`/data`).
    // Every path-taking call refuses a path into it (`ACCESS`, whether or not it exists:
    // open, create, mkdir, unlink, rmdir, rename from or to, stat, statfs, spawn) and
    // directory listings of the volume's root leave it out. Record names and contents are
    // protected; that a store exists (and that it changed) is visible (the root's
    // `Stat::size` counts its entry, the root's mtime and the volume's usage move). Only these
    // calls reach it, and only with a `RESOURCE` handle carrying `rights::SECRETS` (`MANAGE`
    // does not imply it).
    // A record name is 1..=`limits::SECRET_NAME_MAX` bytes of `[a-z0-9_-]`; a record is
    // 1..=`limits::SECRET_MAX` opaque bytes. Common errors: `ACCESS`, `WRONG_TYPE`,
    // `BAD_HANDLE`, `INVALID` (name, length), `NOT_FOUND` (no record, or no data volume).
    /// `secret_read(resource_h, name, name_len, buf, cap) -> size`. Copies the whole record
    /// into `buf`; `BUFFER_TOO_SMALL` (nothing copied) if `cap` is less than its size.
    pub const SECRET_READ: u64 = 83;
    /// `secret_write(resource_h, name, name_len, buf, len) -> 0`. Creates or replaces the
    /// record atomically and commits the volume before returning (**blocks**). Errors:
    /// `READ_ONLY`, `NO_SPACE`, `IO`, `NOT_DIR` (something not a directory has the store's
    /// name).
    pub const SECRET_WRITE: u64 = 84;
    /// `secret_remove(resource_h, name, name_len) -> 0`. Removes the record and commits the
    /// volume (**blocks**). Errors: `NOT_FOUND`, `READ_ONLY`, `IO`.
    pub const SECRET_REMOVE: u64 = 85;
    /// `fs_snap_create(resource_h, name, len) -> 0`. Creates a named CoW snapshot of `/data`.
    /// Requires a `RESOURCE` with `MANAGE`; missing or insufficient authority returns `ACCESS`
    /// before name validation. Commits the volume (**blocks**).
    pub const FS_SNAP_CREATE: u64 = 86;
    /// `fs_snap_list(buf: *mut SnapInfo, cap_bytes) -> total_count`. Unprivileged: lists only
    /// snapshot names, creation times and sequence numbers (`SnapInfo::nodes` is zero).
    pub const FS_SNAP_LIST: u64 = 87;
    /// `fs_snap_restore(resource_h, name, len) -> 0`. Restores all of `/data`, including
    /// settings and secret records. Same authority check as `FS_SNAP_CREATE` (**blocks**).
    pub const FS_SNAP_RESTORE: u64 = 88;
    /// `fs_snap_delete(resource_h, name, len) -> 0`. Deletes the named snapshot on `/data`.
    /// Same authority check as `FS_SNAP_CREATE`; releases unreferenced blocks (**blocks**).
    pub const FS_SNAP_DELETE: u64 = 89;

    /// First and last numbers of the filesystem range (`NOSYS` for unassigned ones).
    pub const FS_FIRST: u64 = 70;
    pub const FS_LAST: u64 = 89;

    // ---- system -----------------------------------------------------------------------------
    /// `sys_info(topic, buf, len) -> n`. `info::SYSTEM`: fills a `SysInfo`, returns its size.
    /// `info::PROCESSES` / `info::THREADS`: fills as many `ProcInfo` / `ThreadInfo` records as
    /// fit and returns the **total** number available.
    pub const SYS_INFO: u64 = 60;
    /// `sys_poweroff(resource_h, mode) -> !`. Needs a root `RESOURCE` handle with `MANAGE`
    /// (only init receives one). `mode`: 0 power off, 1 reboot. Commits every filesystem
    /// first (**blocks** for that).
    pub const SYS_POWEROFF: u64 = 61;

    // ---- display (`obj::DISPLAY`), see [`super::display`] for the frame protocol ------------
    /// `display_info(h, out: *mut DisplayInfo, len) -> size`. Needs `READ`. Mode, pacing hint,
    /// cursor state and present sequence numbers. Clears `MODE_CHANGED`. Errors:
    /// `BUFFER_TOO_SMALL`.
    pub const DISPLAY_INFO: u64 = 100;
    /// `display_framebuffer(h, cache) -> vmo_h`. Needs `MAP`. A physical VMO over the current
    /// framebuffer (`DisplayInfo::fb_size` bytes, `stride` bytes per row), with `READ | MAP`
    /// rights plus `WRITE` if the display handle has `WRITE`. The VMO keeps those pages alive
    /// after a mode change (they just stop being shown). `cache`: `display::CACHE_*` memory
    /// type of mappings made from it (`CACHE_DEFAULT` is the right one; the others exist for
    /// benchmarks). Errors: `INVALID`.
    pub const DISPLAY_FRAMEBUFFER: u64 = 101;
    /// `display_present(h, rects: *const DisplayRect, n) -> seq`. Needs `WRITE`. Asks the host
    /// to copy the `n` rectangles (clipped to the mode; empty ones ignored; more than the
    /// device's batch are merged into a bounding box) from the framebuffer to the screen.
    /// Returns once queued, with the present's sequence number (`n == 0`: the last one,
    /// nothing queued); clears `PRESENT_DONE` until it (and every earlier present) completed.
    /// Blocks only if two earlier presents are still in flight. `n <= display::RECTS_MAX`.
    /// Errors: `INVALID`, `IO` (the device rejected it).
    pub const DISPLAY_PRESENT: u64 = 102;
    /// `display_set_cursor(h, image: *const u32, hot_x, hot_y) -> 0`. Needs `WRITE`. Defines
    /// and shows the hardware cursor: `display::CURSOR_SIZE`² premultiplied `0xAARRGGBB`
    /// pixels, row-major, hotspot `(hot_x, hot_y) < CURSOR_SIZE`. Errors: `INVALID`, `IO`,
    /// `UNSUPPORTED` (`display::FLAG_NO_HW_CURSOR`).
    pub const DISPLAY_SET_CURSOR: u64 = 103;
    /// `display_move_cursor(h, x, y) -> 0`. Needs `WRITE`. Puts the cursor hotspot at screen
    /// pixel `(x, y)` (clamped to the screen; also the new origin for cursor tracking). Never
    /// blocks: moves are coalesced if the device lags.
    pub const DISPLAY_MOVE_CURSOR: u64 = 104;
    /// `display_hide_cursor(h) -> 0`. Needs `WRITE`. `DISPLAY_SET_CURSOR` shows it again.
    pub const DISPLAY_HIDE_CURSOR: u64 = 105;
    /// `display_track_cursor(h, enable) -> previous (0/1)`. Needs `WRITE`. While enabled the
    /// kernel moves the hardware cursor itself from pointer input (in the input interrupt, on
    /// every `SYN_REPORT`: tablet `ABS_X/Y` positions, mouse `REL_X/Y` deltas clamped to the
    /// screen); the events are still delivered to input queues. Errors: `INVALID`.
    pub const DISPLAY_TRACK_CURSOR: u64 = 106;
    /// `display_set_mode(h, width, height) -> 0`. Needs `MANAGE`. Switches to a new, zeroed
    /// framebuffer of that size (map it again: `DISPLAY_FRAMEBUFFER`); asserts `MODE_CHANGED`
    /// and bumps `DisplayInfo::mode_serial`. Errors: `INVALID` (0 or > 8192), `NO_MEMORY`,
    /// `IO`, `UNSUPPORTED` (`display::FLAG_FIXED_MODE`).
    pub const DISPLAY_SET_MODE: u64 = 107;

    // ---- input (`obj::INPUT_QUEUE`) --------------------------------------------------------
    /// `input_read(h, events: *mut InputEvent, cap) -> n`. Needs `READ`. Dequeues up to `cap`
    /// events, oldest first. Errors: `SHOULD_WAIT` (empty: wait for `READABLE`), `INVALID`
    /// (`cap == 0` or `> input::READ_MAX`). An overflowed queue drops new events and later
    /// delivers one `EV_SYN/SYN_DROPPED` (like evdev); see `InputQueueInfo::dropped`.
    pub const INPUT_READ: u64 = 110;
    /// `input_devices(h, out: *mut InputDeviceInfo, cap) -> total`. Needs `READ`. Fills up to
    /// `cap` records (device `id` = `InputEvent::device`) and returns how many devices exist.
    pub const INPUT_DEVICES: u64 = 111;
    /// `input_info(h, out: *mut InputQueueInfo, len) -> size`. Needs `READ`. Errors:
    /// `BUFFER_TOO_SMALL`.
    pub const INPUT_INFO: u64 = 112;

    // ---- wall clock -------------------------------------------------------------------------
    /// `clock_wall() -> ns`. Wall-clock time (UTC) in nanoseconds since the Unix epoch, from
    /// the RTC (second resolution, interpolated with the monotonic clock). Errors:
    /// `UNSUPPORTED` (no RTC).
    pub const CLOCK_WALL: u64 = 120;

    /// Numbers up to here are reserved for more display/input/clock calls (`NOSYS` today).
    pub const RESERVED_DISPLAY_INPUT_LAST: u64 = 127;

    // ---- network (140..=159): sockets (`obj::SOCKET`) and the interface, see [`super::net`]
    /// `socket_create(family, kind, cap_h, flags) -> socket_h`. `family`: `net::FAMILY_IPV4`;
    /// `kind`: `net::KIND_STREAM` (TCP), `KIND_DGRAM` (UDP) or `KIND_PING` (ICMP echo: send
    /// echo requests, receive the matching replies; no raw sockets needed for `ping`). The
    /// handle has `BASIC | READ | WRITE`. `cap_h` and `flags` must be 0 (`INVALID`
    /// otherwise): creating sockets is ambient today; `cap_h` is reserved for a network
    /// capability handle that may gate it later without an ABI change. Errors: `INVALID`,
    /// `LIMIT` (socket table full), `NO_MEMORY`.
    pub const SOCKET_CREATE: u64 = 140;
    /// `socket_bind(h, addr: *const SockAddr) -> 0`. Needs `WRITE`. Port 0 picks a free
    /// ephemeral port (49152..=65535); the address must be unspecified, loopback or the
    /// interface's. A TCP socket must be bound before `SOCKET_LISTEN`. Errors:
    /// `ADDR_IN_USE`, `BAD_STATE` (already bound), `UNREACHABLE` (not a local address),
    /// `INVALID`.
    pub const SOCKET_BIND: u64 = 141;
    /// `socket_connect(h, addr: *const SockAddr, deadline) -> 0`. Needs `WRITE`. TCP:
    /// starts the handshake (binding an ephemeral port if needed) and **blocks** until it
    /// completes or `deadline` passes (`0`: start it and return `SHOULD_WAIT`; then wait for
    /// `WRITABLE` and call again to learn the outcome). Datagram sockets: sets the default
    /// peer (only its datagrams are received). Errors: `CONN_REFUSED`, `UNREACHABLE`,
    /// `NET_DOWN` (no interface or link down, and not a loopback address), `TIMED_OUT`
    /// (`deadline`, or the peer never answered), `ADDR_IN_USE`, `BAD_STATE` (already
    /// connected or listening), `CANCELED`, `INVALID`.
    pub const SOCKET_CONNECT: u64 = 142;
    /// `socket_listen(h, backlog) -> 0`. Needs `WRITE`. TCP, bound. `backlog` (clamped to
    /// 1..=`net::BACKLOG_MAX`) bounds the connections awaiting `SOCKET_ACCEPT`; half-open
    /// connections are bounded separately (the oldest is dropped under a SYN flood).
    /// `READABLE` = a connection can be accepted. Errors: `BAD_STATE`, `ADDR_IN_USE`.
    pub const SOCKET_LISTEN: u64 = 143;
    /// `socket_accept(h, peer_out: *mut SockAddr, deadline) -> new_socket_h`. Needs `READ`.
    /// **Blocks** until a connection is established (`deadline` 0: `SHOULD_WAIT` if none).
    /// `peer_out` may be 0. Errors: `BAD_STATE` (not listening), `TIMED_OUT`, `CANCELED`,
    /// `LIMIT` (handle table full; the connection stays queued).
    pub const SOCKET_ACCEPT: u64 = 144;
    /// `socket_send(h, buf, len, flags, deadline) -> n`. Needs `WRITE`. TCP: queues up to
    /// `len` bytes, **blocking** until at least one byte fits (`deadline` 0: `SHOULD_WAIT`
    /// instead); returns how many were queued (may be fewer than `len`). Datagram sockets:
    /// one datagram to the connected peer. `flags` must be 0. Errors: `PEER_CLOSED` (after
    /// `SOCKET_SHUTDOWN` or close), `CONN_RESET`, `TIMED_OUT`, `NOT_CONNECTED`, `TOO_BIG`
    /// (datagram over the path MTU; there is no fragmentation), `CANCELED`.
    pub const SOCKET_SEND: u64 = 145;
    /// `socket_recv(h, buf, len, flags, deadline) -> n`. Needs `READ`. **Blocks** until
    /// data is available (`deadline` 0: `SHOULD_WAIT` instead). TCP: up to `len` bytes, `0`
    /// = end of stream. Datagram sockets: one datagram (excess bytes are discarded; use
    /// `SOCKET_RECVFROM` to learn the size). `flags` must be 0. Errors: `CONN_RESET`,
    /// `TIMED_OUT` (connection timed out, or `deadline`), `CONN_REFUSED` (ICMP port
    /// unreachable on a connected datagram socket), `NOT_CONNECTED`, `CANCELED`.
    pub const SOCKET_RECV: u64 = 146;
    /// `socket_sendto(h, buf, len, addr: *const SockAddr, flags, deadline) -> n`. Datagram
    /// sockets (binds an ephemeral port first if needed). Ping sockets: `buf` is an ICMP
    /// echo request (type 8, code 0, then identifier, sequence and payload); the kernel sets
    /// the identifier (the socket's "port") and the checksum. Never blocks today (a full
    /// output queue drops the datagram, like a congested network); `deadline` is accepted
    /// for symmetry. Errors: as `SOCKET_SEND`, `UNREACHABLE`, `NET_DOWN`, `INVALID` (TCP
    /// socket, bad echo request).
    pub const SOCKET_SENDTO: u64 = 147;
    /// `socket_recvfrom(h, buf, len, info: *mut DatagramInfo, flags, deadline) -> n`.
    /// Datagram sockets: like `SOCKET_RECV`, and fills `info` (may be 0): source, full
    /// length, TTL, `net::DGRAM_TRUNCATED`. Ping sockets receive the whole ICMP echo reply.
    pub const SOCKET_RECVFROM: u64 = 148;
    /// `socket_shutdown(h, how) -> 0`. Needs `WRITE`. TCP: `net::SHUT_WRITE` sends FIN
    /// after the queued data (the peer reads end of stream), `SHUT_READ` discards further
    /// input, `SHUT_BOTH` both. Errors: `NOT_CONNECTED`, `INVALID`.
    pub const SOCKET_SHUTDOWN: u64 = 149;
    /// `socket_info(h, out: *mut SocketInfo, len) -> size`. Local and peer address, state,
    /// queues, pending error, TCP internals. Errors: `BUFFER_TOO_SMALL`.
    pub const SOCKET_INFO: u64 = 150;
    /// `net_info(out: *mut NetInfo, len, watch_h) -> size`. Interface state, configuration and
    /// counters. Works without a network interface (`net::FLAG_PRESENT` clear). `watch_h`: 0,
    /// or a net watch (`NET_WATCH`, needs `READ`) whose `SIGNALED` is cleared *before* the
    /// state is read, so a change made after the read asserts it again. Errors:
    /// `BUFFER_TOO_SMALL`.
    pub const NET_INFO: u64 = 151;
    /// `net_configure(resource_h, cfg: *const NetConfig, len) -> 0`. Needs a resource handle
    /// with `MANAGE` (the root resource) or `NET_ADMIN` (the reduced handle the launcher gives
    /// apps flagged `network` in `apps.conf`). `cfg.op`: `net::CONFIG_DHCP` (start DHCP),
    /// `CONFIG_STATIC` (address/prefix, gateway, DNS from `cfg`; stops DHCP),
    /// `CONFIG_LINK_DOWN` / `CONFIG_LINK_UP` (administratively). Errors: `ACCESS`,
    /// `NET_DOWN` (no interface), `INVALID`.
    pub const NET_CONFIGURE: u64 = 152;
    /// `net_sockets(out: *mut NetSocket, cap) -> total`. Every socket the stack holds —
    /// including connections finishing their close after their last handle went (orphans,
    /// `net::SOCK_ORPHAN`) and connections waiting in a listener's queue — for monitors and
    /// leak diagnostics. Fills up to `cap` records and returns how many exist.
    pub const NET_SOCKETS: u64 = 153;
    /// `net_watch() -> watch_h`. A net watch (`obj::NET_WATCH`, rights `BASIC | READ`): its
    /// `SIGNALED` is asserted whenever the interface's link or configuration changes (link up
    /// or down, address or prefix, gateway, DNS servers, DHCP started or stopped — not the
    /// counters, nor DHCP renewals that keep the same lease) and stays asserted until
    /// `NET_INFO` is called with it. `NetInfo::generation` counts those changes. Waiting on a
    /// watch costs nothing while the network is quiet. Errors: `LIMIT`, `NO_MEMORY`.
    pub const NET_WATCH: u64 = 154;
    /// `net_ifaces(out: *mut NetIfaceInfo, cap, watch_h) -> total`. Lists every present
    /// network interface (sorted by `id`), filling up to `cap` records and returning the
    /// total number of present interfaces. `watch_h`: 0, or a `NET_WATCH` handle (`READ`)
    /// cleared *before* the snapshot is taken.
    pub const NET_IFACES: u64 = 155;
    /// `net_configure_iface(resource_h, iface_id, cfg: *const NetConfig, len) -> 0`. Same
    /// authority and request struct as `NET_CONFIGURE`, targeting interface `iface_id`
    /// (`NET_CONFIGURE` targets interface 0). Also supports `net::CONFIG_METRIC` (metric in
    /// `cfg.prefix`). Errors: `ACCESS`, `NOT_FOUND` (no such interface), `NET_DOWN`, `INVALID`.
    pub const NET_CONFIGURE_IFACE: u64 = 156;
    /// First and last numbers of the network range (`NOSYS` for unassigned ones).
    pub const NET_FIRST: u64 = 140;
    pub const NET_LAST: u64 = 159;

    // ---- randomness -------------------------------------------------------------------------
    /// `random(buf, len) -> len`. Fills `buf` with cryptographically secure random bytes from
    /// the kernel CSPRNG (ChaCha20 with fast key erasure, seeded and reseeded at most every
    /// minute from the machine's entropy source, virtio-rng). The first call after boot may
    /// wait for the entropy device; after that it never blocks. Fails closed: `UNSUPPORTED`
    /// if the machine has no entropy source (nothing is written, also for `len == 0`, which
    /// therefore probes availability). Errors: `FAULT` (a prefix may have been written).
    pub const RANDOM: u64 = 160;

    /// One past the highest syscall number.
    pub const COUNT: u64 = 161;
}

/// Error codes. Syscalls return `-(code)`.
pub mod err {
    pub const NOSYS: i64 = 1;
    pub const INVALID: i64 = 2;
    pub const BAD_HANDLE: i64 = 3;
    pub const WRONG_TYPE: i64 = 4;
    pub const ACCESS: i64 = 5;
    pub const NO_MEMORY: i64 = 6;
    pub const FAULT: i64 = 7;
    pub const SHOULD_WAIT: i64 = 8;
    pub const PEER_CLOSED: i64 = 9;
    pub const TIMED_OUT: i64 = 10;
    pub const NOT_FOUND: i64 = 11;
    pub const ALREADY_EXISTS: i64 = 12;
    pub const BUFFER_TOO_SMALL: i64 = 13;
    pub const LIMIT: i64 = 14;
    pub const BUSY: i64 = 15;
    pub const NOT_DIR: i64 = 16;
    pub const IS_DIR: i64 = 17;
    pub const BAD_ELF: i64 = 18;
    pub const IO: i64 = 19;
    pub const UNSUPPORTED: i64 = 20;
    pub const NAME_TOO_LONG: i64 = 21;
    pub const CANCELED: i64 = 22;
    pub const OUT_OF_RANGE: i64 = 23;
    pub const BAD_STATE: i64 = 24;
    /// Directory not empty.
    pub const NOT_EMPTY: i64 = 25;
    /// The filesystem is full (the operation changed nothing).
    pub const NO_SPACE: i64 = 26;
    /// The filesystem is read-only (the system image; a disk switched read-only after an
    /// error).
    pub const READ_ONLY: i64 = 27;
    /// Rename between different filesystems.
    pub const CROSS_DEVICE: i64 = 28;
    /// The peer refused the connection (TCP RST to our SYN, ICMP port unreachable).
    pub const CONN_REFUSED: i64 = 29;
    /// The connection was reset by the peer.
    pub const CONN_RESET: i64 = 30;
    /// No route to the destination (no address/gateway, neighbour unresolved, ICMP
    /// unreachable).
    pub const UNREACHABLE: i64 = 31;
    /// The local address/port is in use.
    pub const ADDR_IN_USE: i64 = 32;
    pub const NOT_CONNECTED: i64 = 33;
    /// No network: no interface, networking disabled (`net=off`) or link down.
    pub const NET_DOWN: i64 = 34;
    /// A datagram larger than the path MTU (no IP fragmentation).
    pub const TOO_BIG: i64 = 35;

    /// Short name of an error code (for logs).
    pub fn name(code: i64) -> &'static str {
        match code {
            NOSYS => "NOSYS",
            INVALID => "INVALID",
            BAD_HANDLE => "BAD_HANDLE",
            WRONG_TYPE => "WRONG_TYPE",
            ACCESS => "ACCESS",
            NO_MEMORY => "NO_MEMORY",
            FAULT => "FAULT",
            SHOULD_WAIT => "SHOULD_WAIT",
            PEER_CLOSED => "PEER_CLOSED",
            TIMED_OUT => "TIMED_OUT",
            NOT_FOUND => "NOT_FOUND",
            ALREADY_EXISTS => "ALREADY_EXISTS",
            BUFFER_TOO_SMALL => "BUFFER_TOO_SMALL",
            LIMIT => "LIMIT",
            BUSY => "BUSY",
            NOT_DIR => "NOT_DIR",
            IS_DIR => "IS_DIR",
            BAD_ELF => "BAD_ELF",
            IO => "IO",
            UNSUPPORTED => "UNSUPPORTED",
            NAME_TOO_LONG => "NAME_TOO_LONG",
            CANCELED => "CANCELED",
            OUT_OF_RANGE => "OUT_OF_RANGE",
            BAD_STATE => "BAD_STATE",
            NOT_EMPTY => "NOT_EMPTY",
            NO_SPACE => "NO_SPACE",
            READ_ONLY => "READ_ONLY",
            CROSS_DEVICE => "CROSS_DEVICE",
            CONN_REFUSED => "CONN_REFUSED",
            CONN_RESET => "CONN_RESET",
            UNREACHABLE => "UNREACHABLE",
            ADDR_IN_USE => "ADDR_IN_USE",
            NOT_CONNECTED => "NOT_CONNECTED",
            NET_DOWN => "NET_DOWN",
            TOO_BIG => "TOO_BIG",
            _ => "?",
        }
    }
}

/// Kernel object types (`HandleInfo::obj_type`).
pub mod obj {
    pub const PROCESS: u32 = 1;
    pub const THREAD: u32 = 2;
    pub const VMO: u32 = 3;
    pub const CHANNEL: u32 = 4;
    pub const FILE: u32 = 5;
    pub const TIMER: u32 = 6;
    /// Privilege token (root resource: power off).
    pub const RESOURCE: u32 = 7;
    /// Serial console byte stream (readable/writable like a file).
    pub const CONSOLE: u32 = 8;
    /// The screen: framebuffer, presents, hardware cursor (only init receives one).
    pub const DISPLAY: u32 = 9;
    /// A queue of input events from every input device (only init receives one).
    pub const INPUT_QUEUE: u32 = 10;
    /// A network socket (TCP, UDP or ICMP echo), see [`super::net`].
    pub const SOCKET: u32 = 11;
    /// Change notification for the network interface (`sys::NET_WATCH`).
    pub const NET_WATCH: u32 = 12;
}

/// Handle rights.
pub mod rights {
    pub const DUPLICATE: u32 = 1 << 0;
    pub const TRANSFER: u32 = 1 << 1;
    pub const READ: u32 = 1 << 2;
    pub const WRITE: u32 = 1 << 3;
    pub const EXECUTE: u32 = 1 << 4;
    pub const MAP: u32 = 1 << 5;
    pub const WAIT: u32 = 1 << 6;
    /// Control the object: kill a process, power off with a resource, change a display mode.
    pub const MANAGE: u32 = 1 << 7;
    /// On a resource: open any process by pid (`PROCESS_OPEN`).
    pub const OPEN_PROCESS: u32 = 1 << 8;
    /// On a resource: reconfigure the network interface (`NET_CONFIGURE`), nothing else.
    pub const NET_ADMIN: u32 = 1 << 9;
    /// On a resource: read, write and remove records of the protected secret store
    /// (`SECRET_READ`, `SECRET_WRITE`, `SECRET_REMOVE`), nothing else. Not implied by
    /// `MANAGE`.
    pub const SECRETS: u32 = 1 << 10;
    /// `HANDLE_DUPLICATE`: keep the same rights.
    pub const SAME: u32 = u32::MAX;
    pub const BASIC: u32 = DUPLICATE | TRANSFER | WAIT;
}

/// Signal bits (`WaitItem::signals` / `observed`).
pub mod signals {
    /// Channel: a message is queued. Console, input queue: input is available. Socket:
    /// data, end of stream or an error can be read; listener: a connection can be accepted.
    pub const READABLE: u32 = 1 << 0;
    /// Channel: the peer's queue has room. Socket: connected and the send buffer has room
    /// (also asserted when a connect failed: the next call reports the error).
    pub const WRITABLE: u32 = 1 << 1;
    /// Channel: the other endpoint is closed. Socket: the peer will send nothing more
    /// (FIN received, reset, timed out, closed).
    pub const PEER_CLOSED: u32 = 1 << 2;
    /// Process / thread: it has exited.
    pub const TERMINATED: u32 = 1 << 3;
    /// Timer: the deadline passed. Net watch: the interface changed since the last
    /// `NET_INFO` through it.
    pub const SIGNALED: u32 = 1 << 4;
    /// Display: every present submitted so far has completed (the host has copied the
    /// pixels): the whole framebuffer may be drawn again. See [`super::display`].
    pub const PRESENT_DONE: u32 = 1 << 5;
    /// Display: the mode was changed, or the host would like another one; re-query with
    /// `DISPLAY_INFO` (which clears it).
    pub const MODE_CHANGED: u32 = 1 << 6;
}

/// `VM_MAP` / `VM_PROTECT` flags.
pub mod vm {
    pub const READ: u32 = 1 << 0;
    pub const WRITE: u32 = 1 << 1;
    pub const EXEC: u32 = 1 << 2;
    pub const FIXED: u32 = 1 << 8;
    pub const PAGE_SIZE: usize = 4096;
}

/// `FS_OPEN` flags, `FILE_SEEK` whence, `DirEntry::kind`, `Stat` / `StatFs` flags.
pub mod fs {
    pub const READ: u32 = 1 << 0;
    pub const WRITE: u32 = 1 << 1;
    /// `FS_OPEN`: create a missing regular file.
    pub const CREATE: u32 = 1 << 2;
    /// `FS_OPEN` with `CREATE`: the file must not exist yet.
    pub const EXCL: u32 = 1 << 3;
    /// `FS_OPEN` with `WRITE`: truncate to size 0.
    pub const TRUNC: u32 = 1 << 4;
    /// `FS_OPEN` with `WRITE`: writes go to the end of the file.
    pub const APPEND: u32 = 1 << 5;
    /// `FS_OPEN`: must be a directory.
    pub const DIRECTORY: u32 = 1 << 6;
    /// `FILE_SET_TIMES`: leave this time unchanged.
    pub const TIME_OMIT: u64 = u64::MAX;
    /// `FILE_SET_TIMES`: set this time to now.
    pub const TIME_NOW: u64 = u64::MAX - 1;
    /// `Stat::flags` / `StatFs::flags`: the filesystem is read-only.
    pub const FLAG_READ_ONLY: u32 = 1 << 0;
    /// `StatFs::flags`: the filesystem hit an I/O or corruption error and was switched to
    /// read-only (it shows the last committed state; reboot to remount read-write).
    pub const FLAG_ERRORS: u32 = 1 << 1;
    pub const SEEK_SET: u32 = 0;
    pub const SEEK_CUR: u32 = 1;
    pub const SEEK_END: u32 = 2;
    pub const KIND_FILE: u32 = 1;
    pub const KIND_DIR: u32 = 2;
    pub const KIND_DEVICE: u32 = 3;
    /// The protected secret store: a directory of this name at the root of the data volume
    /// (`/data/.secrets`), reached only through `sys::SECRET_*`.
    pub const SECRETS_DIR: &str = ".secrets";

    /// A valid record name of the secret store: 1..=`limits::SECRET_NAME_MAX` bytes of
    /// `[a-z0-9_-]`.
    pub fn valid_secret_name(name: &[u8]) -> bool {
        !name.is_empty()
            && name.len() <= super::limits::SECRET_NAME_MAX
            && name
                .iter()
                .all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'_')
    }

    /// A valid snapshot name: 1..=`limits::SNAP_NAME_MAX` bytes, not `.` or `..`, ASCII
    /// alphanumeric plus `-`, `_`, `.`.
    pub fn valid_snap_name(name: &[u8]) -> bool {
        !name.is_empty()
            && name.len() <= super::limits::SNAP_NAME_MAX
            && name != b"."
            && name != b".."
            && name
                .iter()
                .all(|&c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
    }
}

/// Display object constants and the frame protocol.
///
/// # Frame protocol (single-buffered framebuffer)
/// The framebuffer is ordinary guest RAM that the host *copies* (virtio-gpu
/// `TRANSFER_TO_HOST_2D`) when a present is processed; nothing scans it out directly. So:
///
/// 1. `DISPLAY_INFO` for the mode, `DISPLAY_FRAMEBUFFER(CACHE_DEFAULT)` and map the VMO
///    read+write. Pixel `(x, y)` is the `u32` at byte `y * stride + x * 4`.
/// 2. Draw the frame's changes, then `DISPLAY_PRESENT(damage rects)` → `seq`.
/// 3. Until the present completes, the host may still be reading those rectangles: **do not
///    write pixels inside a rectangle of an in-flight present** (you would show a half-drawn
///    frame). Pixels outside every in-flight rectangle may be written at any time.
/// 4. Completion: `PRESENT_DONE` is asserted once every submitted present has completed
///    (`DisplayInfo::presented_seq >= seq` gives per-present detail). The simple, tear-free
///    loop is: wait for input/timer → draw → present → wait `PRESENT_DONE` → repeat. Include
///    `PRESENT_DONE` in the wait set only while a present is in flight (it is level-triggered
///    and stays asserted when idle).
/// 5. Pacing: there is no vblank. Draw at most once per `1e6 / refresh_mhz` ms (a timer), and
///    never more often than presents complete; draw nothing when nothing changed (0 % CPU).
///
/// The hardware cursor is composed by the host and never touches the framebuffer: moving it
/// needs no redraw. With `DISPLAY_TRACK_CURSOR` the kernel moves it from the input interrupt
/// (no userspace round trip per mouse packet); the compositor only sets cursor images.
///
/// Ownership: only init receives the display (with every right); it hands duplicates on.
/// The last process that presented or changed the cursor is the display's *controller*; when
/// it dies the kernel hides the cursor and stops cursor tracking (the last frame stays on
/// screen), and any other holder can take over immediately.
pub mod display {
    /// `DisplayInfo::format`: `0xXXRRGGBB`, alpha ignored (virtio-gpu `B8G8R8X8`).
    pub const FORMAT_XRGB8888: u32 = 1;
    /// `DisplayInfo::format`: `0xAARRGGBB` premultiplied.
    pub const FORMAT_ARGB8888: u32 = 2;
    /// Cursor images are `CURSOR_SIZE x CURSOR_SIZE` pixels.
    pub const CURSOR_SIZE: u32 = 64;
    /// Rectangles per `DISPLAY_PRESENT`.
    pub const RECTS_MAX: usize = 64;
    /// `DisplayInfo::flags`: the hardware cursor is shown.
    pub const FLAG_CURSOR_VISIBLE: u32 = 1 << 0;
    /// `DisplayInfo::flags`: the kernel moves the cursor from pointer input.
    pub const FLAG_CURSOR_TRACKING: u32 = 1 << 1;
    /// `DisplayInfo::flags`: the display has no hardware cursor (a firmware or `ramfb`
    /// framebuffer): `DISPLAY_SET_CURSOR` and enabling `DISPLAY_TRACK_CURSOR` fail with
    /// `UNSUPPORTED`; `DISPLAY_MOVE_CURSOR` only records the position and `DISPLAY_HIDE_CURSOR`
    /// does nothing. Draw the pointer into the framebuffer.
    pub const FLAG_NO_HW_CURSOR: u32 = 1 << 2;
    /// `DisplayInfo::flags`: the mode is fixed (set up by firmware): `DISPLAY_SET_MODE` fails
    /// with `UNSUPPORTED`.
    pub const FLAG_FIXED_MODE: u32 = 1 << 3;
    /// `DisplayInfo::flags`: the framebuffer is scanned out directly (no copy at present):
    /// writes may become visible before `DISPLAY_PRESENT`, and presents complete at once.
    pub const FLAG_DIRECT_SCANOUT: u32 = 1 << 4;
    /// `DISPLAY_FRAMEBUFFER` cache modes. Default: normal write-back cacheable memory — what
    /// the host reads (coherent with the guest's caches on HVF/KVM, irrelevant under TCG) and
    /// by far the fastest to draw into.
    pub const CACHE_DEFAULT: u32 = 0;
    /// Normal non-cacheable ("write-combining"). Benchmarks only.
    pub const CACHE_WRITE_COMBINE: u32 = 1;
    /// Device-nGnRE: every access goes to memory, unaligned/pair accesses fault.
    /// Benchmarks only.
    pub const CACHE_DEVICE: u32 = 2;
}

/// A rectangle of screen pixels (`DISPLAY_PRESENT`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DisplayRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl DisplayRect {
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }
}

/// `DISPLAY_INFO`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DisplayInfo {
    pub width: u32,
    pub height: u32,
    /// Bytes per framebuffer row.
    pub stride: u32,
    /// `display::FORMAT_*`.
    pub format: u32,
    /// Size of the framebuffer VMO in bytes (`stride * height` rounded up to pages).
    pub fb_size: u64,
    /// Pacing hint: the host's refresh rate in millihertz (no vblank is delivered).
    pub refresh_mhz: u32,
    /// `display::FLAG_*`.
    pub flags: u32,
    /// Bumped by every mode change: a framebuffer VMO obtained under an older value is no
    /// longer on screen.
    pub mode_serial: u32,
    /// Mode the host asks for (e.g. its window was resized); 0 if none or equal to the current.
    pub preferred_width: u32,
    pub preferred_height: u32,
    /// Cursor hotspot position as last set or tracked.
    pub cursor_x: i32,
    pub cursor_y: i32,
    pub _reserved: u32,
    /// Sequence number of the last present submitted / completed.
    pub submitted_seq: u64,
    pub presented_seq: u64,
}

/// Input event codes (Linux evdev numbering, `linux/input-event-codes.h`) and limits.
pub mod input {
    pub const EV_SYN: u16 = 0x00;
    pub const EV_KEY: u16 = 0x01;
    pub const EV_REL: u16 = 0x02;
    pub const EV_ABS: u16 = 0x03;
    pub const EV_MSC: u16 = 0x04;
    pub const SYN_REPORT: u16 = 0;
    pub const SYN_DROPPED: u16 = 3;
    pub const REL_X: u16 = 0x00;
    pub const REL_Y: u16 = 0x01;
    pub const REL_HWHEEL: u16 = 0x06;
    pub const REL_WHEEL: u16 = 0x08;
    pub const ABS_X: u16 = 0x00;
    pub const ABS_Y: u16 = 0x01;
    pub const BTN_LEFT: u16 = 0x110;
    pub const BTN_RIGHT: u16 = 0x111;
    pub const BTN_MIDDLE: u16 = 0x112;
    /// `EV_KEY` values.
    pub const KEY_RELEASED: i32 = 0;
    pub const KEY_PRESSED: i32 = 1;
    pub const KEY_REPEAT: i32 = 2;
    pub const KEY_ESC: u16 = 1;
    pub const KEY_BACKSPACE: u16 = 14;
    pub const KEY_TAB: u16 = 15;
    pub const KEY_ENTER: u16 = 28;
    pub const KEY_LEFTCTRL: u16 = 29;
    pub const KEY_LEFTSHIFT: u16 = 42;
    pub const KEY_RIGHTSHIFT: u16 = 54;
    pub const KEY_LEFTALT: u16 = 56;
    pub const KEY_SPACE: u16 = 57;
    pub const KEY_CAPSLOCK: u16 = 58;
    pub const KEY_F1: u16 = 59;
    pub const KEY_F12: u16 = 88;
    pub const KEY_RIGHTCTRL: u16 = 97;
    pub const KEY_RIGHTALT: u16 = 100;
    pub const KEY_HOME: u16 = 102;
    pub const KEY_UP: u16 = 103;
    pub const KEY_PAGEUP: u16 = 104;
    pub const KEY_LEFT: u16 = 105;
    pub const KEY_RIGHT: u16 = 106;
    pub const KEY_END: u16 = 107;
    pub const KEY_DOWN: u16 = 108;
    pub const KEY_PAGEDOWN: u16 = 109;
    pub const KEY_DELETE: u16 = 111;
    pub const KEY_LEFTMETA: u16 = 125;
    /// `InputEvent::kind` / `InputDeviceInfo::kind`.
    pub const KIND_OTHER: u8 = 0;
    pub const KIND_KEYBOARD: u8 = 1;
    /// Absolute pointer (QEMU `virtio-tablet`); `ABS_X/Y` values are screen pixels.
    pub const KIND_TABLET: u8 = 2;
    /// Relative pointer.
    pub const KIND_MOUSE: u8 = 3;
    /// Events buffered per queue before new ones are dropped.
    pub const QUEUE_CAPACITY: usize = 1024;
    /// `INPUT_READ` `cap` limit.
    pub const READ_MAX: usize = 1024;
}

/// One input event (`INPUT_READ`), 24 bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputEvent {
    /// Monotonic time (ns) of the interrupt that delivered it.
    pub time_ns: u64,
    /// `InputDeviceInfo::id` of the source.
    pub device: u8,
    /// `input::KIND_*` of the source.
    pub kind: u8,
    pub ev_type: u16,
    pub code: u16,
    pub _reserved: u16,
    /// Value; for `EV_ABS` `ABS_X`/`ABS_Y` already scaled to screen pixels.
    pub value: i32,
    /// Value as the device reported it.
    pub raw: i32,
}

/// An absolute axis range (`InputDeviceInfo`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct AbsAxis {
    pub min: i32,
    pub max: i32,
    pub res: i32,
    /// 0: the device has no such axis.
    pub valid: u32,
}

/// `INPUT_DEVICES` record.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct InputDeviceInfo {
    pub id: u32,
    /// `input::KIND_*`.
    pub kind: u32,
    /// Number of `EV_KEY` codes the device can send.
    pub keys: u32,
    pub name_len: u32,
    pub abs_x: AbsAxis,
    pub abs_y: AbsAxis,
    pub bustype: u16,
    pub vendor: u16,
    pub product: u16,
    pub version: u16,
    pub name: [u8; 48],
}

impl InputDeviceInfo {
    pub const fn empty() -> Self {
        Self {
            id: 0,
            kind: 0,
            keys: 0,
            name_len: 0,
            abs_x: AbsAxis {
                min: 0,
                max: 0,
                res: 0,
                valid: 0,
            },
            abs_y: AbsAxis {
                min: 0,
                max: 0,
                res: 0,
                valid: 0,
            },
            bustype: 0,
            vendor: 0,
            product: 0,
            version: 0,
            name: [0; 48],
        }
    }

    pub fn name(&self) -> &str {
        let n = (self.name_len as usize).min(self.name.len());
        core::str::from_utf8(&self.name[..n]).unwrap_or("?")
    }
}

/// `INPUT_INFO`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct InputQueueInfo {
    /// Events waiting to be read.
    pub queued: u32,
    pub capacity: u32,
    /// Events this queue lost to overflow so far.
    pub dropped: u64,
    /// Input devices in the system.
    pub devices: u32,
    pub _reserved: u32,
}

const _: () = assert!(
    core::mem::size_of::<DisplayInfo>() == 72
        && core::mem::size_of::<InputEvent>() == 24
        && core::mem::size_of::<InputDeviceInfo>() == 104
        && core::mem::size_of::<InputQueueInfo>() == 24
);

/// Network constants (`SOCKET_*`, `NET_*` syscalls).
///
/// # Model
/// Up to `net::IFACES_MAX` Ethernet interfaces (e.g. virtio-net, USB CDC-ECM, Wi-Fi —
/// registered at boot or hot-plugged later) plus loopback (127.0.0.0/8 and every
/// configured interface's own address, which work even without a NIC). IPv4 only today:
/// every address crosses the ABI as a [`SockAddr`] with a `family` field and 16 address
/// bytes, so IPv6 needs no new calls. Configured by DHCP at boot unless the kernel command
/// line says `ip=ADDR/PREFIX,GATEWAY[,DNS]` (static on interface 0) or `net=off`. The
/// kernel does not resolve names: `vibe_rt::net` reads DNS servers from the interfaces and
/// resolves in userspace. `NET_INFO` and `NET_CONFIGURE` continue to target interface 0;
/// `NET_IFACES` lists every interface (`NetIfaceInfo`), and `NET_CONFIGURE_IFACE` targets
/// a specific interface id. `NET_CONFIGURE` / `NET_CONFIGURE_IFACE` need `MANAGE` or
/// `rights::NET_ADMIN` on a resource; whoever shows interfaces follows them with a net watch
/// (`sys::NET_WATCH`, signalled on link, address, configuration, metric, or hot-plug changes
/// on *any* interface, never for traffic) rather than polling.
///
/// Sockets are ordinary handles: wait on them with `OBJECT_WAIT_MANY` together with anything
/// else (see [`super::signals`]); every blocking call takes an absolute `deadline`
/// (`DEADLINE_INFINITE` = forever, `0` = never block: `SHOULD_WAIT`). Closing the last
/// handle closes the socket: a TCP connection still delivers what was queued and ends with
/// FIN (or RST if received data was left unread) in the background; nothing outlives that,
/// and a process dying is the same as closing all its handles.
///
/// Limits: `SOCKETS_MAX` sockets system-wide; per TCP connection `TCP_BUFFER` bytes of send
/// and of receive buffer (window scaling negotiated); `DGRAM_BUFFER` bytes of queued
/// datagrams per UDP/ping socket.
pub mod net {
    pub const FAMILY_IPV4: u16 = 4;
    /// Reserved for IPv6 (`SockAddr::addr` holds 16 bytes for it).
    pub const FAMILY_IPV6: u16 = 6;
    pub const KIND_STREAM: u32 = 1;
    pub const KIND_DGRAM: u32 = 2;
    pub const KIND_PING: u32 = 3;
    pub const SHUT_READ: u32 = 1;
    pub const SHUT_WRITE: u32 = 2;
    pub const SHUT_BOTH: u32 = 3;
    pub const BACKLOG_MAX: u32 = 128;
    pub const SOCKETS_MAX: usize = 1024;
    pub const TCP_BUFFER: usize = 64 * 1024;
    pub const DGRAM_BUFFER: usize = 64 * 1024;
    /// `DatagramInfo::flags`: the datagram was larger than the buffer.
    pub const DGRAM_TRUNCATED: u8 = 1;
    /// `SocketInfo::state` for TCP (RFC 9293 names); datagram sockets report 0.
    pub const TCP_CLOSED: u32 = 0;
    pub const TCP_LISTEN: u32 = 1;
    pub const TCP_SYN_SENT: u32 = 2;
    pub const TCP_SYN_RECEIVED: u32 = 3;
    pub const TCP_ESTABLISHED: u32 = 4;
    pub const TCP_FIN_WAIT1: u32 = 5;
    pub const TCP_FIN_WAIT2: u32 = 6;
    pub const TCP_CLOSE_WAIT: u32 = 7;
    pub const TCP_CLOSING: u32 = 8;
    pub const TCP_LAST_ACK: u32 = 9;
    pub const TCP_TIME_WAIT: u32 = 10;
    /// `NetInfo::flags`.
    pub const FLAG_PRESENT: u32 = 1 << 0;
    pub const FLAG_LINK_UP: u32 = 1 << 1;
    /// Configured by DHCP (else static or unconfigured).
    pub const FLAG_DHCP: u32 = 1 << 2;
    /// An address is configured.
    pub const FLAG_CONFIGURED: u32 = 1 << 3;
    /// Networking disabled on the command line (`net=off`).
    pub const FLAG_DISABLED: u32 = 1 << 4;
    /// `NetInfo::dhcp_state`.
    pub const DHCP_OFF: u32 = 0;
    pub const DHCP_SELECTING: u32 = 1;
    pub const DHCP_REQUESTING: u32 = 2;
    pub const DHCP_BOUND: u32 = 3;
    pub const DHCP_RENEWING: u32 = 4;
    pub const DHCP_REBINDING: u32 = 5;
    pub const DNS_MAX: usize = 3;
    /// Maximum network interfaces supported by the stack.
    pub const IFACES_MAX: usize = 4;
    /// Maximum UTF-8 bytes in `NetIfaceInfo::name`.
    pub const IFACE_NAME_MAX: usize = 16;
    /// `NetConfig::op`.
    pub const CONFIG_DHCP: u32 = 1;
    pub const CONFIG_STATIC: u32 = 2;
    pub const CONFIG_LINK_DOWN: u32 = 3;
    pub const CONFIG_LINK_UP: u32 = 4;
    /// Set the target interface's routing metric (value in `NetConfig::prefix`; lower wins).
    pub const CONFIG_METRIC: u32 = 5;
    /// `NetSocket::flags`: no handle refers to it any more (closing in the background).
    pub const SOCK_ORPHAN: u32 = 1 << 0;
    /// `NetSocket::flags`: established by a listener, not accepted yet.
    pub const SOCK_UNACCEPTED: u32 = 1 << 1;
}

/// A socket address (32 bytes). IPv4: `family = net::FAMILY_IPV4`, `addr[..4]` in network
/// byte order, the rest zero. For ping sockets `port` is the ICMP echo identifier.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SockAddr {
    pub family: u16,
    pub port: u16,
    /// IPv6 flow label (reserved, 0).
    pub flow: u32,
    pub addr: [u8; 16],
    /// IPv6 scope id (reserved, 0).
    pub scope: u32,
    pub _reserved: u32,
}

impl SockAddr {
    pub const fn v4(a: [u8; 4], port: u16) -> Self {
        Self {
            family: net::FAMILY_IPV4,
            port,
            flow: 0,
            addr: [a[0], a[1], a[2], a[3], 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            scope: 0,
            _reserved: 0,
        }
    }

    pub fn ipv4(&self) -> Option<[u8; 4]> {
        (self.family == net::FAMILY_IPV4)
            .then(|| [self.addr[0], self.addr[1], self.addr[2], self.addr[3]])
    }
}

/// `SOCKET_RECVFROM` result (40 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DatagramInfo {
    pub from: SockAddr,
    /// Full length of the datagram (more than returned if truncated).
    pub len: u32,
    /// IP TTL it arrived with.
    pub ttl: u8,
    /// `net::DGRAM_TRUNCATED`.
    pub flags: u8,
    pub _pad: [u8; 2],
}

/// `SOCKET_INFO` (120 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SocketInfo {
    /// `net::KIND_*`.
    pub kind: u32,
    /// `net::TCP_*` (0 for datagram sockets).
    pub state: u32,
    pub local: SockAddr,
    /// Family 0 if none.
    pub peer: SockAddr,
    /// Bytes (TCP) / bytes of datagrams queued to read; for a listener, connections ready.
    pub recv_queued: u32,
    /// TCP: bytes queued to send, unacknowledged ones included.
    pub send_queued: u32,
    /// Pending error (`err::*`, positive), 0 if none.
    pub error: u32,
    /// `DGRAM_TRUNCATED`-style flags (reserved, 0).
    pub flags: u32,
    /// TCP: segment size, congestion window (bytes), smoothed RTT and RTO (ns),
    /// retransmitted segments.
    pub mss: u32,
    pub cwnd: u32,
    pub srtt_ns: u64,
    pub rto_ns: u64,
    pub retransmits: u64,
}

/// `NET_INFO` (280 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NetInfo {
    /// `net::FLAG_*`.
    pub flags: u32,
    pub mtu: u32,
    /// MAC address in `mac[..6]`.
    pub mac: [u8; 8],
    pub addr: SockAddr,
    pub prefix: u32,
    /// `net::DHCP_*`.
    pub dhcp_state: u32,
    pub gateway: SockAddr,
    /// Unused entries have family 0.
    pub dns: [SockAddr; net::DNS_MAX],
    /// DHCP lease duration (s) and remaining time (ns); 0 without a lease.
    pub lease_secs: u32,
    pub sockets: u32,
    pub lease_remaining_ns: u64,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    /// Received frames dropped (malformed, not for us, queues full, fragments).
    pub rx_dropped: u64,
    /// Outgoing packets dropped (queues full, neighbour unresolved).
    pub tx_dropped: u64,
    pub tcp_connections: u32,
    /// Counts link and configuration changes (see `sys::NET_WATCH`).
    pub generation: u32,
    /// Bytes of socket buffers allocated.
    pub buffer_bytes: u64,
    pub tcp_retransmits: u64,
    /// Monotonic time (ns) the interface got its current address, 0 if none.
    pub configured_ns: u64,
}

/// `NET_SOCKETS` record (112 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NetSocket {
    /// Stack socket id (stable while it lives).
    pub id: u32,
    /// `net::KIND_*`.
    pub kind: u32,
    /// `net::TCP_*` (0 for datagram sockets).
    pub state: u32,
    /// `net::SOCK_*`.
    pub flags: u32,
    pub local: SockAddr,
    /// Family 0 if none.
    pub peer: SockAddr,
    pub recv_queued: u32,
    pub send_queued: u32,
    /// Socket buffer bytes allocated to it.
    pub buffer_bytes: u32,
    /// Process that created it (0: the kernel, or unknown).
    pub pid: u32,
    /// Time since it was created and until its next timer (0: none), ns.
    pub age_ns: u64,
    pub timer_ns: u64,
}

/// `NET_CONFIGURE` request (168 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NetConfig {
    /// `net::CONFIG_*`.
    pub op: u32,
    /// `CONFIG_STATIC`: prefix length of `addr`.
    pub prefix: u32,
    pub addr: SockAddr,
    /// Family 0: no gateway.
    pub gateway: SockAddr,
    /// Family 0: unused.
    pub dns: [SockAddr; net::DNS_MAX],
}

/// `NET_IFACES` record (288 bytes): per-interface state, routing metric, and counters.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct NetIfaceInfo {
    /// Stable interface slot index (`0..net::IFACES_MAX`).
    pub id: u32,
    /// `net::FLAG_*`.
    pub flags: u32,
    /// UTF-8 interface name in `name[..name_len]` (e.g. `"eth0"`, `"eth1"`, `"usb0"`).
    pub name: [u8; net::IFACE_NAME_MAX],
    pub name_len: u32,
    /// Routing metric (lower wins for default and tied routes).
    pub metric: u32,
    pub mtu: u32,
    /// `net::DHCP_*`.
    pub dhcp_state: u32,
    /// MAC address in `mac[..6]`.
    pub mac: [u8; 8],
    pub addr: SockAddr,
    pub prefix: u32,
    /// DHCP lease duration (s); 0 without a lease.
    pub lease_secs: u32,
    pub gateway: SockAddr,
    /// Unused entries have family 0.
    pub dns: [SockAddr; net::DNS_MAX],
    /// Remaining DHCP lease time (ns); 0 without a lease.
    pub lease_remaining_ns: u64,
    /// Monotonic time (ns) this interface got its current address, 0 if none.
    pub configured_ns: u64,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_dropped: u64,
    pub tx_dropped: u64,
    /// Network-wide change generation (see `sys::NET_WATCH`).
    pub generation: u32,
    pub _reserved: u32,
}

impl NetIfaceInfo {
    pub fn name(&self) -> &str {
        let n = (self.name_len as usize).min(self.name.len());
        core::str::from_utf8(&self.name[..n]).unwrap_or("?")
    }
}

const _: () = assert!(
    core::mem::size_of::<SockAddr>() == 32
        && core::mem::size_of::<DatagramInfo>() == 40
        && core::mem::size_of::<SocketInfo>() == 120
        && core::mem::size_of::<NetInfo>() == 280
        && core::mem::size_of::<NetConfig>() == 168
        && core::mem::size_of::<NetSocket>() == 112
        && core::mem::size_of::<NetIfaceInfo>() == 288
);

/// `OBJECT_INFO` / `SYS_INFO` topics.
pub mod info {
    /// Any handle -> `HandleInfo`.
    pub const HANDLE: u32 = 1;
    /// Process handle -> `ProcInfo`.
    pub const PROCESS: u32 = 2;
    /// Thread handle -> `ThreadInfo`.
    pub const THREAD: u32 = 3;
    /// VMO handle -> `VmoInfo`.
    pub const VMO: u32 = 4;
    /// File handle -> `FileInfo`.
    pub const FILE: u32 = 5;
    /// `SYS_INFO`: `SysInfo`.
    pub const SYSTEM: u32 = 16;
    /// `SYS_INFO`: array of `ProcInfo`.
    pub const PROCESSES: u32 = 17;
    /// `SYS_INFO`: array of `ThreadInfo`.
    pub const THREADS: u32 = 18;
    /// `SYS_INFO`: the kernel command line (UTF-8 bytes, no terminator). Copies up to `len`
    /// bytes and returns the full length.
    pub const CMDLINE: u32 = 19;
    /// `SYS_INFO`: `MemInfo` (physical memory and the kernel heap in detail).
    pub const MEMORY: u32 = 20;
    /// `SYS_INFO`: non-destructive kernel log snapshot (UTF-8, no terminator), oldest first,
    /// followed by loss counters. Copies up to `len` bytes; returns this snapshot's full size.
    /// Only enabled kernel log levels are retained; userspace console output is excluded.
    pub const KLOG: u32 = 21;
    /// Upper bound including the 64 KiB ring and its textual loss counters.
    pub const KLOG_MAX: usize = 64 * 1024 + 256;
    /// `SYS_INFO`: one native-endian `u64` of `cpu_features` bits; returns 8, or
    /// `BUFFER_TOO_SMALL` if `len < 8`. Features are available on every online CPU, including
    /// after migration, and never withdrawn. Unknown bits are reserved (currently zero).
    pub const CPU_FEATURES: u32 = 22;
    /// `SYS_INFO`: `IrqStats` (per-IRQ dispatch counts and optional driver names, plus per-CPU
    /// timer, IPI and WFI wake-up counters). Returns `size_of::<IrqStats>()`, or
    /// `BUFFER_TOO_SMALL` if `len < size_of::<IrqStats>()`.
    pub const IRQ_STATS: u32 = 23;
}

/// ARM instruction capabilities reported by `info::CPU_FEATURES`. These describe
/// instructions, not the availability of accelerated implementations in a library.
/// Userspace has NEON enabled and its SIMD state preserved across context switches.
pub mod cpu_features {
    /// FEAT_SHA256: SHA-256 compression instructions (ISAR0.SHA2 >= 1).
    pub const SHA2: u64 = 1 << 0;
    /// FEAT_AES: AES round instructions (ISAR0.AES >= 1).
    pub const AES: u64 = 1 << 1;
    /// FEAT_PMULL: 64-bit polynomial multiply (ISAR0.AES >= 2).
    pub const PMULL: u64 = 1 << 2;
    /// FEAT_SHA512: SHA-512 compression instructions (ISAR0.SHA2 >= 2).
    pub const SHA512: u64 = 1 << 3;
    /// FEAT_SHA1: SHA-1 compression instructions (ISAR0.SHA1 >= 1).
    pub const SHA1: u64 = 1 << 4;
    /// FEAT_CRC32: CRC32 instructions (ISAR0.CRC32 >= 1).
    pub const CRC32: u64 = 1 << 5;
}

/// Exit codes the kernel assigns.
pub const EXIT_KILLED: i64 = -9;
/// The process faulted (bad access, undefined instruction, ...).
pub const EXIT_FAULT: i64 = -11;
/// `vibe-rt`'s exit code after a panic.
pub const EXIT_PANIC: i64 = 101;

/// `THREAD_CREATE` / `SpawnArgs::cpu`: let the kernel pick.
pub const CPU_ANY: u32 = u32::MAX;

/// Kernel limits visible to userspace.
pub mod limits {
    pub const DEBUG_WRITE_MAX: usize = 4096;
    pub const WAIT_MANY_MAX: usize = 64;
    pub const MSG_BYTES_MAX: usize = 64 * 1024;
    pub const MSG_HANDLES_MAX: usize = 16;
    /// Messages queued per channel endpoint.
    pub const CHANNEL_QUEUE_MAX: usize = 64;
    /// Unread message bytes a process may have queued in all channels together.
    pub const CHANNEL_BYTES_PER_PROCESS: usize = 4 << 20;
    pub const HANDLES_PER_PROCESS: usize = 1024;
    pub const THREADS_PER_PROCESS: usize = 64;
    pub const PROCESSES_MAX: usize = 256;
    pub const MAPPINGS_PER_PROCESS: usize = 4096;
    pub const VMO_MAX: usize = 1 << 30;
    /// Longest path (bytes) accepted by path-taking calls.
    pub const PATH_MAX: usize = 4096;
    /// Longest file name (one path component, bytes of UTF-8).
    pub const NAME_MAX: usize = 255;
    pub const SERVICE_NAME_MAX: usize = 32;
    /// Largest record of the secret store (`SECRET_WRITE`).
    pub const SECRET_MAX: usize = 4096;
    /// Longest record name of the secret store.
    pub const SECRET_NAME_MAX: usize = 32;
    /// Longest snapshot name (bytes).
    pub const SNAP_NAME_MAX: usize = 32;
    /// Maximum number of named snapshots per volume.
    pub const SNAP_MAX: usize = 32;
    pub const ARGS_MAX: usize = 4096;
    /// Handles passed to `PROCESS_SPAWN`.
    pub const SPAWN_HANDLES_MAX: usize = 16;
    pub const PROCESS_NAME_MAX: usize = 32;
    /// Main thread stack (committed lazily).
    pub const MAIN_STACK_SIZE: usize = 1 << 20;
    /// Lowest address userspace can map (the first 2 MiB stay unmapped).
    pub const USER_MIN: usize = 0x20_0000;
    /// One past the highest user address.
    pub const USER_END: usize = 0x0000_8000_0000_0000;
}

/// One entry of `OBJECT_WAIT_MANY`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct WaitItem {
    pub handle: u32,
    /// Signals to wait for (any of).
    pub signals: u32,
    /// Out: signals asserted when the wait ended.
    pub observed: u32,
    pub _reserved: u32,
}

/// `CHANNEL_READ` result sizes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ReadResult {
    pub bytes: u32,
    pub handles: u32,
}

/// `PROCESS_SPAWN` arguments.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SpawnArgs {
    /// Absolute path of the ELF file.
    pub path: u64,
    pub path_len: u64,
    /// Argument blob: arguments separated by NUL bytes (argv[0] is the program name by
    /// convention). `<= limits::ARGS_MAX`.
    pub args: u64,
    pub args_len: u64,
    /// Handles moved into the child (they appear in its `StartupInfo` in this order).
    pub handles: u64,
    pub handle_count: u64,
    /// Process name (empty: last path component).
    pub name: u64,
    pub name_len: u64,
    /// CPU to pin the main thread to, or `CPU_ANY`.
    pub cpu: u32,
    /// Must be 0 (reserved).
    pub flags: u32,
}

/// The block a new process's main thread receives a pointer to in `x0`. Lives at the top of
/// its stack, together with the data it points to.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct StartupInfo {
    pub magic: u32,
    pub version: u32,
    pub pid: u64,
    /// NUL-separated argument blob.
    pub args: u64,
    pub args_len: u64,
    pub argc: u32,
    pub handle_count: u32,
    /// `[u32; handle_count]`: the handles passed by the parent, in order.
    pub handles: u64,
    /// Main thread stack range.
    pub stack_base: u64,
    pub stack_size: u64,
}

pub const STARTUP_MAGIC: u32 = 0x5649_4245; // "VIBE"
pub const STARTUP_VERSION: u32 = 1;

/// `info::HANDLE`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HandleInfo {
    /// Kernel object id (unique for the system's lifetime; equals pid/tid for processes and
    /// threads).
    pub koid: u64,
    pub obj_type: u32,
    pub rights: u32,
}

/// Process / thread states.
pub mod state {
    pub const RUNNING: u32 = 1;
    pub const BLOCKED: u32 = 2;
    pub const READY: u32 = 3;
    pub const EXITED: u32 = 4;
}

/// `info::PROCESS` / `info::PROCESSES`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ProcInfo {
    pub pid: u64,
    pub parent: u64,
    pub name: [u8; 32],
    pub state: u32,
    pub threads: u32,
    /// Valid once `state == EXITED`.
    pub exit_code: i64,
    /// CPU time of all threads, live and exited.
    pub cpu_ns: u64,
    /// Resident user memory (mapped pages), shared pages included in full.
    pub mem_bytes: u64,
    pub handles: u32,
    pub _reserved: u32,
    /// Monotonic time (ns since boot) the process was created.
    pub start_ns: u64,
    /// Part of `mem_bytes` mapped by this process only (anonymous memory).
    pub private_bytes: u64,
    /// Part of `mem_bytes` also mapped elsewhere (shared buffers) or not allocated for
    /// processes (files of the system image, the framebuffer).
    pub shared_bytes: u64,
    /// What the process accounts for: `private_bytes` plus its share of the shared anonymous
    /// pages (split evenly between their mappings). Summing it over processes does not count
    /// a page twice.
    pub pss_bytes: u64,
}

/// `info::THREAD` / `info::THREADS`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ThreadInfo {
    pub tid: u64,
    pub pid: u64,
    pub name: [u8; 32],
    pub state: u32,
    pub cpu: u32,
    pub cpu_ns: u64,
    pub exit_code: i64,
}

/// `info::SYSTEM`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SysInfo {
    pub total_ram: u64,
    /// Bytes applications can still get (free in the frame allocator). Free pages the kernel
    /// keeps in its arenas are not counted: see `MemInfo::arena_free`.
    pub free_ram: u64,
    pub uptime_ns: u64,
    pub cpu_count: u32,
    pub process_count: u32,
    pub thread_count: u32,
    pub _reserved: u32,
    /// Bytes held by the kernel heap (slab pages, page-sized objects, large allocations).
    /// `MemInfo::heap_in_use` is what is handed out of it.
    pub kernel_heap: u64,
    pub context_switches: u64,
    /// Per-CPU time spent idle.
    pub idle_ns: [u64; 8],
    /// Unread message bytes (plus per-message and per-handle charges) queued in all channels:
    /// the system-wide channel budget in use.
    pub channel_bytes: u64,
    /// Channel endpoints alive (including those parked in messages).
    pub channel_endpoints: u64,
    /// Per-CPU runnable threads, the running one included (scheduler run-queue length).
    pub run_queue: [u32; 8],
    /// Threads moved from one CPU to another by the scheduler, since boot (all CPUs).
    pub migrations: u64,
    /// Interrupts taken, and reschedule IPIs among them, since boot (all CPUs).
    pub irqs: u64,
    pub ipis: u64,
}

/// `info::MEMORY`: physical memory and the kernel's own use of it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct MemInfo {
    /// Bytes managed by the frame allocator (as `SysInfo::total_ram`).
    pub total_ram: u64,
    /// Free bytes in the frame allocator (as `SysInfo::free_ram`: what applications can get),
    /// and free bytes inside kernel arenas (usable by kernel allocations only). Free memory in
    /// all is their sum.
    pub free_ram: u64,
    pub arena_free: u64,
    /// Free blocks in the frame allocator per order (a block of order k is 4 KiB << k).
    pub free_blocks: [u32; 16],
    /// Kernel arenas (2 MiB each, where kernel pages are packed) and kernel pages outside
    /// arenas (taken when no 2 MiB block was free).
    pub arenas: u32,
    pub fallback_pages: u32,
    /// Kernel pages by use.
    pub slab_pages: u32,
    pub heap_pages: u32,
    pub page_table_pages: u32,
    pub stack_pages: u32,
    pub vmo_node_pages: u32,
    pub _reserved: u32,
    /// Kernel heap: bytes held (`SysInfo::kernel_heap`) and bytes handed out (small objects at
    /// their size class). The difference is cached and free space in slabs.
    pub heap_footprint: u64,
    pub heap_in_use: u64,
    /// Since boot: slabs created and released, arenas taken and returned, kernel pages taken
    /// outside arenas.
    pub slabs_made: u64,
    pub slabs_freed: u64,
    pub arenas_taken: u64,
    pub arenas_returned: u64,
    pub fallback_taken: u64,
}

/// Bounded array sizes for [`IrqStats`].
pub const IRQ_STATS_MAX: usize = 64;
pub const IRQ_NAME_MAX: usize = 16;
pub const IRQ_CPUS_MAX: usize = 8;

/// One interrupt line's counter entry inside [`IrqStats`] (32 bytes, no pointers).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IrqEntry {
    pub intid: u32,
    pub name_len: u32,
    pub count: u64,
    /// Optional driver name (UTF-8, zero-padded to `IRQ_NAME_MAX`).
    pub name: [u8; IRQ_NAME_MAX],
}

/// Per-CPU wake-up counters inside [`IrqStats`] (24 bytes, no pointers).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuWakeStats {
    pub timer_irqs: u64,
    pub ipis: u64,
    pub wfi_wakeups: u64,
}

/// `info::IRQ_STATS`: per-IRQ dispatch counts (top [`IRQ_STATS_MAX`]) and per-CPU timer,
/// IPI and WFI wake-up counters (2264 bytes, no pointers).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IrqStats {
    pub uptime_ns: u64,
    pub cpu_count: u32,
    /// Number of valid entries in `irqs` (`<= IRQ_STATS_MAX`).
    pub irq_count: u32,
    /// Active interrupt lines omitted beyond `IRQ_STATS_MAX`.
    pub overflow_irqs: u32,
    pub _reserved: u32,
    pub cpus: [CpuWakeStats; IRQ_CPUS_MAX],
    pub irqs: [IrqEntry; IRQ_STATS_MAX],
}

impl IrqStats {
    pub const fn zeroed() -> Self {
        Self {
            uptime_ns: 0,
            cpu_count: 0,
            irq_count: 0,
            overflow_irqs: 0,
            _reserved: 0,
            cpus: [CpuWakeStats {
                timer_irqs: 0,
                ipis: 0,
                wfi_wakeups: 0,
            }; IRQ_CPUS_MAX],
            irqs: [IrqEntry {
                intid: 0,
                name_len: 0,
                count: 0,
                name: [0; IRQ_NAME_MAX],
            }; IRQ_STATS_MAX],
        }
    }
}

impl Default for IrqStats {
    fn default() -> Self {
        Self::zeroed()
    }
}

const _: () = assert!(
    core::mem::size_of::<IrqEntry>() == 32
        && core::mem::size_of::<CpuWakeStats>() == 24
        && core::mem::size_of::<IrqStats>() == 2264
);

/// `info::VMO`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct VmoInfo {
    pub size: u64,
    pub committed: u64,
    /// 1 = anonymous, 2 = physical (zero-copy).
    pub kind: u32,
    pub _reserved: u32,
}

/// `info::FILE`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FileInfo {
    pub size: u64,
    pub kind: u32,
    pub _reserved: u32,
}

/// `FILE_READDIR` record (280 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct DirEntry {
    /// File size in bytes; number of entries for a directory.
    pub size: u64,
    /// Last modification time (ns since the Unix epoch; 0 = unknown).
    pub mtime: u64,
    /// `fs::KIND_*`.
    pub kind: u32,
    pub name_len: u32,
    /// UTF-8 name, `name_len <= limits::NAME_MAX` bytes, NUL padded.
    pub name: [u8; limits::NAME_MAX + 1],
}

impl DirEntry {
    pub const fn empty() -> Self {
        Self {
            size: 0,
            mtime: 0,
            kind: 0,
            name_len: 0,
            name: [0; limits::NAME_MAX + 1],
        }
    }
    pub fn name(&self) -> &[u8] {
        &self.name[..(self.name_len as usize).min(limits::NAME_MAX)]
    }
}

/// `FS_STAT` / `FILE_STAT` (64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stat {
    /// Inode number, unique within its filesystem (system image: entry index).
    pub ino: u64,
    /// Bytes; number of entries for a directory.
    pub size: u64,
    /// Bytes of disk space allocated (sparse and small inline files use less than `size`).
    pub alloc_bytes: u64,
    /// Creation / last modification time, ns since the Unix epoch (0 = unknown, e.g. the
    /// system image).
    pub crtime: u64,
    pub mtime: u64,
    /// `fs::KIND_*`.
    pub kind: u32,
    /// Permission bits (informational: `0o644` files, `0o755` directories).
    pub mode: u32,
    /// Names pointing to it (0 once unlinked while open).
    pub nlink: u32,
    /// `fs::FLAG_*`.
    pub flags: u32,
    /// Id of the mounted filesystem (equal ids = same filesystem; `FS_RENAME` works).
    pub fs_id: u64,
}

/// `FS_STATFS` (72 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StatFs {
    pub block_size: u32,
    /// `fs::FLAG_*`.
    pub flags: u32,
    pub total_blocks: u64,
    pub free_blocks: u64,
    /// Blocks available for new data (free minus a small reserve kept for deletions).
    pub avail_blocks: u64,
    pub fs_id: u64,
    /// Filesystem type and device, UTF-8, NUL padded (e.g. `vibefs vda`).
    pub name: [u8; 32],
}

/// `FS_SNAP_LIST` record (64 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapInfo {
    pub seq: u64,
    pub created: u64,
    /// Reserved in the userspace listing; always zero.
    pub nodes: u64,
    pub name_len: u32,
    pub _pad: u32,
    pub name: [u8; limits::SNAP_NAME_MAX],
}

impl SnapInfo {
    pub const fn empty() -> Self {
        Self {
            seq: 0,
            created: 0,
            nodes: 0,
            name_len: 0,
            _pad: 0,
            name: [0; limits::SNAP_NAME_MAX],
        }
    }

    pub fn name(&self) -> &[u8] {
        &self.name[..(self.name_len as usize).min(limits::SNAP_NAME_MAX)]
    }
}

const _: () = assert!(
    core::mem::size_of::<DirEntry>() == 280
        && core::mem::size_of::<Stat>() == 64
        && core::mem::size_of::<StatFs>() == 72
        && core::mem::size_of::<SnapInfo>() == 64
);

/// The system image ("vibe image"): a read-only archive loaded with QEMU `-initrd`, packed by
/// `xtask` and mounted at `/` by the kernel.
///
/// ```text
/// offset 0      Header (one page reserved)
/// header.entries_off   [Entry; entry_count]
/// header.names_off     path bytes (UTF-8, no leading '/', '/'-separated, e.g. "bin/init")
/// entry.data_off       file data, every file starting on a 4 KiB boundary (zero padded)
/// ```
/// Directories are implicit (every path prefix). All integers little-endian. Page-aligned file
/// data lets the kernel hand a file out as a VMO of the image's own physical pages (zero-copy).
pub mod image {
    pub const MAGIC: [u8; 8] = *b"VIBEIMG1";
    pub const VERSION: u32 = 1;
    pub const ALIGN: u64 = 4096;

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Header {
        pub magic: [u8; 8],
        pub version: u32,
        pub entry_count: u32,
        pub total_size: u64,
        pub entries_off: u64,
        pub names_off: u64,
        pub names_len: u64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Debug, Default)]
    pub struct Entry {
        pub name_off: u32,
        pub name_len: u32,
        pub data_off: u64,
        pub size: u64,
        pub _reserved: u64,
    }

    pub const HEADER_SIZE: usize = core::mem::size_of::<Header>();
    pub const ENTRY_SIZE: usize = core::mem::size_of::<Entry>();
    const _: () = assert!(HEADER_SIZE == 48 && ENTRY_SIZE == 32);
}
