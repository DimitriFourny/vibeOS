# vibeOS

A from-scratch operating system for **arm64**, written in **Rust**, booted with **QEMU** (`virt` machine).
It has a graphical UI. It must stay **light and fast**: today it is a fun project, tomorrow it may be the
base of other projects, so the foundations have to be clean.

This file is the contract every contributor (human or agent) works from. If code and this file disagree,
fix one of them in the same change.

## Hard rules

1. **Zero third-party crates.** Kernel, libraries, userland and `xtask` depend only on `core`, `alloc`
   (and `std` for host-side tools/tests). No crates.io dependencies, no vendored code.
2. **Stable Rust only.** No nightly features, no `build-std`. Toolchain is pinned in `rust-toolchain.toml`.
3. **Light and fast.** Prefer simple data structures and few allocations. No busy-waiting: idle CPUs sleep
   in `wfi`. No polling loops for I/O: everything is interrupt/event driven. Boot to desktop target: < 1 s.
4. **`unsafe` is confined and justified.** Every `unsafe` block has a `// SAFETY:` comment. Wrap raw
   hardware/pointer access behind small safe APIs; the rest of the code stays safe.
5. **SMP-ready from day one.** All shared kernel state is behind locks or per-CPU. No `static mut`.
6. **Everything is verified in QEMU.** A change is not done until `cargo xtask test` passes.
7. **Stay inside the directories you were assigned.** Shared files (root `Cargo.toml`, this file,
   `libs/abi`) change only when your brief says so.

## Layout

```
kernel/        vibe-kernel   the kernel (target aarch64-unknown-none-softfloat, no FP in kernel)
boot/efi/      vibe-efi      UEFI loader BOOTAA64.EFI (target aarch64-unknown-uefi) + its pure, host-tested
                             half (device-tree patching, memory map -> reservations, placement)
libs/abi/      vibe-abi      kernel<->user ABI: syscall numbers, error codes, shared structs (no_std)
libs/gfx/      vibe-gfx      2D graphics: surfaces, blitting, shapes, TrueType text (no_std + alloc, host-testable)
libs/ui/       vibe-ui       widget toolkit on top of vibe-gfx (retained tree, typed messages, "Lagoon" theme)
libs/proto/    vibe-proto    client <-> compositor wire protocol (no deps)
libs/wm/       vibe-wm       compositor engine + desktop shell as a pure library (host-testable)
libs/term/     vibe-term     terminal emulator core: VT parser, screen model, renderer (host-testable)
libs/fs/       vibe-fs       persistent copy-on-write filesystem (pure library, linked into the kernel and xtask)
libs/apfs/     vibe-apfs     read-only GPT + APFS reader (pure library, host-tested)
libs/fdt/      vibe-fdt      device tree reader (the kernel's) + editable tree/writer (the loader's), host-tested
libs/net/      vibe-net      IPv4 network stack: Ethernet, ARP, IPv4, ICMP, UDP, TCP, DHCP, loopback (pure library,
                             linked into the kernel; time, frames and randomness fed in)
libs/brcm/     vibe-brcm     BCM4345 FullMAC PCIe Wi-Fi protocol (pure library: NVRAM, CR4 bring-up, shared area, msgbuf, ioctl/events)
libs/bt/       vibe-bt       Bluetooth host library (pure library: H4 framing, HCI, Broadcom patchram, L2CAP, Classic HID boot, SSP pairing, A2DP/SBC with SDP and AVDTP 1.3)
libs/http/     vibe-http     network wire formats for userspace: URLs, DNS messages, HTTP/1.1 client (pull and
                             push), server-sent events (pure library)
libs/json/     vibe-json     strict JSON (RFC 8259) parser and serializer (pure library)
libs/html/     vibe-html     reading web pages (pure library): a tolerant HTML tokenizer, text extraction (title,
                             headings, lists, tables, `text [n]` links, main content), encodings (UTF-8,
                             windows-1252, UTF-16), strict request URLs and links (IDN as punycode), the address
                             rules and the untrusted-data frame of the agent's `fetch`
libs/agent/    vibe-agent    the agent's core: provider wire formats (Anthropic Messages, DeepSeek Chat Completions),
                             the loop as a state machine, tools, sessions, agent.conf (pure library; also the
                             scripted fake model the tests use)
libs/crypto/   vibe-crypto   cryptography (pure, no_std, no alloc): SHA-2, SHA-1 (legacy), HMAC, HKDF, PBKDF2,
                             ChaCha20, Poly1305, AES-KW, AES-CMAC, WPA2 key derivation, ChaCha20-Poly1305,
                             AES-128/256-GCM (bitsliced, constant time), X25519, Ed25519,
                             verify-only ECDSA P-256/P-384 and RSA PKCS#1 v1.5/PSS, constant-time helpers,
                             zeroization, and the ChaCha20 fast-key-erasure `Csprng` the kernel uses; vectors in
                             libs/crypto/tests/vectors
libs/tls/      vibe-tls      TLS 1.3 client (pure library): the RFC 8446 state machine, record layer, key schedule,
                             X.509 path validation and host names, the root store format
libs/ssh/      vibe-ssh      SSH-2 server protocol (pure library): version exchange, binary packets, curve25519
                             key exchange and re-keys (strict KEX), public-key authentication, session channels,
                             `authorized_keys` (and its editing, `authorized`), host key file, sshd.conf (and its
                             rewrite, `conf::edit`); feature `client`: a client half for tests
libs/flate/    vibe-flate    DEFLATE (RFC 1951) inflate/deflate, gzip (RFC 1952), zlib (RFC 1950), CRC-32, Adler-32:
                             streaming with fixed memory, levels 0..9 (pure library; for HTTP Content-Encoding, PNG)
libs/archive/  vibe-archive  tar (ustar, pax, GNU long names) read/write, zip read (zip64), safe member paths
                             (pure library; the I/O and extraction rules are /bin/tar's and /bin/unzip's)
libs/text/     vibe-text     text processing (pure library): linear-time regular expressions (Pike VM; POSIX ERE/BRE
                             plus `\d \w \s \b`), diff (Myers, bounded work), unified-patch parsing and applying (path
                             checks), sed's parser and executor, tr, sort keys and field lists, a line reader
libs/audio/    vibe-audio    pure audio core: PCM/WAV formats, TPDF dither, polyphase resampler, mixer, volume, tones (pure library)
libs/rt/       vibe-rt       userspace runtime: entry point, syscalls, RAII handles, allocator, threads,
                             std-like sockets and the DNS resolver (`net`), TLS streams and the trust store
                             (`tls`), command-line plumbing (`cli`),
                             working directory and variables (`env`), terminal sessions and `capture`
                             (`session`), the line editor (`lineedit`), service control with init
                             (`initctl`: client, sshd's reporter, and the manager init runs)
libs/app/      vibe-app      GUI app glue: compositor connection, window buffers, event loop (`run`),
                             shared dialogs (file chooser, message box), desktop settings
user/*/                      userspace programs: init, sh, compositor, the apps (about, widgets, terminal,
                             files, editor, calc, monitor, settings, viewer, arcade, browser), network
                             tools (ping, curl, wget, nc, ifconfig, host, cksum, web: a page as text,
                             whose lib half is the agent's fetch), text tools (grep, head, tail, wc, find,
                             env, true, false, sort, uniq, cut, tr, sed, diff, patch), archives (gzip,
                             gunzip, zcat, tar, unzip), diagnostics (dmesg, irqtop, snap), agent (the
                             coding/operations agent), sshd (the SSH server), tests, gfxdemo; every crate
                             here is built and installed as /bin/<name> in the system image
xtask/                       host build tool: build, image packing, run/test/e2e QEMU, screenshots with input
```

