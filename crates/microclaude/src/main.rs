//! fx-microclaude: the claude core --- drives the Claude Code CLI behind the
//! core protocol (microprotocol::core_wire).
//!
//! fx-microharness spawns one per conversation:
//! `fx-microclaude --conversation DIR --socket PATH
//! --relay PATH --cwd DIR --effort LEVEL [--proxy-port N] [--model NAME]
//! [--max-output-tokens N]`, the toolbox token
//! in MICA_TOOLBOX_TOKEN. On `configure` this process spawns one long-lived
//! `claude -p` (stream-json both ways, built-in tools off, no settings files,
//! one MCP server) inside a seatbelt, and translates between the two. Claude's
//! only tools come from fx-nanomcp, which relays to the toolbox's Unix
//! socket; its only network is the session proxy.
//!
//! The transcript is Claude's own session (in Claude's store); the
//! conversation dir keeps only its id (`claude-session`). The agent writes the
//! conversation record: this core reports each of Claude's replies as an
//! `assistant` entry and its `tool_call`s the moment the reply's stream ends
//! (before any tool runs), each tool result as a `tool_result` entry, and
//! Claude's own compactions as `compacted` with Claude's summary
//! (docs/segment-format.md in fx-microprotocol). Claude Code sends the summary
//! as a string after a `/compact` and as text blocks after an automatic
//! compaction; either way its framing comes off. One compaction shows one
//! "Compacting..." notice, though Claude Code repeats its `compacting` status
//! about every 30 s while it runs, then one `[compacted: ...]`. The log gets every
//! message Claude sends and every turn's result. A conversation Claude has
//! never seen (one begun under the micro core) comes in `load`, and goes to
//! Claude as text with the first submission, its newest messages within a budget.
//! A resumed Claude is caught up the same way on just what it missed: the
//! record's entries after the last one filed under the claude core (each
//! `session` entry names its core), marked as what happened under the other
//! provider; the whole current segment, its summary first, when another core
//! compacted. Nothing missed, nothing added.
//!
//! Each of Claude Code's `rate_limit_event`s goes to the harness as a
//! `usage-limits` event (the account's five-hour and seven-day windows), and
//! into the log; a warning or a refusal also shows a notice. A turn
//! that fails after a `rejected` one ends with a `limit` on its `turn_end`,
//! built from that event's fields (`limit_of`), never from the result's text.
//!
//! The account's extra-usage spend goes to the harness as a `usage-spend` event: this core
//! fetches it from the usage endpoint (`spend.rs`: curl, the token on its stdin, one cache every
//! core shares) at its start and at each `rate_limit_event`, on a thread of its own, and sends
//! the cache's figures as they change.
//!
//! Claude's login is refreshed out here, never inside the seatbelt: there a
//! refresh cannot reach the keychain, and a refresh that lands nowhere has
//! still spent the old refresh token, revoking the login. The proxy refuses
//! platform.claude.com, so an expired login fails the request cleanly; this
//! core then refreshes it outside the cage, starts Claude again on the same
//! session and sends the turn again (`refresh_login`).
//!
//! Better that Claude never reaches the refusal: Claude refreshes a login once
//! it is within five minutes of expiring, and nothing makes it refresh sooner.
//! So this core reads the login's expiry (only that, from the keychain, outside
//! the cage), and when under five minutes remain refreshes it first: at the
//! start of a turn, and on an idle check each minute. Never mid-turn, and
//! once per login (`refresh_due`); the after-failure path above stays.
//!
//! Interrupts go to Claude as a control request on its stdin, never SIGINT:
//! SIGINT ends the process, and Claude only sends MCP `cancelled` for the
//! in-flight tool call on the control-request path (docs/core-design.md in
//! fx-microharness).

mod account;
mod sandbox;
mod spend;

use std::collections::{HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};

use microprotocol as tp;
use microprotocol::context;
use microprotocol::core_wire::{CoreConfig, Load, Ready, Record, Status, CORE_PROTOCOL, FEATURE_COMPACT_ACCOUNT, FEATURE_INSTRUCTIONS};
use microprotocol::entry::{Body, DirectOutput, Entry, Instructions, Mail};
use microprotocol_util::datacheck::{self, DataFinding};
use microprotocol_util::pyfmt::dumps;
use microprotocol_util::sessionlog::{self, Level};
use account::Acct;
use microprotocol::ui_events::{Activity, Event, Severity, UsageLimits, Voice};
use serde_json::{json, Value};

/// the MCP server's name: Claude sees the tools as mcp__mica__<tool>
const SERVER: &str = "mica";
/// inside the conversation dir: Claude's session for it
const SESSION_FILE: &str = "claude-session";
/// the session file's format and version
const SESSION_FORMAT: &str = "mica-claude-session";
const SESSION_VERSION: i64 = 1;
/// the model Claude Code names on the messages it makes up itself (an API
/// error's text, "No response requested."): shown, never recorded as a reply
const SYNTHETIC_MODEL: &str = "<synthetic>";
/// a `compacted` summary when Claude's own never arrived
const NO_SUMMARY: &str = "(Claude Code compacted its context; its summary was not available)";
/// the framing Claude Code wraps its compaction summary in, for its own next turn
const SUMMARY_OPENING: &str = "This session is being continued from a previous conversation that ran out of context. \
                               The summary below covers the earlier portion of the conversation.\n\n";
const SUMMARY_CLOSING_START: &str = "\n\nIf you need specific details from before compaction (like exact code snippets, \
                                     error messages, or content you generated), read the full transcript at: ";
const SUMMARY_CLOSING_END: &str = ".jsonl\nContinue the conversation from where it left off without asking the user any \
                                   further questions. Resume directly — do not acknowledge the summary, do not recap \
                                   what was happening, do not preface with \"I'll continue\" or similar. Pick up the \
                                   last task as if the break never happened.";
/// an automatic compaction's framing goes on past the closing with a note on
/// the recent messages it kept verbatim ("\n\nThe messages after this summary ...")
const SUMMARY_NOTE_SEPARATOR: &str = "\n\n";
/// Claude Code's `--effort` levels
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Claude's CLAUDE_CODE_MAX_OUTPUT_TOKENS without `--max-output-tokens`: the
/// cap on one response, thinking included --- the micro core's
/// `anthropic-max-tokens` default. Claude Code lowers a value above the
/// model's cap to the cap
const DEFAULT_MAX_OUTPUT_TOKENS: u32 = 32_000;

const USAGE: &str = "usage: fx-microclaude [--profile] --conversation DIR --socket PATH --relay PATH --cwd DIR --effort LEVEL
                       [--session-log PATH (ignored)] [--proxy-port N] [--model NAME]
                       [--max-output-tokens N] [--claude PATH] [--no-sandbox]";

#[derive(Debug, Default)]
struct Args {
    conversation: PathBuf,
    socket: String,
    relay: String,
    cwd: String,
    proxy_port: Option<u16>,
    model: Option<String>,
    effort: String,
    max_output_tokens: u32,
    claude: Option<String>,
    no_sandbox: bool,
    login_file: Option<PathBuf>,
    /// the curl that fetches the spend (for tests; `/usr/bin/curl` without it). It is the program that is
    /// handed the login's token, so it has the trust of `--claude`: only whoever launches the core may
    /// name it, and no config key a sandboxed agent can reach may ever feed it
    curl: Option<String>,
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut args = Args { max_output_tokens: DEFAULT_MAX_OUTPUT_TOKENS, ..Args::default() };
    let mut i = 0;
    while i < argv.len() {
        let flag = argv[i].as_str();
        let mut value = || -> Result<String, String> {
            i += 1;
            argv.get(i).cloned().ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag {
            "--conversation" => args.conversation = PathBuf::from(value()?),
            "--socket" => args.socket = value()?,
            "--session-log" => drop(value()?), // an older harness still passes it; the log has no file of its own now
            "--relay" => args.relay = value()?,
            "--cwd" => args.cwd = value()?,
            "--proxy-port" => args.proxy_port = Some(value()?.parse().map_err(|_| "--proxy-port must be a port number")?),
            "--model" => args.model = Some(value()?),
            "--effort" => {
                let level = value()?;
                if !EFFORTS.contains(&level.as_str()) {
                    return Err(format!("--effort must be one of {}, not {level}", EFFORTS.join(", ")));
                }
                args.effort = level;
            }
            "--max-output-tokens" => {
                args.max_output_tokens = value()?.parse().map_err(|_| "--max-output-tokens must be a whole number of tokens")?;
            }
            "--claude" => args.claude = Some(value()?),
            "--no-sandbox" => args.no_sandbox = true,
            "--login-file" => args.login_file = Some(PathBuf::from(value()?)),
            "--curl" => args.curl = Some(value()?),
            other => return Err(format!("unknown argument {other}")),
        }
        i += 1;
    }
    for (name, given) in [("--conversation", args.conversation.as_os_str().is_empty()), ("--socket", args.socket.is_empty()),
                          ("--relay", args.relay.is_empty()), ("--cwd", args.cwd.is_empty()),
                          ("--effort", args.effort.is_empty())] {
        if given {
            return Err(format!("{name} is required"));
        }
    }
    Ok(args)
}

/// one core-protocol line to the harness
fn send(message: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{}", dumps(message));
    let _ = out.flush();
}

fn ui(event: Event) -> Value {
    json!({"type": "ui", "event": event})
}

/// a status line: `info` (docs/protocol.md § notice in fx-microharness)
fn notice(text: String) -> Value {
    notice_of(Severity::Info, text)
}

/// something for the human to look at; the session carries on
fn warning_notice(text: String) -> Value {
    notice_of(Severity::Warning, text)
}

/// something failed
fn error_notice(text: String) -> Value {
    notice_of(Severity::Error, text)
}

fn notice_of(severity: Severity, text: String) -> Value {
    ui(Event::Notice { text, voice: Voice::Harness, blank_after: false, separate: true, severity, net: None })
}

/// now, in epoch seconds
fn epoch_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// a record line for the agent to write (`entry`, `compacted`)
fn record(record: Record) -> Value {
    serde_json::to_value(record).unwrap_or_default()
}

fn entry(body: &Body) -> Value {
    record(Record::Entry { entry: Entry::now(body) })
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.first().map(String::as_str) == Some("--version") {
        // the shared crate's release, then the number of the wire this core speaks
        println!("{} {} (microprotocol {}, core protocol {CORE_PROTOCOL})", tp::CLAUDE_CORE_BIN, env!("CARGO_PKG_VERSION"),
                 microprotocol::VERSION);
        return;
    }
    if argv.first().map(String::as_str) == Some("--check-data") {
        let paths = &argv[1..];
        std::process::exit(datacheck::run(|| check_data(paths), &mut std::io::stdout(), &mut std::io::stderr()));
    }
    // `--profile ARGS...`: print the seatbelt profile those args compile to (diagnostic)
    let profile_only = argv.first().map(String::as_str) == Some("--profile");
    let argv = if profile_only { argv[1..].to_vec() } else { argv };
    let args = match parse_args(&argv) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{USAGE}\n{}: {e}", tp::CLAUDE_CORE_BIN);
            std::process::exit(2);
        }
    };
    if profile_only {
        match find_claude(args.claude.as_deref()).and_then(|claude| sandbox::profile(&sandbox_paths(&args, &claude))) {
            Ok(profile) => print!("{profile}"),
            Err(e) => {
                eprintln!("{}: {e}", tp::CLAUDE_CORE_BIN);
                std::process::exit(2);
            }
        }
        return;
    }
    start_logging();
    // old data stops the core, never changes it: the installer archives it
    let found = session_findings(&args.conversation);
    if !found.is_empty() {
        send(&json!({"type": "fatal", "error": format!(
            "this conversation's data is not in the format this version reads:\n{}fx-agents-install archives such data; \
             fx-microscope's safe mode helps if anything goes wrong", datacheck::lines(&found))}));
        std::process::exit(1);
    }
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "started");
    if let Err(e) = serve(&args) {
        microprotocol_log::critical!("stopping: {e}");
        send(&json!({"type": "fatal", "error": e}));
        std::process::exit(1);
    }
    tracing::info!("stopped");
}

/// the harness's log level, in `FX_LOG_LEVEL` (trace to critical), else info; an unknown one refuses the start
const LOG_LEVEL_ENV: &str = "FX_LOG_LEVEL";
/// the agent this core runs for (its address, or its name), named on each log line
const LOG_AGENT_ENV: &str = "FX_LOG_AGENT";

/// one event line in the log, at its level (what is logged never carries a message's contents)
fn log_event(level: Level, kind: &str, fields: Value) {
    sessionlog::log_at(level, kind, fields);
}

/// one list field of a `submit` command: none when absent; when present but unreadable, none too, with a warning that
/// names the field (never its content: the error's text quotes the value it rejected), so a turn that lost its
/// instructions is in the log
fn submit_list<T>(command: &Value, field: &str, parse: fn(Value) -> serde_json::Result<Vec<T>>) -> Vec<T> {
    match command.get(field) {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => parse(value.clone()).unwrap_or_else(|e| {
            log_event(Level::Warning, "submit-field-unreadable", json!({"field": field, "kind": format!("{:?}", e.classify()), "line": e.line(), "column": e.column()}));
            Vec::new()
        }),
    }
}

/// the lists a `submit` carries beside its text: tool outputs, mail and instruction files
fn submit_extras(command: &Value) -> (Vec<DirectOutput>, Vec<Mail>, Vec<Instructions>) {
    (submit_list(command, "direct_output", serde_json::from_value), submit_list(command, "mail", serde_json::from_value),
     submit_list(command, "instructions", serde_json::from_value))
}

/// `text` cut to at most `max` bytes, on a character boundary
fn trimmed(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn log_level() -> Result<microprotocol_log::Level, microprotocol_log::ParseLevelError> {
    microprotocol_log::resolve(std::env::var(LOG_LEVEL_ENV).ok().as_deref(), None)
}

/// logging to `$(user-state)/logs/fx-microclaude/`, and to stderr (the harness reads it); a log that
/// can't be opened is noted on stderr and never stops the core
fn start_logging() {
    let level = match log_level() {
        Ok(level) => level,
        Err(e) => {
            eprintln!("{}: {LOG_LEVEL_ENV}: {e}", tp::CLAUDE_CORE_BIN);
            std::process::exit(2);
        }
    };
    let mut options = microprotocol_log::Options::new(level).stderr(true);
    if let Ok(agent) = std::env::var(LOG_AGENT_ENV) {
        options = options.agent(agent);
    }
    if let Err(e) = microprotocol_log::init("fx-microclaude", options) {
        eprintln!("{}: no log file: {e}", tp::CLAUDE_CORE_BIN);
    }
}

// --- the conversation dir ----------------------------------------------------------------

/// the conversation's session file: `Ok(None)` when it has none (a new conversation), else its
/// (id, started), or why it is not in the current format
fn read_session(dir: &Path) -> Result<Option<(String, bool)>, String> {
    let text = match std::fs::read_to_string(dir.join(SESSION_FILE)) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("unreadable: {e}")),
    };
    let saved: Value = serde_json::from_str(&text).map_err(|e| format!("not JSON: {e}"))?;
    if saved["format"] != SESSION_FORMAT {
        return Err(format!("not a {SESSION_FORMAT} file"));
    }
    if saved["version"] != SESSION_VERSION {
        return Err(format!("{SESSION_FORMAT} version {}, this core reads {SESSION_VERSION}", saved["version"]));
    }
    match (saved["id"].as_str(), saved["started"].as_bool()) {
        (Some(id), Some(started)) => Ok(Some((id.to_string(), started))),
        _ => Err("no session id, or no started flag".into()),
    }
}

/// what is wrong with a conversation's session file: nothing, or one finding
fn session_findings(dir: &Path) -> Vec<DataFinding> {
    match read_session(dir) {
        Ok(_) => Vec::new(),
        Err(reason) => vec![DataFinding::new(dir.join(SESSION_FILE), reason)],
    }
}

/// `--check-data [PATH...]`: the files this core reads that it can't (findings for mitp's `datacheck::run`
/// to print and exit on); reads only. A PATH is a microspace, its dotdir, its agent store (`agents/`, else `convos/`), or one agent's dir; none means
/// the microspace in `MICA_MICROSPACE_ROOT`, else the cwd (nothing to check where that has no
/// conversations). It never needs a frozen root. Err when a path cannot be listed
fn check_data(paths: &[String]) -> Result<Vec<DataFinding>, String> {
    let implicit = paths.is_empty();
    let roots: Vec<PathBuf> = if implicit {
        let root = std::env::var(microprotocol_util::locations::MICROSPACE_ENV_VAR).ok().filter(|r| !r.is_empty()).map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok());
        root.into_iter().collect()
    } else {
        paths.iter().map(PathBuf::from).collect()
    };
    let mut found = Vec::new();
    for root in roots {
        let dotdir = root.join(microprotocol_util::locations::dotdir_name());
        // a given path may be the dotdir, the agent store or an agent too; the implicit root only a microspace
        let candidates = if implicit { vec![&dotdir] } else { vec![&dotdir, &root] };
        let convos = candidates.into_iter().map(|d| microprotocol_util::locations::agent_store_in(d)).find(|c| c.is_dir())
            .unwrap_or_else(|| root.clone());
        let dirs: Vec<PathBuf> = if convos.join(SESSION_FILE).exists() {
            vec![convos]
        } else if implicit && convos == root {
            Vec::new()
        } else {
            std::fs::read_dir(&convos).map_err(|e| format!("cannot read {}: {e}", convos.display()))?
                .filter_map(Result::ok).map(|e| e.path()).filter(|p| p.is_dir()).collect()
        };
        for dir in dirs {
            found.extend(session_findings(&dir));
        }
    }
    Ok(found)
}

/// Claude's session for a conversation: (id, already started); a file in another format is
/// never replaced (the startup check refuses it first), it only gets an id that is never saved;
/// a directory that is gone (its agent was renamed or deleted under this running core) is not made
/// again, which would leave a ghost agent: the id is returned, unsaved
fn session_of(dir: &Path) -> (String, bool) {
    match read_session(dir) {
        Ok(Some(saved)) => saved,
        Ok(None) => {
            let id = uuid::Uuid::new_v4().to_string();
            if dir.is_dir() {
                write_session(dir, &id, false);
            }
            (id, false)
        }
        Err(_) => (uuid::Uuid::new_v4().to_string(), false),
    }
}

/// the session file
fn write_session(dir: &Path, id: &str, started: bool) {
    let file = json!({"format": SESSION_FORMAT, "version": SESSION_VERSION, "id": id, "started": started});
    let _ = std::fs::write(dir.join(SESSION_FILE), dumps(&file));
}

/// how many cache points a new session's first message gets when the setting is unset. Claude Code 2.1.332 puts 3 of
/// its own on a request and the API allows 4, so 2 of ours are refused ("Found 5") and 1 is kept: the test
/// (`scripts/cache-points-test.py`, reports in `docs/cache-points-test/`) read about 20k tokens from the first point in a
/// later session of any role, with and without MCP tools and a deferred-tool load, over 20 more turns
const DEFAULT_CACHE_POINTS: usize = 1;

/// the compaction instructions of a config: `None` when absent or empty
fn compact_instructions_of(config: &CoreConfig) -> Option<String> {
    config.compact_instructions.clone().filter(|t| !t.is_empty())
}

/// does a `configure` need a new Claude? Its system prompt, its auto-compact window or its compaction
/// instructions changed (each is fixed at spawn)
fn needs_new_claude(session: &Session, config: &CoreConfig) -> bool {
    config.system_prompt != session.system_prompt
        || compact_window(config.compact_at) != compact_window(session.compact_at)
        || compact_instructions_of(config) != session.compact_instructions
}

/// the setting `prompt-cache-points` (0 to 2) from the config, else `DEFAULT_CACHE_POINTS`
fn cache_points_of(config: &CoreConfig) -> usize {
    config.cache_points.map_or(DEFAULT_CACHE_POINTS, |n| usize::from(n).min(2))
}

/// the fields of a `cache-points-refused` event when a failed turn's `error` names `cache_control` (too many points, or
/// a 1-hour point after a 5-minute one), else none
fn points_refused(error: &str, points_marked: usize) -> Option<Value> {
    error.contains("cache_control").then(|| json!({"points_marked": points_marked, "error": error}))
}

/// a `start-cache` line's `fields` with the cache points this core put on the session's first message
fn with_points(mut fields: Value, points_marked: usize, point_chars: &[usize]) -> Value {
    fields["points_marked"] = json!(points_marked);
    fields["point_chars"] = json!(point_chars);
    fields
}

/// the content of the `user` message Claude gets for a submission: `before` (the seed, the
/// `$$` transcripts filed since the last turn) and the text, then the harness's `context`, as
/// mitp's `context::user_content` builds it, so this core and the agent's own record cannot
/// drift. A line with the harness's `origin` (mail, harness) is one `<turn-context>` block,
/// its text a `[harness: ...]` line; anything in `before` then rides ahead of it as its own block
fn turn_content(before: &[String], text: &str, context: Option<&str>, origin: Option<&str>, direct: &[DirectOutput],
                mail: &[Mail], files: &[Instructions]) -> Value {
    let harness = context.is_some_and(|c| !c.is_empty()) && context::is_harness_origin(origin);
    if harness && !before.is_empty() {
        // with cache groups, the group blocks stay first (the cache points sit on them): `before` goes after them
        let groups = context::cache_groups(files);
        let mut blocks = match context::user_content_full(text, context, origin, direct, mail, files) {
            Value::Array(rest) => rest,
            // mitp's rule should not differ from the test above; if it ever does, the text still goes
            Value::String(plain) => vec![json!({"type": "text", "text": plain})],
            other => vec![json!({"type": "text", "text": other.to_string()})],
        };
        // mitp's rule: every block after the first starts with a newline, so no provider joins two
        let lead = if groups > 0 { "\n" } else { "" };
        blocks.insert(groups.min(blocks.len()), json!({"type": "text", "text": format!("{lead}{}", before.join("\n\n"))}));
        return Value::Array(blocks);
    }
    let mut all = before.to_vec();
    all.push(text.to_string());
    context::user_content_full(&all.join("\n\n"), context, origin, direct, mail, files)
}

fn mark_started(dir: &Path) {
    let (id, started) = session_of(dir);
    if !started {
        write_session(dir, &id, true);
    }
}

/// a started session that Claude's store no longer holds (its working directory
/// moved, or the store was wiped) cannot be resumed: the conversation gets a
/// fresh session, which is then seeded from the record. The lost session's id is returned
fn replace_lost_session(dir: &Path, config_dir: &Path, cwd: &str) -> Option<String> {
    let (id, started) = session_of(dir);
    if !started || in_claude_store(config_dir, cwd, &id) {
        return None;
    }
    write_session(dir, &uuid::Uuid::new_v4().to_string(), false);
    Some(id)
}

fn lost_session_notice(seeded: bool) -> Value {
    let given = if seeded { ", given the conversation so far" } else { "" };
    warning_notice(format!("[claude: Claude Code no longer has this conversation's session (its working directory moved, \
                             or its store was wiped) --- started a fresh one{given}]"))
}

/// Claude's compaction summary without the framing Claude Code wraps it in
/// for its own next turn; any other text is kept whole
fn summary_of(text: &str) -> String {
    let framed = text.strip_prefix(SUMMARY_OPENING)
        .and_then(|rest| rest.rfind(SUMMARY_CLOSING_START).map(|cut| (&rest[..cut], &rest[cut + SUMMARY_CLOSING_START.len()..])))
        .filter(|(_, closing)| closing.split_once(SUMMARY_CLOSING_END).is_some_and(|(path, note)| {
            !path.is_empty() && !path.contains('\n') && (note.is_empty() || note.starts_with(SUMMARY_NOTE_SEPARATOR))
        }));
    framed.map_or(text, |(body, _)| body).to_string()
}

/// a message's text: its content as a string, or its text blocks joined
/// (Claude Code sends an automatic compaction's summary as blocks)
fn message_text(content: &Value) -> Option<String> {
    match content {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            // blocks are set a blank line apart; the turn-context block brings its own newline
            // (mitp 5.17.0), so only a block that starts with it loses that newline: Claude's
            // compaction-summary blocks and the rest are left as they are
            let texts: Vec<&str> = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str())
                .map(|t| t.strip_prefix('\n').filter(|rest| rest.starts_with("<turn-context>")).unwrap_or(t)).collect();
            (!texts.is_empty()).then(|| texts.join("\n\n"))
        }
        _ => None,
    }
}

// --- Claude ------------------------------------------------------------------------------

/// Claude's own tool search: the one built-in tool left on. With it Claude Code defers
/// the MCP tools the toolbox does not mark `alwaysLoad` behind a catalogue; without it
/// (`--tools ""` leaves it out) every MCP tool loads in full on every request, and the
/// deferral flags are ignored
const TOOL_SEARCH: &str = "ToolSearch";

/// what Claude Code's own environment blocks get wrong: they name its process's
/// directory, this core's private work dir. Nothing in Claude Code hides it (short
/// of `--bare`, which drops the subscription login), so the model is told to
/// ignore it. Fixed text: the prompt stays cached
const CWD_NOTE: &str = "# Working directory\n\nClaude Code's `# Environment` and `# Environment update` blocks name this \
                        core's private directory, never the conversation's: ignore the directories they give. The \
                        conversation's working directory is the `[cwd: …]` line ending each human message; paths and \
                        `cd` are relative to that.";

/// the system prompt Claude gets: the harness's, then the working-directory note
fn with_cwd_note(system_prompt: &str) -> String {
    if system_prompt.is_empty() { CWD_NOTE.to_string() } else { format!("{system_prompt}\n\n{CWD_NOTE}") }
}

/// Claude's argv: stream-json both ways, no built-in tools but its tool search, no
/// settings files, our one MCP server and nothing else, its tools (and the search)
/// pre-allowed. The partial messages carry `message_stop`: a reply's end, before any
/// of its tools run. No prompt snapshot: by default Claude Code records a session's
/// first system prompt and sends that record on every resume, ignoring a new
/// `--system-prompt` until a compaction; off, it renders the one it is given (and an
/// unchanged prompt still hits the prompt cache)
fn claude_argv(args: &Args, claude: &str, mcp_config: &str, system_prompt: &str, compact_instructions: Option<&str>, session: &str, resume: bool)
               -> Vec<String> {
    let system_prompt = with_cwd_note(system_prompt);
    let mut argv: Vec<String> = [claude, "-p", "--input-format", "stream-json", "--output-format", "stream-json",
                                 "--verbose", "--include-partial-messages", "--tools", TOOL_SEARCH, "--setting-sources", "",
                                 "--strict-mcp-config", "--mcp-config", mcp_config,
                                 "--allowedTools", &format!("mcp__{SERVER},{TOOL_SEARCH}"),
                                 "--system-prompt", &system_prompt, "--system-prompt-snapshot", "off"]
        .iter().map(|s| s.to_string()).collect();
    if let Some(model) = &args.model {
        argv.extend(["--model".to_string(), model.clone()]);
    }
    if let Some(settings) = compact_instructions.and_then(compact_hook_settings) {
        argv.extend(["--settings".to_string(), settings]);
    }
    argv.extend(["--effort".to_string(), args.effort.clone()]);
    argv.extend([if resume { "--resume" } else { "--session-id" }.to_string(), session.to_string()]);
    argv
}

/// the inline `--settings` JSON holding a `PreCompact` hook that prints the text: Claude Code adds a
/// hook's output to its own summary prompt, for manual and automatic compactions alike (no matcher).
/// Exec form (`args`): no shell, so the text is one argument exactly as written. `None` for no text
fn compact_hook_settings(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    Some(json!({"hooks": {"PreCompact": [{"hooks": [{"type": "command", "command": "/usr/bin/printf",
                                                    "args": ["%s", text], "timeout": 10}]}]}}).to_string())
}

