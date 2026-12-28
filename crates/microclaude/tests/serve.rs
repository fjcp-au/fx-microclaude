//! fx-microclaude end to end over a fake `claude`: the command line, the core
//! protocol's commands, and Claude going away or deaf. The fake answers by
//! the message it gets, logging its argv, its Claude/proxy env and every
//! line it reads.

use std::io::{BufRead, BufReader, Lines, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_fx-microclaude");

const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys, time
here = os.path.dirname(os.path.abspath(__file__))
def log(entry):
    with open(os.path.join(here, "calls.jsonl"), "a") as f:
        f.write(json.dumps(entry) + "\n")
def say(*events):
    for event in events:
        print(json.dumps(event), flush=True)
log({"argv": sys.argv[1:],
     "env": {k: v for k, v in os.environ.items() if k.startswith(("CLAUDE", "ANTHROPIC_", "HTTP", "MCP_"))}})
print("claude is starting", file=sys.stderr, flush=True)
# the result's usage adds up the turn's calls; the context is the last call's
done = {"type": "result", "subtype": "success", "is_error": False, "usage": {"input_tokens": 900},
        "modelUsage": {"claude-test-1": {"inputTokens": 900}}}
def answer(text):
    return {"type": "assistant", "message": {"content": [{"type": "text", "text": text}], "usage": {"input_tokens": 100}}}
for line in sys.stdin:
    message = json.loads(line)
    log({"in": message})
    if message["type"] == "control_request" and message["request"]["subtype"] == "get_context_usage":
        say({"type": "control_response", "response": {"subtype": "success", "request_id": message["request_id"],
                                                      "response": {"autoCompactThreshold": 1000}}})
        continue
    if os.path.exists(os.path.join(here, "limit")):  # a rate limit event with each answer, and with an interrupt
        say({"type": "rate_limit_event", "rate_limit_info": {"status": "allowed"}})
    if message["type"] == "control_request":
        say({"type": "result", "subtype": "error_during_execution", "is_error": True})
        continue
    text = message["message"]["content"]
    if isinstance(text, list):  # a turn context: the blocks, one per line
        text = "\n".join(block["text"] for block in text)
    if text == "/compact":
        say({"type": "system", "subtype": "status", "status": "compacting"},
            {"type": "system", "subtype": "compact_boundary", "compact_metadata": {"pre_tokens": 100, "post_tokens": 20}},
            {"type": "user", "isSynthetic": True, "message": {"role": "user", "content": "The gist."}},
            {"type": "result", "subtype": "success", "is_error": False})
    elif text == "limited" and not os.path.exists(os.path.join(here, "limited-once")):  # cut by a limit the first time only
        open(os.path.join(here, "limited-once"), "w").close()
        say({"type": "rate_limit_event", "rate_limit_info": {"status": "rejected", "rateLimitType": "five_hour", "resetsAt": 1900000000}},
            {"type": "result", "subtype": "error_during_execution", "is_error": True, "result": "limit reached"})
    elif text == "die":
        sys.exit(3)
    elif text == "deaf":
        os.close(0)
        say(done)
        time.sleep(3)
        sys.exit(0)
    elif text == "slow":
        say(answer("thinking about it"))
    else:
        say({"type": "stream_event", "event": {"type": "message_start", "message": {"id": "msg_1", "model": "claude-test-1",
             "usage": {"input_tokens": 3, "output_tokens": 1, "cache_read_input_tokens": 500, "cache_creation_input_tokens": 60}}}},
            answer("echo: " + text),
            {"type": "stream_event", "event": {"type": "message_delta", "usage": {"output_tokens": 42}}},
            {"type": "stream_event", "event": {"type": "message_stop"}}, done)
"#;

/// a shell Claude: runs under the real seatbelt, where python may not
const SH_CLAUDE: &str = "#!/bin/sh\nwhile read -r line; do\n  echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false}'\ndone\n";

/// a started session's `claude-session` file
fn session_file(id: &str) -> String {
    json!({"format": "mica-claude-session", "version": 1, "id": id, "started": true}).to_string()
}

struct Fx {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Fx {
    fn new(claude: &str) -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for d in ["home", "work", "convo", "run"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("claude"), claude).unwrap();
        std::fs::set_permissions(root.join("claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
        Fx { _dir: dir, root }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).to_string_lossy().into_owned()
    }

    /// the required arguments, Claude given
    fn args(&self) -> Vec<String> {
        ["--conversation", &self.path("convo"), "--socket", &self.path("run/toolbox.sock"), "--relay", &self.path("claude"),
         "--cwd", &self.path("work"), "--effort", "medium", "--claude", &self.path("claude"), "--login-file", &self.path("no-login")]
            .iter().map(|s| s.to_string()).collect()
    }

    fn command(&self, args: &[String]) -> Command {
        let mut command = Command::new(BIN);
        command.args(args).env("HOME", self.path("home")).env("XDG_STATE_HOME", self.path("state")).env("MICA_TOOLBOX_TOKEN", "t")
            .env("FX_LOG_LEVEL", "debug");
        command
    }

    /// the core's plain log (every level: the tests start it at debug)
    fn log(&self) -> String {
        std::fs::read_to_string(self.root.join("state/fx-agents/logs/fx-microclaude/current.log")).unwrap_or_default()
    }

    fn start(&self, extra: &[&str]) -> Core {
        let mut args = self.args();
        args.extend(extra.iter().map(|s| s.to_string()));
        self.start_with(&args)
    }

    fn start_with(&self, args: &[String]) -> Core {
        self.start_with_env(args, &[])
    }

    fn start_with_env(&self, args: &[String], env: &[(&str, &str)]) -> Core {
        let mut child = self.command(args).envs(env.iter().copied())
            .env("CLAUDE_CODE_OAUTH_TOKEN", "leak").env("ANTHROPIC_API_KEY", "leak").env("HTTP_PROXY", "http://elsewhere")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .spawn().unwrap();
        let stdin = child.stdin.take();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Core { child, stdin, lines }
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.join("calls.jsonl")).unwrap_or_default().lines()
            .map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    /// a started Claude session that the fake home's Claude store holds: resumed
    fn resumable(&self, id: &str) {
        std::fs::write(self.root.join("convo/claude-session"), session_file(id)).unwrap();
        let project: String = self.path("work").chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
        let store = self.root.join("home/.claude/projects").join(project);
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join(format!("{id}.jsonl")), "").unwrap();
    }

    /// what the core left in the conversation directory
    fn convo_files(&self) -> Vec<String> {
        std::fs::read_dir(self.root.join("convo")).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }
}

struct Core {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Lines<BufReader<ChildStdout>>,
}

impl Core {
    fn send(&mut self, command: Value) {
        writeln!(self.stdin.as_mut().unwrap(), "{command}").unwrap();
    }

    fn configure(&mut self, compact_at: i64) {
        self.configure_with("S", compact_at);
    }

    fn configure_with(&mut self, system_prompt: &str, compact_at: i64) {
        self.send(json!({"type": "configure", "config": {"provider": null, "system_prompt": system_prompt,
                                                          "compact_at": compact_at, "keep_recent": 10}}));
    }

    /// the lines up to and including the first of type `end`
    fn until(&mut self, end: &str) -> Vec<Value> {
        let mut seen = Vec::new();
        loop {
            let line: Value = serde_json::from_str(&self.lines.next().expect("a line").unwrap()).unwrap();
            let last = line["type"] == end;
            seen.push(line);
            if last {
                return seen;
            }
        }
    }

    /// EOF on its input, and how it exited
    fn close(mut self) -> Option<i32> {
        self.stdin.take();
        self.child.wait().unwrap().code()
    }
}

fn notices(lines: &[Value]) -> Vec<String> {
    lines.iter().filter(|l| l["type"] == "ui" && l["event"]["type"] == "notice")
        .map(|l| l["event"]["text"].as_str().unwrap().to_string()).collect()
}

/// the texts of the assistant entries reported
fn replies(lines: &[Value]) -> Vec<String> {
    lines.iter().filter(|l| l["type"] == "entry" && l["entry"]["kind"] == "assistant")
        .map(|l| l["entry"]["text"].as_str().unwrap().to_string()).collect()
}

fn status(percent: i64) -> Value {
    json!({"percent": percent, "resendable": false, "compacts_at": 1000, "overhead_tokens": 1600})
}

/// a status before Claude has said where it compacts: the window less the reserve
fn status_before(percent: i64, window_less_reserve: i64) -> Value {
    json!({"percent": percent, "resendable": false, "compacts_at": window_less_reserve, "overhead_tokens": 1600})
}

#[test]
fn version() {
    let out = Command::new(BIN).arg("--version").output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap(),
               format!("fx-microclaude {} (microprotocol {}, core protocol {})\n", env!("CARGO_PKG_VERSION"),
                       microprotocol::VERSION, microprotocol::core_wire::CORE_PROTOCOL));
}

