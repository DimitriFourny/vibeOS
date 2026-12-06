//! Apple Dialog PMIC real-time clock (`n61` iPhone 6 / `j81` iPad Air 2) and D2186 ADC decoders.
//!
//! Register layouts, NVMEM layout, and device-tree bindings are taken from `OrchardLinux/linux`
//! (commit `451f0f574b73716312d37b30b52db4a36a7381c0`):
//! - `drivers/rtc/rtc-apple-pmic.c`:
//!   - `apple,adi-pmic-rtc` (`adi_regs`, D2186 on `n61`): `alarm = 0x0`, `control = 0x4`
//!     (`BIT(0)` = `RTC_CONTROL_RUN`, `BIT(6)` = `RTC_CONTROL_ALARM`), `counter = 0x6`.
//!   - `apple,amber-pmic-rtc` (`amber_regs`, fallback on `n61` and `j81`'s `apple,arabela-pmic-rtc`):
//!     `counter = 0x6`.
//!   - `apple,antigua-pmic-rtc` (`antigua_regs`): `control = 0x0`, `counter = 0x2`, `alarm = 0x8`.
//!   - `apple,calpe-pmic-rtc` (`calpe_regs`): `counter = 0x5`.
//!   - Counter format: 6-byte little-endian value at `rtc_base + counter`; whole seconds are
//!     `value >> 16` (`u32::from_le_bytes([b[2], b[3], b[4], b[5]])`), and low 2 bytes are
//!     sub-second ticks.
//!   - NVMEM cell `"rtc_offset"`: 4-byte little-endian signed 32-bit integer (`i32::from_le_bytes`);
//!     wall seconds = `raw_secs as i64 + offset as i64`.
//! - `drivers/mfd/simple-mfd-i2c.c` & `drivers/nvmem/simple-mfd-nvmem.c`:
//!   - `apple,i2c-pmic` uses 16-bit big-endian register addresses and 8-bit values (`regmap_config_16r_8v`).
//!   - `apple,pmic-nvmem` maps `nvmem_base + cell_offset` on the parent PMIC regmap.
//! - `drivers/iio/adc/apple-d2186-adc.c`:
//!   - `apple,d2186-adc` (`reg = <0x500 0x24>`): 12-bit housekeeping ADC (`D2186_ADC_CTRL = 0x500`,
//!     `D2186_ADC_CFG = 0x501`, `D2186_ADC_RESULT_LO = 0x502`, `HI = 0x503`).
//! - `arch/arm64/boot/dts/apple/t7000-6.dtsi` (`n61`) and `t7001-air2.dtsi` (`j81`).
//!
//! Strictly read-only: this driver never writes any PMIC register. Live D2186 ADC conversions
//! require writing `D2186_ADC_CTRL` and `D2186_ADC_CFG`, so live ADC reads are skipped and only
//! the pure D2186 ADC decoding helpers are provided.

use super::i2c;
use crate::drivers::rtc;
use crate::{dtb, info, warn};
use vibe_fdt::{Fdt, Node};

const RTC_COUNTER_SIZE: usize = 6;
const RTC_OFFSET_SIZE: usize = 4;
const RTC_CONTROL_RUN: u8 = 1 << 0;

const I2C_COMPATIBLES: &[&str] = &["apple,t7000-i2c", "apple,i2c"];
const PMIC_COMPATIBLES: &[&str] = &["apple,adi-pmic", "apple,arabela-pmic", "apple,i2c-pmic"];
const NVMEM_COMPATIBLE: &str = "apple,pmic-nvmem";
const ADC_COMPATIBLE: &str = "apple,d2186-adc";

#[derive(Clone, Copy)]
struct RtcVariant {
    compatible: &'static str,
    counter_off: u16,
    control_off: Option<u16>,
}

const RTC_VARIANTS: &[RtcVariant] = &[
    RtcVariant {
        compatible: "apple,adi-pmic-rtc",
        counter_off: 0x6,
        control_off: Some(0x4),
    },
    RtcVariant {
        compatible: "apple,antigua-pmic-rtc",
        counter_off: 0x2,
        control_off: Some(0x0),
    },
    RtcVariant {
        compatible: "apple,calpe-pmic-rtc",
        counter_off: 0x5,
        control_off: None,
    },
    RtcVariant {
        compatible: "apple,amber-pmic-rtc",
        counter_off: 0x6,
        control_off: None,
    },
];

