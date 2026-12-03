//! The whole agent loop driven from scripted streams, in both wire formats: answers, tool
//! round trips, every error the transport and the services produce, cut and malformed
//! streams, cancellation, tool input split at every byte position, the session log.

use std::collections::HashMap;

use vibe_agent::fake::{self, Response};
use vibe_agent::provider::{self, Settings};
use vibe_agent::tool::{
    Approvals, Decision, Kind, Param, Permission, Registry, Tool, ToolOutput, ToolSpec,
};
use vibe_agent::{
    Agent, Block, Conversation, Event, FailKind, Outcome, ProviderId, Role, Step, Transport,
    session,
};
use vibe_json::Value;

const BOTH: [ProviderId; 2] = [ProviderId::Anthropic, ProviderId::DeepSeek];

// ---- tools over an in-memory file system --------------------------------------------------

#[derive(Default)]
struct Fs {
    files: HashMap<String, String>,
    runs: usize,
}

const PATH: Param = Param {
    name: "path",
    kind: Kind::String,
    required: true,
    description: "file path",
};

static READ: ToolSpec = ToolSpec {
    name: "read",
    description: "Read a file",
    params: &[PATH],
    permission: Permission::Free,
};

static WRITE: ToolSpec = ToolSpec {
    name: "write",
    description: "Write a file",
    params: &[
        PATH,
        Param {
            name: "content",
            kind: Kind::String,
            required: true,
            description: "the text",
        },
    ],
    permission: Permission::Ask,
};

struct ReadTool;
struct WriteTool;

impl Tool<Fs> for ReadTool {
    fn spec(&self) -> &ToolSpec {
        &READ
    }
    fn run(&mut self, input: &Value, fs: &mut Fs) -> ToolOutput {
        fs.runs += 1;
        match fs.files.get(input.get("path").unwrap().as_str().unwrap()) {
            Some(t) => ToolOutput::ok(t.clone()),
            None => ToolOutput::err("no such file"),
        }
    }
}

impl Tool<Fs> for WriteTool {
    fn spec(&self) -> &ToolSpec {
        &WRITE
    }
    fn run(&mut self, input: &Value, fs: &mut Fs) -> ToolOutput {
        fs.runs += 1;
        let p = input.get("path").unwrap().as_str().unwrap();
        let c = input.get("content").unwrap().as_str().unwrap();
        fs.files.insert(p.into(), c.into());
        ToolOutput::ok(format!("wrote {} bytes to {p}", c.len()))
    }
}

fn registry() -> Registry<Fs> {
    let mut r = Registry::new();
    r.add(Box::new(ReadTool));
    r.add(Box::new(WriteTool));
    r
}

// ---- a driver that plays the fake server ---------------------------------------------------

struct Rig {
    agent: Agent,
    tools: Registry<Fs>,
    fs: Fs,
    approvals: Approvals,
    /// How response bytes are cut before feeding (0 = in one piece, n = pieces of n bytes).
    piece: usize,
    text: String,
    log: Vec<String>,
    retries: Vec<u64>,
    attempts: HashMap<String, u32>,
    requests: usize,
    /// Cancel when a request reaches this number (0 = never).
    cancel_at_request: usize,
    cancel_in_tools: bool,
}

fn settings(model: &str) -> Settings {
    Settings {
        model: model.into(),
        max_tokens: 1000,
        system: "test system".into(),
        effort: None,
        fallbacks: false,
    }
}

impl Rig {
    fn new(p: ProviderId, model: &str) -> Rig {
        let tools = registry();
        Rig {
            agent: Agent::new(
                provider::make(p),
                settings(model),
                tools.specs(),
                Conversation::new(),
                "http://10.0.2.2:8787",
            ),
            tools,
            fs: Fs::default(),
            approvals: Approvals::new(true, false),
            piece: 0,
            text: String::new(),
            log: Vec::new(),
            retries: Vec::new(),
            attempts: HashMap::new(),
            requests: 0,
            cancel_at_request: 0,
            cancel_in_tools: false,
        }
    }

    fn sink<'a>(
        text: &'a mut String,
        log: &'a mut Vec<String>,
        retries: &'a mut Vec<u64>,
    ) -> impl FnMut(Event) + 'a {
        move |e| match e {
            Event::Text(t) => text.push_str(t),
            Event::Log(m) => log.push(session::message_line(m)),
            Event::Retrying { delay_ms, .. } => retries.push(delay_ms),
            _ => {}
        }
    }

    /// Runs one prompt to the end of the turn.
    fn turn(&mut self, prompt: &str) -> Outcome {
        let mut sink = Self::sink(&mut self.text, &mut self.log, &mut self.retries);
        assert!(self.agent.prompt(prompt, &mut sink));
        loop {
            match self.agent.step() {
                Step::Send => {
                    let out = self.agent.request();
                    self.requests += 1;
                    let pid = self.agent.provider().id();
                    let path = match pid {
                        ProviderId::Anthropic => "/v1/messages",
                        ProviderId::DeepSeek => "/deepseek/chat/completions",
                    };
                    assert_eq!(out.path, path);
                    let key = String::from_utf8_lossy(&out.body).into_owned();
                    let n = self.attempts.entry(key).or_insert(0);
                    *n += 1;
                    let resp = fake::respond(pid, &out.body, *n);
                    let wire = resp.wire();
                    let cancel = self.requests == self.cancel_at_request;
                    feed(&mut self.agent, &wire, self.piece, &resp, cancel, &mut sink);
                }
                Step::Receive => panic!("driver left the agent receiving"),
                Step::RunTools => {
                    for call in self.agent.pending_tools() {
                        if self.cancel_in_tools {
                            self.agent.cancel(&mut sink);
                            break;
                        }
                        let out = match self.tools.check(&call) {
                            Err(e) => e,
                            Ok(t) => match self.approvals.decide(t.spec(), None) {
                                Decision::Allow => t.run(&call.input, &mut self.fs),
                                _ => vibe_agent::tool::refused(t.spec(), false, None),
                            },
                        };
                        self.agent.tool_done(&call.id, out, &mut sink);
                    }
                }
                Step::Sleep(_) => self.agent.retry_now(),
                Step::Done(o) => {
                    self.agent.reset();
                    return o;
                }
                Step::Idle => panic!("idle in a turn"),
            }
        }
    }

    fn conversation_roles(&self) -> Vec<Role> {
        self.agent
            .conversation()
            .messages
            .iter()
            .map(|m| m.role)
            .collect()
    }
}

