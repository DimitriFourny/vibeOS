//! agent: the vibeOS coding/operations agent — a small loop around a model and seven tools.
//!
//! ```text
//! agent [options]              interactive: a prompt, streamed answers, tool calls shown
//! agent -p "prompt" [options]  one turn, then exit (status 0 answered, 1 error, 2 usage,
//!                              3 stopped early, 130 interrupted)
//! ```
//!
//! Options: `--yes` (approve write/edit/run without asking; not fetch), `--continue` (resume the
//! latest session), `--workspace DIR` (default: the working directory), `--provider
//! anthropic|deepseek`, `--model M`, `--endpoint URL`, `--max-tokens N`, `--fetch-origin URL`
//! (fetch from that origin — scheme, host, port — without asking; repeatable), `--fetch-private
//! ADDR[:PORT]` (a local or private address fetch may reach; repeatable, adds to agent.conf's
//! `fetch_private`).
//!
//! The model is reached in one of two ways (`vibe_agent::config::choose_route`):
//!
//! * **directly** over HTTPS with an API key stored in the protected secret store, sent only
//!   to the origin stored with it (`direct`): only when the agent holds the store's
//!   capability — the launcher's Agent entry gives it (through the terminal), nothing else
//!   does — and no `endpoint` is configured;
//! * otherwise through the relay on the host (plain HTTP, the relay holds the API keys and
//!   speaks HTTPS): `cargo xtask relay`.
//!
//! `agent key status|set|remove` and `/key ...` in a session manage the stored key (`key`).
//! Configuration: `/data/etc/agent.conf` (`vibe_agent::config`); sessions:
//! `/data/agent/sessions/*.jsonl` (`vibe_agent::session`).
//! Tools: read, list, search run freely; write, edit, run ask first (yes / no / always); with `-p`
//! and without `--yes` they are refused. fetch (a web page as text, through the code of `/bin/web`)
//! asks for each call with the full URL; "always" approves that origin for the session; `--yes`
//! does not cover it, so with `-p` only `--fetch-origin` origins are fetched. An approval question
//! is answered only by a whole line typed after it is shown (`y`/`yes`, `a`/`always`, `n`/`no`,
//! then Enter; what was typed ahead is dropped first: `term::In::discard_typeahead`; a paste is
//! never an answer). Local and private addresses are refused unless `fetch_private` lists them, and
//! the relay's address and port always are. Ctrl-C cancels the current request or tool and keeps
//! the conversation; Ctrl-D (or `/exit`) quits.

#![no_std]
#![no_main]

extern crate alloc;

mod direct;
mod exec;
mod key;
mod net;
mod term;
mod tools;
mod ui;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use vibe_agent::config::{
    CONF_PATH, Config, DEFAULT_MAX_TOKENS, Route, StoredKeys, choose_provider, choose_route,
};
use vibe_agent::keystore;
use vibe_agent::tool::{Approvals, Decision, Permission, Registry, ToolOutput, ToolSpec, refused};
use vibe_agent::{
    Agent, Conversation, Outcome, ProviderId, Settings, Step, prompt, provider, session,
};
use vibe_json::Value;
use vibe_rt::fs::{self, File};
use vibe_rt::net::Ipv4Addr;
use vibe_rt::process;
use vibe_rt::secret::SecretKeeper;
use vibe_rt::time::{DateTime, Duration, Instant};

use direct::Direct;
use net::Endpoint;
use term::{Line, Reply, Wake};
use tools::{Ctx, FetchConf, Workspace};
use ui::Ui;

vibe_rt::entry!(main);

const USAGE: &str = "usage: agent [-p PROMPT] [--yes] [--continue] [--workspace DIR] [--provider anthropic|deepseek] [--model M] [--endpoint URL] [--max-tokens N] [--fetch-origin URL]... [--fetch-private ADDR[:PORT]]...\n       agent key status | key set anthropic|deepseek [https://host[:port]] [--yes] | key remove anthropic|deepseek [--yes]\n";

/// How requests travel.
enum Via {
    Relay(Endpoint),
    Direct(Direct),
}