Pure libraries (`gfx`, `ui`, `proto`, `wm`, `term`, `fs`, `apfs`, `net`, `brcm`, `bt`, `http`, `json`, `html`, `agent`, `crypto`, `ssh`,
`tls`, `flate`, `archive`, `text`, `audio`) never make syscalls: OS glue feeds them events and time.
That keeps them testable on the host with pixel-exact damage harnesses — keep it that way.

```
assets/                      fonts (OFL-licensed) and other data baked into the image (same paths,
                             e.g. assets/etc/apps.conf -> /etc/apps.conf, the launcher's app list;
                             its optional 4th field lists capabilities: `process` opens processes
                             by pid — the System Monitor's "End process"; `network` reconfigures
                             the network — Settings -> Network (each a resource handle reduced to
                             that one right); `services` asks init to apply service settings now —
                             Settings -> Remote Login (a write-only duplicate of init's
                             service-control channel, `vibe_rt::initctl`); `secrets` uses the
                             protected secret store — the Agent entry only (a separate resource
                             with exactly `BASIC | SECRETS`, which `/bin/terminal` moves into the
                             program it starts, `vibe_rt::secret::take_for_launch`))
local-firmware/              untracked external device firmware (e.g. Z2 touch firmware, Broadcom Wi-Fi/BT
                             blobs when passed via `--brcm-fw DIR`), packed into the image, never committed
```

Userspace is built for `aarch64-unknown-none` (hard float, NEON allowed). The kernel is built for
`aarch64-unknown-none-softfloat` so kernel entry/exit never touches FP state; FP/NEON registers are saved
only on context switch between user threads.

## Platform

- QEMU `virt`, 1+ CPUs, RAM from the device tree (never hard-code RAM size). HVF acceleration on Apple
  Silicon (`-accel hvf -cpu host`), TCG fallback (`-cpu cortex-a72`) — the kernel must work under both.
- Hardware discovery through the **device tree** passed by QEMU. No hard-coded MMIO addresses outside
  the earliest boot console.
- Devices: PL011 UART (serial console / log), GIC (v2 and/or v3, whatever HVF + TCG require), ARM generic
  timer, PSCI (power off, reset, secondary CPUs), virtio-mmio transport with virtio-gpu, virtio-input
  (keyboard + tablet), virtio-blk, virtio-rng, virtio-net, PL031 RTC. Later: virtio-sound.
