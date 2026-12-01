#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::BTreeMap;

use vibe_fs::{BlockDevice, Error, FormatOptions, Fs, Kind, MemDevice, MountOptions, ROOT_INO, Result};

pub const MIB: u64 = 1 << 20;

// ---- deterministic RNG -----------------------------------------------------------------------

pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 { 0 } else { self.next() % n }
    }
    pub fn chance(&mut self, num: u64, den: u64) -> bool {
        self.below(den) < num
    }
    pub fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len() as u64) as usize]
    }
    pub fn bytes(&mut self, n: usize) -> Vec<u8> {
        let tag = self.next() as u8;
        (0..n).map(|i| (i as u8).wrapping_mul(31).wrapping_add(tag) ^ (i >> 9) as u8).collect()
    }
}

// ---- reference model -------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Dir,
    File(Vec<u8>),
}

/// Paths ("/a/b") to nodes; the root "/" is implicit.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    pub m: BTreeMap<String, Node>,
}

pub fn parent_of(p: &str) -> &str {
    match p.rfind('/') {
        Some(0) => "/",
        Some(i) => &p[..i],
        None => "/",
    }
}

pub fn join(dir: &str, name: &str) -> String {
    if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") }
}

impl Model {
    pub fn is_dir(&self, p: &str) -> bool {
        p == "/" || matches!(self.m.get(p), Some(Node::Dir))
    }
    pub fn exists(&self, p: &str) -> bool {
        p == "/" || self.m.contains_key(p)
    }
    /// Error resolving the parent directory of `p`, as vibe-fs reports it.
    pub fn parent_err(&self, p: &str) -> Option<Error> {
        let par = parent_of(p);
        let mut cur = String::from("/");
        for c in par.split('/').filter(|c| !c.is_empty()) {
            cur = join(&cur, c);
            match self.m.get(&cur) {
                None => return Some(Error::NotFound),
                Some(Node::File(_)) => return Some(Error::NotDir),
                Some(Node::Dir) => {}
            }
        }
        None
    }
    pub fn children(&self, dir: &str) -> Vec<String> {
        let pre = if dir == "/" { String::from("/") } else { format!("{dir}/") };
        self.m
            .range(pre.clone()..)
            .take_while(|(k, _)| k.starts_with(&pre))
            .filter(|(k, _)| !k[pre.len()..].contains('/'))
            .map(|(k, _)| k.clone())
            .collect()
    }
    pub fn files(&self) -> Vec<String> {
        self.m.iter().filter(|(_, v)| matches!(v, Node::File(_))).map(|(k, _)| k.clone()).collect()
    }
    pub fn dirs(&self) -> Vec<String> {
        let mut v: Vec<String> = vec!["/".into()];
        v.extend(self.m.iter().filter(|(_, v)| matches!(v, Node::Dir)).map(|(k, _)| k.clone()));
        v
    }

    pub fn create(&mut self, p: &str, kind: Kind) -> Result<()> {
        if let Some(e) = self.parent_err(p) {
            return Err(e);
        }
        if self.exists(p) {
            return Err(Error::Exists);
        }
        self.m.insert(p.into(), if kind == Kind::Dir { Node::Dir } else { Node::File(vec![]) });
        Ok(())
    }

    pub fn write(&mut self, p: &str, off: u64, data: &[u8]) -> Result<()> {
        match self.m.get_mut(p) {
            Some(Node::File(v)) => {
                if data.is_empty() {
                    return Ok(());
                }
                let end = off as usize + data.len();
                if v.len() < end {
                    v.resize(end, 0);
                }
                v[off as usize..end].copy_from_slice(data);
                Ok(())
            }
            Some(Node::Dir) => Err(Error::IsDir),
            None => Err(Error::NotFound),
        }
    }

    pub fn truncate(&mut self, p: &str, size: u64) -> Result<()> {
        match self.m.get_mut(p) {
            Some(Node::File(v)) => {
                v.resize(size as usize, 0);
                Ok(())
            }
            Some(Node::Dir) => Err(Error::IsDir),
            None => Err(Error::NotFound),
        }
    }

