//! File browser demo: a 10 000-row virtualized list with a toolbar, sidebar, context menu
//! and status bar. Writes `target/ui-demo/files-{light,dark}-NN-*.png`.
//!
//! `cargo run -p vibe-ui --example files --release`

#[path = "apps/files.rs"]
mod files;
#[path = "common/harness.rs"]
mod harness;

use harness::{fonts, out_dir, Harness, Mode};
use vibe_ui::{Size, Theme};

fn main() {
    let size = Size::new(920, 600);
    for (name, theme) in [("light", Theme::light(fonts())), ("dark", Theme::dark(fonts()))] {
        let mut h = Harness::new(theme, size, Mode::Dump(out_dir()), &format!("files-{name}"), files::Files::new);
        files::script(&mut h);
    }
}