#[test]
fn bad_arguments_print_usage() {
    let out = Command::new(BIN).arg("--bogus").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.starts_with("usage: fx-microclaude [--profile]"), "{stderr}");
    assert!(stderr.ends_with("fx-microclaude: unknown argument --bogus\n"), "{stderr}");
}

#[test]
fn check_data_lists_what_it_cannot_read_and_changes_nothing() {
    let fx = Fx::new(FAKE_CLAUDE);
    let convos = fx.root.join("ms/.microspace/convos");
    for (name, text) in [("old", r#"{"format": "mica-claude-session", "version": 0, "id": "x", "started": true}"#),
                         ("new", session_file("y").as_str())] {
        std::fs::create_dir_all(convos.join(name)).unwrap();
        std::fs::write(convos.join(name).join("claude-session"), text).unwrap();
    }
    let ms = fx.path("ms");
    let out = Command::new(BIN).args(["--check-data", &ms]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let lines: Vec<Value> = String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["path"], convos.join("old/claude-session").to_string_lossy().as_ref());
    assert!(lines[0]["reason"].as_str().unwrap().contains("version 0"), "{lines:?}");
    assert!(std::fs::read_to_string(convos.join("old/claude-session")).unwrap().contains("\"version\": 0"));
    // current data prints nothing and exits 0
    std::fs::remove_dir_all(convos.join("old")).unwrap();
    let out = Command::new(BIN).args(["--check-data", &ms]).output().unwrap();
    assert_eq!((out.status.code(), out.stdout.len()), (Some(0), 0), "{out:?}");
}

#[test]
fn check_data_finds_the_same_agents_in_every_store_layout() {
    // the store is `agents/` if it exists, else `convos/`: both names alone, and both together (`agents/` wins)
    let old = r#"{"format": "mica-claude-session", "version": 0, "id": "x", "started": true}"#;
    for (layout, stores, listed) in [("agents only", vec!["agents"], "agents"), ("convos only", vec!["convos"], "convos"),
                                     ("both", vec!["agents", "convos"], "agents")] {
        let fx = Fx::new(FAKE_CLAUDE);
        let dotdir = fx.root.join("ms/.microspace");
        for store in &stores {
            for (name, text) in [("old", old), ("new", session_file("y").as_str())] {
                std::fs::create_dir_all(dotdir.join(store).join(name)).unwrap();
                std::fs::write(dotdir.join(store).join(name).join("claude-session"), text).unwrap();
            }
        }
        if stores.len() > 1 {
            std::fs::remove_file(dotdir.join("convos/old/claude-session")).unwrap(); // only `agents/` may be read
        }
        // a microspace, its dotdir and the store itself all reach the same agents
        for given in [fx.path("ms"), dotdir.to_string_lossy().into_owned(), dotdir.join(listed).to_string_lossy().into_owned()] {
            let out = Command::new(BIN).args(["--check-data", &given]).output().unwrap();
            assert_eq!(out.status.code(), Some(1), "{layout} {given}: {out:?}");
            let lines: Vec<Value> = String::from_utf8(out.stdout).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
            assert_eq!(lines.len(), 1, "{layout} {given}: {lines:?}");
            assert_eq!(lines[0]["path"], dotdir.join(listed).join("old/claude-session").to_string_lossy().as_ref(), "{layout} {given}");
        }
    }
}

#[test]
fn check_data_with_no_paths_works_from_anywhere_and_never_panics() {
    let fx = Fx::new(FAKE_CLAUDE);
    let ms = fx.root.join("ms");
    let convo = ms.join(".microspace/convos/old");
    std::fs::create_dir_all(&convo).unwrap();
    std::fs::write(convo.join("claude-session"), "garbage").unwrap();
    let run = |cwd: &std::path::Path| {
        Command::new(BIN).arg("--check-data").current_dir(cwd).env("HOME", fx.path("home")).env_remove("MICA_MICROSPACE_ROOT").output().unwrap()
    };
    // from a microspace: it lists what is old
    let out = run(&ms);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(String::from_utf8(out.stdout).unwrap().contains("claude-session"));
    // from a plain folder (with folders of its own): nothing to check
    std::fs::create_dir_all(fx.root.join("plain/sub")).unwrap();
    let out = run(&fx.root.join("plain"));
    assert_eq!((out.status.code(), out.stdout.len(), out.stderr.len()), (Some(0), 0, 0), "{out:?}");
    // the microspace named by the environment wins over the cwd
    let out = Command::new(BIN).arg("--check-data").current_dir(fx.root.join("plain")).env("MICA_MICROSPACE_ROOT", &ms).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
}

#[test]
fn an_old_session_file_stops_the_core_and_is_left_alone() {
    let fx = Fx::new(FAKE_CLAUDE);
    let old = r#"{"id": "odd", "started": true}"#;
    std::fs::write(fx.root.join("convo/claude-session"), old).unwrap();
    let mut core = fx.start(&[]);
    let fatal: Value = serde_json::from_str(&core.lines.next().unwrap().unwrap()).unwrap();
    assert_eq!(fatal["type"], "fatal");
    let error = fatal["error"].as_str().unwrap();
    assert!(error.contains("claude-session") && error.contains("fx-agents-install") && error.contains("safe mode"), "{error}");
    assert_eq!(core.child.wait().unwrap().code(), Some(1));
    assert_eq!(std::fs::read_to_string(fx.root.join("convo/claude-session")).unwrap(), old);
    assert!(fx.calls().is_empty(), "claude was started");
}

#[test]
fn an_old_session_log_file_is_ignored_and_left_alone() {
    let fx = Fx::new(FAKE_CLAUDE);
    let log = fx.root.join("session-log.yaml");
    std::fs::write(&log, "log-entry:\n  event: old\n").unwrap();
    let log_arg = log.to_string_lossy().into_owned();
    let mut core = fx.start(&["--no-sandbox", "--session-log", &log_arg]);
    core.configure(1000);
    core.until("ready");
    assert_eq!(core.close(), Some(0));
    assert_eq!(std::fs::read_to_string(&log).unwrap(), "log-entry:\n  event: old\n");
}

#[test]
fn the_ready_claims_the_instructions_feature() {
    // a core claims it only once its turns carry a submit's every field (mitp 8.23.0)
    let fx = Fx::new(FAKE_CLAUDE);
    let mut core = fx.start(&["--no-sandbox"]);
    core.configure(1000);
    let ready = core.until("ready").pop().unwrap();
    // and `compact-account` once a `compact` naming an account is honoured (mitp 8.35.0)
    assert_eq!(ready["features"], serde_json::json!(["instructions", "compact-account"]), "{ready}");
    assert_eq!(core.close(), Some(0));
}

#[test]
fn profile_prints_the_seatbelt_profile() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut args = vec!["--profile".to_string()];
    args.extend(fx.args());
    let out = fx.command(&args).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let profile = String::from_utf8(out.stdout).unwrap();
    assert!(profile.starts_with("(version 1)\n"), "{profile}");
    assert!(profile.contains(&format!("(literal \"{}\")", fx.path("claude"))), "{profile}");
}

#[test]
fn profile_finds_claude_on_path_or_says_it_is_missing() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut args = vec!["--profile".to_string()];
    args.extend(fx.args().into_iter().take(10)); // the required pairs, no --claude
    let out = fx.command(&args).env("PATH", fx.path("")).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8(out.stdout).unwrap().contains(&format!("(subpath \"{}\")", fx.root.display())));

    let out = fx.command(&args).env("PATH", fx.path("work")).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(String::from_utf8(out.stderr).unwrap(),
               "fx-microclaude: claude is not on PATH --- install Claude Code, or pass --claude PATH\n");
}

#[test]
fn a_claude_that_cannot_start_is_fatal() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut core = fx.start(&["--claude", "/no/such/claude", "--no-sandbox"]);
    core.configure(1000);
    let fatal = core.until("fatal");
    assert!(fatal[0]["error"].as_str().unwrap().starts_with("cannot resolve /no/such/claude: "), "{fatal:?}");
    assert_eq!(core.close(), Some(1));
}

#[test]
fn the_core_logs_to_the_state_folder_and_tells_the_relay_its_level() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut args = fx.args();
    args.push("--no-sandbox".into());
    let mut core = fx.start_with_env(&args, &[("FX_LOG_LEVEL", "debug"), ("FX_LOG_AGENT", "micl/engineer")]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));
    let log = std::fs::read_to_string(fx.root.join("state/fx-agents/logs/fx-microclaude/current.log")).unwrap();
    for expected in [" info pid ", " agent micl/engineer ", ": started version=", ": claude started pid=", ": claude ended: ", ": stopped"] {
        assert!(log.contains(expected), "missing {expected:?} in\n{log}");
    }
    // contents are never logged at info or debug
    assert!(!log.contains("echo: hi"), "{log}");
    let mcp: Value = serde_json::from_str(&std::fs::read_to_string(fx.root.join("run/claude-mcp.json")).unwrap()).unwrap();
    assert_eq!(mcp["mcpServers"]["mica"]["args"], json!(["--socket", fx.path("run/toolbox.sock")]));
    assert_eq!(mcp["mcpServers"]["mica"]["env"], json!({"MICA_TOOLBOX_TOKEN": "t", "FX_LOG_LEVEL": "debug", "FX_LOG_AGENT": "micl/engineer"}));
}