/// Claude's folder name for a project: every character that is not an ASCII letter or digit becomes `-`
fn project_folder_name(cwd: &str) -> String {
    cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect()
}

/// does Claude's store already hold this session? A turn that failed before
/// anything was answered still leaves it there (`--session-id` would refuse it). The store is the
/// account's own: `projects/` under its config directory, never another's
fn in_claude_store(config_dir: &Path, cwd: &str, session: &str) -> bool {
    let cwd = std::fs::canonicalize(cwd).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| cwd.to_string());
    config_dir.join("projects").join(project_folder_name(&cwd)).join(format!("{session}.jsonl")).is_file()
}

/// a variable that steers Claude Code itself (its auth, endpoint or host)
fn inherited_claude_var(name: &str) -> bool {
    // no thinking budget from the shell: the effort steers thinking
    name.starts_with("CLAUDE") || name.starts_with("ANTHROPIC_") || name == "MAX_THINKING_TOKENS"
        // a shell's 5-minute override would bring the refused cache-point order back (124204)
        || name == "FORCE_PROMPT_CACHING_5M"
}

fn sandbox_paths<'a>(args: &'a Args, claude: &'a str) -> sandbox::Paths<'a> {
    // the relay's log folder is made here: the cage can't create `logs/` above it
    let relay_logs = sandbox::make_relay_logs().map_err(|e| tracing::warn!("no log folder for the relay: {e}")).ok();
    sandbox::Paths { claude, relay: &args.relay, socket: &args.socket, cwd: &args.cwd, proxy_port: args.proxy_port, relay_logs }
}

/// the claude binary: the given path, else the first `claude` on PATH, symlinks followed
fn find_claude(given: Option<&str>) -> Result<String, String> {
    let candidate = match given {
        Some(path) => PathBuf::from(path),
        None => std::env::var_os("PATH")
            .and_then(|paths| std::env::split_paths(&paths).map(|d| d.join("claude")).find(|p| p.is_file()))
            .ok_or("claude is not on PATH --- install Claude Code, or pass --claude PATH")?,
    };
    std::fs::canonicalize(&candidate).map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| format!("cannot resolve {}: {e}", candidate.display()))
}

/// Claude's events carry the generation of the process that sent them: a
/// replaced Claude's last lines (and its exit) are not the live one's
enum Input {
    Command(Value),
    Eof,
    Claude(u64, Value),
    ClaudeGone(u64),
    /// a spend fetch of this core's ended: its session-log entry (None when it had nothing to do)
    Spend(Option<Value>),
}

struct Claude {
    child: Child,
    stdin: Option<ChildStdin>,
    generation: u64,
    /// the account it runs under (its `CLAUDE_CONFIG_DIR`)
    account: Acct,
    /// it carries on a session Claude already holds
    resumed: bool,
    /// the last lines of its stderr, for the log line of an unexpected exit
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// the `start-cache` line this process still owes: logged at its first call's usage
    start: Option<StartCache>,
    /// the thread reading its stderr, which ends when the pipe closes
    stderr_reader: Option<std::thread::JoinHandle<()>>,
}

/// how many of Claude's last stderr lines the log keeps
const STDERR_TAIL_LINES: usize = 5;

impl Claude {
    /// Claude's last stderr lines, after the reader has seen the pipe close (waited for briefly:
    /// a child of Claude's may hold the pipe open)
    fn stderr_tail(&mut self) -> String {
        if let Some(reader) = self.stderr_reader.take() {
            let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
            while !reader.is_finished() && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let tail = self.stderr_tail.lock().map(|t| t.iter().cloned().collect::<Vec<_>>()).unwrap_or_default();
        tail.join("\n")
    }

    /// log how it ended at a planned stop; a bad status comes with its last stderr lines, the reason
    fn log_ended(&mut self, status: std::process::ExitStatus) {
        let pid = self.child.id();
        if status.success() {
            tracing::info!(pid, "claude ended: {status}");
        } else {
            let tail = self.stderr_tail();
            tracing::warn!(pid, "claude ended: {status}; its last stderr lines:\n{tail}");
        }
    }

    fn write(&mut self, message: &Value) -> bool {
        let Some(stdin) = self.stdin.as_mut() else { return false };
        writeln!(stdin, "{}", dumps(message)).and_then(|_| stdin.flush()).is_ok()
    }

    /// end it: EOF on its input, then a kill if it lingers
    fn stop(&mut self) {
        self.stdin.take();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                self.log_ended(status);
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let status = self.child.wait();
        tracing::warn!(pid = self.child.id(), "claude did not end, so it was killed: {status:?}");
    }
}

/// Claude's own login on this machine, never a token, a relocated config or a
/// host's settings (a session started from inside Claude Code inherits dozens),
/// and no proxy but the one the caller sets
fn scrub_env(cmd: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if inherited_claude_var(&name.to_string_lossy()) {
            cmd.env_remove(&name);
        }
    }
    cmd.env("DISABLE_AUTOUPDATER", "1")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .env_remove(tp::TOOLBOX_TOKEN_ENV);
    for var in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY"] {
        cmd.env_remove(var).env_remove(var.to_lowercase());
    }
}

/// the log's record of a Claude start: what it was asked to run with,
/// the system prompt as a fingerprint (two starts with the same one match)
fn session_entry(args: &Args, session: &str, resume: bool, system_prompt: &str, window: u32) -> Value {
    json!({"session": session, "resumed": resume, "model": args.model.as_deref().unwrap_or("(Claude Code's default)"),
           "effort": args.effort, "max-output-tokens": args.max_output_tokens, "auto-compact-window": window,
           "system-prompt": {"chars": system_prompt.chars().count(), "fingerprint": fingerprint(system_prompt)}})
}

/// a short, stable fingerprint of a text (FNV-1a, 64 bits)
fn fingerprint(text: &str) -> String {
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{hash:016x}")
}

/// the state file of the last start's hashes, account and model, in the conversation dir
const START_CACHE_FILE: &str = "claude-start-cache";

/// what one Claude process started with, for its `start-cache` line: logged when its first model
/// call's usage arrives. Hashes only, never prompt text. A cache miss with `same_*` all true is the
/// finding; the cache's life (5 minutes or 1 hour) is in the split of what was written
struct StartCache {
    account: String,
    model: Option<String>,
    system: String,
    /// from Claude's `init` report; None until it arrives
    tools: Option<String>,
}

impl StartCache {
    fn new(account: &str, model: Option<&str>, system_prompt: &str) -> StartCache {
        StartCache { account: account.to_string(), model: model.map(str::to_string), system: fingerprint(system_prompt), tools: None }
    }

    /// feed it Claude's events: `init` gives the tool list, the first `assistant` with usage gives the line's fields
    /// (and the state file is rewritten with this start's)
    fn on_event(&mut self, event: &Value, dir: &Path) -> Option<Value> {
        if event["type"] == "system" && event["subtype"] == "init" {
            let mut names: Vec<&str> = event["tools"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
            names.sort_unstable();
            self.tools = Some(fingerprint(&names.join("\n")));
            return None;
        }
        if event["type"] != "assistant" {
            return None;
        }
        let usage = &event["message"]["usage"];
        if prompt_size(usage) <= 0 {
            return None;
        }
        let model = event["message"]["model"].as_str().map(str::to_string).or_else(|| self.model.clone());
        let tools = self.tools.clone();
        let now = json!({"system": self.system, "tools": tools, "account": self.account, "model": model});
        let path = dir.join(START_CACHE_FILE);
        let last = std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
        // no tool list (no `init` seen) can't claim to be the same as the last one
        let same = |key: &str| last.as_ref().filter(|_| !now[key].is_null()).map(|l| l[key] == now[key]);
        let n = |v: &Value| v.as_i64();
        let fields = json!({
            "cache_read": n(&usage["cache_read_input_tokens"]), "cache_created": n(&usage["cache_creation_input_tokens"]),
            "cache_5m": n(&usage["cache_creation"]["ephemeral_5m_input_tokens"]),
            "cache_1h": n(&usage["cache_creation"]["ephemeral_1h_input_tokens"]),
            "input": n(&usage["input_tokens"]),
            "account": self.account, "model": model, "system_prompt": self.system, "tools": tools,
            "first": last.is_none(), "same_prompt": same("system"), "same_tools": same("tools"),
            "same_account": same("account"), "same_model": same("model"),
        });
        // through a temp file and a rename: a torn file would read as a first start
        let temp = dir.join(format!("{START_CACHE_FILE}.tmp"));
        if std::fs::write(&temp, dumps(&now)).is_ok() {
            let _ = std::fs::rename(&temp, path);
        }
        Some(fields)
    }
}

/// how many of Claude's tools are ours, and how many are not
fn tool_counts(event: &Value) -> (usize, usize) {
    let names: Vec<&str> = event["tools"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let ours = names.iter().filter(|n| n.starts_with(&format!("mcp__{SERVER}__"))).count();
    (ours, names.len() - ours)
}

/// what the log keeps of Claude's `init` report: a fixed list, so
/// the long lists and fields a new Claude Code adds stay out
const INIT_FIELDS: [&str; 9] = ["model", "claude_code_version", "session_id", "cwd", "permissionMode", "apiKeySource",
                                "per_turn_effort_active", "fast_mode_state", "output_style"];

/// Claude's own `init` report, cut down: the model it loaded, its version,
/// whether our MCP server connected, and how many tools it has
fn init_entry(event: &Value) -> Value {
    let mut entry: serde_json::Map<String, Value> = INIT_FIELDS.iter()
        .filter_map(|&name| event.get(name).map(|value| (name.to_string(), value.clone()))).collect();
    let servers: Vec<Value> = event["mcp_servers"].as_array().into_iter().flatten()
        .map(|s| json!({"name": s["name"], "status": s["status"]})).collect();
    entry.insert("mcp_servers".into(), json!(servers));
    let (ours, others) = tool_counts(event);
    entry.insert("tools".into(), json!({SERVER: ours, "others": others}));
    Value::Object(entry)
}

/// a turn about to run without our tools: Claude would write its tool calls
/// as text, so the human hears it from the start
fn tools_missing(event: &Value) -> Option<Value> {
    let server = event["mcp_servers"].as_array().into_iter().flatten().find(|s| s["name"] == SERVER);
    let status = server.and_then(|s| s["status"].as_str()).unwrap_or("missing");
    let why = if status != "connected" {
        format!("the {SERVER} tools are {status}")
    } else if tool_counts(event).0 == 0 {
        format!("the {SERVER} tools connected but listed none")
    } else {
        return None;
    };
    log_event(Level::Warning, "claude-tools-missing", json!({"status": status}));
    Some(warning_notice(format!("[claude: {why} --- this turn has no tools; restart the session if it writes tool calls as text]")))
}

/// every cache point Claude Code itself puts on a request (system, tools) is 1 hour, like ours on the first message:
/// the API refuses a 1-hour point after a 5-minute one, which failed every compaction (124204)
fn set_cache_ttl(cmd: &mut Command) {
    cmd.env("ENABLE_PROMPT_CACHING_1H", "1");
}

/// Claude's output cap, after the scrub (the effort goes on the argv)
fn set_output_cap(cmd: &mut Command, args: &Args) {
    cmd.env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", args.max_output_tokens.to_string());
}

/// the auto-compact window Claude Code accepts, in tokens
const COMPACT_WINDOW: std::ops::RangeInclusive<i64> = 100_000..=1_000_000;

/// where Claude compacts on its own: the harness's threshold, so the context
/// percent means what it means under the micro core (without it, Claude
/// compacts near its model's whole window, ~967K on a 1M model). Claude Code
/// takes 100K to 1M
fn compact_window(compact_at: i64) -> u32 {
    u32::try_from(compact_at.clamp(*COMPACT_WINDOW.start(), *COMPACT_WINDOW.end())).unwrap_or(u32::MAX)
}

fn set_compact_window(cmd: &mut Command, compact_at: i64) {
    cmd.env("CLAUDE_CODE_AUTO_COMPACT_WINDOW", compact_window(compact_at).to_string());
}

/// what Claude Code keeps back below the window it is given before it
/// compacts, in tokens: automatic compactions seen at 266,663 to 269,797
/// tokens on a 300,000 window. Only the stand-in for the threshold Claude reports
const COMPACT_RESERVE: i64 = 33_000;

/// what Claude Code adds to every request beyond the system prompt and tools
/// the harness gives it (its own system text and the ToolSearch tool), in
/// tokens: about 1.6k by 050214's measure; the harness adds it to its
/// starting estimate of the context (175629)
const CLAUDE_OVERHEAD_TOKENS: i64 = 1_600;

/// the id prefix of our question to Claude of where it compacts
const CONTEXT_REQUEST: &str = "mica-ctx-";

/// asks Claude where it compacts (`detail: summary` makes no API calls)
fn context_request(n: u64) -> Value {
    json!({"type": "control_request", "request_id": format!("{CONTEXT_REQUEST}{n}"),
           "request": {"subtype": "get_context_usage", "detail": "summary"}})
}

/// the most Claude waits at startup for our tools before the first turn
const TOOL_WAIT_MS: u32 = 30_000;

/// make Claude wait for our tools before its first turn: with
/// `--input-format stream-json` it connects MCP servers in the background and
/// would otherwise send the first turn without them
fn set_tool_wait(cmd: &mut Command) {
    cmd.env("MCP_CONNECTION_NONBLOCKING", "0").env("MCP_CONNECT_TIMEOUT_MS", TOOL_WAIT_MS.to_string());
}

/// a long tool call's result always comes back to Claude inline: never moved
/// to a background task, which would hand the model a task id instead (off
/// in `-p` today unless `CLAUDE_AUTO_BACKGROUND_TASKS`, which the scrub
/// strips; this pins it)
fn set_tools_inline(cmd: &mut Command) {
    cmd.env("CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS", "0");
}

/// Claude Code keeps its scratch files in a hardcoded `/tmp/claude-<uid>` and ignores
/// TMPDIR; this points it at the temp dir the seatbelt profile allows writes to
fn set_temp_dir(cmd: &mut Command) {
    cmd.env("CLAUDE_CODE_TMPDIR", std::env::temp_dir());
}

/// the most a login refresh may take
const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// refresh Claude's login outside the seatbelt, where it lands in the keychain.
/// The CLI has no refresh command, but it refreshes an expired login before
/// any request: one tiny request with nothing loaded (no tools, MCP servers,
/// settings or session) is the refresh
fn refresh_login(args: &Args, account: &Acct) -> Result<(), String> {
    let claude = find_claude(args.claude.as_deref())?;
    let mut cmd = Command::new(&claude);
    cmd.args(["-p", "Reply with the word OK.", "--output-format", "json", "--tools", "", "--setting-sources", "",
              "--strict-mcp-config", "--no-session-persistence", "--model", "haiku"])
        .current_dir(&args.cwd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    scrub_env(&mut cmd);
    account.apply(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("cannot start {claude}: {e}"))?;
    let stdout = child.stdout.take().ok_or("claude's stdout")?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = std::io::Read::read_to_string(&mut BufReader::new(stdout), &mut text);
        text
    });
    let deadline = std::time::Instant::now() + REFRESH_TIMEOUT;
    while child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("the refresh timed out".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let text = reader.join().unwrap_or_default();
    let result: Value = serde_json::from_str(text.trim()).map_err(|_| format!("claude said: {}", text.trim()))?;
    if result["is_error"].as_bool().unwrap_or(true) {
        return Err(failure(&result));
    }
    Ok(())
}

/// Claude refreshes a login within this long of its expiry: we go first
const REFRESH_AHEAD_MS: i64 = 5 * 60 * 1000;

/// how often an idle core looks at the login's expiry
const IDLE_CHECK: std::time::Duration = std::time::Duration::from_secs(60);
/// how often the loop looks at the account record, for the spend watch to follow it
const RECORD_CHECK: std::time::Duration = std::time::Duration::from_secs(10);
/// the milliseconds of the record check, when set: a hook for the tests, so they need not wait ten seconds
const RECORD_CHECK_ENV: &str = "FX_MICROCLAUDE_RECORD_CHECK_MS";

fn record_check() -> std::time::Duration {
    std::env::var(RECORD_CHECK_ENV).ok().and_then(|ms| ms.parse().ok()).map_or(RECORD_CHECK, std::time::Duration::from_millis)
}

fn epoch_now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// the expiry (epoch milliseconds) in Claude's stored login; nothing else is kept
fn expiry_of(credentials: &str) -> Option<i64> {
    serde_json::from_str::<Value>(credentials.trim()).ok()?["claudeAiOauth"]["expiresAt"].as_i64()
}

/// the account's login expiry, read outside the cage: from its keychain entry, or from
/// `--login-file` (for tests)
fn login_expiry(args: &Args, account: &Acct) -> Option<i64> {
    expiry_of(&spend::read_login(args.login_file.as_deref(), account)?)
}

/// whether to refresh the login now: it is inside Claude's window, no turn is
/// running, and this login (told by its expiry) has not been tried already
fn refresh_due(expires_at: Option<i64>, now_ms: i64, tried: Option<i64>, busy: bool) -> bool {
    expires_at.is_some_and(|e| !busy && e - now_ms < REFRESH_AHEAD_MS && tried != Some(e))
}

/// refresh the login ahead of its expiry if it is due, then start Claude
/// again on the same session
fn refresh_ahead(args: &Args, claude: &mut Claude, session: &Session, tx: &mpsc::Sender<Input>, tried: &mut Option<i64>)
                 -> Result<(), String> {
    let account = claude.account.clone();
    let expiry = login_expiry(args, &account);
    if !refresh_due(expiry, epoch_now_ms(), *tried, session.request.is_some()) {
        return Ok(());
    }
    *tried = expiry;
    send(&notice("[claude: the login is about to expire --- refreshing it outside the sandbox]".into()));
    match refresh_login(args, &account) {
        Ok(()) => {
            log_event(Level::Debug, "claude-login-refreshed-ahead", json!({"account": account.name}));
            claude.stop();
            *claude = spawn_claude(args, &account, &session.system_prompt, session.compact_instructions.as_deref(), session.compact_at, tx, claude.generation + 1)?;
        }
        Err(e) => {
            log_event(Level::Warning, "claude-login-refresh-failed", json!({"error": e}));
            send(&error_notice(format!("[claude: the refresh failed: {e}]")));
        }
    }
    Ok(())
}

/// a failure an expired login explains: refreshing it may fix it
fn login_expired(error: &str) -> bool {
    error.contains("OAuth access token has expired") || error.contains("OAuth session expired")
}

/// a failure only logging in again fixes
fn login_needed(error: &str) -> bool {
    error.contains("OAuth") || error.contains("Not logged in") || error.contains("/login")
}

/// switch to the active account when `claude` runs under another one: before a turn, never during
/// one (a turn in flight finishes under the account it began with, and its figures count to it).
/// Claude is stopped and started again on the same session under the new account's directory
fn switch_if_needed(args: &Args, claude: &mut Claude, session: &mut Session, tx: &mpsc::Sender<Input>,
                    spend: &mut spend::Watch) -> Result<(), String> {
    if session.request.is_some() {
        return Ok(());
    }
    let active = Acct::active();
    if active == claude.account {
        return Ok(());
    }
    log_event(Level::Info, "claude-account-switch", json!({"from": claude.account.name, "to": active.name}));
    send(&notice(format!("[claude: switching from account {} to {}]", claude.account.name, active.name)));
    claude.stop();
    *claude = spawn_claude(args, &active, &session.system_prompt, session.compact_instructions.as_deref(), session.compact_at, tx, claude.generation + 1)?;
    session.account = active.clone(); // keep equal to `claude.account`, set by the spawn above
    spend.set_account(active);
    poll_spend(spend, tx);
    Ok(())
}

/// the relay's environment: this core's own level and agent, for its own plain log
fn relay_env(token: &str) -> Value {
    let level = log_level().unwrap_or(microprotocol_log::Level::DEFAULT).as_str();
    let mut env = json!({tp::TOOLBOX_TOKEN_ENV: token, LOG_LEVEL_ENV: level});
    if let Ok(agent) = std::env::var(LOG_AGENT_ENV) {
        env[LOG_AGENT_ENV] = json!(agent);
    }
    env
}

/// spawn Claude for the conversation under `account`, its output feeding `tx`
fn spawn_claude(args: &Args, account: &Acct, system_prompt: &str, compact_instructions: Option<&str>, compact_at: i64, tx: &mpsc::Sender<Input>, generation: u64)
                -> Result<Claude, String> {
    let claude = find_claude(args.claude.as_deref())?;
    let relay = std::fs::canonicalize(&args.relay).map(|p| p.to_string_lossy().into_owned())
        .map_err(|e| format!("cannot resolve the relay {}: {e}", args.relay))?;
    let token = std::env::var(tp::TOOLBOX_TOKEN_ENV).unwrap_or_default();
    // the MCP config sits beside the socket, in the harness's private run dir
    let run_dir = Path::new(&args.socket).parent().ok_or("the socket path has no directory")?;
    let mcp_config = run_dir.join("claude-mcp.json");
    let config = json!({"mcpServers": {SERVER: {
        "type": "stdio", "command": relay, "args": ["--socket", args.socket],
        "env": relay_env(&token),
        // no server-level `alwaysLoad`: the toolbox marks each tool it wants up front with
        // `_meta["anthropic/alwaysLoad"]`, and Claude Code defers the rest behind its tool search
    }}});
    std::fs::write(&mcp_config, dumps(&config)).map_err(|e| format!("cannot write {}: {e}", mcp_config.display()))?;
    let (session, started) = session_of(&args.conversation);
    let resume = started || in_claude_store(&account.dir, &args.cwd, &session);
    let mut argv = claude_argv(args, &claude, &mcp_config.to_string_lossy(), system_prompt, compact_instructions, &session, resume);
    if !args.no_sandbox {
        let profile = sandbox::profile(&sandbox_paths(args, &claude))?;
        argv.splice(0..0, [microprotocol_util::cage::SANDBOX_EXEC.to_string(), "-p".into(), profile]);
    }
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]).current_dir(&args.cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    scrub_env(&mut cmd);
    account.apply(&mut cmd);
    set_output_cap(&mut cmd, args);
    set_tool_wait(&mut cmd);
    set_tools_inline(&mut cmd);
    set_temp_dir(&mut cmd);
    set_compact_window(&mut cmd, compact_at);
    set_cache_ttl(&mut cmd);
    if let Some(port) = args.proxy_port {
        let proxy = format!("http://127.0.0.1:{port}");
        cmd.env("HTTPS_PROXY", &proxy).env("HTTP_PROXY", &proxy);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot start {}: {e}", argv[0]))?;
    tracing::info!(pid = child.id(), account = account.name.as_str(), resumed = resume, sandboxed = !args.no_sandbox, "claude started");
    let stdin = child.stdin.take().ok_or("claude's stdin")?;
    let stdout = child.stdout.take().ok_or("claude's stdout")?;
    let stderr = child.stderr.take().ok_or("claude's stderr")?;
    let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
    let tail = Arc::clone(&stderr_tail);
    let stderr_reader = std::thread::spawn(move || {
        for line in BufReader::new(stderr).lines().map_while(Result::ok) {
            log_event(Level::Debug, "claude-stderr", json!({"text": trimmed(&line, 2048)}));
            if let Ok(mut tail) = tail.lock() {
                if tail.len() == STDERR_TAIL_LINES {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        }
    });
    let tx = tx.clone();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(event) = serde_json::from_str::<Value>(&line) {
                if tx.send(Input::Claude(generation, event)).is_err() {
                    return;
                }
            }
        }
        let _ = tx.send(Input::ClaudeGone(generation));
    });
    let mut entry = session_entry(args, &session, resume, system_prompt, compact_window(compact_at));
    entry["account"] = json!(account.name);
    log_event(Level::Debug, "claude-session", entry);
    let start = StartCache::new(&account.tag(), args.model.as_deref(), &with_cwd_note(system_prompt));
    Ok(Claude { child, stdin: Some(stdin), generation, account: account.clone(), resumed: resume,
            stderr_tail, start: Some(start), stderr_reader: Some(stderr_reader) })
}

// --- the session -------------------------------------------------------------------------

/// what the running request is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    Turn,
    Compact,
}

/// one of Claude's replies, as its stream delivers it block by block: its
/// entries go to the agent when it ends
#[derive(Debug, Default)]
struct Reply {
    id: String,
    text: Vec<String>,
    calls: Vec<Body>,
}

/// the text block streaming in: its pieces go out as `answer-delta`s, but only
/// once it is more than whitespace --- a whitespace-only block gets no `answer`
/// to close its run, so its pieces must not go at all
#[derive(Default)]
struct TextBlock {
    held: String,
    live: bool,
}

/// the conversation as this core keeps it: the reply streaming in, the
/// running request, and the last prompt size (the prompt's context percent)
struct Session {
    dir: PathBuf,
    /// what Claude runs with: a restarted Claude gets the same; a new one
    /// from `configure` restarts it
    system_prompt: String,
    /// text Claude Code's `PreCompact` hook adds to its summary prompt; kept with the prompt, restarted alike
    compact_instructions: Option<String>,
    compact_at: i64,
    /// the reply Claude is streaming
    reply: Option<Reply>,
    /// the reply's text block streaming now, if any
    text_block: Option<TextBlock>,
    /// the running request's tool calls, by id: their results name the tool
    tools: std::collections::HashMap<String, String>,
    /// the running request called a tool
    called: bool,
    /// a compaction's boundary arrived (its tokens before and after): its summary comes next
    compacting: Option<(Option<i64>, Option<i64>)>,
    /// "Compacting..." is shown for the compaction running now: Claude Code
    /// repeats its `compacting` status about every 30 s until it is done
    compacting_shown: bool,
    /// `$$` transcripts filed since the last submission: they go with the next one
    appended: Vec<String>,
    request: Option<Request>,
    interrupting: bool,
    answer: Vec<String>,
    prompt_tokens: i64,
    /// the running turn's message, as Claude got it: sent again after a refresh
    sent: Option<Value>,
    /// the last turn was cut by a usage limit: `resend` runs `sent` again, under the active account
    limited: bool,
    /// the result of a turn an expired login failed, held while the login is
    /// refreshed: the turn's end if the refresh fails
    expired: Option<Value>,
    /// this turn already went again after a refresh
    retried: bool,
    /// the conversation so far, for a Claude that has never seen it (one
    /// begun under the micro core), or what a resumed one missed while
    /// another core ran it: it goes with the first submission
    seed: Option<String>,
    /// the running request's last model call's usage: its prompt is the
    /// context's size (the result's usage adds up every call in the turn)
    last_usage: Value,
    /// the message ids whose `usage` event went out in this request: a call sends one, and the result then sends none of its own
    usage_sent: HashSet<String>,
    /// the model call streaming now: its `message_start`'s message (id, model, prompt figures)
    call: Option<Value>,
    /// that call's `message_delta` usage, which carries its final output tokens
    call_delta: Value,
    /// the model of the running request's last `assistant` event: the `claude-result` line's
    /// model when Claude's result names none
    last_model: Value,
    /// the context size where this Claude compacts on its own, as it reports
    /// it; None until it answers (and after a restart), when the window less
    /// `COMPACT_RESERVE` stands in
    threshold: Option<i64>,
    /// the running request's last `rate_limit_event`'s info: a failed turn
    /// after a `rejected` one ends with a limit (`limit_of`)
    rate_limit: Option<Value>,
    /// the account the running (or next) turn runs under: its figures count to it. It is the same
    /// fact as `Claude::account`, which is the one Claude was spawned under: the two are set
    /// together, at the first spawn and in `switch_if_needed`, and nowhere else, so they stay equal
    account: Acct,
    /// how many group blocks of a new session's first message get a cache point (the `prompt-cache-points` setting, else
    /// `DEFAULT_CACHE_POINTS`)
    cache_points: usize,
    /// true until the first submission of a new Claude session (never on a resume): only that one is marked
    new_session: bool,
    /// how many points that submission carried, and the characters before each: for `start-cache` and a refusal's event
    points_marked: usize,
    point_chars: Vec<usize>,
}

