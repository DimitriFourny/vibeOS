# W-02 Report: `vibe-brcm` (BCM4345 FullMAC PCIe Protocol, Phase 1)

## Files Changed

### New files (`libs/brcm/`, 7 files — within the 10-file limit)
- `libs/brcm/Cargo.toml`: `vibe-brcm` crate manifest (`no_std` + `alloc`, zero third-party or workspace dependencies).
- `libs/brcm/src/lib.rs`: `#![no_std]` + `#![forbid(unsafe_code)]`, shared `Error` enum, and bounds-checked little/big-endian slice helpers.
- `libs/brcm/src/nvram.rs`: NVRAM text parser (LF/CRLF, `#` comments, blank lines, duplicate keys with last-wins semantics), Broadcom binary NVRAM serializer (double-NUL, 4-byte alignment, trailing complement length token word), pure `select_nvram_file` selector with documented fallback hierarchy, and unit tests including `VIBE_BRCM_FW_DIR` real-file checks.
- `libs/brcm/src/chip.rs`: Backplane constants, AI EROM enumeration, CR4 TCM bank sizing, `Backplane` and `TcmWriter` traits, and non-blocking `BringUp` state machine (`PollAfterMs` / `Ready`) with `FakeBackplane` tests (happy path + random-seed footer, missing CR4 core, firmware too large, timeout).
- `libs/brcm/src/shared.rs`: Bounds-checked parsers for PCIe `SharedInfo` (versions 5..=7), `RingInfo`, and `ConsoleInfo`, rejecting unsupported versions, truncated buffers, and out-of-bounds chip RAM pointers.
- `libs/brcm/src/msgbuf.rs`: Zero-allocation, zero-`unsafe` encoders/decoders for `CommonHdr`, `CompletionHdr`, `IoctlReq`, `IoctlAck`, `IoctlCmplt`, `RxBufPost` (RX/event/ioctl-resp post), `RxCmplt`, `TxPost`, `TxStatus`, `FlowRingCreate`, `FlowRingDelete`, `FlowRingCmplt`, `WlEvent`, `RingDesc`, `RingIndices` wrap-around arithmetic, and `RequestIdAlloc`.
- `libs/brcm/src/ioctl.rs`: `WLC_*` command numbers, zero-allocation iovar encoders (`country`, `bss`, `sup_wpa`, `cur_etheraddr`, `join`, `escan`, `wsec_pmk`), `BssInfo::parse` (including RSN IE 48 and WPA IE 221 OUI `00:50:f2:01`), `EscanResult::parse`, and `FwEvent::parse` (`0x886c` Broadcom event frames).

### Modified existing files
- `Cargo.toml`: Added `"libs/brcm"` to `workspace.members` (no other edits).
- `Cargo.lock`: Updated automatically by Cargo to add the `vibe-brcm` package entry.
- `CLAUDE.md`: Added `libs/brcm/` to the Layout block, `brcm` to the pure libraries list, and `vibe-brcm` to the host test commands list.
- `REPORT-W02.md`: This report.

No firmware or NVRAM files were copied into the repository.

## What and Why

Phase 1 delivers `vibe-brcm` as a pure, host-testable library (`#![no_std]`, `alloc` only for NVRAM/bring-up, `#![forbid(unsafe_code)]`, zero hot-path allocations) encapsulating all BCM4345 FullMAC PCIe wire formats and state machines needed by the upcoming phase-2 kernel PCIe driver:
- All protocol structures validate lengths, offsets, versions, and chip RAM bounds and return `Result<_, Error>` rather than panicking on malformed input.
- `BringUp` separates hardware register/TCM access (`Backplane`, `TcmWriter`) and waiting (`BringUpStep::PollAfterMs`) from OS timers and MMIO so the entire firmware/NVRAM/seed load sequence is tested deterministically against `FakeBackplane`.

## Verification (WSL via wrapper)

All commands were executed after the final edit inside WSL using `/mnt/c/Users/RobertoQ/AppData/Local/Temp/claude/s/466710745175/scratchpad/wsl-run.sh`:

1. `cargo test -p vibe-brcm`
   - Result: **exit 0** (`22 passed; 0 failed; 0 ignored`, `0 doc-tests`).
2. `VIBE_BRCM_FW_DIR=/mnt/g/Dev/Projects/vibeOS/firmware/n61/lib/firmware/brcm cargo test -p vibe-brcm`
   - Result: **exit 0** (`22 passed; 0 failed; 0 ignored`; `parse_real_nvram_files_when_env_set` parsed and verified all 11 real `.txt` NVRAM files in the firmware directory: >50 keys, 4-byte alignment, double-NUL termination, and valid trailing token word).
3. `cargo clippy -p vibe-brcm --all-targets -- -D warnings`
   - Result: **exit 0** (no warnings).
4. `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat`
   - Result: **exit 0** (workspace kernel build succeeds cleanly).

## Protocol Facts Referenced from Linux `brcmfmac` (ISC License)

All code was written from scratch in Rust. Only protocol constants, offsets, and sequences were taken from Linux `drivers/net/wireless/broadcom/brcm80211/brcmfmac/` (ISC):

- `firmware.c`:
  - NVRAM binary serialization: NUL-separated `key=value\0` pairs, double-NUL terminator, 4-byte NUL padding, and 32-bit LE length token word `((!words & 0xFFFF) << 16) | (words & 0xFFFF)` where `words = padded_len / 4`.
