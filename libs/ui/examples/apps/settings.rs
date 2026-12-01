//! "Settings": tabs, cards of labelled rows, switches, sliders, dropdowns, radio buttons,
//! text fields and a button bar — the typical preferences window.

#![allow(dead_code)]

use vibe_ui::*;

#[derive(Clone, Debug)]
pub enum Msg {
    Tab(usize),
    Mode(usize),
    Accent(usize),
    Motion(bool),
    Scale(f32),
    Volume(f32),
    Mute(bool),
    Clock(usize),
    Dock(bool),
    Icons(bool),
    Name,
    Save,
    Cancel,
    Reset,
}

#[derive(Default)]
pub struct Settings {
    pub tabs: WidgetId,
    pub pages: Vec<WidgetId>,
    pub mode: WidgetId,
    pub accent: WidgetId,
    pub motion: WidgetId,
    pub scale: WidgetId,
    pub scale_value: WidgetId,
    pub volume: WidgetId,
    pub volume_value: WidgetId,
    pub mute: WidgetId,
    pub dock: WidgetId,
    pub name: WidgetId,
    pub email: WidgetId,
    pub save: WidgetId,
    pub status: WidgetId,
    pub storage: WidgetId,
    pub saved: u32,
    pub dirty: bool,
}

/// A "label ............ control" row inside a card.
fn setting_row<M: Clone + 'static>(b: &mut Builder<'_, M>, title: &str, hint: &str, control: impl FnOnce(&mut Builder<'_, M>)) {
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

impl Settings {
    pub fn new(ui: &mut Ui<Msg>) -> Settings {
        let mut s = Settings::default();
        ui.set_title("Settings");
        ui.build(|b| {
            b.column().fill().children(|b| {
                // Header band with the page title and the tab bar.
                b.column().insets(Insets::new(24, 18, 24, 0)).spacing(10).style(PanelStyle::Toolbar).children(|b| {
                    b.title("Settings");
                    b.tabs(&["Appearance", "Sound", "Account", "About"], 0).on_select(Msg::Tab).bind(&mut s.tabs);
                });
                b.scroll().fill().insets(Insets::new(24, 20, 24, 20)).spacing(16).children(|b| {
                    // --- Appearance -----------------------------------------------------
                    let p = b.column().spacing(16).children(|b| {
                        b.card().children(|b| {
                            b.heading("Look and feel");
                            setting_row(b, "Mode", "Follow the time of day with Auto", |b| {
                                b.segmented(&["Light", "Dark", "Auto"], 0).on_select(Msg::Mode).bind(&mut s.mode);
                            });
                            b.separator();
                            setting_row(b, "Accent colour", "", |b| {
                                b.dropdown(&["Lagoon", "Ember", "Iris", "Moss", "Graphite"], 0)
                                    .width(160)
                                    .on_select(Msg::Accent)
                                    .bind(&mut s.accent);
                            });
                            b.separator();
                            setting_row(b, "Interface scale", "", |b| {
                                b.row().spacing(12).children(|b| {
                                    b.slider(75.0, 200.0, 100.0).step(25.0).width(180).on_change(Msg::Scale).bind(&mut s.scale);
                                    b.label("100 %").width(44).text_align(TextAlign::Right).bind(&mut s.scale_value);
                                });
                            });
                            b.separator();
                            setting_row(b, "Reduce motion", "Turns off slide and fade animations", |b| {
                                b.switch(false).on_toggle(Msg::Motion).bind(&mut s.motion);
                            });
                        });
                        b.card().children(|b| {
                            b.heading("Desktop");
                            setting_row(b, "Show the dock", "", |b| {
                                b.switch(true).on_toggle(Msg::Dock).bind(&mut s.dock);
                            });
                            b.separator();
                            setting_row(b, "Clock", "", |b| {
                                b.radio(&["12-hour", "24-hour"], Some(1)).horizontal().on_select(Msg::Clock);
                            });
                            b.separator();
                            b.checkbox("Show icons on the desktop", true).on_toggle(Msg::Icons);
                            b.checkbox("Open folders in new windows", false).enabled(false);
                        });
                    });
                    s.pages.push(p);
                    // --- Sound ----------------------------------------------------------
                    let p = b.column().spacing(16).visible(false).children(|b| {
                        b.card().children(|b| {
                            b.heading("Output");
                            setting_row(b, "Volume", "", |b| {
                                b.row().spacing(12).children(|b| {
                                    b.icon(Icon::Volume, 16).tone(Tone::Dim);
                                    b.slider(0.0, 100.0, 70.0).width(200).on_change(Msg::Volume).bind(&mut s.volume);
                                    b.label("70").width(28).text_align(TextAlign::Right).bind(&mut s.volume_value);
                                });
                            });
                            b.separator();
                            setting_row(b, "Mute", "", |b| {
                                b.switch(false).on_toggle(Msg::Mute).bind(&mut s.mute);
                            });
                        });
                    });
                    s.pages.push(p);
                    // --- Account --------------------------------------------------------
                    let p = b.column().spacing(16).visible(false).children(|b| {
                        b.card().children(|b| {
                            b.heading("Profile");
                            b.label("Display name").small().dim();
                            b.text_field("Ada").placeholder("Your name").on_change(Msg::Name).bind(&mut s.name);
                            b.label("Email").small().dim();
                            b.text_field("").placeholder("name@example.org").on_change(Msg::Name).bind(&mut s.email);
                            b.label("Your name is shown on the lock screen and in shared folders.").small().dim().wrap();
                        });
                        b.card().children(|b| {
                            b.heading("Danger zone");
                            b.row().spacing(12).children(|b| {
                                b.label("Erase every file and setting of this account.").wrap().fill();
                                b.button("Delete account").icon(Icon::Trash).destructive();
                            });
                        });
                    });
                    s.pages.push(p);
                    // --- About ----------------------------------------------------------
                    let p = b.column().spacing(16).visible(false).children(|b| {
                        b.card().children(|b| {
                            b.row().spacing(14).children(|b| {
                                b.icon(Icon::Cpu, 32).tone(Tone::Accent);
                                b.column().spacing(2).children(|b| {
                                    b.heading("vibeOS 0.1");
                                    b.caption("arm64 · QEMU virt · 4 CPUs · 2 GiB");
                                });
                            });
                            b.separator();
                            b.label("Storage").small().dim();
                            b.progress(0.62).bind(&mut s.storage);
                            b.caption("12.4 GB of 20 GB used");
                        });
                    });
                    s.pages.push(p);
                });
                // Button bar.
                b.row().insets(Insets::new(24, 12, 24, 12)).spacing(8).style(PanelStyle::StatusBar).children(|b| {
                    b.label("All changes saved").dim().small().fill().bind(&mut s.status);
                    b.button("Reset").icon(Icon::Refresh).flat().on_click(Msg::Reset).tooltip("Restore the defaults");
                    b.button("Cancel").cancel_button().on_click(Msg::Cancel);
                    b.button("Save").primary().default_button().on_click(Msg::Save).bind(&mut s.save);
                });
            });
        });
        s
    }

    fn touch(&mut self, ui: &mut Ui<Msg>) {
        if !self.dirty {
            self.dirty = true;
            ui.set_text(self.status, "Unsaved changes");
        }
    }
}

impl App for Settings {
    type Msg = Msg;
    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Tab(k) => {
                for (i, p) in self.pages.iter().enumerate() {
                    ui.set_visible(*p, i == k);
                }
            }
            Msg::Scale(v) => {
                ui.set_text(self.scale_value, &format!("{} %", v as i32));
                self.touch(ui);
            }
            Msg::Volume(v) => {
                ui.set_text(self.volume_value, &format!("{}", v as i32));
                self.touch(ui);
            }
            Msg::Save => {
                self.saved += 1;
                self.dirty = false;
                ui.set_text(self.status, "All changes saved");
            }
            Msg::Cancel | Msg::Reset => {
                ui.set_value(self.scale, 100.0);
                ui.set_text(self.scale_value, "100 %");
                ui.set_checked(self.motion, false);
                self.dirty = false;
                ui.set_text(self.status, "All changes saved");
            }
            _ => self.touch(ui),
        }
    }
}

