//! Corruption and fuzzing: damaged metadata must give `Corrupt` (or correct data), never a
//! panic, a hang, an out-of-bounds access or wrong file contents.

mod common;
use common::*;

use std::sync::mpsc;
use std::time::Duration;

use vibe_fs::{Error, Fs, Kind, MemDevice, MountOptions, ROOT_INO};

const NODE_MAGIC: [u8; 4] = *b"VSFN";

fn crc32c(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0x82f6_3b78 } else { c >> 1 };
        }
    }
    !c
}

/// A populated, synced image and its contents.
fn build() -> (Vec<u8>, Model) {
    let mut fs = new_fs(8 * MIB);
    let mut rng = Rng::new(7);
    let mut model = Model::default();
    fs.mkdir_all("/docs/deep/er").unwrap();
    fs.mkdir_all("/many").unwrap();
    for p in ["/docs", "/docs/deep", "/docs/deep/er", "/many"] {
        model.m.insert(p.into(), Node::Dir);
    }
    for i in 0..600 {
        let p = format!("/many/entry-{i}");
        let data = rng.bytes((i * 7) % 900);
        fs.write_file(&p, &data).unwrap();
        model.m.insert(p, Node::File(data));
    }
    for (p, n) in [("/docs/a", 5000), ("/docs/deep/b", 70_000), ("/docs/deep/er/c", 300_000), ("/big", 1_500_000)] {
        let data = rng.bytes(n);
        fs.write_file(p, &data).unwrap();
        model.m.insert(p.into(), Node::File(data));
        fs.sync().unwrap();
    }
    assert_fsck(&mut fs, "build");
    (fs.unmount().unwrap().into_image(), model)
}

/// Runs `f` on another thread; fails if it panics or takes too long (a hang).
fn guarded<T: Send + 'static>(what: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    let h = std::thread::spawn(move || {
        let r = f();
        let _ = tx.send(());
        r
    });
    match rx.recv_timeout(Duration::from_secs(20)) {
        Ok(()) => h.join().unwrap_or_else(|_| panic!("{what}: panicked")),
        Err(_) => {
            if h.is_finished() {
                h.join().map(|_| ()).unwrap_or_else(|_| panic!("{what}: panicked"));
            }
            panic!("{what}: did not terminate (hang)")
        }
    }
}

/// Reads every model file through the corrupted fs: each read is the right data or Corrupt.
/// Then exercises modifications; nothing may panic.
fn exercise(img: Vec<u8>, model: Model, strict: bool) -> (u64, u64) {
    let (mut ok, mut corrupt) = (0, 0);
    let mut fs = match Fs::mount(MemDevice::from_image(img), MountOptions { cache_bytes: 256 << 10, ..Default::default() }) {
        Ok(fs) => fs,
        Err(Error::Corrupt) | Err(Error::Unsupported) => return (0, 1),
        Err(e) => panic!("mount: unexpected {e}"),
    };
    for (p, n) in &model.m {
        let r = fs.resolve(p).and_then(|ino| {
            let st = fs.stat(ino)?;
            match n {
                Node::Dir => fs.read_dir(ino).map(|v| v.len() as u64 == st.entries),
                Node::File(data) => {
                    let mut buf = vec![0u8; data.len() + 1];
                    let mut off = 0;
                    loop {
                        let k = fs.read_at(ino, off as u64, &mut buf[off..])?;
                        if k == 0 {
                            break;
                        }
                        off += k;
                    }
                    Ok(st.size == data.len() as u64 && buf[..off] == data[..])
                }
            }
        });
        match r {
            Ok(true) => ok += 1,
            Ok(false) if !strict => {}
            Ok(false) => panic!("{p}: wrong contents returned without an error"),
            Err(Error::Corrupt) => corrupt += 1,
            Err(Error::NotFound) | Err(Error::NotDir) | Err(Error::IsDir) if !strict => {}
            Err(e) => panic!("{p}: unexpected error {e}"),
        }
    }
    // Modifications on a damaged volume: errors are fine, panics are not.
    let _ = fs.write_file("/new", &vec![1u8; 30_000]);
    let _ = fs.write_file("/docs/a", b"rewritten");
    let _ = fs.remove("/many/entry-5");
    let _ = fs.rename_path("/docs/deep", "/moved");
    if let Ok(ino) = fs.resolve("/big") {
        let _ = fs.truncate(ino, 1000);
    }
    let _ = fs.mkdir(ROOT_INO, "d");
    let _ = fs.fsck();
    if fs.sync().is_ok()
        && let Ok(dev) = fs.unmount()
        && let Ok(mut fs) = Fs::mount(dev, MountOptions::default())
    {
        let _ = fs.fsck();
        let _ = fs.read_dir(ROOT_INO);
    }
    (ok, corrupt)
}

