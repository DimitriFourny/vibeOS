//! The Anthropic Messages API, streamed (`POST /v1/messages`, `"stream": true`).
//!
//! Wire facts (from the official documentation, platform.claude.com): the request carries
//! `model`, `max_tokens`, `system`, `messages` (user / assistant, content blocks `text`,
//! `tool_use {id, name, input}`, `tool_result {tool_use_id, content, is_error}`), `tools`
//! (`name`, `description`, `input_schema`; `eager_input_streaming: true` streams large inputs
//! as they are written, unvalidated, so the client validates), a top-level `cache_control`
//! (automatic prompt caching) and optionally `output_config.effort` and, only when
//! `agent.conf` turns it on, `fallbacks: "default"` (beta `server-side-fallback-2026-07-01`). The relay (or, on the direct
//! path, the agent) adds `x-api-key` and `anthropic-version` ([`ANTHROPIC_VERSION`]). The stream is `message_start`, then per block `content_block_start`
//! / `content_block_delta` (`text_delta`, `input_json_delta`, `thinking_delta`,
//! `signature_delta`) / `content_block_stop`, then `message_delta` (stop reason, cumulative
//! usage) and `message_stop`; `ping` and unknown events may appear; `error` events report a
//! failure mid-stream. Thinking and redacted thinking blocks are replayed unchanged, except
//! after a server-side fallback, where the documented echo rules apply
//! ([`drop_before_fallback`]); usage then sums `usage.iterations` (every attempt), and the
//! model that answered is reported ([`Event::Fallback`]).

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_http::sse;
use vibe_json::{Object, Value};

use super::{
    ApiError, Decoder, Flow, Outgoing, Provider, Reply, Settings, Stop, StreamError, Usage,
    error_body, malformed,
};
use crate::Event;
use crate::message::{Block, Message, ProviderId, ToolUse};
use crate::tool::ToolSpec;

pub struct Anthropic;

/// The API version header sent with every request (by the relay, or by the agent on the
/// direct path).
pub const ANTHROPIC_VERSION: &str = "2026-10-21";

/// Beta header that enables `fallbacks: "default"`.
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

impl Provider for Anthropic {
    fn id(&self) -> ProviderId {
        ProviderId::Anthropic
    }

    fn default_model(&self) -> &'static str {
        "claude-fable-5-2"
    }

    fn encode(&self, s: &Settings, messages: &[Message], tools: &[ToolSpec]) -> Outgoing {
        let mut o = Object::new();
        o.insert("model", s.model.as_str());
        o.insert("max_tokens", s.max_tokens);
        o.insert("stream", true);
        if !s.system.is_empty() {
            o.insert("system", s.system.as_str());
        }
        // Automatic prompt caching: the growing conversation is re-read from the cache.
        o.insert(
            "cache_control",
            Value::object([("type", Value::from("ephemeral"))]),
        );
        if let Some(e) = &s.effort {
            o.insert(
                "output_config",
                Value::object([("effort", Value::from(e.as_str()))]),
            );
        }
        // Haiku has no server-side fallback (the parameter is a 400 there).
        let fallbacks = s.fallbacks && !s.model.contains("haiku");
        if fallbacks {
            o.insert("fallbacks", "default");
        }
        if !tools.is_empty() {
            let t: Vec<Value> = tools
                .iter()
                .map(|t| {
                    let mut d = Object::new();
                    d.insert("name", t.name);
                    d.insert("description", t.description);
                    d.insert("input_schema", t.schema());
                    d.insert("eager_input_streaming", true);
                    Value::Object(d)
                })
                .collect();
            o.insert("tools", Value::Array(t));
        }
        o.insert(
            "messages",
            Value::Array(messages.iter().map(encode_message).collect()),
        );
        let mut headers = alloc::vec![("content-type", String::from("application/json"))];
        if fallbacks {
            headers.push(("anthropic-beta", String::from(FALLBACK_BETA)));
        }
        let mut body = String::new();
        Value::Object(o).write_to(&mut body);
        Outgoing {
            path: "/v1/messages",
            headers,
            body: body.into_bytes(),
        }
    }

    fn decoder(&self, s: &Settings) -> Box<dyn Decoder> {
        Box::new(Dec {
            requested: s.model.clone(),
            ..Dec::default()
        })
    }

    fn error(&self, _status: u16, body: &[u8]) -> ApiError {
        error_body(body)
    }
}

