# REPORT-B02: `vibe-bt` — Pure Bluetooth Host Library (Phase 1)

## 1. Files Changed

### New crate `libs/bt` (10 files — exact brief ceiling, zero `.hcd` blobs in repo)
- `libs/bt/Cargo.toml` — `vibe-bt` package (`edition = 2024`, zero external dependencies).
- `libs/bt/src/lib.rs` — `#![no_std]`, `#![forbid(unsafe_code)]`, `extern crate alloc`, shared `Error`, `BdAddr` (little-endian wire order with BE helpers), and checked little-endian readers.
- `libs/bt/src/h4.rs` — HCI UART Transport Layer (H4) encoder and bounded streaming `H4Decoder` with garbage resynchronization (replays header bytes after a bogus oversized ACL length so embedded valid frames are recovered).
- `libs/bt/src/hci.rs` — HCI command encoders (Classic Link Control, Controller & Baseband, Informational Parameters, LE Scan, SSP/PIN/Link-Key replies, raw vendor commands), event decoders (all 3 Inquiry Result formats, Connection/Disconnection, Command Complete/Status, Number Of Completed Packets, Remote Name Complete, LE Meta Advertising Report, all SSP/PIN/Link-Key events), and return-parameter parsers (`LocalVersion`, `BufferSize`, `BD_ADDR`). `ExtendedInquiryResult` is boxed to keep `Event` (~32 B) and `HostEvent` (~48 B) compact.
- `libs/bt/src/hcd.rs` — Broadcom PatchRAM `.hcd` streaming/validating parser (`HcdIter`, `parse_hcd`), caller-driven `PatchramLoader` state machine (`0xFC2E` Download_Minidriver -> settle -> `0xFC4C` Write_RAM records -> `0xFC4E` Launch_RAM -> settle -> `0x0C03` HCI Reset), vendor `Update_Baudrate` (`0xFC18`) command builder, and pure n61 module selector (`MUR`/`TDK`/`USI` -> `BCM.apple,n61-{MUR,TDK,USI}.hcd`).
- `libs/bt/src/pairing.rs` — Secure Simple Pairing (`JustWorks` and `NumericComparison`) and legacy PIN responder (`PairingHandler`), `LinkKeyStore` trait for caller-managed persistence, and bounded `MemoryLinkKeyStore`.
- `libs/bt/src/host.rs` — Pure `Host` state machine: power-on bring-up (Reset -> optional PatchRAM -> optional baud update -> Local Version -> BD_ADDR -> Buffer Size -> Event Mask -> SSP Mode), inquiry lifecycle, bounded connection table (`MAX_CONNECTIONS = 16`), HCI command credit tracking, and ACL flow control (`Read_Buffer_Size` credits decremented on TX, restored by `Number_Of_Completed_Packets` and reclaimed on `Disconnection_Complete`).
- `libs/bt/src/l2cap.rs` — Bounded per-handle `AclReassembler` and `fragment_pdu`, L2CAP Basic Mode signaling codec (`Command_Reject`, `Connection`, `Configuration` with MTU option `0x01`, `Disconnection`, `Echo`, `Information`), well-known PSMs (`SDP = 1`, `HID_CONTROL = 17`, `HID_INTERRUPT = 19`), and `L2capManager` channel state machine.
- `libs/bt/src/hid.rs` — Classic Bluetooth HID Boot Protocol (`SET_PROTOCOL(Boot)` = `0x70`, `GET_PROTOCOL` = `0x60`, `HANDSHAKE`, `DATA|INPUT` `0xA1` + Report IDs `0x01` Keyboard / `0x02` Mouse), stateful key/button diffing with `ErrorRollOver` (`[0x01; 6]`) handling, and translation to Linux evdev scan codes matching `kernel/src/drivers/input.rs`, `vibe_abi::input`, and `vibe_wm::keymap::evdev`.
- `libs/bt/tests/bt_integration.rs` — Host integration test suite (11 tests covering golden wire bytes, H4 garbage resync, PatchRAM happy path/timeout/truncation, L2CAP bad-length rejection and signaling, SSP + `LinkKeyStore` + ACL flow control, end-to-end scripted fake keyboard/mouse session, and optional real `.hcd` verification via `VIBE_BT_FW_DIR`).

### Workspace & documentation updates
- `Cargo.toml` — Added `"libs/bt"` to workspace `members` (nothing else modified).
- `Cargo.lock` — Automatically updated by Cargo with the 4-line `[[package]] name = "vibe-bt"` entry.
- `CLAUDE.md` — Added `libs/bt/` layout line, `bt` to the pure-library list, and `vibe-bt` to the host-test command list.
- `REPORT-B02.md` — This report.

No kernel code, no other libraries (`libs/net`, `libs/brcm`, `libs/crypto`, `libs/abi`), and no `.hcd` firmware binaries were touched or added.

---

## 2. Specification & Hardware Data Provenance

