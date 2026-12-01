use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use vibe_fdt::Fdt;
use vibe_fdt::tree::Tree;

use crate::*;

/// QEMU's `virt` tree (shared with vibe-fdt's tests).
const QEMU_VIRT: &[u8] = include_bytes!("../../../libs/fdt/testdata/qemu-virt.dtb");

fn d(ty: u32, start: u64, pages: u64) -> MemDesc {
    MemDesc { ty, start, pages }
}

#[test]
fn image_header() {
    let mut img = vec![0u8; 4096];
    img[16..24].copy_from_slice(&(1u64 << 20).to_le_bytes());
    img[24..32].copy_from_slice(&0xau64.to_le_bytes());
    img[56..60].copy_from_slice(b"ARM\x64");
    let h = ImageHeader::parse(&img).unwrap();
    assert_eq!((h.image_size, h.text_offset, h.flags), (1 << 20, 0, 0xa));
    assert_eq!(ImageHeader::parse(&img[..63]), Err(ImageError::TooShort));
    let mut be = img.clone();
    be[24] = 1;
    assert_eq!(ImageHeader::parse(&be), Err(ImageError::BigEndian));
    let mut small = img.clone();
    small[16..24].copy_from_slice(&100u64.to_le_bytes());
    assert_eq!(ImageHeader::parse(&small), Err(ImageError::BadSize));
    img[56] = b'X';
    assert_eq!(ImageHeader::parse(&img), Err(ImageError::BadMagic));
}

/// A memory map shaped like EDK2's on QEMU `virt` (512 MiB at 1 GiB).
fn edk2_like() -> Vec<MemDesc> {
    vec![
        d(mem::MMIO, 0x0400_0000, 0x4000),
        d(mem::CONVENTIONAL, 0x4000_0000, 0x1000),
        d(mem::LOADER_DATA, 0x4100_0000, 0x100),
        d(mem::BOOT_SERVICES_DATA, 0x4110_0000, 0x200),
        d(mem::CONVENTIONAL, 0x4130_0000, 0x1b000),
        d(mem::ACPI_RECLAIM, 0x5c30_0000, 0x10),
        d(mem::RUNTIME_SERVICES_DATA, 0x5c31_0000, 0x40),
        d(mem::RUNTIME_SERVICES_CODE, 0x5c35_0000, 0x30),
        d(mem::BOOT_SERVICES_CODE, 0x5c38_0000, 0x800),
        d(mem::RESERVED, 0x5cb8_0000, 0x10),
        d(mem::RUNTIME_SERVICES_DATA, 0x5f00_0000, 0x10),
        d(mem::ACPI_NVS, 0x5f01_0000, 0x10),
        d(mem::BOOT_SERVICES_DATA, 0x5f02_0000, 0xfe0),
        d(mem::UNUSABLE, 0x7000_0000, 0),
    ]
}

#[test]
fn memory_map_to_reserved() {
    let r = reserved_ranges(&edk2_like());
    // ACPI reclaim + runtime data + runtime code are adjacent: one range. MMIO and empty
    // entries are not reservations.
    assert_eq!(
        r,
        [
            (0x5c30_0000, 0x5c38_0000),
            (0x5cb8_0000, 0x5cb9_0000),
            (0x5f00_0000, 0x5f02_0000)
        ]
    );
    // Overlapping and unsorted input still merges.
    let r = reserved_ranges(&[
        d(mem::RESERVED, 0x3000, 2),
        d(mem::PAL_CODE, 0x1000, 3),
        d(mem::PERSISTENT, 0x9000, 1),
    ]);
    assert_eq!(r, [(0x1000, 0x5000), (0x9000, 0xa000)]);
    // Absurd sizes saturate instead of wrapping.
    let r = reserved_ranges(&[d(mem::RESERVED, u64::MAX - 4095, u64::MAX)]);
    assert_eq!(r, [(u64::MAX - 4095, u64::MAX)]);
    // The allocation-free variant agrees, and says when its buffer is too small.
    let mut buf = [(0, 0); 16];
    let n = reserved_ranges_into(edk2_like().into_iter(), &mut buf).unwrap();
    assert_eq!(&buf[..n], reserved_ranges(&edk2_like()).as_slice());
    let mut tiny = [(0, 0); 2];
    assert_eq!(
        reserved_ranges_into(edk2_like().into_iter(), &mut tiny),
        None
    );
    assert_eq!(
        ram_ranges(&edk2_like()),
        [(0x4000_0000, 0x5cb9_0000), (0x5f00_0000, 0x6000_0000)]
    );
}

