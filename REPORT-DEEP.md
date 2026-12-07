# vibeOS Senior Systems Deep Review (`REPORT-DEEP.md`)

- **Worktree**: `G:\Dev\Projects\vibeOS\wt\deep-review` (detached at `dev/overnight` `620015c`)
- **Targets**: Apple iPhone 6 (A8 / T7000 / `n61`) and Apple iPad Air 2 (A8X / T7001 / `j81`), plus QEMU `virt` (`aarch64`)
- **Evidence contract**: Every code reference was inspected directly in `wt/deep-review` (`620015c`) and cross-checked against `firmware/dtb/t7000-n61.dtb`, `orchard/{chips,devices,docs}/`, `docs/BACKLOG-VIBEOS.md`, `docs/INFORME-NOCTURNO.md`, and `logs/SESSION_LOG_20261206.md`. Measurements clearly separate **`Medido`** vs **`Pendiente`**.

---

## 1. Undocumented A8/A8X Hardware & Device-Tree Contradictions

### 1.1 PMGR Power-Off (`kernel/src/drivers/apple/pmgr.rs`)
Current `pmgr.rs` only supports unconditional `power_on()` (setting `PS_MANUAL = 0xf` and polling `PS_ACTUAL = 0xf` for 10 ms under an IRQ-masking `SpinLock`). From `t7000-n61.dtb` and Orchard bring-up notes, proper PMGR power-off and reset on A8/A8X require:
1. **Honoring `apple,always-on` and `apple,manual-pm`**: `t7000-n61.dtb` marks **18 domains** `apple,always-on` (`cpu0`, `cpu1`, `cpm`, `lio`, `iomux`, `aic`, `gpio`, `sio`, `disp0`, `mcc`, `mcu`, `amp`, `smx`, `sf`, `cp`, `mipi_dsi`, `ans`, `sep`) and **3 domains** `apple,manual-pm` (`gpio@20128`, `disp0@202b0`, `mipi_dsi@202b8`). Powering down any `always-on` domain hangs fabric/DRAM/AIC or blanks the adopted display pipe.
2. **Per-domain reference counting + reverse dependency order**: Shared parents are everywhere in `t7000-n61.dtb` — `ps_sio_p` (`@201f8`) is parent to 25+ domains (`i2c0..3`, `spi0..3`, `mca0..4`, `uart0..8`, `pwm0`, `aes0`, and `always-on` `sio`); `ps_usb` (`@20248`) → `ps_usbctrl` (`@20250`) → `ps_usbotg` (`@20288`) + `usb2host0..2`; `ps_disp_busmux` (`@202a8`) → `disp0`/`disp1`/`mipi_dsi`; `ps_media` (`@202d8`) → `msr`/`jpg`/`vdec`/`venc`. Power-off must gate child first, poll `PS_ACTUAL == target_min_state` (respecting `apple,min-state`: e.g., `PS_CLKGATE = 0x4` vs `PS_OFF = 0x0`), then decrement parent refcount and only gate parent at `refcount == 0 && !always_on`.
3. **Full PS register bit model & `#reset-cells = <0>`**: `pmgr.rs:13-16, 70` models only bits `7:0` (`PS_MANUAL`/`PS_ACTUAL`), ignoring `PS_AUTO_PM_EN` (bit 28), `PS_DEV_DISABLE` (bit 10), and `PS_RESET` (bit 31). Every PMGR domain in `t7000-n61.dtb` exports `#reset-cells = <0>` and both `usbdev@20c100000` (`resets = <0x2a>`) and `ans` (`resets = <0x9>`) reference them; lack of reset support also blocks `sio.rs:668` from restarting a running SmartIO CPU.
4. **Window over-mapping & `read_node_state` bugs**:
   - `pmgr.rs:47`: `(len as usize).max(0x30000)` over-maps `t7000-n61.dtb`'s `reg` length (`0x24000`), overlapping `watchdog@20e027000` (`0x20e027000..0x20e028000`).
   - `pmgr.rs:41`: matches only `"apple,t7000-pmgr"` (missing `"apple,t7001-pmgr"` and `"apple,pmgr"`).
   - `pmgr.rs:113-122`: `read_node_state()` inspects only the first `power-domains` phandle and never checks parent domains (`ps_sio_p`, etc.).
   - `pmgr.rs:65-80`: busy-spins up to 10 ms under an IRQ-masking `SpinLock`.
   - `pmgr.rs:128-141`: no rollback of already-enabled domains when a later domain times out.

### 1.2 PCIe Bring-Up & Shutdown (`kernel/src/drivers/apple/pcie.rs`)
`apple::init_early()` runs `pcie::init()` unconditionally even with no Wi-Fi driver, using M1 (`pcie-apple.c`) assumptions that do not match T7000/T7001 **`pcie-apple-h9p`**:
- **Bring-up mismatches**:
  - `pcie.rs:17-29, 112`: hardcodes M1 `PORT_*` offsets (`0x080`, `0x208`, `0x800`, `0x814`), maps `rc` (`0x600000000`) into unused `_rc_mmio`, never enables `PORT_REFCLK`, and reads `PORT_LINKSTS` (`pcie.rs:127`) before clocks are enabled. Real T7000/T7001 hardware (`pcie-apple-h9p`) requires RC common-block init, RC/PHY tunables, refclk enable + `100 µs` `t-refclk-to-perst` delay, DBI setup, and Gen1 clamping (`max-link-speed = <1>` in `t7000-n61.dtb`).
  - Missing `vdd-supply` (`REG_ON`): `t7000-n61.dtb` `wifi@0,0` specifies `vdd-supply = <0x3a>` (D2186 PMIC GPIO 10 on I2C0 `0x74`, `enable-active-high`, `100 ms` `off-on-delay-us`); on `j81`, Wi-Fi `REG_ON` is on D2207 PMIC GPIO.
  - `pcie.rs:163-199`: never programs Root Bridge Memory/Prefetchable Base & Limit (`0x20..0x2c`), never assigns BAR0/BAR2 from DT `ranges` (CPU `0x7c0000000` → bus `0xc0000000`), sets zero outbound ATU windows, ignores `apple,msi-doorbell = <0xbffff000>` / `msi-ranges`, and never checks `vendor_id == 0xffff`.
  - `pcie.rs:88, 93`: hardcodes `pci14e4,43ab` (`n61`), missing `pci14e4,43a3` (`j81`).