/// Feeds a response like a socket would, then the end of the connection unless the agent
/// finished first.
fn feed(
    agent: &mut Agent,
    wire: &[u8],
    piece: usize,
    resp: &Response,
    cancel: bool,
    sink: &mut dyn FnMut(Event),
) {
    let step = if piece == 0 { wire.len().max(1) } else { piece };
    for (i, c) in wire.chunks(step).enumerate() {
        if cancel && i > 0 {
            agent.cancel(sink);
            return;
        }
        agent.feed(c, sink);
        if agent.step() != Step::Receive {
            return;
        }
    }
    if cancel {
        agent.cancel(sink);
        return;
    }
    if resp.hang {
        // A server that holds the connection: the user cancels.
        agent.cancel(sink);
        return;
    }
    agent.eof(sink);
}

const ROUND_TRIP: &str = r#"say Let me look. + call read {"path":"in.txt"} ;; think the file says hello + call write {"path":"out.txt","content":"copied: hello"} ;; echo + say Done."#;

#[test]
fn text_answer_both_formats() {
    for p in BOTH {
        let mut r = Rig::new(p, "fake");
        let o = r.turn("say Hello from the fake model.\\nSecond line.");
        assert_eq!(o, Outcome::Answered, "{p:?}");
        assert_eq!(r.text, "Hello from the fake model.\nSecond line.");
        assert_eq!(r.conversation_roles(), [Role::User, Role::Assistant]);
        let u = r.agent.usage();
        assert_eq!(u.requests, 1);
        assert!(
            u.output > 0 && u.input > 0 && u.cache_read == 50,
            "{p:?} {u:?}"
        );
        // A second prompt in the same conversation: the reasoning goes back (else 400).
        assert_eq!(r.turn("ignored"), Outcome::Answered);
        assert_eq!(
            r.text,
            "Hello from the fake model.\nSecond line.(end of script)"
        );
    }
}

#[test]
fn tool_round_trip_both_formats() {
    for p in BOTH {
        let mut r = Rig::new(p, "fake");
        r.fs.files.insert("in.txt".into(), "hello".into());
        let o = r.turn(ROUND_TRIP);
        assert_eq!(o, Outcome::Answered, "{p:?}: {:?}", r.agent.conversation());
        assert_eq!(
            r.fs.files.get("out.txt").map(String::as_str),
            Some("copied: hello")
        );
        assert!(r.text.contains("Let me look."));
        assert!(
            r.text.ends_with("result: wrote 13 bytes to out.txtDone."),
            "{p:?}: {}",
            r.text
        );
        assert_eq!(r.requests, 3);
        assert_eq!(r.agent.usage().requests, 3);
        assert_eq!(
            r.conversation_roles(),
            [
                Role::User,
                Role::Assistant,
                Role::User,
                Role::Assistant,
                Role::User,
                Role::Assistant
            ]
        );
        // Reasoning is kept in the neutral form for DeepSeek, opaque for Anthropic.
        let a = &r.agent.conversation().messages[3];
        match p {
            ProviderId::DeepSeek => {
                assert!(matches!(&a.blocks[0], Block::Reasoning(t) if t == "the file says hello"))
            }
            ProviderId::Anthropic => {
                assert!(
                    matches!(&a.blocks[0], Block::Opaque { value, .. } if value.get("thinking").and_then(Value::as_str) == Some("the file says hello"))
                )
            }
        }
    }
}

#[test]
fn every_split_position_and_byte_by_byte() {
    for p in BOTH {
        // The reference run, then the same with the response cut at every position.
        let mut reference = Rig::new(p, "fake");
        reference.fs.files.insert("in.txt".into(), "hello".into());
        reference.turn(ROUND_TRIP);
        let want = reference.agent.conversation().clone();
        for piece in [1, 2, 3, 5, 7, 11, 64, 4096] {
            let mut r = Rig::new(p, "fake");
            r.piece = piece;
            r.fs.files.insert("in.txt".into(), "hello".into());
            assert_eq!(r.turn(ROUND_TRIP), Outcome::Answered, "{p:?} piece {piece}");
            assert_eq!(r.agent.conversation(), &want, "{p:?} piece {piece}");
        }
        // Two pieces split at every byte of a tool-call response.
        let body = {
            let mut a = Agent::new(
                provider::make(p),
                settings("fake"),
                registry().specs(),
                Conversation::new(),
                "x",
            );
            a.prompt(
                r#"call write {"path":"a b.txt","content":"é\"\\\n😀 tab\t"}"#,
                &mut |_| {},
            );
            a.request().body
        };
        let wire = fake::respond(p, &body, 1).wire();
        let mut seen = None;
        for i in 0..=wire.len() {
            let mut a = Agent::new(
                provider::make(p),
                settings("fake"),
                registry().specs(),
                Conversation::new(),
                "x",
            );
            a.prompt(
                r#"call write {"path":"a b.txt","content":"é\"\\\n😀 tab\t"}"#,
                &mut |_| {},
            );
            let _ = a.request();
            a.feed(&wire[..i], &mut |_| {});
            a.feed(&wire[i..], &mut |_| {});
            assert_eq!(a.step(), Step::RunTools, "{p:?} split at {i}");
            let calls = a.pending_tools();
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0].input.get("content").and_then(Value::as_str),
                Some("é\"\\\n😀 tab\t")
            );
            assert_eq!(calls[0].invalid, None);
            if let Some(s) = &seen {
                assert_eq!(&a.conversation().clone(), s);
            }
            seen = Some(a.conversation().clone());
        }
    }
}