fn encode_message(m: &Message) -> Value {
    let mut content = Vec::new();
    // Tool results first in a user message (the API requires it).
    let mut ordered: Vec<&Block> = m
        .blocks
        .iter()
        .filter(|b| matches!(b, Block::ToolResult { .. }))
        .collect();
    ordered.extend(
        m.blocks
            .iter()
            .filter(|b| !matches!(b, Block::ToolResult { .. })),
    );
    for b in ordered {
        match b {
            Block::Text(t) if !t.is_empty() => {
                content.push(Value::object([
                    ("type", Value::from("text")),
                    ("text", Value::from(t.as_str())),
                ]));
            }
            Block::ToolUse(t) => content.push(Value::object([
                ("type", Value::from("tool_use")),
                ("id", Value::from(t.id.as_str())),
                ("name", Value::from(t.name.as_str())),
                ("input", t.input.clone()),
            ])),
            Block::ToolResult {
                tool_use_id,
                content: c,
                is_error,
            } => {
                let mut r = Object::new();
                r.insert("type", "tool_result");
                r.insert("tool_use_id", tool_use_id.as_str());
                r.insert("content", c.as_str());
                if *is_error {
                    r.insert("is_error", true);
                }
                content.push(Value::Object(r));
            }
            Block::Opaque {
                provider: ProviderId::Anthropic,
                value,
            } => content.push(value.clone()),
            _ => {}
        }
    }
    if content.is_empty() {
        // Only blocks another provider produced (a resumed session): keep the turn valid.
        content.push(Value::object([
            ("type", Value::from("text")),
            ("text", Value::from("(no text)")),
        ]));
    }
    Value::object([
        ("role", Value::from(m.role.name())),
        ("content", Value::Array(content)),
    ])
}

enum Partial {
    Text(String),
    Tool {
        id: String,
        name: String,
        json: String,
    },
    Opaque(Value),
}

#[derive(Default)]
struct Dec {
    blocks: Vec<(Partial, bool)>,
    stop: Option<Stop>,
    usage: Usage,
    started: bool,
    ended: bool,
    /// The model the request named (a different one in `message_start`: sticky fallback).
    requested: String,
    /// `usage.iterations` seen: the per-attempt record wins over the top-level counts,
    /// which describe only the attempt that produced the message.
    iterations: bool,
}

fn num(v: Option<&Value>) -> Option<u64> {
    v.and_then(Value::as_u64)
}

impl Dec {
    fn usage_from(&mut self, u: &Value) {
        if let Some(its) = u.get("iterations").and_then(Value::as_array) {
            let sum = |k: &str| its.iter().filter_map(|i| num(i.get(k))).sum::<u64>();
            self.usage.input = sum("input_tokens");
            self.usage.output = sum("output_tokens");
            self.usage.cache_read = sum("cache_read_input_tokens");
            self.usage.cache_write = sum("cache_creation_input_tokens");
            self.iterations = true;
            return;
        }
        if self.iterations {
            return;
        }
        if let Some(n) = num(u.get("input_tokens")) {
            self.usage.input = n;
        }
        if let Some(n) = num(u.get("output_tokens")) {
            self.usage.output = n;
        }
        if let Some(n) = num(u.get("cache_read_input_tokens")) {
            self.usage.cache_read = n;
        }
        if let Some(n) = num(u.get("cache_creation_input_tokens")) {
            self.usage.cache_write = n;
        }
    }

    fn block(&mut self, v: &Value) -> Result<&mut (Partial, bool), StreamError> {
        let i = num(v.get("index")).ok_or_else(|| malformed("event without an index"))? as usize;
        match self.blocks.get_mut(i) {
            Some(b) if !b.1 => Ok(b),
            Some(_) => Err(malformed("delta for a finished block")),
            None => Err(malformed("delta for an unknown block")),
        }
    }
}

fn append(o: &mut Value, key: &str, s: &str) {
    if let Some(obj) = o.as_object_mut() {
        let mut cur = String::from(obj.get(key).and_then(Value::as_str).unwrap_or(""));
        cur.push_str(s);
        obj.insert(key, cur);
    }
}