/// The keys the store holds (origins only); damaged records are reported and left out.
fn stored_keys(k: &SecretKeeper, ui: &mut Ui) -> StoredKeys {
    let mut s = StoredKeys::default();
    for p in [ProviderId::Anthropic, ProviderId::DeepSeek] {
        let name = keystore::record_name(p);
        let Ok(buf) = k.read(name) else { continue };
        match keystore::parse(buf.as_slice(), name) {
            Ok(r) => match p {
                ProviderId::Anthropic => s.anthropic = Some(r.origin),
                ProviderId::DeepSeek => s.deepseek = Some(r.origin),
            },
            Err(e) => ui.warn(&format!(
                "the stored {name} key is damaged ({e}) and is not used: /key set {name}"
            )),
        }
    }
    s
}

/// `agent key ...`: exit 0 done, 1 refused or failed, 2 usage.
fn key_command(words: &[&str], keeper: Option<SecretKeeper>) -> i32 {
    let (mut input, mut out) = term::open();
    let Some(k) = keeper else {
        out.message(&format!("agent: {}\n", key::NO_ACCESS));
        out.flush();
        return 1;
    };
    let code = match key::parse(words) {
        Err(e) => {
            out.message(&format!("agent: {e}\n"));
            2
        }
        Ok((cmd, yes)) => match key::run(&k, cmd, yes, &mut input, &mut out) {
            Ok(t) => {
                out.str(&t);
                0
            }
            Err(e) => {
                out.message(&format!("agent: {e}\n"));
                1
            }
        },
    };
    out.flush();
    code
}

struct Args {
    prompt: Option<String>,
    yes: bool,
    cont: bool,
    workspace: Option<String>,
    cli: Config,
    /// `--fetch-origin`: origins fetched without asking.
    fetch_origins: Vec<String>,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        prompt: None,
        yes: false,
        cont: false,
        workspace: None,
        cli: Config::default(),
        fetch_origins: Vec::new(),
    };
    let argv: Vec<&str> = process::args().skip(1).collect();
    let mut it = argv.iter();
    while let Some(&x) = it.next() {
        let mut val = || {
            it.next()
                .map(|s| String::from(*s))
                .ok_or_else(|| format!("{x} needs a value"))
        };
        match x {
            "-p" | "--print" => a.prompt = Some(val()?),
            "-y" | "--yes" => a.yes = true,
            "-c" | "--continue" => a.cont = true,
            "-C" | "--workspace" => a.workspace = Some(val()?),
            "--provider" => {
                let v = val()?;
                a.cli.provider =
                    Some(ProviderId::parse(&v).ok_or_else(|| format!("unknown provider '{v}'"))?);
            }
            "--model" => a.cli.model = Some(val()?),
            "--endpoint" => a.cli.endpoint = Some(val()?),
            "--max-tokens" => {
                a.cli.max_tokens = Some(val()?.parse().map_err(|_| "bad --max-tokens")?)
            }
            "--fetch-origin" => {
                let v = val()?;
                // The origin exactly as fetch will name it (lower case, punycode, the port
                // only when it is not the default one).
                let u = web::vibe_html::url::request(&v)
                    .ok()
                    .filter(|u| u.path == "/")
                    .ok_or_else(|| {
                        format!("--fetch-origin wants http[s]://host[:port], not '{v}'")
                    })?;
                a.fetch_origins.push(web::vibe_html::url::origin(&u));
            }
            "--fetch-private" => {
                let v = val()?;
                let ap = vibe_agent::config::parse_addr_port(&v)
                    .ok_or_else(|| format!("--fetch-private wants ADDR or ADDR:PORT, not '{v}'"))?;
                a.cli.fetch_private.push(ap);
            }
            "-h" | "--help" => return Err(String::new()),
            o => return Err(format!("unknown option '{o}'")),
        }
    }
    Ok(a)
}

fn stamp() -> (String, String) {
    match DateTime::now_utc() {
        Ok(d) => (
            format!(
                "{:04}{:02}{:02}-{:02}{:02}{:02}",
                d.year, d.month, d.day, d.hour, d.minute, d.second
            ),
            format!(
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                d.year, d.month, d.day, d.hour, d.minute, d.second
            ),
        ),
        Err(_) => (String::from("00000000-000000"), String::from("unknown")),
    }
}

fn programs() -> String {
    let mut v: Vec<String> = fs::read_dir("/bin")
        .map(|rd| {
            rd.flatten()
                .map(|e| e.name)
                .filter(|n| !matches!(n.as_str(), "init" | "compositor" | "agent"))
                .collect()
        })
        .unwrap_or_default();
    v.sort();
    v.join(", ")
}

