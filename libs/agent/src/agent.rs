//! The agent loop as a state machine: no I/O, no clock. The driver asks [`Agent::step`] what
//! to do, does it (send a request, feed the response bytes, run the tools, sleep), and
//! reports back; the agent keeps the conversation valid whatever happens (errors, cut
//! streams, cancellation).
//!
//! ```text
//!  prompt ─▶ Send ─▶ Receive ──(tool calls)──▶ RunTools ──(all results)──▶ Send ...
//!               ▲       │ retryable error
//!               └─ Sleep◀┘            end of turn / error / cancel ─▶ Done(outcome)
//! ```

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_http::push::ResponseDecoder;
use vibe_http::sse;

use crate::Event;
use crate::message::{Block, Conversation, Message, Role, ToolUse};
use crate::provider::{
    Decoder, Flow, Outgoing, Provider, Reply, Settings, Stop, StreamError, Usage,
};
use crate::tool::{ToolOutput, ToolSpec};

/// Attempts after the first failure of one request.
pub const MAX_RETRIES: u32 = 4;
/// Longest `retry-after` the agent waits by itself (longer: it reports and stops).
pub const MAX_RETRY_AFTER_S: u64 = 60;
/// Model requests in one turn (a runaway tool loop ends here).
pub const MAX_REQUESTS_PER_TURN: u32 = 50;
/// Error bodies kept (bytes).
const ERROR_BODY_MAX: usize = 16 * 1024;
/// Largest server-sent event.
const EVENT_MAX: usize = 8 << 20;

/// What the driver must do next.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do: waiting for a prompt.
    Idle,
    /// Take [`Agent::request`] and send it.
    Send,
    /// Read the response; give its bytes to [`Agent::feed`], its end to [`Agent::eof`].
    Receive,
    /// Run [`Agent::pending_tools`], answering each with [`Agent::tool_done`].
    RunTools,
    /// Wait this many milliseconds, then call [`Agent::retry_now`].
    Sleep(u64),
    /// The turn is over.
    Done(Outcome),
}

/// How a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The model finished its answer.
    Answered,
    /// Ended early for a reason the user should see (no error on the transport).
    Stopped(String),
    Cancelled,
    Failed(Failure),
}

/// Why a turn failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailKind,
    /// What happened and what to do about it, for a person.
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailKind {
    /// Nothing listens at the endpoint (the relay is not running).
    Unreachable,
    /// The network is down or the transfer broke before a response.
    Network,
    /// An HTTP error status (after retries for the retryable ones).
    Http(u16),
    /// The response started but did not complete (cut, malformed, error event).
    Stream,
}

/// Transport failures the driver reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Connection refused: no server at the endpoint.
    Refused,
    /// Anything else (unreachable, timeout, reset), with the system's words.
    Other(String),
    /// A failure that retrying cannot fix (a refused certificate, no entropy source): the
    /// whole message, shown as is.
    Fatal(String),
}

enum State {
    Idle,
    Ready,
    Receiving(Box<Rx>),
    Tools {
        calls: Vec<ToolUse>,
        results: Vec<Option<ToolOutput>>,
    },
    Sleeping(u64),
    Done(Outcome),
}

struct Rx {
    http: ResponseDecoder,
    sse: sse::Parser,
    body: Vec<u8>,
    /// Decided when the head arrives: `Some` for a 200 event stream.
    stream: Option<Box<dyn Decoder>>,
    head_seen: bool,
    /// Only a status line + headers: an error response.
    status: u16,
    retry_after: Option<u64>,
    should_retry: Option<bool>,
}

pub struct Agent {
    provider: Box<dyn Provider>,
    pub settings: Settings,
    tools: Vec<ToolSpec>,
    conv: Conversation,
    state: State,
    /// Failures of the current request.
    attempts: u32,
    /// Requests in the current turn.
    requests: u32,
    usage: Usage,
    endpoint: String,
    /// The provider is called directly with a stored key (not through the relay).
    direct: bool,
}

