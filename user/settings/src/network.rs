//! The Network page: what the interface is doing (status card) and how it gets its address
//! (configuration card).
//!
//! * **Live, without polling**: a `vibe_rt::net::Watch` is watched by the event loop; the
//!   kernel signals it when the link or the configuration changes (DHCP finished, cable,
//!   someone ran `ifconfig`), and the page re-reads the state then. Only the byte counters
//!   tick, once a second, while the page is shown and the window is not minimized.
//! * **Changing it** needs the resource handle the launcher gives Settings (`apps.conf` flags
//!   it `network`: `NET_ADMIN`, nothing more); without it the controls are disabled and say
//!   why. Apply configures the interface, then saves `/data/etc/net.conf`, which init applies
//!   at the next start (the kernel command line, `ip=` or `net=off`, still wins).
//! * Field checks are `vibe_rt::net::conf`'s, the same the boot uses, so the page cannot save a
//!   file the next boot would reject.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_app::{Context, SourceId};
use vibe_rt::net::{self, Interface, Ipv4Addr, conf};
use vibe_rt::{Error, Handle, println};
use vibe_ui::*;

use crate::Msg;
use crate::pages::page;

#[derive(Clone)]
pub enum NetMsg {
    /// The net watch fired.
    Changed,
    /// The counters' refresh while the page is shown.
    Tick,
    Mode(usize),
    Edited,
    Apply,
    Glyph(CanvasEvent),
}

const FIELDS: usize = 4;
const ADDR: usize = 0;
const PREFIX: usize = 1;
const GATEWAY: usize = 2;
const DNS: usize = 3;

/// Widgets the page changes.
#[derive(Default)]
pub struct NetIds {
    glyph: WidgetId,
    title: WidgetId,
    caption: WidgetId,
    method: WidgetId,
    details: WidgetId,
    values: [WidgetId; 4],
    traffic: WidgetId,
    config: WidgetId,
    mode: WidgetId,
    auto_hint: WidgetId,
    manual: WidgetId,
    fields: [WidgetId; FIELDS],
    errors: [WidgetId; FIELDS],
    netmask: WidgetId,
    result: WidgetId,
    result_error: WidgetId,
    apply: WidgetId,
    note: WidgetId,
}

const DETAIL_ROWS: [&str; 4] = ["IP address", "Gateway", "DNS servers", "MAC address"];

/// A form row: title, field, a note beside it; the field's error message below.
fn field_row(
    b: &mut Builder<'_, Msg>,
    title: &str,
    placeholder: &str,
    width: i32,
    field: &mut WidgetId,
    error: &mut WidgetId,
    side: Option<&mut WidgetId>,
) {
    b.column().spacing(4).children(|b| {
        b.row()
            .spacing(16)
            .min_height(36)
            .align_items(Align::Center)
            .children(|b| {
                b.label(title).width(120);
                b.text_field("")
                    .placeholder(placeholder)
                    .width(width)
                    .on_change(Msg::Net(NetMsg::Edited))
                    .on_submit(Msg::Net(NetMsg::Apply))
                    .bind(field);
                match side {
                    Some(id) => {
                        b.label("").dim().small().fill().bind(id);
                    }
                    None => {
                        b.spacer();
                    }
                }
            });
        // Under the field (title width + spacing).
        b.row().insets(Insets::new(136, 0, 0, 0)).children(|b| {
            b.label("")
                .tone(Tone::Danger)
                .small()
                .wrap()
                .fill()
                .visible(false)
                .bind(error);
        });
    });
}