fn main() -> i32 {
    // The store's capability, if the launcher gave one: kept reduced to exactly `SECRETS`
    // (never passed to a child: the kernel refuses to move such a handle).
    let keeper = SecretKeeper::from_startup();
    let argv: Vec<&str> = process::args().skip(1).collect();
    if argv.first() == Some(&"key") {
        return key_command(&argv[1..], keeper);
    }
    let (input, out) = term::open();
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            let mut o = out;
            // `-h`: the usage is what was asked for.
            if e.is_empty() {
                o.str(USAGE);
            } else {
                o.message(&format!("agent: {e}\n{USAGE}"));
            }
            o.flush();
            return 2;
        }
    };
    let interactive = args.prompt.is_none();
    // Colours for a person at a terminal; `-p` output is plain text for scripts.
    let color = interactive && input.is_terminal() && !input.is_console();
    let mut ui = Ui::new(out, color, interactive);

    // Configuration: the file, then the command line.
    let mut conf = Config::default();
    if let Ok(text) = fs::read_to_string(CONF_PATH) {
        let (c, errs) = Config::parse(&text);
        for e in errs {
            ui.warn(&format!("{CONF_PATH}: {e}"));
        }
        conf = c;
    }
    let endpoint_from = if args.cli.endpoint.is_some() {
        "the command line"
    } else {
        CONF_PATH
    };
    conf.overlay(&args.cli);
    // An endpoint is always the relay (http://): check it before anything else.
    let ep = match Endpoint::parse(conf.endpoint()) {
        Ok(e) => e,
        Err(e) => {
            ui.error(&e);
            ui.flush();
            return 2;
        }
    };

    // A session to continue?
    let mut conv = Conversation::new();
    let mut log_path = None;
    if args.cont {
        match latest_session() {
            Ok((path, l)) => {
                if l.dropped_lines > 0 {
                    ui.warn(&format!(
                        "{path}: ignored {} damaged line(s) at the end",
                        l.dropped_lines
                    ));
                }
                if conf.provider.is_none() && conf.model.is_none() {
                    conf.provider = Some(l.header.provider);
                    conf.model = Some(l.header.model.clone());
                }
                ui.note(&format!(
                    "continuing {path} ({} messages)",
                    l.conversation.messages.len()
                ));
                conv = l.conversation;
                log_path = Some(path);
            }
            Err(e) => ui.warn(&format!("--continue: {e}; starting a new session")),
        }
    }

    // The route: the stored key (direct HTTPS) or the relay.
    let stored = keeper.as_ref().map(|k| stored_keys(k, &mut ui));
    let route = choose_route(&conf, stored.as_ref());
    let mut keeper = keeper;
    let (pid, via) = match route {
        Route::Direct { provider, origin } => {
            let Some(k) = keeper.take() else {
                unreachable!("a direct route needs the store")
            };
            (provider, Via::Direct(Direct::new(provider, origin, k)))
        }
        Route::Relay { key_unused, .. } => {
            if let Some(kp) = key_unused {
                ui.warn(&format!(
                    "using the relay at {} (named by {endpoint_from}): the stored {} key is NOT used (remove the endpoint to call the provider directly)",
                    ep.base,
                    kp.name()
                ));
            }
            // The provider: configured, implied by the model, or what the relay can serve.
            let status = if vibe_agent::config::configured_provider(&conf).is_none() {
                match net::status(&ep) {
                    Ok(s) => Some(s),
                    Err(true) => {
                        let hint = if keeper.is_none() {
                            " (a key stored in vibeOS is used only by the agent started from the launcher's Agent entry)"
                        } else {
                            ""
                        };
                        ui.error(&format!(
                            "cannot reach the relay at {} (connection refused). Start it on the host: cargo xtask relay{hint}",
                            ep.base
                        ));
                        ui.flush();
                        return 1;
                    }
                    Err(false) => None,
                }
            } else {
                None
            };
            match choose_provider(&conf, status) {
                Ok(p) => (p, Via::Relay(ep)),
                Err(e) => {
                    ui.error(&e);
                    ui.flush();
                    return 1;
                }
            }
        }
    };
    let prov = provider::make(pid);
    let model = conf
        .model
        .clone()
        .unwrap_or_else(|| String::from(prov.default_model()));

    // The workspace.
    let root = args
        .workspace
        .clone()
        .unwrap_or_else(|| String::from("/data"));
    let root = vibe_agent::workspace::normalize(&root);
    if !fs::metadata(&root).is_ok_and(|m| m.is_dir()) {
        ui.error(&format!(
            "workspace {root} is not a directory (use --workspace DIR)"
        ));
        ui.flush();
        return 2;
    }
    let agents_md = fs::read_to_string(&fs::path::join(&root, "AGENTS.md")).ok();
    let system = prompt::system(&root, &programs(), agents_md.as_deref());

    // The session log.
    if fs::exists("/data") {
        let (file_stamp, started) = stamp();
        let _ = fs::create_dir_all(session::DIR);
        let (path, new) = match log_path {
            Some(p) => (p, false),
            None => (
                fs::path::join(
                    session::DIR,
                    &session::file_name(&file_stamp, process::pid()),
                ),
                true,
            ),
        };
        match File::options().append(true).create(true).open(&path) {
            Ok(f) => {
                ui.set_log(f, path.clone());
                if new {
                    let h = session::Header {
                        provider: pid,
                        model: model.clone(),
                        workspace: root.clone(),
                        started,
                    };
                    ui.log_line(&h.line());
                }
            }
            Err(e) => ui.warn(&format!("cannot open the session log {path}: {e}")),
        }
    }

    let settings = Settings {
        model: model.clone(),
        max_tokens: conf.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
        system,
        effort: conf.effort.clone(),
        fallbacks: conf.fallbacks.unwrap_or(false),
    };
    let mut tools = tools::registry();
    let label = match &via {
        Via::Relay(ep) => ep.base.clone(),
        Via::Direct(d) => format!("{}", d.origin),
    };
    let mut agent = Agent::new(prov, settings, tools.specs(), conv, &label);
    if let Via::Direct(d) = &via {
        agent.set_direct(&format!("{}", d.origin));
    }
    let mut approvals = Approvals::new(args.yes, interactive);
    for o in &args.fetch_origins {
        approvals.allow_origin(o);
    }
    let fetch = FetchConf {
        private: conf
            .fetch_private
            .iter()
            .map(|(a, p)| (Ipv4Addr(*a), *p))
            .collect(),
        deny: relay_addrs(conf.endpoint()),
    };
    let mut cx = Ctx {
        ws: Workspace { root: root.clone() },
        input,
        fetch,
    };

    if let Some(p) = &args.prompt {
        let o = turn(
            &mut agent,
            &mut tools,
            &mut cx,
            &mut ui,
            &mut approvals,
            &via,
            p,
        );
        ui.end_turn();
        ui.flush();
        return match o {
            Outcome::Answered => 0,
            Outcome::Stopped(_) => 3,
            Outcome::Cancelled => 130,
            Outcome::Failed(_) => 1,
        };
    }

    // Interactive.
    if ui.color {
        ui.out.esc("\x1b]0;agent\x07");
    }
    let how = match &via {
        Via::Relay(ep) => ep.base.clone(),
        Via::Direct(d) => format!("{} (stored key)", d.origin),
    };
    ui.note(&format!(
        "vibeOS agent: {} / {model} via {how}\nworkspace {root}. Ctrl-C cancels, Ctrl-D quits, /help for commands.",
        pid.name(),
    ));
    loop {
        ui.out.line_break();
        let prompt = if ui.color {
            "\x1b[1;32m>\x1b[0m "
        } else {
            "> "
        };
        let line = match cx.input.read_line(&mut ui.out, prompt) {
            Line::Text(t) => t,
            Line::Interrupted => continue,
            Line::Eof => break,
        };
        let line = line.trim();
        match line {
            "" => continue,
            "/exit" | "/quit" => break,
            "/help" => {
                ui.note("type a request; /usage shows the tokens used, /exit quits (or Ctrl-D).\n/key status | /key set anthropic|deepseek [https://host[:port]] | /key remove anthropic|deepseek: the stored API key.\nCtrl-C cancels a running request or tool.");
                continue;
            }
            l if l == "/key" || l.starts_with("/key ") => {
                let words: Vec<&str> = l.split_whitespace().skip(1).collect();
                let k = match &via {
                    Via::Direct(d) => Some(d.keeper()),
                    Via::Relay(_) => keeper.as_ref(),
                };
                match k {
                    None => ui.error(key::NO_ACCESS),
                    Some(k) => match key::parse(&words) {
                        Err(e) => ui.error(&e),
                        Ok((cmd, yes)) => match key::run(k, cmd, yes, &mut cx.input, &mut ui.out) {
                            Ok(t) => ui.note(t.trim_end()),
                            Err(e) => ui.error(&e),
                        },
                    },
                }
                continue;
            }
            "/usage" => {
                let u = agent.usage();
                ui.note(&format!(
                    "{} requests: {} input, {} cache read, {} cache write, {} output tokens",
                    u.requests, u.input, u.cache_read, u.cache_write, u.output
                ));
                continue;
            }
            _ => {}
        }
        ui.turn = Default::default();
        turn(
            &mut agent,
            &mut tools,
            &mut cx,
            &mut ui,
            &mut approvals,
            &via,
            line,
        );
        ui.end_turn();
        let u = ui.turn;
        if u.requests > 0 {
            ui.note(&format!(
                "[{} in ({} cached), {} out]",
                ui::tokens(u.input + u.cache_read + u.cache_write),
                ui::tokens(u.cache_read),
                ui::tokens(u.output)
            ));
        }
    }
    ui.end_turn();
    if let Some(p) = ui.log_path.clone() {
        ui.note(&format!(
            "session saved in {p} (agent --continue resumes it)"
        ));
    }
    ui.flush();
    0
}

