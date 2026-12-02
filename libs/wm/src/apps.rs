//! The launcher's app list (`/etc/apps.conf`) and the capabilities it grants.
//!
//! One app per line: `name, icon, command[, capabilities]`; `#` starts a comment, blank lines
//! are ignored. Capabilities are space-separated names; the compositor turns each into a
//! startup handle for that command only (see [`caps`]). Bad lines are reported and skipped;
//! an unknown icon falls back to `grid`, an unknown capability is reported and ignored.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_ui::Icon;

use crate::AppEntry;

/// Capability flags (`apps.conf`'s optional fourth field).
pub mod caps {
    /// `process`: may open any process by pid (end processes): a duplicate of the root
    /// resource reduced to `BASIC | OPEN_PROCESS`.
    pub const PROCESS: u32 = 1;
    /// `network`: may reconfigure the network interface (Settings → Network): the resource
    /// handle carries `NET_ADMIN`.
    pub const NETWORK: u32 = 2;
    /// `services`: may ask init to apply service settings now and watch their state
    /// (Settings → Remote Login): a write-only duplicate of init's service-control channel
    /// (`vibe_rt::initctl`).
    pub const SERVICES: u32 = 4;
    /// `secrets`: may use the protected secret store (the Agent's stored API key): a resource
    /// handle with exactly `BASIC | SECRETS`, separate from any other. The command is
    /// expected to be `/bin/terminal PROGRAM`: the terminal moves it into that program only.
    pub const SECRETS: u32 = 8;

    /// The flag of a capability name.
    pub fn from_name(name: &str) -> Option<u32> {
        match name {
            "process" => Some(PROCESS),
            "network" => Some(NETWORK),
            "services" => Some(SERVICES),
            "secrets" => Some(SECRETS),
            _ => None,
        }
    }
}

/// An app's launch command and the capabilities `apps.conf` grants it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Grant {
    /// The launch command, exactly as in the file.
    pub command: String,
    /// [`caps`] flags.
    pub caps: u32,
}

/// What a parse found.
#[derive(Default)]
pub struct Apps {
    /// The launcher's entries, in file order.
    pub entries: Vec<AppEntry>,
    /// Commands with capabilities.
    pub grants: Vec<Grant>,
    /// One message per problem, prefixed `LINE: ` (1-based).
    pub problems: Vec<String>,
}

impl Apps {
    /// The capabilities granted to exactly `command` (0: none).
    pub fn caps_of(grants: &[Grant], command: &str) -> u32 {
        grants
            .iter()
            .find(|g| g.command == command)
            .map_or(0, |g| g.caps)
    }
}

/// Parses `apps.conf`.
pub fn parse(text: &str) -> Apps {
    let mut a = Apps::default();
    for (n, line) in text.lines().enumerate() {
        let n = n + 1;
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut f = line.splitn(4, ',').map(str::trim);
        let (Some(name), Some(icon), Some(cmd)) = (f.next(), f.next(), f.next()) else {
            a.problems.push(format!("{n}: want 'name, icon, command'"));
            continue;
        };
        if name.is_empty() || !cmd.starts_with('/') {
            a.problems.push(format!("{n}: bad entry"));
            continue;
        }
        let icon = Icon::from_name(icon).unwrap_or_else(|| {
            a.problems.push(format!("{n}: unknown icon {icon:?}"));
            Icon::Grid
        });
        let mut c = 0;
        for cap in f.next().unwrap_or("").split_whitespace() {
            match caps::from_name(cap) {
                Some(v) => c |= v,
                None => a.problems.push(format!("{n}: unknown capability {cap:?}")),
            }
        }
        if c != 0 {
            a.grants.push(Grant {
                command: String::from(cmd),
                caps: c,
            });
        }
        a.entries.push(AppEntry::new(name, icon, cmd));
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_go_to_their_command_only() {
        let a = parse(
            "# list\nAbout, info, /bin/about\nMonitor, cpu, /bin/monitor, process\n\
             Settings, settings, /bin/settings, network services\n\
             Terminal, terminal, /bin/terminal\nAgent, star, /bin/terminal /bin/agent\n\
             Odd, grid, /bin/odd, services teleport\n",
        );
        assert_eq!(a.entries.len(), 6);
        assert_eq!(
            Apps::caps_of(&a.grants, "/bin/settings"),
            caps::NETWORK | caps::SERVICES
        );
        assert_eq!(Apps::caps_of(&a.grants, "/bin/monitor"), caps::PROCESS);
        for c in [
            "/bin/about",
            "/bin/terminal",
            "/bin/terminal /bin/agent",
            "/bin/settings x",
        ] {
            assert_eq!(Apps::caps_of(&a.grants, c), 0, "{c}");
        }
        assert_eq!(Apps::caps_of(&a.grants, "/bin/odd"), caps::SERVICES);
        assert_eq!(a.problems, ["7: unknown capability \"teleport\""]);
    }

    #[test]
    fn the_shipped_list_grants_services_to_settings_only() {
        let a = parse(include_str!("../../../assets/etc/apps.conf"));
        assert!(a.problems.is_empty(), "{:?}", a.problems);
        let with: Vec<&str> = a
            .grants
            .iter()
            .filter(|g| g.caps & caps::SERVICES != 0)
            .map(|g| g.command.as_str())
            .collect();
        assert_eq!(with, ["/bin/settings"]);
    }

    #[test]
    fn the_shipped_list_grants_secrets_to_the_agent_only() {
        let a = parse(include_str!("../../../assets/etc/apps.conf"));
        let with: Vec<(&str, u32)> = a
            .grants
            .iter()
            .filter(|g| g.caps & caps::SECRETS != 0)
            .map(|g| (g.command.as_str(), g.caps))
            .collect();
        // Exactly the Agent entry, and nothing else rides along with it.
        assert_eq!(with, [("/bin/terminal /bin/agent", caps::SECRETS)]);
        assert_eq!(Apps::caps_of(&a.grants, "/bin/terminal"), 0);
        assert_eq!(Apps::caps_of(&a.grants, "/bin/agent"), 0);
        assert_eq!(Apps::caps_of(&a.grants, "/bin/terminal /bin/agent "), 0);
        assert_eq!(Apps::caps_of(&a.grants, "/bin/terminal /bin/sh"), 0);
    }

    #[test]
    fn bad_lines_are_reported() {
        let a = parse("x\n, grid, /bin/a\nA, grid, bin/a\nB, nosuchicon, /bin/b\n");
        assert_eq!(a.entries.len(), 1);
        assert_eq!(a.entries[0].icon, Icon::Grid);
        assert_eq!(a.problems.len(), 4);
    }
}
