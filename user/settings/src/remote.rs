//! The Remote Login page: the SSH server (`/bin/sshd`) on and off, its port, how to connect,
//! the host key's fingerprint, and the keys allowed to log in.
//!
//! * **Files are the truth**: `/data/etc/sshd.conf` (rewritten by `vibe_ssh::conf::edit`:
//!   only `enabled`/`port` change, every other byte stays) and `/data/etc/ssh/authorized_keys`
//!   (edited by `vibe_ssh::authorized`, the same line rule sshd applies). Both are written
//!   atomically (`fs::write_atomic`). The boot argument `sshd=` wins over the file and is
//!   shown as such.
//! * **Applied at once, through init** (`vibe_rt::initctl`): the launcher gives Settings a
//!   write-only service-control capability (`apps.conf` flags it `services`). The page
//!   connects at start, draws at once in a "checking" state, and treats a closed channel or
//!   no snapshot within [`CONNECT_DEADLINE_MS`] (a timer in the event loop, never a blocking
//!   wait) as "not managed here". After writing `sshd.conf` it asks init to reload; the
//!   status line only ever shows init's snapshots, so it stays true whoever changed what.
//!   Keys need no reload: sshd reads `authorized_keys` at every connection.
//! * **Never secret**: the host key is read from its `.pub` file only; a private key pasted or
//!   chosen by mistake is refused, cleared from the field and its bytes erased; logs carry
//!   fingerprints, never key lines.
//! * **Live without polling**: init's snapshots arrive on a watched channel, the address in
//!   the "how to connect" line follows the Network page's net watch.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_app::dialogs::{Dialogs, FileDialog, MessageBox};
use vibe_app::{Context, SourceId};
use vibe_crypto::zeroize::Zeroize;
use vibe_rt::abi::signals;
use vibe_rt::initctl::{self, Client, Phase, SshdState, reason};
use vibe_rt::{Error, Handle, fs, net, println};
use vibe_ssh::authorized::{self, AddError, Entry};
use vibe_ssh::conf::{self, SshdConf};
use vibe_ssh::keys::Skipped;
use vibe_ui::*;

use crate::Msg;
use crate::pages::page;

pub const AUTHORIZED_KEYS: &str = "/data/etc/ssh/authorized_keys";
pub const HOST_KEY_PUB: &str = "/data/etc/ssh/host_ed25519_key.pub";
/// How long the page waits for init's first snapshot before saying it is not managed here.
pub const CONNECT_DEADLINE_MS: u64 = 2000;
/// Largest public key file read from the file chooser.
const PUB_FILE_MAX: usize = 16 * 1024;

#[derive(Clone)]
pub enum RemoteMsg {
    /// init's channel is readable or closed.
    Control,
    /// No snapshot in time.
    ConnectDeadline,
    Toggle(bool),
    ToggleAnswer(Option<usize>),
    PortEdited,
    ApplyPort,
    PortAnswer(Option<usize>),
    AddEdited,
    Add,
    Choose,
    Chosen(Option<String>),
    Remove(usize),
    RemoveAnswer(Option<usize>),
}

#[derive(Default)]
pub struct RemoteIds {
    status: WidgetId,
    status_error: WidgetId,
    switch: WidgetId,
    forced: WidgetId,
    connect_row: WidgetId,
    connect: WidgetId,
    sessions_row: WidgetId,
    sessions: WidgetId,
    port_field: WidgetId,
    port_apply: WidgetId,
    port_error: WidgetId,
    port_note: WidgetId,
    host_fp: WidgetId,
    host_note: WidgetId,
    keys_box: WidgetId,
    nokeys: WidgetId,
    add_field: WidgetId,
    add_button: WidgetId,
    choose_button: WidgetId,
    add_result: WidgetId,
    add_error: WidgetId,
    note: WidgetId,
}

fn msg(m: RemoteMsg) -> Msg {
    Msg::Remote(m)
}

