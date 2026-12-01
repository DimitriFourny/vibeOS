//! Editor demo: the text area as a full-window code editor (line numbers, highlights,
//! wrap off, zoom, a modal dialog). Writes `target/ui-demo/editor-{light,dark}-NN-*.png`.
//!
//! `cargo run -p vibe-ui --example editor --release`

#[path = "apps/editor.rs"]
mod editor;
#[path = "common/harness.rs"]
mod harness;

use harness::{fonts, out_dir, Harness, Mode};
use vibe_ui::{Size, Theme};

fn main() {
    let size = Size::new(820, 560);
    for (name, theme) in [("light", Theme::light(fonts())), ("dark", Theme::dark(fonts()))] {
        let mut h = Harness::new(theme, size, Mode::Dump(out_dir()), &format!("editor-{name}"), editor::Editor::new);
        editor::script(&mut h);
    }
}
