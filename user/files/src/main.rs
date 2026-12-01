//! files: the vibeOS file manager.
//!
//! Browse the system image (`/`) and the data disk (`/data`, home folder `/data/home`),
//! open programs and text files, create, rename, copy, move and delete — with directory
//! loading and long operations on worker threads so the window never freezes.
//!
//! `files [PATH]` opens PATH (a folder, or a file shown selected in its folder).
//!
//! Layout: `lib.rs` holds the host-tested pure logic (`files_core`); `app` the state and
//! messages; `view` the widget tree; `jobs` / `ops` the worker threads; `places` the
//! sidebar; `errors` the human messages.

#![no_std]
#![no_main]

extern crate alloc;

mod app;
mod errors;
mod jobs;
mod ops;
mod places;
mod view;

use alloc::string::String;

use vibe_app::WindowOptions;
use vibe_ui::Icon;

vibe_rt::entry!(main);

fn main() -> i32 {
    let start = vibe_rt::process::args()
        .nth(1)
        .filter(|a| !a.is_empty())
        .map(String::from);
    let home = places::ensure_home();
    vibe_app::run(
        WindowOptions::new("Files", 900, 580)
            .app("Files", Icon::Folder)
            .min_size(480, 320),
        move |ui, cx| app::Files::new(ui, cx, start, home),
    )
}