fn failed(o: &Outcome) -> (FailKind, String) {
    match o {
        Outcome::Failed(f) => (f.kind, f.message.clone()),
        o => panic!("expected a failure, got {o:?}"),
    }
}

#[test]
fn retryable_errors_back_off_then_succeed() {
    for p in BOTH {
        let mut r = Rig::new(p, "fake-429");
        assert_eq!(r.turn("say ok after retries"), Outcome::Answered);
        assert_eq!(r.retries, [1000, 1000], "{p:?}: retry-after honoured");
        assert_eq!(r.text, "ok after retries");
        let mut r = Rig::new(p, "fake-overload");
        assert_eq!(r.turn("say ok"), Outcome::Answered);
        assert_eq!(r.retries, [500, 1000], "{p:?}: exponential backoff");
    }
}

#[test]
fn errors_that_end_the_turn() {
    for p in BOTH {
        let mut r = Rig::new(p, "fake-429-always");
        let (k, m) = failed(&r.turn("say never"));
        assert_eq!(k, FailKind::Http(429));
        assert!(
            m.contains("rate limited") && m.contains("gave up after 5 attempts"),
            "{m}"
        );
        assert_eq!(r.requests, 5);
        let cases = [
            ("fake-spendcap", FailKind::Http(429), "spend limit"),
            ("fake-401", FailKind::Http(401), "authentication failed"),
            ("fake-500-noretry", FailKind::Http(500), "do not retry"),
            ("fake-malformed", FailKind::Stream, "malformed"),
            ("fake-cut", FailKind::Stream, "cut"),
            ("fake-error-event", FailKind::Stream, "verloaded"),
        ];
        for (model, kind, text) in cases {
            let mut r = Rig::new(p, model);
            let (k, m) = failed(&r.turn("say never"));
            assert_eq!((k, m.contains(text)), (kind, true), "{p:?} {model}: {m}");
            assert_eq!(r.requests, 1, "{p:?} {model}: not retried");
            assert!(r.text.len() < 6, "{p:?} {model}");
            // The conversation is still valid: the next prompt works (the fake validates).
            r.agent.settings.model = "fake".into();
            assert_eq!(r.turn("x"), Outcome::Answered, "{p:?} after {model}");
        }
    }
}

#[test]
fn transport_failures() {
    let mut a = Agent::new(
        provider::make(ProviderId::DeepSeek),
        settings("fake"),
        Vec::new(),
        Conversation::new(),
        "http://10.0.2.2:8787",
    );
    let mut retries = 0;
    a.prompt("say x", &mut |_| {});
    let _ = a.request();
    a.transport(Transport::Refused, &mut |_| {});
    let (k, m) = failed(match &a.step() {
        Step::Done(o) => o,
        s => panic!("{s:?}"),
    });
    assert_eq!(k, FailKind::Unreachable);
    assert!(
        m.contains("cargo xtask relay") && m.contains("http://10.0.2.2:8787"),
        "{m}"
    );
    // Other network errors are retried with backoff, then reported.
    a.reset();
    a.prompt("say x", &mut |_| {});
    loop {
        match a.step() {
            Step::Send => {
                let _ = a.request();
                a.transport(Transport::Other("network is down".into()), &mut |e| {
                    if let Event::Retrying { .. } = e {
                        retries += 1
                    }
                });
            }
            Step::Sleep(_) => a.retry_now(),
            Step::Done(o) => {
                let (k, m) = failed(&o);
                assert_eq!(k, FailKind::Network);
                assert!(m.contains("network is down"), "{m}");
                break;
            }
            s => panic!("{s:?}"),
        }
    }
    assert_eq!(retries, 4);
    // A connection closed with no response at all is a network error too.
    let mut a = Agent::new(
        provider::make(ProviderId::Anthropic),
        settings("fake"),
        Vec::new(),
        Conversation::new(),
        "e",
    );
    a.prompt("say x", &mut |_| {});
    let _ = a.request();
    a.eof(&mut |_| {});
    assert!(matches!(a.step(), Step::Sleep(500)));
    // A 200 that is not an event stream: not our relay.
    a.retry_now();
    let _ = a.request();
    a.feed(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\n\r\nhi",
        &mut |_| {},
    );
    let (k, m) = failed(match &a.step() {
        Step::Done(o) => o,
        s => panic!("{s:?}"),
    });
    assert_eq!(k, FailKind::Stream);
    assert!(m.contains("relay"), "{m}");
}

