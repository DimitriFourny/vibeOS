//! A scripted fake model server, in both wire formats — for tests only (the host tests here,
//! the hermetic server in `xtask`, through it the userspace and end-to-end tests). Nothing in
//! the agent uses it.
//!
//! **Scripts.** The first user message of the conversation is the script: steps separated
//! by ` ;; `, the step played is the number of assistant messages already in the request.
//! A step is parts separated by ` + `, each one block of the reply:
//!
//! | part | reply |
//! |---|---|
//! | `say TEXT` | text (`\n` in TEXT is a line break) |
//! | `think TEXT` | reasoning text (Anthropic `thinking` block, DeepSeek `reasoning_content`) |
//! | `call TOOL JSON` | a tool call with that input |
//! | `echo` | text `result: ` + the tool results of the request |
//! | `maxtokens` / `refuse` | the reply stops for that reason |
//!
//! Every reply carries reasoning (a thinking block with a signature, or `reasoning_content`)
//! and the next request must send it back unchanged, or the server answers 400 — as the real
//! services require. Requests are validated (roles, tool results answering every call, tool
//! declarations, streaming options).
//!
//! **Scenarios** are chosen by the model name: see [`Scenario`].

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use vibe_json::{Object, Value};

use crate::message::ProviderId;

/// Transport-level behaviour, by model name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    /// Play the script.
    Normal,
    /// The first two attempts get 429 with `retry-after: 1`.
    RateLimited,
    /// Every attempt gets 429 with `retry-after: 0`.
    RateLimitedForever,
    /// The first two attempts get overloaded (Anthropic 529, DeepSeek 503), no retry-after.
    Overloaded,
    /// 429 for a spend limit: not retryable.
    SpendCap,
    /// 401.
    Unauthorized,
    /// 500 with `x-should-retry: false`.
    NoRetry,
    /// A 200 stream with an event that is not JSON.
    Malformed,
    /// A 200 stream cut in the middle (no end). Over TLS (the test front): the server ends
    /// the session properly (close_notify) in the middle.
    Cut,
    /// Like `Cut`; over TLS the TCP connection is cut (no close_notify).
    CutAbrupt,
    /// The HTTP body ends properly (last chunk) but before the provider's end event.
    CutFramed,
    /// 307 to [`REDIRECT_TARGET`] (which the server replaces with another origin).
    Redirect,
    /// 401 whose message repeats the credential the request carried ([`ECHO_CREDENTIAL`]).
    EchoCredential,
    /// The same in a retryable 500 (`Retry-After: 0`), every attempt.
    EchoCredential5xx,
    /// A 200 stream with an error event in the middle.
    ErrorEvent,
    /// The script, one event every [`SLOW_MS`].
    Slow,
    /// The head and the first event, then nothing (the server holds the connection).
    Hang,
}

pub const SLOW_MS: u64 = 120;

/// In a `Location` header: the server puts the origin to redirect to here.
pub const REDIRECT_TARGET: &str = "{redirect-origin}";

/// In a response body: the server puts the credential the request carried here (the key of
/// `x-api-key`, or of `Authorization: Bearer`).
pub const ECHO_CREDENTIAL: &str = "{echo-credential}";

impl Scenario {
    pub fn from_model(model: &str) -> Scenario {
        match model {
            "fake-429" => Scenario::RateLimited,
            "fake-429-always" => Scenario::RateLimitedForever,
            "fake-overload" => Scenario::Overloaded,
            "fake-spendcap" => Scenario::SpendCap,
            "fake-401" => Scenario::Unauthorized,
            "fake-500-noretry" => Scenario::NoRetry,
            "fake-malformed" => Scenario::Malformed,
            "fake-cut" => Scenario::Cut,
            "fake-cut-abrupt" => Scenario::CutAbrupt,
            "fake-cut-framed" => Scenario::CutFramed,
            "fake-redirect" => Scenario::Redirect,
            "fake-echo-key" => Scenario::EchoCredential,
            "fake-echo-key-5xx" => Scenario::EchoCredential5xx,
            "fake-error-event" => Scenario::ErrorEvent,
            "fake-slow" => Scenario::Slow,
            "fake-hang" => Scenario::Hang,
            _ => Scenario::Normal,
        }
    }
}

