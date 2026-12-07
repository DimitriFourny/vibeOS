//! widgets: the vibe-ui gallery as a live, resizable window — buttons, toggles, sliders, text
//! fields, a text area, a long list, dropdowns, tabs and popup menus — so input routing, text
//! entry, scrolling, popups, focus and resize are all exercised for real. Every interaction
//! is echoed in the status bar (and on the serial console, for automated checks).

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_app::WindowOptions;
use vibe_rt::println;
use vibe_ui::*;

vibe_rt::entry!(main);

#[derive(Clone, Debug)]
enum Msg {
    Tab(usize),
    Button(&'static str),
    Check(bool),
    Switch(bool),
    Radio(usize),
    Slider(f32),
    Segment(usize),
    Dropdown(usize),
    Name,
    Submit,
    Notes,
    Select(usize),
    Activate(usize),
    Context(usize),
    Menu(&'static str),
}

const PAGES: [&str; 4] = ["Controls", "Text", "List", "Settings"];

#[derive(Default)]
struct Widgets {
    pages: Vec<WidgetId>,
    status: WidgetId,
    slider_value: WidgetId,
    progress: WidgetId,
    name: WidgetId,
    echo: WidgetId,
    notes: WidgetId,
    list: WidgetId,
    clicks: u32,
}

impl Widgets {
    fn new(ui: &mut Ui<Msg>, _cx: &vibe_app::Context<Msg>) -> Widgets {
        let mut w = Widgets::default();
        let rows: Vec<String> = (1..=200)
            .map(|i| format!("Row {i:03} \u{b7} item number {i}"))
            .collect();
        ui.build(|b| {
            b.column().fill().children(|b| {
                b.column().insets(Insets::new(20, 14, 20, 0)).spacing(10).style(PanelStyle::Toolbar).children(|b| {
                    b.title("Widgets");
                    b.tabs(&PAGES, 0).on_select(Msg::Tab);
                });
                b.stack().fill().children(|b| {
                    let p = controls_page(b, &mut w);
                    w.pages.push(p);
                    let p = text_page(b, &mut w);
                    w.pages.push(p);
                    let p = b.column().fill().padding(16).spacing(8).visible(false).children(|b| {
                        b.caption("200 rows: wheel or drag the scrollbar; right-click a row for a menu.");
                        b.list(rows)
                            .fill()
                            .on_select(Msg::Select)
                            .on_activate(Msg::Activate)
                            .on_context_menu(Msg::Context)
                            .bind(&mut w.list);
                    });
                    w.pages.push(p);
                    w.pages.push(settings_page(b));
                });
                b.row().insets(Insets::new(20, 10, 20, 10)).spacing(8).style(PanelStyle::StatusBar).children(|b| {
                    b.label("Ready").dim().small().fill().bind(&mut w.status);
                });
            });
        });
        w
    }

    fn status(&self, ui: &mut Ui<Msg>, text: &str) {
        println!("widgets: {}", text);
        ui.set_text(self.status, text);
    }
}

fn controls_page(b: &mut Builder<'_, Msg>, w: &mut Widgets) -> WidgetId {
    b.scroll().fill().padding(20).spacing(14).children(|b| {
        b.heading("Buttons");
        b.row().spacing(8).children(|b| {
            b.button("Primary")
                .primary()
                .on_click(Msg::Button("Primary"));
            b.button("Secondary").on_click(Msg::Button("Secondary"));
            b.button("Delete")
                .icon(Icon::Trash)
                .destructive()
                .on_click(Msg::Button("Delete"));
            b.button("Flat").flat().on_click(Msg::Button("Flat"));
            b.button("Disabled").enabled(false);
        });
        b.row().spacing(4).children(|b| {
            for (i, n) in [
                (Icon::Plus, "Plus"),
                (Icon::Edit, "Edit"),
                (Icon::Copy, "Copy"),
                (Icon::Search, "Search"),
                (Icon::Settings, "Settings"),
            ] {
                b.icon_button(i).tooltip(n).on_click(Msg::Button(n));
            }
        });
        b.heading("Toggles");
        b.row().spacing(18).children(|b| {
            b.checkbox("Checkbox", true).on_toggle(Msg::Check);
            b.checkbox("Disabled", false).enabled(false);
            b.switch(false).text("Switch").on_toggle(Msg::Switch);
        });
        b.radio(&["Small", "Medium", "Large"], Some(1))
            .horizontal()
            .on_select(Msg::Radio);
        b.heading("Values");
        b.row().spacing(12).children(|b| {
            b.slider(0.0, 100.0, 40.0).width(260).on_change(Msg::Slider);
            b.label("40")
                .width(36)
                .text_align(TextAlign::Right)
                .bind(&mut w.slider_value);
        });
        b.progress(0.4).width(308).bind(&mut w.progress);
        b.segmented(&["Day", "Week", "Month", "Year"], 1)
            .on_select(Msg::Segment);
        b.row().spacing(8).children(|b| {
            b.label("Dropdown");
            b.dropdown(&["Femboy", "Midnight", "Iris", "Violet", "Graphite"], 0)
                .width(160)
                .on_select(Msg::Dropdown);
        });
    })
}

fn text_page(b: &mut Builder<'_, Msg>, w: &mut Widgets) -> WidgetId {
    b.column()
        .fill()
        .padding(20)
        .spacing(10)
        .visible(false)
        .children(|b| {
            b.label("Name").small().dim();
            b.text_field("")
                .placeholder("Type here, Enter to submit")
                .on_change(Msg::Name)
                .on_submit(Msg::Submit)
                .bind(&mut w.name);
            b.label("You typed: ").bind(&mut w.echo);
            b.label("Notes").small().dim();
            b.text_area(
                "Multi-line text.\nArrows, Home/End, Shift+selection, Ctrl+A/C/X/V, Ctrl+Z.",
            )
            .fill()
            .on_change(Msg::Notes)
            .bind(&mut w.notes);
        })
}

/// A "label ............ control" row inside a card.
fn setting_row(
    b: &mut Builder<'_, Msg>,
    title: &str,
    hint: &str,
    control: impl FnOnce(&mut Builder<'_, Msg>),
) {
    b.row().spacing(16).min_height(40).children(|b| {
        b.column().spacing(2).fill().children(|b| {
            b.label(title);
            if !hint.is_empty() {
                b.caption(hint);
            }
        });
        control(b);
    });
}

fn settings_page(b: &mut Builder<'_, Msg>) -> WidgetId {
    b.scroll()
        .fill()
        .insets(Insets::new(20, 16, 20, 16))
        .spacing(16)
        .visible(false)
        .children(|b| {
            for (k, card) in ["Look and feel", "Desktop", "Sound", "Privacy", "Updates"]
                .iter()
                .enumerate()
            {
                b.card().children(|b| {
                    b.heading(card);
                    setting_row(b, "Enabled", "A switch in a card", |b| {
                        b.switch(k % 2 == 0).on_toggle(Msg::Switch);
                    });
                    b.separator();
                    setting_row(b, "Level", "", |b| {
                        b.slider(0.0, 100.0, 20.0 * k as f32)
                            .width(180)
                            .on_change(Msg::Slider);
                    });
                    b.separator();
                    setting_row(b, "Mode", "Pick one", |b| {
                        b.dropdown(&["Automatic", "Manual", "Off"], 0)
                            .width(140)
                            .on_select(Msg::Dropdown);
                    });
                });
            }
        })
}

impl App for Widgets {
    type Msg = Msg;
    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Tab(k) => {
                for (i, p) in self.pages.iter().enumerate() {
                    ui.set_visible(*p, i == k);
                }
                self.status(ui, &format!("tab {}", PAGES.get(k).unwrap_or(&"?")));
            }
            Msg::Button(n) => {
                self.clicks += 1;
                self.status(ui, &format!("clicked {} ({} clicks)", n, self.clicks));
            }
            Msg::Check(on) => self.status(ui, &format!("checkbox {}", on)),
            Msg::Switch(on) => self.status(ui, &format!("switch {}", on)),
            Msg::Radio(k) => self.status(ui, &format!("radio {}", k)),
            Msg::Slider(v) => {
                ui.set_text(self.slider_value, &format!("{}", v as i32));
                ui.set_value(self.progress, v / 100.0);
                self.status(ui, &format!("slider {}", v as i32));
            }
            Msg::Segment(k) => self.status(ui, &format!("segment {}", k)),
            Msg::Dropdown(k) => self.status(ui, &format!("dropdown {}", k)),
            Msg::Name => {
                let t = String::from(ui.text(self.name));
                ui.set_text(self.echo, &format!("You typed: {}", t));
                self.status(ui, &format!("text {:?}", t));
            }
            Msg::Submit => {
                let t = String::from(ui.text(self.name));
                self.status(ui, &format!("submitted {:?}", t));
            }
            Msg::Notes => {
                let n = ui.text(self.notes).chars().count();
                self.status(ui, &format!("notes: {} characters", n));
            }
            Msg::Select(i) => self.status(ui, &format!("selected row {}", i + 1)),
            Msg::Activate(i) => self.status(ui, &format!("opened row {}", i + 1)),
            Msg::Context(i) => {
                let at = ui.pointer().unwrap_or_default();
                ui.popup_menu(
                    at,
                    alloc::vec![
                        MenuItem::new("Open", Msg::Menu("open")).icon(Icon::FileText),
                        MenuItem::new("Copy", Msg::Menu("copy")).icon(Icon::Copy),
                        MenuItem::separator(),
                        MenuItem::new("Delete", Msg::Menu("delete"))
                            .icon(Icon::Trash)
                            .danger(),
                    ],
                    None,
                );
                self.status(ui, &format!("menu for row {}", i + 1));
            }
            Msg::Menu(what) => self.status(ui, &format!("menu: {}", what)),
        }
    }
}

fn main() -> i32 {
    vibe_app::run(
        WindowOptions::new("Widgets", 720, 520)
            .app("Widgets", Icon::Grid)
            .min_size(420, 320),
        Widgets::new,
    )
}
