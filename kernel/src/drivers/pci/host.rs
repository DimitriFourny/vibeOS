//! Device-tree description of a generic ECAM host bridge: config window, address windows
//! (`ranges`), legacy interrupt routing (`interrupt-map`) and the MSI controller (`msi-map` /
//! `msi-parent`).

use alloc::vec::Vec;

use crate::dtb::{Fdt, IrqSpec, Node, Trigger};

use super::config::Ecam;

/// One address window of the bridge: PCI bus addresses `[pci, pci + size)` appear at CPU
/// physical addresses `[cpu, cpu + size)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub cpu: u64,
    pub pci: u64,
    pub size: u64,
}

impl Window {
    pub fn contains(&self, pci: u64, size: u64) -> bool {
        pci >= self.pci
            && pci
                .checked_add(size)
                .is_some_and(|e| e <= self.pci + self.size)
    }
}

/// The windows a bridge forwards, one per kind (the largest one when `ranges` lists several).
#[derive(Clone, Copy, Debug, Default)]
pub struct Windows {
    pub io: Option<Window>,
    /// 32-bit memory (PCI addresses below 4 GiB).
    pub mem32: Option<Window>,
    /// 64-bit memory (PCI addresses anywhere, typically above 4 GiB).
    pub mem64: Option<Window>,
}

/// One `interrupt-map` row: child unit address (3 cells) + pin -> GIC interrupt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MapEntry {
    pub addr: [u32; 3],
    pub pin: u32,
    pub irq: IrqSpec,
}

/// `interrupt-map` + `interrupt-map-mask`.
#[derive(Clone, Debug, Default)]
pub struct IntxMap {
    pub mask: [u32; 4],
    pub entries: Vec<MapEntry>,
}

impl IntxMap {
    /// The GIC interrupt of `pin` (1 = INTA .. 4 = INTD) of the root-bus function `bdf`
    /// (`bus << 8 | dev << 3 | func`).
    pub fn lookup(&self, bdf: u16, pin: u8) -> Option<IrqSpec> {
        let key = [(bdf as u32) << 8, 0, 0, pin as u32];
        let m = self.mask;
        let k = [key[0] & m[0], key[1] & m[1], key[2] & m[2], key[3] & m[3]];
        self.entries
            .iter()
            .find(|e| {
                [
                    e.addr[0] & m[0],
                    e.addr[1] & m[1],
                    e.addr[2] & m[2],
                    e.pin & m[3],
                ] == k
            })
            .map(|e| e.irq)
    }
}

/// A GICv2m MSI frame: a device write of SPI number `n` to `doorbell` raises SPI `n`
/// (edge-triggered), for `n` in `[base, base + count)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsiFrame {
    pub doorbell: u64,
    pub base: u32,
    pub count: u32,
}

/// A `pci-host-ecam-generic` bridge.
pub struct Host {
    pub ecam: Ecam,
    pub windows: Windows,
    pub intx: IntxMap,
    /// The MSI controller, when it is one we can drive (GICv2m).
    pub msi: Option<MsiFrame>,
    /// What `msi-map`/`msi-parent` pointed at, for the boot log.
    pub msi_kind: &'static str,
}

fn cells(data: &[u8]) -> impl Iterator<Item = u32> + '_ {
    data.as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_be_bytes(*c))
}

fn read(c: &[u32], n: u32) -> u64 {
    c.iter()
        .take(n as usize)
        .fold(0u64, |acc, &v| (acc << 32) | v as u64)
}

/// Decodes `ranges` (child address 3 cells, parent `pac` cells, size `sc` cells).
pub fn parse_ranges(data: &[u32], pac: u32, sc: u32) -> Windows {
    let mut w = Windows::default();
    let stride = 3 + pac as usize + sc as usize;
    if pac > 2 || sc > 2 || pac == 0 || sc == 0 {
        return w;
    }
    for r in data.chunks_exact(stride) {
        let space = (r[0] >> 24) & 3;
        let pci = (r[1] as u64) << 32 | r[2] as u64;
        let cpu = read(&r[3..], pac);
        let size = read(&r[3 + pac as usize..], sc);
        if size == 0 || pci.checked_add(size).is_none() || cpu.checked_add(size).is_none() {
            continue;
        }
        let win = Window { cpu, pci, size };
        let slot = match space {
            1 => &mut w.io,
            2 if pci + size <= 1 << 32 => &mut w.mem32,
            2 | 3 => &mut w.mem64,
            _ => continue,
        };
        if slot.is_none_or(|o| o.size < size) {
            *slot = Some(win);
        }
    }
    w
}

