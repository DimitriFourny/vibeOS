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
//! * **The host key shown is the one served**: while the server runs (it reported Ready),
//!   the fingerprint comes from the public key sshd reported to init (`SshdState::host_key`),
//!   not from a file any local program can rewrite. Otherwise the `.pub` file is shown,
//!   labelled "from the server's last start" (sshd rewrites it from the served key at every
//!   start). The private key file is never read.
//! * **Never secret**: a private key pasted or chosen by mistake is refused, never stored or
//!   logged. Erased: the key field's buffer and undo history (`Ui::wipe_text`; an insertion
//!   grows the buffer once, so a paste leaves no prefix in freed blocks), the copy taken from
//!   it, the file read buffer on every path. Not reached: the compositor's clipboard, blocks
//!   freed while typing char by char, text the toolkit shaped for display. Logs carry
//!   fingerprints, never key lines.
//! * **Edits re-read first**: `sshd.conf` and `authorized_keys` are read again just before
//!   each edit, and a removal names the line by number and exact bytes, so a change made
//!   elsewhere meanwhile is kept or makes the removal refuse. Between that read and the
//!   atomic write there is no lock: a writer racing in that window loses its change.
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
    /// A suppressed session-count line may be logged now.
    SessionLog,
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

/// A listed `authorized_keys` line, computed once per read of the file.
struct KeyRow {
    line: usize,
    raw: Vec<u8>,
    ok: bool,
    title: String,
    detail: String,
}

#[derive(Default)]
pub struct RemoteIds {
    status: WidgetId,
    status_error: WidgetId,
    apply_error: WidgetId,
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
                b.label("")
                    .small()
                    .tone(Tone::Danger)
                    .wrap()
                    .visible(false)
                    .bind(&mut ids.apply_error);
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
    Ok(Vec<u8>),
    Bad(&'static str),
}

/// What a confirmation is about. A removal carries the line's identity (number and exact
/// bytes), never a row index: the list may be rebuilt while the dialog is open.
enum Pending {
    Off,
    Port(u16),
    Remove { line: usize, raw: Vec<u8> },
}

/// Session-count log lines: at most this many in a burst, then one per interval.
const SESSION_LOG_BURST: u32 = 6;
const SESSION_LOG_INTERVAL_MS: u64 = 5000;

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
    /// The rows shown, computed when the file is read.
    rows: Vec<KeyRow>,
    usable: usize,
    pending: Option<Pending>,
    /// The host key's fingerprint shown, and whether it is the running server's own.
    host_fp: Option<String>,
    host_live: bool,
    /// The last status logged (one line per change, for automated checks).
    logged: String,
    logged_fp: String,
    logged_keys: (usize, usize),
    /// Session-count lines: the last count logged, tokens left, when the last token came.
    logged_conns: u16,
    log_tokens: u32,
    log_refill: u64,
    session_timer: Option<SourceId>,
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
            keys: KeysFile::Ok(Vec::new()),
            rows: Vec::new(),
            usable: 0,
            pending: None,
            host_fp: None,
            host_live: false,
            logged: String::new(),
            logged_fp: String::new(),
            logged_keys: (usize::MAX, 0),
            logged_conns: 0,
            log_tokens: SESSION_LOG_BURST,
            log_refill: 0,
            session_timer: None,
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