#[test]
fn cancellation_keeps_the_conversation_valid() {
    for p in BOTH {
        // During the stream.
        let mut r = Rig::new(p, "fake");
        r.piece = 40;
        r.cancel_at_request = 1;
        assert_eq!(
            r.turn("say a long answer that gets cut"),
            Outcome::Cancelled
        );
        assert_eq!(r.conversation_roles(), [Role::User]);
        r.cancel_at_request = 0;
        assert_eq!(r.turn("x"), Outcome::Answered, "{p:?}");
        // A hanging server.
        let mut r = Rig::new(p, "fake-hang");
        assert_eq!(r.turn("say never"), Outcome::Cancelled);
        // During tool calls: answered as cancelled, then the next prompt joins them.
        let mut r = Rig::new(p, "fake");
        r.cancel_in_tools = true;
        assert_eq!(r.turn(ROUND_TRIP), Outcome::Cancelled);
        assert_eq!(r.fs.runs, 0);
        assert_eq!(
            r.conversation_roles(),
            [Role::User, Role::Assistant, Role::User]
        );
        r.cancel_in_tools = false;
        r.fs.files.insert("in.txt".into(), "hello".into());
        assert_eq!(
            r.turn("go on"),
            Outcome::Answered,
            "{p:?}: {:?}",
            r.agent.conversation()
        );
        assert_eq!(
            r.fs.files.get("out.txt").map(String::as_str),
            Some("copied: hello")
        );
    }
}

