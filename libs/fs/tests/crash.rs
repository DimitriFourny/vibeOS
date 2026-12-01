//! Crash injection: record every device write and flush of a random operation sequence, then
//! cut power at every write boundary. Power-loss model: writes before the last completed flush
//! are durable; each later write independently landed, was lost, or was torn (random subset
//! of its 512-byte sectors), in any order. Every resulting image must mount, pass fsck, and
//! equal the reference model at an operation boundary between the last durable commit and
//! the operation in progress.

mod common;
use common::*;

use vibe_fs::{Error, FormatOptions, Fs, Kind, MemDevice, MountOptions};

const NAMES: &[&str] = &["a", "b", "c", "d", "settings.conf"];

struct Trace {
    base: Vec<u8>,
    log: Vec<Op>,
    /// `states[j]` = model before op j; `states[n]` = after the last op.
    states: Vec<Model>,
    /// Log range of op j.
    ranges: Vec<(usize, usize)>,
    /// Op j committed (its last flush in the log, if any).
    commit_flush: Vec<Option<usize>>,
}

fn random_path(rng: &mut Rng, m: &Model, existing: bool) -> String {
    if existing && rng.chance(2, 3) && !m.m.is_empty() {
        let keys: Vec<&String> = m.m.keys().collect();
        return (*rng.pick(&keys)).clone();
    }
    let dirs = m.dirs();
    join(rng.pick(&dirs), rng.pick(NAMES))
}

/// Runs `nops` random operations on a recording device; returns the trace.
fn record(seed: u64, nops: usize, vol: u64) -> Trace {
    let mut rng = Rng::new(seed);
    // A committed starting state with some structure.
    let dev = MemDevice::new(vol);
    vibe_fs::format(&dev, &FormatOptions::default()).unwrap();
    let mut fs = Fs::mount(dev, MountOptions::default()).unwrap();
    let mut model = Model::default();
    for _ in 0..rng.below(12) {
        let p = random_path(&mut rng, &model, false);
        let kind = if rng.chance(1, 3) { Kind::Dir } else { Kind::File };
        if model.clone().create(&p, kind).is_ok() {
            let (d, n) = fs.resolve_parent(&p).unwrap();
            let ino = fs.create(d, n, kind).unwrap();
            model.create(&p, kind).unwrap();
            if kind == Kind::File {
                let n = rng.below(20_000) as usize;
                let data = rng.bytes(n);
                fs.write_at(ino, 0, &data).unwrap();
                model.write(&p, 0, &data).unwrap();
            }
        }
    }
    let base = fs.unmount().unwrap().into_image();

    let rec = RecDev::new(base.clone());
    let mut fs = Fs::mount(&rec, MountOptions { cache_bytes: 128 << 10, ..Default::default() }).unwrap();
    let mut states = vec![model.clone()];
    let mut ranges = vec![];
    let mut commit_flush = vec![];
    let mut open = vec![];
    for _ in 0..nops {
        let start = rec.log_len();
        let seq0 = fs.statfs().seq;
        let p = random_path(&mut rng, &model, true);
        match rng.below(22) {
            0..=2 => {
                let p = random_path(&mut rng, &model, false);
                let kind = if rng.chance(1, 3) { Kind::Dir } else { Kind::File };
                let r = fs.resolve_parent(&p).and_then(|(d, n)| fs.create(d, n, kind));
                if r.is_ok() {
                    model.create(&p, kind).unwrap();
                }
            }
            3..=8 => {
                let size = match model.m.get(&p) {
                    Some(Node::File(v)) => v.len() as u64,
                    _ => 0,
                };
                let off = match rng.below(4) {
                    0 => 0,
                    1 => size,
                    2 => rng.below(size + 1),
                    _ => rng.below(100_000),
                };
                let len = match rng.below(4) {
                    0 => rng.below(300),
                    1 => rng.below(5000),
                    2 => 4096 * rng.below(4),
                    _ => rng.below(90_000),
                };
                let data = rng.bytes(len as usize);
                if let Ok(ino) = fs.resolve(&p)
                    && fs.write_at(ino, off, &data).is_ok()
                {
                    model.write(&p, off, &data).unwrap();
                }
            }
            9 => {
                let n = rng.below(50_000);
                if let Ok(ino) = fs.resolve(&p)
                    && fs.truncate(ino, n).is_ok()
                {
                    model.truncate(&p, n).unwrap();
                }
            }
            10 | 11 => {
                // Sometimes keep it open: it becomes an orphan.
                if rng.chance(1, 3)
                    && let Ok(ino) = fs.resolve(&p)
                    && fs.open(ino).is_ok()
                {
                    open.push(ino);
                }
                let r = fs.resolve_parent(&p).and_then(|(d, n)| fs.unlink(d, n));
                assert_ne!(r, Err(Error::NoSpace));
                if r.is_ok() {
                    model.unlink(&p).unwrap();
                }
            }
            12 => {
                let r = fs.resolve_parent(&p).and_then(|(d, n)| fs.rmdir(d, n));
                if r.is_ok() {
                    model.rmdir(&p).unwrap();
                }
            }
            13..=15 => {
                let ex = rng.chance(1, 2);
                let q = random_path(&mut rng, &model, ex);
                if fs.rename_path(&p, &q).is_ok() {
                    model.rename(&p, &q).unwrap();
                }
            }
            16 => {
                if let Some(ino) = open.pop() {
                    fs.close(ino).unwrap();
                }
            }
            _ => fs.sync().unwrap(),
        }
        let end = rec.log_len();
        ranges.push((start, end));
        let committed = fs.statfs().seq != seq0;
        let log = rec.log.borrow();
        commit_flush.push(if committed { log[start..end].iter().rposition(|o| matches!(o, Op::Flush)).map(|i| start + i) } else { None });
        drop(log);
        states.push(model.clone());
    }
    drop(fs);
    Trace { base, log: rec.log.into_inner(), states, ranges, commit_flush }
}

