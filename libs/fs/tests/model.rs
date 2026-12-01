//! Model-based randomized testing: random operation sequences applied to vibe-fs and to a
//! trivial in-memory model, compared after every step; fsck after every sync; clean and
//! crash remounts in the middle; files kept open across unlink/replace.

mod common;
use common::*;

use vibe_fs::{Error, Fs, Ino, Kind, MemDevice, Result};

const NAMES: &[&str] = &["a", "b", "c", "dir", "e.txt", "f g", "日本語", "zz", "n0", "n1"];
const LENS: &[u64] = &[0, 1, 100, 1023, 1024, 1025, 2000, 4095, 4096, 4097, 8191, 8192, 12288, 20000, 65536, 70001];
const MAX_FILE: u64 = 3 << 20;

struct Handle {
    ino: Ino,
    /// `None` once the name is gone (orphan); then `orphan` holds the contents.
    path: Option<String>,
    orphan: Vec<u8>,
}

struct Run {
    rng: Rng,
    fs: Option<Fs<MemDevice>>,
    model: Model,
    /// Possible states of the last commit (the durable state after power loss).
    durable: Vec<Model>,
    handles: Vec<Handle>,
    small: bool,
    pub stats: Stats,
}

#[derive(Default, Debug)]
pub struct Stats {
    ops: u64,
    nospace: u64,
    syncs: u64,
    remounts: u64,
    crashes: u64,
    orphans: u64,
}

impl Run {
    fn fs(&mut self) -> &mut Fs<MemDevice> {
        self.fs.as_mut().unwrap()
    }

    fn random_path(&mut self, existing_bias: bool) -> String {
        if existing_bias && self.rng.chance(2, 3) && !self.model.m.is_empty() {
            let keys: Vec<&String> = self.model.m.keys().collect();
            return (*self.rng.pick(&keys)).clone();
        }
        let dirs = self.model.dirs();
        let d = self.rng.pick(&dirs).clone();
        let name = if self.rng.chance(1, 40) { "L".repeat(200 + self.rng.below(56) as usize) } else { self.rng.pick(NAMES).to_string() };
        join(&d, &name)
    }

    fn size_of(&self, p: &str) -> u64 {
        match self.model.m.get(p) {
            Some(Node::File(v)) => v.len() as u64,
            _ => 0,
        }
    }

    /// Compares an fs result with the model's; returns whether the model should apply it.
    fn check<T: std::fmt::Debug>(&mut self, what: &str, fsr: &Result<T>, mr: Result<()>) -> bool {
        match (fsr, mr) {
            (Err(Error::NoSpace), Ok(())) if self.small => {
                self.stats.nospace += 1;
                false
            }
            (Ok(_), Ok(())) => true,
            (Err(a), Err(b)) if *a == b => false,
            (a, b) => panic!("{what}: fs {a:?} vs model {b:?}"),
        }
    }

    fn write_args(&mut self, size: u64) -> (u64, u64) {
        let len = if self.rng.chance(1, 3) { self.rng.below(5000) } else { *self.rng.pick(LENS) };
        let len = if self.rng.chance(1, 30) || (self.small && self.rng.chance(1, 4)) { 300_000 + self.rng.below(300_000) } else { len };
        let off = match self.rng.below(7) {
            0 => 0,
            1 | 2 => size,
            3 => self.rng.below(size + 1),
            4 => size + self.rng.below(10_000),
            5 => self.rng.below(2 << 20),
            _ => self.rng.below(size + 1) / 4096 * 4096,
        };
        let off = off.min(MAX_FILE);
        (off, len.min(MAX_FILE - off))
    }

