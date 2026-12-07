# REPORT-DMESG

## Goal
Make the retained kernel log (`klog`) retrievable off-device without typing on the phone screen:
1. Ensure `dmesg > /data/dmesg.log` (without `-w`) works reliably in `/bin/sh`.
2. Add bootarg `klogdump=1` to write the bounded `klog` ring to `/data/dmesg.log` on boot and every 10 s in thread context (never blocking in IRQ context), so host tools can pull `/data/dmesg.log` over NBD or SSH.

## Files Changed
- `kernel/src/console/mod.rs`
  - Added lock-free monotonic counter `KLOG_SEQ: AtomicU64`, incremented inside `retain_log` in both the `KLOG.try_lock()` and contended branches (safe in IRQ context).
  - Added `pub fn klog_seq() -> u64` and `pub fn klog_snapshot_with_seq() -> (Vec<u8>, u64)`, and implemented `klog_snapshot()` on top of `klog_snapshot_with_seq()`.
  - Extended `klog_retains_without_uart_and_counts_contention` to verify `klog_seq()` and `klog_snapshot_with_seq()`.
- `kernel/src/fs/mod.rs`
  - Added `pub mod klogdump;` and `pub fn data_volume() -> Option<Arc<dyn FileSystem>>` to resolve the filesystem mounted at `/data`.
- `kernel/src/fs/klogdump.rs` (new)
  - Reads `bootargs::value("klogdump")` (`== Some("1")`) in `pub fn init()` after `/data` mounts.
  - Emits one startup line (`klogdump: writing kernel log to /data/dmesg.log every 10 s`), writes an immediate initial snapshot in `init_thread_main`, and spawns kernel thread `klog-dump` sleeping for 10 s (`sched::sleep`) between checks.
  - Skips allocating/writing/syncing when `klog_seq()` is unchanged and `/data/dmesg.log` still exists; uses atomic temp-file write (`.dmesg.log.tmp`) + `rename` + `fs.sync()` when updating `/data/dmesg.log`; suppresses success logs so periodic writes do not self-trigger; rate-limits failure warnings (`warn_once`).
  - Bounded to the 64 KiB `klog` ring + summary line (`klog_snapshot_with_seq`).
  - Added kernel unit test `fs::klogdump::klogdump_bootarg_parsing`.
- `kernel/src/init.rs`
  - Wired `crate::fs::klogdump::init();` in `init_thread_main()` right after `LATE_INIT` and `init: boot complete` so both early and late-init boot lines are in `/data/dmesg.log` before userspace starts.
- `user/sh/src/builtins.rs`
  - Updated the `"dmesg"` builtin to explicitly check `self.write_out(&bytes[..n])` and flush immediately (`self.flush_out()`), setting `self.failed = true` and printing errors via `crate::files::msg(e)` on I/O or `sys_info` failures while keeping `usage: dmesg` non-zero rejection for unsupported arguments (e.g. `dmesg -w`).
- `user/tests/src/t_shell.rs`
  - Added `shell::dmesg_redirect` testing `dmesg > /data/dmesg.log`, overwrite semantics, `dmesg -w` rejection, and `dmesg | cat > ...` pipeline redirection, bounded to `KLOG_MAX`.
- `user/tests/src/t_persist.rs`
  - Added `manual::klogdump_verify` verifying initial `/data/dmesg.log` presence + boot lines (`vibeOS:`, `init: boot complete`, `[klog] overwritten_lines=`), deleting `/data/dmesg.log`, and verifying recreation within 20 s by the 10 s `klog-dump` worker thread.
- `xtask/src/fstest.rs`
  - Added `--only klogdump` scenario booting QEMU with `utest=manual::klogdump_verify klogdump=1 data=vda` on a 32 MiB blank image, checking `KLOGDUMP-OK`, running host `vibe_fs` `fsck`, and reading `/dmesg.log` directly from the disk image on the host.

## What Was Verified (`Medido`)
All commands were run inside `/mnt/g/Dev/Projects/vibeOS/wt/dmesg-dump` via WSL after the corresponding edits:

1. **Clippy** (run after final code edit to each crate):
   - `cargo clippy -p vibe-kernel --target aarch64-unknown-none-softfloat --features selftest`: exit `0`; 8 pre-existing warnings in untouched files (`kernel/src/console/fbcon.rs`, `kernel/src/drivers/apple/dwc2.rs`, `pmgr.rs`, `sn2400.rs`), **0 warnings** in touched files (`console/mod.rs`, `fs/mod.rs`, `fs/klogdump.rs`, `init.rs`).
   - `cargo clippy -p sh --target aarch64-unknown-none -- -D warnings`: exit `0`, 0 warnings.
   - `cargo clippy -p tests --target aarch64-unknown-none -- -D warnings`: exit `0`, 0 warnings.
   - `cargo clippy -p xtask -- -D warnings`: exit `0`, 0 warnings.
2. **QEMU `klogdump=1` end-to-end test**:
   - `cargo xtask fstest --only klogdump --tcg`: exit `0` (`xtask: fstest PASSED in 10.8s`), `klogdump verified (1962 bytes on disk, host fsck: 1 files, 1 dirs, 0 orphans, 6/8192 blocks used)`.
3. **Full QEMU test suite**:
   - `cargo xtask test --tcg --timeout 900`: exit `0` (`xtask: tests PASSED in 435.22s`).
   - Includes `VIBEOS-KTEST: PASS (186/186) in 35446 ms` (with `console::klog_retains_without_uart_and_counts_contention` and `fs::klogdump::klogdump_bootarg_parsing` passing; 2 unrelated SMP/PAN skipped tests noted by runner on 1-CPU TCG) and `VIBEOS-UTEST: PASS (293/293) in 399141 ms` (including `utest shell::dmesg_redirect ... ok`), plus clean `consolecheck` and `TLS front`.
4. **Git hygiene**:
   - `git status -s`: only the 8 intended files in `wt/dmesg-dump` (`M` on 7 files, `?? kernel/src/fs/klogdump.rs`, plus this report). No commits, no branches created, no stash, no touches outside `wt/dmesg-dump`.

## Open Risks / Notes
- `klog` itself is a fixed 64 KiB physical-line ring buffer: if more than 64 KiB of kernel logs are emitted between boot and reading `/data/dmesg.log` (as observed at ~63 s of full test-suite execution), older lines such as the early boot banner are evicted and `[klog] overwritten_lines=N` increments accordingly.
- Each 10 s dump performs `fs.sync()` on `/data` when `KLOG_SEQ` changed since the previous dump; if a persistent noisy kernel warning logs continuously, `/data` will commit every 10 s (if nothing logs, the fast path skips allocation, write, and `fs.sync()`).
- Because `dmesg` runs inside `/bin/sh` as a builtin (not a standalone `/bin/dmesg` ELF), invoking `/bin/dmesg` via raw `exec` without a shell still relies on `SYS_INFO(KLOG)` or `sh -c dmesg`.
- Host read of `dmesg.log` over SSH/NBD is ready via `/data/dmesg.log` on disk, verified here directly via `vibe_fs::host::open_image` + `fsck`; live device testing on iPhone 6 hardware and `fstest` without `--only` were not run in this session (`Pendiente`).
