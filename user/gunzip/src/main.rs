//! gunzip: `gzip -d` (see `gzip`). `gunzip [-c] [-k] [-f] [-t] [-v] [FILE...]`.

#![no_std]
#![no_main]

vibe_rt::entry!(main);

fn main() -> i32 {
    gzip::cli::main_decompress(gzip::args::Mode::Gunzip)
}