    pub fn unlink(&mut self, p: &str) -> Result<()> {
        if let Some(e) = self.parent_err(p) {
            return Err(e);
        }
        match self.m.get(p) {
            Some(Node::File(_)) => {
                self.m.remove(p);
                Ok(())
            }
            Some(Node::Dir) => Err(Error::IsDir),
            None => Err(Error::NotFound),
        }
    }

    pub fn rmdir(&mut self, p: &str) -> Result<()> {
        if let Some(e) = self.parent_err(p) {
            return Err(e);
        }
        match self.m.get(p) {
            Some(Node::Dir) if !self.children(p).is_empty() => Err(Error::NotEmpty),
            Some(Node::Dir) => {
                self.m.remove(p);
                Ok(())
            }
            Some(Node::File(_)) => Err(Error::NotDir),
            None => Err(Error::NotFound),
        }
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        if let Some(e) = self.parent_err(from) {
            return Err(e);
        }
        if let Some(e) = self.parent_err(to) {
            return Err(e);
        }
        let Some(src) = self.m.get(from).cloned() else { return Err(Error::NotFound) };
        if from == to {
            return Ok(());
        }
        let sdir = src == Node::Dir;
        if sdir && (to.starts_with(&format!("{from}/")) || parent_of(to) == from) {
            return Err(Error::Invalid);
        }
        match self.m.get(to) {
            Some(Node::Dir) if !sdir => return Err(Error::IsDir),
            Some(Node::File(_)) if sdir => return Err(Error::NotDir),
            Some(Node::Dir) if !self.children(to).is_empty() => return Err(Error::NotEmpty),
            _ => {}
        }
        self.m.remove(to);
        let pre = format!("{from}/");
        let moved: Vec<String> = self.m.range(pre.clone()..).take_while(|(k, _)| k.starts_with(&pre)).map(|(k, _)| k.clone()).collect();
        let v = self.m.remove(from).unwrap();
        self.m.insert(to.into(), v);
        for k in moved {
            let v = self.m.remove(&k).unwrap();
            self.m.insert(format!("{to}/{}", &k[pre.len()..]), v);
        }
        Ok(())
    }
}

// ---- filesystem <-> model --------------------------------------------------------------------

/// Reads the whole filesystem into a model.
pub fn snapshot<D: BlockDevice>(fs: &mut Fs<D>) -> Result<Model> {
    let mut m = Model::default();
    let mut stack = vec![(ROOT_INO, String::from("/"))];
    while let Some((ino, path)) = stack.pop() {
        let ents = fs.read_dir(ino)?;
        let st = fs.stat(ino)?;
        assert_eq!(st.entries, ents.len() as u64, "entry count of {path}");
        for e in ents {
            let p = join(&path, e.name());
            match e.kind {
                Kind::Dir => {
                    m.m.insert(p.clone(), Node::Dir);
                    stack.push((e.ino, p));
                }
                Kind::File => {
                    let size = fs.stat(e.ino)?.size as usize;
                    let mut v = vec![0u8; size];
                    let mut off = 0;
                    while off < size {
                        let n = fs.read_at(e.ino, off as u64, &mut v[off..])?;
                        assert!(n > 0, "short read of {p}");
                        off += n;
                    }
                    m.m.insert(p, Node::File(v));
                }
            }
        }
    }
    Ok(m)
}

pub fn assert_same(fs_model: &Model, model: &Model, ctx: &str) {
    if fs_model == model {
        return;
    }
    for (k, v) in &model.m {
        match fs_model.m.get(k) {
            None => panic!("{ctx}: {k} missing from fs"),
            Some(x) if x != v => {
                if let (Node::File(a), Node::File(b)) = (x, v) {
                    let first = a.iter().zip(b).position(|(x, y)| x != y);
                    panic!("{ctx}: {k} differs: fs len {} model len {} first diff {first:?}", a.len(), b.len());
                }
                panic!("{ctx}: {k} differs in kind");
            }
            _ => {}
        }
    }
    for k in fs_model.m.keys() {
        if !model.m.contains_key(k) {
            panic!("{ctx}: {k} present in fs but not in model");
        }
    }
}

pub fn assert_fsck<D: BlockDevice>(fs: &mut Fs<D>, ctx: &str) {
    let r = fs.fsck().unwrap_or_else(|e| panic!("{ctx}: fsck failed: {e}"));
    assert!(r.is_clean(), "{ctx}: fsck errors: {:#?}", r.errors);
}