impl Agent {
    /// `endpoint` is only used in messages (`http://10.0.2.2:8787`).
    pub fn new(
        provider: Box<dyn Provider>,
        settings: Settings,
        tools: Vec<ToolSpec>,
        conv: Conversation,
        endpoint: &str,
    ) -> Agent {
        Agent {
            provider,
            settings,
            tools,
            conv,
            state: State::Idle,
            attempts: 0,
            requests: 0,
            usage: Usage::default(),
            endpoint: String::from(endpoint),
            direct: false,
        }
    }

    /// The provider is called directly at `origin` with a stored key: messages say so, and a
    /// redirect is refused as such.
    pub fn set_direct(&mut self, origin: &str) {
        self.direct = true;
        self.endpoint = String::from(origin);
    }

    /// Rewrites the message of a failed turn (the direct path redacts what a server echoed).
    pub fn map_failure(&mut self, f: &dyn Fn(&str) -> String) {
        if let State::Done(Outcome::Failed(fl)) = &mut self.state {
            fl.message = f(&fl.message);
        }
    }

    pub fn conversation(&self) -> &Conversation {
        &self.conv
    }

    pub fn provider(&self) -> &dyn Provider {
        &*self.provider
    }

    /// Tokens used since the agent started.
    pub fn usage(&self) -> Usage {
        self.usage
    }

    pub fn step(&self) -> Step {
        match &self.state {
            State::Idle => Step::Idle,
            State::Ready => Step::Send,
            State::Receiving(_) => Step::Receive,
            State::Tools { .. } => Step::RunTools,
            State::Sleeping(ms) => Step::Sleep(*ms),
            State::Done(o) => Step::Done(o.clone()),
        }
    }

    /// Starts a turn with the user's text. Returns `false` if a turn is still running.
    pub fn prompt(&mut self, text: &str, sink: &mut dyn FnMut(Event)) -> bool {
        if !matches!(self.state, State::Idle | State::Done(_)) {
            return false;
        }
        // A session that stopped in the middle of tool calls: answer them first.
        if let Some(f) = self
            .conv
            .close_open_calls("not run: the session was interrupted")
        {
            sink(Event::Log(&f));
        }
        let f = self
            .conv
            .push(Role::User, alloc::vec![Block::Text(String::from(text))]);
        sink(Event::Log(&f));
        self.requests = 0;
        self.attempts = 0;
        self.state = State::Ready;
        true
    }

    /// Back to idle after a finished turn.
    pub fn reset(&mut self) {
        if matches!(self.state, State::Done(_)) {
            self.state = State::Idle;
        }
    }

    /// The request to send (call on [`Step::Send`]); the agent then expects the response.
    pub fn request(&mut self) -> Outgoing {
        let out = self
            .provider
            .encode(&self.settings, &self.conv.messages, &self.tools);
        self.requests += 1;
        self.state = State::Receiving(Box::new(Rx {
            http: ResponseDecoder::new(false),
            sse: sse::Parser::new(EVENT_MAX),
            body: Vec::new(),
            stream: None,
            head_seen: false,
            status: 0,
            retry_after: None,
            should_retry: None,
        }));
        out
    }

    /// Response bytes as they arrive.
    pub fn feed(&mut self, bytes: &[u8], sink: &mut dyn FnMut(Event)) {
        let State::Receiving(rx) = &mut self.state else {
            return;
        };
        let mut body = Vec::new();
        if let Err(e) = rx.http.feed(bytes, &mut body) {
            return self.fail_stream(&format!("bad HTTP response from {}: {e}", self.endpoint));
        }
        if !rx.head_seen
            && let Some(h) = rx.http.head()
        {
            rx.head_seen = true;
            rx.status = h.status;
            rx.retry_after = h.retry_after_secs();
            rx.should_retry = h.header("x-should-retry").map(|v| v.trim() == "true");
            let ctype = h.header("content-type").unwrap_or("");
            if h.status == 200 && ctype.contains("text/event-stream") {
                rx.stream = Some(self.provider.decoder(&self.settings));
            } else if h.status == 200 {
                let msg = format!(
                    "the server at {} answered 200 without an event stream (content-type '{ctype}'): is it the vibeOS relay?",
                    self.endpoint
                );
                return self.fail_stream(&msg);
            }
        }
        if body.is_empty() {
            return self.check_done(sink);
        }
        if rx.stream.is_none() {
            let room = ERROR_BODY_MAX.saturating_sub(rx.body.len());
            rx.body.extend_from_slice(&body[..body.len().min(room)]);
            return self.check_done(sink);
        }
        let mut evs = Vec::new();
        if let Err(e) = rx.sse.feed(&body, &mut |e| evs.push(e)) {
            return self.fail_stream(&format!("malformed event stream: {e}"));
        }
        for ev in &evs {
            let State::Receiving(rx) = &mut self.state else {
                return;
            };
            let dec = rx.stream.as_mut().unwrap();
            match dec.event(ev, sink) {
                Ok(Flow::More) => {}
                Ok(Flow::End) => {
                    let r = dec.finish();
                    return match r {
                        Ok(reply) => self.on_reply(reply, sink),
                        Err(e) => self.stream_error(e),
                    };
                }
                Err(e) => return self.stream_error(e),
            }
        }
        self.check_done(sink);
    }

