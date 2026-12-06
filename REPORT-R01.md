# REPORT R-01 — NBD client: `/data` on the PC over the network link

**Status: done and verified.** `/data` can live on an NBD export at the far end of the kernel's
TCP stack. Both suites pass in debug and in release (166/166 kernel tests, 292/292 user tests),
and the client works against a real server: with qemu-nbd 10.2.1 the guest formatted a blank
export over the network, mounted it at `/data`, wrote files from its shell, and the host read
the same bytes back.

**Read this first.** `scripts/nbd-server-pc.py` in the parent workspace is not a standard NBD
server: it opens with a private 12-byte handshake (`"ONBD"` followed by the size) and never runs
`NBD_OPT_GO`. This client follows the spec, so it **cannot talk to that script as it is**. What
the script has to change is in the last section.

## Files

Four code files, plus this report:

| File | Size | What |
|---|---|---|
| `kernel/src/drivers/nbd.rs` | new, 1100 lines | the driver |
| `kernel/src/drivers/nbd/tests.rs` | new, 898 lines | an NBD server inside the kernel for tests, and 7 ktests |
| `kernel/src/fs/disk.rs` | +32 −10 | `nbd=` selects the device for `/data` (`mount_data()`) |
| `kernel/src/drivers/mod.rs` | +3 | the module entry |

No `unsafe`, no `static mut`, no crates. The files the task put out of bounds were not touched.
Nothing is committed (branch `agent/r01-nbd`, no stash).

## What it does

**The driver** (`kernel/src/drivers/nbd.rs`) is `NbdBlock`, a `BlockDevice` in the block
registry whose storage is an NBD export.

- *Handshake.* Fixed newstyle, as the spec says: greeting, client flags, `NBD_OPT_GO` with the
  export name, then the server's `NBD_REP_INFO` replies (export size and transmission flags;
  minimum block size and maximum payload when it sends them) up to `NBD_REP_ACK`. An export
  without `NBD_FLAG_HAS_FLAGS` is refused.