/// a claude that ends with status 1 at the planned stop: the log says why
#[test]
fn a_claude_that_ends_badly_at_a_planned_stop_is_logged_with_its_stderr() {
    let fx = Fx::new("#!/bin/sh\nwhile read -r line; do :; done\necho 'boom: the reason' >&2\nexit 1\n");
    let mut args = fx.args();
    args.push("--no-sandbox".into());
    let mut core = fx.start_with(&args);
    core.configure(1000);
    core.until("ready");
    core.close();
    let log = std::fs::read_to_string(fx.root.join("state/fx-agents/logs/fx-microclaude/current.log")).unwrap();
    let line = log.lines().find(|l| l.contains("claude ended: exit status: 1")).unwrap_or_else(|| panic!("{log}"));
    assert!(log[log.find(line).unwrap()..].contains("boom: the reason"), "{log}");
}

/// the events are log lines at their levels, and carry no contents
#[test]
fn the_events_are_logged_at_their_levels_without_contents() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut core = fx.start(&["--no-sandbox"]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "SECRETWORDS"}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));
    let log = fx.log();
    let line_of = |kind: &str| -> String {
        log.lines().find(|l| l.contains(&format!("event: {kind} "))).unwrap_or_else(|| panic!("no {kind} in\n{log}")).to_string()
    };
    let result = line_of("claude-result");
    assert!(result.contains(" info ") && result.contains("\"usage\"") && result.contains("\"duration_ms\""), "{result}");
    assert!(!result.contains("echo: SECRETWORDS") && !result.contains("\"result\""), "{result}");
    assert!(result.contains("\"model\":\"claude-test-1\""), "{result}");
    // one line per model call, at info, with its figures and the final output count
    let call = line_of("claude-call");
    assert!(call.contains(" info ") && call.contains("\"model\":\"claude-test-1\"") && call.contains("\"id\":\"msg_1\""), "{call}");
    assert!(call.contains("\"input_tokens\":3") && call.contains("\"output_tokens\":42") && call.contains("\"request\":\"turn\""), "{call}");
    assert!(call.contains("\"cache_read_input_tokens\":500") && call.contains("\"cache_creation_input_tokens\":60"), "{call}");
    assert!(!call.contains("echo: SECRETWORDS"), "{call}");
    // one start-cache line per Claude process, at info, the first start of this conversation
    assert_eq!(log.lines().filter(|l| l.contains("event: start-cache ")).count(), 1, "{log}");
    let start = line_of("start-cache");
    assert!(start.contains(" info ") && start.contains("\"first\":true"), "{start}");
    let message = line_of("claude-message");
    assert!(message.contains(" debug ") && message.contains("\"bytes\""), "{message}");
    assert!(!log.contains("SECRETWORDS") && !log.contains("echo: SECRETWORDS"), "contents in the log:\n{log}");
}

/// no token reaches the log through the login and account events
#[test]
fn the_login_and_account_events_carry_no_token() {
    const TOKEN: &str = "sk-ant-oat01-LOGINMARKER";
    let fx = Fx::new(FAKE_CLAUDE);
    std::fs::write(fx.root.join("login.json"),
                   json!({"claudeAiOauth": {"accessToken": TOKEN, "refreshToken": "sk-ant-ort01-LOGINMARKER", "expiresAt": 1}}).to_string()).unwrap();
    write_accounts(&fx, "work");
    std::fs::write(fx.root.join("state/fx-agents/claude-accounts.json"), format!("{{not json {TOKEN}")).unwrap();
    let mut args = fx.args();
    let at = args.iter().position(|a| a == "--login-file").unwrap();
    args.drain(at..at + 2);
    args.extend(["--no-sandbox", "--login-file", &fx.path("login.json")].map(String::from));
    let mut core = fx.start_with(&args);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));
    let log = fx.log();
    assert!(log.contains("event: claude-accounts-damaged") && log.contains("event: claude-login-"),
            "the events are there, so the check tests something:\n{log}");
    assert!(!log.contains("LOGINMARKER"), "a token in the log:\n{log}");
}

#[test]
fn an_unknown_log_level_refuses_the_start() {
    let fx = Fx::new(FAKE_CLAUDE);
    let args = fx.args();
    let out = fx.command(&args).env("FX_LOG_LEVEL", "loud").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert!(stderr.contains("FX_LOG_LEVEL") && stderr.contains("loud"), "{stderr}");
}

#[test]
fn the_cage_lets_the_relay_write_its_own_log_folder_only() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fx::new(FAKE_CLAUDE);
    let mut args = vec!["--profile".to_string()];
    args.extend(fx.args());
    let out = fx.command(&args).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let profile = String::from_utf8(out.stdout).unwrap();
    assert!(profile.contains("/logs/fx-nanomcp\")"), "{profile}");
    assert!(!profile.contains("/logs\")"), "{profile}");
    // made before the cage is applied: it can't create `logs/` above it
    let made = fx.root.join("state/fx-agents/logs/fx-nanomcp");
    assert_eq!(std::fs::metadata(made).unwrap().permissions().mode() & 0o777, 0o700);
}

#[test]
fn a_session_through_every_command() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut core = fx.start(&["--no-sandbox", "--model", "haiku", "--proxy-port", "9", "--session-log", &fx.path("log.yaml")]);
    core.send(json!({"type": "submit", "text": "too early"})); // nothing runs before configure
    core.configure(1000);
    // ready names the core protocol this build speaks
    assert_eq!(core.until("ready"), [json!({"type": "ready", "messages": 0, "status": status_before(0, 67_000),
                                            "protocol": microprotocol::core_wire::CORE_PROTOCOL,
                                            "features": [microprotocol::core_wire::FEATURE_INSTRUCTIONS,
                                                         microprotocol::core_wire::FEATURE_COMPACT_ACCOUNT]})]);

    // a `$$` transcript (the agent records it): sent with the next submission
    core.send(json!({"type": "append", "text": "$$ ls"}));
    assert_eq!(core.until("status").last().unwrap()["status"], status_before(0, 67_000));
    core.send(json!({"type": "submit", "text": "hi"}));
    let turn = core.until("turn_end");
    assert_eq!(turn.last().unwrap(), &json!({"type": "turn_end", "outcome": "answered", "status": status(10)}));
    assert!(turn.iter().any(|l| l["event"]["text"] == "echo: $$ ls\n\nhi"), "{turn:?}");
    assert_eq!(replies(&turn), ["echo: $$ ls\n\nhi"]); // reported once, at its `message_stop`

    // a new budget: the same Claude, and the percent stays of where Claude says it compacts
    core.configure(200);
    assert_eq!(core.until("status"), [json!({"type": "status", "status": status(10)})]);

    core.send(json!({"type": "resend"}));
    let resend = core.until("turn_end");
    assert_eq!(notices(&resend), ["[the claude core has nothing to resend --- type your message again]"]);
    assert_eq!(resend.last().unwrap()["outcome"], "failed");

    core.send(json!({"type": "compact"}));
    let compact = core.until("status");
    assert_eq!(notices(&compact), ["Compacting...", "[compacted: 100 → 20 tokens]"]);
    assert_eq!(compact.last().unwrap()["status"], status(2)); // 20 tokens of Claude's 1000
    let compacted: Vec<&Value> = compact.iter().filter(|l| l["type"] == "compacted").collect();
    assert_eq!(compacted, [&json!({"type": "compacted", "summary": "The gist.", "kept": 0, "pre_tokens": 100, "post_tokens": 20})]);

    // a yield and an idle interrupt are no-ops; a running turn's interrupt goes to Claude
    core.send(json!({"type": "yield"}));
    core.send(json!({"type": "interrupt"}));
    core.send(json!({"type": "submit", "text": "slow"}));
    core.send(json!({"type": "interrupt"}));
    let interrupted = core.until("turn_end");
    assert_eq!(interrupted.last().unwrap()["outcome"], "interrupted");
    assert!(notices(&interrupted).contains(&"[interrupted]".to_string()));
    assert_eq!(replies(&interrupted), ["thinking about it"]);
    assert_eq!(core.close(), Some(0));

    let calls = fx.calls();
    let argv: Vec<&str> = calls[0]["argv"].as_array().unwrap().iter().map(|a| a.as_str().unwrap()).collect();
    assert!(argv.windows(2).any(|w| w == ["--model", "haiku"]), "{argv:?}");
    assert!(argv.windows(2).any(|w| w == ["--effort", "medium"]), "{argv:?}");
    // Claude's own variables and the inherited proxy are scrubbed; ours and the session proxy are set
    // (Claude's scratch dir is the core's temp dir, which Claude would otherwise hardcode under /tmp)
    assert_eq!(calls[0]["env"], json!({"CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1", "CLAUDE_CODE_MAX_OUTPUT_TOKENS": "32000",
                                       "CLAUDE_CODE_AUTO_COMPACT_WINDOW": "100000",
                                       "CLAUDE_CODE_MCP_AUTO_BACKGROUND_MS": "0",
                                       "CLAUDE_CODE_TMPDIR": std::env::temp_dir().to_string_lossy(),
                                       "HTTPS_PROXY": "http://127.0.0.1:9", "HTTP_PROXY": "http://127.0.0.1:9",
                                       "MCP_CONNECTION_NONBLOCKING": "0", "MCP_CONNECT_TIMEOUT_MS": "30000"}));
    // our one MCP server; no server-level alwaysLoad (the tools carry their own `_meta`, the rest are deferred)
    let mcp: Value = serde_json::from_str(&std::fs::read_to_string(fx.root.join("run/claude-mcp.json")).unwrap()).unwrap();
    assert!(mcp["mcpServers"]["mica"].get("alwaysLoad").is_none(), "{mcp}");
    assert_eq!(mcp["mcpServers"]["mica"]["args"], json!(["--socket", fx.path("run/toolbox.sock")]));
    let sent: Vec<&Value> = calls[2..].iter().map(|c| &c["in"]).collect(); // [1] is the context question
    assert_eq!(sent.iter().map(|m| m["type"].as_str().unwrap()).collect::<Vec<_>>(), ["user", "user", "user", "control_request"]);
    assert_eq!(sent[1]["message"]["content"], "/compact");
    assert_eq!(sent[3], &json!({"type": "control_request", "request_id": "mica-2", "request": {"subtype": "interrupt"}}));

    assert!(argv.contains(&"--include-partial-messages"), "{argv:?}");
    assert_eq!(fx.convo_files(), ["claude-session", "claude-start-cache"]); // the agent keeps the record, and the last start's hashes
    let log = fx.log();
    assert!(log.contains("event: claude-stderr") && log.contains("claude is starting"), "Claude's stderr is logged:\n{log}");
}

