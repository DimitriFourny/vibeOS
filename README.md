# vibeOS — Apple A8 / iPhone 6 (`n61`) Port

A bare-metal **arm64** operating system written from scratch in **pure Rust** (zero third-party crates), ported to real Apple Silicon hardware: the **iPhone 6 (`n61`, Apple A8 T7000)** with a touch-first mobile interface, built-in on-screen keyboard, and custom Rust hardware drivers.

| Touch Home Screen (`750×1334 @2x`) | App + On-Screen Touch Keyboard |
|---|---|
| ![vibeOS iPhone 6 Home Screen](docs/screenshots/iphone6-home.png) | ![vibeOS iPhone 6 Terminal + OSK](docs/screenshots/iphone6-osk.png) |

> **Origin:** Upstream [vibeOS](CLAUDE.md) is an experimental zero-dependency Rust OS built for QEMU `virt` (`core` + `alloc` only, ~260k lines of Rust, 42 userspace programs, TCP/IP + TLS 1.3 + SSH-2, custom 2D compositor and widget toolkit). This branch (`port/iphone6-n61`) brings it to **real bare-metal Apple A8 hardware** and transforms the compositor into a native touch-first mobile shell on portrait screens.

---

## Running on Real Hardware: iPhone 6 (`n61` / Apple A8 T7000)

Nothing is flashed to NAND — vibeOS boots cleanly into RAM via `checkm8` → `iBSS`/`iBEC` → `m1n1` (`Image.gz` + `system.img` initramfs + `t7000-n61.dtb`), leaving iOS or Linux installs on internal storage untouched.

### Active Bare-Metal Rust Drivers (`kernel/src/drivers/apple/`)

| Subsystem | Driver | Status |
|---|---|---|
| **Interrupt Controller** | Apple AIC (`apple,t7000-aic`) | Working |
| **Power Domains** | Apple PMGR (`apple,t7000-pmgr`) | Working — walks `power-domains` phandle chains before MMIO |
| **CPU Frequency Boost** | Apple DVFS (`apple,t7000-cluster-cpufreq`) | Working — boosts Typhoon cluster to `opp06` (**1.392 GHz**) |
| **Display** | `apple,simple-framebuffer` (`750×1334` XRGB8888) | Working |
| **Backlight** | Apple DWI 2-wire (`apple,t7000-dwi-bl`) | Working — hardware brightness `0..=2047` & sleep/wake |
| **Pinmux & GPIO** | Apple pinctrl (`apple,t7000-pinctrl`) | Working |
| **I²C Controllers** | PA Semi / Apple I2C0 & I2C1 (`apple,t7000-i2c`) | Working — Chestnut (`0x27`), D2186 PMIC (`0x74`), SN2400 (`0x75`) |
| **SPI Controller** | Apple T7000 legacy PIO SPI2 (`apple,t7000-spi`) | Working — drives the touch digitizer |
| **Touchscreen** | Apple Z2 (`apple,n61-touchscreen`) | Working — firmware upload, T7000 touch clock, GPIO3 IRQ, multi-touch framing |
| **Physical Buttons** | `gpio-keys` (`Home`, `Power`, `Vol+`, `Vol-`, `Mute`) | Working — wired to backlight, sleep/wake, Home & theme toggle |
| **Watchdog Reboot** | Apple WDT (`apple,t7000-wdt`) | Working — clean SoC hardware reboot via `WD1` |
| **Hardware Entropy** | Apple A8 timing-jitter RNG (`apple/rng.rs`) | Working — SHA-256 `CNTVCT_EL0` jitter enables SSH-2 & TLS 1.3 without `virtio-rng` |
| **USB Networking** | Synopsys DWC2 (`apple,t7000-dwc2`) | Verified High-Speed CDC-ECM Ethernet (`05ac:4145`, `usb0` → `vibe-net` TCP/IP & SSH) |
| **PCIe & DART IOMMU** | Apple T7000 PCIe/DART (`apple/dart.rs`, `apple/pcie.rs`) | Phase 2 — DART IOMMU probe, `PORT_APPCLK`/`PORT_PERST`/`LTSSM` link training & Broadcom `14e4:43ab` BAR enumeration |
| **Wall Clock** | `rtc.rs` (`wall=` + `hosttz=` bootargs / PL031) | Working — real local date and time |

### Physical Button Controls on iPhone 6

- **Home** — returns to the Touch Home Screen (minimizes active app, hides keyboard)
- **Power** — toggles hardware screen backlight sleep/wake
- **Vol+ / Vol-** — steps hardware screen backlight brightness up / down
- **Mute Switch** — toggles Dark / Light theme

