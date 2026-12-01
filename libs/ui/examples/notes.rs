//! Notes demo: custom-painted list rows and the multi-line editor. Writes
//! `target/ui-demo/notes-{light,dark}-NN-*.png`.
//!
//! `cargo run -p vibe-ui --example notes --release`

#[path = "common/harness.rs"]
mod harness;
#[path = "apps/notes.rs"]
mod notes;

use harness::{fonts, out_dir, Harness, Mode};
use vibe_ui::{Size, Theme};

fn main() {
    let size = Size::new(820, 560);
    for (name, theme) in [("light", Theme::light(fonts())), ("dark", Theme::dark(fonts()))] {
        let mut h = Harness::new(theme, size, Mode::Dump(out_dir()), &format!("notes-{name}"), notes::Notes::new);
        notes::script(&mut h);
    }
}