impl Decoder for Dec {
    fn event(&mut self, ev: &sse::Event, sink: &mut dyn FnMut(Event)) -> Result<Flow, StreamError> {
        let v = vibe_json::parse(ev.data.as_bytes())
            .map_err(|_| malformed("event data is not valid JSON"))?;
        let ty = v
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or(ev.event.as_str());
        if self.ended {
            return Ok(Flow::End);
        }
        if !self.started && !matches!(ty, "message_start" | "ping" | "error") {
            return Err(malformed("stream does not start with message_start"));
        }
        match ty {
            "message_start" => {
                self.started = true;
                if let Some(u) = v.get("message").and_then(|m| m.get("usage")) {
                    self.usage_from(u);
                }
                // Sticky routing: the conversation fell back earlier, the fallback model
                // answers directly (no fallback block in this turn).
                if let Some(m) = v
                    .get("message")
                    .and_then(|m| m.get("model"))
                    .and_then(Value::as_str)
                    && !self.requested.is_empty()
                    && m != self.requested
                {
                    sink(Event::Fallback {
                        from: &self.requested,
                        to: m,
                        sticky: true,
                    });
                }
            }
            "content_block_start" => {
                let i = num(v.get("index")).ok_or_else(|| malformed("block without an index"))?
                    as usize;
                if i != self.blocks.len() {
                    return Err(malformed("content blocks out of order"));
                }
                let cb = v
                    .get("content_block")
                    .ok_or_else(|| malformed("block without content"))?;
                let s = |k: &str| cb.get(k).and_then(Value::as_str).map(String::from);
                let p = match cb.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let t = s("text").unwrap_or_default();
                        if !t.is_empty() {
                            sink(Event::Text(&t));
                        }
                        Partial::Text(t)
                    }
                    Some("tool_use") => {
                        let id = s("id").ok_or_else(|| malformed("tool_use without id"))?;
                        let name = s("name").ok_or_else(|| malformed("tool_use without name"))?;
                        sink(Event::ToolStart(&name));
                        Partial::Tool {
                            id,
                            name,
                            json: String::new(),
                        }
                    }
                    Some("fallback") => {
                        let m = |k: &str| {
                            cb.get(k)
                                .and_then(|x| x.get("model"))
                                .and_then(Value::as_str)
                                .unwrap_or("?")
                        };
                        sink(Event::Fallback {
                            from: m("from"),
                            to: m("to"),
                            sticky: false,
                        });
                        Partial::Opaque(cb.clone())
                    }
                    Some(_) => Partial::Opaque(cb.clone()),
                    None => return Err(malformed("block without a type")),
                };
                self.blocks.push((p, false));
            }
            "content_block_delta" => {
                let d = v
                    .get("delta")
                    .ok_or_else(|| malformed("delta without content"))?;
                let dt = d.get("type").and_then(Value::as_str).unwrap_or("");
                let field = |k: &str| d.get(k).and_then(Value::as_str);
                let b = self.block(&v)?;
                match (&mut b.0, dt) {
                    (Partial::Text(t), "text_delta") => {
                        let s =
                            field("text").ok_or_else(|| malformed("text_delta without text"))?;
                        t.push_str(s);
                        sink(Event::Text(s));
                    }
                    (Partial::Tool { json, .. }, "input_json_delta") => {
                        json.push_str(
                            field("partial_json").ok_or_else(|| {
                                malformed("input_json_delta without partial_json")
                            })?,
                        );
                    }
                    (Partial::Opaque(o), "thinking_delta") => {
                        let s = field("thinking").unwrap_or("");
                        append(o, "thinking", s);
                        if !s.is_empty() {
                            sink(Event::Reasoning(s));
                        }
                    }
                    (Partial::Opaque(o), "signature_delta") => {
                        append(o, "signature", field("signature").unwrap_or(""))
                    }
                    (
                        _,
                        "text_delta" | "input_json_delta" | "thinking_delta" | "signature_delta",
                    ) => {
                        return Err(malformed("delta does not match its block"));
                    }
                    _ => {} // citations and future delta types
                }
            }
            "content_block_stop" => {
                let b = self.block(&v)?;
                b.1 = true;
            }
            "message_delta" => {
                if let Some(r) = v
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(Value::as_str)
                {
                    self.stop = Some(stop_reason(r));
                }
                if let Some(u) = v.get("usage") {
                    self.usage_from(u);
                }
            }
            "message_stop" => {
                self.ended = true;
                return Ok(Flow::End);
            }
            "error" => {
                let e = v.get("error");
                let s = |k: &str| {
                    String::from(
                        e.and_then(|e| e.get(k))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    )
                };
                return Err(StreamError::Api {
                    kind: s("type"),
                    message: s("message"),
                });
            }
            _ => {} // ping and future events
        }
        Ok(Flow::More)
    }

    fn finish(&mut self) -> Result<Reply, StreamError> {
        let stop = self
            .stop
            .take()
            .ok_or_else(|| malformed("no stop reason before message_stop"))?;
        let mut blocks = Vec::new();
        for (p, _) in core::mem::take(&mut self.blocks) {
            blocks.push(match p {
                Partial::Text(t) => Block::Text(t),
                Partial::Opaque(v) => Block::Opaque {
                    provider: ProviderId::Anthropic,
                    value: v,
                },
                Partial::Tool { id, name, json } => Block::ToolUse(tool_input(id, name, json)),
            });
        }
        drop_before_fallback(&mut blocks);
        let mut usage = self.usage;
        usage.requests = 1;
        Ok(Reply {
            blocks,
            stop,
            usage,
        })
    }
}