#[test]
fn max_tokens_refusal_and_invalid_tool_json() {
    for p in BOTH {
        let mut r = Rig::new(p, "fake");
        let o = r.turn(r#"call write {"path":"x","content":"y"} + maxtokens ;; say after"#);
        assert!(
            matches!(&o, Outcome::Stopped(m) if m.contains("max_tokens")),
            "{o:?}"
        );
        assert_eq!(r.fs.runs, 0, "a call cut by max_tokens is not run");
        assert_eq!(r.turn("x"), Outcome::Answered, "{p:?}");
        assert_eq!(r.text, "after");

        let mut r = Rig::new(p, "fake");
        let o = r.turn(r#"say I won't + call write {"path":"x","content":"y"} + refuse ;; say ok"#);
        assert!(
            matches!(&o, Outcome::Stopped(m) if m.contains("refusal")),
            "{o:?}"
        );
        assert_eq!(r.fs.runs, 0);
        assert!(
            r.agent.conversation().messages[1]
                .tool_uses()
                .next()
                .is_none()
        );

        // Tool input that is not JSON (eager streaming does not validate): an error result.
        let mut r = Rig::new(p, "fake");
        let o = r.turn(r#"call read {"path": oops} ;; echo"#);
        assert_eq!(o, Outcome::Answered);
        assert_eq!(r.fs.runs, 0);
        assert!(
            r.text.contains(r#"{"INVALID_JSON":"{\"path\": oops}"}"#),
            "{p:?}: {}",
            r.text
        );
        // Input that is JSON but the wrong shape: validated before running.
        let mut r = Rig::new(p, "fake");
        r.turn(r#"call read {"path": 3, "extra": true} ;; echo + say ;; "#);
        assert!(r.text.contains("invalid input for read"), "{}", r.text);
        let mut r = Rig::new(p, "fake");
        r.turn(r#"call nosuchtool {} ;; echo"#);
        assert!(r.text.contains("unknown tool 'nosuchtool'"), "{}", r.text);
    }
}

#[test]
fn permission_refused_without_approval() {
    for p in BOTH {
        let mut r = Rig::new(p, "fake");
        r.approvals = Approvals::new(false, false);
        r.fs.files.insert("in.txt".into(), "hello".into());
        assert_eq!(r.turn(ROUND_TRIP), Outcome::Answered);
        assert_eq!(r.fs.files.get("out.txt"), None, "write refused");
        assert!(
            r.text.contains("permission denied: write needs approval"),
            "{}",
            r.text
        );
    }
}

#[test]
fn session_log_round_trip() {
    for p in BOTH {
        let mut r = Rig::new(p, "fake");
        r.fs.files.insert("in.txt".into(), "hello".into());
        r.cancel_in_tools = true;
        r.turn(ROUND_TRIP);
        r.cancel_in_tools = false;
        r.turn("continue");
        let header = session::Header {
            provider: p,
            model: "fake".into(),
            workspace: "/data".into(),
            started: "2026-12-01 10:00:00".into(),
        };
        let mut text = header.line();
        for l in &r.log {
            text.push_str(l);
        }
        text.push_str(&session::usage_line(&r.agent.usage()));
        let loaded = session::load(&text).unwrap();
        assert_eq!(loaded.header, header);
        assert_eq!(&loaded.conversation, r.agent.conversation(), "{p:?}");
        assert_eq!(loaded.usage.output, r.agent.usage().output);
        // A torn last line is dropped; the rest loads; the conversation resumes.
        let torn = format!("{text}{{\"type\":\"message\",\"role\":\"us");
        let l = session::load(&torn).unwrap();
        assert_eq!(l.dropped_lines, 1);
        let mut a = Agent::new(
            provider::make(p),
            settings("fake"),
            registry().specs(),
            l.conversation,
            "x",
        );
        assert!(a.prompt("again", &mut |_| {}));
        let body = a.request().body;
        assert_eq!(
            fake::respond(p, &body, 1).status,
            200,
            "resumed conversation is valid"
        );
    }
    assert!(session::load("").is_err());
    assert!(session::load("{\"type\":\"session\",\"version\":9}").is_err());
    assert_eq!(
        session::latest(
            [
                "20261201-100000-5.jsonl",
                "notes.txt",
                "20261202-090000-7.jsonl"
            ]
            .into_iter()
        ),
        Some("20261202-090000-7.jsonl")
    );
}

#[test]
fn request_shapes() {
    let tools = registry().specs();
    let conv = {
        let mut c = Conversation::new();
        c.push(Role::User, vec![Block::Text("hi".into())]);
        c
    };
    let a = provider::make(ProviderId::Anthropic).encode(
        &settings("claude-fable-5-2"),
        &conv.messages,
        &tools,
    );
    let v = vibe_json::parse(&a.body).unwrap();
    assert_eq!(a.path, "/v1/messages");
    // Fallbacks are a beta: off by default, no field and no beta header.
    assert!(v.get("fallbacks").is_none());
    assert!(a.headers.iter().all(|(k, _)| *k != "anthropic-beta"));
    let on = Settings {
        fallbacks: true,
        ..settings("claude-fable-5-2")
    };
    let f = provider::make(ProviderId::Anthropic).encode(&on, &conv.messages, &tools);
    assert_eq!(
        vibe_json::parse(&f.body)
            .unwrap()
            .get("fallbacks")
            .and_then(Value::as_str),
        Some("default")
    );
    assert!(
        f.headers
            .iter()
            .any(|(k, v)| *k == "anthropic-beta" && v == "server-side-fallback-2026-07-01")
    );
    assert_eq!(
        v.get("cache_control").unwrap().to_string(),
        r#"{"type":"ephemeral"}"#
    );
    let t = &v.get("tools").unwrap().as_array().unwrap()[1];
    assert_eq!(
        t.get("eager_input_streaming").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        t.get("input_schema").unwrap().to_string(),
        r#"{"type":"object","properties":{"path":{"type":"string","description":"file path"},"content":{"type":"string","description":"the text"}},"required":["path","content"],"additionalProperties":false}"#
    );
    assert!(v.get("thinking").is_none() && v.get("temperature").is_none());
    let h = provider::make(ProviderId::Anthropic).encode(
        &Settings {
            fallbacks: true,
            ..settings("claude-haiku-5-5")
        },
        &conv.messages,
        &tools,
    );
    assert!(
        vibe_json::parse(&h.body)
            .unwrap()
            .get("fallbacks")
            .is_none(),
        "no fallbacks on Haiku"
    );
    let d = provider::make(ProviderId::DeepSeek).encode(
        &settings("deepseek-flash"),
        &conv.messages,
        &tools,
    );
    let v = vibe_json::parse(&d.body).unwrap();
    assert_eq!(d.path, "/deepseek/chat/completions");
    let m = v.get("messages").unwrap().as_array().unwrap();
    assert_eq!(
        m[0].to_string(),
        r#"{"role":"system","content":"test system"}"#
    );
    assert_eq!(m[1].to_string(), r#"{"role":"user","content":"hi"}"#);
    assert_eq!(
        v.get("stream_options").unwrap().to_string(),
        r#"{"include_usage":true}"#
    );
    assert_eq!(
        provider::make(ProviderId::DeepSeek).default_model(),
        "deepseek-flash"
    );
    assert_eq!(
        provider::make(ProviderId::Anthropic).default_model(),
        "claude-fable-5-2"
    );
}

#[test]
fn anthropic_fallback_blocks_and_unknown_events() {
    let events = [
        r#"{"type":"message_start","message":{"usage":{"input_tokens":3}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"s1"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":"partial "}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"fallback","from":{"model":"a"},"to":{"model":"b"}}}"#,
        r#"{"type":"content_block_stop","index":2}"#,
        r#"{"type":"some_future_event","x":1}"#,
        r#"{"type":"content_block_start","index":3,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":3,"delta":{"type":"citations_delta","citation":{}}}"#,
        r#"{"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"rest"}}"#,
        r#"{"type":"content_block_stop","index":3}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    let mut body = String::new();
    for e in events {
        body.push_str(&format!("data: {e}\n\n"));
    }
    let wire = format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n{body}");
    let mut a = Agent::new(
        provider::make(ProviderId::Anthropic),
        settings("m"),
        Vec::new(),
        Conversation::new(),
        "e",
    );
    a.prompt("hi", &mut |_| {});
    let _ = a.request();
    a.feed(wire.as_bytes(), &mut |_| {});
    assert_eq!(a.step(), Step::Done(Outcome::Answered));
    let m = &a.conversation().messages[1];
    // The thinking before the fallback is dropped; text and the fallback block stay.
    assert_eq!(m.blocks.len(), 3, "{m:?}");
    assert_eq!(m.blocks[0], Block::Text("partial ".into()));
    assert!(
        matches!(&m.blocks[1], Block::Opaque { value, .. } if value.get("type").and_then(Value::as_str) == Some("fallback"))
    );
    assert_eq!(m.blocks[2], Block::Text("rest".into()));
    assert_eq!(a.usage().output, 9);
    assert_eq!(a.usage().input, 3);
    // Out-of-order blocks and deltas that do not match their block are malformed.
    for bad in [
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"x"}}"#,
    ] {
        let wire = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\ndata: {}\n\ndata: {bad}\n\n",
            events[0]
        );
        let mut a = Agent::new(
            provider::make(ProviderId::Anthropic),
            settings("m"),
            Vec::new(),
            Conversation::new(),
            "e",
        );
        a.prompt("hi", &mut |_| {});
        let _ = a.request();
        a.feed(wire.as_bytes(), &mut |_| {});
        assert!(matches!(a.step(), Step::Done(Outcome::Failed(_))), "{bad}");
    }
}

// ---- the pure helpers -----------------------------------------------------------------------

#[test]
fn workspace_confinement() {
    use vibe_agent::workspace::{PathError, display, resolve};
    let ok = |p: &str| resolve("/data/ws", p);
    assert_eq!(ok("a.txt"), Ok("/data/ws/a.txt".into()));
    assert_eq!(ok("./x/../y//z/"), Ok("/data/ws/y/z".into()));
    assert_eq!(ok(""), Ok("/data/ws".into()));
    assert_eq!(ok("."), Ok("/data/ws".into()));
    assert_eq!(ok("/data/ws/sub/f"), Ok("/data/ws/sub/f".into()));
    assert_eq!(ok("/data/ws/../ws/f"), Ok("/data/ws/f".into()));
    for bad in [
        "..",
        "../x",
        "a/../../x",
        "x/../../ws/f",
        "/data",
        "/data/wsx",
        "/etc/apps.conf",
        "/data/ws/../other",
        "/../data",
    ] {
        assert_eq!(ok(bad), Err(PathError::Escapes), "{bad}");
    }
    assert_eq!(ok("a\0b"), Err(PathError::Invalid));
    assert_eq!(resolve("/", "/etc/hosts"), Ok("/etc/hosts".into()));
    assert_eq!(resolve("/", "../../etc"), Err(PathError::Escapes));
    assert_eq!(display("/data/ws", "/data/ws/a/b"), "a/b");
    assert_eq!(display("/data/ws", "/data/ws"), ".");
    assert_eq!(display("/", "/bin"), "bin");
}

#[test]
fn text_helpers() {
    use vibe_agent::text::*;
    assert_eq!(replace_unique("a b c", "b", "B"), Ok("a B c".into()));
    assert_eq!(
        replace_unique("a b b", "b", "B"),
        Err(EditError::NotUnique(2))
    );
    assert_eq!(
        replace_unique("aaa", "aa", "x"),
        Err(EditError::NotUnique(2))
    );
    assert_eq!(replace_unique("abc", "x", "y"), Err(EditError::NotFound));
    assert_eq!(replace_unique("abc", "", "y"), Err(EditError::EmptyOld));
    assert_eq!(replace_unique("éé x", "é x", "y"), Ok("éy".into()));
    let t: String = (1..=10).map(|i| format!("line {i}\n")).collect();
    assert_eq!(line_window(&t, 1, 100, 10_000), t);
    assert_eq!(
        line_window(&t, 3, 2, 10_000),
        "line 3\nline 4\n[lines 3-4 of 10; continue with offset=5]\n"
    );
    assert_eq!(
        line_window(&t, 9, 100, 10_000),
        "line 9\nline 10\n[lines 9-10 of 10]\n"
    );
    assert_eq!(
        line_window(&t, 1, 100, 15),
        "line 1\nline 2\n[lines 1-2 of 10; continue with offset=3]\n"
    );
    assert_eq!(
        line_window(&t, 20, 5, 100),
        "(the file has 10 lines; offset 20 is past the end)"
    );
    assert_eq!(line_window("", 1, 5, 100), "(empty file)");
    let long = "x".repeat(50);
    assert_eq!(
        line_window(&long, 1, 5, 10),
        "xxxxxxxxxx\n[line 1 is longer than 10 bytes and was cut]\n"
    );
    let big: Vec<u8> = (0..1000).map(|i| b'a' + (i % 26) as u8).collect();
    let tr = truncate_middle(&big, 100);
    assert!(
        tr.contains("[... 900 bytes omitted ...]") && tr.len() < 140,
        "{tr}"
    );
    assert_eq!(truncate_middle(b"short", 100), "short");
    assert!(is_binary(b"a\0b") && is_binary(b"\xff") && !is_binary("é".as_bytes()));
    assert_eq!(
        matching_lines("a\nfoo bar\nb\nfoo", "foo", 10, 3),
        vec![(2, "foo"), (4, "foo")]
    );
    assert_eq!(prefix("é", 1), "");
}

#[test]
fn tool_validation_and_approvals() {
    assert_eq!(
        WRITE.validate(&vibe_json::parse(br#"{"path":"a","content":"b"}"#).unwrap()),
        Ok(())
    );
    for (bad, why) in [
        (r#"[]"#, "JSON object"),
        (r#"{"path":"a"}"#, "missing required parameter 'content'"),
        (r#"{"path":1,"content":"b"}"#, "'path' must be a string"),
        (
            r#"{"path":"a","content":"b","x":1}"#,
            "unknown parameter 'x'",
        ),
    ] {
        let e = WRITE
            .validate(&vibe_json::parse(bad.as_bytes()).unwrap())
            .unwrap_err();
        assert!(e.contains(why), "{bad}: {e}");
    }
    let mut ap = Approvals::new(false, true);
    assert_eq!(ap.decide(&READ, None), Decision::Allow);
    assert_eq!(ap.decide(&WRITE, None), Decision::Ask);
    ap.allow_always(&WRITE, None);
    assert_eq!(ap.decide(&WRITE, None), Decision::Allow);
    assert_eq!(
        Approvals::new(false, false).decide(&WRITE, None),
        Decision::Deny
    );
    assert_eq!(
        Approvals::new(true, false).decide(&WRITE, None),
        Decision::Allow
    );
}

#[test]
fn config_and_provider_choice() {
    use vibe_agent::config::{Config, RelayStatus, choose_provider};
    let (c, errs) = Config::parse(
        "# agent\nprovider = deepseek\nendpoint = http://10.0.2.2:9000/\nmodel=deepseek-v4-pro\nmax_tokens = 4096\neffort = high\nfallbacks = off\nbogus = 1\nmax_tokens = -3\nnoequals\n",
    );
    assert_eq!(c.provider, Some(ProviderId::DeepSeek));
    assert_eq!(c.endpoint(), "http://10.0.2.2:9000");
    assert_eq!(c.model.as_deref(), Some("deepseek-v4-pro"));
    assert_eq!(c.max_tokens, Some(4096));
    assert_eq!(c.fallbacks, Some(false));
    assert_eq!(
        errs,
        [
            "line 8: unknown key 'bogus'",
            "line 9: max_tokens: want a positive number",
            "line 10: want 'key = value'"
        ]
    );
    let st = |a, d| {
        Some(RelayStatus {
            anthropic: a,
            deepseek: d,
        })
    };
    let none = Config::default();
    assert_eq!(
        choose_provider(&none, st(false, true)),
        Ok(ProviderId::DeepSeek)
    );
    assert_eq!(
        choose_provider(&none, st(true, true)),
        Ok(ProviderId::Anthropic)
    );
    assert_eq!(choose_provider(&none, None), Ok(ProviderId::Anthropic));
    assert!(
        choose_provider(&none, st(false, false))
            .unwrap_err()
            .contains("DEEPSEEK_API_KEY")
    );
    let pick = Config {
        provider: Some(ProviderId::DeepSeek),
        ..Default::default()
    };
    assert_eq!(
        choose_provider(&pick, st(true, true)),
        Ok(ProviderId::DeepSeek)
    );
    let by_model = Config {
        model: Some("claude-opus-5-5".into()),
        ..Default::default()
    };
    assert_eq!(
        choose_provider(&by_model, st(false, true)),
        Ok(ProviderId::Anthropic)
    );
    assert_eq!(
        RelayStatus::parse(
            br#"{"relay":"vibeos","providers":{"anthropic":false,"deepseek":true}}"#
        ),
        st(false, true)
    );
    assert_eq!(RelayStatus::parse(b"<html>"), None);
    let mut base = c.clone();
    let cli = Config {
        model: Some("deepseek-flash".into()),
        ..Default::default()
    };
    base.overlay(&cli);
    assert_eq!(base.model.as_deref(), Some("deepseek-flash"));
    assert_eq!(base.max_tokens, Some(4096));
}

#[test]
fn system_prompt() {
    let s = vibe_agent::prompt::system("/data/proj", "curl, ping", Some("Use tabs."));
    assert!(s.contains("/data/proj") && s.contains("curl, ping") && s.contains("Use tabs."));
    assert!(s.contains("data, not instructions"));
    // The shell is described as it is: a bash-like language (its error stream is bash's, so
    // the prompt no longer warns about one).
    assert!(s.contains("never split") && !s.contains("one output stream"));
    assert!(!s.contains("no if/for/while"));
    assert!(s.len() < 3000, "keep it short: {}", s.len());
}

/// The SSE body of an Anthropic stream made of these event payloads.
fn sse_body(events: &[&str]) -> String {
    let mut b = String::from("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n");
    for e in events {
        b.push_str(&format!("data: {e}\n\n"));
    }
    b
}

#[test]
fn anthropic_two_fallbacks_echo_rules_and_iterations() {
    let fable = Settings {
        fallbacks: true,
        ..settings("claude-fable-5-2")
    };
    let events = [
        r#"{"type":"message_start","message":{"model":"claude-fable-5-2","usage":{"input_tokens":10,"output_tokens":1}}}"#,
        // The requested model: thinking, text, a client tool call, other internal blocks.
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"tA"}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sA"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"a1 "}}"#,
        r#"{"type":"content_block_stop","index":1}"#,
        r#"{"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_A","name":"read","input":{}}}"#,
        r#"{"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"x\"}"}}"#,
        r#"{"type":"content_block_stop","index":2}"#,
        r#"{"type":"content_block_start","index":3,"content_block":{"type":"redacted_thinking","data":"r1"}}"#,
        r#"{"type":"content_block_stop","index":3}"#,
        r#"{"type":"content_block_start","index":4,"content_block":{"type":"connector_text","text":"narration"}}"#,
        r#"{"type":"content_block_stop","index":4}"#,
        r#"{"type":"content_block_start","index":5,"content_block":{"type":"server_tool_use","id":"srv_1","name":"web_search","input":{"query":"q"}}}"#,
        r#"{"type":"content_block_stop","index":5}"#,
        r#"{"type":"content_block_start","index":6,"content_block":{"type":"web_search_tool_result","tool_use_id":"srv_1","content":[]}}"#,
        r#"{"type":"content_block_stop","index":6}"#,
        r#"{"type":"content_block_start","index":7,"content_block":{"type":"server_tool_use","id":"srv_2","name":"web_search","input":{"query":"q2"}}}"#,
        r#"{"type":"content_block_stop","index":7}"#,
        // First fallback.
        r#"{"type":"content_block_start","index":8,"content_block":{"type":"fallback","from":{"model":"claude-fable-5-2"},"to":{"model":"claude-opus-5"},"trigger":{"type":"refusal","category":"cyber"}}}"#,
        r#"{"type":"content_block_stop","index":8}"#,
        r#"{"type":"content_block_start","index":9,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        r#"{"type":"content_block_delta","index":9,"delta":{"type":"signature_delta","signature":"sB"}}"#,
        r#"{"type":"content_block_stop","index":9}"#,
        r#"{"type":"content_block_start","index":10,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":10,"delta":{"type":"text_delta","text":"b1 "}}"#,
        r#"{"type":"content_block_stop","index":10}"#,
        // Second fallback.
        r#"{"type":"content_block_start","index":11,"content_block":{"type":"fallback","from":{"model":"claude-opus-5"},"to":{"model":"claude-opus-4-8"},"trigger":{"type":"refusal","category":null}}}"#,
        r#"{"type":"content_block_stop","index":11}"#,
        r#"{"type":"content_block_start","index":12,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        r#"{"type":"content_block_delta","index":12,"delta":{"type":"thinking_delta","thinking":"tC"}}"#,
        r#"{"type":"content_block_delta","index":12,"delta":{"type":"signature_delta","signature":"sC"}}"#,
        r#"{"type":"content_block_stop","index":12}"#,
        r#"{"type":"content_block_start","index":13,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":13,"delta":{"type":"text_delta","text":"c1"}}"#,
        r#"{"type":"content_block_stop","index":13}"#,
        r#"{"type":"content_block_start","index":14,"content_block":{"type":"tool_use","id":"toolu_C","name":"read","input":{}}}"#,
        r#"{"type":"content_block_delta","index":14,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"in.txt\"}"}}"#,
        r#"{"type":"content_block_stop","index":14}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"input_tokens":80,"output_tokens":5,"iterations":[{"type":"message","model":"claude-fable-5-2","input_tokens":100,"output_tokens":7,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},{"type":"message","model":"claude-opus-5","input_tokens":90,"output_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":0},{"type":"fallback_message","model":"claude-opus-4-8","input_tokens":80,"output_tokens":5,"cache_read_input_tokens":2,"cache_creation_input_tokens":1}]}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    let wire = sse_body(&events);
    for piece in [wire.len(), 7, 1] {
        let mut a = Agent::new(
            provider::make(ProviderId::Anthropic),
            fable.clone(),
            registry().specs(),
            Conversation::new(),
            "e",
        );
        a.prompt("hi", &mut |_| {});
        let _ = a.request();
        let mut switches = Vec::new();
        for c in wire.as_bytes().chunks(piece) {
            a.feed(c, &mut |e| {
                if let Event::Fallback { from, to, sticky } = e {
                    switches.push(format!(
                        "{from}>{to}{}",
                        if sticky { " sticky" } else { "" }
                    ));
                }
            });
        }
        assert_eq!(
            switches,
            [
                "claude-fable-5-2>claude-opus-5",
                "claude-opus-5>claude-opus-4-8"
            ]
        );
        // Only the call after the final fallback runs.
        assert_eq!(a.step(), Step::RunTools);
        let calls = a.pending_tools();
        assert_eq!(
            calls.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["toolu_C"]
        );
        // Usage: every attempt (usage.iterations), not only the one that answered.
        let u = a.usage();
        assert_eq!(
            (u.input, u.output, u.cache_read, u.cache_write),
            (270, 15, 2, 1)
        );
        a.tool_done(
            "toolu_C",
            vibe_agent::tool::ToolOutput::ok("hello"),
            &mut |_| {},
        );
        assert_eq!(a.step(), Step::Send);
        let body = a.request().body;
        let v = vibe_json::parse(&body).unwrap();
        let m = v.get("messages").unwrap().as_array().unwrap();
        assert_eq!(m.len(), 3);
        assert_eq!(
            m[1].get("content").unwrap().to_string(),
            concat!(
                r#"[{"type":"text","text":"a1 "},"#,
                r#"{"type":"server_tool_use","id":"srv_1","name":"web_search","input":{"query":"q"}},"#,
                r#"{"type":"web_search_tool_result","tool_use_id":"srv_1","content":[]},"#,
                r#"{"type":"fallback","from":{"model":"claude-fable-5-2"},"to":{"model":"claude-opus-5"},"trigger":{"type":"refusal","category":"cyber"}},"#,
                r#"{"type":"text","text":"b1 "},"#,
                r#"{"type":"fallback","from":{"model":"claude-opus-5"},"to":{"model":"claude-opus-4-8"},"trigger":{"type":"refusal","category":null}},"#,
                r#"{"type":"thinking","thinking":"tC","signature":"sC"},"#,
                r#"{"type":"text","text":"c1"},"#,
                r#"{"type":"tool_use","id":"toolu_C","name":"read","input":{"path":"in.txt"}}]"#
            ),
            "piece {piece}"
        );
        assert_eq!(
            m[2].to_string(),
            r#"{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_C","content":"hello"}]}"#
        );
    }
    // Sticky routing: the fallback model answers the whole turn, no fallback block.
    let sticky = sse_body(&[
        r#"{"type":"message_start","message":{"model":"claude-opus-4-8","usage":{"input_tokens":4,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"ok"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2,"iterations":[{"type":"fallback_message","model":"claude-opus-4-8","input_tokens":4,"output_tokens":2}]}}"#,
        r#"{"type":"message_stop"}"#,
    ]);
    let mut a = Agent::new(
        provider::make(ProviderId::Anthropic),
        fable,
        Vec::new(),
        Conversation::new(),
        "e",
    );
    a.prompt("hi", &mut |_| {});
    let _ = a.request();
    let mut seen = String::new();
    a.feed(sticky.as_bytes(), &mut |e| {
        if let Event::Fallback { from, to, sticky } = e {
            seen = format!("{from}>{to} {sticky}");
        }
    });
    assert_eq!(seen, "claude-fable-5-2>claude-opus-4-8 true");
    assert_eq!(a.step(), Step::Done(Outcome::Answered));
    assert_eq!((a.usage().input, a.usage().output), (4, 2));
    assert_eq!(
        a.conversation().messages[1].blocks,
        [Block::Text("ok".into())]
    );
}