pub fn build(b: &mut Builder<'_, Msg>, ids: &mut NetIds) -> WidgetId {
    page(
        b,
        "Network",
        "The wired network connection (IPv4). Changes apply when you press Apply.",
        |b| {
            b.card().spacing(12).children(|b| {
                b.row()
                    .spacing(14)
                    .align_items(Align::Center)
                    .children(|b| {
                        // vibe_ui has no wired-network icon: drawn here (`draw_glyph`).
                        b.canvas(Color::TRANSPARENT)
                            .width(32)
                            .height(32)
                            .on_event(|e| Msg::Net(NetMsg::Glyph(e)))
                            .bind(&mut ids.glyph);
                        b.column().spacing(2).fill().children(|b| {
                            b.heading("Network").bind(&mut ids.title);
                            b.caption("").wrap().bind(&mut ids.caption);
                        });
                        b.label("").dim().bind(&mut ids.method);
                    });
                ids.details = b.column().spacing(0).children(|b| {
                    b.separator();
                    for (k, name) in DETAIL_ROWS.iter().enumerate() {
                        b.row().spacing(16).min_height(26).children(|b| {
                            b.label(name).dim().width(120);
                            b.label("").fill().bind(&mut ids.values[k]);
                        });
                    }
                    b.label("").small().dim().bind(&mut ids.traffic);
                });
            });
            ids.config = b.card().spacing(10).children(|b| {
                b.heading("Configuration");
                b.segmented(&["Automatic (DHCP)", "Manual"], 0)
                    .on_select(|i| Msg::Net(NetMsg::Mode(i)))
                    .bind(&mut ids.mode);
                b.caption(
                    "The network's DHCP server assigns the address, the gateway and the DNS server.",
                )
                .wrap()
                .bind(&mut ids.auto_hint);
                ids.manual = b.column().spacing(2).visible(false).children(|b| {
                    let [fa, fp, fg, fd] = &mut ids.fields;
                    let [ea, ep, eg, ed] = &mut ids.errors;
                    field_row(b, "IP address", "192.168.1.20", 200, fa, ea, None);
                    field_row(b, "Prefix length", "24", 64, fp, ep, Some(&mut ids.netmask));
                    field_row(b, "Gateway", "Optional", 200, fg, eg, None);
                    field_row(b, "DNS server", "Optional", 200, fd, ed, None);
                });
                b.separator();
                b.row()
                    .spacing(16)
                    .min_height(40)
                    .align_items(Align::Center)
                    .children(|b| {
                        b.caption("Saved in /data/etc/net.conf and used again at every start.")
                            .wrap()
                            .fill();
                        b.button("Apply")
                            .primary()
                            .enabled(false)
                            .on_click(Msg::Net(NetMsg::Apply))
                            .bind(&mut ids.apply);
                    });
                b.label("").small().wrap().visible(false).bind(&mut ids.result);
                b.label("")
                    .small()
                    .tone(Tone::Danger)
                    .wrap()
                    .visible(false)
                    .bind(&mut ids.result_error);
                b.caption("").wrap().visible(false).bind(&mut ids.note);
            });
        },
    )
}

/// What the configuration card asks for.
#[derive(Clone, PartialEq)]
enum Want {
    Dhcp,
    Static(conf::Static),
}

pub struct NetPage {
    pub ids: NetIds,
    cx: Context<Msg>,
    watch: Option<net::Watch>,
    resource: Option<Handle>,
    iface: Option<Interface>,
    /// The user changed the mode or a field since the page last followed the interface.
    dirty: bool,
    shown: bool,
    tick: Option<SourceId>,
    /// The last status logged (one line per change, for automated checks).
    logged: String,
}

fn ip(a: Ipv4Addr) -> String {
    format!("{a}")
}

fn mac_text(m: [u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        m[0], m[1], m[2], m[3], m[4], m[5]
    )
}

/// "1.2 MiB", "980 KiB", "312 bytes".
fn bytes_text(b: u64) -> String {
    if b < 1024 {
        format!("{b} bytes")
    } else {
        crate::size_text(b)
    }
}

impl NetPage {
    pub fn new(ids: NetIds, cx: &Context<Msg>) -> NetPage {
        let watch = net::Watch::new().ok();
        if let Some(w) = &watch {
            let _ = cx.watch(w, net::Watch::SIGNAL, |_| Msg::Net(NetMsg::Changed));
        }
        NetPage {
            ids,
            cx: cx.clone(),
            watch,
            resource: vibe_rt::process::take_startup_handle_of_type(vibe_rt::abi::obj::RESOURCE),
            iface: None,
            dirty: false,
            shown: false,
            tick: None,
            logged: String::new(),
        }
    }

    /// First fill (the page is built hidden).
    pub fn init(&mut self, ui: &mut Ui<Msg>) {
        self.refresh(ui);
    }

    pub fn update(&mut self, ui: &mut Ui<Msg>, m: NetMsg) {
        match m {
            NetMsg::Changed => self.refresh(ui),
            NetMsg::Tick => {
                if let Ok(i) = net::interface() {
                    self.traffic(ui, &i);
                }
            }
            NetMsg::Mode(k) => {
                self.dirty = true;
                if k == 1 && ui.text(self.ids.fields[ADDR]).is_empty() {
                    self.prefill(ui);
                }
                self.show_mode(ui, k);
                self.validate(ui);
            }
            NetMsg::Edited => {
                self.dirty = true;
                self.validate(ui);
            }
            NetMsg::Apply => self.apply(ui),
            NetMsg::Glyph(CanvasEvent::Resized(_)) => self.draw_glyph(ui),
            NetMsg::Glyph(_) => {}
        }
    }

