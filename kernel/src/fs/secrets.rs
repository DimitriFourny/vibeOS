//! The protected secret store: records in [`vfs::SECRETS_DIR`] at the root of the data volume.
//!
//! Path-taking calls never reach it ([`super::UserPath`] refuses every path into it, and
//! listings of the volume's root leave it out); these functions are the only way in, behind
//! the `SECRET_*` syscalls, which require a resource handle with `rights::SECRETS`. Records
//! are opaque bytes (the agent's format lives in `vibe_agent::keystore`).
//!
//! A write goes to a temporary file in the store, is renamed over the record and committed
//! before the call returns, so a power cut leaves the old record or the new one. One lock
//! serialises every operation (they are rare). Kernel copies of record bytes are erased
//! ([`SecretBuf`]); the volume's block cache is not (kernel memory, never mapped to users).

use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;

use vibe_abi::{fs as vfs, limits};
use vibe_crypto::zeroize::Zeroize;

use super::{FileSystem, Node, OpenNode};
use crate::info;
use crate::object::{Error, KResult};
use crate::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());

/// Record bytes in kernel memory, erased (the whole allocation) when dropped.
pub struct SecretBuf(Vec<u8>);

impl SecretBuf {
    /// `len` zero bytes (allocated once: nothing is reallocated, so no copy stays behind).
    pub fn zeroed(len: usize) -> SecretBuf {
        SecretBuf(alloc::vec![0u8; len])
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        &mut self.0
    }

    fn truncate(&mut self, n: usize) {
        self.0[n..].zeroize();
        self.0.truncate(n);
    }
}

impl Drop for SecretBuf {
    fn drop(&mut self) {
        let cap = self.0.capacity();
        self.0.resize(cap, 0);
        self.0.as_mut_slice().zeroize();
    }
}

fn check_name(name: &str) -> KResult<()> {
    if vfs::valid_secret_name(name.as_bytes()) {
        Ok(())
    } else {
        Err(Error::INVALID)
    }
}

/// The store directory of `fs`, created when `create` (`NOT_FOUND` otherwise).
fn store(fs: &dyn FileSystem, create: bool) -> KResult<Arc<dyn Node>> {
    let root = fs.root();
    let dir = match root.lookup(vfs::SECRETS_DIR) {
        Ok(d) => d,
        Err(Error::NOT_FOUND) if create => {
            if fs.read_only() {
                return Err(Error::READ_ONLY);
            }
            fs.create(&*root, vfs::SECRETS_DIR, vfs::KIND_DIR, false)?
        }
        Err(e) => return Err(e),
    };
    if dir.kind() != vfs::KIND_DIR {
        return Err(Error::NOT_DIR);
    }
    Ok(dir)
}

/// The record `name` of the store on `fs`.
pub fn read(fs: &dyn FileSystem, name: &str) -> KResult<SecretBuf> {
    check_name(name)?;
    let _g = LOCK.lock();
    let node = OpenNode::from_registered(fs.walk_open(&[vfs::SECRETS_DIR, name])?);
    if node.kind() != vfs::KIND_FILE {
        return Err(Error::NOT_FOUND);
    }
    let size = node.size() as usize;
    if size > limits::SECRET_MAX {
        return Err(Error::IO);
    }
    let mut buf = SecretBuf::zeroed(size);
    let mut done = 0;
    while done < size {
        let n = node.read_at(done as u64, &mut buf.as_mut_slice()[done..])?;
        if n == 0 {
            break;
        }
        done += n;
    }
    buf.truncate(done);
    Ok(buf)
}

/// Creates or replaces the record `name` with `data` and commits the volume.
pub fn write(fs: &dyn FileSystem, name: &str, data: &[u8]) -> KResult<()> {
    check_name(name)?;
    if data.is_empty() || data.len() > limits::SECRET_MAX {
        return Err(Error::INVALID);
    }
    let _g = LOCK.lock();
    if fs.read_only() {
        return Err(Error::READ_ONLY);
    }
    let dir = store(fs, true)?;
    // `name` never starts with '.', so the temporary file cannot collide with a record.
    let tmp = format!(".tmp-{name}");
    let _ = fs.unlink(&*dir, &tmp);
    let node = OpenNode::from_registered(fs.create(&*dir, &tmp, vfs::KIND_FILE, true)?);
    let written = (|| {
        let mut done = 0;
        while done < data.len() {
            let n = node.write_at(done as u64, &data[done..])?;
            if n == 0 {
                return Err(Error::IO);
            }
            done += n;
        }
        Ok(())
    })();
    drop(node);
    if let Err(e) = written.and_then(|()| fs.rename(&*dir, &tmp, &*dir, name)) {
        let _ = fs.unlink(&*dir, &tmp);
        return Err(e);
    }
    fs.sync()
}

/// Removes the record `name` and commits the volume.
pub fn remove(fs: &dyn FileSystem, name: &str) -> KResult<()> {
    check_name(name)?;
    let _g = LOCK.lock();
    if fs.read_only() {
        return Err(Error::READ_ONLY);
    }
    let dir = store(fs, false)?;
    // A write that a crash cut between creating the temporary file and renaming it leaves
    // the record's bytes there: they go with the record.
    let tmp_gone = fs.unlink(&*dir, &format!(".tmp-{name}")).is_ok();
    match fs.unlink(&*dir, name) {
        Err(Error::NOT_FOUND) if tmp_gone => {}
        r => r?,
    }
    fs.sync()
}

/// A line for the console about a change (never the contents; `name` is validated ASCII).
pub fn note(what: &str, name: &str, pid: u64) {
    info!("fs: secret '{}' {} by pid {}", name, what, pid);
}
