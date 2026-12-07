# REPORT R-01b — host NBD server in Rust (`cargo xtask nbd-serve`)

**Status: done and verified.** A host server inside xtask speaks exactly the NBD dialect the
kernel's client speaks (`kernel/src/drivers/nbd.rs`: newstyle fixed handshake, `NBD_OPT_GO`,
simple replies, READ/WRITE/FLUSH/DISC). Its host tests cover the round trip, refusals and
reconnection, and the kernel's own `/data` test was booted against this server over QEMU user
networking — `VIBEOS-TEST: PASS` end to end. The full `cargo xtask test` run is blocked by a
**pre-existing** kernel timing test at this commit (details below), not by anything in this
change.

## Files

| File | What |
|---|---|
| `xtask/src/nbdserve.rs` (new) | the server, its CLI (`cargo xtask nbd-serve`), the test client + 5 host tests, and the suite's e2e boot phase |
| `xtask/src/main.rs` | module, `nbd-serve` dispatch, a `nbd-serve` block in USAGE, and the e2e boot phase in `test()` |
| `CLAUDE.md` | two lines in "Build, run, test" (the command and that `test` boots against it) |

3 files changed (the brief allowed up to 5). Nothing committed (branch `agent/r01b-nbd-serve`,
no stash, HEAD untouched at `620015c`).

## What the server does

- **CLI**: `cargo xtask nbd-serve [--disk FILE] [--listen ADDR:PORT] [--export NAME]
  [--size MiB]` — defaults exactly as the brief asked: `target/vibeos/disk.img`,
  `0.0.0.0:10809`, export `disk.img`, 64 MiB when creating. A missing image is created and
  formatted with vibe-fs through the same helper xtask already uses for scratch data disks
  (`vibe_fs::host::create_image`, then a sync and the raw file handle). An existing image is
  served as it is (its real size wins over `--size`).
- **Handshake**: greeting `NBDMAGIC` + `IHAVEOPT` + handshake flags with the fixed-newstyle
  bit; the client's flags must have bit 0; then options (16-byte headers, each reply echoing
  the option it answers — the kernel refuses a reply that does not). `NBD_OPT_GO`'s data is
  parsed as the protocol defines it: name length, name, then the client's wanted-information
  list (only the name gates access). A matching export gets `NBD_REP_INFO`/`NBD_INFO_EXPORT`
  (size + transmission flags), `NBD_REP_INFO`/`NBD_INFO_BLOCK_SIZE` (min 1, preferred 4096,
  max 32 MiB) and `NBD_REP_ACK`. A different name gets `NBD_REP_ERR_UNKNOWN` with "no such
  export" (the kernel logs that text verbatim); `NBD_OPT_ABORT` is acknowledged; anything
  else gets `NBD_REP_ERR_UNSUP`.
- **Transmission flags**: `HAS_FLAGS | SEND_FLUSH | SEND_FUA | CAN_MULTI_CONN` — flush means
  fsync, FUA means sync-before-reply, and all connections share one file, so a flush after a
  reconnect really covers the writes of the lost connection (what `CAN_MULTI_CONN` promises).
- **Requests** (28-byte header, simple 16-byte replies): READ (bounds-checked, data after the
  reply), WRITE (payload consumed even when the request is refused, so the error reply leaves
  the connection in step; FUA syncs first), FLUSH (`fsync`), DISC (no reply; the summary is
  logged and the listener takes the next client). Bounds: `offset+len` within the image and
  payload at most 32 MiB, else `EINVAL`; a host file error gets `EIO`. A write whose length
  is beyond a hard cap (256 MiB — a lie the stream cannot be trusted to carry) closes the
  connection instead of draining it.
- **Logs**: one line per connection ("connected") and one summary on disconnect (bytes read,
  bytes written, requests), plus a line when the image is created or served. One client at a
  time; the accept loop keeps going after every disconnect.

## What the end-to-end boot caught (and the host tests alone would not have)

The first kernel boot against the server connected and then dropped during the handshake,
seven times (the client's own backoff). Two divergences from the kernel's dialect, both
invisible to a home-grown client that does not make the same checks:

1. every option reply must carry the option it answers in its header — the kernel
   (`negotiate`, "an option reply to something we did not ask for") refuses anything else;
2. `NBD_OPT_GO`'s data is not a bare name: it is a 32-bit name length, the name, then the
   wanted-information list the client asks for.

Both fixed in the server, and the test client now sends and checks the same shape, so the
host tests pin the kernel-faithful form. This is exactly the class of bug the e2e boot exists
to catch.

## Tests

Host tests in `xtask/src/nbdserve.rs` (`cargo test -p xtask`): the server starts on
`127.0.0.1:0` with a scratch image and a small client speaks the kernel's handshake to it.

| Test | Covers |
|---|---|
| `read_write_flush_round_trip` | negotiation by the book (greeting magics, fixed-newstyle bit, exported size and flags from `NBD_INFO_EXPORT`, block-size constraints 1/4096/32 MiB from `NBD_INFO_BLOCK_SIZE`, option echo); 8 KiB written at 1 MiB, FLUSH, read back byte-identical; a never-written block reads as zeroes; and the flush really reached the host **file** (checked without the server) |
| `fua_write_is_on_storage_before_its_reply` | a FUA write is in the file the moment the reply arrives |
| `out_of_range_and_oversized_requests_get_einval` | read and write past the end → EINVAL; a read over the 32 MiB fence → EINVAL; the connection still usable afterwards |
| `disconnect_then_reconnect_serves_the_same_image` | `NBD_CMD_DISC` ends the session politely and the listener accepts a new client, which finds the previous one's bytes |
| `a_wrong_export_is_refused_with_the_server_saying_so` | `NBD_OPT_GO` for another name → `NBD_REP_ERR_UNKNOWN` |

**End-to-end.** The brief asked to wire the server into `cargo xtask test` "if the harness
has a hook for it". It has none: the kernel's NBD tests are self-contained (their in-kernel
test servers always run — the "nbdtest" name in the log is the device name of those tests,
and nothing in this tree skips with "no connection"; there is no `nbdtest=` boot argument,
only `nettest=`). So instead of repointing a hook that does not exist, `test()` gained a
**dedicated e2e boot phase**: after the main suite passes (and only when there is a NIC and
the run is not a filtered single-test iteration), the harness starts `nbd-serve` on an
ephemeral port with a fresh formatted image and boots the suite kernel with
`test=diskfs_data_mount nbd=10.0.2.2:PORT/disk.img` — the kernel's own `/data` test (write,
sync, unlink, sync through `NBD_CMD_FLUSH`) against this server over QEMU user networking,
`--no-disk` so the NBD export is the only `/data` candidate. Its `nbd0: connected: …` line
and the `VIBEOS-TEST: PASS` verdict are required, and a failure fails the whole suite.