#[test]
fn a_new_system_prompt_restarts_claude_on_the_same_session() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut core = fx.start(&["--no-sandbox", "--session-log", &fx.path("log.yaml")]);
    core.configure_with("S", 1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    core.until("turn_end");
    core.configure_with("S", 1000); // the same prompt: the same Claude
    core.until("status");
    core.configure_with("T", 1000);
    // the new Claude has not yet said where it compacts: the window less the reserve; then it answers
    assert_eq!(core.until("status"), [json!({"type": "status", "status": status_before(0, 67_000)})]);
    assert_eq!(core.until("status"), [json!({"type": "status", "status": status(10)})]);
    core.send(json!({"type": "submit", "text": "again"}));
    assert!(core.until("turn_end").iter().any(|l| l["event"]["text"] == "echo: again"));
    core.configure_with("T", 50_000); // the same window (Claude Code's floor): the same Claude
    core.until("status");
    core.configure_with("T", 200_000); // a new window: a new Claude
    assert_eq!(core.until("status"), [json!({"type": "status", "status": status_before(0, 167_000)})]);
    assert_eq!(core.close(), Some(0));

    let calls = fx.calls();
    let starts: Vec<Vec<String>> = calls.iter().filter_map(|c| c["argv"].as_array().cloned())
        .map(|a| a.iter().map(|s| s.as_str().unwrap().to_string()).collect()).collect();
    assert_eq!(starts.len(), 3, "{starts:?}");
    let windows: Vec<&Value> = calls.iter().filter(|c| c.get("env").is_some()).map(|c| &c["env"]["CLAUDE_CODE_AUTO_COMPACT_WINDOW"]).collect();
    assert_eq!(windows, ["100000", "100000", "200000"]);
    let flag = |argv: &[String], name: &str| argv.windows(2).find(|w| w[0] == name).map(|w| w[1].clone());
    // the harness's prompt, then the fixed note: ignore Claude Code's own directory
    let prompt = |argv: &[String]| flag(argv, "--system-prompt").unwrap();
    assert!(prompt(&starts[0]).starts_with("S\n\n# Working directory\n\n"), "{}", prompt(&starts[0]));
    assert!(prompt(&starts[1]).starts_with("T\n\n# Working directory\n\n"), "{}", prompt(&starts[1]));
    assert_eq!(prompt(&starts[0])[1..], prompt(&starts[1])[1..], "the note is fixed");
    assert!(prompt(&starts[0]).contains("`# Environment update` blocks") && prompt(&starts[0]).contains("`[cwd: …]` line"));
    assert_eq!(flag(&starts[1], "--resume"), flag(&starts[0], "--session-id")); // the same session, resumed
    assert_eq!(flag(&starts[1], "--system-prompt-snapshot").as_deref(), Some("off")); // ... with T, not the snapshot of S
    let log = fx.log();
    assert_eq!(log.matches("event: claude-config-changed").count(), 2, "{log}");
    assert_eq!(log.matches("event: claude-session").count(), 3, "{log}");
}

#[test]
fn a_conversation_begun_under_the_micro_core_is_given_to_claude() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut core = fx.start(&["--no-sandbox"]);
    core.send(json!({"type": "load", "entries": "garbled"})); // logged and passed over
    core.send(json!({"type": "load", "entries": [
        {"kind": "session", "seq": 1, "at": "a", "core": "micro"},
        {"kind": "user", "seq": 2, "at": "a", "text": "hi"},
        {"kind": "assistant", "seq": 3, "at": "a", "text": "hello"}]}));
    core.configure(1000);
    assert_eq!(core.until("ready")[0]["messages"], 2);
    core.send(json!({"type": "submit", "text": "and now?"}));
    core.until("turn_end");
    core.send(json!({"type": "submit", "text": "next"}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));
    let sent: Vec<String> = fx.calls().iter().filter_map(|c| c["in"]["message"]["content"].as_str().map(String::from)).collect();
    assert!(sent[0].starts_with("[This conversation began before this Claude Code session"), "{sent:?}");
    assert!(sent[0].ends_with("Human: hi\n\nAI: hello\n\n[End of the conversation so far. The new message follows.]\n\nand now?"),
            "{sent:?}");
    assert_eq!(sent[1], "next"); // once
}

#[test]
fn outside_a_resumed_claude_is_caught_up_on_another_core_s_turns() {
    let fx = Fx::new(FAKE_CLAUDE);
    fx.resumable("kept");
    let mut core = fx.start(&["--no-sandbox", "--session-log", &fx.path("log.yaml")]);
    core.send(json!({"type": "load", "entries": [
        {"kind": "session", "seq": 1, "at": "a", "core": "claude", "provider": "claude-code"},
        {"kind": "user", "seq": 2, "at": "a", "text": "hi"},
        {"kind": "assistant", "seq": 3, "at": "a", "text": "hello"},
        {"kind": "session", "seq": 4, "at": "a", "core": "micro", "provider": "anthropic-opus"},
        {"kind": "user", "seq": 5, "at": "a", "text": "meanwhile"},
        {"kind": "assistant", "seq": 6, "at": "a", "text": "noted"},
        {"kind": "session", "seq": 7, "at": "a", "core": "claude", "provider": "claude-code"}]}));
    core.configure(1000);
    assert_eq!(core.until("ready")[0]["messages"], 4);
    core.send(json!({"type": "submit", "text": "and now?"}));
    core.until("turn_end");
    core.send(json!({"type": "submit", "text": "next"}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));

    let calls = fx.calls();
    let argv: Vec<&str> = calls[0]["argv"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    assert_eq!(argv[argv.iter().position(|a| *a == "--resume").unwrap() + 1], "kept");
    let sent: Vec<String> = calls.iter().filter_map(|c| c["in"]["message"]["content"].as_str().map(String::from)).collect();
    assert_eq!(sent[0], "[While this Claude Code session was away, the conversation went on under anthropic-opus, which you have \
                         not seen. What happened there:]\n\nHuman: meanwhile\n\nAI: noted\n\n\
                         [End of what happened under anthropic-opus. The new message follows.]\n\nand now?");
    assert_eq!(sent[1], "next"); // once
    let log = fx.log();
    assert!(log.contains("event: claude-caught-up") && log.contains("\"entries\":4"), "{log}");
}

#[test]
fn outside_a_plain_resume_gives_claude_only_the_new_message() {
    let fx = Fx::new(FAKE_CLAUDE);
    fx.resumable("kept");
    let mut core = fx.start(&["--no-sandbox", "--session-log", &fx.path("log.yaml")]);
    core.send(json!({"type": "load", "entries": [
        {"kind": "session", "seq": 1, "at": "a", "core": "claude", "provider": "claude-code"},
        {"kind": "user", "seq": 2, "at": "a", "text": "hi"},
        {"kind": "assistant", "seq": 3, "at": "a", "text": "hello"},
        {"kind": "session", "seq": 4, "at": "a", "core": "claude", "provider": "claude-code"}]}));
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "and now?"}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));
    let sent: Vec<String> = fx.calls().iter().filter_map(|c| c["in"]["message"]["content"].as_str().map(String::from)).collect();
    assert_eq!(sent, ["and now?"]);
    let log = fx.log();
    assert!(log.contains("event: claude-session "), "the log has the core's lines at all:\n{log}");
    assert!(!log.contains("claude-caught-up") && !log.contains("claude-seeded"), "{log}");
}