### Bluetooth Core Specification v5.4
| Area | Spec Reference | Facts Used |
| --- | --- | --- |
| `BD_ADDR` byte order | Vol 2, Part B, Sec 1.2 | 48-bit little-endian wire order (`bytes[0]` LSB .. `bytes[5]` MSB) |
| Secure Simple Pairing | Vol 2, Part C, Sec 4.2.7 | Controller performs ECDH/key derivation; host exchanges IO capability, confirmation, and stores link keys |
| L2CAP CIDs & Basic Mode | Vol 3, Part A, Sec 2.1, 3.1 | CID `0x0001` Signaling, `0x0002` Connectionless, `>= 0x0040` dynamic; 4-byte Basic header (`length: u16 LE`, `cid: u16 LE`) |
| L2CAP Signaling | Vol 3, Part A, Sec 4.1–4.11 | Codes `0x01..=0x0B` (`Command_Reject`, `Connection`, `Configuration`, `Disconnection`, `Echo`, `Information`), multi-command packing in one Signaling PDU, result codes |
| L2CAP MTU & Options | Vol 3, Part A, Sec 5, 5.1 | Option `0x01` MTU (2 bytes LE), default 672, minimum 48; bit 7 (`0x80`) hint flag |
| H4 UART Transport | Vol 4, Part A, Sec 2 | Packet indicators `0x01` Command, `0x02` ACL, `0x03` SCO, `0x04` Event |
| HCI Packet Formats & Arrayed Params | Vol 4, Part E, Sec 5.2, 5.4.1–5.4.4 | Little-endian fields; interleaved arrayed parameters (`A[0], B[0], A[1], B[1]...`); 3-byte cmd header, 4-byte ACL header (`handle[0..11]`, `PB[12..13]`, `BC[14..15]`, `len: u16`), 3-byte SCO header, 2-byte event header |
| HCI Flow Control | Vol 4, Part E, Sec 4.1, 4.4 | `Num_HCI_Command_Packets` command credits; `Read_Buffer_Size` ACL credits restored by `Number_Of_Completed_Packets` and flushed on disconnect |
| Link Control Commands | Vol 4, Part E, Sec 7.1.1, 7.1.2, 7.1.5, 7.1.6, 7.1.8–7.1.13, 7.1.19, 7.1.29–7.1.31, 7.1.36 | OGF `0x01`: `0x0401`, `0x0402`, `0x0405`, `0x0406`, `0x0409..=0x040E`, `0x0419`, `0x042B..=0x042D`, `0x0434`; GIAC LAP `0x9E8B33` |
| Controller & Baseband Commands | Vol 4, Part E, Sec 7.3.1, 7.3.2, 7.3.18, 7.3.59 | OGF `0x03`: `Set_Event_Mask` (`0x0C01`, bit layout), `Reset` (`0x0C03`), `Write_Scan_Enable` (`0x0C1A`), `Write_Simple_Pairing_Mode` (`0x0C56`) |
| Informational Parameters | Vol 4, Part E, Sec 7.4.1, 7.4.5, 7.4.6 | OGF `0x04`: `Read_Local_Version_Information` (`0x1001`), `Read_Buffer_Size` (`0x1005`), `Read_BD_ADDR` (`0x1009`) |
| LE Controller Commands | Vol 4, Part E, Sec 7.8.10, 7.8.11 | OGF `0x08`: `LE_Set_Scan_Parameters` (`0x200B`), `LE_Set_Scan_Enable` (`0x200C`) |
| HCI Events | Vol 4, Part E, Sec 7.7.1–7.7.5, 7.7.7, 7.7.14, 7.7.15, 7.7.19, 7.7.22–7.7.24, 7.7.33, 7.7.38, 7.7.40–7.7.42, 7.7.45, 7.7.65, 7.7.65.2 | Event codes `0x01..=0x05`, `0x07`, `0x0E`, `0x0F`, `0x13`, `0x16..=0x18`, `0x22`, `0x2F`, `0x31..=0x33`, `0x36`, `0x3E` (subevent `0x02`) |
| Error Status Codes | Vol 1, Part F, Sec 1.3 | `0x00` Success, `0x01..=0x18` standard status values |

### Bluetooth HID Profile & USB HID Specifications
- **Bluetooth HID Profile v1.1.1, Sec 7.4 & Sec 7.5.1 (Table 7.12)**: PSMs `0x0011` (17, Control) and `0x0013` (19, Interrupt), transaction headers (`0x0x` `HANDSHAKE`, `0x60` `GET_PROTOCOL`, `0x70`/`0x71` `SET_PROTOCOL` Boot/Report, `0xA1` `DATA|INPUT`), Boot Report IDs `0x01` (Keyboard) and `0x02` (Mouse).
- **USB HID 1.11, Appendix B.1 & B.2, Sec 8.3**: 8-byte Boot Keyboard report (`[mods, reserved, k0..k5]`, `[0x01; 6]` `ErrorRollOver` phantom state) and 3-byte (+ optional wheel) Boot Mouse report (`[buttons, dx, dy, (wheel)]`).
- **USB HID Usage Tables v1.12, Sec 10**: Keyboard/Keypad Page `0x07` usage IDs mapped to Linux evdev scan codes matching `libs/abi/src/lib.rs` and `libs/wm/src/keymap.rs`.