- `chip.c` and `chipcommon.h`:
  - `SI_ENUM_BASE = 0x1800_0000`, `CC_CHIPID = 0x0000`, `CC_EROMPTR = 0x00FC`.
  - AI EROM tag formats (`EROM_VALID`, `EROM_END`, `EROM_TAG_CI`, `EROM_TAG_MP`, `EROM_TAG_ADDR`, slave/wrapper address types, 64-bit `AG32` and size-descriptor `SZD` skips).
  - Core IDs: ChipCommon `0x800`, SOCRAM `0x80E`, D11 `0x812`, PCIe2 `0x83C`, ARM CR4 `0x83E`.
  - AI wrapper registers: `AI_IOCTRL = 0x0408`, `AI_RESETCTRL = 0x0800`, `AI_RESETSTATUS = 0x0804`, `SICF_CPUHALT = 0x20`, `SICF_FGC = 0x02`, `SICF_CLOCK_EN = 0x01`, `AIRC_RESET = 0x01`.
  - ARM CR4 registers: `ARMCR4_CAP = 0x0004` (`TCB_MASK = 0x0F`), `ARMCR4_BANKIDX = 0x0040`, `ARMCR4_BANKINFO = 0x0044` (`BSZ_MASK = 0x7F`, 8192-byte granularity), `ARMCR4_BANKPDA = 0x004C`, and BCM4345 (`0x4345`) CR4 RAM base `0x0019_8000`.
- `pcie.c`:
  - Bring-up placement: firmware at `ram_base`, 4-byte reset vector at TCM `0`, NVRAM at `ram_base + ram_size - nvram.len()`, optional random-seed footer (`BRCMF_RANDOM_SEED_MAGIC = 0xfeedc0de`, standard length `0x100`) immediately below NVRAM, shared-area pointer published by firmware at `ram_base + ram_size - 4`.
  - PCIe shared area (`BRCMF_SHARED_*` offsets): `flags` (0, version in low byte `5..=7`, DMA index flags `0x10000` / `0x100000`), `console_addr` (20), `max_rxbufpost` u16 (34), `rx_dataoffset` (36), `h2d_mb_data_addr` (40), `d2h_mb_data_addr` (44), `ring_info_addr` (48).
  - Ring-info block (`brcmf_pcie_dhi_ringinfo`) and ring descriptors (`BRCMF_RING_MEM_SZ = 16`, `max_items` at 4, `len_item` at 6, `base_addr` u64 at 8).
  - Console header offsets: `buf_addr` (8), `buf_size` (12), `write_idx` (16).
  - Common ring item sizes (`40`, `32`, `48`, `24`, `16`, `32`).
- `msgbuf.c`:
  - `MSGBUF_TYPE_*` values (`0x01`..=`0x12`), `msgbuf_common_hdr` (8 bytes), `msgbuf_completion_hdr` (4 bytes), `msgbuf_ioctl_req_hdr`, `msgbuf_ioctl_resp_hdr`, `msgbuf_rx_bufpost`, `msgbuf_rx_complete`, `msgbuf_tx_msghdr`, `msgbuf_tx_status`, `msgbuf_tx_flowring_create_req`, `msgbuf_tx_flowring_delete_req`, `msgbuf_rx_event`.
- `fwil.h` and `fwil_types.h`:
  - `WLC_*` / `BRCMF_C_*` command numbers (`0`, `1`, `2`, `3`, `20`, `22`, `23`, `26`, `134`, `136`, `165`, `262`, `263`, `268`).
  - `brcmf_fil_country_le`, `brcmf_wsec_pmk_le`, `brcmf_ext_join_params_le`, `brcmf_escan_params_le`, `brcmf_escan_result_le`, and `brcmf_bss_info_le` (version `109`).
- `fweh.h`:
  - Broadcom event encapsulation (EtherType `0x886c`, `bcmeth_hdr` subtype `0x8001`, OUI `00:10:18`, user subtype `0x0001`), big-endian `brcmf_event_msg_be`, and `WLC_E_*` event codes (`0`, `1`, `2`, `3`, `4`, `5`, `6`, `7`, `8`, `16`, `46`, `69`).

## Open Risks / Notes for Phase 2

- **Hardware-validated offsets:** All encoders/decoders and `BringUp` are verified against unit tests, golden byte vectors derived from the Linux `brcmfmac` layouts, and the 11 real n61 NVRAM `.txt` files; live execution against the physical BCM4345 over Apple T7000 PCIe + DART happens in Phase 2.
- **OTP module vendor/revision read:** `select_nvram_file` expects `(module, vendor, rev)` strings decoded from OTP/DT; Phase 2 will need to parse the BCM4345 OTP CIS tuples to extract the module vendor (`m`/`t`/`u`) and revision (`3.7`, etc.) and pass them to `select_nvram_file`.
- **Optional CLM/TXCAP blobs:** `brcmfmac4345-pcie.apple,tempranillo.clm_blob` and `.txcap_blob` exist in the firmware directory; downloading those via `clmload`/`txcapload` iovars (if required by the Apple BCM4345 firmware) will sit cleanly on top of `ioctl::encode_iovar_set` in Phase 2.