### Touch-First Mobile Interface (`libs/wm/`)

When running on a portrait display (`height > width`), the compositor automatically switches from the desktop shell to **Phone Mode** (`scale=200` → `375×667` logical pt, exact iPhone 6 `@2x` Retina):

- **Top Status Bar** — real local clock, active app title, live CPU/RAM mini-meters, and Quick Settings / Power menu.
- **Always-On Touch Home Screen** — hero clock & date, hardware status badge, and a **3×4 squircle app grid** for all 12 GUI apps (*About, Widgets, Terminal, Agent, Files, Editor, Calculator, System Monitor, Settings, Photos, Arcade, Browser*).
- **Frameless Edge-to-Edge Windowing + Touch Swipe-to-Scroll** — maximized apps fill the entire work area without redundant desktop title bars (+76 px extra vertical space), and vertical finger swipes scroll any app smoothly without stray clicks.
- **Floating Bottom Navigation Bar** — 4 large touch targets: **Home**, **Apps** (switcher + open-window badge), **Keys** (keyboard toggle), and **Close / Power**.
- **Built-In On-Screen Touch Keyboard (OSK)** — two layers (`ABC` and `123`/symbols including `Esc`, `|`, `~`), one-shot `Shift` and `Ctrl` (for `Ctrl+C`/`Ctrl+D` in Terminal), arrow keys, `Tab`, `Del`, and `Enter`. Opening the keyboard automatically resizes the active app above it so prompts and text fields stay visible.

### Native Pure-Rust Mobile Apps Added for iPhone 6

- **Browser (`/bin/browser`)** — Fast, memory-safe, security-first GUI web browser: HTTPS-first **TLS 1.3 + X.509** certificate verification (111 Mozilla roots), **zero JavaScript** (immune to JS/DOM exploits), zero cookies/trackers, SSRF/private-IP refusal, streaming gzip, one-tap bookmarks, and clickable links.
- **Photos (`/bin/viewer`)** — Native pure-Rust image gallery & decoder supporting **PNG** (via `vibe-flate` + all 5 scanline filters), **Baseline JPEG** (fixed-point integer IDCT, no `libm`), **BMP**, and **PPM**, with `Fit / 1:1 / 2x` touch zoom.
- **Arcade (`/bin/arcade`)** — Pure-Rust **CHIP-8** retro emulator with a Game Boy-style **touch gamepad** (D-Pad + A/B, 3 retro palettes) and 3 built-in playable ROMs (*Breakout*, *Pong*, *IBM Demo*) plus `.ch8` file loading.

---

## Progress: December 2026 (branch `dev/overnight`)

Goal: every block of the iPhone 6 working from Rust, each one powered only while it is in use. Everything below is
pure Rust (no C, no external assembly), host- and QEMU-tested; items marked *phone test pending* have not yet been
confirmed on the device.

| Area | What landed | Status |
|---|---|---|
| **SMP** | Both Typhoon cores started with Apple's method (no PSCI on Apple SoCs) | Integrated, phone test pending |
| **Power** | Idle-activity cuts, cpufreq governor, PMGR failure handling, PCIe/Wi-Fi powered off when unused, GPIO interrupts for buttons instead of polling, display blanking on inactivity | Integrated; battery measurements ongoing |
| **USB** | DWC2 fixes and endpoint rework; CDC-ACM serial console next to CDC-ECM networking | Integrated, phone test pending |
| **Storage over USB** | `/data` in RAM, or a network block device (NBD) served by the PC (`cargo xtask nbd-serve`) | Integrated |
| **Snapshots** | Named copy-on-write snapshots of `/data` (`/bin/snap`) | Integrated |
| **Observability** | Kernel log ring + `/bin/dmesg`, `/bin/irqtop` (live IRQ and wake-up view), klog dump | Integrated |
| **DMA** | Cache maintenance, DART IOMMU and `iommu-map` foundations for the A8 | Integrated |
| **Crypto** | ARMv8 SHA-2 / AES / PMULL paths with runtime detection (software fallback kept); WPA2 primitives: SHA-1, PBKDF2, AES-KW, AES-CMAC, key derivation, with standard vectors | Integrated |
| **Display** | `apple,simple-framebuffer` & opt-in `display_pipe` (`pageflip=on`, `750×1334`) | `simplefb` working; `display_pipe` page-flip/vsync integrated (phone test pending) |
| **Power & Battery** | `hdq` (`bq27540`), `sn2400` USB-coordinated charging, `pmic_rtc` (D2186), `d2186_gpio` | Integrated (phone test pending) |
| **Haptics** | TI DRV2604 (`drv2604.rs`, I2C1 `0x5a`, `haptics=on`) | Integrated (phone test pending) |
| **Wi-Fi** | `vibe-brcm`: BCM4345 FullMAC PCIe protocol; `brcmfmac` + D2186 `REG_ON`/PERST worker (`wifi=on`) | Library + power-on/FW loader integrated (phone test pending); scan & WPA2 join in progress |
| **Networking** | Up to 4 interfaces plus loopback: hot-plug, per-address ports, `NET_IFACES`, `ifconfig` lists every interface | Integrated (QEMU-tested with two NICs) |
| **Bluetooth** | `vibe-bt` (H4, HCI, Broadcom patchram, L2CAP, HID, SSP); S5L UART + BCM4345B0 bring-up (`bt=on`) wired to D2186 GPIO | Integrated (phone test pending); A2DP in progress |
| **Audio** | A8 MCA2 path at 48 kHz TDM 8x16 by PIO: a silent 10 s test tone (`audiotest=tone`) with the speaker amp held in reset | Integrated, phone test pending |
| **Internal storage** | ANS1 discovery and read-only command encoding behind `ans=ro`; no request is sent yet and no write command exists in the code | Groundwork only |
| **Touch UI** | Touch fixes in the compositor, phone mode decoupled from aspect ratio, OSK fixes, `0/90/180/270`° rotation (`orientation=`), responsive landscape home grid | Integrated |

