//! Every widget and icon on one page, in both themes, with a few states forced (hover,
//! focus, disabled). Writes `target/ui-demo/gallery-{light,dark}-*.png`.
//!
//! `cargo run -p vibe-ui --example gallery --release`

#[path = "common/harness.rs"]
mod harness;

use harness::{fonts, out_dir, Harness, Mode};
use vibe_ui::*;

#[derive(Clone)]
enum Msg {
    Nop,
}

struct Gallery {
    primary: WidgetId,
    field: WidgetId,
    icons: WidgetId,
}

impl App for Gallery {
    type Msg = Msg;
    fn update(&mut self, _ui: &mut Ui<Msg>, _msg: Msg) {}
}

fn build(ui: &mut Ui<Msg>) -> Gallery {
    let mut g = Gallery { primary: WidgetId::NONE, field: WidgetId::NONE, icons: WidgetId::NONE };
    ui.build(|b| {
        b.row().fill().padding(20).spacing(20).align_items(Align::Start).children(|b| {
            b.column().spacing(14).fill().children(|b| {
                b.title("Gallery");
                b.caption("Every widget of vibe-ui in its usual states.");
                b.row().spacing(8).children(|b| {
                    b.button("Primary").primary().on_click(Msg::Nop).bind(&mut g.primary);
                    b.button("Secondary").on_click(Msg::Nop);
                    b.button("Delete").icon(Icon::Trash).destructive();
                    b.button("Flat").flat();
                    b.button("Disabled").enabled(false);
                });
                b.row().spacing(4).children(|b| {
                    for i in [Icon::Plus, Icon::Edit, Icon::Copy, Icon::Trash, Icon::Search, Icon::Settings, Icon::More] {
                        b.icon_button(i);
                    }
                    b.button("With icon").icon(Icon::Download);
                });
                b.row().spacing(18).children(|b| {
                    b.checkbox("Checked", true);
                    b.checkbox("Unchecked", false);
                    b.checkbox("Disabled", true).enabled(false);
                });
                b.row().spacing(18).children(|b| {
                    b.switch(true).text("On");
                    b.switch(false).text("Off");
                    b.switch(true).text("Disabled").enabled(false);
                });
                b.radio(&["Small", "Medium", "Large"], Some(1)).horizontal();
                b.slider(0.0, 1.0, 0.65);
                b.progress(0.4);
                b.segmented(&["Day", "Week", "Month", "Year"], 1);
                b.tabs(&["Overview", "Details", "History"], 0);
                b.row().spacing(8).children(|b| {
                    b.text_field("Selected text").fill().bind(&mut g.field);
                    b.text_field("").placeholder("Placeholder").fill();
                    b.text_field("Disabled").enabled(false).fill();
                });
                b.row().spacing(8).children(|b| {
                    b.dropdown(&["Dropdown", "Other"], 0);
                    b.dropdown(&["Disabled"], 0).enabled(false);
                });
            });
            b.column().spacing(14).width(330).children(|b| {
                b.card().children(|b| {
                    b.heading("Text");
                    b.label("A label that is far too long for its box gets an ellipsis").max_width(290);
                    b.label("Wrapped text flows onto several lines at word boundaries, and can be limited to a number of lines with an ellipsis on the last one.").max_lines(2);
                    b.label("monospace: fn main() {}").mono();
                    b.row().spacing(10).children(|b| {
                        b.label("Accent").tone(Tone::Accent);
                        b.label("Danger").tone(Tone::Danger);
                        b.label("Success").tone(Tone::Success);
                        b.label("Warning").tone(Tone::Warning);
                    });
                });
                b.card().spacing(4).bind(&mut g.icons).children(|b| {
                    b.heading("Icons");
                    let all = Icon::ALL;
                    for chunk in all.chunks(10) {
                        b.row().spacing(10).children(|b| {
                            for &i in chunk {
                                b.icon(i, 20).tone(Tone::Normal).tooltip(&format!("{i:?}"));
                            }
                        });
                    }
                    for chunk in all.chunks(14) {
                        b.row().spacing(5).children(|b| {
                            for &i in chunk {
                                b.icon(i, 16).tone(Tone::Dim);
                            }
                        });
                    }
                });
                b.list(vec!["List row one".to_string(), "Selected row".to_string(), "Row three".to_string()]).height(96);
            });
        });
    });
    g
}

fn main() {
    let size = Size::new(1000, 640);
    for (name, theme) in [("light", Theme::light(fonts())), ("dark", Theme::dark(fonts()))] {
        let mut h = Harness::new(theme, size, Mode::Dump(out_dir()), &format!("gallery-{name}"), build);
        // Hover the primary button, select text in a field, Tab to show a focus ring.
        let f = h.app.field;
        h.click_id(f);
        h.key_mods(Key::Left, Modifiers::CTRL_SHIFT);
        let p = h.app.primary;
        h.hover_id(p);
        h.settle();
        h.frame("all");
        let r = h.ui.rect(h.app.icons);
        h.zoom("icons", r, 3);
        h.key(Key::Tab);
        h.key(Key::Tab);
        h.frame("focus");
    }
}