- **Required PCIe shutdown / unused-port disable order** (currently absent; link-timeout at `pcie.rs:159-161` leaks 3 PMGR domains `pcie`/`pcie_ref`/`pcie_aux`, `PORT_APPCLK` with `CGDIS`, `WAKE`, and `PERST#`):
  1. Clear `PCI_COMMAND` (Memory + Bus Master) and bus numbers on endpoint and root port.
  2. Quiesce/save DART **before** disabling port clocks or PMGR (MMIO to DART after port/PMGR off triggers SError).
  3. Assert `PERST#`, stop LTSSM, wait `perst-to-refclk-delay-us` (`60 µs`).
  4. Disable refclk and port/app clocks.
  5. Power off PMGR domains (`ps_pcie`, `ps_pcie_aux`, `ps_pcie_ref`) via refcounted `pmgr::power_off`.

### 1.3 DMA, IOMMU (DART), Cache Coherency & USB/SPI/SIO
- **`dart.rs:10-11, 33-38, 53-56`**:
  - Reads M1 (`t8020`) `PARAMS1`/`PARAMS2` at `0x00`/`0x04` on T7000/T7001 (`apple,s5l8960x-dart`), which does **not** have those registers at `0x00`/`0x04`, yielding garbage `page_shift` and `bypass_supported`. Real hardware (`j81` boot log) is fixed **4 KiB pages (`shift 12`)**, 4 streams, **`bypass support: 0`**, `AS 32 -> 36` (also contradicting `pcie.rs:169-170`'s claim that DART may be in bypass).
  - Queries non-existent `iommus` on `pcie@610000000` (`t7000-n61.dtb` uses `iommu-map = <0x100 0x39 0x0 0x0 0x80000000 0x0 0x3ffff000 0x1>` with `#iommu-cells = <5>`), falling back to hardcoded `LEGACY_DART = "/soc/iommu@602002000"`.
  - Zero page-table/TTBR/TCR/TLB programming and ignores `apple,error-reflector`, `apple,fetch-config`, `apple,diag-config`, and fault IRQ `0xd8`.
- **Cache coherency gap (`arch/aarch64/cpu.rs:260-287`, `virtio/dma.rs:39`, `sio.rs:27, 305-308, 639`, `display.rs:278-303`)**:
  - Kernel has only `dcache_clean_poc` (`dc cvac`) and `dcache_clean_pou` (`dc cvau`) — **no `dc ivac` or `dc civac`** anywhere.
  - `sio.rs:160-162` allows RX endpoints (`0x29`, `0x2f`) with zero D-cache invalidation, and packs 12-byte `desc0` slots (`sio.rs:92-93`) inside Typhoon's 64-byte D-cache lines (cache-line sharing/tearing between AP and IOP).
  - `t7000-n61.dtb` `/soc/bus@20c000000` declares `dma-ranges = <0x0 0x0 0x8 0x0 0x1 0x0>` (32-bit USB DMA addresses offset by `-0x8_0000_0000` from physical RAM; no DART). `dwc2.rs` currently runs PIO-only (`GAHBCFG_DMAEN=0`), so future DMA enablement MUST apply `dma-ranges` translation plus `dc cvac`/`dc civac`.
  - `display.rs:278-303` maps `simple-framebuffer` cacheable via direct map without D-cache clean when inside `/memory`, though T7000/T7001 display pipe is non-coherent.
- **`dwc2.rs` endpoint & DT bugs (`dwc2.rs:21-36, 190, 605-644, 1175-1209, 1248-1251, 1894-1908`)**:
  - Never reads `GHWCFG1` (`0x044`), `GHWCFG2`, or `GHWCFG4` — hardcodes EP1 and EP3 as bidirectional IN+OUT and EP2/EP4 as IN (direct cause of the EP1 OUT failure documented in `SESSION_LOG_20261206.md:190`).
  - `dwc2.rs:190`: rejects `g-tx-fifo-size` with `tx.len() > 8` (>2 cells), breaking any DTB listing per-EP TX FIFO sizes (4–15 cells).
  - Never initializes `phy@20c000030` registers or pulses `resets = <0x2a>`.
  - `SET_CONFIGURATION(1)` sends ZLP before async `AcmReset` completes; `CLEAR_FEATURE(ENDPOINT_HALT)` does not clear `ep1_tx_busy`/`acm_in_flight`; `GET_LINE_CODING` (`dwc2.rs:1248-1251`) omits `ep0_tx_off = 0` and `w_len` truncation.

### 1.4 Audio (`sio.rs`, `nco.rs`, `mca.rs`, `max98721.rs`, `audio_probe.rs`)
The register offsets, NCO LFSR math (`0xa01`, period 2047, J81 `24.576 MHz` from `342857142 Hz`), I2S switch v3 stride, and MAX98721 config match `orchard/docs/j81-audio.md` (and `mca.rs` correctly avoids `+0x64` which resets the SoC). However, **critical bugs exist**:
1. **`mca.rs:185` selects disabled `mca0` instead of enabled `mca3`**: `fdt.find_compatible("apple,t7001-mca").next()?` lacks a `status == "okay"` filter (unlike `audio_probe.rs:92`), picking disabled `mca0@20a0a0000` ahead of `mca3@20a0ac000`.
2. **`mca.rs:500-550, 408-426` — Live DMA use-after-free**: `s: Stream` is declared before `ring: DmaBuf`, so Rust reverse-order drop frees `ring` back to the frame allocator **before** `Stream::drop` calls `sio.stop(ep)`. Worse, `Stream::finish()` never drains `poll_complete()`, leaking `sio` tags/`desc0` slots and leaving DMA pointing at freed frames.
3. **`mca.rs:518-522`**: marks `s.prepared = true` before `VERSION_V1` verification, so a failed probe still writes zeros via `release()`.
4. **`mca.rs:327-330` vs `290-291`**: `stop_tx()` polls `RESET_TX` to clear for 10 ms even though `prepare()` notes v1 `Reset` does not self-clear without `Flush`.
5. **`mca.rs:545-552`**: enables MAX98721 clock monitor & MDLL (`amp.enable()`) *before* `start_tx()` starts BCLK.
6. **`mca.rs:189` & `572`**: ignores `dma-names` (assumes TX is cell 0) and aborts on cumulative `sio.errors() != 0` from any prior endpoint.
7. **`sio.rs:378-390, 440-445`**: `wait_ack`/`wait_ready` loop `while let Some(m) = self.recv()` with no iteration cap, bypassing deadline checks under a stuck/flooded RX mailbox.
8. **`nco.rs:32, 159, 163, 172`**: `(2 * parent / rate_hz) as u32` truncates before `div_out_of_range` check; `CTRL_CLEAR` only clears bit 24 of input mux, leaving higher bits intact.
9. **`max98721.rs:80-85, 230-239` & `audio_probe.rs:47-59, 75, 98, 113-126`**: hardcode I2C1 and `0x31`/`0x34` without DT parent-bus/status/GPIO-101 lookup; `audio_probe` ignores parent PMGR `ps_sio_p` (SError risk) and leaks `ioremap`.

### 1.5 Summary Table of Code vs DT / Hardware Contradictions

| File & Line | Code Assumption | DT / Hardware Reality |
|---|---|---|
| `gic/aic.rs:18-19, 70, 81, 92-98` | `AIC_IPI_ACK=0x2018`, `AIC_IPI_MASK_CLR=0x2024`, `eoi()` always unmasks HW IRQ, never unmasks IPI | `0x200c` = `AIC_IPI_ACK`, `0x2024` = **`AIC_IPI_MASK_SET`** (masked all IPIs at boot!), `0x2028` = `AIC_IPI_MASK_CLR`; `eoi()` undoes `disable()` → infinite IRQ storm; `AIC_SW_CLR=0x4080` never cleared |
| `pmgr.rs:41, 47, 60-141` | Only `"apple,t7000-pmgr"`, map `>=0x30000`, no `always-on`/`manual-pm`/refcounts/resets | `t7000-n61.dtb`: reg `0x24000` (`0x30000` overlaps `watchdog@20e027000`), 18 `always-on`, 3 `manual-pm`, `#reset-cells=<0>`, shared parents |
| `pcie.rs:17-29, 88, 112, 121-199` | M1 `pcie-apple.c` offsets, RC unused, no `vdd-supply`, `pci14e4,43ab` only, BARs pre-assigned | T7000/T7001 uses `pcie-apple-h9p`; `wifi@0,0` has `vdd-supply` (PMIC GPIO 10, 100 ms); `j81` is `pci14e4,43a3`; cold reset BARs/windows are 0 |
| `dart.rs:10-11, 33, 53-56` | M1 `PARAMS1`/`PARAMS2` at `0x00`/`0x04`; `pcie` has `iommus` | `apple,s5l8960x-dart` has no `PARAMS1/2` (fixed 4 KiB, `bypass=0`); `pcie` uses `iommu-map` (`#iommu-cells=<5>`) |
| `dwc2.rs:21-36, 190, 479, 1894` | EP1/EP3 bidir, `g-tx-fifo-size` ≤ 2 cells, PHY untouched, `"n61"` serial/product | `GHWCFG1/2/4` fixed in silicon; DT `g-tx-fifo-size` has 4–15 cells; `usb-complex` has `dma-ranges` `-0x8_0000_0000`; shared with `j81` |
| `mca.rs:185, 500-550` | First `apple,t7001-mca` is MCA3; `DmaBuf` dropped safely | `mca0` (disabled) precedes `mca3`; `ring` drops before `Stream::drop` stops DMA |
| `sio.rs:92-93, 305-308` | 12 B `desc0` slots, clean-only cache maintenance | Typhoon D-cache line is 64 B; RX endpoints (`0x29`/`0x2f`) require `dc civac`/`dc ivac` |
| `pinctrl.rs:162-200` | Clearing latches without masking inherited IRQ modes suffices | Inherited level-triggered GPIO IRQ causes infinite storm (`fast-restart.md:255-264`) |
| `buttons.rs:69-78, 140` | All `/gpio-keys` pins belong to SoC `pinctrl` (ignores `k.soc`) | Corrupts arbitrary SoC pin if a key sits on PMIC GPIO |
| `spi.rs:39, 53, 62-86` | Single SPI2, 60 MHz fixed, CS fallback GPIO 185 | J81 has SPI1 (CS42L81) + SPI3 (`0x20a08c000`, CS GPIO 51) |
| `z2.rs:44-51, 166-180, 549-644` | N61 Gen1 touch, Chestnut `0x27` + D2186 `0x74` rails, `750×1334` | J81 is N1 family 22 (`j81-fwstart.z2fw`), D2207 `0x3c:0x84` bit 2 + GPIO 95, shifted reply header, `1536×2048` |
| `backlight.rs:80-86` | Apple DWI MMIO only (`apple,t7000-dwi-bl`) | J81 backlight is D2207 WLED over I2C0 (`pmic@3c:backlight@600`) |
| `cpufreq.rs:130, 151-155, 186-217` | `CUR_PS == target` as soon as `CMD_BUSY` clears; static boot CPU snapshot | `clock-latency-ns` up to 50 µs after `CMD_BUSY` clears → kills governor thread; misses secondary CPUs |
| `i2c.rs:55-68, 95-110` | Ignores `status="disabled"`, only I2C0/I2C1, fixed 100 kHz | Powers on disabled buses; omits I2C2/I2C3 (J81 ALS) |
| `pmic_rtc.rs:254-275, 356-358` | Discovers PMIC on any I2C bus, reads hardcoded I2C0 | Drops bus index between discovery and I/O |
| `sn2400.rs:57, 65, 82` | Ignores `status`, hardcodes I2C1, non-RMW write to `0x11` | Overwrites bits `7:5` & `0` of `REG_ADC_CONTROL` |
| `wdt.rs:26-31, 41, 47-59` | Only disarms WD1; reboots without stopping SMP/DMA | WD0 left untouched; live DMA/secondaries across reset |

---

## 2. iPad Air 2 (A8X / T7001 / J81) Port Plan

### 2.1 Concrete Differences: iPhone 6 (`n61`) vs iPad Air 2 (`j81`)

| Subsystem | iPhone 6 (`n61`, A8 T7000) | iPad Air 2 (`j81`, A8X T7001) | Current `wt/deep-review` Readiness |
|---|---|---|---|
| **CPUs / RAM / Pages** | 2× Typhoon (`0..1`), 1 GiB RAM, 4 KiB pages, AIC v1 | 3× Typhoon (`0..2`), 2 GiB RAM, 4 KiB pages, AIC v1 (256 IRQs, 7 FIQs) | `smp.rs` supports up to `MAX_CPUS=8`; **AIC v1 fixed in this review** |
| **Root DT / Boot Chain** | `apple,n61`/`apple,t7000`, iOS 12.5.1, `t7000-n61.dtb` | `apple,j81`/`apple,t7001`, iPadOS 15.8.8, `t7001-j81.dtb`, **Hoolock Pongo** (Orchard source Pongo bounces to iPadOS) | Must obtain `t7001-j81.dtb`; enter DFU from **Recovery** (not live iPadOS) |
| **Display & UI** | `750×1334` (`scale=200` → `375×667`), DWI BL `0x20e200010` | `1536×2048` (`stride=6144`, 12 MiB `simple-framebuffer`), **D2207 PMIC WLED** (`I2C0 0x3c:backlight@600`) | `simplefb` works; pass `ui=tablet scale=200`; `backlight.rs` no-ops on J81; `phone.rs:391` hardcodes `"vibeOS n61"` |
| **Touch** | Z2 Gen1 (`apple,n61-touchscreen`), SPI2 `0x20a088000`, CS 185, RST 2, IRQ 3, Chestnut `0x27` + D2186 `0x74`, `n61-fwstart.z2fw` | **N1 family 22** (`AppleMultitouchN1SPI`), **SPI3 `0x20a08c000`**, CS **51**, RST **82**, IRQ **84**, LDO GPIO **95**, **D2207 `0x3c` reg `0x0084` bit 2**, `j81-fwstart.z2fw`, **shifted reply header** (`00`/`01` + `0xe1` at byte 1) | `spi.rs` risks grabbing SPI1 (CS42L81) & defaults CS to 185; `z2.rs` hardcoded to N61 rails/Gen1 |
| **PMIC / RTC / Charger** | D2186 (`I2C0 0x74`, `apple,adi-pmic`), SN2400 charger (`I2C1 0x75`), BQ27540 via SN2400 HDQ mux | **D2207** (`I2C0 0x3c`, `apple,arabela-pmic`, `apple,amber-pmic-rtc`) with integrated charger + Tristar (`I2C0 0x1a`) + BQ27540 on UART5 | `pmic_rtc.rs` **already supports D2207 `0x3c`**; `sn2400.rs` safely no-ops (no D2207 charger limit driver yet) |
| **Buttons** | 5 keys (Home, Power, Vol+, Vol-, Mute) | 4 keys (no Mute switch) | `buttons.rs` enumerates `/gpio-keys`; fix `!k.soc` guard at `buttons.rs:69,140` |
| **USB (DWC2)** | `apple,t7000-dwc2` `0x20c100000` | Same block (`2056` SPRAM words, 9 EPs, dedicated FIFOs) | **P0 blocker**: `dwc2.rs:190` rejects `g-tx-fifo-size > 8` B; also needs `GHWCFG1` EP-direction probing |
| **Wi-Fi / BT** | BCM43455 (`14e4:43ab`, `tempranillo`), D2186 GPIO 10 `REG_ON` | **BCM4350C2** (`14e4:43a3`, `rieslinga`), D2207 `REG_ON`, DART `bypass=0`, BT on UART3 (`BCM.apple,j81.hcd`) | `pcie.rs` hardcodes `43ab` & M1 offsets; disable PCIe node or guard before Attempt 1 |
| **Audio** | Absent | SmartIO V1 (`t7000-smartio.bin`) + NCO + I2S switch + **MCA3** (`0x20a0ac000`) + 2× MAX98721 (`I2C1 0x31/0x34`) | Already drafted in `wt/deep-review`, but **must fix `mca.rs:185` (picks disabled `mca0`) & `mca.rs:500-550` DMA UAF** before enabling `audiotest` |
| **PMGR / CPUFreq** | `apple,t7000-pmgr`, 300–1392 MHz | `apple,t7001-pmgr`/`apple,pmgr`, 300–1512 MHz | **P0 blocker**: `pmgr.rs:41` only matches `"apple,t7000-pmgr"` |

### 2.2 Ordered Checklist for a First Boot That Works on Attempt 1
1. **Pre-flight DTB inspection (`t7001-j81.dtb`)**:
   - Confirm `/soc/power-management@20e000000` compatible; if `"apple,t7000-pmgr"` is absent, patch `pmgr.rs:41` to match `["apple,t7000-pmgr", "apple,t7001-pmgr", "apple,pmgr"]` (and fix `.max(0x30000)` over-map).
   - Inspect `usbdev@20c100000` `g-tx-fifo-size` length; if `> 8` bytes, patch `dwc2.rs:190` (and integrate `GHWCFG1` endpoint-direction fix from `wt/dwc2-eps`).
   - Verify `/gpio-keys` phandles point to `&pinctrl` (not `&pmu_gpio`), and check `/soc/pcie@610000000` `reg` layout (or mark `status = "disabled"` for Attempt 1 to avoid SError from M1 offsets).
   - Use **Hoolock Pongo** (`sha256 1e5543fd…c7575`) and enter DFU from **Recovery mode** (avoids the 4/5 early-freeze rate observed from live iPadOS).
2. **Attempt 1 bootargs (isolate risk, reach desktop on first shot)**:
   ```text
   nosmp cpufreq=off gpioirq=0 usbacm=off ui=tablet scale=200
   ```
   Omit `sio` and `audiotest`. Verify in `fbcon` + `dmesg` (or SSH over `usb0`):
   - `display: simplefb 1536x2048 (stride 6144)`
   - `apple-pmgr: mapped at 0x20e000000`
   - `apple-pmic-rtc: pmic 0x3c (apple,amber-pmic-rtc) ... UTC seeded=true`
   - `apple-keys: registered 4 physical buttons (polling)`
   - `apple-dwc2: ... dfifo=2056` and compositor home screen at `768×1024` logical pt.
   - Read-only `audio-probe` reports MAX98721 `0x31` & `0x34` rev `0x80`.
3. **Incremental Milestones (one flag / subsystem per boot)**:
   - **M1 (3-Core SMP)**: drop `nosmp` → verify `smp: 3 CPUs online` (now backed by fixed AIC v1 IPI registers `0x200c`/`0x2028` and `eoi()`).
   - **M2 (CPUFreq)**: fix `cpufreq.rs` `CUR_PS` settling wait + dynamic CPU iteration, then drop `cpufreq=off`.
   - **M3 (GPIO IRQs)**: fix `pinctrl.rs` inherited IRQ masking, then drop `gpioirq=0` → verify `4 physical buttons (interrupt driven)`.
   - **M4 (D2207 Backlight)**: add I2C0 `0x3c:backlight@600` backend to `backlight.rs` → verify dimming & idle blanking (`blank=0` for debug sessions).
   - **M5 (J81 N1 Touch)**: fix `spi.rs` to bind touchscreen's parent SPI3 (CS GPIO 51), stage `/lib/firmware/apple/j81-fwstart.z2fw`, add J81 profile + D2207 `0x3c:0x84` bit 2 + AP GPIO 95 + N1 shifted-header parser to `z2.rs`.
   - **M6 (Speaker Audio)**: fix `mca.rs:185` (`.filter(enabled)`) and `mca.rs:500-550` DMA UAF, stage `t7000-smartio.bin`, run silent `sio audiotest=440 audioms=2000` first, then `audioamp=left audiogain=4` → `both`.
   - **M7 (Wi-Fi / Charger / Polish)**: T7000/T7001 DART translation tables + `pcie-apple-h9p` + BCM4350C2 (`14e4:43a3`), D2207 charger + UART5 HDQ gauge, remove hardcoded `"vibeOS n61"` (`libs/wm/src/phone.rs:391`).

---

## 3. Security Audit of Kernel & Userspace

*Note on snapshots*: Named `/data` snapshots are **not present** in `wt/deep-review` (`620015c`); `libs/fs` and `kernel/src/fs` contain no snapshot structures or syscalls. `libs/ssh` itself (strict KEX, AEAD, X25519 small-order checks, Ed25519 auth) and `libs/abi` `Pod` structs (no implicit stack padding) were audited and found sound.

### Critical
- **SEC-C1 — Unauthenticated Root-Capability Shell Exposed by Default over USB CDC-ACM**
  - `kernel/src/drivers/apple/dwc2.rs:1964, 1519-1538, 567-588`; `user/init/src/main.rs:85-87, 394-412`
  - `usbacm` defaults to **on** (`!= Some("off")`), wiring USB EP3 OUT directly to `init`'s console `/bin/sh` holding `CONSOLE_ROOT_RIGHTS = BASIC | MANAGE | OPEN_PROCESS | NET_ADMIN`. Any USB host/charger/dock gets instant unauthenticated root command execution and steals console output (regardless of DTR).
  - **Fix**: Default `usbacm` to **off** (opt-in `usbacm=on` for dev boots), gate TX on DTR, and drop ambient root rights on USB serial shells.
- **SEC-C2 — Cleartext Unauthenticated NBD for `/data` (Exposing `.secrets`) + Remote Kernel OOM Panic**
  - `kernel/src/drivers/nbd.rs:1-4, 354-388, 803-832, 863-864`; `libs/fs/src/layout.rs:38`; `libs/fs/src/space.rs:41-45`
  - All `/data/.secrets` and SSH host keys traverse TCP in cleartext; a MitM can read secrets or inject `authorized_keys`/`agent.conf`. Worse, `NbdBlock::fit()` has no upper bound on `e.size` (up to `MAX_BLOCKS = 1 << 36` = 256 TiB), so a malicious NBD server causes `Space::new()` to call infallible `vec![0u64; nbm * WORDS_PER_BM]` (up to 8 GiB) and panic the kernel on mount. Reconnect also accepts `FLAG_READ_ONLY`/flush downgrades, and `negotiate()` allows unbounded `REP_INFO` messages.
  - **Fix**: Require authenticated encryption for NBD (or disable `protect`/secret store on plaintext NBD), cap `e.size`, use `try_reserve_exact` in `Space::new()`, reject capability downgrades on reconnect, and cap `REP_INFO`.
- **SEC-C3 — No VFS Access Control: World-Readable SSH Host Key & World-Writable `/data/etc/*`**
  - `kernel/src/fs/{mod.rs,ops.rs}`; `user/sshd/src/{hostkey.rs:19,main.rs:73,105}`; `user/init/src/main.rs:138-177,389`; `user/agent/src/main.rs:259`
  - Only `/data/.secrets` is kernel-protected. Any unprivileged app (`browser`, `arcade`, SSH shell) can read `/data/etc/ssh/host_ed25519_key`, add SSH keys to `/data/etc/ssh/authorized_keys`, overwrite `/data/etc/net.conf` (applied by `init` with root `NET_ADMIN`), or rewrite `/data/etc/agent.conf` `endpoint` to exfiltrate `agent`'s `SECRETS` API key to an attacker server.
  - **Fix**: Move `host_ed25519_key` into the protected secret store; enforce capability-gated write protection on `/data/etc/*` (e.g., require `MANAGE`/`NET_ADMIN`/`SECRETS`).

### High
- **SEC-H1 — Unprivileged Service Registration Hijacks `"compositor"` & Bypasses Channel Accounting**: `kernel/src/syscall/handlers.rs:578-586`, `kernel/src/object/service.rs:42-63, 82-86`, `user/init/src/main.rs:274-300`. Any process can register `"compositor"` during a restart (MitM-ing all GUI clients & exhausting `MAX_RESTARTS = 3`), exhaust kernel heap via unbounded `SERVICES` names, and queue server handles with `charge: None`.
- **SEC-H2 — EL0- and Remote-Triggerable Kernel OOM Panics**: `kernel/src/mm/heap.rs:629-653`, `syscall/handlers.rs:212,222,248,298,483,532,663,670,697,735,830,835,840`, `syscall/fs.rs:112,137`, `syscall/gfx.rs:86,98,142-143`, `fs/disk.rs:617,643`, `libs/net/src/stack.rs:1990` (infallible `vec!` on any remote UDP packet to a closed port!), `drivers/apple/dwc2.rs:343,904,1105-1249,1500` (infallible `Vec` in IRQ context). User VMO commits can exhaust RAM, causing a subsequent syscall/packet/IRQ allocation to panic the kernel.
- **SEC-H3 — `vm_protect` IRQ-Lockout & SMP TLB Shootdown DoS**: `kernel/src/proc/vm.rs:514-519`, `arch/aarch64/mmu.rs:519-530`. Calling `SYS_VM_PROTECT` on a 1 GiB sparse VMO loops 262,144 times under `vm.inner` `SpinLock` (IRQs+FIQs masked) and triggers up to 262,144 cross-CPU `tlbi vae1is` shootdowns.
- **SEC-H4 — Malformed `vibe-fs` Superblock `seq == u64::MAX` Overflow**: `libs/fs/src/layout.rs:129-146`, `libs/fs/src/fs.rs:278-279`. `Super::sane()` allows `u64::MAX`; `txn: sb.seq + 1` panics (debug) or wraps to `0` (release), breaking CoW invariants.
- **SEC-H5 — Missing D-Cache Clean / I-Cache Invalidation on Executable `file_get_vmo` from `/data`**: `kernel/src/fs/disk.rs:604-629`, `syscall/handlers.rs:35,741-746`, `proc/elf.rs:164-176`. Mapping a `/data` file VMO with `EXEC` on real A8/A8X executes stale I-cache or misses D-cache writes.
- **SEC-H6 — Secret Record Names Leaked to All Unprivileged Processes via `klog`**: `kernel/src/fs/secrets.rs:163-165`, `syscall/handlers.rs:851-856` — directly violates `libs/abi/src/lib.rs:247` (*"Record names and contents are protected"*).

### Medium
- **SEC-M1 — Unkillable Long Syscalls**: `kernel/src/random.rs:144-163` (`SYS_RANDOM` up to `USER_END`), `fs/disk.rs:604-629` (1 GiB sparse `file_get_vmo`), `proc/elf.rs:190-196` lack `proc::current_should_stop()` checks.
- **SEC-M2 — `vibe-fs` Corrupt Parent Cycle & Unvalidated `readdir` Names**: `libs/fs/src/dir.rs:228-239` (silently continues after 1M parent hops without `Err(Corrupt)`) and `dir.rs:295-309` (returns dirent names without `valid_name()`, allowing `/`, `\0`, `..` from crafted images/NBD).
- **SEC-M3 — `OPEN_PROCESS` Can Kill PID 1 (`init`)**: `kernel/src/syscall/handlers.rs:358-377`, `assets/etc/apps.conf:9` (`monitor` holds `open_process`).
- **SEC-M4 — Ambient Privileged Port Bind (Port 22 Hijack) & Global `NET_SOCKETS` Disclosure**: `kernel/src/syscall/net.rs:171-205, 644-703`, `libs/net/src/stack.rs:1064-1112`.
- **SEC-M5 — Predictable `time::ticks()` Network PRNG Fallback**: `kernel/src/net/mod.rs:52-62` weakens TCP ISNs/ephemeral ports when hardware RNG is absent.
- **SEC-M6 — `klogdump` Fixed Predictable Paths in World-Writable `/data`**: `kernel/src/fs/klogdump.rs:17-18, 76-95` — `mkdir("/data/.dmesg.log.tmp")` persistently DoSes log dumps.

### Low
- **SEC-L1**: `channel_read` (`handlers.rs:522-566`) inserts received handles into caller's table before `copy_to_user`, leaking handles and dropping the message on user-buffer fault.
- **SEC-L2**: `MAX_USER_THREADS` TOCTOU (`proc/mod.rs:228-276`) between check and `fetch_add`.
- **SEC-L3**: `dwc2.rs:1248-1251` `GET_LINE_CODING` omits `ep0_tx_off = 0` and `w_len` truncation.
- **SEC-L4**: `SYS_INFO(info::CMDLINE)` (`handlers.rs:845-849`) leaks NBD IP/port/export and debug flags to unprivileged apps.

---

## 4. Architecture Risks (What to Redo Now Before It Grows)

1. **Sleeping `Vm` Lock & Fault-Under-Spinlock (`proc/vm.rs:109, 514-571`, `object/futex.rs:53-55`, `exceptions.rs:410-418`)**:
   - `Vm::inner` is an IRQ-masking `SpinLock` held across page zeroing (`Vmo::page`) and per-page TLB shootdowns (`Vm::protect`); `el0_sync` leaves IRQs masked for all of `user_fault`; `futex::wait` reads user memory under a futex bucket `SpinLock` (nesting `Vm::fault` + `FRAMES.lock()` inside the bucket spinlock). Redo `Vm::inner` as a sleeping lock (`Mutex`/`RwLock`), enable IRQs in `user_fault`, add sparse `PageTable::protect_mapped`, and drop the futex bucket lock before faulting.
2. **Core `mm::dma` + Multi-Instance `AppleDart` + Coherent Pool (`virtio/dma.rs`, `arch/aarch64/cpu.rs`, `apple/dart.rs`, `object/display.rs:267-279`)**:
   - Move `DmaBuf` out of `drivers/virtio`, add `dcache_clean_invalidate_poc`/`dcache_invalidate_poc`, implement real 4 KiB S5L8960X/T7000 DART L1/L2 page tables & IOVA allocator, and eliminate WB/NC direct-map aliasing (`display.rs` currently lets userspace map WB direct-mapped RAM as `MT_NORMAL_NC`/`MT_DEVICE_NGNRE`).
3. **Generation-Based ASID Allocator (`mm/asid.rs:1-45`, `mm/vm.rs:168-175`)**:
   - Current flat bitmap hits a hard **255-process cap** on 8-bit ASID cores and broadcasts `tlbi aside1is` across all cores on every process exit. Replace with ARM64 generation-based ASIDs now.
4. **Intrusive Scheduler / WaitQueue / Timer Queues & Priority Classes (`sched/rq.rs:13, 51-62`, `sync/waitqueue.rs:16, 57`, `time/timer.rs:24, 60`, `sync/mutex.rs:40-78`)**:
   - `RunQueue` (`VecDeque`), `WaitQueue` (`VecDeque`), and `CpuTimers` (`BTreeMap`) allocate infallibly on the heap inside IRQ-off spinlocks (O(N) insert/remove, kernel panic on OOM). `Mutex::drop` unconditionally takes `waiters`'s IRQ-masking spinlock on every uncontended unlock, and lack of an RT priority tier starves audio/Wi-Fi/touch threads. Redo with intrusive nodes, fast-path atomic `Mutex`, and an RT priority class.
5. **DT-Driven Device Registry, Multi-NIC Dynamic Attach & PMGR/Lifecycle Framework (`init.rs:18-59`, `drivers/net.rs:45-47`, `net/mod.rs:104, 186`, `drivers/apple/*`)**:
   - `net::init()` binds one static NIC before `apple::init_late()` (which has initrd firmware access), blocking Wi-Fi (`brcmfmac`) + USB (`usb0`) coexistence. Global `Once<T>` singletons (`I2C0`/`I2C1`, `SPI2`, `PCIE_DART`, `WIFI_PCI`), leak-only `ioremap`/`vmap` (`mm/vm.rs:14-62`), and missing `suspend`/`resume`/`shutdown` hooks will collapse once J81 + Wi-Fi + Audio + NAND land.
6. **IRQ Descriptor Table & Threaded Bottom-Halves (`irq/mod.rs:40-97`, `apple/{i2c,spi,sio,mca,dwc2}.rs`)**:
   - Add shared IRQ support, `synchronize_irq()` on unregister (preventing UAF on `ctx`), cross-CPU IRQ affinity, and interrupt-driven completions for I2C/SPI/SIO/MCA instead of 10–500 ms busy-spins and IRQ-context `Vec` allocations.

---

## 5. Unified Ranked Priority List (All Findings)

| Rank | Severity | Pillar | Issue | Primary Location |
|---|---|---|---|---|
| **1** | **Critical** | HW / Arch | **Apple AIC v1 wrong IPI register offsets (`0x2018`/`0x2024` masking all IPIs at boot), wrong IPI ack/unmask bits, unconditional HW IRQ unmask in `eoi()` (infinite IRQ storm), missing `AIC_SW_CLR` & self-IPI** *(FIXED below)* | `kernel/src/arch/aarch64/gic/aic.rs:17-129` |
| **2** | **Critical** | Security | Default-on unauthenticated root-capability shell over USB CDC-ACM (SEC-C1) | `kernel/src/drivers/apple/dwc2.rs:1964`, `user/init/src/main.rs:85-87` |
| **3** | **Critical** | Security | No VFS access control: world-readable SSH host private key & world-writable `/data/etc/*` (`agent` API key exfil / `NET_ADMIN` bypass / SSH backdoor) (SEC-C3) | `user/sshd/src/hostkey.rs:19`, `user/init/src/main.rs:138-177`, `user/agent/src/main.rs:259` |
| **4** | **Critical** | Security | Cleartext unauthenticated NBD exposing `/data/.secrets` + remote kernel OOM panic via uncapped export size (SEC-C2) | `kernel/src/drivers/nbd.rs:803-832`, `libs/fs/src/space.rs:41-45` |
| **5** | **Critical** | Arch / Sec | `Vm::inner` IRQ-masking `SpinLock` + `Vm::protect` 262k-page IRQ-lockout / SMP TLB shootdown storm + `futex::wait` fault-under-spinlock (SEC-H3) | `kernel/src/proc/vm.rs:109,514-571`, `kernel/src/object/futex.rs:53-55` |
| **6** | **Critical** | HW / Arch | Missing DMA/IOMMU/cache-invalidate layer (`dc ivac`/`dc civac`), WB/NC direct-map aliasing, and wrong `dart.rs` M1 `PARAMS1/2` register map & missing `iommu-map` | `kernel/src/drivers/apple/dart.rs:10-56`, `arch/aarch64/cpu.rs:260-287`, `object/display.rs:267-279` |
| **7** | **Critical** | HW / Safety | `mca.rs` picks disabled `mca0` instead of `mca3` + drops `DmaBuf` before `Stream::drop` stops SIO DMA (live DMA UAF) | `kernel/src/drivers/apple/mca.rs:185,408-426,500-550` |
| **8** | **Critical** | HW / J81 | DWC2 ignores `GHWCFG1/2/4` (hardcoded bidir EP1/EP3), rejects `g-tx-fifo-size > 8` B (breaks J81 USB), and skips PHY init | `kernel/src/drivers/apple/dwc2.rs:21-36,190,681-698,1894-1908` |
| **9** | **Critical** | HW / J81 | PMGR lacks `apple,t7001-pmgr`/`apple,pmgr`, over-maps `watchdog@20e027000`, and lacks refcounted `power_off`, `always-on`/`manual-pm`, and `#reset-cells` | `kernel/src/drivers/apple/pmgr.rs:41,47,60-141` |
| **10** | **Critical** | Arch | Flat ASID allocator (255-process hard limit on 8-bit ASID CPUs + global `tlbi aside1is` per exit) | `kernel/src/mm/asid.rs:1-45` |
| **11** | **High** | Security | EL0- & remote-triggerable kernel OOM panics via infallible heap allocations in syscalls, Drop, `stack.rs:1990`, and `dwc2.rs` IRQ (SEC-H2) | `kernel/src/mm/heap.rs:629-653`, `libs/net/src/stack.rs:1990`, `dwc2.rs:904` |
| **12** | **High** | Sec / HW | Missing D-cache clean / I-cache invalidation on executable `file_get_vmo` from `/data` (SEC-H5) | `kernel/src/fs/disk.rs:604-629`, `kernel/src/proc/elf.rs:164-176` |
| **13** | **High** | Security | Unprivileged `service_register` hijacks `"compositor"` & `service::connect` bypasses channel accounting (SEC-H1) | `kernel/src/syscall/handlers.rs:578-586`, `kernel/src/object/service.rs:42-86` |
| **14** | **High** | Security | Malformed `vibe-fs` superblock `seq == u64::MAX` overflows `sb.seq + 1` (SEC-H4) | `libs/fs/src/layout.rs:129-146`, `libs/fs/src/fs.rs:278-279` |
| **15** | **High** | Security | Secret store record names leaked to all unprivileged processes via `klog` (SEC-H6) | `kernel/src/fs/secrets.rs:163-165`, `kernel/src/syscall/handlers.rs:851-856` |
| **16** | **High** | HW / J81 | `pcie.rs` uses M1 offsets instead of `pcie-apple-h9p`, omits `vdd-supply`/BARs/ATU, leaks PMGR domains on failure, has no shutdown | `kernel/src/drivers/apple/pcie.rs:17-29,88,112-199` |
| **17** | **High** | HW | `pinctrl.rs` fails to mask inherited GPIO IRQ modes on init or unowned pins in `group_irq` (IRQ storm risk) | `kernel/src/drivers/apple/pinctrl.rs:162-200` |
| **18** | **High** | Arch | Infallible heap allocations inside scheduler (`RunQueue`), `WaitQueue`, and `CpuTimers` spinlocks + flat priority / barging `Mutex` | `kernel/src/sched/rq.rs:13`, `sync/waitqueue.rs:16`, `time/timer.rs:24`, `sync/mutex.rs:40-78` |
| **19** | **High** | Arch | Single-NIC `net::init()` before firmware-capable `apple::init_late()` + singleton `Once<T>` drivers & permanent `ioremap` leaks | `kernel/src/init.rs:18-59`, `kernel/src/net/mod.rs:104`, `kernel/src/mm/vm.rs:14-62` |
| **20** | **High** | HW / J81 | J81 bring-up blockers: `spi.rs` binds SPI1 / CS 185, `z2.rs` N61-only Gen1/rails, `backlight.rs` DWI-only, `buttons.rs` ignores `!k.soc` | `kernel/src/drivers/apple/{spi.rs:62,z2.rs:44,backlight.rs:80,buttons.rs:69}` |
| **21** | **Medium** | HW | `cpufreq.rs` `CUR_PS` race permanently kills governor + misses secondary CPUs; `sio.rs` unbounded `wait_ack`/`wait_ready` RX loop; `display.rs` non-coherent `simplefb` in RAM | `apple/cpufreq.rs:130,151,186`, `apple/sio.rs:378`, `drivers/display.rs:278` |
| **22** | **Medium** | Security | Unkillable long syscalls (`RANDOM`, sparse `DiskNode::vmo`, `elf::load`), `vibe-fs` cycle/`readdir` validation, PID 1 kill via `OPEN_PROCESS`, port 22 bind hijack, `ticks()` net RNG fallback, `klogdump` path DoS (SEC-M1..M6) | `random.rs:144`, `libs/fs/src/dir.rs:228,295`, `handlers.rs:358`, `syscall/net.rs:171`, `net/mod.rs:52`, `klogdump.rs:17` |
| **23** | **Low** | Sec / HW | `channel_read` handle leak on fault (L-1), `MAX_USER_THREADS` TOCTOU (L-2), `dwc2` `GET_LINE_CODING` reset (L-3), `CMDLINE` disclosure (L-4), `wdt.rs` WD0 / `sn2400` RMW / `pmic_rtc` bus drop / `nco` u32 truncation / `"vibeOS n61"` UI string | `handlers.rs:522,845`, `proc/mod.rs:228`, `dwc2.rs:1248`, `wdt.rs:41`, `sn2400.rs:82`, `nco.rs:159`, `phone.rs:391` |

---

## 6. Top Item Fixed (#1) & Verification

### What Changed (`kernel/src/arch/aarch64/gic/aic.rs`)
Fixed Rank #1 — **Apple AIC v1 register offsets, IPI ack/unmask handling, and EOI unmasking of disabled IRQs** — in a single surgical file (`kernel/src/arch/aarch64/gic/aic.rs`):
1. **Corrected AIC v1 per-core IPI & distributor offsets**:
   - `AIC_IPI_ACK`: `0x2018` → **`0x200c`**
   - `AIC_IPI_MASK_SET`: added **`0x2024`** (was previously misnamed `AIC_IPI_MASK_CLR`, causing `init_cpu()` to mask all IPIs at boot!)
   - `AIC_IPI_MASK_CLR`: `0x2024` → **`0x2028`**
   - `AIC_SW_CLR`: added **`0x4080`**, cleared across all words in `init_distributor()`
2. **Fixed IPI ack/unmask & self-IPI / MPIDR targeting**:
   - Decoded `AIC_EVENT_IPI_OTHER (1)` → `AIC_IPI_OTHER (BIT(0))` and `AIC_EVENT_IPI_SELF (2)` → `AIC_IPI_SELF (BIT(31))` via `decode_ipi_event()`.
   - Acknowledges `AIC_IPI_ACK` before swapping `PENDING_IPIS[cpu]`, encodes the IPI source in high bits of `Ack::raw` (`AIC_RAW_IPI_OTHER`/`AIC_RAW_IPI_SELF`, outside `raw & 0x3ff`), and writes `AIC_IPI_MASK_CLR` (`0x2028`) in `eoi()`.
   - `send_sgi()` emits `AIC_IPI_SELF` (`BIT(31)`) on self-IPI and uses MPIDR Aff0 (`hw_cpu_id(cpu)`) for remote CPUs and `set_target()`.
3. **Prevented infinite IRQ storms on `eoi()`**:
   - Added lock-free `EnabledMask` (`[AtomicU32; 32]`) updated by `set_enabled()` and `init_distributor()`.
   - `eoi()` now writes `AIC_MASK_CLR` for hardware IRQs **only** if `self.enabled.is_enabled(hw)` is true, so `irq::dispatch()`'s `g.disable(ack.intid)` on unhandled IRQs (and top-half driver disables) remain masked.
4. **Added 2 kernel unit tests (`ktest!`)**:
   - `arch::aarch64::gic::aic::apple_aic_register_offsets_and_ipi_decoding`
   - `arch::aarch64::gic::aic::apple_aic_eoi_respects_disabled_irqs`

### Verification
- **Clippy (`Medido`)**:
  - `cargo clippy -p vibe-kernel --target aarch64-unknown-none-softfloat --features selftest`: exit `0`; **0 warnings** in `kernel/src/arch/aarch64/gic/aic.rs` (8 pre-existing warnings in untouched `fbcon.rs`, `dwc2.rs`, `pmgr.rs`, `sn2400.rs`).
- **Kernel build (`Medido`)**:
  - `cargo build -p vibe-kernel --target aarch64-unknown-none-softfloat`: exit `0`.
- **Full QEMU suite (`Medido`)**:
  - `cargo xtask test --tcg --timeout 900`: exit `0` (`xtask: tests PASSED in 378.19s`).
  - `VIBEOS-KTEST: PASS (188/188) in 36069 ms` — includes `arch::aarch64::gic::aic::apple_aic_register_offsets_and_ipi_decoding ... ok (49 us)` and `arch::aarch64::gic::aic::apple_aic_eoi_respects_disabled_irqs ... ok (280 us)`.
  - `VIBEOS-UTEST: PASS (293/293) in 341347 ms`, TLS front `31/31`, clean `consolecheck`.
- **Git hygiene (`Medido`)**:
  - `git status -s` in `G:\Dev\Projects\vibeOS\wt\deep-review`: `M kernel/src/arch/aarch64/gic/aic.rs`, `?? REPORT-DEEP.md`. No commits, branches, push, stash, NAND writes, or touches outside `wt/deep-review`.
- **Physical A8/A8X hardware validation (`Pendiente`)**:
  - Real SMP IPI delivery on 2-core `n61` / 3-core `j81` requires booting on hardware (`dmesg` checking `smp: 2 CPUs online` / `3 CPUs online` and non-zero reschedule IPIs without hangs).
