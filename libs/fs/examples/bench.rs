//! vibe-fs benchmarks on an in-memory device that counts requests (under QEMU/HVF each device
//! request costs ~100 µs, so request counts matter more than host MB/s).
//!
//! `cargo run -p vibe-fs --release --example bench`

use std::time::Instant;

use vibe_fs::{FormatOptions, Fs, IoCounts, Kind, MemDevice, MountOptions, ROOT_INO};

const MIB: u64 = 1 << 20;

fn fresh(bytes: u64) -> Fs<MemDevice> {
    let dev = MemDevice::new(bytes);
    vibe_fs::format(&dev, &FormatOptions::default()).unwrap();
    Fs::mount(dev, MountOptions::default()).unwrap()
}

fn delta(a: IoCounts, b: IoCounts) -> IoCounts {
    IoCounts {
        reads: b.reads - a.reads,
        writes: b.writes - a.writes,
        flushes: b.flushes - a.flushes,
        read_bytes: b.read_bytes - a.read_bytes,
        written_bytes: b.written_bytes - a.written_bytes,
    }
}

fn report(name: &str, t: Instant, bytes: u64, ops: u64, c: IoCounts) {
    let s = t.elapsed().as_secs_f64();
    let rate = if bytes > 0 { format!("{:8.0} MB/s", bytes as f64 / s / 1e6) } else { format!("{:8.0} op/s", ops as f64 / s) };
    println!(
        "{name:<44} {rate}  {:>6.1} ms  reqs: {:>6} rd {:>6} wr {:>4} fl  ({:.1} MiB rd, {:.1} MiB wr)",
        s * 1e3,
        c.reads,
        c.writes,
        c.flushes,
        c.read_bytes as f64 / MIB as f64,
        c.written_bytes as f64 / MIB as f64
    );
}

/// Runs `f`, reporting time and device requests.
fn bench(fs: &mut Fs<MemDevice>, name: &str, bytes: u64, ops: u64, f: impl FnOnce(&mut Fs<MemDevice>)) {
    let c0 = fs.device().counts();
    let t = Instant::now();
    f(fs);
    report(name, t, bytes, ops, delta(c0, fs.device().counts()));
}

fn remount(fs: Fs<MemDevice>) -> Fs<MemDevice> {
    Fs::mount(fs.unmount().unwrap(), MountOptions::default()).unwrap()
}

