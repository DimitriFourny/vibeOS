//! The QEMU command line, in one place. To add devices (virtio-gpu, input, block, ...), extend
//! [`QemuConfig::devices`]; to pass an initramfs set `initrd`; disks go in `drives`.

use std::path::PathBuf;
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accel {
    Hvf,
    Kvm,
    Tcg,
}

impl Accel {
    /// Best hardware accelerator for this host, TCG otherwise.
    pub fn detect() -> Accel {
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            let ok = Command::new("sysctl")
                .args(["-n", "kern.hv_support"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "1")
                .unwrap_or(false);
            if ok {
                return Accel::Hvf;
            }
        }
        if cfg!(all(target_os = "linux", target_arch = "aarch64"))
            && std::path::Path::new("/dev/kvm").exists()
        {
            return Accel::Kvm;
        }
        Accel::Tcg
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    /// Graphical window (cocoa on macOS); serial console still on stdio.
    Window,
    /// No window; serial console on stdio.
    Headless,
}

/// The display device (`--gpu`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gpu {
    /// virtio-gpu-device (the default): the kernel drives it, hardware cursor, any mode.
    Virtio,
    /// QEMU's `ramfb`: a plain framebuffer in guest RAM configured through fw_cfg (the kernel's
    /// `ramfb` driver, or the firmware's GOP under `--uefi`). No hardware cursor.
    Ramfb,
    /// No display device at all (the system boots to the serial shell).
    None,
}

impl Gpu {
    pub fn parse(v: &str) -> Option<Gpu> {
        match v {
            "virtio" => Some(Gpu::Virtio),
            "ramfb" => Some(Gpu::Ramfb),
            "none" => Some(Gpu::None),
            _ => None,
        }
    }
}

/// Boot through UEFI firmware from a disk image instead of `-kernel`/`-initrd`.
#[derive(Clone, Debug)]
pub struct UefiBoot {
    /// EDK2 code (read-only pflash 0) and a writable copy of the variable store (pflash 1).
    pub code: PathBuf,
    pub vars: PathBuf,
    /// The GPT disk with the ESP (`cargo xtask image`), attached as the last virtio-blk disk
    /// so `vda`.. keep their meaning, with `bootindex=0` so EDK2 boots it first.
    pub disk: PathBuf,
}

/// A raw disk image attached as a virtio-blk device.
#[derive(Clone, Debug)]
pub struct Drive {
    pub path: PathBuf,
    pub read_only: bool,
}

/// Default virtio-gpu scanout size (the kernel uses whatever mode the device reports;
/// `--res WxH` picks another one).
pub const SCREEN: (u32, u32) = (1280, 800);

#[derive(Clone, Debug)]
pub struct QemuConfig {
    pub kernel: PathBuf,
    pub initrd: Option<PathBuf>,
    pub append: String,
    pub accel: Accel,
    pub smp: u32,
    pub mem_mb: u32,
    pub display: Display,
    /// GIC version for the `virt` machine. HVF only supports 3; TCG supports 2 and 3.
    pub gic: u32,
    /// Extra raw QEMU arguments (debugging: `-d int -D file`, `-S -s`, ...).
    pub extra: Vec<String>,
    /// virtio-blk disks, in order (`vda`, `vdb`, ...).
    pub drives: Vec<Drive>,
    /// virtio-gpu scanout size the device boots in.
    pub screen: (u32, u32),
    pub gpu: Gpu,
    pub uefi: Option<UefiBoot>,
    /// A virtio-net NIC on QEMU user networking (SLIRP: guest 10.0.2.15/24, gateway and
    /// host loopback 10.0.2.2, DNS proxy 10.0.2.3), with `hostfwd` rules such as
    /// `tcp::8080-:80`. `None`: no NIC.
    pub net: Option<Vec<String>>,
}

