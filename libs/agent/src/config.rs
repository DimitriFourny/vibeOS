//! `/data/etc/agent.conf` and the choice of provider.
//!
//! Same conventions as the other `.conf` files: one `key = value` per line, `#` starts a
//! comment, blank lines ignored. Keys: `provider` (`anthropic` | `deepseek`), `endpoint`
//! (default `http://10.0.2.2:8787`, the relay on the host), `model`, `max_tokens`, `effort`,
//! `fallbacks` (`on` | `off`, default off: Anthropic's beta server-side refusal fallback),
//! `fetch_private` (`ADDR[:PORT], ...`: local or private IPv4 addresses the `fetch` tool may
//! connect to; none by default, and never the relay's address and port). Unknown keys and bad
//! values are reported with their line number and otherwise ignored.
//!
//! Provider choice ([`choose_provider`]): the command line, else the file, else the model's
//! name (`claude-*`, `deepseek-*`), else what the relay says it can serve (`GET /status`),
//! preferring Anthropic when it can serve both.
//!
//! Route ([`choose_route`]): an explicit `endpoint` (file or command line; always `http://`)
//! means the relay, even with a stored key (which is then not used, and the agent says so).
//! Otherwise, when the agent can read the secret store and holds a key for the provider
//! (configured, implied by the model, or the only stored one, Anthropic if both), it calls the
//! provider directly over HTTPS at the origin stored with the key. Otherwise the relay, as
//! before.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_json::Value;

use crate::keystore::Origin;
use crate::message::ProviderId;

pub const DEFAULT_ENDPOINT: &str = "http://10.0.2.2:8787";
pub const DEFAULT_MAX_TOKENS: u32 = 64000;
pub const CONF_PATH: &str = "/data/etc/agent.conf";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub provider: Option<ProviderId>,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub effort: Option<String>,
    pub fallbacks: Option<bool>,
    /// Private addresses `fetch` may reach (`fetch_private`; the command line adds to it).
    pub fetch_private: Vec<([u8; 4], Option<u16>)>,
}

/// `A.B.C.D` or `A.B.C.D:PORT`.
pub fn parse_addr_port(s: &str) -> Option<([u8; 4], Option<u16>)> {
    let (a, p) = match s.split_once(':') {
        Some((a, p)) => (a, Some(p.parse::<u16>().ok().filter(|&p| p > 0)?)),
        None => (s, None),
    };
    let mut out = [0u8; 4];
    let mut parts = a.split('.');
    for o in &mut out {
        let x = parts.next()?;
        if x.is_empty() || x.len() > 3 || !x.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        *o = x.parse().ok()?;
    }
    parts.next().is_none().then_some((out, p))
}

impl Config {
    /// Parses the file; returns the settings and the problems found (`line N: ...`).
    pub fn parse(text: &str) -> (Config, Vec<String>) {
        let mut c = Config::default();
        let mut errs = Vec::new();
        for (n, line) in text.lines().enumerate() {
            let line = line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                errs.push(format!("line {}: want 'key = value'", n + 1));
                continue;
            };
            let (k, v) = (k.trim(), v.trim());
            let bad = |errs: &mut Vec<String>, what: &str| {
                errs.push(format!("line {}: {k}: {what}", n + 1))
            };
            match k {
                "provider" => match ProviderId::parse(v) {
                    Some(p) => c.provider = Some(p),
                    None => bad(&mut errs, "want anthropic or deepseek"),
                },
                "endpoint" => {
                    if v.starts_with("http://") {
                        c.endpoint = Some(String::from(v.trim_end_matches('/')));
                    } else {
                        bad(&mut errs, "want an http:// URL (the relay)");
                    }
                }
                "model" if !v.is_empty() && !v.contains(char::is_whitespace) => {
                    c.model = Some(String::from(v))
                }
                "model" => bad(&mut errs, "want a model name"),
                "max_tokens" => match v.parse::<u32>() {
                    Ok(t) if t > 0 => c.max_tokens = Some(t),
                    _ => bad(&mut errs, "want a positive number"),
                },
                "effort" => match v {
                    "low" | "medium" | "high" | "xhigh" | "max" => c.effort = Some(String::from(v)),
                    _ => bad(&mut errs, "want low, medium, high, xhigh or max"),
                },
                "fallbacks" => match v {
                    "default" | "on" => c.fallbacks = Some(true),
                    "off" => c.fallbacks = Some(false),
                    _ => bad(&mut errs, "want default or off"),
                },
                "fetch_private" => {
                    for item in v.split(',').map(str::trim).filter(|i| !i.is_empty()) {
                        match parse_addr_port(item) {
                            Some(a) => c.fetch_private.push(a),
                            None => bad(
                                &mut errs,
                                "want IPv4 addresses, ADDR or ADDR:PORT, separated by commas",
                            ),
                        }
                    }
                }
                _ => errs.push(format!("line {}: unknown key '{k}'", n + 1)),
            }
        }
        (c, errs)
    }

    /// `other`'s settings win where it has them (command line over file).
    pub fn overlay(&mut self, other: &Config) {
        if other.provider.is_some() {
            self.provider = other.provider;
        }
        if other.endpoint.is_some() {
            self.endpoint = other.endpoint.clone();
        }
        if other.model.is_some() {
            self.model = other.model.clone();
        }
        if other.max_tokens.is_some() {
            self.max_tokens = other.max_tokens;
        }
        if other.effort.is_some() {
            self.effort = other.effort.clone();
        }
        if other.fallbacks.is_some() {
            self.fallbacks = other.fallbacks;
        }
        self.fetch_private.extend_from_slice(&other.fetch_private);
    }

    pub fn endpoint(&self) -> &str {
        self.endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT)
    }
}