/// The relay's addresses and port, which `fetch` never connects to (a name is resolved now;
/// one that does not resolve is not reachable by fetch either at this moment).
fn relay_addrs(endpoint: &str) -> Vec<(Ipv4Addr, u16)> {
    let Ok(u) = vibe_http::url::Url::parse(endpoint) else {
        return Vec::new();
    };
    let addrs = match Ipv4Addr::parse(&u.host) {
        Some(a) => alloc::vec![a],
        None => vibe_rt::net::resolve(&u.host).unwrap_or_default(),
    };
    addrs.into_iter().map(|a| (a, u.port)).collect()
}

fn latest_session() -> Result<(String, session::Loaded), String> {
    let rd = fs::read_dir(session::DIR).map_err(|e| format!("{}: {e}", session::DIR))?;
    let names: Vec<String> = rd.flatten().map(|e| e.name).collect();
    let name = session::latest(names.iter().map(String::as_str)).ok_or("no saved session")?;
    let path = fs::path::join(session::DIR, name);
    let text = fs::read_to_string(&path).map_err(|e| format!("{path}: {e}"))?;
    let l = session::load(&text).map_err(|e| format!("{path}: {e}"))?;
    Ok((path, l))
}

/// What the user approves: the call and, for changes, what will change.
fn preview(name: &str, v: &Value) -> String {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
    let first = |t: &str, sign: &str| {
        let mut o = String::new();
        for l in t.lines().take(6) {
            o.push_str(sign);
            o.push_str(l);
            o.push('\n');
        }
        if t.lines().count() > 6 {
            o.push_str(&format!("{sign}... ({} lines)\n", t.lines().count()));
        }
        o
    };
    match name {
        "write" => first(s("content"), ""),
        "edit" => {
            let mut o = first(s("old_text"), "- ");
            o.push_str(&first(s("new_text"), "+ "));
            o
        }
        // The whole URL as it will be requested, never shortened: what leaves the machine
        // is in it.
        "fetch" => {
            let u = tools::fetch_url(v);
            let chars: Vec<char> = u.chars().collect();
            let mut o = String::new();
            for (i, c) in chars.chunks(120).enumerate() {
                o.push_str(if i == 0 { "GET " } else { "    " });
                o.extend(c.iter());
                o.push('\n');
            }
            o
        }
        _ => String::new(),
    }
}

