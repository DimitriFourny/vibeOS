# W-04 Report: Multi-Interface Support in `vibe-net`

Worktree: `G:\Dev\Projects\vibeOS\wt\w04-net-multi` (uncommitted; only `libs/net/` modified).

## Files Changed
- `libs/net/src/lib.rs`: exported `IfaceId`, `MAX_IFACES`, `DEFAULT_METRIC`, and `RouteEntry`, and updated crate-level documentation.
- `libs/net/src/stack.rs`: replaced single-interface state with up to `MAX_IFACES = 4` Ethernet interfaces (`Iface`) plus loopback, added connected + metric-ordered default routing, weak host model receive, per-interface ARP/DHCP/counters/MTU, runtime `add_iface`/`remove_iface`, unified earliest `next_deadline()`, and kept the entire single-interface API intact as a thin layer over `IfaceId(0)`.
- `libs/net/tests/multi_iface.rs` (new): host integration tests covering two-subnet ARP/DHCP isolation, ping/TCP on both interfaces, metric preference and link-down failover, runtime interface removal with open sockets, loopback preservation, weak host model receive, and `IfaceInfo`/`routes()` reporting.

No files outside `libs/net/` were modified, and no existing `vibe-net` tests were altered.

## What and Why
1. **Per-interface state (`IfaceId`, `MAX_IFACES = 4`):**
   - Each interface slot (`0..4`) owns its own `MacAddr`, `mtu`, `link_up`, `metric` (default `100`), IPv4 address/prefix, gateway, DNS, `AddrMode`, `dhcp::Client`, `arp::Cache`, `arp_out` queue, and per-interface `Counters`.
   - `add_iface(mac, mtu) -> Result<IfaceId, Error>` validates unicast MAC and MTU (`68..=1500`) and allocates the lowest free slot (`NoBuffers` when full).
   - `remove_iface(id)` drops routes and interface-pinned queued control/ARP state, detaches ARP waiters (re-routing if another route exists, otherwise failing `SynSent` with `NetDown`), and fails every open socket bound to the removed address (TCP connections, idle/listening TCP sockets bound to that IP, UDP/ping sockets) with `Error::NetDown` and `hangup = true` (`PEER_CLOSED`-style).
   - Memory bound: compile-time `assert!(size_of::<Iface>() <= PAGE)` plus bounded per-interface collections (`arp` entries ≤ 1280 B, pending ≤ 768 B, `arp_out` ≤ 896 B) ensure no allocation exceeds one 4 KiB page per interface.
2. **Routing, source selection, and weak host model:**
   - `route(dst)` resolves: (1) loopback (`127.0.0.0/8` or any configured interface address), (2) limited broadcast, (3) connected routes across link-up interfaces by `(longest prefix, lowest metric, lowest IfaceId)`, (4) default routes across link-up configured interfaces with a gateway by `(lowest metric, lowest IfaceId)`.
   - `route_on(id, dst)` pins per-interface DHCP traffic (broadcast DISCOVER/REQUEST and unicast RENEW) to its own interface.
   - `source_for(dst, route)` selects the outgoing interface's IPv4 address unless the socket is explicitly bound.
   - Receive implements the **weak host model** (documented in `stack.rs`): L2 MAC filter, ARP, and DHCP are isolated per interface, while IPv4 packets addressed to any configured interface's IP are accepted on any interface and replies route normally via the routing table.
3. **Driver I/O & single-interface compatibility:**
   - Added `ingest_on`, `transmit_on`, `process_on`, `process_all`, `has_output_on`, `start_dhcp_on`, `configure_static_on`, `set_link_on`, `set_dns_on`, `set_metric`, `iface_info`, `ifaces`, `iface_addr`, and `routes`.
   - `transmit_on(id, link, now)` flushes `id`'s ARP, drains loopback, sends only control/TCP packets routed to `id`, and leaves packets for other interfaces queued without spinning.
   - `next_deadline()` returns the single earliest deadline across all sockets and all interfaces (ARP + DHCP) without polling.
   - Extended `IfaceInfo` with `id: IfaceId` and `metric: u32`.
   - Existing single-interface methods (`ingest`, `transmit`, `process`, `start_dhcp`, `configure_static`, `set_link`, `set_dns`, `info`, `addr`, `has_output`) remain unchanged wrappers over `IfaceId(0)`.

## Verification (WSL via `wsl-run.sh`)
All commands run inside `/mnt/g/Dev/Projects/vibeOS/wt/w04-net-multi`:

- `cargo clippy -p vibe-net --all-targets -- -D warnings`: **PASS** (`exit=0`, 0 warnings; log `w04-clippy.log`).
- `cargo test -p vibe-net`: **PASS** (`exit=0`, **63 passed, 0 failed, 1 ignored** — 58 existing tests unchanged + 5 new multi-interface tests; log `w04-test-debug.log`).
- `cargo test -p vibe-net --release`: **PASS** (`exit=0`, **63 passed, 0 failed, 1 ignored**; log `w04-test-release.log`).
- `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat`: **PASS** (`exit=0`, zero kernel changes; log `w04-kernel-build.log`).
- `cargo xtask test --tcg --timeout 300 --append "test=net utest=net"`: **PASS** (`exit=0` in 29.13 s — **6/6 kernel `net::tests::*`** including `net_works_without_large_free_blocks` and **20/20 userspace `net::*`/`soak::net`** tests; log `w04-xtask-net.log`).
- `cargo xtask test --tcg --timeout 900` (full unfiltered suite): **FAIL on pre-existing TCG host-jitter test** (`test::irqoff::vmo_drop_keeps_interrupts_open`, 10.26 ms IRQ-off in `kernel/src/mm/frame.rs:264` under WSL2 TCG; `eth0` DHCP succeeded in 16.9 ms before the panic; not retried per rules; log `w04-xtask-test.log`).

## Open Risks
- **Port namespaces remain host-wide (`BTreeMap<u16, u16>`):** two sockets cannot bind the same port number on two different interface IPs simultaneously (wildcard `0.0.0.0:port` listens on all interfaces, or distinct ports per IP). If W-05 or userspace needs per-IP port reuse (`SO_REUSEADDR`-style), `tcp_listen`/`udp_ports` can be keyed by `(IpAddr, u16)` in a follow-up.
- **Full unfiltered QEMU suite under TCG:** `test::irqoff::vmo_drop_keeps_interrupts_open` hit Windows/WSL2 host scheduling jitter (> 10 ms) in `mm/frame.rs`; all 26 kernel+userspace network tests in QEMU passed cleanly (`w04-xtask-net.log`).
- **Kernel multi-NIC wiring (W-05):** `Stack::info()` continues to expose `self.counters` (stack-wide) for `IfaceId(0)` compatibility, whereas `iface_info(id)` / `ifaces()` expose per-interface counters (`rx_*`, `tx_*`, `fragments_dropped`, `arp_failures`); W-05 should consume `ifaces()` / `process_all()` / `ingest_on()` when bringing up USB ECM + BCM4345 Wi-Fi simultaneously.
