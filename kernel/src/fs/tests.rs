//! Self-tests for the system-image parser and the VFS layer.

use alloc::string::ToString;
use alloc::vec::Vec;

use vibe_abi::fs as vfs;
use vibe_abi::image::{ENTRY_SIZE, HEADER_SIZE};

use super::initrd::{mount_test_image, pack_for_test, validate};
use super::{FileSystem, normalize};
use crate::ktest;
use crate::object::Error;

ktest!(
    fn image_parse_and_lookup() {
        let img = pack_for_test(&[
            ("bin/init", b"\x7fELF-init"),
            ("bin/sh", b"shell"),
            ("fonts/a.ttf", &[7u8; 5000]),
            ("empty", b""),
        ]);
        assert_eq!(validate(&img), Ok(7)); // root + bin + fonts + 4 files
        let fs = mount_test_image(img).unwrap();
        let root = fs.root();
        assert_eq!(root.kind(), vfs::KIND_DIR);
        let mut ents = [vibe_abi::DirEntry::empty(); 2];
        let mut names = Vec::new();
        let mut cookie = 0;
        loop {
            let (n, next) = root.readdir(cookie, &mut ents).unwrap();
            if n == 0 {
                break;
            }
            names.extend(
                ents[..n]
                    .iter()
                    .map(|e| core::str::from_utf8(e.name()).unwrap().to_string()),
            );
            cookie = next;
        }
        assert_eq!(names, ["bin", "empty", "fonts"]);
        // Resuming from a saved cookie.
        let (n, _) = root.readdir(1, &mut ents).unwrap();
        assert_eq!((n, ents[0].name()), (2, &b"empty"[..]));
        let bin = root.lookup("bin").unwrap();
        let init = bin.lookup("init").unwrap();
        assert_eq!(init.kind(), vfs::KIND_FILE);
        assert_eq!(init.size(), 9);
        let mut buf = [0u8; 16];
        assert_eq!(init.read_at(0, &mut buf), Ok(9));
        assert_eq!(&buf[..9], b"\x7fELF-init");
        assert_eq!(init.read_at(4, &mut buf[..2]), Ok(2));
        assert_eq!(&buf[..2], b"-i");
        assert_eq!(init.read_at(9, &mut buf), Ok(0));
        assert_eq!(init.read_at(u64::MAX, &mut buf), Ok(0));
        let font = root.lookup("fonts").unwrap().lookup("a.ttf").unwrap();
        let mut big = [0u8; 6000];
        assert_eq!(font.read_at(4000, &mut big), Ok(1000));
        assert!(big[..1000].iter().all(|&b| b == 7));
        // Errors.
        assert_eq!(bin.lookup("nope").err(), Some(Error::NOT_FOUND));
        assert_eq!(init.lookup("x").err(), Some(Error::NOT_DIR));
        assert_eq!(bin.read_at(0, &mut buf).err(), Some(Error::IS_DIR));
        assert_eq!(init.readdir(0, &mut ents).err(), Some(Error::NOT_DIR));
        // Copy-backed VMO when the image is not physically addressable.
        let v = font.vmo().unwrap();
        assert!(!v.is_physical());
        let mut b = [0u8; 4];
        v.read(4996, &mut b).unwrap();
        assert_eq!(b, [7; 4]);
        assert_eq!(
            root.lookup("empty").unwrap().vmo().err(),
            Some(Error::INVALID)
        );
    }
);

ktest!(
    fn image_rejects_garbage() {
        let good = pack_for_test(&[("a/b", b"xyz"), ("c", b"q")]);
        assert!(validate(&good).is_ok());
        let bad = |f: &dyn Fn(&mut Vec<u8>)| {
            let mut i = good.clone();
            f(&mut i);
            assert!(validate(&i).is_err());
        };
        let put32 =
            |v: &mut Vec<u8>, o: usize, x: u32| v[o..o + 4].copy_from_slice(&x.to_le_bytes());
        let put64 =
            |v: &mut Vec<u8>, o: usize, x: u64| v[o..o + 8].copy_from_slice(&x.to_le_bytes());
        assert!(validate(&[]).is_err());
        assert!(validate(&good[..HEADER_SIZE - 1]).is_err());
        assert!(validate(&good[..good.len() - 1]).is_err()); // truncated
        bad(&|i| i[0] = b'X'); // magic
        bad(&|i| put32(i, 8, 2)); // version
        bad(&|i| put32(i, 12, u32::MAX)); // entry count overflow
        bad(&|i| put64(i, 24, 0)); // entries overlap header
        bad(&|i| put64(i, 32, u64::MAX)); // names offset
        bad(&|i| put64(i, 40, 1 << 40)); // names length
        let e0 = 4096;
        bad(&|i| put32(i, e0 + 4, 1000)); // name out of bounds
        bad(&|i| put32(i, e0 + 4, 0)); // empty name
        bad(&|i| put64(i, e0 + 8, 4097)); // unaligned data
        bad(&|i| put64(i, e0 + 16, 1 << 40)); // data out of bounds
        bad(&|i| put64(i, e0 + 8, !4095)); // data offset overflow
        // Name table bytes: "a/bc" -> make the second entry a duplicate / a bad component.
        let names = e0 + 2 * ENTRY_SIZE;
        bad(&|i| i[names + 3] = b'a'); // "a/b" + "a": file `a` collides with dir `a`
        bad(&|i| i[names] = 0xff); // not UTF-8
        let mut ok = good.clone();
        ok[names + 1] = b'.';
        assert!(validate(&ok).is_ok(), "'a.b' is a fine file name");
        let dup = pack_for_test(&[("x", b"1"), ("x", b"2")]);
        assert!(validate(&dup).is_err());
        let dots = pack_for_test(&[("a/../b", b"1")]);
        assert!(validate(&dots).is_err());
        let empty_comp = pack_for_test(&[("a//b", b"1")]);
        assert!(validate(&empty_comp).is_err());
        let file_as_dir = pack_for_test(&[("a", b"1"), ("a/b", b"2")]);
        assert!(validate(&file_as_dir).is_err());
    }
);

ktest!(
    fn vfs_paths() {
        assert_eq!(normalize("/").unwrap(), Vec::<&str>::new());
        assert_eq!(normalize("/a/./b//c/../d").unwrap(), ["a", "b", "d"]);
        assert_eq!(normalize("/../../x").unwrap(), ["x"]);
        assert_eq!(normalize("rel").err(), Some(Error::INVALID));
        assert_eq!(normalize("").err(), Some(Error::INVALID));
        let comp = alloc::format!("/{}", "a".repeat(256));
        assert_eq!(normalize(&comp).err(), Some(Error::NAME_TOO_LONG));
        let ok = alloc::format!("/{}", "a".repeat(255));
        assert_eq!(normalize(&ok).unwrap().len(), 1);
        let long = alloc::format!("/{}", "a/".repeat(2100));
        assert_eq!(normalize(&long).err(), Some(Error::NAME_TOO_LONG));
    }
);