    /// The status icon: a node linked to two, in the accent colour while connected.
    pub fn draw_glyph(&mut self, ui: &mut Ui<Msg>) {
        let on = self
            .iface
            .as_ref()
            .is_some_and(|i| i.present && i.link_up && i.addr.is_some());
        ui.draw_canvas(self.ids.glyph, |d| {
            let t = d.theme;
            let color = if on {
                t.colors.accent
            } else {
                t.colors.text_dim
            };
            let size = d.size();
            d.canvas.clear(Color::TRANSPARENT);
            let mut path = vibe_gfx::Path::new();
            path.rounded_rect(8.5, 3.5, 7.0, 5.5, 1.2);
            path.rounded_rect(3.0, 15.0, 7.0, 5.5, 1.2);
            path.rounded_rect(14.0, 15.0, 7.0, 5.5, 1.2);
            path.move_to(12.0, 9.0).line_to(12.0, 12.0);
            path.move_to(6.5, 15.0)
                .line_to(6.5, 12.0)
                .line_to(17.5, 12.0)
                .line_to(17.5, 15.0);
            // The icon set's 24-unit grid and stroke width.
            let k = size.w.min(size.h) as f32 / 24.0;
            vibe_gfx::Rasterizer::new().stroke_path(
                &mut d.canvas,
                &path,
                &vibe_gfx::Transform::scale(k, k),
                1.75 * k,
                color,
            );
        });
    }

    /// The page became shown or hidden, or the window was minimized or restored: the
    /// counters tick only while they can be seen.
    pub fn set_shown(&mut self, ui: &mut Ui<Msg>, shown: bool) {
        self.shown = shown;
        let want = shown && self.iface.as_ref().is_some_and(|i| i.present);
        match (want, self.tick) {
            (true, None) => {
                self.tick = Some(self.cx.every_visible(1000, Msg::Net(NetMsg::Tick)));
                if let Ok(i) = net::interface() {
                    self.traffic(ui, &i);
                }
            }
            (false, Some(t)) => {
                self.cx.cancel(t);
                self.tick = None;
            }
            _ => {}
        }
    }

    fn may_configure(&self) -> bool {
        self.resource.is_some()
            && self
                .iface
                .as_ref()
                .is_some_and(|i| i.present && !i.disabled)
    }

    /// Re-reads the interface (clearing the watch) and shows it.
    fn refresh(&mut self, ui: &mut Ui<Msg>) {
        let i = match &self.watch {
            Some(w) => w.interface(),
            None => net::interface(),
        };
        let Ok(i) = i else { return };
        let ids = &self.ids;
        let (title, caption) = status_text(&i);
        ui.set_text(ids.title, title);
        ui.set_text(ids.caption, &caption);
        ui.set_text(
            ids.method,
            match (i.present && !i.disabled, i.dhcp.is_some()) {
                (false, _) => "",
                (true, true) => "DHCP",
                (true, false) if i.addr.is_some() => "Manual",
                (true, false) => "",
            },
        );
        // Nothing to configure without an adapter: the status card says why.
        ui.set_visible(ids.details, i.present && !i.disabled);
        ui.set_visible(ids.config, i.present && !i.disabled);
        let v = detail_values(&i);
        for (k, text) in v.iter().enumerate() {
            ui.set_text(ids.values[k], text);
        }
        self.traffic(ui, &i);
        let line = format!(
            "settings: network {}: {} | {} | gateway {} | dns {}",
            title.to_ascii_lowercase(),
            ui.text(self.ids.method),
            v[0],
            v[1],
            v[2]
        );
        if line != self.logged {
            println!("{}", line);
            self.logged = line;
        }
        let mode_changed = self.iface.as_ref().map(|o| o.dhcp.is_some()) != Some(i.dhcp.is_some());
        self.iface = Some(i);
        if !self.dirty || mode_changed {
            // Follow the interface until the user starts editing (and when the mode changes
            // under them, e.g. from a terminal).
            self.dirty = false;
            self.sync_form(ui);
        }
        let ok = self.may_configure();
        ui.set_enabled(self.ids.mode, ok);
        for f in self.ids.fields {
            ui.set_enabled(f, ok);
        }
        let note = self.note();
        ui.set_text(self.ids.note, note);
        ui.set_visible(self.ids.note, !note.is_empty());
        self.validate(ui);
        let shown = self.shown;
        self.set_shown(ui, shown);
        self.draw_glyph(ui);
    }