fn stop_reason(r: &str) -> Stop {
    match r {
        "end_turn" | "stop_sequence" => Stop::EndTurn,
        "tool_use" => Stop::ToolUse,
        "max_tokens" => Stop::MaxTokens,
        "refusal" => Stop::Refusal,
        "pause_turn" => Stop::Pause,
        "model_context_window_exceeded" => Stop::ContextFull,
        o => Stop::Other(String::from(o)),
    }
}

/// A tool input from its streamed JSON text: parsed strictly; an empty text is `{}`; text
/// that is not a JSON object is kept and the call marked invalid (eager streaming does not
/// validate on the server, so this happens).
pub(crate) fn tool_input(id: String, name: String, json: String) -> ToolUse {
    let parsed = if json.trim().is_empty() {
        Ok(Value::Object(Object::new()))
    } else {
        vibe_json::parse(json.as_bytes()).map_err(|_| ())
    };
    match parsed {
        Ok(v @ Value::Object(_)) => ToolUse {
            id,
            name,
            input: v,
            raw: None,
            invalid: None,
        },
        _ => ToolUse {
            id,
            name,
            input: Value::Object(Object::new()),
            raw: None,
            invalid: Some(json),
        },
    }
}

/// The echo rules after a server-side fallback (the "Continuing the conversation" table of
/// the refusals-and-fallback documentation): every `fallback` block stays exactly where it
/// appeared; before the final `fallback` block, `thinking`, `redacted_thinking` and
/// `connector_text` blocks and client `tool_use` blocks are dropped (so those calls are
/// never run), a `server_tool_use` stays only when its result is there; `text` blocks and
/// everything after the final `fallback` block are kept.
pub(crate) fn drop_before_fallback(blocks: &mut Vec<Block>) {
    let ty = |b: &Block| match b {
        Block::Opaque { value, .. } => value.get("type").and_then(Value::as_str).map(String::from),
        _ => None,
    };
    let Some(last) = blocks
        .iter()
        .rposition(|b| ty(b).as_deref() == Some("fallback"))
    else {
        return;
    };
    // Ids answered by a server tool result anywhere in the turn.
    let answered: Vec<String> = blocks
        .iter()
        .filter_map(|b| match b {
            Block::Opaque { value, .. }
                if value
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.ends_with("_tool_result")) =>
            {
                value
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .map(String::from)
            }
            _ => None,
        })
        .collect();
    let mut i = 0;
    blocks.retain(|b| {
        let keep = i >= last
            || match b {
                Block::ToolUse(_) => false,
                Block::Opaque { value, .. } => match value.get("type").and_then(Value::as_str) {
                    Some("thinking" | "redacted_thinking" | "connector_text") => false,
                    Some("server_tool_use") => value
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| answered.iter().any(|a| a == id)),
                    _ => true,
                },
                _ => true,
            };
        i += 1;
        keep
    });
}