### Broadcom Hardware Facts (from Linux `btbcm` / `hci_bcm` & n61 DT — facts only, zero GPL code)
- Vendor HCI opcodes (OGF `0x3F`):
  - `0xFC18`: `Update_Baudrate` — 6-byte payload `[0x00, 0x00, baud: u32 LE]`.
  - `0xFC2E`: `Download_Minidriver` — 0-byte payload, followed by ~50 ms settle delay.
  - `0xFC4C`: `Write_RAM` — `[addr: u32 LE, data...]` (<= 255 bytes total payload).
  - `0xFC4E`: `Launch_RAM` — `[entry_addr: u32 LE]`, followed by ~250 ms settle delay and standard `HCI_Reset` (`0x0C03`).
- `.hcd` record format: packed HCI commands `[opcode: u16 LE, param_len: u8, payload[param_len]]` with no H4 indicator byte.
- iPhone 6 (n61) BCM4345B0 firmware filenames per module: `BCM.apple,n61-{MUR,TDK,USI}.hcd`; DT node `&serial1` (`apple,n61-bcm4345b0-bt`) runs at initial `current-speed = 115200` with RTS/CTS.

---

## 3. Verification (`Medido`)

All builds and tests were executed in WSL via `/mnt/c/Users/RobertoQ/AppData/Local/Temp/claude/s/466710745175/scratchpad/wsl-run.sh` after the final source edit:

| Command | Status | Result |
| --- | --- | --- |
| `cargo clippy -p vibe-bt --all-targets -- -D warnings` | **Medido: PASS** (`exit=0`) | Zero warnings, zero errors |
| `cargo test -p vibe-bt` (without `VIBE_BT_FW_DIR`) | **Medido: PASS** (`exit=0`) | 11 passed, 0 failed (real `.hcd` test skipped cleanly when env unset) |
| `env VIBE_BT_FW_DIR=/mnt/g/Dev/Projects/vibeOS/firmware/n61/lib/firmware/brcm cargo test -p vibe-bt` | **Medido: PASS** (`exit=0`) | 11 passed, 0 failed — parsed and ran `PatchramLoader` over all 3 real n61 `.hcd` files (`MUR`: 88,930 B; `TDK`: 88,923 B; `USI`: 88,923 B; each 498 records: 497 `0xFC4C` + final `0xFC4E`) |
| `env VIBE_BT_FW_DIR=/mnt/g/Dev/Projects/vibeOS/firmware/n61/lib/firmware/brcm cargo test -p vibe-bt --release` | **Medido: PASS** (`exit=0`) | 11 passed, 0 failed (0.03s) |
| `cargo build -p vibe-bt --target aarch64-unknown-none-softfloat` | **Medido: PASS** (`exit=0`) | `#![no_std]` library compiles cleanly for the kernel target |
| `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat` | **Medido: PASS** (`exit=0`) | Workspace kernel build intact |

**Pendiente (out of scope for B-02)**:
- On-device UART hardware bring-up on iPhone 6 (`&serial1`, RTS/CTS, `shutdown-gpios`, `device-wakeup-gpios`) belongs to task **B-01**.
- Full QEMU `cargo xtask test --tcg` was not run because zero kernel or userspace code changed.

---

## 4. Open Risks & Phase 2 Notes

1. **High UART baud rates (> 3 Mbps)**: Broadcom controllers typically require `Write_UART_Clock_Setting` (`0xFC45`, 48 MHz clock) prior to `Update_Baudrate` (`0xFC18`) when targeting speeds above 3,000,000 bps. At 115,200 bps through 3,000,000 bps, `0xFC18` alone is sufficient; B-01 should stay <= 3 Mbps unless `0xFC45` is added.
2. **HID Boot Protocol vs Report Protocol**: Some modern Bluetooth keyboards/mice only emit reports in Report Protocol mode or use non-boot Report IDs; Phase 1 intentionally implements Classic HID Boot Protocol only per the brief. SDP discovery (PSM 1) and HID Report Descriptor parsing are natural Phase 2 additions.
3. **Link key persistence security**: `vibe-bt` intentionally delegates storage to the `LinkKeyStore` trait. When integrated into the kernel/userspace, link keys should be persisted via `/data/.secrets` rather than a world-readable file on `/data`.
4. **H4 resynchronization**: While idle or after an oversized ACL length error, `H4Decoder` resynchronizes cleanly on garbage; however, because H4 has no frame checksum (hardware RTS/CTS is mandatory per Vol 4, Part A, Sec 3), a random `0x04` byte inside line noise followed by a small length byte could transiently consume up to `2 + 255` bytes before resyncing if UART flow control is misconfigured in B-01.
5. **No LE GATT / SMP / A2DP**: Explicitly out of scope for Phase 1.
