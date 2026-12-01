//! Host-side helpers (feature `std`): a file-backed block device, copying host directory
//! trees in and out, and the `vibefs` command-line tool. The build system uses
//! [`create_image`] + [`import_dir`] to produce pre-populated disk images.

use std::boxed::Box;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::string::{String, ToString};
use std::sync::Mutex;
use std::vec::Vec;
use std::{format, print, println, vec};

use crate::{BlockDevice, Error, FormatOptions, Fs, Ino, Kind, MountOptions, ROOT_INO, Result};

/// A disk image file as a block device (512-byte sectors).
pub struct FileDevice {
    file: Mutex<File>,
    sectors: u64,
    ro: bool,
}

impl FileDevice {
    /// Opens an existing image.
    pub fn open(path: &Path, read_only: bool) -> std::io::Result<FileDevice> {
        let file = std::fs::OpenOptions::new().read(true).write(!read_only).open(path)?;
        let len = file.metadata()?.len();
        Ok(FileDevice { file: Mutex::new(file), sectors: len / 512, ro: read_only })
    }

    /// Creates (or truncates) an image of `bytes` bytes (sparse on the host).
    pub fn create(path: &Path, bytes: u64) -> std::io::Result<FileDevice> {
        let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
        file.set_len(bytes / 512 * 512)?;
        Ok(FileDevice { file: Mutex::new(file), sectors: bytes / 512, ro: false })
    }
}

impl BlockDevice for FileDevice {
    fn block_size(&self) -> usize {
        512
    }
    fn num_blocks(&self) -> u64 {
        self.sectors
    }
    fn read_only(&self) -> bool {
        self.ro
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()> {
        let mut f = self.file.lock().map_err(|_| Error::Io)?;
        f.seek(SeekFrom::Start(lba * 512)).map_err(|_| Error::Io)?;
        f.read_exact(buf).map_err(|_| Error::Io)
    }
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<()> {
        if self.ro {
            return Err(Error::ReadOnly);
        }
        let mut f = self.file.lock().map_err(|_| Error::Io)?;
        f.seek(SeekFrom::Start(lba * 512)).map_err(|_| Error::Io)?;
        f.write_all(buf).map_err(|_| Error::Io)
    }
    fn flush(&self) -> Result<()> {
        let f = self.file.lock().map_err(|_| Error::Io)?;
        f.sync_data().map_err(|_| Error::Io)
    }
}

fn wall_clock_ns() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64)
}

/// Mount options for host tools: wall-clock timestamps, 16 MiB cache.
pub fn host_mount_options(read_only: bool) -> MountOptions {
    MountOptions { read_only, cache_bytes: 16 << 20, clock: Some(Box::new(wall_clock_ns)) }
}

/// Creates a formatted image file of `bytes` bytes and mounts it.
pub fn create_image(path: &Path, bytes: u64) -> std::result::Result<Fs<FileDevice>, String> {
    let dev = FileDevice::create(path, bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    let uuid = wall_clock_ns() ^ (std::process::id() as u64).rotate_left(32);
    crate::format(&dev, &FormatOptions { blocks: None, uuid, time: wall_clock_ns() }).map_err(|e| format!("mkfs: {e}"))?;
    Fs::mount(dev, host_mount_options(false)).map_err(|e| format!("mount: {e}"))
}

/// Opens and mounts an image file.
pub fn open_image(path: &Path, read_only: bool) -> std::result::Result<Fs<FileDevice>, String> {
    let dev = FileDevice::open(path, read_only).map_err(|e| format!("{}: {e}", path.display()))?;
    Fs::mount(dev, host_mount_options(read_only)).map_err(|e| format!("mount: {e}"))
}

/// Copies a host file into `fs` at `dest` (created or replaced; parent must exist).
pub fn import_file<D: BlockDevice>(fs: &mut Fs<D>, host: &Path, dest: &str) -> std::result::Result<Ino, String> {
    let mut f = File::open(host).map_err(|e| format!("{}: {e}", host.display()))?;
    let (dir, name) = fs.resolve_parent(dest).map_err(|e| format!("{dest}: {e}"))?;
    let ino = match fs.lookup(dir, name) {
        Ok(i) => {
            fs.truncate(i, 0).map_err(|e| format!("{dest}: {e}"))?;
            i
        }
        Err(Error::NotFound) => fs.create(dir, name, Kind::File).map_err(|e| format!("{dest}: {e}"))?,
        Err(e) => return Err(format!("{dest}: {e}")),
    };
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(|e| format!("{}: {e}", host.display()))?;
        if n == 0 {
            break;
        }
        fs.write_at(ino, off, &buf[..n]).map_err(|e| format!("{dest}: {e}"))?;
        off += n as u64;
    }
    Ok(ino)
}