Repointing the *whole* suite's `/data` to the server (the `nettest=` style) was deliberately
not done: `nbd=` makes the export the only data disk, so every fs test of both suites would
turn into TCP round-trips under TCG — slower and a flake surface for the entire run. The
dedicated boot keeps the coverage without that risk. (Kernel-side changes would have been
needed for anything finer, and the brief's file list excludes kernel files.)

## Verification (WSL wrapper, TCG only — this host has no KVM and HVF is macOS-only)

- `cargo xtask nbd-serve --help`: prints the help (command wired and reachable).
- `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat`: OK (the client side
  is unchanged; built to prove the tree still compiles).
- `cargo test -p xtask`: **27 passed, 0 failed** (22 pre-existing + the 5 new ones), on the
  final CRLF bytes.
- `cargo clippy -p xtask --all-targets`: clean (0 warnings).
- `cargo fmt --check -p xtask`: `nbdserve.rs` and `main.rs` clean; `disk.rs` and `fstest.rs`
  carry pre-existing diffs (untouched here — the same rustfmt mismatch noted in the R-01
  report).
- **The end-to-end boot, run exactly as the suite drives it** (server on 127.0.0.1, kernel
  booted with `test=diskfs_data_mount nbd=10.0.2.2:PORT/disk.img --no-disk`): the guest
  reports `nbd0: connected: 64 MiB on 10.0.2.2:10819/disk.img (512-byte blocks, up to 65536
  per request, NBD_CMD_FLUSH, multi-connection)`, mounts the volume at `/data` **without
  reformatting it** (the server formatted it host-side), passes `VIBEOS-TEST: PASS (1/1)`,
  and the server logs the session: `15 requests, 24576 bytes read, 24576 bytes written`,
  ended by the client's DISC.
- `cargo xtask test --tcg` (full suite): **FAILED after ~30 s, twice, in
  `test::irqoff::vmo_drop_keeps_interrupts_open`** — a pre-existing marginal timing test at
  this commit, detailed below. The failure happens before the new e2e phase, which is why
  that phase was additionally verified by the manual boot above (same boot arguments, same
  server code path as `nbdserve::e2e_boot`).

### The pre-existing `irqoff` failure (not this change)

`test::irqoff::vmo_drop_keeps_interrupts_open` measures that dropping a 256 MiB VMO keeps
IRQs masked under 10 ms (its TCG-scaled bound; the test's own comment records single healthy
attempts reaching 11.7 ms). In full-suite context on this host it measured **11.27 ms
best-of-3** and panicked (2 of 2 full-suite runs); booted alone (`--append test=irqoff`) with
the identical kernel image it **passed** (`ok`, 1.5 s). The kernel here is byte-for-byte the
commit's: this change touches only host-side xtask files, and `kernel/src/test/irqoff.rs`,
`mm/vmo.rs` and `mm/frame.rs` have no commits between `591354d` (where full suites passed
185/185 twice on this host) and `620015c` (this base) — the only kernel delta in that range
is the klog commit. So the failure is pre-existing at `620015c` and load/context-sensitive
(passes isolated, fails after 184 kernel tests under TCG), not introduced by R-01b. Fixing
the bound (or the masked section) means touching `kernel/src/test/irqoff.rs`, which is
outside this brief's file list — flagged for an owner with kernel budget. Per the rules, no
retry-until-green was attempted: two identical full-suite failures and one isolated pass
established the cause.

## Open risks

1. **Only the kernel's dialect is served.** The server is intentionally exactly what the
   kernel speaks; it does not aim at full NBD (no structured replies, TLS, TRIM, WRITE_ZEROES,
   `NBD_OPT_EXPORT_NAME`). Other clients are not a goal and may be refused.
2. **One client at a time, no locking across processes**: a second `nbd-serve` on the same
   image (or qemu-nbd alongside) would corrupt it. Nothing guards the file.
3. **Ephemeral-image tests leave files** in the system temp dir (one per test run, removed
   only on the next run of the same test). Harmless, but they accumulate until cleaned.
4. The e2e boot adds ~20–30 s to `cargo xtask test` under TCG (one more boot) and depends on
   QEMU user networking; with `--no-net` (or filtered runs) it is skipped by design.
5. **The suite's `irqoff` failure must be cleared on the auditor's host** (or by an owner of
   kernel files) before `cargo xtask test` is green again at this commit; the new e2e phase
   runs after it and could not be exercised inside a full suite run here — it was verified by
   the manual boot instead.
6. Not tested against the real device path — the phone's USB-network link is a different
   NIC; the TCP/NBD layer in between is what these tests cover.
