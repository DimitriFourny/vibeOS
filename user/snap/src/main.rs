//! snap: manage named copy-on-write snapshots of `/data`.

#![no_std]
#![no_main]

extern crate alloc;

use core::fmt::Write;

use vibe_rt::cli::Io;
use vibe_rt::fs;

vibe_rt::entry!(main);

const USAGE: &str = "\
usage: snap <create|list|restore|delete> [NAME]
  snap create NAME    create snapshot NAME of /data
  snap list           list snapshots on /data (alias: ls)
  snap restore NAME   restore /data to snapshot NAME
  snap delete NAME    delete snapshot NAME (alias: rm)
";

fn main() -> i32 {
    let mut io = Io::take();
    let args: alloc::vec::Vec<_> = vibe_rt::process::args().collect();
    let cmd = args.get(1).copied();
    match cmd {
        Some("-h" | "--help") => {
            let _ = io.out.write_str(USAGE);
            0
        }
        Some("list" | "ls") if args.len() == 2 => match fs::snap_list() {
            Ok(list) => {
                for s in list {
                    let name = core::str::from_utf8(s.name()).unwrap_or("?");
                    let _ = writeln!(io.out, "{name}\tseq={}\tnodes={}", s.seq, s.nodes);
                }
                0
            }
            Err(e) => {
                let _ = writeln!(io.err(), "snap: list: {e}");
                1
            }
        },
        Some("create") if args.len() == 3 => {
            let name = args[2];
            match fs::snap_create(name) {
                Ok(()) => 0,
                Err(e) => {
                    let _ = writeln!(io.err(), "snap: create '{name}': {e}");
                    1
                }
            }
        }
        Some("restore") if args.len() == 3 => {
            let name = args[2];
            match fs::snap_restore(name) {
                Ok(()) => 0,
                Err(e) => {
                    let _ = writeln!(io.err(), "snap: restore '{name}': {e}");
                    1
                }
            }
        }
        Some("delete" | "rm") if args.len() == 3 => {
            let name = args[2];
            match fs::snap_delete(name) {
                Ok(()) => 0,
                Err(e) => {
                    let _ = writeln!(io.err(), "snap: delete '{name}': {e}");
                    1
                }
            }
        }
        _ => {
            let _ = io.err().write_str(USAGE);
            2
        }
    }
}