pub fn build(b: &mut Builder<'_, Msg>, ids: &mut RemoteIds) -> WidgetId {
    page(
        b,
        "Remote Login",
        "Lets another computer open a shell here over SSH, with a key you have authorized. Changes apply at once.",
        |b| {
            b.card().spacing(10).children(|b| {
                b.row()
                    .spacing(14)
                    .min_height(44)
                    .align_items(Align::Center)
                    .children(|b| {
                        b.icon(Icon::Terminal, 32).tone(Tone::Accent);
                        b.column().spacing(2).fill().children(|b| {
                            b.heading("Remote Login");
                            b.caption("Checking\u{2026}").wrap().bind(&mut ids.status);
                            b.label("")
                                .small()
                                .tone(Tone::Danger)
                                .wrap()
                                .visible(false)
                                .bind(&mut ids.status_error);
                        });
                        b.switch(false)
                            .enabled(false)
                            .on_toggle(|on| msg(RemoteMsg::Toggle(on)))
                            .bind(&mut ids.switch);
                    });
                b.caption("").wrap().visible(false).bind(&mut ids.forced);
                b.caption("").wrap().visible(false).bind(&mut ids.note);
                ids.connect_row = b.column().spacing(0).visible(false).children(|b| {
                    b.separator();
                    b.row()
                        .spacing(16)
                        .min_height(30)
                        .align_items(Align::Center)
                        .children(|b| {
                            b.label("To connect").dim().width(120);
                            b.label("").mono().fill().bind(&mut ids.connect);
                        });
                    ids.sessions_row =
                        b.row()
                            .spacing(16)
                            .min_height(26)
                            .visible(false)
                            .children(|b| {
                                b.label("Open sessions").dim().width(120);
                                b.label("").fill().bind(&mut ids.sessions);
                            });
                });
            });
            b.card().spacing(10).children(|b| {
                b.heading("Authorized keys");
                b.caption(
                    "Only these keys can log in (ssh-ed25519). There are no passwords. \
                     Removing a key does not end sessions already open with it.",
                )
                .wrap();
                ids.keys_box = b.column().spacing(0).children(|_| {});
                ids.nokeys = b
                    .row()
                    .spacing(10)
                    .visible(false)
                    .align_items(Align::Center)
                    .children(|b| {
                        b.icon(Icon::Warning, 18).tone(Tone::Warning);
                        b.label("Remote Login is on, but no key is authorized: nobody can log in.")
                            .wrap()
                            .fill();
                    });
                b.separator();
                b.label("Add a key");
                b.row()
                    .spacing(10)
                    .align_items(Align::Center)
                    .children(|b| {
                        b.text_field("")
                            .placeholder("Paste a public key: ssh-ed25519 AAAA\u{2026} name")
                            .fill()
                            .on_change(msg(RemoteMsg::AddEdited))
                            .on_submit(msg(RemoteMsg::Add))
                            .bind(&mut ids.add_field);
                        b.button("Add")
                            .primary()
                            .enabled(false)
                            .on_click(msg(RemoteMsg::Add))
                            .bind(&mut ids.add_button);
                    });
                b.row().children(|b| {
                    b.caption("Or choose the .pub file of a key (never the private one).")
                        .wrap()
                        .fill();
                    b.button("Choose File\u{2026}")
                        .icon(Icon::Folder)
                        .on_click(msg(RemoteMsg::Choose))
                        .bind(&mut ids.choose_button);
                });
                b.label("")
                    .small()
                    .wrap()
                    .visible(false)
                    .bind(&mut ids.add_result);
                b.label("")
                    .small()
                    .tone(Tone::Danger)
                    .wrap()
                    .visible(false)
                    .bind(&mut ids.add_error);
            });
            b.card().spacing(8).children(|b| {
                b.heading("Port");
                b.row()
                    .spacing(16)
                    .min_height(36)
                    .align_items(Align::Center)
                    .children(|b| {
                        b.label("Port").width(120);
                        b.text_field("")
                            .placeholder("22")
                            .width(90)
                            .on_change(msg(RemoteMsg::PortEdited))
                            .on_submit(msg(RemoteMsg::ApplyPort))
                            .bind(&mut ids.port_field);
                        b.button("Apply")
                            .enabled(false)
                            .on_click(msg(RemoteMsg::ApplyPort))
                            .bind(&mut ids.port_apply);
                        b.spacer();
                    });
                b.label("")
                    .small()
                    .tone(Tone::Danger)
                    .wrap()
                    .visible(false)
                    .bind(&mut ids.port_error);
                b.caption("Changing the port restarts the server: open remote sessions end.")
                    .wrap()
                    .bind(&mut ids.port_note);
            });
            b.card().spacing(8).children(|b| {
                b.heading("Host key");
                b.row()
                    .spacing(16)
                    .min_height(28)
                    .align_items(Align::Center)
                    .children(|b| {
                        b.label("Fingerprint").dim().width(120);
                        b.label("").mono().wrap().fill().bind(&mut ids.host_fp);
                    });
                b.caption("").wrap().bind(&mut ids.host_note);
            });
        },
    )
}

/// Whether init manages the server for this page.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Managed {
    Checking,
    Yes,
    /// No capability (not started from the launcher).
    NoCapability,
    /// init did not answer, or closed the channel.
    NoAnswer,
}

/// The settings file as the page last read it.
enum ConfFile {
    Missing,
    Ok(String, SshdConf),
    /// Unreadable, too large, not UTF-8, or refused by sshd's parser.
    Bad(String),
}

/// `authorized_keys` as the page last read it.
enum KeysFile {
    Ok(String),
    Bad(&'static str),
}

/// What a confirmation is about.
#[derive(Clone, Copy)]
enum Pending {
    Off,
    Port(u16),
    Remove(usize),
}

pub struct RemotePage {
    pub ids: RemoteIds,
    cx: Context<Msg>,
    cap: Option<Handle>,
    client: Option<Client>,
    watch: Option<SourceId>,
    /// The one-shot "no snapshot in time" timer.
    deadline: Option<SourceId>,
    managed: Managed,
    state: Option<SshdState>,
    conf: ConfFile,
    keys: KeysFile,
    /// The rows shown: (line, raw text) of each entry, to remove exactly what was shown.
    rows: Vec<(usize, String)>,
    pending: Option<Pending>,
    /// The last status logged (one line per change, for automated checks).
    logged: String,
    logged_fp: String,
}

impl RemotePage {
    pub fn new(ids: RemoteIds, cx: &Context<Msg>) -> RemotePage {
        RemotePage {
            ids,
            cx: cx.clone(),
            cap: initctl::take_startup(),
            client: None,
            watch: None,
            deadline: None,
            managed: Managed::Checking,
            state: None,
            conf: ConfFile::Missing,
            keys: KeysFile::Ok(String::new()),
            rows: Vec::new(),
            pending: None,
            logged: String::new(),
            logged_fp: String::new(),
        }
    }

