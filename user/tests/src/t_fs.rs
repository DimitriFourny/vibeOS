//! Filesystem (system image).

use alloc::vec::Vec;

use vibe_rt::abi::{DirEntry, err as E, fs as vfs, sys as nr};
use vibe_rt::fs::{self, File, SeekFrom};
use vibe_rt::vmo;
use vibe_rt::{AsHandle, Error, sys};

use crate::{Test, check, check_eq, err, raw};

pub static TESTS: &[Test] = &[
    Test {
        name: "fs::open_read_seek",
        f: open_read_seek,
    },
    Test {
        name: "fs::readdir",
        f: readdir,
    },
    Test {
        name: "fs::errors",
        f: errors,
    },
    Test {
        name: "fs::zero_copy_vmo",
        f: zero_copy,
    },
    Test {
        name: "fs::hostile",
        f: hostile,
    },
];

fn open_read_seek() {
    let f = File::open("/bin/tests").unwrap();
    let st = f.stat().unwrap();
    check_eq!(st.kind, vfs::KIND_FILE);
    check!(st.size > 4096);
    let mut hdr = [0u8; 4];
    check_eq!(f.read(&mut hdr).unwrap(), 4);
    check_eq!(&hdr, b"\x7fELF");
    check_eq!(f.seek(SeekFrom::Current(0)).unwrap(), 4);
    check_eq!(f.seek(SeekFrom::End(-4)).unwrap(), st.size - 4);
    let mut tail = [0u8; 16];
    check_eq!(f.read(&mut tail).unwrap(), 4);
    check_eq!(f.read(&mut tail).unwrap(), 0);
    check_eq!(f.seek(SeekFrom::Start(1 << 40)).unwrap(), 1 << 40);
    check_eq!(f.read(&mut tail).unwrap(), 0);
    let h = f.as_handle().raw();
    check_eq!(sys::file_seek(h, -1, vfs::SEEK_SET), Err(Error::INVALID));
    check_eq!(sys::file_seek(h, 0, 7), Err(Error::INVALID));
    check_eq!(f.seek(SeekFrom::End(i64::MIN)), Err(Error::INVALID));
    // Whole-file read matches the size; `..` and `.` resolve.
    let all = fs::read("/bin/../bin/./tests").unwrap();
    check_eq!(all.len() as u64, st.size);
    check_eq!(&all[..4], b"\x7fELF");
    let font = fs::read("/fonts/Lato-Regular.ttf").unwrap();
    check!(font.len() > 50_000);
    check!(fs::stat("//bin///init").is_ok());
}

fn readdir() {
    let root: Vec<_> = fs::read_dir("/").unwrap().map(|e| e.unwrap()).collect();
    check!(root.iter().any(|e| e.name == "bin" && e.is_dir()));
    check!(root.iter().any(|e| e.name == "fonts" && e.is_dir()));
    let bin: Vec<_> = fs::read_dir("/bin").unwrap().map(|e| e.unwrap()).collect();
    for p in ["init", "tests"] {
        check!(
            bin.iter().any(|e| e.name == p && !e.is_dir() && e.size > 0),
            "/bin/{} missing",
            p
        );
    }
    // Sorted listing.
    check!(bin.windows(2).all(|w| w[0].name < w[1].name));
    // readdir on a file, read on a dir.
    let f = File::open("/bin/init").unwrap();
    let mut ents = [DirEntry::empty(); 4];
    check_eq!(
        sys::file_readdir(f.as_handle().raw(), &mut ents),
        Err(Error::NOT_DIR)
    );
    let d = File::open("/bin").unwrap();
    check_eq!(d.read(&mut [0u8; 8]), Err(Error::IS_DIR));
    check_eq!(d.vmo().err(), Some(Error::IS_DIR));
    check_eq!(d.stat().unwrap().kind, vfs::KIND_DIR);
}