#[test]
fn a_turn_context_goes_to_claude_as_a_second_text_block() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut core = fx.start(&["--no-sandbox", "--session-log", &fx.path("log.yaml")]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi", "context": "[now: 1]\n[cwd: $/]"}));
    core.until("turn_end");
    core.send(json!({"type": "submit", "text": "plain"}));
    core.until("turn_end");
    // the harness's own line (mitp 5.17.0): one block, the line first, and no text block of the human's
    core.send(json!({"type": "submit", "text": "check your macromail", "context": "[now: 2]", "origin": "mail"}));
    core.until("turn_end");
    // an origin that is not the harness's (a starter's task) keeps the human's block
    core.send(json!({"type": "submit", "text": "task", "context": "[now: 3]", "origin": "agent"}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));
    let sent: Vec<Value> = fx.calls().iter().filter_map(|c| c["in"]["message"].as_object().map(|m| m["content"].clone())).collect();
    assert_eq!(sent, [json!([{"type": "text", "text": "hi"},
                             {"type": "text", "text": "\n<turn-context>\n[now: 1]\n[cwd: $/]\n</turn-context>"}]),
                      json!("plain"),
                      json!([{"type": "text", "text": "<turn-context>\n[harness: check your macromail]\n[now: 2]\n</turn-context>"}]),
                      json!([{"type": "text", "text": "task"},
                             {"type": "text", "text": "\n<turn-context>\n[now: 3]\n</turn-context>"}])]);
}

#[test]
fn a_submit_with_direct_output_reaches_claude_inside_the_turn_context_block() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut core = fx.start(&["--no-sandbox", "--session-log", &fx.path("log.yaml")]);
    core.configure(1000);
    core.until("ready");
    let copy = json!({"call": "toolu_1", "tool": "run-shell", "id": "k3f9q2c1", "text": "ok\n"});
    core.send(json!({"type": "submit", "text": "hi", "context": "[now: 1]", "direct_output": [copy]}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));
    let sent: Vec<Value> = fx.calls().iter().filter_map(|c| c["in"]["message"].as_object().map(|m| m["content"].clone())).collect();
    assert_eq!(sent.len(), 1);
    let block = sent[0][1]["text"].as_str().unwrap();
    assert!(block.starts_with("\n<turn-context>\n[now: 1]\n[direct output of run-shell, call toolu_1, block k3f9q2c1:"), "{block}");
    assert!(block.contains("<direct-output call=\"toolu_1\" id=\"k3f9q2c1\">\nok\n\n</direct-output id=\"k3f9q2c1\">"), "{block}");
    assert!(block.ends_with("</turn-context>"), "{block}");
}

#[test]
fn a_session_gone_from_claude_s_store_starts_fresh_and_seeded() {
    let fx = Fx::new(FAKE_CLAUDE);
    // started, but the fake home's ~/.claude/projects/ holds nothing: moved or wiped
    std::fs::write(fx.root.join("convo/claude-session"), session_file("gone")).unwrap();
    let mut core = fx.start(&["--no-sandbox", "--session-log", &fx.path("log.yaml")]);
    core.send(json!({"type": "load", "entries": [
        {"kind": "session", "seq": 1, "at": "a", "core": "claude"},
        {"kind": "user", "seq": 2, "at": "a", "text": "hi"},
        {"kind": "assistant", "seq": 3, "at": "a", "text": "hello"}]}));
    core.configure(1000);
    let started = core.until("ready");
    assert!(notices(&started).iter().any(|n| n.contains("no longer has this conversation's session")
                                               && n.ends_with("given the conversation so far]")), "{started:?}");
    core.send(json!({"type": "submit", "text": "and now?"}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));

    let calls = fx.calls();
    let argv: Vec<&str> = calls[0]["argv"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
    assert!(!argv.contains(&"--resume") && !argv.contains(&"gone"), "{argv:?}");
    let fresh = argv[argv.iter().position(|a| *a == "--session-id").unwrap() + 1];
    let file: Value = serde_json::from_str(&std::fs::read_to_string(fx.root.join("convo/claude-session")).unwrap()).unwrap();
    assert_eq!(file["id"], fresh);
    let sent = calls[2]["in"]["message"]["content"].as_str().unwrap(); // after the context question
    assert!(sent.contains("Human: hi\n\nAI: hello") && sent.ends_with("and now?"), "{sent}");
    let log = fx.log();
    assert!(log.contains("event: claude-session-lost"), "{log}");
}

#[test]
fn claude_exiting_mid_turn_ends_the_turn_and_the_core() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut core = fx.start(&["--no-sandbox"]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "die"}));
    let lines = core.until("fatal");
    assert_eq!(notices(&lines), ["[claude exited mid-turn]"]);
    assert_eq!(lines[lines.len() - 2], json!({"type": "turn_end", "outcome": "failed", "status": status(0)}));
    assert_eq!(lines.last().unwrap()["error"], "claude exited (exit status: 3)");
    assert_eq!(core.close(), Some(1));
    // the log says so at error, with Claude's last stderr lines (a break in the text is written `\n`), then critical
    let log = std::fs::read_to_string(fx.root.join("state/fx-agents/logs/fx-microclaude/current.log")).unwrap();
    let error = log.lines().find(|l| l.contains(" error pid ")).unwrap_or_else(|| panic!("no error line in\n{log}"));
    assert!(error.contains("claude exited unexpectedly: exit status: 3; its last stderr lines:\\nclaude is starting"), "{error}");
    assert!(log.lines().any(|l| l.contains(" critical pid ") && l.contains("stopping: claude exited (exit status: 3)")), "{log}");
}

#[test]
fn claude_no_longer_reading_is_fatal() {
    let fx = Fx::new(FAKE_CLAUDE);
    let mut core = fx.start(&["--no-sandbox"]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "deaf"}));
    assert_eq!(core.until("turn_end").last().unwrap()["outcome"], "answered");
    core.send(json!({"type": "submit", "text": "hello?"}));
    assert_eq!(core.until("fatal").last().unwrap()["error"], "claude stopped reading its input");
    assert_eq!(core.close(), Some(1));
}

/// the cores stay out of the config chain: the harness hands them what they
/// need. Each of the four tier files is a FIFO, held open for writing by a
/// thread of its own, so a core that opened one, even only to read and
/// ignore it, wakes that thread before the test does
#[test]
fn the_core_opens_no_config_file() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    let fx = Fx::new(FAKE_CLAUDE);
    let config = fx.root.join("home/.config/fx-microagent");
    let dotdir = fx.root.join("work/.microspace");
    let tiers = [config.join("config.toml"), config.join("config.local.toml"),
                 dotdir.join("config.toml"), dotdir.join("config.local.toml")];
    for tier in &tiers {
        std::fs::create_dir_all(tier.parent().unwrap()).unwrap();
        assert!(Command::new("mkfifo").arg(tier).status().unwrap().success());
    }
    let done = Arc::new(AtomicBool::new(false));
    let watchers: Vec<_> = tiers.iter().cloned().map(|tier| {
        let done = Arc::clone(&done);
        // opening a FIFO to write waits for a reader: the core, or the test once it is done
        std::thread::spawn(move || {
            let _writer = std::fs::OpenOptions::new().write(true).open(&tier).unwrap();
            (tier, done.load(Ordering::SeqCst))
        })
    }).collect();

    let mut args = fx.args();
    args.push("--no-sandbox".into());
    let mut child = fx.command(&args)
        .env("XDG_CONFIG_HOME", fx.path("home/.config")).env("MICA_MICROSPACE_ROOT", fx.path("work"))
        .env("MICA_MICROSPACE_DOTDIR", dotdir.to_string_lossy().as_ref()).current_dir(fx.path("work"))
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let stdin = child.stdin.take();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut core = Core { child, stdin, lines };
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    assert_eq!(core.until("turn_end").last().unwrap()["outcome"], "answered");
    assert_eq!(core.close(), Some(0));

    done.store(true, Ordering::SeqCst);
    // read and write at once: never waits, whether its watcher is still waiting or long gone
    for tier in &tiers {
        drop(std::fs::OpenOptions::new().read(true).write(true).open(tier).unwrap());
    }
    for watcher in watchers {
        let (tier, after_the_core) = watcher.join().unwrap();
        assert!(after_the_core, "the core opened {}", tier.display());
    }
}

