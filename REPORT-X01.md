# Report X-01: Named Copy-on-Write Snapshots for `/data` (`vibe-fs`)

## Files Changed and Created
Worktree: `G:\Dev\Projects\vibeOS\wt\x01-snapshots` (detached HEAD `e124a1e` from `dev/overnight`, no commits/branches/stash).

### Modified
- `libs/fs/src/lib.rs`: Exported `SNAP_NAME_MAX` (32), `MAX_SNAPSHOTS` (32), and `SnapshotInfo`; added `mod snap;`.
- `libs/fs/src/layout.rs`: Added `RO_COMPAT_SNAPSHOTS` (`1 << 0`), `SnapEntry` (72 bytes), `valid_snap_name_bytes`, and encoded/decoded/validated up to 32 snapshot entries in the 4 KiB superblock (`SNAP_TABLE_OFF = 128`, covered by the superblock CRC-32C).
- `libs/fs/src/space.rs`: Added `Space::words()` for O(bitmap) pinning updates on snapshot creation.
- `libs/fs/src/fs.rs`: Added `snaps` and `snap_pinned` bitset to `Fs<D>`, validated snapshot trees at `Fs::mount()`, encoded `RO_COMPAT_SNAPSHOTS` only while snapshots exist, and updated `Fs::free_blocks()` so CoW updates/deletes never defer-free blocks pinned by any snapshot.
- `libs/fs/src/fsck.rs`: Validated all snapshot trees (no intra-tree duplicates, valid nodes/extents/node counts, `s.seq <= self.seq`), verified `snap_pinned` matches the union of snapshot blocks, and accounted for snapshot-pinned blocks in the volume space check.
- `libs/abi/src/lib.rs`: Added `FS_SNAP_CREATE` (86), `FS_SNAP_LIST` (87), `FS_SNAP_RESTORE` (88), `FS_SNAP_DELETE` (89), updated `FS_LAST` to 91, added `limits::SNAP_NAME_MAX`, `limits::SNAP_MAX`, `fs::valid_snap_name`, and `#[repr(C)] SnapInfo` (64 bytes, size-asserted).
- `kernel/src/fs/mod.rs`: Added default `snap_create` / `snap_list` / `snap_restore` / `snap_delete` methods (`Error::UNSUPPORTED`) on `trait FileSystem` and `fs::data_volume()` targeting `/data`.
- `kernel/src/fs/disk.rs`: Implemented `snap_*` methods on `DiskFs` (`self.op_mut` / `self.op`, clearing `self.due` after synchronous commit).
- `kernel/src/syscall/mod.rs` & `kernel/src/syscall/fs.rs`: Registered syscall names and handlers for `FS_SNAP_*` (`Pod` for `SnapInfo`, pointer/range/name validation).
- `libs/rt/src/sys.rs` & `libs/rt/src/fs.rs`: Added raw syscall wrappers and high-level `snap_create`, `snap_list`, `snap_restore`, `snap_delete` APIs (re-exporting `SnapInfo`).
- `user/tests/src/t_data.rs`: Added `data::snapshots` (exercises `/bin/snap create/list/restore/delete` on `/data`) and hostile syscall checks for `FS_SNAP_*`.
- `Cargo.lock`: Automatically updated by Cargo with the new `snap` workspace member package entry.

### Created
- `libs/fs/src/snap.rs`: Pure `vibe-fs` snapshot operations (`snapshot_create`, `snapshot_list`, `snapshot_restore`, `snapshot_delete`) and iterative `walk_tree_refs` validator.
- `libs/fs/tests/snapshots.rs`: 6 host unit/integration tests covering create/modify/delete/restore, branching + remount persistence, space reclamation, crash consistency, name/limit/RO errors, and orphan cleanup on restore.
- `user/snap/Cargo.toml` & `user/snap/src/main.rs`: Minimal `/bin/snap` CLI (`create`, `list`/`ls`, `restore`, `delete`/`rm`, `--help`).
- `REPORT-X01.md`: This report.

---

## What and Why
1. **Superblock Snapshot Table (`RO_COMPAT_SNAPSHOTS`)**:
   - `vibe-fs` already keeps committed metadata and data blocks immutable via copy-on-write until a transaction commits and releases `space.pending`. Storing up to `MAX_SNAPSHOTS = 32` `(name, root, root_level, nodes, seq, created)` entries directly in the unused tail of the 4 KiB superblock keeps snapshot metadata atomic with every superblock commit, without adding new disk structures or breaking the CoW B+tree invariants.
   - `RO_COMPAT_SNAPSHOTS` is set only when `!snaps.is_empty()` so volumes with no snapshots remain readable/writable (`ro_compat = 0`) by older readers, while volumes holding snapshots force older readers to mount read-only so pinned blocks cannot be freed by mistake.