/// 10 kOhm NTC thermistor lookup table (-40..125 C in 5 C steps, R at 25 C = 10000 Ohm)
/// from `drivers/iio/adc/apple-d2186-adc.c` (`d2186_ntc_lut`).
const D2186_NTC_LUT: &[(u32, i32)] = &[
    (188_500, -40_000),
    (144_290, -35_000),
    (111_330, -30_000),
    (86_560, -25_000),
    (67_790, -20_000),
    (53_460, -15_000),
    (42_450, -10_000),
    (33_930, -5_000),
    (27_280, 0),
    (22_070, 5_000),
    (17_960, 10_000),
    (14_700, 15_000),
    (12_090, 20_000),
    (10_000, 25_000),
    (8_310, 30_000),
    (6_940, 35_000),
    (5_830, 40_000),
    (4_910, 45_000),
    (4_160, 50_000),
    (3_540, 55_000),
    (3_020, 60_000),
    (2_590, 65_000),
    (2_230, 70_000),
    (1_920, 75_000),
    (1_670, 80_000),
    (1_450, 85_000),
    (1_270, 90_000),
    (1_110, 95_000),
    (980, 100_000),
    (860, 105_000),
    (760, 110_000),
    (670, 115_000),
    (600, 120_000),
    (530, 125_000),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PmicRtcConfig {
    pub pmic_addr: u8,
    pub variant: &'static str,
    pub rtc_base: u16,
    pub counter_reg: u16,
    pub control_reg: Option<u16>,
    pub nvmem_offset_reg: Option<u16>,
    pub nvmem_expected: bool,
    pub adc_base: Option<u16>,
}

fn is_enabled(node: &Node<'_>) -> bool {
    node.prop_str("status") != Some("disabled")
}

fn node_phandle(node: &Node<'_>) -> Option<u32> {
    node.prop_u32("phandle")
        .or_else(|| node.prop_u32("linux,phandle"))
}

fn find_rtc_variant(node: &Node<'_>) -> Option<&'static RtcVariant> {
    node.prop_strs("compatible")
        .find_map(|c| RTC_VARIANTS.iter().find(|v| v.compatible == c))
}

fn find_nvmem_cell_reg(pmic_node: &Node<'_>, cell_phandle: u32) -> Option<u16> {
    for nvmem_node in pmic_node
        .children()
        .filter(|n| is_enabled(n) && n.is_compatible(NVMEM_COMPATIBLE))
    {
        let Some((nvmem_base, nvmem_len)) = nvmem_node.reg().next() else {
            continue;
        };
        if nvmem_base > u16::MAX as u64 {
            continue;
        }

        for child in nvmem_node.children() {
            if node_phandle(&child) == Some(cell_phandle)
                && let Some(reg) = validate_nvmem_cell(nvmem_base, nvmem_len, &child)
            {
                return Some(reg);
            }
            if child.is_compatible("fixed-layout") || child.name().starts_with("nvmem-layout") {
                for cell in child.children() {
                    if node_phandle(&cell) == Some(cell_phandle)
                        && let Some(reg) = validate_nvmem_cell(nvmem_base, nvmem_len, &cell)
                    {
                        return Some(reg);
                    }
                }
            }
        }
    }
    None
}

fn validate_nvmem_cell(nvmem_base: u64, nvmem_len: u64, cell: &Node<'_>) -> Option<u16> {
    let (cell_off, cell_len) = cell.reg().next()?;
    if cell_len != RTC_OFFSET_SIZE as u64 {
        return None;
    }
    if nvmem_len > 0 && cell_off.checked_add(cell_len).is_none_or(|e| e > nvmem_len) {
        return None;
    }
    let reg = nvmem_base.checked_add(cell_off)?;
    let reg = u16::try_from(reg).ok()?;
    reg.checked_add(RTC_OFFSET_SIZE as u16 - 1)?;
    Some(reg)
}

fn resolve_rtc_offset_nvmem(pmic_node: &Node<'_>, rtc_node: &Node<'_>) -> (bool, Option<u16>) {
    let Some(cells) = rtc_node.prop("nvmem-cells") else {
        return (false, None);
    };
    let idx = if rtc_node.prop("nvmem-cell-names").is_some() {
        let Some(pos) = rtc_node
            .prop_strs("nvmem-cell-names")
            .position(|name| name == "rtc_offset")
        else {
            return (false, None);
        };
        pos
    } else {
        0
    };
    let Some(byte_off) = idx.checked_mul(4) else {
        return (true, None);
    };
    let Some(ph_bytes) = cells.get(byte_off..byte_off + 4) else {
        return (true, None);
    };
    let ph = u32::from_be_bytes([ph_bytes[0], ph_bytes[1], ph_bytes[2], ph_bytes[3]]);
    (true, find_nvmem_cell_reg(pmic_node, ph))
}

fn parse_rtc_node(
    pmic_addr: u8,
    pmic_node: &Node<'_>,
    rtc_node: &Node<'_>,
) -> Option<PmicRtcConfig> {
    let variant = find_rtc_variant(rtc_node)?;
    let (rtc_base_u64, rtc_len) = rtc_node.reg().next()?;
    let rtc_base = u16::try_from(rtc_base_u64).ok()?;
    let counter_reg = rtc_base.checked_add(variant.counter_off)?;
    counter_reg.checked_add(RTC_COUNTER_SIZE as u16 - 1)?;
    if rtc_len > 0 && (variant.counter_off as u64 + RTC_COUNTER_SIZE as u64) > rtc_len {
        return None;
    }
    let control_reg = match variant.control_off {
        Some(off) => {
            if rtc_len > 0 && (off as u64 + 1) > rtc_len {
                return None;
            }
            Some(rtc_base.checked_add(off)?)
        }
        None => None,
    };
    let (nvmem_expected, nvmem_offset_reg) = resolve_rtc_offset_nvmem(pmic_node, rtc_node);
    let adc_base = pmic_node
        .children()
        .filter(|n| is_enabled(n) && n.is_compatible(ADC_COMPATIBLE))
        .find_map(|n| {
            n.reg()
                .next()
                .and_then(|(base, _)| u16::try_from(base).ok())
        });
    Some(PmicRtcConfig {
        pmic_addr,
        variant: variant.compatible,
        rtc_base,
        counter_reg,
        control_reg,
        nvmem_offset_reg,
        nvmem_expected,
        adc_base,
    })
}

/// Discovers the Apple I2C PMIC RTC (and optional sibling D2186 ADC) strictly by DT `compatible` and `reg`.
pub(crate) fn discover_from_fdt(fdt: &Fdt<'_>) -> Option<PmicRtcConfig> {
    for i2c_node in fdt
        .nodes()
        .filter(|n| is_enabled(n) && I2C_COMPATIBLES.iter().any(|c| n.is_compatible(c)))
    {
        for pmic_node in i2c_node
            .children()
            .filter(|n| is_enabled(n) && PMIC_COMPATIBLES.iter().any(|c| n.is_compatible(c)))
        {
            let Some((addr, _)) = pmic_node.reg().next() else {
                continue;
            };
            if addr > 0x7f {
                continue;
            }
            let pmic_addr = addr as u8;
            for rtc_node in pmic_node.children().filter(is_enabled) {
                if let Some(cfg) = parse_rtc_node(pmic_addr, &pmic_node, &rtc_node) {
                    return Some(cfg);
                }
            }
        }
    }
    None
}

/// Decodes whole seconds from the 6-byte little-endian PMIC RTC counter (`value >> 16`).
pub fn decode_counter_secs(raw: [u8; 6]) -> u32 {
    u32::from_le_bytes([raw[2], raw[3], raw[4], raw[5]])
}

/// Decodes the 16-bit sub-second ticks from the 6-byte little-endian PMIC RTC counter.
pub fn decode_counter_subsec(raw: [u8; 6]) -> u16 {
    u16::from_le_bytes([raw[0], raw[1]])
}

/// Decodes the signed 32-bit little-endian `rtc-offset` NVMEM cell (seconds).
pub fn decode_nvmem_offset(raw: [u8; 4]) -> i32 {
    i32::from_le_bytes(raw)
}

/// Combines the unsigned PMIC counter seconds and signed NVMEM offset into Unix epoch seconds.
pub fn combine_wall_secs(raw_secs: u32, offset: i32) -> Option<u64> {
    u64::try_from(raw_secs as i64 + offset as i64).ok()
}

/// Decodes the 12-bit housekeeping ADC value from `D2186_ADC_RESULT_LO` (`0x502`) and `HI` (`0x503`).
pub fn decode_d2186_adc_raw(lo: u8, hi: u8) -> u16 {
    ((lo & 0x0f) as u16) | ((hi as u16) << 4)
}

/// Returns `true` when bit 7 (`D2186_ADC_RESULT_INVALID`) is set in `D2186_ADC_RESULT_LO`.
pub fn d2186_adc_result_invalid(lo: u8) -> bool {
    lo & 0x80 != 0
}

/// Converts a raw 12-bit D2186 `VBAT` or `VCC_MAIN` sample (2500..5000 mV) to millivolts.
pub fn decode_d2186_vbat_mv(raw: u16) -> u32 {
    2500 + (((raw.min(4095) as u32) * 2500) >> 12)
}

/// Converts a raw 12-bit D2186 `VBUS` sample (0..5500 mV) to millivolts.
pub fn decode_d2186_vbus_mv(raw: u16) -> u32 {
    ((raw.min(4095) as u32) * 5500) >> 12
}

/// Converts a raw 12-bit D2186 `ICH` sample (0..1000 mA) to milliamperes.
pub fn decode_d2186_ich_ma(raw: u16) -> u32 {
    ((raw.min(4095) as u32) * 1000) >> 12
}

/// Converts a raw 12-bit D2186 `TBAT` sample (`Vntc = raw * 40 Q16.16 V`, `50 uA` drive) to Ohms.
pub fn decode_d2186_tbat_r_ohm(raw: u16) -> u32 {
    (((raw.min(4095) as u64) * 40 * 20_000) >> 16) as u32
}

/// Converts a 10 kOhm NTC thermistor resistance in Ohms to millidegrees Celsius via piecewise-linear interpolation.
pub fn decode_d2186_rntc_to_mdegc(r_ohm: u32) -> i32 {
    if r_ohm >= D2186_NTC_LUT[0].0 {
        return D2186_NTC_LUT[0].1;
    }
    let last = D2186_NTC_LUT[D2186_NTC_LUT.len() - 1];
    if r_ohm <= last.0 {
        return last.1;
    }
    for pair in D2186_NTC_LUT.windows(2) {
        let (r1, t1) = pair[0];
        let (r2, t2) = pair[1];
        if r_ohm >= r2 {
            let num = (t2 - t1) as i64 * (r_ohm - r2) as i64;
            let den = (r1 - r2) as i64;
            return t2 - (num / den) as i32;
        }
    }
    last.1
}

/// Converts a raw 12-bit D2186 `TBAT` sample to millidegrees Celsius.
pub fn decode_d2186_tbat_mdegc(raw: u16) -> i32 {
    decode_d2186_rntc_to_mdegc(decode_d2186_tbat_r_ohm(raw))
}

/// Read-only PMIC 16-bit-register / 8-bit-value I2C transfer (no writes ever issued).
fn read_pmic_bytes(addr: u8, reg: u16, buf: &mut [u8]) -> bool {
    i2c::write_read(addr, &reg.to_be_bytes(), buf)
}

/// Reads the Apple PMIC RTC counter and NVMEM offset over I2C0 (read-only) and seeds the kernel wall clock.
pub fn init() {
    let Some(cfg) = discover_from_fdt(dtb::get()) else {
        return;
    };
    if cfg.nvmem_expected && cfg.nvmem_offset_reg.is_none() {
        warn!(
            "apple-pmic-rtc: {} declares rtc_offset nvmem-cell but layout cell could not be resolved",
            cfg.variant
        );
        return;
    }

    if let Some(ctrl_reg) = cfg.control_reg {
        let mut ctrl = [0u8; 1];
        if !read_pmic_bytes(cfg.pmic_addr, ctrl_reg, &mut ctrl) {
            warn!(
                "apple-pmic-rtc: failed to read control reg {:#06x} at PMIC {:#04x}",
                ctrl_reg, cfg.pmic_addr
            );
        } else if ctrl[0] & RTC_CONTROL_RUN == 0 {
            warn!(
                "apple-pmic-rtc: control reg {:#06x}={:#04x} has RUN bit clear",
                ctrl_reg, ctrl[0]
            );
        }
    }

    let offset = if let Some(off_reg) = cfg.nvmem_offset_reg {
        let mut off_buf = [0u8; RTC_OFFSET_SIZE];
        if !read_pmic_bytes(cfg.pmic_addr, off_reg, &mut off_buf) {
            warn!(
                "apple-pmic-rtc: failed to read nvmem offset {:#06x} at PMIC {:#04x}",
                off_reg, cfg.pmic_addr
            );
            return;
        }
        decode_nvmem_offset(off_buf)
    } else {
        0
    };

    let mut c1 = [0u8; RTC_COUNTER_SIZE];
    let mut c2 = [0u8; RTC_COUNTER_SIZE];
    if !read_pmic_bytes(cfg.pmic_addr, cfg.counter_reg, &mut c1)
        || !read_pmic_bytes(cfg.pmic_addr, cfg.counter_reg, &mut c2)
    {
        warn!(
            "apple-pmic-rtc: failed to read counter reg {:#06x} at PMIC {:#04x}",
            cfg.counter_reg, cfg.pmic_addr
        );
        return;
    }
    let s1 = decode_counter_secs(c1);
    let s2 = decode_counter_secs(c2);
    // Guard against a byte-by-byte rollover across the 6-byte I2C read.
    let raw_secs = if s2.wrapping_sub(s1) > 1 {
        let mut c3 = [0u8; RTC_COUNTER_SIZE];
        if !read_pmic_bytes(cfg.pmic_addr, cfg.counter_reg, &mut c3) {
            warn!(
                "apple-pmic-rtc: failed to re-read counter reg {:#06x} at PMIC {:#04x}",
                cfg.counter_reg, cfg.pmic_addr
            );
            return;
        }
        decode_counter_secs(c3)
    } else {
        s2
    };

    let Some(wall_secs) = combine_wall_secs(raw_secs, offset) else {
        warn!(
            "apple-pmic-rtc: negative wall time (raw={}, offset={})",
            raw_secs, offset
        );
        return;
    };
    let Some(wall_ns) = wall_secs.checked_mul(1_000_000_000) else {
        warn!("apple-pmic-rtc: wall_ns overflow (wall_secs={})", wall_secs);
        return;
    };

    let seeded = rtc::seed_wall_ns(wall_ns, cfg.variant);
    let (y, mo, d, h, mi, s) = rtc::civil(wall_secs);
    if let Some(adc_base) = cfg.adc_base {
        info!(
            "apple-pmic-rtc: pmic {:#04x} ({}) counter={:#06x} raw={} offset={} {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC seeded={} adc={:#06x} (read-only: conversions skipped)",
            cfg.pmic_addr,
            cfg.variant,
            cfg.counter_reg,
            raw_secs,
            offset,
            y,
            mo,
            d,
            h,
            mi,
            s,
            seeded,
            adc_base
        );
    } else {
        info!(
            "apple-pmic-rtc: pmic {:#04x} ({}) counter={:#06x} raw={} offset={} {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC seeded={}",
            cfg.pmic_addr,
            cfg.variant,
            cfg.counter_reg,
            raw_secs,
            offset,
            y,
            mo,
            d,
            h,
            mi,
            s,
            seeded
        );
    }
}

crate::ktest!(
    fn pmic_rtc_decode() {
        let sample = [0x34, 0x12, 0x78, 0x56, 0x34, 0x12];
        assert_eq!(decode_counter_subsec(sample), 0x1234);
        assert_eq!(decode_counter_secs(sample), 0x1234_5678);

        assert_eq!(decode_nvmem_offset([0x00, 0x00, 0x00, 0x00]), 0);
        assert_eq!(decode_nvmem_offset([0x20, 0xf1, 0x53, 0x65]), 1_700_000_032);
        assert_eq!(decode_nvmem_offset([0xff, 0xff, 0xff, 0xff]), -1);

        assert_eq!(combine_wall_secs(0, 0), Some(0));
        assert_eq!(combine_wall_secs(100, -100), Some(0));
        assert_eq!(combine_wall_secs(100, -101), None);
        assert_eq!(
            combine_wall_secs(u32::MAX, i32::MAX),
            Some(u32::MAX as u64 + i32::MAX as u64)
        );

        // 2026-12-06 00:00:00 UTC = 1796515200 = raw 100000000 + offset 1696515200
        let raw_secs = 100_000_000u32;
        let offset = 1_696_515_200i32;
        let wall = combine_wall_secs(raw_secs, offset).unwrap();
        assert_eq!(wall, 1_796_515_200);
        assert_eq!(rtc::civil(wall), (2026, 12, 6, 0, 0, 0));
    }
);

crate::ktest!(
    fn pmic_rtc_d2186_adc_decode() {
        assert_eq!(decode_d2186_adc_raw(0x00, 0x00), 0);
        assert_eq!(decode_d2186_adc_raw(0x0f, 0xff), 0x0fff);
        assert_eq!(decode_d2186_adc_raw(0x8a, 0x12), 0x012a);
        assert!(d2186_adc_result_invalid(0x80));
        assert!(!d2186_adc_result_invalid(0x7f));

        assert_eq!(decode_d2186_vbat_mv(0), 2500);
        assert_eq!(decode_d2186_vbat_mv(2048), 3750);
        assert_eq!(decode_d2186_vbat_mv(4095), 4999);
        assert_eq!(decode_d2186_vbat_mv(5000), 4999);

        assert_eq!(decode_d2186_vbus_mv(0), 0);
        assert_eq!(decode_d2186_vbus_mv(2048), 2750);
        assert_eq!(decode_d2186_vbus_mv(3723), 4999);

        assert_eq!(decode_d2186_ich_ma(0), 0);
        assert_eq!(decode_d2186_ich_ma(2048), 500);
        assert_eq!(decode_d2186_ich_ma(4095), 999);

        assert_eq!(decode_d2186_rntc_to_mdegc(200_000), -40_000);
        assert_eq!(decode_d2186_rntc_to_mdegc(500), 125_000);
        assert_eq!(decode_d2186_rntc_to_mdegc(10_000), 25_000);
        assert_eq!(decode_d2186_rntc_to_mdegc(27_280), 0);
        // Linear midpoint between 20 C (12090 Ohm) and 25 C (10000 Ohm)
        assert_eq!(decode_d2186_rntc_to_mdegc(11_045), 22_500);
        // raw 819 -> (819 * 40 * 20000) >> 16 = 9997 Ohm -> ~25.007 C
        let r_25 = decode_d2186_tbat_r_ohm(819);
        assert_eq!(r_25, 9997);
        let t_25 = decode_d2186_tbat_mdegc(819);
        assert!((25_000..=25_020).contains(&t_25));
    }
);

crate::ktest!(
    fn pmic_rtc_dt_discovery() {
        use vibe_fdt::tree::{Tree, TreeNode, cells, reg};

        let make_n61_tree = || {
            let mut tree = Tree::default();
            tree.root.set_u32("#address-cells", 2);
            tree.root.set_u32("#size-cells", 2);

            let mut soc = TreeNode::new("soc");
            soc.set_u32("#address-cells", 2);
            soc.set_u32("#size-cells", 2);

            let mut i2c = TreeNode::new("i2c@20a110000");
            i2c.set_prop("compatible", b"apple,t7000-i2c\0apple,i2c\0");
            i2c.set_prop("reg", &reg(2, 2, &[(0x2_0a11_0000, 0x1000)]));
            i2c.set_u32("#address-cells", 1);
            i2c.set_u32("#size-cells", 0);
            i2c.set_str("status", "okay");

            let mut pmic = TreeNode::new("pmic@74");
            pmic.set_prop("compatible", b"apple,adi-pmic\0apple,i2c-pmic\0");
            pmic.set_prop("reg", &reg(1, 0, &[(0x74, 0)]));
            pmic.set_u32("#address-cells", 1);
            pmic.set_u32("#size-cells", 1);

            let mut rtc = TreeNode::new("rtc@5c0");
            rtc.set_prop("compatible", b"apple,adi-pmic-rtc\0apple,amber-pmic-rtc\0");
            rtc.set_prop("reg", &reg(1, 1, &[(0x5c0, 0x10)]));
            rtc.set_prop("nvmem-cells", &cells(&[42]));
            rtc.set_str("nvmem-cell-names", "rtc_offset");

            let mut adc = TreeNode::new("adc@500");
            adc.set_str("compatible", "apple,d2186-adc");
            adc.set_prop("reg", &reg(1, 1, &[(0x500, 0x24)]));

            let mut nvmem = TreeNode::new("nvmem@4000");
            nvmem.set_str("compatible", "apple,pmic-nvmem");
            nvmem.set_prop("reg", &reg(1, 1, &[(0x4000, 0x28)]));

            let mut layout = TreeNode::new("nvmem-layout");
            layout.set_str("compatible", "fixed-layout");
            layout.set_u32("#address-cells", 1);
            layout.set_u32("#size-cells", 1);

            let mut cell = TreeNode::new("rtc-offset@4");
            cell.set_prop("reg", &reg(1, 1, &[(0x4, 0x4)]));
            cell.set_u32("phandle", 42);

            layout.children.push(cell);
            nvmem.children.push(layout);
            pmic.children.push(rtc);
            pmic.children.push(adc);
            pmic.children.push(nvmem);
            i2c.children.push(pmic);
            soc.children.push(i2c);
            tree.root.children.push(soc);
            tree
        };

        // 1. n61 (D2186) full layout
        let blob = make_n61_tree().to_blob();
        let fdt = Fdt::new(&blob).unwrap();
        assert_eq!(
            discover_from_fdt(&fdt),
            Some(PmicRtcConfig {
                pmic_addr: 0x74,
                variant: "apple,adi-pmic-rtc",
                rtc_base: 0x5c0,
                counter_reg: 0x5c6,
                control_reg: Some(0x5c4),
                nvmem_offset_reg: Some(0x4004),
                nvmem_expected: true,
                adc_base: Some(0x500),
            })
        );

        // 2. j81 (D2207 / Arabela) fallback to amber-pmic-rtc, no ADC
        let mut j81 = make_n61_tree();
        {
            let pmic = &mut j81.root.children[0].children[0].children[0];
            pmic.name = alloc::string::String::from("pmic@3c");
            pmic.set_prop("compatible", b"apple,arabela-pmic\0apple,i2c-pmic\0");
            pmic.set_prop("reg", &reg(1, 0, &[(0x3c, 0)]));
            pmic.children[0].set_prop(
                "compatible",
                b"apple,arabela-pmic-rtc\0apple,amber-pmic-rtc\0",
            );
            pmic.children.remove(1); // remove adc@500
        }
        let j81_blob = j81.to_blob();
        let j81_fdt = Fdt::new(&j81_blob).unwrap();
        assert_eq!(
            discover_from_fdt(&j81_fdt),
            Some(PmicRtcConfig {
                pmic_addr: 0x3c,
                variant: "apple,amber-pmic-rtc",
                rtc_base: 0x5c0,
                counter_reg: 0x5c6,
                control_reg: None,
                nvmem_offset_reg: Some(0x4004),
                nvmem_expected: true,
                adc_base: None,
            })
        );

        // 3. Legacy NVMEM layout with cell directly under nvmem@4000
        let mut legacy = make_n61_tree();
        {
            let pmic = &mut legacy.root.children[0].children[0].children[0];
            let nvmem = &mut pmic.children[2];
            nvmem.set_u32("#address-cells", 1);
            nvmem.set_u32("#size-cells", 1);
            let cell = nvmem.children[0].children[0].clone();
            nvmem.children.clear();
            nvmem.children.push(cell);
        }
        let legacy_blob = legacy.to_blob();
        let legacy_fdt = Fdt::new(&legacy_blob).unwrap();
        assert_eq!(
            discover_from_fdt(&legacy_fdt).unwrap().nvmem_offset_reg,
            Some(0x4004)
        );

        // 4. Missing nvmem-cells property
        let mut no_nvmem = make_n61_tree();
        no_nvmem.root.children[0].children[0].children[0].children[0].remove_prop("nvmem-cells");
        let no_nvmem_blob = no_nvmem.to_blob();
        let no_nvmem_fdt = Fdt::new(&no_nvmem_blob).unwrap();
        let cfg = discover_from_fdt(&no_nvmem_fdt).unwrap();
        assert!(!cfg.nvmem_expected);
        assert_eq!(cfg.nvmem_offset_reg, None);

        // 5. Unresolved nvmem-cells phandle
        let mut bad_ph = make_n61_tree();
        bad_ph.root.children[0].children[0].children[0].children[0]
            .set_prop("nvmem-cells", &cells(&[999]));
        let bad_ph_blob = bad_ph.to_blob();
        let bad_ph_fdt = Fdt::new(&bad_ph_blob).unwrap();
        let cfg = discover_from_fdt(&bad_ph_fdt).unwrap();
        assert!(cfg.nvmem_expected);
        assert_eq!(cfg.nvmem_offset_reg, None);

        // 6. Disabled PMIC and empty DT return None
        let mut disabled = make_n61_tree();
        disabled.root.children[0].children[0].children[0].set_str("status", "disabled");
        let disabled_blob = disabled.to_blob();
        assert_eq!(discover_from_fdt(&Fdt::new(&disabled_blob).unwrap()), None);

        let empty_blob = Tree::default().to_blob();
        assert_eq!(discover_from_fdt(&Fdt::new(&empty_blob).unwrap()), None);
    }
);