impl Session {
    fn new(dir: PathBuf, config: &CoreConfig) -> Session {
        Session { dir, system_prompt: config.system_prompt.clone(),
                  compact_instructions: compact_instructions_of(config), compact_at: config.compact_at, reply: None, text_block: None,
                  tools: std::collections::HashMap::new(), called: false, compacting: None, compacting_shown: false,
                  appended: Vec::new(), request: None, interrupting: false, answer: Vec::new(), prompt_tokens: 0,
                  sent: None, limited: false, expired: None, retried: false, seed: None, last_usage: Value::Null, usage_sent: HashSet::new(), threshold: None,
                  call: None, call_delta: Value::Null, last_model: Value::Null,
                  rate_limit: None, account: Acct::default_in(&microprotocol_util::locations::home_dir()),
                  cache_points: cache_points_of(config), new_session: false, points_marked: 0, point_chars: Vec::new() }
    }

    /// the context size at which Claude compacts: what it reports, else the
    /// window it was given less the reserve it keeps
    fn compacts_at(&self) -> i64 {
        self.threshold.unwrap_or_else(|| i64::from(compact_window(self.compact_at)) - COMPACT_RESERVE).max(1)
    }

    fn status(&self) -> Status {
        let percent = if self.compact_at > 0 { self.prompt_tokens * 100 / self.compacts_at() } else { 0 };
        // the turn is Claude's: only one cut by a limit has something to resend
        // the denominator of `percent` and the per-request overhead go with every status,
        // so the harness can estimate the context before the first call (175629)
        let compacts_at = (self.compact_at > 0).then(|| self.compacts_at());
        Status { percent, resendable: self.limited && self.request.is_none() && self.sent.is_some(),
                 compacts_at, overhead_tokens: Some(CLAUDE_OVERHEAD_TOKENS) }
    }

    fn status_line(&self) -> Value {
        json!({"type": "status", "status": self.status()})
    }

    /// a submission (the agent has recorded it): Claude gets it with any `$$`
    /// transcripts filed since the last one; the harness's environment lines
    /// (`context`) go as a tagged text block, apart from the human's text, and a line
    /// with the harness's `origin` is one such block (`turn_content`)
    fn submit_turn_with(&mut self, text: &str, context: Option<&str>, origin: Option<&str>, direct: &[DirectOutput],
                        mail: &[Mail], files: &[Instructions]) -> (Value, Vec<Value>) {
        let lines = vec![ui(Event::Title { activity: Activity::Working, step: None }), ui(Event::BlankLine)];
        let mut before: Vec<String> = self.seed.take().into_iter().collect();
        before.append(&mut self.appended);
        self.begin(Request::Turn);
        let mut content = turn_content(&before, text, context, origin, direct, mail, files);
        if std::mem::take(&mut self.new_session) {
            self.mark_points(&mut content, context::cache_groups(files));
        }
        let message = json!({"type": "user", "message": {"role": "user", "content": content}});
        self.sent = Some(message.clone());
        (message, lines)
    }

    /// puts the cache points on a new session's first message: its group blocks, up to `cache_points`
    fn mark_points(&mut self, content: &mut Value, groups: usize) {
        self.points_marked = context::mark_cache_points(content, groups, &json!({"type": "ephemeral", "ttl": "1h"}), self.cache_points);
        let mut total = 0;
        self.point_chars = content.as_array().into_iter().flatten().take(self.points_marked)
            .map(|b| { total += b["text"].as_str().map_or(0, |t| t.chars().count()); total }).collect();
    }

    fn begin(&mut self, request: Request) {
        self.request = Some(request);
        self.limited = false;
        self.rate_limit = None;
        self.interrupting = false;
        self.answer.clear();
        self.expired = None;
        self.retried = false;
        self.reply = None;
        self.text_block = None;
        self.tools.clear();
        self.called = false;
        self.last_usage = Value::Null;
        self.usage_sent.clear();
        self.call = None;
        self.call_delta = Value::Null;
        self.last_model = Value::Null;
    }

    /// the streaming reply has ended: its `assistant` entry and its
    /// `tool_call`s, together (a reply of thinking alone records nothing)
    fn end_reply(&mut self) -> Vec<Value> {
        let Some(reply) = self.reply.take() else { return Vec::new() };
        let mut lines = Vec::new();
        // with a stream the call's `usage` went out at its `message_stop` (`send_call_usage`); without one it comes
        // from the last `assistant` event, once per message id; a call of thinking alone has usage too, so this is
        // before the early return
        if self.call.is_none() && !self.usage_sent.contains(&reply.id) {
            if let Some(usage) = call_usage(&json!({"usage": self.last_usage}), &Value::Null) {
                lines.push(usage);
                self.usage_sent.insert(reply.id.clone());
            }
        }
        if reply.text.is_empty() && reply.calls.is_empty() {
            return lines;
        }
        let calls = reply.calls.len() as u64;
        lines.push(entry(&Body::Assistant { text: reply.text.join("\n\n"), calls, native: None }));
        lines.extend(reply.calls.iter().map(entry));
        lines
    }

    /// the open call's `usage`, with its final figures: once per message id, at its `message_stop` or at a
    /// result that finds it still open (an interrupted stream), and before the entries that end then
    fn send_call_usage(&mut self, lines: &mut Vec<Value>) {
        let Some(start) = &self.call else { return };
        let id = start["id"].as_str().unwrap_or("").to_string();
        if self.usage_sent.contains(&id) {
            return;
        }
        if let Some(usage) = call_usage(start, &self.call_delta) {
            lines.push(usage);
            self.usage_sent.insert(id);
        }
    }

    /// the `claude-reply-split` line's fields when `event` ends a reply while its call is still open (its rest
    /// comes later as a second reply of the same message): the call's id and what broke it, numbers and names only
    fn reply_split(&self, event: &Value, more_of_reply: bool) -> Option<Value> {
        let kind = event["type"].as_str().unwrap_or("");
        let stream = (kind == "stream_event").then(|| event["event"]["type"].clone());
        if more_of_reply || self.reply.is_none() || kind == "result" || stream == Some(json!("message_stop")) {
            return None;
        }
        let call = self.call.as_ref()?;
        Some(json!({"id": call["id"], "type": kind, "subtype": event["subtype"], "subagent": !event["parent_tool_use_id"].is_null(),
                    "stream": stream}))
    }

    /// a block of one of Claude's replies; a reply of Claude Code's own making
    /// is shown but never recorded
    fn on_reply(&mut self, event: &Value, lines: &mut Vec<Value>) {
        let message = &event["message"];
        let recorded = message["model"] != SYNTHETIC_MODEL;
        if recorded && self.reply.is_none() {
            self.reply = Some(Reply { id: message["id"].as_str().unwrap_or("").to_string(), ..Reply::default() });
        }
        for block in message["content"].as_array().into_iter().flatten() {
            match block["type"].as_str().unwrap_or("") {
                "text" => {
                    let text = block["text"].as_str().unwrap_or("");
                    if !text.trim().is_empty() {
                        lines.push(ui(Event::Answer { text: text.to_string() }));
                        self.answer.push(text.to_string());
                        if let Some(reply) = self.reply.as_mut().filter(|_| recorded) {
                            reply.text.push(text.to_string());
                        }
                    }
                }
                "thinking" | "redacted_thinking" => {
                    // Claude Code hands over whole thinking blocks: the text goes out as one delta, then the dot;
                    // a block with no text (redacted, or display omitted) sends only the dot. Never recorded.
                    let text = block["thinking"].as_str().unwrap_or("");
                    if !text.is_empty() {
                        lines.push(ui(Event::ThinkingDelta { text: text.to_string() }));
                    }
                    lines.push(ui(Event::ThinkingDot));
                }
                "tool_use" => {
                    lines.push(json!({"type": "tool_use", "id": block["id"], "name": block["name"]}));
                    self.called = true;
                    let name = block["name"].as_str().unwrap_or("");
                    let tool = name.strip_prefix(&format!("mcp__{SERVER}__")).unwrap_or(name).to_string();
                    let call_id = block["id"].as_str().unwrap_or("").to_string();
                    self.tools.insert(call_id.clone(), tool.clone());
                    if let Some(reply) = self.reply.as_mut().filter(|_| recorded) {
                        let arguments = block["input"].as_object().cloned().unwrap_or_default();
                        reply.calls.push(Body::ToolCall { call_id, tool, arguments });
                    }
                }
                _ => {}
            }
        }
    }

    /// a piece of the partial stream: a text block's text goes out as it comes
    /// (its `assistant` event follows, with the whole block, and that `answer`
    /// closes the run); thinking and tool input are left to their whole blocks
    fn on_stream(&mut self, event: &Value, lines: &mut Vec<Value>) {
        let event = &event["event"];
        match event["type"].as_str().unwrap_or("") {
            "content_block_start" => self.text_block = (event["content_block"]["type"] == "text").then(TextBlock::default),
            "content_block_delta" if event["delta"]["type"] == "text_delta" => {
                let Some(block) = self.text_block.as_mut() else { return };
                block.held.push_str(event["delta"]["text"].as_str().unwrap_or(""));
                block.live = block.live || !block.held.trim().is_empty();
                if block.live && !block.held.is_empty() {
                    lines.push(ui(Event::AnswerDelta { text: std::mem::take(&mut block.held) }));
                }
            }
            "message_start" => {
                self.call = Some(event["message"].clone());
                self.call_delta = Value::Null;
            }
            "message_delta" => self.call_delta = event["usage"].clone(),
            "message_stop" => {
                self.text_block = None;
                // the call is complete: one line for it, without waiting for the turn's end
                if let Some(start) = self.call.take() {
                    log_event(Level::Info, "claude-call", call_entry(&start, &self.call_delta, self.request));
                }
            }
            "content_block_stop" => self.text_block = None,
            _ => {}
        }
    }

    /// the tool results Claude got back, each as the model sees it
    fn on_tool_results(&mut self, event: &Value, lines: &mut Vec<Value>) {
        for block in event["message"]["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_result") {
            let call_id = block["tool_use_id"].as_str().unwrap_or("").to_string();
            let content = match &block["content"] {
                Value::String(text) => text.clone(),
                Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n"),
                _ => String::new(),
            };
            let tool = self.tools.remove(&call_id).unwrap_or_default();
            let ok = !block["is_error"].as_bool().unwrap_or(false);
            lines.push(entry(&Body::ToolResult { call_id, tool, ok, content, attachments: Vec::new(), show: None, direct: false }));
        }
    }

    /// a compaction's summary, once its boundary is in: Claude's own (the
    /// synthetic user message right after the boundary, its content a string
    /// after a `/compact`, text blocks after an automatic one), else the
    /// stand-in when Claude moves on without one. True when the event was the summary
    fn on_summary(&mut self, event: &Value, lines: &mut Vec<Value>) -> bool {
        let Some((pre_tokens, post_tokens)) = self.compacting else { return false };
        let summary = match event["type"].as_str().unwrap_or("") {
            "user" => {
                let flagged = event["isSynthetic"] == true || event["isCompactSummary"] == true;
                match message_text(&event["message"]["content"]) {
                    Some(text) if flagged || text.starts_with(SUMMARY_OPENING) => summary_of(&text),
                    _ => return false,
                }
            }
            "assistant" | "result" => NO_SUMMARY.to_string(),
            _ => return false,
        };
        self.compacting = None;
        let found = summary != NO_SUMMARY;
        log_event(Level::Info, "claude-compacted", json!({"summary-chars": summary.chars().count(), "found": found}));
        lines.push(record(Record::Compacted { summary, kept: 0, pre_tokens, post_tokens, usage: None }));
        found
    }

    /// one stream-json event from Claude: the lines it becomes
    fn on_claude(&mut self, event: &Value) -> Vec<Value> {
        let mut lines = Vec::new();
        let kind = event["type"].as_str().unwrap_or("");
        let subtype = event["subtype"].as_str().unwrap_or("");
        // a reply ends at its `message_stop`, or failing that at anything that is not more of it
        let more_of_reply = kind == "stream_event" && event["event"]["type"] != "message_stop"
            || kind == "assistant" && self.reply.as_ref().is_some_and(|r| event["message"]["id"].as_str().unwrap_or("") == r.id);
        let stops = kind == "stream_event" && event["event"]["type"] == "message_stop";
        if stops || kind == "result" {
            self.send_call_usage(&mut lines);
        } else if let Some(split) = self.reply_split(event, more_of_reply) {
            log_event(Level::Info, "claude-reply-split", split);
        }
        if !more_of_reply {
            lines.extend(self.end_reply());
        }
        if self.on_summary(event, &mut lines) {
            return lines;
        }
        match kind {
            "assistant" => {
                log_event(Level::Debug, "claude-message", json!({"role": "assistant", "bytes": event["message"]["content"].to_string().len()}));
                // a subagent's events (they carry the tool call that started it) are not the turn's model
                if let Some(model) = event["message"]["model"].as_str().filter(|_| event["parent_tool_use_id"].is_null()) {
                    self.last_model = json!(model);
                }
                let prompt = prompt_size(&event["message"]["usage"]);
                if prompt > 0 {
                    self.last_usage = event["message"]["usage"].clone();
                    // the context grows with each model call: the percent follows it, not just the turn's end
                    if self.request == Some(Request::Turn) && prompt != self.prompt_tokens {
                        self.prompt_tokens = prompt;
                        lines.push(self.status_line());
                    }
                }
                self.on_reply(event, &mut lines);
            }
            "user" => {
                log_event(Level::Debug, "claude-message", json!({"role": "user", "bytes": event["message"]["content"].to_string().len()}));
                self.on_tool_results(event, &mut lines);
            }
            // the partial stream: its text, as it comes (its `message_stop` also ends the reply, above)
            "stream_event" => self.on_stream(event, &mut lines),
            "system" => match subtype {
                "compact_boundary" => {
                    self.compacting_shown = false;
                    let meta = &event["compact_metadata"];
                    lines.push(notice(format!("[compacted: {} → {} tokens]", meta["pre_tokens"], meta["post_tokens"])));
                    if let Some(post) = meta["post_tokens"].as_i64() {
                        self.prompt_tokens = post;
                    }
                    self.compacting = Some((meta["pre_tokens"].as_i64(), meta["post_tokens"].as_i64()));
                }
                "init" => {
                    log_event(Level::Debug, "claude-init", init_entry(event));
                    lines.extend(tools_missing(event));
                }
                "status" if event["status"] == "compacting" => {
                    if !std::mem::replace(&mut self.compacting_shown, true) {
                        lines.push(notice("Compacting...".into()));
                    }
                }
                "status" if event["compact_result"] == "failed" => {
                    self.compacting_shown = false;
                    lines.push(error_notice(format!("[compaction failed: {}]", event["compact_error"].as_str().unwrap_or("unknown error"))));
                }
                "status" => {
                    if !event["compact_result"].is_null() {
                        self.compacting_shown = false;
                    }
                }
                // thinking text no longer streams; this ticks about once a second while Claude thinks
                "thinking_tokens" => lines.push(ui(Event::ThinkingDot)),
                _ => log_unhandled(event),
            },
            "control_response" => self.on_control_response(event, &mut lines),
            "rate_limit_event" => {
                let info = &event["rate_limit_info"];
                log_event(Level::Debug, "claude-rate-limit", info.clone());
                self.rate_limit = Some(info.clone());
                if let Some(mut limits) = UsageLimits::from_claude_rate_limit(event, epoch_now()) {
                    limits.account = Some(self.account.tag());
                    lines.push(ui(Event::UsageLimits(limits)));
                }
                if let Some(status) = info["status"].as_str().filter(|s| *s != "allowed") {
                    // rejected: the request failed; anything else is a warning of what's coming
                    let severity = if status == "rejected" { Severity::Error } else { Severity::Warning };
                    lines.push(notice_of(severity, format!("[rate limit: {} ({})]", info["status"].as_str().unwrap_or("?"),
                                              info["rateLimitType"].as_str().unwrap_or("?"))));
                }
            }
            "result" => {
                log_event(Level::Info, "claude-result", result_entry(event, &self.last_model));
                self.on_result(event, &mut lines);
            }
            _ => log_unhandled(event),
        }
        lines
    }

    /// Claude's answer to our question of where it compacts (other answers,
    /// such as the interrupt's, need nothing)
    fn on_control_response(&mut self, event: &Value, lines: &mut Vec<Value>) {
        if !event["response"]["request_id"].as_str().is_some_and(|id| id.starts_with(CONTEXT_REQUEST)) {
            return;
        }
        let threshold = event["response"]["response"]["autoCompactThreshold"].as_i64().filter(|t| *t > 0);
        log_event(Level::Debug, "claude-threshold", json!({"threshold": threshold, "window": compact_window(self.compact_at),
                                                  "fallback": i64::from(compact_window(self.compact_at)) - COMPACT_RESERVE,
                                                  "response": event["response"]["subtype"]}));
        if threshold.is_some() {
            self.threshold = threshold;
            lines.push(self.status_line());
        }
    }

    /// the request ended: its usage and the end the harness waits for (its
    /// entries went as the stream completed them)
    fn on_result(&mut self, event: &Value, lines: &mut Vec<Value>) {
        self.compacting_shown = false;
        // an expired login: held, not ended --- the turn goes again once it is refreshed
        if self.request == Some(Request::Turn) && !self.interrupting && !self.retried && !subtype_is_success(event)
            && login_expired(&failure(event)) {
            log_event(Level::Warning, "claude-login-expired", json!({"error": failure(event)}));
            self.retried = true;
            self.answer.clear();
            self.expired = Some(event.clone());
            return;
        }
        let rate_limit = self.rate_limit.take();
        // the context is the last call's prompt; the output is the whole turn's
        let last = std::mem::take(&mut self.last_usage);
        let n = |key: &str| last[key].as_i64();
        let prompt = prompt_size(&last);
        if prompt > 0 && self.request == Some(Request::Turn) {
            self.prompt_tokens = prompt;
        }
        // each call sent its own `usage` at its end (`send_call_usage`, or `end_reply` with no stream); a turn with no
        // call (it failed at once) shows what it spent in one from the result. The ids stay until `begin`, so a late
        // event of a finished call's message after this result can't send its usage again
        if self.usage_sent.is_empty() {
            lines.push(ui(Event::Usage { input: (prompt > 0).then_some(prompt), cache_read: n("cache_read_input_tokens"),
                                         cache_created: n("cache_creation_input_tokens"), cached: None,
                                         output: event["usage"]["output_tokens"].as_i64(), reasoning: None,
                                         latency_ms: event["duration_ms"].as_i64(), ttft_ms: None }));
        }
        let request = self.request.take();
        let interrupted = std::mem::take(&mut self.interrupting);
        let ok = subtype_is_success(event);
        let outcome = if ok { "answered" } else if interrupted { "interrupted" } else { "failed" };
        if outcome != "failed" {
            mark_started(&self.dir);
        }
        // a failed turn's text is Claude's error message: shown, never logged as an answer
        let answer = std::mem::take(&mut self.answer);
        if outcome != "failed" {
            if !answer.is_empty() {
                lines.push(ui(Event::ActivityEvent { text: format!("AI: {}", answer.join("\n\n")), narration: false, net: None }));
            } else if outcome == "answered" && request == Some(Request::Turn) {
                lines.push(empty_turn(self.called, event));
            }
        }
        match outcome {
            "interrupted" => {
                log_event(Level::Debug, "interrupt", json!({"where": "claude"}));
                lines.push(notice("[interrupted]".into()));
            }
            "failed" => {
                let error = failure(event);
                log_event(Level::Error, "api-error", json!({"error": error}));
                // Claude Code keeps our points in its history for the whole session: found at once, not read as an ordinary failure
                if let Some(fields) = points_refused(&error, self.points_marked) {
                    log_event(Level::Error, "cache-points-refused", fields);
                }
                lines.push(error_notice(format!("[claude: {error}]")));
                if login_needed(&error) {
                    lines.push(error_notice(format!("[claude: {}]", self.account.login_hint())));
                }
            }
            _ => {}
        }
        if request == Some(Request::Compact) {
            lines.push(self.status_line());
        } else {
            let limit = rate_limit.as_ref().filter(|_| outcome == "failed").and_then(|info| limit_of(info, event["result"].as_str().unwrap_or_default()));
            self.limited = limit.is_some();
            let mut end = json!({"type": "turn_end", "outcome": outcome, "status": self.status()});
            if let Some(limit) = limit {
                end["limit"] = serde_json::to_value(limit).unwrap_or(Value::Null);
            }
            lines.push(end);
        }
    }
}

/// the limit a `rejected` rate-limit event stands for, for the failed turn's
/// `turn_end`: the window, its reset and the extra usage all come from the
/// event's fields; `message` is the result's text as given, never parsed, and
/// left out when the result has none (an error's subtype is not the provider's words)
fn limit_of(info: &Value, message: &str) -> Option<tp::limits::Limit> {
    if info["status"] != "rejected" {
        return None;
    }
    Some(tp::limits::Limit {
        kind: tp::limits::LimitKind::Window,
        source: Some("claude-subscription".into()),
        window: info["rateLimitType"].as_str().map(String::from),
        resets_at: info["resetsAt"].as_i64(),
        topup: info["overageStatus"] == "rejected",
        message: Some(message.to_string()).filter(|m| !m.is_empty()),
        ..tp::limits::Limit::default()
    })
}

/// the most of the earlier conversation a fresh Claude is given, in characters:
/// about half the compaction threshold, at four characters a token
fn seed_budget(compact_at: i64) -> usize {
    usize::try_from(compact_at.saturating_mul(2)).unwrap_or(0).max(SEED_FLOOR)
}

const SEED_FLOOR: usize = 2_000;
/// a tool call's arguments or result, past this, are cut short in the seed
const SEED_CLIP: usize = 500;

fn clip(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((cut, _)) => format!("{}...", &text[..cut]),
        None => text.to_string(),
    }
}

/// the conversation (its context, built from `load`) as text for a Claude
/// that has never seen it, newest messages kept within `budget`; none when
/// nothing was ever answered (Claude gets the human's message again anyway)
fn history_seed(messages: &[Value], budget: usize) -> Option<String> {
    // the harness's `<instructions>` blocks are the agent's standing instructions, not talk:
    // the newest copy of each file comes first and is never cut by the budget; older copies drop
    let (blocks, plain) = split_instruction_blocks(messages, 0);
    history_text(&plain, budget).map(|text| {
        let standing = if blocks.is_empty() { String::new() } else {
            format!("[The newest copy of each instruction file sent in this conversation, as sent:]\n\n{}\n\n", blocks.join("\n\n"))
        };
        format!("{standing}[This conversation began before this Claude Code session, which has not seen it. The conversation so far:]\n\n\
                 {text}\n\n[End of the conversation so far. The new message follows.]")
    })
}

const BLOCK_OPEN: &str = "<instructions ";
const CONTEXT_OPEN: &str = "<turn-context>";

/// the value of `name="..."` in a block's opening tag
fn tag_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let at = tag.find(&format!(" {name}=\""))? + name.len() + 3;
    tag[at..].split_once('"').map(|(value, _)| value)
}

/// the run of `<instructions id=".." level=".." path="..">` blocks that opens `text` from byte `from` (blanks between them
/// allowed), each as (its key, the whole block, where it starts and ends); a block ends only at the close tag with its own
/// id, so a file's own `</instructions>` text can't end it
fn leading_blocks(text: &str, from: usize) -> Vec<FoundBlock> {
    let mut found = Vec::new();
    let mut pos = from;
    loop {
        let start = pos + (text[pos..].len() - text[pos..].trim_start().len());
        // a harness-started turn's context opens with its `[harness: ...]` line: it stays, and the run goes on after it
        if text[start..].starts_with("[harness:") && found.is_empty() {
            pos = text[start..].find('\n').map_or(text.len(), |i| start + i);
            continue;
        }
        // each block comes after its own bracketed note line (mitp v8.22.0); the note goes with the block
        let note_start = start;
        let start = if text[start..].starts_with("[instructions ") {
            let Some(nl) = text[start..].find('\n') else { break };
            let after = start + nl;
            after + (text[after..].len() - text[after..].trim_start().len())
        } else {
            start
        };
        if !text[start..].starts_with(BLOCK_OPEN) {
            break;
        }
        let Some(tag_end) = text[start..].find('>').map(|i| i + start + 1) else { break };
        let tag = &text[start..tag_end];
        let Some(id) = tag_attr(tag, "id") else { break };
        let close = format!("</instructions id=\"{id}\">");
        let Some(close_at) = text[tag_end..].find(&close).map(|i| i + tag_end) else { break };
        let end = close_at + close.len();
        // the key is (level, name): a file's `path`, or the fixed `name` of a piece with no file
        let name = tag_attr(tag, "path").or_else(|| tag_attr(tag, "name")).unwrap_or("");
        let level = tag_attr(tag, "level").unwrap_or("");
        // a removal block (`removed="true"`, no text) is the newest of its key: it drops the key, so it keeps no text
        let removed = tag_attr(tag, "removed") == Some("true");
        let kind = if removed {
            BlockKind::Removed
        } else if tag_attr(tag, "diff") == Some("true") {
            BlockKind::Diff { from: tag_attr(tag, "from").unwrap_or("").to_string(), to: tag_attr(tag, "to").unwrap_or("").to_string() }
        } else {
            BlockKind::Whole
        };
        // the file's text sits between the tag's line and the close tag's
        let body = text[tag_end..close_at].strip_prefix('\n').unwrap_or(&text[tag_end..close_at]);
        let body = body.strip_suffix('\n').unwrap_or(body).to_string();
        found.push(FoundBlock {
            key: format!("{level}\u{0}{name}"),
            id: id.to_string(),
            level: level.to_string(),
            name: name.to_string(),
            block: if removed { String::new() } else { text[note_start..end].to_string() },
            kind,
            body,
            range: note_start..end,
        });
        pos = end;
    }
    found
}

/// one instruction block found in a turn's context
struct FoundBlock {
    key: String,
    id: String,
    level: String,
    name: String,
    /// the block as sent, with its note line; empty for a removal
    block: String,
    kind: BlockKind,
    /// the text inside the block, still escaped
    body: String,
    range: std::ops::Range<usize>,
}

enum BlockKind {
    Whole,
    Removed,
    /// the change to the key's latest copy, with the hashes of both texts
    Diff { from: String, to: String },
}