    /// Connects to init (the first snapshot arrives through the event loop) and fills the
    /// page from the files.
    pub fn init(&mut self, ui: &mut Ui<Msg>) {
        self.connect();
        self.refresh(ui);
    }

    fn connect(&mut self) {
        let Some(cap) = &self.cap else {
            println!("settings: remote login: not managed here (no capability)");
            self.managed = Managed::NoCapability;
            return;
        };
        match Client::connect(cap) {
            Ok(c) => {
                self.watch = self
                    .cx
                    .watch(&c, signals::READABLE | signals::PEER_CLOSED, |_| {
                        msg(RemoteMsg::Control)
                    })
                    .ok();
                self.client = Some(c);
                self.managed = Managed::Checking;
                // The event loop's clock (`Ui::after` counts from the first event).
                self.deadline = Some(
                    self.cx
                        .every(CONNECT_DEADLINE_MS, msg(RemoteMsg::ConnectDeadline)),
                );
            }
            Err(e) => {
                println!("settings: remote login: cannot reach init ({:?})", e);
                self.managed = Managed::NoAnswer;
            }
        }
    }

    fn disconnect(&mut self) {
        if let Some(w) = self.watch.take() {
            self.cx.cancel(w);
        }
        self.client = None;
        self.state = None;
        self.managed = Managed::NoAnswer;
    }

    /// Re-reads the files (the page became visible, or after a change).
    pub fn refresh(&mut self, ui: &mut Ui<Msg>) {
        self.conf = read_conf();
        self.keys = read_keys();
        self.show(ui);
        self.sync_port(ui);
        self.show_keys(ui);
        self.show_host_key(ui);
    }

    /// The network changed: the address in the "to connect" line.
    pub fn net_changed(&mut self, ui: &mut Ui<Msg>) {
        self.show(ui);
    }

    pub fn update(&mut self, ui: &mut Ui<Msg>, dialogs: &mut Dialogs<Msg>, m: RemoteMsg) {
        match m {
            RemoteMsg::Control => self.read_control(ui),
            RemoteMsg::ConnectDeadline => {
                if let Some(d) = self.deadline.take() {
                    self.cx.cancel(d);
                }
                if self.managed == Managed::Checking {
                    println!("settings: remote login: no answer from init");
                    self.disconnect();
                    self.show(ui);
                }
            }
            RemoteMsg::Toggle(on) => self.toggle(ui, dialogs, on),
            RemoteMsg::ToggleAnswer(a) => {
                if matches!(self.pending.take(), Some(Pending::Off)) && a == Some(0) {
                    self.apply(ui, Some(false), None);
                } else {
                    self.show(ui);
                }
            }
            RemoteMsg::PortEdited => {
                self.check_port(ui);
            }
            RemoteMsg::ApplyPort => self.apply_port(ui, dialogs),
            RemoteMsg::PortAnswer(a) => {
                if let Some(Pending::Port(p)) = self.pending.take()
                    && a == Some(0)
                {
                    self.apply(ui, None, Some(p));
                }
            }
            RemoteMsg::AddEdited => {
                let empty = ui.text(self.ids.add_field).trim().is_empty();
                ui.set_enabled(self.ids.add_button, !empty && self.keys_editable());
                ui.set_visible(self.ids.add_error, false);
            }
            RemoteMsg::Add => {
                let text = String::from(ui.text(self.ids.add_field));
                let private = authorized::looks_private(&text);
                let mut bytes = text.into_bytes();
                if private {
                    ui.set_text(self.ids.add_field, "");
                }
                let ok = self.add_key(ui, &bytes);
                bytes.zeroize();
                if ok {
                    ui.set_text(self.ids.add_field, "");
                    ui.set_enabled(self.ids.add_button, false);
                }
            }
            RemoteMsg::Choose => dialogs.file(
                ui,
                FileDialog::open()
                    .title("Choose a Public Key")
                    .filter("Public keys", &["pub"]),
                |p| msg(RemoteMsg::Chosen(p)),
            ),
            RemoteMsg::Chosen(Some(path)) => self.add_file(ui, &path),
            RemoteMsg::Chosen(None) => {}
            RemoteMsg::Remove(k) => {
                let Some((_, raw)) = self.rows.get(k) else {
                    return;
                };
                let what = row_title(raw);
                let mut text = format!("{what} will no longer be able to log in.");
                if self.state.is_some_and(|s| s.conns > 0) {
                    text.push_str(
                        " Sessions already open with it stay open: turn Remote Login off and on to close them.",
                    );
                }
                self.pending = Some(Pending::Remove(k));
                dialogs.message(
                    ui,
                    MessageBox::new("Remove this key?", &text)
                        .icon(Icon::Warning)
                        .destructive("Remove")
                        .cancel("Cancel"),
                    |a| msg(RemoteMsg::RemoveAnswer(a)),
                );
            }
            RemoteMsg::RemoveAnswer(a) => {
                if let Some(Pending::Remove(k)) = self.pending.take()
                    && a == Some(0)
                {
                    self.remove_key(ui, k);
                }
            }
        }
    }