/// How the server sends a response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    /// Extra header lines (`Name: value`).
    pub headers: Vec<String>,
    pub content_type: &'static str,
    /// Body pieces (events): each is one chunk on the wire.
    pub parts: Vec<String>,
    /// Pause before each piece.
    pub pause_ms: u64,
    /// After the pieces: end the body properly (`false`: close in the middle).
    pub complete: bool,
    /// After the pieces: keep the connection open without sending (until the client goes).
    pub hang: bool,
    /// After the pieces (not complete): cut the connection without a clean end (TLS: no
    /// close_notify).
    pub abrupt: bool,
}

impl Response {
    /// The whole response as HTTP/1.1 bytes (chunked body), for tests that feed bytes.
    pub fn wire(&self) -> Vec<u8> {
        let mut w = self.head().into_bytes();
        for p in &self.parts {
            w.extend_from_slice(&chunk(p.as_bytes()));
        }
        if self.complete {
            w.extend_from_slice(b"0\r\n\r\n");
        }
        w
    }

    pub fn head(&self) -> String {
        let mut h = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n",
            self.status,
            reason(self.status),
            self.content_type
        );
        for x in &self.headers {
            h.push_str(x);
            h.push_str("\r\n");
        }
        h.push_str("\r\n");
        h
    }
}

/// One HTTP chunk.
pub fn chunk(data: &[u8]) -> Vec<u8> {
    let mut c = format!("{:x}\r\n", data.len()).into_bytes();
    c.extend_from_slice(data);
    c.extend_from_slice(b"\r\n");
    c
}

fn reason(s: u16) -> &'static str {
    match s {
        200 => "OK",
        307 => "Temporary Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        529 => "Overloaded",
        _ => "Status",
    }
}

/// What a request asks for (after validation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub model: String,
    pub script: String,
    /// Assistant messages already in the conversation (= the step to play).
    pub step: usize,
    /// The contents of the tool results in the last user message.
    pub results: Vec<String>,
}

/// The response to a request body for `provider`. `attempt` counts the requests with the
/// same script and step (1 for the first), for the scenarios that fail a few times first.
pub fn respond(provider: ProviderId, body: &[u8], attempt: u32) -> Response {
    let req = match validate(provider, body) {
        Ok(r) => r,
        Err(why) => return error(provider, 400, "invalid_request_error", &why, &[]),
    };
    let sc = Scenario::from_model(&req.model);
    match sc {
        Scenario::RateLimited if attempt <= 2 => {
            return error(
                provider,
                429,
                "rate_limit_error",
                "rate limited by the fake server",
                &["Retry-After: 1"],
            );
        }
        Scenario::RateLimitedForever => {
            return error(
                provider,
                429,
                "rate_limit_error",
                "rate limited by the fake server, always",
                &["Retry-After: 0"],
            );
        }
        Scenario::Overloaded if attempt <= 2 => {
            let status = if provider == ProviderId::Anthropic {
                529
            } else {
                503
            };
            return error(
                provider,
                status,
                "overloaded_error",
                "the fake server is overloaded",
                &[],
            );
        }
        Scenario::SpendCap => {
            let mut r = error(
                provider,
                429,
                "rate_limit_error",
                "You have reached your API usage limits",
                &[],
            );
            if provider == ProviderId::Anthropic {
                r.parts = alloc::vec![String::from(
                    r#"{"type":"error","error":{"type":"rate_limit_error","message":"You have reached your API usage limits","details":{"error_code":"enforced_spend_limit_reached"}}}"#
                )];
            }
            return r;
        }
        Scenario::Unauthorized => {
            return error(
                provider,
                401,
                "authentication_error",
                "invalid x-api-key",
                &[],
            );
        }
        Scenario::Redirect => {
            let mut r = error(provider, 307, "redirect", "moved", &[]);
            r.headers.push(format!(
                "Location: {REDIRECT_TARGET}{}",
                match provider {
                    ProviderId::Anthropic => "/v1/messages",
                    ProviderId::DeepSeek => "/chat/completions",
                }
            ));
            return r;
        }
        Scenario::EchoCredential => {
            return error(
                provider,
                401,
                "authentication_error",
                &format!("invalid key {ECHO_CREDENTIAL}, check it"),
                &[],
            );
        }
        Scenario::EchoCredential5xx => {
            return error(
                provider,
                500,
                "api_error",
                &format!("upstream failed for key {ECHO_CREDENTIAL}"),
                &["Retry-After: 0"],
            );
        }
        Scenario::NoRetry => {
            return error(
                provider,
                500,
                "api_error",
                "internal error, do not retry",
                &["x-should-retry: false"],
            );
        }
        _ => {}
    }
    let blocks = play(&req, provider);
    let mut parts = match provider {
        ProviderId::Anthropic => anthropic_events(&req, &blocks),
        ProviderId::DeepSeek => deepseek_events(&req, &blocks),
    };
    let mut r = Response {
        status: 200,
        headers: Vec::new(),
        content_type: "text/event-stream",
        parts: Vec::new(),
        pause_ms: 0,
        complete: true,
        hang: false,
        abrupt: false,
    };
    match sc {
        Scenario::Malformed => {
            let k = parts.len() / 2;
            parts.insert(k, String::from("data: {\"type\": oops not json\n\n"));
        }
        Scenario::Cut | Scenario::CutAbrupt => {
            parts.truncate(parts.len() / 2);
            r.complete = false;
            r.abrupt = sc == Scenario::CutAbrupt;
        }
        Scenario::CutFramed => parts.truncate(parts.len() / 2),
        Scenario::ErrorEvent => {
            let k = parts.len() / 2;
            parts.truncate(k);
            parts.push(String::from(match provider {
                ProviderId::Anthropic => "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n",
                ProviderId::DeepSeek => "data: {\"error\":{\"message\":\"Service overloaded\",\"type\":\"server_error\"}}\n\n",
            }));
        }
        Scenario::Slow => r.pause_ms = SLOW_MS,
        Scenario::Hang => {
            parts.truncate(1);
            r.complete = false;
            r.hang = true;
        }
        _ => {}
    }
    r.parts = parts;
    r
}

