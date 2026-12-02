//! Providers: each one owns its wire format behind the [`Provider`] trait (request encoding,
//! the stream decoder, error bodies). The agent loop only sees neutral types: [`Message`]s
//! in, [`Reply`]s and [`Event`]s out.
//!
//! * [`anthropic`] — the Anthropic Messages API (`POST /v1/messages`, streamed).
//! * [`deepseek`] — the DeepSeek Chat Completions API (OpenAI style, `POST /chat/completions`,
//!   streamed), served by the relay at `/deepseek/chat/completions`.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_http::sse;

use crate::Event;
use crate::message::{Block, Message, ProviderId};
use crate::tool::ToolSpec;

pub mod anthropic;
pub mod deepseek;

/// Request settings.
#[derive(Clone, Debug)]
pub struct Settings {
    pub model: String,
    pub max_tokens: u32,
    pub system: String,
    /// Reasoning effort (`low`, `medium`, `high`, ...), provider default when `None`.
    pub effort: Option<String>,
    /// Anthropic: server-side refusal fallbacks (`fallbacks: "default"`, beta). Off unless
    /// `agent.conf` says `fallbacks = on`.
    pub fallbacks: bool,
}

/// Token counts (summed over responses by the agent).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Input tokens not read from the prompt cache.
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub requests: u64,
}

impl Usage {
    pub fn add(&mut self, o: &Usage) {
        self.input += o.input;
        self.output += o.output;
        self.cache_read += o.cache_read;
        self.cache_write += o.cache_write;
        self.requests += o.requests;
    }
}

/// Why the model stopped, normalised.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    EndTurn,
    ToolUse,
    MaxTokens,
    /// The model or a safety classifier declined.
    Refusal,
    /// Anthropic `pause_turn`: send the conversation back as is to continue.
    Pause,
    ContextFull,
    Other(String),
}

/// One complete model response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub blocks: Vec<Block>,
    pub stop: Stop,
    pub usage: Usage,
}

/// The request the driver sends to `endpoint + path`.
#[derive(Clone, Debug)]
pub struct Outgoing {
    pub path: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

/// A stream that went wrong after it started.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamError {
    /// An event the format does not allow (bad JSON, missing fields, out-of-order blocks).
    Malformed(String),
    /// The server reported an error inside the stream.
    Api { kind: String, message: String },
}

/// Is the stream over?
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    More,
    End,
}

/// Decodes one streamed response.
pub trait Decoder {
    fn event(&mut self, ev: &sse::Event, sink: &mut dyn FnMut(Event)) -> Result<Flow, StreamError>;
    /// The assembled response (after [`Flow::End`]).
    fn finish(&mut self) -> Result<Reply, StreamError>;
}

/// An error response body, decoded.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApiError {
    /// The provider's error type (`rate_limit_error`, `overloaded_error`, ...), if any.
    pub kind: String,
    pub message: String,
    /// A finer code (`enforced_spend_limit_reached`), if any.
    pub code: String,
}

pub trait Provider {
    fn id(&self) -> ProviderId;
    fn encode(&self, s: &Settings, messages: &[Message], tools: &[ToolSpec]) -> Outgoing;
    /// A decoder for one response to a request made with `s`.
    fn decoder(&self, s: &Settings) -> Box<dyn Decoder>;
    fn error(&self, status: u16, body: &[u8]) -> ApiError;
    /// The model used when the configuration names none.
    fn default_model(&self) -> &'static str;
}

/// The provider's own path for a request the encoder addressed to the relay (`relay_path`:
/// [`Outgoing::path`]); `None` for a path this provider does not use.
pub fn direct_path(id: ProviderId, relay_path: &str) -> Option<&'static str> {
    match (id, relay_path) {
        (ProviderId::Anthropic, "/v1/messages") => Some("/v1/messages"),
        (ProviderId::DeepSeek, "/deepseek/chat/completions") => Some("/chat/completions"),
        _ => None,
    }
}

/// The header carrying the key on the direct path: its name and what precedes the key.
pub fn auth_header(id: ProviderId) -> (&'static str, &'static str) {
    match id {
        ProviderId::Anthropic => ("x-api-key", ""),
        ProviderId::DeepSeek => ("authorization", "Bearer "),
    }
}

/// Headers the relay adds besides the key, which the direct path adds itself.
pub fn direct_headers(id: ProviderId) -> &'static [(&'static str, &'static str)] {
    match id {
        ProviderId::Anthropic => &[("anthropic-version", anthropic::ANTHROPIC_VERSION)],
        ProviderId::DeepSeek => &[],
    }
}

pub fn make(id: ProviderId) -> Box<dyn Provider> {
    match id {
        ProviderId::Anthropic => Box::new(anthropic::Anthropic),
        ProviderId::DeepSeek => Box::new(deepseek::DeepSeek),
    }
}

/// `{"error": {"type"|"code": ..., "message": ...}}` (both providers' shape), else the body
/// text itself.
pub(crate) fn error_body(body: &[u8]) -> ApiError {
    let mut e = ApiError::default();
    if let Ok(v) = vibe_json::parse(body)
        && let Some(err) = v.get("error")
    {
        let s = |k: &str| err.get(k).and_then(|x| x.as_str()).unwrap_or("");
        e.kind = String::from(s("type"));
        e.message = String::from(s("message"));
        e.code = String::from(
            err.get("details")
                .and_then(|d| d.get("error_code"))
                .and_then(|x| x.as_str())
                .unwrap_or(s("code")),
        );
        if let Some(m) = err.as_str() {
            e.message = String::from(m);
        }
        if !e.message.is_empty() || !e.kind.is_empty() {
            return e;
        }
    }
    let text = vibe_http::push::text_snippet(body, 300);
    e.message = String::from(text.trim());
    e
}

pub(crate) fn malformed(what: &str) -> StreamError {
    StreamError::Malformed(String::from(what))
}
