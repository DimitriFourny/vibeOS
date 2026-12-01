//! The DeepSeek Chat Completions API (OpenAI style), streamed.
//!
//! Wire facts (from the official documentation, api-docs.deepseek.com): `POST
//! /chat/completions` with `Authorization: Bearer` (added by the relay, which serves this
//! format at `/deepseek/chat/completions`). The request carries `model` (`deepseek-flash`,
//! `deepseek-v4-pro`), `messages` (`system`; `user`; `assistant` with `content`,
//! `reasoning_content` and `tool_calls [{id, type: "function", function: {name,
//! arguments}}]`; `tool` with `tool_call_id` and `content`, one per call, right after the
//! assistant message), `tools [{type: "function", function: {name, description,
//! parameters}}]`, `max_tokens`, optionally `reasoning_effort`, and `stream: true` with
//! `stream_options.include_usage`. Thinking mode is on by default; when the request has
//! `tools`, every earlier `reasoning_content` must be sent back (else 400).
//!
//! The stream is data-only server-sent events of `chat.completion.chunk` objects:
//! `choices[0].delta` carries `content`, `reasoning_content` and `tool_calls` fragments
//! (`index`; the first fragment of a call has `id`, `type` and `function.name`, later ones
//! only more `function.arguments` text), `finish_reason` (`stop`, `length`,
//! `content_filter`, `tool_calls`, `insufficient_system_resource`, `aborted`) comes with the
//! last chunk, which also carries `usage` (`prompt_tokens`, `completion_tokens`,
//! `prompt_cache_hit_tokens`, `prompt_cache_miss_tokens`); then `data: [DONE]`. `:
//! keep-alive` comments may arrive while the server works. Errors are HTTP statuses (400,
//! 401, 402, 422, 429, 500, 503) with an OpenAI-style `{"error": {...}}` body.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_http::sse;
use vibe_json::{Object, Value};

use super::anthropic::tool_input;
use super::{
    ApiError, Decoder, Flow, Outgoing, Provider, Reply, Settings, Stop, StreamError, Usage,
    error_body, malformed,
};
use crate::Event;
use crate::message::{Block, Message, ProviderId, Role};
use crate::tool::ToolSpec;

pub struct DeepSeek;

impl Provider for DeepSeek {
    fn id(&self) -> ProviderId {
        ProviderId::DeepSeek
    }

    fn default_model(&self) -> &'static str {
        "deepseek-flash"
    }

    fn encode(&self, s: &Settings, messages: &[Message], tools: &[ToolSpec]) -> Outgoing {
        let mut msgs = Vec::new();
        if !s.system.is_empty() {
            msgs.push(Value::object([
                ("role", Value::from("system")),
                ("content", Value::from(s.system.as_str())),
            ]));
        }
        for m in messages {
            encode_message(m, &mut msgs);
        }
        let mut o = Object::new();
        o.insert("model", s.model.as_str());
        o.insert("messages", Value::Array(msgs));
        if !tools.is_empty() {
            let t: Vec<Value> = tools
                .iter()
                .map(|t| {
                    let mut f = Object::new();
                    f.insert("name", t.name);
                    f.insert("description", t.description);
                    f.insert("parameters", t.schema());
                    Value::object([
                        ("type", Value::from("function")),
                        ("function", Value::Object(f)),
                    ])
                })
                .collect();
            o.insert("tools", Value::Array(t));
        }
        o.insert("max_tokens", s.max_tokens);
        if let Some(e) = &s.effort {
            o.insert("reasoning_effort", e.as_str());
        }
        o.insert("stream", true);
        o.insert(
            "stream_options",
            Value::object([("include_usage", Value::Bool(true))]),
        );
        let mut body = String::new();
        Value::Object(o).write_to(&mut body);
        Outgoing {
            path: "/deepseek/chat/completions",
            headers: alloc::vec![("content-type", String::from("application/json"))],
            body: body.into_bytes(),
        }
    }

    fn decoder(&self, _s: &Settings) -> Box<dyn Decoder> {
        Box::new(Dec::default())
    }

    fn error(&self, _status: u16, body: &[u8]) -> ApiError {
        error_body(body)
    }
}

fn encode_message(m: &Message, out: &mut Vec<Value>) {
    match m.role {
        Role::User => {
            // One `tool` message per result, right after the assistant's calls; then the text.
            let mut text = String::new();
            for b in &m.blocks {
                match b {
                    Block::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                    } => {
                        let mut c = String::new();
                        if *is_error {
                            // No error flag in this format: say it in the content.
                            c.push_str("Error: ");
                        }
                        c.push_str(content);
                        out.push(Value::object([
                            ("role", Value::from("tool")),
                            ("tool_call_id", Value::from(tool_use_id.as_str())),
                            ("content", Value::from(c)),
                        ]));
                    }
                    Block::Text(t) => {
                        if !text.is_empty() {
                            text.push_str("\n\n");
                        }
                        text.push_str(t);
                    }
                    _ => {}
                }
            }
            if !text.is_empty() {
                out.push(Value::object([
                    ("role", Value::from("user")),
                    ("content", Value::from(text)),
                ]));
            }
        }
        Role::Assistant => {
            let mut text = String::new();
            let mut reasoning = String::new();
            let mut calls = Vec::new();
            for b in &m.blocks {
                match b {
                    Block::Text(t) => text.push_str(t),
                    Block::Reasoning(r) => reasoning.push_str(r),
                    Block::ToolUse(t) => {
                        let args = match &t.raw {
                            Some(r) => r.clone(),
                            None => {
                                use alloc::string::ToString;
                                t.input.to_string()
                            }
                        };
                        let mut f = Object::new();
                        f.insert("name", t.name.as_str());
                        f.insert("arguments", args);
                        calls.push(Value::object([
                            ("id", Value::from(t.id.as_str())),
                            ("type", Value::from("function")),
                            ("function", Value::Object(f)),
                        ]));
                    }
                    _ => {}
                }
            }
            let mut o = Object::new();
            o.insert("role", "assistant");
            o.insert(
                "content",
                if text.is_empty() && !calls.is_empty() {
                    Value::Null
                } else {
                    Value::from(text)
                },
            );
            if !reasoning.is_empty() {
                o.insert("reasoning_content", reasoning);
            }
            if !calls.is_empty() {
                o.insert("tool_calls", Value::Array(calls));
            }
            out.push(Value::Object(o));
        }
    }
}