    fn read_control(&mut self, ui: &mut Ui<Msg>) {
        let Some(c) = &self.client else { return };
        match c.latest() {
            Ok(Some(s)) => {
                if let Some(d) = self.deadline.take() {
                    self.cx.cancel(d);
                }
                let first = self.managed != Managed::Yes;
                self.managed = Managed::Yes;
                let was_running = self.state.is_some_and(|o| o.phase == Phase::Running);
                self.state = Some(s);
                if first || (!was_running && s.phase == Phase::Running) {
                    // A first start writes the host key; the file may have been edited.
                    self.refresh(ui);
                } else {
                    self.show(ui);
                }
            }
            Ok(None) => {}
            Err(_) => {
                println!("settings: remote login: init closed the control channel");
                self.disconnect();
                self.show(ui);
            }
        }
    }

    /// What the file (and the boot argument) ask for: (enabled, port).
    fn wanted(&self) -> Option<(bool, u16)> {
        let mut c = match &self.conf {
            ConfFile::Ok(_, c) => *c,
            ConfFile::Missing => SshdConf::default(),
            ConfFile::Bad(_) => return None,
        };
        if let Some(b) = self.boot()
            && c.apply_boot(b).is_err()
        {
            return None;
        }
        Some((c.enabled, c.port))
    }

    /// The `sshd=` boot argument, if one is given (and showable).
    fn boot(&self) -> Option<&str> {
        self.state.as_ref().and_then(|s| s.boot.value())
    }

    fn file_conf(&self) -> SshdConf {
        match &self.conf {
            ConfFile::Ok(_, c) => *c,
            _ => SshdConf::default(),
        }
    }

    fn may_manage(&self) -> bool {
        self.managed == Managed::Yes && !matches!(self.conf, ConfFile::Bad(_))
    }

    /// Whether the boot argument decides on/off (and the port, for `sshd=PORT`).
    fn forced(&self) -> (bool, bool) {
        match self.state.as_ref().map(|s| s.boot) {
            Some(b) if b.present => {
                // `sshd=0`/`sshd=1` are off/on, any other number is a port.
                let port = b
                    .value()
                    .is_some_and(|v| v != "0" && v != "1" && v.parse::<u16>().is_ok());
                (true, port)
            }
            _ => (false, false),
        }
    }

    /// Status line, switch, forced note, "to connect", sessions, the note at the bottom.
    fn show(&mut self, ui: &mut Ui<Msg>) {
        let (forced_on_off, forced_port) = self.forced();
        let wanted = self.wanted();
        let (status, error) = self.status_text(wanted);
        ui.set_text(self.ids.status, &status);
        ui.set_visible(self.ids.status_error, !error.is_empty());
        ui.set_text(self.ids.status_error, &error);
        let on = wanted.is_some_and(|w| w.0);
        ui.set_checked(self.ids.switch, on);
        ui.set_enabled(self.ids.switch, self.may_manage() && !forced_on_off);
        let forced = if forced_on_off {
            let v = self.boot().unwrap_or("");
            let shown = if v.is_empty() { "sshd" } else { v };
            format!(
                "Set by the boot argument sshd={shown}, which wins over this page for this start. \
                 Changes here are saved for starts without it."
            )
        } else {
            String::new()
        };
        ui.set_text(self.ids.forced, &forced);
        ui.set_visible(self.ids.forced, forced_on_off);
        // How to connect: while it is meant to be on.
        let st = self.state;
        let running = st.is_some_and(|s| s.phase == Phase::Running);
        ui.set_visible(self.ids.connect_row, on && self.managed == Managed::Yes);
        let port = st
            .filter(|s| s.phase == Phase::Running && s.port != 0)
            .map(|s| s.port)
            .or(wanted.map(|w| w.1))
            .unwrap_or(conf::DEFAULT_PORT);
        let addr = net::interface()
            .ok()
            .filter(|i| i.present && !i.disabled && i.link_up)
            .and_then(|i| i.addr.map(|(a, _)| a));
        let line = match addr {
            Some(a) if port == 22 => format!("ssh vibe@{a}"),
            Some(a) => format!("ssh -p {port} vibe@{a}"),
            None => String::from("No network address: connect the network first."),
        };
        ui.set_text(self.ids.connect, &line);
        let conns = st.map_or(0, |s| s.conns);
        ui.set_visible(self.ids.sessions_row, running);
        ui.set_text(
            self.ids.sessions,
            &match conns {
                0 => String::from("None"),
                1 => String::from("1 remote session"),
                n => format!("{n} remote sessions"),
            },
        );
        // Port controls.
        ui.set_enabled(self.ids.port_field, self.may_manage() && !forced_port);
        let note = match self.managed {
            Managed::NoCapability => {
                "Turning Remote Login on or off needs permission: open Settings from the launcher. Keys can still be managed here."
            }
            Managed::NoAnswer => {
                "Remote Login cannot be managed here: the system did not answer. Keys can still be managed here."
            }
            _ => "",
        };
        ui.set_text(self.ids.note, note);
        ui.set_visible(self.ids.note, !note.is_empty());
        self.check_port(ui);
        self.show_nokeys(ui);
        let log = format!(
            "settings: remote login {} | {}{}",
            status.to_ascii_lowercase(),
            if on { "on" } else { "off" },
            if running {
                format!(" | {line} | sessions {conns}")
            } else {
                String::new()
            }
        );
        if log != self.logged {
            println!("{}", log);
            self.logged = log;
        }
    }