fn main() {
    let size = 64 * MIB;
    let data: Vec<u8> = (0..size as usize).map(|i| (i * 31 + (i >> 12)) as u8).collect();

    println!("--- sequential, 64 MiB file, 4 MiB cache ---");
    let mut fs = fresh(512 * MIB);
    let ino = fs.create(ROOT_INO, "big", Kind::File).unwrap();
    bench(&mut fs, "write 64 MiB in 1 MiB chunks + sync", size, 0, |fs| {
        for (i, c) in data.chunks(MIB as usize).enumerate() {
            fs.write_at(ino, i as u64 * MIB, c).unwrap();
        }
        fs.sync().unwrap();
    });
    let ino2 = fs.create(ROOT_INO, "big4k", Kind::File).unwrap();
    bench(&mut fs, "write 64 MiB in 4 KiB chunks + sync", size, 0, |fs| {
        for (i, c) in data.chunks(4096).enumerate() {
            fs.write_at(ino2, i as u64 * 4096, c).unwrap();
        }
        fs.sync().unwrap();
    });
    let mut fs = remount(fs);
    let mut buf = vec![0u8; MIB as usize];
    bench(&mut fs, "read 64 MiB in 1 MiB chunks (cold)", size, 0, |fs| {
        for i in 0..64 {
            fs.read_at(ino, i * MIB, &mut buf).unwrap();
            assert_eq!(buf[..], data[(i * MIB) as usize..((i + 1) * MIB) as usize]);
        }
    });
    let mut fs = remount(fs);
    bench(&mut fs, "read 64 MiB in 4 KiB chunks (cold)", size, 0, |fs| {
        for i in 0..(size / 4096) {
            fs.read_at(ino2, i * 4096, &mut buf[..4096]).unwrap();
        }
    });
    bench(&mut fs, "read 4 KiB chunks, cache-hot 2 MiB x 8", 16 * MIB, 0, |fs| {
        for _ in 0..8 {
            for i in 0..512 {
                fs.read_at(ino2, i * 4096, &mut buf[..4096]).unwrap();
            }
        }
    });

    println!("--- random 4 KiB overwrites into the 64 MiB file ---");
    let mut rng = 0x1234_5678u64;
    let mut next = || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        rng
    };
    let blk = vec![0x5au8; 4096];
    bench(&mut fs, "10000 random aligned 4 KiB overwrites + sync", 10_000 * 4096, 0, |fs| {
        for _ in 0..10_000 {
            fs.write_at(ino, (next() % (size / 4096)) * 4096, &blk).unwrap();
        }
        fs.sync().unwrap();
    });
    bench(&mut fs, "10000 random unaligned 100 B overwrites + sync", 0, 10_000, |fs| {
        for _ in 0..10_000 {
            fs.write_at(ino, next() % (size - 100), &blk[..100]).unwrap();
        }
        fs.sync().unwrap();
    });
    let r = fs.fsck().unwrap();
    println!("    after random writes: {} tree nodes, height {}, fsck clean: {}", r.nodes, r.height, r.is_clean());

    println!("--- 10 000 small files (200 B, one directory) ---");
    let mut fs = fresh(256 * MIB);
    let d = fs.mkdir(ROOT_INO, "notes").unwrap();
    let small = vec![7u8; 200];
    bench(&mut fs, "create+write 10000 files + sync", 0, 10_000, |fs| {
        for i in 0..10_000 {
            let f = fs.create(d, &format!("note-{i}.txt"), Kind::File).unwrap();
            fs.write_at(f, 0, &small).unwrap();
        }
        fs.sync().unwrap();
    });
    let mut fs = remount(fs);
    bench(&mut fs, "lookup+read 10000 files (cold)", 0, 10_000, |fs| {
        let mut b = [0u8; 256];
        for i in 0..10_000 {
            let f = fs.lookup(d, &format!("note-{i}.txt")).unwrap();
            assert_eq!(fs.read_at(f, 0, &mut b).unwrap(), 200);
        }
    });
    bench(&mut fs, "readdir 10000 entries (warm)", 0, 10_000, |fs| {
        let mut c = 0;
        let mut n = 0;
        while let Some((_, next)) = fs.readdir(d, c).unwrap() {
            c = next;
            n += 1;
        }
        assert_eq!(n, 10_000);
    });
    bench(&mut fs, "unlink 10000 files + sync", 0, 10_000, |fs| {
        for i in 0..10_000 {
            fs.unlink(d, &format!("note-{i}.txt")).unwrap();
        }
        fs.sync().unwrap();
    });

    println!("--- sync cost after a small change (1 GiB volume, 20 000 files) ---");
    let mut fs = fresh(1024 * MIB);
    for i in 0..20_000 {
        fs.write_file(&format!("/f{i}"), &small).unwrap();
    }
    fs.sync().unwrap();
    for (name, f) in [
        ("sync after 100 B overwrite of one file", 0u32),
        ("sync after creating one file", 1),
        ("sync after renaming one file", 2),
        ("sync after deleting one file", 3),
    ] {
        match f {
            0 => {
                let ino = fs.resolve("/f777").unwrap();
                fs.write_at(ino, 10, &small[..100]).unwrap();
            }
            1 => {
                fs.write_file("/new", b"x").unwrap();
            }
            2 => fs.rename_path("/new", "/renamed").unwrap(),
            _ => fs.remove("/renamed").unwrap(),
        }
        let c0 = fs.device().counts();
        fs.sync().unwrap();
        let c = delta(c0, fs.device().counts());
        println!("{name:<44} {:>3} blocks written in {} requests, {} flushes", c.written_bytes / 4096, c.writes, c.flushes);
    }

    println!("--- mount of a mostly-full 1 GiB volume ---");
    let mut fs = fresh(1024 * MIB);
    let chunk = vec![1u8; MIB as usize];
    for i in 0..13 {
        let f = fs.create(ROOT_INO, &format!("big{i}"), Kind::File).unwrap();
        for j in 0..64 {
            fs.write_at(f, j * MIB, &chunk).unwrap();
        }
    }
    fs.mkdir_all("/small").unwrap();
    for i in 0..20_000 {
        fs.write_file(&format!("/small/s{i}"), &chunk[..(i % 3000)]).unwrap();
    }
    let st = fs.statfs();
    println!("    used {:.0} MiB of {:.0} MiB", (st.total_blocks - st.free_blocks) as f64 / 256.0, st.total_blocks as f64 / 256.0);
    let dev = fs.unmount().unwrap();
    dev.reset_counts();
    let t = Instant::now();
    let fs = Fs::mount(dev, MountOptions::default()).unwrap();
    let c = fs.device().counts();
    println!(
        "{:<44} {:>6.2} ms  reqs: {} rd ({:.0} KiB)",
        "mount",
        t.elapsed().as_secs_f64() * 1e3,
        c.reads,
        c.read_bytes as f64 / 1024.0
    );
    let mut fs = fs;
    let c0 = fs.device().counts();
    let t = Instant::now();
    let r = fs.fsck().unwrap();
    report("full fsck (for comparison)", t, 0, 1, delta(c0, fs.device().counts()));
    println!("    {} files, {} nodes, height {}, clean {}", r.files, r.nodes, r.height, r.is_clean());
}
