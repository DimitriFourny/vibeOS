//! unzip: lists and extracts zip archives (see `unzip::cli`).

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(target_os = "none")]
vibe_rt::entry!(main);

#[cfg(target_os = "none")]
fn main() -> i32 {
    unzip::cli::main()
}

#[cfg(not(target_os = "none"))]
fn main() {}
