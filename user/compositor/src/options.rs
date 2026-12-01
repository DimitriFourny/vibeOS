//! Configuration: boot options (forwarded by init from the kernel command line) and the
//! launcher's app list (`/etc/apps.conf`).

use alloc::string::String;
use alloc::vec::Vec;

use vibe_rt::println;
use vibe_ui::Icon;
use vibe_wm::AppEntry;

/// Where the launcher's app list lives in the system image.
pub const APPS_CONF: &str = "/etc/apps.conf";

/// Desktop options. Unknown tokens are ignored (init forwards the whole kernel command line).
/// The desktop *settings* tokens (`kbd=`, `theme=`, `tz=`, `hosttz=`, `reducemotion`,
/// `clock=`, `scale=`, `res=`) are read by [`vibe_wm::prefs::Overrides`]: they override the preferences file
/// for this boot (see `prefs.rs`).
///
/// | token | effect |
/// |---|---|
/// | `swcursor` | draw the pointer into the framebuffer (screenshots show it) |
/// | `perf` | log frame / latency statistics every few seconds |
/// | `perfpanel` | (measurement) offset every other CPU sample so each status period repaints the panel's gauges: with `perf`, one panel-tick frame per 2 s window |
/// | `wmlog` | log the window list (geometry, state) whenever it changes (tests) |
/// | `debugkeys` | Ctrl+Alt+Shift+F12 crashes the compositor on purpose (restart tests) |
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub sw_cursor: bool,
    pub perf: bool,
    pub perf_panel: bool,
    pub wmlog: bool,
    pub debug_keys: bool,
}

impl Options {
    pub fn parse<'a>(args: impl Iterator<Item = &'a str>) -> Options {
        let mut o = Options::default();
        for a in args {
            match a.split_once('=') {
                Some(("cursor", "sw")) => o.sw_cursor = true,
                _ => match a {
                    "swcursor" => o.sw_cursor = true,
                    "perf" => o.perf = true,
                    "perfpanel" => o.perf_panel = true,
                    "wmlog" => o.wmlog = true,
                    "debugkeys" => o.debug_keys = true,
                    _ => {}
                },
            }
        }
        o
    }
}

/// Capability flags of an app (`apps.conf`'s optional fourth field).
pub mod caps {
    /// `process`: may open any process by pid (end processes): the launcher passes it a
    /// duplicate of the root resource reduced to `BASIC | OPEN_PROCESS`.
    pub const PROCESS: u32 = 1;
    /// `network`: may reconfigure the network interface (the Settings app's Network page):
    /// the handle carries `NET_ADMIN`.
    pub const NETWORK: u32 = 2;
}

/// An app's launch command and the capabilities `apps.conf` grants it.
pub struct Grant {
    pub command: String,
    pub caps: u32,
}

/// Parses `apps.conf`: one `name, icon, command[, capabilities]` per line, `#` comments, blank
/// lines ignored. Capabilities are space-separated names (`process`, `network`). Bad lines are reported
/// and skipped; an unknown icon falls back to `grid`, an unknown capability is ignored.
pub fn parse_apps(text: &str) -> (Vec<AppEntry>, Vec<Grant>) {
    let mut out = Vec::new();
    let mut grants = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut f = line.splitn(4, ',').map(str::trim);
        let (Some(name), Some(icon), Some(cmd)) = (f.next(), f.next(), f.next()) else {
            println!(
                "compositor: {}:{}: want 'name, icon, command'",
                APPS_CONF,
                n + 1
            );
            continue;
        };
        if name.is_empty() || !cmd.starts_with('/') {
            println!("compositor: {}:{}: bad entry", APPS_CONF, n + 1);
            continue;
        }
        let icon = Icon::from_name(icon).unwrap_or_else(|| {
            println!(
                "compositor: {}:{}: unknown icon {:?}",
                APPS_CONF,
                n + 1,
                icon
            );
            Icon::Grid
        });
        let mut c = 0;
        for cap in f.next().unwrap_or("").split_whitespace() {
            match cap {
                "process" => c |= caps::PROCESS,
                "network" => c |= caps::NETWORK,
                _ => println!(
                    "compositor: {}:{}: unknown capability {:?}",
                    APPS_CONF,
                    n + 1,
                    cap
                ),
            }
        }
        if c != 0 {
            grants.push(Grant {
                command: String::from(cmd),
                caps: c,
            });
        }
        out.push(AppEntry::new(name, icon, cmd));
    }
    (out, grants)
}

/// Reads the launcher's app list (empty, with a log line, if the file is missing).
pub fn load_apps() -> (Vec<AppEntry>, Vec<Grant>) {
    match vibe_rt::fs::map_static(APPS_CONF) {
        Ok(b) => parse_apps(core::str::from_utf8(b).unwrap_or("")),
        Err(e) => {
            println!("compositor: no {}: {:?}", APPS_CONF, e);
            (Vec::new(), Vec::new())
        }
    }
}