    /// The status line and, for a failure, the reason (red).
    fn status_text(&self, wanted: Option<(bool, u16)>) -> (String, String) {
        let s = String::from;
        if let ConfFile::Bad(why) = &self.conf {
            return (
                s("Cannot read its settings"),
                format!(
                    "{}: {}. Fix or remove the file to manage Remote Login here.",
                    conf::PATH,
                    why
                ),
            );
        }
        let Some(st) = self.state.filter(|_| self.managed == Managed::Yes) else {
            return match self.managed {
                Managed::Checking => (s("Checking\u{2026}"), String::new()),
                _ => match wanted {
                    Some((true, p)) => {
                        (format!("Set to start at boot, on port {p}"), String::new())
                    }
                    _ => (s("Off"), String::new()),
                },
            };
        };
        let want_on = wanted.is_some_and(|w| w.0);
        match st.phase {
            Phase::Off if self.forced().0 && !want_on => (
                s("Off: turned off by the boot argument for this start"),
                String::new(),
            ),
            Phase::Off => (s("Off"), String::new()),
            Phase::Starting if want_on => (s("Starting\u{2026}"), String::new()),
            Phase::Starting | Phase::Stopping if !want_on => {
                (s("Turning off\u{2026}"), String::new())
            }
            Phase::Starting | Phase::Stopping => {
                (s("Applying the new settings\u{2026}"), String::new())
            }
            Phase::Running if st.port != 0 => {
                (format!("On: listening on port {}", st.port), String::new())
            }
            Phase::Running => (s("On"), String::new()),
            Phase::Failed => (s("Could not start"), self.failure_text(&st)),
            Phase::Restarting => (
                s("Stopped unexpectedly"),
                format!(
                    "The server ended (exit code {}); it starts again in {} s.",
                    st.exit_code, st.retry_secs
                ),
            ),
            Phase::GaveUp => (
                s("Stopped"),
                format!(
                    "The server crashed {} times in a row and is not restarted. Turn Remote Login off and on to try again.",
                    st.restarts
                ),
            ),
            Phase::Unavailable => (
                s("Not available"),
                s("The SSH server program (/bin/sshd) could not be started."),
            ),
        }
    }

    fn failure_text(&self, st: &SshdState) -> String {
        let arg = st.reason_arg;
        match st.reason {
            reason::CONF_LINE => {
                let detail = match &self.conf {
                    ConfFile::Ok(text, _) => conf::SshdConf::from_file(text).err(),
                    _ => None,
                };
                match detail {
                    Some(e) => format!("{}: {}.", conf::PATH, e),
                    None => format!("Line {arg} of {} is not valid.", conf::PATH),
                }
            }
            reason::CONF_UNREADABLE => format!("{} cannot be read.", conf::PATH),
            reason::BOOT_ARG => {
                String::from("The boot argument sshd= is not on, off or a port number.")
            }
            reason::NO_ENTROPY => String::from(
                "This computer has no source of random numbers (a virtio-rng device), which SSH keys need.",
            ),
            reason::HOST_KEY_CORRUPT => String::from(
                "The host key file is damaged. Remove /data/etc/ssh/host_ed25519_key to make a new key (clients will then warn that the key changed).",
            ),
            reason::HOST_KEY_UNREADABLE => String::from("The host key file cannot be read."),
            reason::HOST_KEY_WRITE => {
                String::from("The host key cannot be saved: is a /data disk attached and writable?")
            }
            reason::PORT_IN_USE => format!("Port {arg} is already in use by another program."),
            reason::LISTEN_FAILED => format!("It cannot listen on port {arg}."),
            reason::ARGUMENTS => String::from("It was started with bad arguments."),
            _ if st.exit_code == 2 => String::from("Its settings are not valid."),
            _ => format!("It refused to start (exit code {}).", st.exit_code),
        }
    }

    fn toggle(&mut self, ui: &mut Ui<Msg>, dialogs: &mut Dialogs<Msg>, on: bool) {
        if !self.may_manage() || self.forced().0 {
            self.show(ui);
            return;
        }
        let conns = self.state.map_or(0, |s| s.conns);
        if !on && conns > 0 {
            // Back to "on" until confirmed.
            ui.set_checked(self.ids.switch, true);
            self.pending = Some(Pending::Off);
            let text = format!(
                "{} open: turning Remote Login off closes {}.",
                sessions_text(conns),
                if conns == 1 { "it" } else { "them" }
            );
            dialogs.message(
                ui,
                MessageBox::new("Turn off Remote Login?", &text)
                    .icon(Icon::Warning)
                    .destructive("Turn Off")
                    .cancel("Cancel"),
                |a| msg(RemoteMsg::ToggleAnswer(a)),
            );
            return;
        }
        self.apply(ui, Some(on), None);
    }