    fn step(&mut self) {
        self.stats.ops += 1;
        let seq_before = self.fs().statfs().seq;
        let before = self.model.clone();
        let r = self.rng.below(100);
        if std::env::var("MODEL_DEBUG").is_ok() {
            println!("-- step {} op {r}", self.stats.ops);
        }
        match r {
            0..=13 => {
                let p = self.random_path(false);
                let fsr = self.fs().resolve_parent(&p).and_then(|(d, n)| self.fs().create(d, n, Kind::File));
                let mr = self.model.clone().create(&p, Kind::File);
                if self.check("create", &fsr, mr) {
                    self.model.create(&p, Kind::File).unwrap();
                }
            }
            14..=19 => {
                let p = self.random_path(false);
                let fsr = self.fs().resolve_parent(&p).and_then(|(d, n)| self.fs().mkdir(d, n));
                let mr = self.model.clone().create(&p, Kind::Dir);
                if self.check("mkdir", &fsr, mr) {
                    self.model.create(&p, Kind::Dir).unwrap();
                }
            }
            20..=44 => {
                let p = self.random_path(true);
                let (off, len) = self.write_args(self.size_of(&p));
                let data = self.rng.bytes(len as usize);
                if std::env::var("MODEL_DEBUG").is_ok() {
                    let ino = self.fs().resolve(&p).ok();
                    let st = ino.and_then(|i| self.fs().stat(i).ok());
                    println!("write {p} ino {ino:?} off {off} len {len} (size {:?} blocks {:?})", st.map(|s| s.size), st.map(|s| s.blocks));
                }
                let fsr = self.fs().resolve(&p).and_then(|i| self.fs().write_at(i, off, &data));
                if let Ok(n) = fsr {
                    assert_eq!(n, data.len());
                }
                if std::env::var("MODEL_DEBUG").is_ok() {
                    println!("  -> {fsr:?} seq {}", self.fs().statfs().seq);
                }
                let mr = if self.model.exists(&p) { self.model.clone().write(&p, off, &data) } else { Err(self.model.parent_err(&p).unwrap_or(Error::NotFound)) };
                if self.check("write", &fsr, mr) {
                    self.model.write(&p, off, &data).unwrap();
                }
            }
            45..=50 => {
                let p = self.random_path(true);
                let size = self.size_of(&p);
                let n = match self.rng.below(8) {
                    0 => 0,
                    1 => *self.rng.pick(LENS),
                    2 => size / 2,
                    3 => size + self.rng.below(10_000),
                    4 => self.rng.below(300_000),
                    5 => size.saturating_sub(1),
                    _ => self.rng.below(size + 1),
                };
                if std::env::var("MODEL_DEBUG").is_ok() {
                    println!("truncate {p} to {n} (size {size})");
                }
                let fsr = self.fs().resolve(&p).and_then(|i| self.fs().truncate(i, n));
                let mr = if self.model.exists(&p) { self.model.clone().truncate(&p, n) } else { Err(self.model.parent_err(&p).unwrap_or(Error::NotFound)) };
                if self.check("truncate", &fsr, mr) {
                    self.model.truncate(&p, n).unwrap();
                }
            }
            51..=58 => {
                let p = self.random_path(true);
                if let Some(Node::File(v)) = self.model.m.get(&p).cloned() {
                    let off = self.rng.below(v.len() as u64 + 100);
                    let len = *self.rng.pick(LENS) as usize + self.rng.below(100) as usize;
                    let mut buf = vec![0xAAu8; len];
                    let i = self.fs().resolve(&p).unwrap();
                    let n = self.fs().read_at(i, off, &mut buf).unwrap();
                    let exp = &v[(off as usize).min(v.len())..(off as usize + len).min(v.len())];
                    assert_eq!(n, exp.len(), "read length {p}@{off}");
                    assert!(buf[..n] == *exp, "read data {p}@{off}+{len}");
                }
            }
            59..=64 => {
                let p = self.random_path(true);
                let fsr = self.fs().resolve_parent(&p).and_then(|(d, n)| self.fs().unlink(d, n));
                let mr = self.model.clone().unlink(&p);
                if let Err(Error::NoSpace) = fsr {
                    panic!("unlink returned NoSpace");
                }
                if self.check("unlink", &fsr, mr) {
                    self.orphan(&p);
                    self.model.unlink(&p).unwrap();
                }
            }
            65..=67 => {
                let p = self.random_path(true);
                let fsr = self.fs().resolve_parent(&p).and_then(|(d, n)| self.fs().rmdir(d, n));
                let mr = self.model.clone().rmdir(&p);
                if self.check("rmdir", &fsr, mr) {
                    self.model.rmdir(&p).unwrap();
                }
            }
            68..=75 => {
                let a = self.random_path(true);
                let b = if self.rng.chance(1, 2) { self.random_path(true) } else { self.random_path(false) };
                if std::env::var("MODEL_DEBUG").is_ok() {
                    println!("rename {a} -> {b}");
                }
                let fsr = self.fs().rename_path(&a, &b);
                let mr = self.model.clone().rename(&a, &b);
                if self.check("rename", &fsr, mr) {
                    if a != b {
                        self.orphan(&b);
                        for h in &mut self.handles {
                            if let Some(hp) = &h.path {
                                if *hp == a {
                                    h.path = Some(b.clone());
                                } else if let Some(rest) = hp.strip_prefix(&format!("{a}/")) {
                                    h.path = Some(format!("{b}/{rest}"));
                                }
                            }
                        }
                    }
                    self.model.rename(&a, &b).unwrap();
                }
            }
            76..=78 => {
                let dirs = self.model.dirs();
                let d = self.rng.pick(&dirs).clone();
                let ino = self.fs().resolve(&d).unwrap();
                let mut got: Vec<String> = self.fs().read_dir(ino).unwrap().iter().map(|e| join(&d, e.name())).collect();
                got.sort();
                assert_eq!(got, self.model.children(&d), "readdir {d}");
            }
            79..=81 => {
                if std::env::var("MODEL_DEBUG").is_ok() {
                    println!("sync");
                }
                self.fs().sync().unwrap();
                self.stats.syncs += 1;
                assert_fsck(self.fs(), "after sync");
                self.durable = vec![self.model.clone()];
            }
            82 => {
                self.stats.remounts += 1;
                self.handles.clear();
                let fs = self.fs.take().unwrap();
                let mut fs = remount(fs);
                assert_fsck(&mut fs, "after remount");
                assert_same(&snapshot(&mut fs).unwrap(), &self.model, "after remount");
                self.fs = Some(fs);
                self.durable = vec![self.model.clone()];
            }
            83 => {
                self.stats.crashes += 1;
                self.handles.clear();
                let fs = self.fs.take().unwrap();
                let mut fs = crash_remount(fs);
                assert_fsck(&mut fs, "after crash");
                let got = snapshot(&mut fs).unwrap();
                let m = self.durable.iter().find(|m| **m == got).unwrap_or_else(|| {
                    assert_same(&got, &self.durable[0], "after crash");
                    unreachable!()
                });
                self.model = m.clone();
                self.durable = vec![self.model.clone()];
                self.fs = Some(fs);
                return;
            }
            84..=87 => {
                let files = self.model.files();
                if !files.is_empty() && self.handles.len() < 4 {
                    let p = self.rng.pick(&files).clone();
                    let ino = self.fs().resolve(&p).unwrap();
                    self.fs().open(ino).unwrap();
                    self.handles.push(Handle { ino, path: Some(p), orphan: vec![] });
                }
            }
            88..=90 => {
                if !self.handles.is_empty() {
                    let i = self.rng.below(self.handles.len() as u64) as usize;
                    let h = self.handles.remove(i);
                    self.fs().close(h.ino).unwrap();
                }
            }
            _ => {
                if self.handles.is_empty() {
                    return;
                }
                let i = self.rng.below(self.handles.len() as u64) as usize;
                let (ino, path) = (self.handles[i].ino, self.handles[i].path.clone());
                let cur = match &path {
                    Some(p) => match self.model.m.get(p) {
                        Some(Node::File(v)) => v.clone(),
                        _ => panic!("handle path {p} not a file"),
                    },
                    None => self.handles[i].orphan.clone(),
                };
                if self.rng.chance(1, 2) {
                    let (off, len) = self.write_args(cur.len() as u64);
                    let data = self.rng.bytes(len as usize);
                    if std::env::var("MODEL_DEBUG").is_ok() {
                        let st = self.fs().stat(ino).unwrap();
                        println!("handle write ino {ino} off {off} len {len} (size {} blocks {})", st.size, st.blocks);
                    }
                    match self.fs().write_at(ino, off, &data) {
                        Ok(_) => match &path {
                            Some(p) => self.model.write(p, off, &data).unwrap(),
                            None => {
                                let mut m = Model::default();
                                m.m.insert("/x".into(), Node::File(cur));
                                m.write("/x", off, &data).unwrap();
                                let Some(Node::File(v)) = m.m.remove("/x") else { unreachable!() };
                                for h in self.handles.iter_mut().filter(|h| h.ino == ino) {
                                    h.orphan = v.clone();
                                }
                            }
                        },
                        Err(Error::NoSpace) if self.small => self.stats.nospace += 1,
                        Err(e) => panic!("handle write: {e}"),
                    }
                } else {
                    let mut buf = vec![0u8; cur.len() + 10];
                    let n = self.fs().read_at(ino, 0, &mut buf).unwrap();
                    assert!(n == cur.len() && buf[..n] == cur[..], "handle read (orphan: {})", path.is_none());
                }
            }
        }
        if self.fs().statfs().seq != seq_before {
            // An internal commit (space pressure) happened before or inside this operation.
            self.durable = vec![before, self.model.clone()];
        }
    }

