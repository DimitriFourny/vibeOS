//! Secure touch-first GUI web browser window for vibeOS (`/bin/browser`).
//!
//! Powered by `web::fetch` + `vibe-html`:
//! - HTTPS-first with TLS 1.3 + X.509 CA validation (111 bundled Mozilla roots)
//! - Zero JavaScript, zero cookies, zero trackers, SSRF/private-IP protection
//! - Streaming gzip decompression with bounded memory and linear-time HTML extraction
//! - Touch-scrollable reader view with one-tap bookmarks and clickable links

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vibe_app::{Context, WindowOptions};
use vibe_html::url::Url;
use vibe_ui::*;

use browser::{BOOKMARKS, History, normalize_url};

vibe_rt::entry!(main);

#[derive(Clone)]
enum Msg {
    Go,
    Back,
    Home,
    Open(String),
}

struct BrowserApp {
    _cx: Context<Msg>,
    url_input: WidgetId,
    status_lbl: WidgetId,
    content_col: WidgetId,
    url_text: String,
    history: History,
}

impl BrowserApp {
    fn new(ui: &mut Ui<Msg>, cx: &Context<Msg>) -> Self {
        let initial_url = vibe_rt::process::args().nth(1).unwrap_or_default();
        let mut app = Self {
            _cx: cx.clone(),
            url_input: WidgetId::NONE,
            status_lbl: WidgetId::NONE,
            content_col: WidgetId::NONE,
            url_text: initial_url.to_string(),
            history: History::default(),
        };

        ui.build(|b| {
            b.column().fill().children(|b| {
                // Top navigation bar
                b.row().padding(8).spacing(6).children(|b| {
                    b.button("<").on_click(Msg::Back);
                    b.button("Home").on_click(Msg::Home);
                    b.text_field(&app.url_text)
                        .placeholder("https://... or search")
                        .fill()
                        .on_submit(Msg::Go)
                        .bind(&mut app.url_input);
                    b.button("Go").primary().on_click(Msg::Go);
                });
                // Security / status strip
                b.row().padding(6).spacing(8).children(|b| {
                    b.caption("TLS 1.3 \u{2022} Zero JS \u{2022} No Trackers")
                        .fill()
                        .bind(&mut app.status_lbl);
                });
                b.separator();
                // Scrollable page body
                b.scroll().fill().children(|b| {
                    b.column()
                        .padding(12)
                        .spacing(10)
                        .bind(&mut app.content_col);
                });
            });
        });

        if !initial_url.is_empty() {
            app.navigate(ui, &initial_url, true);
        } else {
            app.show_home(ui);
        }
        app
    }

    fn show_home(&mut self, ui: &mut Ui<Msg>) {
        ui.set_text(
            self.status_lbl,
            "Ready \u{2022} TLS 1.3 Verified \u{2022} Zero JavaScript \u{2022} Zero Trackers",
        );
        ui.rebuild(self.content_col, |b| {
            b.title("vibeOS Browser");
            b.caption("Fast, memory-safe Rust reader browser. Tap a bookmark or type any URL above.");
            b.card().spacing(8).children(|b| {
                b.label("Quick Bookmarks");
                for bm in BOOKMARKS {
                    let url = bm.url.to_string();
                    b.row().spacing(8).children(|b| {
                        b.button(bm.label).fill().on_click(Msg::Open(url));
                    });
                }
            });
            b.card().spacing(4).children(|b| {
                b.label("Security Architecture");
                b.caption("\u{2022} Pure Rust TLS 1.3 + X.509 certificate verification");
                b.caption("\u{2022} No JavaScript engine (immune to JS/DOM exploits)");
                b.caption("\u{2022} No cookies, no Referer, SSRF/private-IP refusal");
                b.caption("\u{2022} Bounded 4 MiB streaming gzip & linear HTML parser");
            });
        });
    }