fn metadata_blocks(img: &[u8]) -> (Vec<usize>, Vec<usize>) {
    let mut fixed = vec![];
    let mut nodes = vec![];
    for b in 0..img.len() / 4096 {
        let blk = &img[b * 4096..(b + 1) * 4096];
        if b < 4 {
            fixed.push(b);
        } else if blk[..4] == NODE_MAGIC {
            nodes.push(b);
        }
    }
    (fixed, nodes)
}

#[test]
fn bit_flips_in_metadata() {
    let (img, model) = build();
    let (fixed, nodes) = metadata_blocks(&img);
    assert!(nodes.len() > 10, "{} nodes", nodes.len());
    let mut rng = Rng::new(99);
    let (mut detected, mut fine) = (0, 0);
    for trial in 0..300 {
        let mut bad = img.clone();
        let b = *rng.pick(&nodes);
        let flips = 1 + rng.below(3);
        for _ in 0..flips {
            let bit = rng.below(4096 * 8) as usize;
            bad[b * 4096 + bit / 8] ^= 1 << (bit % 8);
        }
        let m = model.clone();
        let (ok, corrupt) = guarded(&format!("node flip trial {trial}"), move || exercise(bad, m, true));
        detected += corrupt;
        fine += ok;
    }
    println!("node bit flips: {detected} reads reported Corrupt, {fine} correct");
    assert!(detected > 0);
    // Superblocks and bitmaps: either detected, or a fallback to the older valid commit.
    for trial in 0..60 {
        let mut bad = img.clone();
        let b = *rng.pick(&fixed);
        let bit = rng.below(4096 * 8) as usize;
        bad[b * 4096 + bit / 8] ^= 1 << (bit % 8);
        let m = model.clone();
        guarded(&format!("fixed flip trial {trial}"), move || exercise(bad, m, false));
    }
}

#[test]
fn whole_block_damage() {
    let (img, model) = build();
    let (_, nodes) = metadata_blocks(&img);
    let mut rng = Rng::new(5);
    for trial in 0..150 {
        let mut bad = img.clone();
        let b = *rng.pick(&nodes);
        let blk = &mut bad[b * 4096..(b + 1) * 4096];
        match trial % 4 {
            0 => blk.fill(0),
            1 => blk.iter_mut().for_each(|x| *x = rng.next() as u8),
            2 => {
                // Misdirected write: another valid node's contents land here.
                let o = *rng.pick(&nodes);
                let src = img[o * 4096..(o + 1) * 4096].to_vec();
                blk.copy_from_slice(&src);
            }
            _ => {
                // Torn: second half of the block from an older version (zeros).
                blk[2048..].fill(0);
            }
        }
        let m = model.clone();
        guarded(&format!("block damage trial {trial}"), move || exercise(bad, m, trial % 4 != 2));
    }
}

/// The adversarial case: random structural garbage with *valid* checksums.
#[test]
fn checksum_valid_garbage_nodes() {
    let (img, model) = build();
    let (_, nodes) = metadata_blocks(&img);
    let mut rng = Rng::new(11);
    for trial in 0..400 {
        let mut bad = img.clone();
        for _ in 0..1 + rng.below(2) {
            let b = *rng.pick(&nodes);
            let blk = &mut bad[b * 4096..(b + 1) * 4096];
            for _ in 0..1 + rng.below(6) {
                // Header, slot table or values.
                let o = match rng.below(3) {
                    0 => 8 + rng.below(24) as usize,
                    1 => 32 + rng.below(400) as usize,
                    _ => rng.below(4096) as usize,
                };
                blk[o] = match rng.below(4) {
                    0 => 0,
                    1 => 0xff,
                    2 => blk[o].wrapping_add(1),
                    _ => rng.next() as u8,
                };
            }
            let c = crc32c(&blk[8..]);
            blk[4..8].copy_from_slice(&c.to_le_bytes());
        }
        let m = model.clone();
        guarded(&format!("valid-crc garbage trial {trial}"), move || exercise(bad, m, false));
    }
}