/// An error response in the provider's shape.
pub fn error(
    provider: ProviderId,
    status: u16,
    kind: &str,
    message: &str,
    headers: &[&str],
) -> Response {
    let mut e = Object::new();
    let body = match provider {
        ProviderId::Anthropic => {
            e.insert("type", kind);
            e.insert("message", message);
            let mut o = Object::new();
            o.insert("type", "error");
            o.insert("error", Value::Object(e));
            o.insert("request_id", "req_fake");
            Value::Object(o)
        }
        ProviderId::DeepSeek => {
            e.insert("message", message);
            e.insert("type", kind);
            e.insert("param", Value::Null);
            e.insert("code", kind);
            Value::object([("error", Value::Object(e))])
        }
    };
    Response {
        status,
        headers: headers.iter().map(|h| String::from(*h)).collect(),
        content_type: "application/json",
        parts: alloc::vec![body.to_string()],
        pause_ms: 0,
        complete: true,
        hang: false,
        abrupt: false,
    }
}

/// A block of a scripted reply.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Text(String),
    Call(String, String),
}

struct Played {
    reasoning: String,
    parts: Vec<Part>,
    stop: &'static str,
}

fn step_text(script: &str, k: usize) -> &str {
    script
        .split(" ;; ")
        .nth(k)
        .map(str::trim)
        .unwrap_or("say (end of script)")
}

/// The reasoning of step `k` (what the next request must send back).
fn reasoning_of(script: &str, k: usize) -> String {
    for p in step_text(script, k).split(" + ") {
        if let Some(t) = p.trim().strip_prefix("think ") {
            return String::from(t);
        }
    }
    format!("reasoning for step {k}")
}

