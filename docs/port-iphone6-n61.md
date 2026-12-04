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
