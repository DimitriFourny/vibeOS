//! The conversation, in a provider-neutral form: what the session log stores and what each
//! provider module translates to and from its wire format.
//!
//! Invariants kept by [`Conversation`] (both wire formats require them): messages alternate
//! user / assistant starting with the user; an assistant message's tool calls are answered,
//! all of them, at the start of the next user message.

use alloc::string::String;
use alloc::vec::Vec;

use vibe_json::{Object, Value};

/// Which wire format a provider speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderId {
    Anthropic,
    DeepSeek,
}

impl ProviderId {
    pub fn name(self) -> &'static str {
        match self {
            ProviderId::Anthropic => "anthropic",
            ProviderId::DeepSeek => "deepseek",
        }
    }

    pub fn parse(s: &str) -> Option<ProviderId> {
        match s {
            "anthropic" | "claude" => Some(ProviderId::Anthropic),
            "deepseek" => Some(ProviderId::DeepSeek),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Assistant => "assistant",
        }
    }
}

/// One piece of a message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Text(String),
    /// The model's visible reasoning (DeepSeek `reasoning_content`), sent back as received.
    Reasoning(String),
    ToolUse(ToolUse),
    ToolResult {
        tool_use_id: String,
        content: String,
        is_error: bool,
    },
    /// A provider-specific block replayed byte for byte to the same provider (Anthropic
    /// `thinking`, `redacted_thinking`, `fallback`, ...), dropped for any other.
    Opaque {
        provider: ProviderId,
        value: Value,
    },
}

/// A tool call from the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    /// The parsed input (an object; `{}` when the model's JSON was not valid).
    pub input: Value,
    /// The arguments text exactly as received, when the provider sends text (replayed as is).
    pub raw: Option<String>,
    /// Set when the input was not a valid JSON object: why. The call is answered with an
    /// error instead of being run.
    pub invalid: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub blocks: Vec<Block>,
}

impl Message {
    pub fn tool_uses(&self) -> impl Iterator<Item = &ToolUse> {
        self.blocks.iter().filter_map(|b| match b {
            Block::ToolUse(t) => Some(t),
            _ => None,
        })
    }

    /// The text blocks, concatenated.
    pub fn text(&self) -> String {
        let mut s = String::new();
        for b in &self.blocks {
            if let Block::Text(t) = b {
                s.push_str(t);
            }
        }
        s
    }
}

/// The messages of a session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Conversation {
    pub messages: Vec<Message>,
}

impl Conversation {
    pub fn new() -> Conversation {
        Conversation::default()
    }

    /// Adds blocks of `role`, merging into the last message when it has the same role (a
    /// prompt typed after interrupted tool results, a continued turn). Returns the fragment
    /// actually added (for the session log).
    pub fn push(&mut self, role: Role, blocks: Vec<Block>) -> Message {
        let frag = Message { role, blocks };
        if frag.blocks.is_empty() {
            return frag;
        }
        match self.messages.last_mut() {
            Some(m) if m.role == role => m.blocks.extend(frag.blocks.iter().cloned()),
            None if role == Role::Assistant => return frag, // never first
            _ => self.messages.push(frag.clone()),
        }
        frag
    }