    /// The port typed, if valid; shows its error and enables Apply.
    fn check_port(&mut self, ui: &mut Ui<Msg>) -> Option<u16> {
        let t = String::from(ui.text(self.ids.port_field).trim());
        let p = t.parse::<u16>().ok().filter(|&p| p != 0);
        let err = !t.is_empty() && p.is_none();
        ui.set_text(
            self.ids.port_error,
            if err {
                "Enter a port number from 1 to 65535."
            } else {
                ""
            },
        );
        ui.set_visible(self.ids.port_error, err);
        let changed = p.is_some_and(|p| p != self.file_conf().port);
        ui.set_enabled(
            self.ids.port_apply,
            changed && self.may_manage() && !self.forced().1,
        );
        p
    }

    /// The field from the file (or the boot argument's port).
    fn sync_port(&mut self, ui: &mut Ui<Msg>) {
        let p = match (self.forced().1, self.wanted()) {
            (true, Some((_, p))) => p,
            _ => self.file_conf().port,
        };
        ui.set_text(self.ids.port_field, &format!("{p}"));
        self.check_port(ui);
    }

    fn apply_port(&mut self, ui: &mut Ui<Msg>, dialogs: &mut Dialogs<Msg>) {
        let Some(p) = self.check_port(ui) else { return };
        if p == self.file_conf().port || !self.may_manage() || self.forced().1 {
            return;
        }
        let conns = self.state.map_or(0, |s| s.conns);
        if conns > 0 && self.wanted().is_some_and(|w| w.0) {
            self.pending = Some(Pending::Port(p));
            let text = format!(
                "The server restarts on port {p}: {} open will be closed.",
                sessions_text(conns)
            );
            dialogs.message(
                ui,
                MessageBox::new("Change the port?", &text)
                    .icon(Icon::Warning)
                    .destructive("Change Port")
                    .cancel("Cancel"),
                |a| msg(RemoteMsg::PortAnswer(a)),
            );
            return;
        }
        self.apply(ui, None, Some(p));
    }

    /// Writes `sshd.conf` with the change, then asks init to apply it.
    fn apply(&mut self, ui: &mut Ui<Msg>, enabled: Option<bool>, port: Option<u16>) {
        let text = match &self.conf {
            ConfFile::Ok(t, _) => t.clone(),
            ConfFile::Missing => String::new(),
            ConfFile::Bad(_) => return,
        };
        let edit = conf::Edit { enabled, port };
        let what = match (enabled, port) {
            (Some(true), _) => String::from("on"),
            (Some(false), _) => String::from("off"),
            (None, Some(p)) => format!("port {p}"),
            _ => String::new(),
        };
        let result = conf::edit(&text, edit)
            .map_err(|e| format!("{}: {}", conf::PATH, e))
            .and_then(|out| {
                fs::write_atomic(conf::PATH, out.as_bytes()).map_err(|e| {
                    if e == Error::NOT_FOUND || !fs::exists("/data") {
                        String::from("There is no /data disk to save the setting on.")
                    } else {
                        format!(
                            "{} cannot be written ({}).",
                            conf::PATH,
                            vibe_app::dialogs::describe(e)
                        )
                    }
                })
            });
        match result {
            Ok(()) => {
                println!("settings: remote login {} requested", what);
                if let Some(c) = &self.client
                    && let Err(e) = c.reload_sshd()
                {
                    println!("settings: remote login: reload not sent ({:?})", e);
                }
                ui.set_visible(self.ids.port_error, false);
            }
            Err(why) => {
                println!("settings: remote login {} failed: {}", what, why);
                ui.set_text(self.ids.port_error, &why);
                ui.set_visible(self.ids.port_error, true);
            }
        }
        self.conf = read_conf();
        self.show(ui);
        self.sync_port(ui);
    }

    fn keys_editable(&self) -> bool {
        matches!(self.keys, KeysFile::Ok(_))
    }

    fn usable_keys(&self) -> usize {
        match &self.keys {
            KeysFile::Ok(t) => authorized::entries(t)
                .iter()
                .filter(|e| e.key.is_ok())
                .count(),
            KeysFile::Bad(_) => 0,
        }
    }

    fn show_nokeys(&mut self, ui: &mut Ui<Msg>) {
        let on = self.wanted().is_some_and(|w| w.0)
            || self.state.is_some_and(|s| s.phase == Phase::Running);
        let none = on && self.usable_keys() == 0;
        ui.set_visible(self.ids.nokeys, none);
    }