struct Call {
    id: String,
    name: String,
    args: String,
}

#[derive(Default)]
struct Dec {
    text: String,
    reasoning: String,
    /// By `index`.
    calls: Vec<Option<Call>>,
    stop: Option<Stop>,
    usage: Usage,
    ended: bool,
}

impl Decoder for Dec {
    fn event(&mut self, ev: &sse::Event, sink: &mut dyn FnMut(Event)) -> Result<Flow, StreamError> {
        if self.ended {
            return Ok(Flow::End);
        }
        if ev.data.trim() == "[DONE]" {
            self.ended = true;
            return Ok(Flow::End);
        }
        let v = vibe_json::parse(ev.data.as_bytes())
            .map_err(|_| malformed("chunk is not valid JSON"))?;
        if let Some(e) = v.get("error") {
            let s = |k: &str| String::from(e.get(k).and_then(Value::as_str).unwrap_or(""));
            return Err(StreamError::Api {
                kind: s("type"),
                message: if e.as_str().is_some() {
                    String::from(e.as_str().unwrap_or(""))
                } else {
                    s("message")
                },
            });
        }
        if let Some(u) = v.get("usage").filter(|u| !u.is_null()) {
            let n = |k: &str| u.get(k).and_then(Value::as_u64);
            self.usage.output = n("completion_tokens").unwrap_or(0);
            self.usage.cache_read = n("prompt_cache_hit_tokens").unwrap_or(0);
            self.usage.input = n("prompt_cache_miss_tokens")
                .or_else(|| Some(n("prompt_tokens")?.saturating_sub(self.usage.cache_read)))
                .unwrap_or(0);
        }
        let choices = v
            .get("choices")
            .and_then(Value::as_array)
            .ok_or_else(|| malformed("chunk without choices"))?;
        let Some(c) = choices.first() else {
            return Ok(Flow::More);
        };
        if let Some(d) = c.get("delta") {
            if let Some(r) = d.get("reasoning_content").and_then(Value::as_str)
                && !r.is_empty()
            {
                self.reasoning.push_str(r);
                sink(Event::Reasoning(r));
            }
            if let Some(t) = d.get("content").and_then(Value::as_str)
                && !t.is_empty()
            {
                self.text.push_str(t);
                sink(Event::Text(t));
            }
            if let Some(tcs) = d.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    let i = tc
                        .get("index")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| malformed("tool call without index"))?
                        as usize;
                    if i > 64 {
                        return Err(malformed("tool call index out of range"));
                    }
                    if self.calls.len() <= i {
                        self.calls.resize_with(i + 1, || None);
                    }
                    let f = tc.get("function");
                    let s = |k: &str| f.and_then(|f| f.get(k)).and_then(Value::as_str);
                    let slot = &mut self.calls[i];
                    if slot.is_none() {
                        let id = tc
                            .get("id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| malformed("first tool call fragment without id"))?;
                        let name = s("name")
                            .ok_or_else(|| malformed("first tool call fragment without name"))?;
                        sink(Event::ToolStart(name));
                        *slot = Some(Call {
                            id: String::from(id),
                            name: String::from(name),
                            args: String::new(),
                        });
                    }
                    if let (Some(call), Some(a)) = (slot.as_mut(), s("arguments")) {
                        call.args.push_str(a);
                    }
                }
            }
        }
        if let Some(r) = c.get("finish_reason").and_then(Value::as_str) {
            self.stop = Some(match r {
                "stop" => Stop::EndTurn,
                "tool_calls" => Stop::ToolUse,
                "length" => Stop::MaxTokens,
                "content_filter" => Stop::Refusal,
                o => Stop::Other(String::from(o)),
            });
        }
        Ok(Flow::More)
    }

    fn finish(&mut self) -> Result<Reply, StreamError> {
        let stop = self
            .stop
            .take()
            .ok_or_else(|| malformed("stream ended without a finish_reason"))?;
        let mut blocks = Vec::new();
        if !self.reasoning.is_empty() {
            blocks.push(Block::Reasoning(core::mem::take(&mut self.reasoning)));
        }
        if !self.text.is_empty() {
            blocks.push(Block::Text(core::mem::take(&mut self.text)));
        }
        for c in core::mem::take(&mut self.calls) {
            let c = c.ok_or_else(|| malformed("missing tool call index"))?;
            let mut t = tool_input(c.id, c.name, c.args.clone());
            // Sent back exactly as the model wrote it.
            t.raw = Some(c.args);
            blocks.push(Block::ToolUse(t));
        }
        let mut usage = self.usage;
        usage.requests = 1;
        Ok(Reply {
            blocks,
            stop,
            usage,
        })
    }
}