/// A 3-cell GIC interrupt specifier, as in `Node::interrupts`.
pub fn gic_spec(kind: u32, num: u32, flags: u32) -> IrqSpec {
    IrqSpec {
        intid: match kind {
            0 => num.wrapping_add(32),
            1 => num.wrapping_add(16),
            _ => num,
        },
        trigger: if flags & 3 != 0 {
            Trigger::Edge
        } else {
            Trigger::Level
        },
    }
}

/// Decodes `interrupt-map` (child: 3 address cells + 1 interrupt cell). `parent(phandle)`
/// returns the parent controller's `(#address-cells, #interrupt-cells)`, or `None` when it is
/// not a GIC (such rows, and everything after a malformed row, are dropped).
pub fn parse_intx_map(
    map: &[u32],
    mask: &[u32],
    parent: impl Fn(u32) -> Option<(u32, u32)>,
) -> IntxMap {
    let mut m = IntxMap {
        mask: [u32::MAX; 4],
        entries: Vec::new(),
    };
    for (i, v) in mask.iter().take(4).enumerate() {
        m.mask[i] = *v;
    }
    let mut i = 0;
    while i + 5 <= map.len() {
        let addr = [map[i], map[i + 1], map[i + 2]];
        let pin = map[i + 3];
        let Some((pac, pic)) = parent(map[i + 4]) else {
            break;
        };
        let at = i + 5 + pac as usize;
        if pac > 3 || pic != 3 || at + 3 > map.len() {
            break;
        }
        m.entries.push(MapEntry {
            addr,
            pin,
            irq: gic_spec(map[at], map[at + 1], map[at + 2]),
        });
        i = at + 3;
    }
    m
}

impl Host {
    pub fn from_node(fdt: &Fdt, node: &Node) -> Option<Host> {
        let (pa, len) = node.reg().next()?;
        let (first, last) = match node.prop("bus-range") {
            Some(b) => {
                let mut c = cells(b);
                (c.next()?.min(255) as u8, c.next()?.min(255) as u8)
            }
            None => (0, 255),
        };
        if first > last {
            return None;
        }
        let ranges: Vec<u32> = cells(node.prop("ranges").unwrap_or(&[])).collect();
        let windows = parse_ranges(&ranges, node.parent_cells().0, node.child_cells().1);
        let map: Vec<u32> = cells(node.prop("interrupt-map").unwrap_or(&[])).collect();
        let mask: Vec<u32> = cells(node.prop("interrupt-map-mask").unwrap_or(&[])).collect();
        let intx = parse_intx_map(&map, &mask, |ph| {
            let p = fdt.find_phandle(ph)?;
            p.prop("interrupt-controller")?;
            Some((
                p.prop_u32("#address-cells").unwrap_or(0),
                p.prop_u32("#interrupt-cells")?,
            ))
        });
        let (msi, msi_kind) = msi_frame(fdt, node);
        Some(Host {
            ecam: Ecam::new(pa, len, first, last),
            windows,
            intx,
            msi,
            msi_kind,
        })
    }
}

/// The MSI controller of the bridge: `msi-map` (`<rid-base phandle msi-base length>`, every
/// row pointing to the same controller on QEMU) or `msi-parent`.
fn msi_frame(fdt: &Fdt, node: &Node) -> (Option<MsiFrame>, &'static str) {
    let ph = node
        .prop("msi-map")
        .and_then(|m| cells(m).nth(1))
        .or_else(|| node.prop_u32("msi-parent"));
    let Some(ctl) = ph.and_then(|p| fdt.find_phandle(p)) else {
        return (None, "none");
    };
    if ctl.is_compatible("arm,gic-v3-its") {
        return (None, "GICv3 ITS (not supported)");
    }
    if !ctl.is_compatible("arm,gic-v2m-frame") {
        return (None, "unknown MSI controller");
    }
    let Some((pa, _)) = ctl.reg().next() else {
        return (None, "none");
    };
    // The frame describes itself in MSI_TYPER; the device tree may override it.
    let Ok(regs) = crate::mm::ioremap(pa as usize, 0x1000) else {
        return (None, "none");
    };
    let typer = regs.read32(0x008);
    let base = ctl
        .prop_u32("arm,msi-base-spi")
        .unwrap_or((typer >> 16) & 0x3ff);
    let count = ctl.prop_u32("arm,msi-num-spis").unwrap_or(typer & 0x3ff);
    if base < 32 || count == 0 || base + count > 1020 {
        return (None, "GICv2m (bad SPI range)");
    }
    (
        Some(MsiFrame {
            // MSI_SETSPI_NS
            doorbell: pa + 0x040,
            base,
            count,
        }),
        "GICv2m",
    )
}