    /// The name `p` is going away: handles on it become orphans.
    fn orphan(&mut self, p: &str) {
        if let Some(Node::File(v)) = self.model.m.get(p) {
            for h in &mut self.handles {
                if h.path.as_deref() == Some(p) {
                    h.path = None;
                    h.orphan = v.clone();
                    self.stats.orphans += 1;
                }
            }
        }
    }
}

fn run(seed: u64, steps: usize, vol: u64) -> Stats {
    let small = vol < 16 * MIB;
    let mut r = Run {
        rng: Rng::new(seed),
        fs: Some(new_fs(vol)),
        model: Model::default(),
        durable: vec![Model::default()],
        handles: vec![],
        small,
        stats: Stats::default(),
    };
    let debug = std::env::var("MODEL_DEBUG").is_ok();
    for s in 0..steps {
        r.step();
        if debug {
            let rep = r.fs().fsck().unwrap();
            assert!(rep.is_clean(), "seed {seed} step {s}: {:?}", rep.errors);
            let got = snapshot(r.fs()).unwrap();
            assert_same(&got, &r.model, &format!("seed {seed} step {s}"));
        }
        if s % 64 == 63 {
            let got = snapshot(r.fs()).unwrap();
            assert_same(&got, &r.model, &format!("seed {seed} step {s}"));
        }
    }
    let got = snapshot(r.fs()).unwrap();
    assert_same(&got, &r.model, &format!("seed {seed} end"));
    for h in std::mem::take(&mut r.handles) {
        r.fs().close(h.ino).unwrap();
    }
    r.fs().sync().unwrap();
    assert_fsck(r.fs(), "final");
    if !small {
        // Delete everything: the volume must return to its initial free count.
        let fresh = new_fs(vol).statfs().free_blocks;
        let mut paths: Vec<String> = r.model.m.keys().cloned().collect();
        paths.sort_by_key(|p| std::cmp::Reverse(p.matches('/').count()));
        for p in paths {
            r.fs().remove(&p).unwrap();
        }
        r.fs().sync().unwrap();
        assert_fsck(r.fs(), "emptied");
        assert_eq!(r.fs().statfs().free_blocks, fresh, "seed {seed}: blocks leaked");
    }
    r.stats
}

