//! Tools: a declaration ([`ToolSpec`]: name, description, typed parameters, whether it needs
//! the user's approval), the [`Tool`] trait the program implements, a [`Registry`], input
//! validation and the approval policy.
//!
//! Parameters are a flat list of typed fields, so the JSON Schema sent to the model and the
//! validation of what comes back are derived from one declaration and cannot disagree. The
//! model's input is untrusted: every call is validated before it runs (missing or unknown
//! fields, wrong types), and an invalid call is answered with an error the model can act on.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_json::{Object, Value};

use crate::message::ToolUse;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    String,
    Integer,
    Boolean,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::String => "string",
            Kind::Integer => "integer",
            Kind::Boolean => "boolean",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Param {
    pub name: &'static str,
    pub kind: Kind,
    pub required: bool,
    pub description: &'static str,
}

/// Whether a tool runs freely or asks first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    /// Reads: no approval.
    Free,
    /// Changes something (files, processes): the user approves.
    Ask,
}

#[derive(Clone, Copy, Debug)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub params: &'static [Param],
    pub permission: Permission,
}

impl ToolSpec {
    /// The JSON Schema of the input object.
    pub fn schema(&self) -> Value {
        let mut props = Object::new();
        let mut required = Vec::new();
        for p in self.params {
            let mut o = Object::new();
            o.insert("type", p.kind.name());
            o.insert("description", p.description);
            props.insert(p.name, Value::Object(o));
            if p.required {
                required.push(Value::from(p.name));
            }
        }
        let mut s = Object::new();
        s.insert("type", "object");
        s.insert("properties", Value::Object(props));
        s.insert("required", Value::Array(required));
        s.insert("additionalProperties", false);
        Value::Object(s)
    }

    /// Checks `input` against the parameters: an object, required fields present, no
    /// unknown fields, every field of its type (integers must fit an `i64`).
    pub fn validate(&self, input: &Value) -> Result<(), String> {
        let Some(o) = input.as_object() else {
            return Err(String::from("the input must be a JSON object"));
        };
        for (k, v) in o.iter() {
            let Some(p) = self.params.iter().find(|p| p.name == k) else {
                return Err(format!("unknown parameter '{k}'"));
            };
            let ok = match p.kind {
                Kind::String => v.as_str().is_some(),
                Kind::Integer => v.as_i64().is_some(),
                Kind::Boolean => v.as_bool().is_some(),
            };
            if !ok {
                return Err(format!("parameter '{k}' must be a {}", p.kind.name()));
            }
        }
        for p in self.params.iter().filter(|p| p.required) {
            if o.get(p.name).is_none() {
                return Err(format!("missing required parameter '{}'", p.name));
            }
        }
        Ok(())
    }
}

/// What a tool returns to the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn ok(s: impl Into<String>) -> ToolOutput {
        ToolOutput {
            content: s.into(),
            is_error: false,
        }
    }

    pub fn err(s: impl Into<String>) -> ToolOutput {
        ToolOutput {
            content: s.into(),
            is_error: true,
        }
    }
}

/// A tool the program provides. `C` is the program's context (the workspace, the interrupt
/// handle, limits): tools stay free of global state, and host tests pass their own.
pub trait Tool<C> {
    fn spec(&self) -> &ToolSpec;
    /// Runs a validated call.
    fn run(&mut self, input: &Value, cx: &mut C) -> ToolOutput;
    /// One line describing the call for the user (`read notes.txt`).
    fn summary(&self, input: &Value) -> String {
        let _ = input;
        String::from(self.spec().name)
    }
}

pub struct Registry<C> {
    tools: Vec<Box<dyn Tool<C>>>,
}

impl<C> Default for Registry<C> {
    fn default() -> Self {
        Registry { tools: Vec::new() }
    }
}

impl<C> Registry<C> {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, t: Box<dyn Tool<C>>) {
        self.tools.push(t);
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|t| *t.spec()).collect()
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut (dyn Tool<C> + 'static)> {
        self.tools
            .iter_mut()
            .find(|t| t.spec().name == name)
            .map(|b| &mut **b)
    }

    /// The tool for `call` if the call may run; otherwise the error result to send back
    /// (unknown tool, input that is not valid JSON, input that fails validation).
    pub fn check(&mut self, call: &ToolUse) -> Result<&mut (dyn Tool<C> + 'static), ToolOutput> {
        if let Some(raw) = &call.invalid {
            let mut o = Object::new();
            o.insert("INVALID_JSON", raw.as_str());
            return Err(ToolOutput::err(alloc::string::ToString::to_string(
                &Value::Object(o),
            )));
        }
        let Some(t) = self.get_mut(&call.name) else {
            return Err(ToolOutput::err(format!("unknown tool '{}'", call.name)));
        };
        if let Err(e) = t.spec().validate(&call.input) {
            return Err(ToolOutput::err(format!(
                "invalid input for {}: {e}",
                call.name
            )));
        }
        Ok(t)
    }
}

/// What to do before running a tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    /// Ask the user (yes / no / always for this session).
    Ask,
    /// Nobody to ask: refuse.
    Deny,
}

/// The approval policy: reads are free; changes ask, unless `--yes` or "always" was given
/// for that tool this session; with nobody to ask (non-interactive), changes are refused.
#[derive(Clone, Debug, Default)]
pub struct Approvals {
    pub yes_all: bool,
    pub interactive: bool,
    always: Vec<String>,
}

impl Approvals {
    pub fn new(yes_all: bool, interactive: bool) -> Approvals {
        Approvals {
            yes_all,
            interactive,
            always: Vec::new(),
        }
    }

    pub fn decide(&self, spec: &ToolSpec) -> Decision {
        if spec.permission == Permission::Free
            || self.yes_all
            || self.always.iter().any(|a| a == spec.name)
        {
            Decision::Allow
        } else if self.interactive {
            Decision::Ask
        } else {
            Decision::Deny
        }
    }

    /// "Always" for `name` for the rest of the session.
    pub fn allow_always(&mut self, name: &str) {
        if !self.always.iter().any(|a| a == name) {
            self.always.push(String::from(name));
        }
    }
}

/// The result sent when the user (or the non-interactive policy) refuses a call.
pub fn refused(spec: &ToolSpec, interactive: bool) -> ToolOutput {
    ToolOutput::err(if interactive {
        format!(
            "the user declined this {} call; do not retry it, ask the user or continue without it",
            spec.name
        )
    } else {
        format!(
            "permission denied: {} needs approval and the agent runs non-interactively without --yes",
            spec.name
        )
    })
}
