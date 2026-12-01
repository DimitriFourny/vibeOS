//! cksum: POSIX `cksum` checksums (CRC-32, polynomial 0x04C11DB7, length appended) — the
//! same numbers as the host's `cksum`, so a downloaded file can be checked against the
//! original. `cksum FILE...` prints `CRC SIZE FILE` per file; relative paths are taken from
//! `/data` (the shell's home) when it exists.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::fs::{self, File};
use vibe_rt::process;

vibe_rt::entry!(main);

fn table() -> [u32; 256] {
    let mut t = [0u32; 256];
    for (i, e) in t.iter_mut().enumerate() {
        let mut c = (i as u32) << 24;
        for _ in 0..8 {
            c = if c & 0x8000_0000 != 0 {
                (c << 1) ^ 0x04c1_1db7
            } else {
                c << 1
            };
        }
        *e = c;
    }
    t
}

fn home_path(p: &str) -> String {
    if p.starts_with('/') {
        return String::from(p);
    }
    let home = if fs::metadata("/data").is_ok_and(|m| m.is_dir()) {
        "/data"
    } else {
        "/"
    };
    fs::path::resolve(home, p)
}

fn main() -> i32 {
    let mut io = Io::take();
    let files: Vec<&str> = process::args().skip(1).collect();
    if files.is_empty() {
        let _ = io.out.write_str("usage: cksum FILE...\n");
        return 2;
    }
    let t = table();
    let mut status = 0;
    let mut buf = vec![0u8; 256 * 1024];
    for name in files {
        let path = home_path(name);
        let f = match File::open(&path) {
            Ok(f) => f,
            Err(e) => {
                let _ = writeln!(io.out, "cksum: {name}: {e}");
                status = 1;
                continue;
            }
        };
        let mut crc = 0u32;
        let mut len = 0u64;
        loop {
            let n = match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    let _ = writeln!(io.out, "cksum: {name}: {e}");
                    status = 1;
                    break;
                }
            };
            for &b in &buf[..n] {
                crc = (crc << 8) ^ t[((crc >> 24) as u8 ^ b) as usize];
            }
            len += n as u64;
        }
        let mut l = len;
        while l != 0 {
            crc = (crc << 8) ^ t[((crc >> 24) as u8 ^ l as u8) as usize];
            l >>= 8;
        }
        let _ = writeln!(io.out, "{} {} {}", !crc, len, name);
    }
    status
}