fn play(req: &Request, _provider: ProviderId) -> Played {
    let mut out = Played {
        reasoning: reasoning_of(&req.script, req.step),
        parts: Vec::new(),
        stop: "end",
    };
    for p in step_text(&req.script, req.step).split(" + ") {
        let p = p.trim();
        if let Some(t) = p.strip_prefix("say ") {
            out.parts.push(Part::Text(t.replace("\\n", "\n")));
        } else if let Some(rest) = p.strip_prefix("call ") {
            let (name, json) = rest.split_once(' ').unwrap_or((rest, "{}"));
            out.parts
                .push(Part::Call(String::from(name), String::from(json.trim())));
        } else if p == "echo" {
            out.parts
                .push(Part::Text(format!("result: {}", req.results.join(" | "))));
        } else if p == "maxtokens" {
            out.stop = "max_tokens";
        } else if p == "refuse" {
            out.stop = "refusal";
        } else if p.starts_with("think ") {
        } else {
            out.parts
                .push(Part::Text(format!("(fake: unknown step part '{p}')")));
        }
    }
    if out.stop == "end" && out.parts.iter().any(|p| matches!(p, Part::Call(..))) {
        out.stop = "tool";
    }
    out
}

/// Fragments of 1 to 7 characters (on character boundaries), so a streamed value arrives in
/// many pieces of varying size.
fn pieces(s: &str) -> Vec<&str> {
    let mut v = Vec::new();
    let mut i = 0;
    let mut n = 1;
    while i < s.len() {
        let mut j = (i + n).min(s.len());
        while !s.is_char_boundary(j) {
            j += 1;
        }
        v.push(&s[i..j]);
        i = j;
        n = n % 7 + 1;
    }
    v
}

/// The signature the fake gives a thinking block (checked when it comes back).
fn signature(k: usize, text: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ k as u64;
    for b in text.bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    format!("fakesig{h:016x}")
}

fn sse(event: &str, data: &Value) -> String {
    format!("event: {event}\ndata: {data}\n\n")
}

fn anthropic_events(req: &Request, p: &Played) -> Vec<String> {
    let k = req.step;
    let mut v = Vec::new();
    let usage = Value::object([
        ("input_tokens", Value::from(100 + 10 * k as u64)),
        ("output_tokens", Value::from(1u64)),
        ("cache_read_input_tokens", Value::from(50u64)),
        ("cache_creation_input_tokens", Value::from(5u64)),
    ]);
    let msg = Value::object([
        ("id", Value::from(format!("msg_fake_{k}"))),
        ("type", Value::from("message")),
        ("role", Value::from("assistant")),
        ("model", Value::from(req.model.as_str())),
        ("content", Value::Array(Vec::new())),
        ("stop_reason", Value::Null),
        ("stop_sequence", Value::Null),
        ("usage", usage),
    ]);
    v.push(sse(
        "message_start",
        &Value::object([("type", Value::from("message_start")), ("message", msg)]),
    ));
    let start = |i: usize, block: Value| {
        sse(
            "content_block_start",
            &Value::object([
                ("type", Value::from("content_block_start")),
                ("index", Value::from(i)),
                ("content_block", block),
            ]),
        )
    };
    let delta = |i: usize, d: Value| {
        sse(
            "content_block_delta",
            &Value::object([
                ("type", Value::from("content_block_delta")),
                ("index", Value::from(i)),
                ("delta", d),
            ]),
        )
    };
    let stop = |i: usize| {
        sse(
            "content_block_stop",
            &Value::object([
                ("type", Value::from("content_block_stop")),
                ("index", Value::from(i)),
            ]),
        )
    };
    // The thinking block (text only when the step asked for it, as with display omitted).
    let think = if step_text(&req.script, k).contains("think ") {
        p.reasoning.clone()
    } else {
        String::new()
    };
    v.push(start(
        0,
        Value::object([
            ("type", Value::from("thinking")),
            ("thinking", Value::from("")),
            ("signature", Value::from("")),
        ]),
    ));
    if think.is_empty() {
        v.push(delta(
            0,
            Value::object([
                ("type", Value::from("thinking_delta")),
                ("thinking", Value::from("")),
            ]),
        ));
    }
    for s in pieces(&think) {
        v.push(delta(
            0,
            Value::object([
                ("type", Value::from("thinking_delta")),
                ("thinking", Value::from(s)),
            ]),
        ));
    }
    v.push(delta(
        0,
        Value::object([
            ("type", Value::from("signature_delta")),
            ("signature", Value::from(signature(k, &think))),
        ]),
    ));
    v.push(stop(0));
    v.push(String::from("event: ping\ndata: {\"type\": \"ping\"}\n\n"));
    for (j, part) in p.parts.iter().enumerate() {
        let i = j + 1;
        match part {
            Part::Text(t) => {
                v.push(start(
                    i,
                    Value::object([("type", Value::from("text")), ("text", Value::from(""))]),
                ));
                for s in pieces(t) {
                    v.push(delta(
                        i,
                        Value::object([
                            ("type", Value::from("text_delta")),
                            ("text", Value::from(s)),
                        ]),
                    ));
                }
            }
            Part::Call(name, json) => {
                v.push(start(
                    i,
                    Value::object([
                        ("type", Value::from("tool_use")),
                        ("id", Value::from(format!("toolu_fake_{k}_{j}"))),
                        ("name", Value::from(name.as_str())),
                        ("input", Value::Object(Object::new())),
                    ]),
                ));
                v.push(delta(
                    i,
                    Value::object([
                        ("type", Value::from("input_json_delta")),
                        ("partial_json", Value::from("")),
                    ]),
                ));
                for s in pieces(json) {
                    v.push(delta(
                        i,
                        Value::object([
                            ("type", Value::from("input_json_delta")),
                            ("partial_json", Value::from(s)),
                        ]),
                    ));
                }
            }
        }
        v.push(stop(i));
    }
    let reason = match p.stop {
        "tool" => "tool_use",
        "max_tokens" => "max_tokens",
        "refusal" => "refusal",
        _ => "end_turn",
    };
    v.push(sse(
        "message_delta",
        &Value::object([
            ("type", Value::from("message_delta")),
            (
                "delta",
                Value::object([
                    ("stop_reason", Value::from(reason)),
                    ("stop_sequence", Value::Null),
                ]),
            ),
            (
                "usage",
                Value::object([("output_tokens", Value::from(20 + k as u64))]),
            ),
        ]),
    ));
    v.push(sse(
        "message_stop",
        &Value::object([("type", Value::from("message_stop"))]),
    ));
    v
}

