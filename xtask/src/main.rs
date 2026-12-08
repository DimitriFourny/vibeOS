//! vibeOS build tool: `cargo xtask <build|run|test> [options]`.

mod agentkey;
mod consolecheck;
mod disk;
mod e2e;
mod e2e_agent;
mod e2e_apps;
mod e2e_desktop;
mod e2e_display;
mod e2e_display_fixed;
mod e2e_editor;
mod e2e_files;
mod e2e_net;
mod e2e_netui;
mod e2e_remote;
mod e2e_settings;
mod e2e_ssh;
mod e2e_terminal;
mod e2e_user;
mod fakemodel;
mod fat;
mod fstest;
mod gpt;
mod image;
mod nbdserve;
mod netserve;
mod qemu;
mod qmp;
mod relay;
mod screenshot;
mod ssh;
mod tlsfront;
mod tlsserve;
mod uefi;
mod userland;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use qemu::{Accel, Bus, Display, Gpu, QemuConfig};

const KERNEL_TARGET: &str = "aarch64-unknown-none-softfloat";

/// Build the test configuration: kernel with the `selftest` feature (self-tests, `gfxdemo`),
/// `/bin/tests` in the system image. Set by `test`, `e2e`, `fstest` and `--selftest`; the
/// outputs get their own names (`kernel-selftest.bin`, `system-selftest.img`) so the two
/// configurations never overwrite each other.
static SELFTEST: AtomicBool = AtomicBool::new(false);

pub fn selftest() -> bool {
    SELFTEST.load(Ordering::Relaxed)
}

const USAGE: &str = "\
usage: cargo xtask <command> [options]

commands:
  build                 build the kernel image (target/vibeos/<profile>/kernel.bin) and the
                        system image (system.img)
  image                 build the UEFI-bootable disk image target/vibeos/<profile>/vibeos.img
                        (GPT: FAT32 ESP with EFI/BOOT/BOOTAA64.EFI, the kernel, system.img and
                        cmdline.txt from --append and the desktop options; a blank vibeOS
                        data partition); `--check` re-reads it and runs the host's tools,
                        `--data-mib N` sizes the data partition (default 256)
  run                   build and boot in QEMU (window + serial on stdio)
  test                  build and run the in-kernel self-tests headless (with test disks)
  screenshot OUT.png    boot headless, optionally inject input, save the screen
                        (`cargo xtask screenshot --help` for the script syntax)
  e2e                   end-to-end display/input checks: the kernel `gfxdemo` boot mode, the
                        userspace path (`ugfx`: init -> /bin/gfxdemo), then the desktop
                        (compositor + apps), terminal, apps, files, editor, settings;
                        display (resolution / UI scale); the SSH server against the host's
                        ssh client;
                        `--only kernel|user|desktop|terminal|apps|files|editor|settings|display|ssh`
  fstest                persistent filesystem: persistence across reboot, foreign/no disk,
                        power cuts at random moments + host fsck (`--iterations N`,
                        `--bench` for throughput numbers); scratch images only
  relay                 the agent's relay to the model providers on 127.0.0.1:8787 (plain HTTP
                        from the guest, HTTPS upstream through the host's curl; keys from
                        ANTHROPIC_API_KEY / DEEPSEEK_API_KEY; `--port N`, `--upstream URL`)
  disk <cmd> [args]     inspect/modify the persistent disk image from the host (`vibefs`
                        tool: ls, cat, put, get, fsck, mkfs, ...; `cargo xtask disk help`)
  nbd-serve             host NBD server for the kernel's client (`nbd=<ip>:<port>/<export>`):
                        newstyle handshake, READ/WRITE/FLUSH/DISC, one client at a time;
                        serves --disk FILE (created and formatted when missing), listening
                        on --listen ADDR:PORT (default 0.0.0.0:10809), export --export NAME;
                        `test` also boots the /data kernel test against one of these