fn seeds(range: std::ops::Range<u64>, steps: usize, vol: u64) {
    let mut total = Stats::default();
    for seed in range {
        let s = std::panic::catch_unwind(|| run(seed, steps, vol)).unwrap_or_else(|_| panic!("seed {seed} failed"));
        total.ops += s.ops;
        total.nospace += s.nospace;
        total.syncs += s.syncs;
        total.remounts += s.remounts;
        total.crashes += s.crashes;
        total.orphans += s.orphans;
    }
    println!("{total:?}");
}

#[test]
#[ignore]
fn model_debug_seed() {
    let seed = std::env::var("SEED").map(|s| s.parse().unwrap()).unwrap_or(0);
    let vol = std::env::var("VOL").map(|s| s.parse().unwrap()).unwrap_or(64);
    let steps = std::env::var("STEPS").map(|s| s.parse().unwrap()).unwrap_or(500);
    run(seed, steps, vol * MIB);
}

#[test]
fn model_64m() {
    seeds(0..100, 800, 64 * MIB);
}

#[test]
fn model_small_volume_nospace() {
    seeds(1000..1080, 800, 2 * MIB);
}

#[test]
#[ignore]
fn model_soak() {
    seeds(10_000..10_300, 3000, 64 * MIB);
    seeds(20_000..20_100, 3000, 3 * MIB);
}