    fn note(&self) -> &'static str {
        let Some(i) = &self.iface else { return "" };
        if self.resource.is_none() && i.present && !i.disabled {
            "Changing the network needs permission: open Settings from the launcher."
        } else {
            ""
        }
    }

    fn traffic(&mut self, ui: &mut Ui<Msg>, i: &Interface) {
        let r = &i.raw;
        ui.set_text(
            self.ids.traffic,
            &format!(
                "Received {} \u{b7} sent {}",
                bytes_text(r.rx_bytes),
                bytes_text(r.tx_bytes)
            ),
        );
    }

    /// The form from the interface: its mode, and its current values as the manual ones.
    fn sync_form(&mut self, ui: &mut Ui<Msg>) {
        let Some(i) = &self.iface else { return };
        let k = if i.dhcp.is_some() || !i.present { 0 } else { 1 };
        ui.set_selected(self.ids.mode, Some(k));
        self.prefill(ui);
        self.show_mode(ui, k);
    }

    fn prefill(&mut self, ui: &mut Ui<Msg>) {
        let Some(i) = &self.iface else { return };
        let (a, p) = i.addr.map_or((String::new(), String::new()), |(a, p)| {
            (ip(a), format!("{p}"))
        });
        ui.set_text(self.ids.fields[ADDR], &a);
        ui.set_text(self.ids.fields[PREFIX], &p);
        ui.set_text(
            self.ids.fields[GATEWAY],
            &i.gateway.map(ip).unwrap_or_default(),
        );
        ui.set_text(
            self.ids.fields[DNS],
            &i.dns.first().copied().map(ip).unwrap_or_default(),
        );
    }

    fn show_mode(&mut self, ui: &mut Ui<Msg>, k: usize) {
        ui.set_visible(self.ids.manual, k == 1);
        ui.set_visible(self.ids.auto_hint, k == 0);
    }

    /// Checks the fields, shows their messages; returns what Apply would do, if valid.
    fn validate(&mut self, ui: &mut Ui<Msg>) -> Option<Want> {
        let manual = ui.selected(self.ids.mode) == Some(1);
        let text: [String; FIELDS] =
            core::array::from_fn(|k| String::from(ui.text(self.ids.fields[k])));
        let mut errs: [Option<&'static str>; FIELDS] = [None; FIELDS];
        let addr = conf::parse_addr(&text[ADDR])
            .map_err(|e| errs[ADDR] = Some(e))
            .ok();
        let prefix = conf::parse_prefix(&text[PREFIX])
            .map_err(|e| errs[PREFIX] = Some(e))
            .ok();
        if let (Some(a), Some(p)) = (addr, prefix)
            && let Err(e) = conf::check_host(a, p)
        {
            errs[ADDR] = Some(e);
        }
        let gateway = match (addr, prefix) {
            (Some(a), Some(p)) => conf::check_gateway(&text[GATEWAY], a, p),
            // Checked against the network once the address and prefix are valid.
            _ => conf::parse_dns(&text[GATEWAY]),
        }
        .map_err(|e| errs[GATEWAY] = Some(e))
        .ok();
        let dns = conf::parse_dns(&text[DNS])
            .map_err(|e| errs[DNS] = Some(e))
            .ok();
        ui.set_text(
            self.ids.netmask,
            &prefix.map_or(String::new(), |p| {
                format!("Netmask {}", conf::fmt_ip(conf::netmask(p)))
            }),
        );
        for k in 0..FIELDS {
            let e = errs[k].filter(|_| manual);
            ui.set_text(self.ids.errors[k], e.unwrap_or(""));
            ui.set_visible(self.ids.errors[k], e.is_some());
        }
        let want = if !manual {
            Some(Want::Dhcp)
        } else if let (Some(a), Some(p), Some(g), Some(d)) = (addr, prefix, gateway, dns) {
            Some(Want::Static(conf::Static {
                addr: a,
                prefix: p,
                gateway: g,
                dns: d.into_iter().collect(),
            }))
        } else {
            None
        };
        let changed = want
            .as_ref()
            .is_some_and(|w| Some(w) != self.current().as_ref());
        ui.set_enabled(self.ids.apply, self.may_configure() && changed);
        want
    }

    /// The interface's configuration in the form's terms (`None`: no address, not DHCP).
    fn current(&self) -> Option<Want> {
        let i = self.iface.as_ref()?;
        if i.dhcp.is_some() {
            return Some(Want::Dhcp);
        }
        let (a, p) = i.addr?;
        Some(Want::Static(conf::Static {
            addr: a.0,
            prefix: p,
            gateway: i.gateway.map(|g| g.0),
            dns: i.dns.iter().take(1).map(|d| d.0).collect(),
        }))
    }

    fn apply(&mut self, ui: &mut Ui<Msg>) {
        // Enter in a field lands here too: only what the enabled button would do.
        let Some(want) = self.validate(ui) else {
            return;
        };
        if !self.may_configure() || Some(&want) == self.current().as_ref() {
            return;
        }
        let Some(res) = &self.resource else { return };
        let c = match &want {
            Want::Dhcp => conf::NetConf::Dhcp,
            Want::Static(s) => conf::NetConf::Static(s.clone()),
        };
        let what = describe(&c);
        let (text, failed) = match net::apply_conf(res, &c) {
            Err(e) => {
                println!("settings: network {} failed: {:?}", what, e);
                (format!("Could not apply it: {}.", net::error_text(e)), true)
            }
            Ok(()) => match net::save_conf(&c) {
                Ok(()) => {
                    println!("settings: network {} applied and saved", what);
                    (
                        String::from("Applied, and saved for the next start."),
                        false,
                    )
                }
                Err(e) => {
                    println!("settings: network {} applied, not saved: {:?}", what, e);
                    let why = if e == Error::NOT_FOUND {
                        "there is no /data disk"
                    } else {
                        "/data cannot be written"
                    };
                    let t =
                        format!("Applied until the next restart: it could not be saved ({why}).");
                    (t, true)
                }
            },
        };
        let (show, hide) = if failed {
            (self.ids.result_error, self.ids.result)
        } else {
            (self.ids.result, self.ids.result_error)
        };
        ui.set_text(show, &text);
        ui.set_visible(show, true);
        ui.set_visible(hide, false);
        // What the interface now does arrives through the watch; until then, Apply is done.
        self.dirty = false;
        ui.set_enabled(self.ids.apply, false);
    }
}