- PCI (`kernel/src/drivers/pci/`): generic ECAM host bridges from the device tree, bus scan, BARs (the
  firmware's assignment kept when complete, else assigned by the kernel), INTx through `interrupt-map`
  (shared, level) and MSI-X through a GICv2m frame (HVF; TCG with `--gic 2`; not the GICv3 ITS). Every
  virtio device works on either transport (`virtio/transport.rs`: virtio-mmio or modern virtio-pci).
- Displays (`kernel/src/drivers/display.rs`): virtio-gpu, else a firmware `simple-framebuffer` node, else
  QEMU `ramfb` (through `fw_cfg`), else headless; `display=virtio|simplefb|ramfb|none` forces one. The
  plain framebuffers have no hardware cursor (`DisplayInfo` flags say so; the compositor draws it) and a
  firmware one has a fixed mode.
- Two boot paths, one kernel entry (arm64 `Image` protocol: MMU off, `x0` = DTB, EL1 or EL2): QEMU
  `-kernel`/`-initrd` (default), or UEFI (`--uefi`): EDK2 runs `EFI/BOOT/BOOTAA64.EFI` from the GPT disk
  image, which loads `vibeos/kernel` + `vibeos/system.img` from the ESP and passes everything (bootargs from
  `vibeos/cmdline.txt`, initrd, GOP framebuffer, UEFI reservations) in the device tree. EDK2 must expose
  the DT (`-machine virt,acpi=off`); the kernel never parses ACPI. A GPT partition of type vibeOS data
  (`kernel/src/drivers/partition.rs`) is a data disk like any other.

## Kernel architecture

Small monolithic kernel with a handle-based object model (drivers live in the kernel; policy lives in
userspace).

- **Memory**: 4 KiB pages, 48-bit VA. Kernel in the upper half (TTBR1) with a direct map of physical RAM;
  each process owns a lower-half address space (TTBR0, ASID-tagged). W^X everywhere; kernel text read-only.
  Physical frames: a buddy allocator (`mm/buddy.rs`, `mm/frame.rs`); user pages come from it directly. Kernel
  pages (heap slabs, page tables, kernel stacks, VMO tree nodes) come from `mm/kpage.rs`: 2 MiB arenas taken at
  the lowest free address and returned when empty (one spare kept), else single fallback pages when no 2 MiB
  block is free or taking one would cross the user reserve. Kernel pages and heap objects up to 4 KiB thus
  fail only when no page is free, and stay packed in a few arenas (fallback pages and heap allocations above
  4 KiB, which come from the buddy as contiguous blocks, can still land anywhere). A 16-byte descriptor per page
  (0.4 % of RAM), carved at boot from the highest free RAM range. Kernel heap (`mm/heap.rs`): 20 size classes up
  to 2 KiB on one-page slabs behind per-CPU caches (IRQs masked, no shared lock), page-sized objects as kernel
  pages, larger ones from the buddy; empty slabs go back (8 spare per class); cheap double-free checks panic in all builds.
  `SysInfo::free_ram` is what applications can get; `info::MEMORY` (`MemInfo`) adds the free pages inside
  arenas, the free-block histogram and the heap's held vs in-use bytes.
- **Scheduling**: preemptive, per-CPU run queues ordered by fair-share virtual runtime, tickless (one-shot
  timer deadlines, no periodic balancer). Threads migrate unless pinned: placement at wake-up, idle stealing,
  push at slice expiry (invariants in `kernel/src/sched/mod.rs`; "current CPU" is stable only with IRQs
  masked or in a pinned thread). Kernel threads and user threads share one `Thread` type.
- **Objects and handles** (userspace sees `u32` handles with rights):
  `Process`, `Thread`, `Vmo` (memory object, mappable and shareable — this is how window surfaces and the
  framebuffer are shared), `Channel` (message pipe carrying bytes + handles), `File`, `Display`, `InputQueue`,
  `Socket`, `NetWatch`.
  One blocking primitive: wait on a set of handles for signals. Authority is a `Resource` handle: the root
  one (init) powers off (`MANAGE`), opens any process by pid (`OPEN_PROCESS`, `PROCESS_OPEN`),
  reconfigures the network (`NET_ADMIN`, `NET_CONFIGURE`) and uses the secret store (`SECRETS`, never implied
  by `MANAGE`); duplicates carry a subset of those rights. init gives the session the root, the serial
  console shell the root minus `SECRETS`, `/bin/tests` everything but `MANAGE`.
- **Syscalls**: `svc #0`, number in `x8`, arguments in `x0..x5`, result in `x0` (negative = `-errno`).
  Numbers and structs live in `libs/abi` and nowhere else.
- **Filesystem**: read-only system image at `/` (loaded by QEMU `-initrd`, files mapped zero-copy) and the
  persistent `vibe-fs` volume on virtio-blk at `/data` (`kernel/src/fs/disk.rs`; copy-on-write, committed in
  the background, on sync and at power off). A small VFS with a mount table in the kernel. Userspace uses
  the std-like API in `libs/rt/src/fs.rs`. Named copy-on-write snapshots cover all of `/data`
  (`/bin/snap`): create, restore and delete require a resource with `MANAGE` (init, the session,
  the serial console shell; not SSH shells or `/bin/tests`). Listing names, times and sequences is public.
- **Secret store** (`kernel/src/fs/secrets.rs`, `vibe_rt::secret`): records in `/data/.secrets`
  (`vibe_abi::fs::SECRETS_DIR` at the root of the data volume). No path-taking call reaches it: every path from
  userspace becomes a `fs::UserPath` (normalised lexically: `.`, `..`, repeated slashes; then the mount that serves
  it), which refuses the store and anything below it with `ACCESS`, whether or not it exists (open, create, mkdir,
  unlink, rmdir, rename from or to, stat, statfs, spawn); listings of the volume's root leave it out. Record names
  and contents are protected; that a store exists, and that it changed, is visible (`stat("/data").size` counts its
  entry, the root's mtime and `statfs` move). Only
  `SECRET_READ`/`SECRET_WRITE`/`SECRET_REMOVE` (83..=85) reach it, with a resource carrying `rights::SECRETS`;
  names `[a-z0-9_-]{1,32}`, records up to 4 KiB of opaque bytes, written to a temporary file, renamed and
  committed before the call returns (a temporary file a crash left behind is removed with the record).
  `SecretKeeper::from_startup` keeps the handle reduced to exactly
  `SECRETS` (it can be neither moved nor duplicated). Not protected: the disk image on the host (no encryption
  at rest), old blocks of a replaced or removed record (copy-on-write, no secure delete), and a kernel without
  this guard booted on the same disk. A removed record survives in every snapshot taken while it existed
  and comes back on restore.
- **Network** (`kernel/src/net/`, `drivers/virtio/net.rs`): up to 4 Ethernet interfaces (boot-registered or hot-plugged
  via `drivers::net::register`/`unregister`) plus loopback, IPv4 only (TLS is userspace: see TLS below). The `vibe-net`
  stack runs behind one mutex; a `net` kernel thread synchronises devices, drains every NIC (`ingest_on`), and runs
  timers and transmission across all interfaces in one pass (`process_all`) on a single earliest one-shot deadline (an
  idle network takes no wakeups). Socket binds are per-`(ip, port)` (`0.0.0.0:port` conflicts with any specific bind on
  that port). Sockets are `Socket` objects (`READABLE`/`WRITABLE`/`PEER_CLOSED`), syscalls 140..=159 (`vibe_abi::net`
  documents the model; `NET_INFO`/`NET_CONFIGURE` keep targeting interface 0, `NET_IFACES` lists every interface as
  `NetIfaceInfo`, `NET_CONFIGURE_IFACE` configures any interface including metric). DHCP in the background by default;
  kernel command line `ip=ADDR/PREFIX,GATEWAY[,DNS]` (interface 0) or `net=off`. Name resolution is userspace
  (`vibe_rt::net::Resolver`, `/etc/hosts`). Userspace uses `libs/rt/src/net.rs`; `/bin/ifconfig` shows every interface.
  Whoever shows interfaces waits on a net watch (`NET_WATCH`, signalled on link, configuration, metric, or hot-plug
  changes on any interface, never for traffic) instead of polling. The saved configuration is `/data/etc/net.conf`
  (format and checks in `vibe_http::netconf`; written by Settings, applied to interface 0 by init): defaults (DHCP) <
  the file < the command line. Memory: no network allocation needs a block above one page except a datagram's own bytes
  (fallible: refused or dropped, counted). TCP buffers (`vibe_net::ring`) have a fixed capacity charged to the buffer
  budget at setup but hold 4 KiB pages only while data sits in them (an idle connection: none); a page that cannot be
  had refuses a send (`NO_MEMORY`) or drops a segment (resent). Syscalls move stream data a page at a time; the socket
  table, readiness batches and `NET_SOCKETS` work in page-sized pieces; loopback segments shrink to a page when no
  larger block is free.
- **Randomness** (`kernel/src/random.rs`): one kernel CSPRNG (`vibe_crypto::rand::Csprng`, ChaCha20 with
  fast key erasure) seeded from virtio-rng (`drivers/entropy.rs`) on first use and reseeded at most once a
  minute; each request expands a one-use key outside the lock. `RANDOM` (160) fills a user buffer
  (`vibe_rt::random::fill`). It **fails closed**: no entropy source, `UNSUPPORTED`, never weak bytes. Kernel
  code takes randomness from `random::fill`, not from the entropy driver. The network stack gets two separate
  draws: its ISN/port SipHash key and the seed of the generator for values sent in the clear (`vibe_net::rng`).
- **Data-independent timing**: on CPUs with FEAT_DIT (Apple Silicon under HVF; not TCG's cortex-a72) every CPU
  sets PSTATE.DIT at bring-up and every user thread starts with it in its SPSR (`arch::cpu::enable_dit`,
  `TrapFrame::new_user`); the `nodit` boot argument turns it off for measurements.
- **TLS** (`libs/tls`, glue `vibe_rt::tls`): a TLS 1.3 client only (RFC 8446). Suites `TLS_CHACHA20_POLY1305_SHA256`
  (preferred), `TLS_AES_128_GCM_SHA256`, `TLS_AES_256_GCM_SHA384`; x25519 only (a HelloRetryRequest for another group
  is a clear error: no constant-time P-256 yet); server certificates ECDSA P-256/P-384, RSA 2048..8192 (PSS in
  CertificateVerify, PKCS#1 v1.5 in certificates), Ed25519; SHA-1/MD5 refused. X.509 validation: strict DER
  (tolerated: an explicit `critical FALSE`/`cA FALSE`, RSA signature algorithms with absent parameters; subjectAltName
  entries must have their exact GeneralName form), path building with backtracking and budgets,
  basicConstraints/pathLen, keyUsage, EKU (serverAuth on the leaf; serverAuth or anyExtendedKeyUsage on intermediates;
  a system root's EKU not enforced), name constraints (DNS/IP checked; rfc822/URI/otherName... satisfied unless a SAN
  of that form is below, else fail closed; directoryName fails closed), host names from subjectAltName only (RFC 6125
  wildcards, no `_`, no CN fallback, no Public Suffix List), names compared as DER bytes. An EOF without close_notify
  is an error, never a clean end. Absent: TLS 1.2 and older, resumption/PSK, 0-RTT, client certificates (a
  CertificateRequest gets an empty Certificate), revocation (no CRL/OCSP) and distrust-after dates, an "insecure"
  switch. Trust store: `/etc/ssl/roots.bin`, built by xtask at image-build time from the build host's CA bundle
  (`--ca-bundle FILE`; no bundle = no roots, HTTPS fails closed; never committed or downloaded), indexed by subject,
  mapped zero-copy; the image inherits whatever the build host's bundle trusts (locally added corporate or development
  roots too: the list is in `target/vibeos/<profile>/roots*.txt`). Plus the user's `/data/etc/ssl/certs/*.pem`, each
  certificate classified on its own (a file holding a device's leaf and its private CA trusts that CA for every name):
  one with basicConstraints cA=TRUE, keyCertSign if keyUsage is present and serverAuth or anyExtendedKeyUsage if
  extKeyUsage is present is a CA for every name; any other is pinned (accepted only as the exact server certificate,
  the leaf checks still applied). Each is logged to the console (escaped, capped, with a summary of the counts).
  Anything that can write `/data/etc/ssl/certs` controls HTTPS trust. No entropy or no wall clock: fails closed.
  `curl`/`wget` speak `https://` (curl exit 60 certificate refused, 35 handshake/no TLS 1.3/no entropy, 56 truncated;
  wget 5 verification, 4 network; `wget -T` also bounds reads, 900 s by default; curl `--max-time`,
  `--connect-timeout`). Redirects follow curl/wget: https -> http is followed (credential headers — `Authorization`,
  `Proxy-Authorization`, `Cookie`, `X-Api-Key` — dropped whenever the scheme, host or port changes), 307/308 resend
  the body. Programs that only use `net::HttpConnector` do not link TLS (`tls::HttpsConnector` does both schemes).

## Graphics and UI

- Pixel format everywhere: `u32` `0xAARRGGBB`, **premultiplied alpha** (matches virtio-gpu `B8G8R8A8`).
- The kernel exposes the display as a `Display` object (mode info, framebuffer `Vmo`, `present(rects)`).
- The **compositor is a userspace process**. Clients render into shared `Vmo` surfaces and talk to the
  compositor over a `Channel`. Damage-tracked: only changed rectangles are composited and flushed.
- `vibe-gfx` is pure computation (no syscalls, no globals) so it is unit-tested and benchmarked on the host.
- **UI scale** (100/125/150/175/200 %, a desktop setting like the resolution): sizes given to the toolkit
  (builder widths, paddings, icon sizes, `WindowOptions`) are *logical* units; `vibe_ui::Scale::px` turns
  them into physical pixels (the rounding and hairline rule lives there), so layout, damage and drawing stay in
  integer pixels and text/icons are rasterized at the scaled size. The wire protocol and the compositor are
  physical; custom canvases scale their own lengths with `CanvasDraw::px`. At 100 % output is unchanged.
- **Screen rotation** (`0`/`90`/`180`/`270`° clockwise, a desktop setting applied live): the compositor engine lays out windows and shells in logical space (swapping width and height at 90°/270°), blits damaged rectangles into the physical framebuffer (zero-overhead direct path at 0°, software cursor fallback when rotated), and inverse-transforms absolute pointer and touch coordinates.

## Command line

- **Streams**: a command-line program gets startup handles 0 = input and 1 = output (byte streams: a
  channel, the console or a file) and, in a terminal, a `vibe_rt::tty` control channel (window size,
  Ctrl-C). The **error stream** is optional and declared, never guessed: `Command::stderr(h)` appends `h`
  last and records its index in the startup blob after the environment (`"\x1d"`, `stderr=N`; never
  inherited), where `process::take_stderr` finds it (the control channel and init's lookups skip it).
  Without one, messages go with the output, in order (one buffer: what every program started the old way
  sees, `session::capture`, the terminals and sshd with a pty included); `cli::Out::err()` writes one
  message either way (with a stream: whole, when the writer drops; a closed one drops it). Every tool sends
  usage errors, "cannot open" and warnings there; what was asked for (`--help`, diff's report) stays on
  the output. A shell gives a program one only when its errors go elsewhere than its output. Ctrl-C
  rule: a parent delivers INTERRUPT to a child that declared CATCH_INTERRUPT and terminates any other
  child. Type-ahead (a tty's
  INTR; the GUI terminal, the serial console and sshd alike): a typed Ctrl-C is never held back; the
  terminal side drops the input it still holds (`Session::discard_pending_input`), bytes the program's
  queue already took stay ahead of it. The shell drops those: at the prompt the Ctrl-C discards the line
  and the queued input; a Ctrl-C that ends the foreground job discards the input queued behind it (one
  a program caught leaves the queue to it). Nothing typed before a Ctrl-C runs after it (input and
  notices are two queues: a paste holding a Ctrl-C may lose what follows it too).
- **Sessions** (`vibe_rt::session`): the terminal side of that convention, shared by the GUI terminal, the
  serial console and any remote shell: `Session::spawn(cmd, Some(winsize))`, `read_output(budget, f)`
  (back-pressure, bounded work per call), `send`/`flush`/`close_input`, `set_size`, `interrupt` (applies the
  rule), `try_status`, `kill`; never blocks, its handles go into any wait set. `Child` is the same rule for a
  program whose streams the caller wired. `capture(cmd, input, max_output, deadline)` runs a program to
  completion: output bounded (`truncated`), killed at the deadline (`timed_out`), exit code.
- **Environment** (`vibe_rt::env`): the working directory and variables travel in the startup argument blob
  after the arguments (behind the marker element `"\x1e"`; all of it within `process::ARGS_ROOM`, 4081
  bytes: `limits::ARGS_MAX` less the room an error stream's declaration needs, kept always; else
  `TOO_BIG`), are parsed on first use and inherited by children
  (`Command::current_dir`/`env`/`env_remove`/`env_clear`). Relative paths in `vibe_rt::fs` resolve against
  the working directory (default `/data`, else `/`); the kernel and `Command::new` take absolute paths only.
- **Shell** (`/bin/sh`; its pure half — parser into a tree, expansion, arithmetic, `test`/`[[`, `printf`,
  `read` splitting, patterns — is the host-tested library in `user/sh/src/`, the binary runs the tree):
  interactive, `sh -c '<commands>' [name [args]]` or `sh <script> [args]`; text is parsed once, then run;
  exit status of the last command. A command is a function, a builtin, a path, or a name in `/bin` (no search
  path; `run NAME` skips functions and builtins, `command NAME` functions). A file the kernel refuses as not a
  program runs as a script (`user/sh/src/script.rs`): `#!/abs/interpreter [one-arg]` → `interpreter [arg]
  <path> <args>` (`<path>` as named; an interpreter that is not a program is an error, 126); text without
  `#!` → `/bin/sh <path> <args>`; binary → 126. No permission bits: any text file named with a path runs this
  way (`./hello.sh`). Positional parameters are the shell's own (never inherited: `./b.sh "$@"`), a
  function's or a `. FILE args` its own: `$0` (the script as named; `sh -c`: the name after the commands,
  else `sh`), `$1`..`$9` (`$10` is `$1` then `0`), `${10}`.., `$#`, `$@`, `$*`, `shift [n]` (past `$#`:
  error, status 1).
  **Language**: `;`, `&`, newlines, `#` comments, `&&`, `||`, `!`, `a | b` (at most 16 stages), `{ ...; }`,
  `if/elif/else/fi`, `while`/`until ...; do ...; done`, `for NAME [in WORDS]; do`, `for ((i=0; i<n; i++))`,
  `case WORD in PAT|PAT) ...;; esac` (`*`, `?`, `[a-z]`/`[!x]` classes; `;&`/`;;&` refused), `((expr))`
  (status 0 if not zero), `time PIPELINE` (then `real 0mS.MMMs` on its own line, as bash; no user/sys),
  `[[ expr ]]` (`test`'s operators plus `&&` `||` `!` `( )`, `==`/`!=` with a pattern on the right,
  `-eq`... comparing arithmetic expressions (empty is 0, a name is a variable; `[`/`test` stay strict); words
  are expanded only when needed (`&&`/`||` skip the rest); no splitting, no `=~`), `name() { ...; }` /
  `function name { ...; }` (`local`, `local -r` accepted, `return [n]`), `break [n]`, `continue [n]` (they
  do not reach a loop outside the function), `. FILE`/`source FILE [args]`; `NAME+=value` appends (also in
  `local`/`export`). Redirections `> >> < <<WORD <<'WORD' <<-WORD <<<WORD` on any command, compound commands
  and functions included (as a whole); `<(...)`/`>(...)` are refused with what to use instead; `/dev/null`
  is provided by the shell in redirections only (empty input; output dropped — for a background program its
  writes fail).
  **Errors** have a stream of their own, as in bash: `2>FILE`, `2>>FILE`, `2>&1`, `>&2`/`1>&2`, `&>FILE`,
  `&>>FILE`, `a |& b` (`2>&1 |`), applied in order (`>f 2>&1` both to f; `2>&1 >f` errors where the output
  was); `1>`/`0<` are `>`/`<`, `1>&1`/`2>&2` nothing; any other stream number or `N>&M` is a syntax error
  naming it. Unless redirected apart, the error stream is the output (a shell started without one, as
  terminals start it, writes both in one buffer, in order); apart, the shell keeps the order of its own
  writes to the two (not across programs, nor over SSH); a pipeline stage's errors go to the shell's error
  destination, not into the pipe (in a terminal: straight to it, before the pipe's output); `$(...)`
  captures the output only (`$(cmd 2>&1)` both). A redirection that cannot be made reports where those
  before it sent errors (`2>/dev/null >/bad` says nothing, `>/bad 2>/dev/null` does). The shell's own
  messages (syntax errors, not found — where the command's errors go, so `2>/dev/null` hides it —, builtin
  errors, `${N:?}`, `set -x`, `time`, job notices, `read -p`'s prompt) are on it; the `> ` prompt is not.
  **Expansion**: first, when parsed, brace expansion (`a{b,c}d`, nested; `{1..10}`, `{05..1..2}`, `{a..e}`;
  not in quotes, `{x}`/`{}` literal; any `i64` ends; at most 65536 words per word and 8 MiB of words per
  script, counted before anything is made) and `~`/`~/x` (`$HOME`; at a word's start, in `${N:-~}` and its
  kind unquoted, and after `=`/`:` in an assignment or an argument that looks like one, `export P=~/b:~/c`,
  as bash outside POSIX mode). `$NAME`, `${NAME}`, `$?` (also right after a `$(...)` in the same
  command), `$$`, `$!`, `$RANDOM`, `$LINENO`; unless set or inherited, `$HOME` (`/data`, else `/`), `$PWD`
  (the working directory), `$SHELL` (`/bin/sh`), `$USER` (`vibe`), `$TMPDIR` (`/data/tmp`, made when first
  read) read as defaults (not exported: `export HOME` exports it; `HOME+=x` appends to the default; `unset`
  removes it until assigned, `unset HOME; cd` is `HOME not set`); `cd` sets `OLDPWD` (and `PWD` once set),
  `cd -` goes back. No `FUNCNAME`. `${N:-w}`, `${N:=w}`, `${N:+w}`, `${N:?msg}` and the same without the colon (unset only),
  `${#N}`, `${N#p}` `##` `%` `%%`, `${N/p/r}` `//` `/#` `/%` (one pass, linear: `O(value × pattern)`),
  `${N^^}` `${N,,}` `^` `,`, `${N:off[:len]}`; on `@`/`*` too (`${@:2}`, `${@:2:1}`, `${@:-w}`; unquoted, an
  empty argument vanishes as in `$@`); `$'...'`
  inside `"${N/p/r}"` is ANSI-C quoting (bash's extquote). `$(...)` and backquotes (nested; run inside the
  shell like a subshell — variables, `cd`, functions and options changed there stay there, `set -e`
  included: it applies inside; output at most 1 MiB, NULs and trailing newlines removed; `$(< FILE)` reads
  the file); `$((...))` (64-bit, wraps on overflow; division by zero is an error; `16#ff`, `2#1010`,
  `10#$n`, bases 2..64, `0x` alone is 0; a variable whose value is not a number is evaluated as an
  expression, at most 32 levels deep; long operator chains are flat, never deep; side effects run left to
  right as written, so `i += i++` is not bash's value); `'...'`, `"..."`, `\`, `$'\n\t\xHH'`;
  `*`/`?`/`[...]` filename patterns. **The splitting rule** (deliberately not POSIX): a variable or
  parameter is never split nor a pattern (`$x` is one word; unquoted and empty, it vanishes); an unquoted
  `$(...)` is split at spaces, tabs and newlines, `"$(...)"` is one word; `$@`/`"$@"` give one word per
  argument (`$@`: an empty one vanishes); substituted text is never a pattern (in `case`, `[[ == ]]` and
  `${x#p}` too). `IFS` is used by `read` only.
  **Builtins** (run in the shell): `echo [-n] [-e]` (`-e`: `printf %b`'s escapes, `\c` ends the output),
  `printf [-v NAME]` (also `%f %e %g` with C's rounding, `%q`, `%ld`-style length modifiers ignored; reading
  a float is exact up to 15 significant digits and powers of ten up to 22, else within an ulp or two —
  `core`'s exact parser would add 17 KiB; widths and precisions above 4096 count as 4096),
  `read [-r] [-p PROMPT] [NAME...]`
  (last name takes the rest; status 1 at the end of input), `test`/`[`, `true`, `false`, `:`, `set [-eux]
  [-o errexit|nounset|pipefail|xtrace] [-- args]`, `export`, `unset [-f|-v]` (a name that is no variable but
  a function removes the function), `local`, `shift`, `exit`, `return` (statuses modulo 256; not a number: 255 and a message), `break`,
  `continue`, `.`/`source` (`. /dev/null` is empty), `wait [pid]`, `command -v`, `type`, `which`, `sleep N[smh]`, `seq`, `basename`,
  `dirname`, `mktemp [-d]` (in `$TMPDIR`), `tee [-a]`, `date [-u] [+FORMAT]`, the file
  commands (`ls cat cd pwd mkdir rm rmdir mv cp touch write df stat sync`), `jobs kill ps threads mem uptime
  uname history clear help poweroff reboot`. `declare`, `typeset`, `readonly`, `trap`, `eval`, `alias`,
  `shopt`, `let`, `exec`, `getopts`, `mapfile`, `pushd`/`popd`... are refused with what to use instead
  (status 2), as are arrays, `${!N}`, `=~`, subshells `( ... )` (use `{ ...; }` or `sh -c`), process
  substitution.
  **Options**: `set -e`: a failing simple command, `((...))`, `[[ ]]` or pipeline ends the shell with its
  status, except in an `if`/`while`/`until` condition, left of `&&`/`||` and after `!` — a function called
  there included, its whole body (a compound command fails through the command inside it; an assignment
  fails with its `$(...)`). `set -u`: an unset variable is an error (not in `${N:-w}` and its kind; in
  arithmetic too). `set -x`: `+ command` before each simple command. `set -o pipefail`: a pipeline's status
  is its last (rightmost) failing stage's, the in-shell stage included.
  **Running**: builtins, compound commands and functions run in the shell; in a pipeline at most one stage
  does (the compound command or function, else a last builtin — so `cmd | while read l; do ...; done` and
  `cmd | read x` keep their variables), the others are processes (builtins as `sh --builtin`); a second such
  stage, or `&` on one, is an error; `exit` in the in-shell stage ends that stage only (its status). Ctrl-C
  stops everything at once, loops of builtins included: the shell looks at its terminal control channel
  every 32 commands or loop turns (no system call per command) and in every wait (`read`, `sleep`, a full
  output, programs); after it, output to a pipe that is being abandoned is dropped, never waited
  for (the shell's own output gets 2 s), the status is 130 and `^C` goes to the terminal once its output is
  the shell's own again. Errors: syntax errors name what was expected; they are found when the text is
  parsed, so nothing of a script runs, even when the error (a brace limit too) is in a branch never taken;
  in a script, multi-line `-c` text or a `. FILE`, messages start `NAME: line N:`; expansion errors
  (`${N:?}`, `$((1/0))`, `set -u`, a value too large) end a script with status 1 (as bash 3.2 does for
  `$((...))`; inside `$(...)` only the substitution, its text kept); an arithmetic error in `((...))`,
  `for ((...))` or `[[ ]]`'s `-eq`... only fails that command (status 1, a message), so
  `if [[ $ans -eq 1 ]]` with bad input takes the `else` branch.
  Limits, each a clear error (never an allocation failure): 64 levels of syntactic nesting, 200 of function
  calls + substitutions + `.` files (and a stack guard), 1 MiB of script (126), of `-c` text, of
  substitution output, of here-document and of a line `read` takes (continuations included; the rest is the
  next line), 16 MiB of expanded words per command, 16 MiB of `printf` output, 4 MiB per variable and 64 MiB
  for all of them (an assignment past it fails with a message, status 1). `${N//PATTERN/}` costs value
  length × pattern length and a long literal pattern is not interruptible by Ctrl-C.
  Interactive: an unfinished construct continues on a `> ` prompt (Ctrl-C drops it) and the history keeps it
  as one line. Status: 127 not found, 126 cannot execute, 130 Ctrl-C, 128+n killed/crashed, 2 syntax or
  usage. On the serial console the shell runs a second shell in a session, so Ctrl-C (byte 0x03) follows the
  same rule as in the GUI terminal; `TERM=dumb` keeps the output plain text.
- **Tools**: `grep TEXT` (fixed strings by default; `-E` extended / `-G` basic regex, `-F`, `-e PAT` (repeatable),
  `-i -n -v -r -l -c -q -o -w -x`), `head`/`tail` (`-n N`), `wc` (`-l -w -c`), `find` (`-name PATTERN`, `-type
  f|d`), `env`, `true`, `false`, `sort` (`-r -n -f -b -u -s -t SEP` `-k N[.C][bfnr][,M[.C][bfnr]]`, stable, input
  up to 64 MiB), `uniq` (`-c -d -u -i`), `cut` (`-b/-c/-f LIST -d DELIM -s --complement`), `tr` (`-c -d -s`,
  ranges, `[:class:]`, `\n \t \NNN`; input stream only), `sed` (`-n -E/-r -i[SUFFIX] -e -f`; basic regex without
  `-E`; commands `s y p d q Q a i c = n {}` `#`, addresses N, `$`, `/re/[I]`, ranges, `0,/re/`, `addr,+N`, `!`; `s`
  flags `g p i/I N`; no hold space, branches, `N/P/D`, `r/w`), `diff` (unified, `-U N -q -r`, files up to 32 MiB,
  exit 0 same / 1 different / 2 trouble), `patch` (`-p N -R --dry-run -i FILE [FILE]`; unified diffs, several
  files, exact context then offset search, no fuzz; refuses absolute and `..` names after `-p`, no `-p`: the base
  name; each file written whole and atomically or not at all, no `.rej`; exit 1 a file failed, 2 trouble); files as
  arguments, or the input stream. Regex syntax (`vibe_text::regex`): leftmost-longest, linear time, no
  back-references, counted repeats up to 1000.
- **Archives**: `gzip [-d -c -k -f -t -n -v -q -1..-9] [FILE...]` (`FILE` <-> `FILE.gz`, input removed unless
  `-k`/`-c`, an existing output kept unless `-f`; no file: the streams), `gunzip` (= `gzip -d`), `zcat`
  (= `gzip -dc`); multi-member files decode as one, zero padding after the last member is skipped, other
  trailing bytes are a warning after all the data (status 2). `tar -c|-x|-t [-z] [-v] [-f FILE] [-C DIR]
  [--strip-components N] [NAME...]` (bundled `-czf F` or old-style `czf F`; gzip detected when reading;
  ustar + pax written, ustar/pax/GNU read; NAME: exact, directory or `*`/`?` pattern). `unzip [-l] [-o] [-q]
  [-d DIR] FILE.zip [MEMBER...]` (stored and deflated, zip64; existing files kept unless `-o`). Extraction
  rules (`user/tar/src/cli.rs`, `user/unzip/src/cli.rs`): every file is streamed (64 KiB buffers, whatever
  the expansion) to a temporary name beside its target and renamed into place when complete and checked (a
  corrupt or truncated archive, a full disk, Ctrl-C: no partial file); names that are absolute, contain `..`,
  are empty, not UTF-8 or longer than 4096 bytes are refused; links, devices, FIFOs and unknown types are
  skipped (never followed or emulated); each refusal is a message and status 1, the rest is extracted;
  permissions and owners are ignored, file times kept (directory times not: a directory cannot be opened
  for writing). Bounds: pax/GNU extended headers 256 KiB, gzip name/comment 64 KiB (1 KiB kept), zip
  central directory 16 MiB (read whole; entry count checked against it), zip entries inflated to at most
  their declared size + 1 byte; overlapping zip entries refuse the archive. No compression output to a
  terminal check (a pipe and a terminal are both channels).
- **Remote shell** (`/bin/sshd` on the pure `vibe-ssh`, whose docs hold the threat model): off by default;
  enabled by `/data/etc/sshd.conf` (`enabled = yes`, `port = 22`) or the boot argument `sshd=on|off|PORT`
  (defaults < file < command line; init starts it). One suite only: `curve25519-sha256`, `ssh-ed25519`,
  `chacha20-poly1305@openssh.com`, strict KEX required (OpenSSH >= 9.6). Public-key login only, `ssh-ed25519`
  keys from `/data/etc/ssh/authorized_keys` (re-read per connection; lines with options are refused); any
  user name. Host key `/data/etc/ssh/host_ed25519_key` (+ `.pub`), made on first start; no entropy
  source, no sshd. `ssh host` gets `/bin/sh` in a pty (Ctrl-C byte -> the Ctrl-C rule, window changes),
  `ssh host CMD` runs `sh -c CMD` on plain streams (`TERM=dumb`; its error stream is the client's stderr,
  SSH extended data; a pty has one stream) with its exit status; `env` passes `LANG`, `LC_*` and (without a
  pty) `TERM`. In a pty, Ctrl-C follows the type-ahead rule above
  (`vibe_ssh::typed`). Refused: forwarding of any kind, agent/X11, subsystems (no sftp/scp). The shell
  gets no root resource (no `poweroff`); ending a session kills `sh`, not what it started. Limits: 6
  connections, 3 authenticating (when full, a newcomer pushes out a random connection of the lowest class
  present: no identification yet, else key exchange not finished; refused if all have keys in place:
  `vibe_ssh::admit`; identification 5 s, key exchange 10 s, login
  30 s from the connection's start), 2 sessions each, 4 accepts per loop turn, `authorized_keys` read at
  the first key offered, lines about unauthenticated connections rate-limited; an idle client is probed every
  `alive_interval` s (sshd.conf, 60) and dropped after `alive_count` (3) unanswered probes. init restarts
  a crashed or killed sshd (backoff 1..16 s, 5 times; to stop it, set `enabled = no` first), not one that
  refused to start (exit 2 settings, 3 no entropy/host key/port).
  **Settings -> Remote Login** manages it with the mouse, effective at once: on/off, port, "how to connect"
  (`ssh -p PORT vibe@ADDR`, following the net watch), the host key's fingerprint (never the private key file),
  `authorized_keys` (list with fingerprints, refused lines shown, add by paste or `.pub` file, remove with a
  confirmation; private keys, also a bare OpenSSH key body, refused and never stored or logged; erased: the key
  field's buffer and undo history and the file read buffer; not reached: the compositor's clipboard, text shaped
  for display).
  `authorized_keys` is bytes for both sshd and the page: each line judged alone; a line that is not valid UTF-8
  anywhere, comment included, is refused by sshd (logged; OpenSSH would accept a Latin-1 comment) and listed as
  refused (removable) by the page. Edits re-read the file first; a removal names the line by number and exact
  bytes (changed meanwhile: nothing removed). The fingerprint shown as the server's comes from the running
  server (sshd reports its public key to init before Ready; carried in `SshdState`), never from a file; when the
  server is not running the `.pub` file is shown, labelled "from the server's last start" (sshd rewrites a missing
  or stale `.pub` at every start). The files stay the truth: the page rewrites
  `sshd.conf` with `vibe_ssh::conf::edit` (only `enabled`/`port` change, every other byte kept) and
  `authorized_keys` with `vibe_ssh::authorized` (sshd's own line rule), atomically, then asks init to reload.
  **Service control** (`vibe_rt::initctl`, init's side `initctl::manager`): init runs sshd inside its one wait
  set and owns a capability channel; holding a write-only duplicate (rights exactly `TRANSFER|WRITE|WAIT`) is
  the authority. The session gets one it may duplicate (the compositor hands it to `services` apps only), test
  boots give one to `/bin/tests`; sshd, its children, the console shell and other apps never get one. A client
  connects (`CONNECT_MAGIC` + its channel end), receives a state snapshot (`SshdState`: phase, port, open
  sessions, refusal reason as a code, the `sshd=` override) at once and after every change (coalesced per
  client: what waits is bounded by the channel's queue, the newest last), and sends `RELOAD_SSHD` (stop, start
  again, backoff reset; reloads during a start or stop are folded into one; a start that has not reported within
  15 s counts as started, so it can be stopped). sshd reports to init on a write-only status channel (`--report`: listening,
  refusal code, logged-in count; numbers only, range-checked, cut off when it floods). init's work per wake-up is
  bounded (connects, messages per client, reports); a client is dropped for its own behaviour (malformed
  messages, a queue still full after 30 s, its end closed) or when init cannot write to it (`LIMIT`, other write
  errors) or wait on it. Finding the handle: a CHANNEL startup handle with exactly those
  rights; indices 0/1 are skipped when they are READ-capable channels (streams). No snapshot within 2 s, or
  PEER_CLOSED: not managed here. Not protected by the capability: any program can write `sshd.conf` and
  `authorized_keys` (no permission bits), which applies at the next boot (keys: next connection); the
  capability only gates applying settings now. Removing a key does not end sessions already open with it.
  From the host: `cargo xtask run --ssh --ssh-key FILE.pub`, then `ssh -p 2222 vibe@127.0.0.1` (OpenSSH 10
  prints a post-quantum warning: `-o WarnWeakCrypto=no`).

## Build, run, test

```sh
cargo xtask build            # build kernel (+ userland + image when they exist)
cargo xtask run              # boot to the desktop in a QEMU window (--kbd fr, --theme dark, --tz MIN,
                             # --res 1920x1200, --scale 150,
                             # --no-net, --hostfwd tcp::8080-:80)
cargo xtask run --headless   # serial console only
cargo xtask test             # boot headless, run kernel self-tests then the userspace suite; exit code = pass/fail
cargo xtask fstest           # persistence across reboot + power-cut tests on scratch disk images
cargo xtask disk ls /        # inspect the persistent disk image (target/vibeos/disk.img) from the host
cargo xtask nbd-serve        # serve a disk image over NBD (`nbd=<ip>:<port>/<export>` boots with it as /data;
                             # boot waits 15 s for it, `nbdwait=SECS` up to 600);
                             # created and formatted when missing; `test` boots the /data kernel test against one
cargo xtask image --check    # UEFI-bootable GPT disk image target/vibeos/<profile>/vibeos.img, re-read + host tools
cargo xtask e2e              # boot headless, check screen pixels and injected input end to end
cargo xtask relay            # the agent's relay on 127.0.0.1:8787 (guest: http://10.0.2.2:8787); keys from the
                             # host's ANTHROPIC_API_KEY / DEEPSEEK_API_KEY; `run --relay` starts it with QEMU
cargo xtask run --agent-key anthropic   # store the key from the host's ANTHROPIC_API_KEY in the data disk's secret
                             # store (the image then holds it in clear); the launcher's Agent calls the API directly
cargo xtask screenshot F.png # boot headless, optionally inject input (--script "move 10 20; click; type hi"), dump a PNG
cargo xtask run --ssh [PORT] --ssh-key FILE.pub   # + sshd, 127.0.0.1:PORT (2222) forwarded; authorizes FILE.pub
                             # in the data disk (target/vibeos/disk.img unless --disk)
cargo xtask e2e --only ssh   # the host's OpenSSH client against the guest's sshd (two boots; skipped without ssh)
cargo test -p vibe-gfx       # host unit tests for pure libraries (same for vibe-ui, vibe-wm, vibe-term, vibe-proto,
                             # vibe-fs, vibe-apfs, vibe-net, vibe-brcm, vibe-bt, vibe-http, vibe-json, vibe-html, vibe-agent, vibe-crypto, vibe-ssh,
                             # vibe-tls, vibe-flate, vibe-archive, vibe-text, vibe-audio; `-p sh` the shell's parser and patterns,
                             # `-p vibe-rt` the runtime's pure parts: paths, environment encoding, line editor;
                             # `-p gzip`, `-p tar`, `-p unzip` the tools' options and names)
cargo test -p vibe-flate --release -- --ignored      # + 2M mutations, host gzip and python3 zlib both ways, ratio and speed
cargo test -p vibe-archive --release -- --ignored    # + 1M mutations, host bsdtar/GNU tar both ways, zip, python3 zip64
cargo test -p vibe-crypto --release -- --ignored     # + RFC 7748's 10^6 iterations, python3/ssh-keygen/sshd interop
cargo test -p vibe-ssh --release -- --ignored        # + the host's OpenSSH client against the library (MiBs, re-keys)
cargo test -p vibe-tls --release -- --ignored --test-threads 1   # + openssl s_server on 127.0.0.1 (each suite and
                             # key type, HRR, KeyUpdate both ways, large transfers, TLS 1.2-only, bad chains) and the
                             # X.509 corpus regenerated live (OpenSSL 3+, python3; throw-away keys under target/)
```

`cargo xtask <cmd> --tcg` forces software emulation; `--release` selects the release profile; `--uefi` boots
through EDK2 from the disk image; `--no-rng` boots without virtio-rng (the CSPRNG must fail closed);
`--gpu virtio|ramfb|none` picks the display device; `--ca-bundle FILE` picks the CA bundle the image's trust
store is built from; `--bus pci` puts the
virtio devices on PCI (`--bus mixed`: some on each bus).
`--brcm-fw DIR` on `build`/`run`/`image` packs n61 BCM4345 firmware from that external directory into the image only.
`run`/`build`/`screenshot` ship the production kernel and an image without `/bin/tests`; `test`/`e2e`/`fstest`
(or `--selftest`) use the test configuration: kernel `selftest` feature (self-tests, `gfxdemo`) and `/bin/tests`.
Every QEMU boot gets a virtio-net NIC on QEMU user networking (guest 10.0.2.15, host = 10.0.2.2) unless `--no-net`.
Network tests are hermetic: `test` and `e2e` start small servers on the host's 127.0.0.1 (`xtask/src/netserve.rs`:
HTTP routes, TCP/UDP echo, DNS) and pass their ports as `nettest=`; tests needing them say `skipped` without them.
With OpenSSL 3+ on the host, `openssl s_server` peers (`xtask/src/tlsserve.rs`, ports as `tlstest=`) serve HTTPS with
a throw-away CA under `target/tls-test/` that the test image trusts (its `/etc/hosts` maps `tls.test`, `x.wild.test`,
`other.test` to 10.0.2.2). Nothing reaches the Internet or the host's DNS. `/bin/web` and the agent's `fetch` are tested
against netserve's `/web/...` pages (an article, tag soup, a forged end-of-page marker, redirects to loopback and to
another host, a page beyond the body limit, windows-1252, gzip good, truncated, corrupt, fake and expanding, control
characters); the default must refuse 10.0.2.2 itself. The agent's
tests use a scripted fake model server in both wire formats (`xtask/src/fakemodel.rs`, `agenttest=PORT`) and, for the
direct path, the same server behind real TLS 1.3 (`xtask/src/tlsfront.rs`, `agenttls=PORT`: one `openssl s_server
-quiet` per connection as a byte pipe, the guest's `tls.test`); `test` stores fresh fake keys bound to it in the test disk and afterwards checks that
they reached only the front, in their provider's header, and appear in no serial line and no file of the disk but
their records; a second front (`agenttls2=`) is certified by a CA the image does not trust (the test installs it as a
user certificate: no key may reach it), and no request to any fake server may carry the `LEAKMARK` input the tests type
after a key prompt. No test uses a real API key.

The agent (`/bin/agent`, launcher entry "Agent") reaches the model in one of two ways (`vibe_agent::config::choose_route`):
**directly** over HTTPS with an API key kept in the protected secret store (`/data/.secrets/anthropic|deepseek`,
format `vibe_agent::keystore`: version, provider, origin, key), or through the **relay** on the host, which holds the
keys and forwards over HTTPS with the host's curl. An `endpoint` (agent.conf or `--endpoint`; always `http://`) means
the relay, even with a stored key (the agent then says the key is not used). Otherwise, when the agent holds the
store's capability (only the launcher's Agent entry gives it: compositor -> `/bin/terminal` -> `/bin/agent`, which
keeps it reduced to exactly `SECRETS`, so no child can receive it) and a key is stored for the provider (configured,
implied by the model, else the only stored one, Anthropic if both), it calls the origin stored with the key and
nothing else: `https://api.anthropic.com` (`x-api-key`, `anthropic-version`) or `https://api.deepseek.com`
(`/chat/completions`, `Authorization: Bearer`) unless a custom `https://host[:port]` was stored deliberately.
Certificates are checked against the image's roots only (`/etc/ssl/roots.bin`; never `/data/etc/ssl/certs`, which
any program can write); a 3xx is refused, never followed; no entropy or no clock fails closed. The key is read from
the store per request, copied once into an erasing buffer, and never printed, logged, put in an argument, an
environment or the session file (`status` shows the origin and the first 8 hex digits of its SHA-256; error bodies
are redacted). It gets there by `/key set anthropic|deepseek [https://host[:port]]` in a session (hidden input;
`/key status`, `/key remove`; `agent key ...` on the command line, with the capability only) or from the host:
`cargo xtask run --agent-key anthropic|deepseek [--agent-origin URL]` reads `ANTHROPIC_API_KEY`/`DEEPSEEK_API_KEY`
then and writes the record into the data disk image (which then holds the key **in clear** on the host: xtask sets
the file's mode to 0600; copies and backups carry the key; `xtask disk cat/get/mv` refuse the store; refused with the
test configuration). At the hidden prompt, everything after the line that ends it (a second pasted line, what follows a
Ctrl-C, the rest of a paste split across messages) is erased and dropped until the input has been quiet for 250 ms; a
bracketed paste is taken whole. Without the capability (a terminal, SSH, the serial console) the agent uses the relay.
Not protected: the host's disk image, the running agent's memory, the terminal and compositor the key is typed
through, a **pasted key, which stays in the compositor's clipboard where other GUI apps can read it** (type it, or use
`--agent-key`), fragments of the key a server might echo (`redact` replaces the exact whole key only), a program
writing `agent.conf` (it can switch the agent to a relay: the key is then not used, but the conversation goes
there). The provider comes from `/data/etc/agent.conf` (`provider`, `endpoint`, `model`,
`max_tokens`, `effort`; `fallbacks = on` enables Anthropic's beta server-side refusal fallback, off by default) or,
when unset, from the stored keys or the relay's `GET /status`. Sessions: `/data/agent/sessions/*.jsonl`.

The agent's **`fetch`** tool (`url`, `offset`, `max`, `raw`) reads a web page as text through the same code as
`/bin/web` (`user/web/src/lib.rs`: one GET, `Accept-Encoding: gzip` decoded as it streams, a generic User-Agent, no
cookies, credentials or referrer; 30 s in all, DNS included, 10 s to connect, 5 redirects, 4 MiB of body received and 4
MiB decoded; a damaged gzip body is an error, never a short page; Ctrl-C stops it between steps; http and https with the
system trust store; never the secret store or the direct-HTTPS code). It is `Permission::Network`: every call asks with
the full URL; "always" approves that **origin** (scheme, host, port) for the session; `--yes` does not cover it (with
`-p`, only `--fetch-origin URL` origins are fetched). Every approval question (write, edit, run, fetch, the key store's
confirmations) is answered by a whole line typed after it is shown: `y`/`yes`, `a`/`always`, `n`/`no`, then Enter;
anything else, and any bracketed paste whatever it holds, is refused and the question asked again. Before it is shown,
input typed ahead is dropped and input must be quiet for 250 ms (a paste or a line still arriving is dropped with it).
Addresses are checked where they are connected to, every redirect hop included: loopback, private, CGNAT, link-local,
benchmarking, documentation, multicast, broadcast, reserved and the machine's own addresses are refused unless
agent.conf `fetch_private = ADDR[:PORT], ...` (or `--fetch-private`) lists them, and the relay's configured address and
port never ("this address is not allowed"); numeric host forms other than dotted quads (`2130706433`, `0x7f.1`, `127.1`)
are refused. A redirect to another origin is not followed (so "always" cannot be widened by an open redirect): the
result shows its target inside the frame, as data. The result is framed as untrusted data between `--- BEGIN/END WEB
PAGE <random nonce> ---` lines: outside them only fixed text, numbers and the URL as approved; everything the response
decided (final URL, type, charset, title, text, links, notes, redirect target) is inside. The random nonce is the
boundary (a page does not know it); a neutraliser is a second line that catches the common lookalike markers (whitespace
and dash runs, fullwidth forms, case, the nonce itself) and is not complete (other punctuation between the words, other
scripts' letters, combining accents pass it). Not protected: what the user approves (a URL can carry data out; the
prompt tells the model never to put file contents or secrets in one), a page's content steering the model's answers
(text hidden by CSS classes reaches the model too), a `fetch_private` entry (it allows whatever name resolves to that
address), the relay under another address or name than the configured endpoint, a weak nonce without an entropy source
(then only `http://` is fetched and neutralising is the only defence), and `run`, which with `--yes` can reach the
network with curl or web.

## Conventions

- Rust 2024, `rustfmt` defaults, `cargo clippy` clean. Modules small and named after what they own.
- Errors are values (`Result<T, Error>`); kernel panics only on broken invariants, never on bad user input.
- Log through the kernel `log` macros (`info!`, `warn!`, `debug!`) — never raw UART writes outside the
  console driver.
- Comments explain *why* (hardware quirks, invariants), not what the next line does.
- Keep binaries small: no formatting machinery in hot paths, no generic bloat, check sizes when in doubt.

## Working here as an agent

- Read this file and the code you depend on before writing. Do not re-architect outside your brief;
  if the brief conflicts with reality, say so in your report instead of improvising a redesign.
- Test in QEMU yourself (always with a timeout so a hung guest cannot hang you) under **both HVF and TCG**,
  in the dev and the release profile (`cargo xtask test` and `cargo xtask test --release`): optimized code
  is laid out differently (spills, inlining, timing), and some tests see only that build's behaviour.
- Finish with a short report: what works (and how you verified it), what does not, public APIs others
  will build on, and anything surprising you learned about QEMU/the platform.