    /// An error response may be complete before the connection closes.
    fn check_done(&mut self, sink: &mut dyn FnMut(Event)) {
        if let State::Receiving(rx) = &self.state
            && rx.stream.is_none()
            && rx.http.is_done()
        {
            self.http_error(sink);
        }
    }

    /// The connection ended.
    pub fn eof(&mut self, sink: &mut dyn FnMut(Event)) {
        let State::Receiving(rx) = &mut self.state else {
            return;
        };
        let complete = rx.http.finish();
        if !rx.head_seen {
            return self.transport(
                Transport::Other(String::from("the connection closed before a response")),
                sink,
            );
        }
        if rx.stream.is_none() {
            return self.http_error(sink);
        }
        let _ = complete;
        let cut = rx.sse.finish();
        let _ = cut;
        self.fail_stream("the connection closed before the response was complete (the stream was cut); nothing was kept, ask again");
    }

    /// The transport failed (connect, read, write).
    pub fn transport(&mut self, t: Transport, sink: &mut dyn FnMut(Event)) {
        let started = matches!(&self.state, State::Receiving(rx) if rx.head_seen);
        if started {
            let why = match &t {
                Transport::Refused => String::from("connection refused"),
                Transport::Other(s) | Transport::Fatal(s) => s.clone(),
            };
            return self.fail_stream(&format!(
                "the connection broke in the middle of the response ({why})"
            ));
        }
        match t {
            Transport::Refused if self.direct => self.retry_or_fail(
                None,
                FailKind::Network,
                format!("cannot reach {} (connection refused)", self.endpoint),
                sink,
            ),
            Transport::Fatal(msg) => self.fail(FailKind::Network, msg),
            Transport::Refused => self.fail(
                FailKind::Unreachable,
                format!(
                    "cannot reach the relay at {} (connection refused). Start it on the host with `cargo xtask relay` (or `cargo xtask run --relay`).",
                    self.endpoint
                ),
            ),
            Transport::Other(why) => self.retry_or_fail(None, FailKind::Network, format!("network error talking to {}: {why}", self.endpoint), sink),
        }
    }

    /// The sleep after a retryable error is over.
    pub fn retry_now(&mut self) {
        if matches!(self.state, State::Sleeping(_)) {
            self.state = State::Ready;
        }
    }

