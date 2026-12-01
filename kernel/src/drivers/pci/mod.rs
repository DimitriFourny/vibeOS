//! PCI: generic ECAM host bridges from the device tree (`pci-host-ecam-generic`), enumeration,
//! resource assignment, legacy INTx and MSI-X.
//!
//! The `pci` late-init stage ([`init`]) scans every host bridge once and publishes the
//! functions it found as [`PciDevice`]s; bus drivers (virtio) then pick theirs:
//!
//! ```ignore
//! for d in pci::devices().iter().filter(|d| d.ids.vendor == 0x1b36) {
//!     d.claim("mydrv")?;            // one driver per function
//!     d.enable()?;                  // memory decoding + bus mastering (and on the bridges above)
//!     let regs = d.map_bar(0)?;     // device-nGnRE MmioRegion
//!     match d.enable_msix(2) {      // MSI-X through GICv2m, else the shared INTx line
//!         Ok(first) => pci::register_msi(first, my_irq, ctx)?,
//!         Err(_) => pci::register_intx(d.intx().ok_or(..)?, my_irq, ctx)?,
//!     }
//! }
//! ```
//!
//! Resource policy (firmware assignment kept when complete, else everything assigned here):
//! see [`scan`]. Interrupt support on QEMU `virt`: see [`irq`].

pub mod config;
pub mod host;
pub mod irq;
pub mod scan;
#[cfg(feature = "selftest")]
mod tests;

use alloc::vec::Vec;
use core::fmt;

use crate::bootargs;
use crate::console::Level;
use crate::dtb::{self, IrqSpec};
use crate::mm::{self, mmio::MmioRegion};
use crate::sync::Once;
use crate::time::Instant;
use crate::{debug, log, warn};

use config::{CapIter, ConfigAccess, cap};
use host::Host;
pub use irq::{IrqError, register_intx, register_msi};
pub use scan::{Bar, BarKind};

/// Bus / device / function.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Address {
    pub bus: u8,
    pub dev: u8,
    pub func: u8,
}

impl Address {
    /// `bus << 8 | dev << 3 | func` (the routing ID).
    pub fn bdf(&self) -> u16 {
        (self.bus as u16) << 8 | (self.dev as u16) << 3 | self.func as u16
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:02x}:{:02x}.{}", self.bus, self.dev, self.func)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ids {
    pub vendor: u16,
    pub device: u16,
    pub subsys_vendor: u16,
    pub subsys_device: u16,
    pub revision: u8,
}

/// `class << 16 | subclass << 8 | prog_if`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Class(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciError {
    AlreadyClaimed,
    NoSuchBar,
    /// The BAR (or one the device needs) has no address: its window was full.
    Unassigned,
    /// No mapping for the region (or it lies outside its BAR).
    Map,
    NoMsix,
    Irq(IrqError),
}

struct HostState {
    host: Host,
    msi: Option<irq::MsiAlloc>,
}

/// One PCI function.
pub struct PciDevice {
    pub address: Address,
    pub ids: Ids,
    pub class: Class,
    /// Header layout (0 endpoint, 1 PCI-PCI bridge).
    pub header: u8,
    bars: [Option<Bar>; 6],
    host: usize,
    /// Index in [`devices`] of the bridge above.
    parent: Option<usize>,
    intx: Option<IrqSpec>,
    claimed: Once<&'static str>,
    /// Offset of the MSI-X capability (looked up once: config reads are VM exits).
    msix_cap: Once<Option<u16>>,
}

struct Pci {
    hosts: Vec<HostState>,
    devices: Vec<PciDevice>,
}

static PCI: Once<Pci> = Once::new();

/// Every function found at boot, in bus/device/function order per host bridge (QEMU assigns
/// slots in command-line order).
pub fn devices() -> &'static [PciDevice] {
    PCI.get().map_or(&[], |p| &p.devices)
}

