//! Tests for named copy-on-write snapshots in vibe-fs.

mod common;
use common::*;

use vibe_fs::*;

fn read_all(fs: &mut Fs<MemDevice>, path: &str) -> Vec<u8> {
    let ino = fs.resolve(path).unwrap();
    let size = fs.stat(ino).unwrap().size as usize;
    let mut out = vec![0u8; size];
    assert_eq!(fs.read_at(ino, 0, &mut out).unwrap(), size);
    out
}

fn unlink_path(fs: &mut Fs<MemDevice>, path: &str) {
    let (d, n) = fs.resolve_parent(path).unwrap();
    fs.unlink(d, n).unwrap();
}

#[test]
fn snapshot_create_modify_delete_restore_roundtrip() {
    let mut fs = new_fs(8 * MIB);
    fs.write_file("/inline.txt", b"small inline payload").unwrap();
    fs.mkdir(ROOT_INO, "dir").unwrap();
    let big_data: Vec<u8> = (0..100_000).map(|i| (i * 17 + 3) as u8).collect();
    fs.write_file("/dir/big.bin", &big_data).unwrap();
    let sparse = fs.write_file("/sparse.bin", b"head").unwrap();
    fs.truncate(sparse, 32 * 1024).unwrap();
    fs.write_at(sparse, 16 * 1024, b"middle").unwrap();
    fs.write_file("/to_delete.txt", b"delete me").unwrap();

    let info = fs.snapshot_create("base").unwrap();
    assert_eq!(info.name(), "base");
    assert_fsck(&mut fs, "after create");

    // Modify, rename, delete, and add new files after snapshot.
    fs.write_file("/inline.txt", b"mutated inline").unwrap();
    let big_ino = fs.resolve("/dir/big.bin").unwrap();
    fs.write_at(big_ino, 8192, &[0xff; 16384]).unwrap();
    unlink_path(&mut fs, "/to_delete.txt");
    unlink_path(&mut fs, "/sparse.bin");
    fs.mkdir(ROOT_INO, "new_dir").unwrap();
    fs.write_file("/new_dir/extra.txt", b"post snapshot").unwrap();
    fs.sync().unwrap();
    assert_fsck(&mut fs, "after mutations");

    // Restore and check everything matches the snapshot.
    fs.snapshot_restore("base").unwrap();
    assert_fsck(&mut fs, "after restore");

    assert_eq!(read_all(&mut fs, "/inline.txt"), b"small inline payload");
    assert_eq!(read_all(&mut fs, "/dir/big.bin"), big_data);
    let mut sparse_want = vec![0u8; 32 * 1024];
    sparse_want[..4].copy_from_slice(b"head");
    sparse_want[16 * 1024..16 * 1024 + 6].copy_from_slice(b"middle");
    assert_eq!(read_all(&mut fs, "/sparse.bin"), sparse_want);
    assert_eq!(read_all(&mut fs, "/to_delete.txt"), b"delete me");
    assert_eq!(fs.resolve("/new_dir/extra.txt"), Err(Error::NotFound));
    assert_eq!(fs.resolve("/new_dir"), Err(Error::NotFound));
}

#[test]
fn snapshot_multiple_branching_and_remount() {
    let mut fs = new_fs(8 * MIB);
    fs.write_file("/state.txt", b"v1").unwrap();
    fs.write_file("/v1_only.txt", b"only in v1").unwrap();
    fs.snapshot_create("s1").unwrap();

    fs.write_file("/state.txt", b"v2").unwrap();
    unlink_path(&mut fs, "/v1_only.txt");
    fs.write_file("/v2_only.txt", &vec![0x5a; 32 * 1024]).unwrap();
    fs.snapshot_create("s2").unwrap();

    fs = remount(fs);
    assert_fsck(&mut fs, "after remount");
    let list = fs.snapshot_list();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].name(), "s1");
    assert_eq!(list[1].name(), "s2");

    // Restore s1, diverge with s3, then switch between s1, s2, s3 across remounts.
    fs.snapshot_restore("s1").unwrap();
    assert_eq!(read_all(&mut fs, "/state.txt"), b"v1");
    assert_eq!(read_all(&mut fs, "/v1_only.txt"), b"only in v1");
    assert_eq!(fs.resolve("/v2_only.txt"), Err(Error::NotFound));

    fs.write_file("/state.txt", b"v3-branch").unwrap();
    fs.snapshot_create("s3").unwrap();
    assert_fsck(&mut fs, "after s3");

    fs = remount(fs);
    fs.snapshot_restore("s2").unwrap();
    assert_eq!(read_all(&mut fs, "/state.txt"), b"v2");
    assert_eq!(read_all(&mut fs, "/v2_only.txt"), vec![0x5a; 32 * 1024]);
    assert_eq!(fs.resolve("/v1_only.txt"), Err(Error::NotFound));

    fs.snapshot_restore("s3").unwrap();
    assert_eq!(read_all(&mut fs, "/state.txt"), b"v3-branch");
    assert_fsck(&mut fs, "after switching to s3");
}