    /// Rebuilds the key rows from the file.
    fn show_keys(&mut self, ui: &mut Ui<Msg>) {
        let mut rows = Vec::new();
        let ids_box = self.ids.keys_box;
        let editable = self.keys_editable();
        let (text, bad) = match &self.keys {
            KeysFile::Ok(t) => (t.as_str(), None),
            KeysFile::Bad(why) => ("", Some(*why)),
        };
        let list = authorized::entries(text);
        ui.rebuild(ids_box, |b| {
            if let Some(why) = bad {
                b.label(why).tone(Tone::Danger).small().wrap();
                return;
            }
            if list.is_empty() {
                b.label("No keys yet: add one below.").dim();
                return;
            }
            for (k, e) in list.iter().enumerate() {
                if k > 0 {
                    b.separator();
                }
                key_row(b, k, e, editable);
                rows.push((e.line, String::from(e.raw)));
            }
        });
        self.rows = rows;
        ui.set_enabled(
            self.ids.add_button,
            editable && !ui.text(self.ids.add_field).trim().is_empty(),
        );
        ui.set_enabled(self.ids.add_field, editable);
        ui.set_enabled(self.ids.choose_button, editable);
        self.show_nokeys(ui);
    }

    fn show_host_key(&mut self, ui: &mut Ui<Msg>) {
        let fp = read_capped(HOST_KEY_PUB, 4096)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .and_then(|t| {
                let l = t.lines().next().map(str::trim).unwrap_or("");
                vibe_ssh::keys::parse_public_line(l).ok()
            })
            .map(|k| vibe_ssh::keys::fingerprint(&k));
        let (text, note) = match &fp {
            Some(f) => (
                f.as_str(),
                "ED25519. Check that ssh shows this fingerprint the first time you connect: then you know it is this computer.",
            ),
            None if fs::exists(HOST_KEY_PUB) => {
                ("Unreadable", "The public host key file cannot be read.")
            }
            None => (
                "Not created yet",
                "The host key is created when the server first starts.",
            ),
        };
        ui.set_text(self.ids.host_fp, text);
        ui.set_text(self.ids.host_note, note);
        if let Some(f) = fp
            && f != self.logged_fp
        {
            println!("settings: remote host key {}", f);
            self.logged_fp = f;
        }
    }

    fn result(&mut self, ui: &mut Ui<Msg>, ok: Option<&str>, err: Option<&str>) {
        ui.set_text(self.ids.add_result, ok.unwrap_or(""));
        ui.set_visible(self.ids.add_result, ok.is_some());
        ui.set_text(self.ids.add_error, err.unwrap_or(""));
        ui.set_visible(self.ids.add_error, err.is_some());
    }

    /// Adds a key line given as bytes (pasted or read from a file); never logs or keeps them.
    fn add_key(&mut self, ui: &mut Ui<Msg>, bytes: &[u8]) -> bool {
        self.keys = read_keys();
        let KeysFile::Ok(file) = &self.keys else {
            self.show_keys(ui);
            return false;
        };
        let Ok(input) = core::str::from_utf8(bytes) else {
            self.result(ui, None, Some("This is not a text public key line."));
            return false;
        };
        let added = authorized::add(file, input).and_then(|out| {
            let (key, _) = authorized::check_new(input)?;
            Ok((out, vibe_ssh::keys::fingerprint(&key)))
        });
        let ok = match added {
            Ok((out, fp)) => match write_keys(&out) {
                Ok(()) => {
                    println!("settings: remote key added {}", fp);
                    self.result(ui, Some(&format!("Added {fp}.")), None);
                    true
                }
                Err(why) => {
                    self.result(ui, None, Some(why));
                    false
                }
            },
            Err(e) => {
                if e == AddError::PrivateKey {
                    println!("settings: remote key refused: a private key (not kept)");
                } else {
                    println!("settings: remote key refused: {:?}", e);
                }
                self.result(ui, None, Some(&format!("{e}")));
                false
            }
        };
        self.keys = read_keys();
        self.show_keys(ui);
        ok
    }

    fn add_file(&mut self, ui: &mut Ui<Msg>, path: &str) {
        match read_capped(path, PUB_FILE_MAX) {
            Ok(mut b) => {
                // A file of several lines but one key (a trailing newline) is fine.
                let n = b
                    .iter()
                    .rposition(|c| !c.is_ascii_whitespace())
                    .map_or(0, |i| i + 1);
                self.add_key(ui, &b[..n]);
                b.zeroize();
            }
            Err(Error::TOO_BIG) => {
                self.result(ui, None, Some("This file is too large to be a public key."))
            }
            Err(e) => {
                let t = format!("Cannot read it ({}).", vibe_app::dialogs::describe(e));
                self.result(ui, None, Some(&t));
            }
        }
    }