/// Checks the image after power loss at log position `cut`.
fn check_cut(t: &Trace, cut: usize, rng: &mut Rng, all_land: bool, continue_ops: bool) {
    let img = crash_image(&t.base, &t.log, cut, rng, all_land);
    let ctx = format!("cut {cut}/{} all_land {all_land}", t.log.len());
    let mut fs = Fs::mount(MemDevice::from_image(img), MountOptions::default()).unwrap_or_else(|e| panic!("{ctx}: mount: {e}"));
    let r = fs.fsck().unwrap();
    assert!(r.is_clean() && r.orphans == 0, "{ctx}: fsck {:?}", r.errors);
    let got = snapshot(&mut fs).unwrap();
    // Oldest acceptable state: the last commit durable at the cut.
    let mut lo = 0;
    for (j, f) in t.commit_flush.iter().enumerate() {
        if let Some(f) = f
            && *f < cut
        {
            lo = j;
        }
    }
    // Newest: after the op in progress at the cut.
    let hi = t.ranges.iter().rposition(|&(s, _)| s < cut).map_or(0, |j| j + 1);
    if !(lo..=hi).any(|k| t.states[k] == got) {
        let near = (lo..=hi).min_by_key(|&k| t.states[k].m.len().abs_diff(got.m.len())).unwrap();
        assert_same(&got, &t.states[near], &format!("{ctx}: no state in {lo}..={hi} matches; nearest {near}"));
        unreachable!();
    }
    if continue_ops {
        // The recovered filesystem is fully usable.
        fs.write_file("/after-crash", &vec![9u8; 10_000]).unwrap();
        for e in fs.read_dir(vibe_fs::ROOT_INO).unwrap().into_iter().take(3) {
            let _ = fs.remove(&format!("/{}", e.name()));
        }
        fs.sync().unwrap();
        let r = fs.fsck().unwrap();
        assert!(r.is_clean(), "{ctx}: fsck after continuing {:?}", r.errors);
    }
}

fn run_seeds(seeds: std::ops::Range<u64>, nops: usize, every: usize) -> (usize, usize) {
    let (mut points, mut writes) = (0, 0);
    for seed in seeds {
        let vol = if seed % 3 == 0 { MIB } else { 4 * MIB };
        let t = record(seed, nops, vol);
        writes += t.log.len();
        let mut rng = Rng::new(seed ^ 0xdead);
        for cut in (0..=t.log.len()).step_by(every) {
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                check_cut(&t, cut, &mut rng, true, cut % 16 == 0);
                check_cut(&t, cut, &mut rng, false, false);
            }));
            if r.is_err() {
                panic!("seed {seed} cut {cut} failed");
            }
            points += 2;
        }
    }
    (points, writes)
}

#[test]
fn crash_every_write_boundary() {
    let (points, writes) = run_seeds(0..400, 120, 1);
    println!("crash: {points} crash images checked over {writes} logged device ops");
}

#[test]
#[ignore]
fn crash_soak() {
    let (points, writes) = run_seeds(1000..1600, 120, 1);
    println!("crash soak: {points} crash images checked over {writes} logged device ops");
}