enum Answer {
    Yes,
    No,
    Cancel,
}

fn ask(
    ui: &mut Ui,
    cx: &mut Ctx,
    approvals: &mut Approvals,
    spec: &ToolSpec,
    scope: Option<&str>,
    summary: &str,
    input: &Value,
) -> Answer {
    let question = match (spec.permission, scope) {
        (Permission::Network, Some(o)) => {
            format!(
                "allow {} from {o}? (always: this origin only — scheme, host and port — this session)",
                spec.name
            )
        }
        _ => format!("allow {summary}?"),
    };
    // Only a line typed after the question is shown answers it: the whole line must be an
    // answer, so a key inside a sentence still being typed (or a paste) never is one.
    let mut preview = preview(spec.name, input);
    loop {
        ui.flush();
        if cx.input.discard_typeahead().is_some() {
            ui.ask(&preview, &question);
            ui.out.str("^C\n");
            return Answer::Cancel;
        }
        ui.ask(&preview, &question);
        // Asked again: the call is already on the screen.
        preview.clear();
        let why = match cx.input.read_answer(&mut ui.out) {
            None => return Answer::Cancel,
            Some(Reply::Paste) => "a paste is not an answer",
            Some(Reply::Line(l)) => match parse_answer(&l) {
                Some(Choice::Yes) => return Answer::Yes,
                Some(Choice::Always) => {
                    approvals.allow_always(spec, scope);
                    return Answer::Yes;
                }
                Some(Choice::No) => return Answer::No,
                None => "not an answer",
            },
        };
        ui.out
            .str(&format!("  {why}: type y, a or n, then Enter\n"));
    }
}

