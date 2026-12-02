//! # vibe-agent — the core of the vibeOS agent
//!
//! A pure library (`no_std` + `alloc`, no syscalls): bytes in, events out. The program
//! (`user/agent`) does the I/O — sockets, files, processes, the terminal — and drives
//! [`Agent`], so everything here is tested on the host from scripted streams.
//!
//! | module | what |
//! |---|---|
//! | [`message`] | the conversation in a provider-neutral form (text, reasoning, tool calls and results, opaque provider blocks) |
//! | [`provider`] | the wire formats behind one trait: [`provider::anthropic`] (Messages API) and [`provider::deepseek`] (Chat Completions) |
//! | [`agent`] | the loop as a state machine: send, stream, run tools, send results, until the model stops; retries, cancellation |
//! | [`tool`] | tool declarations, the `Tool` trait, the registry, input validation, the approval policy |
//! | [`session`] | the session log (one JSON object per line) for save and resume |
//! | [`config`] | `/data/etc/agent.conf` and the choice of provider (with the relay's `/status`) |
//! | [`workspace`] | confinement of paths to the workspace root |
//! | [`text`] | exact-string edits, line windows, search matches, truncation |
//! | [`prompt`] | the system prompt |
//! | [`fake`] | a scripted fake model server in both wire formats, for tests |

#![no_std]

extern crate alloc;

pub mod agent;
pub mod config;
pub mod direct;
pub mod fake;
pub mod keystore;
pub mod message;
pub mod prompt;
pub mod provider;
pub mod session;
pub mod text;
pub mod tool;
pub mod workspace;

pub use agent::{Agent, FailKind, Failure, Outcome, Step, Transport};
pub use message::{Block, Conversation, Message, ProviderId, Role, ToolUse};
pub use provider::{Settings, Usage};

/// What the agent reports while it works (to show, or to log).
#[derive(Debug)]
pub enum Event<'a> {
    /// Streamed answer text.
    Text(&'a str),
    /// Streamed reasoning text (shown dimmed, or not at all).
    Reasoning(&'a str),
    /// The model started a call to this tool (its input is still streaming).
    ToolStart(&'a str),
    /// Anthropic server-side fallback: `from` declined and `to` answers (in this turn, or,
    /// `sticky`, the whole turn because the conversation fell back earlier).
    Fallback {
        from: &'a str,
        to: &'a str,
        sticky: bool,
    },
    /// A retryable error: the agent waits `delay_ms`, then tries again.
    Retrying {
        attempt: u32,
        delay_ms: u64,
        reason: &'a str,
    },
    /// The usage of one response.
    Usage(&'a Usage),
    /// A fragment added to the conversation: append it to the session log.
    Log(&'a Message),
}