impl PciDevice {
    fn cfg(&self) -> &'static dyn ConfigAccess {
        &PCI.get().expect("pci").hosts[self.host].host.ecam
    }

    pub fn read8(&self, off: u16) -> u8 {
        self.cfg().read8(self.address, off)
    }

    pub fn read16(&self, off: u16) -> u16 {
        self.cfg().read16(self.address, off)
    }

    pub fn read32(&self, off: u16) -> u32 {
        self.cfg().read32(self.address, off)
    }

    pub fn write16(&self, off: u16, v: u16) {
        self.cfg().write16(self.address, off, v)
    }

    pub fn write32(&self, off: u16, v: u32) {
        self.cfg().write32(self.address, off, v)
    }

    /// The standard capability list: `(id, config offset)`.
    pub fn capabilities(&self) -> CapIter<'static> {
        CapIter::new(self.cfg(), self.address)
    }

    pub fn find_capability(&self, id: u8) -> Option<u16> {
        self.capabilities().find(|c| c.0 == id).map(|c| c.1)
    }

    pub fn bar(&self, n: usize) -> Option<Bar> {
        *self.bars.get(n)?
    }

    /// Maps `[off, off + len)` of memory BAR `n` (device-nGnRE).
    pub fn map_bar_range(&self, n: usize, off: u64, len: usize) -> Result<MmioRegion, PciError> {
        let b = self.bar(n).ok_or(PciError::NoSuchBar)?;
        if b.kind == BarKind::Io {
            return Err(PciError::NoSuchBar);
        }
        if !b.assigned {
            return Err(PciError::Unassigned);
        }
        if len == 0 || off.checked_add(len as u64).is_none_or(|e| e > b.size) {
            return Err(PciError::Map);
        }
        mm::ioremap((b.cpu + off) as usize, len).map_err(|_| PciError::Map)
    }

    /// Maps all of memory BAR `n`.
    pub fn map_bar(&self, n: usize) -> Result<MmioRegion, PciError> {
        let size = self.bar(n).ok_or(PciError::NoSuchBar)?.size;
        self.map_bar_range(n, 0, usize::try_from(size).map_err(|_| PciError::Map)?)
    }

    /// Marks the function as driven by `driver` (first caller wins).
    pub fn claim(&self, driver: &'static str) -> Result<(), PciError> {
        self.claimed
            .set(driver)
            .map(|_| ())
            .map_err(|_| PciError::AlreadyClaimed)
    }

    pub fn claimed_by(&self) -> Option<&'static str> {
        self.claimed.get().copied()
    }

    /// Turns on memory decoding and bus mastering for this function and the bridges above
    /// it. Refused if a memory BAR has no address (the device would decode at 0).
    pub fn enable(&self) -> Result<(), PciError> {
        if self
            .bars
            .iter()
            .flatten()
            .any(|b| b.kind != BarKind::Io && !b.assigned)
        {
            return Err(PciError::Unassigned);
        }
        let on = config::CMD_MEM | config::CMD_BUS_MASTER;
        let mut d = Some(self);
        while let Some(f) = d {
            let cmd = f.read16(config::COMMAND);
            if cmd & on != on {
                f.write16(config::COMMAND, cmd | on);
            }
            d = f.parent.map(|p| &devices()[p]);
        }
        Ok(())
    }

    /// Stops the function's DMA (and MSIs): bus mastering off.
    pub fn disable_bus_master(&self) {
        let cmd = self.read16(config::COMMAND);
        self.write16(config::COMMAND, cmd & !config::CMD_BUS_MASTER);
    }

    /// The legacy interrupt (INTx pin routed through the bridges and `interrupt-map`).
    pub fn intx(&self) -> Option<IrqSpec> {
        self.intx
    }

    fn msix_cap(&self) -> Option<u16> {
        *self.msix_cap.call_once(|| self.find_capability(cap::MSIX))
    }

    /// Number of MSI-X vectors the function implements, if it has the capability.
    pub fn msix_vectors(&self) -> Option<u16> {
        let c = self.msix_cap()?;
        Some((self.read16(c + 2) & 0x7ff) + 1)
    }

    /// Enables MSI-X with `n` vectors (entries `0..n`) on consecutive SPIs of the host's
    /// GICv2m frame and disables INTx. Call after [`enable`](Self::enable); vectors raise
    /// nothing until handlers are registered ([`register_msi`] with `first + i`). Returns the
    /// first vector's INTID.
    pub fn enable_msix(&self, n: u16) -> Result<u32, PciError> {
        let c = self.msix_cap().ok_or(PciError::NoMsix)?;
        let ctrl = self.read16(c + 2);
        if n == 0 || n > (ctrl & 0x7ff) + 1 {
            return Err(PciError::NoMsix);
        }
        let tbl = self.read32(c + 4);
        let table = self.map_bar_range((tbl & 7) as usize, (tbl & !7) as u64, 16 * n as usize)?;
        let alloc = PCI.get().expect("pci").hosts[self.host]
            .msi
            .as_ref()
            .ok_or(PciError::NoMsix)?;
        let first = alloc
            .alloc(n as u32)
            .ok_or(PciError::Irq(IrqError::Unavailable))?;
        const ENABLE: u16 = 1 << 15;
        const FUNCTION_MASK: u16 = 1 << 14;
        // Entries are programmed with the whole function masked, then unmasked at once.
        self.write16(c + 2, ctrl | ENABLE | FUNCTION_MASK);
        let db = alloc.frame.doorbell;
        for i in 0..n as usize {
            table.write32(16 * i, db as u32);
            table.write32(16 * i + 4, (db >> 32) as u32);
            table.write32(16 * i + 8, first + i as u32);
            table.write32(16 * i + 12, 0);
        }
        let cmd = self.read16(config::COMMAND);
        self.write16(config::COMMAND, cmd | config::CMD_INTX_DISABLE);
        self.write16(c + 2, (ctrl | ENABLE) & !FUNCTION_MASK);
        Ok(first)
    }

    pub fn msix_enabled(&self) -> bool {
        self.msix_cap()
            .is_some_and(|c| self.read16(c + 2) & (1 << 15) != 0)
    }

    /// Back to INTx (after a failed MSI-X setup). The SPIs stay allocated.
    pub fn disable_msix(&self) {
        if let Some(c) = self.msix_cap() {
            let ctrl = self.read16(c + 2);
            self.write16(c + 2, ctrl & !(1 << 15));
            let cmd = self.read16(config::COMMAND);
            self.write16(config::COMMAND, cmd & !config::CMD_INTX_DISABLE);
        }
    }
}