impl QemuConfig {
    /// Devices beyond the `virt` board's built-ins (PL011, GIC, timer, PSCI).
    /// The virtio devices are always present (also headless: screenshots read the GPU's
    /// scanout); the kernel's virtio driver speaks only the modern (v2) MMIO interface.
    fn devices(&self) -> Vec<String> {
        let mut d: Vec<String> = vec!["-global".into(), "virtio-mmio.force-legacy=false".into()];
        match self.gpu {
            Gpu::Virtio => d.extend([
                "-device".into(),
                format!(
                    "virtio-gpu-device,xres={},yres={}",
                    self.screen.0, self.screen.1
                ),
            ]),
            Gpu::Ramfb => d.extend(["-device".into(), "ramfb".into()]),
            Gpu::None => {}
        }
        d.extend(
            [
                "-device",
                "virtio-keyboard-device",
                "-device",
                "virtio-tablet-device",
                "-device",
                "virtio-rng-device",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        if let Some(fwd) = &self.net {
            let mut nd = String::from("user,id=n0");
            for f in fwd {
                nd.push_str(",hostfwd=");
                nd.push_str(f);
            }
            d.extend([
                "-netdev".into(),
                nd,
                "-device".into(),
                "virtio-net-device,netdev=n0".into(),
            ]);
        }
        for (i, drv) in self.drives.iter().enumerate() {
            let ro = if drv.read_only { ",readonly=on" } else { "" };
            d.extend([
                "-drive".into(),
                format!(
                    "if=none,id=hd{i},format=raw,file={}{ro}",
                    drv.path.display()
                ),
                "-device".into(),
                format!("virtio-blk-device,drive=hd{i}"),
            ]);
        }
        if let Some(u) = &self.uefi {
            d.extend([
                "-drive".into(),
                format!("if=none,id=boot,format=raw,file={}", u.disk.display()),
                "-device".into(),
                "virtio-blk-device,drive=boot,bootindex=0".into(),
            ]);
        }
        d
    }

    pub fn command(&self) -> Command {
        let mut c = Command::new("qemu-system-aarch64");
        // EDK2 hands the OS either ACPI or the device tree, not both: acpi=off makes it
        // install QEMU's device tree (vibeOS does not parse ACPI).
        let acpi = if self.uefi.is_some() { ",acpi=off" } else { "" };
        c.arg("-machine")
            .arg(format!("virt,gic-version={}{acpi}", self.gic));
        match self.accel {
            Accel::Hvf => c.args(["-accel", "hvf", "-cpu", "host"]),
            Accel::Kvm => c.args(["-accel", "kvm", "-cpu", "host"]),
            Accel::Tcg => c.args(["-accel", "tcg,thread=multi", "-cpu", "cortex-a72"]),
        };
        c.arg("-smp").arg(self.smp.to_string());
        c.arg("-m").arg(format!("{}M", self.mem_mb));
        c.args([
            "-nodefaults",
            "-no-reboot",
            "-serial",
            "stdio",
            "-monitor",
            "none",
        ]);
        match self.display {
            Display::Headless => c.args(["-display", "none"]),
            // Cocoa sizes the window to the guest mode divided by the screen's backing scale
            // (one guest pixel per device pixel on a Retina screen) and draws 1:1: a 2560x1600
            // guest at 200 % is a sharp 1280x800-point window. zoom-to-fit stays off (on, it
            // makes the window resizable and rescales the image); zoom-interpolation only
            // smooths the picture if the user zooms from the View menu.
            Display::Window if cfg!(target_os = "macos") => {
                c.args(["-display", "cocoa,zoom-to-fit=off,zoom-interpolation=on"])
            }
            Display::Window => c.args(["-display", "default"]),
        };
        if let Some(u) = &self.uefi {
            // The kernel, system image and command line are on the boot disk's ESP. Without
            // a zero boot-menu wait EDK2 shows its front page for 5 s before booting.
            c.args(["-boot", "menu=on,splash-time=0"]);
            c.arg("-drive").arg(format!(
                "if=pflash,format=raw,unit=0,readonly=on,file={}",
                u.code.display()
            ));
            c.arg("-drive").arg(format!(
                "if=pflash,format=raw,unit=1,file={}",
                u.vars.display()
            ));
        } else {
            c.arg("-kernel").arg(&self.kernel);
            if let Some(initrd) = &self.initrd {
                c.arg("-initrd").arg(initrd);
            }
            if !self.append.is_empty() {
                c.arg("-append").arg(&self.append);
            }
        }
        c.args(self.devices());
        c.args(&self.extra);
        c
    }
}