/// The keys the secret store holds (their origins; never the keys).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoredKeys {
    pub anthropic: Option<Origin>,
    pub deepseek: Option<Origin>,
}

impl StoredKeys {
    pub fn get(&self, p: ProviderId) -> Option<&Origin> {
        match p {
            ProviderId::Anthropic => self.anthropic.as_ref(),
            ProviderId::DeepSeek => self.deepseek.as_ref(),
        }
    }

    /// The provider used when none is configured: the only stored one, Anthropic if both.
    pub fn preferred(&self) -> Option<ProviderId> {
        if self.anthropic.is_some() {
            Some(ProviderId::Anthropic)
        } else if self.deepseek.is_some() {
            Some(ProviderId::DeepSeek)
        } else {
            None
        }
    }
}

/// How the agent reaches the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Route {
    /// HTTPS to `origin` with the stored key of `provider`.
    Direct {
        provider: ProviderId,
        origin: Origin,
    },
    /// The relay (`Config::endpoint`). `provider`: configured or implied by the model (`None`:
    /// ask the relay). `key_unused`: a key is stored for this provider (or, none being
    /// configured, for one of them) but the configuration names the relay.
    Relay {
        provider: Option<ProviderId>,
        key_unused: Option<ProviderId>,
    },
}

/// The configured provider, or the one the model's name implies.
pub fn configured_provider(c: &Config) -> Option<ProviderId> {
    c.provider
        .or_else(|| c.model.as_deref().and_then(provider_of_model))
}

/// Picks the route (see the module docs). `stored`: `None` when the agent has no access to
/// the secret store.
pub fn choose_route(c: &Config, stored: Option<&StoredKeys>) -> Route {
    let p = configured_provider(c);
    if c.endpoint.is_some() {
        let key_unused = stored.and_then(|s| match p {
            Some(p) => s.get(p).map(|_| p),
            None => s.preferred(),
        });
        return Route::Relay {
            provider: p,
            key_unused,
        };
    }
    let Some(s) = stored else {
        return Route::Relay {
            provider: p,
            key_unused: None,
        };
    };
    match p.or_else(|| s.preferred()) {
        Some(p) => match s.get(p) {
            Some(o) => Route::Direct {
                provider: p,
                origin: o.clone(),
            },
            None => Route::Relay {
                provider: Some(p),
                key_unused: None,
            },
        },
        None => Route::Relay {
            provider: None,
            key_unused: None,
        },
    }
}

/// What the relay's `GET /status` says it can serve (which keys the host has: never the
/// keys themselves).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RelayStatus {
    pub anthropic: bool,
    pub deepseek: bool,
}

impl RelayStatus {
    /// `{"relay":"vibeos","providers":{"anthropic":true,"deepseek":false}}`
    pub fn parse(body: &[u8]) -> Option<RelayStatus> {
        let v = vibe_json::parse(body).ok()?;
        let p = v.get("providers")?;
        let b = |k: &str| p.get(k).and_then(Value::as_bool).unwrap_or(false);
        Some(RelayStatus {
            anthropic: b("anthropic"),
            deepseek: b("deepseek"),
        })
    }
}

/// The provider a model name belongs to.
pub fn provider_of_model(model: &str) -> Option<ProviderId> {
    if model.starts_with("claude-") {
        Some(ProviderId::Anthropic)
    } else if model.starts_with("deepseek-") {
        Some(ProviderId::DeepSeek)
    } else {
        None
    }
}

/// Picks the provider. `status` is `None` when the relay could not be asked (then Anthropic,
/// the first request reports what is wrong). `Err` is a message for the user.
pub fn choose_provider(c: &Config, status: Option<RelayStatus>) -> Result<ProviderId, String> {
    if let Some(p) = c.provider {
        return Ok(p);
    }
    if let Some(p) = c.model.as_deref().and_then(provider_of_model) {
        return Ok(p);
    }
    match status {
        None => Ok(ProviderId::Anthropic),
        Some(s) if s.anthropic => Ok(ProviderId::Anthropic),
        Some(s) if s.deepseek => Ok(ProviderId::DeepSeek),
        Some(_) => Err(String::from(
            "the relay has no API key: on the host, set ANTHROPIC_API_KEY or DEEPSEEK_API_KEY in the environment of `cargo xtask relay` and restart it",
        )),
    }
}

#[cfg(test)]
mod fetch_private_tests {
    use super::*;

    #[test]
    fn parsed_and_overlaid() {
        let (c, errs) =
            Config::parse("fetch_private = 10.0.2.2:8080, 192.168.1.20\nfetch_private = 1.2.3\n");
        assert_eq!(
            c.fetch_private,
            alloc::vec![([10, 0, 2, 2], Some(8080)), ([192, 168, 1, 20], None)]
        );
        assert_eq!(errs.len(), 1);
        let mut f = c.clone();
        let mut cli = Config::default();
        cli.fetch_private.push(([127, 0, 0, 1], Some(1)));
        f.overlay(&cli);
        assert_eq!(f.fetch_private.len(), 3);
        assert_eq!(parse_addr_port("1.2.3.4:0"), None);
        assert_eq!(parse_addr_port("1.2.3.4.5"), None);
        assert_eq!(parse_addr_port("256.1.1.1"), None);
    }
}
