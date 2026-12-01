//! `/data/etc/agent.conf` and the choice of provider.
//!
//! Same conventions as the other `.conf` files: one `key = value` per line, `#` starts a
//! comment, blank lines ignored. Keys: `provider` (`anthropic` | `deepseek`), `endpoint`
//! (default `http://10.0.2.2:8787`, the relay on the host), `model`, `max_tokens`, `effort`,
//! `fallbacks` (`on` | `off`, default off: Anthropic's beta server-side refusal fallback). Unknown keys and bad values are reported
//! with their line number and otherwise ignored.
//!
//! Provider choice ([`choose_provider`]): the command line, else the file, else the model's
//! name (`claude-*`, `deepseek-*`), else what the relay says it can serve (`GET /status`),
//! preferring Anthropic when it can serve both.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_json::Value;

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
    }

    pub fn endpoint(&self) -> &str {
        self.endpoint.as_deref().unwrap_or(DEFAULT_ENDPOINT)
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