/// Recursively copies host directory `host` into `fs` directory `dest` (created as needed).
/// Entries are added in sorted order so images are reproducible.
pub fn import_dir<D: BlockDevice>(fs: &mut Fs<D>, host: &Path, dest: &str) -> std::result::Result<(), String> {
    fs.mkdir_all(dest).map_err(|e| format!("{dest}: {e}"))?;
    let mut ents: Vec<_> = std::fs::read_dir(host)
        .map_err(|e| format!("{}: {e}", host.display()))?
        .filter_map(|e| e.ok())
        .collect();
    ents.sort_by_key(|e| e.file_name());
    for e in ents {
        let name = e.file_name().to_string_lossy().into_owned();
        let d = format!("{}/{}", dest.trim_end_matches('/'), name);
        let ty = e.file_type().map_err(|x| format!("{}: {x}", e.path().display()))?;
        if ty.is_dir() {
            import_dir(fs, &e.path(), &d)?;
        } else if ty.is_file() {
            import_file(fs, &e.path(), &d)?;
        }
    }
    Ok(())
}

/// Copies file `src` out of `fs` into host file `host`.
pub fn export_file<D: BlockDevice>(fs: &mut Fs<D>, src: &str, host: &Path) -> std::result::Result<(), String> {
    let ino = fs.resolve(src).map_err(|e| format!("{src}: {e}"))?;
    let mut out = File::create(host).map_err(|e| format!("{}: {e}", host.display()))?;
    let mut buf = vec![0u8; 1 << 20];
    let mut off = 0u64;
    loop {
        let n = fs.read_at(ino, off, &mut buf).map_err(|e| format!("{src}: {e}"))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", host.display()))?;
        off += n as u64;
    }
    Ok(())
}

/// Parses sizes like `64M`, `1G`, `4096`, `512K`.
pub fn parse_size(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mul) = match s.as_bytes().last()? {
        b'K' | b'k' => (&s[..s.len() - 1], 1u64 << 10),
        b'M' | b'm' => (&s[..s.len() - 1], 1 << 20),
        b'G' | b'g' => (&s[..s.len() - 1], 1 << 30),
        b'T' | b't' => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    num.parse::<u64>().ok()?.checked_mul(mul)
}

fn kind_char(k: Kind) -> char {
    match k {
        Kind::Dir => 'd',
        Kind::File => '-',
    }
}

fn tree<D: BlockDevice>(fs: &mut Fs<D>, dir: Ino, prefix: &str) -> Result<()> {
    let mut ents = fs.read_dir(dir)?;
    ents.sort_by(|a, b| a.name().cmp(b.name()));
    let n = ents.len();
    for (i, e) in ents.into_iter().enumerate() {
        let last = i + 1 == n;
        let st = fs.stat(e.ino)?;
        let extra = if st.kind == Kind::File { format!("  ({} bytes)", st.size) } else { String::new() };
        println!("{prefix}{}{}{extra}", if last { "`-- " } else { "|-- " }, e.name());
        if e.kind == Kind::Dir {
            tree(fs, e.ino, &format!("{prefix}{}", if last { "    " } else { "|   " }))?;
        }
    }
    Ok(())
}

const USAGE: &str = "usage:
  vibefs mkfs <image> [--size N]        create a formatted image (default 64M; K/M/G/T suffixes)
  vibefs ls <image> [path]              list a directory
  vibefs tree <image> [path]            show the tree
  vibefs cat <image> <path>             print a file
  vibefs put <image> <host-file> <path> copy a host file in
  vibefs import <image> <host-dir> <path> copy a host directory tree in
  vibefs get <image> <path> <host-file> copy a file out
  vibefs mkdir <image> <path>           create a directory (and parents)
  vibefs rm <image> <path>              remove a file or empty directory
  vibefs mv <image> <from> <to>         rename
  vibefs stat <image> <path>            show attributes
  vibefs df <image>                     show usage
  vibefs fsck <image>                   full consistency check";

/// Runs the `vibefs` tool with `args` (without the program name). Returns the exit code.
pub fn cli(args: &[String]) -> i32 {
    match cli_inner(args) {
        Ok(code) => code,
        Err(e) => {
            std::eprintln!("vibefs: {e}");
            1
        }
    }
}