fn describe(c: &conf::NetConf) -> String {
    match c {
        conf::NetConf::Dhcp => String::from("dhcp"),
        conf::NetConf::Static(s) => {
            let mut t = format!("static {}/{}", conf::fmt_ip(s.addr), s.prefix);
            if let Some(g) = s.gateway {
                t.push_str(&format!(" gw {}", conf::fmt_ip(g)));
            }
            for d in &s.dns {
                t.push_str(&format!(" dns {}", conf::fmt_ip(*d)));
            }
            t
        }
    }
}

/// The status card's title and caption.
fn status_text(i: &Interface) -> (&'static str, String) {
    if i.disabled {
        return (
            "Networking is off",
            String::from(
                "Started with net=off: only this computer itself (127.0.0.1) can be reached.",
            ),
        );
    }
    if !i.present {
        return (
            "No network adapter",
            String::from(
                "This computer has no network card. Start it with one (cargo xtask run adds one unless --no-net) to connect.",
            ),
        );
    }
    if !i.link_up {
        return (
            "Disconnected",
            String::from(
                "The network link is down: the cable is unplugged or the link was turned off.",
            ),
        );
    }
    match (i.addr, i.dhcp) {
        (Some(_), Some(_)) if i.lease_secs > 0 => (
            "Connected",
            format!(
                "Wired \u{b7} address assigned by DHCP ({} lease)",
                lease_text(i.lease_secs)
            ),
        ),
        (Some(_), Some(_)) => (
            "Connected",
            String::from("Wired \u{b7} address assigned by DHCP"),
        ),
        (Some(_), None) => ("Connected", String::from("Wired \u{b7} manual address")),
        (None, Some(_)) => (
            "Connecting\u{2026}",
            String::from("Asking the network for an address (DHCP)\u{2026}"),
        ),
        (None, None) => (
            "No address",
            String::from("Choose Automatic, or enter an address below."),
        ),
    }
}

/// Values of [`DETAIL_ROWS`].
fn detail_values(i: &Interface) -> [String; 4] {
    let none = || String::from("None");
    let addr = i.addr.map_or_else(none, |(a, p)| {
        format!(
            "{} / {}  (netmask {})",
            ip(a),
            p,
            conf::fmt_ip(conf::netmask(p))
        )
    });
    let gw = i.gateway.map_or_else(none, ip);
    let dns = if i.dns.is_empty() {
        none()
    } else {
        let v: Vec<String> = i.dns.iter().map(|d| ip(*d)).collect();
        v.join(", ")
    };
    [addr, gw, dns, mac_text(i.mac)]
}

fn lease_text(s: u32) -> String {
    match s {
        0..=119 => format!("{s} s"),
        120..=7199 => format!("{} min", s / 60),
        7200..=172_799 => format!("{} h", s / 3600),
        _ => format!("{} day", s / 86_400),
    }
}
