# vibeOS Port to iPhone 6 (`n61`, Apple A8 T7000)

Public branch: `port/iphone6-n61` at `https://github.com/robcqm-bot/vibeOS`.

## Implemented Phases

### Phase 1 — Core SoC Bring-up & Desktop (Verified on real iPhone 6)
- **Apple AIC v1 (`kernel/src/arch/aarch64/gic/aic.rs`)**: support for `apple,t7000-aic` / `apple,aic` (`AIC_EVENT` ack, `AIC_MASK_CLR` unmask on EOI, CPU 0 routing, IPIs).
- **FIQ ARM Generic Timer**: joint IRQ+FIQ masking (`DAIF.I | DAIF.F`), `EL1h FIQ` / `EL0 FIQ` vectors, `CNTV_CTL_EL0.ISTATUS`.
- **Safe UART handling (`kernel/src/console/mod.rs`, `kernel/src/mm/mod.rs`)**: skips QEMU's `0x0900_0000` PL011 fallback when the DTB has no `arm,pl011` node.
- **Early page-table allocator (`kernel/src/mm/mod.rs`)**: selects the largest free RAM gap in the boot-mapped 1 GiB block instead of assuming space immediately after the kernel image.
- **Early framebuffer console (`kernel/src/console/fbcon.rs`)**: prints early kernel logs and panics directly to the `750×1334` `simple-framebuffer`, remapping across `TTBR1` for firmware carveouts, and handing off cleanly on the compositor's first `present()`.

### Phase 2 — Capacitive Touchscreen (`kernel/src/drivers/apple/`)
- **Apple PMGR (`pmgr.rs`)**: DTB-driven power-domain controller (`power-management@20e000000`) enabling parent/child power states (`ps_sio`, `ps_i2c0`, `ps_spi2`, `ps_pinctrl`, `ps_usb*`) before peripheral MMIO access.
- **Apple I2C0 (`i2c.rs`)**: PA Semi / Apple I2C master controlling the Chestnut touch HV regulator (`0x27` reg `0x05` bit 4) and D2186 PMIC touch core regulator (`0x74` reg `0x0085` bit 1).
- **Apple T7000 SPI2 (`spi.rs`)**: PIO 8-bit Mode 0 controller (`CFG = 0x4018` -> `0x4038`, 500 kHz) with manual active-low Chip Select on GPIO185.
- **Apple Z2 Gen1 Touchscreen (`z2.rs`)**: powers touch rails and PMGR 32.768 kHz clock (`0x2_0e01_e000`), resets via GPIO2, loads `/lib/firmware/apple/n61-fwstart.z2fw` from initrd (placed locally in gitignored `local-firmware/`), builds HBPP Gen1 calibration packets from `apple,z2-cal-blob` / `apple,z2-prox-cal-blob` in the live DTB, drains 2-phase `0xeb` touch reports on GPIO3, and publishes scaled `EV_ABS` (`ABS_X`/`ABS_Y`) + `BTN_LEFT` events into `drivers::input`.

### Phase 3 — GPIO / Pinctrl & Physical Buttons (`kernel/src/drivers/apple/`)
- **Apple Pinctrl (`pinctrl.rs`)**: `apple,t7000-pinctrl` GPIO input/output driver (`0x2_0e30_0000`).
- **Physical Buttons (`buttons.rs`)**: reads `/gpio-keys` (`Home`, `Power`, `Vol+`, `Vol-`, `Mute`) and publishes `EV_KEY` events into `drivers::input`.

### Phase 4 — USB Peripheral Networking (`kernel/src/drivers/apple/dwc2.rs`)
- **Apple DWC2 OTG (`dwc2.rs`)**: maps `apple,t7000-dwc2` (`0x2_0c10_0000`, IRQ `0xb6`), wires AIC IRQ dispatch, and registers `usb0` (`NetDevice`) with `vibeOS`'s `vibe-net` stack (foundation for full CDC-ECM bulk data path).

#### U-02a: FIFO and control-path recovery

FIFO depths are words, not bytes. `GHWCFG3` supplies the actual total; optional
`g-rx-fifo-size`, `g-np-tx-fifo-size`, and `g-tx-fifo-size` override the allocation.
An invalid allocation keeps the gadget disconnected. EP1 IN (TX FIFO 1) needs space for one HS packet
(128 words), rather than the whole Ethernet frame: FIFO-empty interrupts refill it in
whole USB packets. The final short packet/ZLP still terminates the ECM frame.

An oversized or hardware-dropped RX frame stays in discard mode through the next short
packet/ZLP. `OUT_DONE` is only a USB packet completion and must not end that discard mode.
Reset FIFO flushes use bounded timer steps; a 100 ms watchdog services missed IRQs and
re-arms disabled endpoints without resetting live transfers or clearing a deliberate STALL.
The driver's `dwc2_*` kernel self-tests cover these pure decisions, SETUP validation, and
MAC derivation. Endpoint log counters count USB packets (including ZLPs), errors, and
overflows; `spurious-irqs`, `missed-irqs`, and the flush state accompany them. Snapshots are
logged from the network thread at most once every five seconds after activity.

MAC identity uses the controller's `local-mac-address`, otherwise controller/root
`serial-number`, otherwise the historical fallback. Addresses are local unicast; the ECM
host address differs from the device address and follows the same board identity.