    fn remove_key(&mut self, ui: &mut Ui<Msg>, k: usize) {
        let Some((line, raw)) = self.rows.get(k).cloned() else {
            return;
        };
        self.keys = read_keys();
        let KeysFile::Ok(file) = &self.keys else {
            self.show_keys(ui);
            return;
        };
        match authorized::remove(file, line, &raw) {
            Some(out) => match write_keys(&out) {
                Ok(()) => {
                    let fp = authorized::entries(&raw)
                        .first()
                        .and_then(Entry::fingerprint)
                        .unwrap_or_else(|| format!("line {line}"));
                    println!("settings: remote key removed {}", fp);
                    self.result(ui, Some("Removed."), None);
                }
                Err(why) => self.result(ui, None, Some(why)),
            },
            None => self.result(
                ui,
                None,
                Some("The file changed in the meantime: here is what it holds now."),
            ),
        }
        self.keys = read_keys();
        self.show_keys(ui);
    }
}

fn sessions_text(n: u16) -> String {
    if n == 1 {
        String::from("1 remote session is")
    } else {
        format!("{n} remote sessions are")
    }
}

/// Printable, bounded text from the file (comments can hold anything).
fn shown(s: &str, max: usize) -> String {
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i >= max {
            out.push('\u{2026}');
            break;
        }
        out.push(if c.is_control() { '\u{fffd}' } else { c });
    }
    out
}

/// A row's name in messages: its comment, else its type.
fn row_title(raw: &str) -> String {
    let e = authorized::entries(raw);
    let Some(e) = e.first() else {
        return String::from("This key");
    };
    match (e.key.is_ok(), e.comment()) {
        (true, c) if !c.is_empty() => format!("\u{201c}{}\u{201d}", shown(c, 40)),
        (true, _) => String::from("This key"),
        (false, _) => format!("Line {}", e.line),
    }
}

fn key_row(b: &mut Builder<'_, Msg>, k: usize, e: &Entry<'_>, editable: bool) {
    b.row()
        .spacing(12)
        .min_height(48)
        .align_items(Align::Center)
        .children(|b| {
            let ok = e.key.is_ok();
            b.icon(if ok { Icon::Lock } else { Icon::Warning }, 20)
                .tone(if ok { Tone::Accent } else { Tone::Warning });
            b.column().spacing(2).fill().children(|b| match &e.key {
                Ok(_) => {
                    let c = e.comment();
                    let title = if c.is_empty() {
                        String::from("Key without a name")
                    } else {
                        shown(c, 60)
                    };
                    b.label(&title);
                    b.label(&e.fingerprint().unwrap_or_default())
                        .small()
                        .dim()
                        .mono();
                }
                Err(why) => {
                    let ty = shown(e.key_type(), 24);
                    b.label(&format!("Line {}: {}", e.line, ty));
                    b.label(&format!("Refused by the server: {}.", skipped_text(*why)))
                        .small()
                        .tone(Tone::Danger)
                        .wrap();
                }
            });
            b.button("Remove")
                .enabled(editable)
                .on_click(msg(RemoteMsg::Remove(k)));
        });
}

fn skipped_text(s: Skipped) -> &'static str {
    match s {
        Skipped::Options => "key options are not supported",
        Skipped::UnsupportedType => "only ssh-ed25519 keys are supported",
        Skipped::Malformed => "not a valid key",
        Skipped::TooMany => "more than 64 keys",
    }
}

/// Reads at most `max` bytes: `TOO_BIG` beyond.
fn read_capped(path: &str, max: usize) -> Result<Vec<u8>, Error> {
    let f = fs::File::open(path)?;
    let mut v = alloc::vec![0u8; max + 1];
    let mut n = 0;
    while n < v.len() {
        match f.read(&mut v[n..])? {
            0 => break,
            k => n += k,
        }
    }
    if n > max {
        v.zeroize();
        return Err(Error::TOO_BIG);
    }
    v.truncate(n);
    Ok(v)
}

fn read_conf() -> ConfFile {
    match read_capped(conf::PATH, conf::MAX_LEN) {
        Err(Error::NOT_FOUND) => ConfFile::Missing,
        Err(Error::TOO_BIG) => ConfFile::Bad(String::from("larger than 4 KiB")),
        Err(e) => ConfFile::Bad(String::from(vibe_app::dialogs::describe(e))),
        Ok(b) => match String::from_utf8(b) {
            Err(_) => ConfFile::Bad(String::from("not text (UTF-8)")),
            Ok(t) => match SshdConf::from_file(&t) {
                Ok(c) => ConfFile::Ok(t, c),
                Err(e) => ConfFile::Bad(format!("{e}")),
            },
        },
    }
}

fn read_keys() -> KeysFile {
    match read_capped(AUTHORIZED_KEYS, authorized::MAX_LEN) {
        Err(Error::NOT_FOUND) => KeysFile::Ok(String::new()),
        Err(Error::TOO_BIG) => KeysFile::Bad(
            "authorized_keys is larger than 64 KiB: the server reads no key from it. Edit it by hand.",
        ),
        Err(_) => KeysFile::Bad("authorized_keys cannot be read."),
        // Rewriting must keep every other line byte for byte: text only.
        Ok(b) => match String::from_utf8(b) {
            Ok(t) => KeysFile::Ok(t),
            Err(_) => KeysFile::Bad("authorized_keys is not plain text (UTF-8): edit it by hand."),
        },
    }
}

fn write_keys(text: &str) -> Result<(), &'static str> {
    if !fs::exists("/data") {
        return Err("There is no /data disk to save the key on.");
    }
    fs::write_atomic(AUTHORIZED_KEYS, text.as_bytes())
        .map_err(|_| "authorized_keys cannot be written.")
}
