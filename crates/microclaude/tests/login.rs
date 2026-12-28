//! An expired login, end to end: fx-microclaude (unsandboxed) over a fake
//! `claude` that fails a turn the way a caged Claude does when its login
//! expires, then answers once the login is refreshed outside. The fake records
//! every start and the refresh request; like Claude, it files its session in
//! the store under its cwd.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_fx-microclaude");

const EXPIRED: &str = "Failed to authenticate. API Error: 401 OAuth access token has expired. Re-authenticate to continue.";

const FAKE_CLAUDE: &str = r#"#!/usr/bin/env python3
import json, os, sys
here = os.path.dirname(os.path.abspath(__file__))
plan = json.load(open(os.path.join(here, "plan.json")))
def log(entry):
    with open(os.path.join(here, "calls.jsonl"), "a") as f:
        f.write(json.dumps(entry) + "\n")
argv = sys.argv[1:]
if "Reply with the word OK." in argv:
    log({"refresh": argv, "config": os.environ.get("CLAUDE_CONFIG_DIR")})
    print(json.dumps(plan["refresh"]))
    sys.exit(0)
starts = os.path.join(here, "starts")
n = int(open(starts).read()) if os.path.exists(starts) else 0
open(starts, "w").write(str(n + 1))
log({"argv": argv})
session = argv[argv.index("--resume" if "--resume" in argv else "--session-id") + 1]
config = os.environ.get("CLAUDE_CONFIG_DIR") or os.path.join(os.environ["HOME"], ".claude")  # the account's own folder
project = os.path.join(config, "projects", "".join(c if c.isalnum() else "-" for c in os.getcwd()))
os.makedirs(project, exist_ok=True)
open(os.path.join(project, session + ".jsonl"), "a").close()
for line in sys.stdin:
    message = json.loads(line)
    log({"in": message})
    if message.get("type") == "user":
        for out in plan["starts"][min(n, len(plan["starts"]) - 1)]:
            print(json.dumps(out), flush=True)
"#;