/// The scripted session: every step is a real interaction.
pub fn script(h: &mut crate::harness::Harness<Settings>) {
    h.frame("initial");
    // Hover the Save button: hover fade.
    let save = h.app.save;
    h.hover_id(save);
    h.settle();
    h.frame("hover-save");
    // Flip the "Reduce motion" switch (mid-animation frame, then settled).
    let motion = h.app.motion;
    h.click_id(motion);
    h.wait(60);
    h.frame("switch-animating");
    h.settle();
    // Keyboard focus traversal: Tab through the first controls.
    for _ in 0..3 {
        h.key(Key::Tab);
    }
    h.frame("tab-focus");
    h.zoom("controls", Rect::new(470, 260, 280, 290), 3);
    h.zoom("text", Rect::new(30, 140, 220, 120), 4);
    // Drag the slider.
    let scale = h.app.scale;
    let r = h.ui.rect(scale);
    h.drag(Point::new(r.x + r.w / 2 - 20, r.y + r.h / 2), Point::new(r.x + r.w * 3 / 4, r.y + r.h / 2));
    h.frame("slider-dragged");
    // Open the accent dropdown and hover an entry.
    let acc = h.app.accent;
    h.click_id(acc);
    let r = h.ui.rect(acc);
    h.glide_to(Point::new(r.x + 40, r.bottom() + 4 + 5 + 30 * 2 + 12));
    h.frame("dropdown-open");
    h.key(Key::Down);
    h.key(Key::Enter);
    h.frame("dropdown-picked");
    // Segmented control.
    let mode = h.app.mode;
    let r = h.ui.rect(mode);
    h.click(Point::new(r.right() - 30, r.y + r.h / 2));
    h.wait(70);
    h.frame("segment-sliding");
    h.settle();
    // Scroll the page down.
    h.scroll(Point::new(380, 300), 160);
    h.frame("scrolled");
    // Account tab: type into the email field.
    let tabs = h.app.tabs;
    let r = h.ui.rect(tabs);
    h.click(Point::new(r.x + 220, r.y + r.h / 2));
    h.settle();
    let email = h.app.email;
    h.click_id(email);
    h.type_text("ada@vibe.os");
    h.key_mods(Key::Left, Modifiers::CTRL_SHIFT);
    h.frame("account-typing");
    // Tooltip on the Reset button.
    let reset = h.ui.root();
    let _ = reset;
    h.glide_to(Point::new(h.ui.size().w - 230, h.ui.size().h - 28));
    h.wait(800);
    h.frame("tooltip");
    // About tab.
    h.click(Point::new(r.x + 300, r.y + r.h / 2));
    h.settle();
    h.frame("about");
}