    /// The tool calls to run (on [`Step::RunTools`]), in order.
    pub fn pending_tools(&self) -> Vec<ToolUse> {
        match &self.state {
            State::Tools { calls, results } => calls
                .iter()
                .zip(results)
                .filter(|(_, r)| r.is_none())
                .map(|(c, _)| c.clone())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// The result of one call; when every call has one, they go back to the model.
    pub fn tool_done(&mut self, id: &str, out: ToolOutput, sink: &mut dyn FnMut(Event)) {
        let State::Tools { calls, results } = &mut self.state else {
            return;
        };
        if let Some(i) = calls.iter().position(|c| c.id == id) {
            results[i] = Some(out);
        }
        if results.iter().all(Option::is_some) {
            let blocks = calls
                .iter()
                .zip(results.iter_mut())
                .map(|(c, r)| {
                    let r = r.take().unwrap();
                    Block::ToolResult {
                        tool_use_id: c.id.clone(),
                        content: r.content,
                        is_error: r.is_error,
                    }
                })
                .collect();
            let f = self.conv.push(Role::User, blocks);
            sink(Event::Log(&f));
            self.state = if self.requests >= MAX_REQUESTS_PER_TURN {
                State::Done(Outcome::Stopped(format!(
                    "stopped after {MAX_REQUESTS_PER_TURN} model requests in one turn"
                )))
            } else {
                State::Ready
            };
        }
    }

    /// Ctrl-C: abandons the request or the remaining tool calls. The conversation stays
    /// valid: a partial response is dropped, unanswered calls are answered as cancelled.
    pub fn cancel(&mut self, sink: &mut dyn FnMut(Event)) {
        match &mut self.state {
            State::Idle | State::Done(_) => return,
            State::Tools { calls, results } => {
                for r in results.iter_mut().filter(|r| r.is_none()) {
                    *r = Some(ToolOutput::err(
                        "cancelled by the user (Ctrl-C) before it ran",
                    ));
                }
                let blocks = calls
                    .iter()
                    .zip(results.iter_mut())
                    .map(|(c, r)| {
                        let r = r.take().unwrap();
                        Block::ToolResult {
                            tool_use_id: c.id.clone(),
                            content: r.content,
                            is_error: r.is_error,
                        }
                    })
                    .collect();
                let f = self.conv.push(Role::User, blocks);
                sink(Event::Log(&f));
            }
            _ => {}
        }
        self.state = State::Done(Outcome::Cancelled);
    }

    fn fail(&mut self, kind: FailKind, message: String) {
        self.state = State::Done(Outcome::Failed(Failure { kind, message }));
    }

    fn fail_stream(&mut self, why: &str) {
        self.fail(FailKind::Stream, String::from(why));
    }

    fn stream_error(&mut self, e: StreamError) {
        match e {
            StreamError::Malformed(w) => {
                self.fail_stream(&format!("malformed response from the model server: {w}"))
            }
            StreamError::Api { kind, message } => {
                let k = if kind.is_empty() {
                    String::from("error")
                } else {
                    kind
                };
                self.fail_stream(&format!("the model server reported an error during the response ({k}): {message}; nothing was kept, ask again"))
            }
        }
    }

    fn retry_or_fail(
        &mut self,
        retry_after: Option<u64>,
        kind: FailKind,
        message: String,
        sink: &mut dyn FnMut(Event),
    ) {
        self.attempts += 1;
        if let Some(ra) = retry_after
            && ra > MAX_RETRY_AFTER_S
        {
            return self.fail(
                kind,
                format!("{message} (the server asks to wait {ra} s; try again later)"),
            );
        }
        if self.attempts > MAX_RETRIES {
            return self.fail(
                kind,
                format!("{message} (gave up after {} attempts)", self.attempts),
            );
        }
        let ms = retry_delay_ms(self.attempts, retry_after);
        sink(Event::Retrying {
            attempt: self.attempts,
            delay_ms: ms,
            reason: &message,
        });
        self.state = State::Sleeping(ms);
    }

    fn http_error(&mut self, sink: &mut dyn FnMut(Event)) {
        let State::Receiving(rx) = &mut self.state else {
            return;
        };
        let status = rx.status;
        let body = core::mem::take(&mut rx.body);
        let (retry_after, should_retry) = (rx.retry_after, rx.should_retry);
        if self.direct && (300..400).contains(&status) {
            // Never followed: the request carried the key.
            return self.fail(
                FailKind::Http(status),
                crate::direct::redirect_message(status),
            );
        }
        let e = self.provider.error(status, &body);
        let detail = if e.message.is_empty() {
            String::from("(no details)")
        } else {
            e.message.clone()
        };
        let spend_cap =
            e.code.contains("spend_limit") || (status == 429 && e.message.contains("usage limits"));
        let retryable = match should_retry {
            Some(v) => v,
            None => matches!(status, 408 | 409 | 429) || status >= 500,
        } && !spend_cap;
        let what = match status {
            400 | 422 => "the request was rejected",
            401 | 403 if self.direct => {
                "the stored API key was refused (replace it with /key set, or check it with the provider)"
            }
            401 => "authentication failed (check the API key on the host)",
            402 => "billing problem (balance or payment)",
            403 => "permission denied",
            404 => "not found (wrong model name, or not the vibeOS relay)",
            413 => "the request is too large",
            429 if spend_cap => "spend limit reached",
            429 => "rate limited",
            503 | 529 => "the model server is overloaded",
            s if s >= 500 => "the model server had an error",
            _ => "unexpected HTTP status",
        };
        let msg = format!("{what} (HTTP {status}): {detail}");
        if retryable {
            self.retry_or_fail(retry_after, FailKind::Http(status), msg, sink);
        } else {
            self.fail(FailKind::Http(status), msg);
        }
    }

    fn on_reply(&mut self, reply: Reply, sink: &mut dyn FnMut(Event)) {
        self.attempts = 0;
        self.usage.add(&reply.usage);
        sink(Event::Usage(&reply.usage));
        let Reply {
            mut blocks, stop, ..
        } = reply;
        let has_calls = blocks.iter().any(|b| matches!(b, Block::ToolUse(_)));
        match stop {
            Stop::Refusal => {
                // A refusal can cut a tool call in the middle: never run it, never replay it.
                blocks.retain(|b| !matches!(b, Block::ToolUse(_)));
                self.commit(blocks, sink);
                self.state = State::Done(Outcome::Stopped(String::from(
                    "the model declined to continue (refusal)",
                )));
            }
            Stop::MaxTokens => {
                self.commit(blocks, sink);
                if let Some(f) = self
                    .conv
                    .close_open_calls("not run: the reply hit max_tokens, so the input may be cut")
                {
                    sink(Event::Log(&f));
                }
                self.state = State::Done(Outcome::Stopped(format!(
                    "the reply reached max_tokens ({}); raise max_tokens in /data/etc/agent.conf or ask for less",
                    self.settings.max_tokens
                )));
            }
            Stop::Pause => {
                self.commit(blocks, sink);
                self.state = if self.requests >= MAX_REQUESTS_PER_TURN {
                    State::Done(Outcome::Stopped(String::from(
                        "stopped: too many continuations",
                    )))
                } else {
                    State::Ready
                };
            }
            Stop::ContextFull => {
                self.commit(blocks, sink);
                let _ = self
                    .conv
                    .close_open_calls("not run: the context window is full");
                self.state = State::Done(Outcome::Stopped(String::from(
                    "the conversation fills the model's context window: start a new session",
                )));
            }
            Stop::ToolUse | Stop::EndTurn if has_calls => {
                let calls: Vec<ToolUse> = blocks
                    .iter()
                    .filter_map(|b| match b {
                        Block::ToolUse(t) => Some(t.clone()),
                        _ => None,
                    })
                    .collect();
                self.commit(blocks, sink);
                let n = calls.len();
                self.state = State::Tools {
                    calls,
                    results: (0..n).map(|_| None).collect(),
                };
            }
            Stop::ToolUse | Stop::EndTurn => {
                self.commit(blocks, sink);
                self.state = State::Done(Outcome::Answered);
            }
            Stop::Other(r) => {
                self.commit(blocks, sink);
                let _ = self
                    .conv
                    .close_open_calls("not run: the reply was interrupted");
                self.state =
                    State::Done(Outcome::Stopped(format!("the model stopped early ({r})")));
            }
        }
    }

    fn commit(&mut self, blocks: Vec<Block>, sink: &mut dyn FnMut(Event)) {
        let f: Message = self.conv.push(Role::Assistant, blocks);
        if !f.blocks.is_empty() {
            sink(Event::Log(&f));
        }
    }
}

/// Backoff before retry `attempt` (1-based): the server's `retry-after` when given, else
/// 0.5 s doubling up to 8 s.
pub fn retry_delay_ms(attempt: u32, retry_after_s: Option<u64>) -> u64 {
    match retry_after_s {
        Some(s) => s.min(MAX_RETRY_AFTER_S) * 1000,
        None => (500u64 << attempt.saturating_sub(1).min(4)).min(8000),
    }
}