fn errors() {
    check_eq!(File::open("/nope").err(), Some(Error::NOT_FOUND));
    check_eq!(File::open("/bin/init/x").err(), Some(Error::NOT_DIR));
    // The kernel takes absolute paths only; vibe_rt resolves relative ones against the
    // working directory (`/data` or `/` here, so `..` reaches `/`).
    check_eq!(
        sys::fs_open("bin/init", vfs::READ).err(),
        Some(Error::INVALID)
    );
    check!(File::open("../bin/init").is_ok());
    check_eq!(File::open("").err(), Some(Error::INVALID));
    let long = alloc::string::String::from("/") + &"x".repeat(400);
    check_eq!(File::open(&long).err(), Some(Error::NAME_TOO_LONG));
    let comp = alloc::string::String::from("/") + &"y".repeat(256);
    check_eq!(File::open(&comp).err(), Some(Error::NAME_TOO_LONG));
    // Read-only filesystem.
    check_eq!(
        sys::fs_open("/bin/init", vfs::READ | vfs::WRITE),
        Err(Error::READ_ONLY)
    );
    check_eq!(sys::fs_open("/bin/init", 0x100), Err(Error::INVALID));
    let f = File::open("/bin/init").unwrap();
    check_eq!(f.write(b"x"), Err(Error::ACCESS));
}

fn zero_copy() {
    let f = File::open("/fonts/Lato-Regular.ttf").unwrap();
    let size = f.stat().unwrap().size as usize;
    let v = f.vmo().unwrap();
    let vi = v.info().unwrap();
    check_eq!(vi.kind, 2);
    check!(vi.size as usize >= size);
    // Two opens share one VMO object (same pages for every mapper).
    let v2 = File::open("/fonts/Lato-Regular.ttf")
        .unwrap()
        .vmo()
        .unwrap();
    check_eq!(
        v2.as_handle().info().unwrap().koid,
        v.as_handle().info().unwrap().koid
    );
    let m = v.map(0, size, vmo::READ).unwrap();
    let data = fs::read("/fonts/Lato-Regular.ttf").unwrap();
    // SAFETY: read-only mapping of immutable file data.
    let mapped = unsafe { core::slice::from_raw_parts(m.as_ptr(), size) };
    check!(mapped == &data[..]);
    // File VMOs are never writable, but may be executable (program text).
    check_eq!(
        v.map(0, 4096, vmo::READ | vmo::WRITE).err(),
        Some(Error::ACCESS)
    );
    check!(v.map(0, 4096, vmo::READ | vmo::EXEC).is_ok());
    check_eq!(m.protect(vmo::READ | vmo::WRITE).err(), Some(Error::ACCESS));
    // Mapping a font costs no RAM.
    let before = crate::free_ram();
    let m2 = v.map(0, size, vmo::READ).unwrap();
    // SAFETY: as above.
    let s: u32 = unsafe { core::slice::from_raw_parts(m2.as_ptr(), size) }
        .iter()
        .map(|&b| b as u32)
        .sum();
    check!(s > 0);
    check!(crate::free_ram() + 8192 >= before);
}

fn hostile() {
    for p in [0u64, 1, 0xffff_0000_0000_0000, 0x7000_0000_0000, u64::MAX] {
        check_eq!(raw(nr::FS_OPEN, [p, 8, 1, 0, 0, 0]), err(E::FAULT));
    }
    let f = File::open("/bin/init").unwrap();
    let h = f.as_handle().raw() as u64;
    let d = File::open("/bin").unwrap();
    let dh = d.as_handle().raw() as u64;
    for p in [0u64, 0xffff_0000_0000_0000, 0x7000_0000_0000] {
        check_eq!(raw(nr::FILE_READ, [h, p, 64, 0, 0, 0]), err(E::FAULT));
        check_eq!(raw(nr::FILE_READDIR, [dh, p, 4, 0, 0, 0]), err(E::FAULT));
    }
    check_eq!(
        raw(nr::FILE_READ, [h, 0x1000_0000, u64::MAX, 0, 0, 0]),
        err(E::FAULT)
    );
    // Reading into our own read-only text must fail, not corrupt it.
    let text = (hostile as *const () as usize) & !4095;
    check_eq!(
        raw(nr::FILE_READ, [h, text as u64, 64, 0, 0, 0]),
        err(E::FAULT)
    );
    check_eq!(raw(nr::FILE_SEEK, [h, 0, 99, 0, 0, 0]), err(E::INVALID));
    // File ops on non-files.
    let v = vibe_rt::vmo::Vmo::create(4096).unwrap();
    check_eq!(
        sys::file_read(v.as_handle().raw(), &mut [0; 4]),
        Err(Error::WRONG_TYPE)
    );
    check_eq!(
        sys::file_get_vmo(v.as_handle().raw()),
        Err(Error::WRONG_TYPE)
    );
}