- *Block size.* The device takes the server's minimum block size, at least 512 bytes, so it
  never sends a request the server would reject. The minimum has to be a power of two of at
  most 4096 bytes (the filesystem's own block); a larger one is refused, and the log says so.
- *Requests.* Read, write, flush and disconnect, with simple replies. One request in flight at
  a time; every reply is checked for its magic and its handle. A call is split into requests of
  whole blocks, of at most 64 KiB and of at most the server's maximum payload.
- *Timeouts.* No wait is unbounded. One connection attempt gets 10 s, one reply 10 s, one I/O
  call 30 s in total, the wait for the device while another thread holds it included.
- *Recovery.* When the connection is lost, or a reply does not come in time, the device gives
  the connection up, reconnects with a backoff of 250 ms that doubles up to 5 s, and sends the
  interrupted request again on the new connection. With no working connection a call keeps
  trying for its 30 s and then returns `BlockError::Io`: nothing hangs. A request the server
  *answered* with an error is not repeated: it fails at once and the connection stays.
- *Flush.* Defined by what the export advertises (module docs, "Flush"):
  - `NBD_FLAG_SEND_FLUSH`: `flush()` sends `NBD_CMD_FLUSH` and returns once the server replied.
  - Only `NBD_FLAG_SEND_FUA`: every write carries `NBD_CMD_FLAG_FUA` (durable once
    acknowledged), so `flush()` sends nothing.
  - Neither: the export is taken as write-through and `flush()` sends nothing.
- *Disconnect.* `NBD_CMD_DISC` is sent whenever the device gives a connection up, and when the
  device is dropped.

Other code can open an export without the boot argument: `NbdBlock::open(name, Target, Tuning,
deadline)`, then `connected()`, `stats()` and `disconnect()`. `Tuning` holds all of these
limits; `parse_target` parses the argument.

**The boot argument** (`kernel/src/fs/disk.rs`, `mount_data()`): `nbd=<ip>:<port>[/<export>]`
makes that export the only candidate for `/data`, as device `nbd0`. Precedence is `data=none`,
then `nbd=`, then `data=<device>`, then `ramdata=` or any block device; with `nbd=` given,
`data=` is ignored with a warning and no RAM disk is made.

Boot waits until the export is connected or 15 s pass (`nbd::BOOT_TIMEOUT`). The device connects
when `/data` is mounted and keeps retrying in that window, so an address that DHCP delivers by
then is used: in the QEMU runs DHCP finished at 0.83 s and the device connected at 1.03 s. After
the 15 s the system comes up without `/data`, and the log says why:

```
nbd: nbd=10.0.2.2:10809/no-such-export: no connection within 15 s (the server answered 0x80000006 (export 'no-such-export' not present))
nbd: nbd=10.0.2.2:10809: no connection within 15 s (network: Refused)
nbd: nbd=10.0.2.2: expected <ip>:<port>[/<export>], ignored
fs: no nbd device, no /data
```

## Verification

All of it ran in WSL under TCG (QEMU's emulator): this host has no `/dev/kvm`, and HVF exists
on macOS only.

| Check | Result |
|---|---|
| `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat` | OK, with and without the `selftest` feature |
| `cargo xtask test --tcg --timeout 900` | kernel 166/166 (36.4 s), user 292/292: PASSED in 375.86 s |
| `cargo xtask test --release --tcg --timeout 900` | kernel 166/166 (30.1 s), user 292/292: PASSED in 281.53 s |
| The 7 NBD tests alone | 7/7 on 1 CPU (9.2 s and 8.5 s in the last two runs), with `--smp 4` (8.2 s), and inside both full suites |
| `cargo fmt --check` | no diff in the new files nor in `mod.rs`; `disk.rs` keeps the 3 diffs that `HEAD` already has |
| `cargo clippy` | nothing in these files; the 4 warnings of the build are older (`console/fbcon.rs`, `apple/pmgr.rs`, `apple/sn2400.rs`) |

Before any change the kernel suite had 159 tests and passed; the seven here are the difference
to 166. (That log was in WSL's `/tmp` and is gone, so this is from my notes.)

**One run that failed.** The first release run stopped in `test::time::timers_fire_in_order`
("cancelled timer fired") after 7.7 s, before any NBD test ran. That test arms a timer for
3 ms ahead and cancels it at once, which is sensitive to load on the host; alone it passed 6
of 6 times, and the rerun of the whole suite passed. It was not touched. The baseline run of the
unchanged tree had a failure of the same kind in `shlang::bench`, a million-iteration shell loop
that timed out on a loaded host; both final runs passed it.

### The ktests (`kernel/src/drivers/nbd/tests.rs`)

A small NBD server inside the kernel, on loopback (fixed newstyle, simple replies), with faults
it can be told to inject: close without answering, reset in the middle of a write, accept and
then stall, answer with an error, go away and come back.

| Test | What it shows |
|---|---|
| `nbd_target_argument` | `nbd=` parsing |
| `nbd_read_write_flush_roundtrip` | negotiation by the book; a missing export refused with the server's own words; out-of-range and unaligned requests never leave the device; 40 KiB written and read back in 11 requests; a flush reaches the server as `NBD_CMD_FLUSH`; an error reply fails that request only; `NBD_CMD_DISC` on disconnect and on drop; no socket, socket buffer or heap left behind |
| `nbd_survives_a_dropped_connection` | the server closes without answering, then resets mid-write: each write, and a flush, is carried by the next connection, and everything written is intact |
| `nbd_request_times_out_and_recovers` | the server stalls: the call returns `Io` once its recovery time is over, after timing out and retrying; it works again when the server answers |
| `nbd_unreachable_server_fails_in_time` | the server is gone: `Io` after the recovery time, having kept trying; the next call gets through once it is back |
| `nbd_concurrent_callers_and_vibe_fs_volume` | 4 threads at once with 100,352 bytes each; then a vibe-fs volume formatted and mounted over NBD, a 300 KiB file written, synced across a dropped connection, read back, fsck clean |
| `nbd_read_only_block_sizes_and_flush_kinds` | a read-only export; a 4096-byte minimum block; a 16 KiB one refused; the FUA-only and the write-through flush behaviour |

### Against qemu-nbd 10.2.1

`cargo xtask run --headless --tcg --selftest --no-disk --append "nbd=10.0.2.2:10809…"` with
qemu-nbd on the host (QEMU user networking: the guest reaches the host as 10.0.2.2).

| Case | What happened |
|---|---|
| Blank default export | `nbd0: connected: 64 MiB on 10.0.2.2:10809 (512-byte blocks, up to 65536 per request, NBD_CMD_FLUSH)` at 1.03 s; formatted over the network, mounted at `/data` in 133 ms; the kernel's own `/data` test (`diskfs_data_mount`) passed on it; `xtask disk fsck` on the host: clean |
| Named export (`/disk.img`) | the same volume, mounted again and not formatted |
| Userspace | the shell wrote `/data/hello.txt` and `/data/seq.txt` (`seq 1 5000`) and synced; the guest's `cksum` equals the host's `cksum` of the file pulled from the image: `1163661111 23893`; the desktop compositor came up with that disk as `/data` |
| Missing export | refused with the message above; boot went on without `/data` |
| No server | `(network: Refused)` after 15 s; boot went on |
| Bad argument (`nbd=10.0.2.2`) | said so, ignored |

## Risks and limits

1. **The Python server does not speak NBD yet** (next section). Until it does, the server to use
   is a standard one: `qemu-nbd` works as it is.
2. **No security.** No TLS and no authentication: the data crosses the link in clear and the
   server is trusted by its address. That is fine on a USB link to one's own PC, not on a shared
   network.
3. **A retried write can land late.** After a reply times out (10 s) the request is sent again
   on a new connection. If the server is still working on the first one and serves both
   connections, its late result can overwrite a later write to the same block. NBD has no
   fencing. A server that takes one connection at a time is not exposed.
4. **Durability across a reconnection.** A flush covers the writes acknowledged on the current
   connection. Those of a connection that was lost are covered only if the export sets
   `NBD_FLAG_CAN_MULTI_CONN`, or if the server has one backend and one cache for all its
   connections. qemu-nbd does not set the flag for a plain file export.
5. **One failed call is a failed write for the filesystem.** vibe-fs abandons the open
   transaction on an I/O error and remounts the volume read-only from its last commit
   (`kernel/src/fs/disk.rs`, `degrade`), and it stays so. So a server that is gone for more
   than 30 s costs the changes since the last commit.
6. **Boot.** Up to 15 s are spent waiting; after that there is no `/data` and no late mount. A
   missing export is retried for the whole 15 s before its refusal is reported.
7. **No disconnect at power off.** There is no shutdown hook for block devices, so
   `NBD_CMD_DISC` is not sent; the session ends with the TCP connection. The data is safe: power
   off and reboot sync every filesystem first (`kernel/src/syscall/handlers.rs`, `sys_poweroff`).
8. **Throughput.** One request at a time, no pipelining: at most 64 KiB per round trip. Nothing
   was measured, and under TCG nothing worth reporting could be.
9. **Protocol coverage.** Fixed newstyle with simple replies only. No `NBD_OPT_EXPORT_NAME` (a
   server that offers only that is refused), no structured replies, no TRIM or WRITE_ZEROES, no
   minimum block above 4096 bytes.
10. **Real hardware is untested.** Everything ran in QEMU with user networking; the USB network
    link of a real device was not tried.
11. **The tests.** They take about 9 s of the kernel suite under TCG. Each test server has a
    port of its own, because the stack keeps a port in TIME-WAIT for 2 s after the server closes
    first. The test server takes one session at a time.

## For the Python server (`scripts/nbd-server-pc.py`)

It was read as a reference and not modified. To serve this client it has to:

1. Greet with the standard newstyle header: `"NBDMAGIC"`, `"IHAVEOPT"`, then 16 bits of
   handshake flags with bit 0 set (fixed newstyle).
2. Read 4 bytes of client flags, then options, each a 16-byte header (magic `"IHAVEOPT"`,
   32-bit option, 32-bit length) followed by as many bytes of data as said.
3. Answer `NBD_OPT_GO` (7) with `NBD_REP_INFO` replies carrying `NBD_INFO_EXPORT` (12 bytes:
   type, 64-bit size, 16-bit transmission flags) and, if wanted, `NBD_INFO_BLOCK_SIZE` (14 bytes:
   type and three 32-bit values: minimum block, preferred block, maximum payload), then
   `NBD_REP_ACK`, and send nothing after it.
4. Set `NBD_FLAG_HAS_FLAGS`, which the client insists on, and `NBD_FLAG_SEND_FLUSH` or
   `NBD_FLAG_SEND_FUA` if flushes are to mean anything. Without either, the client treats the
   export as write-through and never asks for a flush.
5. Stop waiting on a connection that went silent. Today the script serves one connection at a
   time with no receive timeout, so after a silent link loss it would wait on the dead
   connection for ever and never take the client's reconnect. Closing a session that has been
   idle too long is enough: the client reconnects by itself.

## Housekeeping

- `.video_agent/plugin_root` is an untracked file that the ZCode `video-agent-kit` plugin made in
  the worktree during this session (the main checkout has the same one). It is not part of this
  work and was left alone; when committing, add the files by name rather than with `git add -A`.
- The logs of every run cited here are under `target/r01/`, which git ignores.
- This checkout is CRLF on disk (LF in the index); the new files were written the same way.