    fn navigate(&mut self, ui: &mut Ui<Msg>, raw: &str, record_history: bool) {
        let Some(norm) = normalize_url(raw) else {
            self.show_home(ui);
            return;
        };
        self.url_text = norm.clone();
        ui.set_text(self.url_input, &norm);
        ui.set_text(self.status_lbl, &format!("Loading {norm}..."));

        let parsed = match Url::parse(&norm) {
            Ok(u) => u,
            Err(e) => {
                self.show_error(ui, &norm, &format!("Invalid URL: {e:?}"));
                return;
            }
        };

        let mut req = web::Request::new(parsed);
        // A redirect to another origin (an https page sending you to http://, or anywhere else)
        // is shown, not followed: the user decides, and a downgrade never happens silently.
        req.follow = web::Follow::SameOrigin;
        match web::fetch(&req, None) {
            Ok(fetched) => {
                let final_url = format!("{}", fetched.url);
                self.url_text = final_url.clone();
                ui.set_text(self.url_input, &final_url);
                if record_history {
                    self.history.push(final_url.clone());
                }
                let scheme_badge = if final_url.starts_with("https://") {
                    "HTTPS TLS 1.3"
                } else {
                    "HTTP"
                };
                ui.set_text(
                    self.status_lbl,
                    &format!("{} \u{2022} {} \u{2022} {}", scheme_badge, fetched.status, fetched.media),
                );
                match fetched.outcome {
                    web::Outcome::Page(page) => {
                        let title = page.title.unwrap_or_else(|| final_url.clone());
                        let body = page.text;
                        let links: Vec<(u32, String)> = page.links.into_iter().take(24).collect();
                        ui.rebuild(self.content_col, |b| {
                            b.title(&title);
                            // Render readable paragraphs (capped cleanly for snappy mobile layout).
                            for para in body.split("\n\n").take(60) {
                                let t = para.trim();
                                if t.is_empty() {
                                    continue;
                                }
                                if t.starts_with('#') {
                                    b.label(t.trim_start_matches('#').trim());
                                } else {
                                    b.caption(t);
                                }
                            }
                            if !links.is_empty() {
                                b.separator();
                                b.label("Links on this page");
                                for (num, href) in &links {
                                    let target = href.clone();
                                    let label = if href.len() > 46 {
                                        format!("[{num}] {}...", &href[..43])
                                    } else {
                                        format!("[{num}] {href}")
                                    };
                                    b.button(&label).on_click(Msg::Open(target));
                                }
                            }
                        });
                    }
                    web::Outcome::NotShown => {
                        self.show_error(
                            ui,
                            &final_url,
                            &format!("Binary/unsupported content type: {}", fetched.media),
                        );
                    }
                    web::Outcome::Redirect(u) => {
                        let next = format!("{u}");
                        self.show_error(ui, &final_url, &format!("Cross-origin redirect to {next}"));
                    }
                    web::Outcome::Bytes => {
                        self.show_error(ui, &final_url, "Response streamed as raw bytes");
                    }
                }
            }
            Err(e) => {
                self.show_error(ui, &norm, &format!("{e:?}"));
            }
        }
    }

    fn show_error(&mut self, ui: &mut Ui<Msg>, url: &str, msg: &str) {
        ui.set_text(self.status_lbl, &format!("Error loading {url}"));
        ui.rebuild(self.content_col, |b| {
            b.card().spacing(8).children(|b| {
                b.title("Could not load page");
                b.label(url);
                b.caption(msg);
                b.caption("Tip: connect USB Ethernet (wsl-usb-net.sh) for internet access.");
                b.button("Back to Bookmarks").primary().on_click(Msg::Home);
            });
        });
    }
}

impl App for BrowserApp {
    type Msg = Msg;

    fn update(&mut self, ui: &mut Ui<Msg>, msg: Msg) {
        match msg {
            Msg::Go => {
                let u = ui.text(self.url_input).to_string();
                self.navigate(ui, &u, true);
            }
            Msg::Back => {
                if let Some(prev) = self.history.back() {
                    self.navigate(ui, &prev, false);
                } else {
                    self.show_home(ui);
                }
            }
            Msg::Home => self.show_home(ui),
            Msg::Open(u) => self.navigate(ui, &u, true),
        }
    }
}

fn main() -> i32 {
    vibe_app::run(
        WindowOptions::new("Browser", 720, 640).app("Browser", Icon::Wifi),
        BrowserApp::new,
    )
}