#[test]
fn kernel_placement() {
    let map = edk2_like();
    let size = 2 * MIB + EARLY_SLACK;
    // First conventional region is 16 MiB: too small; the next starts 2 MiB aligned.
    let a = place_kernel(&map, size).unwrap();
    assert_eq!(a, 0x4140_0000);
    assert_eq!(a % (2 * MIB), 0);
    // Never across a 1 GiB boundary: a region straddling one gets the second block.
    let m = [d(mem::CONVENTIONAL, GIB - 4 * MIB, (8 * MIB) / PAGE)];
    assert_eq!(place_kernel(&m, 6 * MIB), None);
    let m = [d(mem::CONVENTIONAL, GIB - 4 * MIB, (12 * MIB) / PAGE)];
    assert_eq!(place_kernel(&m, 6 * MIB), Some(GIB));
    // Adjacent free entries are one region.
    let m = [
        d(mem::CONVENTIONAL, 0x4000_0000, 0x100),
        d(mem::CONVENTIONAL, 0x4010_0000, 0x700),
    ];
    assert_eq!(place_kernel(&m, 8 * MIB), Some(0x4000_0000));
    assert_eq!(place_kernel(&[], 1), None);
    assert_eq!(
        place_kernel(&[d(mem::CONVENTIONAL, u64::MAX - 4095, 1)], 4096),
        None
    );
}

#[test]
fn cmdline_file() {
    assert_eq!(
        cmdline(b"# vibeOS boot arguments\nscale=150  res=1920x1200\n\n kbd=fr # layout\r\n"),
        "scale=150 res=1920x1200 kbd=fr"
    );
    assert_eq!(cmdline(b""), "");
    assert_eq!(cmdline(b"a\xffb c"), "c");
    assert_eq!(wanted_res("x res=1024x768 y"), Some((1024, 768)));
    assert_eq!(wanted_res("res=big"), None);
}

#[test]
fn gop_formats() {
    assert_eq!(gop_format(gop::BGR_RESERVED_8, [0; 3]), Some("x8r8g8b8"));
    assert_eq!(gop_format(gop::RGB_RESERVED_8, [0; 3]), Some("x8b8g8r8"));
    assert_eq!(
        gop_format(gop::BIT_MASK, [0xff0000, 0xff00, 0xff]),
        Some("x8r8g8b8")
    );
    assert_eq!(
        gop_format(gop::BIT_MASK, [0xf800, 0x7e0, 0x1f]),
        Some("r5g6b5")
    );
    assert_eq!(
        gop_format(gop::BIT_MASK, [0x3ff00000, 0xffc00, 0x3ff]),
        None
    );
    assert_eq!(gop_format(gop::BLT_ONLY, [0; 3]), None);
}

fn info() -> BootInfo {
    BootInfo {
        bootargs: String::from("scale=150 kbd=fr"),
        initrd: Some((0x5000_0000, 0x5054_5000)),
        framebuffer: Some(Framebuffer {
            base: 0x5800_0000,
            size: 1280 * 800 * 4,
            width: 1280,
            height: 800,
            stride: 5120,
            format: "x8r8g8b8",
        }),
        reserved: reserved_ranges(&edk2_like()),
        ram: ram_ranges(&edk2_like()),
        loader_ticks: 123_456,
    }
}