    /// Re-reads the files (the page became visible, or after a change); after "no answer",
    /// tries init again.
    pub fn refresh(&mut self, ui: &mut Ui<Msg>) {
        if self.managed == Managed::NoAnswer && self.cap.is_some() {
            self.connect();
        }
        self.conf = read_conf();
        self.read_keys();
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
            RemoteMsg::SessionLog => {
                if let Some(t) = self.session_timer.take() {
                    self.cx.cancel(t);
                }
                let conns = self.state.map_or(0, |s| s.conns);
                self.log_sessions(conns);
            }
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
                let mut bytes = String::from(ui.text(self.ids.add_field)).into_bytes();
                let (ok, private) = self.add_key(ui, &bytes);
                bytes.zeroize();
                if ok || private {
                    ui.wipe_text(self.ids.add_field);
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
                let Some(row) = self.rows.get(k) else {
                    return;
                };
                let mut text = if row.ok {
                    format!("{} will no longer be able to log in.", row.title)
                } else {
                    format!("Line {} will be removed from authorized_keys.", row.line)
                };
                if self.state.is_some_and(|s| s.conns > 0) {
                    text.push_str(
                        " Sessions already open with it stay open: turn Remote Login off and on to close them.",
                    );
                }
                self.pending = Some(Pending::Remove {
                    line: row.line,
                    raw: row.raw.clone(),
                });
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
                if let Some(Pending::Remove { line, raw }) = self.pending.take()
                    && a == Some(0)
                {
                    self.remove_key(ui, line, &raw);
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
                let key_changed = self.state.and_then(|o| o.host_key) != s.host_key;
                self.state = Some(s);
                if key_changed {
                    self.show_host_key(ui);
                }
                if first || (!was_running && s.phase == Phase::Running) {
                    // A start (re)writes the host key's .pub; the files may have been edited.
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
        let mut log = String::from("settings: remote login ");
        log.push_str(&status.to_ascii_lowercase());
        log.push_str(if on { " | on" } else { " | off" });
        if running {
            log.push_str(" | ");
            log.push_str(&line);
        }
        if log != self.logged {
            println!("{}", log);
            self.logged = log;
        }
        self.log_sessions(conns);
    }

    /// One line per change of the session count, rate-limited (the count comes from sshd,
    /// which must not be able to keep Settings logging). A change held back is not lost: a
    /// one-shot timer logs the count as it is then when the window reopens.
    fn log_sessions(&mut self, conns: u16) {
        if conns == self.logged_conns {
            return;
        }
        let now = self.cx.now_ms();
        let refills = (now.saturating_sub(self.log_refill) / SESSION_LOG_INTERVAL_MS) as u32;
        if refills > 0 {
            self.log_tokens = (self.log_tokens + refills).min(SESSION_LOG_BURST);
            self.log_refill = now;
        }
        if self.log_tokens == 0 {
            if self.session_timer.is_none() {
                let wait = SESSION_LOG_INTERVAL_MS
                    - now
                        .saturating_sub(self.log_refill)
                        .min(SESSION_LOG_INTERVAL_MS - 1);
                self.session_timer = Some(self.cx.every(wait, msg(RemoteMsg::SessionLog)));
            }
            return;
        }
        self.log_tokens -= 1;
        self.logged_conns = conns;
        println!("settings: remote login sessions {}", conns);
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
            // Counted as started after the start limit, never reported listening.
            Phase::Running => (s("Starting (not reported)"), String::new()),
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
            // (A file the page itself cannot read shows its own message before this.)
            reason::CONF_LINE => format!("Line {arg} of {} is not valid.", conf::PATH),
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
                "{} open: turning Remote Login off closes {}. Programs started from {} keep running.",
                sessions_text(conns),
                if conns == 1 {
                    "that SSH connection"
                } else {
                    "those SSH connections"
                },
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
                "The server restarts on port {p}: {} open, and closed by the restart. Programs started from {} keep running.",
                sessions_text(conns),
                if conns == 1 { "it" } else { "them" }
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

    /// Writes `sshd.conf` with the change, then asks init to apply it. The file is read again
    /// first: an edit made elsewhere since the page last read it is kept (see the module docs
    /// for the window that remains).
    fn apply(&mut self, ui: &mut Ui<Msg>, enabled: Option<bool>, port: Option<u16>) {
        self.conf = read_conf();
        let text = match &self.conf {
            ConfFile::Ok(t, _) => t.clone(),
            ConfFile::Missing => String::new(),
            ConfFile::Bad(_) => {
                self.show(ui);
                return;
            }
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
        let error = match result {
            Ok(()) => {
                println!("settings: remote login {} requested", what);
                match self.client.as_ref().map(|c| c.reload_sshd()) {
                    Some(Ok(())) => None,
                    Some(Err(e)) => {
                        println!("settings: remote login: reload not sent ({:?})", e);
                        Some(String::from(
                            "Saved, but not applied now: the system did not take the request. It applies at the next start.",
                        ))
                    }
                    None => Some(String::from(
                        "Saved: it applies at the next start (Remote Login is not managed here).",
                    )),
                }
            }
            Err(why) => {
                println!("settings: remote login {} failed: {}", what, why);
                Some(why)
            }
        };
        ui.set_text(self.ids.apply_error, error.as_deref().unwrap_or(""));
        ui.set_visible(self.ids.apply_error, error.is_some());
        self.conf = read_conf();
        self.show(ui);
        self.sync_port(ui);
    }

    fn keys_editable(&self) -> bool {
        matches!(self.keys, KeysFile::Ok(_))
    }

    /// Reads `authorized_keys` and computes its rows (once per read: listing judges every
    /// line, an Ed25519 point check each).
    fn read_keys(&mut self) {
        self.keys = read_keys();
        self.rows.clear();
        if let KeysFile::Ok(file) = &self.keys {
            for e in authorized::entries(file) {
                let (title, detail) = match &e.key {
                    Ok(_) => {
                        let c = e.comment();
                        let t = if c.is_empty() {
                            String::from("Key without a name")
                        } else {
                            shown(c, 60)
                        };
                        (t, e.fingerprint().unwrap_or_default())
                    }
                    Err(why) => {
                        let mut t = format!("Line {}", e.line);
                        let ty = e.key_type();
                        if !ty.is_empty() {
                            t.push_str(": ");
                            t.push_str(&shown(ty, 24));
                        }
                        let mut d = String::from("Refused by the server: ");
                        d.push_str(skipped_text(*why));
                        d.push('.');
                        (t, d)
                    }
                };
                self.rows.push(KeyRow {
                    line: e.line,
                    raw: e.raw.to_vec(),
                    ok: e.key.is_ok(),
                    title,
                    detail,
                });
            }
        }
        self.usable = self.rows.iter().filter(|r| r.ok).count();
        let counts = (self.usable, self.rows.len() - self.usable);
        if counts != self.logged_keys {
            println!(
                "settings: remote keys {} usable, {} refused",
                counts.0, counts.1
            );
            self.logged_keys = counts;
        }
    }

    fn show_nokeys(&mut self, ui: &mut Ui<Msg>) {
        let on = self.wanted().is_some_and(|w| w.0)
            || self.state.is_some_and(|s| s.phase == Phase::Running);
        let none = on && self.usable == 0;
        ui.set_visible(self.ids.nokeys, none);
    }

    /// Rebuilds the key rows.
    fn show_keys(&mut self, ui: &mut Ui<Msg>) {
        let ids_box = self.ids.keys_box;
        let editable = self.keys_editable();
        let bad = match &self.keys {
            KeysFile::Ok(_) => None,
            KeysFile::Bad(why) => Some(*why),
        };
        let rows = &self.rows;
        ui.rebuild(ids_box, |b| {
            if let Some(why) = bad {
                b.label(why).tone(Tone::Danger).small().wrap();
                return;
            }
            if rows.is_empty() {
                b.label("No keys yet: add one below.").dim();
                return;
            }
            for (k, r) in rows.iter().enumerate() {
                if k > 0 {
                    b.separator();
                }
                key_row(b, k, r, editable);
            }
        });
        ui.set_enabled(
            self.ids.add_button,
            editable && !ui.text(self.ids.add_field).trim().is_empty(),
        );
        ui.set_enabled(self.ids.add_field, editable);
        ui.set_enabled(self.ids.choose_button, editable);
        self.show_nokeys(ui);
    }

    /// The host key: the running server's report, else the `.pub` file (see the module docs).
    fn show_host_key(&mut self, ui: &mut Ui<Msg>) {
        let reported = self
            .state
            .filter(|s| s.phase == Phase::Running && s.port != 0)
            .and_then(|s| s.host_key);
        self.host_live = reported.is_some();
        let fp = match reported {
            Some(k) => Some(vibe_ssh::keys::fingerprint(&k)),
            None => read_capped(HOST_KEY_PUB, 4096)
                .ok()
                .and_then(|b| String::from_utf8(b).ok())
                .and_then(|t| {
                    let l = t.lines().next().map(str::trim).unwrap_or("");
                    vibe_ssh::keys::parse_public_line(l).ok()
                })
                .map(|k| vibe_ssh::keys::fingerprint(&k)),
        };
        let text = match &fp {
            Some(f) => f.as_str(),
            None if fs::exists(HOST_KEY_PUB) => "Unreadable",
            None => "Not created yet",
        };
        ui.set_text(self.ids.host_fp, text);
        let note = match (&fp, self.host_live) {
            (Some(_), true) => {
                "ED25519, as the running server reports it. Check that ssh shows this fingerprint the first time you connect: then you know it is this computer."
            }
            (Some(_), false) => {
                "ED25519, from the server's last start (its .pub file): shown as the server's own once it is running."
            }
            (None, _) if fs::exists(HOST_KEY_PUB) => "The public host key file cannot be read.",
            (None, _) => "The host key is created when the server first starts.",
        };
        ui.set_text(self.ids.host_note, note);
        let mut line = String::new();
        if let Some(f) = &fp {
            line.push_str(f);
            if !self.host_live {
                line.push_str(" (from the last start)");
            }
        }
        if !line.is_empty() && line != self.logged_fp {
            println!("settings: remote host key {}", line);
            self.logged_fp = line;
        }
        self.host_fp = fp;
    }

    fn result(&mut self, ui: &mut Ui<Msg>, ok: Option<&str>, err: Option<&str>) {
        ui.set_text(self.ids.add_result, ok.unwrap_or(""));
        ui.set_visible(self.ids.add_result, ok.is_some());
        ui.set_text(self.ids.add_error, err.unwrap_or(""));
        ui.set_visible(self.ids.add_error, err.is_some());
    }

    /// Adds a key line given as bytes (pasted or read from a file); never logs or keeps them.
    /// Returns (added, the text was a private key).
    fn add_key(&mut self, ui: &mut Ui<Msg>, bytes: &[u8]) -> (bool, bool) {
        // Before anything can return: a private key is wiped from the field on every path.
        let private_text = core::str::from_utf8(bytes).is_ok_and(authorized::looks_private);
        self.read_keys();
        let KeysFile::Ok(file) = &self.keys else {
            self.show_keys(ui);
            return (false, private_text);
        };
        let Ok(input) = core::str::from_utf8(bytes) else {
            self.result(ui, None, Some("This is not a text public key line."));
            return (false, false);
        };
        let added = authorized::add(file, input).and_then(|out| {
            let (key, _) = authorized::check_new(input)?;
            Ok((out, vibe_ssh::keys::fingerprint(&key)))
        });
        let private = private_text || added == Err(AddError::PrivateKey);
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
        self.read_keys();
        self.show_keys(ui);
        (ok, private)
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

    /// Removes the line confirmed: number and exact bytes, checked against the file as it is
    /// now (re-read): if it changed so that they no longer match, nothing is removed.
    fn remove_key(&mut self, ui: &mut Ui<Msg>, line: usize, raw: &[u8]) {
        self.read_keys();
        let KeysFile::Ok(file) = &self.keys else {
            self.show_keys(ui);
            return;
        };
        match authorized::remove(file, line, raw) {
            Some(out) => match write_keys(&out) {
                Ok(()) => {
                    let fp = authorized::entries(raw)
                        .first()
                        .and_then(Entry::fingerprint)
                        .unwrap_or_else(|| format!("line {line}"));
                    println!("settings: remote key removed {}", fp);
                    self.result(ui, Some("Removed."), None);
                }
                Err(why) => self.result(ui, None, Some(why)),
            },
            None => {
                println!("settings: remote key not removed: the list changed");
                self.result(
                    ui,
                    None,
                    Some("Nothing removed: the list changed in the meantime. Here is what it holds now."),
                )
            }
        }
        self.read_keys();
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

fn key_row(b: &mut Builder<'_, Msg>, k: usize, r: &KeyRow, editable: bool) {
    b.row()
        .spacing(12)
        .min_height(48)
        .align_items(Align::Center)
        .children(|b| {
            b.icon(if r.ok { Icon::Lock } else { Icon::Warning }, 20)
                .tone(if r.ok { Tone::Accent } else { Tone::Warning });
            b.column().spacing(2).fill().children(|b| {
                b.label(&r.title);
                if r.ok {
                    b.label(&r.detail).small().dim().mono();
                } else {
                    b.label(&r.detail).small().tone(Tone::Danger).wrap();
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
        Skipped::NotText => "not valid text (UTF-8)",
    }
}

/// Reads at most `max` bytes: `TOO_BIG` beyond. The buffer is erased on every path that
/// does not hand it back (a file chosen by mistake may be a private key).
fn read_capped(path: &str, max: usize) -> Result<Vec<u8>, Error> {
    let f = fs::File::open(path)?;
    let mut v = alloc::vec![0u8; max + 1];
    let mut n = 0;
    while n < v.len() {
        match f.read(&mut v[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) => {
                v.zeroize();
                return Err(e);
            }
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
        Err(Error::NOT_FOUND) => KeysFile::Ok(Vec::new()),
        Err(Error::TOO_BIG) => KeysFile::Bad(
            "authorized_keys is larger than 64 KiB: the server reads no key from it. Edit it by hand.",
        ),
        Err(_) => KeysFile::Bad("authorized_keys cannot be read."),
        // Bytes, as sshd reads them: a line that is not text is listed as refused.
        Ok(b) => KeysFile::Ok(b),
    }
}

fn write_keys(bytes: &[u8]) -> Result<(), &'static str> {
    if !fs::exists("/data") {
        return Err("There is no /data disk to save the key on.");
    }
    fs::write_atomic(AUTHORIZED_KEYS, bytes).map_err(|_| "authorized_keys cannot be written.")
}