fn deepseek_events(req: &Request, p: &Played) -> Vec<String> {
    let k = req.step;
    let chunk = |delta: Value, finish: Value, usage: Value| {
        let mut o = Object::new();
        o.insert("id", format!("fake-{k}"));
        o.insert("object", "chat.completion.chunk");
        o.insert("created", 1_793_084_907u64);
        o.insert("model", req.model.as_str());
        o.insert("system_fingerprint", "fake");
        o.insert(
            "choices",
            Value::Array(alloc::vec![Value::object([
                ("index", Value::from(0u64)),
                ("delta", delta),
                ("logprobs", Value::Null),
                ("finish_reason", finish),
            ])]),
        );
        o.insert("usage", usage);
        format!("data: {}\n\n", Value::Object(o))
    };
    let mut v = Vec::new();
    v.push(String::from(": keep-alive\n\n"));
    v.push(chunk(
        Value::object([
            ("role", Value::from("assistant")),
            ("content", Value::from("")),
        ]),
        Value::Null,
        Value::Null,
    ));
    for s in pieces(&p.reasoning) {
        v.push(chunk(
            Value::object([("reasoning_content", Value::from(s))]),
            Value::Null,
            Value::Null,
        ));
    }
    let mut call = 0;
    for part in &p.parts {
        match part {
            Part::Text(t) => {
                for s in pieces(t) {
                    v.push(chunk(
                        Value::object([("content", Value::from(s))]),
                        Value::Null,
                        Value::Null,
                    ));
                }
            }
            Part::Call(name, json) => {
                let first = Value::object([
                    ("index", Value::from(call as u64)),
                    ("id", Value::from(format!("call_fake_{k}_{call}"))),
                    ("type", Value::from("function")),
                    (
                        "function",
                        Value::object([
                            ("name", Value::from(name.as_str())),
                            ("arguments", Value::from("")),
                        ]),
                    ),
                ]);
                v.push(chunk(
                    Value::object([("tool_calls", Value::Array(alloc::vec![first]))]),
                    Value::Null,
                    Value::Null,
                ));
                for s in pieces(json) {
                    let frag = Value::object([
                        ("index", Value::from(call as u64)),
                        ("function", Value::object([("arguments", Value::from(s))])),
                    ]);
                    v.push(chunk(
                        Value::object([("tool_calls", Value::Array(alloc::vec![frag]))]),
                        Value::Null,
                        Value::Null,
                    ));
                }
                call += 1;
            }
        }
    }
    let reason = match p.stop {
        "tool" => "tool_calls",
        "max_tokens" => "length",
        "refusal" => "content_filter",
        _ => "stop",
    };
    let usage = Value::object([
        ("prompt_tokens", Value::from(150 + 10 * k as u64)),
        ("completion_tokens", Value::from(20 + k as u64)),
        ("total_tokens", Value::from(170 + 11 * k as u64)),
        (
            "prompt_tokens_details",
            Value::object([("cached_tokens", Value::from(50u64))]),
        ),
        ("prompt_cache_hit_tokens", Value::from(50u64)),
        ("prompt_cache_miss_tokens", Value::from(100 + 10 * k as u64)),
    ]);
    v.push(chunk(
        Value::object([("content", Value::from(""))]),
        Value::from(reason),
        usage,
    ));
    v.push(String::from("data: [DONE]\n\n"));
    v
}