References: [DWC2 register definitions](https://github.com/torvalds/linux/blob/master/drivers/usb/dwc2/hw.h),
[gadget FIFO handling](https://github.com/torvalds/linux/blob/master/drivers/usb/dwc2/gadget.c),
and [DT FIFO properties](https://github.com/torvalds/linux/blob/master/Documentation/devicetree/bindings/usb/dwc2.yaml).
These establish register/property meanings, not verification on this phone. QEMU `virt`
does not emulate the Apple controller. Next hardware check: record FIFO depths and endpoint
counters during HS/FS enumeration, 1514-byte transfers, exact-MPS frames, and unplug/reset.
The development sandbox denied WSL access (`Wsl/E_ACCESSDENIED`); an ARM64 metadata check
and a direct self-test kernel link passed, but executing the self-tests and phone validation
remain necessary. No new tool or skill is warranted for this driver-specific change.

#### O-03: composite USB serial console

ACM is enabled by default; `usbacm=off` restores the original ECM-only device and
80-byte configuration descriptor. The composite device uses the IAD class triplet
`ef/02/01`: ECM remains interfaces 0/1 with EP1 bulk IN (`0x81`), EP2 bulk OUT (`0x02`) and EP3
notification IN (`0x83`); ACM uses interfaces 2/3, EP5 bulk IN/OUT (`0x85`/`0x05`) and EP6
notification IN (`0x86`). The A8 core fixes endpoint directions (EP1/EP3 IN only, EP2/EP4 OUT
only, EP0 and EP5..EP8 bidirectional; measured `DAINTMSK` readback `0x01f501eb`), so no
descriptor may use an OUT on EP1/EP3 or an IN on EP2/EP4. `DIEPCTL.TXFNUM` is the TX FIFO
index (EP1 IN=1, EP3 IN=2, EP5 IN=3, EP6 IN=4), not the endpoint number. Its configuration
descriptor is 154 bytes, with 64-byte FS / 512-byte HS bulk packets. The ACM function
advertises line coding/control-state requests and SERIAL_STATE notifications.

The FIFO allocator reserves 128 words for TX FIFO 3 (ACM data, EP5) and 16 for TX FIFO 4 (ACM notify, EP6), then validates the
whole allocation against `GHWCFG3`, including DT overrides. An invalid layout stays
disconnected; it never silently overlaps the ECM FIFOs. The 2048-byte ACM TX ring
is best-effort: full, suspended, unconfigured or contended writes are dropped and
counted. DTR/RTS and the seven line-coding bytes are stored but do not alter the
virtual console. Reset/unconfiguration retires transfers and flushes dedicated
FIFOs using bounded timer steps before reuse, rather than waiting in the USB IRQ.

`dwc2::console_write` is the nonblocking output hook. `fs::console::register_input`
creates the same console object used by UART input; `receive_input` accepts only
the remaining space in its 4096-byte preallocated queue and signals READABLE.
The serial shell can therefore run on Apple without a PL011. Framebuffer-console
log writes are mirrored before GUI handover checks, and console-object writes are
mirrored after the existing console output path. `console/mod.rs` is unchanged.
Direct `DEBUG_WRITE` bypasses these hooks; mirroring it would require an additional
hook in the protected console module or handler. Panic output is not mirrored, and
IRQ-driven USB cannot guarantee delivery while interrupts are disabled or the USB
lock is held. Messages emitted before DWC2 registration are not replayed.

Descriptor/FIFO, TX-ring, request-validation, asynchronous reset and bounded RX
tests run as kernel self-tests. QEMU `virt` checks their logic and the existing UART
path, but does not emulate this Apple USB peripheral. Hardware acceptance still
requires Linux `cdc_acm` / Windows `usbser.sys` binding, both speeds, bidirectional
serial traffic with ECM traffic in parallel, unplug/replug, suspend/resume and
repeated configuration changes. No hardware binding or throughput is inferred from
descriptor tests alone.

#### P-03d: PCIe/Wi-Fi power policy

On n61, PCIe/Wi-Fi is disabled by default because no Wi-Fi driver consumes the
enumerated BCM4345 device. Use `pcie=on` for bring-up; `pcie=off` is explicit and
logs `apple-pcie: disabled (pcie=off)`. The driver leaves firmware-owned PMGR
domains unchanged because this tree does not establish a safe power-down protocol,
but asserts the DT-described Wi-Fi `device-wake-gpios` and PCIe port
`reset-gpios` when available. To verify on a phone, capture the `sn2400`/`bq27540`
battery-current log lines for the same idle workload with `pcie=on` and
`pcie=off`, after allowing several minutes for the readings to settle; compare
the median current and record temperature, screen state, and USB connection.

## Build & Boot (via `m1n1` / `orchard`)
Place your privately extracted `n61-fwstart.z2fw` in `local-firmware/apple/n61-fwstart.z2fw` (gitignored, never committed), then:
```bash
cargo xtask build --release
gzip -9 -c target/vibeos/release/kernel.bin > target/vibeos/n61/Image.gz
orchard run \
  --kernel target/vibeos/n61/Image.gz \
  --dtb /path/to/t7000-n61.dtb \
  --initramfs target/vibeos/release/system.img \
  --bootargs "theme=dark swcursor" \
  --boot ibss --no-wait
```
