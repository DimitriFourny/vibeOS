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

/// A raw disk image attached as a virtio-blk device.
#[derive(Clone, Debug)]
pub struct Drive {
    pub path: PathBuf,
    pub read_only: bool,
}

/// Initial virtio-gpu scanout size (the kernel uses whatever mode the device reports).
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
        let mut d: Vec<String> = [
            "-global",
            "virtio-mmio.force-legacy=false",
            "-device",
            &format!("virtio-gpu-device,xres={},yres={}", SCREEN.0, SCREEN.1),
            "-device",
            "virtio-keyboard-device",
            "-device",
            "virtio-tablet-device",
            "-device",
            "virtio-rng-device",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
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
        d
    }

    pub fn command(&self) -> Command {
        let mut c = Command::new("qemu-system-aarch64");
        c.arg("-machine")
            .arg(format!("virt,gic-version={}", self.gic));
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
            Display::Window if cfg!(target_os = "macos") => c.args(["-display", "cocoa"]),
            Display::Window => c.args(["-display", "default"]),
        };
        c.arg("-kernel").arg(&self.kernel);
        if let Some(initrd) = &self.initrd {
            c.arg("-initrd").arg(initrd);
        }
        if !self.append.is_empty() {
            c.arg("-append").arg(&self.append);
        }
        c.args(self.devices());
        c.args(&self.extra);
        c
    }
}