enum Choice {
    Yes,
    Always,
    No,
}

/// A whole line as an answer to an approval question: `y`/`yes`, `a`/`always`, `n`/`no`,
/// any case, spaces around ignored.
fn parse_answer(line: &str) -> Option<Choice> {
    match line.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(Choice::Yes),
        "a" | "always" => Some(Choice::Always),
        "n" | "no" => Some(Choice::No),
        _ => None,
    }
}

/// Runs one prompt to the end of its turn.
fn turn(
    agent: &mut Agent,
    tools: &mut Registry<Ctx>,
    cx: &mut Ctx,
    ui: &mut Ui,
    approvals: &mut Approvals,
    via: &Via,
    text: &str,
) -> Outcome {
    agent.reset();
    agent.prompt(text, &mut |e| ui.event(e));
    loop {
        match agent.step() {
            Step::Send => match via {
                Via::Relay(ep) => net::exchange(agent, ep, &mut cx.input, ui),
                Via::Direct(d) => direct::exchange(agent, d, &mut cx.input, ui),
            },
            Step::RunTools => run_tools(agent, tools, cx, ui, approvals),
            Step::Sleep(ms) => match cx
                .input
                .wait(&[], Some(Instant::after(Duration::from_millis(ms))))
            {
                Wake::Interrupt | Wake::Hangup => agent.cancel(&mut |e| ui.event(e)),
                _ => agent.retry_now(),
            },
            Step::Done(o) => {
                match &o {
                    Outcome::Answered => {}
                    Outcome::Stopped(why) => ui.warn(&format!("stopped: {why}")),
                    Outcome::Cancelled => ui.warn("cancelled"),
                    Outcome::Failed(f) => ui.error(&f.message),
                }
                let u = agent.usage();
                let _ = u;
                if ui.turn.requests > 0 {
                    let line = session::usage_line(&ui.turn);
                    ui.log_line(&line);
                }
                // The turn is on the disk before the next prompt (a power cut loses at
                // most the turn in progress).
                ui.sync_log();
                agent.reset();
                return o;
            }
            Step::Idle | Step::Receive => return Outcome::Answered,
        }
    }
}

fn run_tools(
    agent: &mut Agent,
    tools: &mut Registry<Ctx>,
    cx: &mut Ctx,
    ui: &mut Ui,
    approvals: &mut Approvals,
) {
    for call in agent.pending_tools() {
        let summary = tools
            .get_mut(&call.name)
            .map_or_else(|| call.name.clone(), |t| t.summary(&call.input));
        ui.tool_call(&summary);
        let out: ToolOutput = match tools.check(&call) {
            Err(e) => e,
            Ok(t) => match approvals.decide(t.spec(), t.scope(&call.input).as_deref()) {
                Decision::Allow => t.run(&call.input, cx),
                Decision::Deny => refused(t.spec(), false, t.scope(&call.input).as_deref()),
                Decision::Ask => {
                    let spec = *t.spec();
                    let scope = t.scope(&call.input);
                    match ask(
                        ui,
                        cx,
                        approvals,
                        &spec,
                        scope.as_deref(),
                        &summary,
                        &call.input,
                    ) {
                        Answer::Yes => match tools.get_mut(&call.name) {
                            Some(t) => t.run(&call.input, cx),
                            None => ToolOutput::err("tool disappeared"),
                        },
                        Answer::No => refused(&spec, true, scope.as_deref()),
                        Answer::Cancel => {
                            ui.tool_result("cancelled", true);
                            agent.cancel(&mut |e| ui.event(e));
                            return;
                        }
                    }
                }
            },
        };
        ui.tool_result(&out.content, out.is_error);
        let interrupted =
            out.is_error && out.content.ends_with("[interrupted by the user (Ctrl-C)]");
        agent.tool_done(&call.id, out, &mut |e| ui.event(e));
        if interrupted {
            // Ctrl-C during a tool stops the turn (the rest of the calls are cancelled).
            agent.cancel(&mut |e| ui.event(e));
            return;
        }
    }
}
