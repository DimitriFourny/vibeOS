//! `vibefs` — create, inspect and modify vibe-fs disk images on the host.
//! Run `cargo run -p vibe-fs --features std --example vibefs -- help`.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(vibe_fs::host::cli(&args));
}