#[test]
fn snapshot_space_reclamation() {
    let mut fs = new_fs(8 * MIB);
    fs.sync().unwrap();
    let baseline_free = fs.statfs().free_blocks;

    let payload = vec![0x42u8; 1 << 20]; // 256 blocks
    fs.write_file("/big", &payload).unwrap();
    fs.snapshot_create("s1").unwrap();
    let pinned_free = fs.statfs().free_blocks;
    assert!(pinned_free + 256 <= baseline_free);

    // Deleting /big while s1 exists keeps its blocks pinned.
    unlink_path(&mut fs, "/big");
    fs.sync().unwrap();
    assert!(fs.statfs().free_blocks <= pinned_free + 8);
    assert_fsck(&mut fs, "big unlinked while pinned");

    // Restoring recovers /big cleanly.
    fs.snapshot_restore("s1").unwrap();
    assert_eq!(read_all(&mut fs, "/big"), payload);
    assert_fsck(&mut fs, "restored big");

    // Removing /big and deleting s1 reclaims all blocks.
    unlink_path(&mut fs, "/big");
    fs.snapshot_delete("s1").unwrap();
    fs.sync().unwrap();
    assert_fsck(&mut fs, "after snapshot delete");
    let final_free = fs.statfs().free_blocks;
    assert!(
        final_free + 2 >= baseline_free,
        "space leaked: baseline {baseline_free}, final {final_free}"
    );
    assert!(fs.snapshot_list().is_empty());
}

#[test]
fn snapshot_crash_consistency() {
    let mut fs = new_fs(8 * MIB);
    fs.write_file("/a", b"initial").unwrap();
    fs.snapshot_create("s1").unwrap();

    // Uncommitted write lost on crash; snapshot and committed state remain clean.
    fs.write_file("/a", b"uncommitted").unwrap();
    fs.write_file("/ghost", b"lost").unwrap();
    let mut fs = crash_remount(fs);
    assert_fsck(&mut fs, "crash after snapshot");
    assert_eq!(read_all(&mut fs, "/a"), b"initial");
    assert_eq!(fs.resolve("/ghost"), Err(Error::NotFound));
    assert_eq!(fs.snapshot_list().len(), 1);

    // Crash after committed modification then restore.
    fs.write_file("/a", b"committed-v2").unwrap();
    fs.sync().unwrap();
    let mut fs = crash_remount(fs);
    assert_eq!(read_all(&mut fs, "/a"), b"committed-v2");
    fs.snapshot_restore("s1").unwrap();
    assert_eq!(read_all(&mut fs, "/a"), b"initial");
    assert_fsck(&mut fs, "restore after crash");
}

#[test]
fn snapshot_errors_and_limits() {
    let mut fs = new_fs(8 * MIB);
    for bad in ["", ".", "..", "a/b", "bad space", "bad\0"] {
        assert_eq!(fs.snapshot_create(bad), Err(Error::InvalidName));
        assert_eq!(fs.snapshot_restore(bad), Err(Error::InvalidName));
        assert_eq!(fs.snapshot_delete(bad), Err(Error::InvalidName));
    }
    let too_long = "a".repeat(SNAP_NAME_MAX + 1);
    assert_eq!(fs.snapshot_create(&too_long), Err(Error::NameTooLong));

    assert_eq!(fs.snapshot_restore("missing"), Err(Error::NotFound));
    assert_eq!(fs.snapshot_delete("missing"), Err(Error::NotFound));

    for i in 0..MAX_SNAPSHOTS {
        fs.write_file("/tick", format!("tick-{i}").as_bytes()).unwrap();
        fs.snapshot_create(&format!("snap_{i:02}")).unwrap();
    }
    assert_eq!(fs.snapshot_create("snap_00"), Err(Error::Exists));
    assert_eq!(fs.snapshot_create("overflow"), Err(Error::NoSpace));
    assert_eq!(fs.snapshot_list().len(), MAX_SNAPSHOTS);
    assert_fsck(&mut fs, "32 snapshots");

    // Read-only mount rejects mutating snapshot operations.
    let dev = fs.unmount().unwrap();
    let mut ro_fs = Fs::mount(dev, MountOptions { read_only: true, ..Default::default() }).unwrap();
    assert_eq!(ro_fs.snapshot_list().len(), MAX_SNAPSHOTS);
    assert_eq!(ro_fs.snapshot_create("ro"), Err(Error::ReadOnly));
    assert_eq!(ro_fs.snapshot_restore("snap_00"), Err(Error::ReadOnly));
    assert_eq!(ro_fs.snapshot_delete("snap_00"), Err(Error::ReadOnly));
}

#[test]
fn snapshot_restore_with_orphans() {
    let mut fs = new_fs(8 * MIB);
    let ino = fs.write_file("/open_victim", &vec![0x99; 32 * 1024]).unwrap();
    fs.open(ino).unwrap();
    unlink_path(&mut fs, "/open_victim");
    // Snapshot captures the unlinked-but-open orphan.
    fs.snapshot_create("with_orphan").unwrap();
    fs.close(ino).unwrap();
    fs.write_file("/after", b"new").unwrap();
    fs.sync().unwrap();

    // Restoring cleans up the non-open orphan recorded in the snapshot cleanly.
    fs.snapshot_restore("with_orphan").unwrap();
    assert_eq!(fs.resolve("/after"), Err(Error::NotFound));
    assert_fsck(&mut fs, "restore with reclaimed orphan");
}
