//! Directories and the namespace: names, lookup, create, unlink, rmdir, rename, readdir, and
//! path-based conveniences.
//!
//! A directory's entries are tree items keyed `(dir, hash48(name) << 16 | i)` where `i`
//! disambiguates hash collisions. Lookup is one tree descent; readdir walks the entries in key
//! order, and its cursor is simply "the next key offset", so it stays valid across concurrent
//! inserts and removals (entries present for the whole walk are returned exactly once).

use alloc::vec::Vec;

use crate::fs::{Class, Fs};
use crate::layout::*;
use crate::node::Key;
use crate::{BlockDevice, DirEntry, Error, Ino, Kind, NAME_MAX, ROOT_INO, Result};

/// Checks a single path component.
pub(crate) fn valid_name(name: &str) -> Result<&[u8]> {
    let b = name.as_bytes();
    if b.len() > NAME_MAX {
        return Err(Error::NameTooLong);
    }
    if b.is_empty() || name == "." || name == ".." || b.iter().any(|&c| c == b'/' || c == 0) {
        return Err(Error::InvalidName);
    }
    Ok(b)
}

/// `(entry key, child, kind)`.
type Found = (Key, Ino, u16);

impl<D: BlockDevice> Fs<D> {
    pub(crate) fn dir_inode(&mut self, ino: Ino) -> Result<Inode> {
        let i = self.inode(ino)?;
        if !i.is_dir() {
            return Err(Error::NotDir);
        }
        Ok(i)
    }

    fn find_entry(&mut self, dir: Ino, name: &[u8]) -> Result<Option<Found>> {
        let h = name_hash(name);
        let mut cur = self.seek(&k_dirent(dir, h << 16))?;
        while let Some(p) = cur {
            let r = self.path_with(&p, |k, v| -> Result<Option<Option<Found>>> {
                if k.a != obj(dir, T_DIRENT) || k.b >> 16 != h {
                    return Ok(Some(None));
                }
                let (child, kind, n) = decode_dirent(v)?;
                Ok((n == name).then_some(Some((k, child, kind))))
            })??;
            if let Some(r) = r {
                return Ok(r);
            }
            cur = self.path_next(p)?;
        }
        Ok(None)
    }

    /// Key for a new entry: the lowest unused collision index for this hash.
    fn free_slot(&mut self, dir: Ino, name: &[u8]) -> Result<Key> {
        let h = name_hash(name);
        let mut want = 0u64;
        let mut cur = self.seek(&k_dirent(dir, h << 16))?;
        while let Some(p) = cur {
            let k = self.path_key(&p)?;
            if k.a != obj(dir, T_DIRENT) || k.b >> 16 != h || k.b & 0xffff != want {
                break;
            }
            want += 1;
            cur = self.path_next(p)?;
        }
        if want >= 0xffff {
            return Err(Error::NoSpace);
        }
        Ok(k_dirent(dir, h << 16 | want))
    }

    fn put_dirent(&mut self, k: Key, child: Ino, kind: u16, name: &[u8]) -> Result<()> {
        let mut buf = [0u8; 10 + NAME_MAX];
        let n = encode_dirent(child, kind, name, &mut buf);
        self.tree_put(k, &buf[..n])
    }

    /// The inode named `name` in directory `dir`.
    pub fn lookup(&mut self, dir: Ino, name: &str) -> Result<Ino> {
        let nm = valid_name(name)?;
        self.dir_inode(dir)?;
        self.find_entry(dir, nm)?.map(|f| f.1).ok_or(Error::NotFound)
    }

    /// Resolves a `/`-separated path from the root (`.`, `..` and repeated slashes allowed).
    pub fn resolve(&mut self, path: &str) -> Result<Ino> {
        let mut ino = ROOT_INO;
        for c in path.split('/') {
            match c {
                "" | "." => {}
                ".." => ino = self.dir_inode(ino)?.parent,
                c => ino = self.lookup(ino, c)?,
            }
        }
        Ok(ino)
    }