#[test]
fn patched_qemu_tree_reads_back() {
    let blob = patch_blob(QEMU_VIRT, &info()).unwrap();
    // Read with the kernel's parser.
    let f = Fdt::new(&blob).unwrap();
    assert_eq!(f.bootargs(), "scale=150 kbd=fr");
    assert_eq!(f.initrd(), Some((0x5000_0000, 0x5054_5000)));
    assert_eq!(
        f.chosen().unwrap().prop_u64("vibeos,loader-ticks"),
        Some(123_456)
    );
    let fb = f.find_compatible("simple-framebuffer").next().unwrap();
    assert_eq!(fb.name(), "framebuffer@58000000");
    assert_eq!(fb.reg().next(), Some((0x5800_0000, 1280 * 800 * 4)));
    assert_eq!(
        (
            fb.prop_u32("width"),
            fb.prop_u32("height"),
            fb.prop_u32("stride")
        ),
        (Some(1280), Some(800), Some(5120))
    );
    assert_eq!(fb.prop_str("format"), Some("x8r8g8b8"));
    let rsv: Vec<_> = f.mem_reservations().collect();
    assert_eq!(
        rsv,
        [
            (0x5c30_0000, 0x8_0000),
            (0x5cb8_0000, 0x1_0000),
            (0x5f00_0000, 0x2_0000)
        ]
    );
    // The firmware's memory node is kept (not replaced by the UEFI map).
    assert_eq!(
        f.memory_regions().collect::<Vec<_>>(),
        [(0x4000_0000, 0x2000_0000)]
    );
    // Everything else is untouched.
    let orig = Fdt::new(QEMU_VIRT).unwrap();
    let names = |f: &Fdt<'_>| {
        f.nodes()
            .map(|n| String::from(n.name()))
            .collect::<Vec<_>>()
    };
    let mut want = names(&orig);
    want.push(String::from("framebuffer@58000000"));
    let mut got = names(&f);
    want.sort();
    got.sort();
    assert_eq!(got, want);
    // Patching twice is idempotent (one framebuffer, no duplicate reservations).
    let again = patch_blob(&blob, &info()).unwrap();
    assert_eq!(again, blob);
}

#[test]
fn patch_without_framebuffer_initrd_or_memory_node() {
    let mut t = Tree::from_blob(QEMU_VIRT).unwrap();
    t.root.children.retain(|n| !n.name.starts_with("memory"));
    let mut i = info();
    i.framebuffer = None;
    i.initrd = None;
    i.reserved.clear();
    patch(&mut t, &i);
    let blob = t.to_blob();
    let f = Fdt::new(&blob).unwrap();
    assert!(f.find_compatible("simple-framebuffer").next().is_none());
    assert_eq!(f.initrd(), None);
    assert_eq!(f.mem_reservations().count(), 0);
    // A memory node rebuilt from the UEFI map.
    assert_eq!(
        f.memory_regions().collect::<Vec<_>>(),
        [(0x4000_0000, 0x1cb9_0000), (0x5f00_0000, 0x0100_0000)]
    );
    assert!(f.find_path("/memory@40000000").is_some());
}

#[test]
fn hostile_firmware_tree() {
    assert!(patch_blob(&QEMU_VIRT[..100], &info()).is_err());
    assert!(patch_blob(b"not a device tree at all", &info()).is_err());
    let mut bad = QEMU_VIRT.to_vec();
    bad[0x40] = 0x7f;
    assert!(patch_blob(&bad, &info()).is_err());
}

#[test]
fn gop_mode_choice() {
    let ramfb = [(0, 640, 480), (1, 800, 600), (2, 1024, 768)];
    // EDK2's ramfb starts at 800x600: the largest is better for a desktop.
    assert_eq!(pick_mode(&ramfb, 1, None), Some(2));
    assert_eq!(pick_mode(&ramfb, 1, Some((640, 480))), Some(0));
    // A wanted mode that is not offered: the automatic choice.
    assert_eq!(pick_mode(&ramfb, 1, Some((1280, 800))), Some(2));
    // Never larger than AUTO_MAX on its own, but on request yes.
    let big = [(0, 1280, 800), (1, 3840, 2160), (2, 1920, 1080)];
    assert_eq!(pick_mode(&big, 0, None), Some(2));
    assert_eq!(pick_mode(&big, 0, Some((3840, 2160))), Some(1));
    // Nothing usable: keep the current mode.
    assert_eq!(pick_mode(&[], 3, None), Some(3));
}