**In progress now:** Wi-Fi WPA2 join, ambient light sensor (CT819), A2DP audio to Bluetooth headphones, audio core (`vibe-audio`) and FLAC/MP3 decoders (`vibe-codec`), speaker output, constant-time P-256 for TLS, and read-only access to the internal storage (driver + GPT/APFS reader `vibe-apfs`). Writing to the internal NAND stays out of scope until it is explicitly decided.

---

## How Light It Is

- **Zero third-party crates** — kernel, libraries, 47 user programs, and build tool depend only on Rust `core` / `alloc` (and `std` on host).
- **Compressed kernel (`n61/Image.gz`)**: ~590 KiB (uncompressed `kernel.bin` ~1.1 MiB).
- **Full system image (`system.img`)**: ~13.0 MiB (47 userland programs, TrueType fonts, CA roots, Z2 touch firmware, sample gallery images).
- **Tickless & damage-tracked** — idle CPUs sleep in `wfi`; compositor redraws only damaged rectangles.

### Desktop Mode (QEMU `virt`)

Desktop mode remains 100% intact on landscape screens and QEMU:

| | |
|---|---|
| ![Desktop](docs/screenshots/desktop.png) | ![Files and Editor](docs/screenshots/files-editor.png) |

---

## Building & Testing

### Build for iPhone 6 (`n61`)

```sh
# 1. Run host unit & compositor tests (including 750x1334 phone-mode, PNG/JPEG, CHIP-8, and Browser tests)
cargo test -p vibe-proto -p vibe-wm -p viewer -p arcade -p browser

# 2. Build release kernel + userland system.img
cargo xtask build --release

# 3. Compress kernel image for m1n1 / orchard
mkdir -p target/vibeos/n61
gzip -9 -c target/vibeos/release/kernel.bin > target/vibeos/n61/Image.gz
```

Recommended kernel bootargs for iPhone 6 (`n61`):

```text
theme=dark scale=200 wall=<unix_utc_secs> hosttz=<±HH:MM> ip=172.16.42.1/24,172.16.42.2
```

### Build & Run in QEMU

```sh
cargo xtask run                   # boot to the desktop in a QEMU window
cargo xtask run --theme dark      # ... with the dark theme
cargo xtask run --headless        # serial console only
cargo xtask test                  # kernel self-tests + userspace suite
cargo xtask e2e                   # end-to-end display/input pixel tests
```

---

## Current Limits (iPhone 6 `n61`)

- Runs in RAM: nothing is written to the internal NAND (intentionally safe for existing installs).
- IPv4 only. Networking today goes over USB CDC-ECM (`usb0`); Wi-Fi and Bluetooth are libraries plus drivers in
  progress, not usable yet. No audio output, camera ISP, cellular modem or 3D GPU yet.
- New drivers and the second CPU core are integrated but still waiting for their test on the phone.
- Built-in cryptography is tested against standard vectors (Wycheproof / NIST CAVP) but unaudited: do not use it for
  sensitive secrets.

## Licence

MIT ([LICENSE](LICENSE)). Bundled fonts (`Lato`, `Source Code Pro`) are under the SIL Open Font License 1.1 (`assets/fonts`).