2. **CoW Block Pinning & Coherent Restore**:
   - `snap_pinned` tracks the union of all blocks referenced by existing snapshots. `Fs::free_blocks()` skips pinned blocks when queuing deferred frees, preserving every snapshot intact across arbitrary writes, truncates, renames, and unlinks on the live tree.
   - `snapshot_create` syncs first so `space.pending` is empty, snapshots the durable committed `(root, root_level, nodes, seq)`, ORs the used data-region bitmap into `snap_pinned`, and commits atomically.
   - `snapshot_restore` syncs, switches `(root, root_level, nodes)` back to the chosen snapshot's committed tree, clears the block cache, keeps `next_ino` strictly monotonic (inodes are never reused), queues all used blocks outside `snap_pinned` for deferred free, commits atomically, and reclaims any non-open orphans inside the restored tree.
   - `snapshot_delete` recomputes the pinned set of remaining snapshots plus `live_refs`, removes the snapshot entry, queues unreferenced blocks for deferred free, and commits atomically.

---

## Verification
All checks ran inside WSL in `/mnt/g/Dev/Projects/vibeOS/wt/x01-snapshots`:

1. **`vibe-fs` host test suite (`cargo test -p vibe-fs`)**:
   - Existing suites (`crc`: 1/1, `corrupt`: 5/5, `crash`: 1/1 + 1 ignored, `functional`: 24/24, `model`: 2/2 + 2 ignored, `noalloc`: 1/1) passed.
   - Snapshot suite (`cargo test -p vibe-fs --test snapshots`): **6/6 passed** (`snapshot_create_modify_delete_restore_roundtrip`, `snapshot_multiple_branching_and_remount`, `snapshot_space_reclamation`, `snapshot_crash_consistency`, `snapshot_errors_and_limits`, `snapshot_restore_with_orphans`).
   - (`libs/fs` was not modified after these runs.)
2. **`cargo clippy`**:
   - `cargo clippy -p vibe-fs --all-targets`: 0 warnings.
   - `cargo clippy -p vibe-abi`: 0 warnings.
   - `cargo clippy -p vibe-rt --target aarch64-unknown-none`: 0 warnings.
   - `cargo clippy -p snap --target aarch64-unknown-none`: 0 warnings.
   - `cargo clippy -p vibe-kernel --target aarch64-unknown-none-softfloat` (and `--features selftest`): 0 warnings in any touched kernel files (`kernel/src/fs/*`, `kernel/src/syscall/*`); only pre-existing warnings in untouched files (`fbcon.rs`, `dwc2.rs`, `pmgr.rs`, `sn2400.rs`).
   - `cargo clippy -p tests --target aarch64-unknown-none -- -D warnings`: 0 warnings/errors (after final `t_data.rs` edit).
3. **Full QEMU TCG test suite (`cargo xtask test --tcg --timeout 900`, after final edit)**:
   - Exited 0 (`xtask: tests PASSED in 371.03s`).
   - `VIBEOS-KTEST: PASS (177/177) in 28386 ms`
   - `VIBEOS-UTEST: PASS (293/293) in 342071 ms` (including `utest data::hostile ... ok` and `utest data::snapshots ... ok`, which invokes `/bin/snap create`, `/bin/snap list`, mutates/deletes/adds files, runs `/bin/snap restore`, verifies original contents and removal of post-snapshot files, and runs `/bin/snap delete`).

---

## Open Risks
- **Open file handles across `restore`**: Restoring changes only the filesystem state (`root`), not running process state. Open handles pointing to inodes created only after the snapshot will fail with `NOT_FOUND` on subsequent operations; open handles to files that existed in the snapshot remain open on their inode number (`Fs::close` handles both safely).
- **Space / lock cost**: Up to 32 snapshots fit in the fixed superblock table. `snapshot_delete` walks remaining snapshot trees and the live tree synchronously under the `DiskFs` lock, so deleting a snapshot on a volume with very large metadata trees holds the volume lock proportional to tree size.
- **Volume-wide scope (includes `/data/.secrets`)**: Snapshots capture the entire `/data` volume (`ROOT_INO`), so restoring `/data` also rolls back `/data/.secrets` (and requires no special capability in `/bin/snap` beyond `FS_SNAP_*` syscalls; if secret-store isolation across snapshots is desired later, `FS_SNAP_*` can be gated behind a `Resource` right).
- **No `fstest` / `--release` / HVF run executed**: Verification used `vibe-fs` host tests (`debug` profile) and `cargo xtask test --tcg --timeout 900`; `cargo xtask fstest` and `--release` / HVF were not run separately.