pub fn new_fs(bytes: u64) -> Fs<MemDevice> {
    let dev = MemDevice::new(bytes);
    vibe_fs::format(&dev, &FormatOptions { blocks: None, uuid: 42, time: 1 }).unwrap();
    Fs::mount(dev, MountOptions::default()).unwrap()
}

pub fn remount(fs: Fs<MemDevice>) -> Fs<MemDevice> {
    let dev = fs.unmount().unwrap();
    Fs::mount(dev, MountOptions::default()).unwrap()
}

/// Drops the filesystem without syncing (power loss with every issued write landed).
pub fn crash_remount(fs: Fs<MemDevice>) -> Fs<MemDevice> {
    let dev = fs.into_device();
    Fs::mount(dev, MountOptions::default()).unwrap()
}

// ---- recording device (crash injection) ------------------------------------------------------

#[derive(Clone)]
pub enum Op {
    Write { lba: u64, data: Vec<u8> },
    Flush,
}

/// Applies writes to a live image and logs every write and flush.
pub struct RecDev {
    pub image: RefCell<Vec<u8>>,
    pub log: RefCell<Vec<Op>>,
}

impl RecDev {
    pub fn new(image: Vec<u8>) -> RecDev {
        RecDev { image: RefCell::new(image), log: RefCell::new(Vec::new()) }
    }
    pub fn log_len(&self) -> usize {
        self.log.borrow().len()
    }
}

impl BlockDevice for RecDev {
    fn block_size(&self) -> usize {
        512
    }
    fn num_blocks(&self) -> u64 {
        (self.image.borrow().len() / 512) as u64
    }
    fn read_only(&self) -> bool {
        false
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()> {
        let s = lba as usize * 512;
        let img = self.image.borrow();
        if s + buf.len() > img.len() {
            return Err(Error::Io);
        }
        buf.copy_from_slice(&img[s..s + buf.len()]);
        Ok(())
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<()> {
        let s = lba as usize * 512;
        let mut img = self.image.borrow_mut();
        if s + buf.len() > img.len() {
            return Err(Error::Io);
        }
        img[s..s + buf.len()].copy_from_slice(buf);
        self.log.borrow_mut().push(Op::Write { lba, data: buf.to_vec() });
        Ok(())
    }
    fn flush(&self) -> Result<()> {
        self.log.borrow_mut().push(Op::Flush);
        Ok(())
    }
}

/// The disk after power loss at log position `cut` (ops `0..cut` were issued): everything
/// before the last flush is durable; each later write independently landed fully, not at
/// all, or torn (a random subset of its sectors), in random order.
pub fn crash_image(base: &[u8], log: &[Op], cut: usize, rng: &mut Rng, all_land: bool) -> Vec<u8> {
    let mut img = base.to_vec();
    let last_flush = log[..cut].iter().rposition(|o| matches!(o, Op::Flush)).map_or(0, |i| i + 1);
    let apply = |img: &mut Vec<u8>, lba: u64, data: &[u8]| {
        let s = lba as usize * 512;
        img[s..s + data.len()].copy_from_slice(data);
    };
    for o in &log[..last_flush] {
        if let Op::Write { lba, data } = o {
            apply(&mut img, *lba, data);
        }
    }
    let mut tail: Vec<(u64, &Vec<u8>)> = log[last_flush..cut]
        .iter()
        .filter_map(|o| match o {
            Op::Write { lba, data } => Some((*lba, data)),
            Op::Flush => None,
        })
        .collect();
    if all_land {
        for (lba, d) in tail {
            apply(&mut img, lba, d);
        }
        return img;
    }
    // Random order.
    for i in (1..tail.len()).rev() {
        let j = rng.below(i as u64 + 1) as usize;
        tail.swap(i, j);
    }
    for (lba, d) in tail {
        match rng.below(3) {
            0 => {}
            1 => apply(&mut img, lba, d),
            _ => {
                for s in 0..d.len() / 512 {
                    if rng.chance(1, 2) {
                        apply(&mut img, lba + s as u64, &d[s * 512..(s + 1) * 512]);
                    }
                }
            }
        }
    }
    img
}