options:
  --release             release profile
  --selftest            build/run/screenshot: the test configuration (kernel self-tests and
                        `gfxdemo`, /bin/tests in the image); always on for test, e2e, fstest
  --tcg                 force TCG emulation (default: HVF/KVM when available)
  --headless            run: no window, serial console only
  --smp N               number of CPUs (default 1)
  --mem MB              RAM size in MiB (default 512)
  --gic 2|3             GIC version (default 3; HVF supports only 3)
  --append ARGS         extra kernel command line
  --kbd us|fr           desktop keyboard layout (kernel cmdline `kbd=`)
  --theme light|dark    desktop theme (`theme=`)
  --swcursor            desktop draws the pointer itself (visible in screenshots)
  --res WxH             screen resolution: the virtio-gpu boots in this mode (default
                        1280x800) and it wins over a resolution saved in the desktop
                        preferences (`res=`)
  --scale PCT           desktop UI scale: 100, 125, 150, 175 or 200 (`scale=`; it must
                        leave at least 800x480 logical pixels, else it is lowered)
  --uefi                run/test/e2e/screenshot: boot EDK2 from the disk image (like `image`)
                        instead of -kernel/-initrd (combine with --gpu ramfb for the GOP
                        framebuffer path)
  --gpu virtio|ramfb|none
                        display device (default virtio): `ramfb` is a plain framebuffer
                        (no hardware cursor; the desktop draws the pointer), `none` boots
                        to the serial shell without a display
  --bus mmio|pci|mixed  where the virtio devices sit (default mmio): `pci` uses the
                        virtio-*-pci devices on the PCIe host bridge (the rng behind a
                        root port), `mixed` puts some on each bus; combines with --uefi
                        and --gpu
  --tz MINUTES          desktop time zone, minutes east of UTC (`tz=`; without it `run`
                        passes the host's offset as `hosttz=`, a default the zone saved
                        in /data/etc/desktop.conf overrides)
  --disk FILE           attach FILE as a virtio-blk disk (created, 64 MiB, if missing);
                        `run` attaches target/vibeos/disk.img (256 MiB, mounted at /data)
                        by default
  --no-disk             run: boot without the default disk
  --no-net              no network card (default: virtio-net on QEMU user networking, so
                        the guest has 10.0.2.15 by DHCP, the host is 10.0.2.2)
  --no-rng              no virtio-rng entropy device: the kernel CSPRNG must fail closed
  --ca-bundle FILE      build: the PEM CA bundle the image's trust store (/etc/ssl/roots.bin)
                        is made from (default: the host's, e.g. /etc/ssl/cert.pem)
                        (`test` adds `norng` to the command line so the suite expects it)
  --brcm-fw DIR         build/run/image: copy the n61 BCM4345 firmware and board NVRAM from DIR
                        into the image at /lib/firmware/brcm (never stored in the repository)
  --hostfwd RULE        run: forward a host port to the guest (QEMU syntax, repeatable),
                        e.g. --hostfwd tcp::8080-:80
  --relay               run: also start the agent's relay (`cargo xtask relay`) on 127.0.0.1:8787
  --ssh [PORT]          run: start the SSH server (`sshd=22`) and forward 127.0.0.1:PORT
                        (default 2222) to it: `ssh -p 2222 vibe@127.0.0.1`
  --ssh-key FILE.pub    run: authorize the ssh-ed25519 key(s) of FILE.pub in the data disk
                        (/data/etc/ssh/authorized_keys; a blank disk is formatted first)
  --agent-key PROVIDER  run: store the agent's API key (anthropic|deepseek) in the data disk's
                        protected secret store (/data/.secrets), read from the host's
                        ANTHROPIC_API_KEY / DEEPSEEK_API_KEY now; the agent started from the
                        launcher then calls the provider directly over HTTPS (no relay).
                        The disk image FILE then holds the key in clear (run only)
  --agent-origin URL    run, with --agent-key: send that key only to this https://host[:port]
                        instead of the provider's own API
  --timeout SECS        kill QEMU after SECS (test default 120, 240 with software emulation)
  --qemu-log FILE       TCG: log interrupts and guest errors to FILE
  -- ARGS...            extra raw QEMU arguments
";

#[derive(Clone)]
struct Opts {
    release: bool,
    tcg: bool,
    headless: bool,
    smp: u32,
    mem_mb: u32,
    gic: u32,
    append: String,
    timeout: Option<u64>,
    qemu_log: Option<String>,
    extra: Vec<String>,
    disk: Option<String>,
    no_disk: bool,
    /// Desktop boot options (`kbd=fr`, `theme=dark`, ...), appended to the command line.
    desktop: Vec<String>,
    tz_given: bool,
    /// virtio-gpu boot mode (`--res`).
    screen: (u32, u32),
    gpu: Gpu,
    uefi: bool,
    /// No virtio-net NIC.
    no_net: bool,
    /// Second virtio-net NIC on 10.0.3.0/24 (`--net2`).
    net2: bool,
    /// No virtio-rng.
    no_rng: bool,
    /// `--bus`: where the virtio devices sit.
    bus: Bus,
    /// `run`: QEMU `hostfwd` rules (`tcp::8080-:80`).
    hostfwd: Vec<String>,
    /// `run`: start the agent's relay alongside QEMU.
    relay: bool,
    /// `run --ssh`: host port forwarded to the guest's sshd.
    ssh: Option<u16>,
    /// `run --ssh-key`: a public key file to authorize.
    ssh_key: Option<String>,
    /// `run --agent-key`: the provider whose key to store from the host's environment.
    agent_key: Option<String>,
    /// `run --agent-origin`: where that key may be sent (default: the provider's API).
    agent_origin: Option<String>,
    /// External directory containing proprietary n61 BCM4345 firmware blobs.
    brcm_fw: Option<String>,
}

fn parse(args: &[String]) -> Result<Opts, String> {
    let mut o = Opts {
        release: false,
        tcg: false,
        headless: false,
        smp: 1,
        mem_mb: 512,
        gic: 3,
        append: String::new(),
        timeout: None,
        qemu_log: None,
        extra: Vec::new(),
        disk: None,
        no_disk: false,
        desktop: Vec::new(),
        tz_given: false,
        screen: qemu::SCREEN,
        gpu: Gpu::Virtio,
        uefi: false,
        no_net: false,
        net2: false,
        no_rng: false,
        bus: Bus::Mmio,
        hostfwd: Vec::new(),
        relay: false,
        ssh: None,
        ssh_key: None,
        agent_key: None,
        agent_origin: None,
        brcm_fw: None,
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = |name: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match a.as_str() {
            "--release" => o.release = true,
            "--selftest" => SELFTEST.store(true, Ordering::Relaxed),
            "--tcg" => o.tcg = true,
            "--headless" => o.headless = true,
            "--smp" => o.smp = val("--smp")?.parse().map_err(|_| "bad --smp")?,
            "--mem" => o.mem_mb = val("--mem")?.parse().map_err(|_| "bad --mem")?,
            "--gic" => o.gic = val("--gic")?.parse().map_err(|_| "bad --gic")?,
            "--append" => o.append = val("--append")?,
            "--timeout" => {
                o.timeout = Some(val("--timeout")?.parse().map_err(|_| "bad --timeout")?)
            }
            "--qemu-log" => o.qemu_log = Some(val("--qemu-log")?),
            "--disk" => o.disk = Some(val("--disk")?),
            "--gpu" => {
                let v = val("--gpu")?;
                o.gpu = Gpu::parse(&v)
                    .ok_or_else(|| format!("bad --gpu {v} (virtio, ramfb or none)"))?;
            }
            "--no-disk" => o.no_disk = true,
            "--uefi" => o.uefi = true,
            "--no-net" => o.no_net = true,
            "--net2" => o.net2 = true,
            "--no-rng" => o.no_rng = true,
            "--ca-bundle" => {
                let v = val("--ca-bundle")?;
                if !Path::new(&v).is_file() {
                    return Err(format!("--ca-bundle {v}: no such file"));
                }
                let _ = tlsserve::CA_BUNDLE.set(v);
            }
            "--brcm-fw" => o.brcm_fw = Some(val("--brcm-fw")?),
            "--bus" => {
                let v = val("--bus")?;
                o.bus =
                    Bus::parse(&v).ok_or_else(|| format!("bad --bus {v} (mmio, pci or mixed)"))?;
            }
            "--hostfwd" => o.hostfwd.push(val("--hostfwd")?),
            "--relay" => o.relay = true,
            "--ssh" => {
                // An optional port.
                let port = it.clone().next().and_then(|v| v.parse::<u16>().ok());
                if port.is_some() {
                    it.next();
                }
                o.ssh = Some(port.filter(|&p| p != 0).unwrap_or(ssh::DEFAULT_PORT));
            }
            "--ssh-key" => o.ssh_key = Some(val("--ssh-key")?),
            "--agent-key" => o.agent_key = Some(val("--agent-key")?),
            "--agent-origin" => o.agent_origin = Some(val("--agent-origin")?),
            "--kbd" => o.desktop.push(format!("kbd={}", val("--kbd")?)),
            "--theme" => o.desktop.push(format!("theme={}", val("--theme")?)),
            "--swcursor" => o.desktop.push("swcursor".into()),
            "--res" => {
                let v = val("--res")?;
                o.screen = parse_res(&v).ok_or_else(|| format!("bad --res {v} (WIDTHxHEIGHT)"))?;
                o.desktop.push(format!("res={}x{}", o.screen.0, o.screen.1));
            }
            "--scale" => {
                let v = val("--scale")?;
                if !["100", "125", "150", "175", "200"].contains(&v.as_str()) {
                    return Err(format!("bad --scale {v} (100, 125, 150, 175 or 200)"));
                }
                o.desktop.push(format!("scale={v}"));
            }
            "--tz" => {
                let v: i32 = val("--tz")?.parse().map_err(|_| "bad --tz")?;
                o.desktop.push(format!("tz={v}"));
                o.tz_given = true;
            }
            "--" => {
                o.extra.extend(it.by_ref().cloned());
            }
            other => return Err(format!("unknown option '{other}'")),
        }
    }
    Ok(o)
}

/// `"1920x1200"` within what virtio-gpu and the desktop accept (320x240 ..= 4096x4096).
fn parse_res(v: &str) -> Option<(u32, u32)> {
    let (w, h) = v.split_once(['x', 'X'])?;
    let (w, h): (u32, u32) = (w.trim().parse().ok()?, h.trim().parse().ok()?);
    ((320..=4096).contains(&w) && (240..=4096).contains(&h)).then_some((w, h))
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn profile(o: &Opts) -> &'static str {
    if o.release { "release" } else { "debug" }
}

/// Builds the kernel and returns the path of the bootable image.
fn build(o: &Opts) -> Result<PathBuf, String> {
    let root = root();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = Command::new(cargo);
    cmd.current_dir(&root)
        .args(["build", "-p", "vibe-kernel", "--target", KERNEL_TARGET]);
    if o.release {
        cmd.arg("--release");
    }
    if selftest() {
        cmd.args(["--features", "selftest"]);
    }
    let st = cmd.status().map_err(|e| format!("cargo: {e}"))?;
    if !st.success() {
        return Err("kernel build failed".into());
    }
    let elf_path = root
        .join("target")
        .join(KERNEL_TARGET)
        .join(profile(o))
        .join("vibe-kernel");
    let elf = std::fs::read(&elf_path).map_err(|e| format!("{}: {e}", elf_path.display()))?;
    let flat = image::elf_to_flat(&elf)?;
    let out_dir = root.join("target").join("vibeos").join(profile(o));
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let out = out_dir.join(if selftest() {
        "kernel-selftest.bin"
    } else {
        "kernel.bin"
    });
    std::fs::write(&out, &flat).map_err(|e| e.to_string())?;
    userland::build(&root, o.release, o.brcm_fw.as_deref())?;
    eprintln!(
        "xtask: kernel image {} ({} KiB)",
        out.display(),
        flat.len().div_ceil(1024)
    );
    Ok(out)
}

/// Builds the UEFI loader (always optimised: it is small and runs once per boot).
fn build_loader() -> Result<Vec<u8>, String> {
    let root = root();
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let st = Command::new(cargo)
        .current_dir(&root)
        .args([
            "build",
            "-p",
            "vibe-efi",
            "--bin",
            "vibe-efi",
            "--target",
            "aarch64-unknown-uefi",
            "--release",
        ])
        .status()
        .map_err(|e| format!("cargo: {e}"))?;
    if !st.success() {
        return Err("UEFI loader build failed".into());
    }
    let p = root.join("target/aarch64-unknown-uefi/release/vibe-efi.efi");
    std::fs::read(&p).map_err(|e| format!("{}: {e}", p.display()))
}

/// Writes the bootable disk image for `kernel` + the system image with `cmdline`.
fn write_uefi_image(
    o: &Opts,
    kernel: &Path,
    cmdline: &str,
    out: &Path,
    data_mib: u64,
) -> Result<(), String> {
    let loader = build_loader()?;
    let kernel = std::fs::read(kernel).map_err(|e| format!("{}: {e}", kernel.display()))?;
    let sys_path = userland::image_path(&root(), o.release);
    let system = std::fs::read(&sys_path).map_err(|e| format!("{}: {e}", sys_path.display()))?;
    let c = uefi::Contents {
        loader: &loader,
        kernel: &kernel,
        system: &system,
        cmdline,
    };
    let used = uefi::write_image(out, &c, data_mib)?;
    eprintln!(
        "xtask: UEFI disk image {} (loader {} KiB, ESP {} KiB used of {} MiB, data partition {} MiB)",
        out.display(),
        loader.len().div_ceil(1024),
        used / 1024,
        uefi::ESP_MIB,
        data_mib
    );
    Ok(())
}

/// The command line options and desktop settings joined (what `-append` or cmdline.txt get).
fn cmdline(o: &Opts, append: &str) -> String {
    let mut cmdline = append.to_string();
    for a in std::iter::once(&o.append).chain(&o.desktop) {
        if a.is_empty() {
            continue;
        }
        if !cmdline.is_empty() {
            cmdline.push(' ');
        }
        cmdline.push_str(a);
    }
    cmdline
}

/// `cargo xtask image [--check] [--data-mib N]`.
fn image_cmd(args: &[String]) -> Result<ExitCode, String> {
    let mut check = false;
    let mut data_mib = uefi::DATA_MIB;
    let mut rest = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--check" => check = true,
            "--data-mib" => {
                data_mib = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|&v| v >= 16)
                    .ok_or("--data-mib needs a size in MiB (>= 16)")?
            }
            _ => rest.push(a.clone()),
        }
    }
    let o = parse(&rest)?;
    let kernel = build(&o)?;
    let out = kernel.with_file_name(if selftest() {
        "vibeos-selftest.img"
    } else {
        "vibeos.img"
    });
    let cmd = cmdline(&o, "");
    write_uefi_image(&o, &kernel, &cmd, &out, data_mib)?;
    if check {
        let c = uefi::Contents {
            loader: &build_loader()?,
            kernel: &std::fs::read(&kernel).map_err(|e| e.to_string())?,
            system: &std::fs::read(userland::image_path(&root(), o.release))
                .map_err(|e| e.to_string())?,
            cmdline: &cmd,
        };
        uefi::verify_image(&out, &c)?;
        eprintln!("xtask: image re-read: GPT (both copies) and every ESP file match");
        for n in uefi::host_check(&out)? {
            eprintln!("xtask: {n}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn qemu_config(o: &Opts, kernel: PathBuf, display: Display, append: &str) -> QemuConfig {
    let accel = if o.tcg { Accel::Tcg } else { Accel::detect() };
    let mut extra = Vec::new();
    if let Some(log) = &o.qemu_log {
        extra.extend([
            "-d".into(),
            "int,guest_errors,unimp".into(),
            "-D".into(),
            log.clone(),
        ]);
    }
    extra.extend(o.extra.iter().cloned());
    let cmdline = cmdline(o, append);
    let uefi = o.uefi.then(|| {
        let dir = kernel.parent().unwrap_or(Path::new("."));
        let (disk, vars) = if selftest() {
            ("uefi-boot-selftest.img", "uefi-vars-selftest.fd")
        } else {
            ("uefi-boot.img", "uefi-vars.fd")
        };
        let (disk, vars) = (dir.join(disk), dir.join(vars));
        let r = uefi::firmware().and_then(|(code, tmpl)| {
            // A fresh variable store each boot: no boot entries left over from earlier runs.
            std::fs::copy(&tmpl, &vars).map_err(|e| format!("{}: {e}", vars.display()))?;
            write_uefi_image(o, &kernel, &cmdline, &disk, 64)?;
            Ok(qemu::UefiBoot { code, vars, disk })
        });
        r.unwrap_or_else(|e| {
            eprintln!("xtask: --uefi: {e}");
            std::process::exit(1)
        })
    });
    QemuConfig {
        kernel,
        initrd: Some(userland::image_path(&root(), o.release)).filter(|p| p.exists()),
        append: cmdline,
        accel,
        smp: o.smp,
        mem_mb: o.mem_mb,
        display,
        gic: o.gic,
        extra,
        drives: o
            .disk
            .iter()
            .filter_map(|d| {
                disk::user_drive(d)
                    .map_err(|e| eprintln!("xtask: {e}"))
                    .ok()
            })
            .collect(),
        screen: o.screen,
        gpu: o.gpu,
        uefi,
        net: (!o.no_net).then(|| o.hostfwd.clone()),
        net2: !o.no_net && o.net2,
        bus: o.bus,
        rng: !o.no_rng,
    }
}

/// The host's current offset from UTC in minutes (`date +%z`), if it can be read.
fn host_utc_offset() -> Option<i32> {
    let out = Command::new("date").arg("+%z").output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (sign, digits) = match s.as_bytes().first()? {
        b'-' => (-1, &s[1..]),
        b'+' => (1, &s[1..]),
        _ => (1, &s[..]),
    };
    if digits.len() != 4 {
        return None;
    }
    let h: i32 = digits[..2].parse().ok()?;
    let m: i32 = digits[2..].parse().ok()?;
    Some(sign * (h * 60 + m))
}

fn run(o: &Opts) -> Result<ExitCode, String> {
    let mut o = o.clone();
    if !o.tz_given
        && let Some(tz) = host_utc_offset()
    {
        // A default only: the zone saved in the desktop preferences wins over it.
        o.desktop.push(format!("hosttz={tz}"));
    }
    if o.disk.is_none() && !o.no_disk {
        o.disk = Some(disk::default_drive()?.path.display().to_string());
    }
    if let Some(port) = o.ssh {
        let (arg, fwd) = ssh::boot_options(port);
        o.desktop.push(arg);
        o.hostfwd.push(fwd);
        eprintln!("xtask: SSH server on 127.0.0.1:{port}: ssh -p {port} vibe@127.0.0.1");
    }
    if let Some(key) = &o.ssh_key {
        let disk = o.disk.as_ref().ok_or("--ssh-key needs a data disk")?;
        disk::user_drive(disk)?;
        ssh::authorize_key(Path::new(disk), Path::new(key))?;
    } else if o.ssh.is_some() {
        eprintln!("xtask: (authorize a key once with --ssh-key FILE.pub)");
    }
    if let Some(p) = &o.agent_key {
        let p = vibe_agent::ProviderId::parse(p)
            .filter(|_| p == "anthropic" || p == "deepseek")
            .ok_or("--agent-key takes anthropic or deepseek")?;
        let disk = o.disk.as_ref().ok_or("--agent-key needs a data disk")?;
        disk::user_drive(disk)?;
        let var = agentkey::env_var(p);
        // The host's variable, read here and now; QEMU's environment never has it.
        let line = agentkey::store_from_env(
            Path::new(disk),
            64 << 20,
            p,
            o.agent_origin.as_deref(),
            var,
            &|v| std::env::var_os(v),
        )?;
        eprintln!("{line}");
    } else if o.agent_origin.is_some() {
        return Err("--agent-origin goes with --agent-key".into());
    }
    let o = &o;
    let kernel = build(o)?;
    if o.relay {
        start_relay();
    }
    let display = if o.headless {
        Display::Headless
    } else {
        Display::Window
    };
    let cfg = qemu_config(o, kernel, display, "");
    eprintln!(
        "xtask: {:?} accel, {} CPU(s), {} MiB, GICv{}",
        cfg.accel, cfg.smp, cfg.mem_mb, cfg.gic
    );
    let mut child = cfg
        .command()
        .spawn()
        .map_err(|e| format!("qemu-system-aarch64: {e}"))?;
    let deadline = o.timeout.map(|s| Instant::now() + Duration::from_secs(s));
    loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(if st.success() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            });
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            let _ = child.kill();
            let _ = child.wait();
            eprintln!("\nxtask: timeout, QEMU killed");
            return Ok(ExitCode::SUCCESS);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `run --relay`: the relay in this process, for as long as QEMU runs.
fn start_relay() {
    if let Err(e) = relay::check_curl() {
        eprintln!("xtask: {e}; continuing without the relay");
        return;
    }
    let cfg = relay::Config {
        anthropic: Some(relay::Route::anthropic(None)),
        deepseek: Some(relay::Route::deepseek(None)),
        body_max: 32 << 20,
        log: true,
    };
    relay::announce(&cfg);
    match relay::start(relay::DEFAULT_PORT, cfg) {
        Ok(p) => {
            eprintln!("xtask: relay on 127.0.0.1:{p} (the guest's agent uses http://10.0.2.2:{p})")
        }
        Err(e) => eprintln!("xtask: {e} (another relay running?); continuing"),
    }
}

fn test(o: &Opts) -> Result<ExitCode, String> {
    let kernel = build(o)?;
    // Hermetic peers for the network tests (host loopback only), unless there is no NIC.
    let servers = if o.no_net {
        None
    } else {
        Some(netserve::Servers::start()?)
    };
    // The fake model server for the agent's tests (host loopback only).
    let model = if o.no_net {
        None
    } else {
        Some(fakemodel::FakeModel::start()?)
    };
    // TLS peers (openssl s_server on the host loopback), when OpenSSL 3+ is there.
    let mut tls_servers = match &servers {
        Some(s) => tlsserve::TlsServers::start(&root(), s.http)?,
        None => None,
    };
    // The agent's direct path: the fake model behind real TLS (when OpenSSL 3+ is there).
    let front = match &model {
        Some(m) => tlsfront::TlsFront::start(&root(), m.port)?,
        None => None,
    };
    // A second front whose CA is not in the image's trust store (the test puts that CA in
    // /data/etc/ssl/certs: a key must still not be sent there).
    let front2 = match (&model, &front) {
        (Some(m), Some(_)) => tlsfront::TlsFront::start_with(&root(), m.port, "untrusted")?,
        _ => None,
    };
    // `--append utest=FILTER` runs only those tests (init takes the first `utest`).
    let mut append = String::from(if o.append.contains("utest=") {
        "test data=vdc"
    } else {
        "test utest data=vdc"
    });
    if o.no_rng {
        append.push_str(" norng");
    }
    if let Some(s) = &servers {
        append.push(' ');
        append.push_str(&s.cmdline());
    }
    if let Some(t) = &tls_servers {
        append.push(' ');
        append.push_str(&t.cmdline());
    }
    if let Some(m) = &model {
        append.push(' ');
        append.push_str(&m.cmdline());
    }
    if let Some(f) = &front {
        append.push(' ');
        append.push_str(&f.cmdline("agenttls"));
    }
    if let Some(f) = &front2 {
        append.push(' ');
        append.push_str(&f.cmdline("agenttls2"));
    }
    let mut cfg = qemu_config(o, kernel, Display::Headless, &append);
    let drives = disk::test_drives()?;
    // Fake keys for this run in the test disk's secret store, bound to the front (or to a
    // port where nothing listens): the agent's direct-path tests use them, the scans below
    // look for them.
    let (key_a, key_d) = tlsfront::fake_keys()?;
    let test_fs = drives[2].path.clone();
    let origin = front
        .as_ref()
        .map_or_else(|| String::from("https://tls.test:1"), |f| f.origin());
    let origin = vibe_agent::keystore::Origin::parse(&origin).map_err(|e| e.to_string())?;
    for (p, k) in [
        (vibe_agent::ProviderId::Anthropic, &key_a),
        (vibe_agent::ProviderId::DeepSeek, &key_d),
    ] {
        agentkey::store_record(&test_fs, 0, p, &origin, k.as_bytes())?;
    }
    // The second front's CA, for the guest to install as a user certificate.
    if front2.is_some()
        && let Some(certs) = tlsserve::test_certs(&root())
    {
        let pem = std::fs::read(certs.join("untrusted.chain.pem")).map_err(|e| e.to_string())?;
        let mut fs = vibe_fs::host::open_image(&test_fs, false)?;
        ssh::write_file(&mut fs, "/agenttest-ca2.pem", &pem)?;
        fs.sync().map_err(|e| e.to_string())?;
    }
    cfg.drives.splice(0..0, drives);
    // The limit only bounds a hung guest: generous, since the suite alone takes about 60 s under
    // software emulation (and several times its usual time with tens of GiB of RAM to set up).
    let default_secs = if cfg.accel == Accel::Tcg { 240 } else { 120 };
    let timeout = Duration::from_secs(o.timeout.unwrap_or(default_secs));
    eprintln!(
        "xtask: testing with {:?}, {} CPU(s), GICv{}, timeout {}s",
        cfg.accel,
        cfg.smp,
        cfg.gic,
        timeout.as_secs()
    );
    let mut child = cfg
        .command()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("qemu-system-aarch64: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).split(b'\n') {
            match line {
                Ok(l) => {
                    if tx
                        .send(
                            String::from_utf8_lossy(&l)
                                .trim_end_matches('\r')
                                .to_string(),
                        )
                        .is_err()
                    {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let start = Instant::now();
    let deadline = start + timeout;
    let mut verdict: Option<bool> = None;
    let mut out = std::io::stdout();
    let mut lines: Vec<String> = Vec::new();
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        match rx.recv_timeout(deadline - now) {
            Ok(line) => {
                let _ = writeln!(out, "{line}");
                lines.push(line.clone());
                if line.contains("VIBEOS-TEST: PASS") && verdict.is_none() {
                    verdict = Some(true);
                } else if line.contains("VIBEOS-TEST: FAIL") || line.contains("VIBEOS-PANIC") {
                    verdict = Some(false);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => break,
            Err(mpsc::RecvTimeoutError::Disconnected) => break, // QEMU exited
        }
    }
    // Give QEMU a moment to power off by itself, then make sure it is gone.
    let grace = Instant::now() + Duration::from_secs(5);
    while child.try_wait().map_err(|e| e.to_string())?.is_none() && Instant::now() < grace {
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    let secs = start.elapsed().as_secs_f64();
    // A TLS peer that died refuses every later connection: say so next to the failure.
    if let Some(t) = &mut tls_servers {
        for e in t.exited() {
            eprintln!("xtask: {e}");
        }
    }
    // The fake keys: nowhere in the log or on the disk (the store excepted), sent only to the
    // TLS front in their provider's header, never to the plain fake model.
    let mut key_problems = tlsfront::scan_for_keys(
        &lines,
        Some(&test_fs),
        &[key_a.as_str(), key_d.as_str(), fakemodel::LEAK_MARKER],
    );
    let marked = model.as_ref().map_or(0, |m| m.marked())
        + front.as_ref().map_or(0, |f| f.marked())
        + front2.as_ref().map_or(0, |f| f.marked());
    if marked > 0 {
        key_problems.push(format!(
            "{marked} request(s) to a model carried input typed after a key prompt"
        ));
    }
    if let Some(f) = &front2
        && !f.auth_seen().is_empty()
    {
        key_problems.push(format!(
            "the front certified only by a user CA received {} credential(s)",
            f.auth_seen().len()
        ));
    }
    if let Some(m) = &model
        && !m.auth_seen().is_empty()
    {
        key_problems.push(format!(
            "the plain fake model received {} credential header(s)",
            m.auth_seen().len()
        ));
    }
    if let Some(f) = &front {
        if let Err(e) = tlsfront::check_auth(&f.auth_seen(), &key_a, &key_d) {
            key_problems.push(e);
        }
        let filtered = o.append.contains("utest=");
        if verdict == Some(true) && !o.no_rng && !filtered && f.auth_seen().is_empty() {
            key_problems.push("the direct path never reached the TLS front".into());
        }
        eprintln!(
            "xtask: TLS front: {} request(s), {} with a key",
            f.requests(),
            f.auth_seen().len()
        );
    }
    // The kernel's own /data test against the host's NBD server: a real boot over the
    // network (skipped when the run is filtered or has no NIC — it needs both).
    if verdict == Some(true)
        && !o.no_net
        && !o.append.contains("test=")
        && !o.append.contains("utest=")
        && let Err(e) = nbdserve::e2e_boot(o)
    {
        eprintln!("xtask: NBD-SERVE E2E FAILED: {e}");
        verdict = Some(false);
    }
    if !key_problems.is_empty() {
        for p in &key_problems {
            eprintln!("xtask: KEY CHECK FAILED: {p}");
        }
        verdict = Some(false);
    }
    let console_problems = consolecheck::problems(&lines, !o.append.contains("utest="));
    if !console_problems.is_empty() {
        for p in &console_problems {
            eprintln!("xtask: CONSOLE CHECK FAILED: {p}");
        }
        verdict = Some(false);
    }
    match verdict {
        Some(true) => {
            eprintln!("xtask: tests PASSED in {secs:.2}s");
            Ok(ExitCode::SUCCESS)
        }
        Some(false) => {
            eprintln!("xtask: tests FAILED after {secs:.2}s");
            Ok(ExitCode::FAILURE)
        }
        None if Instant::now() >= deadline => {
            eprintln!(
                "xtask: TIMEOUT after {}s without a verdict",
                timeout.as_secs()
            );
            Ok(ExitCode::FAILURE)
        }
        None => {
            eprintln!("xtask: QEMU exited without a verdict after {secs:.2}s");
            Ok(ExitCode::FAILURE)
        }
    }
}

/// A real key goes only into the disk `run` boots with the production image: never with the
/// test configuration (`test`, `e2e`, `fstest`, `--selftest`), whose image trusts the
/// throw-away test CA (its private key is under target/tls-test/) and gives `/bin/tests` the
/// store's right.
fn agent_key_allowed(args: &[String]) -> Result<(), String> {
    let wants = args
        .iter()
        .any(|a| a == "--agent-key" || a == "--agent-origin");
    if !wants {
        return Ok(());
    }
    if args.first().map(String::as_str) != Some("run") {
        return Err(
            "--agent-key/--agent-origin are for `run` only (test boots use fake keys)".into(),
        );
    }
    if args.iter().any(|a| a == "--selftest") {
        return Err(
            "--agent-key is refused with --selftest: the test image trusts the throw-away test CA \
             and lets /bin/tests read the secret store"
                .into(),
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        eprint!("{USAGE}");
        return ExitCode::FAILURE;
    };
    if matches!(cmd.as_str(), "test" | "e2e" | "fstest") {
        SELFTEST.store(true, Ordering::Relaxed);
    }
    if let Err(e) = agent_key_allowed(&args) {
        eprintln!("xtask: {e}");
        return ExitCode::FAILURE;
    }
    // Commands with their own positional arguments (they use `parse` for the common options).
    let own = match cmd.as_str() {
        "screenshot" => Some(screenshot::main(&args[1..])),
        "e2e" => Some(e2e::main(&args[1..])),
        "fstest" => Some(fstest::main(&args[1..])),
        "disk" => Some(disk::main(&args[1..])),
        "image" => Some(image_cmd(&args[1..])),
        "nbd-serve" => Some(nbdserve::main(&args[1..])),
        "relay" => Some(relay::main(&args[1..])),
        _ => None,
    };
    if let Some(r) = own {
        return r.unwrap_or_else(|e| {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        });
    }
    let opts = match parse(&args[1..]) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("xtask: {e}\n\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let r = match cmd.as_str() {
        "build" => build(&opts).map(|_| ExitCode::SUCCESS),
        "run" => run(&opts),
        "test" => test(&opts),
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        other => Err(format!("unknown command '{other}'\n\n{USAGE}")),
    };
    match r {
        Ok(c) => c,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::agent_key_allowed;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn agent_key_only_for_a_production_run() {
        assert!(agent_key_allowed(&args("run --agent-key anthropic")).is_ok());
        assert!(
            agent_key_allowed(&args(
                "run --release --agent-key deepseek --agent-origin https://h"
            ))
            .is_ok()
        );
        assert!(agent_key_allowed(&args("run --selftest")).is_ok());
        assert!(agent_key_allowed(&args("test")).is_ok());
        for bad in [
            "run --selftest --agent-key anthropic",
            "run --agent-key anthropic --selftest",
            "run --agent-origin https://h --selftest",
            "test --agent-key anthropic",
            "e2e --agent-key anthropic",
            "fstest --agent-key anthropic",
            "build --agent-key anthropic",
            "screenshot x.png --agent-key anthropic",
        ] {
            assert!(agent_key_allowed(&args(bad)).is_err(), "{bad}");
        }
    }
}