// ---- validation --------------------------------------------------------------------------

fn s<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

/// Checks a request body the way the real service would (the parts this agent uses).
pub fn validate(provider: ProviderId, body: &[u8]) -> Result<Request, String> {
    let v = vibe_json::parse(body).map_err(|e| format!("body is not JSON: {e}"))?;
    let model = String::from(s(&v, "model").ok_or("model: missing")?);
    if v.get("stream").and_then(Value::as_bool) != Some(true) {
        return Err(String::from("stream: must be true"));
    }
    let msgs = v
        .get("messages")
        .and_then(Value::as_array)
        .ok_or("messages: missing")?;
    match provider {
        ProviderId::Anthropic => validate_anthropic(&v, msgs, model),
        ProviderId::DeepSeek => validate_deepseek(&v, msgs, model),
    }
}

fn validate_anthropic(v: &Value, msgs: &[Value], model: String) -> Result<Request, String> {
    if v.get("max_tokens")
        .and_then(Value::as_u64)
        .is_none_or(|n| n == 0)
    {
        return Err(String::from("max_tokens: required"));
    }
    for t in v
        .get("tools")
        .and_then(Value::as_array)
        .map_or(&[][..], |a| a)
    {
        if s(t, "name").is_none()
            || s(t, "description").is_none()
            || t.get("input_schema").and_then(Value::as_object).is_none()
        {
            return Err(String::from(
                "tools: each needs name, description, input_schema",
            ));
        }
    }
    if msgs.is_empty() {
        return Err(String::from("messages: at least one message is required"));
    }
    let mut script = String::new();
    let mut step = 0;
    let mut pending: Vec<String> = Vec::new();
    let mut results = Vec::new();
    for (i, m) in msgs.iter().enumerate() {
        let role = s(m, "role").ok_or("messages: role missing")?;
        let want = if i % 2 == 0 { "user" } else { "assistant" };
        if role != want {
            return Err(format!(
                "messages.{i}: roles must alternate between \"user\" and \"assistant\""
            ));
        }
        let content = m
            .get("content")
            .and_then(Value::as_array)
            .ok_or_else(|| format!("messages.{i}.content: want an array"))?;
        if content.is_empty() {
            return Err(format!("messages.{i}.content: must not be empty"));
        }
        if role == "user" {
            results.clear();
            for (j, id) in pending.iter().enumerate() {
                let b = content.get(j).ok_or_else(|| {
                    format!("messages.{i}: tool_use {id} has no tool_result right after it")
                })?;
                if s(b, "type") != Some("tool_result") || s(b, "tool_use_id") != Some(id) {
                    return Err(format!(
                        "messages.{i}.content.{j}: expected tool_result for {id}"
                    ));
                }
                results.push(String::from(
                    s(b, "content").ok_or("tool_result: content must be a string here")?,
                ));
            }
            pending.clear();
            for b in content {
                if s(b, "type") == Some("text") && s(b, "text").is_none_or(str::is_empty) {
                    return Err(format!(
                        "messages.{i}: text content blocks must be non-empty"
                    ));
                }
            }
            if i == 0 {
                script = String::from(
                    content
                        .iter()
                        .find_map(|b| s(b, "text"))
                        .ok_or("messages.0: no text")?,
                );
            }
        } else {
            let first = &content[0];
            let think = s(first, "thinking")
                .ok_or_else(|| format!("messages.{i}: the thinking block was not sent back"))?;
            if s(first, "type") != Some("thinking")
                || s(first, "signature") != Some(&signature(step, think))
            {
                return Err(format!(
                    "messages.{i}.content.0: Invalid `signature` in `thinking` block"
                ));
            }
            for b in content {
                if s(b, "type") == Some("tool_use") {
                    if b.get("input").and_then(Value::as_object).is_none() {
                        return Err(format!("messages.{i}: tool_use input must be an object"));
                    }
                    pending.push(String::from(s(b, "id").ok_or("tool_use: id missing")?));
                }
            }
            step += 1;
        }
    }
    if msgs.len().is_multiple_of(2) {
        return Err(String::from("the last message must be from the user"));
    }
    Ok(Request {
        model,
        script,
        step,
        results,
    })
}

