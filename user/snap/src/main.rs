//! snap: manage named copy-on-write snapshots of `/data`.

#![no_std]
#![no_main]

extern crate alloc;

use core::fmt::Write;

use vibe_rt::abi::{obj, rights};
use vibe_rt::cli::Io;
use vibe_rt::fs;
use vibe_rt::process;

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
                    let _ = writeln!(io.out, "{name}\tseq={}\tcreated={}", s.seq, s.created);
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
            let Some(resource) = take_resource(&mut io) else {
                return 1;
            };
            match fs::snap_create(&resource, name) {
                Ok(()) => 0,
                Err(e) => {
                    let _ = writeln!(io.err(), "snap: create '{name}': {e}");
                    1
                }
            }
        }
        Some("restore") if args.len() == 3 => {
            let name = args[2];
            let Some(resource) = take_resource(&mut io) else {
                return 1;
            };
            match fs::snap_restore(&resource, name) {
                Ok(()) => 0,
                Err(e) => {
                    let _ = writeln!(io.err(), "snap: restore '{name}': {e}");
                    1
                }
            }
        }
        Some("delete" | "rm") if args.len() == 3 => {
            let name = args[2];
            let Some(resource) = take_resource(&mut io) else {
                return 1;
            };
            match fs::snap_delete(&resource, name) {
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

fn take_resource(io: &mut Io) -> Option<vibe_rt::Handle> {
    let resource = (0..process::startup_handle_count().min(32))
        .find(|&i| {
            process::startup_handle_type(i) == Some(obj::RESOURCE)
                && process::startup_handle_rights(i).is_some_and(|r| r & rights::MANAGE != 0)
        })
        .and_then(process::take_startup_handle);
    if resource.is_none() {
        let _ = writeln!(
            io.err(),
            "snap: requires a resource with MANAGE (not provided at startup)"
        );
    }
    resource
}