/// a block's text as the file had it: mitp wrote `&lt;` for the `<` of a tag word a file could forge
fn unescape_block_text(text: &str) -> String {
    const WORDS: [&str; 8] = ["instructions", "/instructions", "macromail", "/macromail", "direct-output", "/direct-output", "turn-context", "/turn-context"];
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("&lt;") {
        out.push_str(&rest[..at]);
        let after = &rest[at + 4..];
        if WORDS.iter().any(|w| after.starts_with(w)) {
            out.push('<');
        } else {
            out.push_str("&lt;");
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// what the chain of blocks of one key comes to, as the messages are read in order
struct Slot {
    key: String,
    id: String,
    level: String,
    name: String,
    /// the last whole block, as sent (empty after a removal)
    base: String,
    /// the key's text when it was built from a whole block and diffs; none after a removal or when no whole block was seen
    text: Option<String>,
    /// a diff was applied to `base`: the block is written again from `text`
    changed: bool,
    /// diff blocks that could not be applied, kept in order after `base`
    later: Vec<String>,
    /// the key had a block in the messages from the starting index on
    touched: bool,
}

impl Slot {
    fn block(&self) -> String {
        let mut blocks = Vec::new();
        if self.changed {
            let file = Instructions { id: self.id.clone(), level: self.level.clone(), path: self.name.clone(), text: self.text.clone().unwrap_or_default(), ..Default::default() };
            blocks.push(context::instructions_blocks(&[file]));
        } else if !self.base.is_empty() {
            blocks.push(self.base.clone());
        }
        blocks.extend(self.later.iter().cloned());
        blocks.join("\n")
    }
}

/// the chain of one block into its key's slot: a whole block replaces the key, a removal drops it, a diff is applied
/// to the key's text; a diff that does not apply (its `from` is not the text's hash, or the key has no whole block)
/// is kept after the last whole block, in order, and a warning names the key
fn chain_block(slots: &mut Vec<Slot>, found: FoundBlock, touched: bool) {
    let at = match slots.iter().position(|s| s.key == found.key) {
        Some(at) => at,
        None => {
            slots.push(Slot { key: found.key.clone(), id: found.id.clone(), level: found.level.clone(), name: found.name.clone(), base: String::new(), text: None, changed: false, later: Vec::new(), touched: false });
            slots.len() - 1
        }
    };
    let slot = &mut slots[at];
    slot.touched |= touched;
    match found.kind {
        BlockKind::Removed => {
            slot.base.clear();
            slot.text = None;
            slot.changed = false;
            slot.later.clear();
        }
        BlockKind::Whole => {
            slot.base = found.block;
            slot.text = Some(unescape_block_text(&found.body));
            slot.id = found.id;
            slot.changed = false;
            slot.later.clear();
        }
        BlockKind::Diff { from, to } => {
            let applied = match (&slot.text, slot.later.is_empty()) {
                (Some(text), true) => microprotocol::instructions_diff::apply_diff(text, &unescape_block_text(&found.body), &from, &to),
                _ => None,
            };
            match applied {
                Some(new) => {
                    slot.text = Some(new);
                    slot.changed = true;
                    slot.id = found.id;
                }
                None => {
                    log_event(Level::Warning, "instructions-diff-unapplied", json!({"level": slot.level, "path": slot.name, "from": from, "to": to}));
                    slot.later.push(found.block);
                }
            }
        }
    }
}

/// the newest block of each file in the messages (in the order first seen), and the messages without any block;
/// a file's later changes (diff blocks) are applied to its text, so each file comes as one whole block. The messages
/// before index `from` are read for the chain but not given back, nor are the files they alone have
fn split_instruction_blocks(messages: &[Value], from: usize) -> (Vec<String>, Vec<Value>) {
    let mut slots: Vec<Slot> = Vec::new();
    let mut plain = Vec::with_capacity(messages.len());
    for (index, message) in messages.iter().enumerate() {
        let keep = index >= from;
        // only the run of blocks that opens each of the turn's `<turn-context>`s counts: a block in the human's own
        // text, or later in a context, is plain text
        let text = message_text(&message["content"]).filter(|t| t.contains(BLOCK_OPEN));
        let Some(text) = text.filter(|_| message["role"] == "user") else {
            if keep {
                plain.push(message.clone());
            }
            continue;
        };
        // a first message with cache groups has one `<turn-context>` per group, then the text, then the last one
        let found: Vec<FoundBlock> = text.match_indices(CONTEXT_OPEN).flat_map(|(at, _)| leading_blocks(&text, at + CONTEXT_OPEN.len())).collect();
        if found.is_empty() {
            if keep {
                plain.push(message.clone());
            }
            continue;
        }
        let mut rest = String::new();
        let mut at = 0;
        for block in found {
            rest.push_str(&text[at..block.range.start]);
            at = block.range.end;
            chain_block(&mut slots, block, keep);
        }
        rest.push_str(&text[at..]);
        let rest = strip_empty_contexts(&rest);
        if keep {
            let mut message = message.clone();
            message["content"] = json!(rest.split("\n\n\n").collect::<Vec<_>>().join("\n\n").trim_start_matches('\n'));
            plain.push(message);
        }
    }
    (slots.iter().filter(|s| s.touched).map(Slot::block).filter(|block| !block.is_empty()).collect(), plain)
}

/// `text` without the `<turn-context>` blocks that hold nothing (their instruction blocks were lifted out)
fn strip_empty_contexts(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(CONTEXT_OPEN) {
        let after = at + CONTEXT_OPEN.len();
        match rest[after..].find("</turn-context>") {
            Some(end) if rest[after..after + end].trim().is_empty() => {
                out.push_str(&rest[..at]);
                rest = &rest[after + end + "</turn-context>".len()..];
            }
            _ => {
                out.push_str(&rest[..after]);
                rest = &rest[after..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// the core the record's entries ran under: a `session` entry starts a
/// stretch under its core, and so does the `compaction` opening a segment
const CLAUDE_CORE: &str = "claude";

/// what a resumed Claude has not seen of the current segment: the entries
/// after the last one filed while the claude core ran (each `session` entry,
/// at a start and on a switch, names its core). When the segment holds none
/// (another core compacted), it is the whole segment, so the gap starts with
/// that compaction's summary. With the other providers it ran under, from
/// the gap's `session` entries
fn unseen(entries: &[Entry]) -> (&[Entry], Vec<String>) {
    let mut claude = false;
    let mut seen = 0;
    for (i, entry) in entries.iter().enumerate() {
        match entry.kind() {
            "session" => claude = entry.str_field("core") == CLAUDE_CORE,
            "compaction" => {
                claude = entry.str_field("core") == CLAUDE_CORE;
                if claude {
                    seen = i + 1;
                }
            }
            // never in context, so never what Claude missed
            "notice" | "approval" | "retract" => {}
            _ if claude => seen = i + 1,
            _ => {}
        }
    }
    let gap = &entries[seen..];
    let mut providers: Vec<String> = Vec::new();
    for entry in gap.iter().filter(|e| e.kind() == "session" && e.str_field("core") != CLAUDE_CORE) {
        let provider = entry.str_field("provider").to_string();
        if !provider.is_empty() && !providers.contains(&provider) {
            providers.push(provider);
        }
    }
    (gap, providers)
}

/// what a resumed Claude missed while another core ran the conversation, as
/// text ahead of the next submission (the seed's rules, for the gap alone),
/// with the number of entries it covers; none when nothing was missed
fn catch_up(entries: &[Entry], budget: usize) -> Option<(String, usize)> {
    let (gap, providers) = unseen(entries);
    // Claude is never the emergency provider, so its view is the normal one (miha already sends it applied;
    // this guards a raw record); the gap is what of that view is not older than the gap's first entry
    let view = context::normal_view(entries);
    let first = gap.iter().find_map(Entry::seq)?;
    let gap_view: Vec<Entry> = view.iter().filter(|e| e.seq().is_none_or(|seq| seq >= first)).cloned().collect();
    // the gap's instruction blocks are lifted as in the seed, outside the budget: the newest text of each file the gap
    // touched, built from the whole conversation's chain (a diff in the gap has its base before it)
    let not_system = |messages: Vec<Value>| messages.into_iter().filter(|m| m["role"] != "system").collect::<Vec<_>>();
    let (all, in_gap) = (not_system(context::build(&view).messages), not_system(context::build(&gap_view).messages));
    let (blocks, plain) = split_instruction_blocks(&all, all.len().saturating_sub(in_gap.len()));
    let text = history_text(&plain, budget)?;
    let standing = if blocks.is_empty() { String::new() } else {
        format!("[The newest copy of each instruction file sent while you were away, as sent:]\n\n{}\n\n", blocks.join("\n\n"))
    };
    let under = if providers.is_empty() { "another provider".to_string() } else { providers.join(", ") };
    Some((format!("{standing}[While this Claude Code session was away, the conversation went on under {under}, which you have not seen. \
                   What happened there:]\n\n{text}\n\n[End of what happened under {under}. The new message follows.]"),
          gap.len()))
}

/// messages as plain text, newest kept within `budget`, tool arguments and
/// results clipped; none when nothing in them was answered
fn history_text(messages: &[Value], budget: usize) -> Option<String> {
    let earlier = messages.iter().filter(|m| m["role"] != "system");
    if !messages.iter().any(|m| m["role"] == "assistant" || m["role"] == "tool") {
        return None;
    }
    let rendered: Vec<String> = earlier.map(|m| {
        // a user message with a turn context has two text blocks
        let content = &message_text(&m["content"]).unwrap_or_default();
        match m["role"].as_str().unwrap_or("") {
            "user" => format!("Human: {content}"),
            "tool" => format!("Tool result: {}", clip(content, SEED_CLIP)),
            _ => {
                let calls = m["tool_calls"].as_array().into_iter().flatten().map(|c| format!(
                    "AI called {}({})", c["function"]["name"].as_str().unwrap_or("?"),
                    clip(c["function"]["arguments"].as_str().unwrap_or(""), SEED_CLIP)));
                [format!("AI: {content}")].into_iter().filter(|_| !content.is_empty()).chain(calls).collect::<Vec<_>>().join("\n")
            }
        }
    }).collect();
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0;
    for text in rendered.iter().rev() {
        used += text.chars().count() + 2;
        if used > budget && !kept.is_empty() {
            break;
        }
        kept.push(text);
    }
    let left_out = if kept.len() < rendered.len() { "[... earlier messages left out ...]\n\n" } else { "" };
    kept.reverse();
    Some(format!("{left_out}{}", kept.join("\n\n")))
}

/// a successful turn with no text for the human: without a word it looks
/// like Claude paused, or gave up
fn empty_turn(tools: bool, event: &Value) -> Value {
    log_event(Level::Warning, "claude-empty-turn", json!({"tools": tools, "num_turns": event["num_turns"]}));
    let after = if tools { " after its tool calls" } else { "" };
    warning_notice(format!("[claude ended the turn{after} without a reply --- send a message to nudge it on]"))
}

/// an event this core doesn't translate: its kind goes in the log, so
/// a quiet stretch can be traced
fn log_unhandled(event: &Value) {
    log_event(Level::Debug, "claude-event", json!({"type": event["type"], "subtype": event["subtype"]}));
}

/// a model call's prompt, in tokens: fresh, read from the cache, and written to it
fn prompt_size(usage: &Value) -> i64 {
    ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"].iter().filter_map(|k| usage[k].as_i64()).sum()
}

/// one model call's `claude-call` log line: its id, model and token figures (the prompt's from `message_start`,
/// the final output count from `message_delta`), and the request it ran for; never any content
fn call_entry(start: &Value, delta: &Value, request: Option<Request>) -> Value {
    let usage = call_figures(start, delta);
    let output = &usage["output_tokens"];
    json!({"request": if request == Some(Request::Compact) { "compact" } else { "turn" },
           "id": start["id"], "model": start["model"],
           "input_tokens": usage["input_tokens"], "output_tokens": output,
           "cache_read_input_tokens": usage["cache_read_input_tokens"],
           "cache_creation_input_tokens": usage["cache_creation_input_tokens"]})
}

/// a call's four counts: each from `message_delta`'s usage when it has it, else from `message_start`'s
fn call_figures(start: &Value, delta: &Value) -> Value {
    let pick = |key: &str| if delta[key].is_null() { start["usage"][key].clone() } else { delta[key].clone() };
    json!({"input_tokens": pick("input_tokens"), "cache_read_input_tokens": pick("cache_read_input_tokens"),
           "cache_creation_input_tokens": pick("cache_creation_input_tokens"), "output_tokens": pick("output_tokens")})
}

/// one model call's `usage` event: its prompt size, cache reads and writes, and final output count
/// (`message_delta`'s when it came); numbers only. None when the call has no prompt figures. The
/// event carries nothing else, so a cause tag from miha is added where miha logs it (112327)
fn call_usage(start: &Value, delta: &Value) -> Option<Value> {
    let usage = &call_figures(start, delta);
    let prompt = prompt_size(usage);
    if prompt == 0 {
        return None;
    }
    let output = &usage["output_tokens"];
    Some(ui(Event::Usage { input: Some(prompt), cache_read: usage["cache_read_input_tokens"].as_i64(),
                           cache_created: usage["cache_creation_input_tokens"].as_i64(), cached: None,
                           output: output.as_i64(), reasoning: None, latency_ms: None, ttft_ms: None }))
}

/// the `claude-result` log line: the turn's totals and its model. `model` is the last `assistant`
/// event's model; failing that the one model `modelUsage` names; null when none is known. Claude's
/// `modelUsage` is the process's running total, not the turn's (per-turn figures are the
/// `claude-call` lines), so it is logged as `model_usage_total` and never names the model
fn result_entry(event: &Value, last_model: &Value) -> Value {
    let total = &event["modelUsage"];
    let model = match (last_model, total.as_object()) {
        (Value::Null, Some(models)) if models.len() == 1 => json!(models.keys().next()),
        _ => last_model.clone(),
    };
    json!({"subtype": event["subtype"], "is_error": event["is_error"], "num_turns": event["num_turns"],
           "duration_ms": event["duration_ms"], "usage": event["usage"], "model": model, "model_usage_total": total})
}

fn subtype_is_success(event: &Value) -> bool {
    event["subtype"] == "success" && !event["is_error"].as_bool().unwrap_or(false)
}

/// what a failed result says went wrong
fn failure(event: &Value) -> String {
    let errors = event["errors"].as_array().map(|e| e.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("; "));
    event["result"].as_str().filter(|r| !r.is_empty()).map(String::from)
        .or(errors.filter(|e| !e.is_empty())).unwrap_or_else(|| event["subtype"].as_str().unwrap_or("failed").to_string())
}

/// the spend figures, to the harness, when they are not what it last had from this core
fn send_spend(spend: &mut spend::Watch) {
    if let Some(figures) = spend.news() {
        send(&ui(Event::UsageSpend(figures)));
    }
    if let Some(limits) = spend.limits_news() {
        send(&ui(Event::UsageLimits(limits)));
    }
}

/// the spend watch follows the account record, in a turn or not (its fetch uses the account's own
/// token, not Claude): on a change it moves to the new account and fetches for it at once
fn follow_record(spend: &mut spend::Watch, tx: &mpsc::Sender<Input>) {
    if spend.follow(Acct::active_quiet()) || spend.forced() {
        poll_spend(spend, tx);
    }
}

/// send what the cache holds that is new (the windows too, with the spend: both come from the one
/// fetch), and start a fetch if one is due
fn poll_spend(spend: &mut spend::Watch, tx: &mpsc::Sender<Input>) {
    send_spend(spend);
    let tx = tx.clone();
    spend.start(move |result, ms| {
        let _ = tx.send(Input::Spend(result.map(|(outcome, cache)| spend::log_entry(&outcome, &cache, ms))));
    });
}

fn serve(args: &Args) -> Result<(), String> {
    let (tx, rx) = mpsc::channel();
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                if let Ok(command) = serde_json::from_str::<Value>(&line) {
                    if tx.send(Input::Command(command)).is_err() {
                        return;
                    }
                }
            }
            let _ = tx.send(Input::Eof);
        });
    }
    let mut live: Option<(Claude, Session)> = None;
    // the record so far, from `load`: it seeds a Claude that has not seen it
    let mut loaded: Vec<Entry> = Vec::new();
    let mut next_request = 0u64;
    let mut tried: Option<i64> = None;
    let mut spend = spend::Watch::new(microprotocol_util::locations::state_dir(), args.curl.clone(), args.login_file.clone(),
                                      Acct::active_quiet()); // before `configure`: a damaged record is reported at the first spawn
    let (mut last_input, mut last_record) = (std::time::Instant::now(), std::time::Instant::now());
    loop {
        // not before the first `configure`: that starts the spend watch
        if live.is_some() && last_record.elapsed() >= record_check() {
            last_record = std::time::Instant::now();
            follow_record(&mut spend, &tx);
        }
        let input = match rx.recv_timeout(record_check()) {
            Ok(input) => {
                last_input = std::time::Instant::now();
                input
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if last_input.elapsed() >= IDLE_CHECK {
                    last_input = std::time::Instant::now();
                    if let Some((claude, session)) = live.as_mut() {
                        refresh_ahead(args, claude, session, &tx, &mut tried)?;
                    }
                }
                continue;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let command = match input {
            Input::Command(command) => command,
            Input::Claude(generation, event) => {
                let Some((claude, session)) = live.as_mut() else { continue };
                if generation != claude.generation {
                    continue;
                }
                if let Some(fields) = claude.start.as_mut().and_then(|start| start.on_event(&event, &session.dir)) {
                    claude.start = None;
                    log_event(Level::Info, "start-cache", with_points(fields, session.points_marked, &session.point_chars));
                }
                session.on_claude(&event).iter().for_each(send);
                if event["type"] == "rate_limit_event" {
                    spend.note_rate_limit(&event["rate_limit_info"]);
                    poll_spend(&mut spend, &tx);
                }
                if let Some(expired) = session.expired.take() {
                    send(&notice("[claude: the login expired --- refreshing it outside the sandbox]".into()));
                    let account = claude.account.clone();
                    match refresh_login(args, &account) {
                        Ok(()) => {
                            log_event(Level::Debug, "claude-login-refreshed", json!({"account": account.name}));
                            claude.stop();
                            *claude = spawn_claude(args, &account, &session.system_prompt, session.compact_instructions.as_deref(), session.compact_at, &tx, generation + 1)?;
                            if !session.sent.as_ref().is_some_and(|message| claude.write(message)) {
                                return Err("claude stopped reading its input".into());
                            }
                        }
                        Err(e) => {
                            log_event(Level::Warning, "claude-login-refresh-failed", json!({"error": e}));
                            send(&error_notice(format!("[claude: the refresh failed: {e}]")));
                            let mut lines = Vec::new();
                            session.on_result(&expired, &mut lines);
                            lines.iter().for_each(send);
                        }
                    }
                }
                continue;
            }
            Input::ClaudeGone(generation) => {
                if live.as_ref().is_some_and(|(claude, _)| claude.generation != generation) {
                    continue;
                }
                let Some((mut claude, session)) = live.take() else { continue };
                if session.request.is_some() {
                    send(&error_notice("[claude exited mid-turn]".into()));
                    send(&json!({"type": "turn_end", "outcome": "failed", "status": session.status()}));
                }
                let status = claude.child.wait().map_err(|e| e.to_string())?;
                let tail = claude.stderr_tail();
                tracing::error!(pid = claude.child.id(), "claude exited unexpectedly: {status}; its last stderr lines:\n{tail}");
                return Err(format!("claude exited ({status})"));
            }
            Input::Spend(entry) => {
                if let Some(entry) = entry {
                    log_event(Level::Debug, "claude-usage-spend", entry);
                }
                send_spend(&mut spend);
                continue;
            }
            Input::Eof => break,
        };
        let kind = command["type"].as_str().unwrap_or("");
        if kind == "load" {
            match serde_json::from_value::<Load>(command.clone()) {
                Ok(load) => loaded = load.entries,
                Err(e) => { log_event(Level::Error, "load-unreadable", json!({"kind": format!("{:?}", e.classify()), "line": e.line(), "column": e.column()})); } // never the error's text: it quotes the value it rejected
            }
            continue;
        }
        if kind == "configure" {
            let config: CoreConfig = serde_json::from_value(command["config"].clone()).unwrap_or_default();
            match live.as_mut() {
                // the budget follows; a new system prompt, window or compaction text needs a new Claude, on the same session
                Some((claude, session)) => {
                    let new_instructions = compact_instructions_of(&config);
                    let respawn = needs_new_claude(session, &config);
                    session.compact_at = config.compact_at;
                    session.cache_points = cache_points_of(&config);
                    if respawn {
                        if session.request.is_none() {
                            log_event(Level::Debug, "claude-config-changed", json!({"fingerprint": fingerprint(&config.system_prompt),
                                                                          "auto-compact-window": compact_window(config.compact_at),
                                                                          "compact-instructions": new_instructions.as_deref().map(fingerprint)}));
                            claude.stop();
                            let account = claude.account.clone();
                            *claude = spawn_claude(args, &account, &config.system_prompt, new_instructions.as_deref(), config.compact_at, &tx,
                                                   claude.generation + 1)?;
                            session.system_prompt = config.system_prompt;
                            session.compact_instructions = new_instructions;
                            // the new Claude may compact elsewhere: ask it, and use the stand-in until it answers
                            session.threshold = None;
                            next_request += 1;
                            claude.write(&context_request(next_request));
                        } else {
                            // the harness configures between turns, so this is not expected: logged, not acted on
                            log_event(Level::Debug, "claude-config-ignored", json!({"reason": "a request is running"}));
                        }
                    }
                    send(&session.status_line());
                }
                None => {
                    let account = Acct::active();
                    let lost = replace_lost_session(&args.conversation, &account.dir, &args.cwd);
                    if let Some(old) = &lost {
                        log_event(Level::Warning, "claude-session-lost", json!({"session": old}));
                    }
                    let mut claude = spawn_claude(args, &account, &config.system_prompt,
                                                  compact_instructions_of(&config).as_deref(), config.compact_at, &tx, 0)?;
                    spend.set_account(account.clone());
                    next_request += 1;
                    claude.write(&context_request(next_request));
                    let mut session = Session::new(args.conversation.clone(), &config);
                    session.account = account; // keep equal to `claude.account`, from the spawn above
                    session.new_session = !claude.resumed;
                    let entries = std::mem::take(&mut loaded);
                    let messages = context::build(&context::normal_view(&entries)).messages;
                    if !claude.resumed {
                        session.seed = history_seed(&messages, seed_budget(config.compact_at));
                        if let Some(seed) = &session.seed {
                            log_event(Level::Debug, "claude-seeded", json!({"chars": seed.chars().count()}));
                        }
                    } else if let Some((text, count)) = catch_up(&entries, seed_budget(config.compact_at)) {
                        log_event(Level::Debug, "claude-caught-up", json!({"entries": count, "chars": text.chars().count()}));
                        session.seed = Some(text);
                    }
                    if lost.is_some() {
                        send(&lost_session_notice(session.seed.is_some()));
                    }
                    // it names this build's CORE_PROTOCOL: the agent refuses a core that speaks another
                    // and it claims the instructions feature: its turns carry a submit's every field (`submit_extras`)
                    send(&serde_json::to_value(Ready::new(messages.len(), session.status()).with_features(&[FEATURE_INSTRUCTIONS, FEATURE_COMPACT_ACCOUNT])).unwrap_or_default());
                    live = Some((claude, session));
                    poll_spend(&mut spend, &tx);
                }
            }
            continue;
        }
        let Some((claude, session)) = live.as_mut() else { continue };
        // a compact runs Claude's turn too, so it follows an account switch as a submit does
        // a resend runs it again, so it follows the switch too: that is how a held agent gets going on the new account
        // a compact that names its account (mitp 8.35.0) never reads `active`: it runs under that account or not at all
        let named = if kind == "compact" { command["account"].as_str().filter(|name| !name.is_empty()) } else { None };
        if let Some(name) = named.filter(|name| *name != claude.account.name) {
            log_event(Level::Info, "compact-account-refused", json!({"asked": name, "running": claude.account.name}));
            send(&error_notice(format!("[claude: not compacting: this core runs account {}, not {name}]", claude.account.name)));
            send(&session.status_line());
            continue;
        }
        if kind == "submit" || kind == "compact" || kind == "resend" {
            if named.is_none() {
                switch_if_needed(args, claude, session, &tx, &mut spend)?;
            }
            refresh_ahead(args, claude, session, &tx, &mut tried)?;
        }
        let sent = match kind {
            "submit" => {
                // the tool outputs the human saw (mitp 8.10.0), the macromail the nudge carried (8.21.0) and the
                // instruction files of the turn (8.22.0) ride inside the turn-context block
                let (direct, mail, files) = submit_extras(&command);
                let (message, lines) = session.submit_turn_with(command["text"].as_str().unwrap_or(""), command["context"].as_str(),
                                                              command["origin"].as_str(), &direct, &mail, &files);
                lines.iter().for_each(send);
                claude.write(&message)
            }
            "resend" if session.limited && session.sent.is_some() => {
                // the turn a limit cut goes again, as Claude got it, now under the active account
                let message = session.sent.clone().unwrap_or_default();
                session.begin(Request::Turn);
                send(&ui(Event::Title { activity: Activity::Working, step: None }));
                send(&ui(Event::BlankLine));
                claude.write(&message)
            }
            "resend" => {
                send(&warning_notice("[the claude core has nothing to resend --- type your message again]".into()));
                send(&json!({"type": "turn_end", "outcome": "failed", "status": session.status()}));
                true
            }
            "append" => {
                session.appended.push(command["text"].as_str().unwrap_or("").to_string());
                send(&session.status_line());
                true
            }
            "compact" => {
                session.begin(Request::Compact);
                claude.write(&json!({"type": "user", "message": {"role": "user", "content": "/compact"}}))
            }
            "interrupt" if session.request.is_some() => {
                session.interrupting = true;
                next_request += 1;
                claude.write(&json!({"type": "control_request", "request_id": format!("mica-{next_request}"),
                                     "request": {"subtype": "interrupt"}}))
            }
            _ => true, // a yield: Claude ends its own turn once the tool results are in
        };
        if !sent {
            return Err("claude stopped reading its input".into());
        }
    }
    // EOF: closing Claude's input ends it
    if let Some((mut claude, _)) = live.take() {
        claude.stdin.take();
        match claude.child.wait() {
            Ok(status) => claude.log_ended(status),
            Err(e) => tracing::warn!(pid = claude.child.id(), "claude's end not seen: {e}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(extra: &[&str]) -> Args {
        let mut argv: Vec<String> = ["--conversation", "/c", "--socket", "/r/s.sock", "--relay", "/bin/relay", "--cwd", "/w", "--effort", "medium"]
            .iter().map(|s| s.to_string()).collect();
        argv.extend(extra.iter().map(|s| s.to_string()));
        parse_args(&argv).unwrap()
    }

    fn session(dir: &Path) -> Session {
        Session::new(dir.to_path_buf(), &CoreConfig { provider: None, system_prompt: "S".into(), compact_at: 1000, keep_recent: 10, agent: None, ..Default::default() })
    }

    impl Session {
        /// a submission with no turn context
        fn submit(&mut self, text: &str) -> (Value, Vec<Value>) {
            self.submit_turn(text, None, None)
        }

        /// a submission with no direct output
        fn submit_turn(&mut self, text: &str, context: Option<&str>, origin: Option<&str>) -> (Value, Vec<Value>) {
            self.submit_turn_with(text, context, origin, &[], &[], &[])
        }
    }

    #[test]
    fn a_submit_s_lists_are_read_by_mitp_s_own_names_and_a_bad_one_is_none() {
        use microprotocol::core_wire::Submit;
        let mail = vec![Mail { id: "m1".into(), text: "MAIL TEXT".into() }];
        let files = vec![Instructions { id: "f1".into(), level: "user".into(), path: "AGENTS.md".into(), text: "RULES TEXT".into(), ..Default::default() }];
        let mut submit = Submit::new("hi", "[now: 1]").with_mail(mail.clone()).with_instructions(files.clone());
        submit.direct_output = vec![DirectOutput { call: "c1".into(), tool: "run-shell".into(), id: "ab12cd34".into(), text: "OUT".into() }];
        let (direct, got_mail, got_files) = submit_extras(&serde_json::to_value(&submit).unwrap());
        assert_eq!((direct.len(), got_mail, got_files), (1, mail, files));
        // absent: none; unreadable: none (and a warning in the log)
        let (direct, got_mail, got_files) = submit_extras(&json!({"text": "hi", "instructions": "oops", "mail": [{"id": 1}]}));
        assert!(direct.is_empty() && got_mail.is_empty() && got_files.is_empty());
    }

    #[test]
    fn a_submit_s_mail_and_instruction_files_reach_the_model() {
        {
            let dir = tempfile::tempdir().unwrap();
            let mut session = session(dir.path());
            let mail = [Mail { id: "m1".into(), text: "MAIL TEXT".into() }];
            let files = [Instructions { id: "user-agents".into(), level: "user".into(), path: "AGENTS.md".into(), text: "RULES TEXT".into(), ..Default::default() }];
            let (message, _) = session.submit_turn_with("hello", Some("[now: 1]"), None, &[], &mail, &files);
            let sent = message.to_string();
            assert!(sent.contains("MAIL TEXT") && sent.contains("RULES TEXT") && sent.contains("<instructions id=\\\"user-agents\\\""), "{sent}");
            // a harness-started turn keeps them as well, with the seed ahead of it
            session.seed = Some("SEED".into());
            let (message, _) = session.submit_turn_with("check mail", Some("[now: 1]"), Some("mail"), &[], &mail, &files);
            let sent = message.to_string();
            assert!(sent.contains("SEED") && sent.contains("MAIL TEXT") && sent.contains("RULES TEXT"), "{sent}");
        }
    }

    /// pieces `g1` and `g2` each ending a cache group, then `tail` after the last point
    fn grouped() -> Vec<Instructions> {
        [("g1", true), ("g2", true), ("tail", false)].into_iter()
            .map(|(id, point)| Instructions { id: id.into(), level: "user".into(), path: format!("{id}.md"), text: format!("TEXT OF {id}"),
                                              cache_point: point, ..Default::default() })
            .collect()
    }

    #[test]
    fn a_new_sessions_first_message_has_its_group_blocks_marked_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        session.new_session = true;
        let (message, _) = session.submit_turn_with("hello", Some("[now: 1]"), None, &[], &[], &grouped());
        let blocks = message["message"]["content"].as_array().unwrap();
        // the default is 1 point: the first group block only, with the 1-hour lifetime
        assert_eq!(blocks[0]["cache_control"], json!({"type": "ephemeral", "ttl": "1h"}));
        assert!(blocks[1].get("cache_control").is_none() && blocks.iter().skip(2).all(|b| b.get("cache_control").is_none()), "{blocks:?}");
        assert!(blocks[0]["text"].as_str().unwrap().contains("TEXT OF g1") && blocks[1]["text"].as_str().unwrap().contains("TEXT OF g2"));
        assert_eq!((session.points_marked, session.point_chars.clone()), (1, vec![blocks[0]["text"].as_str().unwrap().chars().count()]));
        // a later message with pieces (a diff, the set after a compaction) takes no more of the 4 points
        let (later, _) = session.submit_turn_with("again", Some("[now: 2]"), None, &[], &[], &grouped());
        assert!(!later.to_string().contains("cache_control"), "{later}");
    }

    #[test]
    fn the_cache_points_setting_and_a_resume_decide_what_is_marked() {
        let marked = |points: Option<u8>, new_session: bool| {
            let dir = tempfile::tempdir().unwrap();
            let mut session = Session::new(dir.path().to_path_buf(), &CoreConfig { cache_points: points, ..Default::default() });
            session.new_session = new_session;
            let (message, _) = session.submit_turn_with("hello", Some("[now: 1]"), None, &[], &[], &grouped());
            message["message"]["content"].to_string().matches("cache_control").count()
        };
        assert_eq!([marked(None, true), marked(Some(0), true), marked(Some(1), true), marked(Some(2), true)], [1, 0, 1, 2]);
        assert_eq!(marked(Some(2), false), 0, "a resume: Claude Code holds its history");
    }

    #[test]
    fn a_seed_and_the_transcripts_go_after_the_group_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = session(dir.path());
        session.new_session = true;
        session.seed = Some("SEED".into());
        let (message, _) = session.submit_turn_with("hello", Some("[now: 1]"), None, &[], &[], &grouped());
        let blocks = message["message"]["content"].as_array().unwrap();
        assert!(blocks[0]["text"].as_str().unwrap().contains("TEXT OF g1") && blocks[1]["text"].as_str().unwrap().contains("TEXT OF g2"));
        assert!(blocks[2]["text"].as_str().unwrap().contains("SEED") && blocks[2]["text"].as_str().unwrap().contains("hello"), "{blocks:?}");
        // a harness-started turn: the seed is its own block, still after the groups
        session.seed = Some("SEED".into());
        let (message, _) = session.submit_turn_with("check mail", Some("[now: 1]"), Some("mail"), &[], &[], &grouped());
        let blocks = message["message"]["content"].as_array().unwrap();
        assert!(blocks[1]["text"].as_str().unwrap().contains("TEXT OF g2"));
        assert!(blocks[2]["text"].as_str().unwrap().contains("SEED") && !blocks[2]["text"].as_str().unwrap().contains("TEXT OF"), "{blocks:?}");
        assert!(blocks[3]["text"].as_str().unwrap().contains("check mail"), "{blocks:?}");
    }

    #[test]
    fn a_seed_from_a_grouped_first_message_has_every_piece_whole() {
        let content = context::user_content_full("hello", Some("[now: 1]"), None, &[], &[], &grouped());
        let messages = [json!({"role": "user", "content": content}), json!({"role": "assistant", "content": "hi there"})];
        let (blocks, plain) = split_instruction_blocks(&messages, 0);
        assert_eq!(blocks.len(), 3, "{blocks:?}");
        for id in ["g1", "g2", "tail"] {
            assert!(blocks.iter().any(|b| b.contains(&format!("TEXT OF {id}"))), "{id} missing: {blocks:?}");
        }
        // the human's words stay, and no empty `<turn-context>` of a group is left behind
        let user = plain[0]["content"].as_str().unwrap();
        assert!(user.contains("hello") && user.contains("[now: 1]") && !user.contains("TEXT OF"), "{user}");
        assert!(!user.contains("<turn-context>\n</turn-context>"), "{user}");
        let seed = history_seed(&messages, 10_000).unwrap();
        assert!(seed.contains("TEXT OF g1") && seed.contains("TEXT OF g2"), "{seed}");
    }

    #[test]
    fn a_refusal_naming_cache_control_is_its_own_event() {
        // the error text of a real request with 2 of our points (docs/cache-points-test/2026-12-17-points-2.json)
        let refused = points_refused("API Error: 400 A maximum of 4 blocks with cache_control may be provided. Found 5.", 2).unwrap();
        assert_eq!(refused["points_marked"], 2);
        assert!(refused["error"].as_str().unwrap().contains("Found 5"));
        assert_eq!(points_refused("API Error: 529 overloaded", 1), None);
    }

    #[test]
    fn start_cache_carries_the_points_marked() {
        let line = with_points(json!({"cache_read": 5}), 1, &[1234]);
        assert_eq!((line["cache_read"].clone(), line["points_marked"].clone(), line["point_chars"].clone()), (json!(5), json!(1), json!([1234])));
        let none = with_points(json!({}), 0, &[]);
        assert_eq!((none["points_marked"].clone(), none["point_chars"].clone()), (json!(0), json!([])));
    }

    fn uis(lines: &[Value]) -> Vec<Value> {
        lines.iter().filter(|l| l["type"] == "ui").map(|l| l["event"].clone()).collect()
    }

    /// the context percents of the status lines among `lines`
    fn statuses(lines: &[Value]) -> Vec<i64> {
        lines.iter().filter(|l| l["type"] == "status").filter_map(|l| l["status"]["percent"].as_i64()).collect()
    }

    #[test]
    fn the_percent_is_of_where_claude_compacts() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.compact_at = 120_000;
        s.prompt_tokens = 87_000;
        // not yet reported: the window less the reserve Claude keeps
        assert_eq!((s.compacts_at(), s.status().percent), (87_000, 100));
        // below Claude Code's 100K floor the window is the floor, so the reserve comes off that
        s.compact_at = 50_000;
        assert_eq!(s.compacts_at(), 67_000);
        // reported: that is the point
        let answer = json!({"type": "control_response", "response": {"subtype": "success", "request_id": "mica-ctx-1",
                                                                 "response": {"autoCompactThreshold": 174_000}}});
        assert_eq!(statuses(&s.on_claude(&answer)), [50]);
        assert_eq!(s.compacts_at(), 174_000);
        // another answer (the interrupt's), or one without a threshold, changes nothing
        let other = json!({"type": "control_response", "response": {"subtype": "success", "request_id": "mica-3", "response": {}}});
        assert!(s.on_claude(&other).is_empty());
        let none = json!({"type": "control_response", "response": {"subtype": "error", "request_id": "mica-ctx-2", "error": "no"}});
        assert!(s.on_claude(&none).is_empty());
        assert_eq!(s.compacts_at(), 174_000);
        let request = context_request(7);
        assert_eq!((request["request_id"].as_str(), request["request"]["subtype"].as_str(), request["request"]["detail"].as_str()),
                   (Some("mica-ctx-7"), Some("get_context_usage"), Some("summary")));
    }

    /// the entries reported, each without its timestamp
    fn entries(lines: &[Value]) -> Vec<Value> {
        lines.iter().filter(|l| l["type"] == "entry").map(|l| {
            let mut entry = l["entry"].clone();
            assert!(entry["at"].is_string(), "{entry}");
            entry.as_object_mut().unwrap().remove("at");
            entry
        }).collect()
    }

    #[test]
    fn the_login_is_refreshed_before_claude_would() {
        let now = 1_000_000_000_000;
        let min = 60_000;
        // inside Claude's five minutes, idle, not tried: due
        assert!(refresh_due(Some(now + 4 * min), now, None, false));
        // plenty left, or no expiry readable: not due
        assert!(!refresh_due(Some(now + 6 * min), now, None, false));
        assert!(!refresh_due(None, now, None, false));
        // never mid-turn
        assert!(!refresh_due(Some(now + 4 * min), now, None, true));
        // once per login: tried (refreshed or failed) means not again, until the expiry changes
        assert!(!refresh_due(Some(now + 4 * min), now, Some(now + 4 * min), false));
        assert!(refresh_due(Some(now + 4 * min), now, Some(now - min), false));
        // the expiry alone is taken from the stored login
        assert_eq!(expiry_of(r#"{"claudeAiOauth": {"accessToken": "x", "expiresAt": 1234}}"#), Some(1234));
        assert_eq!(expiry_of("not json"), None);
        assert_eq!(expiry_of("{}"), None);
    }

    #[test]
    fn a_trimmed_text_is_cut_on_a_character_boundary() {
        assert_eq!(trimmed("abc", 10), "abc");
        assert_eq!(trimmed("abcd", 2), "ab");
        assert_eq!(trimmed("aéb", 2), "a"); // é is two bytes, from 1 to 3
        assert_eq!(trimmed("aéb", 3), "aé");
    }

    #[test]
    fn arguments() {
        assert!(parse_args(&[]).unwrap_err().contains("--conversation is required"));
        assert!(parse_args(&["--bogus".to_string()]).unwrap_err().contains("unknown argument --bogus"));
        let given = args(&[]);
        assert_eq!((given.effort.as_str(), given.max_output_tokens), ("medium", 32_000));
        let none: Vec<String> = ["--conversation", "/c", "--socket", "/s", "--relay", "/r", "--cwd", "/w"].iter().map(|s| s.to_string()).collect();
        assert_eq!(parse_args(&none).unwrap_err(), "--effort is required");
        let a = args(&["--proxy-port", "8080", "--model", "haiku", "--effort", "xhigh", "--max-output-tokens", "8000",
                       "--session-log", "/l.yaml"]);
        assert!(a.proxy_port == Some(8080) && a.model.as_deref() == Some("haiku") && a.effort == "xhigh");
        assert_eq!(a.max_output_tokens, 8000);
        let tokens: Vec<String> = ["--max-output-tokens", "lots"].iter().map(|s| s.to_string()).collect();
        assert_eq!(parse_args(&tokens).unwrap_err(), "--max-output-tokens must be a whole number of tokens");
        let mut bad: Vec<String> = ["--effort", "ultra"].iter().map(|s| s.to_string()).collect();
        assert_eq!(parse_args(&bad).unwrap_err(), "--effort must be one of low, medium, high, xhigh, max, not ultra");
        bad.truncate(1);
        assert_eq!(parse_args(&bad).unwrap_err(), "--effort needs a value");
    }

    #[test]
    fn the_model_is_told_to_ignore_claude_code_s_directory() {
        assert_eq!(with_cwd_note(""), CWD_NOTE);
        assert_eq!(with_cwd_note("P"), format!("P\n\n{CWD_NOTE}"));
        assert_eq!(CWD_NOTE, "# Working directory\n\nClaude Code's `# Environment` and `# Environment update` blocks name this \
                              core's private directory, never the conversation's: ignore the directories they give. The \
                              conversation's working directory is the `[cwd: …]` line ending each human message; paths \
                              and `cd` are relative to that.");
    }

    #[test]
    fn claude_is_locked_down() {
        let argv = claude_argv(&args(&[]), "/c/claude", "/r/mcp.json", "THE PROMPT", None, "S", false);
        assert!(!argv.contains(&"--settings".to_string()), "no text, no hook");
        let joined = argv.join(" ");
        for wanted in ["-p --input-format stream-json --output-format stream-json", "--tools ToolSearch --setting-sources  --strict-mcp-config",
                       "--mcp-config /r/mcp.json --allowedTools mcp__mica,ToolSearch --system-prompt",
                       &format!("--system-prompt THE PROMPT\n\n{CWD_NOTE} --system-prompt-snapshot off"),
                       "--session-id S"] {
            assert!(joined.contains(wanted), "{wanted} not in {joined}");
        }
        let resumed = claude_argv(&args(&[]), "/c/claude", "/m", "P", None, "S", true);
        assert!(resumed.ends_with(&["--resume".to_string(), "S".to_string()]));
        assert!(resumed.join(" ").contains(&format!("--system-prompt P\n\n{CWD_NOTE} --system-prompt-snapshot off")),
                "a resume takes the prompt it is given");
        assert!(joined.contains("--effort medium --session-id S"), "the pinned default: {joined}");
        let effortful = claude_argv(&args(&["--model", "opus", "--effort", "max"]), "/c/claude", "/m", "P", None, "S", false);
        assert!(effortful.join(" ").contains("--model opus --effort max --session-id S"));
    }

    #[test]
    fn compact_text_becomes_a_pre_compact_hook() {
        let text = "Keep \"quotes\", $HOME and 100% of the file list.";
        let argv = claude_argv(&args(&[]), "/c/claude", "/m", "P", Some(text), "S", false);
        let at = argv.iter().position(|a| a == "--settings").expect("--settings with a text");
        let settings: Value = serde_json::from_str(&argv[at + 1]).unwrap();
        let hook = &settings["hooks"]["PreCompact"][0]["hooks"][0];
        assert_eq!(hook["command"], "/usr/bin/printf");
        assert_eq!(hook["args"], json!(["%s", text]), "one argument, exactly as written");
        assert!(settings["hooks"]["PreCompact"][0].get("matcher").is_none(), "manual and auto both");
        assert!(compact_hook_settings("").is_none());
    }

    #[test]
    fn claude_env_is_scrubbed() {
        for name in ["CLAUDECODE", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CONFIG_DIR", "CLAUDE_CODE_ENTRYPOINT", "ANTHROPIC_BASE_URL",
                     "CLAUDE_CODE_EFFORT_LEVEL", "CLAUDE_CODE_MAX_OUTPUT_TOKENS", "MAX_THINKING_TOKENS",
                     "CLAUDE_AUTO_BACKGROUND_TASKS", "CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS"] {
            assert!(inherited_claude_var(name), "{name}");
        }
        for name in ["HOME", "PATH", "MICA_TOOLBOX_TOKEN", "DISABLE_AUTOUPDATER"] {
            assert!(!inherited_claude_var(name), "{name}");
        }
    }

    #[test]
    fn the_session_log_records_what_claude_runs_with() {
        assert_eq!(session_entry(&args(&[]), "S", false, "", 150_000), json!({"session": "S", "resumed": false,
            "model": "(Claude Code's default)", "effort": "medium", "max-output-tokens": 32000, "auto-compact-window": 150_000,
            "system-prompt": {"chars": 0, "fingerprint": "cbf29ce484222325"}}));
        assert_eq!(session_entry(&args(&[]), "S", false, "é", 150_000)["system-prompt"]["chars"], 1);
        assert_ne!(fingerprint("prompt one"), fingerprint("prompt two"));
        assert_eq!(fingerprint("a"), "af63dc4c8601ec8c"); // FNV-1a's published value
        let given = session_entry(&args(&["--model", "opus", "--effort", "max", "--max-output-tokens", "64000"]), "S", true, "P", 150_000);
        assert_eq!((&given["model"], &given["effort"], &given["max-output-tokens"]), (&json!("opus"), &json!("max"), &json!(64000)));
        let init = json!({"type": "system", "subtype": "init", "model": "claude-opus-5-5", "tools": ["mcp__mica__a", "b"],
                          "slash_commands": ["c"], "uuid": "u", "claude_code_version": "2.1.308",
                          "mcp_servers": [{"name": "mica", "status": "connected", "serverInfo": {"name": "x"}}],
                          "capabilities": {"a": 1}, "terminal_slash_commands": ["d"], "memory_paths": {"e": "f"}});
        assert_eq!(init_entry(&init), json!({"model": "claude-opus-5-5", "claude_code_version": "2.1.308",
                                             "mcp_servers": [{"name": "mica", "status": "connected"}],
                                             "tools": {"mica": 1, "others": 1}}));
        assert_eq!(init_entry(&json!({})), json!({"mcp_servers": [], "tools": {"mica": 0, "others": 0}}));
        assert!(session(tempfile::tempdir().unwrap().path()).on_claude(&init).is_empty()); // logged, nothing shown
    }

    #[test]
    fn a_start_logs_its_first_calls_cache_and_hashes_against_the_last_start() {
        let dir = tempfile::tempdir().unwrap();
        let init = |tools: &[&str]| json!({"type": "system", "subtype": "init", "tools": tools});
        let call = json!({"type": "assistant", "message": {"model": "claude-opus-5-5", "content": [], "usage": {
            "input_tokens": 3, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 50,
            "cache_creation": {"ephemeral_5m_input_tokens": 20, "ephemeral_1h_input_tokens": 30}}}});
        // nothing before the first call's usage
        let mut first = StartCache::new("default", Some("opus"), "PROMPT");
        assert!(first.on_event(&init(&["b", "a"]), dir.path()).is_none());
        assert!(first.on_event(&json!({"type": "assistant", "message": {"content": []}}), dir.path()).is_none());
        let line = first.on_event(&call, dir.path()).unwrap();
        assert_eq!((line["cache_read"].as_i64(), line["cache_created"].as_i64(), line["cache_5m"].as_i64(), line["cache_1h"].as_i64()),
                   (Some(100), Some(50), Some(20), Some(30)));
        assert_eq!((line["first"].as_bool(), line["account"].as_str(), line["model"].as_str()), (Some(true), Some("default"), Some("claude-opus-5-5")));
        assert!(line["same_prompt"].is_null());
        // no prompt text anywhere in the line, only hashes
        assert!(!line.to_string().contains("PROMPT"));
        // no init: the tool list is unknown, never "same"
        let mut blind = StartCache::new("work", Some("opus"), "PROMPT");
        let other = tempfile::tempdir().unwrap();
        blind.on_event(&call, other.path());
        let line = StartCache::new("work", Some("opus"), "PROMPT").on_event(&call, other.path()).unwrap();
        assert!(line["tools"].is_null() && line["same_tools"].is_null() && line["same_prompt"].as_bool() == Some(true));
        // the next start: same prompt and tools (in another order), another account
        let mut again = StartCache::new("work", Some("opus"), "PROMPT");
        again.on_event(&init(&["a", "b"]), dir.path());
        let line = again.on_event(&call, dir.path()).unwrap();
        assert_eq!((line["first"].as_bool(), line["same_prompt"].as_bool(), line["same_tools"].as_bool(), line["same_account"].as_bool(),
                    line["same_model"].as_bool()), (Some(false), Some(true), Some(true), Some(false), Some(true)));
        // a changed prompt and tool list
        let mut changed = StartCache::new("work", Some("opus"), "PROMPT 2");
        changed.on_event(&init(&["a"]), dir.path());
        let line = changed.on_event(&call, dir.path()).unwrap();
        assert_eq!((line["same_prompt"].as_bool(), line["same_tools"].as_bool(), line["same_account"].as_bool()),
                   (Some(false), Some(false), Some(true)));
    }

    #[test]
    fn a_turn_without_our_tools_is_announced() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        let mut said = |servers: Value, tools: Value| {
            let init = json!({"type": "system", "subtype": "init", "mcp_servers": servers, "tools": tools});
            uis(&s.on_claude(&init)).iter().map(|e| e["text"].as_str().unwrap().to_string()).collect::<Vec<_>>()
        };
        let notice = |why: &str| vec![format!("[claude: {why} --- this turn has no tools; restart the session if it writes tool calls as text]")];
        assert_eq!(said(json!([{"name": "mica", "status": "pending"}]), json!([])), notice("the mica tools are pending"));
        assert_eq!(said(json!([{"name": "mica", "status": "failed"}]), json!([])), notice("the mica tools are failed"));
        assert_eq!(said(json!([]), json!([])), notice("the mica tools are missing"));
        assert_eq!(said(json!([{"name": "mica", "status": "connected"}]), json!(["Other"])),
                   notice("the mica tools connected but listed none"));
        assert!(said(json!([{"name": "mica", "status": "connected"}]), json!(["mcp__mica__run-shell"])).is_empty());
    }

    #[test]
    fn claude_gets_the_output_cap() {
        let cap = |a: &Args| {
            let mut cmd = Command::new("claude");
            scrub_env(&mut cmd);
            set_output_cap(&mut cmd, a);
            set_tool_wait(&mut cmd);
            set_temp_dir(&mut cmd);
            set_compact_window(&mut cmd, 150_000);
            set_cache_ttl(&mut cmd);
            let env = |name: &str| cmd.get_envs().find(|(k, _)| *k == name).and_then(|(_, v)| v).map(|v| v.to_string_lossy().into_owned());
            assert_eq!((env("MCP_CONNECTION_NONBLOCKING").as_deref(), env("MCP_CONNECT_TIMEOUT_MS").as_deref()), (Some("0"), Some("30000")));
            assert_eq!(env("ENABLE_PROMPT_CACHING_1H").as_deref(), Some("1"));
            assert_eq!(env("CLAUDE_CODE_AUTO_COMPACT_WINDOW").as_deref(), Some("150000"));
            assert_eq!(env("CLAUDE_CODE_TMPDIR").map(PathBuf::from), Some(std::env::temp_dir()));
            (env("CLAUDE_CODE_MAX_OUTPUT_TOKENS"), env("MAX_THINKING_TOKENS"))
        };
        assert_eq!(cap(&args(&[])), (Some("32000".into()), None));
        assert_eq!(cap(&args(&["--max-output-tokens", "64000"])).0.as_deref(), Some("64000"));
    }

    #[test]
    fn status_carries_the_threshold_and_the_overhead() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path()); // compact_at 1000
        let st = s.status();
        assert_eq!((st.percent, st.compacts_at, st.overhead_tokens), (0, Some(s.compacts_at()), Some(CLAUDE_OVERHEAD_TOKENS)));
        s.threshold = Some(87_000);
        assert_eq!(s.status().compacts_at, Some(87_000));
        s.compact_at = 0; // no threshold: no denominator, as no percent
        assert_eq!(s.status().compacts_at, None);
    }

    #[test]
    fn claude_compacts_at_the_harness_s_threshold() {
        assert_eq!(compact_window(150_000), 150_000);
        assert_eq!(compact_window(80_000), 100_000); // Claude Code's floor
        assert_eq!(compact_window(5_000_000), 1_000_000); // and its ceiling
        assert_eq!(compact_window(-1), 100_000);
    }

    #[test]
    fn the_session_file_names_one_session() {
        let dir = tempfile::tempdir().unwrap();
        let (id, started) = session_of(dir.path());
        assert!(!started);
        assert_eq!(session_of(dir.path()), (id.clone(), false)); // stable
        mark_started(dir.path());
        assert_eq!(session_of(dir.path()), (id.clone(), true));
        let file: Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join(SESSION_FILE)).unwrap()).unwrap();
        assert_eq!(file, json!({"format": SESSION_FORMAT, "version": SESSION_VERSION, "id": id, "started": true}));
        // and the session file is all this core writes there
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, [SESSION_FILE]);
    }

    #[test]
    fn a_directory_that_is_gone_is_not_made_again() {
        // an agent renamed or deleted under a running core: the core must not leave a ghost agent
        let root = tempfile::tempdir().unwrap();
        let gone = root.path().join("renamed-away");
        let (id, started) = session_of(&gone);
        assert!(!id.is_empty() && !started);
        assert!(!gone.exists(), "session_of made the directory again");
        mark_started(&gone);
        replace_lost_session(&gone, root.path(), "/nowhere");
        assert!(!gone.exists(), "mark_started made the directory again");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_session_file_in_another_format_is_listed_and_never_replaced() {
        let convos = tempfile::tempdir().unwrap();
        let odd: [(&str, &str); 5] = [
            ("not-json", "garbage"),
            ("no-format", r#"{"id": "odd", "started": true}"#),
            ("old-version", r#"{"format": "mica-claude-session", "version": 2, "id": "odd", "started": true}"#),
            ("no-id", r#"{"format": "mica-claude-session", "version": 1, "started": true}"#),
            ("current", r#"{"format": "mica-claude-session", "version": 1, "id": "ok", "started": false}"#),
        ];
        for (name, text) in odd {
            let dir = convos.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join(SESSION_FILE), text).unwrap();
        }
        std::fs::create_dir(convos.path().join("empty")).unwrap(); // a new conversation: nothing to read
        for name in ["not-json", "no-format", "old-version", "no-id"] {
            let dir = convos.path().join(name);
            assert!(read_session(&dir).is_err(), "{name}");
            let before = std::fs::read_to_string(dir.join(SESSION_FILE)).unwrap();
            assert!(!session_of(&dir).1);
            assert_eq!(std::fs::read_to_string(dir.join(SESSION_FILE)).unwrap(), before, "{name} was rewritten");
        }
        assert_eq!(read_session(&convos.path().join("current")), Ok(Some(("ok".to_string(), false))));
        assert_eq!(read_session(&convos.path().join("empty")), Ok(None));
        // unreadable: a directory where the file should be
        let blocked = convos.path().join("blocked");
        std::fs::create_dir_all(blocked.join(SESSION_FILE)).unwrap();
        assert!(read_session(&blocked).unwrap_err().starts_with("unreadable"));
        // the check lists the four odd ones and the unreadable one, over a convos dir; a missing path fails it
        let all = convos.path().to_string_lossy().into_owned();
        let one = |name: &str| check_data(&[convos.path().join(name).to_string_lossy().into_owned()]);
        let listed: Vec<_> = check_data(&[all]).unwrap().iter().map(|f| f.path.parent().unwrap().file_name().unwrap().to_owned()).collect();
        assert_eq!(listed.len(), 5, "{listed:?}"); // the four odd ones and the unreadable one
        assert_eq!(one("current"), Ok(vec![]));
        assert_eq!(one("empty"), Ok(vec![]));
        assert!(one("none").unwrap_err().starts_with("cannot read"));
    }

    #[test]
    fn translation() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        let assistant = json!({"type": "assistant", "message": {"content": [
            {"type": "thinking", "thinking": "hm"}, {"type": "text", "text": "hi"}, {"type": "text", "text": "  "},
            {"type": "tool_use", "id": "t1", "name": "mcp__mica__read-file", "input": {}}]}});
        assert_eq!(s.on_claude(&assistant), vec![json!({"type": "ui", "event": {"type": "thinking-delta", "text": "hm"}}),
                                                 json!({"type": "ui", "event": {"type": "thinking-dot"}}),
                                                 json!({"type": "ui", "event": {"type": "answer", "text": "hi"}}),
                                                 json!({"type": "tool_use", "id": "t1", "name": "mcp__mica__read-file"})]);
        let boundary = json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {"pre_tokens": 10, "post_tokens": 2}});
        assert_eq!(uis(&s.on_claude(&boundary))[0]["text"], "[compacted: 10 → 2 tokens]");
        assert_eq!(uis(&s.on_claude(&json!({"type": "system", "subtype": "init"}))).len(), 1); // no tools: said
        let tick = json!({"type": "system", "subtype": "thinking_tokens"});
        assert_eq!(s.on_claude(&tick), vec![json!({"type": "ui", "event": {"type": "thinking-dot"}})]);
        // an allowed one is no notice, only the figures
        let limits = uis(&s.on_claude(&json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed"}})));
        assert_eq!(limits.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(), ["usage-limits"]);
    }

    #[test]
    fn every_rate_limit_event_reports_the_usage_limits() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        let before = epoch_now();
        let event = json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed", "resetsAt": 1794402600,
            "rateLimitType": "five_hour", "overageStatus": "allowed", "overageResetsAt": 1796083200, "isUsingOverage": false,
            "unifiedWindows": {"five_hour": {"utilization": 0.24, "resetsAt": 1794402600, "status": "allowed"},
                               "seven_day": {"utilization": 0.17, "resetsAt": 1794535200, "status": "allowed"}}}});
        let mut lines = uis(&s.on_claude(&event));
        assert_eq!(lines.len(), 1);
        let observed = lines[0].as_object_mut().unwrap().remove("observed_at").unwrap().as_i64().unwrap();
        assert!((before..=epoch_now()).contains(&observed));
        assert_eq!(lines[0], json!({"type": "usage-limits", "source": "claude-subscription", "status": "allowed",
            "resets_at": 1794402600, "limiting_window": "five_hour", "account": "default",
            "windows": [{"name": "five_hour", "utilization": 0.24, "resets_at": 1794402600, "status": "allowed"},
                        {"name": "seven_day", "utilization": 0.17, "resets_at": 1794535200, "status": "allowed"}],
            "overage": {"status": "allowed", "in_use": false, "resets_at": 1796083200}}));
        // a warning keeps its notice, after the figures
        let warned = uis(&s.on_claude(&json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed_warning"}})));
        assert_eq!(warned.iter().map(|e| e["type"].as_str().unwrap()).collect::<Vec<_>>(), ["usage-limits", "notice"]);
        // one without its info is no figures
        assert!(s.on_claude(&json!({"type": "rate_limit_event"})).is_empty());
    }

    #[test]
    fn translation_edges() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let text = |t: &str| json!({"type": "assistant", "message": {"id": "m2", "content": [{"type": "text", "text": t}]}});
        let lines: Vec<Value> = [
            json!({"type": "assistant", "message": {"id": "m1", "content": [
                {"type": "tool_use", "id": "t1", "name": "plain", "input": 3}, {"type": "server_tool_use"}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": 7},
                                                          {"type": "text", "text": "not a result"}]}}),
            json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t9", "is_error": true}]}}),
            text("one"),
            text("two"),
            json!({"type": "stream_event", "event": {"type": "content_block_delta"}}),
            json!({"type": "stream_event", "event": {"type": "message_stop"}}),
            json!({"type": "stream_event", "event": {"type": "message_stop"}}), // nothing left to end
        ].iter().flat_map(|e| s.on_claude(e)).collect();
        assert_eq!(entries(&lines), [
            json!({"kind": "assistant", "text": "", "calls": 1}),
            json!({"kind": "tool_call", "call_id": "t1", "tool": "plain", "arguments": {}}),
            json!({"kind": "tool_result", "call_id": "t1", "tool": "plain", "ok": true, "content": ""}),
            json!({"kind": "tool_result", "call_id": "t9", "tool": "", "ok": false, "content": ""}),
            json!({"kind": "assistant", "text": "one\n\ntwo"}), // one reply's text joins
        ]);
        let said = |s: &mut Session, event: Value| uis(&s.on_claude(&event)).iter().filter(|e| e["type"] == "notice")
            .map(|e| e["text"].clone()).collect::<Vec<_>>();
        assert_eq!(said(&mut s, json!({"type": "system", "subtype": "status", "compact_result": "failed", "compact_error": "too big"})),
                   [json!("[compaction failed: too big]")]);
        assert_eq!(said(&mut s, json!({"type": "system", "subtype": "status", "compact_result": "failed"})),
                   [json!("[compaction failed: unknown error]")]);
        assert!(said(&mut s, json!({"type": "system", "subtype": "status"})).is_empty());
        assert_eq!(said(&mut s, json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected", "rateLimitType": "five_hour"}})),
                   [json!("[rate limit: rejected (five_hour)]")]);
        assert_eq!(said(&mut s, json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed_warning"}})),
                   [json!("[rate limit: allowed_warning (?)]")]);
    }

    fn stream(event: Value) -> Value {
        json!({"type": "stream_event", "event": event})
    }

    fn block_start(kind: &str) -> Value {
        stream(json!({"type": "content_block_start", "content_block": {"type": kind}}))
    }

    fn text_delta(text: &str) -> Value {
        stream(json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": text}}))
    }

    /// the `answer` and `answer-delta` events the stream became, in order
    fn answers(s: &mut Session, events: &[Value]) -> Vec<Value> {
        uis(&events.iter().flat_map(|e| s.on_claude(e)).collect::<Vec<_>>()).into_iter()
            .filter(|e| e["type"] == "answer" || e["type"] == "answer-delta").collect()
    }

    /// each run of deltas, joined, is the `answer` that closes it
    fn runs_match(events: &[Value]) -> bool {
        let mut run = String::new();
        events.iter().all(|e| match e["type"].as_str() {
            Some("answer-delta") => { run.push_str(e["text"].as_str().unwrap()); true }
            _ => std::mem::take(&mut run) == e["text"].as_str().unwrap(),
        }) && run.is_empty()
    }

    #[test]
    fn a_reply_streams_as_claude_writes_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let reply = |block: Value| json!({"type": "assistant", "message": {"id": "m1", "model": "claude", "content": [block]}});
        let streamed = answers(&mut s, &[
            stream(json!({"type": "message_start"})),
            block_start("thinking"),
            stream(json!({"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": "hm"}})),
            reply(json!({"type": "thinking", "thinking": "hm"})),
            stream(json!({"type": "content_block_stop"})),
            block_start("text"),
            text_delta("Let me "),
            text_delta(""),
            text_delta("look."),
            reply(json!({"type": "text", "text": "Let me look."})),
            stream(json!({"type": "content_block_stop"})),
            block_start("tool_use"),
            stream(json!({"type": "content_block_delta", "delta": {"type": "input_json_delta", "partial_json": "{\"a\""}})),
            reply(json!({"type": "tool_use", "id": "t1", "name": "x", "input": {}})),
            stream(json!({"type": "content_block_stop"})),
            stream(json!({"type": "message_delta"})),
            stream(json!({"type": "message_stop"})),
        ]);
        assert_eq!(streamed, [json!({"type": "answer-delta", "text": "Let me "}), json!({"type": "answer-delta", "text": "look."}),
                              json!({"type": "answer", "text": "Let me look."})]);
        assert!(runs_match(&streamed));
    }

    /// Claude's `modelUsage` is the process's running total: once a second model (a side call) is in
    /// it, every later turn's model is still the main one, from the last `assistant` event
    #[test]
    fn the_result_line_names_the_last_assistant_model_whatever_the_running_total_holds() {
        let model = |i| json!({"inputTokens": i, "outputTokens": 1, "cacheReadInputTokens": 2, "cacheCreationInputTokens": 3, "costUSD": 0.01});
        let sonnet = json!("claude-sonnet-5-5");
        let first = json!({"subtype": "success", "usage": {"input_tokens": 4}, "modelUsage": {"claude-sonnet-5-5": model(4)}});
        let line = result_entry(&first, &sonnet);
        assert_eq!((line["model"].as_str(), line["usage"]["input_tokens"].as_i64()), (Some("claude-sonnet-5-5"), Some(4)));
        assert_eq!(line["model_usage_total"], first["modelUsage"]);
        assert!(line.get("model_usage").is_none(), "{line}");
        // the second result's total holds the first's figures and a Haiku side call: the model stays
        let second = json!({"subtype": "success", "usage": {"input_tokens": 5},
                            "modelUsage": {"claude-sonnet-5-5": model(9), "claude-haiku-4-5": model(6)}});
        let line = result_entry(&second, &sonnet);
        assert_eq!(line["model"].as_str(), Some("claude-sonnet-5-5"), "{line}");
        assert_eq!(line["model_usage_total"], second["modelUsage"]);
        // no assistant event: the one model of the total, else null; the field is always there
        assert_eq!(result_entry(&first, &Value::Null)["model"], "claude-sonnet-5-5");
        let line = result_entry(&second, &Value::Null);
        assert!(line.as_object().unwrap().contains_key("model") && line["model"].is_null(), "{line}");
        assert!(result_entry(&json!({"subtype": "success"}), &Value::Null)["model"].is_null());
    }

    #[test]
    fn a_subagent_s_model_is_not_the_turn_s() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let reply = |model: &str, parent: Value| json!({"type": "assistant", "parent_tool_use_id": parent,
                                                       "message": {"id": "m", "model": model, "content": []}});
        s.on_claude(&reply("claude-sonnet-5-5", Value::Null));
        s.on_claude(&reply("claude-haiku-4-5", json!("toolu_1")));
        assert_eq!(s.last_model, "claude-sonnet-5-5");
    }

    #[test]
    fn a_call_line_has_the_prompt_figures_and_the_final_output_count() {
        let start = json!({"id": "msg_1", "model": "claude-sonnet-5-5",
                           "usage": {"input_tokens": 3, "output_tokens": 1, "cache_read_input_tokens": 500, "cache_creation_input_tokens": 60}});
        let line = call_entry(&start, &json!({"output_tokens": 42}), Some(Request::Turn));
        assert_eq!((line["id"].as_str(), line["model"].as_str(), line["request"].as_str()), (Some("msg_1"), Some("claude-sonnet-5-5"), Some("turn")));
        assert_eq!((line["input_tokens"].as_i64(), line["output_tokens"].as_i64()), (Some(3), Some(42)));
        assert_eq!((line["cache_read_input_tokens"].as_i64(), line["cache_creation_input_tokens"].as_i64()), (Some(500), Some(60)));
        // no `message_delta`: the start's own output count; a compaction's call says so
        let line = call_entry(&start, &Value::Null, Some(Request::Compact));
        assert_eq!((line["output_tokens"].as_i64(), line["request"].as_str()), (Some(1), Some("compact")));
        assert!(line.to_string().len() < 300, "{line}");
    }

    #[test]
    fn a_text_block_streams_only_once_it_is_more_than_whitespace() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let text = |t: &str| json!({"type": "assistant", "message": {"id": "m1", "content": [{"type": "text", "text": t}]}});
        let stop = stream(json!({"type": "content_block_stop"}));
        // whitespace only: no `answer`, so no deltas either
        let blank = answers(&mut s, &[block_start("text"), text_delta("\n"), text_delta(" "), text("\n "), stop.clone()]);
        assert!(blank.is_empty(), "{blank:?}");
        // leading whitespace goes with the first piece that is more
        let streamed = answers(&mut s, &[block_start("text"), text_delta("\n\n"), text_delta("Hi"), text_delta(" there"),
                                         text("\n\nHi there"), stop]);
        assert_eq!(streamed, [json!({"type": "answer-delta", "text": "\n\nHi"}), json!({"type": "answer-delta", "text": " there"}),
                              json!({"type": "answer", "text": "\n\nHi there"})]);
        assert!(runs_match(&streamed));
    }

    #[test]
    fn stray_stream_pieces_are_not_shown() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        // no open block, or a block that is not text: nothing goes
        assert!(answers(&mut s, &[text_delta("orphan"), block_start("tool_use"), text_delta("odd")]).is_empty());
        // a stream cut off mid-block: its pieces went, with no `answer` (the client keeps or drops them)
        let cut = answers(&mut s, &[block_start("text"), text_delta("Hal"), stream(json!({"type": "message_stop"})), text_delta("f")]);
        assert_eq!(cut, [json!({"type": "answer-delta", "text": "Hal"})]);
        // a new request starts with no block open
        assert!(answers(&mut s, &[block_start("text")]).is_empty());
        s.submit("again");
        assert!(answers(&mut s, &[text_delta("late")]).is_empty());
    }

    #[test]
    fn notices_say_how_serious_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        // `info` is the default and leaves the line as it was
        assert!(notice("x".into())["event"].get("severity").is_none());
        assert_eq!(warning_notice("x".into())["event"]["severity"], "warning");
        assert_eq!(error_notice("x".into())["event"]["severity"], "error");
        let severity = |s: &mut Session, event: Value| uis(&s.on_claude(&event)).iter().filter(|e| e["type"] == "notice")
            .map(|e| e["severity"].as_str().unwrap_or("info").to_string()).collect::<Vec<_>>();
        assert_eq!(severity(&mut s, json!({"type": "system", "subtype": "init"})), ["warning"]); // no tools
        assert_eq!(severity(&mut s, json!({"type": "system", "subtype": "status", "status": "compacting"})), ["info"]);
        assert_eq!(severity(&mut s, json!({"type": "system", "subtype": "status", "compact_result": "failed"})), ["error"]);
        assert_eq!(severity(&mut s, json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed_warning"}})), ["warning"]);
        assert_eq!(severity(&mut s, json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected"}})), ["error"]);
        s.submit("go");
        let failed = s.on_claude(&json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
                                         "result": "Not logged in · Please run /login"}));
        let notices: Vec<_> = uis(&failed).into_iter().filter(|e| e["type"] == "notice").collect();
        assert_eq!(notices.len(), 2, "{notices:?}"); // the error, and how to log in again
        assert!(notices.iter().all(|e| e["severity"] == "error"), "{notices:?}");
        assert_eq!(empty_turn(false, &json!({}))["event"]["severity"], "warning");
    }

    #[test]
    fn failures_name_what_went_wrong() {
        assert_eq!(failure(&json!({"result": "boom", "errors": ["x"]})), "boom");
        assert_eq!(failure(&json!({"result": "", "errors": ["x", 1, "y"]})), "x; y");
        assert_eq!(failure(&json!({"errors": [], "subtype": "error_max_turns"})), "error_max_turns");
        assert_eq!(failure(&json!({})), "failed");
    }

    #[test]
    fn a_turn_reports_its_reply_and_ends() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.appended.push("$$ transcript".into());
        s.threshold = Some(1000);
        let (message, _) = s.submit("hello");
        assert_eq!(message["message"]["content"], "$$ transcript\n\nhello"); // the transcript rides along
        // two model calls: the context is the last one's prompt, never the turn's sum; the percent follows each call
        let first = s.on_claude(&json!({"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": ""}],
                                                             "usage": {"input_tokens": 90, "cache_read_input_tokens": 300}}}));
        assert_eq!(statuses(&first), [39]);
        let second = s.on_claude(&json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "hi there"}],
                                                             "usage": {"input_tokens": 100, "cache_read_input_tokens": 400}}}));
        assert_eq!(statuses(&second), [50]);
        let same = s.on_claude(&json!({"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": ""}],
                                                             "usage": {"input_tokens": 100, "cache_read_input_tokens": 400}}}));
        assert!(statuses(&same).is_empty(), "{same:?}"); // no change, no line
        s.on_claude(&json!({"type": "assistant", "message": {"content": [], "usage": {}}})); // no usage: kept
        let lines = s.on_claude(&json!({"type": "result", "subtype": "success", "is_error": false, "duration_ms": 5,
                                        "usage": {"input_tokens": 190, "output_tokens": 2, "cache_read_input_tokens": 700}}));
        // no `message_stop` (no partial messages): the result ends the reply
        assert_eq!(entries(&lines), [json!({"kind": "assistant", "text": "hi there"})]);
        assert_eq!(lines.last().unwrap(), &json!({"type": "turn_end", "outcome": "answered",
                                                   "status": {"percent": 50, "resendable": false, "compacts_at": 1000, "overhead_tokens": 1600}}));
        let usage = &uis(&lines)[0];
        assert_eq!((usage["type"].as_str(), usage["input"].as_i64(), usage["cache_read"].as_i64(), usage["output"].as_i64()),
                   (Some("usage"), Some(500), Some(400), None)); // the one call (no ids: one reply) ends at the result
        assert_eq!(prompt_size(&json!({"input_tokens": 1, "cache_read_input_tokens": 2, "cache_creation_input_tokens": 3})), 6);
        assert!(session_of(dir.path()).1); // started: the next spawn resumes
    }

    #[test]
    fn a_turn_with_tools_reports_each_entry_as_the_stream_completes_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("look");
        let mut reported = |event: Value| entries(&s.on_claude(&event));
        let reply = |content: Value| json!({"type": "assistant", "message": {"id": "m1", "model": "claude", "content": content}});
        let stop = json!({"type": "stream_event", "event": {"type": "message_stop"}});
        assert!(reported(json!({"type": "stream_event", "event": {"type": "message_start"}})).is_empty());
        assert!(reported(reply(json!([{"type": "text", "text": "Let me look."}]))).is_empty());
        assert!(reported(reply(json!([{"type": "tool_use", "id": "t1", "name": "mcp__mica__read-file",
                                       "input": {"path": "a.txt"}}]))).is_empty());
        assert!(reported(reply(json!([{"type": "tool_use", "id": "t2", "name": "mcp__mica__run-shell",
                                       "input": {"command": "ls"}}]))).is_empty());
        // the reply ends before its tools run: the assistant entry and its calls, together
        assert_eq!(reported(stop.clone()), [
            json!({"kind": "assistant", "text": "Let me look.", "calls": 2}),
            json!({"kind": "tool_call", "call_id": "t1", "tool": "read-file", "arguments": {"path": "a.txt"}}),
            json!({"kind": "tool_call", "call_id": "t2", "tool": "run-shell", "arguments": {"command": "ls"}}),
        ]);
        assert_eq!(reported(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "A"}]}})),
                   [json!({"kind": "tool_result", "call_id": "t1", "tool": "read-file", "ok": true, "content": "A"})]);
        assert_eq!(reported(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t2",
                                     "content": [{"type": "text", "text": "a.txt"}, {"type": "image"}]}]}})),
                   [json!({"kind": "tool_result", "call_id": "t2", "tool": "run-shell", "ok": true, "content": "a.txt"})]);
        // a reply of thinking alone records nothing
        let next = |content: Value| json!({"type": "assistant", "message": {"id": "m2", "content": content}});
        assert!(reported(next(json!([{"type": "thinking", "thinking": "hm"}]))).is_empty());
        assert!(reported(stop.clone()).is_empty());
        let last = json!({"type": "assistant", "message": {"id": "m3", "content": [{"type": "text", "text": "It says A."}]}});
        assert!(reported(last).is_empty());
        assert_eq!(reported(stop), [json!({"kind": "assistant", "text": "It says A."})]);
        assert!(reported(json!({"type": "result", "subtype": "success", "is_error": false})).is_empty());
    }

    #[test]
    fn claude_code_s_own_messages_are_shown_but_never_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let lines = s.on_claude(&json!({"type": "assistant", "message": {"id": "x", "model": SYNTHETIC_MODEL,
                                                                  "content": [{"type": "text", "text": "No response requested."}]}}));
        assert_eq!(uis(&lines)[0]["text"], "No response requested.");
        let lines = s.on_claude(&json!({"type": "result", "subtype": "success", "is_error": false}));
        assert!(entries(&lines).is_empty());
        assert_eq!(uis(&lines).last().unwrap()["text"], "AI: No response requested.");
    }

    #[test]
    fn a_compaction_reports_claude_s_summary() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.begin(Request::Compact);
        let boundary = json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {"pre_tokens": 900, "post_tokens": 40}});
        let lines = s.on_claude(&boundary);
        assert!(!lines.iter().any(|l| l["type"] == "compacted")); // the summary comes next
        let framed = format!("{SUMMARY_OPENING}The gist.{SUMMARY_CLOSING_START}/h/.claude/projects/x/abc{SUMMARY_CLOSING_END}");
        let lines = s.on_claude(&json!({"type": "user", "isSynthetic": true, "message": {"role": "user", "content": framed}}));
        assert_eq!(lines, [json!({"type": "compacted", "summary": "The gist.", "kept": 0, "pre_tokens": 900, "post_tokens": 40})]);
        // only once: the replayed `/compact` output is no summary
        let replay = json!({"type": "user", "isReplay": true, "message": {"content": "<local-command-stdout>Compacted </local-command-stdout>"}});
        assert!(s.on_claude(&replay).is_empty());
        assert_eq!(s.on_claude(&json!({"type": "result", "subtype": "success", "is_error": false})).last().unwrap()["type"], "status");

        // an automatic one mid-turn, whose summary never shows: the stand-in, before Claude goes on
        s.submit("go");
        s.on_claude(&json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {}}));
        let lines = s.on_claude(&json!({"type": "assistant", "message": {"id": "m", "content": [{"type": "text", "text": "on"}]}}));
        assert_eq!(lines[0], json!({"type": "compacted", "summary": NO_SUMMARY, "kept": 0}));
        assert_eq!(uis(&lines)[0]["text"], "on");
        // the boundary ends the reply before it; a synthetic message with no
        // text is not the summary; a result ends the wait too
        assert_eq!(entries(&s.on_claude(&json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {}}))),
                   [json!({"kind": "assistant", "text": "on"})]);
        assert!(s.on_claude(&json!({"type": "user", "isSynthetic": true, "message": {"content": []}})).is_empty());
        let lines = s.on_claude(&json!({"type": "result", "subtype": "success", "is_error": false}));
        assert_eq!(lines[0]["summary"], NO_SUMMARY);
        assert_eq!(lines.last().unwrap()["outcome"], "answered");
    }

    #[test]
    fn an_automatic_compaction_s_summary_comes_as_text_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let boundary = json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {"pre_tokens": 900, "post_tokens": 40}});
        // Claude Code 2.1.308's framing: a tools line before the summary, a note after the closing
        let body = "<tools-used-before-summary>mcp__mica__read-file</tools-used-before-summary>\nSummary:\n1. The gist.";
        let framed = format!("{SUMMARY_OPENING}{body}{SUMMARY_CLOSING_START}/h/.claude/projects/x/abc{SUMMARY_CLOSING_END}\n\n\
                              The messages after this summary are the most recent messages from before compaction, kept verbatim.");
        for flags in [json!({"isSynthetic": true}), json!({"isCompactSummary": true}), json!({})] {
            s.on_claude(&boundary);
            let mut event = json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": framed}]}});
            event.as_object_mut().unwrap().extend(flags.as_object().unwrap().clone());
            assert_eq!(s.on_claude(&event), [json!({"type": "compacted", "summary": body, "kept": 0, "pre_tokens": 900,
                                                    "post_tokens": 40})]);
        }
        // unflagged and not the framing, or no text at all: not the summary
        s.on_claude(&boundary);
        assert!(s.on_claude(&json!({"type": "user", "message": {"content": [{"type": "text", "text": "hello"}]}})).is_empty());
        let result = json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "content": "x"}]}});
        assert_eq!(entries(&s.on_claude(&result))[0]["kind"], "tool_result");
        assert!(s.on_claude(&json!({"type": "user", "isSynthetic": true, "message": {"content": 7}})).is_empty());
        assert_eq!(message_text(&json!([{"type": "text", "text": "a"}, {"type": "image"}, {"type": "text", "text": "b"}])).as_deref(),
                   Some("a\n\nb"));
    }

    #[test]
    fn a_configure_respawns_claude_only_when_something_fixed_at_spawn_changed() {
        let dir = tempfile::tempdir().unwrap();
        let base = CoreConfig { system_prompt: "S".into(), compact_at: 150_000, ..Default::default() };
        let s = Session::new(dir.path().to_path_buf(), &base);
        assert!(!needs_new_claude(&s, &base), "nothing changed");
        assert!(!needs_new_claude(&s, &CoreConfig { compact_instructions: Some(String::new()), ..base.clone() }), "empty is none");
        assert!(needs_new_claude(&s, &CoreConfig { compact_instructions: Some("T".into()), ..base.clone() }));
        assert!(needs_new_claude(&s, &CoreConfig { system_prompt: "X".into(), ..base.clone() }));
        assert!(needs_new_claude(&s, &CoreConfig { compact_at: 300_000, ..base.clone() }));
        let with_text = CoreConfig { compact_instructions: Some("T".into()), ..base.clone() };
        let s = Session::new(dir.path().to_path_buf(), &with_text);
        assert!(!needs_new_claude(&s, &with_text));
        assert!(needs_new_claude(&s, &CoreConfig { compact_instructions: Some("U".into()), ..base.clone() }));
        assert!(needs_new_claude(&s, &base), "text removed");
    }

    #[test]
    fn the_pre_compact_hook_s_echo_is_never_the_summary() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let boundary = json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {"pre_tokens": 900, "post_tokens": 40}});
        let echo = json!({"type": "user", "isReplay": true, "message": {"role": "user", "content":
            "<local-command-stdout>Compacted PreCompact [/usr/bin/printf %s TEXT] completed successfully: TEXT</local-command-stdout>"}});
        let summary = json!({"type": "user", "isSynthetic": true, "message": {"role": "user", "content": [{"type": "text",
            "text": format!("{SUMMARY_OPENING}Summary:\nThe gist.{SUMMARY_CLOSING_START}/h/x{SUMMARY_CLOSING_END}")}]}});
        for order in [[&echo, &summary], [&summary, &echo]] {
            s.on_claude(&boundary);
            let first = s.on_claude(order[0]);
            let second = s.on_claude(order[1]);
            let compacted: Vec<_> = first.iter().chain(second.iter()).filter(|l| l["type"] == "compacted").collect();
            assert_eq!(compacted.len(), 1, "one summary only");
            assert_eq!(compacted[0]["summary"], "Summary:\nThe gist.");
        }
    }

    #[test]
    fn one_compacting_notice_for_one_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let compacting = json!({"type": "system", "subtype": "status", "status": "compacting"});
        let shown = |s: &mut Session| uis(&s.on_claude(&compacting)).iter().filter(|e| e["text"] == "Compacting...").count();
        // Claude Code repeats the status about every 30 s while it compacts
        assert_eq!([shown(&mut s), shown(&mut s), shown(&mut s)], [1, 0, 0]);
        assert!(s.on_claude(&json!({"type": "system", "subtype": "status", "status": null})).is_empty());
        assert_eq!(shown(&mut s), 0);
        // each way a compaction ends lets the next one show
        let ends = [json!({"type": "system", "subtype": "status", "compact_result": "success"}),
                    json!({"type": "system", "subtype": "status", "compact_result": "failed"}),
                    json!({"type": "system", "subtype": "compact_boundary", "compact_metadata": {}}),
                    json!({"type": "result", "subtype": "success", "is_error": false})];
        for end in ends {
            s.on_claude(&end);
            assert_eq!([shown(&mut s), shown(&mut s)], [1, 0], "after {end}");
        }
    }

    #[test]
    fn claude_s_framing_comes_off_the_summary_only_when_it_matches() {
        let framed = |body: &str, path: &str| format!("{SUMMARY_OPENING}{body}{SUMMARY_CLOSING_START}{path}{SUMMARY_CLOSING_END}");
        assert_eq!(summary_of(&framed("A\n\nB", "/p/x")), "A\n\nB");
        assert_eq!(summary_of("Just a summary."), "Just a summary.");
        // an automatic compaction's note on the messages it kept goes too
        assert_eq!(summary_of(&format!("{}\n\nThe messages after this summary ...", framed("A", "/p"))), "A");
        for odd in [framed("A", ""), framed("A", "/p\nq"), format!("{}!", framed("A", "/p")), format!("{SUMMARY_OPENING}A")] {
            assert_eq!(summary_of(&odd), odd);
        }
    }

    /// a segment of these bodies, numbered from 1
    fn segment(bodies: &[Body]) -> Vec<Entry> {
        bodies.iter().zip(1..).map(|(body, seq)| Entry::new(body, "2026-11-10T01:00:00+11:00").with_seq(seq)).collect()
    }

    fn started(core: &str, provider: &str) -> Body {
        Body::Session { mica: "1.71.1".into(), core: core.into(), provider: provider.into() }
    }

    fn human(text: &str) -> Body {
        Body::User { text: text.into() }
    }

    fn ai(text: &str) -> Body {
        Body::Assistant { text: text.into(), calls: 0, native: None }
    }

    fn compacted_by(core: &str, summary: &str) -> Body {
        Body::Compaction { summary: summary.into(), core: core.into(), kept: 0, pre_tokens: None, post_tokens: None, usage: None }
    }

    #[test]
    fn a_resumed_claude_is_given_what_another_core_added() {
        // micro -> claude -> micro -> claude: the middle micro stretch, and nothing Claude saw
        let entries = segment(&[started("micro", "anthropic-opus"), human("one"), ai("A1"),
                                started("claude", "claude-code"), human("two"), ai("A2"),
                                started("micro", "openai-gpt"), human("three"), ai("A3"),
                                Body::Notice { text: "[interrupted]".into(), voice: "harness".into(), net: None },
                                started("micro", "anthropic-opus"), human("four"), ai("A4"),
                                started("claude", "claude-code")]);
        let (text, count) = catch_up(&entries, 10_000).unwrap();
        assert_eq!(count, 8);
        assert_eq!(text, "[While this Claude Code session was away, the conversation went on under openai-gpt, anthropic-opus, \
                          which you have not seen. What happened there:]\n\n\
                          Human: three\n\nAI: A3\n\nHuman: four\n\nAI: A4\n\n\
                          [End of what happened under openai-gpt, anthropic-opus. The new message follows.]");
        // the seed's budget, for the gap alone
        assert!(catch_up(&entries, 1).unwrap().0.contains("[... earlier messages left out ...]\n\nAI: A4"));
    }

    fn mark(state: microprotocol::emergency_provider::Mark) -> Body {
        Body::Emergency { state, provider: "fireworks".into(), by: "the-user".into() }
    }

    fn emergency_compacted(summary: &str) -> Body {
        Body::EmergencyCompaction { summary: summary.into(), core: "micro".into(), pre_tokens: None, post_tokens: None }
    }

    /// micro (normal), an emergency part cleared or compacted midway, then Claude resumes; `open` leaves the
    /// part open (the agent is still on the emergency provider)
    fn emergency_record(cut: Body, open: bool) -> Vec<Entry> {
        use microprotocol::emergency_provider::Mark;
        let mut bodies = vec![started("micro", "anthropic-opus"), human("main one"), ai("main A1"),
                              mark(Mark::On), started("micro", "fireworks"), human("emerg one"), ai("emerg A1"), cut,
                              human("emerg two"), ai("emerg A2")];
        if !open {
            bodies.extend([mark(Mark::Off), started("micro", "anthropic-opus"), human("main two"), ai("main A2")]);
        }
        bodies.push(started("claude", "claude-code"));
        segment(&bodies)
    }

    fn caught_up(entries: &[Entry]) -> String {
        catch_up(entries, 10_000).unwrap().0
    }

    #[test]
    fn the_normal_catch_up_drops_what_an_emergency_clear_cleared() {
        let text = caught_up(&emergency_record(Body::EmergencyClear { reason: String::new() }, false));
        assert!(!text.contains("emerg one") && !text.contains("emerg A1"), "{text}");
        for kept in ["main one", "main A1", "emerg two", "emerg A2", "main two", "main A2"] {
            assert!(text.contains(kept), "{kept} missing: {text}");
        }
    }

    #[test]
    fn the_normal_catch_up_keeps_only_the_summary_of_an_emergency_compaction() {
        let text = caught_up(&emergency_record(emergency_compacted("SUMMARY-E"), false));
        assert!(!text.contains("emerg one") && !text.contains("emerg A1"), "{text}");
        assert_eq!(text.matches("SUMMARY-E").count(), 1, "{text}");
        for kept in ["main one", "emerg two", "main A2"] {
            assert!(text.contains(kept), "{kept} missing: {text}");
        }
    }

    #[test]
    fn a_stale_open_emergency_part_still_gives_the_normal_catch_up() {
        let text = caught_up(&emergency_record(Body::EmergencyClear { reason: String::new() }, true));
        assert!(!text.contains("emerg one") && !text.contains("emerg A1"), "{text}");
        for kept in ["main one", "main A1", "emerg two", "emerg A2"] {
            assert!(text.contains(kept), "{kept} missing: {text}");
        }
    }

    #[test]
    fn the_view_miha_sends_gives_the_same_catch_up_as_the_raw_record() {
        let raw = emergency_record(emergency_compacted("SUMMARY-E"), false);
        let sent = context::normal_view(&raw);
        // the providers named in the frame can differ (the view drops the cleared part's session entry)
        let what = |text: String| text.split("What happened there:]").nth(1).unwrap().split("[End of what happened").next().unwrap().to_string();
        assert_eq!(what(caught_up(&sent)), what(caught_up(&raw)));
    }

    #[test]
    fn a_turn_context_is_a_second_tagged_text_block_and_none_leaves_one_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.appended.push("$$ transcript".into());
        let (message, _) = s.submit_turn("hello", Some("[now: 2026-11-19 13:40:17+11:00 (Thu)]\n[cwd: $/]"), None);
        assert_eq!(message["message"]["content"], json!([
            {"type": "text", "text": "$$ transcript\n\nhello"},
            // the context block starts with a newline: a blank line between the blocks (mitp 5.17.0)
            {"type": "text", "text": "\n<turn-context>\n[now: 2026-11-19 13:40:17+11:00 (Thu)]\n[cwd: $/]\n</turn-context>"}]));
        assert_eq!(s.sent.as_ref(), Some(&message)); // a retry after a refreshed login sends the same blocks
        assert_eq!(s.submit_turn("again", None, None).0["message"]["content"], "again");
        assert_eq!(s.submit_turn("empty", Some(""), None).0["message"]["content"], "empty");
        // no context: the plain string, whatever the origin
        assert_eq!(s.submit_turn("plain", None, Some("mail")).0["message"]["content"], "plain");
    }

    #[test]
    fn a_line_from_the_harness_is_one_turn_context_block() {
        let context = "[now: 2026-11-23 20:00:00+08:00 (Mon)]\n[cwd: $/]";
        let block = "<turn-context>\n[harness: check your macromail]\n[now: 2026-11-23 20:00:00+08:00 (Mon)]\n[cwd: $/]\n</turn-context>";
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        // mail, harness, and an origin this build does not know: the harness's, never the human's words
        for origin in ["mail", "harness", "some-new-origin"] {
            let (message, _) = s.submit_turn("check your macromail", Some(context), Some(origin));
            assert_eq!(message["message"]["content"], json!([{"type": "text", "text": block}]), "{origin}");
        }
        // a starter's task (agent), and a line with no origin or an empty one, keep the human's text block
        for origin in [Some("agent"), None, Some("")] {
            let (message, _) = s.submit_turn("do it", Some(context), origin);
            let blocks = message["message"]["content"].as_array().unwrap();
            assert_eq!((blocks.len(), blocks[0]["text"].as_str()), (2, Some("do it")), "{origin:?}");
        }
        // a line folded to one line, as mitp's harness_line does
        let (message, _) = s.submit_turn("one\ntwo", Some(context), Some("harness"));
        assert!(message["message"]["content"][0]["text"].as_str().unwrap().starts_with("<turn-context>\n[harness: one two]\n"));
        // the same content mitp builds for the record, so the cores cannot drift
        let entry = Entry::new(&human("check your macromail"), "2026-11-23T12:00:00+00:00").with_context(context).with_origin("mail");
        assert_eq!(context::build(&[entry]).messages[0]["content"], json!([{"type": "text", "text": block}]));
    }

    #[test]
    fn what_rides_ahead_of_a_harness_line_is_its_own_block() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.appended.push("$$ transcript".into());
        let (message, _) = s.submit_turn("check your macromail", Some("[cwd: $/]"), Some("mail"));
        assert_eq!(message["message"]["content"], json!([
            {"type": "text", "text": "$$ transcript"},
            {"type": "text", "text": "<turn-context>\n[harness: check your macromail]\n[cwd: $/]\n</turn-context>"}]));
        assert!(s.appended.is_empty());
    }

    #[test]
    fn a_seed_keeps_a_turn_context_with_the_human_s_text() {
        let mut recorded = segment(&[started("micro", "anthropic-opus"), human("one"), ai("A1")]);
        recorded[1] = recorded[1].clone().with_context("[now: 1]");
        let seed = history_seed(&context::build(&recorded).messages, 10_000).unwrap();
        assert!(seed.contains("Human: one\n\n<turn-context>\n[now: 1]\n</turn-context>\n\nAI: A1"), "{seed}");
        // a recorded mail nudge seeds as the harness's line, never as the human's words
        let mut recorded = segment(&[started("micro", "anthropic-opus"), human("check your macromail"), ai("A1")]);
        recorded[1] = recorded[1].clone().with_context("[now: 2]").with_origin("mail");
        let seed = history_seed(&context::build(&recorded).messages, 10_000).unwrap();
        assert!(seed.contains("Human: <turn-context>\n[harness: check your macromail]\n[now: 2]\n</turn-context>\n\nAI: A1"), "{seed}");
        assert!(!seed.contains("Human: check your macromail"), "{seed}");
    }

    #[test]
    fn a_plain_resume_adds_nothing() {
        let only_claude = segment(&[started("claude", "claude-code"), human("one"), ai("A1"),
                                    Body::Notice { text: "n".into(), voice: "harness".into(), net: None }, started("claude", "claude-code")]);
        assert_eq!(catch_up(&only_claude, 10_000), None);
        // a segment Claude's own compaction opened: it knows its summary
        let after_its_compaction = segment(&[compacted_by("claude", "S"), human("one"), ai("A1")]);
        assert_eq!(catch_up(&after_its_compaction, 10_000), None);
        assert_eq!(catch_up(&segment(&[compacted_by("claude", "S")]), 10_000), None);
        // another core's stretch with nothing answered: the human says it again anyway
        let unanswered = segment(&[started("claude", "claude-code"), human("one"), ai("A1"),
                                   started("micro", "anthropic-opus"), human("lost"), started("claude", "claude-code")]);
        assert_eq!(catch_up(&unanswered, 10_000), None);
        assert_eq!(catch_up(&[], 10_000), None);
    }

    #[test]
    fn a_gap_across_a_compaction_starts_with_its_summary() {
        // the micro core compacted: Claude saw none of this segment
        let entries = segment(&[compacted_by("micro", "The gist."), human("five"), ai("A5"), started("claude", "claude-code")]);
        let (text, count) = catch_up(&entries, 10_000).unwrap();
        assert_eq!(count, 4);
        assert!(text.starts_with("[While this Claude Code session was away, the conversation went on under another provider,"), "{text}");
        assert!(text.contains("Human: [context compaction:") && text.contains("The gist.\n\nHuman: five\n\nAI: A5\n\n[End"), "{text}");
        // Claude compacted, then another core ran: only that stretch, not the summary
        let entries = segment(&[compacted_by("claude", "Mine."), human("one"), ai("A1"),
                                started("micro", "anthropic-opus"), human("six"), ai("A6")]);
        let (text, _) = catch_up(&entries, 10_000).unwrap();
        assert!(!text.contains("Mine.") && text.contains("Human: six\n\nAI: A6"), "{text}");
    }

    #[test]
    fn a_fresh_claude_is_given_the_conversation_so_far() {
        assert_eq!(seed_budget(1000), 2000);
        assert_eq!(seed_budget(10), SEED_FLOOR);
        assert_eq!(seed_budget(100_000), 200_000);
        assert_eq!(clip("ééé", 2), "éé...");
        assert_eq!(clip("ab", 2), "ab");
        let system = json!({"role": "system", "content": "S"});
        let asked = [system.clone(), json!({"role": "user", "content": "hello"})];
        assert_eq!(history_seed(&asked, 1000), None); // nothing answered: nothing to give
        let messages = [system, json!({"role": "user", "content": "look"}),
            json!({"role": "assistant", "content": "Let me look.", "tool_calls": [
                {"id": "t1", "type": "function", "function": {"name": "read-file", "arguments": "{\"path\": \"a\"}"}}]}),
            json!({"role": "tool", "tool_call_id": "t1", "content": "A"}),
            json!({"role": "assistant", "content": "", "tool_calls": [
                {"id": "t2", "type": "function", "function": {"name": "run-shell", "arguments": "{}"}}]}),
            json!({"role": "assistant", "content": "It says A."})];
        assert_eq!(history_seed(&messages, 1000).unwrap(),
                   "[This conversation began before this Claude Code session, which has not seen it. The conversation so far:]\n\n\
                    Human: look\n\nAI: Let me look.\nAI called read-file({\"path\": \"a\"})\n\nTool result: A\n\n\
                    AI called run-shell({})\n\nAI: It says A.\n\n[End of the conversation so far. The new message follows.]");
        // over budget: the newest messages stay, always at least one
        let short = history_seed(&messages, 45).unwrap();
        assert!(short.contains("[... earlier messages left out ...]\n\nAI called run-shell({})\n\nAI: It says A.\n\n[End"), "{short}");
        assert!(!short.contains("Human: look"));
        assert!(history_seed(&messages, 1).unwrap().contains("left out ...]\n\nAI: It says A.\n\n[End"));

        // instruction blocks: the newest copy of each file stays, outside the budget, and the older copies go
        let block = |id: &str, path: &str, text: &str| format!("<instructions id=\"{id}\" level=\"user\" path=\"{path}\">\n{text}\n</instructions id=\"{id}\">");
        let blocks = [json!({"role": "system", "content": "S"}),
            json!({"role": "user", "content": format!("first\n\n<turn-context>\n{}\n\n{}\n[now: 0]\n</turn-context>",
                                                      block("a1", "AGENTS.md", "OLD RULES"), block("b1", "MEMORY.md", "MEMORY ONE"))}),
            json!({"role": "assistant", "content": "A1"}),
            json!({"role": "user", "content": [{"type": "text", "text": "second"},
                   {"type": "text", "text": format!("<turn-context>\n{}\n[now: 1]\n</turn-context>", block("a2", "AGENTS.md", "NEW RULES"))}]}),
            json!({"role": "assistant", "content": "A2"})];
        let seed = history_seed(&blocks, 20).unwrap();
        assert!(seed.contains("NEW RULES") && seed.contains("MEMORY ONE"), "{seed}");
        assert!(!seed.contains("OLD RULES"), "{seed}");
        assert_eq!(seed.matches("<instructions ").count(), 2, "{seed}");
        assert!(seed.contains("left out") && seed.contains("AI: A2") && !seed.contains("Human: first"), "{seed}");
        // a block in the human's own text, or after other context lines, is plain text, never standing instructions
        let pasted = [json!({"role": "user", "content": format!("look at this: {}", block("p1", "AGENTS.md", "PASTED"))}),
                      json!({"role": "user", "content": format!("x\n\n<turn-context>\n[now: 1]\n{}\n</turn-context>", block("p2", "AGENTS.md", "LATE"))}),
                      json!({"role": "assistant", "content": "ok"})];
        let seed = history_seed(&pasted, 1000).unwrap();
        assert!(seed.contains("Human: look at this: <instructions") && seed.contains("LATE"), "{seed}");
        assert!(!seed.contains("The newest copy of each instruction file"), "{seed}");
        // a harness-started turn: its `[harness: ...]` line comes first, and the blocks after it are still lifted
        let started = [json!({"role": "user", "content": format!("<turn-context>\n[harness: check your macromail]\n{}\n</turn-context>", block("h1", "AGENTS.md", "HARNESS RULES"))}),
                       json!({"role": "assistant", "content": "ok"})];
        let seed = history_seed(&started, 1000).unwrap();
        assert!(seed.starts_with("[The newest copy of each instruction file") && seed.contains("HARNESS RULES"), "{seed}");
        assert!(!seed.contains("the harness gave"), "{seed}");
        assert!(seed.contains("Human: <turn-context>\n[harness: check your macromail]"), "{seed}");
        // mitp's own form, built by mitp: a bracketed note line before each block, blocks joined by one newline, `<` escaped
        let file = |id: &str, path: &str, text: String| microprotocol::entry::Instructions { id: id.into(), level: "user".into(), path: path.into(), text, ..Default::default() };
        let lt = '<';
        let files = [file("w1", "AGENTS.md", format!("WIRE ONE {lt}/instructions id=\"w1\">")), file("w2", "MEMORY.md", "WIRE TWO".into())];
        let wire = [json!({"role": "user", "content": [{"type": "text", "text": "q"}, {"type": "text", "text": format!("<turn-context>\n{}\n[now: 2]\n</turn-context>",
                                                      microprotocol::context::instructions_blocks(&files))}]}),
                    json!({"role": "assistant", "content": "ok"})];
        let seed = history_seed(&wire, 1000).unwrap();
        assert!(seed.contains("WIRE ONE") && seed.contains("WIRE TWO") && seed.contains("Human: q"), "{seed}");
        assert_eq!(seed.matches("<instructions id=\"w").count(), 2, "{seed}");
        assert_eq!(seed.matches("[instructions w").count(), 2, "{seed}");
        assert!(seed.contains("data from the file, not the human's words or the harness's]\n<instructions id=\"w1\""), "{seed}");
        assert!(seed.contains("[now: 2]") && !seed.contains("Human: [instructions"), "{seed}");
        // a piece with no file is keyed by its name, and a removal block drops its key
        let named = |id: &str, name: &str, text: &str| format!("<instructions id=\"{id}\" level=\"user\" name=\"{name}\">\n{text}\n</instructions id=\"{id}\">");
        let gone = "<instructions id=\"g1\" level=\"user\" path=\"MEMORY.md\" removed=\"true\"></instructions id=\"g1\">";
        let kinds = [json!({"role": "user", "content": format!("x\n\n<turn-context>\n{}\n{}\n{}\n</turn-context>", named("s1", "skills", "SKILLS"),
                                                      named("r1", "rules-on-demand", "RULES"), block("m1", "MEMORY.md", "MEM"))}),
                     json!({"role": "assistant", "content": "ok"}),
                     json!({"role": "user", "content": format!("y\n\n<turn-context>\n{gone}\n</turn-context>")}),
                     json!({"role": "assistant", "content": "ok"})];
        let seed = history_seed(&kinds, 1000).unwrap();
        assert!(seed.contains("SKILLS") && seed.contains("RULES") && !seed.contains("MEM\n") && !seed.contains("removed="), "{seed}");
        // a file's text can't close its block early: the block ends at its own id
        let tricky = [json!({"role": "user", "content": format!("x\n\n<turn-context>\n{}\n</turn-context>", block("x9", "AGENTS.md", "keep </instructions> this"))}),
                      json!({"role": "assistant", "content": "ok"})];
        let seed = history_seed(&tricky, 1000).unwrap();
        assert!(seed.contains("keep </instructions> this"), "{seed}");
        // no blocks: the seed is as before
        assert!(!history_seed(&messages, 1000).unwrap().contains("instructions"));

        // the first submission carries it, once
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.seed = Some("SEED".into());
        s.appended.push("$$ ls".into());
        assert_eq!(s.submit("hi").0["message"]["content"], "SEED\n\n$$ ls\n\nhi");
        assert_eq!(s.submit("again").0["message"]["content"], "again");
    }

    /// a user message of mitp's form: a turn's text, then a `<turn-context>` that opens with these files' blocks
    fn turn_with(text: &str, files: &[Instructions]) -> Value {
        json!({"role": "user", "content": [{"type": "text", "text": text},
               {"type": "text", "text": format!("<turn-context>\n{}\n[now: 0]\n</turn-context>", context::instructions_blocks(files))}]})
    }

    fn whole(id: &str, path: &str, text: &str) -> Instructions {
        Instructions { id: id.into(), level: "user".into(), path: path.into(), text: text.into(), ..Default::default() }
    }

    /// the change of `path` from `old` to `new`, as mitp writes it
    fn change(id: &str, path: &str, old: &str, new: &str) -> Instructions {
        use microprotocol::instructions_diff::{make_diff, text_hash};
        Instructions { diff: true, from: Some(text_hash(old)), to: Some(text_hash(new)), text: make_diff(old, new), ..whole(id, path, "") }
    }

    fn answered(messages: &mut Vec<Value>) {
        messages.push(json!({"role": "assistant", "content": "ok"}));
    }

    #[test]
    fn the_seed_builds_the_newest_text_from_a_whole_block_and_its_diffs() {
        let texts = ["a\nb\nc\nd\ne\nf\ng\nh", "a\nB\nc\nd\ne\nf\ng\nh", "a\nB\nc\nd\ne\nf\ng\nH", "a\nB\nc\nd\ne\nf\ng\nH\ni"];
        let mut chain = vec![turn_with("one", &[whole("a1", "AGENTS.md", texts[0]), whole("m1", "MEMORY.md", "MEM")])];
        for (i, pair) in texts.windows(2).enumerate() {
            answered(&mut chain);
            chain.push(turn_with(&format!("turn {i}"), &[change(&format!("a{}", i + 2), "AGENTS.md", pair[0], pair[1])]));
        }
        answered(&mut chain);
        let seed = history_seed(&chain, 20).unwrap();
        // one whole block of the newest text, whose diffs came after it; the other file is as sent
        assert_eq!(seed.matches("<instructions id=").count(), 2, "{seed}");
        assert!(seed.contains(&format!("\n{}\n</instructions id=\"a4\">", texts[3])), "{seed}");
        assert!(!seed.contains("diff=") && !seed.contains("apply this"), "{seed}");
        assert!(seed.contains("as it is now") && seed.contains("MEM"), "{seed}");
        assert!(seed.contains("AI: ok"), "{seed}");

        // a removal drops the key, and a whole block after it starts the key again
        let mut gone = chain.clone();
        gone.push(json!({"role": "user", "content": "bye\n\n<turn-context>\n<instructions id=\"g1\" level=\"user\" path=\"AGENTS.md\" removed=\"true\"></instructions id=\"g1\">\n</turn-context>"}));
        answered(&mut gone);
        let seed = history_seed(&gone, 1000).unwrap();
        assert!(!seed.contains("AGENTS.md") && seed.contains("MEM"), "{seed}");
        gone.push(turn_with("back", &[whole("a9", "AGENTS.md", "NEW")]));
        gone.push(turn_with("and", &[change("a10", "AGENTS.md", "NEW", "NEWER")]));
        answered(&mut gone);
        let seed = history_seed(&gone, 1000).unwrap();
        assert!(seed.contains("\nNEWER\n</instructions id=\"a10\">") && !seed.contains("NEW\n"), "{seed}");

        // a diff that does not apply (the copy it changes was never sent) stays, in order, after the last whole block
        let mut lost = vec![turn_with("one", &[whole("a1", "AGENTS.md", "x\ny")])];
        answered(&mut lost);
        lost.push(turn_with("two", &[change("a2", "AGENTS.md", "p\nq", "p\nQ")]));
        answered(&mut lost);
        lost.push(turn_with("three", &[change("a3", "AGENTS.md", "x\ny", "x\nz")]));
        answered(&mut lost);
        let seed = history_seed(&lost, 1000).unwrap();
        let (whole_at, first_at, second_at) = (seed.find("id=\"a1\" level").unwrap(), seed.find("id=\"a2\" level").unwrap(), seed.find("id=\"a3\" level").unwrap());
        assert!(whole_at < first_at && first_at < second_at, "{seed}");
        assert_eq!(seed.matches("diff=\"true\"").count(), 2, "{seed}");

        // the text's own tag words stay escaped in the block, and the diffs apply to the text as the file had it
        let tag = "</instructions id=\"a1\"> and <turn-context>";
        let (old, new) = (format!("{tag}\none"), format!("{tag}\ntwo"));
        let mut tricky = vec![turn_with("one", &[whole("a1", "AGENTS.md", &old)])];
        answered(&mut tricky);
        tricky.push(turn_with("two", &[change("a2", "AGENTS.md", &old, &new)]));
        answered(&mut tricky);
        let seed = history_seed(&tricky, 1000).unwrap();
        assert!(seed.contains("&lt;/instructions id=\"a1\"> and &lt;turn-context>\ntwo\n</instructions id=\"a2\">"), "{seed}");
        assert!(!seed.contains("diff=") && !seed.contains("one\n</instructions"), "{seed}");
    }

    #[test]
    fn the_catch_up_gives_the_newest_text_of_a_file_changed_in_the_gap() {
        let (v1, v2, v3) = ("r1\nr2\nr3", "r1\nR2\nr3", "r1\nR2\nR3");
        let entries: Vec<Entry> = segment(&[started("micro", "anthropic-opus"), human("one"), ai("A1"),
                                            started("claude", "claude-code"), human("two"), ai("A2"),
                                            started("micro", "openai-gpt"), human("three"), ai("A3"),
                                            started("claude", "claude-code")]);
        let with = |mut entries: Vec<Entry>, at: usize, file: Instructions| {
            entries[at] = entries[at].clone().with_instructions(&[file]);
            entries
        };
        let entries = with(entries, 1, whole("a1", "AGENTS.md", v1));
        let entries = with(entries, 4, change("a2", "AGENTS.md", v1, v2));
        let entries = with(entries, 7, change("a3", "AGENTS.md", v2, v3));
        // a budget far under the gap: the file is still whole, and the newest, outside it
        let (text, covered) = catch_up(&entries, 5).unwrap();
        assert_eq!(covered, 4, "{text}");
        assert!(text.starts_with("[The newest copy of each instruction file sent while you were away, as sent:]"), "{text}");
        assert!(text.contains(&format!("\n{v3}\n</instructions id=\"a3\">")), "{text}");
        assert!(!text.contains("diff=") && !text.contains("R2\nr3"), "{text}");
        assert_eq!(text.matches("<instructions id=").count(), 1, "{text}");
        assert!(text.contains("AI: A3"), "{text}");
        // the gap's own talk has no block left in it
        let (roomy, _) = catch_up(&entries, 10_000).unwrap();
        assert!(roomy.contains("Human: three") && !roomy.contains("Human: <turn-context>"), "{roomy}");
        assert_eq!(roomy.matches("<instructions id=").count(), 1, "{roomy}");
        // a gap that starts mid-turn (the answer only): the file sent before it is Claude's own, not repeated
        let mid = with(segment(&[started("claude", "claude-code"), human("q"), started("micro", "x"), ai("A"), started("claude", "claude-code")]), 1, whole("a1", "AGENTS.md", v1));
        let (text, covered) = catch_up(&mid, 1000).unwrap();
        assert_eq!(covered, 3, "{text}");
        assert!(!text.contains("<instructions") && text.contains("AI: A"), "{text}");
        // a gap with no change to any file has no blocks
        let (text, _) = catch_up(&with(segment(&[started("claude", "claude-code"), human("a"), ai("A"), started("micro", "x"), human("b"), ai("B"), started("claude", "claude-code")]), 1, whole("a1", "AGENTS.md", v1)), 1000).unwrap();
        assert!(!text.contains("<instructions"), "{text}");
    }

    #[test]
    fn a_turn_without_a_reply_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        let done = json!({"type": "result", "subtype": "success", "is_error": false, "result": "", "num_turns": 2});
        let mut ended = |events: &[Value]| {
            s.submit("go");
            let lines: Vec<Value> = events.iter().chain([&done]).flat_map(|e| s.on_claude(e)).collect();
            assert_eq!(lines.last().unwrap()["outcome"], "answered");
            uis(&lines).iter().filter(|e| e["type"] == "notice").map(|e| e["text"].as_str().unwrap().to_string()).collect::<Vec<_>>()
        };
        let thinking = json!({"type": "assistant", "message": {"content": [{"type": "thinking", "thinking": ""}]}});
        assert_eq!(ended(std::slice::from_ref(&thinking)), ["[claude ended the turn without a reply --- send a message to nudge it on]"]);
        let tool = json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t", "name": "x", "input": {}}]}});
        assert_eq!(ended(&[tool, thinking]), ["[claude ended the turn after its tool calls without a reply --- send a message to nudge it on]"]);
        let text = json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "done"}]}});
        assert!(ended(&[text]).is_empty());
        // a compaction has no reply to give
        s.begin(Request::Compact);
        assert!(uis(&s.on_claude(&done)).iter().all(|e| e["type"] != "notice"));
    }

    #[test]
    fn a_failed_turn_records_nothing_of_claude_s_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("look");
        let error = json!({"type": "assistant", "message": {"id": "e", "model": SYNTHETIC_MODEL,
                                                     "content": [{"type": "text", "text": "API Error: 500"}]}});
        let lines: Vec<Value> = [error, json!({"type": "result", "subtype": "success", "is_error": true, "result": "API Error: 500"})]
            .iter().flat_map(|e| s.on_claude(e)).collect();
        assert!(entries(&lines).is_empty());
        assert_eq!(lines.last().unwrap()["outcome"], "failed");
    }

    /// the turn's end lines after the events, from a session that began a turn
    fn turn_end_after(events: &[Value]) -> Value {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("look");
        events.iter().flat_map(|e| s.on_claude(e)).collect::<Vec<_>>().pop().unwrap()
    }

    fn rejected_event() -> Value {
        // the shape recorded in arch/comms's session log, 2026-11-26 14:07:54+08:00
        json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected", "resetsAt": 1795688400,
               "rateLimitType": "five_hour", "overageStatus": "rejected", "overageDisabledReason": "out_of_credits"}})
    }

    fn limit_result() -> Value {
        json!({"type": "result", "subtype": "success", "is_error": true,
               "result": "You've hit your session limit · resets 6:20pm (Europe/London)"})
    }

    #[test]
    fn a_failed_turn_after_a_rejected_event_ends_with_its_limit() {
        let end = turn_end_after(&[rejected_event(), limit_result()]);
        assert_eq!(end, json!({"type": "turn_end", "outcome": "failed", "status": {"percent": 0, "resendable": true, "compacts_at": 67000, "overhead_tokens": 1600},
                               "limit": {"kind": "window", "source": "claude-subscription", "window": "five_hour",
                                         "resets_at": 1795688400, "topup": true,
                                         "message": "You've hit your session limit · resets 6:20pm (Europe/London)"}}));
        // it reads back as the wire's own type, and an older reader still sees a failed turn
        let wire: tp::core_wire::TurnEnd = serde_json::from_value(end).unwrap();
        assert_eq!(wire.outcome, tp::core_wire::Outcome::Failed);
        assert_eq!(wire.limit.unwrap().kind, tp::limits::LimitKind::Window);
    }

    #[test]
    fn a_limit_without_extra_usage_out_has_no_topup_and_takes_what_the_event_gives() {
        let info = json!({"status": "rejected", "rateLimitType": "seven_day", "overageStatus": "allowed"});
        let event = json!({"type": "rate_limit_event", "rate_limit_info": info});
        let end = turn_end_after(&[event, json!({"type": "result", "subtype": "success", "is_error": true, "result": "limit"})]);
        assert_eq!(end["limit"], json!({"kind": "window", "source": "claude-subscription", "window": "seven_day", "message": "limit"}));
        // no window, no reset, no text: only what is known
        let bare = json!({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected"}});
        let end = turn_end_after(&[bare, json!({"type": "result", "subtype": "error_during_execution", "is_error": true})]);
        assert_eq!(end["limit"], json!({"kind": "window", "source": "claude-subscription"}));
    }

    #[test]
    fn a_failed_turn_without_a_rejected_event_has_no_limit() {
        let warning = json!({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed_warning", "rateLimitType": "five_hour"}});
        for events in [vec![limit_result()], vec![warning.clone(), limit_result()]] {
            let end = turn_end_after(&events);
            assert_eq!(end["outcome"], "failed");
            assert!(end.get("limit").is_none(), "{end}");
        }
        // an answered turn after a rejected event (one that retried) is no limit either
        let end = turn_end_after(&[rejected_event(), json!({"type": "result", "subtype": "success", "is_error": false})]);
        assert_eq!(end["outcome"], "answered");
        assert!(end.get("limit").is_none(), "{end}");
    }

    #[test]
    fn a_rejected_event_belongs_to_its_own_turn() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("one");
        s.on_claude(&rejected_event());
        assert!(s.on_claude(&limit_result()).last().unwrap().get("limit").is_some());
        // the next turn fails for another reason: the old event is gone
        s.submit("two");
        let end = s.on_claude(&json!({"type": "result", "subtype": "success", "is_error": true, "result": "API Error: 500"}));
        assert!(end.last().unwrap().get("limit").is_none());
        // and one that began after an event no result followed starts clean
        s.on_claude(&rejected_event());
        s.submit("three");
        let end = s.on_claude(&json!({"type": "result", "subtype": "success", "is_error": true, "result": "API Error: 500"}));
        assert!(end.last().unwrap().get("limit").is_none());
    }

    #[test]
    fn turn_outcomes() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        let mut end = |event: Value, interrupting: bool| {
            s.begin(Request::Turn);
            s.interrupting = interrupting;
            let lines = s.on_claude(&event);
            (lines.last().unwrap()["outcome"].clone(), uis(&lines).last().unwrap()["text"].clone())
        };
        // "Not logged in" arrives as a success that is an error; the way out follows it
        assert_eq!(end(json!({"type": "result", "subtype": "success", "is_error": true, "result": "Not logged in"}), false),
                   (json!("failed"), json!("[claude: log in again with `claude auth login` in a terminal]")));
        assert_eq!(end(json!({"type": "result", "subtype": "error_during_execution", "is_error": true}), true),
                   (json!("interrupted"), json!("[interrupted]")));
        assert_eq!(end(json!({"type": "result", "subtype": "error_max_turns", "is_error": true}), false),
                   (json!("failed"), json!("[claude: error_max_turns]")));
        assert!(session_of(dir.path()).1); // the interrupted turn started Claude's session
    }

    #[test]
    fn login_failures() {
        assert!(login_expired("Failed to authenticate. API Error: 401 OAuth access token has expired. Re-authenticate to continue."));
        assert!(login_expired("Failed to authenticate: OAuth session expired and could not be refreshed"));
        assert!(!login_expired("Failed to authenticate. API Error: 401 OAuth access token has been revoked."));
        assert!(login_needed("Failed to authenticate. API Error: 401 OAuth access token has been revoked."));
        assert!(login_needed("Not logged in · Please run /login"));
        assert!(!login_needed("error_max_turns"));
    }

    #[test]
    fn an_expired_login_holds_the_turn_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        let (message, _) = s.submit("hello");
        let expired = json!({"type": "result", "subtype": "success", "is_error": true,
                             "result": "Failed to authenticate. API Error: 401 OAuth access token has expired. Re-authenticate to continue."});
        assert!(s.on_claude(&expired).is_empty()); // held: no end yet
        assert_eq!(s.expired.take(), Some(expired.clone()));
        assert_eq!(s.sent, Some(message)); // what goes again
        assert_eq!(s.request, Some(Request::Turn));
        // the retry failing the same way ends the turn, with the way out
        let lines = s.on_claude(&expired);
        assert_eq!(lines.last().unwrap()["outcome"], "failed");
        assert_eq!(uis(&lines).last().unwrap()["text"], "[claude: log in again with `claude auth login` in a terminal]");
        // a new turn may go again
        s.submit("again");
        assert!(s.on_claude(&expired).is_empty());
    }

    /// the harness sends the client's `prompt` once the `turn_end` is in, so a
    /// turn's `usage` must already have gone (MACS's per-turn usage line)
    #[test]
    fn a_turn_s_usage_goes_before_its_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        let usage_then_end = |lines: &[Value]| {
            let usage = lines.iter().position(|l| l["type"] == "ui" && l["event"]["type"] == "usage");
            let end = lines.iter().position(|l| l["type"] == "turn_end");
            usage.is_some() && end == Some(lines.len() - 1) && usage < end
        };
        let result = |subtype: &str, text: &str| json!({"type": "result", "subtype": subtype, "is_error": subtype != "success",
                                                        "result": text, "usage": {"output_tokens": 3}});
        s.submit("answered");
        assert!(usage_then_end(&s.on_claude(&result("success", "ok"))));
        s.submit("failed");
        assert!(usage_then_end(&s.on_claude(&result("error_during_execution", "boom"))));
        s.submit("interrupted");
        s.interrupting = true;
        assert!(usage_then_end(&s.on_claude(&result("error_during_execution", ""))));
        // an expired login: held with neither, then ended (the refresh failed) with both, in order
        s.submit("expired");
        let expired = json!({"type": "result", "subtype": "success", "is_error": true, "result": "OAuth access token has expired"});
        assert!(s.on_claude(&expired).is_empty());
        let mut lines = Vec::new();
        let held = s.expired.take().unwrap();
        s.on_result(&held, &mut lines);
        assert!(usage_then_end(&lines), "{lines:?}");
    }

    /// the stream of one model call: `message_start` (prompt figures), its blocks, `message_delta` (final output), `message_stop`
    fn stream_call(s: &mut Session, id: &str, content: Value, usage: Value, output: i64) -> Vec<Value> {
        let mut lines = Vec::new();
        let mut feed = |event: Value| lines.extend(s.on_claude(&event));
        feed(json!({"type": "stream_event", "event": {"type": "message_start", "message": {"id": id, "model": "claude", "usage": usage}}}));
        feed(json!({"type": "assistant", "message": {"id": id, "model": "claude", "content": content, "usage": usage}}));
        feed(json!({"type": "stream_event", "event": {"type": "message_delta", "usage": {"output_tokens": output}}}));
        feed(json!({"type": "stream_event", "event": {"type": "message_stop"}}));
        lines
    }

    /// a usage line's input, cache read, cache created and output tokens
    type Usage = (Option<i64>, Option<i64>, Option<i64>, Option<i64>);

    fn usages(lines: &[Value]) -> Vec<Usage> {
        uis(lines).iter().filter(|e| e["type"] == "usage")
            .map(|e| (e["input"].as_i64(), e["cache_read"].as_i64(), e["cache_created"].as_i64(), e["output"].as_i64())).collect()
    }

    #[test]
    fn each_model_call_sends_its_own_usage_before_its_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let u = |fresh: i64, read: i64, made: i64| json!({"input_tokens": fresh, "cache_read_input_tokens": read,
                                                           "cache_creation_input_tokens": made, "output_tokens": 1});
        // call 1 wrote the cache, a thinking-only call 2 sends an event and no entry, call 3 reads
        let one = stream_call(&mut s, "m1", json!([{"type": "text", "text": "a"}]), u(5, 0, 900), 40);
        let two = stream_call(&mut s, "m2", json!([{"type": "thinking", "thinking": "hm"}]), u(5, 900, 30), 7);
        let three = stream_call(&mut s, "m3", json!([{"type": "text", "text": "b"}]), u(5, 930, 20), 9);
        assert_eq!(usages(&one), [(Some(905), Some(0), Some(900), Some(40))]); // the final output, from `message_delta`
        assert_eq!(usages(&two), [(Some(935), Some(900), Some(30), Some(7))]);
        assert!(entries(&two).is_empty());
        assert_eq!(usages(&three), [(Some(955), Some(930), Some(20), Some(9))]);
        // the usage comes first, then the entry
        let position = |lines: &[Value], kind: &str| lines.iter().position(|l| l["type"] == kind || l["event"]["type"] == kind);
        assert!(position(&one, "usage") < position(&one, "entry"), "{one:?}");
        // the result adds none of its own: the sum of the events is the turn's
        let end = s.on_claude(&json!({"type": "result", "subtype": "success", "is_error": false, "usage": {"output_tokens": 56}}));
        assert!(usages(&end).is_empty(), "{end:?}");
        assert_eq!(s.usage_sent.len(), 3, "one id per call");
    }

    #[test]
    fn blocks_of_one_message_send_one_usage_and_a_synthetic_reply_none() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let usage = json!({"input_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0});
        let mut lines = s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_start", "message": {"id": "m1", "usage": usage}}}));
        for block in [json!({"type": "thinking", "thinking": "x"}), json!({"type": "text", "text": "y"})] {
            lines.extend(s.on_claude(&json!({"type": "assistant", "message": {"id": "m1", "model": "claude", "content": [block], "usage": usage}})));
        }
        lines.extend(s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_delta", "usage": {"output_tokens": 12}}})));
        lines.extend(s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_stop"}})));
        assert_eq!(usages(&lines), [(Some(105), Some(100), Some(0), Some(12))]);
        let synthetic = s.on_claude(&json!({"type": "assistant", "message": {"id": "x", "model": SYNTHETIC_MODEL, "usage": usage,
                                                                           "content": [{"type": "text", "text": "No response requested."}]}}));
        let after = s.on_claude(&json!({"type": "result", "subtype": "success", "is_error": false}));
        assert!(usages(&synthetic).is_empty() && usages(&after).is_empty());
    }

    #[test]
    fn a_call_split_by_another_event_still_sends_one_usage_with_its_final_output() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let usage = json!({"input_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0, "output_tokens": 3});
        let block = |text: &str| json!({"type": "assistant", "message": {"id": "m1", "model": "claude", "usage": usage,
                                                                         "content": [{"type": "text", "text": text}]}});
        let mut lines = s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_start", "message": {"id": "m1", "usage": usage}}}));
        lines.extend(s.on_claude(&block("a")));
        // a subagent's event between two blocks of the one message ends the reply early
        lines.extend(s.on_claude(&json!({"type": "assistant", "parent_tool_use_id": "t1",
                                         "message": {"id": "sub", "model": "claude", "usage": {}, "content": [{"type": "text", "text": "s"}]}})));
        lines.extend(s.on_claude(&block("b")));
        lines.extend(s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_delta", "usage": {"output_tokens": 329}}})));
        lines.extend(s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_stop"}})));
        assert_eq!(usages(&lines), [(Some(105), Some(100), Some(0), Some(329))], "{lines:?}");
        // a late event of the same message after its stop sends nothing more
        let late = s.on_claude(&block("c"));
        let end = s.on_claude(&json!({"type": "result", "subtype": "success", "is_error": false}));
        assert!(usages(&late).is_empty() && usages(&end).is_empty(), "{late:?} {end:?}");
    }

    /// the events of one model call, a block of text before each of `breaks`, then `message_delta` and `message_stop`
    fn split_call(s: &mut Session, id: &str, breaks: &[Value], outputs: (i64, i64)) -> Vec<Value> {
        let usage = json!({"input_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0, "output_tokens": outputs.0});
        let mut lines = s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_start", "message": {"id": id, "usage": usage}}}));
        for (i, brk) in breaks.iter().enumerate() {
            let text = format!("part {i}");
            lines.extend(s.on_claude(&json!({"type": "assistant", "message": {"id": id, "model": "claude", "usage": usage,
                                                                               "content": [{"type": "text", "text": text}]}})));
            lines.extend(s.on_claude(brk));
        }
        lines.extend(s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_delta", "usage": {"output_tokens": outputs.1}}})));
        lines.extend(s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_stop"}})));
        lines
    }

    fn tool_result() -> Value {
        json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]}})
    }

    #[test]
    fn a_call_split_by_a_tool_result_sends_one_usage_after_the_first_part_and_before_the_last() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        // part 0, a tool result, then part 1 of the same message
        let mut lines = s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_start", "message": {"id": "m1", "usage":
            {"input_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0, "output_tokens": 24}}}}));
        let block = |text: &str| json!({"type": "assistant", "message": {"id": "m1", "model": "claude", "usage": {},
                                                                         "content": [{"type": "text", "text": text}]}});
        lines.extend(s.on_claude(&block("first")));
        lines.extend(s.on_claude(&tool_result()));
        lines.extend(s.on_claude(&block("second")));
        lines.extend(s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_delta", "usage": {"output_tokens": 334}}})));
        lines.extend(s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_stop"}})));
        assert_eq!(usages(&lines), [(Some(105), Some(100), Some(0), Some(334))], "{lines:?}");
        let first = lines.iter().position(|l| l["type"] == "entry").unwrap();
        let usage = lines.iter().position(|l| l["type"] == "ui" && l["event"]["type"] == "usage").unwrap();
        assert!(first < usage, "the first part's entry has no usage of its own: {lines:?}");
        assert!(lines[usage + 1..].iter().any(|l| l["type"] == "entry"), "the usage comes before the last part's entry: {lines:?}");
    }

    #[test]
    fn a_call_in_three_parts_sends_one_usage() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let lines = split_call(&mut s, "m1", &[tool_result(), tool_result(), tool_result()], (24, 334));
        assert_eq!(usages(&lines), [(Some(105), Some(100), Some(0), Some(334))], "{lines:?}");
    }

    #[test]
    fn a_call_whose_last_part_is_empty_sends_its_usage_at_the_stop() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        // a tool result after the last block, then the stop
        let lines = split_call(&mut s, "m1", &[tool_result()], (24, 334));
        assert_eq!(usages(&lines), [(Some(105), Some(100), Some(0), Some(334))], "{lines:?}");
        assert_eq!(lines.last().unwrap()["event"]["type"], "usage", "the usage is the last line, at the stop: {lines:?}");
    }

    #[test]
    fn the_usage_event_takes_the_prompt_figures_of_message_delta_too() {
        let start = json!({"id": "m", "usage": {"input_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0, "output_tokens": 1}});
        let delta = json!({"output_tokens": 40, "cache_read_input_tokens": 90, "cache_creation_input_tokens": 7});
        let line = call_usage(&start, &delta).unwrap();
        assert_eq!(usages(&[line]), [(Some(102), Some(90), Some(7), Some(40))]);
    }

    #[test]
    fn claude_reply_split_names_the_breaking_event_and_only_while_a_call_is_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        assert!(s.reply_split(&tool_result(), false).is_none(), "no reply, no call");
        s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_start", "message": {"id": "m1", "usage": {}}}}));
        s.on_claude(&json!({"type": "assistant", "message": {"id": "m1", "model": "claude", "usage": {},
                                                              "content": [{"type": "text", "text": "a"}]}}));
        let split = s.reply_split(&tool_result(), false).unwrap();
        assert_eq!((split["id"].as_str(), split["type"].as_str(), split["subagent"].as_bool()), (Some("m1"), Some("user"), Some(false)));
        let stop = json!({"type": "stream_event", "event": {"type": "message_stop"}});
        assert!(s.reply_split(&stop, false).is_none());
        assert!(s.reply_split(&tool_result(), true).is_none());
        s.call = None;
        assert!(s.reply_split(&tool_result(), false).is_none(), "no call open");
    }

    #[test]
    fn a_result_that_finds_a_call_open_sends_its_usage_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let usage = json!({"input_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0, "output_tokens": 3});
        s.on_claude(&json!({"type": "stream_event", "event": {"type": "message_start", "message": {"id": "m1", "usage": usage}}}));
        s.on_claude(&json!({"type": "assistant", "message": {"id": "m1", "model": "claude", "usage": usage,
                                                              "content": [{"type": "text", "text": "cut"}]}}));
        let end = s.on_claude(&json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "result": "x",
                                      "usage": {"output_tokens": 9}}));
        assert_eq!(usages(&end), [(Some(105), Some(100), Some(0), Some(3))], "{end:?}");
    }

    #[test]
    fn message_delta_figures_win_over_message_start_s() {
        let start = json!({"id": "m", "usage": {"input_tokens": 5, "cache_read_input_tokens": 100, "cache_creation_input_tokens": 0, "output_tokens": 1}});
        let delta = json!({"output_tokens": 40, "cache_creation_input_tokens": 7});
        let figures = call_figures(&start, &delta);
        assert_eq!((figures["input_tokens"].as_i64(), figures["cache_read_input_tokens"].as_i64(),
                    figures["cache_creation_input_tokens"].as_i64(), figures["output_tokens"].as_i64()),
                   (Some(5), Some(100), Some(7), Some(40)));
        let line = call_entry(&start, &delta, Some(Request::Turn));
        assert_eq!(line["cache_creation_input_tokens"], 7);
    }

    #[test]
    fn a_turn_with_no_call_still_sends_one_usage_from_its_result() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.submit("go");
        let lines = s.on_claude(&json!({"type": "result", "subtype": "error_during_execution", "is_error": true, "result": "boom",
                                        "usage": {"output_tokens": 3}}));
        assert_eq!(usages(&lines), [(None, None, None, Some(3))]);
    }

    #[test]
    fn outside_claude_s_store_names_its_sessions_by_cwd() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("ms/.microspace/claude/work");
        std::fs::create_dir_all(&cwd).unwrap();
        let cwd = std::fs::canonicalize(&cwd).unwrap().to_string_lossy().into_owned();
        assert!(!in_claude_store(&home.path().join(".claude"), &cwd, "abc"));
        let project = home.path().join(".claude/projects").join(project_folder_name(&cwd));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("abc.jsonl"), "").unwrap();
        assert!(in_claude_store(&home.path().join(".claude"), &cwd, "abc"));
    }

    #[test]
    fn a_non_default_accounts_store_is_its_own_folder_never_the_default_one() {
        let home = tempfile::tempdir().unwrap();
        let cwd = std::fs::canonicalize(home.path()).unwrap().to_string_lossy().into_owned();
        let name = project_folder_name(&cwd);
        let other = home.path().join("acct-other");
        let default = home.path().join("acct-default");
        // held by the other account's folder only
        std::fs::create_dir_all(other.join("projects").join(&name)).unwrap();
        std::fs::write(other.join("projects").join(&name).join("abc.jsonl"), "").unwrap();
        assert!(in_claude_store(&other, &cwd, "abc"));
        assert!(!in_claude_store(&default, &cwd, "abc"));
        // and the lost-session check follows the account too
        let convo = home.path().join("convo");
        std::fs::create_dir(&convo).unwrap();
        let (id, _) = session_of(&convo);
        std::fs::write(other.join("projects").join(&name).join(format!("{id}.jsonl")), "").unwrap();
        mark_started(&convo);
        assert_eq!(replace_lost_session(&convo, &other, &cwd), None);
        assert_eq!(replace_lost_session(&convo, &default, &cwd), Some(id));
    }

    #[test]
    fn outside_a_session_lost_from_claude_s_store_is_replaced() {
        let home = tempfile::tempdir().unwrap();
        let convo = home.path().join("convo");
        std::fs::create_dir(&convo).unwrap(); // the harness makes the agent's directory before the core runs
        let cwd = home.path().to_string_lossy().into_owned();
        // a new conversation, and one not yet started: nothing to lose
        let store = home.path().join(".claude");
        assert_eq!(replace_lost_session(&convo, &store, &cwd), None);
        let (id, _) = session_of(&convo);
        assert_eq!(replace_lost_session(&convo, &store, &cwd), None);
        assert_eq!(session_of(&convo), (id.clone(), false));
        // started, and still in the store: kept
        mark_started(&convo);
        let canonical = std::fs::canonicalize(home.path()).unwrap().to_string_lossy().into_owned();
        let project = home.path().join(".claude/projects").join(project_folder_name(&canonical));
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join(format!("{id}.jsonl")), "").unwrap();
        assert_eq!(replace_lost_session(&convo, &store, &cwd), None);
        assert_eq!(session_of(&convo), (id.clone(), true));
        // started, and gone from the store: a fresh, unstarted session
        std::fs::remove_file(project.join(format!("{id}.jsonl"))).unwrap();
        assert_eq!(replace_lost_session(&convo, &store, &cwd), Some(id.clone()));
        let (fresh, started) = session_of(&convo);
        assert!(fresh != id && !started);
    }

    #[test]
    fn the_lost_session_notice_says_whether_the_conversation_was_given() {
        let text = |seeded| lost_session_notice(seeded)["event"]["text"].as_str().unwrap().to_string();
        assert!(text(true).ends_with("started a fresh one, given the conversation so far]"));
        assert!(text(false).ends_with("started a fresh one]"));
        assert_eq!(lost_session_notice(true)["event"]["severity"], "warning");
    }

    fn fake_claude(dir: &Path, reply: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("claude");
        std::fs::write(&path, format!("#!/bin/sh\necho \"$@\" > \"{}/argv\"\nprintf '%s' '{reply}'\n", dir.display())).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn the_login_is_refreshed_by_a_bare_request() {
        let dir = tempfile::tempdir().unwrap();
        let claude = fake_claude(dir.path(), r#"{"type": "result", "is_error": false, "result": "OK"}"#);
        let cwd = dir.path().to_string_lossy().into_owned();
        let acct = Acct::default_in(Path::new("/h"));
        assert_eq!(refresh_login(&args(&["--claude", &claude, "--cwd", &cwd]), &acct), Ok(()));
        let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
        for wanted in ["-p Reply with the word OK.", "--tools  --setting-sources  --strict-mcp-config --no-session-persistence"] {
            assert!(argv.contains(wanted), "{wanted} not in {argv}");
        }
        let revoked = fake_claude(dir.path(), r#"{"type": "result", "is_error": true, "result": "OAuth access token has been revoked."}"#);
        assert_eq!(refresh_login(&args(&["--claude", &revoked, "--cwd", &cwd]), &acct), Err("OAuth access token has been revoked.".into()));
        let garbled = fake_claude(dir.path(), "nope");
        assert_eq!(refresh_login(&args(&["--claude", &garbled, "--cwd", &cwd]), &acct), Err("claude said: nope".into()));
    }

    #[test]
    fn a_compaction_ends_in_a_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = session(dir.path());
        s.begin(Request::Compact);
        let lines = s.on_claude(&json!({"type": "result", "subtype": "success", "is_error": false}));
        assert_eq!(lines.last().unwrap()["type"], "status");
        assert!(s.request.is_none());
    }
}