/// Swizzles `pin` of function `i` up to the root bus (each bridge rotates INTA..INTD by the
/// device number below it) and looks the result up in the host's `interrupt-map`.
fn route_intx(devs: &[PciDevice], i: usize, pin: u8, map: &host::IntxMap) -> Option<IrqSpec> {
    if pin == 0 {
        return None;
    }
    let (mut d, mut pin) = (&devs[i], pin);
    while let Some(p) = d.parent {
        pin = (pin - 1 + d.address.dev % 4) % 4 + 1;
        d = devs.get(p)?;
    }
    map.lookup(d.address.bdf(), pin)
}

/// Late-init stage `pci`: scans every ECAM host bridge in the device tree (`pci=off` on the
/// command line skips it: the scan of an empty bus costs ~0.2 ms of config-space exits under
/// HVF). `pci=nomsi` keeps every device on INTx.
pub fn init() {
    if bootargs::value("pci") == Some("off") {
        return;
    }
    let t0 = Instant::now();
    let fdt = dtb::get();
    let mut hosts = Vec::new();
    let mut devs: Vec<PciDevice> = Vec::new();
    for node in fdt.find_compatible("pci-host-ecam-generic") {
        let Some(h) = Host::from_node(fdt, &node) else {
            warn!("pci: {}: unusable host bridge node", node.name());
            continue;
        };
        let (first, last) = h.ecam.bus_range();
        let (funcs, firmware) = scan::enumerate(&h.ecam, h.windows, first, last);
        let base = devs.len();
        let pins: Vec<u8> = funcs.iter().map(|f| f.pin).collect();
        for f in funcs {
            devs.push(PciDevice {
                address: f.address,
                ids: Ids {
                    vendor: f.vendor,
                    device: f.device,
                    subsys_vendor: f.subsys_vendor,
                    subsys_device: f.subsys_device,
                    revision: f.revision,
                },
                class: Class(f.class),
                header: f.header,
                bars: f.bars,
                host: hosts.len(),
                parent: f.parent.map(|p| p + base),
                intx: None,
                claimed: Once::new(),
                msix_cap: Once::new(),
            });
        }
        for (k, pin) in pins.into_iter().enumerate() {
            devs[base + k].intx = route_intx(&devs, base + k, pin, &h.intx);
        }
        // A bus with nothing but its host bridge (the default virtio-mmio set-up) is not
        // worth a boot log line: each one costs a few hundred us of UART exits.
        let busy = devs[base..].iter().any(|d| d.class.0 >> 8 != 0x0600);
        log!(
            if busy { Level::Info } else { Level::Debug },
            "pci: {} function(s) on buses {}..{} of {}, resources {}, MSI: {}",
            devs.len() - base,
            first,
            last,
            node.name(),
            if firmware {
                "from firmware"
            } else {
                "assigned"
            },
            h.msi_kind
        );
        let msi = h.msi.map(irq::MsiAlloc::new);
        hosts.push(HostState { host: h, msi });
    }
    if hosts.is_empty() {
        return;
    }
    let _ = PCI.set(Pci {
        hosts,
        devices: devs,
    });
    debug!("pci: scanned in {} us", t0.elapsed().as_micros());
}

/// One line per function, once the bus drivers have claimed theirs.
pub fn log_devices() {
    for d in devices() {
        // (Arguments are only evaluated when debug output is on.)
        debug!(
            "pci {} {:04x}:{:04x} class {:06x} {} {} {}",
            d.address,
            d.ids.vendor,
            d.ids.device,
            d.class.0,
            if d.msix_enabled() { "msi-x" } else { "intx" },
            d.intx.map_or(0, |s| s.intid),
            d.claimed_by().unwrap_or("-")
        );
    }
}