fn validate_deepseek(v: &Value, msgs: &[Value], model: String) -> Result<Request, String> {
    if v.get("stream_options")
        .and_then(|o| o.get("include_usage"))
        .and_then(Value::as_bool)
        != Some(true)
    {
        return Err(String::from("stream_options.include_usage: expected true"));
    }
    let tools = v
        .get("tools")
        .and_then(Value::as_array)
        .map_or(&[][..], |a| a);
    for t in tools {
        let f = t.get("function");
        if s(t, "type") != Some("function")
            || f.and_then(|f| s(f, "name")).is_none()
            || f.and_then(|f| f.get("parameters")).is_none()
        {
            return Err(String::from(
                "tools: each must be {type: function, function: {name, parameters}}",
            ));
        }
    }
    let mut script = String::new();
    let mut step = 0;
    let mut pending: Vec<String> = Vec::new();
    let mut results = Vec::new();
    let mut prev = "";
    for (i, m) in msgs.iter().enumerate() {
        let role = s(m, "role").ok_or("messages: role missing")?;
        if !pending.is_empty() && role != "tool" {
            return Err(format!(
                "messages.{i}: an assistant message with tool_calls must be followed by tool messages for each call"
            ));
        }
        match role {
            "system" => {
                if i != 0 {
                    return Err(String::from("system message must come first here"));
                }
            }
            "user" => {
                if prev == "user" {
                    return Err(format!("messages.{i}: two user messages in a row"));
                }
                if script.is_empty() {
                    script = String::from(s(m, "content").ok_or("user content must be a string")?);
                }
                results.clear();
            }
            "tool" => {
                let id = s(m, "tool_call_id").ok_or("tool message without tool_call_id")?;
                if pending.first().map(String::as_str) != Some(id) {
                    return Err(format!(
                        "messages.{i}: tool_call_id {id} does not answer the pending call"
                    ));
                }
                pending.remove(0);
                results.push(String::from(
                    s(m, "content").ok_or("tool content must be a string")?,
                ));
            }
            "assistant" => {
                // With tools, every earlier reasoning_content must come back (else 400).
                let r = s(m, "reasoning_content").unwrap_or("");
                if !tools.is_empty() && r != reasoning_of(&script, step) {
                    return Err(format!(
                        "messages.{i}: reasoning_content must be passed back to the API"
                    ));
                }
                results.clear();
                for c in m
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map_or(&[][..], |a| a)
                {
                    let f = c.get("function").ok_or("tool_calls: function missing")?;
                    let args = s(f, "arguments").ok_or("tool_calls: arguments must be a string")?;
                    let _ = args;
                    pending.push(String::from(s(c, "id").ok_or("tool_calls: id missing")?));
                }
                step += 1;
            }
            _ => return Err(format!("messages.{i}: unknown role {role}")),
        }
        prev = role;
    }
    if !pending.is_empty() {
        return Err(String::from("tool calls without results"));
    }
    if prev != "user" && prev != "tool" {
        return Err(String::from(
            "the last message must be from the user or a tool",
        ));
    }
    Ok(Request {
        model,
        script,
        step,
        results,
    })
}
