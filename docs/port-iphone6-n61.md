# vibeOS Port to iPhone 6 (`n61`, Apple A8 T7000)

Public branch: `port/iphone6-n61` at `https://github.com/robcqm-bot/vibeOS`.

## Status: Phase 1 Booting to Desktop on Real Hardware (Verified)

### Phase 1 (Working on real iPhone 6)
- **Apple AIC v1 (`kernel/src/arch/aarch64/gic/aic.rs`)**: support for `apple,t7000-aic` / `apple,aic` (`AIC_EVENT` ack, `AIC_MASK_CLR` unmask on EOI, CPU 0 routing, IPIs).
- **FIQ ARM Generic Timer on Apple Silicon**:
  - `kernel/src/arch/aarch64/cpu.rs`: joint IRQ+FIQ masking (`DAIF.I | DAIF.F`) when AIC is active.
  - `kernel/src/arch/aarch64/exceptions.rs`: `EL1h FIQ` and `EL0 FIQ` vectors wired to `time::timer::handle_fiq()` + `sched::preempt_from_irq()`, and `SPSR_EL0T` with FIQ unmasked.
  - `kernel/src/time/timer.rs`: Apple AIC timer init without a GIC `intid`, checking `CNTV_CTL_EL0.ISTATUS`.
- **Safe UART handling (`kernel/src/console/mod.rs`, `kernel/src/mm/mod.rs`)**: no longer falls back to QEMU's `0x0900_0000` PL011 address when the DTB has no `arm,pl011` node (iPhone 6 uses `apple,s5l-uart`).
- **Early page-table allocator (`kernel/src/mm/mod.rs`)**: picks the largest free RAM gap in the boot-mapped 1 GiB block instead of assuming free space immediately after the kernel image (where `m1n1` packs the DTB/initrd).
- **Early framebuffer console (`kernel/src/console/fbcon.rs`)**: prints early kernel logs and panics directly to the `750×1334` `simple-framebuffer` (remapping across `TTBR1` switch for firmware carveouts), and hands off cleanly on the compositor's first `present()`.
- **Graphical desktop & initrd**: boots `/bin/init` and `/bin/compositor` from `system.img` (`10.8 MiB`) directly on the iPhone 6 Retina display.

## Build & Boot (via `m1n1` / `orchard`)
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

## Roadmap
- **Phase 2**: Apple SPI (`apple,t7000-spi`) + `apple_z2` capacitive touchscreen driver feeding `drivers::input`.
- **Phase 3**: Physical buttons (`apple,t7000-pinctrl` GPIO) + on-screen keyboard / mobile scaling.
- **Phase 4**: USB gadget networking (`dwc2` CDC-ECM/NCM) and/or ANS1 storage.