    /// The tool calls of the last assistant message that have no result yet.
    pub fn unanswered(&self) -> Vec<&ToolUse> {
        let Some(last) = self.messages.last() else {
            return Vec::new();
        };
        if last.role == Role::Assistant {
            return last.tool_uses().collect();
        }
        // Results present in the last user message answer the assistant message before it.
        let n = self.messages.len();
        if n < 2 {
            return Vec::new();
        }
        let answered: Vec<&str> = last
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::ToolResult { tool_use_id, .. } => Some(tool_use_id.as_str()),
                _ => None,
            })
            .collect();
        self.messages[n - 2]
            .tool_uses()
            .filter(|t| !answered.contains(&t.id.as_str()))
            .collect()
    }

    /// Answers every unanswered tool call with an error saying why (an interrupted session).
    /// Returns the fragment added, if any.
    pub fn close_open_calls(&mut self, why: &str) -> Option<Message> {
        let ids: Vec<String> = self.unanswered().iter().map(|t| t.id.clone()).collect();
        if ids.is_empty() {
            return None;
        }
        let blocks = ids
            .into_iter()
            .map(|id| Block::ToolResult {
                tool_use_id: id,
                content: String::from(why),
                is_error: true,
            })
            .collect();
        if self.messages.last().is_some_and(|m| m.role == Role::User) {
            // Results go before any text in that message.
            let m = self.messages.last_mut().unwrap();
            let k = m
                .blocks
                .iter()
                .position(|b| !matches!(b, Block::ToolResult { .. }))
                .unwrap_or(m.blocks.len());
            let frag: Vec<Block> = blocks;
            for (i, b) in frag.iter().enumerate() {
                m.blocks.insert(k + i, b.clone());
            }
            return Some(Message {
                role: Role::User,
                blocks: frag,
            });
        }
        Some(self.push(Role::User, blocks))
    }
}

// ---- the neutral JSON form (session log) ---------------------------------------------------

fn obj(pairs: &[(&str, Value)]) -> Value {
    let mut o = Object::new();
    for (k, v) in pairs {
        o.insert(*k, v.clone());
    }
    Value::Object(o)
}

impl Block {
    pub fn to_json(&self) -> Value {
        match self {
            Block::Text(t) => obj(&[("type", "text".into()), ("text", t.as_str().into())]),
            Block::Reasoning(t) => {
                obj(&[("type", "reasoning".into()), ("text", t.as_str().into())])
            }
            Block::ToolUse(t) => {
                let mut o = Object::new();
                o.insert("type", "tool_use");
                o.insert("id", t.id.as_str());
                o.insert("name", t.name.as_str());
                o.insert("input", t.input.clone());
                if let Some(r) = &t.raw {
                    o.insert("raw", r.as_str());
                }
                if let Some(w) = &t.invalid {
                    o.insert("invalid", w.as_str());
                }
                Value::Object(o)
            }
            Block::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => obj(&[
                ("type", "tool_result".into()),
                ("tool_use_id", tool_use_id.as_str().into()),
                ("content", content.as_str().into()),
                ("is_error", (*is_error).into()),
            ]),
            Block::Opaque { provider, value } => obj(&[
                ("type", "opaque".into()),
                ("provider", provider.name().into()),
                ("block", value.clone()),
            ]),
        }
    }

    pub fn from_json(v: &Value) -> Option<Block> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        Some(match v.get("type")?.as_str()? {
            "text" => Block::Text(s("text")?),
            "reasoning" => Block::Reasoning(s("text")?),
            "tool_use" => Block::ToolUse(ToolUse {
                id: s("id")?,
                name: s("name")?,
                input: v.get("input")?.clone(),
                raw: s("raw"),
                invalid: s("invalid"),
            }),
            "tool_result" => Block::ToolResult {
                tool_use_id: s("tool_use_id")?,
                content: s("content")?,
                is_error: v.get("is_error").and_then(Value::as_bool).unwrap_or(false),
            },
            "opaque" => Block::Opaque {
                provider: ProviderId::parse(v.get("provider")?.as_str()?)?,
                value: v.get("block")?.clone(),
            },
            _ => return None,
        })
    }
}

impl Message {
    pub fn to_json(&self) -> Value {
        obj(&[
            ("role", self.role.name().into()),
            (
                "content",
                Value::Array(self.blocks.iter().map(Block::to_json).collect()),
            ),
        ])
    }

    pub fn from_json(v: &Value) -> Option<Message> {
        let role = match v.get("role")?.as_str()? {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => return None,
        };
        let blocks = v
            .get("content")?
            .as_array()?
            .iter()
            .map(Block::from_json)
            .collect::<Option<Vec<_>>>()?;
        Some(Message { role, blocks })
    }
}