// outside the sandbox: the core nests sandbox-exec, which the sandbox refuses (docs/testing.md)
//
// This is also the start test of the shipped binary (122617): the built core, started with the arguments
// the harness gives it (fx-microharness `crates/microharness-core/src/cores/link.rs:208` and `:225`), under
// the real seatbelt, says ready, answers a turn and exits 0 on EOF. The core reads no config file
// (`the_core_opens_no_config_file`), so there is no config fixture to keep current
#[test]
fn outside_claude_runs_in_the_seatbelt() {
    let fx = Fx::new(SH_CLAUDE);
    // --proxy-port and --model as the harness always passes them: the port changes the seatbelt profile
    let mut core = fx.start(&["--proxy-port", "9", "--model", "haiku"]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    assert_eq!(core.until("turn_end").last().unwrap()["outcome"], "answered");
    assert_eq!(core.close(), Some(0));
}

/// the usage endpoint's answer through a fake curl: figures only, the token on the fake's stdin and nowhere else
#[test]
fn the_extra_usage_spend_is_fetched_once_and_sent_by_every_core() {
    const MARKER: &str = "sk-ant-oat01-SERVETESTMARKER";
    let fx = Fx::new(FAKE_CLAUDE);
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    let expires = i64::try_from(now_ms).unwrap() + 24 * 3_600_000;
    std::fs::write(fx.root.join("login.json"), json!({"claudeAiOauth": {"accessToken": MARKER, "expiresAt": expires}}).to_string()).unwrap();
    std::fs::write(fx.root.join("answer"), "HTTP/2 200\r\ncontent-type: application/json\r\n\r\n{\"spend\": {\"enabled\": true, \
        \"used\": {\"amount_minor\": 541, \"currency\": \"USD\", \"exponent\": 2}, \"limit\": null, \"severity\": \"normal\"}}").unwrap();
    std::fs::write(fx.root.join("curl"), "#!/bin/sh\nd=\"$(dirname \"$0\")\"\n/bin/cat > \"$d/stdin\"\necho x >> \"$d/runs\"\n/bin/cat \"$d/answer\"\n").unwrap();
    std::fs::set_permissions(fx.root.join("curl"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let extra = ["--no-sandbox", "--login-file", &fx.path("login.json"), "--curl", &fx.path("curl"), "--session-log", &fx.path("log.yaml")];

    let spend_of = |core: &mut Core| -> Value {
        core.configure(1000);
        for _ in 0..50 {
            let line: Value = serde_json::from_str(&core.lines.next().expect("a line").unwrap()).unwrap();
            assert!(!line.to_string().contains("MARKER"), "{line}");
            if line["type"] == "ui" && line["event"]["type"] == "usage-spend" {
                return line["event"].clone();
            }
        }
        panic!("no usage-spend");
    };
    let mut first = fx.start(&extra);
    let event = spend_of(&mut first);
    assert_eq!((event["source"].clone(), event["enabled"].clone(), event["capped"].clone(), event["severity"].clone()),
               (json!("claude-subscription"), json!(true), json!(false), json!("normal")));
    assert_eq!(event["used"], json!({"amount_minor": 541, "currency": "USD", "exponent": 2}));
    assert!(event.get("failed_at").is_none() && event.get("limit").is_none() && event.get("balance").is_none());
    assert!(event["fetched_at"].as_i64().unwrap() > 1_700_000_000);
    first.close();

    // the cache is figures and times, and a second core sends them without fetching again
    let cache = std::fs::read_to_string(fx.root.join("state/fx-agents/usage-spend.json")).unwrap();
    assert!(!cache.contains("MARKER") && cache.contains("next_after"), "{cache}");
    let mut second = fx.start(&extra);
    assert_eq!(spend_of(&mut second), event);
    second.close();
    assert_eq!(std::fs::read_to_string(fx.root.join("runs")).unwrap().lines().count(), 1);
    assert!(std::fs::read_to_string(fx.root.join("stdin")).unwrap().contains(&format!("Bearer {MARKER}")));
    let log = fx.log();
    assert!(log.contains("claude-usage-spend") && !log.contains("MARKER"), "{log}");
}

/// the account record, as the harness's account commands would write it
fn write_accounts(fx: &Fx, active: &str) {
    let dir = fx.root.join("state/fx-agents");
    std::fs::create_dir_all(&dir).unwrap();
    let home = fx.path("home");
    std::fs::write(dir.join("claude-accounts.json"), json!({"active": active, "accounts": {
        "default": {"dir": format!("{home}/.claude")},
        "work": {"dir": format!("{home}/.claude-work"), "email": "w@x"}}}).to_string()).unwrap();
}

#[test]
fn claude_runs_under_the_active_account_and_follows_a_switch_between_turns() {
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    let mut core = fx.start(&["--no-sandbox", "--session-log", &fx.path("log.yaml")]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    assert!(core.until("turn_end").iter().any(|l| l["event"]["text"] == "echo: hi"));

    // a switch to the default account: the next turn runs on a new Claude, on the same session, with no config directory
    write_accounts(&fx, "default");
    core.send(json!({"type": "submit", "text": "again"}));
    let lines = core.until("turn_end");
    assert!(lines.iter().any(|l| l["event"]["text"] == "echo: again"), "{lines:?}");
    assert!(notices(&lines).iter().any(|n| n.contains("switching from account work to default")), "{lines:?}");

    // no switch, no restart
    core.send(json!({"type": "submit", "text": "third"}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));

    let calls = fx.calls();
    let starts: Vec<&Value> = calls.iter().filter(|c| c.get("env").is_some()).collect();
    assert_eq!(starts.len(), 2, "{calls:?}");
    assert_eq!(starts[0]["env"]["CLAUDE_CONFIG_DIR"], fx.path("home") + "/.claude-work");
    assert!(starts[1]["env"].get("CLAUDE_CONFIG_DIR").is_none(), "{:?}", starts[1]);
    let flag = |call: &Value, name: &str| {
        let argv: Vec<&str> = call["argv"].as_array().unwrap().iter().map(|s| s.as_str().unwrap()).collect();
        argv.windows(2).find(|w| w[0] == name).map(|w| w[1].to_string())
    };
    assert_eq!(flag(starts[1], "--resume"), flag(starts[0], "--session-id"));
    let log = fx.log();
    assert_eq!(log.matches("event: claude-account-switch").count(), 1, "{log}");
}

#[test]
fn a_compact_right_after_a_switch_runs_claude_under_the_new_account() {
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    let mut core = fx.start(&["--no-sandbox"]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    core.until("turn_end");

    // the switch comes before any message: the compact that follows runs on the new account
    write_accounts(&fx, "default");
    core.send(json!({"type": "compact"}));
    let lines = core.until("status");
    assert!(notices(&lines).iter().any(|n| n.contains("switching from account work to default")), "{lines:?}");
    assert!(lines.iter().any(|l| l["type"] == "compacted"), "{lines:?}");
    assert_eq!(core.close(), Some(0));

    let calls = fx.calls();
    let starts: Vec<&Value> = calls.iter().filter(|c| c.get("env").is_some()).collect();
    assert_eq!(starts.len(), 2, "{calls:?}");
    assert_eq!(starts[0]["env"]["CLAUDE_CONFIG_DIR"], fx.path("home") + "/.claude-work");
    assert!(starts[1]["env"].get("CLAUDE_CONFIG_DIR").is_none(), "{:?}", starts[1]);
    // the /compact went to the second Claude, the one on the new account
    let second = calls.iter().rposition(|c| c.get("env").is_some()).unwrap();
    assert!(calls[second + 1..].iter().any(|c| c["in"]["message"]["content"] == "/compact"), "{calls:?}");
}

#[test]
fn a_compact_naming_the_running_account_ignores_a_switch_and_compacts_warm() {
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    let mut core = fx.start(&["--no-sandbox"]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    core.until("turn_end");

    // the record now says `default`, but the compact names `work`: no read of `active`, no respawn
    write_accounts(&fx, "default");
    core.send(json!({"type": "compact", "account": "work"}));
    let lines = core.until("status");
    assert!(!notices(&lines).iter().any(|n| n.contains("switching")), "{lines:?}");
    assert!(lines.iter().any(|l| l["type"] == "compacted"), "{lines:?}");
    assert_eq!(core.close(), Some(0));
    let calls = fx.calls();
    assert_eq!(calls.iter().filter(|c| c.get("env").is_some()).count(), 1, "{calls:?}");
    assert!(calls.iter().any(|c| c["in"]["message"]["content"] == "/compact"), "{calls:?}");
}

#[test]
fn a_compact_naming_another_account_fails_with_no_compacted_and_no_respawn() {
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    let mut core = fx.start(&["--no-sandbox"]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    core.until("turn_end");

    core.send(json!({"type": "compact", "account": "default"}));
    let lines = core.until("status");
    assert!(!lines.iter().any(|l| l["type"] == "compacted"), "{lines:?}");
    assert!(notices(&lines).iter().any(|n| n.contains("not compacting")), "{lines:?}");
    assert_eq!(core.close(), Some(0));
    let calls = fx.calls();
    assert_eq!(calls.iter().filter(|c| c.get("env").is_some()).count(), 1, "{calls:?}");
    assert!(!calls.iter().any(|c| c["in"]["message"]["content"] == "/compact"), "{calls:?}");
}

#[test]
fn a_resend_after_a_limit_and_a_switch_runs_the_cut_turn_under_the_new_account() {
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    let mut core = fx.start(&["--no-sandbox"]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "limited"}));
    let cut = core.until("turn_end");
    let end = cut.last().unwrap();
    assert_eq!(end["outcome"], "failed", "{cut:?}");
    assert_eq!(end["status"]["resendable"], true, "{cut:?}");

    // the account is switched while the agent is held: the resend runs the same turn on the new account
    write_accounts(&fx, "default");
    core.send(json!({"type": "resend"}));
    let lines = core.until("turn_end");
    assert!(notices(&lines).iter().any(|n| n.contains("switching from account work to default")), "{lines:?}");
    assert!(lines.iter().any(|l| l["event"]["text"] == "echo: limited"), "{lines:?}");
    let end = lines.last().unwrap();
    assert_eq!(end["outcome"], "answered", "{lines:?}");
    assert_eq!(end["status"]["resendable"], false, "{lines:?}");
    assert_eq!(core.close(), Some(0));

    let calls = fx.calls();
    let starts: Vec<&Value> = calls.iter().filter(|c| c.get("env").is_some()).collect();
    assert_eq!(starts.len(), 2, "{calls:?}");
    assert!(starts[1]["env"].get("CLAUDE_CONFIG_DIR").is_none(), "{:?}", starts[1]);
}

#[test]
fn a_compact_with_no_switch_keeps_the_same_claude() {
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    let mut core = fx.start(&["--no-sandbox"]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    core.until("turn_end");
    core.send(json!({"type": "compact"}));
    let lines = core.until("status");
    assert!(lines.iter().any(|l| l["type"] == "compacted"), "{lines:?}");
    assert!(!notices(&lines).iter().any(|n| n.contains("switching")), "{lines:?}");
    assert_eq!(core.close(), Some(0));
    let calls = fx.calls();
    assert_eq!(calls.iter().filter(|c| c.get("env").is_some()).count(), 1, "{calls:?}");
}

#[test]
fn a_turn_in_flight_at_a_switch_finishes_under_the_old_account_and_its_figures_file_there() {
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    std::fs::write(fx.root.join("limit"), "").unwrap();
    let mut core = fx.start(&["--no-sandbox"]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "slow"}));
    // the turn is under way once Claude's rate limit event for it has come
    let mut first = Vec::new();
    while !first.iter().any(|l: &Value| l["type"] == "ui" && l["event"]["type"] == "usage-limits") {
        first.push(serde_json::from_str::<Value>(&core.lines.next().expect("a line").unwrap()).unwrap());
    }
    write_accounts(&fx, "default"); // the switch comes while the turn runs
    core.send(json!({"type": "interrupt"}));
    first.extend(core.until("turn_end"));
    let account_of = |lines: &[Value]| -> Vec<Value> {
        lines.iter().filter(|l| l["type"] == "ui" && l["event"]["type"] == "usage-limits").map(|l| l["event"]["account"].clone()).collect()
    };
    let accounts = account_of(&first);
    assert!(!accounts.is_empty() && accounts.iter().all(|a| a == "work"), "{first:?}");
    assert!(!notices(&first).iter().any(|n| n.contains("switching")), "{first:?}");

    // the next turn is the switch, and its figures are the new account's
    core.send(json!({"type": "submit", "text": "after"}));
    let second = core.until("turn_end");
    assert!(notices(&second).iter().any(|n| n.contains("switching from account work to default")), "{second:?}");
    assert_eq!(account_of(&second), [json!("default")], "{second:?}");
    assert_eq!(core.close(), Some(0));
    let calls = fx.calls();
    assert_eq!(calls.iter().filter(|c| c.get("env").is_some()).count(), 2, "{calls:?}");
}

#[test]
fn a_damaged_account_record_runs_claude_under_the_default_account() {
    let fx = Fx::new(FAKE_CLAUDE);
    std::fs::create_dir_all(fx.root.join("state/fx-agents")).unwrap();
    std::fs::write(fx.root.join("state/fx-agents/claude-accounts.json"), "{not json").unwrap();
    let mut core = fx.start(&["--no-sandbox", "--session-log", &fx.path("log.yaml")]);
    core.configure(1000);
    let mut lines = core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    lines.extend(core.until("turn_end"));
    core.send(json!({"type": "submit", "text": "again"}));
    lines.extend(core.until("turn_end"));
    assert_eq!(core.close(), Some(0));
    let calls = fx.calls();
    let start = calls.iter().find(|c| c.get("env").is_some()).unwrap();
    assert!(start["env"].get("CLAUDE_CONFIG_DIR").is_none(), "{start:?}");
    // not silent: one warning, and one log entry, however many turns follow
    let warnings: Vec<String> = notices(&lines).into_iter().filter(|n| n.contains("account record is damaged")).collect();
    assert_eq!(warnings.len(), 1, "{lines:?}");
    let log = fx.log();
    assert_eq!(log.matches("event: claude-accounts-damaged").count(), 1, "{log}");
}

/// another account's login is read from its directory, for the usage fetch alone: never into the log, the argv or the wire
#[test]
fn the_login_of_another_account_reaches_only_the_usage_fetch() {
    const MARKER: &str = "sk-ant-oat01-ACCOUNTMARKER";
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    let expires = i64::try_from(now_ms).unwrap() + 24 * 3_600_000;
    std::fs::create_dir_all(fx.root.join("home/.claude-work")).unwrap();
    std::fs::write(fx.root.join("home/.claude-work/.credentials.json"),
                   json!({"claudeAiOauth": {"accessToken": MARKER, "expiresAt": expires}}).to_string()).unwrap();
    std::fs::write(fx.root.join("answer"), "HTTP/2 200\r\ncontent-type: application/json\r\n\r\n{\"spend\": {\"enabled\": true, \
        \"used\": {\"amount_minor\": 7, \"currency\": \"USD\", \"exponent\": 2}, \"limit\": null, \"severity\": \"normal\"}}").unwrap();
    std::fs::write(fx.root.join("curl"), "#!/bin/sh\nd=\"$(dirname \"$0\")\"\n/bin/cat > \"$d/stdin\"\n/bin/cat \"$d/answer\"\n").unwrap();
    std::fs::set_permissions(fx.root.join("curl"), std::fs::Permissions::from_mode(0o755)).unwrap();
    // no `--login-file`: the account's own credentials are the ones read
    let mut args = fx.args();
    let at = args.iter().position(|a| a == "--login-file").unwrap();
    args.drain(at..at + 2);
    args.extend(["--no-sandbox", "--curl", &fx.path("curl"), "--session-log", &fx.path("log.yaml")].map(String::from));
    let mut core = fx.start_with(&args);
    core.configure(1000);
    let mut lines = core.until("ready");
    core.send(json!({"type": "submit", "text": "hi"}));
    lines.extend(core.until("turn_end"));
    // the fetch runs on a thread: its figures may come after the turn
    let is_spend = |l: &Value| l["type"] == "ui" && l["event"]["type"] == "usage-spend";
    while !lines.iter().any(is_spend) {
        lines.extend(core.until("ui"));
    }
    assert_eq!(core.close(), Some(0));

    assert!(lines.iter().any(|l| is_spend(l) && l["event"]["used"]["amount_minor"] == 7),
            "the work account's spend was not fetched: {lines:?}");
    assert!(std::fs::read_to_string(fx.root.join("stdin")).unwrap().contains(&format!("Bearer {MARKER}")));
    let log = fx.log();
    assert!(log.contains("event: claude-session "), "the log has the core's lines, so the check below tests something:\n{log}");
    let cache = std::fs::read_to_string(fx.root.join("state/fx-agents/usage-spend-work.json")).unwrap();
    assert!(cache.contains("next_after"), "{cache}");
    for (what, text) in [("wire", serde_json::to_string(&lines).unwrap()), ("log", log), ("cache", cache),
                         ("calls", serde_json::to_string(&fx.calls()).unwrap())] {
        assert!(!text.contains("ACCOUNTMARKER"), "{what}: {text}");
    }
}

// outside the sandbox, and ignored: it makes one real request with the logged-in default account. Run it by hand, once,
// to check the assumption the accounts design rests on (docs/testing.md)
#[test]
#[ignore]
fn outside_claude_resumes_a_session_through_a_symlinked_projects_directory() {
    let home = std::path::PathBuf::from(std::env::var("HOME").unwrap());
    let tmp = tempfile::tempdir().unwrap();
    let cwd = std::fs::canonicalize(tmp.path()).unwrap();
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("{:08x}-0000-4000-8000-{:012x}", nanos >> 32, nanos & 0xffff_ffff_ffff);
    let run = |config: Option<&std::path::Path>, flag: &str| {
        let mut cmd = Command::new("claude");
        cmd.args(["-p", flag, &id, "say ok"]).current_dir(&cwd);
        if let Some(dir) = config {
            cmd.env("CLAUDE_CONFIG_DIR", dir);
        }
        let out = cmd.output().unwrap();
        format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
    };
    // 1. a session first written under the default account
    let first = run(None, "--session-id");
    println!("default account: {first}");
    // 2. resumed under another config directory whose `projects` links to the default's: the session is found
    //    (it then fails to log in, which is the answer; no credentials are copied)
    let linked = tmp.path().join("linked");
    std::fs::create_dir_all(&linked).unwrap();
    std::os::unix::fs::symlink(home.join(".claude/projects"), linked.join("projects")).unwrap();
    let through = run(Some(&linked), "--resume");
    println!("linked: {through}");
    // 3. the control: no link, and the session is not found
    let bare = tmp.path().join("bare");
    std::fs::create_dir_all(&bare).unwrap();
    let without = run(Some(&bare), "--resume");
    println!("control: {without}");
    // clean up the session the first run left in the default store
    let project: String = cwd.to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let _ = std::fs::remove_dir_all(home.join(".claude/projects").join(project));
    assert!(!first.contains("No conversation found"), "the first run failed: {first}");
    assert!(without.contains("No conversation found"), "the control found the session: {without}");
    assert!(!through.contains("No conversation found"), "the symlink did not carry the session: {through}");
}

/// the account record with folders that are not named `.claude*`, so the test runs inside the sandbox
fn write_plain_accounts(fx: &Fx, active: &str) {
    let dir = fx.root.join("state/fx-agents");
    std::fs::create_dir_all(&dir).unwrap();
    let home = fx.path("home");
    std::fs::write(dir.join("claude-accounts.json"), json!({"active": active, "accounts": {
        "default": {"dir": format!("{home}/acct-default")},
        "work": {"dir": format!("{home}/acct-work"), "email": "w@x"}}}).to_string()).unwrap();
}

/// start the core on the active account `work`, with a started session `sess` that the folder `store` under the
/// fake home holds; the lines up to ready, and the argv of Claude's first start
fn start_with_session_in(store: &str) -> (Vec<Value>, Vec<String>) {
    let fx = Fx::new(FAKE_CLAUDE);
    write_plain_accounts(&fx, "work");
    std::fs::write(fx.root.join("convo/claude-session"), session_file("sess")).unwrap();
    let project: String = fx.path("work").chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let held = fx.root.join("home").join(store).join("projects").join(project);
    std::fs::create_dir_all(&held).unwrap();
    std::fs::write(held.join("sess.jsonl"), "").unwrap();
    let mut core = fx.start(&["--no-sandbox"]);
    core.send(json!({"type": "load", "entries": [
        {"kind": "session", "seq": 1, "at": "a", "core": "claude"},
        {"kind": "user", "seq": 2, "at": "a", "text": "hi"},
        {"kind": "assistant", "seq": 3, "at": "a", "text": "hello"}]}));
    core.configure(1000);
    let started = core.until("ready");
    core.send(json!({"type": "submit", "text": "and now?"}));
    core.until("turn_end");
    assert_eq!(core.close(), Some(0));
    let calls = fx.calls();
    let argv = calls[0]["argv"].as_array().unwrap().iter().map(|s| s.as_str().unwrap().to_string()).collect();
    (started, argv)
}

#[test]
fn a_session_held_in_the_active_accounts_own_store_is_resumed() {
    let (started, argv) = start_with_session_in("acct-work");
    assert!(!notices(&started).iter().any(|n| n.contains("no longer has this conversation's session")), "{started:?}");
    assert!(argv.windows(2).any(|w| w[0] == "--resume" && w[1] == "sess"), "{argv:?}");
}

#[test]
fn a_session_held_only_in_another_accounts_store_is_lost() {
    let (started, argv) = start_with_session_in("acct-default");
    assert!(notices(&started).iter().any(|n| n.contains("no longer has this conversation's session")), "{started:?}");
    assert!(!argv.contains(&"--resume".to_string()) && !argv.contains(&"sess".to_string()), "{argv:?}");
}

/// a fake curl answering the usage endpoint with windows, and a login for it (the figures only: the token stays on the fake's stdin)
fn usage_endpoint(fx: &Fx) -> Vec<String> {
    let now_ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
    let expires = i64::try_from(now_ms).unwrap() + 24 * 3_600_000;
    std::fs::write(fx.root.join("login.json"), json!({"claudeAiOauth": {"accessToken": "sk-ant-oat01-SWITCHTEST", "expiresAt": expires}}).to_string()).unwrap();
    std::fs::write(fx.root.join("answer"), "HTTP/2 200\r\ncontent-type: application/json\r\n\r\n{\"five_hour\": {\"utilization\": 3, \
        \"resets_at\": \"2030-01-01T10:00:00+00:00\"}, \"seven_day\": {\"utilization\": 40, \"resets_at\": \"2030-01-05T10:00:00+00:00\"}}").unwrap();
    std::fs::write(fx.root.join("curl"), "#!/bin/sh\nd=\"$(dirname \"$0\")\"\n/bin/cat > \"$d/stdin\"\n/bin/cat \"$d/answer\"\n").unwrap();
    std::fs::set_permissions(fx.root.join("curl"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut args = fx.args();
    args.extend(["--no-sandbox", "--login-file", &fx.path("login.json"), "--curl", &fx.path("curl")].iter().map(|s| s.to_string()));
    args
}

/// lines until the `usage-limits` event tagged `account` (its event)
fn limits_of(core: &mut Core, account: &str) -> Value {
    for _ in 0..300 {
        let line: Value = serde_json::from_str(&core.lines.next().expect("a line").unwrap()).unwrap();
        if line["type"] == "ui" && line["event"]["type"] == "usage-limits" && line["event"]["account"] == account {
            return line["event"].clone();
        }
    }
    panic!("no usage-limits for {account}");
}

/// wait (up to 10 s) until the fake Claude's call log satisfies `done`
fn wait_for_calls(fx: &Fx, done: impl Fn(&[Value]) -> bool) {
    for _ in 0..200 {
        if done(&fx.calls()) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("the calls never came: {:?}", fx.calls());
}

fn claude_starts(fx: &Fx) -> Vec<Value> {
    fx.calls().into_iter().filter(|c| c.get("env").is_some()).collect()
}

#[test]
fn the_windows_are_sent_with_the_spend_for_the_account_the_core_runs() {
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    let mut core = fx.start_with(&usage_endpoint(&fx));
    core.configure(1000);
    let limits = limits_of(&mut core, "work");
    assert_eq!(limits["source"], "claude-subscription");
    assert_eq!(limits["windows"].as_array().unwrap().len(), 2, "{limits}");
    assert!(limits["observed_at"].as_i64().unwrap() > 1_700_000_000);
    core.close();
}

#[test]
fn an_idle_core_sends_the_new_accounts_figures_after_a_switch_and_keeps_its_claude_until_a_turn() {
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    let mut core = fx.start_with_env(&usage_endpoint(&fx), &[("FX_MICROCLAUDE_RECORD_CHECK_MS", "100")]);
    core.configure(1000);
    core.until("ready");
    limits_of(&mut core, "work");
    wait_for_calls(&fx, |calls| calls.iter().any(|c| c.get("env").is_some()));

    // the record changes with no request running: the figures follow by themselves, with no turn
    let switched = i64::try_from(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()).unwrap();
    write_accounts(&fx, "default");
    let limits = limits_of(&mut core, "default");
    assert!(limits["observed_at"].as_i64().unwrap() >= switched, "{limits}");
    core.close();

    // Claude itself moves at the next turn, as before
    assert_eq!(claude_starts(&fx).len(), 1);
}

#[test]
fn the_figures_follow_a_switch_made_during_a_turn_while_claude_finishes_it() {
    let fx = Fx::new(FAKE_CLAUDE);
    write_accounts(&fx, "work");
    let mut core = fx.start_with_env(&usage_endpoint(&fx), &[("FX_MICROCLAUDE_RECORD_CHECK_MS", "100")]);
    core.configure(1000);
    core.until("ready");
    core.send(json!({"type": "submit", "text": "slow"}));
    // the turn is under way once Claude has the message
    wait_for_calls(&fx, |calls| calls.iter().any(|c| c["in"]["message"].to_string().contains("slow")));
    // the turn is still running when the new account's figures arrive
    write_accounts(&fx, "default");
    let limits = limits_of(&mut core, "default");
    assert!(!limits["windows"].as_array().unwrap().is_empty(), "{limits}");
    assert_eq!(claude_starts(&fx).len(), 1, "no switch during the turn");
    core.send(json!({"type": "interrupt"}));
    core.until("turn_end");
    core.close();
}