struct Fx {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Fx {
    fn new(plan: Value) -> Fx {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        for d in ["home", "work", "convo", "run"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("claude"), FAKE_CLAUDE).unwrap();
        std::fs::set_permissions(root.join("claude"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(root.join("plan.json"), plan.to_string()).unwrap();
        Fx { _dir: dir, root }
    }

    fn path(&self, name: &str) -> String {
        self.root.join(name).to_string_lossy().into_owned()
    }

    /// configure, one submit, and what came back through its turn_end
    fn turn(&self, text: &str) -> Vec<Value> {
        let mut child = Command::new(BIN)
            .args(["--conversation", &self.path("convo"), "--socket", &self.path("run/toolbox.sock"),
                   "--relay", &self.path("claude"), "--cwd", &self.path("work"), "--effort", "medium", "--claude", &self.path("claude"),
                   "--no-sandbox", "--login-file", &self.path("login.json"),
                   "--curl", "/usr/bin/false"])
            .env("HOME", self.path("home")).env("XDG_STATE_HOME", self.path("state")).env("MICA_TOOLBOX_TOKEN", "t").env("FX_LOG_LEVEL", "debug")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
            .spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut next = || serde_json::from_str::<Value>(&lines.next().expect("a line").unwrap()).unwrap();
        writeln!(stdin, "{}", json!({"type": "configure", "config": {"provider": null, "system_prompt": "S",
                                                                       "compact_at": 1000, "keep_recent": 10}})).unwrap();
        assert_eq!(next()["type"], "ready");
        // Claude's start and the context question are logged by another process: let them land before the turn
        // starts anything else, or the log's order is a race
        for _ in 0..200 {
            if self.calls().len() >= 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        writeln!(stdin, "{}", json!({"type": "submit", "text": text})).unwrap();
        let mut seen = Vec::new();
        loop {
            let line = next();
            let end = line["type"] == "turn_end" || line["type"] == "fatal";
            seen.push(line);
            if end {
                break;
            }
        }
        drop(stdin);
        child.wait().unwrap();
        seen
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(self.root.join("calls.jsonl")).unwrap_or_default().lines()
            .map(|l| serde_json::from_str(l).unwrap()).collect()
    }
}

fn notices(lines: &[Value]) -> Vec<String> {
    lines.iter().filter(|l| l["type"] == "ui" && l["event"]["type"] == "notice")
        .map(|l| l["event"]["text"].as_str().unwrap().to_string()).collect()
}

fn expired() -> Value {
    json!({"type": "result", "subtype": "success", "is_error": true, "result": EXPIRED})
}

fn answered(text: &str) -> Vec<Value> {
    vec![json!({"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}}),
         json!({"type": "result", "subtype": "success", "is_error": false, "usage": {"input_tokens": 10}})]
}

fn argv_of(call: &Value) -> Vec<String> {
    call["argv"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect()
}

#[test]
fn outside_an_expired_login_is_refreshed_outside_and_the_turn_goes_again() {
    let fx = Fx::new(json!({"refresh": {"type": "result", "is_error": false, "result": "OK"},
                            "starts": [[expired()], answered("hello again")]}));
    let lines = fx.turn("hello");
    assert_eq!(lines.last().unwrap()["outcome"], "answered", "{lines:?}");
    assert!(notices(&lines).contains(&"[claude: the login expired --- refreshing it outside the sandbox]".to_string()));
    assert!(lines.iter().any(|l| l["event"]["text"] == "hello again"));
    assert!(!notices(&lines).iter().any(|n| n.contains("401")), "the held failure is never shown: {lines:?}");

    let calls = fx.calls();
    let order: Vec<&str> = calls.iter().map(|c| if c.get("refresh").is_some() { "refresh" }
                                            else if c.get("argv").is_some() { "start" } else { "in" }).collect();
    // the first "in" is the context-usage question asked at the start; the threshold it gets is kept across the restart
    assert_eq!(order, ["start", "in", "in", "refresh", "start", "in"], "{calls:?}");
    assert_eq!(calls[1]["in"]["request"]["subtype"], "get_context_usage");
    // the second Claude resumes the session the first one filed
    let first = argv_of(&calls[0]);
    let second = argv_of(&calls[4]);
    let session = &first[first.iter().position(|a| a == "--session-id").unwrap() + 1];
    assert_eq!(second[second.iter().position(|a| a == "--resume").unwrap() + 1], *session);
    assert_eq!(calls[2]["in"], calls[5]["in"]); // the same message, again
    // the log has that Claude spoke, and how each attempt ended, never what it said
    let log = std::fs::read_to_string(fx.root.join("state/fx-agents/logs/fx-microclaude/current.log")).unwrap();
    for wanted in ["event: claude-message", "event: claude-result", "event: claude-login-expired",
                   "event: claude-login-refreshed"] {
        assert!(log.contains(wanted), "{wanted} not in the log:\n{log}");
    }
    assert!(!log.contains("hello again"), "contents in the log:\n{log}");
    // the record: the answer, once (the agent recorded the message)
    let entries: Vec<&Value> = lines.iter().filter(|l| l["type"] == "entry").map(|l| &l["entry"]).collect();
    assert_eq!(entries.len(), 1, "{entries:?}");
    assert_eq!((&entries[0]["kind"], &entries[0]["text"]), (&json!("assistant"), &json!("hello again")));
}

#[test]
fn outside_a_refresh_that_fails_ends_the_turn_with_the_way_out() {
    let fx = Fx::new(json!({"refresh": {"type": "result", "is_error": true, "result": "OAuth access token has been revoked."},
                            "starts": [[expired()]]}));
    let lines = fx.turn("hello");
    assert_eq!(lines.last().unwrap()["outcome"], "failed", "{lines:?}");
    let notices = notices(&lines);
    for wanted in ["[claude: the refresh failed: OAuth access token has been revoked.]", &format!("[claude: {EXPIRED}]"),
                   "[claude: log in again with `claude auth login` in a terminal]"] {
        assert!(notices.iter().any(|n| n == wanted), "{wanted} not in {notices:?}");
    }
    assert_eq!(fx.calls().iter().filter(|c| c.get("argv").is_some()).count(), 1, "Claude was not started again");
}

#[test]
fn outside_an_expired_login_goes_again_only_once() {
    let fx = Fx::new(json!({"refresh": {"type": "result", "is_error": false, "result": "OK"},
                            "starts": [[expired()], [expired()]]}));
    let lines = fx.turn("hello");
    assert_eq!(lines.last().unwrap()["outcome"], "failed", "{lines:?}");
    assert_eq!(fx.calls().iter().filter(|c| c.get("refresh").is_some()).count(), 1);
    assert!(notices(&lines).contains(&"[claude: log in again with `claude auth login` in a terminal]".to_string()));
}

#[test]
fn outside_another_account_is_refreshed_under_its_own_directory_and_its_way_out_names_it() {
    let fx = Fx::new(json!({"refresh": {"type": "result", "is_error": true, "result": "OAuth access token has been revoked."},
                            "starts": [[expired()]]}));
    let home = fx.path("home");
    std::fs::create_dir_all(fx.root.join("state/fx-agents")).unwrap();
    std::fs::write(fx.root.join("state/fx-agents/claude-accounts.json"), json!({"active": "work", "accounts": {
        "work": {"dir": format!("{home}/.claude-work")}}}).to_string()).unwrap();
    let lines = fx.turn("hello");
    assert_eq!(lines.last().unwrap()["outcome"], "failed", "{lines:?}");
    assert!(notices(&lines).contains(&"[claude: log in again with `fx-microharness --add-claude-account work` in a terminal]".to_string()),
            "{:?}", notices(&lines));
    let calls = fx.calls();
    let refresh = calls.iter().find(|c| c.get("refresh").is_some()).unwrap();
    assert_eq!(refresh["config"], format!("{home}/.claude-work"));
}

#[test]
fn outside_a_login_about_to_expire_is_refreshed_before_the_turn_goes_to_claude() {
    let fx = Fx::new(json!({"refresh": {"type": "result", "is_error": false, "result": "OK"},
                            "starts": [answered("first"), answered("second")]}));
    let soon = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() + 4 * 60 * 1000;
    std::fs::write(fx.root.join("login.json"), json!({"claudeAiOauth": {"expiresAt": soon as u64}}).to_string()).unwrap();
    let lines = fx.turn("hello");
    assert_eq!(lines.last().unwrap()["outcome"], "answered", "{lines:?}");
    assert!(notices(&lines).iter().any(|n| n.contains("about to expire")), "{lines:?}");
    let calls = fx.calls();
    let order: Vec<&str> = calls.iter().map(|c| if c.get("refresh").is_some() { "refresh" }
                                            else if c.get("argv").is_some() { "start" } else { "in" }).collect();
    assert_eq!(order, ["start", "in", "refresh", "start", "in"], "{calls:?}");
}