fn cli_inner(args: &[String]) -> std::result::Result<i32, String> {
    let a: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let need = |n: usize| if a.len() < n { Err(USAGE.to_string()) } else { Ok(()) };
    need(2)?;
    let img = Path::new(a[1]);
    let fse = |p: &str, e: Error| format!("{p}: {e}");
    match a[0] {
        "mkfs" => {
            let mut size = 64 << 20;
            if a.len() >= 4 && a[2] == "--size" {
                size = parse_size(a[3]).ok_or("bad --size")?;
            }
            let fs = create_image(img, size)?;
            let st = fs.statfs();
            fs.unmount().map_err(|e| format!("sync: {e}"))?;
            println!("{}: {} blocks of 4 KiB, {} free", img.display(), st.total_blocks, st.free_blocks);
        }
        "ls" | "tree" => {
            let mut fs = open_image(img, true)?;
            let p = a.get(2).copied().unwrap_or("/");
            let ino = fs.resolve(p).map_err(|e| fse(p, e))?;
            if a[0] == "tree" {
                println!("{p}");
                tree(&mut fs, ino, "").map_err(|e| fse(p, e))?;
            } else {
                let mut ents = fs.read_dir(ino).map_err(|e| fse(p, e))?;
                ents.sort_by(|x, y| x.name().cmp(y.name()));
                for e in ents {
                    let st = fs.stat(e.ino).map_err(|x| fse(e.name(), x))?;
                    println!("{} {:>12} {}", kind_char(st.kind), st.size, e.name());
                }
            }
        }
        "cat" => {
            need(3)?;
            let mut fs = open_image(img, true)?;
            let data = fs.read_file(a[2]).map_err(|e| fse(a[2], e))?;
            std::io::stdout().write_all(&data).map_err(|e| e.to_string())?;
        }
        "put" | "import" => {
            need(4)?;
            let mut fs = open_image(img, false)?;
            if a[0] == "put" {
                import_file(&mut fs, Path::new(a[2]), a[3])?;
            } else {
                import_dir(&mut fs, Path::new(a[2]), a[3])?;
            }
            fs.unmount().map_err(|e| format!("sync: {e}"))?;
        }
        "get" => {
            need(4)?;
            let mut fs = open_image(img, true)?;
            export_file(&mut fs, a[2], Path::new(a[3]))?;
        }
        "mkdir" => {
            need(3)?;
            let mut fs = open_image(img, false)?;
            fs.mkdir_all(a[2]).map_err(|e| fse(a[2], e))?;
            fs.unmount().map_err(|e| format!("sync: {e}"))?;
        }
        "rm" => {
            need(3)?;
            let mut fs = open_image(img, false)?;
            fs.remove(a[2]).map_err(|e| fse(a[2], e))?;
            fs.unmount().map_err(|e| format!("sync: {e}"))?;
        }
        "mv" => {
            need(4)?;
            let mut fs = open_image(img, false)?;
            fs.rename_path(a[2], a[3]).map_err(|e| fse(a[2], e))?;
            fs.unmount().map_err(|e| format!("sync: {e}"))?;
        }
        "stat" => {
            need(3)?;
            let mut fs = open_image(img, true)?;
            let ino = fs.resolve(a[2]).map_err(|e| fse(a[2], e))?;
            let s = fs.stat(ino).map_err(|e| fse(a[2], e))?;
            println!("ino {}  {:?}  size {}  blocks {}  mode {:o}", s.ino, s.kind, s.size, s.blocks, s.mode);
            println!("crtime {}  mtime {}  parent {}  entries {}", s.crtime, s.mtime, s.parent, s.entries);
        }
        "df" => {
            let fs = open_image(img, true)?;
            let s = fs.statfs();
            let mib = |b: u64| b as f64 * 4096.0 / (1 << 20) as f64;
            println!(
                "total {:.1} MiB  used {:.1} MiB  free {:.1} MiB  available {:.1} MiB  (seq {})",
                mib(s.total_blocks),
                mib(s.total_blocks - s.free_blocks),
                mib(s.free_blocks),
                mib(s.avail_blocks),
                s.seq
            );
        }
        "fsck" => {
            let mut fs = open_image(img, true)?;
            let r = fs.fsck().map_err(|e| format!("fsck: {e}"))?;
            for e in &r.errors {
                println!("error: {e}");
            }
            print!(
                "{}: {} files, {} dirs, {} orphans, {} nodes (height {}), {} data blocks, {}/{} blocks used: ",
                img.display(),
                r.files,
                r.dirs,
                r.orphans,
                r.nodes,
                r.height,
                r.data_blocks,
                r.used_blocks,
                r.total_blocks
            );
            println!("{}", if r.is_clean() { "clean" } else { "ERRORS" });
            return Ok(if r.is_clean() { 0 } else { 2 });
        }
        _ => return Err(USAGE.to_string()),
    }
    let _ = ROOT_INO;
    Ok(0)
}
