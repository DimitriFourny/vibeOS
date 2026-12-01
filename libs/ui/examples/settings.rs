//! Settings window demo: renders a scripted session in the light and dark themes to
//! `target/ui-demo/settings-{light,dark}-NN-*.png`.
//!
//! `cargo run -p vibe-ui --example settings --release`

#[path = "common/harness.rs"]
mod harness;
#[path = "apps/settings.rs"]
mod settings;

use harness::{fonts, out_dir, Harness, Mode};
use vibe_ui::{Size, Theme};

fn main() {
    let size = Size::new(760, 600);
    for (name, theme) in [("light", Theme::light(fonts())), ("dark", Theme::dark(fonts()))] {
        let mut h = Harness::new(theme, size, Mode::Dump(out_dir()), &format!("settings-{name}"), settings::Settings::new);
        settings::script(&mut h);
    }
}