    /// Splits a path into its parent directory (resolved) and final name.
    pub fn resolve_parent<'p>(&mut self, path: &'p str) -> Result<(Ino, &'p str)> {
        let t = path.trim_end_matches('/');
        let (dir, name) = match t.rfind('/') {
            Some(i) => (&t[..i], &t[i + 1..]),
            None => ("", t),
        };
        valid_name(name)?;
        let d = self.resolve(dir)?;
        self.dir_inode(d)?;
        Ok((d, name))
    }

    /// Creates an empty file or directory `name` in `dir`.
    pub fn create(&mut self, dir: Ino, name: &str, kind: Kind) -> Result<Ino> {
        self.writable()?;
        let nm = valid_name(name)?;
        let mut d = self.dir_inode(dir)?;
        if self.find_entry(dir, nm)?.is_some() {
            return Err(Error::Exists);
        }
        if self.next_ino >= MAX_INO {
            return Err(Error::NoSpace);
        }
        self.ensure_space(self.meta_bound(3, 2), Class::Normal)?;
        let now = self.now();
        self.op(|fs| {
            let key = fs.free_slot(dir, nm)?;
            let ino = fs.next_ino;
            fs.next_ino += 1;
            let (k, mode) = match kind {
                Kind::File => (KIND_FILE, 0o644),
                Kind::Dir => (KIND_DIR, 0o755),
            };
            let i = Inode { kind: k, mode, nlink: 1, parent: dir, crtime: now, mtime: now, ..Inode::default() };
            fs.tree_put(k_inode(ino), &i.encode())?;
            fs.put_dirent(key, ino, k, nm)?;
            d.nentries = d.nentries.saturating_add(1);
            d.mtime = now;
            fs.put_inode(dir, &d)?;
            Ok(ino)
        })
    }

    /// Creates a directory (shorthand for [`Fs::create`] with [`Kind::Dir`]).
    pub fn mkdir(&mut self, dir: Ino, name: &str) -> Result<Ino> {
        self.create(dir, name, Kind::Dir)
    }

    /// Removes file `name` from `dir`. If the file is open ([`Fs::open`]) it becomes an orphan:
    /// still usable by inode number, freed at the last [`Fs::close`] (or at the next mount if
    /// the system goes down first). Never fails for lack of space unless the volume is
    /// completely full of uncommitted data.
    pub fn unlink(&mut self, dir: Ino, name: &str) -> Result<()> {
        self.writable()?;
        let nm = valid_name(name)?;
        let mut d = self.dir_inode(dir)?;
        let (key, child, kind) = self.find_entry(dir, nm)?.ok_or(Error::NotFound)?;
        if kind == KIND_DIR {
            return Err(Error::IsDir);
        }
        let ci = self.inode(child)?;
        self.ensure_space(self.meta_bound(4, 1), Class::Delete)?;
        let now = self.now();
        self.op(|fs| {
            fs.tree_del(&key)?;
            d.nentries = d.nentries.checked_sub(1).ok_or(Error::Corrupt)?;
            d.mtime = now;
            fs.put_inode(dir, &d)?;
            fs.drop_inode(child, ci)
        })
    }

    /// Frees a file whose last name is gone (or turns it into an orphan while open).
    fn drop_inode(&mut self, ino: Ino, mut ci: Inode) -> Result<()> {
        if !self.is_open(ino) && self.space.free() >= self.meta_bound(ci.blocks.saturating_add(3), 0) {
            return self.reclaim(ino, false);
        }
        ci.nlink = 0;
        self.put_inode(ino, &ci)?;
        self.tree_put(k_orphan(ino), &[])?;
        if !self.is_open(ino) {
            self.reclaim(ino, true)?;
        }
        Ok(())
    }

    /// Removes the empty directory `name` from `dir`.
    pub fn rmdir(&mut self, dir: Ino, name: &str) -> Result<()> {
        self.writable()?;
        let nm = valid_name(name)?;
        let mut d = self.dir_inode(dir)?;
        let (key, child, kind) = self.find_entry(dir, nm)?.ok_or(Error::NotFound)?;
        if kind != KIND_DIR {
            return Err(Error::NotDir);
        }
        if self.inode(child)?.nentries > 0 {
            return Err(Error::NotEmpty);
        }
        self.ensure_space(self.meta_bound(3, 0), Class::Delete)?;
        let now = self.now();
        self.op(|fs| {
            fs.tree_del(&key)?;
            d.nentries = d.nentries.checked_sub(1).ok_or(Error::Corrupt)?;
            d.mtime = now;
            fs.put_inode(dir, &d)?;
            fs.tree_del(&k_inode(child))?;
            Ok(())
        })
    }

    /// Renames `sdir/sname` to `ddir/dname`, atomically replacing an existing target (a file
    /// by a file, or an empty directory by a directory). Moving a directory into its own
    /// subtree is `Invalid`.
    pub fn rename(&mut self, sdir: Ino, sname: &str, ddir: Ino, dname: &str) -> Result<()> {
        self.writable()?;
        let sn = valid_name(sname)?;
        let dn = valid_name(dname)?;
        let mut sd = self.dir_inode(sdir)?;
        let mut dd = self.dir_inode(ddir)?;
        let (skey, sino, skind) = self.find_entry(sdir, sn)?.ok_or(Error::NotFound)?;
        if sdir == ddir && sn == dn {
            return Ok(());
        }
        if skind == KIND_DIR {
            let mut x = ddir;
            for _ in 0..1_000_000 {
                if x == sino {
                    return Err(Error::Invalid);
                }
                if x == ROOT_INO {
                    break;
                }
                x = self.dir_inode(x)?.parent;
            }
        }
        let dst = self.find_entry(ddir, dn)?;
        let mut victim = None;
        if let Some((_, dino, dkind)) = dst {
            let di = self.inode(dino)?;
            match (skind == KIND_DIR, dkind == KIND_DIR) {
                (false, true) => return Err(Error::IsDir),
                (true, false) => return Err(Error::NotDir),
                (true, true) if di.nentries > 0 => return Err(Error::NotEmpty),
                _ => {}
            }
            victim = Some((dino, di));
        }
        let mut si = self.inode(sino)?;
        self.ensure_space(self.meta_bound(10, 3), Class::Normal)?;
        let now = self.now();
        self.op(|fs| {
            fs.tree_del(&skey)?;
            match dst {
                Some((dkey, _, _)) => fs.put_dirent(dkey, sino, skind, dn)?,
                None => {
                    let k = fs.free_slot(ddir, dn)?;
                    fs.put_dirent(k, sino, skind, dn)?;
                }
            }
            if sdir == ddir {
                sd.nentries = sd.nentries.checked_sub(dst.is_some() as u64).ok_or(Error::Corrupt)?;
                sd.mtime = now;
                fs.put_inode(sdir, &sd)?;
            } else {
                sd.nentries = sd.nentries.checked_sub(1).ok_or(Error::Corrupt)?;
                sd.mtime = now;
                fs.put_inode(sdir, &sd)?;
                dd.nentries = dd.nentries.saturating_add(dst.is_none() as u64);
                dd.mtime = now;
                fs.put_inode(ddir, &dd)?;
            }
            if si.parent != ddir {
                si.parent = ddir;
                fs.put_inode(sino, &si)?;
            }
            match victim {
                Some((dino, di)) if di.is_dir() => {
                    fs.tree_del(&k_inode(dino))?;
                }
                Some((dino, di)) => fs.drop_inode(dino, di)?,
                None => {}
            }
            Ok(())
        })
    }

    /// The first entry of `dir` at or after `cursor` (start with 0), and the cursor of the
    /// following one. Order is by name hash. The cursor stays valid while the directory
    /// changes: entries that exist for the whole walk are returned exactly once; entries
    /// added or removed meanwhile may or may not appear.
    pub fn readdir(&mut self, dir: Ino, cursor: u64) -> Result<Option<(DirEntry, u64)>> {
        self.dir_inode(dir)?;
        let Some(p) = self.seek(&k_dirent(dir, cursor))? else { return Ok(None) };
        self.path_with(&p, |k, v| {
            if k.a != obj(dir, T_DIRENT) {
                return Ok(None);
            }
            let (child, kind, name) = decode_dirent(v)?;
            if core::str::from_utf8(name).is_err() || name_hash(name) != k.b >> 16 {
                return Err(Error::Corrupt);
            }
            let kind = if kind == KIND_DIR { Kind::Dir } else { Kind::File };
            Ok(Some((DirEntry::new(child, kind, name), k.b.checked_add(1).ok_or(Error::Corrupt)?)))
        })?
    }

    /// All entries of `dir`.
    pub fn read_dir(&mut self, dir: Ino) -> Result<Vec<DirEntry>> {
        let mut v = Vec::new();
        let mut c = 0;
        while let Some((e, next)) = self.readdir(dir, c)? {
            v.push(e);
            c = next;
        }
        Ok(v)
    }

    // ---- path conveniences (tools, image building) -----------------------------------------

    /// Creates a directory and any missing parents; returns its inode.
    pub fn mkdir_all(&mut self, path: &str) -> Result<Ino> {
        let mut ino = ROOT_INO;
        for c in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
            ino = match self.lookup(ino, c) {
                Ok(i) => {
                    self.dir_inode(i)?;
                    i
                }
                Err(Error::NotFound) => self.mkdir(ino, c)?,
                Err(e) => return Err(e),
            };
        }
        Ok(ino)
    }

    /// Creates or replaces the file at `path` with `data` (parents must exist).
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<Ino> {
        let (dir, name) = self.resolve_parent(path)?;
        let ino = match self.lookup(dir, name) {
            Ok(i) => {
                if self.inode(i)?.is_dir() {
                    return Err(Error::IsDir);
                }
                self.truncate(i, 0)?;
                i
            }
            Err(Error::NotFound) => self.create(dir, name, Kind::File)?,
            Err(e) => return Err(e),
        };
        let mut off = 0;
        while off < data.len() {
            off += self.write_at(ino, off as u64, &data[off..])?;
        }
        Ok(ino)
    }

    /// The whole contents of the file at `path`.
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>> {
        let ino = self.resolve(path)?;
        let size = self.stat(ino)?.size;
        if size > usize::MAX as u64 / 2 {
            return Err(Error::FileTooLarge);
        }
        let mut v = alloc::vec![0u8; size as usize];
        let mut off = 0;
        while off < v.len() {
            let n = self.read_at(ino, off as u64, &mut v[off..])?;
            if n == 0 {
                break;
            }
            off += n;
        }
        Ok(v)
    }

    /// Removes the file or empty directory at `path`.
    pub fn remove(&mut self, path: &str) -> Result<()> {
        let (dir, name) = self.resolve_parent(path)?;
        let ino = self.lookup(dir, name)?;
        if self.inode(ino)?.is_dir() { self.rmdir(dir, name) } else { self.unlink(dir, name) }
    }

    /// Renames by path.
    pub fn rename_path(&mut self, from: &str, to: &str) -> Result<()> {
        let (sd, sn) = self.resolve_parent(from)?;
        let (dd, dn) = self.resolve_parent(to)?;
        self.rename(sd, sn, dd, dn)
    }
}