#[test]
fn fuzz_mount() {
    let mut rng = Rng::new(3);
    // Random images.
    for _ in 0..50 {
        let n = (256 + rng.below(512)) as usize * 4096;
        let img: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
        assert!(Fs::mount(MemDevice::from_image(img), MountOptions::default()).is_err());
    }
    // A valid superblock with random fields (checksum fixed up).
    let (img, model) = build();
    for trial in 0..400 {
        let mut bad = img.clone();
        let slot = rng.below(2) as usize * 4096;
        let sb = &mut bad[slot..slot + 4096];
        sb[..8].copy_from_slice(b"VIBEFS\0\x01");
        for _ in 0..1 + rng.below(4) {
            let o = 12 + rng.below(110) as usize;
            sb[o] = rng.next() as u8;
        }
        let c = crc32c(&sb[..4092]);
        sb[4092..].copy_from_slice(&c.to_le_bytes());
        let m = model.clone();
        guarded(&format!("superblock fuzz {trial}"), move || exercise(bad, m, false));
    }
    // Truncated device.
    let short = img[..img.len() / 2].to_vec();
    assert!(Fs::mount(MemDevice::from_image(short), MountOptions::default()).is_err());
}

#[test]
fn io_errors_poison_but_never_corrupt() {
    // A device that fails every write after N: the filesystem refuses further changes, and the
    // disk still mounts to the last commit.
    use std::cell::Cell;
    struct Failing {
        inner: MemDevice,
        left: Cell<u64>,
    }
    impl vibe_fs::BlockDevice for Failing {
        fn block_size(&self) -> usize {
            512
        }
        fn num_blocks(&self) -> u64 {
            self.inner.num_blocks()
        }
        fn read_only(&self) -> bool {
            false
        }
        fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> vibe_fs::Result<()> {
            self.inner.read_blocks(lba, buf)
        }
        fn write_blocks(&self, lba: u64, buf: &[u8]) -> vibe_fs::Result<()> {
            if self.left.get() == 0 {
                return Err(Error::Io);
            }
            self.left.set(self.left.get() - 1);
            self.inner.write_blocks(lba, buf)
        }
        fn flush(&self) -> vibe_fs::Result<()> {
            Ok(())
        }
    }
    for budget in 0..40 {
        let mut fs = new_fs(4 * MIB);
        fs.write_file("/keep", b"committed").unwrap();
        let dev = fs.unmount().unwrap();
        let fdev = Failing { inner: dev, left: Cell::new(budget) };
        let mut fs = Fs::mount(fdev, MountOptions { cache_bytes: 128 << 10, ..Default::default() }).unwrap();
        let mut failed = false;
        for i in 0..40 {
            let r = fs.write_file(&format!("/f{i}"), &vec![i as u8; 20_000]).and_then(|_| if i % 5 == 4 { fs.sync() } else { Ok(()) });
            if let Err(e) = r {
                assert!(matches!(e, Error::Io | Error::Poisoned), "{e}");
                failed = true;
                break;
            }
        }
        if failed {
            assert_eq!(fs.create(ROOT_INO, "x", Kind::File), Err(Error::Poisoned));
            assert_eq!(fs.sync(), Err(Error::Poisoned));
        }
        let inner = fs.into_device().inner;
        let mut fs = Fs::mount(inner, MountOptions::default()).unwrap();
        assert_fsck(&mut fs, &format!("budget {budget}"));
        assert_eq!(fs.read_file("/keep").unwrap(), b"committed");
    }
}

#[test]
fn superblock_seq_max_rejected() {
    let mut fs = new_fs(2 * MIB);
    fs.write_file("/a", b"ok").unwrap();
    fs.sync().unwrap();
    let mut img = fs.unmount().unwrap().into_image();
    // Copy slot 0 into slot 1 with seq = u64::MAX and a valid CRC, and zero slot 0 so
    // mount must evaluate slot 1 instead of falling back.
    let bs = vibe_fs::BLOCK_SIZE;
    let mut sb = img[0..bs].to_vec();
    sb[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
    let crc = crc32c(&sb[..bs - 4]);
    sb[bs - 4..bs].copy_from_slice(&crc.to_le_bytes());
    img[0..bs].fill(0);
    img[bs..2 * bs].copy_from_slice(&sb);
    assert_eq!(
        Fs::mount(MemDevice::from_image(img), MountOptions::default()).err(),
        Some(Error::Corrupt)
    );
}
